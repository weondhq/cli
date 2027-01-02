use crate::commands::Context;
use crate::http::{
    build_client, build_local_client, format_rest_error, read_bounded_body, validate_api_base_url,
    validate_gate_callback_url, verbose_log,
};
use crate::sanitize::sanitize_terminal_text;
use anyhow::{Context as _, Result, bail};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::StatusCode;
use reqwest::header::{HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use zeroize::Zeroizing;

const GATE_MAX_BODY_BYTES: usize = 16 * 1024 * 1024; // 16 MiB
const GATE_MAX_INFLIGHT_REQUESTS: usize = 32;
// Keep polls waiting at the edge while prior batches travel back to the CLI.
const GATE_POLL_WORKERS: usize = 4;
const GATE_MAX_WS_FRAME_BYTES: usize = 4 * 1024 * 1024; // 4 MiB

// RFC 3986 unreserved characters (ALPHA / DIGIT / "-" / "." / "_" / "~") remain unencoded.
const URL_UNRESERVED_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

const HOP_BY_HOP_HEADERS: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailers",
    "transfer-encoding",
    "upgrade",
];

struct InflightGuard {
    counter: Arc<AtomicUsize>,
}

impl InflightGuard {
    fn acquire(counter: Arc<AtomicUsize>, max: usize) -> Option<Self> {
        loop {
            let cur = counter.load(Ordering::SeqCst);
            if cur >= max {
                return None;
            }
            if counter
                .compare_exchange(cur, cur + 1, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                return Some(Self { counter });
            }
        }
    }
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::SeqCst);
    }
}

