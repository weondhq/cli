pub mod agents;
pub mod analytics;
pub mod api;
pub mod connect;
pub mod create;
pub mod crons;
pub mod deploy;
pub mod dev;
pub mod disconnect;
pub mod domains;
pub mod env;
pub mod env_groups;
pub mod gate;
pub mod link;
pub mod logs;
pub mod open;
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
use crate::http::{
    build_client, format_rest_error, graphql_request, read_bounded_body, verbose_log,
};
use crate::sanitize::{escape_json_controls, sanitize_terminal_text};
use anyhow::{Context as _, Result, bail};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{HashMap, HashSet};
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
        println!("{}", escape_json_controls(&encoded));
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
    #[serde(default)]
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
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub framework: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub base_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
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
        return Err(crate::http::sign_in_again());
    }
    if status != StatusCode::OK {
        bail!(
            "failed to load projects ({})",
            format_rest_error(status, &body)
        );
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
        .context("no project specified; pass a slug or run 'wec link <slug>' first")?;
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
            "linked project '{}' (slug '{}') was not found; it may have been deleted. Run 'wec link <slug>' to update the link",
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

pub(crate) fn is_background_worker_mode(mode: &str) -> bool {
    matches!(
        mode.trim().to_ascii_lowercase().as_str(),
        "background_worker" | "background-worker" | "worker_bg" | "background"
    )
}

pub(crate) fn is_uuid_like(raw: &str) -> bool {
    let bytes = raw.trim().as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (idx, &b) in bytes.iter().enumerate() {
        if matches!(idx, 8 | 13 | 18 | 23) {
            if b != b'-' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

pub(crate) fn validate_branch_name(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("branch name cannot be empty");
    }
    if trimmed.len() > 250 {
        bail!("branch name exceeds maximum length of 250 characters");
    }
    if trimmed.starts_with('-') {
        bail!("invalid branch name: cannot start with '-'");
    }
    if trimmed.contains("..") {
        bail!("invalid branch name: cannot contain '..'");
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        bail!("invalid branch name: cannot contain whitespace or control characters");
    }
    Ok(trimmed.to_string())
}

#[allow(dead_code)]
pub(crate) fn validate_build_command(raw: &str, flag_name: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.len() > 512 {
        bail!("{flag_name} exceeds maximum length of 512 characters");
    }
    // Allow "&&" command chaining while rejecting single "&", shell metacharacters, and control chars.
    let without_and = trimmed.replace("&&", " ");
    if without_and
        .chars()
        .any(|c| c.is_control() || matches!(c, ';' | '&' | '|' | '`' | '$' | '>' | '<'))
    {
        bail!("{flag_name} contains disallowed shell metacharacters");
    }
    Ok(trimmed.to_string())
}

#[allow(dead_code)]
pub(crate) fn validate_container_level(raw: &str) -> Result<String> {
    let clean = raw.trim().to_ascii_lowercase();
    if clean.is_empty() {
        bail!("container level cannot be empty");
    }
    match clean.as_str() {
        "level-nano" | "nano" | "lite" => Ok("level-nano".to_string()),
        "level-spark" | "spark" | "level-micro" | "micro" | "basic" => {
            Ok("level-spark".to_string())
        }
        "level-core" | "core" | "level-small" | "small" | "standard-1" => {
            Ok("level-core".to_string())
        }
        "level-pulse" | "pulse" | "level-medium" | "medium" | "standard-2" => {
            Ok("level-pulse".to_string())
        }
        "level-surge" | "surge" | "level-large" | "large" | "standard-3" => {
            Ok("level-surge".to_string())
        }
        "level-apex" | "apex" | "level-xl" | "xl" | "standard-4" => Ok("level-apex".to_string()),
        _ => bail!(
            "invalid container level '{}': must be one of level-nano, level-spark, level-core, level-pulse, level-surge, level-apex",
            sanitize_terminal_text(raw.trim())
        ),
    }
}

#[allow(dead_code)]
pub(crate) fn validate_env_key(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 128
        || !trimmed
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        bail!(
            "invalid environment variable key '{}'",
            sanitize_terminal_text(trimmed)
        );
    }
    Ok(trimmed.to_string())
}

pub(crate) fn extract_latest_deployment_id_from_detail(
    detail: &serde_json::Value,
) -> Option<String> {
    if let Some(active) = detail
        .get("activeDeploymentId")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(active.to_string());
    }
    let deployments = detail.get("deployments").and_then(|v| v.as_array())?;
    let mut best_id: Option<String> = None;
    let mut best_ts: Option<&str> = None;
    for dep in deployments {
        let Some(id) = dep
            .get("id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let ts = dep
            .get("createdAt")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        match (best_id.as_ref(), best_ts, ts) {
            (None, _, _) => {
                best_id = Some(id.to_string());
                best_ts = ts;
            }
            (Some(_), Some(cur), Some(cand)) if cand > cur => {
                best_id = Some(id.to_string());
                best_ts = Some(cand);
            }
            _ => {}
        }
    }
    best_id
}

pub(crate) fn resolve_project_latest_deployment_id(
    ctx: &Context,
    access_token: &str,
    project: &ResolvedProject,
) -> Result<Option<String>> {
    if let Some(dep_id) = project
        .active_deployment_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok(Some(dep_id.to_string()));
    }
    let detail = fetch_project_detail(ctx, access_token, project)?;
    Ok(extract_latest_deployment_id_from_detail(&detail))
}

pub(crate) fn enrich_projects_from_catalog(
    ctx: &Context,
    access_token: &str,
    projects: &mut [ResolvedProject],
) -> Result<()> {
    let mut missing_workspaces: Vec<Option<String>> = Vec::new();
    let mut seen_ws: HashSet<Option<String>> = HashSet::new();
    for p in projects.iter() {
        if !p.cf_mode.trim().is_empty() {
            continue;
        }
        let ws_key = {
            let t = p.workspace_id.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_string())
            }
        };
        if seen_ws.insert(ws_key.clone()) {
            missing_workspaces.push(ws_key);
        }
    }
    if missing_workspaces.is_empty() {
        return Ok(());
    }

    let mut catalog_by_id: HashMap<String, ResolvedProject> = HashMap::new();
    for ws in missing_workspaces {
        let vars = match ws.as_deref() {
            Some(id) => json!({ "workspaceId": id }),
            None => json!({ "workspaceId": serde_json::Value::Null }),
        };
        let data = graphql_request(
            &ctx.api_base,
            access_token,
            ctx.verbose,
            "WorkspaceCatalog",
            "query WorkspaceCatalog($workspaceId: UUID) { catalog(workspaceId: $workspaceId) { projects { id name slug cfMode regionPolicy privateServiceHost primaryHost activeDeploymentId activeDeploymentStatus } } }",
            vars,
        )?;
        let raw_projects = data
            .get("catalog")
            .and_then(|c| c.get("projects"))
            .cloned()
            .unwrap_or_else(|| json!([]));
        let parsed: Vec<ResolvedProject> = serde_json::from_value(raw_projects).unwrap_or_default();
        for item in parsed {
            if !item.id.trim().is_empty() {
                catalog_by_id.insert(item.id.clone(), item);
            }
        }
    }

    for p in projects.iter_mut() {
        if let Some(cat) = catalog_by_id.get(&p.id) {
            if p.cf_mode.trim().is_empty() && !cat.cf_mode.trim().is_empty() {
                p.cf_mode = cat.cf_mode.clone();
            }
            if p.region_policy.trim().is_empty() && !cat.region_policy.trim().is_empty() {
                p.region_policy = cat.region_policy.clone();
            }
            if p.private_service_host.trim().is_empty()
                && !cat.private_service_host.trim().is_empty()
            {
                p.private_service_host = cat.private_service_host.clone();
            }
            if p.primary_host.trim().is_empty() && !cat.primary_host.trim().is_empty() {
                p.primary_host = cat.primary_host.clone();
            }
            if p.active_deployment_id
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
                && cat
                    .active_deployment_id
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty())
            {
                p.active_deployment_id = cat.active_deployment_id.clone();
            }
            if p.active_deployment_status
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
                && cat
                    .active_deployment_status
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty())
            {
                p.active_deployment_status = cat.active_deployment_status.clone();
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_branch_names() {
        assert_eq!(validate_branch_name(" main ").unwrap(), "main");
        assert_eq!(
            validate_branch_name("feat/my_branch-1.0").unwrap(),
            "feat/my_branch-1.0"
        );
        assert!(validate_branch_name("").is_err());
        assert!(validate_branch_name("   ").is_err());
        assert!(validate_branch_name("-u").is_err());
        assert!(validate_branch_name("--upload-pack=evil").is_err());
        assert!(validate_branch_name("main..dev").is_err());
        assert!(validate_branch_name("feat branch").is_err());
        assert!(validate_branch_name("feat\nbranch").is_err());
        assert!(validate_branch_name("feat\0branch").is_err());
        assert!(validate_branch_name(&"a".repeat(251)).is_err());
        assert!(validate_branch_name(&"a".repeat(250)).is_ok());
    }

    #[test]
    fn validates_build_commands_matching_backend_rules() {
        assert_eq!(validate_build_command("", "--build-command").unwrap(), "");
        assert_eq!(
            validate_build_command("   ", "--build-command").unwrap(),
            ""
        );
        assert_eq!(
            validate_build_command("  tsc -b && vite build ", "--build-command").unwrap(),
            "tsc -b && vite build"
        );
        assert_eq!(
            validate_build_command("prisma generate && next build", "--release-command").unwrap(),
            "prisma generate && next build"
        );

        assert!(validate_build_command(&"x".repeat(513), "--build-command").is_err());
        for bad in [
            "npm run build; id",
            "npm run build & id",
            "npm run build | cat",
            "echo `whoami`",
            "echo $(whoami)",
            "echo hi > /tmp/x",
            "cat < /etc/passwd",
            "echo hi\nrm -rf /",
            "echo hi\rid",
            "echo hi\0id",
        ] {
            assert!(
                validate_build_command(bad, "--build-command").is_err(),
                "expected rejection for {bad:?}"
            );
        }
    }

    #[test]
    fn validates_and_normalizes_container_levels() {
        assert_eq!(
            validate_container_level("level-nano").unwrap(),
            "level-nano"
        );
        assert_eq!(validate_container_level(" nano ").unwrap(), "level-nano");
        assert_eq!(validate_container_level("LITE").unwrap(), "level-nano");
        assert_eq!(validate_container_level("spark").unwrap(), "level-spark");
        assert_eq!(validate_container_level("basic").unwrap(), "level-spark");
        assert_eq!(validate_container_level("core").unwrap(), "level-core");
        assert_eq!(
            validate_container_level("standard-1").unwrap(),
            "level-core"
        );
        assert_eq!(validate_container_level("pulse").unwrap(), "level-pulse");
        assert_eq!(validate_container_level("surge").unwrap(), "level-surge");
        assert_eq!(validate_container_level("apex").unwrap(), "level-apex");
        assert_eq!(
            validate_container_level("standard-4").unwrap(),
            "level-apex"
        );

        assert!(validate_container_level("").is_err());
        assert!(validate_container_level("   ").is_err());
        assert!(validate_container_level("level-mega").is_err());
    }

    #[test]
    fn validates_env_keys() {
        assert_eq!(validate_env_key(" API_URL ").unwrap(), "API_URL");
        assert_eq!(validate_env_key("_PRIVATE_1").unwrap(), "_PRIVATE_1");
        assert!(validate_env_key("").is_err());
        assert!(validate_env_key("1BAD").is_err());
        assert!(validate_env_key("BAD-KEY").is_err());
        assert!(validate_env_key("BAD KEY").is_err());
        assert!(validate_env_key(&"A".repeat(129)).is_err());
    }

    #[test]
    fn extracts_latest_deployment_id_from_detail() {
        let with_active = json!({
            "activeDeploymentId": "dep-active",
            "deployments": [{ "id": "dep-newer", "createdAt": "2026-12-09T00:00:00Z" }]
        });
        assert_eq!(
            extract_latest_deployment_id_from_detail(&with_active).as_deref(),
            Some("dep-active")
        );

        let queued_only = json!({
            "activeDeploymentId": null,
            "deployments": [
                { "id": "dep-old", "createdAt": "2026-12-08T00:00:00Z" },
                { "id": "dep-queued", "createdAt": "2026-12-09T12:00:00Z" }
            ]
        });
        assert_eq!(
            extract_latest_deployment_id_from_detail(&queued_only).as_deref(),
            Some("dep-queued")
        );

        let no_ts = json!({
            "deployments": [{ "id": "dep-first" }, { "id": "dep-second" }]
        });
        assert_eq!(
            extract_latest_deployment_id_from_detail(&no_ts).as_deref(),
            Some("dep-first")
        );

        let empty = json!({ "deployments": [] });
        assert_eq!(extract_latest_deployment_id_from_detail(&empty), None);
    }

    #[test]
    fn detects_uuid_like_strings() {
        assert!(is_uuid_like("550e8400-e29b-41d4-a716-446655440000"));
        assert!(is_uuid_like("550E8400-E29B-41D4-A716-446655440000"));
        assert!(!is_uuid_like("my-app"));
        assert!(!is_uuid_like("dep-99"));
        assert!(!is_uuid_like("550e8400-e29b-41d4-a716-44665544000z"));
    }

    #[test]
    fn recognizes_background_worker_mode_aliases() {
        for mode in [
            "background_worker",
            "background-worker",
            "worker_bg",
            "background",
            " Background ",
            "BACKGROUND_WORKER",
        ] {
            assert!(
                is_background_worker_mode(mode),
                "expected {mode:?} to be recognized as background worker mode"
            );
        }
        for mode in ["", "pages", "workers", "containers", "worker"] {
            assert!(
                !is_background_worker_mode(mode),
                "expected {mode:?} not to be treated as background worker mode"
            );
        }
    }
}
