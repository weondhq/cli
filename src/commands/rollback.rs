use crate::commands::{Context, resolve_project};
use crate::http::{
    build_client, format_rest_error, graphql_request, read_bounded_body, verbose_log,
};
use crate::sanitize::sanitize_terminal_text;
use anyhow::{Context as _, Result, bail};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::StatusCode;
use serde::Deserialize;
use serde_json::json;
use std::time::Duration;

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RollbackOutcomePayload {
    #[serde(default)]
    active_deployment_id: Option<String>,
    #[serde(default)]
    demoted_deployment_id: Option<String>,
    #[serde(default)]
    mode: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RollbackRestEnvelope {
    #[serde(default)]
    data: Option<RollbackOutcomePayload>,
    #[serde(default)]
    active_deployment_id: Option<String>,
    #[serde(default)]
    demoted_deployment_id: Option<String>,
    #[serde(default)]
    mode: Option<String>,
}

fn parse_rest_rollback_response(body: &[u8]) -> Result<RollbackOutcomePayload> {
    let env: RollbackRestEnvelope =
        serde_json::from_slice(body).context("failed to decode rollback response")?;
    let payload = if let Some(inner) = env.data {
        RollbackOutcomePayload {
            active_deployment_id: inner.active_deployment_id.or(env.active_deployment_id),
            demoted_deployment_id: inner.demoted_deployment_id.or(env.demoted_deployment_id),
            mode: inner.mode.or(env.mode),
        }
    } else {
        RollbackOutcomePayload {
            active_deployment_id: env.active_deployment_id,
            demoted_deployment_id: env.demoted_deployment_id,
            mode: env.mode,
        }
    };
    if payload
        .active_deployment_id
        .as_deref()
        .map(str::trim)
        .is_none_or(str::is_empty)
    {
        bail!("rollback response is missing activeDeploymentId");
    }
    Ok(payload)
}

fn non_empty_opt(raw: Option<String>) -> Option<String> {
    raw.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

pub fn run(ctx: &Context, deployment_id: Option<&str>, project_slug: Option<&str>) -> Result<()> {
    let clean_dep = match deployment_id {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                bail!("deployment ID cannot be empty");
            }
            Some(trimmed)
        }
        None => None,
    };

    let auth = ctx.resolve_auth()?;
    let project = resolve_project(ctx, auth.access_token.as_str(), project_slug)?;

    let (active_id, demoted_id, mode) = match clean_dep {
        Some(dep_id) => {
            let data = graphql_request(
                &ctx.api_base,
                auth.access_token.as_str(),
                ctx.verbose,
                "RollbackDeployment",
                "mutation RollbackDeployment($projectId: UUID!, $deploymentId: UUID!) { rollbackDeployment(projectId: $projectId, deploymentId: $deploymentId) { activeDeploymentId } }",
                json!({
                    "projectId": project.id,
                    "deploymentId": dep_id,
                }),
            )?;
            let rb = data.get("rollbackDeployment");
            let active = rb
                .and_then(|r| r.get("activeDeploymentId"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(dep_id)
                .to_string();
            let demoted = non_empty_opt(
                rb.and_then(|r| r.get("demotedDeploymentId"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
            );
            let mode = non_empty_opt(
                rb.and_then(|r| r.get("mode"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
            );
            (active, demoted, mode)
        }
        None => {
            let encoded_id = utf8_percent_encode(&project.id, NON_ALPHANUMERIC).to_string();
            let endpoint = format!("{}/api/projects/{encoded_id}/rollback", ctx.api_base);
            verbose_log(ctx.verbose, &format!("POST {endpoint}"));
            let client = build_client(Duration::from_secs(30))?;
            let resp = client
                .post(&endpoint)
                .bearer_auth(auth.access_token.as_str())
                .json(&json!({}))
                .send()
                .context("failed to trigger fast rollback")?;
            let status = resp.status();
            verbose_log(
                ctx.verbose,
                &format!("POST {endpoint} -> HTTP {}", status.as_u16()),
            );
            let body = read_bounded_body(resp)?;
            if status == StatusCode::UNAUTHORIZED {
                bail!(
                    "session token is invalid or expired; run 'weonc connect' or check WEOND_TOKEN"
                );
            }
            if !status.is_success() {
                bail!("rollback failed ({})", format_rest_error(status, &body));
            }
            let outcome = parse_rest_rollback_response(&body)?;
            (
                outcome.active_deployment_id.unwrap_or_default(),
                non_empty_opt(outcome.demoted_deployment_id),
                non_empty_opt(outcome.mode),
            )
        }
    };

    if ctx.json {
        let mut out = serde_json::Map::new();
        out.insert("project".to_string(), json!(project.slug));
        out.insert("activeDeploymentId".to_string(), json!(active_id));
        if let Some(ref d) = demoted_id {
            out.insert("demotedDeploymentId".to_string(), json!(d));
        }
        if let Some(ref m) = mode {
            out.insert("mode".to_string(), json!(m));
        }
        return ctx.print_json(&serde_json::Value::Object(out));
    }

    if demoted_id.is_some() || mode.is_some() {
        let mut details = Vec::new();
        if let Some(ref d) = demoted_id {
            details.push(format!("demoted: {}", sanitize_terminal_text(d)));
        }
        if let Some(ref m) = mode {
            details.push(format!("mode: {}", sanitize_terminal_text(m)));
        }
        println!(
            "Rolled back project '{}' to deployment {} ({}).",
            sanitize_terminal_text(&project.slug),
            sanitize_terminal_text(&active_id),
            details.join(", ")
        );
    } else {
        println!(
            "Promoted deployment {} on project '{}' to production.",
            sanitize_terminal_text(&active_id),
            sanitize_terminal_text(&project.slug)
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use zeroize::Zeroizing;

    #[test]
    fn rejects_empty_explicit_deployment_id_before_network() {
        let ctx = Context {
            api_base: "https://api.weond.com".into(),
            json: false,
            verbose: false,
            token_override: Some(Zeroizing::new("tok_test".into())),
            token_source_hint: None,
        };
        let err = run(&ctx, Some("   "), Some("my-app")).unwrap_err();
        assert!(err.to_string().contains("deployment ID cannot be empty"));
    }

    #[test]
    fn parses_rest_rollback_top_level_and_data_envelopes() {
        let top = br#"{"activeDeploymentId":"dep-prev","demotedDeploymentId":"dep-bad","mode":"artifact_restore"}"#;
        let parsed_top = parse_rest_rollback_response(top).unwrap();
        assert_eq!(parsed_top.active_deployment_id.as_deref(), Some("dep-prev"));
        assert_eq!(parsed_top.demoted_deployment_id.as_deref(), Some("dep-bad"));
        assert_eq!(parsed_top.mode.as_deref(), Some("artifact_restore"));

        let wrapped = br#"{"data":{"activeDeploymentId":"dep-new","demotedDeploymentId":"dep-faulty","mode":"rebuild"}}"#;
        let parsed_wrapped = parse_rest_rollback_response(wrapped).unwrap();
        assert_eq!(
            parsed_wrapped.active_deployment_id.as_deref(),
            Some("dep-new")
        );
        assert_eq!(
            parsed_wrapped.demoted_deployment_id.as_deref(),
            Some("dep-faulty")
        );
        assert_eq!(parsed_wrapped.mode.as_deref(), Some("rebuild"));

        assert!(parse_rest_rollback_response(br#"{"mode":"rebuild"}"#).is_err());
    }

    #[test]
    fn optional_id_calls_rest_rollback_and_explicit_id_preserves_graphql() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            for idx in 0..4 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let body = match idx {
                    0 | 2 => {
                        assert!(req.starts_with("GET /api/projects "));
                        json!({
                            "data": {
                                "projects": [{
                                    "id": "proj-rb-1",
                                    "slug": "my-app",
                                    "workspaceId": "ws-1"
                                }]
                            }
                        })
                        .to_string()
                    }
                    1 => {
                        assert!(req.starts_with("POST /api/projects/proj%2Drb%2D1/rollback "));
                        json!({
                            "activeDeploymentId": "dep-healthy",
                            "demotedDeploymentId": "dep-broken",
                            "mode": "artifact_restore"
                        })
                        .to_string()
                    }
                    _ => {
                        assert!(req.starts_with("POST /req "));
                        assert!(req.contains("\"RollbackDeployment\""));
                        assert!(req.contains("dep-explicit"));
                        json!({
                            "data": {
                                "rollbackDeployment": {
                                    "activeDeploymentId": "dep-explicit"
                                }
                            }
                        })
                        .to_string()
                    }
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(resp.as_bytes()).unwrap();
            }
        });

        let ctx = Context {
            api_base: format!("http://{addr}"),
            json: true,
            verbose: false,
            token_override: Some(Zeroizing::new("tok_test".into())),
            token_source_hint: None,
        };
        run(&ctx, None, Some("my-app")).unwrap();
        run(&ctx, Some("dep-explicit"), Some("my-app")).unwrap();
        handle.join().unwrap();
    }
}
