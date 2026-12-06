use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use tempfile::tempdir;

#[derive(Debug, Clone)]
struct CapturedRequest {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl CapturedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        let target = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(k, _)| k.to_ascii_lowercase() == target)
            .map(|(_, v)| v.as_str())
    }
}

struct MockServer {
    base_url: String,
    captured: Arc<Mutex<Vec<CapturedRequest>>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Drop for MockServer {
    fn drop(&mut self) {
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn spawn_mock_server<F>(expected_requests: usize, handler: F) -> MockServer
where
    F: Fn(usize, &CapturedRequest) -> (u16, String) + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let captured_ref = Arc::clone(&captured);

    let handle = thread::spawn(move || {
        for idx in 0..expected_requests {
            let (mut stream, _) = listener.accept().unwrap();
            let req = read_http_request(&mut stream);
            let (status, resp_body) = handler(idx, &req);
            captured_ref.lock().unwrap().push(req);
            let reason = match status {
                200 => "OK",
                201 => "Created",
                401 => "Unauthorized",
                403 => "Forbidden",
                404 => "Not Found",
                _ => "Error",
            };
            let raw = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                resp_body.len()
            );
            stream.write_all(raw.as_bytes()).unwrap();
            stream.flush().unwrap();
        }
    });

    MockServer {
        base_url: format!("http://{addr}"),
        captured,
        handle: Some(handle),
    }
}

fn read_http_request(stream: &mut std::net::TcpStream) -> CapturedRequest {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end;
    loop {
        let n = stream.read(&mut chunk).unwrap();
        if n == 0 {
            panic!("unexpected EOF while reading HTTP headers");
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
    }

    let head_str = String::from_utf8_lossy(&buf[..header_end - 4]);
    let mut lines = head_str.split("\r\n");
    let request_line = lines.next().unwrap();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap().to_string();
    let path = parts.next().unwrap().to_string();

    let mut headers = Vec::new();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_string();
            let val = v.trim().to_string();
            if key.eq_ignore_ascii_case("content-length") {
                content_length = val.parse().unwrap_or(0);
            }
            headers.push((key, val));
        }
    }

    while buf.len() < header_end + content_length {
        let n = stream.read(&mut chunk).unwrap();
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }

    let body_bytes = &buf[header_end..(header_end + content_length).min(buf.len())];
    let body = String::from_utf8_lossy(body_bytes).to_string();

    CapturedRequest {
        method,
        path,
        headers,
        body,
    }
}

fn weonc_cmd(config_dir: &std::path::Path, cwd: &std::path::Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_weonc"));
    cmd.current_dir(cwd)
        .env_remove("WEOND_TOKEN")
        .env_remove("WEOND_API_URL")
        .env("XDG_CONFIG_HOME", config_dir)
        .env("HOME", config_dir);
    cmd
}

#[test]
fn cli_version_outputs_1_4_0() {
    let tmp = tempdir().unwrap();
    let out = weonc_cmd(tmp.path(), tmp.path())
        .arg("--version")
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "weonc 1.4.0");
}

#[test]
fn connect_token_saves_and_weond_token_overrides_without_persisting() {
    let tmp = tempdir().unwrap();
    let cfg_dir = tmp.path().join("cfg");
    let work_dir = tmp.path().join("work");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::create_dir_all(&work_dir).unwrap();

    let server = spawn_mock_server(3, |idx, _req| {
        match idx {
        0 => (
            200,
            json!({
                "authenticated": true,
                "user": { "id": "u-1", "email": "dev@weond.com", "name": "Dev", "provider": "" }
            })
            .to_string(),
        ),
        1 => (
            200,
            json!({
                "authenticated": true,
                "user": { "id": "u-ci", "email": "ci@weond.com", "name": "CI", "provider": "" }
            })
            .to_string(),
        ),
        _ => (
            200,
            json!({
                "authenticated": true,
                "user": { "id": "u-1", "email": "dev@weond.com", "name": "Dev", "provider": "github" }
            })
            .to_string(),
        ),
    }
    });

    // 1. `weonc connect --token` validates via GET /req/auth/me and saves token.json.
    let conn = weonc_cmd(&cfg_dir, &work_dir)
        .args([
            "--api",
            &server.base_url,
            "connect",
            "--token",
            "pat_saved_1234567890",
        ])
        .output()
        .unwrap();
    assert!(
        conn.status.success(),
        "connect failed: {}",
        String::from_utf8_lossy(&conn.stderr)
    );
    let token_path = cfg_dir.join("weonc").join("token.json");
    assert!(token_path.exists());

    // 2. `WEOND_TOKEN` overrides token.json without overwriting it.
    let whoami_env = weonc_cmd(&cfg_dir, &work_dir)
        .env("WEOND_TOKEN", "pat_env_override_999")
        .args(["--api", &server.base_url, "whoami"])
        .output()
        .unwrap();
    assert!(whoami_env.status.success());
    let stdout_env = String::from_utf8_lossy(&whoami_env.stdout);
    assert!(stdout_env.contains("env: WEOND_TOKEN"));
    assert!(stdout_env.contains("API token"));

    // 3. Stored token remains intact and is used when WEOND_TOKEN is unset.
    let whoami_file = weonc_cmd(&cfg_dir, &work_dir)
        .args(["--api", &server.base_url, "whoami"])
        .output()
        .unwrap();
    assert!(whoami_file.status.success());
    let stdout_file = String::from_utf8_lossy(&whoami_file.stdout);
    assert!(stdout_file.contains("config: token.json"));
    assert!(stdout_file.contains("github"));

    let reqs = server.captured.lock().unwrap();
    assert_eq!(reqs[0].path, "/req/auth/me");
    assert_eq!(
        reqs[0].header("authorization"),
        Some("Bearer pat_saved_1234567890")
    );
    assert_eq!(
        reqs[1].header("authorization"),
        Some("Bearer pat_env_override_999")
    );
    assert_eq!(
        reqs[2].header("authorization"),
        Some("Bearer pat_saved_1234567890")
    );
}

