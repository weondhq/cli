use crate::commands::{Context, resolve_project};
use crate::http::graphql_request;
use crate::sanitize::sanitize_terminal_text;
use anyhow::{Context as _, Result, bail};
use serde_json::{Map, Value, json};

pub fn run_list(ctx: &Context, project_slug: Option<&str>) -> Result<()> {
    let auth = ctx.resolve_auth()?;
    let project = resolve_project(ctx, auth.access_token.as_str(), project_slug)?;

    let data = graphql_request(
        &ctx.api_base,
        auth.access_token.as_str(),
        ctx.verbose,
        "WorkspaceCatalog",
        "query WorkspaceCatalog($workspaceId: UUID) { catalog(workspaceId: $workspaceId) { domains { id projectId hostname environment gitBranch redirectTarget redirectStatus status sslStatus } } }",
        json!({ "workspaceId": project.workspace_id }),
    )?;

    let empty = Vec::new();
    let domains = data
        .get("catalog")
        .and_then(|c| c.get("domains"))
        .and_then(|d| d.as_array())
        .unwrap_or(&empty);

    let matched: Vec<_> = domains
        .iter()
        .filter(|d| d.get("projectId").and_then(|v| v.as_str()) == Some(project.id.as_str()))
        .collect();

    if ctx.json {
        return ctx.print_json(&json!({
            "project": project.slug,
            "domains": matched,
        }));
    }

    if matched.is_empty() {
        println!(
            "No custom domains attached to '{}'.",
            sanitize_terminal_text(&project.slug)
        );
        return Ok(());
    }

    println!(
        "Custom domains for '{}':",
        sanitize_terminal_text(&project.slug)
    );
    for d in matched {
        let id = d.get("id").and_then(|v| v.as_str()).unwrap_or("");
        let host = d.get("hostname").and_then(|v| v.as_str()).unwrap_or("");
        let status = d
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("pending");
        let ssl = d
            .get("sslStatus")
            .and_then(|v| v.as_str())
            .unwrap_or("pending");
        println!(
            "  {:<28}  status={:<10} ssl={:<18} id={}",
            sanitize_terminal_text(host),
            sanitize_terminal_text(status),
            sanitize_terminal_text(ssl),
            sanitize_terminal_text(id),
        );
    }
    Ok(())
}

