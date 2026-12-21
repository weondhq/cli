use crate::commands::Context;
use crate::commands::workspaces::resolve_workspace;
use crate::http::{
    build_client, format_rest_error, graphql_request, read_bounded_body, verbose_log,
};
use crate::sanitize::sanitize_terminal_text;
use anyhow::{Context as _, Result, bail};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::StatusCode;
use serde_json::{Value, json};
use std::time::Duration;

fn fetch_optional_billing_json(
    ctx: &Context,
    access_token: &str,
    path_with_query: &str,
) -> Result<Value> {
    let url = format!("{}{}", ctx.api_base, path_with_query);
    verbose_log(ctx.verbose, &format!("GET {url}"));
    let client = build_client(Duration::from_secs(15))?;
    let resp = client
        .get(&url)
        .bearer_auth(access_token)
        .send()
        .with_context(|| format!("failed to fetch {path_with_query}"))?;
    let status = resp.status();
    verbose_log(
        ctx.verbose,
        &format!("GET {url} -> HTTP {}", status.as_u16()),
    );
    let body = read_bounded_body(resp)?;
    if status == StatusCode::UNAUTHORIZED {
        bail!("session token is invalid or expired; run 'weonc connect' or check WEOND_TOKEN");
    }
    if status == StatusCode::SERVICE_UNAVAILABLE {
        return Ok(Value::Null);
    }
    if status != StatusCode::OK {
        bail!(
            "failed to fetch {} ({})",
            path_with_query,
            format_rest_error(status, &body)
        );
    }
    serde_json::from_slice(&body).context("failed to decode billing JSON response")
}

fn format_bytes(bytes: i64) -> String {
    for (scale, unit) in [
        (1_i64 << 40, "TB"),
        (1 << 30, "GB"),
        (1 << 20, "MB"),
        (1 << 10, "KB"),
    ] {
        if bytes >= scale {
            return if bytes % scale == 0 {
                format!("{} {unit}", bytes / scale)
            } else {
                format!("{:.2} {unit}", bytes as f64 / scale as f64)
            };
        }
    }
    format!("{bytes} B")
}

fn format_quota_count(used: Option<i64>, limit: Option<i64>, suffix: &str) -> String {
    match (used, limit) {
        (Some(u), Some(l)) if l < 0 => format!("{u} (unlimited)"),
        (Some(u), Some(l)) if suffix.is_empty() => format!("{u} / {l}"),
        (Some(u), Some(l)) => format!("{u} / {l} {suffix}"),
        (Some(u), None) if suffix.is_empty() => format!("{u} / n/a"),
        (Some(u), None) => format!("{u} / n/a {suffix}"),
        (None, Some(l)) if l < 0 => "n/a (unlimited)".to_string(),
        (None, Some(l)) if suffix.is_empty() => format!("n/a / {l}"),
        (None, Some(l)) => format!("n/a / {l} {suffix}"),
        (None, None) => "n/a".to_string(),
    }
}

fn format_quota_bytes(used: Option<i64>, limit: Option<i64>) -> String {
    match (used, limit) {
        (Some(u), Some(l)) if l < 0 => format!("{} (unlimited)", format_bytes(u)),
        (Some(u), Some(l)) => format!("{} / {}", format_bytes(u), format_bytes(l)),
        (Some(u), None) => format!("{} / n/a", format_bytes(u)),
        (None, Some(l)) if l < 0 => "n/a (unlimited)".to_string(),
        (None, Some(l)) => format!("n/a / {}", format_bytes(l)),
        (None, None) => "n/a".to_string(),
    }
}

fn format_credits(credit_cents: Option<i64>) -> String {
    match credit_cents {
        Some(cents) => format!("${:.2}", cents as f64 / 100.0),
        None => "unavailable".to_string(),
    }
}

