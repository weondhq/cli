use crate::commands::Context;
use crate::http::{build_client, read_bounded_body, verbose_log};
use crate::sanitize::sanitize_terminal_text;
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

pub fn run(ctx: &Context, slug: Option<&str>, branch: Option<&str>) -> Result<()> {
    let clean_branch = branch.map(str::trim).filter(|s| !s.is_empty());
    if let Some(b) = clean_branch
        && (b.len() > 250 || b.contains("..") || b.chars().any(|c| c.is_control() || c == ' '))
    {
        bail!("invalid branch name");
    }

    let auth = ctx.resolve_auth()?;
    // The deploy route looks up by slug. When the directory is linked, resolve the saved
    // project id first so a reused slug cannot retarget the command, then call with the
    // current slug from that record.
    let resolved_slug = match slug.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => s.to_string(),
        None => crate::commands::resolve_project(ctx, auth.access_token.as_str(), None)?.slug,
    };
    let trimmed_slug = resolved_slug.as_str();
    let encoded_slug = utf8_percent_encode(trimmed_slug, NON_ALPHANUMERIC).to_string();
    let endpoint = format!("{}/api/projects/{encoded_slug}/deploy", ctx.api_base);
    verbose_log(ctx.verbose, &format!("POST {endpoint}"));

    let client = build_client(Duration::from_secs(30))?;
    let mut req = client
        .post(&endpoint)
        .bearer_auth(auth.access_token.as_str());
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

    if status == StatusCode::UNAUTHORIZED {
        bail!("session token is invalid or expired; run 'weonc connect' or check WEOND_TOKEN");
    }
    if status != StatusCode::OK && status != StatusCode::CREATED {
        bail!(
            "deployment failed (HTTP {}): {}",
            status.as_u16(),
            sanitize_terminal_text(&String::from_utf8_lossy(&body))
        );
    }

    let result: DeployEnvelope =
        serde_json::from_slice(&body).context("failed to decode deployment response")?;

    if ctx.json {
        return ctx.print_json(&json!({
            "project": trimmed_slug,
            "branch": clean_branch,
            "deploymentId": result.data.deployment_id,
            "previewUrl": result.data.project.preview_url,
        }));
    }

    let dep_id = sanitize_terminal_text(&result.data.deployment_id);
    let preview = sanitize_terminal_text(&result.data.project.preview_url);

    println!("Deployment triggered.");
    println!("  Project:       {}", sanitize_terminal_text(trimmed_slug));
    if let Some(b) = clean_branch {
        println!("  Branch:        {}", sanitize_terminal_text(b));
    }
    println!("  Deployment ID: {dep_id}");
    if !preview.is_empty() {
        println!("  Preview URL:   {preview}");
    }
    println!("\nFollow progress with: weonc logs {dep_id} --follow");
    Ok(())
}
