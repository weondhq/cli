use crate::cli::EnvTarget;
use crate::commands::env::{
    fetch_project_env_vars, load_dotenv_file_if_present, secret_note, zeroize_env_map,
};
use crate::commands::gate::{GateTarget, parse_gate_target};
use crate::commands::{Context, resolve_project};
use crate::http::{build_local_client, verbose_log};
use crate::sanitize::sanitize_terminal_text;
use anyhow::{Context as _, Result, bail};
use reqwest::header::{HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

const MAX_WEOND_JSON_BYTES: usize = 1024 * 1024; // 1 MiB
const MAX_PROXY_HEADER_BYTES: usize = 64 * 1024; // 64 KiB
const MAX_PROXY_BODY_BYTES: usize = 16 * 1024 * 1024; // 16 MiB
const MAX_PROXY_INFLIGHT: usize = 64;
const PROXY_READ_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_PROXY_REQUEST_TIME: Duration = Duration::from_secs(60);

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

pub struct DevOptions<'a> {
    pub project_slug: Option<&'a str>,
    pub environment: EnvTarget,
    pub port: u16,
    pub upstream: Option<&'a str>,
    pub command: Option<&'a str>,
    pub no_pull: bool,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WeondDevConfig {
    #[serde(default)]
    pub base_path: Option<String>,
    #[serde(default)]
    pub dev_command: Option<String>,
    #[serde(default)]
    pub redirects: Vec<RedirectRule>,
    #[serde(default)]
    pub rewrites: Vec<RewriteRule>,
    #[serde(default)]
    pub headers: Vec<HeaderRule>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RedirectRule {
    pub source: String,
    pub destination: String,
    #[serde(default)]
    pub permanent: Option<bool>,
    #[serde(default)]
    pub status_code: Option<u16>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RewriteRule {
    pub source: String,
    pub destination: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HeaderRule {
    pub source: String,
    #[serde(default)]
    pub headers: HeadersSpec,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum HeadersSpec {
    List(Vec<HeaderEntry>),
    Map(BTreeMap<String, String>),
}

impl Default for HeadersSpec {
    fn default() -> Self {
        Self::List(Vec::new())
    }
}

impl HeadersSpec {
    fn to_pairs(&self) -> Vec<(String, String)> {
        match self {
            Self::List(entries) => entries
                .iter()
                .map(|e| (e.key.clone(), e.value.clone()))
                .collect(),
            Self::Map(map) => map.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HeaderEntry {
    pub key: String,
    pub value: String,
}

#[derive(Debug, Clone, Default)]
pub struct NormalizedDevConfig {
    pub base_path: Option<String>,
    pub redirects: Vec<RedirectRule>,
    pub rewrites: Vec<RewriteRule>,
    pub headers: Vec<HeaderRule>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteDecision {
    OutsideBasePath {
        base_path: String,
    },
    Redirect {
        status: u16,
        location: String,
        headers: Vec<(String, String)>,
    },
    Proxy {
        upstream_target: String,
        headers: Vec<(String, String)>,
    },
}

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

pub fn load_weond_json_if_present(path: &Path) -> Result<WeondDevConfig> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                bail!("refusing symlinked config file at {}", path.display());
            }
            if !meta.file_type().is_file() {
                bail!("refusing non-regular config file at {}", path.display());
            }
            if meta.len() > MAX_WEOND_JSON_BYTES as u64 {
                bail!(
                    "config file at {} exceeds maximum allowed size ({MAX_WEOND_JSON_BYTES} bytes)",
                    path.display()
                );
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(WeondDevConfig::default());
        }
        Err(err) => {
            return Err(err).with_context(|| format!("failed to inspect {}", path.display()));
        }
    }

    let file =
        fs::File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    let mut raw = Vec::new();
    file.take((MAX_WEOND_JSON_BYTES + 1) as u64)
        .read_to_end(&mut raw)
        .with_context(|| format!("failed to read {}", path.display()))?;
    if raw.len() > MAX_WEOND_JSON_BYTES {
        bail!(
            "config file at {} exceeds maximum allowed size ({MAX_WEOND_JSON_BYTES} bytes)",
            path.display()
        );
    }
    let cfg: WeondDevConfig = serde_json::from_slice(&raw)
        .with_context(|| format!("failed to parse {}", path.display()))?;
    Ok(cfg)
}

pub fn normalize_base_path(raw: Option<&str>) -> Result<Option<String>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "/" {
        return Ok(None);
    }
    if trimmed.contains('?')
        || trimmed.contains('#')
        || trimmed.contains("..")
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        bail!("invalid basePath '{}'", sanitize_terminal_text(trimmed));
    }
    let with_leading = if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("/{trimmed}")
    };
    let clean = with_leading.trim_end_matches('/').to_string();
    if clean.is_empty() {
        Ok(None)
    } else {
        Ok(Some(clean))
    }
}

pub fn apply_base_path(base_path: Option<&str>, path: &str) -> Option<String> {
    let Some(bp) = base_path else {
        return Some(path.to_string());
    };
    if path == bp {
        return Some("/".to_string());
    }
    if path.starts_with(bp) && path.as_bytes().get(bp.len()) == Some(&b'/') {
        return Some(path[bp.len()..].to_string());
    }
    None
}

pub fn rewrite_location_for_base_path(base_path: Option<&str>, location: &str) -> String {
    let Some(bp) = base_path else {
        return location.to_string();
    };
    if !location.starts_with('/') || location.starts_with("//") {
        return location.to_string();
    }
    if location == bp || location.starts_with(&format!("{bp}/")) {
        return location.to_string();
    }
    if location == "/" {
        bp.to_string()
    } else {
        format!("{bp}{location}")
    }
}

fn split_segments(path: &str) -> Vec<&str> {
    let trimmed = path.trim_start_matches('/');
    if trimmed.is_empty() {
        Vec::new()
    } else {
        trimmed.split('/').collect()
    }
}

pub fn match_route_pattern(pattern: &str, path: &str) -> Option<Vec<(String, String)>> {
    let pat = pattern.trim();
    if !pat.starts_with('/') {
        return None;
    }
    let pat_segs = split_segments(pat);
    let path_segs = split_segments(path);

    let mut captures = Vec::new();
    let mut i = 0usize;
    while i < pat_segs.len() {
        let pseg = pat_segs[i];
        if pseg == "*" || pseg == "(.*)" {
            let rest = if i < path_segs.len() {
                path_segs[i..].join("/")
            } else {
                String::new()
            };
            captures.push(("*".to_string(), rest));
            return Some(captures);
        }
        if let Some(inner) = pseg.strip_prefix(':').and_then(|s| s.strip_suffix('*'))
            && !inner.is_empty()
        {
            let rest = if i < path_segs.len() {
                path_segs[i..].join("/")
            } else {
                String::new()
            };
            captures.push((format!("{inner}*"), rest.clone()));
            captures.push((inner.to_string(), rest));
            return Some(captures);
        }
        let actual = path_segs.get(i)?;
        if let Some(param_name) = pseg.strip_prefix(':')
            && !param_name.is_empty()
        {
            if actual.is_empty() {
                return None;
            }
            captures.push((param_name.to_string(), (*actual).to_string()));
        } else if pseg != *actual {
            return None;
        }
        i += 1;
    }

    if path_segs.len() == pat_segs.len() {
        Some(captures)
    } else {
        None
    }
}

fn sanitize_header_token(raw: &str) -> String {
    raw.chars()
        .filter(|c| !matches!(c, '\r' | '\n' | '\0'))
        .collect()
}

fn apply_captures(destination: &str, captures: &[(String, String)]) -> String {
    let mut sorted: Vec<(String, &str)> = captures
        .iter()
        .map(|(key, val)| match key.as_str() {
            "*" => (key.clone(), val.as_str()),
            _ => (format!(":{key}"), val.as_str()),
        })
        .collect();
    sorted.sort_by_key(|a| std::cmp::Reverse(a.0.len()));
    let had_empty_wildcard = captures
        .iter()
        .any(|(key, val)| key.ends_with('*') && val.is_empty());

    // One pass over the template, so that text from the address is never read as a placeholder.
    let mut result = String::with_capacity(destination.len());
    let mut rest = destination;
    while let Some(first) = rest.chars().next() {
        if let Some((token, val)) = sorted.iter().find(|(token, _)| rest.starts_with(token)) {
            result.push_str(val);
            rest = &rest[token.len()..];
        } else {
            result.push(first);
            rest = &rest[first.len_utf8()..];
        }
    }

    let (raw_path, raw_query) = match result.split_once('?') {
        Some((p, q)) => (p.to_string(), Some(q.to_string())),
        None => (result, None),
    };

    let normalized_path = if let Some((scheme, rest)) = raw_path.split_once("://") {
        let collapsed = collapse_double_slashes(rest);
        format!("{scheme}://{collapsed}")
    } else {
        let mut collapsed = collapse_double_slashes(&raw_path);
        if had_empty_wildcard && collapsed.len() > 1 && collapsed.ends_with('/') {
            collapsed.pop();
        }
        collapsed
    };

    match raw_query {
        Some(q) => format!("{normalized_path}?{q}"),
        None => normalized_path,
    }
}

fn collapse_double_slashes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_slash = false;
    for ch in input.chars() {
        if ch == '/' {
            if !prev_slash {
                out.push(ch);
            }
            prev_slash = true;
        } else {
            prev_slash = false;
            out.push(ch);
        }
    }
    out
}

fn append_query(target: &str, original_query: Option<&str>) -> String {
    let Some(q) = original_query.filter(|s| !s.is_empty()) else {
        return target.to_string();
    };
    if target.contains('?') {
        if target.ends_with('?') || target.ends_with('&') {
            format!("{target}{q}")
        } else {
            format!("{target}&{q}")
        }
    } else {
        format!("{target}?{q}")
    }
}

fn collect_matching_headers(rules: &[HeaderRule], path: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for rule in rules {
        if match_route_pattern(&rule.source, path).is_some() {
            for (k, v) in rule.headers.to_pairs() {
                let clean_k = sanitize_header_token(k.trim());
                let clean_v = sanitize_header_token(v.trim());
                if !clean_k.is_empty() && HeaderName::from_bytes(clean_k.as_bytes()).is_ok() {
                    out.push((clean_k, clean_v));
                }
            }
        }
    }
    out
}

pub fn normalize_dev_config(
    raw: &WeondDevConfig,
    project_base_path: Option<&str>,
) -> Result<NormalizedDevConfig> {
    let base_path = match normalize_base_path(raw.base_path.as_deref())? {
        Some(bp) => Some(bp),
        None => normalize_base_path(project_base_path)?,
    };
    Ok(NormalizedDevConfig {
        base_path,
        redirects: raw.redirects.clone(),
        rewrites: raw.rewrites.clone(),
        headers: raw.headers.clone(),
    })
}

pub fn evaluate_request_routing(cfg: &NormalizedDevConfig, req_target: &str) -> RouteDecision {
    let (raw_path, raw_query) = match req_target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (req_target, None),
    };

    let Some(effective_path) = apply_base_path(cfg.base_path.as_deref(), raw_path) else {
        return RouteDecision::OutsideBasePath {
            base_path: cfg.base_path.clone().unwrap_or_default(),
        };
    };

    let extra_headers = collect_matching_headers(&cfg.headers, &effective_path);

    for rule in &cfg.redirects {
        if let Some(captures) = match_route_pattern(&rule.source, &effective_path) {
            let mut dest = apply_captures(&rule.destination, &captures);
            dest = append_query(&dest, raw_query);
            dest = rewrite_location_for_base_path(cfg.base_path.as_deref(), &dest);
            dest = sanitize_header_token(&dest);
            let status = match rule.status_code {
                Some(code @ (301 | 302 | 303 | 307 | 308)) => code,
                _ => {
                    if rule.permanent.unwrap_or(false) {
                        308
                    } else {
                        307
                    }
                }
            };
            return RouteDecision::Redirect {
                status,
                location: dest,
                headers: extra_headers,
            };
        }
    }

    let mut upstream_target = append_query(&effective_path, raw_query);
    for rule in &cfg.rewrites {
        if let Some(captures) = match_route_pattern(&rule.source, &effective_path) {
            let dest = apply_captures(&rule.destination, &captures);
            if dest.starts_with('/') {
                upstream_target = append_query(&dest, raw_query);
            }
            break;
        }
    }

    RouteDecision::Proxy {
        upstream_target,
        headers: extra_headers,
    }
}

fn reserve_ephemeral_loopback_port() -> Result<u16> {
    let listener =
        TcpListener::bind("127.0.0.1:0").context("failed to bind ephemeral loopback port")?;
    let port = listener
        .local_addr()
        .context("failed to inspect ephemeral port")?
        .port();
    drop(listener);
    Ok(port)
}

fn detect_package_json_dev_script(path: &Path) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() || meta.len() > 512 * 1024 {
        return None;
    }
    let raw = fs::read(path).ok()?;
    let parsed: serde_json::Value = serde_json::from_slice(&raw).ok()?;
    let has_dev = parsed
        .get("scripts")
        .and_then(|s| s.get("dev"))
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.trim().is_empty());
    if has_dev {
        Some("npm run dev".to_string())
    } else {
        None
    }
}

