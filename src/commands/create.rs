use crate::cli::CreateArgs;
use crate::commands::Context;
use crate::commands::link::{git_remote_matches_repo, save_dot_weond_project_in_dir};
use crate::commands::logs::stream_build_logs_until_done;
use crate::commands::workspaces::resolve_workspace;
use crate::http::{
    build_client, format_rest_error, graphql_request, read_bounded_body, verbose_log,
};
use crate::sanitize::sanitize_terminal_text;
use crate::tui::{GitHubRepoChoice, select_github_repo};
use anyhow::{Context as _, Result, bail};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::io::Read;
use std::time::Duration;
use zeroize::{Zeroize, Zeroizing};

const MAX_ENV_FILE_BYTES: usize = 1024 * 1024; // 1 MiB

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RepoInspection {
    #[serde(default)]
    pub repo_full_name: String,
    #[serde(default)]
    pub default_branch: String,
    #[serde(default)]
    pub resolved_branch: String,
    #[serde(default)]
    pub framework: String,
    #[serde(default)]
    pub runtime: String,
    #[serde(default)]
    pub recommended_target: String,
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub install_command: Option<String>,
    #[serde(default)]
    pub build_command: Option<String>,
    #[serde(default)]
    pub start_command: Option<String>,
    #[serde(default)]
    pub output_dir: Option<String>,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub base_path: String,
}

