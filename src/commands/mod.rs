pub mod analytics;
pub mod connect;
pub mod create;
pub mod crons;
pub mod deploy;
pub mod disconnect;
pub mod domains;
pub mod env;
pub mod env_groups;
pub mod gate;
pub mod link;
pub mod logs;
pub mod plugins;
pub mod projects;
pub mod region;
pub mod rollback;
pub mod settings;
pub mod update;
pub mod usage;
pub mod whoami;
pub mod workers;
pub mod workspaces;

use crate::config::{ResolvedAuth, TokenSource, resolve_token_from};
use crate::http::{build_client, graphql_request, read_bounded_body, verbose_log};
use crate::sanitize::sanitize_terminal_text;
use anyhow::{Context as _, Result, bail};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::time::Duration;
use zeroize::Zeroizing;

#[derive(Debug, Clone)]
pub struct Context {
    pub api_base: String,
    pub json: bool,
    pub verbose: bool,
    pub token_override: Option<Zeroizing<String>>,
    pub token_source_hint: Option<TokenSource>,
}

impl Context {
    pub fn resolve_auth(&self) -> Result<ResolvedAuth> {
        resolve_token_from(
            self.token_override.as_deref().map(String::as_str),
            self.token_source_hint,
            None,
        )
    }

    pub fn print_json<T: Serialize>(&self, value: &T) -> Result<()> {
        let encoded = serde_json::to_string_pretty(value).context("failed to serialize JSON")?;
        println!("{encoded}");
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
struct ProjectsEnvelope {
    data: ProjectsListData,
}

#[derive(Debug, Deserialize)]
struct ProjectsListData {
    #[serde(default)]
    projects: Vec<ResolvedProject>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedProject {
    pub id: String,
    pub slug: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub workspace_id: String,
    #[serde(default)]
    pub cf_mode: String,
    #[serde(default)]
    pub region_policy: String,
    #[serde(default)]
    pub primary_host: String,
    #[serde(default)]
    pub private_service_host: String,
    #[serde(default)]
    pub active_deployment_id: Option<String>,
    #[serde(default)]
    pub active_deployment_status: Option<String>,
}

/// Fetches all projects accessible to the authenticated user via `/api/projects`.
pub fn fetch_all_projects(ctx: &Context, access_token: &str) -> Result<Vec<ResolvedProject>> {
    let endpoint = format!("{}/api/projects", ctx.api_base);
    verbose_log(ctx.verbose, &format!("GET {endpoint}"));
    let client = build_client(Duration::from_secs(20))?;
    let resp = client
        .get(&endpoint)
        .bearer_auth(access_token)
        .send()
        .context("failed to list projects")?;

    let status = resp.status();
    verbose_log(
        ctx.verbose,
        &format!("GET {endpoint} -> HTTP {}", status.as_u16()),
    );
    let body = read_bounded_body(resp)?;
    if status == StatusCode::UNAUTHORIZED {
        bail!("session token is invalid or expired; run 'weonc connect' or check WEOND_TOKEN");
    }
    if status != StatusCode::OK {
        bail!("failed to load projects (HTTP {})", status.as_u16());
    }

    let parsed: ProjectsEnvelope =
        serde_json::from_slice(&body).context("failed to decode projects list")?;
    Ok(parsed.data.projects)
}

fn find_project_preferring_workspace(
    projects: &[ResolvedProject],
    needle: &str,
    preferred_workspace_id: Option<&str>,
) -> Option<ResolvedProject> {
    if let Some(exact_id) = projects.iter().find(|p| p.id == needle) {
        return Some(exact_id.clone());
    }
    if let Some(ws_id) = preferred_workspace_id
        && let Some(ws_match) = projects
            .iter()
            .find(|p| p.slug.eq_ignore_ascii_case(needle) && p.workspace_id == ws_id)
    {
        return Some(ws_match.clone());
    }
    projects
        .iter()
        .find(|p| p.slug.eq_ignore_ascii_case(needle))
        .cloned()
}

/// Resolves a project slug (explicit argument or linked project file) to its full project record.
///
/// Linked commands prefer the saved project id from the link file. The project list already
/// includes ids, so a deleted project whose slug was reused is not selected by name.
/// When multiple workspaces share a slug, prefers the configured `default_workspace_id`.
pub fn resolve_project(
    ctx: &Context,
    access_token: &str,
    explicit_slug: Option<&str>,
) -> Result<ResolvedProject> {
    let projects = fetch_all_projects(ctx, access_token)?;
    let default_workspace_id = crate::config::load_cli_config()
        .ok()
        .and_then(|c| c.default_workspace_id)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    if let Some(explicit) = explicit_slug.map(str::trim).filter(|s| !s.is_empty()) {
        return find_project_preferring_workspace(
            &projects,
            explicit,
            default_workspace_id.as_deref(),
        )
        .with_context(|| format!("project '{explicit}' not found in your workspaces"));
    }

    let linked = link::load_linked_target()?
        .context("no project specified; pass a slug or run 'weonc link <slug>' first")?;
    if let Some(id) = linked
        .project_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Some(project) = projects.into_iter().find(|p| p.id == id) {
            return Ok(project);
        }
        bail!(
            "linked project '{}' (slug '{}') was not found; it may have been deleted. Run 'weonc link <slug>' to update the link",
            sanitize_terminal_text(id),
            sanitize_terminal_text(&linked.project_slug)
        );
    }

    let preferred_ws = linked
        .workspace_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(default_workspace_id.as_deref());
    let slug = linked.project_slug;
    find_project_preferring_workspace(&projects, &slug, preferred_ws)
        .with_context(|| format!("project '{slug}' not found in your workspaces"))
}

/// Fetches full project details (including runtime, releaseCommand, regionPolicy, deployments) via GraphQL WorkspaceCatalog.
pub fn fetch_project_detail(
    ctx: &Context,
    access_token: &str,
    project: &ResolvedProject,
) -> Result<serde_json::Value> {
    let data = graphql_request(
        &ctx.api_base,
        access_token,
        ctx.verbose,
        "WorkspaceCatalog",
        "query WorkspaceCatalog($workspaceId: UUID) { catalog(workspaceId: $workspaceId) { projects { id name slug productionBranch runtime deployProvider cfMode rootDir installCommand buildCommand startCommand releaseCommand outputDir port basePath healthcheckPath cpuLimit memoryLimit regionPolicy privateServiceHost primaryHost activeDeploymentId activeDeploymentStatus deployments { id status gitRef createdAt } } } }",
        json!({ "workspaceId": project.workspace_id }),
    )?;
    let projects = data
        .get("catalog")
        .and_then(|c| c.get("projects"))
        .and_then(|p| p.as_array())
        .context("missing catalog.projects response")?;
    projects
        .iter()
        .find(|p| p.get("id").and_then(|v| v.as_str()) == Some(project.id.as_str()))
        .cloned()
        .with_context(|| format!("project '{}' not found in workspace catalog", project.slug))
}
