use crate::commands::Context;
use crate::commands::workspaces::resolve_workspace;
use crate::http::{build_client, graphql_request, read_bounded_body, verbose_log};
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
            "failed to fetch {} (HTTP {}): {}",
            path_with_query,
            status.as_u16(),
            sanitize_terminal_text(&String::from_utf8_lossy(&body))
        );
    }
    serde_json::from_slice(&body).context("failed to decode billing JSON response")
}

fn format_bytes(bytes: i64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    if bytes as f64 >= GIB {
        format!("{:.2} GiB", bytes as f64 / GIB)
    } else if bytes as f64 >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB)
    } else {
        format!("{bytes} B")
    }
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
    let payg_enabled = subscription
        .get("paygEnabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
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
        })
        .unwrap_or(0);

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
    println!("  Credits:         ${:.2}", credit_cents as f64 / 100.0);
    println!(
        "  Pay-As-You-Go:   {}",
        if payg_enabled {
            if payg_cap_cents > 0 {
                format!("enabled (cap ${:.2}/mo)", payg_cap_cents as f64 / 100.0)
            } else {
                "enabled (uncapped)".to_string()
            }
        } else {
            "disabled".to_string()
        }
    );

    let proj_used = usage
        .get("projectsCount")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let proj_lim = usage
        .get("projectsLimit")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let req_used = usage
        .get("requestsCount")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let req_lim = usage
        .get("requestsLimit")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let bw_used = usage
        .get("bandwidthBytes")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let bw_lim = usage
        .get("bandwidthLimitBytes")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let bm_used = usage
        .get("buildMinutes")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let bm_lim = usage
        .get("buildMinutesLimit")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let dom_used = usage
        .get("domainsCount")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let dom_lim = usage
        .get("domainsLimit")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let seats_used = usage.get("seatsUsed").and_then(Value::as_i64).unwrap_or(0);
    let seats_lim = usage.get("seatsLimit").and_then(Value::as_i64).unwrap_or(0);
    let ram_used = usage
        .get("containerRamGibHours")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let ram_lim = usage
        .get("containerRamLimitGibHours")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let cpu_used = usage
        .get("containerCpuVcpuHours")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let cpu_lim = usage
        .get("containerCpuLimitVcpuHours")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    println!("\nQuotas & Cycle Metering:");
    println!("  Projects:        {proj_used} / {proj_lim}");
    println!("  Requests:        {req_used} / {req_lim}");
    println!(
        "  Bandwidth:       {} / {}",
        format_bytes(bw_used),
        format_bytes(bw_lim)
    );
    println!("  Build Minutes:   {bm_used} / {bm_lim} min");
    println!("  Custom Domains:  {dom_used} / {dom_lim}");
    println!("  Seats:           {seats_used} / {seats_lim}");
    println!("  Container RAM:   {ram_used:.2} / {ram_lim} GiB-hr");
    println!("  Container CPU:   {cpu_used:.2} / {cpu_lim} vCPU-hr");

    Ok(())
}
