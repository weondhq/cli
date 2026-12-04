use crate::commands::{Context, fetch_all_projects, fetch_project_detail, resolve_project};
use crate::http::graphql_request;
use crate::sanitize::sanitize_terminal_text;
use anyhow::Result;
use serde_json::json;

pub fn run_list(ctx: &Context) -> Result<()> {
    let auth = ctx.resolve_auth()?;
    let workers: Vec<_> = fetch_all_projects(ctx, auth.access_token.as_str())?
        .into_iter()
        .filter(|p| p.cf_mode.eq_ignore_ascii_case("background_worker"))
        .collect();

    if ctx.json {
        return ctx.print_json(&json!({ "workers": workers }));
    }

    if workers.is_empty() {
        println!(
            "No background_worker services found. Enable one with 'weonc workers enable -p <slug>'."
        );
        return Ok(());
    }

    println!("Background workers ({}):", workers.len());
    for w in workers {
        let status = w.active_deployment_status.as_deref().unwrap_or("idle");
        let region = if w.region_policy.is_empty() {
            "global"
        } else {
            w.region_policy.as_str()
        };
        let internal = if w.private_service_host.is_empty() {
            format!("{}.internal", w.slug)
        } else {
            w.private_service_host.clone()
        };
        println!(
            "  {:<24}  status={:<10} region={:<6} internal={}",
            sanitize_terminal_text(&w.slug),
            sanitize_terminal_text(status),
            sanitize_terminal_text(region),
            sanitize_terminal_text(&internal),
        );
    }
    Ok(())
}

pub fn run_status(ctx: &Context, project_slug: Option<&str>) -> Result<()> {
    let auth = ctx.resolve_auth()?;
    let project = resolve_project(ctx, auth.access_token.as_str(), project_slug)?;
    let detail = fetch_project_detail(ctx, auth.access_token.as_str(), &project)?;

    let mode = detail
        .get("cfMode")
        .and_then(|v| v.as_str())
        .unwrap_or("pages");
    let is_worker = mode.eq_ignore_ascii_case("background_worker");

    if ctx.json {
        return ctx.print_json(&json!({
            "project": project.slug,
            "cfMode": mode,
            "isBackgroundWorker": is_worker,
            "portless": is_worker,
            "alwaysOn": is_worker,
            "status": detail.get("activeDeploymentStatus").and_then(|v| v.as_str()).unwrap_or("idle"),
            "activeDeploymentId": detail.get("activeDeploymentId"),
            "startCommand": detail.get("startCommand"),
            "releaseCommand": detail.get("releaseCommand"),
            "regionPolicy": detail.get("regionPolicy").and_then(|v| v.as_str()).unwrap_or("global"),
            "privateServiceHost": detail.get("privateServiceHost").and_then(|v| v.as_str()).unwrap_or(""),
        }));
    }

    println!(
        "Worker status for '{}':",
        sanitize_terminal_text(&project.slug)
    );
    println!("  Mode:             {}", sanitize_terminal_text(mode));
    println!(
        "  Background mode:  {}",
        if is_worker {
            "enabled (always-on, portless)"
        } else {
            "disabled"
        }
    );
    println!(
        "  Deployment state: {}",
        sanitize_terminal_text(
            detail
                .get("activeDeploymentStatus")
                .and_then(|v| v.as_str())
                .unwrap_or("idle")
        )
    );
    println!(
        "  Start command:    {}",
        sanitize_terminal_text(
            detail
                .get("startCommand")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("—")
        )
    );
    println!(
        "  Release command:  {}",
        sanitize_terminal_text(
            detail
                .get("releaseCommand")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("—")
        )
    );
    println!(
        "  Region policy:    {}",
        sanitize_terminal_text(
            detail
                .get("regionPolicy")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("global")
        )
    );
    if let Some(internal) = detail
        .get("privateServiceHost")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        println!("  Private address:  {}", sanitize_terminal_text(internal));
    }
    Ok(())
}

pub fn run_enable(
    ctx: &Context,
    project_slug: Option<&str>,
    start_command: Option<&str>,
) -> Result<()> {
    let auth = ctx.resolve_auth()?;
    let project = resolve_project(ctx, auth.access_token.as_str(), project_slug)?;

    let mut input = serde_json::Map::new();
    input.insert("cfMode".to_string(), json!("background_worker"));
    input.insert("port".to_string(), json!(0));
    if let Some(cmd) = start_command.map(str::trim).filter(|s| !s.is_empty()) {
        input.insert("startCommand".to_string(), json!(cmd));
    }

    let data = graphql_request(
        &ctx.api_base,
        auth.access_token.as_str(),
        ctx.verbose,
        "UpdateProject",
        "mutation UpdateProject($id: UUID!, $input: PatchProjectInput!) { updateProject(id: $id, input: $input) { id } }",
        json!({
            "id": project.id,
            "input": input,
        }),
    )?;

    if ctx.json {
        return ctx.print_json(&json!({
            "project": project.slug,
            "cfMode": "background_worker",
            "port": 0,
            "updated": data.get("updateProject"),
        }));
    }

    println!(
        "Enabled background_worker mode for '{}' (portless, always-on).",
        sanitize_terminal_text(&project.slug)
    );
    println!(
        "Trigger a deployment to apply: weonc deploy {}",
        sanitize_terminal_text(&project.slug)
    );
    Ok(())
}

pub fn run_disable(ctx: &Context, project_slug: Option<&str>, port: u16) -> Result<()> {
    let auth = ctx.resolve_auth()?;
    let project = resolve_project(ctx, auth.access_token.as_str(), project_slug)?;

    let data = graphql_request(
        &ctx.api_base,
        auth.access_token.as_str(),
        ctx.verbose,
        "UpdateProject",
        "mutation UpdateProject($id: UUID!, $input: PatchProjectInput!) { updateProject(id: $id, input: $input) { id } }",
        json!({
            "id": project.id,
            "input": {
                "cfMode": "containers",
                "port": port,
            },
        }),
    )?;

    if ctx.json {
        return ctx.print_json(&json!({
            "project": project.slug,
            "cfMode": "containers",
            "port": port,
            "updated": data.get("updateProject"),
        }));
    }

    println!(
        "Switched '{}' back to HTTP containers mode (port {port}).",
        sanitize_terminal_text(&project.slug)
    );
    Ok(())
}
