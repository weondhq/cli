use crate::cli::EdgeModeArg;
use crate::commands::{Context, fetch_project_detail, resolve_project};
use crate::http::graphql_request;
use crate::sanitize::sanitize_terminal_text;
use anyhow::{Result, bail};
use serde_json::{Map, Value, json};

pub struct SettingsPatch<'a> {
    pub container_level: Option<&'a str>,
    pub port: Option<u16>,
    pub healthcheck_path: Option<&'a str>,
    pub release_command: Option<&'a str>,
    pub cf_mode: Option<EdgeModeArg>,
    pub start_command: Option<&'a str>,
    pub build_command: Option<&'a str>,
    pub install_command: Option<&'a str>,
    pub branch: Option<&'a str>,
}

pub fn run_get(ctx: &Context, project_slug: Option<&str>) -> Result<()> {
    let auth = ctx.resolve_auth()?;
    let project = resolve_project(ctx, auth.access_token.as_str(), project_slug)?;
    let detail = fetch_project_detail(ctx, auth.access_token.as_str(), &project)?;

    if ctx.json {
        return ctx.print_json(&detail);
    }

    let str_or = |key: &str, fallback: &'static str| -> &str {
        detail
            .get(key)
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(fallback)
    };
    let port_str = detail
        .get("port")
        .and_then(|v| v.as_i64())
        .map(|p| p.to_string())
        .unwrap_or_else(|| "auto".to_string());

    println!(
        "Project settings for '{}':",
        sanitize_terminal_text(&project.slug)
    );
    println!(
        "  Execution mode:    {}",
        sanitize_terminal_text(str_or("cfMode", "pages"))
    );
    println!(
        "  Production branch: {}",
        sanitize_terminal_text(str_or("productionBranch", "main"))
    );
    println!(
        "  Region policy:     {}",
        sanitize_terminal_text(str_or("regionPolicy", "global"))
    );
    println!("  Container port:    {port_str}");
    println!(
        "  Healthcheck path:  {}",
        sanitize_terminal_text(str_or("healthcheckPath", "/"))
    );
    println!(
        "  CPU / Memory:      {} / {}",
        sanitize_terminal_text(str_or("cpuLimit", "1")),
        sanitize_terminal_text(str_or("memoryLimit", "512m"))
    );
    println!(
        "  Install command:   {}",
        sanitize_terminal_text(str_or("installCommand", "—"))
    );
    println!(
        "  Build command:     {}",
        sanitize_terminal_text(str_or("buildCommand", "—"))
    );
    println!(
        "  Start command:     {}",
        sanitize_terminal_text(str_or("startCommand", "—"))
    );
    println!(
        "  Release command:   {}",
        sanitize_terminal_text(str_or("releaseCommand", "—"))
    );
    println!(
        "  Private address:   {}",
        sanitize_terminal_text(str_or("privateServiceHost", "—"))
    );
    Ok(())
}

pub(crate) fn validate_healthcheck_path(raw: &str) -> Result<String> {
    if raw.chars().any(char::is_control) {
        bail!("--healthcheck-path must not contain control characters");
    }
    let trimmed = raw.trim();
    if !trimmed.starts_with('/') {
        bail!("--healthcheck-path must start with '/'");
    }
    if trimmed.chars().any(char::is_whitespace) {
        bail!("--healthcheck-path must not contain whitespace");
    }
    if trimmed.contains("..") {
        bail!("--healthcheck-path must not contain '..'");
    }
    Ok(trimmed.to_string())
}

