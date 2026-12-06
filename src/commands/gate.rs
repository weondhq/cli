use crate::commands::Context;
use crate::http::{build_client, read_bounded_body, validate_api_base_url, verbose_log};
use crate::sanitize::sanitize_terminal_text;
use anyhow::{Context as _, Result, bail};
use reqwest::StatusCode;
use reqwest::header::{HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;
use zeroize::Zeroizing;

const GATE_MAX_BODY_BYTES: usize = 16 * 1024 * 1024; // 16 MiB
const GATE_MAX_INFLIGHT_REQUESTS: usize = 16;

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
    method: String,
    path: String,
    #[serde(default)]
    headers: HashMap<String, Vec<String>>,
    #[serde(default)]
    body_base64: String,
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

fn extract_api_error(status: StatusCode, body: &[u8]) -> String {
    if status == StatusCode::UNAUTHORIZED {
        return "authentication required or session expired; run 'weonc connect' first".to_string();
    }
    if let Ok(parsed) = serde_json::from_slice::<serde_json::Value>(body) {
        if let Some(msg) = parsed
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(|m| m.as_str())
        {
            return sanitize_terminal_text(msg);
        }
        if let Some(msg) = parsed.get("error").and_then(|e| e.as_str()) {
            return sanitize_terminal_text(msg);
        }
    }
    format!("request failed (HTTP {})", status.as_u16())
}

fn fetch_gates(ctx: &Context, workspace: Option<&str>) -> Result<GateListEnvelope> {
    let auth = ctx.resolve_auth()?;
    let mut endpoint = format!("{}/api/gates", ctx.api_base);
    if let Some(ws) = workspace.map(str::trim).filter(|s| !s.is_empty()) {
        let encoded = percent_encoding::utf8_percent_encode(ws, percent_encoding::NON_ALPHANUMERIC);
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
        println!("No gates opened yet. Run 'weonc gate <port>' to expose a local server.");
        return Ok(());
    }
    println!();
    println!(
        "{:<24} {:<36} {:<8} {:<10} {:<10} {}",
        "GATE ID", "URL", "PORT", "STATUS", "REQUESTS", "EXPIRES AT"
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
    println!("Weond Gate Usage ({} UTC)", sanitize_terminal_text(&u.month));
    println!("  Monthly gates used:    {} / {} ({} remaining)", u.used, u.limit, u.remaining);
    println!("  Active concurrent:     {} / {}", u.active_count, u.max_concurrent);
    println!("  Max duration per gate: {} hours", u.max_duration_seconds / 3600);
    println!("  Max transfer per gate: {} MiB", u.max_transfer_bytes / (1024 * 1024));
    println!("  All-time gates opened: {}", u.total_all_time);
    println!("  All-time requests:     {}", u.total_requests);
    println!("  All-time transfer:     {}", format_bytes(u.total_bandwidth_bytes));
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
        result.get("requestsCount").and_then(|v| v.as_i64()).unwrap_or(0),
        format_bytes(result.get("bandwidthBytes").and_then(|v| v.as_i64()).unwrap_or(0)),
    );
    Ok(())
}

fn close_gate_remote(ctx: &Context, access_token: &str, gate_id: &str) -> Result<serde_json::Value> {
    let endpoint = format!("{}/api/gates/{gate_id}", ctx.api_base);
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
    port: u16,
    host: &str,
    workspace: Option<&str>,
    ttl_seconds: Option<u64>,
) -> Result<()> {
    let safe_host = validate_loopback_host(host)?;
    let auth = ctx.resolve_auth()?;

    let mut payload = json!({ "localPort": port });
    if let Some(ws) = workspace.map(str::trim).filter(|s| !s.is_empty()) {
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
    let connect_token = Arc::new(Zeroizing::new(opened.connect.token));
    let gate_id = opened.gate.id.clone();
    let poll_url = opened.connect.poll_url.clone();
    let respond_url = opened.connect.respond_url.clone();
    let local_base = format!("http://{safe_host}:{port}");

    if ctx.json {
        let safe_view = json!({
            "gate": opened.gate,
            "usage": opened.usage,
            "localTarget": local_base,
        });
        ctx.print_json(&safe_view)?;
    } else {
        println!("Weond Gate is live!");
        println!("  Public URL:  {}", sanitize_terminal_text(&opened.gate.url));
        println!("  Forwarding:  {local_base}");
        println!("  Gate ID:     {}", sanitize_terminal_text(&opened.gate.id));
        println!("  Expires at:  {} (hard 3-hour max)", sanitize_terminal_text(&opened.gate.expires_at));
        println!(
            "  Monthly use: {}/{} gates used ({} remaining)",
            opened.usage.used, opened.usage.limit, opened.usage.remaining
        );
        println!();
        println!("Security shield active: browser warning page, no edge caching, 500 MiB transfer cap.");
        println!("Press Ctrl+C to close this Gate immediately.");
    }

    let stop = Arc::new(AtomicBool::new(false));
    let stop_sig = Arc::clone(&stop);
    let _ = ctrlc::set_handler(move || {
        stop_sig.store(true, Ordering::SeqCst);
    });

    let poll_client = build_client(Duration::from_secs(35))?;
    let inflight = Arc::new(AtomicUsize::new(0));
    let verbose = ctx.verbose;
    let json_mode = ctx.json;

    while !stop.load(Ordering::SeqCst) {
        let poll_resp = match poll_client
            .get(&poll_url)
            .header("X-Weond-Gate-Token", connect_token.as_str())
            .send()
        {
            Ok(r) => r,
            Err(err) => {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                verbose_log(verbose, &format!("gate poll transient error: {err}"));
                thread::sleep(Duration::from_secs(1));
                continue;
            }
        };

        match poll_resp.status() {
            StatusCode::NO_CONTENT => continue,
            StatusCode::GONE | StatusCode::UNAUTHORIZED => {
                if !json_mode {
                    eprintln!("Weond Gate closed by server (expired or revoked).");
                }
                return Ok(());
            }
            StatusCode::OK => {
                let raw = match read_bounded_body_limit(poll_resp, GATE_MAX_BODY_BYTES * 4 / 3 + 262_144) {
                    Ok(b) => b,
                    Err(err) => {
                        verbose_log(verbose, &format!("gate poll read error: {err}"));
                        continue;
                    }
                };
                let pending: GatePendingReq = match serde_json::from_slice(&raw) {
                    Ok(p) => p,
                    Err(err) => {
                        verbose_log(verbose, &format!("gate poll decode error: {err}"));
                        continue;
                    }
                };

                if inflight.fetch_add(1, Ordering::SeqCst) >= GATE_MAX_INFLIGHT_REQUESTS {
                    inflight.fetch_sub(1, Ordering::SeqCst);
                    let _ = send_gate_response(
                        &respond_url,
                        &gate_id,
                        &pending.request_id,
                        connect_token.as_str(),
                        &GateProxyResp {
                            status: 503,
                            headers: HashMap::new(),
                            body_base64: String::new(),
                            error: "local concurrency limit reached".to_string(),
                        },
                    );
                    continue;
                }

                let inflight_ref = Arc::clone(&inflight);
                let token_ref = Arc::clone(&connect_token);
                let respond_url_ref = respond_url.clone();
                let gate_id_ref = gate_id.clone();
                let local_base_ref = local_base.clone();

                thread::spawn(move || {
                    let result = forward_to_local(&local_base_ref, &pending);
                    if !json_mode {
                        eprintln!(
                            "  {} {} -> {}",
                            sanitize_terminal_text(&pending.method),
                            sanitize_terminal_text(&pending.path),
                            result.status
                        );
                    }
                    let _ = send_gate_response(
                        &respond_url_ref,
                        &gate_id_ref,
                        &pending.request_id,
                        token_ref.as_str(),
                        &result,
                    );
                    inflight_ref.fetch_sub(1, Ordering::SeqCst);
                });
            }
            other => {
                verbose_log(verbose, &format!("gate poll unexpected HTTP {}", other.as_u16()));
                thread::sleep(Duration::from_secs(1));
            }
        }
    }

    if !json_mode {
        eprintln!("\nClosing Weond Gate {}...", sanitize_terminal_text(&gate_id));
    }
    let _ = close_gate_remote(ctx, auth.access_token.as_str(), &gate_id);
    if !json_mode {
        eprintln!("Weond Gate closed.");
    }
    Ok(())
}

fn forward_to_local(local_base: &str, req: &GatePendingReq) -> GateProxyResp {
    let local_client = match build_client(Duration::from_secs(25)) {
        Ok(c) => c,
        Err(_) => {
            return GateProxyResp {
                status: 502,
                headers: HashMap::new(),
                body_base64: String::new(),
                error: "failed to initialize local HTTP client".to_string(),
            };
        }
    };

    let clean_path = if req.path.starts_with('/') {
        req.path.as_str()
    } else {
        "/"
    };
    let target_url = format!("{local_base}{clean_path}");
    let method = reqwest::Method::from_bytes(req.method.as_bytes()).unwrap_or(reqwest::Method::GET);
    let mut builder = local_client.request(method, &target_url);

    for (name, vals) in &req.headers {
        let lower = name.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "host" | "connection" | "content-length" | "transfer-encoding" | "accept-encoding"
        ) {
            continue;
        }
        if let Ok(hdr_name) = HeaderName::from_bytes(name.as_bytes()) {
            for v in vals {
                if let Ok(hdr_val) = HeaderValue::from_str(v) {
                    builder = builder.header(hdr_name.clone(), hdr_val);
                }
            }
        }
    }

    if !req.body_base64.is_empty() {
        match base64_decode(&req.body_base64) {
            Ok(bytes) => {
                builder = builder.body(bytes);
            }
            Err(_) => {
                return GateProxyResp {
                    status: 400,
                    headers: HashMap::new(),
                    body_base64: String::new(),
                    error: "invalid base64 request body".to_string(),
                };
            }
        }
    }

    let resp = match builder.send() {
        Ok(r) => r,
        Err(err) => {
            return GateProxyResp {
                status: 502,
                headers: HashMap::new(),
                body_base64: String::new(),
                error: format!("local service unreachable: {err}"),
            };
        }
    };

    let status = resp.status().as_u16();
    let mut resp_headers: HashMap<String, Vec<String>> = HashMap::new();
    for (k, v) in resp.headers() {
        if let Ok(val_str) = v.to_str() {
            resp_headers
                .entry(k.as_str().to_string())
                .or_default()
                .push(val_str.to_string());
        }
    }

    let resp_bytes = match read_bounded_body_limit(resp, GATE_MAX_BODY_BYTES) {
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

fn send_gate_response(
    respond_url: &str,
    gate_id: &str,
    request_id: &str,
    token: &str,
    payload: &GateProxyResp,
) -> Result<()> {
    let client = build_client(Duration::from_secs(20))?;
    let sep = if respond_url.contains('?') { '&' } else { '?' };
    let url = format!("{respond_url}{sep}gateId={gate_id}&requestId={request_id}");
    let _ = client
        .post(&url)
        .header("X-Weond-Gate-Token", token)
        .json(payload)
        .send()?;
    Ok(())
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
    let clean: Vec<u8> = input
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if clean.len() % 4 != 0 {
        bail!("invalid base64 length");
    }
    let mut out = Vec::with_capacity((clean.len() / 4) * 3);
    for chunk in clean.chunks_exact(4) {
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
    fn base64_roundtrips_binary_and_utf8() {
        for sample in [b"".as_slice(), b"a", b"ab", b"abc", b"hello weond gate!\x00\xff\x80"] {
            let encoded = base64_encode(sample);
            let decoded = base64_decode(&encoded).unwrap();
            assert_eq!(decoded, sample);
        }
    }
}
