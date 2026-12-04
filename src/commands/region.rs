use crate::cli::RegionPolicy;
use crate::commands::{Context, fetch_project_detail, resolve_project};
use crate::http::graphql_request;
use crate::sanitize::sanitize_terminal_text;
use anyhow::Result;
use serde_json::json;

fn describe_policy(policy: &str) -> &'static str {
    match policy {
        "eu" => "EU (Cloudflare EU Jurisdiction + weur hint)",
        "us" => "US (Cloudflare North America locationHint)",
        _ => "Global (Cloudflare Smart Placement)",
    }
}

pub fn run_get(ctx: &Context, project_slug: Option<&str>) -> Result<()> {
    let auth = ctx.resolve_auth()?;
    let project = resolve_project(ctx, auth.access_token.as_str(), project_slug)?;
    let detail = fetch_project_detail(ctx, auth.access_token.as_str(), &project)?;

    let policy = detail
        .get("regionPolicy")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("global");

    if ctx.json {
        return ctx.print_json(&json!({
            "project": project.slug,
            "regionPolicy": policy,
            "placement": describe_policy(policy),
        }));
    }

    println!(
        "Region policy for '{}': {} — {}",
        sanitize_terminal_text(&project.slug),
        sanitize_terminal_text(policy),
        describe_policy(policy),
    );
    Ok(())
}

pub fn run_set(ctx: &Context, project_slug: Option<&str>, policy: RegionPolicy) -> Result<()> {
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
            "input": {
                "regionPolicy": policy.as_str(),
            },
        }),
    )?;

    if ctx.json {
        return ctx.print_json(&json!({
            "project": project.slug,
            "regionPolicy": policy.as_str(),
            "placement": describe_policy(policy.as_str()),
            "result": data.get("updateProject"),
        }));
    }

    println!(
        "Updated region policy for '{}' to '{}' ({}).",
        sanitize_terminal_text(&project.slug),
        policy.as_str(),
        describe_policy(policy.as_str()),
    );
    Ok(())
}
