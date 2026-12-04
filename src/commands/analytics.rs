use crate::cli::AnalyticsWindow;
use crate::commands::{Context, resolve_project};
use crate::http::graphql_request;
use crate::sanitize::sanitize_terminal_text;
use anyhow::Result;
use serde_json::{Value, json};

pub fn run(ctx: &Context, project_arg: Option<&str>, window: AnalyticsWindow) -> Result<()> {
    let auth = ctx.resolve_auth()?;
    let token = auth.access_token.as_str();
    let project = resolve_project(ctx, token, project_arg)?;
    let range = window.as_str();

    let analytics_data = graphql_request(
        &ctx.api_base,
        token,
        ctx.verbose,
        "ProjectAnalytics",
        "query ProjectAnalytics($projectId: UUID!, $range: String) { projectAnalytics(projectId: $projectId, range: $range) { projectId workspaceId range requestsCount totalRequests bandwidthBytes totalDeployments readyDeployments failedDeployments avgBuildDurationMs errorRatePercent avgLatencyMs p95LatencyMs series { timestamp requests bandwidthBytes errors avgLatencyMs } } }",
        json!({ "projectId": project.id, "range": range }),
    )?;
    let analytics = analytics_data
        .get("projectAnalytics")
        .cloned()
        .unwrap_or(Value::Null);

    let uptime_data = graphql_request(
        &ctx.api_base,
        token,
        ctx.verbose,
        "ProjectUptime",
        "query ProjectUptime($projectId: UUID!) { projectUptime(projectId: $projectId) { projectId workspaceId status uptimePercent avgLatencyMs checks healthcheckPath primaryHost lastCheckedAt days { date status uptimePercent avgLatencyMs checks } } }",
        json!({ "projectId": project.id }),
    )?;
    let uptime = uptime_data
        .get("projectUptime")
        .cloned()
        .unwrap_or(Value::Null);

    if ctx.json {
        return ctx.print_json(&json!({
            "project": {
                "id": project.id,
                "slug": project.slug,
                "name": project.name,
            },
            "window": range,
            "analytics": analytics,
            "uptime": uptime,
        }));
    }

    let requests = analytics
        .get("requestsCount")
        .or_else(|| analytics.get("totalRequests"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let bandwidth = analytics
        .get("bandwidthBytes")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let err_rate = analytics
        .get("errorRatePercent")
        .or_else(|| analytics.get("errorRate"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let avg_lat = analytics
        .get("avgLatencyMs")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let p95_lat = analytics
        .get("p95LatencyMs")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let total_deploys = analytics
        .get("totalDeployments")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let ready_deploys = analytics
        .get("readyDeployments")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let failed_deploys = analytics
        .get("failedDeployments")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    let up_status = uptime
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("none");
    let up_pct = uptime
        .get("uptimePercent")
        .or_else(|| uptime.get("uptimePercentage"))
        .and_then(Value::as_f64)
        .unwrap_or(100.0);
    let up_checks = uptime.get("checks").and_then(Value::as_i64).unwrap_or(0);

    println!(
        "Project Analytics — {} ({}) [window: {}]",
        sanitize_terminal_text(&project.name),
        sanitize_terminal_text(&project.slug),
        range
    );
    println!("  Requests:        {requests}");
    println!("  Bandwidth:       {bandwidth} bytes");
    println!("  Error Rate:      {err_rate:.2}%");
    println!("  Latency:         avg {avg_lat:.1} ms | p95 {p95_lat:.1} ms");
    println!(
        "  Deployments:     {total_deploys} total ({ready_deploys} ready, {failed_deploys} failed)"
    );
    println!(
        "  90d Uptime:      {up_pct:.2}% ({}, {up_checks} observations)",
        sanitize_terminal_text(up_status)
    );

    Ok(())
}