pub fn run_set(ctx: &Context, project_slug: Option<&str>, patch: SettingsPatch<'_>) -> Result<()> {
    let mut input = Map::new();

    if let Some(raw_level) = patch.container_level {
        let canonical = super::validate_container_level(raw_level)?;
        input.insert("containerLevel".to_string(), json!(canonical));
    }
    if let Some(mode) = patch.cf_mode {
        input.insert("cfMode".to_string(), json!(mode.as_str()));
        if mode == EdgeModeArg::BackgroundWorker && patch.port.is_none() {
            input.insert("port".to_string(), json!(0));
        }
    }
    if let Some(port) = patch.port {
        if port == 0
            && let Some(mode) = patch.cf_mode
            && mode != EdgeModeArg::BackgroundWorker
        {
            bail!("--port 0 is only valid for background_worker mode");
        }
        input.insert("port".to_string(), json!(port));
    }
    if let Some(hc) = patch.healthcheck_path {
        let clean_hc = validate_healthcheck_path(hc)?;
        input.insert("healthcheckPath".to_string(), json!(clean_hc));
    }
    if let Some(rel) = patch.release_command {
        let trimmed = super::validate_build_command(rel, "--release-command")?;
        if trimmed.is_empty() {
            input.insert("releaseCommand".to_string(), Value::Null);
        } else {
            input.insert("releaseCommand".to_string(), json!(trimmed));
        }
    }
    if let Some(cmd) = patch.start_command {
        let trimmed = super::validate_build_command(cmd, "--start-command")?;
        if trimmed.is_empty() {
            input.insert("startCommand".to_string(), Value::Null);
        } else {
            input.insert("startCommand".to_string(), json!(trimmed));
        }
    }
    if let Some(cmd) = patch.build_command {
        let trimmed = super::validate_build_command(cmd, "--build-command")?;
        if trimmed.is_empty() {
            input.insert("buildCommand".to_string(), Value::Null);
        } else {
            input.insert("buildCommand".to_string(), json!(trimmed));
        }
    }
    if let Some(cmd) = patch.install_command {
        let trimmed = super::validate_build_command(cmd, "--install-command")?;
        if trimmed.is_empty() {
            input.insert("installCommand".to_string(), Value::Null);
        } else {
            input.insert("installCommand".to_string(), json!(trimmed));
        }
    }
    if let Some(raw_branch) = patch.branch {
        let branch = super::validate_branch_name(raw_branch)?;
        input.insert("productionBranch".to_string(), json!(branch));
    }

    if input.is_empty() {
        bail!(
            "specify at least one setting to update (e.g. --container-level, --port, --healthcheck-path, --release-command, --cf-mode)"
        );
    }

    let auth = ctx.resolve_auth()?;
    let project = resolve_project(ctx, auth.access_token.as_str(), project_slug)?;

    if patch.port == Some(0) && patch.cf_mode.is_none() {
        let current_mode = if !project.cf_mode.trim().is_empty() {
            project.cf_mode.clone()
        } else {
            let detail = fetch_project_detail(ctx, auth.access_token.as_str(), &project)?;
            detail
                .get("cfMode")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        };
        if !super::is_background_worker_mode(&current_mode) {
            bail!(
                "--port 0 is only valid for background_worker mode (current mode is '{}')",
                sanitize_terminal_text(if current_mode.trim().is_empty() {
                    "unknown"
                } else {
                    current_mode.trim()
                })
            );
        }
    }

    let data = graphql_request(
        &ctx.api_base,
        auth.access_token.as_str(),
        ctx.verbose,
        "UpdateProject",
        "mutation UpdateProject($id: UUID!, $input: PatchProjectInput!) { updateProject(id: $id, input: $input) { id } }",
        json!({
            "id": project.id,
            "input": Value::Object(input.clone()),
        }),
    )?;

    if ctx.json {
        return ctx.print_json(&json!({
            "project": project.slug,
            "applied": Value::Object(input),
            "result": data.get("updateProject"),
        }));
    }

    println!(
        "Updated settings for '{}'.",
        sanitize_terminal_text(&project.slug)
    );
    for (k, v) in &input {
        let rendered = match v {
            Value::Null => "(cleared)".to_string(),
            Value::String(s) => sanitize_terminal_text(s),
            other => other.to_string(),
        };
        println!("  {k}: {rendered}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_patch<'a>() -> SettingsPatch<'a> {
        SettingsPatch {
            container_level: None,
            port: None,
            healthcheck_path: None,
            release_command: None,
            cf_mode: None,
            start_command: None,
            build_command: None,
            install_command: None,
            branch: None,
        }
    }

    fn offline_ctx() -> Context {
        Context {
            api_base: "https://api.weond.com".into(),
            json: true,
            verbose: false,
            token_override: Some(zeroize::Zeroizing::new("tok_test".into())),
            token_source_hint: None,
        }
    }

    #[test]
    fn validates_healthcheck_path_and_rejects_empty_and_invalid_inputs() {
        assert_eq!(validate_healthcheck_path(" /healthz ").unwrap(), "/healthz");
        assert!(validate_healthcheck_path("healthz").is_err());
        assert!(validate_healthcheck_path("/health z").is_err());
        assert!(validate_healthcheck_path("/health\n").is_err());
        assert!(validate_healthcheck_path("/../etc/passwd").is_err());

        let ctx = offline_ctx();

        let mut p = empty_patch();
        p.branch = Some("");
        assert!(run_set(&ctx, Some("app"), p).is_err());

        let mut p = empty_patch();
        p.branch = Some("-u");
        assert!(
            run_set(&ctx, Some("app"), p)
                .unwrap_err()
                .to_string()
                .contains("cannot start with '-'")
        );

        let mut p = empty_patch();
        p.container_level = Some("");
        assert!(run_set(&ctx, Some("app"), p).is_err());

        let mut p = empty_patch();
        p.container_level = Some("level-invalid");
        assert!(run_set(&ctx, Some("app"), p).is_err());

        let mut p = empty_patch();
        p.build_command = Some("npm run build; id");
        assert!(
            run_set(&ctx, Some("app"), p)
                .unwrap_err()
                .to_string()
                .contains("disallowed shell metacharacters")
        );

        let mut p = empty_patch();
        p.cf_mode = Some(EdgeModeArg::Containers);
        p.port = Some(0);
        assert!(
            run_set(&ctx, Some("app"), p)
                .unwrap_err()
                .to_string()
                .contains("--port 0")
        );
    }

    #[test]
    fn switching_to_background_worker_sets_port_zero_and_allows_port_zero_when_already_worker() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(Vec::<String>::new()));
        let captured_clone = Arc::clone(&captured);

        let handle = std::thread::spawn(move || {
            // Call 1: switch to background_worker without --port -> GET /api/projects, POST /req UpdateProject
            // Call 2: --port 0 without --cf-mode on existing background_worker -> GET /api/projects, POST /req UpdateProject
            // Call 3: --port 0 without --cf-mode on containers project -> GET /api/projects (fails before UpdateProject)
            for idx in 0..5 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                captured_clone.lock().unwrap().push(req);

                let body = match idx {
                    0 => json!({
                        "data": {
                            "projects": [{
                                "id": "proj-1",
                                "slug": "my-app",
                                "workspaceId": "ws-1",
                                "cfMode": "containers"
                            }]
                        }
                    })
                    .to_string(),
                    1 | 3 => json!({
                        "data": { "updateProject": { "id": "proj-1" } }
                    })
                    .to_string(),
                    2 => json!({
                        "data": {
                            "projects": [{
                                "id": "proj-1",
                                "slug": "my-app",
                                "workspaceId": "ws-1",
                                "cfMode": "background_worker"
                            }]
                        }
                    })
                    .to_string(),
                    _ => json!({
                        "data": {
                            "projects": [{
                                "id": "proj-web",
                                "slug": "web-app",
                                "workspaceId": "ws-1",
                                "cfMode": "containers"
                            }]
                        }
                    })
                    .to_string(),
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
            token_override: Some(zeroize::Zeroizing::new("tok_test".into())),
            token_source_hint: None,
        };

        let mut p1 = empty_patch();
        p1.cf_mode = Some(EdgeModeArg::BackgroundWorker);
        run_set(&ctx, Some("my-app"), p1).unwrap();

        let mut p2 = empty_patch();
        p2.port = Some(0);
        run_set(&ctx, Some("my-app"), p2).unwrap();

        let mut p3 = empty_patch();
        p3.port = Some(0);
        let err = run_set(&ctx, Some("web-app"), p3).unwrap_err();
        assert!(err.to_string().contains("--port 0 is only valid"));

        handle.join().unwrap();

        let reqs = captured.lock().unwrap();
        assert!(reqs[1].contains("\"cfMode\":\"background_worker\""));
        assert!(reqs[1].contains("\"port\":0"));
        assert!(reqs[3].contains("\"port\":0"));
    }

    #[test]
    fn allows_port_zero_when_existing_cf_mode_is_legacy_background() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(Vec::<String>::new()));
        let captured_clone = Arc::clone(&captured);

        let handle = std::thread::spawn(move || {
            for idx in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                captured_clone.lock().unwrap().push(req);

                let body = match idx {
                    0 => json!({
                        "data": {
                            "projects": [{
                                "id": "proj-legacy",
                                "slug": "legacy-worker",
                                "workspaceId": "ws-1",
                                "cfMode": "background"
                            }]
                        }
                    })
                    .to_string(),
                    _ => json!({
                        "data": { "updateProject": { "id": "proj-legacy" } }
                    })
                    .to_string(),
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
            token_override: Some(zeroize::Zeroizing::new("tok_test".into())),
            token_source_hint: None,
        };

        let mut p = empty_patch();
        p.port = Some(0);
        run_set(&ctx, Some("legacy-worker"), p).unwrap();

        handle.join().unwrap();

        let reqs = captured.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        assert!(reqs[1].contains("\"port\":0"));
    }
}