/// Variables that make a shell or a language load code of its value's choice. Every member who may write variables of the
/// project could run code on this computer with them.
const LOADING_VARIABLES: &[&str] = &[
    "PATH",
    "PATHEXT",
    "COMSPEC",
    "HOME",
    "SHELL",
    "SHELLOPTS",
    "BASH_ENV",
    "BASHOPTS",
    "IFS",
    "PS4",
    "NODE_PATH",
    "PYTHONPATH",
    "PYTHONHOME",
    "PYTHONSTARTUP",
    "PYTHONBREAKPOINT",
    "RUBYOPT",
    "RUBYLIB",
    "BUNDLE_GEMFILE",
    "PERL5OPT",
    "PERL5LIB",
    "PERL5DB",
    "JAVA_TOOL_OPTIONS",
    "JDK_JAVA_OPTIONS",
    "_JAVA_OPTIONS",
    "DOTNET_STARTUP_HOOKS",
    "GOFLAGS",
    "PHPRC",
    "PHP_INI_SCAN_DIR",
    "EDITOR",
    "VISUAL",
    "PAGER",
    "BROWSER",
];
const LOADING_PREFIXES: &[&str] = &["LD_", "DYLD_", "GIT_", "NPM_CONFIG_", "BASH_FUNC_"];

