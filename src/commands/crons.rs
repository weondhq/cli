use crate::cli::CronHttpMethod;
use crate::commands::{Context, resolve_project};
use crate::http::graphql_request;
use crate::sanitize::sanitize_terminal_text;
use anyhow::{Context as _, Result, bail};
use serde_json::json;

pub fn run_list(ctx: &Context, project_slug: Option<&str>) -> Result<()> {
    let auth = ctx.resolve_auth()?;
    let project = resolve_project(ctx, auth.access_token.as_str(), project_slug)?;

    let data = graphql_request(
        &ctx.api_base,
        auth.access_token.as_str(),
        ctx.verbose,
        "CronJobs",
        "query CronJobs($projectId: UUID!) { cronJobs(projectId: $projectId) { id name schedule timeZone path httpMethod maxRetries hasSecret enabled lastRunAt nextRunAt lastStatus lastError } }",
        json!({ "projectId": project.id }),
    )?;

    let empty = Vec::new();
    let jobs = data
        .get("cronJobs")
        .and_then(|v| v.as_array())
        .unwrap_or(&empty);

    if ctx.json {
        return ctx.print_json(&json!({
            "project": project.slug,
            "cronJobs": jobs,
        }));
    }

    if jobs.is_empty() {
        println!(
            "No cron jobs configured for '{}'.",
            sanitize_terminal_text(&project.slug)
        );
        return Ok(());
    }

    println!(
        "Scheduled cron jobs for '{}':",
        sanitize_terminal_text(&project.slug)
    );
    for job in jobs {
        let id = job.get("id").and_then(|v| v.as_str()).unwrap_or("");
        let name = job.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let schedule = job.get("schedule").and_then(|v| v.as_str()).unwrap_or("");
        let zone = job
            .get("timeZone")
            .and_then(|v| v.as_str())
            .unwrap_or("UTC");
        let path = job.get("path").and_then(|v| v.as_str()).unwrap_or("");
        let method = job
            .get("httpMethod")
            .and_then(|v| v.as_str())
            .unwrap_or("GET");
        let enabled = job.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);
        let state = if enabled { "enabled" } else { "paused" };
        println!(
            "  {:<20}  {:<18}  {:<16}  {} {:<22}  [{:<7}]  id={}",
            sanitize_terminal_text(name),
            sanitize_terminal_text(schedule),
            sanitize_terminal_text(zone),
            sanitize_terminal_text(method),
            sanitize_terminal_text(path),
            state,
            sanitize_terminal_text(id),
        );
    }
    Ok(())
}

pub(crate) fn validate_cron_path(raw: &str) -> Result<String> {
    if raw.chars().any(char::is_control) {
        bail!("path must not contain control characters");
    }
    let clean_path = raw.trim();
    if !clean_path.starts_with('/') || clean_path.starts_with("//") {
        bail!("path must start with '/' (e.g. '/api/cron')");
    }
    if clean_path.chars().any(char::is_whitespace) {
        bail!("path must not contain whitespace");
    }
    Ok(clean_path.to_string())
}

#[allow(clippy::too_many_arguments)]
pub fn run_add(
    ctx: &Context,
    project_slug: Option<&str>,
    name: &str,
    schedule: &str,
    time_zone: &str,
    path: &str,
    method: CronHttpMethod,
    retries: u8,
    generate_secret: bool,
) -> Result<()> {
    let clean_name = name.trim();
    let clean_schedule = schedule.trim();
    if clean_name.is_empty() {
        bail!("cron job name cannot be empty");
    }
    if clean_schedule.split_whitespace().count() != 5 {
        bail!("schedule must be a valid 5-field cron expression (e.g. '*/15 * * * *')");
    }
    let clean_path = validate_cron_path(path)?;

    let auth = ctx.resolve_auth()?;
    let project = resolve_project(ctx, auth.access_token.as_str(), project_slug)?;

    let data = graphql_request(
        &ctx.api_base,
        auth.access_token.as_str(),
        ctx.verbose,
        "CreateCronJob",
        "mutation CreateCronJob($input: CreateCronJobInput!) { createCronJob(input: $input) { id name schedule timeZone path httpMethod maxRetries hasSecret signingSecret enabled nextRunAt } }",
        json!({
            "input": {
                "projectId": project.id,
                "name": clean_name,
                "schedule": clean_schedule,
                "timeZone": time_zone.trim(),
                "path": clean_path,
                "httpMethod": method.as_str(),
                "maxRetries": retries,
                "generateSecret": generate_secret,
            }
        }),
    )?;

    let created = data
        .get("createCronJob")
        .context("missing createCronJob response")?;

    if ctx.json {
        return ctx.print_json(created);
    }

    let id = created.get("id").and_then(|v| v.as_str()).unwrap_or("");
    let next_run = created
        .get("nextRunAt")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    println!(
        "Created cron job '{}' on '{}'.",
        sanitize_terminal_text(clean_name),
        sanitize_terminal_text(&project.slug)
    );
    println!("  Cron ID:  {}", sanitize_terminal_text(id));
    println!(
        "  Schedule: {} ({})",
        sanitize_terminal_text(clean_schedule),
        sanitize_terminal_text(
            created
                .get("timeZone")
                .and_then(|v| v.as_str())
                .unwrap_or("UTC")
        )
    );
    println!(
        "  Target:   {} {}",
        method.as_str(),
        sanitize_terminal_text(&clean_path)
    );
    if !next_run.is_empty() {
        println!("  Next run: {}", sanitize_terminal_text(next_run));
    }
    if let Some(secret) = created
        .get("signingSecret")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        println!(
            "  HMAC Secret (shown once): {}",
            sanitize_terminal_text(secret)
        );
    }
    Ok(())
}

