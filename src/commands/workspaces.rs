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
    workspaces.iter().find(|w| {
        w.id == q
            || (!w.public_id.is_empty() && w.public_id.eq_ignore_ascii_case(q))
            || w.slug.eq_ignore_ascii_case(q)
    })
}

/// Resolves the active workspace using:
/// 1. Explicit `--workspace <id-or-slug>` flag
/// 2. Saved default workspace in `<config_dir>/weonc/config.json`
/// 3. First workspace returned by `Workspaces`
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
            "workspace '{}' not found; run 'weonc workspaces list' to see accessible workspaces",
            sanitize_terminal_text(target)
        );
    }

    if let Ok(cfg) = load_cli_config() {
        if let Some(ref def_id) = cfg.default_workspace_id
            && let Some(found) = match_workspace(&workspaces, def_id)
        {
            return Ok(found.clone());
        }
        if let Some(ref def_slug) = cfg.default_workspace_slug
            && let Some(found) = match_workspace(&workspaces, def_slug)
        {
            return Ok(found.clone());
        }
    }

    Ok(workspaces[0].clone())
}

pub fn run_list(ctx: &Context) -> Result<()> {
    let auth = ctx.resolve_auth()?;
    let workspaces = fetch_workspaces(ctx, auth.access_token.as_str())?;
    let cfg = load_cli_config().unwrap_or_default();

    let default_id = workspaces
        .iter()
        .find(|w| {
            cfg.default_workspace_id
                .as_deref()
                .is_some_and(|id| id == w.id)
                || cfg
                    .default_workspace_slug
                    .as_deref()
                    .is_some_and(|s| s.eq_ignore_ascii_case(&w.slug))
        })
        .or_else(|| workspaces.first())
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
                format!("{}/{}", w.project_count, w.max_projects),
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
        "{:<w0$}  {:<w1$}  {:<w2$}  {:<w3$}  {:<w4$}  {}",
        headers[0],
        headers[1],
        headers[2],
        headers[3],
        headers[4],
        headers[5],
        w0 = widths[0],
        w1 = widths[1],
        w2 = widths[2],
        w3 = widths[3],
        w4 = widths[4],
    );
    for row in &rows {
        println!(
            "{:<w0$}  {:<w1$}  {:<w2$}  {:<w3$}  {:<w4$}  {}",
            row[0],
            row[1],
            row[2],
            row[3],
            row[4],
            row[5],
            w0 = widths[0],
            w1 = widths[1],
            w2 = widths[2],
            w3 = widths[3],
            w4 = widths[4],
        );
    }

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
            "workspace '{}' not found; run 'weonc workspaces list' to see accessible workspaces",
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
