use crate::commands::{
    Context, ResolvedProject, enrich_projects_from_catalog, fetch_all_projects,
    fetch_project_detail, resolve_project, validate_build_command,
};
use crate::http::graphql_request;
use crate::sanitize::sanitize_terminal_text;
use anyhow::Result;
use serde_json::json;

fn list_background_workers(ctx: &Context, access_token: &str) -> Result<Vec<ResolvedProject>> {
    let mut projects = fetch_all_projects(ctx, access_token)?;
    enrich_projects_from_catalog(ctx, access_token, &mut projects)?;
    Ok(projects
        .into_iter()
        .filter(|p| super::is_background_worker_mode(&p.cf_mode))
        .collect())
}

pub fn run_list(ctx: &Context) -> Result<()> {
    let auth = ctx.resolve_auth()?;
    let workers = list_background_workers(ctx, auth.access_token.as_str())?;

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
    let is_worker = super::is_background_worker_mode(mode);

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
    let validated_start = match start_command {
        Some(raw) => {
            let clean = validate_build_command(raw, "--start-command")?;
            if clean.is_empty() { None } else { Some(clean) }
        }
        None => None,
    };

    let auth = ctx.resolve_auth()?;
    let project = resolve_project(ctx, auth.access_token.as_str(), project_slug)?;

    let mut input = serde_json::Map::new();
    input.insert("cfMode".to_string(), json!("background_worker"));
    input.insert("port".to_string(), json!(0));
    if let Some(cmd) = validated_start {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_background_workers_falls_back_to_workspace_catalog_when_cf_mode_omitted() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            for idx in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let body = if idx == 0 {
                    // Older /api/projects payload omitting cfMode
                    json!({
                        "data": {
                            "projects": [
                                { "id": "p-web", "slug": "web-app", "workspaceId": "ws-1" },
                                { "id": "p-bot", "slug": "discord-bot", "workspaceId": "ws-1" },
                                { "id": "p-legacy", "slug": "legacy-bot", "workspaceId": "ws-1" }
                            ]
                        }
                    })
                    .to_string()
                } else {
                    json!({
                        "data": {
                            "catalog": {
                                "projects": [
                                    { "id": "p-web", "slug": "web-app", "cfMode": "containers" },
                                    {
                                        "id": "p-bot",
                                        "slug": "discord-bot",
                                        "cfMode": "background_worker",
                                        "regionPolicy": "eu",
                                        "privateServiceHost": "discord-bot.internal",
                                        "activeDeploymentStatus": "ready"
                                    },
                                    {
                                        "id": "p-legacy",
                                        "slug": "legacy-bot",
                                        "cfMode": "background",
                                        "regionPolicy": "global",
                                        "privateServiceHost": "legacy-bot.internal",
                                        "activeDeploymentStatus": "ready"
                                    }
                                ]
                            }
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
        let workers = list_background_workers(&ctx, "tok_test").unwrap();
        assert_eq!(workers.len(), 2);
        assert_eq!(workers[0].id, "p-bot");
        assert_eq!(workers[0].slug, "discord-bot");
        assert_eq!(workers[0].cf_mode, "background_worker");
        assert_eq!(workers[0].region_policy, "eu");
        assert_eq!(workers[1].id, "p-legacy");
        assert_eq!(workers[1].slug, "legacy-bot");
        assert_eq!(workers[1].cf_mode, "background");
        handle.join().unwrap();
    }

    #[test]
    fn enable_rejects_shell_metacharacters_in_start_command() {
        let ctx = Context {
            api_base: "https://api.weond.com".into(),
            json: false,
            verbose: false,
            token_override: Some(zeroize::Zeroizing::new("tok_test".into())),
            token_source_hint: None,
        };
        let err = run_enable(&ctx, Some("my-bot"), Some("node bot.js; id")).unwrap_err();
        assert!(err.to_string().contains("disallowed shell metacharacters"));
    }
}
