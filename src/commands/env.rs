use crate::cli::EnvTarget;
use crate::commands::{Context, resolve_project};
use crate::http::graphql_request;
use crate::sanitize::sanitize_terminal_text;
use anyhow::{Context as _, Result};
use serde_json::json;
use std::io::Read;
use zeroize::Zeroizing;

const ARGV_VALUE_WARNING: &str = "Warning: passing an environment variable value on the command line may expose secrets in the process list or shell history; prefer '--value-stdin'.";

fn resolve_env_value<R: Read, W: std::io::Write>(
    value: Option<&str>,
    value_stdin: bool,
    mut stdin_reader: R,
    mut warn_writer: W,
) -> Result<Zeroizing<String>> {
    if value_stdin {
        let mut raw = Zeroizing::new(String::new());
        stdin_reader
            .read_to_string(&mut raw)
            .context("failed to read environment variable value from stdin")?;
        if raw.ends_with('\n') {
            raw.pop();
            if raw.ends_with('\r') {
                raw.pop();
            }
        }
        Ok(raw)
    } else {
        let raw = value.context("missing value; pass a value argument or --value-stdin")?;
        let _ = writeln!(warn_writer, "{ARGV_VALUE_WARNING}");
        Ok(Zeroizing::new(raw.to_string()))
    }
}

pub fn run_list(
    ctx: &Context,
    project_slug: Option<&str>,
    env_filter: Option<EnvTarget>,
) -> Result<()> {
    let auth = ctx.resolve_auth()?;
    let project = resolve_project(ctx, auth.access_token.as_str(), project_slug)?;

    let data = graphql_request(
        &ctx.api_base,
        auth.access_token.as_str(),
        ctx.verbose,
        "WorkspaceCatalog",
        "query WorkspaceCatalog($workspaceId: UUID) { catalog(workspaceId: $workspaceId) { projects { id env { id key environments } } } }",
        json!({ "workspaceId": project.workspace_id }),
    )?;

    let empty = Vec::new();
    let projects = data
        .get("catalog")
        .and_then(|c| c.get("projects"))
        .and_then(|p| p.as_array())
        .unwrap_or(&empty);

    let envs = projects
        .iter()
        .find(|p| p.get("id").and_then(|v| v.as_str()) == Some(project.id.as_str()))
        .and_then(|p| p.get("env"))
        .and_then(|e| e.as_array())
        .unwrap_or(&empty);

    let filtered: Vec<_> = envs
        .iter()
        .filter(|item| match env_filter {
            None => true,
            Some(target) => item
                .get("environments")
                .and_then(|v| v.as_array())
                .is_some_and(|arr| arr.iter().any(|e| e.as_str() == Some(target.as_str()))),
        })
        .collect();

    if ctx.json {
        return ctx.print_json(&json!({
            "project": project.slug,
            "environment": env_filter.map(EnvTarget::as_str),
            "env": filtered,
        }));
    }

    if filtered.is_empty() {
        match env_filter {
            Some(target) => println!(
                "No environment variables configured for '{}' in '{}'.",
                sanitize_terminal_text(&project.slug),
                target.as_str()
            ),
            None => println!(
                "No environment variables configured for '{}'.",
                sanitize_terminal_text(&project.slug)
            ),
        }
        return Ok(());
    }

    println!(
        "Environment variables for '{}' (values are encrypted at rest):",
        sanitize_terminal_text(&project.slug)
    );
    for item in filtered {
        let key = item.get("key").and_then(|v| v.as_str()).unwrap_or("");
        let env_list: Vec<String> = item
            .get("environments")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|e| e.as_str())
                    .map(sanitize_terminal_text)
                    .collect()
            })
            .unwrap_or_default();
        let env_display = if env_list.is_empty() {
            "all".to_string()
        } else {
            env_list.join(", ")
        };
        println!("  {:<32}  [{}]", sanitize_terminal_text(key), env_display);
    }
    Ok(())
}

