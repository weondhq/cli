use anyhow::{Context, Result, bail};
use reqwest::blocking::{Client, Response};
use reqwest::redirect::Policy;
use std::io::Read;
use std::time::Duration;
use url::Url;

pub const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024; // 4 MiB
pub const MAX_REST_ERROR_CHARS: usize = 512;
pub const USER_AGENT: &str = concat!("wec/", env!("CARGO_PKG_VERSION"));

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]")
}

fn is_weond_domain(host: &str) -> bool {
    host == "weond.com"
        || host.ends_with(".weond.com")
        || host == "weond.app"
        || host.ends_with(".weond.app")
}

fn same_origin(a: &reqwest::Url, b: &reqwest::Url) -> bool {
    let a_host = a.host_str().map(|h| h.to_ascii_lowercase());
    let b_host = b.host_str().map(|h| h.to_ascii_lowercase());
    a.scheme() == b.scheme()
        && a_host.is_some()
        && a_host == b_host
        && a.port_or_known_default() == b.port_or_known_default()
}

/// The command needs a signed in account. The process ends with exit code 3.
#[derive(Debug)]
pub struct SignInNeeded(pub &'static str);

impl std::fmt::Display for SignInNeeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for SignInNeeded {}

pub fn sign_in_again() -> anyhow::Error {
    SignInNeeded("session token is invalid or expired; run 'wec connect' or check WEOND_TOKEN")
        .into()
}

/// An error the API answered with. The code is stable and meant for programs.
#[derive(Debug)]
pub struct ApiFailure {
    pub code: String,
    pub message: String,
}

impl std::fmt::Display for ApiFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ApiFailure {}

fn api_failure(error: &serde_json::Value, message: &str) -> anyhow::Error {
    let code = error
        .get("code")
        .or_else(|| error.get("extensions").and_then(|e| e.get("code")))
        .and_then(|c| c.as_str())
        .unwrap_or("request_failed");
    ApiFailure {
        code: crate::sanitize::sanitize_terminal_text(code),
        message: crate::sanitize::sanitize_terminal_text(message),
    }
    .into()
}

/// Calls a REST route and returns its JSON answer. An answer without JSON becomes `{"ok": true}`.
pub fn rest_request(
    api_base: &str,
    bearer: &str,
    verbose: bool,
    method: &str,
    path: &str,
    query: &[(String, String)],
    body: Option<&serde_json::Value>,
) -> Result<serde_json::Value> {
    let mut url = Url::parse(&format!("{api_base}{path}")).context("invalid request address")?;
    if !query.is_empty() {
        url.query_pairs_mut().extend_pairs(query);
    }
    let shown = format!("{method} {}{}", api_base, url.path());
    verbose_log(verbose, &shown);
    let method = reqwest::Method::from_bytes(method.as_bytes()).context("invalid HTTP method")?;
    let mut request = build_client(Duration::from_secs(60))?
        .request(method, url)
        .bearer_auth(bearer);
    if let Some(body) = body {
        request = request.json(body);
    }
    let resp = request
        .send()
        .context("failed to contact control plane API")?;
    let status = resp.status();
    verbose_log(verbose, &format!("{shown} -> HTTP {}", status.as_u16()));
    let raw = read_bounded_body(resp)?;
    let parsed: Option<serde_json::Value> = serde_json::from_slice(&raw).ok();
    if status.is_success() {
        return Ok(parsed.unwrap_or_else(|| serde_json::json!({ "ok": true })));
    }
    let message = extract_rest_error_message(&raw);
    let error = parsed.as_ref().and_then(|p| p.get("error"));
    if status == reqwest::StatusCode::UNAUTHORIZED {
        let code = error.and_then(|e| e.get("code")).and_then(|c| c.as_str());
        if code.is_none_or(|c| c == "unauthorized") {
            return Err(sign_in_again());
        }
    }
    let message = message.unwrap_or_else(|| format_rest_error(status, &raw));
    Err(api_failure(
        error.unwrap_or(&serde_json::Value::Null),
        &message,
    ))
}

/// Validates the control plane API base URL.
/// Enforces HTTPS for all remote hosts, allows HTTP only for loopback development,
/// and forbids embedded credentials.
pub fn validate_api_base_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.contains('?') || trimmed.contains('#') {
        bail!("API URL must not contain query parameters or fragments");
    }
    let parsed = Url::parse(trimmed).with_context(|| format!("invalid API URL {raw:?}"))?;

    if !parsed.username().is_empty() || parsed.password().is_some() {
        bail!("API URL must not contain embedded credentials");
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        bail!("API URL must not contain query parameters or fragments");
    }
    let Some(host) = parsed.host_str().map(|h| h.to_ascii_lowercase()) else {
        bail!("API URL must include a valid host");
    };

    match parsed.scheme() {
        "https" => Ok(trimmed.to_string()),
        "http" => {
            if is_loopback_host(&host) {
                Ok(trimmed.to_string())
            } else {
                bail!("refusing insecure HTTP API URL {raw:?}: use https:// for remote hosts");
            }
        }
        other => bail!("unsupported API URL scheme {other:?} (use https://)"),
    }
}

