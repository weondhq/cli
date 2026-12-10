use crate::commands::{
    Context, fetch_all_projects, is_uuid_like, resolve_project_latest_deployment_id,
};
use crate::http::{build_client, format_rest_error, read_bounded_body, verbose_log};
use crate::sanitize::sanitize_terminal_text;
use anyhow::{Context as _, Result, bail};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{HashMap, HashSet, VecDeque};
use std::thread;
use std::time::Duration;

const MAX_SEEN_RUNTIME_LOG_IDS: usize = 2048;
const FOLLOW_POLL_LIMIT: u16 = 50;
const MAX_CONSECUTIVE_STREAM_ERRORS: u32 = 10;
const INITIAL_RETRY_BACKOFF_MS: u64 = 1000;
const MAX_RETRY_BACKOFF_MS: u64 = 16000;

fn retry_backoff(consecutive_errors: u32) -> Duration {
    let shift = consecutive_errors.saturating_sub(1).min(4);
    Duration::from_millis((INITIAL_RETRY_BACKOFF_MS << shift).min(MAX_RETRY_BACKOFF_MS))
}

struct SeenLogIds {
    set: HashSet<String>,
    order: VecDeque<String>,
    cap: usize,
}

impl SeenLogIds {
    fn new(cap: usize) -> Self {
        Self {
            set: HashSet::new(),
            order: VecDeque::new(),
            cap: cap.max(1),
        }
    }

    /// Returns `true` if `key` was not seen before and inserts it (evicting the oldest entry if at capacity).
    fn insert(&mut self, key: String) -> bool {
        if self.set.contains(&key) {
            return false;
        }
        if self.order.len() >= self.cap
            && let Some(oldest) = self.order.pop_front()
        {
            self.set.remove(&oldest);
        }
        self.set.insert(key.clone());
        self.order.push_back(key);
        true
    }
}

fn runtime_log_dedup_key(entry: &DeploymentLog) -> String {
    if !entry.id.is_empty() {
        entry.id.clone()
    } else {
        format!("{}|{}|{}", entry.created_at, entry.stream, entry.message)
    }
}

fn deserialize_string_or_int<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct StringOrIntVisitor;

    impl<'de> serde::de::Visitor<'de> for StringOrIntVisitor {
        type Value = String;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a string, integer, or null")
        }

        fn visit_str<E: serde::de::Error>(self, v: &str) -> std::result::Result<String, E> {
            Ok(v.to_string())
        }

        fn visit_string<E: serde::de::Error>(self, v: String) -> std::result::Result<String, E> {
            Ok(v)
        }

        fn visit_i64<E: serde::de::Error>(self, v: i64) -> std::result::Result<String, E> {
            Ok(v.to_string())
        }

        fn visit_u64<E: serde::de::Error>(self, v: u64) -> std::result::Result<String, E> {
            Ok(v.to_string())
        }

        fn visit_none<E: serde::de::Error>(self) -> std::result::Result<String, E> {
            Ok(String::new())
        }

        fn visit_unit<E: serde::de::Error>(self) -> std::result::Result<String, E> {
            Ok(String::new())
        }
    }

    deserializer.deserialize_any(StringOrIntVisitor)
}

fn collect_new_log_entries<'a>(
    logs: &'a [DeploymentLog],
    seen: &mut SeenLogIds,
    last_id: &mut String,
) -> Vec<&'a DeploymentLog> {
    let mut empty_counts: HashMap<(&str, &str, &str), usize> = HashMap::new();
    let mut out = Vec::new();
    for entry in logs {
        let trimmed_id = entry.id.trim();
        if !trimmed_id.is_empty() {
            let key = format!("id:{trimmed_id}");
            if seen.insert(key) {
                *last_id = trimmed_id.to_string();
                out.push(entry);
            }
        } else {
            let count = empty_counts
                .entry((
                    entry.created_at.as_str(),
                    entry.stream.as_str(),
                    entry.message.as_str(),
                ))
                .or_insert(0);
            let key = format!(
                "empty:{}|{}|{}|{}",
                *count, entry.created_at, entry.stream, entry.message
            );
            *count += 1;
            if seen.insert(key) {
                out.push(entry);
            }
        }
    }
    out
}

fn is_leap_year(year: u32) -> bool {
    (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400)
}

