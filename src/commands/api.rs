use crate::commands::Context;
use crate::http::rest_request;
use anyhow::{Context as _, Result, bail};
use std::io::Read;

pub fn run(ctx: &Context, method: &str, path: &str, data: Option<&str>) -> Result<()> {
    let method = method.trim().to_ascii_uppercase();
    if !matches!(method.as_str(), "GET" | "POST" | "PUT" | "PATCH" | "DELETE") {
        bail!("use GET, POST, PUT, PATCH or DELETE");
    }
    let path = path.trim();
    let known = path.starts_with("/api/") || path == "/req" || path.starts_with("/req/");
    if !known || path.contains("..") || path.contains('#') {
        bail!("the path has to start with /api/ or /req, for example /api/projects");
    }
    let body = match data {
        None => None,
        Some(raw) => {
            let text = if raw == "-" {
                let mut text = String::new();
                std::io::stdin()
                    .take(2 * 1024 * 1024)
                    .read_to_string(&mut text)
                    .context("failed to read standard input")?;
                text
            } else if let Some(file) = raw.strip_prefix('@') {
                std::fs::read_to_string(file).with_context(|| format!("cannot read '{file}'"))?
            } else {
                raw.to_string()
            };
            Some(serde_json::from_str(&text).context("--data is not valid JSON")?)
        }
    };
    let auth = ctx.resolve_auth()?;
    let answer = rest_request(
        &ctx.api_base,
        auth.access_token.as_str(),
        ctx.verbose,
        &method,
        path,
        &[],
        body.as_ref(),
    )?;
    ctx.print_json(&answer)
}