enum GateLoopEvent {
    ServerClosed,
    CtrlC,
    Error(anyhow::Error),
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct GateRecord {
    id: String,
    #[serde(default)]
    workspace_id: String,
    slug: String,
    hostname: String,
    url: String,
    #[serde(default)]
    local_port: u16,
    #[serde(default)]
    plan: String,
    status: String,
    #[serde(default)]
    requests_count: i64,
    #[serde(default)]
    bandwidth_bytes: i64,
    #[serde(default)]
    created_month: String,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    expires_at: String,
    #[serde(default)]
    closed_at: Option<String>,
    #[serde(default)]
    close_reason: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct GateUsage {
    month: String,
    used: i64,
    limit: i64,
    remaining: i64,
    #[serde(default)]
    active_count: i64,
    #[serde(default)]
    max_concurrent: i64,
    #[serde(default)]
    max_duration_seconds: i64,
    #[serde(default)]
    max_transfer_bytes: i64,
    #[serde(default)]
    total_all_time: i64,
    #[serde(default)]
    total_requests: i64,
    #[serde(default)]
    total_bandwidth_bytes: i64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GateConnect {
    ingress_url: String,
    token: String,
    poll_url: String,
    respond_url: String,
}

#[derive(Debug, Deserialize)]
struct GateOpenEnvelope {
    gate: GateRecord,
    connect: GateConnect,
    usage: GateUsage,
}

#[derive(Debug, Deserialize, Serialize)]
struct GateListEnvelope {
    #[serde(default)]
    gates: Vec<GateRecord>,
    usage: GateUsage,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GatePendingReq {
    request_id: String,
    #[serde(default)]
    kind: String,
    method: String,
    path: String,
    #[serde(default)]
    headers: HashMap<String, Vec<String>>,
    #[serde(default)]
    body_base64: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct GateWSFrame {
    opcode: u8,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    data_base64: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct GateProxyResp {
    status: u16,
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    headers: HashMap<String, Vec<String>>,
    #[serde(skip_serializing_if = "String::is_empty")]
    body_base64: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    error: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateTarget {
    pub port: u16,
    pub display_base: String,
    pub candidate_bases: Vec<String>,
}

/// Strictly restricts local Gate forwarding targets to loopback interfaces to prevent LAN/SSRF abuse.
pub fn validate_loopback_host(raw: &str) -> Result<String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    match trimmed.as_str() {
        "127.0.0.1" => Ok("127.0.0.1".to_string()),
        "localhost" => Ok("localhost".to_string()),
        "::1" | "[::1]" => Ok("[::1]".to_string()),
        _ => bail!(
            "refusing non-loopback target host {raw:?}: Weond Gate only forwards to 127.0.0.1, localhost, or ::1"
        ),
    }
}

/// Parses a user-friendly loopback Gate target such as `localhost:5173`, `5173`,
/// `127.0.0.1:3000`, `[::1]:5173`, or `http://localhost:5173`.
pub fn parse_gate_target(raw_target: &str, host_override: Option<&str>) -> Result<GateTarget> {
    let trimmed = raw_target.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        bail!("specify a local target such as 'localhost:5173' or '3000'");
    }

    // Pure numeric port shorthand: e.g. `wec gate 5173`
    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        let port: u16 = trimmed
            .parse()
            .with_context(|| format!("invalid local port {raw_target:?}"))?;
        if port == 0 {
            bail!("local port must be between 1 and 65535");
        }
        return build_gate_target(host_override, port);
    }

    // Allow optional `http://` prefix; reject any other scheme explicitly.
    let candidate_url = if trimmed.contains("://") {
        trimmed.to_string()
    } else if let Some(rest) = trimmed.strip_prefix("::1:") {
        format!("http://[::1]:{rest}")
    } else {
        format!("http://{trimmed}")
    };

    let parsed = url::Url::parse(&candidate_url).with_context(|| {
        format!("invalid Gate target {raw_target:?} (use e.g. 'localhost:5173' or '3000')")
    })?;
    if parsed.scheme() != "http" {
        bail!(
            "unsupported scheme {:?} in Gate target {raw_target:?}: local Gate forwarding uses http:// on loopback",
            parsed.scheme()
        );
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        bail!("Gate target must not contain embedded credentials");
    }
    if parsed.query().is_some()
        || parsed.fragment().is_some()
        || (parsed.path() != "" && parsed.path() != "/")
    {
        bail!("Gate target must be a host and port only (e.g. 'localhost:5173')");
    }
    let host_str = parsed
        .host_str()
        .context("Gate target must include a loopback host and port (e.g. 'localhost:5173')")?;
    let port = parsed
        .port()
        .context("Gate target must include an explicit port (e.g. 'localhost:5173')")?;
    if port == 0 {
        bail!("local port must be between 1 and 65535");
    }

    let effective_host = match host_override.map(str::trim).filter(|s| !s.is_empty()) {
        Some(h) => h,
        None => host_str,
    };
    build_gate_target(Some(effective_host), port)
}

fn build_gate_target(host: Option<&str>, port: u16) -> Result<GateTarget> {
    match host.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(GateTarget {
            port,
            display_base: format!("http://localhost:{port}"),
            candidate_bases: vec![
                format!("http://127.0.0.1:{port}"),
                format!("http://[::1]:{port}"),
            ],
        }),
        Some(raw_host) => {
            let safe = validate_loopback_host(raw_host)?;
            let candidate_bases = if safe == "localhost" {
                vec![
                    format!("http://127.0.0.1:{port}"),
                    format!("http://[::1]:{port}"),
                ]
            } else {
                vec![format!("http://{safe}:{port}")]
            };
            Ok(GateTarget {
                port,
                display_base: format!("http://{safe}:{port}"),
                candidate_bases,
            })
        }
    }
}

fn extract_api_error(status: StatusCode, body: &[u8]) -> String {
    if status == StatusCode::UNAUTHORIZED {
        return "authentication required or session expired; run 'wec connect' first".to_string();
    }
    format_rest_error(status, body)
}

fn resolve_effective_workspace_with(
    explicit: Option<&str>,
    cfg: Option<&crate::config::CliConfig>,
) -> Option<String> {
    if let Some(ws) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(ws.to_string());
    }
    let cfg = cfg?;
    cfg.default_workspace_id
        .as_deref()
        .or(cfg.default_workspace_slug.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn resolve_effective_workspace(explicit: Option<&str>) -> Option<String> {
    let cfg = crate::config::load_cli_config().ok();
    resolve_effective_workspace_with(explicit, cfg.as_ref())
}

fn fetch_gates(ctx: &Context, workspace: Option<&str>) -> Result<GateListEnvelope> {
    let auth = ctx.resolve_auth()?;
    let mut endpoint = format!("{}/api/gates", ctx.api_base);
    if let Some(ws) = resolve_effective_workspace(workspace) {
        let encoded = utf8_percent_encode(&ws, URL_UNRESERVED_SET);
        endpoint.push_str(&format!("?workspaceId={encoded}"));
    }
    verbose_log(ctx.verbose, &format!("GET {endpoint}"));
    let client = build_client(Duration::from_secs(20))?;
    let resp = client
        .get(&endpoint)
        .bearer_auth(auth.access_token.as_str())
        .send()
        .context("failed to contact Weond API")?;
    let status = resp.status();
    let body = read_bounded_body(resp)?;
    if !status.is_success() {
        bail!("{}", extract_api_error(status, &body));
    }
    serde_json::from_slice(&body).context("failed to parse gate list response")
}

pub fn run_list(ctx: &Context, workspace: Option<&str>) -> Result<()> {
    let data = fetch_gates(ctx, workspace)?;
    if ctx.json {
        return ctx.print_json(&data);
    }
    println!(
        "Weond Gate quota ({}): {}/{} used ({} remaining) | active: {}/{}",
        sanitize_terminal_text(&data.usage.month),
        data.usage.used,
        data.usage.limit,
        data.usage.remaining,
        data.usage.active_count,
        data.usage.max_concurrent
    );
    if data.gates.is_empty() {
        println!("No gates opened yet. Run 'wec gate <port>' to expose a local server.");
        return Ok(());
    }
    println!();
    println!(
        "{:<24} {:<36} {:<8} {:<10} {:<10} EXPIRES AT",
        "GATE ID", "URL", "PORT", "STATUS", "REQUESTS"
    );
    for g in &data.gates {
        println!(
            "{:<24} {:<36} {:<8} {:<10} {:<10} {}",
            sanitize_terminal_text(&g.id),
            sanitize_terminal_text(&g.url),
            g.local_port,
            sanitize_terminal_text(&g.status),
            g.requests_count,
            sanitize_terminal_text(&g.expires_at),
        );
    }
    Ok(())
}

pub fn run_usage(ctx: &Context, workspace: Option<&str>) -> Result<()> {
    let data = fetch_gates(ctx, workspace)?;
    if ctx.json {
        return ctx.print_json(&data.usage);
    }
    let u = &data.usage;
    println!(
        "Weond Gate Usage ({} UTC)",
        sanitize_terminal_text(&u.month)
    );
    println!(
        "  Monthly gates used:    {} / {} ({} remaining)",
        u.used, u.limit, u.remaining
    );
    println!(
        "  Active concurrent:     {} / {}",
        u.active_count, u.max_concurrent
    );
    println!(
        "  Max duration per gate: {} hours",
        u.max_duration_seconds / 3600
    );
    println!(
        "  Max transfer per gate: {} MiB",
        u.max_transfer_bytes / (1024 * 1024)
    );
    println!("  All-time gates opened: {}", u.total_all_time);
    println!("  All-time requests:     {}", u.total_requests);
    println!(
        "  All-time transfer:     {}",
        format_bytes(u.total_bandwidth_bytes)
    );
    Ok(())
}

pub fn run_close(ctx: &Context, gate_id: &str) -> Result<()> {
    let clean_id = gate_id.trim();
    if clean_id.is_empty()
        || clean_id.len() > 64
        || !clean_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        bail!("invalid gate ID");
    }
    let auth = ctx.resolve_auth()?;
    let result = close_gate_remote(ctx, auth.access_token.as_str(), clean_id)?;
    if ctx.json {
        return ctx.print_json(&result);
    }
    println!(
        "Closed gate {} (requests: {}, transfer: {}).",
        sanitize_terminal_text(clean_id),
        result
            .get("requestsCount")
            .and_then(|v| v.as_i64())
            .unwrap_or(0),
        format_bytes(
            result
                .get("bandwidthBytes")
                .and_then(|v| v.as_i64())
                .unwrap_or(0)
        ),
    );
    Ok(())
}

fn close_gate_remote(
    ctx: &Context,
    access_token: &str,
    gate_id: &str,
) -> Result<serde_json::Value> {
    let encoded_id = utf8_percent_encode(gate_id, URL_UNRESERVED_SET);
    let endpoint = format!("{}/api/gates/{encoded_id}", ctx.api_base);
    verbose_log(ctx.verbose, &format!("DELETE {endpoint}"));
    let client = build_client(Duration::from_secs(15))?;
    let resp = client
        .delete(&endpoint)
        .bearer_auth(access_token)
        .send()
        .context("failed to contact Weond API")?;
    let status = resp.status();
    let body = read_bounded_body(resp)?;
    if !status.is_success() {
        bail!("{}", extract_api_error(status, &body));
    }
    serde_json::from_slice(&body).context("failed to parse gate close response")
}

pub fn run_open(
    ctx: &Context,
    raw_target: &str,
    host_override: Option<&str>,
    workspace: Option<&str>,
    ttl_seconds: Option<u64>,
) -> Result<()> {
    let target = parse_gate_target(raw_target, host_override)?;
    let port = target.port;
    let auth = ctx.resolve_auth()?;

    let mut payload = json!({ "localPort": port });
    if let Some(ws) = resolve_effective_workspace(workspace) {
        payload["workspaceId"] = json!(ws);
    }
    if let Some(ttl) = ttl_seconds {
        payload["ttlSeconds"] = json!(ttl);
    }

    let endpoint = format!("{}/api/gates", ctx.api_base);
    verbose_log(ctx.verbose, &format!("POST {endpoint}"));
    let api_client = build_client(Duration::from_secs(20))?;
    let resp = api_client
        .post(&endpoint)
        .bearer_auth(auth.access_token.as_str())
        .json(&payload)
        .send()
        .context("failed to open Weond Gate")?;
    let status = resp.status();
    let body = read_bounded_body(resp)?;
    if !status.is_success() {
        bail!("{}", extract_api_error(status, &body));
    }

    let opened: GateOpenEnvelope =
        serde_json::from_slice(&body).context("failed to parse gate open response")?;
    let _ = validate_api_base_url(&opened.connect.ingress_url)
        .context("API returned an unsafe gate ingress URL")?;
    let validated_poll_url = validate_gate_callback_url(
        &opened.connect.poll_url,
        &opened.connect.ingress_url,
        &ctx.api_base,
    )
    .context("API returned an unsafe gate poll URL")?;
    let validated_respond_url = validate_gate_callback_url(
        &opened.connect.respond_url,
        &opened.connect.ingress_url,
        &ctx.api_base,
    )
    .context("API returned an unsafe gate respond URL")?;
    let connect_token = Arc::new(Zeroizing::new(opened.connect.token));
    let gate_id = opened.gate.id.clone();
    let poll_url = validated_poll_url.to_string();
    let respond_url = validated_respond_url.to_string();
    let local_display = target.display_base.clone();
    let local_candidates = Arc::new(target.candidate_bases);

    if ctx.json {
        let safe_view = json!({
            "gate": opened.gate,
            "usage": opened.usage,
            "localTarget": local_display,
        });
        ctx.print_json(&safe_view)?;
    } else {
        println!("Weond Gate is live.");
        println!(
            "  Public URL:  {}",
            sanitize_terminal_text(&opened.gate.url)
        );
        println!("  Forwarding:  {local_display}");
        println!("               Your server sees visitors as requests to this local address.");
        println!("  Gate ID:     {}", sanitize_terminal_text(&opened.gate.id));
        println!(
            "  Expires at:  {} (hard 3-hour max)",
            sanitize_terminal_text(&opened.gate.expires_at)
        );
        println!(
            "  Monthly use: {}/{} gates used ({} remaining)",
            opened.usage.used, opened.usage.limit, opened.usage.remaining
        );
        println!();
        println!(
            "Security shield active: browser warning page, no edge caching, 500 MiB transfer cap."
        );
        println!("Press Ctrl+C to close this Gate immediately.");
    }

    let stop = Arc::new(AtomicBool::new(false));
    let (event_tx, event_rx) = mpsc::sync_channel::<GateLoopEvent>(8);
    let stop_sig = Arc::clone(&stop);
    let sig_tx = event_tx.clone();
    let _ = ctrlc::set_handler(move || {
        stop_sig.store(true, Ordering::SeqCst);
        let _ = sig_tx.try_send(GateLoopEvent::CtrlC);
    });

    let inflight = Arc::new(AtomicUsize::new(0));
    let verbose = ctx.verbose;
    let json_mode = ctx.json;
    let shared_local_client = build_local_client(Duration::from_secs(25))?;
    let shared_respond_client = build_client(Duration::from_secs(20))?;
    let batch_poll_url = build_batch_poll_url(&poll_url, 8);

    for _worker_idx in 0..GATE_POLL_WORKERS {
        let poll_stop = Arc::clone(&stop);
        let poll_inflight = Arc::clone(&inflight);
        let poll_gate_id = gate_id.clone();
        let poll_url_w = batch_poll_url.clone();
        let raw_poll_url_w = poll_url.clone();
        let respond_url_w = respond_url.clone();
        let token_w = Arc::clone(&connect_token);
        let candidates_w = Arc::clone(&local_candidates);
        let display_w = local_display.clone();
        let tx_w = event_tx.clone();
        let local_cli_w = shared_local_client.clone();
        let respond_cli_w = shared_respond_client.clone();

        thread::spawn(move || {
            let poll_client = match build_client(Duration::from_secs(35)) {
                Ok(c) => c,
                Err(err) => {
                    let _ = tx_w.try_send(GateLoopEvent::Error(err));
                    return;
                }
            };

            while !poll_stop.load(Ordering::SeqCst) {
                let poll_resp = match poll_client
                    .get(&poll_url_w)
                    .header("X-Weond-Gate-Token", token_w.as_str())
                    .send()
                {
                    Ok(r) => r,
                    Err(err) => {
                        if poll_stop.load(Ordering::SeqCst) {
                            break;
                        }
                        verbose_log(verbose, &format!("gate poll transient error: {err}"));
                        thread::sleep(Duration::from_millis(500));
                        continue;
                    }
                };

                match poll_resp.status() {
                    StatusCode::NO_CONTENT => continue,
                    StatusCode::GONE | StatusCode::UNAUTHORIZED => {
                        if !poll_stop.swap(true, Ordering::SeqCst) && !json_mode {
                            eprintln!("Weond Gate closed by server (expired or revoked).");
                        }
                        let _ = tx_w.try_send(GateLoopEvent::ServerClosed);
                        return;
                    }
                    StatusCode::OK => {
                        let raw = match read_bounded_body_limit(
                            poll_resp,
                            GATE_MAX_BODY_BYTES * 4 / 3 + 262_144,
                        ) {
                            Ok(b) => b,
                            Err(err) => {
                                verbose_log(verbose, &format!("gate poll read error: {err}"));
                                continue;
                            }
                        };
                        let batch = match parse_pending_batch(&raw) {
                            Ok(b) => b,
                            Err(err) => {
                                verbose_log(verbose, &format!("gate poll decode error: {err}"));
                                continue;
                            }
                        };

                        for pending in batch {
                            if pending.kind == "ws_open" {
                                let token_ws = Arc::clone(&token_w);
                                let respond_url_ws = respond_url_w.clone();
                                let poll_url_ws = raw_poll_url_w.clone();
                                let gate_id_ws = poll_gate_id.clone();
                                let candidates_ws = Arc::clone(&candidates_w);
                                let respond_cli_ws = respond_cli_w.clone();
                                let stop_ws = Arc::clone(&poll_stop);
                                thread::spawn(move || {
                                    handle_local_websocket(
                                        &candidates_ws,
                                        &pending,
                                        &poll_url_ws,
                                        &respond_url_ws,
                                        &gate_id_ws,
                                        token_ws.as_str(),
                                        &respond_cli_ws,
                                        &stop_ws,
                                        verbose,
                                    );
                                });
                                continue;
                            }

                            let Some(guard) = InflightGuard::acquire(
                                Arc::clone(&poll_inflight),
                                GATE_MAX_INFLIGHT_REQUESTS,
                            ) else {
                                let _ = send_gate_response_with_client(
                                    &respond_cli_w,
                                    &respond_url_w,
                                    &poll_gate_id,
                                    &pending.request_id,
                                    token_w.as_str(),
                                    &GateProxyResp {
                                        status: 503,
                                        headers: HashMap::new(),
                                        body_base64: String::new(),
                                        error: "local concurrency limit reached".to_string(),
                                    },
                                );
                                continue;
                            };

                            let token_ref = Arc::clone(&token_w);
                            let respond_url_ref = respond_url_w.clone();
                            let gate_id_ref = poll_gate_id.clone();
                            let candidates_ref = Arc::clone(&candidates_w);
                            let display_ref = display_w.clone();
                            let local_cli_ref = local_cli_w.clone();
                            let respond_cli_ref = respond_cli_w.clone();

                            thread::spawn(move || {
                                let _guard = guard;
                                let result = forward_to_local_with_client(
                                    &local_cli_ref,
                                    &candidates_ref,
                                    &pending,
                                );
                                if !json_mode {
                                    if !result.error.is_empty() {
                                        eprintln!(
                                            "  {} {} -> {} (could not reach {}; is your local server running?)",
                                            sanitize_terminal_text(&pending.method),
                                            sanitize_terminal_text(&pending.path),
                                            result.status,
                                            display_ref
                                        );
                                    } else {
                                        eprintln!(
                                            "  {} {} -> {}",
                                            sanitize_terminal_text(&pending.method),
                                            sanitize_terminal_text(&pending.path),
                                            result.status
                                        );
                                    }
                                }
                                let _ = send_gate_response_with_client(
                                    &respond_cli_ref,
                                    &respond_url_ref,
                                    &gate_id_ref,
                                    &pending.request_id,
                                    token_ref.as_str(),
                                    &result,
                                );
                            });
                        }
                    }
                    other => {
                        verbose_log(
                            verbose,
                            &format!("gate poll unexpected HTTP {}", other.as_u16()),
                        );
                        thread::sleep(Duration::from_millis(500));
                    }
                }
            }
        });
    }

    match event_rx.recv() {
        Ok(GateLoopEvent::ServerClosed) => return Ok(()),
        Ok(GateLoopEvent::Error(err)) => return Err(err),
        Ok(GateLoopEvent::CtrlC) | Err(_) => {
            stop.store(true, Ordering::SeqCst);
        }
    }

    if !json_mode {
        eprintln!(
            "\nClosing Weond Gate {}...",
            sanitize_terminal_text(&gate_id)
        );
    }
    let drain_deadline = Instant::now() + Duration::from_millis(500);
    while inflight.load(Ordering::SeqCst) > 0 && Instant::now() < drain_deadline {
        thread::sleep(Duration::from_millis(25));
    }
    let _ = close_gate_remote(ctx, auth.access_token.as_str(), &gate_id);
    if !json_mode {
        eprintln!("Weond Gate closed.");
    }
    Ok(())
}

fn collect_connection_nominated_headers<'a>(
    headers: impl Iterator<Item = (&'a str, &'a str)>,
) -> HashSet<String> {
    let mut out = HashSet::new();
    for (name, val) in headers {
        if name.eq_ignore_ascii_case("connection") {
            for token in val.split(',') {
                let clean = token.trim().to_ascii_lowercase();
                if !clean.is_empty() {
                    out.insert(clean);
                }
            }
        }
    }
    out
}

fn is_hop_by_hop_or_gate_token(lower_name: &str, connection_nominated: &HashSet<String>) -> bool {
    lower_name == "x-weond-gate-token"
        || HOP_BY_HOP_HEADERS.contains(&lower_name)
        || connection_nominated.contains(lower_name)
}

fn filter_forward_request_headers(headers: &HashMap<String, Vec<String>>) -> Vec<(String, String)> {
    let nominated = collect_connection_nominated_headers(
        headers
            .iter()
            .flat_map(|(k, vals)| vals.iter().map(move |v| (k.as_str(), v.as_str()))),
    );
    let mut out = Vec::new();
    for (name, vals) in headers {
        let lower = name.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "host" | "content-length" | "accept-encoding"
        ) || is_hop_by_hop_or_gate_token(&lower, &nominated)
        {
            continue;
        }
        for v in vals {
            out.push((name.clone(), v.clone()));
        }
    }
    out
}

fn filter_proxy_response_headers(
    headers: &reqwest::header::HeaderMap,
) -> HashMap<String, Vec<String>> {
    let nominated = collect_connection_nominated_headers(
        headers
            .iter()
            .filter_map(|(k, v)| v.to_str().ok().map(|s| (k.as_str(), s))),
    );
    let mut resp_headers: HashMap<String, Vec<String>> = HashMap::new();
    for (k, v) in headers {
        let lower = k.as_str().to_ascii_lowercase();
        if is_hop_by_hop_or_gate_token(&lower, &nominated) {
            continue;
        }
        if let Ok(val_str) = v.to_str() {
            resp_headers
                .entry(k.as_str().to_string())
                .or_default()
                .push(val_str.to_string());
        }
    }
    resp_headers
}

fn build_batch_poll_url(poll_url: &str, max: usize) -> String {
    let sep = if poll_url.contains('?') { '&' } else { '?' };
    format!("{poll_url}{sep}max={max}")
}

fn parse_pending_batch(raw: &[u8]) -> Result<Vec<GatePendingReq>> {
    let trimmed = raw.iter().copied().find(|b| !b.is_ascii_whitespace());
    if trimmed == Some(b'[') {
        serde_json::from_slice::<Vec<GatePendingReq>>(raw).context("failed to decode batch")
    } else {
        let single =
            serde_json::from_slice::<GatePendingReq>(raw).context("failed to decode request")?;
        Ok(vec![single])
    }
}

const GATE_PERMISSIONS_POLICY: &str = "camera=(), microphone=(), geolocation=(), usb=(), bluetooth=(), serial=(), hid=(), display-capture=(), payment=(), loopback-network=(), local-network=(), local-network-access=()";

fn strip_vite_loopback_hmr_fallback(body: &mut Vec<u8>) -> bool {
    let Ok(script) = std::str::from_utf8(body) else {
        return false;
    };
    const NEEDLE: &str = "const directSocketHost = ";
    let Some(start) = script.find(NEEDLE) else {
        return false;
    };
    let rest = &script[start + NEEDLE.len()..];
    let Some(semi) = rest.find(';') else {
        return false;
    };
    let value = rest[..semi].trim();
    if value == "socketHost" {
        return false;
    }
    let lower = value.to_ascii_lowercase();
    if !lower.contains("localhost") && !lower.contains("127.0.0.1") && !lower.contains("::1") {
        return false;
    }
    let mut rewritten = String::with_capacity(script.len());
    rewritten.push_str(&script[..start + NEEDLE.len()]);
    rewritten.push_str("socketHost");
    rewritten.push_str(&rest[semi..]);
    *body = rewritten.into_bytes();
    true
}

fn prepare_preview_response(
    uri: &str,
    headers: &mut HashMap<String, Vec<String>>,
    body: &mut Vec<u8>,
) {
    let (path, query) = uri.split_once('?').unwrap_or((uri, ""));
    let versioned_dep = path.contains("/node_modules/.vite/deps/")
        && url::form_urlencoded::parse(query.as_bytes()).any(|(k, v)| k == "v" && !v.is_empty());
    if versioned_dep {
        return;
    }
    let policy = headers
        .get("cache-control")
        .map(|v| v.join(",").to_ascii_lowercase())
        .unwrap_or_default();
    // Development chunks often keep the same URL across builds, even on Next.js.
    // The agent respects no-store ahead of its static-asset freshness heuristic.
    if policy.contains("immutable")
        || path.starts_with("/_next/static/")
        || path.contains("/deps/")
        || path.contains("/node_modules/.vite/")
    {
        headers.insert("cache-control".into(), vec!["private, no-store".into()]);
    }
    if (path == "/@vite/client" || path.ends_with("/@vite/client"))
        && !headers.contains_key("content-encoding")
        && strip_vite_loopback_hmr_fallback(body)
    {
        for key in ["content-length", "etag", "last-modified"] {
            headers.remove(key);
        }
        headers.insert("cache-control".into(), vec!["private, no-store".into()]);
        return;
    }
    let html = headers
        .get("content-type")
        .and_then(|values| values.first())
        .is_some_and(|v| {
            v.split(';')
                .next()
                .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("text/html"))
        });
    if html {
        headers.insert(
            "permissions-policy".into(),
            vec![GATE_PERMISSIONS_POLICY.into()],
        );
    }
    if !html
        || policy.contains("no-transform")
        || body.len() > 512 * 1024
        || [
            "content-encoding",
            "content-security-policy",
            "content-disposition",
            "content-range",
            "digest",
            "content-digest",
            "content-md5",
        ]
        .iter()
        .any(|key| headers.contains_key(*key))
    {
        return;
    }
    let Ok(doc) = std::str::from_utf8(body) else {
        return;
    };
    // Paint only an empty Vite mount. The rule stops matching as soon as
    // the app renders, and never changes the app's own color scheme.
    if !doc.contains("/@vite/client")
        || !(doc.contains(r#"id="root"></div>"#) || doc.contains(r#"id="app"></div>"#))
        || doc.to_ascii_lowercase().contains("content-security-policy")
    {
        return;
    }
    let Some(end) = doc.find("</head>") else {
        return;
    };
    const PAINT: &[u8] = b"<style>@layer gate{html:has(body > :is(#root,#app):empty:only-of-type){background-color:#0b0b0c}}</style>";
    body.splice(end..end, PAINT.iter().copied());
    for key in ["content-length", "etag", "last-modified"] {
        headers.remove(key);
    }
    headers.insert("cache-control".into(), vec!["private, no-store".into()]);
}

fn forward_to_local_with_client(
    local_client: &reqwest::blocking::Client,
    local_candidates: &[String],
    req: &GatePendingReq,
) -> GateProxyResp {
    let clean_path = if req.path.starts_with('/') {
        req.path.as_str()
    } else {
        "/"
    };
    let method = reqwest::Method::from_bytes(req.method.as_bytes()).unwrap_or(reqwest::Method::GET);

    let decoded_body = if !req.body_base64.is_empty() {
        match base64_decode(&req.body_base64) {
            Ok(bytes) => Some(bytes),
            Err(_) => {
                return GateProxyResp {
                    status: 400,
                    headers: HashMap::new(),
                    body_base64: String::new(),
                    error: "invalid base64 request body".to_string(),
                };
            }
        }
    } else {
        None
    };

    let mut last_err = String::from("no local loopback target configured");
    let mut final_resp = None;
    for (idx, local_base) in local_candidates.iter().enumerate() {
        let target_url = format!("{local_base}{clean_path}");
        let mut builder = local_client.request(method.clone(), &target_url);

        for (name, val) in filter_forward_request_headers(&req.headers) {
            if let Ok(hdr_name) = HeaderName::from_bytes(name.as_bytes())
                && let Ok(hdr_val) = HeaderValue::from_str(&val)
            {
                builder = builder.header(hdr_name, hdr_val);
            }
        }
        if let Some(ref bytes) = decoded_body {
            builder = builder.body(bytes.clone());
        }

        match builder.send() {
            Ok(r) => {
                final_resp = Some(r);
                break;
            }
            Err(err) => {
                last_err = format!("local service unreachable: {err}");
                if err.is_connect() && idx + 1 < local_candidates.len() {
                    continue;
                }
                break;
            }
        }
    }

    let Some(resp) = final_resp else {
        return GateProxyResp {
            status: 502,
            headers: HashMap::new(),
            body_base64: String::new(),
            error: last_err,
        };
    };

    let status = resp.status().as_u16();
    let mut resp_headers = filter_proxy_response_headers(resp.headers());

    let mut resp_bytes = match read_bounded_body_limit(resp, GATE_MAX_BODY_BYTES) {
        Ok(b) => b,
        Err(_) => {
            return GateProxyResp {
                status: 502,
                headers: HashMap::new(),
                body_base64: String::new(),
                error: "local response exceeded 16 MiB limit".to_string(),
            };
        }
    };

    if matches!(status, 200 | 304) && matches!(req.method.as_str(), "GET" | "HEAD") {
        prepare_preview_response(clean_path, &mut resp_headers, &mut resp_bytes);
    }

    GateProxyResp {
        status,
        headers: resp_headers,
        body_base64: if resp_bytes.is_empty() {
            String::new()
        } else {
            base64_encode(&resp_bytes)
        },
        error: String::new(),
    }
}

fn build_respond_url(respond_url: &str, gate_id: &str, request_id: &str) -> String {
    let sep = if respond_url.contains('?') { '&' } else { '?' };
    let enc_gate = utf8_percent_encode(gate_id, URL_UNRESERVED_SET);
    let enc_req = utf8_percent_encode(request_id, URL_UNRESERVED_SET);
    format!("{respond_url}{sep}gateId={enc_gate}&requestId={enc_req}")
}

fn build_ws_stream_url(base_url: &str, gate_id: &str, stream_id: &str) -> String {
    let sep = if base_url.contains('?') { '&' } else { '?' };
    let enc_gate = utf8_percent_encode(gate_id, URL_UNRESERVED_SET);
    let enc_stream = utf8_percent_encode(stream_id, URL_UNRESERVED_SET);
    format!("{base_url}{sep}gateId={enc_gate}&streamId={enc_stream}")
}

fn send_gate_response_with_client(
    client: &reqwest::blocking::Client,
    respond_url: &str,
    gate_id: &str,
    request_id: &str,
    token: &str,
    payload: &GateProxyResp,
) -> Result<()> {
    let url = build_respond_url(respond_url, gate_id, request_id);
    let _ = client
        .post(&url)
        .header("X-Weond-Gate-Token", token)
        .json(payload)
        .send()?;
    Ok(())
}

fn generate_ws_key() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut bytes = [0u8; 16];
    let mixed = nanos ^ (std::process::id() as u128).rotate_left(32);
    bytes.copy_from_slice(&mixed.to_le_bytes());
    base64_encode(&bytes)
}

fn connect_local_loopback_ws(
    local_candidates: &[String],
    path: &str,
    req_headers: &HashMap<String, Vec<String>>,
) -> Result<(BufReader<TcpStream>, Option<String>)> {
    let clean_path = if path.starts_with('/') { path } else { "/" };
    let ws_key = generate_ws_key();
    let mut last_err = anyhow::anyhow!("no loopback target");

    for base in local_candidates {
        let stripped = base.trim_start_matches("http://").trim_end_matches('/');
        let mut stream = match TcpStream::connect(stripped) {
            Ok(s) => s,
            Err(err) => {
                last_err = err.into();
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));

        let mut req_str = format!(
            "GET {clean_path} HTTP/1.1\r\nHost: {stripped}\r\nOrigin: http://{stripped}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {ws_key}\r\nSec-WebSocket-Version: 13\r\n"
        );
        for (k, vals) in req_headers {
            if k.eq_ignore_ascii_case("sec-websocket-protocol") {
                for v in vals {
                    let clean_v: String = v.chars().filter(|c| !c.is_control()).collect();
                    if !clean_v.is_empty() {
                        req_str.push_str(&format!("Sec-WebSocket-Protocol: {clean_v}\r\n"));
                    }
                }
            }
        }
        req_str.push_str("\r\n");
        if let Err(err) = stream.write_all(req_str.as_bytes()) {
            last_err = err.into();
            continue;
        }
        let _ = stream.flush();

        let mut reader = BufReader::new(stream);
        let mut status_line = String::new();
        reader.read_line(&mut status_line)?;
        if !status_line.contains(" 101 ") {
            last_err = anyhow::anyhow!("local ws rejected: {}", status_line.trim());
            continue;
        }
        let mut negotiated_proto = None;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line)?;
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                break;
            }
            if let Some((name, val)) = trimmed.split_once(':')
                && name.trim().eq_ignore_ascii_case("sec-websocket-protocol")
            {
                negotiated_proto = Some(val.trim().to_string());
            }
        }
        // Clear short handshake timeout before streaming frames
        // Vite can send its connected frame in the same packet as the upgrade.
        // Keep the handshake buffer for the entire life of the connection.
        reader
            .get_ref()
            .set_read_timeout(Some(Duration::from_secs(45)))?;
        return Ok((reader, negotiated_proto));
    }
    Err(last_err)
}