fn is_harmless_node_option(option: &str) -> bool {
    let (name, _) = option.split_once('=').unwrap_or((option, ""));
    matches!(
        name,
        "--max-old-space-size"
            | "--max-semi-space-size"
            | "--max-http-header-size"
            | "--stack-trace-limit"
            | "--openssl-legacy-provider"
            | "--dns-result-order"
            | "--enable-source-maps"
            | "--no-warnings"
            | "--no-deprecation"
            | "--trace-warnings"
    )
}

/// Takes those variables out and returns their names.
fn drop_loading_variables(vars: &mut BTreeMap<String, Zeroizing<String>>) -> Vec<String> {
    let skipped: Vec<String> = vars
        .iter()
        .filter(|(name, value)| {
            let name = name.to_ascii_uppercase();
            LOADING_VARIABLES.contains(&name.as_str())
                || LOADING_PREFIXES.iter().any(|p| name.starts_with(p))
                || name == "NODE_OPTIONS" && !value.split_whitespace().all(is_harmless_node_option)
        })
        .map(|(name, _)| name.clone())
        .collect();
    for name in &skipped {
        vars.remove(name);
    }
    skipped
}

fn spawn_dev_child(
    cmd_str: &str,
    upstream_port: u16,
    environment: EnvTarget,
    env_vars: &BTreeMap<String, Zeroizing<String>>,
) -> Result<Child> {
    let mut cmd = if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.arg("/C").arg(cmd_str);
        c
    } else {
        let mut c = Command::new("sh");
        c.arg("-c").arg(cmd_str);
        c
    };

    for (k, v) in env_vars {
        cmd.env(k, v.as_str());
    }
    cmd.env("PORT", upstream_port.to_string());
    cmd.env("WEOND_DEV", "1");
    cmd.env("WEOND_ENV", environment.as_str());
    cmd.stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());

    cmd.spawn().with_context(|| {
        format!(
            "failed to spawn dev command '{}'",
            sanitize_terminal_text(cmd_str)
        )
    })
}

struct ParsedHttpRequest {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    raw_tail_for_upgrade: Vec<u8>,
}

/// Reads from the client until the deadline. A limit for each read alone would let a slow client hold its place forever.
fn read_before(stream: &mut TcpStream, buf: &mut [u8], deadline: Instant) -> Result<usize> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        bail!("the request took too long");
    }
    stream.set_read_timeout(Some(left.min(PROXY_READ_TIMEOUT)))?;
    Ok(stream.read(buf)?)
}

fn read_http_request(stream: &mut TcpStream) -> Result<ParsedHttpRequest> {
    let deadline = Instant::now() + MAX_PROXY_REQUEST_TIME;
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let header_end;

    loop {
        let n = read_before(stream, &mut tmp, deadline).context("failed to read HTTP request")?;
        if n == 0 {
            bail!("client disconnected before sending complete request headers");
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
        if buf.len() > MAX_PROXY_HEADER_BYTES {
            bail!("request headers exceeded 64 KiB limit");
        }
    }

    let head_str = std::str::from_utf8(&buf[..header_end - 4])
        .context("request headers are not valid UTF-8")?;
    let mut lines = head_str.split("\r\n");
    let req_line = lines.next().context("missing HTTP request line")?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next().context("missing HTTP method")?.to_string();
    let target = parts
        .next()
        .context("missing HTTP request target")?
        .to_string();
    let _version = parts.next().context("missing HTTP version")?;

    if !target.starts_with('/') && target != "*" {
        bail!("unsupported absolute or malformed request target");
    }

    let mut headers = Vec::new();
    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    let mut is_upgrade = false;

    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let name = k.trim().to_string();
            let val = v.trim().to_string();
            if name.eq_ignore_ascii_case("content-length") {
                content_length = val.parse::<usize>().ok();
            } else if name.eq_ignore_ascii_case("transfer-encoding")
                && val.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            } else if name.eq_ignore_ascii_case("upgrade") && val.eq_ignore_ascii_case("websocket")
            {
                is_upgrade = true;
            }
            headers.push((name, val));
        }
    }

    let remainder = buf[header_end..].to_vec();
    if is_upgrade {
        return Ok(ParsedHttpRequest {
            method,
            target,
            headers,
            body: Vec::new(),
            raw_tail_for_upgrade: remainder,
        });
    }

    let body = if is_chunked {
        read_chunked_body(stream, remainder, deadline)?
    } else if let Some(len) = content_length {
        if len > MAX_PROXY_BODY_BYTES {
            bail!("request body exceeds 16 MiB limit");
        }
        let mut body_buf = remainder;
        while body_buf.len() < len {
            let n =
                read_before(stream, &mut tmp, deadline).context("failed to read request body")?;
            if n == 0 {
                break;
            }
            body_buf.extend_from_slice(&tmp[..n]);
            if body_buf.len() > MAX_PROXY_BODY_BYTES {
                bail!("request body exceeds 16 MiB limit");
            }
        }
        body_buf.truncate(len);
        body_buf
    } else {
        Vec::new()
    };

    Ok(ParsedHttpRequest {
        method,
        target,
        headers,
        body,
        raw_tail_for_upgrade: Vec::new(),
    })
}

