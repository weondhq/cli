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
        "query WorkspaceCatalog($workspaceId: UUID) { catalog(workspaceId: $workspaceId) { domains { id projectId hostname environment gitBranch redirectTarget redirectStatus status sslStatus lastError cname { name value } verification { type name value } } } }",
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
        // What is still missing in the DNS of a domain that does not work yet.
        if status != "active" && status != "verified" {
            for line in dns_records(d) {
                println!("      {line}");
            }
        }
    }
    Ok(())
}

/// The records that the owner of a domain has to set. Every domain has an address of its own.
fn dns_records(domain: &Value) -> Vec<String> {
    let text = |field: &str, key: &str| {
        domain
            .get(field)
            .and_then(|record| record.get(key))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    let host = domain.get("hostname").and_then(Value::as_str).unwrap_or("");
    let mut lines = Vec::new();
    if let Some(target) = text("cname", "value") {
        lines.push(format!(
            "CNAME or ALIAS  {} -> {}",
            sanitize_terminal_text(text("cname", "name").unwrap_or(host)),
            sanitize_terminal_text(target)
        ));
    }
    if let (Some(name), Some(value)) = (text("verification", "name"), text("verification", "value"))
    {
        lines.push(format!(
            "TXT             {} -> {}",
            sanitize_terminal_text(name),
            sanitize_terminal_text(value)
        ));
    }
    lines
}

pub(crate) fn validate_domain_hostname(raw: &str) -> Result<String> {
    if raw.chars().any(char::is_control) {
        bail!("hostname must not contain control characters");
    }
    let clean_host = raw.trim().to_ascii_lowercase();
    if clean_host.is_empty() {
        bail!("hostname cannot be empty");
    }
    if clean_host.chars().any(char::is_whitespace) {
        bail!("hostname must not contain whitespace");
    }
    if clean_host.contains("://") {
        bail!("hostname must not include a URL scheme (e.g. use 'example.com')");
    }
    if clean_host.contains('/') || clean_host.contains('?') || clean_host.contains('#') {
        bail!("hostname must not include a path or query");
    }
    if clean_host.contains(':') {
        bail!("hostname must not include a port");
    }
    if clean_host.contains('@') {
        bail!("hostname must not include userinfo");
    }
    if clean_host.len() > 253 {
        bail!("hostname exceeds maximum length of 253 characters");
    }

    let labels: Vec<&str> = clean_host.split('.').collect();
    if labels.len() < 2 {
        bail!(
            "invalid hostname '{}': expected a valid domain name (e.g. example.com)",
            sanitize_terminal_text(&clean_host)
        );
    }
    for label in &labels {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        {
            bail!(
                "invalid hostname '{}': contains invalid domain label or characters",
                sanitize_terminal_text(&clean_host)
            );
        }
    }

    Ok(clean_host)
}

pub fn run_add(ctx: &Context, hostname: &str, project_slug: Option<&str>) -> Result<()> {
    let clean_host = validate_domain_hostname(hostname)?;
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
    println!("Added domain '{}'.", sanitize_terminal_text(&clean_host));
    println!("  Domain ID: {}", sanitize_terminal_text(id));
    let records = dns_records(added);
    if !records.is_empty() {
        println!("  Set these records where the DNS of the domain is managed:");
        for line in records {
            println!("    {line}");
        }
    }
    println!(
        "\nVerify once DNS propagates: wec domains verify {}",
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
    if let Some(raw_env) = environment {
        let env = raw_env.trim();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_domain_hostnames_and_rejects_urls_ports_paths_and_whitespace() {
        assert_eq!(
            validate_domain_hostname(" App.Example.COM ").unwrap(),
            "app.example.com"
        );
        assert_eq!(
            validate_domain_hostname("my-app.sub.example.co.uk").unwrap(),
            "my-app.sub.example.co.uk"
        );

        for bad in [
            "",
            "   ",
            "https://example.com",
            "http://example.com",
            "example.com/path",
            "example.com:8080",
            "app example.com",
            "example.com\n",
            "example.com\0",
            "localhost",
            "-bad.example.com",
            "bad-.example.com",
            "bad..example.com",
            ".example.com",
            "example.com.",
            "bad_host.example.com",
            "user@example.com",
        ] {
            assert!(
                validate_domain_hostname(bad).is_err(),
                "expected rejection for {bad:?}"
            );
        }
    }

    #[test]
    fn domains_update_rejects_empty_environment() {
        let ctx = Context {
            api_base: "https://api.weond.com".into(),
            json: false,
            verbose: false,
            token_override: Some(zeroize::Zeroizing::new("tok_test".into())),
            token_source_hint: None,
        };
        let err = run_update(&ctx, "dom-1", Some(""), None, None, None).unwrap_err();
        assert!(err.to_string().contains("'production' or 'preview'"));
    }
}