fn write_ws_frame(stream: &mut TcpStream, opcode: u8, payload: &[u8], mask: bool) -> Result<()> {
    let mut hdr = Vec::with_capacity(14 + payload.len());
    hdr.push(0x80 | (opcode & 0x0f));
    let mask_bit = if mask { 0x80 } else { 0x00 };
    let len = payload.len();
    if len <= 125 {
        hdr.push(mask_bit | (len as u8));
    } else if len <= 65535 {
        hdr.push(mask_bit | 126);
        hdr.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        hdr.push(mask_bit | 127);
        hdr.extend_from_slice(&(len as u64).to_be_bytes());
    }
    if mask {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u32)
            .unwrap_or(0x5a5a5a5a);
        let mask_key = nanos.to_be_bytes();
        hdr.extend_from_slice(&mask_key);
        for (i, &b) in payload.iter().enumerate() {
            hdr.push(b ^ mask_key[i % 4]);
        }
    } else {
        hdr.extend_from_slice(payload);
    }
    stream.write_all(&hdr)?;
    stream.flush()?;
    Ok(())
}

fn read_ws_frame(stream: &mut impl Read) -> Result<(u8, Vec<u8>)> {
    let mut msg = Vec::new();
    let mut first_opcode = 0u8;
    for frag in 0..64 {
        let mut hdr = [0u8; 2];
        stream.read_exact(&mut hdr)?;
        let fin = (hdr[0] & 0x80) != 0;
        let opcode = hdr[0] & 0x0f;
        let masked = (hdr[1] & 0x80) != 0;
        if frag == 0 {
            first_opcode = opcode;
        }
        let mut len = (hdr[1] & 0x7f) as u64;
        if len == 126 {
            let mut ext = [0u8; 2];
            stream.read_exact(&mut ext)?;
            len = u16::from_be_bytes(ext) as u64;
        } else if len == 127 {
            let mut ext = [0u8; 8];
            stream.read_exact(&mut ext)?;
            len = u64::from_be_bytes(ext);
        }
        if len > GATE_MAX_WS_FRAME_BYTES as u64
            || msg.len() + (len as usize) > GATE_MAX_WS_FRAME_BYTES
        {
            bail!("websocket frame exceeds limit");
        }
        let mut mask_key = [0u8; 4];
        if masked {
            stream.read_exact(&mut mask_key)?;
        }
        let mut payload = vec![0u8; len as usize];
        if len > 0 {
            stream.read_exact(&mut payload)?;
            if masked {
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= mask_key[i % 4];
                }
            }
        }
        if opcode >= 0x8 {
            return Ok((opcode, payload));
        }
        msg.extend_from_slice(&payload);
        if fin {
            return Ok((first_opcode, msg));
        }
    }
    bail!("too many websocket fragments")
}