fn days_in_month(year: u32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn parse_ascii_digits(s: &str) -> Option<u32> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

pub(crate) fn validate_since_timestamp(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!(
            "invalid --since timestamp: cannot be empty (expected RFC3339, e.g. 2026-12-09T12:00:00Z)"
        );
    }
    if trimmed.len() < 20 || trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        bail!(
            "invalid --since timestamp '{}': expected RFC3339 format (e.g. 2026-12-09T12:00:00Z)",
            sanitize_terminal_text(trimmed)
        );
    }

    let bytes = trimmed.as_bytes();
    let sep = bytes.get(10).copied();
    if !matches!(sep, Some(b'T' | b't'))
        || bytes.get(4) != Some(&b'-')
        || bytes.get(7) != Some(&b'-')
    {
        bail!(
            "invalid --since timestamp '{}': expected RFC3339 format (e.g. 2026-12-09T12:00:00Z)",
            sanitize_terminal_text(trimmed)
        );
    }

    let year = parse_ascii_digits(&trimmed[0..4]);
    let month = parse_ascii_digits(&trimmed[5..7]);
    let day = parse_ascii_digits(&trimmed[8..10]);
    let (Some(y), Some(m), Some(d)) = (year, month, day) else {
        bail!(
            "invalid --since timestamp '{}': invalid date",
            sanitize_terminal_text(trimmed)
        );
    };
    if !(1..=12).contains(&m) || d == 0 || d > days_in_month(y, m) {
        bail!(
            "invalid --since timestamp '{}': calendar date out of range",
            sanitize_terminal_text(trimmed)
        );
    }

    let time_and_tz = &trimmed[11..];
    if time_and_tz.len() < 9
        || time_and_tz.as_bytes().get(2) != Some(&b':')
        || time_and_tz.as_bytes().get(5) != Some(&b':')
    {
        bail!(
            "invalid --since timestamp '{}': invalid time",
            sanitize_terminal_text(trimmed)
        );
    }
    let hour = parse_ascii_digits(&time_and_tz[0..2]);
    let min = parse_ascii_digits(&time_and_tz[3..5]);
    let sec = parse_ascii_digits(&time_and_tz[6..8]);
    let (Some(hh), Some(mm), Some(ss)) = (hour, min, sec) else {
        bail!(
            "invalid --since timestamp '{}': invalid time digits",
            sanitize_terminal_text(trimmed)
        );
    };
    if hh > 23 || mm > 59 || ss > 60 {
        bail!(
            "invalid --since timestamp '{}': time out of range",
            sanitize_terminal_text(trimmed)
        );
    }

    let mut rest = &time_and_tz[8..];
    let mut frac_part = "";
    if let Some(after_dot) = rest.strip_prefix('.') {
        let frac_len = after_dot.bytes().take_while(|b| b.is_ascii_digit()).count();
        if frac_len == 0 || frac_len > 9 {
            bail!(
                "invalid --since timestamp '{}': invalid fractional seconds",
                sanitize_terminal_text(trimmed)
            );
        }
        frac_part = &rest[..1 + frac_len];
        rest = &after_dot[frac_len..];
    }

    let normalized_tz = match rest {
        "Z" | "z" => "Z".to_string(),
        _ => {
            let Some(sign) = rest.chars().next().filter(|c| *c == '+' || *c == '-') else {
                bail!(
                    "invalid --since timestamp '{}': missing timezone offset (use Z or +HH:MM/-HH:MM)",
                    sanitize_terminal_text(trimmed)
                );
            };
            let offset_body = &rest[1..];
            if offset_body.len() != 5 || offset_body.as_bytes().get(2) != Some(&b':') {
                bail!(
                    "invalid --since timestamp '{}': invalid timezone offset",
                    sanitize_terminal_text(trimmed)
                );
            }
            let oh = parse_ascii_digits(&offset_body[0..2]);
            let om = parse_ascii_digits(&offset_body[3..5]);
            match (oh, om) {
                (Some(h), Some(m)) if h <= 23 && m <= 59 => format!("{sign}{offset_body}"),
                _ => bail!(
                    "invalid --since timestamp '{}': timezone offset out of range",
                    sanitize_terminal_text(trimmed)
                ),
            }
        }
    };

    Ok(format!(
        "{}T{}{}{}",
        &trimmed[0..10],
        &time_and_tz[0..8],
        frac_part,
        normalized_tz
    ))
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct DeploymentLog {
    #[serde(default, deserialize_with = "deserialize_string_or_int")]
    id: String,
    #[serde(default)]
    stream: String,
    #[serde(default)]
    message: String,
    #[serde(default)]
    created_at: String,
}