pub fn run_rm(ctx: &Context, cron_id: &str) -> Result<()> {
    let clean_id = cron_id.trim();
    if clean_id.is_empty() {
        bail!("cron ID cannot be empty");
    }
    let auth = ctx.resolve_auth()?;

    let data = graphql_request(
        &ctx.api_base,
        auth.access_token.as_str(),
        ctx.verbose,
        "DeleteCronJob",
        "mutation DeleteCronJob($id: UUID!) { deleteCronJob(id: $id) { deleted } }",
        json!({ "id": clean_id }),
    )?;

    if ctx.json {
        return ctx.print_json(&json!({
            "id": clean_id,
            "deleted": data.get("deleteCronJob").and_then(|v| v.get("deleted")).and_then(|v| v.as_bool()).unwrap_or(true),
        }));
    }

    println!("Deleted cron job '{}'.", sanitize_terminal_text(clean_id));
    Ok(())
}

pub fn run_toggle(ctx: &Context, cron_id: &str, enabled: bool) -> Result<()> {
    let clean_id = cron_id.trim();
    if clean_id.is_empty() {
        bail!("cron ID cannot be empty");
    }
    let auth = ctx.resolve_auth()?;

    let data = graphql_request(
        &ctx.api_base,
        auth.access_token.as_str(),
        ctx.verbose,
        "ToggleCronJob",
        "mutation ToggleCronJob($id: UUID!, $enabled: Boolean!) { toggleCronJob(id: $id, enabled: $enabled) { status } }",
        json!({ "id": clean_id, "enabled": enabled }),
    )?;

    if ctx.json {
        return ctx.print_json(&json!({
            "id": clean_id,
            "enabled": enabled,
            "result": data.get("toggleCronJob"),
        }));
    }

    let state = if enabled { "enabled" } else { "paused" };
    println!(
        "Cron job '{}' is now {state}.",
        sanitize_terminal_text(clean_id)
    );
    Ok(())
}

pub fn run_now(ctx: &Context, cron_id: &str) -> Result<()> {
    let clean_id = cron_id.trim();
    if clean_id.is_empty() {
        bail!("cron ID cannot be empty");
    }
    let auth = ctx.resolve_auth()?;

    let data = graphql_request(
        &ctx.api_base,
        auth.access_token.as_str(),
        ctx.verbose,
        "RunCronJobNow",
        "mutation RunCronJobNow($id: UUID!) { runCronJobNow(id: $id) { id lastRunAt lastStatus lastError } }",
        json!({ "id": clean_id }),
    )?;

    let job = data
        .get("runCronJobNow")
        .context("missing runCronJobNow response")?;

    let failed = cron_run_failed(job);
    if ctx.json {
        ctx.print_json(job)?;
    } else {
        let status = job
            .get("lastStatus")
            .and_then(|v| v.as_i64())
            .map(|s| s.to_string())
            .unwrap_or_else(|| "—".to_string());
        let last_err = job.get("lastError").and_then(|v| v.as_str()).unwrap_or("");
        if failed {
            println!("Cron job '{}' failed.", sanitize_terminal_text(clean_id));
        } else {
            println!("Triggered cron job '{}'.", sanitize_terminal_text(clean_id));
        }
        println!("  HTTP Status: {status}");
        if !last_err.is_empty() {
            println!("  Error:       {}", sanitize_terminal_text(last_err));
        }
    }
    if failed {
        bail!("cron job '{}' failed", sanitize_terminal_text(clean_id));
    }
    Ok(())
}

/// A cron invocation failed when the API recorded an error or a non-success HTTP status.
/// Success matches the scheduler: status in 200..399 and no lastError.
fn cron_run_failed(job: &serde_json::Value) -> bool {
    let last_err = job
        .get("lastError")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if !last_err.is_empty() {
        return true;
    }
    match job.get("lastStatus").and_then(|v| v.as_i64()) {
        Some(code) => !(200..400).contains(&code),
        None => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cron_run_failed_matches_http_status_and_error() {
        assert!(!cron_run_failed(
            &json!({"lastStatus": 200, "lastError": null})
        ));
        assert!(!cron_run_failed(&json!({"lastStatus": 302})));
        assert!(cron_run_failed(
            &json!({"lastStatus": 500, "lastError": "HTTP 500"})
        ));
        assert!(cron_run_failed(
            &json!({"lastStatus": 404, "lastError": "HTTP 404"})
        ));
        assert!(cron_run_failed(
            &json!({"lastStatus": null, "lastError": "request failed"})
        ));
        assert!(cron_run_failed(
            &json!({"lastStatus": null, "lastError": null})
        ));
    }

    #[test]
    fn validates_cron_paths() {
        assert_eq!(
            validate_cron_path(" /api/cron?x=1 ").unwrap(),
            "/api/cron?x=1"
        );
        assert!(validate_cron_path("").is_err());
        assert!(validate_cron_path("api/cron").is_err());
        assert!(validate_cron_path("//evil.com/cron").is_err());
        assert!(validate_cron_path("/api/cron job").is_err());
        assert!(validate_cron_path("/api/cron\tjob").is_err());
        assert!(validate_cron_path("/api/cron\n").is_err());
        assert!(validate_cron_path("/api/cron\0").is_err());
    }
}