/// Validates a Weond Gate callback URL (`pollUrl` / `respondUrl`) returned by the control plane.
/// Enforces HTTPS (or HTTP only for loopback), forbids embedded credentials, and checks that
/// the origin/host matches `ingress_url`, `api_base`, or a trusted `weond.com`/`weond.app` HTTPS host.
#[allow(dead_code)]
pub fn validate_gate_callback_url(
    raw: &str,
    ingress_url: &str,
    api_base: &str,
) -> anyhow::Result<reqwest::Url> {
    if raw.chars().any(char::is_control) {
        bail!("gate callback URL contains control characters");
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        bail!("gate callback URL is empty or contains whitespace");
    }
    if let Some(after_scheme) = trimmed.split("://").nth(1) {
        let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
        if authority.contains('@') {
            bail!("gate callback URL must not contain embedded credentials");
        }
    }

    let parsed = reqwest::Url::parse(trimmed).with_context(|| {
        format!(
            "invalid gate callback URL '{}'",
            redact_url_for_log(trimmed)
        )
    })?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        bail!("gate callback URL must not contain embedded credentials");
    }
    let Some(host) = parsed.host_str().map(|h| h.to_ascii_lowercase()) else {
        bail!("gate callback URL must include a valid host");
    };

    let loopback = is_loopback_host(&host);
    match parsed.scheme() {
        "https" => {}
        "http" if loopback => {}
        "http" => {
            bail!(
                "refusing insecure HTTP gate callback URL '{}': use https:// for remote hosts",
                redact_url_for_log(trimmed)
            );
        }
        other => bail!("unsupported gate callback URL scheme {other:?}"),
    }

    let api_parsed = reqwest::Url::parse(api_base.trim()).ok();
    let api_host = api_parsed
        .as_ref()
        .and_then(|u| u.host_str())
        .map(|h| h.to_ascii_lowercase())
        .unwrap_or_default();
    if loopback && !is_loopback_host(&api_host) {
        bail!("refusing a gate callback URL on this computer from a remote API");
    }
    // The ingress address comes from the same answer. Weond's own API only ever names Weond's hosts.
    let ingress_parsed = reqwest::Url::parse(ingress_url.trim()).ok().filter(|u| {
        !is_weond_domain(&api_host)
            || u.host_str()
                .is_some_and(|h| is_weond_domain(&h.to_ascii_lowercase()))
    });

    let matches_origin = ingress_parsed
        .as_ref()
        .is_some_and(|u| same_origin(&parsed, u))
        || api_parsed.as_ref().is_some_and(|u| same_origin(&parsed, u));
    if matches_origin {
        return Ok(parsed);
    }

    if parsed.scheme() == "https" && !loopback {
        let matches_remote_host = ingress_parsed
            .as_ref()
            .filter(|u| u.scheme() == "https")
            .and_then(|u| u.host_str())
            .is_some_and(|h| h.eq_ignore_ascii_case(&host))
            || api_parsed
                .as_ref()
                .filter(|u| u.scheme() == "https")
                .and_then(|u| u.host_str())
                .is_some_and(|h| h.eq_ignore_ascii_case(&host));

        if matches_remote_host || is_weond_domain(&host) {
            return Ok(parsed);
        }
    }

    bail!(
        "refusing untrusted gate callback URL '{}'",
        redact_url_for_log(trimmed)
    )
}

