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
pub struct EnvGroupVarSummary {
    pub key: String,
    #[serde(default)]
    pub environments: Vec<String>,
    #[serde(default)]
    pub updated_at: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvGroupRecord {
    pub id: String,
    pub workspace_id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub variables: Vec<EnvGroupVarSummary>,
    #[serde(default)]
    pub linked_project_ids: Vec<String>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EnvGroupsListResponse {
    #[serde(default)]
    groups: Vec<EnvGroupRecord>,
    #[serde(default)]
    can_manage: bool,
    #[serde(default)]
    role: String,
}

fn fetch_env_groups(
    ctx: &Context,
    access_token: &str,
    workspace_id: &str,
) -> Result<EnvGroupsListResponse> {
    let encoded_ws = utf8_percent_encode(workspace_id, NON_ALPHANUMERIC).to_string();
    let url = format!("{}/api/env-groups?workspaceId={encoded_ws}", ctx.api_base);
    verbose_log(ctx.verbose, &format!("GET {url}"));
    let client = build_client(Duration::from_secs(15))?;
    let resp = client
        .get(&url)
        .bearer_auth(access_token)
        .send()
        .context("failed to list environment groups")?;
    let status = resp.status();
    verbose_log(
        ctx.verbose,
        &format!("GET {url} -> HTTP {}", status.as_u16()),
    );
    let body = read_bounded_body(resp)?;
    if status == StatusCode::UNAUTHORIZED {
        bail!("session token is invalid or expired; run 'weonc connect' or check WEOND_TOKEN");
    }
    if status != StatusCode::OK {
        bail!(
            "failed to load environment groups (HTTP {}): {}",
            status.as_u16(),
            sanitize_terminal_text(&String::from_utf8_lossy(&body))
        );
    }
    serde_json::from_slice(&body).context("failed to decode environment groups response")
}

fn find_group<'a>(groups: &'a [EnvGroupRecord], query: &str) -> Option<&'a EnvGroupRecord> {
    let q = query.trim();
    groups
        .iter()
        .find(|g| g.id == q || g.name.eq_ignore_ascii_case(q))
}

pub fn run_list(ctx: &Context, workspace_arg: Option<&str>) -> Result<()> {
    let auth = ctx.resolve_auth()?;
    let token = auth.access_token.as_str();
    let ws = resolve_workspace(ctx, token, workspace_arg)?;
    let resp = fetch_env_groups(ctx, token, &ws.id)?;

    if ctx.json {
        return ctx.print_json(&json!({
            "workspaceId": ws.id,
            "canManage": resp.can_manage,
            "role": resp.role,
            "groups": resp.groups,
        }));
    }

    if resp.groups.is_empty() {
        println!(
            "No shared environment groups in workspace '{}' ({}).",
            sanitize_terminal_text(&ws.name),
            sanitize_terminal_text(&ws.slug)
        );
        return Ok(());
    }

    let headers = ["ID", "NAME", "VARS", "LINKED PROJECTS", "DESCRIPTION"];
    let rows: Vec<[String; 5]> = resp
        .groups
        .iter()
        .map(|g| {
            [
                sanitize_terminal_text(&g.id),
                sanitize_terminal_text(&g.name),
                g.variables.len().to_string(),
                g.linked_project_ids.len().to_string(),
                sanitize_terminal_text(&g.description),
            ]
        })
        .collect();

    let mut widths = headers.map(str::len);
    for row in &rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.chars().count());
        }
    }

    println!(
        "{:<w0$}  {:<w1$}  {:<w2$}  {:<w3$}  {}",
        headers[0],
        headers[1],
        headers[2],
        headers[3],
        headers[4],
        w0 = widths[0],
        w1 = widths[1],
        w2 = widths[2],
        w3 = widths[3],
    );
    for row in &rows {
        println!(
            "{:<w0$}  {:<w1$}  {:<w2$}  {:<w3$}  {}",
            row[0],
            row[1],
            row[2],
            row[3],
            row[4],
            w0 = widths[0],
            w1 = widths[1],
            w2 = widths[2],
            w3 = widths[3],
        );
    }

    Ok(())
}

pub fn run_get(ctx: &Context, group_target: &str, workspace_arg: Option<&str>) -> Result<()> {
    let trimmed = group_target.trim();
    if trimmed.is_empty() {
        bail!("environment group ID or name cannot be empty");
    }
    let auth = ctx.resolve_auth()?;
    let token = auth.access_token.as_str();
    let ws = resolve_workspace(ctx, token, workspace_arg)?;
    let resp = fetch_env_groups(ctx, token, &ws.id)?;
    let Some(group) = find_group(&resp.groups, trimmed) else {
        bail!(
            "environment group '{}' not found in workspace '{}'",
            sanitize_terminal_text(trimmed),
            sanitize_terminal_text(&ws.slug)
        );
    };

    if ctx.json {
        return ctx.print_json(group);
    }

    println!(
        "Environment Group: {} ({})",
        sanitize_terminal_text(&group.name),
        sanitize_terminal_text(&group.id)
    );
    if !group.description.trim().is_empty() {
        println!(
            "  Description:     {}",
            sanitize_terminal_text(&group.description)
        );
    }
    println!(
        "  Linked Projects: {}",
        if group.linked_project_ids.is_empty() {
            "(none)".to_string()
        } else {
            group
                .linked_project_ids
                .iter()
                .map(|id| sanitize_terminal_text(id))
                .collect::<Vec<_>>()
                .join(", ")
        }
    );
    println!("  Variables ({}):", group.variables.len());
    for v in &group.variables {
        let envs = v
            .environments
            .iter()
            .map(|e| sanitize_terminal_text(e))
            .collect::<Vec<_>>()
            .join(", ");
        println!("    - {} [{}]", sanitize_terminal_text(&v.key), envs);
    }

    Ok(())
}