pub fn run_add(ctx: &Context, hostname: &str, project_slug: Option<&str>) -> Result<()> {
    let clean_host = hostname.trim().to_ascii_lowercase();
    if clean_host.is_empty() {
        bail!("hostname cannot be empty");
    }
    let auth = ctx.resolve_auth()?;
    let project = resolve_project(ctx, auth.access_token.as_str(), project_slug)?;

    let data = graphql_request(
        &ctx.api_base,
        auth.access_token.as_str(),
        ctx.verbose,
        "AddDomain",
        "mutation AddDomain($workspaceId: UUID!, $projectId: UUID, $hostname: String!, $environment: String) { addDomain(workspaceId: $workspaceId, projectId: $projectId, hostname: $hostname, environment: $environment) { id hostname status cname { name value } verification { type name value } } }",
        json!({
            "workspaceId": project.workspace_id,
            "projectId": project.id,
            "hostname": clean_host,
            "environment": "production",
        }),
    )?;

    let added = data
        .get("addDomain")
        .context("missing addDomain response")?;

    if ctx.json {
        return ctx.print_json(added);
    }

    let id = added.get("id").and_then(|v| v.as_str()).unwrap_or("");
    let cname = added
        .get("cname")
        .and_then(|c| c.get("value"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("edge.weond.app");
    let vname = added
        .get("verification")
        .and_then(|v| v.get("name"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let vval = added
        .get("verification")
        .and_then(|v| v.get("value"))
        .and_then(|v| v.as_str())
        .unwrap_or("");

    println!("Added domain '{}'.", sanitize_terminal_text(&clean_host));
    println!("  Domain ID: {}", sanitize_terminal_text(id));
    println!("  CNAME/ALIAS target: {}", sanitize_terminal_text(cname));
    if !vname.is_empty() && !vval.is_empty() {
        println!(
            "  TXT verification:   {} -> {}",
            sanitize_terminal_text(vname),
            sanitize_terminal_text(vval)
        );
    }
    println!(
        "\nVerify once DNS propagates: weonc domains verify {}",
        sanitize_terminal_text(id)
    );
    Ok(())
}

pub fn run_verify(ctx: &Context, domain_id: &str) -> Result<()> {
    let clean_id = domain_id.trim();
    if clean_id.is_empty() {
        bail!("domain ID cannot be empty");
    }
    let auth = ctx.resolve_auth()?;

    let data = graphql_request(
        &ctx.api_base,
        auth.access_token.as_str(),
        ctx.verbose,
        "VerifyDomain",
        "mutation VerifyDomain($id: UUID!) { verifyDomain(id: $id) { hostname status sslStatus lastError } }",
        json!({ "id": clean_id }),
    )?;

    let verified = data
        .get("verifyDomain")
        .context("missing verifyDomain response")?;

    if ctx.json {
        return ctx.print_json(verified);
    }

    let host = verified
        .get("hostname")
        .and_then(|v| v.as_str())
        .unwrap_or(clean_id);
    let status = verified
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("pending");
    let ssl = verified
        .get("sslStatus")
        .and_then(|v| v.as_str())
        .unwrap_or("pending");
    let last_err = verified
        .get("lastError")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    println!(
        "Domain verification result for '{}':",
        sanitize_terminal_text(host)
    );
    println!("  Status: {}", sanitize_terminal_text(status));
    println!("  SSL:    {}", sanitize_terminal_text(ssl));
    if !last_err.is_empty() {
        println!("  Note:   {}", sanitize_terminal_text(last_err));
    }
    Ok(())
}

pub fn run_update(
    ctx: &Context,
    domain_id: &str,
    environment: Option<&str>,
    branch: Option<&str>,
    redirect_target: Option<&str>,
    redirect_status: Option<u16>,
) -> Result<()> {
    let clean_id = domain_id.trim();
    if clean_id.is_empty() {
        bail!("domain ID cannot be empty");
    }
    let mut vars = Map::new();
    vars.insert("id".to_string(), json!(clean_id));

    let mut has_patch = false;
    if let Some(env) = environment.map(str::trim).filter(|s| !s.is_empty()) {
        if env != "production" && env != "preview" {
            bail!("--environment must be 'production' or 'preview'");
        }
        vars.insert("environment".to_string(), json!(env));
        has_patch = true;
    }
    if let Some(b) = branch {
        vars.insert("gitBranch".to_string(), json!(b.trim()));
        has_patch = true;
    }
    if let Some(target) = redirect_target {
        vars.insert("redirectTarget".to_string(), json!(target.trim()));
        has_patch = true;
    }
    if let Some(code) = redirect_status {
        if code != 307 && code != 308 {
            bail!("--redirect-status must be 307 or 308");
        }
        vars.insert("redirectStatus".to_string(), json!(code));
        has_patch = true;
    }
    if !has_patch {
        bail!(
            "specify at least one option to update (--environment, --branch, --redirect-target, or --redirect-status)"
        );
    }

    let auth = ctx.resolve_auth()?;
    let data = graphql_request(
        &ctx.api_base,
        auth.access_token.as_str(),
        ctx.verbose,
        "UpdateDomain",
        "mutation UpdateDomain($id: UUID!, $environment: String, $gitBranch: String, $redirectTarget: String, $redirectStatus: Int) { updateDomain(id: $id, environment: $environment, gitBranch: $gitBranch, redirectTarget: $redirectTarget, redirectStatus: $redirectStatus) { id hostname environment gitBranch redirectTarget redirectStatus status } }",
        Value::Object(vars),
    )?;

    let updated = data
        .get("updateDomain")
        .context("missing updateDomain response")?;

    if ctx.json {
        return ctx.print_json(updated);
    }

    let host = updated
        .get("hostname")
        .and_then(|v| v.as_str())
        .unwrap_or(clean_id);
    println!("Updated domain '{}'.", sanitize_terminal_text(host));
    Ok(())
}

pub fn run_rm(ctx: &Context, domain_id: &str) -> Result<()> {
    let clean_id = domain_id.trim();
    if clean_id.is_empty() {
        bail!("domain ID cannot be empty");
    }
    let auth = ctx.resolve_auth()?;

    let data = graphql_request(
        &ctx.api_base,
        auth.access_token.as_str(),
        ctx.verbose,
        "DeleteDomain",
        "mutation DeleteDomain($id: UUID!) { deleteDomain(id: $id) { deleted } }",
        json!({ "id": clean_id }),
    )?;

    if ctx.json {
        return ctx.print_json(&json!({
            "id": clean_id,
            "deleted": data.get("deleteDomain").and_then(|v| v.get("deleted")).and_then(|v| v.as_bool()).unwrap_or(true),
        }));
    }

    println!("Deleted domain '{}'.", sanitize_terminal_text(clean_id));
    Ok(())
}
