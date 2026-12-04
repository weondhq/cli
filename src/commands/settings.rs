use crate::cli::EdgeModeArg;
use crate::commands::{Context, fetch_project_detail, resolve_project};
use crate::http::graphql_request;
use crate::sanitize::sanitize_terminal_text;
use anyhow::{Result, bail};
use serde_json::{Map, Value, json};

pub struct SettingsPatch<'a> {
    pub container_level: Option<&'a str>,
    pub port: Option<u16>,
    pub healthcheck_path: Option<&'a str>,
    pub release_command: Option<&'a str>,
    pub cf_mode: Option<EdgeModeArg>,
    pub start_command: Option<&'a str>,
    pub build_command: Option<&'a str>,
    pub install_command: Option<&'a str>,
    pub branch: Option<&'a str>,
}

pub fn run_get(ctx: &Context, project_slug: Option<&str>) -> Result<()> {
    let auth = ctx.resolve_auth()?;
    let project = resolve_project(ctx, auth.access_token.as_str(), project_slug)?;
    let detail = fetch_project_detail(ctx, auth.access_token.as_str(), &project)?;

    if ctx.json {
        return ctx.print_json(&detail);
    }

    let str_or = |key: &str, fallback: &'static str| -> &str {
        detail
            .get(key)
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(fallback)
    };
    let port_str = detail
        .get("port")
        .and_then(|v| v.as_i64())
        .map(|p| p.to_string())
        .unwrap_or_else(|| "auto".to_string());

    println!(
        "Project settings for '{}':",
        sanitize_terminal_text(&project.slug)
    );
    println!(
        "  Execution mode:    {}",
        sanitize_terminal_text(str_or("cfMode", "pages"))
    );
    println!(
        "  Production branch: {}",
        sanitize_terminal_text(str_or("productionBranch", "main"))
    );
    println!(
        "  Region policy:     {}",
        sanitize_terminal_text(str_or("regionPolicy", "global"))
    );
    println!("  Container port:    {port_str}");
    println!(
        "  Healthcheck path:  {}",
        sanitize_terminal_text(str_or("healthcheckPath", "/"))
    );
    println!(
        "  CPU / Memory:      {} / {}",
        sanitize_terminal_text(str_or("cpuLimit", "1")),
        sanitize_terminal_text(str_or("memoryLimit", "512m"))
    );
    println!(
        "  Install command:   {}",
        sanitize_terminal_text(str_or("installCommand", "—"))
    );
    println!(
        "  Build command:     {}",
        sanitize_terminal_text(str_or("buildCommand", "—"))
    );
    println!(
        "  Start command:     {}",
        sanitize_terminal_text(str_or("startCommand", "—"))
    );
    println!(
        "  Release command:   {}",
        sanitize_terminal_text(str_or("releaseCommand", "—"))
    );
    println!(
        "  Private address:   {}",
        sanitize_terminal_text(str_or("privateServiceHost", "—"))
    );
    Ok(())
}

pub fn run_set(ctx: &Context, project_slug: Option<&str>, patch: SettingsPatch<'_>) -> Result<()> {
    let mut input = Map::new();

    if let Some(level) = patch
        .container_level
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        input.insert("containerLevel".to_string(), json!(level));
    }
    if let Some(mode) = patch.cf_mode {
        input.insert("cfMode".to_string(), json!(mode.as_str()));
    }
    if let Some(port) = patch.port {
        if port == 0 && patch.cf_mode != Some(EdgeModeArg::BackgroundWorker) {
            bail!("--port 0 is only valid with --cf-mode background_worker");
        }
        input.insert("port".to_string(), json!(port));
    }
    if let Some(hc) = patch.healthcheck_path.map(str::trim) {
        if !hc.starts_with('/') {
            bail!("--healthcheck-path must start with '/'");
        }
        input.insert("healthcheckPath".to_string(), json!(hc));
    }
    if let Some(rel) = patch.release_command {
        let trimmed = rel.trim();
        if trimmed.is_empty() {
            input.insert("releaseCommand".to_string(), Value::Null);
        } else {
            input.insert("releaseCommand".to_string(), json!(trimmed));
        }
    }
    if let Some(cmd) = patch.start_command {
        let trimmed = cmd.trim();
        if trimmed.is_empty() {
            input.insert("startCommand".to_string(), Value::Null);
        } else {
            input.insert("startCommand".to_string(), json!(trimmed));
        }
    }
    if let Some(cmd) = patch.build_command {
        let trimmed = cmd.trim();
        if trimmed.is_empty() {
            input.insert("buildCommand".to_string(), Value::Null);
        } else {
            input.insert("buildCommand".to_string(), json!(trimmed));
        }
    }
    if let Some(cmd) = patch.install_command {
        let trimmed = cmd.trim();
        if trimmed.is_empty() {
            input.insert("installCommand".to_string(), Value::Null);
        } else {
            input.insert("installCommand".to_string(), json!(trimmed));
        }
    }
    if let Some(branch) = patch.branch.map(str::trim).filter(|s| !s.is_empty()) {
        input.insert("productionBranch".to_string(), json!(branch));
    }

    if input.is_empty() {
        bail!(
            "specify at least one setting to update (e.g. --container-level, --port, --healthcheck-path, --release-command, --cf-mode)"
        );
    }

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
            "input": Value::Object(input.clone()),
        }),
    )?;

    if ctx.json {
        return ctx.print_json(&json!({
            "project": project.slug,
            "applied": Value::Object(input),
            "result": data.get("updateProject"),
        }));
    }

    println!(
        "Updated settings for '{}'.",
        sanitize_terminal_text(&project.slug)
    );
    for (k, v) in &input {
        let rendered = match v {
            Value::Null => "(cleared)".to_string(),
            Value::String(s) => sanitize_terminal_text(s),
            other => other.to_string(),
        };
        println!("  {k}: {rendered}");
    }
    Ok(())
}
