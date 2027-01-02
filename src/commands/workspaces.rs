use crate::commands::Context;
use crate::config::{CliConfig, load_cli_config, save_cli_config};
use crate::http::graphql_request;
use crate::sanitize::sanitize_terminal_text;
use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceItem {
    pub id: String,
    #[serde(default)]
    pub public_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub slug: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub project_count: i64,
    #[serde(default)]
    pub max_projects: i64,
    #[serde(default)]
    pub max_concurrent_builds: i64,
}

pub fn fetch_workspaces(ctx: &Context, access_token: &str) -> Result<Vec<WorkspaceItem>> {
    let data = graphql_request(
        &ctx.api_base,
        access_token,
        ctx.verbose,
        "Workspaces",
        "query Workspaces { workspaces { id publicId name slug role projectCount maxProjects maxConcurrentBuilds } }",
        json!({}),
    )?;
    let raw = data.get("workspaces").cloned().unwrap_or_else(|| json!([]));
    let list: Vec<WorkspaceItem> =
        serde_json::from_value(raw).context("failed to decode workspaces list")?;
    Ok(list)
}

pub fn match_workspace<'a>(
    workspaces: &'a [WorkspaceItem],
    query: &str,
) -> Option<&'a WorkspaceItem> {
    let q = query.trim();
    if q.is_empty() {
        return None;
    }
    // An address can look like the ID of another workspace, so a real ID counts first.
    workspaces
        .iter()
        .find(|w| w.id == q)
        .or_else(|| {
            workspaces
                .iter()
                .find(|w| !w.public_id.is_empty() && w.public_id.eq_ignore_ascii_case(q))
        })
        .or_else(|| workspaces.iter().find(|w| w.slug.eq_ignore_ascii_case(q)))
}

/// The workspace for commands that name none: the saved one, or the oldest one that the user owns. A workspace that
/// someone else invited the user to is never taken by itself, because new projects and secrets would land there.
fn default_workspace<'a>(
    workspaces: &'a [WorkspaceItem],
    saved_id: Option<&str>,
    saved_slug: Option<&str>,
) -> Option<&'a WorkspaceItem> {
    let saved = |value: Option<&str>| {
        value
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
    };
    if let Some(id) = saved(saved_id) {
        return workspaces.iter().find(|w| w.id == id);
    }
    if let Some(slug) = saved(saved_slug) {
        return workspaces
            .iter()
            .find(|w| w.slug.eq_ignore_ascii_case(&slug));
    }
    match workspaces {
        [only] => Some(only),
        _ => workspaces
            .iter()
            .find(|w| w.role.eq_ignore_ascii_case("owner")),
    }
}

/// Resolves the active workspace using:
/// 1. Explicit `--workspace <id-or-slug>` flag
/// 2. Saved default workspace in `<config_dir>/weonc/config.json`
/// 3. The oldest workspace that the user owns, or the only one there is
pub fn resolve_workspace(
    ctx: &Context,
    access_token: &str,
    explicit: Option<&str>,
) -> Result<WorkspaceItem> {
    let workspaces = fetch_workspaces(ctx, access_token)?;
    if workspaces.is_empty() {
        bail!("no workspaces found for your account");
    }

    if let Some(target) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(found) = match_workspace(&workspaces, target) {
            return Ok(found.clone());
        }
        bail!(
            "workspace '{}' not found; run 'wec workspaces list' to see accessible workspaces",
            sanitize_terminal_text(target)
        );
    }

    let cfg = load_cli_config().unwrap_or_default();
    default_workspace(
        &workspaces,
        cfg.default_workspace_id.as_deref(),
        cfg.default_workspace_slug.as_deref(),
    )
    .cloned()
    .context(
        "choose a workspace: add --workspace <slug>, or save one with 'wec workspaces use <slug>'",
    )
}