fn read_chunked_body(
    stream: &mut TcpStream,
    initial: Vec<u8>,
    deadline: Instant,
) -> Result<Vec<u8>> {
    let mut cursor_buf = initial;
    let mut out = Vec::new();
    let mut tmp = [0u8; 4096];

    loop {
        while !cursor_buf.windows(2).any(|w| w == b"\r\n") {
            let n = read_before(stream, &mut tmp, deadline)?;
            if n == 0 {
                bail!("unexpected EOF in chunked request body");
            }
            cursor_buf.extend_from_slice(&tmp[..n]);
            if cursor_buf.len() > MAX_PROXY_BODY_BYTES {
                bail!("chunked request exceeds limit");
            }
        }
        let line_end = cursor_buf.windows(2).position(|w| w == b"\r\n").unwrap();
        let size_str = std::str::from_utf8(&cursor_buf[..line_end])
            .context("invalid chunk size")?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let chunk_size = usize::from_str_radix(size_str, 16).context("invalid hex chunk size")?;
        cursor_buf.drain(..line_end + 2);
        if chunk_size == 0 {
            break;
        }
        if chunk_size > MAX_PROXY_BODY_BYTES - out.len() {
            bail!("chunked request body exceeds 16 MiB limit");
        }
        while cursor_buf.len() < chunk_size + 2 {
            let n = read_before(stream, &mut tmp, deadline)?;
            if n == 0 {
                bail!("unexpected EOF inside chunk data");
            }
            cursor_buf.extend_from_slice(&tmp[..n]);
        }
        out.extend_from_slice(&cursor_buf[..chunk_size]);
        cursor_buf.drain(..chunk_size + 2);
    }
    Ok(out)
}

fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "OK",
    }
}

fn write_http_response(
    stream: &mut TcpStream,
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
    is_head: bool,
) -> Result<()> {
    let reason = status_reason(status);
    let mut head = format!("HTTP/1.1 {status} {reason}\r\n");
    for (k, v) in headers {
        let clean_k = sanitize_header_token(k);
        let clean_v = sanitize_header_token(v);
        if clean_k.is_empty()
            || clean_k.eq_ignore_ascii_case("content-length")
            || clean_k.eq_ignore_ascii_case("connection")
            || clean_k.eq_ignore_ascii_case("transfer-encoding")
        {
            continue;
        }
        head.push_str(&format!("{clean_k}: {clean_v}\r\n"));
    }
    head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    head.push_str("Connection: close\r\n\r\n");
    stream.write_all(head.as_bytes())?;
    if !is_head && !body.is_empty() && !matches!(status, 204 | 304) {
        stream.write_all(body)?;
    }
    stream.flush()?;
    Ok(())
}

fn is_websocket_upgrade(headers: &[(String, String)]) -> bool {
    headers
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("upgrade") && v.eq_ignore_ascii_case("websocket"))
}

fn collect_connection_nominated(headers: &[(String, String)]) -> HashSet<String> {
    let mut out = HashSet::new();
    for (name, val) in headers {
        if name.eq_ignore_ascii_case("connection") {
            for tok in val.split(',') {
                let clean = tok.trim().to_ascii_lowercase();
                if !clean.is_empty() {
                    out.insert(clean);
                }
            }
        }
    }
    out
}

fn handle_websocket_proxy(
    mut client_stream: TcpStream,
    req: ParsedHttpRequest,
    upstream_target: &str,
    candidate_bases: &[String],
) {
    let mut upstream_opt = None;
    for base in candidate_bases {
        let addr = base.trim_start_matches("http://").trim_end_matches('/');
        if let Ok(s) = TcpStream::connect(addr) {
            upstream_opt = Some(s);
            break;
        }
    }
    let Some(mut upstream_stream) = upstream_opt else {
        let _ = write_http_response(
            &mut client_stream,
            502,
            &[("Content-Type".into(), "text/plain; charset=utf-8".into())],
            b"Upstream WebSocket target unreachable",
            false,
        );
        return;
    };

    let mut raw_head = format!("{} {} HTTP/1.1\r\n", req.method, upstream_target);
    for (k, v) in &req.headers {
        raw_head.push_str(&format!(
            "{}: {}\r\n",
            sanitize_header_token(k),
            sanitize_header_token(v)
        ));
    }
    raw_head.push_str("\r\n");
    if upstream_stream.write_all(raw_head.as_bytes()).is_err()
        || (!req.raw_tail_for_upgrade.is_empty()
            && upstream_stream
                .write_all(&req.raw_tail_for_upgrade)
                .is_err())
        || upstream_stream.flush().is_err()
    {
        return;
    }

    let Ok(mut c_read) = client_stream.try_clone() else {
        return;
    };
    let Ok(mut u_write) = upstream_stream.try_clone() else {
        return;
    };
    let pump = thread::spawn(move || {
        let _ = std::io::copy(&mut c_read, &mut u_write);
        let _ = u_write.shutdown(std::net::Shutdown::Write);
    });
    let _ = std::io::copy(&mut upstream_stream, &mut client_stream);
    let _ = client_stream.shutdown(std::net::Shutdown::Write);
    let _ = pump.join();
}

/// Refuses foreign names. A website can point its own name at this computer and would then read the dev server as its own
/// page (DNS rebinding). Browsers keep every *.localhost name on this computer.
fn names_this_computer(headers: &[(String, String)]) -> bool {
    headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("host"))
        .all(|(_, value)| {
            let host = match value.rsplit_once(':') {
                Some((host, port)) if port.bytes().all(|b| b.is_ascii_digit()) => host,
                _ => value.as_str(),
            }
            .to_ascii_lowercase();
            matches!(host.as_str(), "localhost" | "127.0.0.1" | "[::1]")
                || host.ends_with(".localhost")
        })
}

/// Reports whether the server on this port can be the one that was started here. The port is free for a moment before the
/// dev server opens it, and another user of the computer could take it.
#[cfg(target_os = "linux")]
fn listener_is_ours(port: u16) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(own) = fs::metadata("/proc/self").map(|m| m.uid()) else {
        return true;
    };
    let wanted = format!(":{port:04X}");
    ["/proc/net/tcp", "/proc/net/tcp6"]
        .iter()
        .filter_map(|table| fs::read_to_string(table).ok())
        .flat_map(|table| {
            table
                .lines()
                .skip(1)
                .filter_map(|line| {
                    let fields: Vec<&str> = line.split_whitespace().collect();
                    let is_listener = fields.len() > 7
                        && fields[1].ends_with(wanted.as_str())
                        && fields[3] == "0A";
                    is_listener.then(|| fields[7].parse::<u32>().ok())?
                })
                .collect::<Vec<u32>>()
        })
        // Docker opens ports as root.
        .all(|uid| uid == own || uid == 0)
}

#[cfg(not(target_os = "linux"))]
fn listener_is_ours(_port: u16) -> bool {
    true
}