#[derive(Debug, Deserialize)]
struct LogsEnvelope {
    data: LogsData,
}

#[derive(Debug, Deserialize)]
struct LogsData {
    #[serde(default)]
    status: String,
    #[serde(default)]
    logs: Vec<DeploymentLog>,
}

#[derive(Debug, Deserialize)]
struct RuntimeLogsEnvelope {
    #[serde(default)]
    status: String,
    #[serde(default)]
    mode: String,
    #[serde(default)]
    logs: Vec<DeploymentLog>,
}

fn build_terminal_empty_follow_payload(deployment_id: &str, status: &str) -> serde_json::Value {
    json!({
        "deploymentId": deployment_id,
        "status": status,
        "logs": [],
    })
}

fn is_terminal_deployment_status(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "ready" | "failed" | "canceled" | "cancelled" | "error"
    )
}

/// A full page plus a cursor means the API may still have later rows (`after=<id>`).
fn terminal_page_has_more(page_len: usize, limit: usize, cursor_advanced: bool) -> bool {
    cursor_advanced && limit > 0 && page_len >= limit
}

fn resolve_slug_to_deployment_id(
    ctx: &Context,
    access_token: &str,
    slug: &str,
) -> Result<Option<String>> {
    let projects = fetch_all_projects(ctx, access_token)?;
    let default_ws = crate::config::load_cli_config()
        .ok()
        .and_then(|c| c.default_workspace_id)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let proj = default_ws
        .as_deref()
        .and_then(|ws_id| {
            projects.iter().find(|p| {
                p.workspace_id.eq_ignore_ascii_case(ws_id) && p.slug.eq_ignore_ascii_case(slug)
            })
        })
        .or_else(|| projects.iter().find(|p| p.slug.eq_ignore_ascii_case(slug)));
    let Some(proj) = proj else {
        return Ok(None);
    };
    if let Some(dep_id) = resolve_project_latest_deployment_id(ctx, access_token, proj)? {
        return Ok(Some(dep_id));
    }
    bail!(
        "project '{}' has no active deployment yet",
        sanitize_terminal_text(&proj.slug)
    );
}