/// Strips query parameters, fragments, and embedded userinfo from a URL before logging,
/// and sanitizes terminal control sequences.
#[allow(dead_code)]
pub fn redact_url_for_log(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Ok(mut parsed) = reqwest::Url::parse(trimmed) {
        parsed.set_query(None);
        parsed.set_fragment(None);
        let _ = parsed.set_password(None);
        let _ = parsed.set_username("");
        return crate::sanitize::sanitize_terminal_text(parsed.as_str());
    }

    let without_qf = trimmed.split(['?', '#']).next().unwrap_or("");
    let cleaned = if let Some((scheme, rest)) = without_qf.split_once("://") {
        let (auth, tail) = match rest.find('/') {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, ""),
        };
        let host_part = auth.rsplit_once('@').map_or(auth, |(_, h)| h);
        format!("{scheme}://{host_part}{tail}")
    } else {
        without_qf.to_string()
    };
    crate::sanitize::sanitize_terminal_text(&cleaned)
}

/// Safely extracts and sanitizes a structured REST error message from a JSON response body.
/// Returns `None` for empty, HTML, or non-JSON bodies, and bounds output length.
pub fn extract_rest_error_message(body: &[u8]) -> Option<String> {
    if body.is_empty() {
        return None;
    }
    let parsed: serde_json::Value = serde_json::from_slice(body).ok()?;
    let raw_msg = parsed
        .get("error")
        .and_then(|e| e.get("message"))
        .and_then(|m| m.as_str())
        .or_else(|| parsed.get("error").and_then(|e| e.as_str()))
        .or_else(|| parsed.get("message").and_then(|m| m.as_str()))?;

    let sanitized = crate::sanitize::sanitize_terminal_text(raw_msg);
    let trimmed = sanitized.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().count() > MAX_REST_ERROR_CHARS {
        let mut bounded: String = trimmed.chars().take(MAX_REST_ERROR_CHARS - 3).collect();
        bounded.push_str("...");
        Some(bounded)
    } else {
        Some(trimmed.to_string())
    }
}

/// Formats a non-2xx HTTP error without leaking raw HTML or unparsed JSON bodies.
pub fn format_rest_error(status: reqwest::StatusCode, body: &[u8]) -> String {
    match extract_rest_error_message(body) {
        Some(msg) => format!("HTTP {status}: {msg}"),
        None => format!("HTTP {status} (unexpected response body)"),
    }
}

/// Builds a hardened HTTP client that refuses redirects so Bearer tokens never leak off-origin.
pub fn build_client(timeout: Duration) -> Result<Client> {
    Client::builder()
        .timeout(timeout)
        .redirect(Policy::none())
        .user_agent(USER_AGENT)
        .build()
        .context("failed to initialize HTTP client")
}

/// For servers on this computer. A proxy from the environment would get the requests and answer with what runs on its
/// own side.
pub fn build_local_client(timeout: Duration) -> Result<Client> {
    Client::builder()
        .timeout(timeout)
        .redirect(Policy::none())
        .user_agent(USER_AGENT)
        .no_proxy()
        .build()
        .context("failed to initialize HTTP client")
}