#[derive(Debug, Deserialize)]
struct SlugCheckResponse {
    #[serde(default)]
    slug: String,
    #[serde(default)]
    status: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeployCreateResponse {
    #[serde(default)]
    project: CreatedProjectPayload,
    #[serde(default)]
    preview_url: String,
    #[serde(default)]
    deployment_id: String,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct CreatedProjectPayload {
    #[serde(default)]
    id: String,
    #[serde(default)]
    workspace_id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    slug: String,
    #[serde(default)]
    primary_host: String,
    #[serde(default)]
    active_deployment_id: Option<String>,
    #[serde(default)]
    deployments: Vec<CreatedDeploymentSummary>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct CreatedDeploymentSummary {
    #[serde(default)]
    id: String,
    #[serde(default)]
    status: String,
}

pub fn parse_owner_repo(raw: &str) -> Result<(String, String)> {
    let trimmed = raw.trim();
    if let Some(extracted) = crate::commands::link::extract_github_owner_repo(trimmed)
        && let Some((o, r)) = extracted.split_once('/')
    {
        validate_owner_repo(o, r)?;
        return Ok((o.to_string(), r.to_string()));
    }
    let clean = trimmed
        .trim_matches('/')
        .strip_suffix(".git")
        .unwrap_or(trimmed.trim_matches('/'));
    let mut parts = clean.split('/');
    let Some(owner) = parts.next() else {
        bail!("invalid repository '{trimmed}': expected owner/repo");
    };
    let Some(repo) = parts.next() else {
        bail!("invalid repository '{trimmed}': expected owner/repo");
    };
    if parts.next().is_some() {
        bail!("invalid repository '{trimmed}': expected owner/repo");
    }
    validate_owner_repo(owner, repo)?;
    Ok((owner.to_string(), repo.to_string()))
}

fn validate_owner_repo(owner: &str, repo: &str) -> Result<()> {
    let valid_owner = !owner.is_empty()
        && owner.len() <= 39
        && owner.as_bytes()[0].is_ascii_alphanumeric()
        && owner.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    let valid_repo = !repo.is_empty()
        && repo.len() <= 100
        && repo != "."
        && repo != ".."
        && repo
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if !valid_owner || !valid_repo {
        bail!(
            "invalid GitHub repository '{}/{}': expected valid owner/repo",
            sanitize_terminal_text(owner),
            sanitize_terminal_text(repo)
        );
    }
    Ok(())
}

pub fn normalize_project_slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_dash = false;
    for ch in raw.trim().chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() {
            out.push(lower);
            prev_dash = false;
        } else if !out.is_empty() && !prev_dash {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= 56 {
            break;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "weond-app".to_string()
    } else {
        out
    }
}

pub fn map_inspection_to_cf_mode(mode: &str, recommended_target: &str) -> &'static str {
    let m = mode.trim().to_ascii_lowercase();
    let rt = recommended_target.trim().to_ascii_lowercase();
    if matches!(
        m.as_str(),
        "background_worker" | "background-worker" | "worker_bg" | "background"
    ) {
        "background_worker"
    } else if m == "service" || m == "containers" || m == "container" || rt == "edge-containers" {
        "containers"
    } else if m == "workers" || m == "worker" || rt == "edge-functions" {
        "workers"
    } else {
        "pages"
    }
}

fn fetch_github_repos(ctx: &Context, access_token: &str) -> Result<Vec<GitHubRepoChoice>> {
    let data = graphql_request(
        &ctx.api_base,
        access_token,
        ctx.verbose,
        "GithubRepos",
        "query GithubRepos { githubRepos { id fullName private defaultBranch description language } }",
        json!({}),
    )?;
    let raw = data
        .get("githubRepos")
        .cloned()
        .unwrap_or_else(|| json!([]));
    let repos: Vec<GitHubRepoChoice> =
        serde_json::from_value(raw).context("failed to decode GitHub repositories")?;
    Ok(repos)
}

fn inspect_repository(
    ctx: &Context,
    access_token: &str,
    repo_full_name: &str,
    branch: Option<&str>,
    root_dir: Option<&str>,
) -> Result<RepoInspection> {
    let mut input = serde_json::Map::new();
    input.insert("provider".to_string(), json!("github"));
    input.insert("repoFullName".to_string(), json!(repo_full_name));
    if let Some(b) = branch.map(str::trim).filter(|s| !s.is_empty()) {
        input.insert("branch".to_string(), json!(b));
    }
    if let Some(r) = root_dir
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != ".")
    {
        input.insert("rootDir".to_string(), json!(r));
    }

    let data = graphql_request(
        &ctx.api_base,
        access_token,
        ctx.verbose,
        "InspectRepo",
        "query InspectRepo($input: InspectRepoInput!) { inspectRepo(input: $input) { repoFullName defaultBranch resolvedBranch framework runtime recommendedTarget mode installCommand buildCommand startCommand outputDir port basePath } }",
        json!({ "input": input }),
    )?;
    let raw = data
        .get("inspectRepo")
        .cloned()
        .context("missing inspectRepo field in API response")?;
    serde_json::from_value(raw).context("failed to decode repository inspection response")
}

fn resolve_available_slug(
    ctx: &Context,
    access_token: &str,
    base_candidate: &str,
    repo_owner: &str,
) -> Result<String> {
    let base = normalize_project_slug(base_candidate);
    let client = build_client(Duration::from_secs(15))?;

    let owner_clean = normalize_project_slug(repo_owner);
    let short_owner: String = owner_clean.chars().take(6).collect();
    let nanos_suffix = {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(1042);
        format!("{:04x}", n & 0xffff)
    };

    let mut candidates = vec![base.clone()];
    if !short_owner.is_empty() && short_owner != "weond-app" {
        candidates.push(normalize_project_slug(&format!("{base}-{short_owner}")));
    }
    candidates.push(normalize_project_slug(&format!("{base}-{nanos_suffix}")));
    candidates.push(normalize_project_slug(&format!(
        "{base}-app-{nanos_suffix}"
    )));

    for candidate in &candidates {
        let encoded = utf8_percent_encode(candidate, NON_ALPHANUMERIC).to_string();
        let endpoint = format!("{}/api/projects/slug-check?name={encoded}", ctx.api_base);
        verbose_log(ctx.verbose, &format!("GET {endpoint}"));
        let resp = client
            .get(&endpoint)
            .bearer_auth(access_token)
            .send()
            .context("failed to check project subdomain availability")?;
        let status = resp.status();
        let body = read_bounded_body(resp)?;
        if status == StatusCode::UNAUTHORIZED {
            bail!("session token is invalid or expired; run 'weonc connect' or check WEOND_TOKEN");
        }
        if status != StatusCode::OK {
            // Fall back to base candidate and let POST /api/projects/deploy allocate a unique slug.
            return Ok(candidate.clone());
        }
        if let Ok(parsed) = serde_json::from_slice::<SlugCheckResponse>(&body)
            && parsed.status.eq_ignore_ascii_case("available")
        {
            let clean = parsed.slug.trim();
            return Ok(if clean.is_empty() {
                candidate.clone()
            } else {
                clean.to_string()
            });
        }
    }

    Ok(candidates
        .last()
        .cloned()
        .unwrap_or_else(|| base.to_string()))
}

fn read_bounded_env_file(path: &std::path::Path) -> Result<Zeroizing<String>> {
    let sym_meta = std::fs::symlink_metadata(path)
        .with_context(|| format!("failed to inspect --env-file '{}'", path.display()))?;
    if sym_meta.file_type().is_symlink() {
        bail!("refusing symlinked --env-file '{}'", path.display());
    }
    if !sym_meta.file_type().is_file() {
        bail!("refusing non-regular --env-file '{}'", path.display());
    }
    if sym_meta.len() > MAX_ENV_FILE_BYTES as u64 {
        bail!(
            "--env-file '{}' exceeds maximum allowed size ({MAX_ENV_FILE_BYTES} bytes)",
            path.display()
        );
    }

    let file = std::fs::File::open(path)
        .with_context(|| format!("failed to open --env-file '{}'", path.display()))?;
    let meta = file
        .metadata()
        .with_context(|| format!("failed to inspect --env-file '{}'", path.display()))?;
    if !meta.file_type().is_file() {
        bail!("refusing non-regular --env-file '{}'", path.display());
    }

    let mut buf = Zeroizing::new(Vec::new());
    file.take((MAX_ENV_FILE_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .with_context(|| format!("failed to read --env-file '{}'", path.display()))?;
    if buf.len() > MAX_ENV_FILE_BYTES {
        bail!(
            "--env-file '{}' exceeds maximum allowed size ({MAX_ENV_FILE_BYTES} bytes)",
            path.display()
        );
    }

    let text = std::str::from_utf8(&buf)
        .with_context(|| format!("--env-file '{}' is not valid UTF-8", path.display()))?;
    Ok(Zeroizing::new(text.to_string()))
}

fn parse_env_pairs(pairs: &[String]) -> Result<BTreeMap<String, Zeroizing<String>>> {
    let mut map = BTreeMap::new();
    for raw in pairs {
        let Some((k, v)) = raw.split_once('=') else {
            bail!(
                "invalid --env '{}': expected KEY=VALUE format",
                sanitize_terminal_text(raw)
            );
        };
        let key = super::validate_env_key(k)?;
        map.insert(key, Zeroizing::new(v.to_string()));
    }
    Ok(map)
}

fn parse_env_file(path: &std::path::Path) -> Result<BTreeMap<String, Zeroizing<String>>> {
    let raw = read_bounded_env_file(path)?;
    let mut map = BTreeMap::new();
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let body = trimmed.strip_prefix("export ").unwrap_or(trimmed).trim();
        let Some((k, v)) = body.split_once('=') else {
            bail!(
                "invalid line {} in --env-file '{}': expected KEY=VALUE",
                idx + 1,
                path.display()
            );
        };
        let key = super::validate_env_key(k)?;
        map.insert(key, super::env::decode_dotenv_value(v));
    }
    Ok(map)
}

pub fn run(ctx: &Context, args: &CreateArgs) -> Result<()> {
    if let Some(ref raw_branch) = args.branch {
        super::validate_branch_name(raw_branch)?;
    }
    if let Some(ref cmd) = args.install_command {
        super::validate_build_command(cmd, "--install-command")?;
    }
    if let Some(ref cmd) = args.build_command {
        super::validate_build_command(cmd, "--build-command")?;
    }
    if let Some(ref cmd) = args.start_command {
        super::validate_build_command(cmd, "--start-command")?;
    }
    if let Some(ref cmd) = args.release_command {
        super::validate_build_command(cmd, "--release-command")?;
    }
    let validated_container_level = match args.container_level.as_deref() {
        Some(raw) => Some(super::validate_container_level(raw)?),
        None => None,
    };
    if args.port == Some(0)
        && let Some(mode) = args.mode
        && mode != crate::cli::EdgeModeArg::BackgroundWorker
    {
        bail!("--port 0 is only valid with --mode background_worker");
    }

    let root_dir = args
        .root_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(".");
    if root_dir.starts_with('/')
        || root_dir.contains('\\')
        || root_dir.split('/').any(|seg| seg == "..")
        || root_dir.chars().any(char::is_control)
    {
        bail!("--root-dir must be a relative path inside the repository");
    }
    if let Some(raw_out) = args
        .output_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && (raw_out.starts_with('/')
            || raw_out.contains('\\')
            || raw_out.split('/').any(|seg| seg == "..")
            || raw_out.chars().any(char::is_control))
    {
        bail!("--output-dir must be a relative path inside the repository");
    }

    let mut env_vars = match args.env_file.as_deref() {
        Some(path) => parse_env_file(path)?,
        None => BTreeMap::new(),
    };
    env_vars.extend(parse_env_pairs(&args.env)?);

    let auth = ctx.resolve_auth()?;
    let token = auth.access_token.as_str();

    // 1. Select repository (from --repo flag or interactive GitHub Repo Picker)
    let (repo_owner, repo_name, default_branch_hint) = if let Some(raw_repo) = args
        .repo
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let (owner, name) = parse_owner_repo(raw_repo)?;
        (owner, name, None)
    } else {
        if ctx.json {
            bail!("--repo <owner/name> is required when --json is enabled");
        }
        let repos = fetch_github_repos(ctx, token)?;
        if repos.is_empty() {
            bail!(
                "No GitHub repositories found on your Weond account. Connect GitHub or grant repository access in Weond Account Settings (https://app.weond.com/settings) and try again."
            );
        }
        let chosen = select_github_repo(&repos)?;
        let (owner, name) = parse_owner_repo(&chosen.full_name)?;
        (owner, name, Some(chosen.default_branch))
    };

    let repo_full_name = format!("{repo_owner}/{repo_name}");

    // 2. Resolve target workspace
    let workspace = resolve_workspace(ctx, token, args.workspace.as_deref())?;

    // 3. Inspect repository via POST /req (InspectRepo)
    let branch_for_inspect = args
        .branch
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(default_branch_hint.as_deref());

    let inspection = inspect_repository(
        ctx,
        token,
        &repo_full_name,
        branch_for_inspect,
        Some(root_dir),
    )?;

    let raw_branch = args
        .branch
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let b = inspection.resolved_branch.trim();
            (!b.is_empty()).then_some(b)
        })
        .or_else(|| {
            let b = inspection.default_branch.trim();
            (!b.is_empty()).then_some(b)
        })
        .or(default_branch_hint.as_deref())
        .unwrap_or("main");
    let branch = super::validate_branch_name(raw_branch)?;

    let framework = args
        .framework
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let f = inspection.framework.trim();
            (!f.is_empty()).then_some(f)
        })
        .unwrap_or("Auto")
        .to_string();

    let cf_mode = args
        .mode
        .map(|m| m.as_str().to_string())
        .unwrap_or_else(|| {
            map_inspection_to_cf_mode(&inspection.mode, &inspection.recommended_target).to_string()
        });

    let install_command = super::validate_build_command(
        args.install_command
            .as_deref()
            .or(inspection.install_command.as_deref())
            .unwrap_or(""),
        "--install-command",
    )?;

    let build_command = super::validate_build_command(
        args.build_command
            .as_deref()
            .or(inspection.build_command.as_deref())
            .unwrap_or(""),
        "--build-command",
    )?;

    let start_raw = args
        .start_command
        .as_deref()
        .or(inspection.start_command.as_deref())
        .unwrap_or("")
        .trim()
        .trim_matches('—')
        .trim();
    let start_command = super::validate_build_command(start_raw, "--start-command")?;

    let release_command = super::validate_build_command(
        args.release_command.as_deref().unwrap_or(""),
        "--release-command",
    )?;

    let output_dir = args
        .output_dir
        .as_deref()
        .or(inspection.output_dir.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("dist")
        .to_string();
    if output_dir.starts_with('/')
        || output_dir.contains('\\')
        || output_dir.split('/').any(|seg| seg == "..")
        || output_dir.chars().any(char::is_control)
    {
        bail!("--output-dir must be a relative path inside the repository");
    }

    if args.port == Some(0) && cf_mode != "background_worker" {
        bail!("--port 0 is only valid with --mode background_worker");
    }
    let port: Option<u16> = if cf_mode == "background_worker" {
        Some(args.port.unwrap_or(0))
    } else {
        args.port.or(inspection.port.filter(|p| *p > 0))
    };

    let base_path = inspection.base_path.trim().to_string();

    // 4. Display crisp summary of auto-detected configuration
    if !ctx.json {
        let runtime_suffix = if inspection.runtime.trim().is_empty() {
            String::new()
        } else {
            format!(" ({})", sanitize_terminal_text(&inspection.runtime))
        };
        let detected_mode_note = if inspection.mode.trim().is_empty() {
            cf_mode.clone()
        } else {
            format!("{cf_mode} ({})", sanitize_terminal_text(&inspection.mode))
        };
        println!("\nAuto-detected Configuration:");
        println!("  Repository:  {}", sanitize_terminal_text(&repo_full_name));
        println!(
            "  Workspace:   {} ({})",
            sanitize_terminal_text(&workspace.name),
            sanitize_terminal_text(&workspace.slug)
        );
        println!(
            "  Framework:   {}{runtime_suffix}",
            sanitize_terminal_text(&framework)
        );
        println!("  Mode:        {detected_mode_note}");
        println!("  Branch:      {}", sanitize_terminal_text(&branch));
        if root_dir != "." || args.root_dir.is_some() {
            println!("  Root dir:    {}", sanitize_terminal_text(root_dir));
        }
        println!(
            "  Build:       {}",
            if build_command.is_empty() {
                "(none)".to_string()
            } else {
                sanitize_terminal_text(&build_command)
            }
        );
        if !release_command.is_empty() {
            println!(
                "  Release:     {}",
                sanitize_terminal_text(&release_command)
            );
        }
        if cf_mode == "containers" || cf_mode == "background_worker" {
            let start_label = if start_command.is_empty() {
                "(container entrypoint)".to_string()
            } else {
                sanitize_terminal_text(&start_command)
            };
            let port_label = match port {
                Some(0) => "portless".to_string(),
                Some(p) => format!(":{p}"),
                None => ":8080".to_string(),
            };
            println!("  Start:       {start_label} ({port_label})");
        } else {
            println!("  Output:      {}", sanitize_terminal_text(&output_dir));
        }
    }

    // 5. Derive clean slug and check /api/projects/slug-check
    let desired_name = args
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&repo_name);
    let resolved_slug = resolve_available_slug(ctx, token, desired_name, &repo_owner)?;

    // 6. Call POST /api/projects/deploy
    let mut deploy_payload = serde_json::Map::new();
    deploy_payload.insert("gitProvider".into(), json!("github"));
    deploy_payload.insert("workspaceId".into(), json!(workspace.id));
    deploy_payload.insert("projectName".into(), json!(resolved_slug));
    deploy_payload.insert("repoOwner".into(), json!(repo_owner));
    deploy_payload.insert("repoName".into(), json!(repo_name));
    deploy_payload.insert("branch".into(), json!(branch));
    deploy_payload.insert("framework".into(), json!(framework));
    deploy_payload.insert("cfMode".into(), json!(cf_mode));
    deploy_payload.insert("rootDir".into(), json!(root_dir));
    deploy_payload.insert("installCommand".into(), json!(install_command));
    deploy_payload.insert("buildCommand".into(), json!(build_command));
    deploy_payload.insert("startCommand".into(), json!(start_command));
    deploy_payload.insert("releaseCommand".into(), json!(release_command));
    deploy_payload.insert("outputDir".into(), json!(output_dir));
    deploy_payload.insert("basePath".into(), json!(base_path));
    let mut env_obj = serde_json::Map::new();
    for (k, v) in &env_vars {
        env_obj.insert(k.clone(), json!(v.as_str()));
    }
    deploy_payload.insert("envVars".into(), serde_json::Value::Object(env_obj));
    if let Some(p) = port {
        deploy_payload.insert("port".into(), json!(p));
    }
    if let Some(reg) = args.region {
        deploy_payload.insert("regionPolicy".into(), json!(reg.as_str()));
    }
    if let Some(ref lvl) = validated_container_level {
        deploy_payload.insert("containerLevel".into(), json!(lvl));
    }

    let deploy_url = format!("{}/api/projects/deploy", ctx.api_base);
    verbose_log(ctx.verbose, &format!("POST {deploy_url}"));
    let client = build_client(Duration::from_secs(45))?;
    let send_res = client
        .post(&deploy_url)
        .bearer_auth(token)
        .json(&deploy_payload)
        .send();

    if let Some(serde_json::Value::Object(mut env_map)) = deploy_payload.remove("envVars") {
        for (_, val) in env_map.iter_mut() {
            if let serde_json::Value::String(s) = val {
                s.zeroize();
            }
        }
    }
    drop(env_vars);

    let resp = send_res.context("failed to provision and deploy project")?;

    let status = resp.status();
    verbose_log(
        ctx.verbose,
        &format!("POST {deploy_url} -> HTTP {}", status.as_u16()),
    );
    let body = read_bounded_body(resp)?;
    if status == StatusCode::UNAUTHORIZED {
        if let Ok(parsed_err) = serde_json::from_slice::<serde_json::Value>(&body)
            && let Some(code) = parsed_err
                .get("error")
                .and_then(|e| e.get("code"))
                .and_then(|c| c.as_str())
            && matches!(code, "github_not_connected" | "github_reauth_required")
        {
            bail!(
                "GitHub authorization is required to deploy repositories. Connect GitHub in your Weond Account Settings (https://app.weond.com/settings) and try again."
            );
        }
        bail!("session token is invalid or expired; run 'weonc connect' or check WEOND_TOKEN");
    }
    if status != StatusCode::OK && status != StatusCode::CREATED {
        bail!(
            "project creation failed ({})",
            format_rest_error(status, &body)
        );
    }

    let created: DeployCreateResponse =
        serde_json::from_slice(&body).context("failed to decode project deploy response")?;

    let final_slug = if created.project.slug.trim().is_empty() {
        resolved_slug
    } else {
        created.project.slug.trim().to_string()
    };
    let project_id = created.project.id.trim().to_string();
    let deployment_id = created
        .project
        .active_deployment_id
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            created
                .project
                .deployments
                .first()
                .map(|d| d.id.as_str())
                .filter(|s| !s.trim().is_empty())
        })
        .or_else(|| {
            let d = created.deployment_id.trim();
            (!d.is_empty()).then_some(d)
        })
        .unwrap_or("")
        .to_string();

    let live_url = if !created.preview_url.trim().is_empty() {
        created.preview_url.trim().to_string()
    } else if !created.project.primary_host.trim().is_empty() {
        let host = created.project.primary_host.trim();
        if host.starts_with("http://") || host.starts_with("https://") {
            host.to_string()
        } else if host.ends_with(".localhost") || host == "localhost" {
            format!("http://{host}")
        } else {
            format!("https://{host}")
        }
    } else {
        format!("https://{final_slug}.weond.app")
    };

    // 7. Automatically write .weond/project.json if --link or .git/config matches owner/repo.
    // A failed write must not undo project creation, but it must be visible.
    let mut linked_file: Option<String> = None;
    let mut link_error: Option<String> = None;
    match std::env::current_dir() {
        Ok(cwd) => {
            if args.link || git_remote_matches_repo(&cwd, &repo_full_name) {
                match save_dot_weond_project_in_dir(
                    &cwd,
                    &final_slug,
                    &project_id,
                    Some(&workspace.id),
                ) {
                    Ok(_) => linked_file = Some(".weond/project.json".to_string()),
                    Err(err) => warn_link_not_written(&format!("{err:#}"), &mut link_error),
                }
            }
        }
        Err(err) if args.link => {
            warn_link_not_written(
                &format!("unable to determine current directory: {err}"),
                &mut link_error,
            );
        }
        Err(_) => {}
    }

    if !ctx.json {
        println!(
            "\nCreated project '{}' ({})",
            sanitize_terminal_text(&final_slug),
            sanitize_terminal_text(&project_id)
        );
        if !deployment_id.is_empty() {
            println!(
                "  Deployment ID: {}",
                sanitize_terminal_text(&deployment_id)
            );
        }
        if let Some(ref lf) = linked_file {
            println!("  Linked:        {lf}");
        }
    }

    // 8. Stream live build logs unless --no-wait is passed
    let mut final_status = "queued".to_string();
    let mut deploy_failed = false;
    if !args.no_wait && !deployment_id.is_empty() {
        final_status = stream_build_logs_until_done(ctx, token, &deployment_id)?;
        let st_lower = final_status.trim().to_ascii_lowercase();
        if st_lower != "ready" {
            deploy_failed = true;
        }
    }

    if ctx.json {
        let mut payload = json!({
            "project": {
                "id": project_id,
                "slug": final_slug,
                "name": if created.project.name.is_empty() { final_slug.clone() } else { created.project.name },
                "workspaceId": workspace.id,
                "repoFullName": repo_full_name,
                "branch": branch,
                "framework": framework,
                "cfMode": cf_mode,
            },
            "deploymentId": deployment_id,
            "status": final_status,
            "url": live_url,
            "linked": linked_file.is_some(),
            "linkedFile": linked_file,
        });
        if let Some(err) = link_error {
            payload["linkError"] = json!(err);
        }
        ctx.print_json(&payload)?;
        if deploy_failed {
            bail!(
                "initial deployment '{}' finished with status '{}'",
                sanitize_terminal_text(&deployment_id),
                sanitize_terminal_text(&final_status)
            );
        }
        return Ok(());
    }

    if deploy_failed {
        bail!(
            "initial deployment '{}' finished with status '{}'",
            sanitize_terminal_text(&deployment_id),
            sanitize_terminal_text(&final_status)
        );
    }

    if args.no_wait {
        println!("\nDeployment queued. Live URL once ready:");
        println!("  {}", sanitize_terminal_text(&live_url));
        if !deployment_id.is_empty() {
            println!(
                "  Stream logs: weonc logs {} --follow",
                sanitize_terminal_text(&deployment_id)
            );
        }
    } else {
        println!("\n✔ Live at: {}", sanitize_terminal_text(&live_url));
    }

    Ok(())
}