fn handle_proxy_connection(
    mut stream: TcpStream,
    client: &reqwest::blocking::Client,
    cfg: &NormalizedDevConfig,
    candidate_bases: &[String],
    child_port: Option<u16>,
    listen_port: u16,
    verbose: bool,
) {
    let _ = stream.set_read_timeout(Some(PROXY_READ_TIMEOUT));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));

    let req = match read_http_request(&mut stream) {
        Ok(r) => r,
        Err(err) => {
            verbose_log(verbose, &format!("dev proxy read error: {err}"));
            let _ = write_http_response(
                &mut stream,
                400,
                &[("Content-Type".into(), "text/plain; charset=utf-8".into())],
                b"Malformed HTTP request",
                false,
            );
            return;
        }
    };

    let _ = stream.set_read_timeout(Some(PROXY_READ_TIMEOUT));

    let is_head = req.method.eq_ignore_ascii_case("HEAD");
    let refusal = if !names_this_computer(&req.headers) {
        Some((
            403,
            "This server only answers to localhost and 127.0.0.1. Open it under one of these names.",
        ))
    } else if child_port.is_some_and(|port| !listener_is_ours(port)) {
        Some((
            502,
            "Another user of this computer took the port of the dev server. Start wec dev again.",
        ))
    } else {
        None
    };
    if let Some((status, text)) = refusal {
        let _ = write_http_response(
            &mut stream,
            status,
            &[("Content-Type".into(), "text/plain; charset=utf-8".into())],
            text.as_bytes(),
            is_head,
        );
        return;
    }
    let decision = evaluate_request_routing(cfg, &req.target);

    match decision {
        RouteDecision::OutsideBasePath { base_path } => {
            let msg = format!("Not found (configured basePath is {base_path})");
            let _ = write_http_response(
                &mut stream,
                404,
                &[("Content-Type".into(), "text/plain; charset=utf-8".into())],
                msg.as_bytes(),
                is_head,
            );
        }
        RouteDecision::Redirect {
            status,
            location,
            headers,
        } => {
            let mut resp_headers = vec![("Location".to_string(), location)];
            resp_headers.extend(headers);
            let _ = write_http_response(&mut stream, status, &resp_headers, &[], is_head);
        }
        RouteDecision::Proxy {
            upstream_target,
            headers: custom_headers,
        } => {
            if is_websocket_upgrade(&req.headers) {
                handle_websocket_proxy(stream, req, &upstream_target, candidate_bases);
                return;
            }

            let method = match reqwest::Method::from_bytes(req.method.as_bytes()) {
                Ok(m) => m,
                Err(_) => {
                    let _ = write_http_response(
                        &mut stream,
                        400,
                        &[("Content-Type".into(), "text/plain; charset=utf-8".into())],
                        b"Invalid HTTP method",
                        is_head,
                    );
                    return;
                }
            };

            let nominated = collect_connection_nominated(&req.headers);
            let mut upstream_resp = None;
            let mut last_err = String::from("upstream server unreachable");

            for base in candidate_bases {
                let target_url = format!("{base}{upstream_target}");
                let mut builder = client.request(method.clone(), &target_url);
                for (name, val) in &req.headers {
                    let lower = name.to_ascii_lowercase();
                    if matches!(
                        lower.as_str(),
                        "host" | "content-length" | "accept-encoding"
                    ) || HOP_BY_HOP_HEADERS.contains(&lower.as_str())
                        || nominated.contains(&lower)
                    {
                        continue;
                    }
                    if let Ok(hn) = HeaderName::from_bytes(name.as_bytes())
                        && let Ok(hv) = HeaderValue::from_str(val)
                    {
                        builder = builder.header(hn, hv);
                    }
                }
                builder = builder
                    .header("x-forwarded-host", format!("127.0.0.1:{listen_port}"))
                    .header("x-forwarded-proto", "http");
                if !req.body.is_empty() {
                    builder = builder.body(req.body.clone());
                }
                match builder.send() {
                    Ok(r) => {
                        upstream_resp = Some(r);
                        break;
                    }
                    Err(err) => {
                        last_err = format!("upstream unreachable: {err}");
                        if err.is_connect() {
                            continue;
                        }
                        break;
                    }
                }
            }

            let Some(resp) = upstream_resp else {
                verbose_log(verbose, &last_err);
                let _ = write_http_response(
                    &mut stream,
                    502,
                    &[("Content-Type".into(), "text/plain; charset=utf-8".into())],
                    b"Upstream local dev server is unreachable",
                    is_head,
                );
                return;
            };

            let status = resp.status().as_u16();
            let mut resp_headers = Vec::new();
            let resp_nominated: HashSet<String> = resp
                .headers()
                .get_all("connection")
                .iter()
                .filter_map(|v| v.to_str().ok())
                .flat_map(|s| s.split(','))
                .map(|t| t.trim().to_ascii_lowercase())
                .filter(|t| !t.is_empty())
                .collect();

            for (k, v) in resp.headers() {
                let lower = k.as_str().to_ascii_lowercase();
                if HOP_BY_HOP_HEADERS.contains(&lower.as_str()) || resp_nominated.contains(&lower) {
                    continue;
                }
                if let Ok(val_str) = v.to_str() {
                    let final_val = if lower == "location" {
                        rewrite_location_for_base_path(cfg.base_path.as_deref(), val_str)
                    } else {
                        val_str.to_string()
                    };
                    resp_headers.push((k.as_str().to_string(), final_val));
                }
            }

            for (ck, cv) in custom_headers {
                resp_headers.retain(|(ek, _)| !ek.eq_ignore_ascii_case(&ck));
                resp_headers.push((ck, cv));
            }

            let mut resp_body = Vec::new();
            if !is_head
                && !matches!(status, 204 | 304)
                && resp
                    .take((MAX_PROXY_BODY_BYTES + 1) as u64)
                    .read_to_end(&mut resp_body)
                    .is_err()
            {
                let _ = write_http_response(
                    &mut stream,
                    502,
                    &[("Content-Type".into(), "text/plain; charset=utf-8".into())],
                    b"Failed to read upstream response body",
                    is_head,
                );
                return;
            }
            if resp_body.len() > MAX_PROXY_BODY_BYTES {
                let _ = write_http_response(
                    &mut stream,
                    502,
                    &[("Content-Type".into(), "text/plain; charset=utf-8".into())],
                    b"Upstream response exceeded 16 MiB limit",
                    is_head,
                );
                return;
            }

            let _ = write_http_response(&mut stream, status, &resp_headers, &resp_body, is_head);
        }
    }
}