pub fn run_link(
    ctx: &Context,
    group_target: &str,
    project_arg: Option<&str>,
    workspace_arg: Option<&str>,
) -> Result<()> {
    let trimmed_group = group_target.trim();
    if trimmed_group.is_empty() {
        bail!("environment group ID or name cannot be empty");
    }
    let auth = ctx.resolve_auth()?;
    let token = auth.access_token.as_str();
    let project = resolve_project(ctx, token, project_arg)?;

    let ws_id = if let Some(explicit_ws) = workspace_arg.map(str::trim).filter(|s| !s.is_empty()) {
        resolve_workspace(ctx, token, Some(explicit_ws))?.id
    } else if !project.workspace_id.trim().is_empty() {
        project.workspace_id.clone()
    } else {
        resolve_workspace(ctx, token, None)?.id
    };

    let groups_resp = fetch_env_groups(ctx, token, &ws_id)?;
    let group_id = find_group(&groups_resp.groups, trimmed_group)
        .map(|g| g.id.clone())
        .unwrap_or_else(|| trimmed_group.to_string());

    let encoded_gid = utf8_percent_encode(&group_id, NON_ALPHANUMERIC).to_string();
    let url = format!("{}/api/env-groups/{encoded_gid}/projects", ctx.api_base);
    verbose_log(ctx.verbose, &format!("POST {url}"));

    let client = build_client(Duration::from_secs(15))?;
    let resp = client
        .post(&url)
        .bearer_auth(token)
        .json(&json!({
            "projectIds": [project.id],
            "mode": "add",
        }))
        .send()
        .context("failed to link environment group to project")?;

    let status = resp.status();
    let body = read_bounded_body(resp)?;
    if status == StatusCode::UNAUTHORIZED {
        bail!("session token is invalid or expired; run 'weonc connect' or check WEOND_TOKEN");
    }
    if !status.is_success() {
        bail!(
            "failed to link environment group (HTTP {}): {}",
            status.as_u16(),
            sanitize_terminal_text(&String::from_utf8_lossy(&body))
        );
    }

    let parsed: serde_json::Value =
        serde_json::from_slice(&body).unwrap_or_else(|_| json!({"ok": true}));
    if ctx.json {
        return ctx.print_json(&json!({
            "ok": true,
            "groupId": group_id,
            "projectId": project.id,
            "projectSlug": project.slug,
            "linkedProjectIds": parsed.get("linkedProjectIds").cloned().unwrap_or_else(|| json!([project.id])),
        }));
    }

    println!(
        "Linked environment group '{}' to project '{}' ({}).",
        sanitize_terminal_text(&group_id),
        sanitize_terminal_text(&project.slug),
        sanitize_terminal_text(&project.id)
    );
    Ok(())
}

pub fn run_unlink(
    ctx: &Context,
    group_target: &str,
    project_arg: Option<&str>,
    workspace_arg: Option<&str>,
) -> Result<()> {
    let trimmed_group = group_target.trim();
    if trimmed_group.is_empty() {
        bail!("environment group ID or name cannot be empty");
    }
    let auth = ctx.resolve_auth()?;
    let token = auth.access_token.as_str();
    let project = resolve_project(ctx, token, project_arg)?;

    let ws_id = if let Some(explicit_ws) = workspace_arg.map(str::trim).filter(|s| !s.is_empty()) {
        resolve_workspace(ctx, token, Some(explicit_ws))?.id
    } else if !project.workspace_id.trim().is_empty() {
        project.workspace_id.clone()
    } else {
        resolve_workspace(ctx, token, None)?.id
    };

    let groups_resp = fetch_env_groups(ctx, token, &ws_id)?;
    let group_id = find_group(&groups_resp.groups, trimmed_group)
        .map(|g| g.id.clone())
        .unwrap_or_else(|| trimmed_group.to_string());

    let encoded_gid = utf8_percent_encode(&group_id, NON_ALPHANUMERIC).to_string();
    let encoded_pid = utf8_percent_encode(&project.id, NON_ALPHANUMERIC).to_string();
    let url = format!(
        "{}/api/env-groups/{encoded_gid}/projects/{encoded_pid}",
        ctx.api_base
    );
    verbose_log(ctx.verbose, &format!("DELETE {url}"));

    let client = build_client(Duration::from_secs(15))?;
    let resp = client
        .delete(&url)
        .bearer_auth(token)
        .send()
        .context("failed to unlink environment group from project")?;

    let status = resp.status();
    let body = read_bounded_body(resp)?;
    if status == StatusCode::UNAUTHORIZED {
        bail!("session token is invalid or expired; run 'weonc connect' or check WEOND_TOKEN");
    }
    if !status.is_success() {
        bail!(
            "failed to unlink environment group (HTTP {}): {}",
            status.as_u16(),
            sanitize_terminal_text(&String::from_utf8_lossy(&body))
        );
    }

    if ctx.json {
        return ctx.print_json(&json!({
            "ok": true,
            "unlinked": true,
            "groupId": group_id,
            "projectId": project.id,
            "projectSlug": project.slug,
        }));
    }

    println!(
        "Unlinked environment group '{}' from project '{}' ({}).",
        sanitize_terminal_text(&group_id),
        sanitize_terminal_text(&project.slug),
        sanitize_terminal_text(&project.id)
    );
    Ok(())
}
