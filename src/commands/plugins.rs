use crate::commands::workspaces::resolve_workspace;
use crate::commands::{Context, resolve_project};
use crate::http::{build_client, read_bounded_body, verbose_log};
use crate::sanitize::sanitize_terminal_text;
use anyhow::{Context as _, Result, bail};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::time::Duration;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct PluginCatalogItem {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    category: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct PluginConnection {
    #[serde(default)]
    id: String,
    #[serde(default)]
    provider: String,
    #[serde(default)]
    auth_mode: String,
    #[serde(default)]
    account_label: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct PluginBinding {
    #[serde(default)]
    id: String,
    #[serde(default)]
    project_id: String,
    #[serde(default)]
    project_name: String,
    #[serde(default)]
    provider: String,
    #[serde(default)]
    resource_id: String,
    #[serde(default)]
    resource_name: String,
    #[serde(default)]
    environments: Vec<String>,
    #[serde(default)]
    env_prefix: String,
    #[serde(default)]
    managed_env_keys: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct PluginsCatalogEnvelope {
    #[serde(default)]
    catalog: Vec<PluginCatalogItem>,
    #[serde(default)]
    connections: Vec<PluginConnection>,
    #[serde(default)]
    bindings: Vec<PluginBinding>,
    #[serde(default)]
    can_manage: bool,
}

pub fn run_list(
    ctx: &Context,
    project_arg: Option<&str>,
    workspace_arg: Option<&str>,
) -> Result<()> {
    let auth = ctx.resolve_auth()?;
    let token = auth.access_token.as_str();

    let (ws_id, filter_project_id) =
        if let Some(proj_slug) = project_arg.map(str::trim).filter(|s| !s.is_empty()) {
            let proj = resolve_project(ctx, token, Some(proj_slug))?;
            let wid = if let Some(w) = workspace_arg.map(str::trim).filter(|s| !s.is_empty()) {
                resolve_workspace(ctx, token, Some(w))?.id
            } else if !proj.workspace_id.trim().is_empty() {
                proj.workspace_id
            } else {
                resolve_workspace(ctx, token, None)?.id
            };
            (wid, Some(proj.id))
        } else {
            (resolve_workspace(ctx, token, workspace_arg)?.id, None)
        };

    let encoded_ws = utf8_percent_encode(&ws_id, NON_ALPHANUMERIC).to_string();
    let url = format!(
        "{}/api/plugins/catalog?workspaceId={encoded_ws}",
        ctx.api_base
    );
    verbose_log(ctx.verbose, &format!("GET {url}"));

    let client = build_client(Duration::from_secs(15))?;
    let resp = client
        .get(&url)
        .bearer_auth(token)
        .send()
        .context("failed to list workspace plugins")?;
    let status = resp.status();
    let body = read_bounded_body(resp)?;
    if status == StatusCode::UNAUTHORIZED {
        bail!("session token is invalid or expired; run 'weonc connect' or check WEOND_TOKEN");
    }
    if status != StatusCode::OK {
        bail!(
            "failed to load plugins catalog (HTTP {}): {}",
            status.as_u16(),
            sanitize_terminal_text(&String::from_utf8_lossy(&body))
        );
    }

    let mut parsed: PluginsCatalogEnvelope =
        serde_json::from_slice(&body).context("failed to decode plugins catalog")?;
    if let Some(ref pid) = filter_project_id {
        parsed.bindings.retain(|b| &b.project_id == pid);
    }

    if ctx.json {
        return ctx.print_json(&json!({
            "workspaceId": ws_id,
            "canManage": parsed.can_manage,
            "catalog": parsed.catalog,
            "connections": parsed.connections,
            "bindings": parsed.bindings,
        }));
    }

    println!("Workspace Plugins:");
    for item in &parsed.catalog {
        let conn = parsed
            .connections
            .iter()
            .find(|c| c.provider.eq_ignore_ascii_case(&item.id));
        let status_label = match conn {
            Some(c) if !c.account_label.trim().is_empty() => {
                format!("connected ({})", sanitize_terminal_text(&c.account_label))
            }
            Some(_) => "connected".to_string(),
            None => "not connected".to_string(),
        };
        println!(
            "  - {:<16} {:<16} [{}]",
            sanitize_terminal_text(&item.id),
            sanitize_terminal_text(&item.name),
            status_label
        );
    }

    println!("\nProject Plugin Bindings ({}):", parsed.bindings.len());
    if parsed.bindings.is_empty() {
        println!("  (none)");
    } else {
        for b in &parsed.bindings {
            let envs = b
                .environments
                .iter()
                .map(|e| sanitize_terminal_text(e))
                .collect::<Vec<_>>()
                .join(",");
            println!(
                "  - {}  provider={}  resource={}  project={}  envs=[{}]",
                sanitize_terminal_text(&b.id),
                sanitize_terminal_text(&b.provider),
                sanitize_terminal_text(if b.resource_name.is_empty() {
                    &b.resource_id
                } else {
                    &b.resource_name
                }),
                sanitize_terminal_text(if b.project_name.is_empty() {
                    &b.project_id
                } else {
                    &b.project_name
                }),
                envs
            );
        }
    }

    Ok(())
}