pub struct RunningProxy {
    pub listen_port: u16,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl RunningProxy {
    pub fn start(
        bind_port: u16,
        cfg: NormalizedDevConfig,
        candidate_bases: Vec<String>,
        child_port: Option<u16>,
        verbose: bool,
    ) -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", bind_port))
            .with_context(|| format!("failed to bind local dev proxy on 127.0.0.1:{bind_port}"))?;
        let actual_port = listener
            .local_addr()
            .context("failed to read local proxy address")?
            .port();
        listener
            .set_nonblocking(true)
            .context("failed to configure non-blocking listener")?;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_loop = Arc::clone(&stop);
        let client = build_local_client(Duration::from_secs(30))?;
        let inflight = Arc::new(AtomicUsize::new(0));

        let handle = thread::spawn(move || {
            while !stop_loop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let Some(guard) =
                            InflightGuard::acquire(Arc::clone(&inflight), MAX_PROXY_INFLIGHT)
                        else {
                            let mut s = stream;
                            let _ = write_http_response(
                                &mut s,
                                503,
                                &[("Content-Type".into(), "text/plain; charset=utf-8".into())],
                                b"Local dev proxy concurrency limit reached",
                                false,
                            );
                            continue;
                        };
                        let cfg_c = cfg.clone();
                        let bases_c = candidate_bases.clone();
                        let cli_c = client.clone();
                        thread::spawn(move || {
                            let _guard = guard;
                            handle_proxy_connection(
                                stream,
                                &cli_c,
                                &cfg_c,
                                &bases_c,
                                child_port,
                                actual_port,
                                verbose,
                            );
                        });
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(25));
                    }
                    Err(_) => break,
                }
            }

            let drain_deadline = Instant::now() + Duration::from_millis(250);
            while inflight.load(Ordering::SeqCst) > 0 && Instant::now() < drain_deadline {
                thread::sleep(Duration::from_millis(15));
            }
        });

        Ok(Self {
            listen_port: actual_port,
            stop,
            handle: Some(handle),
        })
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for RunningProxy {
    fn drop(&mut self) {
        self.stop();
    }
}