#[allow(clippy::too_many_arguments)]
fn handle_local_websocket(
    local_candidates: &[String],
    req: &GatePendingReq,
    poll_url: &str,
    respond_url: &str,
    gate_id: &str,
    token: &str,
    respond_client: &reqwest::blocking::Client,
    stop: &Arc<AtomicBool>,
    verbose: bool,
) {
    let (mut read_stream, negotiated_proto) =
        match connect_local_loopback_ws(local_candidates, &req.path, &req.headers) {
            Ok(v) => v,
            Err(err) => {
                verbose_log(verbose, &format!("local ws connect failed: {err}"));
                let _ = send_gate_response_with_client(
                    respond_client,
                    respond_url,
                    gate_id,
                    &req.request_id,
                    token,
                    &GateProxyResp {
                        status: 502,
                        headers: HashMap::new(),
                        body_base64: String::new(),
                        error: "local websocket unreachable".to_string(),
                    },
                );
                return;
            }
        };

    let mut resp_headers = HashMap::new();
    if let Some(proto) = negotiated_proto {
        resp_headers.insert("Sec-WebSocket-Protocol".to_string(), vec![proto]);
    }
    if send_gate_response_with_client(
        respond_client,
        respond_url,
        gate_id,
        &req.request_id,
        token,
        &GateProxyResp {
            status: 101,
            headers: resp_headers,
            body_base64: String::new(),
            error: String::new(),
        },
    )
    .is_err()
    {
        return;
    }

    let Ok(mut write_stream) = read_stream.get_ref().try_clone() else {
        return;
    };
    let ws_closed = Arc::new(AtomicBool::new(false));
    let ws_poll_url = build_ws_stream_url(poll_url, gate_id, &req.request_id);
    let ws_send_url = build_ws_stream_url(respond_url, gate_id, &req.request_id);

    // Downstream pump: browser -> hvps-agent -> local dev server
    let stop_down = Arc::clone(stop);
    let closed_down = Arc::clone(&ws_closed);
    let tok_down = token.to_string();
    thread::spawn(move || {
        let Ok(poll_cli) = build_client(Duration::from_secs(35)) else {
            closed_down.store(true, Ordering::SeqCst);
            return;
        };
        while !stop_down.load(Ordering::SeqCst) && !closed_down.load(Ordering::SeqCst) {
            let resp = match poll_cli
                .get(&ws_poll_url)
                .header("X-Weond-Gate-Token", &tok_down)
                .send()
            {
                Ok(r) => r,
                Err(_) => {
                    thread::sleep(Duration::from_millis(250));
                    continue;
                }
            };
            match resp.status() {
                StatusCode::NO_CONTENT => continue,
                StatusCode::OK => {
                    let Ok(raw) = read_bounded_body_limit(resp, GATE_MAX_WS_FRAME_BYTES * 4 / 3)
                    else {
                        break;
                    };
                    let Ok(frames) = serde_json::from_slice::<Vec<GateWSFrame>>(&raw) else {
                        break;
                    };
                    for f in frames {
                        let payload = if f.data_base64.is_empty() {
                            Vec::new()
                        } else {
                            match base64_decode(&f.data_base64) {
                                Ok(p) => p,
                                Err(_) => break,
                            }
                        };
                        if write_ws_frame(&mut write_stream, f.opcode, &payload, true).is_err() {
                            closed_down.store(true, Ordering::SeqCst);
                            break;
                        }
                    }
                }
                _ => {
                    closed_down.store(true, Ordering::SeqCst);
                    break;
                }
            }
        }
        let _ = write_stream.shutdown(std::net::Shutdown::Both);
    });

    // Upstream pump: local dev server -> hvps-agent -> browser
    while !stop.load(Ordering::SeqCst) && !ws_closed.load(Ordering::SeqCst) {
        match read_ws_frame(&mut read_stream) {
            Ok((0x8, _)) => {
                let _ = respond_client
                    .post(&ws_send_url)
                    .header("X-Weond-Gate-Token", token)
                    .json(&vec![GateWSFrame {
                        opcode: 0x8,
                        data_base64: String::new(),
                    }])
                    .send();
                break;
            }
            Ok((0x9, payload)) => {
                let _ = write_ws_frame(read_stream.get_mut(), 0xA, &payload, true);
            }
            Ok((0xA, _)) => {}
            Ok((opcode, payload)) => {
                let frame = GateWSFrame {
                    opcode,
                    data_base64: if payload.is_empty() {
                        String::new()
                    } else {
                        base64_encode(&payload)
                    },
                };
                if respond_client
                    .post(&ws_send_url)
                    .header("X-Weond-Gate-Token", token)
                    .json(&vec![frame])
                    .send()
                    .map(|r| !r.status().is_success())
                    .unwrap_or(true)
                {
                    break;
                }
            }
            Err(err) => {
                if err.downcast_ref::<std::io::Error>().is_some_and(|e| {
                    matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    )
                }) {
                    continue;
                }
                break;
            }
        }
    }
    ws_closed.store(true, Ordering::SeqCst);
    let _ = read_stream.get_ref().shutdown(std::net::Shutdown::Both);
}