fn container_usage(used: Option<f64>, limit: Option<i64>, unit: &str) -> Option<String> {
    let used = match (used, limit) {
        (None | Some(0.0), None | Some(0)) => return None,
        (u, _) => u,
    };
    let amount = match used {
        Some(u) if u > 0.0 && u < 0.01 => "<0.01".to_string(),
        Some(u) => format!("{u:.2}"),
        None => "n/a".to_string(),
    };
    Some(match limit {
        Some(0) | None => format!("{amount} {unit} (prepaid credits)"),
        Some(l) if l < 0 => format!("{amount} {unit} (unlimited)"),
        Some(l) => format!("{amount} / {l} {unit}"),
    })
}

pub fn run(ctx: &Context, workspace_arg: Option<&str>) -> Result<()> {
    let auth = ctx.resolve_auth()?;
    let token = auth.access_token.as_str();
    let ws = resolve_workspace(ctx, token, workspace_arg)?;
    let encoded_ws = utf8_percent_encode(&ws.id, NON_ALPHANUMERIC).to_string();

    let subscription = fetch_optional_billing_json(
        ctx,
        token,
        &format!("/api/payouts/subscription?workspaceId={encoded_ws}"),
    )?;
    let credits = fetch_optional_billing_json(
        ctx,
        token,
        &format!("/api/payouts/credits?workspaceId={encoded_ws}"),
    )?;

    let usage_data = graphql_request(
        &ctx.api_base,
        token,
        ctx.verbose,
        "WorkspaceUsage",
        "query WorkspaceUsage($workspaceId: UUID) { usage(workspaceId: $workspaceId) { workspaceId plan billingCycle periodStart bandwidthBytes bandwidthLimitBytes buildMinutes buildMinutesLimit requestsCount requestsLimit storageBytes storageLimitBytes projectsCount projectsLimit domainsCount domainsLimit seatsUsed seatsLimit totalDeployments readyDeployments buildingDeployments failedDeployments containerRamGibHours containerRamLimitGibHours containerCpuVcpuHours containerCpuLimitVcpuHours containerEgressGb containerEgressLimitGb } }",
        json!({ "workspaceId": ws.id }),
    )?;
    let usage = usage_data.get("usage").cloned().unwrap_or(Value::Null);

    if ctx.json {
        return ctx.print_json(&json!({
            "workspace": {
                "id": ws.id,
                "name": ws.name,
                "slug": ws.slug,
            },
            "subscription": subscription,
            "credits": credits,
            "usage": usage,
        }));
    }

    let plan = subscription
        .get("plan")
        .and_then(Value::as_str)
        .or_else(|| usage.get("plan").and_then(Value::as_str))
        .unwrap_or("free");
    let cycle = subscription
        .get("billingCycle")
        .and_then(Value::as_str)
        .or_else(|| usage.get("billingCycle").and_then(Value::as_str))
        .unwrap_or("monthly");
    let sub_status = subscription
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("active");
    let payg_enabled = subscription.get("paygEnabled").and_then(Value::as_bool);
    let payg_cap_cents = subscription
        .get("paygSpendCapCents")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let credit_cents = credits
        .get("balanceCents")
        .and_then(Value::as_i64)
        .or_else(|| {
            subscription
                .get("creditBalanceCents")
                .and_then(Value::as_i64)
        });

    println!(
        "Workspace Usage — {} ({})",
        sanitize_terminal_text(&ws.name),
        sanitize_terminal_text(&ws.slug)
    );
    println!(
        "  Plan:            {} ({}, {})",
        sanitize_terminal_text(plan),
        sanitize_terminal_text(cycle),
        sanitize_terminal_text(sub_status)
    );
    println!("  Credits:         {}", format_credits(credit_cents));
    println!(
        "  Pay-As-You-Go:   {}",
        match payg_enabled {
            Some(true) => {
                if payg_cap_cents > 0 {
                    format!("enabled (cap ${:.2}/mo)", payg_cap_cents as f64 / 100.0)
                } else {
                    "enabled (uncapped)".to_string()
                }
            }
            Some(false) => "disabled".to_string(),
            None => "unavailable".to_string(),
        }
    );

    let proj_used = usage.get("projectsCount").and_then(Value::as_i64);
    let proj_lim = usage.get("projectsLimit").and_then(Value::as_i64);
    let req_used = usage.get("requestsCount").and_then(Value::as_i64);
    let req_lim = usage.get("requestsLimit").and_then(Value::as_i64);
    let bw_used = usage.get("bandwidthBytes").and_then(Value::as_i64);
    let bw_lim = usage.get("bandwidthLimitBytes").and_then(Value::as_i64);
    let bm_used = usage.get("buildMinutes").and_then(Value::as_i64);
    let bm_lim = usage.get("buildMinutesLimit").and_then(Value::as_i64);
    let dom_used = usage.get("domainsCount").and_then(Value::as_i64);
    let dom_lim = usage.get("domainsLimit").and_then(Value::as_i64);
    let seats_used = usage.get("seatsUsed").and_then(Value::as_i64);
    let seats_lim = usage.get("seatsLimit").and_then(Value::as_i64);
    let storage_used = usage.get("storageBytes").and_then(Value::as_i64);
    let storage_lim = usage.get("storageLimitBytes").and_then(Value::as_i64);

    println!("\nQuotas & Cycle Metering:");
    println!(
        "  Projects:        {}",
        format_quota_count(proj_used, proj_lim, "")
    );
    println!(
        "  Edge requests:   {}",
        format_quota_count(req_used, req_lim, "")
    );
    println!("  Edge bandwidth:  {}", format_quota_bytes(bw_used, bw_lim));
    println!(
        "  Build Minutes:   {}",
        format_quota_count(bm_used, bm_lim, "min")
    );
    println!(
        "  Storage:         {}",
        format_quota_bytes(storage_used, storage_lim)
    );
    println!(
        "  Custom Domains:  {}",
        format_quota_count(dom_used, dom_lim, "")
    );
    println!(
        "  Seats:           {}",
        format_quota_count(seats_used, seats_lim, "")
    );
    for (label, used_key, limit_key, unit) in [
        (
            "Container RAM",
            "containerRamGibHours",
            "containerRamLimitGibHours",
            "GiB-hr",
        ),
        (
            "Container CPU",
            "containerCpuVcpuHours",
            "containerCpuLimitVcpuHours",
            "vCPU-hr",
        ),
        (
            "Container egress",
            "containerEgressGb",
            "containerEgressLimitGb",
            "GB",
        ),
    ] {
        let used = usage.get(used_key).and_then(Value::as_f64);
        let limit = usage.get(limit_key).and_then(Value::as_i64);
        if let Some(value) = container_usage(used, limit, unit) {
            println!("  {label}: {value}");
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguishes_included_usage_from_prepaid_usage() {
        assert_eq!(container_usage(Some(0.0), Some(0), "GB"), None);
        assert_eq!(container_usage(None, None, "GB"), None);
        assert_eq!(
            container_usage(Some(0.001), Some(0), "GB").as_deref(),
            Some("<0.01 GB (prepaid credits)")
        );
        assert_eq!(
            container_usage(Some(5.0), Some(15), "GB").as_deref(),
            Some("5.00 / 15 GB")
        );
        assert_eq!(
            container_usage(None, Some(15), "GB").as_deref(),
            Some("n/a / 15 GB")
        );
        assert_eq!(format_bytes(1 << 40), "1 TB");
    }

    #[test]
    fn missing_usage_fields_are_not_rendered_as_zero() {
        assert_eq!(format_credits(None), "unavailable");
        assert_eq!(format_credits(Some(1500)), "$15.00");
        assert_eq!(format_quota_count(None, None, ""), "n/a");
        assert_eq!(format_quota_count(Some(3), None, ""), "3 / n/a");
        assert_eq!(format_quota_count(None, Some(25), ""), "n/a / 25");
        assert_eq!(format_quota_count(Some(4), Some(-1), ""), "4 (unlimited)");
        assert_eq!(format_quota_bytes(None, None), "n/a");
        assert_eq!(
            format_quota_bytes(Some(1 << 30), Some(10 << 30)),
            "1 GB / 10 GB"
        );
    }
}