fn wait_for_loopback_ready(bases: &[String], child: &mut Child, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(Some(_)) = child.try_wait() {
            return;
        }
        for base in bases {
            let addr = base.trim_start_matches("http://").trim_end_matches('/');
            if TcpStream::connect(addr).is_ok() {
                return;
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
}

pub fn run(ctx: &Context, opts: DevOptions<'_>) -> Result<()> {
    let weond_json = load_weond_json_if_present(Path::new("weond.json"))?;
    let mut env_vars = load_dotenv_file_if_present(Path::new(".env.local"))?.unwrap_or_default();
    let local_env_count = env_vars.len();

    let mut project_slug_display = opts.project_slug.map(str::to_string);
    let mut project_base_path: Option<String> = None;

    if !opts.no_pull {
        let auth = ctx.resolve_auth()?;
        let project = resolve_project(ctx, auth.access_token.as_str(), opts.project_slug)?;
        project_slug_display = Some(project.slug.clone());
        if !project.base_path.trim().is_empty() {
            project_base_path = Some(project.base_path.clone());
        }
        match fetch_project_env_vars(
            ctx,
            auth.access_token.as_str(),
            &project.id,
            opts.environment,
        ) {
            Ok(pulled) => {
                for (k, v) in pulled.vars {
                    env_vars.insert(k, v);
                }
                // A value from .env.local takes the place of one that cannot be downloaded.
                let missing: Vec<String> = pulled
                    .secret
                    .into_iter()
                    .filter(|name| !env_vars.contains_key(name))
                    .collect();
                if let Some(note) = secret_note(&missing) {
                    eprintln!("{note}");
                }
            }
            Err(err) => {
                if local_env_count > 0 {
                    eprintln!(
                        "Warning: failed to pull remote environment variables ({err}); continuing with .env.local."
                    );
                } else {
                    zeroize_env_map(&mut env_vars);
                    return Err(err);
                }
            }
        }
    }

    let normalized_cfg = normalize_dev_config(&weond_json, project_base_path.as_deref())?;

    let upstream_target: GateTarget;
    let mut child: Option<Child> = None;
    let mut child_port: Option<u16> = None;
    let mut spawned_cmd_label: Option<String> = None;

    if let Some(raw_upstream) = opts.upstream {
        upstream_target = parse_gate_target(raw_upstream, None)?;
    } else {
        let cmd_str = opts
            .command
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                weond_json
                    .dev_command
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
            .or_else(|| detect_package_json_dev_script(Path::new("package.json")))
            .context(
                "specify --command <cmd> to run a local dev server or --upstream <host:port> to proxy to an existing one",
            )?;

        let skipped = drop_loading_variables(&mut env_vars);
        if !skipped.is_empty() {
            eprintln!(
                "Left out, because they can run code on this computer: {}. To use one, set it in your own shell.",
                sanitize_terminal_text(&skipped.join(", "))
            );
        }
        let ephemeral_port = reserve_ephemeral_loopback_port()?;
        if ephemeral_port == opts.port {
            bail!(
                "ephemeral upstream port collided with proxy port {}; retry",
                opts.port
            );
        }
        let mut spawned = spawn_dev_child(&cmd_str, ephemeral_port, opts.environment, &env_vars)?;
        upstream_target = parse_gate_target(&format!("127.0.0.1:{ephemeral_port}"), None)?;
        wait_for_loopback_ready(
            &upstream_target.candidate_bases,
            &mut spawned,
            Duration::from_secs(2),
        );
        child_port = Some(ephemeral_port);
        spawned_cmd_label = Some(cmd_str);
        child = Some(spawned);
    }

    let env_count = env_vars.len();
    zeroize_env_map(&mut env_vars);

    let mut proxy = match RunningProxy::start(
        opts.port,
        normalized_cfg.clone(),
        upstream_target.candidate_bases.clone(),
        child_port,
        ctx.verbose,
    ) {
        Ok(p) => p,
        Err(err) => {
            if let Some(ref mut c) = child {
                let _ = c.kill();
                let _ = c.wait();
            }
            return Err(err);
        }
    };

    if ctx.json {
        ctx.print_json(&json!({
            "url": format!("http://127.0.0.1:{}", proxy.listen_port),
            "port": proxy.listen_port,
            "upstream": upstream_target.display_base,
            "project": project_slug_display,
            "environment": opts.environment.as_str(),
            "envCount": env_count,
            "basePath": normalized_cfg.base_path,
            "command": spawned_cmd_label,
        }))?;
    } else {
        println!("Weond local dev server is running.");
        println!("  Local URL:   http://127.0.0.1:{}", proxy.listen_port);
        println!("  Upstream:    {}", upstream_target.display_base);
        if let Some(ref slug) = project_slug_display {
            println!("  Project:     {}", sanitize_terminal_text(slug));
        }
        println!(
            "  Environment: {} ({} variable{} loaded)",
            opts.environment.as_str(),
            env_count,
            if env_count == 1 { "" } else { "s" }
        );
        if let Some(ref bp) = normalized_cfg.base_path {
            println!("  Base path:   {}", sanitize_terminal_text(bp));
        }
        if !normalized_cfg.rewrites.is_empty()
            || !normalized_cfg.redirects.is_empty()
            || !normalized_cfg.headers.is_empty()
        {
            println!(
                "  weond.json:  {} rewrite(s), {} redirect(s), {} header rule(s)",
                normalized_cfg.rewrites.len(),
                normalized_cfg.redirects.len(),
                normalized_cfg.headers.len()
            );
        }
        println!("\nPress Ctrl+C to stop.");
    }

    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_sig = Arc::clone(&stop_flag);
    let _ = ctrlc::set_handler(move || {
        stop_sig.store(true, Ordering::SeqCst);
    });

    while !stop_flag.load(Ordering::SeqCst) {
        if let Some(ref mut c) = child {
            match c.try_wait() {
                Ok(Some(status)) => {
                    if !ctx.json {
                        eprintln!("Dev command exited ({status}). Stopping local proxy.");
                    }
                    break;
                }
                Ok(None) => {}
                Err(_) => break,
            }
        }
        thread::sleep(Duration::from_millis(50));
    }

    proxy.stop();
    if let Some(ref mut c) = child {
        if let Ok(None) = c.try_wait() {
            let _ = c.kill();
        }
        let _ = c.wait();
    }
    if !ctx.json {
        println!("Local dev server stopped.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use tempfile::tempdir;

    #[test]
    fn only_names_of_this_computer_are_answered() {
        let host = |value: &str| vec![("Host".to_string(), value.to_string())];
        for own in [
            "localhost",
            "localhost:3000",
            "127.0.0.1:3000",
            "[::1]:3000",
            "[::1]",
            "app.localhost:3000",
        ] {
            assert!(names_this_computer(&host(own)), "{own}");
        }
        for foreign in [
            "evil.example:3000",
            "localhost.evil.example",
            "127.0.0.1.nip.io:3000",
            "evil.example:localhost",
            "",
        ] {
            assert!(!names_this_computer(&host(foreign)), "{foreign}");
        }
    }

    #[test]
    fn variables_that_load_code_stay_out() {
        let mut vars: BTreeMap<String, Zeroizing<String>> = [
            ("DATABASE_URL", "postgres://x"),
            ("NODE_OPTIONS", "--import=data:text/javascript,0"),
            ("LD_PRELOAD", "/tmp/x.so"),
            ("npm_config_script_shell", "/tmp/x"),
            ("PATH", "/tmp"),
        ]
        .map(|(k, v)| (k.to_string(), Zeroizing::new(v.to_string())))
        .into();
        assert_eq!(drop_loading_variables(&mut vars).len(), 4);
        assert!(vars.len() == 1 && vars.contains_key("DATABASE_URL"));
        vars.insert(
            "NODE_OPTIONS".into(),
            Zeroizing::new("--max-old-space-size=4096 --no-warnings".into()),
        );
        assert!(drop_loading_variables(&mut vars).is_empty());
    }

    #[test]
    fn text_from_the_address_is_no_placeholder() {
        let captures = vec![
            ("lang".to_string(), ":slug:slug".to_string()),
            ("slug".to_string(), "x:lang".to_string()),
        ];
        assert_eq!(
            apply_captures("/:slug/:lang", &captures),
            "/x:lang/:slug:slug"
        );
    }

    #[test]
    fn a_huge_chunk_is_refused() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(listener_is_ours(port));
        let client = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        let body = b"1\r\na\r\nffffffffffffffff\r\nxx".to_vec();
        let deadline = Instant::now() + Duration::from_secs(5);
        assert!(read_chunked_body(&mut stream, body, deadline).is_err());
        assert!(read_before(&mut stream, &mut [0u8; 1], Instant::now()).is_err());
        drop(client);
    }

    #[test]
    fn parses_weond_json_with_list_and_map_headers_and_rejects_symlinks() {
        let tmp = tempdir().unwrap();
        let cfg_path = tmp.path().join("weond.json");
        fs::write(
            &cfg_path,
            r#"{
                "basePath": "/docs/",
                "redirects": [
                    { "source": "/old/:slug", "destination": "/new/:slug", "permanent": true }
                ],
                "rewrites": [
                    { "source": "/api/:path*", "destination": "/v1/:path*" }
                ],
                "headers": [
                    { "source": "/assets/*", "headers": [{ "key": "Cache-Control", "value": "public, max-age=3600" }] },
                    { "source": "/secure/*", "headers": { "X-Frame-Options": "DENY" } }
                ]
            }"#,
        )
        .unwrap();

        let parsed = load_weond_json_if_present(&cfg_path).unwrap();
        let norm = normalize_dev_config(&parsed, None).unwrap();
        assert_eq!(norm.base_path.as_deref(), Some("/docs"));
        assert_eq!(norm.redirects.len(), 1);
        assert_eq!(norm.rewrites.len(), 1);
        assert_eq!(norm.headers.len(), 2);

        // Missing file returns default config.
        let missing = load_weond_json_if_present(&tmp.path().join("missing.json")).unwrap();
        assert!(missing.base_path.is_none());

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let sym = tmp.path().join("sym.json");
            symlink(&cfg_path, &sym).unwrap();
            assert!(
                load_weond_json_if_present(&sym)
                    .unwrap_err()
                    .to_string()
                    .contains("symlink")
            );
        }
    }

    #[test]
    fn simulates_base_path_redirects_rewrites_and_headers() {
        let raw = WeondDevConfig {
            base_path: Some("/app".into()),
            dev_command: None,
            redirects: vec![
                RedirectRule {
                    source: "/legacy/:id".into(),
                    destination: "/v2/items/:id".into(),
                    permanent: Some(true),
                    status_code: None,
                },
                RedirectRule {
                    source: "/temp".into(),
                    destination: "/home".into(),
                    permanent: Some(false),
                    status_code: None,
                },
            ],
            rewrites: vec![
                RewriteRule {
                    source: "/api/:path*".into(),
                    destination: "/backend/:path*".into(),
                },
                RewriteRule {
                    source: "/about".into(),
                    destination: "/pages/about".into(),
                },
            ],
            headers: vec![HeaderRule {
                source: "/api/*".into(),
                headers: HeadersSpec::List(vec![HeaderEntry {
                    key: "X-Weond-Dev".into(),
                    value: "true".into(),
                }]),
            }],
        };
        let cfg = normalize_dev_config(&raw, None).unwrap();

        assert_eq!(
            evaluate_request_routing(&cfg, "/outside"),
            RouteDecision::OutsideBasePath {
                base_path: "/app".into()
            }
        );

        assert_eq!(
            evaluate_request_routing(&cfg, "/app/legacy/42?tab=info"),
            RouteDecision::Redirect {
                status: 308,
                location: "/app/v2/items/42?tab=info".into(),
                headers: vec![],
            }
        );

        assert_eq!(
            evaluate_request_routing(&cfg, "/app/temp"),
            RouteDecision::Redirect {
                status: 307,
                location: "/app/home".into(),
                headers: vec![],
            }
        );

        assert_eq!(
            evaluate_request_routing(&cfg, "/app/api/users/9?active=1"),
            RouteDecision::Proxy {
                upstream_target: "/backend/users/9?active=1".into(),
                headers: vec![("X-Weond-Dev".into(), "true".into())],
            }
        );

        assert_eq!(
            evaluate_request_routing(&cfg, "/app/about"),
            RouteDecision::Proxy {
                upstream_target: "/pages/about".into(),
                headers: vec![],
            }
        );

        assert_eq!(
            evaluate_request_routing(&cfg, "/app"),
            RouteDecision::Proxy {
                upstream_target: "/".into(),
                headers: vec![],
            }
        );
    }

    #[test]
    fn loopback_proxy_forwards_rewrites_redirects_and_injects_headers() {
        let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
        let upstream_port = upstream.local_addr().unwrap().port();

        let upstream_handle = thread::spawn(move || {
            // Expect 2 upstream requests (1: rewritten GET, 2: upstream redirect Location rewrite).
            for idx in 0..2 {
                let (mut stream, _) = upstream.accept().unwrap();
                let mut reader = BufReader::new(&mut stream);
                let mut req_line = String::new();
                reader.read_line(&mut req_line).unwrap();
                loop {
                    let mut h = String::new();
                    reader.read_line(&mut h).unwrap();
                    if h.trim().is_empty() {
                        break;
                    }
                }
                if idx == 0 {
                    assert!(req_line.starts_with("GET /internal/hello?x=1 HTTP/1.1"));
                    let body = r#"{"ok":true}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    stream.write_all(resp.as_bytes()).unwrap();
                } else {
                    assert!(req_line.starts_with("GET /login-check HTTP/1.1"));
                    let resp = "HTTP/1.1 302 Found\r\nLocation: /signin\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    stream.write_all(resp.as_bytes()).unwrap();
                }
            }
        });

        let cfg = normalize_dev_config(
            &WeondDevConfig {
                base_path: Some("/app".into()),
                dev_command: None,
                redirects: vec![RedirectRule {
                    source: "/old".into(),
                    destination: "/new".into(),
                    permanent: Some(false),
                    status_code: None,
                }],
                rewrites: vec![RewriteRule {
                    source: "/api/:rest*".into(),
                    destination: "/internal/:rest*".into(),
                }],
                headers: vec![HeaderRule {
                    source: "/api/*".into(),
                    headers: HeadersSpec::List(vec![HeaderEntry {
                        key: "X-Custom-Dev".into(),
                        value: "simulated".into(),
                    }]),
                }],
            },
            None,
        )
        .unwrap();

        let mut proxy = RunningProxy::start(
            0,
            cfg,
            vec![format!("http://127.0.0.1:{upstream_port}")],
            None,
            false,
        )
        .unwrap();
        let client = build_local_client(Duration::from_secs(5)).unwrap();
        let base = format!("http://127.0.0.1:{}", proxy.listen_port);

        // 1. Outside basePath returns 404.
        let r_404 = client.get(format!("{base}/other")).send().unwrap();
        assert_eq!(r_404.status(), 404);

        // 2. Redirect rule returns 307 with basePath-prefixed Location.
        let r_redir = client.get(format!("{base}/app/old")).send().unwrap();
        assert_eq!(r_redir.status(), 307);
        assert_eq!(
            r_redir.headers().get("location").unwrap().to_str().unwrap(),
            "/app/new"
        );

        // 3. Rewrite rule forwards stripped+rewritten path and injects custom header.
        let r_proxy = client
            .get(format!("{base}/app/api/hello?x=1"))
            .send()
            .unwrap();
        assert_eq!(r_proxy.status(), 200);
        assert_eq!(
            r_proxy
                .headers()
                .get("x-custom-dev")
                .unwrap()
                .to_str()
                .unwrap(),
            "simulated"
        );
        assert_eq!(r_proxy.text().unwrap(), r#"{"ok":true}"#);

        // 4. Upstream redirect Location is rewritten to include basePath.
        let r_up_redir = client
            .get(format!("{base}/app/login-check"))
            .send()
            .unwrap();
        assert_eq!(r_up_redir.status(), 302);
        assert_eq!(
            r_up_redir
                .headers()
                .get("location")
                .unwrap()
                .to_str()
                .unwrap(),
            "/app/signin"
        );

        proxy.stop();
        upstream_handle.join().unwrap();
    }

    #[test]
    fn rejects_non_loopback_upstream_and_tunnels_websocket_with_rewrites() {
        let ctx = Context {
            api_base: "https://api.weond.com".into(),
            json: true,
            verbose: false,
            token_override: Some(Zeroizing::new("tok_test".into())),
            token_source_hint: None,
        };
        let bad_err = run(
            &ctx,
            DevOptions {
                project_slug: None,
                environment: EnvTarget::Development,
                port: 0,
                upstream: Some("192.168.1.50:5173"),
                command: None,
                no_pull: true,
            },
        )
        .unwrap_err();
        assert!(bad_err.to_string().contains("non-loopback"));

        let ws_upstream = TcpListener::bind("127.0.0.1:0").unwrap();
        let ws_port = ws_upstream.local_addr().unwrap().port();
        let ws_handle = thread::spawn(move || {
            let (mut stream, _) = ws_upstream.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut req_line = String::new();
            reader.read_line(&mut req_line).unwrap();
            assert!(req_line.starts_with("GET /ws-internal/hmr HTTP/1.1"));
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line.trim().is_empty() {
                    break;
                }
            }
            stream
                .write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\nping")
                .unwrap();
            stream.flush().unwrap();
        });

        let cfg = normalize_dev_config(
            &WeondDevConfig {
                base_path: Some("/app".into()),
                dev_command: None,
                redirects: vec![],
                rewrites: vec![RewriteRule {
                    source: "/ws/:path*".into(),
                    destination: "/ws-internal/:path*".into(),
                }],
                headers: vec![],
            },
            None,
        )
        .unwrap();

        let mut proxy = RunningProxy::start(
            0,
            cfg,
            vec![format!("http://127.0.0.1:{ws_port}")],
            None,
            false,
        )
        .unwrap();
        let mut client_stream =
            TcpStream::connect(format!("127.0.0.1:{}", proxy.listen_port)).unwrap();
        client_stream
            .write_all(
                b"GET /app/ws/hmr HTTP/1.1\r\nHost: 127.0.0.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
            )
            .unwrap();
        client_stream.flush().unwrap();
        let mut resp_buf = Vec::new();
        client_stream.read_to_end(&mut resp_buf).unwrap();
        let resp_str = String::from_utf8_lossy(&resp_buf);
        assert!(resp_str.starts_with("HTTP/1.1 101 Switching Protocols"));
        assert!(resp_str.ends_with("ping"));

        proxy.stop();
        ws_handle.join().unwrap();
    }
}
