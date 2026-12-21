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
        .and_then(Value::as_i64);
    let bandwidth = analytics.get("bandwidthBytes").and_then(Value::as_i64);
    let err_rate = analytics
        .get("errorRatePercent")
        .or_else(|| analytics.get("errorRate"))
        .and_then(Value::as_f64);
    let avg_lat = analytics.get("avgLatencyMs").and_then(Value::as_f64);
    let p95_lat = analytics.get("p95LatencyMs").and_then(Value::as_f64);
    let total_deploys = analytics.get("totalDeployments").and_then(Value::as_i64);
    let ready_deploys = analytics.get("readyDeployments").and_then(Value::as_i64);
    let failed_deploys = analytics.get("failedDeployments").and_then(Value::as_i64);

    let up_status = uptime
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("none");
    let up_pct = uptime
        .get("uptimePercent")
        .or_else(|| uptime.get("uptimePercentage"))
        .and_then(Value::as_f64);
    let up_checks = uptime.get("checks").and_then(Value::as_i64);

    println!(
        "Project Analytics — {} ({}) [window: {}]",
        sanitize_terminal_text(&project.name),
        sanitize_terminal_text(&project.slug),
        range
    );
    println!(
        "  Requests:        {}",
        requests.map_or_else(|| "n/a".to_string(), |v| v.to_string())
    );
    println!(
        "  Bandwidth:       {}",
        bandwidth.map_or_else(|| "n/a".to_string(), |v| format!("{v} bytes"))
    );
    println!(
        "  Error Rate:      {}",
        err_rate.map_or_else(|| "n/a".to_string(), |v| format!("{v:.2}%"))
    );
    println!("  Latency:         {}", format_latency(avg_lat, p95_lat));
    println!(
        "  Deployments:     {}",
        format_deployments(total_deploys, ready_deploys, failed_deploys)
    );
    println!(
        "  90d Uptime:      {}",
        format_uptime(up_pct, up_status, up_checks)
    );

    Ok(())
}

fn format_latency(avg_lat: Option<f64>, p95_lat: Option<f64>) -> String {
    match (avg_lat, p95_lat) {
        (None, None) => "n/a".to_string(),
        (avg, p95) => format!(
            "avg {} | p95 {}",
            avg.map_or_else(|| "n/a".to_string(), |v| format!("{v:.1} ms")),
            p95.map_or_else(|| "n/a".to_string(), |v| format!("{v:.1} ms"))
        ),
    }
}

fn format_deployments(total: Option<i64>, ready: Option<i64>, failed: Option<i64>) -> String {
    if total.is_none() && ready.is_none() && failed.is_none() {
        return "n/a".to_string();
    }
    let fmt = |v: Option<i64>| v.map_or_else(|| "n/a".to_string(), |n| n.to_string());
    format!(
        "{} total ({} ready, {} failed)",
        fmt(total),
        fmt(ready),
        fmt(failed)
    )
}

fn format_uptime(up_pct: Option<f64>, status: &str, checks: Option<i64>) -> String {
    let clean_status = sanitize_terminal_text(status);
    let checks_label = checks.map_or_else(|| "n/a".to_string(), |n| n.to_string());
    match (up_pct, checks) {
        (Some(pct), Some(n)) if n > 0 => {
            format!("{pct:.2}% ({clean_status}, {n} observations)")
        }
        (Some(pct), None) if !clean_status.eq_ignore_ascii_case("none") => {
            format!("{pct:.2}% ({clean_status}, {checks_label} observations)")
        }
        _ => format!("n/a ({clean_status}, {checks_label} observations)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_analytics_and_zero_check_uptime_do_not_fabricate_numbers() {
        assert_eq!(format_latency(None, None), "n/a");
        assert_eq!(format_latency(Some(12.5), None), "avg 12.5 ms | p95 n/a");
        assert_eq!(format_deployments(None, None, None), "n/a");
        assert_eq!(
            format_uptime(None, "none", Some(0)),
            "n/a (none, 0 observations)"
        );
        assert_eq!(
            format_uptime(Some(100.0), "none", Some(0)),
            "n/a (none, 0 observations)"
        );
        assert_eq!(
            format_uptime(Some(99.98), "up", Some(120)),
            "99.98% (up, 120 observations)"
        );
    }
}