/// Reads a response body up to MAX_RESPONSE_BYTES to guard against unbounded memory growth.
pub fn read_bounded_body(resp: Response) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    resp.take((MAX_RESPONSE_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .context("failed to read API response body")?;
    if buf.len() > MAX_RESPONSE_BYTES {
        bail!("API response exceeded maximum allowed size (4 MiB)");
    }
    Ok(buf)
}

/// Emits a verbose diagnostic line to stderr without touching stdout.
pub fn verbose_log(verbose: bool, message: &str) {
    if verbose {
        eprintln!(
            "[verbose] {}",
            crate::sanitize::sanitize_terminal_text(message)
        );
    }
}

/// Executes an authenticated GraphQL request against POST /req using a Bearer CLI token.
pub fn graphql_request(
    api_base: &str,
    access_token: &str,
    verbose: bool,
    operation_name: &str,
    query: &str,
    variables: serde_json::Value,
) -> Result<serde_json::Value> {
    let client = build_client(Duration::from_secs(30))?;
    let endpoint = format!("{api_base}/req");
    verbose_log(verbose, &format!("POST {endpoint} ({operation_name})"));
    let payload = serde_json::json!({
        "operationName": operation_name,
        "query": query,
        "variables": variables,
    });
    let resp = client
        .post(&endpoint)
        .bearer_auth(access_token)
        .json(&payload)
        .send()
        .context("failed to contact control plane API")?;

    let status = resp.status();
    verbose_log(
        verbose,
        &format!("POST {endpoint} -> HTTP {}", status.as_u16()),
    );
    let body = read_bounded_body(resp)?;
    if status == reqwest::StatusCode::UNAUTHORIZED {
        if let Ok(parsed_err) = serde_json::from_slice::<serde_json::Value>(&body) {
            let gql_code = parsed_err
                .get("errors")
                .and_then(|e| e.as_array())
                .and_then(|arr| arr.first())
                .and_then(|first| first.get("extensions"))
                .and_then(|ext| ext.get("code"))
                .and_then(|c| c.as_str());
            let rest_code = parsed_err
                .get("error")
                .and_then(|e| e.get("code"))
                .and_then(|c| c.as_str());
            if matches!(
                gql_code.or(rest_code),
                Some("github_not_connected" | "github_reauth_required" | "gitlab_reauth_required")
            ) {
                let detail = parsed_err
                    .get("errors")
                    .and_then(|e| e.as_array())
                    .and_then(|arr| arr.first())
                    .and_then(|first| first.get("message"))
                    .and_then(|m| m.as_str())
                    .or_else(|| {
                        parsed_err
                            .get("error")
                            .and_then(|e| e.get("message"))
                            .and_then(|m| m.as_str())
                    })
                    .unwrap_or("Connect your GitHub account to continue.");
                bail!(
                    "{} Connect GitHub in your Weond Account Settings (https://app.weond.com/settings) and try again.",
                    crate::sanitize::sanitize_terminal_text(detail)
                );
            }
        }
        return Err(crate::http::sign_in_again());
    }

    let parsed: serde_json::Value = serde_json::from_slice(&body)
        .with_context(|| format!("invalid JSON response (HTTP {})", status.as_u16()))?;

    if let Some(err_msg) = parsed
        .get("errors")
        .and_then(|e| e.as_array())
        .and_then(|arr| arr.first())
        .and_then(|first| first.get("message"))
        .and_then(|m| m.as_str())
    {
        return Err(api_failure(&parsed["errors"][0], err_msg));
    }

    if let Some(err_msg) = parsed
        .get("error")
        .and_then(|e| e.get("message"))
        .and_then(|m| m.as_str())
    {
        return Err(api_failure(&parsed["error"], err_msg));
    }

    if !status.is_success() {
        bail!("{}", format_rest_error(status, &body));
    }

    parsed
        .get("data")
        .cloned()
        .context("API response missing data field")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_api_urls() {
        assert_eq!(
            validate_api_base_url("https://api.weond.com/").unwrap(),
            "https://api.weond.com"
        );
        assert_eq!(
            validate_api_base_url("http://localhost:3000/").unwrap(),
            "http://localhost:3000"
        );
        assert_eq!(
            validate_api_base_url("http://127.0.0.1:3000").unwrap(),
            "http://127.0.0.1:3000"
        );
        assert!(validate_api_base_url("http://api.weond.com").is_err());
        assert!(validate_api_base_url("https://user:pass@api.weond.com").is_err());
        assert!(validate_api_base_url("ftp://api.weond.com").is_err());
    }

    #[test]
    fn graphql_request_extracts_rest_error_and_sanitizes_graphql_errors() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let handle = std::thread::spawn(move || {
            for idx in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let (status_line, body) = if idx == 0 {
                    (
                        "HTTP/1.1 403 Forbidden",
                        r#"{"error":{"code":"forbidden","message":"Role\u001b[31m denied"}}"#,
                    )
                } else {
                    (
                        "HTTP/1.1 200 OK",
                        r#"{"errors":[{"message":"bad\u001b[2J input"}]}"#,
                    )
                };
                let resp = format!(
                    "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(resp.as_bytes()).unwrap();
            }
        });

        let api_base = format!("http://{addr}");
        let err1 = graphql_request(
            &api_base,
            "tok",
            false,
            "Op1",
            "query { x }",
            serde_json::json!({}),
        )
        .unwrap_err();
        assert_eq!(err1.to_string(), "Role denied");

        let err2 = graphql_request(
            &api_base,
            "tok",
            false,
            "Op2",
            "query { y }",
            serde_json::json!({}),
        )
        .unwrap_err();
        assert_eq!(err2.to_string(), "bad input");

        handle.join().unwrap();
    }

    #[test]
    fn extract_and_format_rest_errors_safely() {
        assert_eq!(extract_rest_error_message(b""), None);
        assert_eq!(
            extract_rest_error_message(b"<html>502 Bad Gateway</html>"),
            None
        );
        assert_eq!(extract_rest_error_message(br#"{"status":"fail"}"#), None);
        assert_eq!(
            extract_rest_error_message(br#"{"error":{"message":"bad\u001b[31m input"}}"#)
                .as_deref(),
            Some("bad input")
        );
        assert_eq!(
            extract_rest_error_message(br#"{"error":"rate limited"}"#).as_deref(),
            Some("rate limited")
        );
        assert_eq!(
            extract_rest_error_message(br#"{"message":"not found"}"#).as_deref(),
            Some("not found")
        );

        let long_msg = "a".repeat(700);
        let long_json = format!(r#"{{"message":"{long_msg}"}}"#);
        let extracted = extract_rest_error_message(long_json.as_bytes()).unwrap();
        assert_eq!(extracted.chars().count(), MAX_REST_ERROR_CHARS);
        assert!(extracted.ends_with("..."));

        let formatted_json = format_rest_error(
            reqwest::StatusCode::FORBIDDEN,
            br#"{"error":{"message":"access denied"}}"#,
        );
        assert_eq!(formatted_json, "HTTP 403 Forbidden: access denied");

        let formatted_html = format_rest_error(
            reqwest::StatusCode::BAD_GATEWAY,
            b"<html><body><h1>502</h1>secret-internal</body></html>",
        );
        assert_eq!(
            formatted_html,
            "HTTP 502 Bad Gateway (unexpected response body)"
        );
        assert!(!formatted_html.contains("<html>"));
        assert!(!formatted_html.contains("secret-internal"));
    }

    #[test]
    fn validates_gate_callback_urls() {
        let ingress = "https://gate.weond.app";
        let api = "https://api.weond.com";

        assert!(
            validate_gate_callback_url("https://gate.weond.app/poll?gateId=g1", ingress, api)
                .is_ok()
        );
        assert!(validate_gate_callback_url("https://edge.weond.com/respond", ingress, api).is_ok());
        assert!(validate_gate_callback_url("https://weond.app/poll", ingress, api).is_ok());

        // Local dev loopback HTTP allowed only when matching ingress/api origin
        assert!(
            validate_gate_callback_url(
                "http://127.0.0.1:8787/poll",
                "http://127.0.0.1:8787",
                "http://127.0.0.1:3000"
            )
            .is_ok()
        );
        assert!(
            validate_gate_callback_url(
                "http://localhost:3000/respond",
                "http://127.0.0.1:8787",
                "http://localhost:3000"
            )
            .is_ok()
        );
        assert!(
            validate_gate_callback_url(
                "http://[::1]:8787/poll",
                "http://[::1]:8787",
                "http://127.0.0.1:3000"
            )
            .is_ok()
        );

        // Reject off-origin, non-HTTPS remote, embedded credentials, wrong loopback port
        assert!(validate_gate_callback_url("http://gate.weond.app/poll", ingress, api).is_err());
        assert!(validate_gate_callback_url("https://evil.example.com/poll", ingress, api).is_err());
        assert!(validate_gate_callback_url("https://evilweond.com/poll", ingress, api).is_err());
        assert!(
            validate_gate_callback_url("https://user:pass@gate.weond.app/poll", ingress, api)
                .is_err()
        );
        assert!(validate_gate_callback_url("https://@gate.weond.app/poll", ingress, api).is_err());
        assert!(
            validate_gate_callback_url(
                "http://127.0.0.1:9999/poll",
                "http://127.0.0.1:8787",
                "http://127.0.0.1:3000"
            )
            .is_err()
        );
        assert!(validate_gate_callback_url("ftp://gate.weond.app/poll", ingress, api).is_err());

        // The answer of a remote API cannot name this computer or vouch for a foreign host.
        for own in ["http://127.0.0.1:5432", "https://localhost:8443"] {
            assert!(validate_gate_callback_url(&format!("{own}/poll"), own, api).is_err());
        }
        assert!(
            validate_gate_callback_url(
                "https://evil.example.com/poll",
                "https://evil.example.com",
                api
            )
            .is_err()
        );
        assert!(
            validate_gate_callback_url(
                "https://gate.example.com/poll",
                "https://gate.example.com",
                "https://api.example.com"
            )
            .is_ok()
        );
    }

    #[test]
    fn redacts_urls_for_logging() {
        assert_eq!(
            redact_url_for_log(
                "https://user:secret@objects.githubusercontent.com/pkg.tar.gz?X-Amz-Credential=abc#frag"
            ),
            "https://objects.githubusercontent.com/pkg.tar.gz"
        );
        assert_eq!(
            redact_url_for_log("https://api.weond.com/v1/test?token=tok_123"),
            "https://api.weond.com/v1/test"
        );
        assert_eq!(
            redact_url_for_log("/api/gates/poll?gateId=1\x1b[31m#sec"),
            "/api/gates/poll"
        );
    }
}
