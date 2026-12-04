use crate::commands::{Context, fetch_all_projects};
use crate::http::{build_client, graphql_request, read_bounded_body, verbose_log};
use crate::sanitize::sanitize_terminal_text;
use anyhow::{Context as _, Result, bail};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::io::{self, BufRead, Write};
use std::time::Duration;

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Project {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    slug: String,
    #[serde(default)]
    repo_full_name: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    preview_url: String,
}

#[derive(Debug, Deserialize)]
struct ProjectsEnvelope {
    data: ProjectsData,
}

#[derive(Debug, Deserialize)]
struct ProjectsData {
    #[serde(default)]
    projects: Vec<Project>,
}

pub fn run_list(ctx: &Context) -> Result<()> {
    let auth = ctx.resolve_auth()?;
    let endpoint = format!("{}/api/projects", ctx.api_base);
    verbose_log(ctx.verbose, &format!("GET {endpoint}"));
    let client = build_client(Duration::from_secs(15))?;
    let resp = client
        .get(&endpoint)
        .bearer_auth(auth.access_token.as_str())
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
        bail!(
            "failed to list projects (HTTP {}): {}",
            status.as_u16(),
            sanitize_terminal_text(&String::from_utf8_lossy(&body))
        );
    }

    let envelope: ProjectsEnvelope =
        serde_json::from_slice(&body).context("failed to decode projects response")?;

    if ctx.json {
        return ctx.print_json(&json!({ "projects": envelope.data.projects }));
    }

    if envelope.data.projects.is_empty() {
        println!("No projects yet. Create one from the web dashboard.");
        return Ok(());
    }

    let rows: Vec<[String; 6]> = envelope
        .data
        .projects
        .iter()
        .map(|p| {
            let clean_id = sanitize_terminal_text(&p.id);
            let short_id = if clean_id.chars().count() > 8 {
                let prefix: String = clean_id.chars().take(8).collect();
                format!("{prefix}...")
            } else {
                clean_id
            };
            [
                short_id,
                sanitize_terminal_text(&p.name),
                sanitize_terminal_text(&p.slug),
                sanitize_terminal_text(&p.repo_full_name),
                sanitize_terminal_text(&p.status),
                sanitize_terminal_text(&p.preview_url),
            ]
        })
        .collect();

    let headers = ["ID", "NAME", "SLUG", "REPO", "STATUS", "PREVIEW"];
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

pub fn run_delete(ctx: &Context, target: &str, yes: bool) -> Result<()> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        bail!("project slug or ID cannot be empty");
    }

    let auth = ctx.resolve_auth()?;
    let token = auth.access_token.as_str();
    let projects = fetch_all_projects(ctx, token)?;
    let Some(proj) = projects
        .into_iter()
        .find(|p| p.slug.eq_ignore_ascii_case(trimmed) || p.id == trimmed)
    else {
        bail!(
            "project '{}' not found in your workspaces",
            sanitize_terminal_text(trimmed)
        );
    };

    if !yes {
        if ctx.json {
            bail!("pass --yes to confirm project deletion when --json is enabled");
        }
        eprint!(
            "Delete project '{}' ({}) permanently? Type '{}' or 'y' to confirm: ",
            sanitize_terminal_text(&proj.slug),
            sanitize_terminal_text(&proj.id),
            sanitize_terminal_text(&proj.slug)
        );
        let _ = io::stderr().flush();
        let mut input = String::new();
        let n = io::stdin()
            .lock()
            .read_line(&mut input)
            .context("failed to read confirmation from stdin")?;
        if n == 0 {
            bail!("confirmation required; pass --yes to delete non-interactively");
        }
        let ans = input.trim();
        if !ans.eq_ignore_ascii_case("y")
            && !ans.eq_ignore_ascii_case("yes")
            && !ans.eq_ignore_ascii_case(&proj.slug)
        {
            bail!("project deletion cancelled");
        }
    }

    let data = graphql_request(
        &ctx.api_base,
        token,
        ctx.verbose,
        "DeleteProject",
        "mutation DeleteProject($id: UUID!) { deleteProject(id: $id) { deleted } }",
        json!({ "id": proj.id }),
    )?;

    let deleted = data
        .get("deleteProject")
        .and_then(|d| d.get("deleted"))
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    if ctx.json {
        return ctx.print_json(&json!({
            "deleted": deleted,
            "projectId": proj.id,
            "slug": proj.slug,
        }));
    }

    println!(
        "Deleted project '{}' ({}).",
        sanitize_terminal_text(&proj.slug),
        sanitize_terminal_text(&proj.id)
    );
    Ok(())
}