pub fn run(
    ctx: &Context,
    target: &str,
    follow: bool,
    runtime: bool,
    since: Option<&str>,
    limit: u16,
) -> Result<()> {
    let trimmed_target = target.trim();
    if trimmed_target.is_empty() {
        bail!("deployment ID or project slug cannot be empty");
    }
    let validated_since = match since {
        Some(raw) => Some(validate_since_timestamp(raw)?),
        None => None,
    };
    let auth = ctx.resolve_auth()?;

    if runtime {
        return run_runtime_logs(
            ctx,
            auth.access_token.as_str(),
            trimmed_target,
            follow,
            validated_since.as_deref(),
            limit,
        );
    }

    let client = build_client(Duration::from_secs(15))?;
    let mut deployment_id = trimmed_target.to_string();
    let mut encoded_id = utf8_percent_encode(&deployment_id, NON_ALPHANUMERIC).to_string();
    let mut endpoint = format!(
        "{}/api/deployments/{encoded_id}/logs?limit={limit}",
        ctx.api_base
    );
    verbose_log(ctx.verbose, &format!("GET {endpoint}"));

    let mut resp = client
        .get(&endpoint)
        .bearer_auth(auth.access_token.as_str())
        .send()
        .context("failed to fetch deployment logs")?;

    let mut status = resp.status();
    verbose_log(
        ctx.verbose,
        &format!("GET {endpoint} -> HTTP {}", status.as_u16()),
    );
    if status == StatusCode::NOT_FOUND
        && !is_uuid_like(trimmed_target)
        && let Some(resolved_dep_id) =
            resolve_slug_to_deployment_id(ctx, auth.access_token.as_str(), trimmed_target)?
        && resolved_dep_id != deployment_id
    {
        deployment_id = resolved_dep_id;
        encoded_id = utf8_percent_encode(&deployment_id, NON_ALPHANUMERIC).to_string();
        endpoint = format!(
            "{}/api/deployments/{encoded_id}/logs?limit={limit}",
            ctx.api_base
        );
        verbose_log(ctx.verbose, &format!("GET {endpoint}"));
        resp = client
            .get(&endpoint)
            .bearer_auth(auth.access_token.as_str())
            .send()
            .context("failed to fetch deployment logs")?;
        status = resp.status();
        verbose_log(
            ctx.verbose,
            &format!("GET {endpoint} -> HTTP {}", status.as_u16()),
        );
    }
    let body = read_bounded_body(resp)?;

    if status == StatusCode::UNAUTHORIZED {
        bail!("session token is invalid or expired; run 'weonc connect' or check WEOND_TOKEN");
    }
    if status != StatusCode::OK {
        bail!("failed to load logs ({})", format_rest_error(status, &body));
    }

    let result: LogsEnvelope =
        serde_json::from_slice(&body).context("failed to decode logs response")?;

    if ctx.json && !follow {
        return ctx.print_json(&json!({
            "deploymentId": deployment_id,
            "status": result.data.status,
            "logs": result.data.logs,
        }));
    }

    let mut last_id = String::new();
    let mut seen_ids = SeenLogIds::new(MAX_SEEN_RUNTIME_LOG_IDS);
    let mut emitted_count: usize = 0;
    for entry in collect_new_log_entries(&result.data.logs, &mut seen_ids, &mut last_id) {
        emit_log_entry(ctx.json, entry);
        emitted_count += 1;
    }

    if result.data.logs.is_empty() && !follow {
        println!(
            "No logs found for deployment '{}'.",
            sanitize_terminal_text(&deployment_id)
        );
        return Ok(());
    }

    if follow {
        let mut status_text = result.data.status.clone();
        // The logs API pages with `after`. A finished deployment can still have
        // rows past the first limited page, including the build error lines.
        let mut drain_now = is_terminal_deployment_status(&status_text)
            && terminal_page_has_more(result.data.logs.len(), limit as usize, !last_id.is_empty());
        if is_terminal_deployment_status(&status_text) && !drain_now {
            if ctx.json {
                if emitted_count == 0 {
                    ctx.print_json(&build_terminal_empty_follow_payload(
                        &deployment_id,
                        &status_text,
                    ))?;
                }
            } else {
                println!(
                    "\nDeployment finished with status '{}'.",
                    sanitize_terminal_text(&status_text)
                );
            }
            return Ok(());
        }
        if !is_terminal_deployment_status(&status_text) && !ctx.json {
            println!("\nStreaming live logs... (Press Ctrl+C to exit)");
        }
        let poll_client = build_client(Duration::from_secs(10))?;
        let mut consecutive_errors: u32 = 0;
        loop {
            if !drain_now {
                thread::sleep(Duration::from_secs(2));
            }
            drain_now = false;
            let encoded_after = utf8_percent_encode(&last_id, NON_ALPHANUMERIC).to_string();
            let poll_url = format!(
                "{}/api/deployments/{encoded_id}/logs?limit={FOLLOW_POLL_LIMIT}&after={encoded_after}",
                ctx.api_base
            );

            let poll_resp = match poll_client
                .get(&poll_url)
                .bearer_auth(auth.access_token.as_str())
                .send()
            {
                Ok(r) => r,
                Err(err) => {
                    consecutive_errors += 1;
                    if consecutive_errors >= MAX_CONSECUTIVE_STREAM_ERRORS {
                        return Err(err).context(format!(
                            "aborted log stream after {MAX_CONSECUTIVE_STREAM_ERRORS} consecutive network errors"
                        ));
                    }
                    thread::sleep(retry_backoff(consecutive_errors));
                    continue;
                }
            };
            let poll_status = poll_resp.status();
            if poll_status == StatusCode::UNAUTHORIZED {
                bail!("session token expired while streaming logs");
            }
            if poll_status == StatusCode::FORBIDDEN {
                bail!("permission denied while streaming logs (HTTP 403)");
            }
            if poll_status == StatusCode::NOT_FOUND {
                bail!(
                    "deployment '{}' not found while streaming logs (HTTP 404)",
                    sanitize_terminal_text(&deployment_id)
                );
            }
            if poll_status != StatusCode::OK {
                consecutive_errors += 1;
                if consecutive_errors >= MAX_CONSECUTIVE_STREAM_ERRORS {
                    bail!(
                        "aborted log stream after {MAX_CONSECUTIVE_STREAM_ERRORS} consecutive HTTP errors (last HTTP {})",
                        poll_status.as_u16()
                    );
                }
                thread::sleep(retry_backoff(consecutive_errors));
                continue;
            }
            let poll_body = match read_bounded_body(poll_resp) {
                Ok(b) => b,
                Err(err) => {
                    consecutive_errors += 1;
                    if consecutive_errors >= MAX_CONSECUTIVE_STREAM_ERRORS {
                        return Err(err).context(format!(
                            "aborted log stream after {MAX_CONSECUTIVE_STREAM_ERRORS} consecutive read errors"
                        ));
                    }
                    thread::sleep(retry_backoff(consecutive_errors));
                    continue;
                }
            };
            let parsed = match serde_json::from_slice::<LogsEnvelope>(&poll_body) {
                Ok(p) => p,
                Err(err) => {
                    consecutive_errors += 1;
                    if consecutive_errors >= MAX_CONSECUTIVE_STREAM_ERRORS {
                        return Err(err).context(format!(
                            "aborted log stream after {MAX_CONSECUTIVE_STREAM_ERRORS} consecutive decode errors"
                        ));
                    }
                    thread::sleep(retry_backoff(consecutive_errors));
                    continue;
                }
            };
            consecutive_errors = 0;
            let before = last_id.clone();
            for entry in collect_new_log_entries(&parsed.data.logs, &mut seen_ids, &mut last_id) {
                emit_log_entry(ctx.json, entry);
                emitted_count += 1;
            }
            let advanced = !last_id.is_empty() && last_id != before;
            status_text = parsed.data.status.clone();
            if is_terminal_deployment_status(&status_text) {
                if !terminal_page_has_more(
                    parsed.data.logs.len(),
                    FOLLOW_POLL_LIMIT as usize,
                    advanced,
                ) {
                    if ctx.json {
                        if emitted_count == 0 {
                            ctx.print_json(&build_terminal_empty_follow_payload(
                                &deployment_id,
                                &status_text,
                            ))?;
                        }
                    } else {
                        println!(
                            "\nDeployment finished with status '{}'.",
                            sanitize_terminal_text(&status_text)
                        );
                    }
                    break;
                }
                drain_now = true;
            }
        }
    }

    Ok(())
}