pub fn run_list(ctx: &Context) -> Result<()> {
    let auth = ctx.resolve_auth()?;
    let workspaces = fetch_workspaces(ctx, auth.access_token.as_str())?;
    let cfg = load_cli_config().unwrap_or_default();

    let default_id = default_workspace(
        &workspaces,
        cfg.default_workspace_id.as_deref(),
        cfg.default_workspace_slug.as_deref(),
    )
    .map(|w| w.id.clone());

    if ctx.json {
        let items: Vec<serde_json::Value> = workspaces
            .iter()
            .map(|w| {
                json!({
                    "id": w.id,
                    "publicId": w.public_id,
                    "name": w.name,
                    "slug": w.slug,
                    "role": w.role,
                    "projectCount": w.project_count,
                    "maxProjects": w.max_projects,
                    "maxConcurrentBuilds": w.max_concurrent_builds,
                    "isDefault": default_id.as_deref() == Some(w.id.as_str()),
                })
            })
            .collect();
        return ctx.print_json(&json!({
            "defaultWorkspaceId": default_id,
            "workspaces": items,
        }));
    }

    if workspaces.is_empty() {
        println!("No workspaces found.");
        return Ok(());
    }

    let headers = ["DEFAULT", "ID", "SLUG", "NAME", "ROLE", "PROJECTS"];
    let rows: Vec<[String; 6]> = workspaces
        .iter()
        .map(|w| {
            let marker = if default_id.as_deref() == Some(w.id.as_str()) {
                "*"
            } else {
                ""
            };
            [
                marker.to_string(),
                sanitize_terminal_text(&w.id),
                sanitize_terminal_text(&w.slug),
                sanitize_terminal_text(&w.name),
                sanitize_terminal_text(&w.role),
                project_quota(w.project_count, w.max_projects),
            ]
        })
        .collect();

    let rows: Vec<Vec<String>> = rows.into_iter().map(Vec::from).collect();
    crate::ui::table(&headers, &rows);

    Ok(())
}

pub fn run_use(ctx: &Context, target: &str) -> Result<()> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        bail!("workspace ID or slug cannot be empty");
    }
    let auth = ctx.resolve_auth()?;
    let workspaces = fetch_workspaces(ctx, auth.access_token.as_str())?;
    let Some(chosen) = match_workspace(&workspaces, trimmed) else {
        bail!(
            "workspace '{}' not found; run 'wec workspaces list' to see accessible workspaces",
            sanitize_terminal_text(trimmed)
        );
    };

    let mut cfg: CliConfig = load_cli_config().unwrap_or_default();
    cfg.default_workspace_id = Some(chosen.id.clone());
    cfg.default_workspace_slug = Some(chosen.slug.clone());
    save_cli_config(&cfg)?;

    if ctx.json {
        return ctx.print_json(&json!({
            "defaultWorkspaceId": chosen.id,
            "slug": chosen.slug,
            "name": chosen.name,
            "role": chosen.role,
        }));
    }

    println!(
        "Default workspace set to '{}' ({}) [{}].",
        sanitize_terminal_text(&chosen.name),
        sanitize_terminal_text(&chosen.slug),
        sanitize_terminal_text(&chosen.id)
    );
    Ok(())
}

/// Plans without a project limit send zero or a negative maximum.
fn project_quota(count: i64, max: i64) -> String {
    if max <= 0 {
        return format!("{count} (unlimited)");
    }
    format!("{count}/{max}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace(id: &str, public_id: &str, slug: &str, role: &str) -> WorkspaceItem {
        serde_json::from_value(
            json!({ "id": id, "publicId": public_id, "name": slug, "slug": slug, "role": role }),
        )
        .unwrap()
    }

    #[test]
    fn an_invitation_never_becomes_the_default() {
        let all = [
            workspace("ws-1", "aaaaaaaaaa", "older-foreign", "admin"),
            workspace("ws-2", "bbbbbbbbbb", "mine", "owner"),
        ];
        assert_eq!(default_workspace(&all, None, None).unwrap().id, "ws-2");
        assert_eq!(
            default_workspace(&all, Some("ws-1"), None).unwrap().id,
            "ws-1"
        );
        // A saved workspace that is gone asks again, whatever its old address leads to now.
        assert!(default_workspace(&all, Some("ws-9"), Some("older-foreign")).is_none());
        assert!(default_workspace(&all[..1], None, None).is_some());
        let foreign = [all[0].clone(), all[0].clone()];
        assert!(default_workspace(&foreign, None, None).is_none());
    }

    #[test]
    fn an_address_that_looks_like_an_id_loses() {
        let all = [
            workspace("ws-1", "aaaaaaaaaa", "ws-2", "admin"),
            workspace("ws-3", "cccccccccc", "bbbbbbbbbb", "admin"),
            workspace("ws-2", "bbbbbbbbbb", "mine", "owner"),
        ];
        for query in ["ws-2", "bbbbbbbbbb", "mine"] {
            assert_eq!(match_workspace(&all, query).unwrap().id, "ws-2");
        }
        assert!(default_workspace(&all[..2], Some("ws-2"), None).is_none());
    }
}