pub fn run_set(
    ctx: &Context,
    key: &str,
    value: Option<&str>,
    value_stdin: bool,
    project_slug: Option<&str>,
    env_target: Option<EnvTarget>,
) -> Result<()> {
    let clean_key = super::validate_env_key(key)?;
    let resolved_value =
        resolve_env_value(value, value_stdin, std::io::stdin(), std::io::stderr())?;
    let auth = ctx.resolve_auth()?;
    let project = resolve_project(ctx, auth.access_token.as_str(), project_slug)?;

    let (query, variables) = match env_target {
        Some(target) => (
            "mutation SetEnvVar($projectId: UUID!, $key: String!, $value: String!, $environments: [String!]) { setEnvVar(projectId: $projectId, key: $key, value: $value, environments: $environments) { key } }",
            json!({
                "projectId": project.id,
                "key": clean_key,
                "value": resolved_value.as_str(),
                "environments": [target.as_str()],
            }),
        ),
        None => (
            "mutation SetEnvVar($projectId: UUID!, $key: String!, $value: String!) { setEnvVar(projectId: $projectId, key: $key, value: $value) { key } }",
            json!({
                "projectId": project.id,
                "key": clean_key,
                "value": resolved_value.as_str(),
            }),
        ),
    };

    graphql_request(
        &ctx.api_base,
        auth.access_token.as_str(),
        ctx.verbose,
        "SetEnvVar",
        query,
        variables,
    )?;
    drop(resolved_value);

    if ctx.json {
        return ctx.print_json(&json!({
            "project": project.slug,
            "key": clean_key,
            "environment": env_target.map(EnvTarget::as_str),
            "saved": true,
        }));
    }

    match env_target {
        Some(target) => println!(
            "Saved environment variable '{}' on project '{}' ({}).",
            sanitize_terminal_text(&clean_key),
            sanitize_terminal_text(&project.slug),
            target.as_str()
        ),
        None => println!(
            "Saved environment variable '{}' on project '{}'.",
            sanitize_terminal_text(&clean_key),
            sanitize_terminal_text(&project.slug)
        ),
    }
    Ok(())
}

pub fn run_rm(
    ctx: &Context,
    key: &str,
    project_slug: Option<&str>,
    env_target: Option<EnvTarget>,
) -> Result<()> {
    let clean_key = super::validate_env_key(key)?;
    let auth = ctx.resolve_auth()?;
    let project = resolve_project(ctx, auth.access_token.as_str(), project_slug)?;

    let (query, variables) = match env_target {
        Some(target) => (
            "mutation DeleteEnvVar($projectId: UUID!, $key: String!, $environments: [String!]) { deleteEnvVar(projectId: $projectId, key: $key, environments: $environments) { deleted } }",
            json!({
                "projectId": project.id,
                "key": clean_key,
                "environments": [target.as_str()],
            }),
        ),
        None => (
            "mutation DeleteEnvVar($projectId: UUID!, $key: String!) { deleteEnvVar(projectId: $projectId, key: $key) { deleted } }",
            json!({
                "projectId": project.id,
                "key": clean_key,
            }),
        ),
    };

    graphql_request(
        &ctx.api_base,
        auth.access_token.as_str(),
        ctx.verbose,
        "DeleteEnvVar",
        query,
        variables,
    )?;

    if ctx.json {
        return ctx.print_json(&json!({
            "project": project.slug,
            "key": clean_key,
            "environment": env_target.map(EnvTarget::as_str),
            "deleted": true,
        }));
    }

    match env_target {
        Some(target) => println!(
            "Removed environment variable '{}' from project '{}' ({}).",
            sanitize_terminal_text(&clean_key),
            sanitize_terminal_text(&project.slug),
            target.as_str()
        ),
        None => println!(
            "Removed environment variable '{}' from project '{}'.",
            sanitize_terminal_text(&clean_key),
            sanitize_terminal_text(&project.slug)
        ),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_env_keys_on_set_and_rm() {
        let ctx = Context {
            api_base: "https://api.weond.com".into(),
            json: false,
            verbose: false,
            token_override: Some(Zeroizing::new("tok_test".into())),
            token_source_hint: None,
        };
        for bad_key in ["", "   ", "1BAD", "BAD-KEY", "BAD KEY"] {
            assert!(
                run_set(&ctx, bad_key, Some("val"), false, Some("app"), None)
                    .unwrap_err()
                    .to_string()
                    .contains("invalid environment variable key")
            );
            assert!(
                run_rm(&ctx, bad_key, Some("app"), None)
                    .unwrap_err()
                    .to_string()
                    .contains("invalid environment variable key")
            );
        }
    }

    #[test]
    fn positional_value_warns_and_stdin_strips_single_trailing_newline() {
        let mut warn_buf = Vec::new();
        let val = resolve_env_value(
            Some("my-secret"),
            false,
            std::io::empty(),
            &mut warn_buf,
        )
        .unwrap();
        assert_eq!(val.as_str(), "my-secret");
        let warning = String::from_utf8(warn_buf).unwrap();
        assert!(warning.contains("--value-stdin"));

        let mut warn_stdin = Vec::new();
        let stdin_val = resolve_env_value(
            None,
            true,
            std::io::Cursor::new(b"stdin-secret\r\n"),
            &mut warn_stdin,
        )
        .unwrap();
        assert_eq!(stdin_val.as_str(), "stdin-secret");
        assert!(warn_stdin.is_empty());

        let mut warn_lf = Vec::new();
        let lf_val = resolve_env_value(
            None,
            true,
            std::io::Cursor::new(b"line1\nline2\n"),
            &mut warn_lf,
        )
        .unwrap();
        assert_eq!(lf_val.as_str(), "line1\nline2");
        assert!(warn_lf.is_empty());
    }
}