fn read_bounded_body_limit(resp: reqwest::blocking::Response, max_bytes: usize) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    resp.take((max_bytes + 1) as u64)
        .read_to_end(&mut buf)
        .context("failed to read HTTP body")?;
    if buf.len() > max_bytes {
        bail!("response body exceeded limit");
    }
    Ok(buf)
}

fn format_bytes(bytes: i64) -> String {
    let b = bytes.max(0) as f64;
    if b >= 1024.0 * 1024.0 * 1024.0 {
        format!("{:.2} GiB", b / (1024.0 * 1024.0 * 1024.0))
    } else if b >= 1024.0 * 1024.0 {
        format!("{:.2} MiB", b / (1024.0 * 1024.0))
    } else if b >= 1024.0 {
        format!("{:.1} KiB", b / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

const B64_TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64_TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(B64_TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64_TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64_TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn base64_decode(input: &str) -> Result<Vec<u8>> {
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if !clean.len().is_multiple_of(4) {
        bail!("invalid base64 length");
    }
    let mut out = Vec::with_capacity((clean.len() / 4) * 3);
    for chunk in clean.as_chunks::<4>().0 {
        let mut vals = [0u32; 4];
        let mut pad = 0usize;
        for (i, &c) in chunk.iter().enumerate() {
            if c == b'=' {
                if i < 2 {
                    bail!("invalid base64 padding");
                }
                pad += 1;
                vals[i] = 0;
            } else {
                vals[i] = match c {
                    b'A'..=b'Z' => (c - b'A') as u32,
                    b'a'..=b'z' => (c - b'a' + 26) as u32,
                    b'0'..=b'9' => (c - b'0' + 52) as u32,
                    b'+' => 62,
                    b'/' => 63,
                    _ => bail!("invalid base64 character"),
                };
            }
        }
        let triple = (vals[0] << 18) | (vals[1] << 12) | (vals[2] << 6) | vals[3];
        out.push(((triple >> 16) & 0xff) as u8);
        if pad < 2 {
            out.push(((triple >> 8) & 0xff) as u8);
        }
        if pad == 0 {
            out.push((triple & 0xff) as u8);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_first_hmr_frame_coalesced_with_upgrade() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut peer, _) = listener.accept().unwrap();
            let mut request = BufReader::new(peer.try_clone().unwrap());
            let mut line = String::new();
            while request.read_line(&mut line).unwrap() > 0 && !line.ends_with("\r\n\r\n") {}
            assert!(line.starts_with("GET /?token=dev HTTP/1.1"));
            assert!(line.contains("Sec-WebSocket-Protocol: vite-hmr"));
            peer.write_all(b"HTTP/1.1 101 Switching Protocols\r\nSec-WebSocket-Protocol: vite-hmr\r\n\r\n\x81\x14{\"type\":\"connected\"}").unwrap();
        });
        let headers = HashMap::from([("Sec-WebSocket-Protocol".into(), vec!["vite-hmr".into()])]);
        let (mut stream, protocol) =
            connect_local_loopback_ws(&[base], "/?token=dev", &headers).unwrap();
        assert_eq!(protocol.as_deref(), Some("vite-hmr"));
        assert_eq!(
            read_ws_frame(&mut stream).unwrap(),
            (1, br#"{"type":"connected"}"#.to_vec())
        );
        server.join().unwrap();
    }

    #[test]
    fn keeps_versioned_dependencies_but_refreshes_dev_builds() {
        let mut headers = HashMap::new();
        let mut body = Vec::new();
        prepare_preview_response(
            "/node_modules/.vite/deps/react.js?v=abc",
            &mut headers,
            &mut body,
        );
        assert!(headers.is_empty());
        prepare_preview_response("/_next/static/chunks/app.js", &mut headers, &mut body);
        assert_eq!(headers["cache-control"], ["private, no-store"]);
        let index = br#"<head><script src="/@vite/client"></script></head><body><div id="root"></div></body>"#;
        headers.insert(
            "content-type".into(),
            vec!["text/html; charset=utf-8".into()],
        );
        headers.insert("etag".into(), vec!["old".into()]);
        headers.insert(
            "content-security-policy".into(),
            vec!["style-src 'self'".into()],
        );
        body = index.to_vec();
        prepare_preview_response("/", &mut headers, &mut body);
        assert_eq!(body, index);
        headers.remove("content-security-policy");
        prepare_preview_response("/", &mut headers, &mut body);
        assert!(!headers.contains_key("etag"));
        assert!(String::from_utf8(body).unwrap().contains(":empty"));
        assert!(headers["permissions-policy"][0].contains("loopback-network=()"));
        assert!(headers["permissions-policy"][0].contains("local-network=()"));

        let mut vite_headers = HashMap::new();
        vite_headers.insert("etag".into(), vec!["\"v1\"".into()]);
        let mut vite_body = br#"const socketHost = "example.weond.app:/";
const directSocketHost = "localhost:5173/";
console.log(directSocketHost);"#
            .to_vec();
        prepare_preview_response("/@vite/client", &mut vite_headers, &mut vite_body);
        let rewritten = String::from_utf8(vite_body).unwrap();
        assert!(rewritten.contains("const directSocketHost = socketHost;"));
        assert!(!rewritten.contains("localhost:5173"));
        assert!(!vite_headers.contains_key("etag"));
    }

    #[test]
    fn enforces_loopback_only_hosts() {
        assert_eq!(validate_loopback_host("127.0.0.1").unwrap(), "127.0.0.1");
        assert_eq!(validate_loopback_host("localhost").unwrap(), "localhost");
        assert_eq!(validate_loopback_host("::1").unwrap(), "[::1]");
        assert_eq!(validate_loopback_host("[::1]").unwrap(), "[::1]");
        assert!(validate_loopback_host("0.0.0.0").is_err());
        assert!(validate_loopback_host("192.168.1.10").is_err());
        assert!(validate_loopback_host("169.254.169.254").is_err());
        assert!(validate_loopback_host("example.com").is_err());
    }

    #[test]
    fn parses_direct_localhost_and_port_targets_with_dual_stack_fallback() {
        let t1 = parse_gate_target("localhost:5173", None).unwrap();
        assert_eq!(t1.port, 5173);
        assert_eq!(t1.display_base, "http://localhost:5173");
        assert_eq!(
            t1.candidate_bases,
            vec!["http://127.0.0.1:5173", "http://[::1]:5173"]
        );

        let t2 = parse_gate_target("5173", None).unwrap();
        assert_eq!(t2.port, 5173);
        assert_eq!(
            t2.candidate_bases,
            vec!["http://127.0.0.1:5173", "http://[::1]:5173"]
        );

        let t3 = parse_gate_target("http://localhost:3000/", None).unwrap();
        assert_eq!(t3.port, 3000);

        let t4 = parse_gate_target("[::1]:8080", None).unwrap();
        assert_eq!(t4.port, 8080);
        assert_eq!(t4.candidate_bases, vec!["http://[::1]:8080"]);

        let t5 = parse_gate_target("127.0.0.1:4000", None).unwrap();
        assert_eq!(t5.port, 4000);
        assert_eq!(t5.candidate_bases, vec!["http://127.0.0.1:4000"]);

        // Non-loopback or malformed targets MUST be rejected.
        assert!(parse_gate_target("192.168.1.5:5173", None).is_err());
        assert!(parse_gate_target("example.com:80", None).is_err());
        assert!(parse_gate_target("https://localhost:5173", None).is_err());
        assert!(parse_gate_target("localhost:5173/admin", None).is_err());
        assert!(parse_gate_target("localhost", None).is_err());
        assert!(parse_gate_target("0", None).is_err());
    }

    #[test]
    fn base64_roundtrips_binary_and_utf8() {
        for sample in [
            b"".as_slice(),
            b"a",
            b"ab",
            b"abc",
            b"hello weond gate!\x00\xff\x80",
        ] {
            let encoded = base64_encode(sample);
            let decoded = base64_decode(&encoded).unwrap();
            assert_eq!(decoded, sample);
        }
    }

    #[test]
    fn inflight_guard_decrements_on_panic_and_enforces_cap() {
        let counter = Arc::new(AtomicUsize::new(0));
        let g1 = InflightGuard::acquire(Arc::clone(&counter), 2).unwrap();
        let g2 = InflightGuard::acquire(Arc::clone(&counter), 2).unwrap();
        assert_eq!(counter.load(Ordering::SeqCst), 2);
        assert!(InflightGuard::acquire(Arc::clone(&counter), 2).is_none());

        drop(g1);
        assert_eq!(counter.load(Ordering::SeqCst), 1);

        let panic_counter = Arc::clone(&counter);
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _g = InflightGuard::acquire(panic_counter, 2).unwrap();
            panic!("simulated worker panic");
        }));
        assert!(res.is_err());
        assert_eq!(counter.load(Ordering::SeqCst), 1);

        drop(g2);
        assert_eq!(counter.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn strips_gate_token_and_hop_by_hop_headers_both_directions() {
        let mut req_headers = HashMap::new();
        req_headers.insert("X-Weond-Gate-Token".into(), vec!["secret_tok".into()]);
        req_headers.insert("Connection".into(), vec!["keep-alive, x-custom-hop".into()]);
        req_headers.insert("X-Custom-Hop".into(), vec!["drop-me".into()]);
        req_headers.insert("Keep-Alive".into(), vec!["timeout=5".into()]);
        req_headers.insert("Proxy-Authenticate".into(), vec!["Basic".into()]);
        req_headers.insert("Proxy-Authorization".into(), vec!["secret".into()]);
        req_headers.insert("TE".into(), vec!["trailers".into()]);
        req_headers.insert("Trailers".into(), vec!["X-Checksum".into()]);
        req_headers.insert("Transfer-Encoding".into(), vec!["chunked".into()]);
        req_headers.insert("Upgrade".into(), vec!["websocket".into()]);
        req_headers.insert("Host".into(), vec!["public.weond.app".into()]);
        req_headers.insert("X-Forwarded-For".into(), vec!["1.2.3.4".into()]);
        req_headers.insert("Accept".into(), vec!["application/json".into()]);

        let filtered_req = filter_forward_request_headers(&req_headers);
        assert_eq!(filtered_req.len(), 2);
        let req_keys: HashSet<String> = filtered_req
            .iter()
            .map(|(k, _)| k.to_ascii_lowercase())
            .collect();
        assert!(req_keys.contains("x-forwarded-for"));
        assert!(req_keys.contains("accept"));
        assert!(!req_keys.contains("x-weond-gate-token"));
        assert!(!req_keys.contains("x-custom-hop"));

        let mut resp_map = reqwest::header::HeaderMap::new();
        resp_map.insert("x-weond-gate-token", "leak".parse().unwrap());
        resp_map.insert("connection", "x-resp-hop, upgrade".parse().unwrap());
        resp_map.insert("x-resp-hop", "drop".parse().unwrap());
        resp_map.insert("keep-alive", "timeout=5".parse().unwrap());
        resp_map.insert("proxy-authenticate", "Basic".parse().unwrap());
        resp_map.insert("proxy-authorization", "secret".parse().unwrap());
        resp_map.insert("te", "trailers".parse().unwrap());
        resp_map.insert("trailers", "X-Sig".parse().unwrap());
        resp_map.insert("transfer-encoding", "chunked".parse().unwrap());
        resp_map.insert("upgrade", "h2c".parse().unwrap());
        resp_map.insert("content-type", "application/json".parse().unwrap());
        resp_map.insert("x-app-version", "1.0".parse().unwrap());

        let filtered_resp = filter_proxy_response_headers(&resp_map);
        assert_eq!(filtered_resp.len(), 2);
        assert!(filtered_resp.contains_key("content-type"));
        assert!(filtered_resp.contains_key("x-app-version"));
        assert!(!filtered_resp.contains_key("x-weond-gate-token"));
        assert!(!filtered_resp.contains_key("x-resp-hop"));
        assert!(!filtered_resp.contains_key("connection"));
    }

    #[test]
    fn build_respond_url_percent_encodes_query_params() {
        assert_eq!(
            build_respond_url("https://gate.weond.app/respond", "gate_e2e_1", "req_1"),
            "https://gate.weond.app/respond?gateId=gate_e2e_1&requestId=req_1"
        );
        assert_eq!(
            build_respond_url(
                "https://gate.weond.app/respond?v=1",
                "g&admin=true",
                "r/1 2#x"
            ),
            "https://gate.weond.app/respond?v=1&gateId=g%26admin%3Dtrue&requestId=r%2F1%202%23x"
        );
    }

    #[test]
    fn resolves_effective_workspace_from_explicit_or_cli_config() {
        let cfg = crate::config::CliConfig {
            default_workspace_id: Some("ws-default-1".into()),
            default_workspace_slug: Some("acme".into()),
        };
        assert_eq!(
            resolve_effective_workspace_with(Some(" ws-explicit "), Some(&cfg)).as_deref(),
            Some("ws-explicit")
        );
        assert_eq!(
            resolve_effective_workspace_with(None, Some(&cfg)).as_deref(),
            Some("ws-default-1")
        );
        let slug_only = crate::config::CliConfig {
            default_workspace_id: None,
            default_workspace_slug: Some("acme".into()),
        };
        assert_eq!(
            resolve_effective_workspace_with(None, Some(&slug_only)).as_deref(),
            Some("acme")
        );
        assert_eq!(resolve_effective_workspace_with(None, None), None);
    }

    #[test]
    fn validates_gate_callback_urls_before_sending_token() {
        assert!(
            validate_gate_callback_url(
                "https://gate.weond.app/poll",
                "https://gate.weond.app",
                "https://api.weond.com"
            )
            .is_ok()
        );
        assert!(
            validate_gate_callback_url(
                "https://evil.example.com/steal",
                "https://gate.weond.app",
                "https://api.weond.com"
            )
            .is_err()
        );
        assert!(
            validate_gate_callback_url(
                "http://gate.weond.app/poll",
                "https://gate.weond.app",
                "https://api.weond.com"
            )
            .is_err()
        );
    }

    #[test]
    fn parses_single_and_batch_gate_polls_and_roundtrips_ws_frames() {
        let single = br#"{"requestId":"r1","method":"GET","path":"/","headers":{}}"#;
        let parsed_single = parse_pending_batch(single).unwrap();
        assert_eq!(parsed_single.len(), 1);
        assert_eq!(parsed_single[0].request_id, "r1");

        let batch = br#"[{"requestId":"r1","method":"GET","path":"/a"},{"requestId":"r2","kind":"ws_open","method":"GET","path":"/__vite_hmr"}]"#;
        let parsed_batch = parse_pending_batch(batch).unwrap();
        assert_eq!(parsed_batch.len(), 2);
        assert_eq!(parsed_batch[1].kind, "ws_open");

        // Round-trip masked WebSocket frame over local TCP listener
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            let (mut srv, _) = listener.accept().unwrap();
            let (op, data) = read_ws_frame(&mut srv).unwrap();
            assert_eq!(op, 0x1);
            assert_eq!(data, b"{\"type\":\"update\"}");
            write_ws_frame(&mut srv, 0x1, b"{\"type\":\"connected\"}", false).unwrap();
        });
        let mut cli = TcpStream::connect(addr).unwrap();
        write_ws_frame(&mut cli, 0x1, b"{\"type\":\"update\"}", true).unwrap();
        let (op, data) = read_ws_frame(&mut cli).unwrap();
        assert_eq!(op, 0x1);
        assert_eq!(data, b"{\"type\":\"connected\"}");
        handle.join().unwrap();
    }
}