fn run_runtime_logs(
    ctx: &Context,
    access_token: &str,
    target: &str,
    follow: bool,
    since: Option<&str>,
    limit: u16,
) -> Result<()> {
    let mut deployment_id = target.to_string();
    let mut encoded_id = utf8_percent_encode(&deployment_id, NON_ALPHANUMERIC).to_string();
    let client = build_client(Duration::from_secs(15))?;
    let mut cursor_since = since
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut seen_ids = SeenLogIds::new(MAX_SEEN_RUNTIME_LOG_IDS);
    let mut tried_slug_lookup = false;
    let mut consecutive_errors: u32 = 0;

    loop {
        let mut endpoint = format!(
            "{}/req/deployments/{encoded_id}/logs/runtime?limit={limit}",
            ctx.api_base
        );
        if let Some(ref ts) = cursor_since {
            let encoded_ts = utf8_percent_encode(ts, NON_ALPHANUMERIC).to_string();
            endpoint.push_str(&format!("&since={encoded_ts}"));
        }
        verbose_log(ctx.verbose, &format!("GET {endpoint}"));
        let resp = match client.get(&endpoint).bearer_auth(access_token).send() {
            Ok(r) => r,
            Err(err) if follow => {
                consecutive_errors += 1;
                if consecutive_errors >= MAX_CONSECUTIVE_STREAM_ERRORS {
                    return Err(err).context(format!(
                        "aborted runtime log stream after {MAX_CONSECUTIVE_STREAM_ERRORS} consecutive network errors"
                    ));
                }
                thread::sleep(retry_backoff(consecutive_errors));
                continue;
            }
            Err(err) => return Err(err).context("failed to fetch runtime logs"),
        };
        let status = resp.status();
        if !tried_slug_lookup
            && !is_uuid_like(target)
            && matches!(
                status,
                StatusCode::NOT_FOUND | StatusCode::BAD_REQUEST | StatusCode::INTERNAL_SERVER_ERROR
            )
        {
            tried_slug_lookup = true;
            if let Some(resolved) = resolve_slug_to_deployment_id(ctx, access_token, target)?
                && resolved != deployment_id
            {
                deployment_id = resolved;
                encoded_id = utf8_percent_encode(&deployment_id, NON_ALPHANUMERIC).to_string();
                continue;
            }
        }
        let body = read_bounded_body(resp)?;
        if status == StatusCode::UNAUTHORIZED {
            bail!("session token is invalid or expired; run 'weonc connect' or check WEOND_TOKEN");
        }
        if matches!(
            status,
            StatusCode::BAD_REQUEST | StatusCode::FORBIDDEN | StatusCode::NOT_FOUND
        ) {
            bail!(
                "failed to load runtime logs ({})",
                format_rest_error(status, &body)
            );
        }
        if status != StatusCode::OK {
            if follow {
                consecutive_errors += 1;
                if consecutive_errors >= MAX_CONSECUTIVE_STREAM_ERRORS {
                    bail!(
                        "aborted runtime log stream after {MAX_CONSECUTIVE_STREAM_ERRORS} consecutive HTTP errors (last HTTP {})",
                        status.as_u16()
                    );
                }
                thread::sleep(retry_backoff(consecutive_errors));
                continue;
            }
            bail!(
                "failed to load runtime logs ({})",
                format_rest_error(status, &body)
            );
        }
        consecutive_errors = 0;

        let parsed: RuntimeLogsEnvelope =
            serde_json::from_slice(&body).context("failed to decode runtime logs response")?;

        if ctx.json && !follow {
            return ctx.print_json(&json!({
                "deploymentId": deployment_id,
                "mode": parsed.mode,
                "status": parsed.status,
                "logs": parsed.logs,
            }));
        }

        for entry in &parsed.logs {
            let dedup_key = runtime_log_dedup_key(entry);
            if !seen_ids.insert(dedup_key) {
                continue;
            }
            if !entry.created_at.is_empty() {
                cursor_since = Some(entry.created_at.clone());
            }
            emit_log_entry(ctx.json, entry);
        }

        if !follow {
            if parsed.logs.is_empty() {
                println!(
                    "No runtime logs found for deployment '{}'.",
                    sanitize_terminal_text(&deployment_id)
                );
            }
            return Ok(());
        }
        thread::sleep(Duration::from_secs(2));
    }
}