fn warn_link_not_written(err: &str, link_error: &mut Option<String>) {
    eprintln!(
        "warning: project was created but the local link file was not written: {}",
        sanitize_terminal_text(err)
    );
    *link_error = Some(err.to_string());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_owner_repo_variants_and_rejects_traversal() {
        assert_eq!(
            parse_owner_repo("weondhq/my-app").unwrap(),
            ("weondhq".to_string(), "my-app".to_string())
        );
        assert_eq!(
            parse_owner_repo("https://github.com/weondhq/my-app.git").unwrap(),
            ("weondhq".to_string(), "my-app".to_string())
        );
        assert_eq!(
            parse_owner_repo("git@github.com:weondhq/my-app.git").unwrap(),
            ("weondhq".to_string(), "my-app".to_string())
        );
        assert!(parse_owner_repo("only-owner").is_err());
        assert!(parse_owner_repo("owner/..").is_err());
        assert!(parse_owner_repo("owner/a/b").is_err());
    }

    #[test]
    fn normalizes_slugs_and_maps_cf_modes() {
        assert_eq!(normalize_project_slug("My_Cool.App!!"), "my-cool-app");
        assert_eq!(normalize_project_slug("---"), "weond-app");

        assert_eq!(map_inspection_to_cf_mode("static", "edge-pages"), "pages");
        assert_eq!(
            map_inspection_to_cf_mode("service", "edge-containers"),
            "containers"
        );
        assert_eq!(
            map_inspection_to_cf_mode("workers", "edge-functions"),
            "workers"
        );
        assert_eq!(
            map_inspection_to_cf_mode("background_worker", ""),
            "background_worker"
        );
    }

    fn base_create_args() -> CreateArgs {
        CreateArgs {
            repo: Some("weondhq/my-app".into()),
            name: None,
            branch: None,
            workspace: None,
            root_dir: None,
            framework: None,
            mode: None,
            install_command: None,
            build_command: None,
            start_command: None,
            release_command: None,
            output_dir: None,
            port: None,
            region: None,
            container_level: None,
            env: Vec::new(),
            env_file: None,
            link: false,
            no_wait: false,
        }
    }

    fn offline_ctx() -> Context {
        Context {
            api_base: "https://api.weond.com".into(),
            json: false,
            verbose: false,
            token_override: Some(Zeroizing::new("tok_test".into())),
            token_source_hint: None,
        }
    }

    #[test]
    fn env_file_rejects_non_regular_and_oversized_files() {
        let tmp = tempfile::tempdir().unwrap();

        let dir_path = tmp.path().join("envdir");
        std::fs::create_dir_all(&dir_path).unwrap();
        let dir_err = parse_env_file(&dir_path).unwrap_err();
        assert!(dir_err.to_string().contains("non-regular --env-file"));

        let big_path = tmp.path().join("big.env");
        let oversized = vec![b'A'; MAX_ENV_FILE_BYTES + 1];
        std::fs::write(&big_path, &oversized).unwrap();
        let big_err = parse_env_file(&big_path).unwrap_err();
        assert!(big_err.to_string().contains("exceeds maximum allowed size"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let real_env = tmp.path().join("real.env");
            std::fs::write(&real_env, "API_KEY=secret\n").unwrap();
            let sym_env = tmp.path().join("sym.env");
            symlink(&real_env, &sym_env).unwrap();
            let sym_err = parse_env_file(&sym_env).unwrap_err();
            assert!(sym_err.to_string().contains("symlinked --env-file"));
        }

        let valid_env = tmp.path().join("valid.env");
        std::fs::write(
            &valid_env,
            "export API_KEY=\"val123\"\n# comment\nPORT=8080\n",
        )
        .unwrap();
        let parsed = parse_env_file(&valid_env).unwrap();
        assert_eq!(parsed.get("API_KEY").map(|s| s.as_str()), Some("val123"));
        assert_eq!(parsed.get("PORT").map(|s| s.as_str()), Some("8080"));
    }

    #[test]
    fn env_file_written_by_env_pull_keeps_every_value() {
        let stored: BTreeMap<String, Zeroizing<String>> = [
            ("DOLLAR", "pa$$word"),
            ("QUOTE", "a\"b'c"),
            ("PEM", "-----BEGIN-----\nline\n-----END-----"),
            ("SLASH", r"c:\new\table"),
            ("HASH", "a #b"),
            ("SPACES", "  padded  "),
            ("EMPTY", ""),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), Zeroizing::new(v.to_string())))
        .collect();
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".env.local");
        let written = crate::commands::env::serialize_dotenv(&stored, Some("pulled"));
        std::fs::write(&path, written.as_bytes()).unwrap();

        assert_eq!(parse_env_file(&path).unwrap(), stored);
    }

    #[test]
    fn rejects_invalid_create_flags_before_network() {
        let ctx = offline_ctx();

        let mut args = base_create_args();
        args.mode = Some(crate::cli::EdgeModeArg::Containers);
        args.port = Some(0);
        assert!(
            run(&ctx, &args)
                .unwrap_err()
                .to_string()
                .contains("--port 0")
        );

        let mut args = base_create_args();
        args.branch = Some("-u".into());
        assert!(
            run(&ctx, &args)
                .unwrap_err()
                .to_string()
                .contains("cannot start with '-'")
        );

        let mut args = base_create_args();
        args.branch = Some("main..dev".into());
        assert!(run(&ctx, &args).unwrap_err().to_string().contains(".."));

        for bad_cmd in ["echo hi; id", "echo $(id)", "echo hi | cat"] {
            for field in ["install", "build", "start", "release"] {
                let mut args = base_create_args();
                match field {
                    "install" => args.install_command = Some(bad_cmd.into()),
                    "build" => args.build_command = Some(bad_cmd.into()),
                    "start" => args.start_command = Some(bad_cmd.into()),
                    _ => args.release_command = Some(bad_cmd.into()),
                }
                assert!(
                    run(&ctx, &args)
                        .unwrap_err()
                        .to_string()
                        .contains("disallowed shell metacharacters"),
                    "expected metacharacter error for {field}={bad_cmd:?}"
                );
            }
        }

        let mut args = base_create_args();
        args.container_level = Some("level-mega".into());
        assert!(
            run(&ctx, &args)
                .unwrap_err()
                .to_string()
                .contains("invalid container level")
        );

        let mut args = base_create_args();
        args.env = vec!["1INVALID=val".into()];
        assert!(
            run(&ctx, &args)
                .unwrap_err()
                .to_string()
                .contains("invalid environment variable key")
        );
    }

    #[test]
    fn json_mode_returns_error_after_failed_initial_deployment() {
        use std::io::Write;
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let handle = std::thread::spawn(move || {
            for idx in 0..5 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 8192];
                let _ = stream.read(&mut buf);
                let body = match idx {
                    // 0: Workspaces
                    0 => json!({
                        "data": {
                            "workspaces": [{
                                "id": "ws-1",
                                "publicId": "ws_1",
                                "name": "Acme",
                                "slug": "acme",
                                "role": "owner"
                            }]
                        }
                    })
                    .to_string(),
                    // 1: InspectRepo
                    1 => json!({
                        "data": {
                            "inspectRepo": {
                                "repoFullName": "weondhq/my-app",
                                "defaultBranch": "main",
                                "resolvedBranch": "main",
                                "framework": "Node.js",
                                "runtime": "node22",
                                "recommendedTarget": "edge-containers",
                                "mode": "containers",
                                "port": 8080
                            }
                        }
                    })
                    .to_string(),
                    // 2: slug-check
                    2 => json!({ "slug": "my-app", "status": "available" }).to_string(),
                    // 3: POST /api/projects/deploy
                    3 => json!({
                        "project": {
                            "id": "proj-1",
                            "workspaceId": "ws-1",
                            "name": "my-app",
                            "slug": "my-app",
                            "primaryHost": "my-app.weond.app",
                            "activeDeploymentId": "dep-fail-1"
                        },
                        "previewUrl": "https://my-app.weond.app",
                        "deploymentId": "dep-fail-1"
                    })
                    .to_string(),
                    // 4: GET /api/deployments/dep-fail-1/logs
                    _ => json!({
                        "data": {
                            "status": "failed",
                            "logs": [{
                                "id": "log-1",
                                "stream": "stderr",
                                "message": "build crashed",
                                "createdAt": "2026-12-09T00:00:00Z"
                            }]
                        }
                    })
                    .to_string(),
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
            token_override: Some(Zeroizing::new("tok_test".into())),
            token_source_hint: None,
        };
        let args = base_create_args();
        let err = run(&ctx, &args).unwrap_err();
        assert!(err.to_string().contains("finished with status 'failed'"));
        handle.join().unwrap();
    }
}