#[test]
fn connect_token_stdin_rejects_401_without_writing_file() {
    let tmp = tempdir().unwrap();
    let cfg_dir = tmp.path().join("cfg");
    std::fs::create_dir_all(&cfg_dir).unwrap();

    let server = spawn_mock_server(1, |_idx, _req| {
        (
            401,
            json!({"error":{"message":"invalid token"}}).to_string(),
        )
    });

    let mut child = weonc_cmd(&cfg_dir, tmp.path())
        .args(["--api", &server.base_url, "connect", "--token-stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"pat_invalid\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(!out.status.success());
    assert!(!cfg_dir.join("weonc").join("token.json").exists());
}

#[test]
fn projects_link_deploy_rollback_env_domains_logs_and_disconnect_flow() {
    let tmp = tempdir().unwrap();
    let cfg_dir = tmp.path().join("cfg");
    let work_dir = tmp.path().join("project");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::create_dir_all(&work_dir).unwrap();

    let projects_resp = json!({
        "data": {
            "projects": [{
                "id": "proj-1111",
                "name": "My App",
                "slug": "my-app",
                "workspaceId": "ws-2222",
                "repoFullName": "weondhq/my-app",
                "status": "ready",
                "previewUrl": "https://my-app.weond.app"
            }]
        }
    })
    .to_string();

    // Sequence of calls:
    // 0: projects list -> GET /api/projects
    // 1: link my-app -> GET /api/projects
    // 2: deploy (from link file) -> GET /api/projects (resolve saved project id)
    // 3: deploy -> POST /api/projects/my-app/deploy
    // 4..5: rollback dep-99 -> GET /api/projects, POST /req (RollbackDeployment)
    // 6..7: env list -e preview -> GET /api/projects, POST /req (WorkspaceCatalog)
    // 8..9: env set API_URL val -e preview -> GET /api/projects, POST /req (SetEnvVar)
    // 10..11: env rm API_URL -e preview -> GET /api/projects, POST /req (DeleteEnvVar)
    // 12..13: domains list -> GET /api/projects, POST /req (WorkspaceCatalog)
    // 14..15: domains add app.example.com -> GET /api/projects, POST /req (AddDomain)
    // 16: domains verify dom-1 -> POST /req (VerifyDomain)
    // 17: logs dep-99 -> GET /api/deployments/dep-99/logs?limit=25
    let server = spawn_mock_server(18, move |_idx, req| {
        if req.method == "GET" && req.path == "/api/projects" {
            return (200, projects_resp.clone());
        }
        if req.method == "POST"
            && (req.path == "/api/projects/my-app/deploy"
                || req.path == "/api/projects/my%2Dapp/deploy")
        {
            return (
                201,
                json!({
                    "data": {
                        "deploymentId": "dep-99",
                        "project": { "previewUrl": "https://my-app.weond.app" }
                    }
                })
                .to_string(),
            );
        }
        if req.method == "GET"
            && (req.path.starts_with("/api/deployments/dep-99/logs")
                || req.path.starts_with("/api/deployments/dep%2D99/logs"))
        {
            return (
                200,
                json!({
                    "data": {
                        "logs": [{
                            "id": "1",
                            "stream": "stdout",
                            "message": "build\u{001b}[31m ok",
                            "createdAt": "2026-11-23T15:00:00Z"
                        }]
                    }
                })
                .to_string(),
            );
        }
        if req.method == "POST" && req.path == "/req" {
            let body: Value = serde_json::from_str(&req.body).unwrap();
            let op = body
                .get("operationName")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            match op {
                "RollbackDeployment" => {
                    return (
                        200,
                        json!({ "data": { "rollbackDeployment": { "activeDeploymentId": "dep-99" } } })
                            .to_string(),
                    );
                }
                "WorkspaceCatalog" => {
                    let q = body.get("query").and_then(|v| v.as_str()).unwrap_or("");
                    assert!(!q.contains("updatedAt"));
                    assert!(!q.contains("cnameTarget"));
                    return (
                        200,
                        json!({
                            "data": {
                                "catalog": {
                                    "projects": [{
                                        "id": "proj-1111",
                                        "env": [
                                            { "id": "e1", "key": "PREVIEW_KEY", "environments": ["preview"] },
                                            { "id": "e2", "key": "PROD_ONLY", "environments": ["production"] }
                                        ]
                                    }],
                                    "domains": [{
                                        "id": "dom-1",
                                        "projectId": "proj-1111",
                                        "hostname": "app.example.com",
                                        "status": "active",
                                        "sslStatus": "active"
                                    }]
                                }
                            }
                        })
                        .to_string(),
                    );
                }
                "SetEnvVar" => {
                    assert_eq!(body["variables"]["environments"], json!(["preview"]));
                    return (
                        200,
                        json!({ "data": { "setEnvVar": { "key": "API_URL" } } }).to_string(),
                    );
                }
                "DeleteEnvVar" => {
                    assert_eq!(body["variables"]["environments"], json!(["preview"]));
                    return (
                        200,
                        json!({ "data": { "deleteEnvVar": { "deleted": true } } }).to_string(),
                    );
                }
                "AddDomain" => {
                    return (
                        200,
                        json!({
                            "data": {
                                "addDomain": {
                                    "id": "dom-1",
                                    "hostname": "app.example.com",
                                    "status": "pending",
                                    "cname": { "name": "app", "value": "edge.weond.app" },
                                    "verification": { "type": "TXT", "name": "_weond", "value": "tok123" }
                                }
                            }
                        })
                        .to_string(),
                    );
                }
                "VerifyDomain" => {
                    return (
                        200,
                        json!({
                            "data": {
                                "verifyDomain": {
                                    "hostname": "app.example.com",
                                    "status": "active",
                                    "sslStatus": "active",
                                    "lastError": ""
                                }
                            }
                        })
                        .to_string(),
                    );
                }
                other => panic!("unexpected GraphQL op: {other}"),
            }
        }
        panic!("unexpected request: {} {}", req.method, req.path);
    });

    let run = |args: &[&str]| {
        weonc_cmd(&cfg_dir, &work_dir)
            .env("WEOND_TOKEN", "pat_ci_token")
            .arg("--api")
            .arg(&server.base_url)
            .args(args)
            .output()
            .unwrap()
    };

    let p = run(&["projects", "list"]);
    assert!(p.status.success());
    assert!(String::from_utf8_lossy(&p.stdout).contains("my-app"));

    let l = run(&["link", "my-app"]);
    assert!(l.status.success());
    assert!(work_dir.join(".weond.json").exists());

    let d = run(&["deploy"]);
    assert!(d.status.success());
    assert!(String::from_utf8_lossy(&d.stdout).contains("dep-99"));

    let rb = run(&["rollback", "dep-99"]);
    assert!(rb.status.success());
    assert!(String::from_utf8_lossy(&rb.stdout).contains("dep-99"));

    let el = run(&["env", "list", "-e", "preview"]);
    assert!(el.status.success());
    let el_out = String::from_utf8_lossy(&el.stdout);
    assert!(el_out.contains("PREVIEW_KEY"));
    assert!(!el_out.contains("PROD_ONLY"));

    let es = run(&[
        "env",
        "set",
        "API_URL",
        "https://api.example.com",
        "-e",
        "preview",
    ]);
    assert!(es.status.success());

    let er = run(&["env", "rm", "API_URL", "-e", "preview"]);
    assert!(er.status.success());

    let dl = run(&["domains", "list"]);
    assert!(dl.status.success());
    assert!(String::from_utf8_lossy(&dl.stdout).contains("app.example.com"));

    let da = run(&["domains", "add", "app.example.com"]);
    assert!(da.status.success());
    assert!(String::from_utf8_lossy(&da.stdout).contains("edge.weond.app"));

    let dv = run(&["domains", "verify", "dom-1"]);
    assert!(dv.status.success());

    let lg = run(&["logs", "dep-99", "-n", "25"]);
    assert!(lg.status.success());
    let lg_out = String::from_utf8_lossy(&lg.stdout);
    assert!(lg_out.contains("build ok"));
    assert!(!lg_out.contains("\x1b[31m"));

    // Disconnect notes WEOND_TOKEN without erroring when token.json is absent.
    let disc = run(&["disconnect"]);
    assert!(disc.status.success());
    assert!(String::from_utf8_lossy(&disc.stdout).contains("WEOND_TOKEN"));

    for req in server.captured.lock().unwrap().iter() {
        assert_eq!(req.header("authorization"), Some("Bearer pat_ci_token"));
    }
}

#[test]
fn logs_empty_and_follow_403_and_disconnect_revocation() {
    let tmp = tempdir().unwrap();
    let cfg_dir = tmp.path().join("cfg");
    std::fs::create_dir_all(cfg_dir.join("weonc")).unwrap();
    let token_path = cfg_dir.join("weonc").join("token.json");
    std::fs::write(&token_path, r#"{"access_token":"stored_tok_abc"}"#).unwrap();

    // 0: GET logs (empty) -> 200 {"data":{"logs":[]}}
    // 1: GET logs (initial for --follow) -> 200 {"data":{"logs":[]}}
    // 2: GET logs (poll in --follow) -> 403 {"error":{"message":"forbidden"}}
    // 3: POST /req/auth/logout -> 200 {"ok":true}
    let server = spawn_mock_server(4, |idx, req| match idx {
        0 | 1 => {
            assert_eq!(req.method, "GET");
            (200, json!({ "data": { "logs": [] } }).to_string())
        }
        2 => {
            assert_eq!(req.method, "GET");
            (
                403,
                json!({ "error": { "message": "forbidden" } }).to_string(),
            )
        }
        3 => {
            assert_eq!(req.method, "POST");
            assert_eq!(req.path, "/req/auth/logout");
            (200, json!({ "ok": true }).to_string())
        }
        _ => unreachable!(),
    });

    let empty = weonc_cmd(&cfg_dir, tmp.path())
        .args(["--api", &server.base_url, "logs", "dep-empty"])
        .output()
        .unwrap();
    assert!(empty.status.success());
    assert!(
        String::from_utf8_lossy(&empty.stdout)
            .contains("No logs found for deployment 'dep-empty'.")
    );

    let follow_err = weonc_cmd(&cfg_dir, tmp.path())
        .args(["--api", &server.base_url, "logs", "dep-empty", "--follow"])
        .output()
        .unwrap();
    assert!(!follow_err.status.success());
    assert!(String::from_utf8_lossy(&follow_err.stderr).contains("HTTP 403"));

    let disc = weonc_cmd(&cfg_dir, tmp.path())
        .args(["--api", &server.base_url, "disconnect"])
        .output()
        .unwrap();
    assert!(disc.status.success());
    assert!(String::from_utf8_lossy(&disc.stdout).contains("Account disconnected."));
    assert!(!token_path.exists());
}

#[test]
fn cli_flag_token_warns_on_stderr_and_atomic_save_leaves_no_temp_files() {
    let tmp = tempdir().unwrap();
    let cfg_dir = tmp.path().join("cfg");
    let work_dir = tmp.path().join("work");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::create_dir_all(&work_dir).unwrap();

    let server = spawn_mock_server(2, |_idx, _req| {
        (
            200,
            json!({
                "authenticated": true,
                "user": { "id": "u-sec", "email": "sec@weond.com", "name": "Sec", "provider": "github" }
            })
            .to_string(),
        )
    });

    // Passing --token on CLI argv warns on stderr and atomically writes token.json with no leftover .tmp files.
    let cli_flag_out = weonc_cmd(&cfg_dir, &work_dir)
        .args([
            "--api",
            &server.base_url,
            "connect",
            "--token",
            "pat_cli_flag_secret",
        ])
        .output()
        .unwrap();
    assert!(cli_flag_out.status.success());
    let flag_stderr = String::from_utf8_lossy(&cli_flag_out.stderr);
    assert!(
        flag_stderr.contains("Warning:") && flag_stderr.contains("--token"),
        "expected stderr warning when --token passed on argv, got: {flag_stderr}"
    );

    let weonc_dir = cfg_dir.join("weonc");
    let entries: Vec<String> = std::fs::read_dir(&weonc_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    assert_eq!(entries, vec!["token.json".to_string()]);

    // Using WEOND_TOKEN env var does NOT emit the argv exposure warning.
    let env_out = weonc_cmd(&cfg_dir, &work_dir)
        .env("WEOND_TOKEN", "pat_env_safe_secret")
        .args(["--api", &server.base_url, "whoami"])
        .output()
        .unwrap();
    assert!(env_out.status.success());
    let env_stderr = String::from_utf8_lossy(&env_out.stderr);
    assert!(
        !env_stderr.contains("Warning:"),
        "unexpected warning when using WEOND_TOKEN env var: {env_stderr}"
    );
}

#[test]
fn new_cli_commands_json_output_and_update_check_work_end_to_end() {
    let tmp = tempdir().unwrap();
    let cfg_dir = tmp.path().join("cfg");
    let work_dir = tmp.path().join("work");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::create_dir_all(&work_dir).unwrap();

    // 1. Test `weonc update --check --json` against a local mock release server.
    let update_server = spawn_mock_server(1, |_idx, _req| {
        (
            200,
            json!({
                "tag_name": "v1.5.0",
                "html_url": "https://github.com/weondhq/cli/releases/tag/v1.5.0",
                "assets": []
            })
            .to_string(),
        )
    });
    let upd = weonc_cmd(&cfg_dir, &work_dir)
        .env("WEONC_UPDATE_URL", &update_server.base_url)
        .env("WEONC_ALLOW_INSECURE_TEST_UPDATE", "1")
        .args(["--json", "update", "--check"])
        .output()
        .unwrap();
    assert!(
        upd.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&upd.stderr)
    );
    let upd_json: serde_json::Value = serde_json::from_slice(&upd.stdout).unwrap();
    assert_eq!(upd_json["latestVersion"], "1.5.0");
    assert_eq!(upd_json["updateAvailable"], true);
    assert_eq!(upd_json["updated"], false);

    // 2. Test deploy --branch, logs --follow auto-exit, logs --runtime, crons, domains rm/update, settings, region, workers with --json.
    let api_server = spawn_mock_server(11, |idx, req| {
        match idx {
        // 0: POST /api/projects/my-app/deploy with branch
        0 => {
            assert!(req.body.contains("staging"));
            (
                200,
                json!({
                    "data": {
                        "deploymentId": "dep-branch-1",
                        "project": { "previewUrl": "https://my-app--staging.weond.app" }
                    }
                })
                .to_string(),
            )
        }
        // 1: GET /api/deployments/dep-branch-1/logs?limit=100 (terminal status -> exits --follow immediately)
        1 => (
            200,
            json!({
                "data": {
                    "status": "ready",
                    "logs": [{ "id": "1", "stream": "stdout", "message": "deployed", "createdAt": "2026-11-26T23:00:00Z" }]
                }
            })
            .to_string(),
        ),
        // 2: GET /req/deployments/dep-branch-1/logs/runtime?limit=100
        2 => (
            200,
            json!({
                "status": "ok",
                "mode": "cloudflare",
                "logs": [{ "id": "rt-1", "stream": "stdout", "message": "server listening", "createdAt": "2026-11-26T23:00:01Z" }]
            })
            .to_string(),
        ),
        // 3: GET /api/projects (for crons list)
        3 => (
            200,
            json!({
                "data": {
                    "projects": [{
                        "id": "p-1",
                        "slug": "my-app",
                        "name": "My App",
                        "workspaceId": "ws-1",
                        "cfMode": "background_worker",
                        "regionPolicy": "eu",
                        "activeDeploymentId": "dep-branch-1"
                    }]
                }
            })
            .to_string(),
        ),
        // 4: POST /req CronJobs
        4 => (
            200,
            json!({
                "data": {
                    "cronJobs": [{ "id": "c-1", "name": "nightly", "schedule": "0 0 * * *", "path": "/api/cron", "httpMethod": "GET", "enabled": true }]
                }
            })
            .to_string(),
        ),
        // 5: POST /req UpdateDomain
        5 => (
            200,
            json!({
                "data": {
                    "updateDomain": { "id": "d-1", "hostname": "app.example.com", "redirectStatus": 308 }
                }
            })
            .to_string(),
        ),
        // 6: POST /req DeleteDomain
        6 => (
            200,
            json!({ "data": { "deleteDomain": { "deleted": true } } }).to_string(),
        ),
        // 7: GET /api/projects (for region set)
        7 => (
            200,
            json!({
                "data": { "projects": [{ "id": "p-1", "slug": "my-app", "name": "My App", "workspaceId": "ws-1" }] }
            })
            .to_string(),
        ),
        // 8: POST /req UpdateProject (regionPolicy=eu)
        8 => {
            assert!(req.body.contains("\"regionPolicy\":\"eu\""));
            (200, json!({ "data": { "updateProject": { "id": "p-1" } } }).to_string())
        }
        // 9: GET /api/projects (for settings set)
        9 => (
            200,
            json!({
                "data": { "projects": [{ "id": "p-1", "slug": "my-app", "name": "My App", "workspaceId": "ws-1" }] }
            })
            .to_string(),
        ),
        // 10: POST /req UpdateProject (containerLevel + releaseCommand)
        10 => {
            assert!(req.body.contains("level-core"));
            assert!(req.body.contains("npm run migrate"));
            (200, json!({ "data": { "updateProject": { "id": "p-1" } } }).to_string())
        }
        other => panic!("unexpected mock request #{other}"),
    }
    });

    let dep = weonc_cmd(&cfg_dir, &work_dir)
        .env("WEOND_TOKEN", "pat_test_123")
        .args([
            "--api",
            &api_server.base_url,
            "--json",
            "deploy",
            "my-app",
            "--branch",
            "staging",
        ])
        .output()
        .unwrap();
    assert!(dep.status.success());
    let dep_json: serde_json::Value = serde_json::from_slice(&dep.stdout).unwrap();
    assert_eq!(dep_json["deploymentId"], "dep-branch-1");
    assert_eq!(dep_json["branch"], "staging");

    let follow_done = weonc_cmd(&cfg_dir, &work_dir)
        .env("WEOND_TOKEN", "pat_test_123")
        .args([
            "--api",
            &api_server.base_url,
            "logs",
            "dep-branch-1",
            "--follow",
        ])
        .output()
        .unwrap();
    assert!(follow_done.status.success());
    assert!(
        String::from_utf8_lossy(&follow_done.stdout)
            .contains("Deployment finished with status 'ready'")
    );

    let rt_logs = weonc_cmd(&cfg_dir, &work_dir)
        .env("WEOND_TOKEN", "pat_test_123")
        .args([
            "--api",
            &api_server.base_url,
            "--json",
            "logs",
            "dep-branch-1",
            "--runtime",
        ])
        .output()
        .unwrap();
    assert!(rt_logs.status.success());
    let rt_json: serde_json::Value = serde_json::from_slice(&rt_logs.stdout).unwrap();
    assert_eq!(rt_json["logs"][0]["message"], "server listening");

    let crons = weonc_cmd(&cfg_dir, &work_dir)
        .env("WEOND_TOKEN", "pat_test_123")
        .args([
            "--api",
            &api_server.base_url,
            "--json",
            "crons",
            "list",
            "-p",
            "my-app",
        ])
        .output()
        .unwrap();
    assert!(crons.status.success());
    let crons_json: serde_json::Value = serde_json::from_slice(&crons.stdout).unwrap();
    assert_eq!(crons_json["cronJobs"][0]["name"], "nightly");

    let dom_upd = weonc_cmd(&cfg_dir, &work_dir)
        .env("WEOND_TOKEN", "pat_test_123")
        .args([
            "--api",
            &api_server.base_url,
            "--json",
            "domains",
            "update",
            "d-1",
            "--redirect-status",
            "308",
        ])
        .output()
        .unwrap();
    assert!(dom_upd.status.success());

    let dom_rm = weonc_cmd(&cfg_dir, &work_dir)
        .env("WEOND_TOKEN", "pat_test_123")
        .args([
            "--api",
            &api_server.base_url,
            "--json",
            "domains",
            "rm",
            "d-1",
        ])
        .output()
        .unwrap();
    assert!(dom_rm.status.success());

    let reg = weonc_cmd(&cfg_dir, &work_dir)
        .env("WEOND_TOKEN", "pat_test_123")
        .args([
            "--api",
            &api_server.base_url,
            "--json",
            "region",
            "set",
            "eu",
            "-p",
            "my-app",
        ])
        .output()
        .unwrap();
    assert!(reg.status.success());

    let set = weonc_cmd(&cfg_dir, &work_dir)
        .env("WEOND_TOKEN", "pat_test_123")
        .args([
            "--api",
            &api_server.base_url,
            "--json",
            "settings",
            "set",
            "-p",
            "my-app",
            "--container-level",
            "level-core",
            "--release-command",
            "npm run migrate",
        ])
        .output()
        .unwrap();
    assert!(set.status.success());
}

#[test]
fn create_flow_auto_inspects_checks_slug_links_git_dir_and_streams_logs() {
    let tmp = tempdir().unwrap();
    let cfg_dir = tmp.path().join("cfg");
    let work_dir = tmp.path().join("repo-clone");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::create_dir_all(work_dir.join(".git")).unwrap();
    std::fs::write(
        work_dir.join(".git").join("config"),
        "[remote \"origin\"]\n\turl = https://github.com/weondhq/rocket-app.git\n",
    )
    .unwrap();

    // Expected requests:
    // 0: POST /req Workspaces
    // 1: POST /req InspectRepo
    // 2: GET /api/projects/slug-check?name=rocket-app -> taken
    // 3: GET /api/projects/slug-check?name=rocket-app-weondh -> available
    // 4: POST /api/projects/deploy -> 201 Created
    // 5: GET /api/deployments/dep-init-1/logs?limit=100 -> building
    // 6: GET /api/deployments/dep-init-1/logs?limit=50&after=1 -> ready
    let server = spawn_mock_server(7, |idx, req| match idx {
        0 => {
            assert_eq!(req.method, "POST");
            assert!(req.body.contains("\"Workspaces\""));
            (
                200,
                json!({
                    "data": {
                        "workspaces": [{
                            "id": "ws-acme",
                            "publicId": "wsp_acme",
                            "name": "Acme Team",
                            "slug": "acme",
                            "role": "owner",
                            "projectCount": 1,
                            "maxProjects": 25,
                            "maxConcurrentBuilds": 3
                        }]
                    }
                })
                .to_string(),
            )
        }
        1 => {
            assert_eq!(req.method, "POST");
            assert!(req.body.contains("\"InspectRepo\""));
            assert!(req.body.contains("weondhq/rocket-app"));
            (
                200,
                json!({
                    "data": {
                        "inspectRepo": {
                            "repoFullName": "weondhq/rocket-app",
                            "defaultBranch": "main",
                            "resolvedBranch": "main",
                            "framework": "FastAPI",
                            "runtime": "python",
                            "recommendedTarget": "edge-containers",
                            "mode": "service",
                            "installCommand": "pip install -r requirements.txt",
                            "buildCommand": "",
                            "startCommand": "uvicorn main:app --host 0.0.0.0 --port 8080",
                            "outputDir": "dist",
                            "port": 8080,
                            "basePath": ""
                        }
                    }
                })
                .to_string(),
            )
        }
        2 => {
            assert_eq!(req.method, "GET");
            assert!(req.path.starts_with("/api/projects/slug-check?name="));
            (
                200,
                json!({ "slug": "rocket-app", "status": "taken" }).to_string(),
            )
        }
        3 => {
            assert_eq!(req.method, "GET");
            assert!(req.path.starts_with("/api/projects/slug-check?name="));
            (
                200,
                json!({ "slug": "rocket-app-weondh", "status": "available" }).to_string(),
            )
        }
        4 => {
            assert_eq!(req.method, "POST");
            assert_eq!(req.path, "/api/projects/deploy");
            let payload: Value = serde_json::from_str(&req.body).unwrap();
            assert_eq!(payload["workspaceId"], "ws-acme");
            assert_eq!(payload["repoOwner"], "weondhq");
            assert_eq!(payload["repoName"], "rocket-app");
            assert_eq!(payload["projectName"], "rocket-app-weondh");
            assert_eq!(payload["framework"], "FastAPI");
            assert_eq!(payload["cfMode"], "containers");
            assert_eq!(payload["port"], 8080);
            assert_eq!(payload["envVars"]["API_MODE"], "live");
            (
                201,
                json!({
                    "ok": true,
                    "project": {
                        "id": "proj-rocket-1",
                        "workspaceId": "ws-acme",
                        "name": "rocket-app-weondh",
                        "slug": "rocket-app-weondh",
                        "primaryHost": "rocket-app-weondh.weond.app",
                        "activeDeploymentId": "dep-init-1"
                    },
                    "previewUrl": "https://rocket-app-weondh.weond.app"
                })
                .to_string(),
            )
        }
        5 => {
            assert_eq!(req.method, "GET");
            assert!(req.path.contains("/logs?limit=100"));
            (
                200,
                json!({
                    "data": {
                        "status": "building",
                        "logs": [{
                            "id": "1",
                            "stream": "stdout",
                            "message": "Installing Python dependencies...",
                            "createdAt": "2026-11-27T19:00:00Z"
                        }]
                    }
                })
                .to_string(),
            )
        }
        6 => {
            assert_eq!(req.method, "GET");
            assert!(req.path.contains("after=1"));
            (
                200,
                json!({
                    "data": {
                        "status": "ready",
                        "logs": [{
                            "id": "2",
                            "stream": "stdout",
                            "message": "Container image verified and live!",
                            "createdAt": "2026-11-27T19:00:02Z"
                        }]
                    }
                })
                .to_string(),
            )
        }
        _ => unreachable!(),
    });

    let out = weonc_cmd(&cfg_dir, &work_dir)
        .env("WEOND_TOKEN", "pat_create_123")
        .args([
            "--api",
            &server.base_url,
            "create",
            "--repo",
            "weondhq/rocket-app",
            "-e",
            "API_MODE=live",
        ])
        .output()
        .unwrap();

    assert!(
        out.status.success(),
        "weonc create failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("FastAPI (python)"));
    assert!(stdout.contains("containers (service)"));
    assert!(stdout.contains("Installing Python dependencies..."));
    assert!(stdout.contains("Container image verified and live!"));
    assert!(stdout.contains("https://rocket-app-weondh.weond.app"));

    // Verify .weond/project.json was auto-linked because .git/config matched weondhq/rocket-app!
    let dot_project = work_dir.join(".weond").join("project.json");
    assert!(dot_project.exists());
    let linked_json: Value =
        serde_json::from_str(&std::fs::read_to_string(&dot_project).unwrap()).unwrap();
    assert_eq!(linked_json["projectSlug"], "rocket-app-weondh");
    assert_eq!(linked_json["projectId"], "proj-rocket-1");
}

#[test]
fn create_without_github_connection_prints_actionable_settings_message() {
    let tmp = tempdir().unwrap();
    let cfg_dir = tmp.path().join("cfg");
    std::fs::create_dir_all(&cfg_dir).unwrap();

    let server = spawn_mock_server(1, |_idx, req| {
        assert!(req.body.contains("\"GithubRepos\""));
        (
            401,
            json!({
                "errors": [{
                    "message": "Connect your GitHub account to browse repositories.",
                    "extensions": { "code": "github_not_connected", "status": 401 }
                }]
            })
            .to_string(),
        )
    });

    let out = weonc_cmd(&cfg_dir, tmp.path())
        .env("WEOND_TOKEN", "pat_valid_user")
        .args(["--api", &server.base_url, "init"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("Connect GitHub in your Weond Account Settings"));
    assert!(!stderr.contains("session token is invalid"));
}

#[test]
fn workspaces_usage_analytics_env_groups_plugins_and_projects_delete_flow() {
    let tmp = tempdir().unwrap();
    let cfg_dir = tmp.path().join("cfg");
    let work_dir = tmp.path().join("work");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::create_dir_all(work_dir.join(".weond")).unwrap();
    std::fs::write(
        work_dir.join(".weond").join("project.json"),
        r#"{"projectSlug":"my-app","projectId":"proj-1"}"#,
    )
    .unwrap();

    let workspaces_payload = json!({
        "data": {
            "workspaces": [
                { "id": "ws-1", "publicId": "wsp_1", "name": "Personal", "slug": "personal", "role": "owner", "projectCount": 1, "maxProjects": 5, "maxConcurrentBuilds": 1 },
                { "id": "ws-2", "publicId": "wsp_2", "name": "Studio", "slug": "studio", "role": "admin", "projectCount": 3, "maxProjects": 25, "maxConcurrentBuilds": 3 }
            ]
        }
    })
    .to_string();

    let projects_payload = json!({
        "data": {
            "projects": [
                { "id": "proj-1", "workspaceId": "ws-2", "name": "My App", "slug": "my-app", "repoFullName": "studio/my-app", "status": "ready", "previewUrl": "https://my-app.weond.app" }
            ]
        }
    })
    .to_string();

    let env_groups_payload = json!({
        "groups": [{
            "id": "evg_shared_1",
            "workspaceId": "ws-2",
            "name": "shared-db",
            "description": "Shared database credentials",
            "variables": [{ "key": "DATABASE_URL", "environments": ["production", "preview"], "updatedAt": "2026-11-27T00:00:00Z" }],
            "linkedProjectIds": ["proj-1"],
            "createdAt": "2026-11-27T00:00:00Z",
            "updatedAt": "2026-11-27T00:00:00Z"
        }],
        "canManage": true,
        "role": "admin"
    })
    .to_string();

    // Sequence of calls across commands:
    // 1. workspaces use studio -> POST /req Workspaces (1)
    // 2. workspaces list -> POST /req Workspaces (1)
    // 3. usage -> POST /req Workspaces, GET /api/payouts/subscription, GET /api/payouts/credits, POST /req WorkspaceUsage (4)
    // 4. analytics --window 7d -> GET /api/projects, POST /req ProjectAnalytics, POST /req ProjectUptime (3)
    // 5. env-groups list -> POST /req Workspaces, GET /api/env-groups (2)
    // 6. env-groups get shared-db -> POST /req Workspaces, GET /api/env-groups (2)
    // 7. env-groups link shared-db -> GET /api/projects, GET /api/env-groups, POST /api/env-groups/evg_shared_1/projects (3)
    // 8. env-groups unlink shared-db -> GET /api/projects, GET /api/env-groups, DELETE /api/env-groups/evg_shared_1/projects/proj-1 (3)
    // 9. plugins list -> POST /req Workspaces, GET /api/plugins/catalog (2)
    // 10. projects delete my-app --yes -> GET /api/projects, POST /req DeleteProject (2)
    // Total = 23 requests
    let server = spawn_mock_server(23, move |_idx, req| {
        if req.method == "GET" && req.path == "/api/projects" {
            return (200, projects_payload.clone());
        }
        if req.method == "GET" && req.path.starts_with("/api/payouts/subscription") {
            assert!(req.path.contains("ws%2D2") || req.path.contains("ws-2"));
            return (
                200,
                json!({
                    "workspaceId": "ws-2",
                    "plan": "pro",
                    "billingCycle": "monthly",
                    "status": "active",
                    "paygEnabled": true,
                    "paygSpendCapCents": 5000,
                    "creditBalanceCents": 1500
                })
                .to_string(),
            );
        }
        if req.method == "GET" && req.path.starts_with("/api/payouts/credits") {
            return (
                200,
                json!({
                    "workspaceId": "ws-2",
                    "balanceCents": 1500,
                    "lifetimePurchasedCents": 2000,
                    "lifetimeUsedCents": 500,
                    "entries": []
                })
                .to_string(),
            );
        }
        if req.method == "GET" && req.path.starts_with("/api/env-groups?") {
            return (200, env_groups_payload.clone());
        }
        if req.method == "POST"
            && req.path.contains("/api/env-groups/")
            && req.path.ends_with("/projects")
        {
            let b: Value = serde_json::from_str(&req.body).unwrap();
            assert_eq!(b["mode"], "add");
            assert_eq!(b["projectIds"], json!(["proj-1"]));
            return (
                200,
                json!({ "ok": true, "linkedProjectIds": ["proj-1"] }).to_string(),
            );
        }
        if req.method == "DELETE" && req.path.contains("/api/env-groups/") {
            return (200, json!({ "ok": true }).to_string());
        }
        if req.method == "GET" && req.path.starts_with("/api/plugins/catalog") {
            return (
                200,
                json!({
                    "catalog": [{ "id": "supabase", "name": "Supabase", "category": "database" }],
                    "connections": [{ "id": "conn_1", "provider": "supabase", "authMode": "oauth", "accountLabel": "studio-org" }],
                    "bindings": [{ "id": "bind_1", "projectId": "proj-1", "projectName": "My App", "provider": "supabase", "resourceId": "sb_1", "resourceName": "prod-db", "environments": ["production"] }],
                    "canManage": true
                })
                .to_string(),
            );
        }
        if req.method == "POST" && req.path == "/req" {
            let body: Value = serde_json::from_str(&req.body).unwrap();
            let op = body["operationName"].as_str().unwrap_or("");
            match op {
                "Workspaces" => return (200, workspaces_payload.clone()),
                "WorkspaceUsage" => {
                    assert_eq!(body["variables"]["workspaceId"], "ws-2");
                    return (
                        200,
                        json!({
                            "data": {
                                "usage": {
                                    "workspaceId": "ws-2",
                                    "plan": "pro",
                                    "billingCycle": "monthly",
                                    "projectsCount": 3,
                                    "projectsLimit": 25,
                                    "requestsCount": 120000,
                                    "requestsLimit": 8000000,
                                    "bandwidthBytes": 1073741824i64,
                                    "bandwidthLimitBytes": 1099511627776i64,
                                    "buildMinutes": 42,
                                    "buildMinutesLimit": 2000,
                                    "domainsCount": 1,
                                    "domainsLimit": 12,
                                    "seatsUsed": 2,
                                    "seatsLimit": 3,
                                    "containerRamGibHours": 12.5,
                                    "containerRamLimitGibHours": 320,
                                    "containerCpuVcpuHours": 1.25,
                                    "containerCpuLimitVcpuHours": 20
                                }
                            }
                        })
                        .to_string(),
                    );
                }
                "ProjectAnalytics" => {
                    assert_eq!(body["variables"]["projectId"], "proj-1");
                    assert_eq!(body["variables"]["range"], "7d");
                    return (
                        200,
                        json!({
                            "data": {
                                "projectAnalytics": {
                                    "projectId": "proj-1",
                                    "range": "7d",
                                    "requestsCount": 9800,
                                    "bandwidthBytes": 5242880,
                                    "errorRatePercent": 0.12,
                                    "avgLatencyMs": 18.4,
                                    "p95LatencyMs": 45.0,
                                    "totalDeployments": 5,
                                    "readyDeployments": 4,
                                    "failedDeployments": 1,
                                    "series": []
                                }
                            }
                        })
                        .to_string(),
                    );
                }
                "ProjectUptime" => {
                    return (
                        200,
                        json!({
                            "data": {
                                "projectUptime": {
                                    "projectId": "proj-1",
                                    "status": "operational",
                                    "uptimePercent": 99.98,
                                    "checks": 1440,
                                    "days": []
                                }
                            }
                        })
                        .to_string(),
                    );
                }
                "DeleteProject" => {
                    assert_eq!(body["variables"]["id"], "proj-1");
                    return (
                        200,
                        json!({ "data": { "deleteProject": { "deleted": true } } }).to_string(),
                    );
                }
                other => panic!("unexpected GraphQL op: {other}"),
            }
        }
        panic!("unexpected HTTP request: {} {}", req.method, req.path);
    });

    let run = |args: &[&str]| {
        weonc_cmd(&cfg_dir, &work_dir)
            .env("WEOND_TOKEN", "pat_parity_test")
            .arg("--api")
            .arg(&server.base_url)
            .args(args)
            .output()
            .unwrap()
    };

    // 1. workspaces use studio
    let ws_use = run(&["workspaces", "use", "studio"]);
    assert!(ws_use.status.success());
    assert!(cfg_dir.join("weonc").join("config.json").exists());

    // 2. workspaces list --json verifies ws-2 is now marked default
    let ws_list = run(&["--json", "workspaces", "list"]);
    assert!(ws_list.status.success());
    let ws_json: Value = serde_json::from_slice(&ws_list.stdout).unwrap();
    assert_eq!(ws_json["defaultWorkspaceId"], "ws-2");

    // 3. usage uses saved default workspace ws-2 automatically
    let usage_out = run(&["usage"]);
    assert!(usage_out.status.success());
    let usage_text = String::from_utf8_lossy(&usage_out.stdout);
    assert!(usage_text.contains("pro (monthly, active)"));
    assert!(usage_text.contains("$15.00"));
    assert!(usage_text.contains("3 / 25"));

    // 4. analytics uses .weond/project.json linked project with --window 7d
    let an_out = run(&["analytics", "--window", "7d"]);
    assert!(an_out.status.success());
    let an_text = String::from_utf8_lossy(&an_out.stdout);
    assert!(an_text.contains("9800"));
    assert!(an_text.contains("99.98%"));

    // 5..8. env-groups list / get / link / unlink
    assert!(run(&["env-groups", "list"]).status.success());
    let eg_get = run(&["env-groups", "get", "shared-db"]);
    assert!(eg_get.status.success());
    assert!(String::from_utf8_lossy(&eg_get.stdout).contains("DATABASE_URL"));
    assert!(run(&["env-groups", "link", "shared-db"]).status.success());
    assert!(run(&["env-groups", "unlink", "shared-db"]).status.success());

    // 9. plugins list
    let plug_out = run(&["plugins", "list"]);
    assert!(plug_out.status.success());
    let plug_text = String::from_utf8_lossy(&plug_out.stdout);
    assert!(plug_text.contains("Supabase"));
    assert!(plug_text.contains("prod-db"));

    // 10. projects delete --yes
    let del_out = run(&["--json", "projects", "delete", "my-app", "--yes"]);
    assert!(del_out.status.success());
    let del_json: Value = serde_json::from_slice(&del_out.stdout).unwrap();
    assert_eq!(del_json["deleted"], true);
}

#[test]
fn audit_whoami_connect_json_and_update_force_requires_checksums() {
    let tmp = tempdir().unwrap();
    let cfg_dir = tmp.path().join("cfg");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let bin = env!("CARGO_BIN_EXE_weonc");

    // 1. whoami --json when not connected emits structured JSON
    let out_unauth = Command::new(bin)
        .env("XDG_CONFIG_HOME", &cfg_dir)
        .env_remove("WEOND_TOKEN")
        .args(["--json", "whoami"])
        .output()
        .unwrap();
    assert!(out_unauth.status.success());
    let unauth_json: Value = serde_json::from_slice(&out_unauth.stdout).unwrap();
    assert_eq!(unauth_json["authenticated"], false);
    assert_eq!(unauth_json["reason"], "not_connected");

    // 2. whoami --json on HTTP 401 emits structured JSON
    let server = spawn_mock_server(2, |idx, req| match idx {
        0 => {
            assert_eq!(req.path, "/req/auth/me");
            (401, json!({ "error": "expired" }).to_string())
        }
        1 => {
            assert_eq!(req.path, "/req/auth/me");
            (200, json!({ "authenticated": true }).to_string())
        }
        _ => unreachable!(),
    });

    let out_401 = Command::new(bin)
        .env("XDG_CONFIG_HOME", &cfg_dir)
        .env("WEOND_API_URL", &server.base_url)
        .env("WEOND_TOKEN", "bad-tok-12345678")
        .args(["--json", "whoami"])
        .output()
        .unwrap();
    assert!(out_401.status.success());
    let json_401: Value = serde_json::from_slice(&out_401.stdout).unwrap();
    assert_eq!(json_401["authenticated"], false);
    assert_eq!(json_401["reason"], "unauthorized");

    // 3. connect --token-stdin --json emits structured JSON
    let mut child = Command::new(bin)
        .env("XDG_CONFIG_HOME", &cfg_dir)
        .env("WEOND_API_URL", &server.base_url)
        .env_remove("WEOND_TOKEN")
        .args(["--json", "connect", "--token-stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"valid-tok-9876543210\n")
        .unwrap();
    let conn_out = child.wait_with_output().unwrap();
    assert!(conn_out.status.success());
    let conn_json: Value = serde_json::from_slice(&conn_out.stdout).unwrap();
    assert_eq!(conn_json["connected"], true);
    assert_eq!(conn_json["method"], "token");

    // 4. update --force MUST NOT bypass missing checksums.txt
    let arch = std::env::consts::ARCH;
    let (os_part, ext) = match std::env::consts::OS {
        "linux" => ("unknown-linux-gnu", "tar.gz"),
        "macos" => ("apple-darwin", "tar.gz"),
        "windows" => ("pc-windows-msvc", "zip"),
        _ => ("unknown-linux-gnu", "tar.gz"),
    };
    let archive_name = format!("weonc-{arch}-{os_part}.{ext}");
    let update_server = spawn_mock_server(2, move |idx, req| match idx {
        0 => {
            assert_eq!(req.path, "/releases/latest");
            let host = req.header("host").unwrap();
            let download_url = format!("http://{host}/{archive_name}");
            (
                200,
                json!({
                    "tag_name": "v9.9.9",
                    "html_url": "https://github.com/weondhq/cli/releases/tag/v9.9.9",
                    "assets": [{
                        "name": archive_name,
                        "browser_download_url": download_url
                    }]
                })
                .to_string(),
            )
        }
        1 => (200, "fake-archive-bytes".to_string()),
        _ => unreachable!(),
    });

    let upd_out = Command::new(bin)
        .env("XDG_CONFIG_HOME", &cfg_dir)
        .env(
            "WEONC_UPDATE_URL",
            format!("{}/releases/latest", update_server.base_url),
        )
        .env("WEONC_ALLOW_INSECURE_TEST_UPDATE", "1")
        .args(["update", "--force"])
        .output()
        .unwrap();
    assert!(
        !upd_out.status.success(),
        "update --force must fail without checksums.txt"
    );
    let stderr = String::from_utf8_lossy(&upd_out.stderr);
    assert!(
        stderr.contains("checksums.txt"),
        "expected checksums.txt error, got: {stderr}"
    );
}

#[test]
fn gate_commands_forward_loopback_and_block_non_loopback() {
    let tmp = tempdir().unwrap();
    let cfg_dir = tmp.path().join("cfg");
    let bin = env!("CARGO_BIN_EXE_weonc");

    // 1. Non-loopback host MUST be refused before making any network calls (SSRF guard).
    let bad_host = Command::new(bin)
        .env("XDG_CONFIG_HOME", &cfg_dir)
        .env("WEOND_TOKEN", "weond_pat_test_123")
        .args(["gate", "open", "3000", "--host", "192.168.1.5"])
        .output()
        .unwrap();
    assert!(!bad_host.status.success());
    let bad_stderr = String::from_utf8_lossy(&bad_host.stderr);
    assert!(
        bad_stderr.contains("non-loopback"),
        "expected loopback error, got: {bad_stderr}"
    );

    // 2. Unauthenticated gate list MUST fail closed without a token.
    let no_auth = Command::new(bin)
        .env("XDG_CONFIG_HOME", &cfg_dir)
        .env_remove("WEOND_TOKEN")
        .args(["gate", "list"])
        .output()
        .unwrap();
    assert!(!no_auth.status.success());

    // 3. Spin up a local loopback target service that echoes a JSON greeting.
    let local_app = spawn_mock_server(1, |_idx, req| {
        assert_eq!(req.method, "GET");
        assert_eq!(req.path, "/hello?x=1");
        (200, r#"{"hello":"from-local-app"}"#.to_string())
    });
    let local_port: u16 = local_app
        .base_url
        .rsplit(':')
        .next()
        .unwrap()
        .parse()
        .unwrap();

    // 4. Spin up a concurrent-safe mock Gate ingress server:
    //    - First /v1/gate/poll delivers one request
    //    - /v1/gate/respond validates forwarded local response and sets responded=true
    //    - Subsequent /v1/gate/poll returns 204 until responded, then 410 Gone so CLI exits cleanly.
    let ingress_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let ingress_addr = ingress_listener.local_addr().unwrap();
    let ingress_base_url = format!("http://{ingress_addr}");
    let ingress_responded = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ingress_responded_ref = Arc::clone(&ingress_responded);
    let ingress_handle = thread::spawn(move || {
        let mut dispatched = false;
        for _ in 0..20 {
            let (mut stream, _) = ingress_listener.accept().unwrap();
            let req = read_http_request(&mut stream);
            assert_eq!(
                req.header("x-weond-gate-token"),
                Some("secret_gate_tok_0123456789abcdef")
            );
            let (status, reason, body, done) = if req.path.starts_with("/v1/gate/respond") {
                assert_eq!(req.method, "POST");
                assert!(req.path.contains("requestId=req_1"));
                let body_json: Value = serde_json::from_str(&req.body).unwrap();
                assert_eq!(body_json["status"], 200);
                assert!(!body_json["bodyBase64"].as_str().unwrap().is_empty());
                ingress_responded_ref.store(true, std::sync::atomic::Ordering::SeqCst);
                (200, "OK", r#"{"status":"delivered"}"#.to_string(), false)
            } else if !dispatched {
                dispatched = true;
                (
                    200,
                    "OK",
                    json!({
                        "requestId": "req_1",
                        "method": "GET",
                        "path": "/hello?x=1",
                        "headers": { "Accept": ["application/json"] }
                    })
                    .to_string(),
                    false,
                )
            } else if ingress_responded_ref.load(std::sync::atomic::Ordering::SeqCst) {
                (410, "Gone", r#"{"error":"gate closed"}"#.to_string(), true)
            } else {
                thread::sleep(std::time::Duration::from_millis(50));
                (204, "No Content", String::new(), false)
            };
            let raw = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(raw.as_bytes()).unwrap();
            stream.flush().unwrap();
            if done {
                break;
            }
        }
    });

    // 5. Mock Control Plane API handling POST /api/gates, GET /api/gates, DELETE /api/gates/gate_e2e_1.
    let ingress_base = ingress_base_url.clone();
    let api_server = spawn_mock_server(3, move |idx, req| match idx {
        0 => {
            assert_eq!(req.method, "POST");
            assert_eq!(req.path, "/api/gates");
            assert_eq!(req.header("authorization"), Some("Bearer weond_pat_test_123"));
            (
                201,
                json!({
                    "gate": {
                        "id": "gate_e2e_1",
                        "slug": "amber-cedar-falcon",
                        "hostname": "amber-cedar-falcon.weond.app",
                        "url": "https://amber-cedar-falcon.weond.app",
                        "localPort": local_port,
                        "plan": "free",
                        "status": "active",
                        "expiresAt": "2026-12-07T01:00:00Z"
                    },
                    "connect": {
                        "ingressUrl": ingress_base,
                        "token": "secret_gate_tok_0123456789abcdef",
                        "pollUrl": format!("{ingress_base}/v1/gate/poll?gateId=gate_e2e_1"),
                        "respondUrl": format!("{ingress_base}/v1/gate/respond")
                    },
                    "usage": {
                        "month": "2026-12",
                        "used": 1,
                        "limit": 20,
                        "remaining": 19,
                        "activeCount": 1,
                        "maxConcurrent": 1,
                        "maxDurationSeconds": 10800,
                        "maxTransferBytes": 524288000
                    }
                })
                .to_string(),
            )
        }
        1 => {
            assert_eq!(req.method, "GET");
            assert_eq!(req.path, "/api/gates");
            (
                200,
                json!({
                    "gates": [{
                        "id": "gate_e2e_1",
                        "slug": "amber-cedar-falcon",
                        "hostname": "amber-cedar-falcon.weond.app",
                        "url": "https://amber-cedar-falcon.weond.app",
                        "localPort": local_port,
                        "status": "closed",
                        "requestsCount": 1,
                        "bandwidthBytes": 28,
                        "expiresAt": "2026-12-07T01:00:00Z"
                    }],
                    "usage": {
                        "month": "2026-12",
                        "used": 1,
                        "limit": 20,
                        "remaining": 19,
                        "activeCount": 0,
                        "maxConcurrent": 1,
                        "maxDurationSeconds": 10800,
                        "maxTransferBytes": 524288000,
                        "totalAllTime": 1,
                        "totalRequests": 1,
                        "totalBandwidthBytes": 28
                    }
                })
                .to_string(),
            )
        }
        2 => {
            assert_eq!(req.method, "DELETE");
            assert_eq!(req.path, "/api/gates/gate_e2e_1");
            (
                200,
                json!({
                    "status": "closed",
                    "id": "gate_e2e_1",
                    "requestsCount": 1,
                    "bandwidthBytes": 28
                })
                .to_string(),
            )
        }
        _ => unreachable!(),
    });

    // Run `weonc gate <port> --json` and verify connect token is NOT leaked in stdout JSON.
    let open_out = Command::new(bin)
        .env("XDG_CONFIG_HOME", &cfg_dir)
        .env("WEOND_TOKEN", "weond_pat_test_123")
        .args([
            "--api",
            &api_server.base_url,
            "--json",
            "gate",
            &local_port.to_string(),
        ])
        .output()
        .unwrap();
    assert!(
        open_out.status.success(),
        "weonc gate failed: stderr={}",
        String::from_utf8_lossy(&open_out.stderr)
    );
    let open_stdout = String::from_utf8_lossy(&open_out.stdout);
    assert!(
        !open_stdout.contains("secret_gate_tok"),
        "connect token must never appear in stdout"
    );
    let open_json: Value = serde_json::from_str(&open_stdout).unwrap();
    assert_eq!(open_json["gate"]["slug"], "amber-cedar-falcon");
    assert_eq!(open_json["usage"]["limit"], 20);

    // Run `weonc gate usage --json`.
    let usage_out = Command::new(bin)
        .env("XDG_CONFIG_HOME", &cfg_dir)
        .env("WEOND_TOKEN", "weond_pat_test_123")
        .args(["--api", &api_server.base_url, "--json", "gate", "usage"])
        .output()
        .unwrap();
    assert!(usage_out.status.success());
    let usage_json: Value = serde_json::from_slice(&usage_out.stdout).unwrap();
    assert_eq!(usage_json["used"], 1);
    assert_eq!(usage_json["remaining"], 19);

    // Run `weonc gate close gate_e2e_1 --json`.
    let close_out = Command::new(bin)
        .env("XDG_CONFIG_HOME", &cfg_dir)
        .env("WEOND_TOKEN", "weond_pat_test_123")
        .args([
            "--api",
            &api_server.base_url,
            "--json",
            "gate",
            "close",
            "gate_e2e_1",
        ])
        .output()
        .unwrap();
    assert!(close_out.status.success());
    let close_json: Value = serde_json::from_slice(&close_out.stdout).unwrap();
    assert_eq!(close_json["status"], "closed");
    ingress_handle.join().unwrap();
    assert!(ingress_responded.load(std::sync::atomic::Ordering::SeqCst));
}