fn emit_log_entry(as_json: bool, entry: &DeploymentLog) {
    if as_json {
        if let Ok(line) = serde_json::to_string(entry) {
            println!("{line}");
        }
        return;
    }
    let level = if entry.stream == "stderr" {
        "ERR "
    } else {
        "INFO"
    };
    let ts_clean = sanitize_terminal_text(&entry.created_at);
    let ts: String = ts_clean.chars().take(19).collect();
    let msg = sanitize_terminal_text(&entry.message);
    println!("[{level}] [{ts}] {msg}");
}

/// Streams build logs for `deployment_id` until a terminal status is reached and returns the final status.
pub fn stream_build_logs_until_done(
    ctx: &Context,
    access_token: &str,
    deployment_id: &str,
) -> Result<String> {
    let encoded_id = utf8_percent_encode(deployment_id.trim(), NON_ALPHANUMERIC).to_string();
    let client = build_client(Duration::from_secs(15))?;
    let mut last_id = String::new();
    let mut seen_ids = SeenLogIds::new(MAX_SEEN_RUNTIME_LOG_IDS);
    let mut first_fetch = true;
    let mut consecutive_errors: u32 = 0;

    if !ctx.json {
        println!(
            "\nStreaming live build logs for deployment {}...",
            sanitize_terminal_text(deployment_id)
        );
    }

    loop {
        let page_limit: usize = if first_fetch { 100 } else { 50 };
        let url = if first_fetch {
            format!(
                "{}/api/deployments/{encoded_id}/logs?limit={page_limit}",
                ctx.api_base
            )
        } else {
            let encoded_after = utf8_percent_encode(&last_id, NON_ALPHANUMERIC).to_string();
            format!(
                "{}/api/deployments/{encoded_id}/logs?limit={page_limit}&after={encoded_after}",
                ctx.api_base
            )
        };
        verbose_log(ctx.verbose, &format!("GET {url}"));

        let resp = match client.get(&url).bearer_auth(access_token).send() {
            Ok(r) => r,
            Err(err) if !first_fetch => {
                consecutive_errors += 1;
                if consecutive_errors >= MAX_CONSECUTIVE_STREAM_ERRORS {
                    return Err(err).context(format!(
                        "aborted build log stream after {MAX_CONSECUTIVE_STREAM_ERRORS} consecutive network errors"
                    ));
                }
                thread::sleep(retry_backoff(consecutive_errors));
                continue;
            }
            Err(err) => return Err(err).context("failed to fetch deployment logs"),
        };

        let status = resp.status();
        if status == StatusCode::UNAUTHORIZED {
            bail!("session token expired while streaming build logs");
        }
        if status == StatusCode::FORBIDDEN {
            bail!("permission denied while streaming build logs (HTTP 403)");
        }
        if status == StatusCode::NOT_FOUND {
            bail!(
                "deployment '{}' not found while streaming build logs (HTTP 404)",
                sanitize_terminal_text(deployment_id)
            );
        }
        if status != StatusCode::OK {
            if first_fetch {
                let body = read_bounded_body(resp).unwrap_or_default();
                bail!(
                    "failed to load build logs ({})",
                    format_rest_error(status, &body)
                );
            }
            consecutive_errors += 1;
            if consecutive_errors >= MAX_CONSECUTIVE_STREAM_ERRORS {
                bail!(
                    "aborted build log stream after {MAX_CONSECUTIVE_STREAM_ERRORS} consecutive HTTP errors (last HTTP {})",
                    status.as_u16()
                );
            }
            thread::sleep(retry_backoff(consecutive_errors));
            continue;
        }

        let body = read_bounded_body(resp)?;
        let parsed: LogsEnvelope =
            serde_json::from_slice(&body).context("failed to decode logs response")?;
        first_fetch = false;
        consecutive_errors = 0;

        let before = last_id.clone();
        for entry in collect_new_log_entries(&parsed.data.logs, &mut seen_ids, &mut last_id) {
            if !ctx.json {
                emit_log_entry(false, entry);
            }
        }
        let advanced = !last_id.is_empty() && last_id != before;

        if is_terminal_deployment_status(&parsed.data.status) {
            if !terminal_page_has_more(parsed.data.logs.len(), page_limit, advanced) {
                return Ok(parsed.data.status);
            }
            continue;
        }

        thread::sleep(Duration::from_millis(1000));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seen_log_ids_deduplicates_same_timestamp_and_evicts_oldest() {
        let mut seen = SeenLogIds::new(3);
        let e1 = DeploymentLog {
            id: "log-1".into(),
            stream: "stdout".into(),
            message: "first".into(),
            created_at: "2026-01-01T00:00:00Z".into(),
        };
        let e2 = DeploymentLog {
            id: "log-2".into(),
            stream: "stdout".into(),
            message: "second".into(),
            created_at: "2026-01-01T00:00:00Z".into(),
        };
        let e3 = DeploymentLog {
            id: "log-3".into(),
            stream: "stdout".into(),
            message: "third".into(),
            created_at: "2026-01-01T00:00:00Z".into(),
        };
        let e4 = DeploymentLog {
            id: "log-4".into(),
            stream: "stdout".into(),
            message: "fourth".into(),
            created_at: "2026-01-01T00:00:01Z".into(),
        };

        assert!(seen.insert(runtime_log_dedup_key(&e1)));
        assert!(seen.insert(runtime_log_dedup_key(&e2)));
        assert!(seen.insert(runtime_log_dedup_key(&e3)));
        // Re-polling the same timestamp must not re-emit log-1, log-2, or log-3
        assert!(!seen.insert(runtime_log_dedup_key(&e1)));
        assert!(!seen.insert(runtime_log_dedup_key(&e2)));
        assert!(!seen.insert(runtime_log_dedup_key(&e3)));
        // Adding a 4th evicts the oldest (log-1) while keeping log-2, log-3, log-4
        assert!(seen.insert(runtime_log_dedup_key(&e4)));
        assert!(!seen.insert(runtime_log_dedup_key(&e2)));
        assert!(seen.insert(runtime_log_dedup_key(&e1)));
    }

    #[test]
    fn full_terminal_page_still_has_more_logs() {
        assert!(terminal_page_has_more(50, 50, true));
        assert!(terminal_page_has_more(100, 100, true));
        assert!(!terminal_page_has_more(49, 50, true));
        assert!(!terminal_page_has_more(50, 50, false));
        assert!(!terminal_page_has_more(0, 100, true));
    }

    #[test]
    fn deserializes_numeric_string_and_null_log_ids() {
        let env: RuntimeLogsEnvelope = serde_json::from_str(
            r#"{
                "status": "ok",
                "mode": "hvps",
                "logs": [
                    { "id": 12345, "stream": "stdout", "message": "booted", "createdAt": "2026-12-09T00:00:00Z" },
                    { "id": "str-1", "stream": "stderr", "message": "warn", "createdAt": "2026-12-09T00:00:01Z" },
                    { "id": null, "stream": "stdout", "message": "anon", "createdAt": "2026-12-09T00:00:02Z" },
                    { "stream": "stdout", "message": "missing" }
                ]
            }"#,
        )
        .unwrap();
        assert_eq!(env.logs.len(), 4);
        assert_eq!(env.logs[0].id, "12345");
        assert_eq!(env.logs[1].id, "str-1");
        assert_eq!(env.logs[2].id, "");
        assert_eq!(env.logs[3].id, "");
    }

    #[test]
    fn deduplicates_empty_id_entries_across_follow_polls() {
        let mut seen = SeenLogIds::new(64);
        let mut last_id = String::new();

        let poll1 = vec![
            DeploymentLog {
                id: String::new(),
                stream: "stdout".into(),
                message: "step 1".into(),
                created_at: "2026-12-09T00:00:00Z".into(),
            },
            DeploymentLog {
                id: String::new(),
                stream: "stdout".into(),
                message: "step 1".into(),
                created_at: "2026-12-09T00:00:00Z".into(),
            },
        ];
        let first_new = collect_new_log_entries(&poll1, &mut seen, &mut last_id);
        assert_eq!(first_new.len(), 2);
        assert_eq!(last_id, "");

        let poll2 = vec![
            poll1[0].clone(),
            poll1[1].clone(),
            DeploymentLog {
                id: String::new(),
                stream: "stdout".into(),
                message: "step 2".into(),
                created_at: "2026-12-09T00:00:01Z".into(),
            },
        ];
        let second_new = collect_new_log_entries(&poll2, &mut seen, &mut last_id);
        assert_eq!(second_new.len(), 1);
        assert_eq!(second_new[0].message, "step 2");
    }

    #[test]
    fn validates_since_rfc3339_timestamps() {
        assert_eq!(
            validate_since_timestamp("2026-12-09T12:34:56Z").unwrap(),
            "2026-12-09T12:34:56Z"
        );
        assert_eq!(
            validate_since_timestamp(" 2026-12-09t12:34:56.123456z ").unwrap(),
            "2026-12-09T12:34:56.123456Z"
        );
        assert_eq!(
            validate_since_timestamp("2026-12-09T12:34:56+02:00").unwrap(),
            "2026-12-09T12:34:56+02:00"
        );
        assert_eq!(
            validate_since_timestamp("2024-02-29T00:00:00-05:30").unwrap(),
            "2024-02-29T00:00:00-05:30"
        );

        for bad in [
            "",
            "   ",
            "yesterday",
            "2026-12-09",
            "2026-12-09 12:00:00Z",
            "2026-13-01T00:00:00Z",
            "2026-02-29T00:00:00Z", // 2026 is not a leap year
            "2026-12-09T25:00:00Z",
            "2026-12-09T12:00:00",
            "2026-12-09T12:00:00+25:00",
            "2026-12-09T12:00:00.Z",
        ] {
            assert!(
                validate_since_timestamp(bad).is_err(),
                "expected invalid --since rejection for {bad:?}"
            );
        }
    }

    #[test]
    fn terminal_empty_follow_json_returns_ok_and_valid_payload() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let payload = build_terminal_empty_follow_payload("dep-term", "ready");
        assert_eq!(payload["deploymentId"], "dep-term");
        assert_eq!(payload["status"], "ready");
        assert_eq!(payload["logs"], json!([]));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let body = r#"{"data":{"status":"ready","logs":[]}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(resp.as_bytes()).unwrap();
        });

        let ctx = Context {
            api_base: format!("http://{addr}"),
            json: true,
            verbose: false,
            token_override: Some(zeroize::Zeroizing::new("tok_test".into())),
            token_source_hint: None,
        };
        run(&ctx, "dep-term", true, false, None, 25).unwrap();
        handle.join().unwrap();
    }
}
