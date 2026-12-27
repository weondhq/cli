use crate::commands::logs::stream_build_logs_until_done;
use crate::commands::{Context, is_uuid_like, resolve_project, validate_branch_name};
use crate::http::{build_client, format_rest_error, read_bounded_body, verbose_log};
use crate::sanitize::sanitize_terminal_text;
use crate::ui;
use anyhow::{Context as _, Result, bail};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::StatusCode;
use serde::Deserialize;
use serde_json::json;
use std::time::Duration;

#[derive(Debug, Deserialize)]
struct DeployEnvelope {
    data: DeployData,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeployData {
    #[serde(default)]
    project: DeployProject,
    #[serde(default)]
    deployment_id: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeployProject {
    #[serde(default)]
    preview_url: String,
}

fn send_deploy_request(
    ctx: &Context,
    access_token: &str,
    slug: &str,
    clean_branch: Option<&str>,
) -> Result<(StatusCode, Vec<u8>)> {
    let encoded_slug = utf8_percent_encode(slug, NON_ALPHANUMERIC).to_string();
    let endpoint = format!("{}/api/projects/{encoded_slug}/deploy", ctx.api_base);
    verbose_log(ctx.verbose, &format!("POST {endpoint}"));

    let client = build_client(Duration::from_secs(30))?;
    let mut req = client.post(&endpoint).bearer_auth(access_token);
    if let Some(b) = clean_branch {
        req = req.json(&json!({ "branch": b }));
    }
    let resp = req.send().context("failed to trigger deployment")?;

    let status = resp.status();
    verbose_log(
        ctx.verbose,
        &format!("POST {endpoint} -> HTTP {}", status.as_u16()),
    );
    let body = read_bounded_body(resp)?;
    Ok((status, body))
}

pub fn run(ctx: &Context, slug: Option<&str>, branch: Option<&str>, wait: bool) -> Result<()> {
    let clean_branch = match branch {
        Some(raw) => Some(validate_branch_name(raw)?),
        None => None,
    };

    let auth = ctx.resolve_auth()?;
    let token = auth.access_token.as_str();
    let mut resolved_slug = match slug {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                bail!("project slug or ID cannot be empty");
            }
            if is_uuid_like(trimmed) {
                resolve_project(ctx, token, Some(trimmed))?.slug
            } else {
                trimmed.to_string()
            }
        }
        None => resolve_project(ctx, token, None)?.slug,
    };

    let (mut status, mut body) =
        send_deploy_request(ctx, token, &resolved_slug, clean_branch.as_deref())?;

    if status == StatusCode::NOT_FOUND
        && let Some(explicit) = slug.map(str::trim).filter(|s| !s.is_empty())
        && !is_uuid_like(explicit)
    {
        let resolved = resolve_project(ctx, token, Some(explicit))?;
        if resolved.slug != resolved_slug {
            resolved_slug = resolved.slug;
            let (retry_status, retry_body) =
                send_deploy_request(ctx, token, &resolved_slug, clean_branch.as_deref())?;
            status = retry_status;
            body = retry_body;
        }
    }

    let trimmed_slug = resolved_slug.as_str();

    if status == StatusCode::UNAUTHORIZED {
        return Err(crate::http::sign_in_again());
    }
    if status != StatusCode::OK && status != StatusCode::CREATED {
        bail!("deployment failed ({})", format_rest_error(status, &body));
    }

    let result: DeployEnvelope =
        serde_json::from_slice(&body).context("failed to decode deployment response")?;

    if ctx.json && !wait {
        return ctx.print_json(&json!({
            "project": trimmed_slug,
            "branch": clean_branch.as_deref(),
            "deploymentId": result.data.deployment_id,
            "previewUrl": result.data.project.preview_url,
        }));
    }
    if ctx.json {
        let status = stream_build_logs_until_done(ctx, token, &result.data.deployment_id)?;
        ctx.print_json(&json!({
            "project": trimmed_slug,
            "branch": clean_branch.as_deref(),
            "deploymentId": result.data.deployment_id,
            "previewUrl": result.data.project.preview_url,
            "status": status,
        }))?;
        return check_finished(&status);
    }

    let dep_id = sanitize_terminal_text(&result.data.deployment_id);
    let preview = sanitize_terminal_text(&result.data.project.preview_url);

    ui::success("Deployment triggered.");
    println!("  Project:       {}", sanitize_terminal_text(trimmed_slug));
    if let Some(ref b) = clean_branch {
        println!("  Branch:        {}", sanitize_terminal_text(b));
    }
    println!("  Deployment ID: {dep_id}");
    if !preview.is_empty() {
        println!("  Preview URL:   {preview}");
    }
    if wait {
        let status = stream_build_logs_until_done(ctx, token, &result.data.deployment_id)?;
        check_finished(&status)?;
        ui::success("The deployment is ready.");
        return Ok(());
    }
    println!("\nFollow progress with: wec logs {dep_id} --follow");
    Ok(())
}

fn check_finished(status: &str) -> Result<()> {
    // A project that holds production builds back ends with "staged".
    if matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "ready" | "staged"
    ) {
        return Ok(());
    }
    bail!(
        "the deployment finished with status '{}'",
        sanitize_terminal_text(status)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_leading_dash_branch_before_network() {
        let ctx = Context {
            api_base: "https://api.weond.com".into(),
            json: false,
            verbose: false,
            token_override: Some(zeroize::Zeroizing::new("tok_test".into())),
            token_source_hint: None,
        };
        let err = run(&ctx, Some("my-app"), Some("-u"), false).unwrap_err();
        assert!(err.to_string().contains("cannot start with '-'"));
    }

    #[test]
    fn resolves_project_uuid_before_posting_deploy() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            for idx in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap();
                let req_str = String::from_utf8_lossy(&buf[..n]);
                let body = if idx == 0 {
                    assert!(req_str.starts_with("GET /api/projects "));
                    json!({
                        "data": {
                            "projects": [{
                                "id": "550e8400-e29b-41d4-a716-446655440000",
                                "slug": "resolved-app",
                                "workspaceId": "ws-1"
                            }]
                        }
                    })
                    .to_string()
                } else {
                    assert!(req_str.contains("/api/projects/resolved"));
                    json!({
                        "data": {
                            "deploymentId": "dep-uuid-1",
                            "project": { "previewUrl": "https://resolved-app.weond.app" }
                        }
                    })
                    .to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(resp.as_bytes()).unwrap();
            }
        });

        let ctx = Context {
            api_base: format!("http://{addr}"),
            json: true,
            verbose: false,
            token_override: Some(zeroize::Zeroizing::new("tok_test".into())),
            token_source_hint: None,
        };
        run(
            &ctx,
            Some("550e8400-e29b-41d4-a716-446655440000"),
            Some("main"),
            false,
        )
        .unwrap();
        handle.join().unwrap();
    }
}
