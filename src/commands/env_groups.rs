use crate::commands::workspaces::resolve_workspace;
use crate::commands::{Context, is_uuid_like, resolve_project};
use crate::http::{build_client, format_rest_error, read_bounded_body, verbose_log};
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
            "failed to load environment groups ({})",
            format_rest_error(status, &body)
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

fn resolve_group_workspace_id(
    ctx: &Context,
    token: &str,
    project: &super::ResolvedProject,
    workspace_arg: Option<&str>,
) -> Result<String> {
    if let Some(explicit_ws) = workspace_arg.map(str::trim).filter(|s| !s.is_empty()) {
        let resolved_ws = resolve_workspace(ctx, token, Some(explicit_ws))?;
        if !project.workspace_id.trim().is_empty() && resolved_ws.id != project.workspace_id {
            bail!(
                "project '{}' belongs to workspace '{}', which does not match --workspace '{}'",
                sanitize_terminal_text(&project.slug),
                sanitize_terminal_text(&project.workspace_id),
                sanitize_terminal_text(explicit_ws),
            );
        }
        Ok(resolved_ws.id)
    } else if !project.workspace_id.trim().is_empty() {
        Ok(project.workspace_id.clone())
    } else {
        Ok(resolve_workspace(ctx, token, None)?.id)
    }
}

fn resolve_group_id_for_mutation(
    groups: &[EnvGroupRecord],
    trimmed_group: &str,
    ws_id: &str,
) -> Result<String> {
    if let Some(found) = find_group(groups, trimmed_group) {
        return Ok(found.id.clone());
    }
    if is_uuid_like(trimmed_group) {
        return Ok(trimmed_group.to_string());
    }
    bail!(
        "environment group '{}' not found in workspace '{}'",
        sanitize_terminal_text(trimmed_group),
        sanitize_terminal_text(ws_id)
    );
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
    let ws_id = resolve_group_workspace_id(ctx, token, &project, workspace_arg)?;

    let groups_resp = fetch_env_groups(ctx, token, &ws_id)?;
    let group_id = resolve_group_id_for_mutation(&groups_resp.groups, trimmed_group, &ws_id)?;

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
            "failed to link environment group ({})",
            format_rest_error(status, &body)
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
    let ws_id = resolve_group_workspace_id(ctx, token, &project, workspace_arg)?;

    let groups_resp = fetch_env_groups(ctx, token, &ws_id)?;
    let group_id = resolve_group_id_for_mutation(&groups_resp.groups, trimmed_group, &ws_id)?;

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
            "failed to unlink environment group ({})",
            format_rest_error(status, &body)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_missing_non_uuid_group_name_while_allowing_uuid_fallback() {
        let groups = vec![EnvGroupRecord {
            id: "550e8400-e29b-41d4-a716-446655440000".into(),
            workspace_id: "ws-1".into(),
            name: "shared-db".into(),
            description: String::new(),
            variables: Vec::new(),
            linked_project_ids: Vec::new(),
            created_at: String::new(),
            updated_at: String::new(),
        }];

        assert_eq!(
            resolve_group_id_for_mutation(&groups, "shared-db", "ws-1").unwrap(),
            "550e8400-e29b-41d4-a716-446655440000"
        );
        assert_eq!(
            resolve_group_id_for_mutation(
                &groups,
                "11111111-1111-1111-1111-111111111111",
                "ws-1"
            )
            .unwrap(),
            "11111111-1111-1111-1111-111111111111"
        );
        assert!(
            resolve_group_id_for_mutation(&groups, "missing-group", "ws-1")
                .unwrap_err()
                .to_string()
                .contains("not found in workspace")
        );
    }

    #[test]
    fn rejects_workspace_mismatch_on_link() {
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
                    json!({
                        "data": {
                            "projects": [{
                                "id": "proj-1",
                                "slug": "my-app",
                                "workspaceId": "ws-1"
                            }]
                        }
                    })
                    .to_string()
                } else {
                    json!({
                        "data": {
                            "workspaces": [
                                { "id": "ws-1", "publicId": "ws1", "name": "One", "slug": "one", "role": "owner" },
                                { "id": "ws-2", "publicId": "ws2", "name": "Two", "slug": "two", "role": "owner" }
                            ]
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
        let err = run_link(&ctx, "shared-db", Some("my-app"), Some("two")).unwrap_err();
        assert!(err.to_string().contains("does not match --workspace"));
        handle.join().unwrap();
    }
}
