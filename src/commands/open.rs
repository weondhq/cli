use crate::commands::connect::open_browser;
use crate::commands::{Context, resolve_project};
use crate::sanitize::sanitize_terminal_text;
use anyhow::{Result, bail};
use serde_json::json;

pub fn run(ctx: &Context, project: Option<&str>, dashboard: bool) -> Result<()> {
    let auth = ctx.resolve_auth()?;
    let project = resolve_project(ctx, auth.access_token.as_str(), project)?;
    let url = if dashboard {
        format!("https://app.weond.com/projects/{}", project.slug)
    } else {
        let host = project.primary_host.trim();
        if host.is_empty() {
            bail!("this project has no address yet; run 'wec deploy' first");
        }
        format!("https://{host}")
    };
    if ctx.json {
        return ctx.print_json(&json!({ "url": url }));
    }
    println!("{}", sanitize_terminal_text(&url));
    open_browser(&url, &ctx.api_base, ctx.verbose);
    Ok(())
}
