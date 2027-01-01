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

fn wec_cmd(config_dir: &std::path::Path, cwd: &std::path::Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_wec"));
    cmd.current_dir(cwd)
        .env_remove("WEOND_TOKEN")
        .env_remove("WEOND_API_URL")
        .env("XDG_CONFIG_HOME", config_dir)
        .env("HOME", config_dir);
    cmd
}

#[test]
fn cli_version_outputs_1_4_1() {
    let tmp = tempdir().unwrap();
    let out = wec_cmd(tmp.path(), tmp.path())
        .arg("--version")
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        format!("wec {}", env!("CARGO_PKG_VERSION"))
    );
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

    // 1. `wec connect --token` validates via GET /req/auth/me and saves token.json.
    let conn = wec_cmd(&cfg_dir, &work_dir)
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
    let whoami_env = wec_cmd(&cfg_dir, &work_dir)
        .env("WEOND_TOKEN", "pat_env_override_999")
        .args(["--api", &server.base_url, "whoami"])
        .output()
        .unwrap();
    assert!(whoami_env.status.success());
    let stdout_env = String::from_utf8_lossy(&whoami_env.stdout);
    assert!(stdout_env.contains("env: WEOND_TOKEN"));
    assert!(stdout_env.contains("API token"));

    // 3. Stored token remains intact and is used when WEOND_TOKEN is unset.
    let whoami_file = wec_cmd(&cfg_dir, &work_dir)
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

    let mut child = wec_cmd(&cfg_dir, tmp.path())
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
                    // Domains have no such field. Variables do.
                    assert!(!q.contains("domains") || !q.contains("updatedAt"));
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
                                        "sslStatus": "active",
                                        "cname": { "name": "app", "value": "app.example.com.cdn.weond.app" }
                                    }, {
                                        "id": "dom-2",
                                        "projectId": "proj-1111",
                                        "hostname": "new.example.com",
                                        "status": "pending",
                                        "sslStatus": "pending",
                                        "cname": { "name": "new", "value": "new.example.com.cdn.weond.app" },
                                        "verification": { "type": "TXT", "name": "_weond.new", "value": "tok456" }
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
                                    "cname": { "name": "app", "value": "app.example.com.cdn.weond.app" },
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
        wec_cmd(&cfg_dir, &work_dir)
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
    let dl_out = String::from_utf8_lossy(&dl.stdout);
    assert!(dl_out.contains("app.example.com"));
    // Only a domain that does not work yet shows what is missing.
    assert!(dl_out.contains("new -> new.example.com.cdn.weond.app"));
    assert!(dl_out.contains("_weond.new -> tok456"));
    assert!(!dl_out.contains("app -> app.example.com.cdn.weond.app"));

    let da = run(&["domains", "add", "app.example.com"]);
    assert!(da.status.success());
    let da_out = String::from_utf8_lossy(&da.stdout);
    assert!(da_out.contains("app -> app.example.com.cdn.weond.app"));
    assert!(da_out.contains("_weond -> tok123"));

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

    let empty = wec_cmd(&cfg_dir, tmp.path())
        .args(["--api", &server.base_url, "logs", "dep-empty"])
        .output()
        .unwrap();
    assert!(empty.status.success());
    assert!(
        String::from_utf8_lossy(&empty.stdout)
            .contains("No logs found for deployment 'dep-empty'.")
    );

    let follow_err = wec_cmd(&cfg_dir, tmp.path())
        .args(["--api", &server.base_url, "logs", "dep-empty", "--follow"])
        .output()
        .unwrap();
    assert!(!follow_err.status.success());
    assert!(String::from_utf8_lossy(&follow_err.stderr).contains("HTTP 403"));

    let disc = wec_cmd(&cfg_dir, tmp.path())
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
    let cli_flag_out = wec_cmd(&cfg_dir, &work_dir)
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

    let wec_dir = cfg_dir.join("weonc");
    let entries: Vec<String> = std::fs::read_dir(&wec_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    assert_eq!(entries, vec!["token.json".to_string()]);

    // Using WEOND_TOKEN env var does NOT emit the argv exposure warning.
    let env_out = wec_cmd(&cfg_dir, &work_dir)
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

    // 1. Test `wec update --check --json` against a local mock release server.
    let update_server = spawn_mock_server(1, |_idx, _req| {
        (
            200,
            json!({
                "tag_name": "v9.5.0",
                "html_url": "https://github.com/weondhq/cli/releases/tag/v9.5.0",
                "assets": []
            })
            .to_string(),
        )
    });
    let upd = wec_cmd(&cfg_dir, &work_dir)
        .env("WEC_UPDATE_URL", &update_server.base_url)
        .env("WEC_ALLOW_INSECURE_TEST_UPDATE", "1")
        .args(["--json", "update", "--check"])
        .output()
        .unwrap();
    assert!(
        upd.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&upd.stderr)
    );
    let upd_json: serde_json::Value = serde_json::from_slice(&upd.stdout).unwrap();
    assert_eq!(upd_json["latestVersion"], "9.5.0");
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

    let dep = wec_cmd(&cfg_dir, &work_dir)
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

    let follow_done = wec_cmd(&cfg_dir, &work_dir)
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

    let rt_logs = wec_cmd(&cfg_dir, &work_dir)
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

    let crons = wec_cmd(&cfg_dir, &work_dir)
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

    let dom_upd = wec_cmd(&cfg_dir, &work_dir)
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

    let dom_rm = wec_cmd(&cfg_dir, &work_dir)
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

    let reg = wec_cmd(&cfg_dir, &work_dir)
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

    let set = wec_cmd(&cfg_dir, &work_dir)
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

    let out = wec_cmd(&cfg_dir, &work_dir)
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
        "wec create failed: {}",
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

    let out = wec_cmd(&cfg_dir, tmp.path())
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
                                    "containerCpuLimitVcpuHours": 20,
                                    "storageBytes": 1073741824i64,
                                    "storageLimitBytes": 10737418240i64,
                                    "containerEgressGb": 2.25,
                                    "containerEgressLimitGb": 40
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
        wec_cmd(&cfg_dir, &work_dir)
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
    assert!(usage_text.contains("1 GB / 10 GB"));
    assert!(usage_text.contains("Container egress: 2.25 / 40 GB"));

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
    let bin = env!("CARGO_BIN_EXE_wec");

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
    let archive_name = format!("wec-{arch}-{os_part}.{ext}");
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
            "WEC_UPDATE_URL",
            format!("{}/releases/latest", update_server.base_url),
        )
        .env("WEC_ALLOW_INSECURE_TEST_UPDATE", "1")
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
    let bin = env!("CARGO_BIN_EXE_wec");

    // 1. Non-loopback host MUST be refused before making any network calls (SSRF guard).
    let bad_host = Command::new(bin)
        .env("XDG_CONFIG_HOME", &cfg_dir)
        .env("WEOND_TOKEN", "weond_pat_test_123")
        .args(["gate", "192.168.1.5:3000"])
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
            assert_eq!(
                req.header("authorization"),
                Some("Bearer weond_pat_test_123")
            );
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

    // Run `wec gate localhost:<port> --json` and verify connect token is NOT leaked in stdout JSON.
    let open_out = Command::new(bin)
        .env("XDG_CONFIG_HOME", &cfg_dir)
        .env("WEOND_TOKEN", "weond_pat_test_123")
        .args([
            "--api",
            &api_server.base_url,
            "--json",
            "gate",
            &format!("localhost:{local_port}"),
        ])
        .output()
        .unwrap();
    assert!(
        open_out.status.success(),
        "wec gate failed: stderr={}",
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

    // Run `wec gate usage --json`.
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

    // Run `wec gate close gate_e2e_1 --json`.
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

#[test]
fn logs_slug_catalog_fallback_runtime_int_id_follow_json_empty_and_since_guard() {
    let tmp = tempdir().unwrap();
    let cfg_dir = tmp.path().join("cfg");
    let work_dir = tmp.path().join("work");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::create_dir_all(&work_dir).unwrap();

    // 1. Invalid --since MUST fail with exit 1 BEFORE making any network request.
    let no_net_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let no_net_addr = no_net_listener.local_addr().unwrap();
    no_net_listener.set_nonblocking(true).unwrap();
    let bad_since = wec_cmd(&cfg_dir, &work_dir)
        .env("WEOND_TOKEN", "pat_logs_test_secret")
        .args([
            "--api",
            &format!("http://{no_net_addr}"),
            "logs",
            "dep-1",
            "--runtime",
            "--since",
            "not-a-timestamp",
        ])
        .output()
        .unwrap();
    assert!(!bad_since.status.success());
    assert!(
        no_net_listener.accept().is_err(),
        "--since validation must reject before hitting network"
    );
    let bad_since_stderr = String::from_utf8_lossy(&bad_since.stderr);
    assert!(bad_since_stderr.contains("invalid --since timestamp"));
    assert!(!bad_since_stderr.contains("pat_logs_test_secret"));

    // 2. Combined mock server for:
    //    A. `logs active-app` -> 404 on slug -> GET /api/projects (activeDeploymentId) -> build logs
    //    B. `logs queued-app` -> 404 on slug -> GET /api/projects (no activeDeploymentId) -> WorkspaceCatalog -> queued dep logs
    //    C. `logs dep-rt-int --runtime --json` -> numeric integer `"id": 123`
    //    D. `logs active-app --runtime` fallback on HTTP 400, 404, AND 500
    //    E. `logs dep-term-empty --follow --json` -> terminal 0-log JSON payload
    //    F. `logs dep-empty-id-dedup --follow` -> empty-ID dedup across polls
    let call_counts = Arc::new(Mutex::new(std::collections::HashMap::<String, usize>::new()));
    let counts_ref = Arc::clone(&call_counts);

    let server = spawn_mock_server(20, move |_idx, req| {
        if req.method == "GET" && req.path == "/api/projects" {
            return (
                200,
                json!({
                    "data": {
                        "projects": [
                            {
                                "id": "proj-active",
                                "slug": "active-app",
                                "workspaceId": "ws-1",
                                "activeDeploymentId": "dep-active-1"
                            },
                            {
                                "id": "proj-queued",
                                "slug": "queued-app",
                                "workspaceId": "ws-1",
                                "activeDeploymentId": null
                            }
                        ]
                    }
                })
                .to_string(),
            );
        }
        if req.method == "POST" && req.path == "/req" {
            let body: Value = serde_json::from_str(&req.body).unwrap();
            assert_eq!(body["operationName"], "WorkspaceCatalog");
            return (
                200,
                json!({
                    "data": {
                        "catalog": {
                            "projects": [{
                                "id": "proj-queued",
                                "slug": "queued-app",
                                "activeDeploymentId": null,
                                "deployments": [
                                    { "id": "dep-queued-old", "status": "queued", "createdAt": "2026-12-09T09:00:00Z" },
                                    { "id": "dep-queued-latest", "status": "queued", "createdAt": "2026-12-09T11:00:00Z" }
                                ]
                            }]
                        }
                    }
                })
                .to_string(),
            );
        }
        if req.method == "GET" && req.path.starts_with("/api/deployments/active%2Dapp/logs") {
            return (
                404,
                json!({ "error": { "message": "Deployment not found." } }).to_string(),
            );
        }
        if req.method == "GET" && req.path.starts_with("/api/deployments/queued%2Dapp/logs") {
            return (
                404,
                json!({ "error": { "message": "Deployment not found." } }).to_string(),
            );
        }
        if req.method == "GET"
            && req
                .path
                .starts_with("/api/deployments/dep%2Dactive%2D1/logs")
        {
            return (
                200,
                json!({
                    "data": {
                        "status": "ready",
                        "logs": [{ "id": "10", "stream": "stdout", "message": "active-build-line", "createdAt": "2026-12-09T10:00:00Z" }]
                    }
                })
                .to_string(),
            );
        }
        if req.method == "GET"
            && req
                .path
                .starts_with("/api/deployments/dep%2Dqueued%2Dlatest/logs")
        {
            return (
                200,
                json!({
                    "data": {
                        "status": "queued",
                        "logs": [{ "id": "1", "stream": "stdout", "message": "queued-waiting", "createdAt": "2026-12-09T11:00:01Z" }]
                    }
                })
                .to_string(),
            );
        }
        if req.method == "GET"
            && req
                .path
                .starts_with("/req/deployments/dep%2Drt%2Dint/logs/runtime")
        {
            return (
                200,
                json!({
                    "status": "ok",
                    "mode": "local",
                    "logs": [{ "id": 123, "stream": "stdout", "message": "numeric-id-log", "createdAt": "2026-12-09T11:05:00Z" }]
                })
                .to_string(),
            );
        }
        if req.method == "GET"
            && req
                .path
                .starts_with("/req/deployments/active%2Dapp/logs/runtime")
        {
            let mut map = counts_ref.lock().unwrap();
            let c = map.entry("active-rt-err".to_string()).or_insert(0);
            let status = match *c {
                0 => 400,
                1 => 404,
                _ => 500,
            };
            *c += 1;
            return (
                status,
                json!({ "error": { "message": "invalid deployment id" } }).to_string(),
            );
        }
        if req.method == "GET"
            && req
                .path
                .starts_with("/req/deployments/dep%2Dactive%2D1/logs/runtime")
        {
            return (
                200,
                json!({
                    "status": "ok",
                    "mode": "cloudflare",
                    "logs": [{ "id": 456, "stream": "stdout", "message": "fallback-rt-ok", "createdAt": "2026-12-09T11:06:00Z" }]
                })
                .to_string(),
            );
        }
        if req.method == "GET"
            && req
                .path
                .starts_with("/api/deployments/dep%2Dterm%2Dempty/logs")
        {
            return (
                200,
                json!({
                    "data": { "status": "ready", "logs": [] }
                })
                .to_string(),
            );
        }
        if req.method == "GET"
            && req
                .path
                .starts_with("/api/deployments/dep%2Dempty%2Did%2Ddedup/logs")
        {
            let mut map = counts_ref.lock().unwrap();
            let poll_idx = map.entry("dedup".to_string()).or_insert(0);
            let resp = if *poll_idx == 0 {
                (
                    200,
                    json!({
                        "data": {
                            "status": "building",
                            "logs": [
                                { "id": "", "stream": "stdout", "message": "dup-empty-line", "createdAt": "2026-12-09T12:00:00Z" },
                                { "id": "", "stream": "stdout", "message": "dup-empty-line", "createdAt": "2026-12-09T12:00:00Z" }
                            ]
                        }
                    })
                    .to_string(),
                )
            } else {
                (
                    200,
                    json!({
                        "data": {
                            "status": "ready",
                            "logs": [
                                { "id": "", "stream": "stdout", "message": "dup-empty-line", "createdAt": "2026-12-09T12:00:00Z" },
                                { "id": "", "stream": "stdout", "message": "dup-empty-line", "createdAt": "2026-12-09T12:00:00Z" },
                                { "id": "", "stream": "stdout", "message": "final-empty-line", "createdAt": "2026-12-09T12:00:01Z" }
                            ]
                        }
                    })
                    .to_string(),
                )
            };
            *poll_idx += 1;
            return resp;
        }
        panic!("unexpected request: {} {}", req.method, req.path);
    });

    let run = |args: &[&str]| {
        wec_cmd(&cfg_dir, &work_dir)
            .env("WEOND_TOKEN", "pat_logs_test_secret")
            .arg("--api")
            .arg(&server.base_url)
            .args(args)
            .output()
            .unwrap()
    };

    // A. Active deployment resolution
    let a = run(&["logs", "active-app"]);
    assert!(a.status.success(), "{}", String::from_utf8_lossy(&a.stderr));
    assert!(String::from_utf8_lossy(&a.stdout).contains("active-build-line"));

    // B. Queued deployment without activeDeploymentId via WorkspaceCatalog fallback
    let b = run(&["logs", "queued-app"]);
    assert!(b.status.success(), "{}", String::from_utf8_lossy(&b.stderr));
    assert!(String::from_utf8_lossy(&b.stdout).contains("queued-waiting"));

    // C. Runtime logs numeric integer id deserialization
    let c = run(&["--json", "logs", "dep-rt-int", "--runtime"]);
    assert!(c.status.success(), "{}", String::from_utf8_lossy(&c.stderr));
    let c_json: Value = serde_json::from_slice(&c.stdout).unwrap();
    assert_eq!(c_json["logs"][0]["id"], "123");
    assert_eq!(c_json["logs"][0]["message"], "numeric-id-log");

    // D. Runtime logs slug fallback on 400, 404, and 500
    for attempt in 0..3 {
        let d = run(&["--json", "logs", "active-app", "--runtime"]);
        assert!(
            d.status.success(),
            "attempt {attempt} failed: {}",
            String::from_utf8_lossy(&d.stderr)
        );
        let d_json: Value = serde_json::from_slice(&d.stdout).unwrap();
        assert_eq!(d_json["deploymentId"], "dep-active-1");
        assert_eq!(d_json["logs"][0]["id"], "456");
    }

    // E. --follow --json on terminal deployment with 0 logs emits valid JSON
    let e = run(&["--json", "logs", "dep-term-empty", "--follow"]);
    assert!(e.status.success(), "{}", String::from_utf8_lossy(&e.stderr));
    let e_json: Value = serde_json::from_slice(&e.stdout).unwrap();
    assert_eq!(e_json["deploymentId"], "dep-term-empty");
    assert_eq!(e_json["status"], "ready");
    assert_eq!(e_json["logs"], json!([]));

    // F. --follow deduplicates empty-ID entries across polls
    let f = run(&["logs", "dep-empty-id-dedup", "--follow"]);
    assert!(f.status.success(), "{}", String::from_utf8_lossy(&f.stderr));
    let f_stdout = String::from_utf8_lossy(&f.stdout);
    assert_eq!(f_stdout.matches("dup-empty-line").count(), 2);
    assert_eq!(f_stdout.matches("final-empty-line").count(), 1);
}

#[test]
fn workers_catalog_fallback_status_enable_and_disable() {
    let tmp = tempdir().unwrap();
    let cfg_dir = tmp.path().join("cfg");
    std::fs::create_dir_all(&cfg_dir).unwrap();

    // 0: workers list -> GET /api/projects (omits cfMode)
    // 1: workers list -> POST /req WorkspaceCatalog (returns background_worker)
    // 2: workers status -p bot-1 -> GET /api/projects
    // 3: workers status -p bot-1 -> POST /req WorkspaceCatalog
    // 4: workers enable -p web-1 --start-command "node bot.js" -> GET /api/projects
    // 5: workers enable -> POST /req UpdateProject (cfMode=background_worker, port=0)
    // 6: workers disable -p bot-1 --port 3000 -> GET /api/projects
    // 7: workers disable -> POST /req UpdateProject (cfMode=containers, port=3000)
    let server = spawn_mock_server(8, |_idx, req| {
        if req.method == "GET" && req.path == "/api/projects" {
            return (
                200,
                json!({
                    "data": {
                        "projects": [
                            { "id": "p-web", "slug": "web-1", "name": "Web", "workspaceId": "ws-1" },
                            { "id": "p-bot", "slug": "bot-1", "name": "Bot", "workspaceId": "ws-1" }
                        ]
                    }
                })
                .to_string(),
            );
        }
        if req.method == "POST" && req.path == "/req" {
            let body: Value = serde_json::from_str(&req.body).unwrap();
            match body["operationName"].as_str().unwrap_or("") {
                "WorkspaceCatalog" => {
                    return (
                        200,
                        json!({
                            "data": {
                                "catalog": {
                                    "projects": [
                                        {
                                            "id": "p-web",
                                            "slug": "web-1",
                                            "cfMode": "containers",
                                            "regionPolicy": "global"
                                        },
                                        {
                                            "id": "p-bot",
                                            "slug": "bot-1",
                                            "cfMode": "background_worker",
                                            "regionPolicy": "eu",
                                            "privateServiceHost": "bot-1.internal",
                                            "activeDeploymentId": "dep-bot-1",
                                            "activeDeploymentStatus": "ready",
                                            "startCommand": "python bot.py"
                                        }
                                    ]
                                }
                            }
                        })
                        .to_string(),
                    );
                }
                "UpdateProject" => {
                    let input = &body["variables"]["input"];
                    let proj_id = body["variables"]["id"].as_str().unwrap_or("");
                    if proj_id == "p-web" {
                        assert_eq!(input["cfMode"], "background_worker");
                        assert_eq!(input["port"], 0);
                        assert_eq!(input["startCommand"], "node bot.js");
                    } else {
                        assert_eq!(proj_id, "p-bot");
                        assert_eq!(input["cfMode"], "containers");
                        assert_eq!(input["port"], 3000);
                    }
                    return (
                        200,
                        json!({ "data": { "updateProject": { "id": proj_id } } }).to_string(),
                    );
                }
                other => panic!("unexpected op {other}"),
            }
        }
        panic!("unexpected request {} {}", req.method, req.path);
    });

    let run = |args: &[&str]| {
        wec_cmd(&cfg_dir, tmp.path())
            .env("WEOND_TOKEN", "pat_worker_tok")
            .arg("--api")
            .arg(&server.base_url)
            .args(args)
            .output()
            .unwrap()
    };

    let list = run(&["--json", "workers", "list"]);
    assert!(
        list.status.success(),
        "{}",
        String::from_utf8_lossy(&list.stderr)
    );
    let list_json: Value = serde_json::from_slice(&list.stdout).unwrap();
    let workers = list_json["workers"].as_array().unwrap();
    assert_eq!(workers.len(), 1);
    assert_eq!(workers[0]["slug"], "bot-1");
    assert_eq!(workers[0]["cfMode"], "background_worker");

    let st = run(&["--json", "workers", "status", "-p", "bot-1"]);
    assert!(st.status.success());
    let st_json: Value = serde_json::from_slice(&st.stdout).unwrap();
    assert_eq!(st_json["isBackgroundWorker"], true);
    assert_eq!(st_json["portless"], true);
    assert_eq!(st_json["alwaysOn"], true);

    let en = run(&[
        "--json",
        "workers",
        "enable",
        "-p",
        "web-1",
        "--start-command",
        "node bot.js",
    ]);
    assert!(en.status.success());
    let en_json: Value = serde_json::from_slice(&en.stdout).unwrap();
    assert_eq!(en_json["cfMode"], "background_worker");
    assert_eq!(en_json["port"], 0);

    let dis = run(&[
        "--json", "workers", "disable", "-p", "bot-1", "--port", "3000",
    ]);
    assert!(dis.status.success());
    let dis_json: Value = serde_json::from_slice(&dis.stdout).unwrap();
    assert_eq!(dis_json["cfMode"], "containers");
    assert_eq!(dis_json["port"], 3000);
}

#[test]
fn projects_delete_respects_default_workspace_id_when_slugs_collide() {
    let tmp = tempdir().unwrap();
    let cfg_dir = tmp.path().join("cfg");
    std::fs::create_dir_all(cfg_dir.join("weonc")).unwrap();
    std::fs::write(
        cfg_dir.join("weonc").join("config.json"),
        r#"{"defaultWorkspaceId":"ws-2","defaultWorkspaceSlug":"studio"}"#,
    )
    .unwrap();

    let server = spawn_mock_server(2, |idx, req| match idx {
        0 => {
            assert_eq!(req.method, "GET");
            assert_eq!(req.path, "/api/projects");
            (
                200,
                json!({
                    "data": {
                        "projects": [
                            { "id": "proj-ws1", "workspaceId": "ws-1", "slug": "shared-app", "name": "Personal App" },
                            { "id": "proj-ws2", "workspaceId": "ws-2", "slug": "shared-app", "name": "Studio App" }
                        ]
                    }
                })
                .to_string(),
            )
        }
        1 => {
            assert_eq!(req.method, "POST");
            let body: Value = serde_json::from_str(&req.body).unwrap();
            assert_eq!(body["operationName"], "DeleteProject");
            assert_eq!(body["variables"]["id"], "proj-ws2");
            (
                200,
                json!({ "data": { "deleteProject": { "deleted": true } } }).to_string(),
            )
        }
        _ => unreachable!(),
    });

    let out = wec_cmd(&cfg_dir, tmp.path())
        .env("WEOND_TOKEN", "pat_del_ws")
        .args([
            "--api",
            &server.base_url,
            "--json",
            "projects",
            "delete",
            "shared-app",
            "--yes",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let deleted: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(deleted["projectId"], "proj-ws2");
    assert_eq!(deleted["deleted"], true);
}

#[test]
fn deploy_uuid_branch_guard_and_rest_error_normalization() {
    let tmp = tempdir().unwrap();
    let cfg_dir = tmp.path().join("cfg");
    std::fs::create_dir_all(&cfg_dir).unwrap();

    // 1. deploy --branch=-bad and --branch -bad rejected locally with zero network hits
    let no_net = TcpListener::bind("127.0.0.1:0").unwrap();
    let no_net_addr = no_net.local_addr().unwrap();
    no_net.set_nonblocking(true).unwrap();
    let bad_branch_eq = wec_cmd(&cfg_dir, tmp.path())
        .env("WEOND_TOKEN", "pat_dep_secret_123")
        .args([
            "--api",
            &format!("http://{no_net_addr}"),
            "deploy",
            "my-app",
            "--branch=-bad",
        ])
        .output()
        .unwrap();
    assert!(!bad_branch_eq.status.success());
    let bad_err = String::from_utf8_lossy(&bad_branch_eq.stderr);
    assert!(bad_err.contains("cannot start with '-'"), "got: {bad_err}");
    assert!(!bad_err.contains("pat_dep_secret_123"));

    let bad_branch_space = wec_cmd(&cfg_dir, tmp.path())
        .env("WEOND_TOKEN", "pat_dep_secret_123")
        .args([
            "--api",
            &format!("http://{no_net_addr}"),
            "deploy",
            "my-app",
            "--branch",
            "-bad",
        ])
        .output()
        .unwrap();
    assert!(!bad_branch_space.status.success());
    assert!(no_net.accept().is_err());

    // 2. deploy by UUID resolves slug and posts; HTML 502 error body is never leaked
    let server = spawn_mock_server(3, |idx, req| {
        match idx {
        0 => {
            assert_eq!(req.method, "GET");
            assert_eq!(req.path, "/api/projects");
            (
                200,
                json!({
                    "data": {
                        "projects": [{
                            "id": "550e8400-e29b-41d4-a716-446655440000",
                            "slug": "uuid-app",
                            "workspaceId": "ws-1"
                        }]
                    }
                })
                .to_string(),
            )
        }
        1 => {
            assert_eq!(req.method, "POST");
            assert!(req.path.contains("/api/projects/uuid"));
            (
                201,
                json!({
                    "data": {
                        "deploymentId": "dep-uuid-99",
                        "project": { "previewUrl": "https://uuid-app.weond.app" }
                    }
                })
                .to_string(),
            )
        }
        2 => (
            502,
            "<html><body><h1>502 Bad Gateway</h1><div>internal-upstream-stacktrace</div></body></html>".to_string(),
        ),
        _ => unreachable!(),
    }
    });

    let ok_uuid = wec_cmd(&cfg_dir, tmp.path())
        .env("WEOND_TOKEN", "pat_dep_secret_123")
        .args([
            "--api",
            &server.base_url,
            "--json",
            "deploy",
            "550e8400-e29b-41d4-a716-446655440000",
        ])
        .output()
        .unwrap();
    assert!(
        ok_uuid.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_uuid.stderr)
    );
    let ok_json: Value = serde_json::from_slice(&ok_uuid.stdout).unwrap();
    assert_eq!(ok_json["deploymentId"], "dep-uuid-99");
    assert_eq!(ok_json["project"], "uuid-app");

    let html_err = wec_cmd(&cfg_dir, tmp.path())
        .env("WEOND_TOKEN", "pat_dep_secret_123")
        .args(["--api", &server.base_url, "deploy", "uuid-app"])
        .output()
        .unwrap();
    assert!(!html_err.status.success());
    let stderr = String::from_utf8_lossy(&html_err.stderr);
    assert!(stderr.contains("502"));
    assert!(!stderr.contains("<html>"));
    assert!(!stderr.contains("<body>"));
    assert!(!stderr.contains("internal-upstream-stacktrace"));
    assert!(!stderr.contains("pat_dep_secret_123"));
}

#[test]
fn create_env_file_validations_modes_and_json_failure_output() {
    let tmp = tempdir().unwrap();
    let cfg_dir = tmp.path().join("cfg");
    let work_dir = tmp.path().join("work");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::create_dir_all(&work_dir).unwrap();

    let no_net = TcpListener::bind("127.0.0.1:0").unwrap();
    let no_net_addr = no_net.local_addr().unwrap();
    no_net.set_nonblocking(true).unwrap();
    let no_net_api = format!("http://{no_net_addr}");

    // 1. Offline validation rejections before any network call
    let bad_dir_env = work_dir.join("dir_env");
    std::fs::create_dir_all(&bad_dir_env).unwrap();
    let big_env = work_dir.join("oversized.env");
    std::fs::write(&big_env, vec![b'X'; (1024 * 1024) + 10]).unwrap();

    let offline_bad_cases: Vec<Vec<String>> = vec![
        vec![
            "create".into(),
            "--repo".into(),
            "weondhq/app".into(),
            "--env-file".into(),
            bad_dir_env.to_string_lossy().into(),
        ],
        vec![
            "create".into(),
            "--repo".into(),
            "weondhq/app".into(),
            "--env-file".into(),
            big_env.to_string_lossy().into(),
        ],
        vec![
            "create".into(),
            "--repo".into(),
            "weondhq/app".into(),
            "--mode".into(),
            "containers".into(),
            "--port".into(),
            "0".into(),
        ],
        vec![
            "create".into(),
            "--repo".into(),
            "weondhq/app".into(),
            "--mode".into(),
            "pages".into(),
            "--port".into(),
            "0".into(),
        ],
        vec![
            "create".into(),
            "--repo".into(),
            "weondhq/app".into(),
            "--branch".into(),
            "-bad".into(),
        ],
        vec![
            "create".into(),
            "--repo".into(),
            "weondhq/app".into(),
            "--build-command".into(),
            "npm run build; rm -rf /".into(),
        ],
        vec![
            "create".into(),
            "--repo".into(),
            "weondhq/app".into(),
            "--install-command".into(),
            "npm i | cat".into(),
        ],
        vec![
            "create".into(),
            "--repo".into(),
            "weondhq/app".into(),
            "--start-command".into(),
            "node a.js $(id)".into(),
        ],
        vec![
            "create".into(),
            "--repo".into(),
            "weondhq/app".into(),
            "--release-command".into(),
            "sh -c `id`".into(),
        ],
        vec![
            "create".into(),
            "--repo".into(),
            "weondhq/app".into(),
            "--container-level".into(),
            "level-invalid".into(),
        ],
    ];

    for case in offline_bad_cases {
        let out = wec_cmd(&cfg_dir, &work_dir)
            .env("WEOND_TOKEN", "pat_create_secret")
            .arg("--api")
            .arg(&no_net_api)
            .args(&case)
            .output()
            .unwrap();
        assert!(
            !out.status.success(),
            "expected failure for args {case:?}, got stdout={}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
    assert!(
        no_net.accept().is_err(),
        "invalid create flags must not contact API"
    );

    // 2. Valid bounded --env-file + && build command + --container-level core + all 4 modes + failed initial deploy JSON
    let valid_env_file = work_dir.join("prod.env");
    std::fs::write(
        &valid_env_file,
        "SECRET_API_KEY=\"env_file_secret_value_777\"\n",
    )
    .unwrap();

    let modes = ["pages", "workers", "containers", "background_worker"];
    let captured_modes = Arc::new(Mutex::new(Vec::<Value>::new()));
    let captured_modes_ref = Arc::clone(&captured_modes);

    // 4 modes * 4 requests (--no-wait: Workspaces, InspectRepo, slug-check, POST /api/projects/deploy) = 16
    // + 1 failed initial deploy (Workspaces, InspectRepo, slug-check, POST /api/projects/deploy, GET logs) = 5
    // Total = 21 requests
    let server = spawn_mock_server(21, move |_idx, req| {
        if req.method == "POST" && req.path == "/req" {
            let body: Value = serde_json::from_str(&req.body).unwrap();
            match body["operationName"].as_str().unwrap_or("") {
                "Workspaces" => {
                    return (
                        200,
                        json!({
                            "data": {
                                "workspaces": [{
                                    "id": "ws-1", "publicId": "wsp_1", "name": "Acme", "slug": "acme", "role": "owner"
                                }]
                            }
                        })
                        .to_string(),
                    );
                }
                "InspectRepo" => {
                    return (
                        200,
                        json!({
                            "data": {
                                "inspectRepo": {
                                    "repoFullName": "weondhq/app",
                                    "defaultBranch": "main",
                                    "resolvedBranch": "main",
                                    "framework": "Node.js",
                                    "runtime": "node",
                                    "recommendedTarget": "edge-containers",
                                    "mode": "containers",
                                    "port": 8080
                                }
                            }
                        })
                        .to_string(),
                    );
                }
                other => panic!("unexpected op {other}"),
            }
        }
        if req.method == "GET" && req.path.starts_with("/api/projects/slug-check") {
            return (
                200,
                json!({ "slug": "my-app", "status": "available" }).to_string(),
            );
        }
        if req.method == "POST" && req.path == "/api/projects/deploy" {
            let payload: Value = serde_json::from_str(&req.body).unwrap();
            captured_modes_ref.lock().unwrap().push(payload);
            return (
                201,
                json!({
                    "project": {
                        "id": "proj-new-1",
                        "workspaceId": "ws-1",
                        "name": "my-app",
                        "slug": "my-app",
                        "primaryHost": "my-app.weond.app",
                        "activeDeploymentId": "dep-new-1"
                    },
                    "previewUrl": "https://my-app.weond.app",
                    "deploymentId": "dep-new-1"
                })
                .to_string(),
            );
        }
        if req.method == "GET" && req.path.starts_with("/api/deployments/dep%2Dnew%2D1/logs") {
            return (
                200,
                json!({
                    "data": {
                        "status": "failed",
                        "logs": [{ "id": "1", "stream": "stderr", "message": "compile error", "createdAt": "2026-12-09T12:00:00Z" }]
                    }
                })
                .to_string(),
            );
        }
        panic!("unexpected request {} {}", req.method, req.path);
    });

    for mode in modes {
        let mut args = vec![
            "--api",
            &server.base_url,
            "--verbose",
            "--json",
            "create",
            "--repo",
            "weondhq/app",
            "--mode",
            mode,
            "--build-command",
            "npm ci && npm run build",
            "--container-level",
            "core",
            "--env-file",
            valid_env_file.to_str().unwrap(),
            "--no-wait",
        ];
        if mode == "background_worker" {
            args.extend(["--port", "0"]);
        }
        let out = wec_cmd(&cfg_dir, &work_dir)
            .env("WEOND_TOKEN", "pat_create_secret")
            .args(&args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "create --mode {mode} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!stdout.contains("env_file_secret_value_777"));
        assert!(!stderr.contains("env_file_secret_value_777"));
        assert!(!stdout.contains("pat_create_secret"));
        assert!(!stderr.contains("pat_create_secret"));
    }

    // Failed initial deployment with --json emits structured JSON on stdout AND exits 1
    let fail_json_out = wec_cmd(&cfg_dir, &work_dir)
        .env("WEOND_TOKEN", "pat_create_secret")
        .args([
            "--api",
            &server.base_url,
            "--json",
            "create",
            "--repo",
            "weondhq/app",
            "--mode",
            "containers",
        ])
        .output()
        .unwrap();
    assert!(!fail_json_out.status.success());
    let fail_json: Value = serde_json::from_slice(&fail_json_out.stdout).unwrap();
    assert_eq!(fail_json["status"], "failed");
    assert_eq!(fail_json["deploymentId"], "dep-new-1");
    assert_eq!(fail_json["project"]["slug"], "my-app");
    assert_eq!(fail_json["url"], "https://my-app.weond.app");

    let recorded = captured_modes.lock().unwrap();
    assert_eq!(recorded.len(), 5);
    for (idx, mode) in modes.iter().enumerate() {
        assert_eq!(recorded[idx]["cfMode"], *mode);
        assert_eq!(recorded[idx]["buildCommand"], "npm ci && npm run build");
        assert_eq!(recorded[idx]["containerLevel"], "level-core");
        assert_eq!(
            recorded[idx]["envVars"]["SECRET_API_KEY"],
            "env_file_secret_value_777"
        );
        if *mode == "background_worker" {
            assert_eq!(recorded[idx]["port"], 0);
        }
    }
}

#[test]
fn settings_env_env_groups_domains_and_crons_edge_cases() {
    let tmp = tempdir().unwrap();
    let cfg_dir = tmp.path().join("cfg");
    std::fs::create_dir_all(&cfg_dir).unwrap();

    let no_net = TcpListener::bind("127.0.0.1:0").unwrap();
    let no_net_addr = no_net.local_addr().unwrap();
    no_net.set_nonblocking(true).unwrap();
    let no_net_api = format!("http://{no_net_addr}");

    // 1. Offline validation failures across settings, env, env-groups, domains, crons
    let offline_cases: Vec<Vec<&str>> = vec![
        vec!["settings", "set", "-p", "app", "--branch", ""],
        vec!["settings", "set", "-p", "app", "--container-level", ""],
        vec![
            "settings",
            "set",
            "-p",
            "app",
            "--cf-mode",
            "containers",
            "--port",
            "0",
        ],
        vec![
            "settings",
            "set",
            "-p",
            "app",
            "--build-command",
            "npm run build; rm -rf /",
        ],
        vec!["env", "set", "1BAD_KEY", "val", "-p", "app"],
        vec!["env", "set", "BAD-KEY", "val", "-p", "app"],
        vec!["env-groups", "link", "shared-db", "app", "--project", "app"],
        vec![
            "env-groups",
            "unlink",
            "shared-db",
            "app",
            "--project",
            "app",
        ],
        vec!["domains", "add", "https://example.com", "-p", "app"],
        vec!["domains", "add", "example.com/path", "-p", "app"],
        vec!["domains", "add", "example.com:8080", "-p", "app"],
        vec!["domains", "add", "bad host.com", "-p", "app"],
        vec!["domains", "update", "dom-1", "--environment", ""],
        vec!["crons", "add", "job", "* * * * *", "no-slash", "-p", "app"],
        vec!["crons", "add", "job", "* * * * *", "/bad path", "-p", "app"],
    ];
    for args in offline_cases {
        let out = wec_cmd(&cfg_dir, tmp.path())
            .env("WEOND_TOKEN", "pat_edge_secret")
            .arg("--api")
            .arg(&no_net_api)
            .args(&args)
            .output()
            .unwrap();
        assert!(
            !out.status.success(),
            "expected failure for {args:?}, got stdout={}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
    assert!(no_net.accept().is_err());

    // 2. Online edge cases:
    //    - settings set -p worker-app --port 0 (allowed when background_worker)
    //    - settings set -p web-app --port 0 (rejected when containers)
    //    - settings set -p web-app --cf-mode background_worker (auto-sets port: 0)
    //    - env set --value-stdin (no warning, no leak) vs positional (warning, no leak)
    //    - env-groups link/unlink workspace mismatch + missing named group
    let server = spawn_mock_server(15, |_idx, req| {
        if req.method == "GET" && req.path == "/api/projects" {
            return (
                200,
                json!({
                    "data": {
                        "projects": [
                            { "id": "p-worker", "slug": "worker-app", "workspaceId": "ws-1", "cfMode": "background_worker" },
                            { "id": "p-web", "slug": "web-app", "workspaceId": "ws-1", "cfMode": "containers" }
                        ]
                    }
                })
                .to_string(),
            );
        }
        if req.method == "GET" && req.path.starts_with("/api/env-groups?") {
            return (
                200,
                json!({
                    "groups": [{ "id": "evg-1", "workspaceId": "ws-1", "name": "shared-db", "variables": [], "linkedProjectIds": [] }],
                    "canManage": true,
                    "role": "owner"
                })
                .to_string(),
            );
        }
        if req.method == "POST" && req.path == "/req" {
            let body: Value = serde_json::from_str(&req.body).unwrap();
            match body["operationName"].as_str().unwrap_or("") {
                "UpdateProject" => {
                    let input = &body["variables"]["input"];
                    assert_eq!(input["port"], 0);
                    return (
                        200,
                        json!({ "data": { "updateProject": { "id": body["variables"]["id"] } } })
                            .to_string(),
                    );
                }
                "SetEnvVar" => {
                    let v = body["variables"]["value"].as_str().unwrap_or("");
                    assert!(v == "stdin_secret_987" || v == "argv_secret_654");
                    return (
                        200,
                        json!({ "data": { "setEnvVar": { "key": body["variables"]["key"] } } })
                            .to_string(),
                    );
                }
                "Workspaces" => {
                    return (
                        200,
                        json!({
                            "data": {
                                "workspaces": [
                                    { "id": "ws-1", "publicId": "w1", "name": "One", "slug": "one", "role": "owner" },
                                    { "id": "ws-2", "publicId": "w2", "name": "Two", "slug": "two", "role": "owner" }
                                ]
                            }
                        })
                        .to_string(),
                    );
                }
                other => panic!("unexpected op {other}"),
            }
        }
        panic!("unexpected request {} {}", req.method, req.path);
    });

    // settings set --port 0 allowed on background_worker
    let ok_worker_port = wec_cmd(&cfg_dir, tmp.path())
        .env("WEOND_TOKEN", "pat_edge_secret")
        .args([
            "--api",
            &server.base_url,
            "settings",
            "set",
            "-p",
            "worker-app",
            "--port",
            "0",
        ])
        .output()
        .unwrap();
    assert!(
        ok_worker_port.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_worker_port.stderr)
    );

    // settings set --port 0 rejected on containers
    let bad_web_port = wec_cmd(&cfg_dir, tmp.path())
        .env("WEOND_TOKEN", "pat_edge_secret")
        .args([
            "--api",
            &server.base_url,
            "settings",
            "set",
            "-p",
            "web-app",
            "--port",
            "0",
        ])
        .output()
        .unwrap();
    assert!(!bad_web_port.status.success());
    assert!(String::from_utf8_lossy(&bad_web_port.stderr).contains("--port 0 is only valid"));

    // settings set --cf-mode background_worker auto-sets port 0
    let auto_port = wec_cmd(&cfg_dir, tmp.path())
        .env("WEOND_TOKEN", "pat_edge_secret")
        .args([
            "--api",
            &server.base_url,
            "--json",
            "settings",
            "set",
            "-p",
            "web-app",
            "--cf-mode",
            "background_worker",
        ])
        .output()
        .unwrap();
    assert!(
        auto_port.status.success(),
        "{}",
        String::from_utf8_lossy(&auto_port.stderr)
    );
    let auto_json: Value = serde_json::from_slice(&auto_port.stdout).unwrap();
    assert_eq!(auto_json["applied"]["port"], 0);
    assert_eq!(auto_json["applied"]["cfMode"], "background_worker");

    // env set --value-stdin: no argv warning, no secret leak
    let mut stdin_child = wec_cmd(&cfg_dir, tmp.path())
        .env("WEOND_TOKEN", "pat_edge_secret")
        .args([
            "--api",
            &server.base_url,
            "--verbose",
            "env",
            "set",
            "MY_TOKEN",
            "--value-stdin",
            "-p",
            "web-app",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    stdin_child
        .stdin
        .take()
        .unwrap()
        .write_all(b"stdin_secret_987\n")
        .unwrap();
    let stdin_out = stdin_child.wait_with_output().unwrap();
    assert!(stdin_out.status.success());
    let stdin_stdout = String::from_utf8_lossy(&stdin_out.stdout);
    let stdin_stderr = String::from_utf8_lossy(&stdin_out.stderr);
    assert!(!stdin_stderr.contains("--value-stdin"));
    assert!(!stdin_stdout.contains("stdin_secret_987"));
    assert!(!stdin_stderr.contains("stdin_secret_987"));

    // env set positional value: emits argv warning, never leaks value
    let pos_out = wec_cmd(&cfg_dir, tmp.path())
        .env("WEOND_TOKEN", "pat_edge_secret")
        .args([
            "--api",
            &server.base_url,
            "--verbose",
            "env",
            "set",
            "MY_TOKEN",
            "argv_secret_654",
            "-p",
            "web-app",
        ])
        .output()
        .unwrap();
    assert!(pos_out.status.success());
    let pos_stdout = String::from_utf8_lossy(&pos_out.stdout);
    let pos_stderr = String::from_utf8_lossy(&pos_out.stderr);
    assert!(pos_stderr.contains("Warning:") && pos_stderr.contains("--value-stdin"));
    assert!(!pos_stdout.contains("argv_secret_654"));
    assert!(!pos_stderr.contains("argv_secret_654"));

    // env-groups link workspace mismatch
    let ws_mismatch = wec_cmd(&cfg_dir, tmp.path())
        .env("WEOND_TOKEN", "pat_edge_secret")
        .args([
            "--api",
            &server.base_url,
            "env-groups",
            "link",
            "shared-db",
            "-p",
            "web-app",
            "-w",
            "two",
        ])
        .output()
        .unwrap();
    assert!(!ws_mismatch.status.success());
    assert!(String::from_utf8_lossy(&ws_mismatch.stderr).contains("does not match --workspace"));

    // env-groups link & unlink missing named group
    for sub in ["link", "unlink"] {
        let missing = wec_cmd(&cfg_dir, tmp.path())
            .env("WEOND_TOKEN", "pat_edge_secret")
            .args([
                "--api",
                &server.base_url,
                "env-groups",
                sub,
                "does-not-exist",
                "-p",
                "web-app",
            ])
            .output()
            .unwrap();
        assert!(!missing.status.success());
        assert!(String::from_utf8_lossy(&missing.stderr).contains("not found in workspace"));
    }
}

#[test]
fn gate_rejects_malicious_callback_urls_strips_headers_escapes_query_and_uses_default_ws() {
    let tmp = tempdir().unwrap();
    let cfg_dir = tmp.path().join("cfg");
    std::fs::create_dir_all(cfg_dir.join("weonc")).unwrap();
    std::fs::write(
        cfg_dir.join("weonc").join("config.json"),
        r#"{"defaultWorkspaceId":"ws-gate-default"}"#,
    )
    .unwrap();

    // 1. Malicious off-origin pollUrl / respondUrl MUST be rejected BEFORE any request hits evil server.
    let evil_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let evil_addr = evil_listener.local_addr().unwrap();
    evil_listener.set_nonblocking(true).unwrap();
    let evil_url = format!("http://{evil_addr}/steal");

    let evil_url_clone = evil_url.clone();
    let bad_gate_api = spawn_mock_server(2, move |idx, req| {
        assert_eq!(req.method, "POST");
        assert_eq!(req.path, "/api/gates");
        let body: Value = serde_json::from_str(&req.body).unwrap();
        // Also verifies default workspace from config.json is sent on gate open!
        assert_eq!(body["workspaceId"], "ws-gate-default");
        let (poll_u, resp_u) = if idx == 0 {
            (evil_url_clone.as_str(), "https://gate.weond.app/respond")
        } else {
            ("https://gate.weond.app/poll", evil_url_clone.as_str())
        };
        (
            201,
            json!({
                "gate": {
                    "id": "gate_bad_1",
                    "slug": "bad-gate",
                    "hostname": "bad-gate.weond.app",
                    "url": "https://bad-gate.weond.app",
                    "localPort": 3000,
                    "status": "active"
                },
                "connect": {
                    "ingressUrl": "https://gate.weond.app",
                    "token": "gate_secret_never_leak_off_origin",
                    "pollUrl": poll_u,
                    "respondUrl": resp_u
                },
                "usage": { "month": "2026-12", "used": 1, "limit": 20, "remaining": 19 }
            })
            .to_string(),
        )
    });

    for _ in 0..2 {
        let bad_open = wec_cmd(&cfg_dir, tmp.path())
            .env("WEOND_TOKEN", "pat_gate_test_123")
            .args(["--api", &bad_gate_api.base_url, "gate", "3000"])
            .output()
            .unwrap();
        assert!(!bad_open.status.success());
        let err = String::from_utf8_lossy(&bad_open.stderr);
        assert!(err.contains("unsafe gate"));
        assert!(!err.contains("gate_secret_never_leak_off_origin"));
        assert!(
            evil_listener.accept().is_err(),
            "X-Weond-Gate-Token must never be sent off-origin!"
        );
    }

    // 2. End-to-end Gate proxy verifying:
    //    - default workspaceId on `gate list` and `gate usage`
    //    - stripping of X-Weond-Gate-Token + all hop-by-hop + Connection-nominated headers in BOTH directions
    //    - percent-encoding of gateId & requestId on respondUrl
    let local_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let local_port = local_listener.local_addr().unwrap().port();
    let local_handle = thread::spawn(move || {
        let (mut stream, _) = local_listener.accept().unwrap();
        let req = read_http_request(&mut stream);
        assert_eq!(req.path, "/api/echo");
        for forbidden in [
            "x-weond-gate-token",
            "connection",
            "keep-alive",
            "proxy-authenticate",
            "proxy-authorization",
            "te",
            "trailers",
            "transfer-encoding",
            "upgrade",
            "x-custom-hop",
        ] {
            assert!(
                req.header(forbidden).is_none(),
                "header {forbidden} leaked to local app: {:?}",
                req.headers
            );
        }
        assert_eq!(req.header("x-forwarded-for"), Some("1.2.3.4"));
        assert_eq!(req.header("accept"), Some("application/json"));

        let body = r#"{"ok":true}"#;
        let raw = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nX-Weond-Gate-Token: leak-resp\r\nConnection: x-resp-hop, keep-alive\r\nX-Resp-Hop: drop-resp\r\nKeep-Alive: timeout=5\r\nProxy-Authenticate: Basic\r\nProxy-Authorization: secret\r\nTE: trailers\r\nTrailers: X-Sig\r\nUpgrade: h2c\r\nX-App-Id: keep-me\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(raw.as_bytes()).unwrap();
        stream.flush().unwrap();
    });

    let ingress_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let ingress_base = format!("http://{}", ingress_listener.local_addr().unwrap());
    let respond_checked = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let respond_checked_ref = Arc::clone(&respond_checked);
    let ingress_handle = thread::spawn(move || {
        let mut sent_req = false;
        for _ in 0..10 {
            let (mut stream, _) = ingress_listener.accept().unwrap();
            let req = read_http_request(&mut stream);
            assert_eq!(
                req.header("x-weond-gate-token"),
                Some("gate_tok_bidirectional_secret")
            );
            let (status, reason, body, done) = if req.path.starts_with("/v1/gate/respond") {
                assert!(
                    req.path.contains("gateId=gate%26x%3D1"),
                    "expected percent-encoded gateId, got path={}",
                    req.path
                );
                assert!(
                    req.path.contains("requestId=req%2F1%202%23z"),
                    "expected percent-encoded requestId, got path={}",
                    req.path
                );
                let resp_json: Value = serde_json::from_str(&req.body).unwrap();
                assert_eq!(resp_json["status"], 200);
                let hdrs = resp_json["headers"].as_object().unwrap();
                for k in hdrs.keys() {
                    let lk = k.to_ascii_lowercase();
                    assert!(
                        !matches!(
                            lk.as_str(),
                            "x-weond-gate-token"
                                | "x-resp-hop"
                                | "connection"
                                | "keep-alive"
                                | "proxy-authenticate"
                                | "proxy-authorization"
                                | "te"
                                | "trailers"
                                | "transfer-encoding"
                                | "upgrade"
                        ),
                        "hop-by-hop/token header {k} leaked in proxy response: {hdrs:?}"
                    );
                }
                assert_eq!(hdrs["x-app-id"][0], "keep-me");
                respond_checked_ref.store(true, std::sync::atomic::Ordering::SeqCst);
                (200, "OK", r#"{"status":"delivered"}"#.to_string(), false)
            } else if !sent_req {
                sent_req = true;
                (
                    200,
                    "OK",
                    json!({
                        "requestId": "req/1 2#z",
                        "method": "GET",
                        "path": "/api/echo",
                        "headers": {
                            "X-Weond-Gate-Token": ["gate_tok_bidirectional_secret"],
                            "Connection": ["keep-alive, x-custom-hop"],
                            "X-Custom-Hop": ["drop"],
                            "Keep-Alive": ["timeout=5"],
                            "Proxy-Authenticate": ["Basic"],
                            "Proxy-Authorization": ["secret"],
                            "TE": ["trailers"],
                            "Trailers": ["X-Sig"],
                            "Transfer-Encoding": ["chunked"],
                            "Upgrade": ["websocket"],
                            "X-Forwarded-For": ["1.2.3.4"],
                            "Accept": ["application/json"]
                        }
                    })
                    .to_string(),
                    false,
                )
            } else if respond_checked_ref.load(std::sync::atomic::Ordering::SeqCst) {
                (410, "Gone", r#"{"error":"closed"}"#.to_string(), true)
            } else {
                thread::sleep(std::time::Duration::from_millis(25));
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

    let ingress_for_api = ingress_base.clone();
    let api_server = spawn_mock_server(3, move |idx, req| match idx {
        0 => {
            assert_eq!(req.method, "POST");
            assert_eq!(req.path, "/api/gates");
            (
                201,
                json!({
                    "gate": {
                        "id": "gate&x=1",
                        "slug": "clean-gate",
                        "hostname": "clean-gate.weond.app",
                        "url": "https://clean-gate.weond.app",
                        "localPort": local_port,
                        "status": "active",
                        "expiresAt": "2026-12-10T01:00:00Z"
                    },
                    "connect": {
                        "ingressUrl": ingress_for_api,
                        "token": "gate_tok_bidirectional_secret",
                        "pollUrl": format!("{ingress_for_api}/v1/gate/poll"),
                        "respondUrl": format!("{ingress_for_api}/v1/gate/respond")
                    },
                    "usage": { "month": "2026-12", "used": 1, "limit": 20, "remaining": 19 }
                })
                .to_string(),
            )
        }
        1 | 2 => {
            assert_eq!(req.method, "GET");
            assert!(
                req.path == "/api/gates?workspaceId=ws-gate-default"
                    || req.path == "/api/gates?workspaceId=ws%2Dgate%2Ddefault",
                "unexpected gate list/usage path: {}",
                req.path
            );
            (
                200,
                json!({
                    "gates": [],
                    "usage": { "month": "2026-12", "used": 1, "limit": 20, "remaining": 19 }
                })
                .to_string(),
            )
        }
        _ => unreachable!(),
    });

    let open_out = wec_cmd(&cfg_dir, tmp.path())
        .env("WEOND_TOKEN", "pat_gate_test_123")
        .args([
            "--api",
            &api_server.base_url,
            "--verbose",
            "gate",
            &format!("127.0.0.1:{local_port}"),
        ])
        .output()
        .unwrap();
    assert!(
        open_out.status.success(),
        "{}",
        String::from_utf8_lossy(&open_out.stderr)
    );
    let open_stdout = String::from_utf8_lossy(&open_out.stdout);
    let open_stderr = String::from_utf8_lossy(&open_out.stderr);
    assert!(!open_stdout.contains("gate_tok_bidirectional_secret"));
    assert!(!open_stderr.contains("gate_tok_bidirectional_secret"));
    assert!(!open_stdout.contains("pat_gate_test_123"));
    assert!(!open_stderr.contains("pat_gate_test_123"));

    local_handle.join().unwrap();
    ingress_handle.join().unwrap();
    assert!(respond_checked.load(std::sync::atomic::Ordering::SeqCst));

    let list_ws = wec_cmd(&cfg_dir, tmp.path())
        .env("WEOND_TOKEN", "pat_gate_test_123")
        .args(["--api", &api_server.base_url, "--json", "gate", "list"])
        .output()
        .unwrap();
    assert!(list_ws.status.success());

    let usage_ws = wec_cmd(&cfg_dir, tmp.path())
        .env("WEOND_TOKEN", "pat_gate_test_123")
        .args(["--api", &api_server.base_url, "--json", "gate", "usage"])
        .output()
        .unwrap();
    assert!(usage_ws.status.success());
}

#[test]
fn update_verbose_redacts_signed_urls_and_no_secret_leaks_and_invalid_cli_args() {
    let tmp = tempdir().unwrap();
    let cfg_dir = tmp.path().join("cfg");
    std::fs::create_dir_all(&cfg_dir).unwrap();

    // 1. update --verbose strips query tokens & fragments from browser_download_url
    let arch = std::env::consts::ARCH;
    let (os_part, ext) = match std::env::consts::OS {
        "linux" => ("unknown-linux-gnu", "tar.gz"),
        "macos" => ("apple-darwin", "tar.gz"),
        "windows" => ("pc-windows-msvc", "zip"),
        _ => ("unknown-linux-gnu", "tar.gz"),
    };
    let archive_name = format!("wec-{arch}-{os_part}.{ext}");
    let update_server = spawn_mock_server(2, move |idx, req| match idx {
        0 => {
            let host = req.header("host").unwrap();
            let signed_url = format!(
                "http://{host}/{archive_name}?X-Amz-Signature=SECRET_SIG_999&token=SECRET_DL_888#frag"
            );
            (
                200,
                json!({
                    "tag_name": "v9.9.9",
                    "html_url": "https://github.com/weondhq/cli/releases/tag/v9.9.9",
                    "assets": [{
                        "name": archive_name,
                        "browser_download_url": signed_url
                    }]
                })
                .to_string(),
            )
        }
        1 => (200, "archive-bytes".to_string()),
        _ => unreachable!(),
    });

    let upd = wec_cmd(&cfg_dir, tmp.path())
        .env(
            "WEC_UPDATE_URL",
            format!("{}/releases/latest?secret=TOP", update_server.base_url),
        )
        .env("WEC_ALLOW_INSECURE_TEST_UPDATE", "1")
        .args(["--verbose", "update", "--force"])
        .output()
        .unwrap();
    assert!(!upd.status.success());
    let upd_stderr = String::from_utf8_lossy(&upd.stderr);
    let upd_stdout = String::from_utf8_lossy(&upd.stdout);
    assert!(upd_stderr.contains("Downloading http://127.0.0.1:"));
    assert!(!upd_stderr.contains("SECRET_SIG_999"));
    assert!(!upd_stderr.contains("SECRET_DL_888"));
    assert!(!upd_stderr.contains("X-Amz-Signature"));
    assert!(!upd_stderr.contains("#frag"));
    assert!(!upd_stderr.contains("secret=TOP"));
    assert!(!upd_stdout.contains("SECRET_SIG_999"));

    // 2. No-secret-leak assertions across --verbose / --token / WEOND_TOKEN on failing REST endpoints
    let secret_cli = "pat_cli_never_leak_111222";
    let secret_env = "pat_env_never_leak_333444";
    let err_api = spawn_mock_server(4, |_idx, _req| {
        (
            500,
            json!({ "error": { "message": "internal server failure" } }).to_string(),
        )
    });

    for (use_flag, args) in [
        (true, vec!["projects", "list"]),
        (false, vec!["usage"]),
        (true, vec!["plugins", "list"]),
        (false, vec!["env-groups", "list"]),
    ] {
        let mut cmd = wec_cmd(&cfg_dir, tmp.path());
        cmd.arg("--api").arg(&err_api.base_url).arg("--verbose");
        let needle = if use_flag {
            cmd.arg("--token").arg(secret_cli);
            secret_cli
        } else {
            cmd.env("WEOND_TOKEN", secret_env);
            secret_env
        };
        let out = cmd.args(&args).output().unwrap();
        assert!(!out.status.success());
        let out_s = String::from_utf8_lossy(&out.stdout);
        let err_s = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out_s.contains(needle) && !err_s.contains(needle),
            "token leaked in {args:?}: stdout={out_s:?} stderr={err_s:?}"
        );
    }

    // 3. Invalid flags and subcommands exit non-zero cleanly with no Rust panics
    let invalid_invocations: &[&[&str]] = &[
        &["unknown-subcommand"],
        &["logs"],
        &["logs", "dep-1", "--limit", "0"],
        &["logs", "dep-1", "--limit", "501"],
        &["env", "set", "KEY"],
        &["domains", "add"],
        &["crons", "add", "n", "* * * * *", "/p", "--retries", "9"],
        &["gate", "3000", "--ttl", "10"],
        &["gate"],
        &["deploy", "--unknown-flag"],
    ];
    for inv in invalid_invocations {
        let out = wec_cmd(&cfg_dir, tmp.path())
            .env("RUST_BACKTRACE", "1")
            .args(*inv)
            .output()
            .unwrap();
        assert!(!out.status.success(), "expected non-zero exit for {inv:?}");
        let err_s = String::from_utf8_lossy(&out.stderr);
        assert!(
            !err_s.contains("panicked at"),
            "unexpected panic for {inv:?}: {err_s}"
        );
    }
}

#[test]
fn legacy_background_cf_mode_works_in_workers_and_settings() {
    let tmp = tempdir().unwrap();
    let cfg_dir = tmp.path().join("cfg");
    std::fs::create_dir_all(&cfg_dir).unwrap();

    // 0..1: workers list -> GET /api/projects (omits cfMode), POST /req WorkspaceCatalog (cfMode: "background")
    // 2..3: workers status -p legacy-worker -> GET /api/projects, POST /req WorkspaceCatalog (cfMode: "background")
    // 4..6: settings set -p legacy-worker --port 0 -> GET /api/projects (omits cfMode), POST /req WorkspaceCatalog, POST /req UpdateProject
    let server = spawn_mock_server(7, |_idx, req| {
        if req.method == "GET" && req.path == "/api/projects" {
            return (
                200,
                json!({
                    "data": {
                        "projects": [{
                            "id": "p-legacy-bg",
                            "slug": "legacy-worker",
                            "name": "Legacy Worker",
                            "workspaceId": "ws-1"
                        }]
                    }
                })
                .to_string(),
            );
        }
        if req.method == "POST" && req.path == "/req" {
            let body: Value = serde_json::from_str(&req.body).unwrap();
            match body["operationName"].as_str().unwrap_or("") {
                "WorkspaceCatalog" => {
                    return (
                        200,
                        json!({
                            "data": {
                                "catalog": {
                                    "projects": [{
                                        "id": "p-legacy-bg",
                                        "slug": "legacy-worker",
                                        "cfMode": "background",
                                        "regionPolicy": "global",
                                        "privateServiceHost": "legacy-worker.internal",
                                        "activeDeploymentStatus": "ready"
                                    }]
                                }
                            }
                        })
                        .to_string(),
                    );
                }
                "UpdateProject" => {
                    assert_eq!(body["variables"]["id"], "p-legacy-bg");
                    assert_eq!(body["variables"]["input"]["port"], 0);
                    return (
                        200,
                        json!({ "data": { "updateProject": { "id": "p-legacy-bg" } } }).to_string(),
                    );
                }
                other => panic!("unexpected GraphQL op: {other}"),
            }
        }
        panic!("unexpected request: {} {}", req.method, req.path);
    });

    let run = |args: &[&str]| {
        wec_cmd(&cfg_dir, tmp.path())
            .env("WEOND_TOKEN", "pat_legacy_bg_test")
            .arg("--api")
            .arg(&server.base_url)
            .args(args)
            .output()
            .unwrap()
    };

    let list_out = run(&["workers", "list"]);
    assert!(
        list_out.status.success(),
        "workers list failed: {}",
        String::from_utf8_lossy(&list_out.stderr)
    );
    let list_stdout = String::from_utf8_lossy(&list_out.stdout);
    assert!(
        list_stdout.contains("legacy-worker"),
        "expected legacy-worker in workers list output, got:\n{list_stdout}"
    );

    let status_out = run(&["workers", "status", "-p", "legacy-worker"]);
    assert!(
        status_out.status.success(),
        "workers status failed: {}",
        String::from_utf8_lossy(&status_out.stderr)
    );
    let status_stdout = String::from_utf8_lossy(&status_out.stdout);
    assert!(
        status_stdout.contains("Background mode:  enabled"),
        "expected 'Background mode:  enabled' in workers status output, got:\n{status_stdout}"
    );

    let set_out = run(&["settings", "set", "-p", "legacy-worker", "--port", "0"]);
    assert!(
        set_out.status.success(),
        "settings set --port 0 failed for legacy 'background' mode: {}",
        String::from_utf8_lossy(&set_out.stderr)
    );
    let set_stdout = String::from_utf8_lossy(&set_out.stdout);
    assert!(set_stdout.contains("port: 0"), "got:\n{set_stdout}");
}

#[test]
fn closed_pipe_ends_quietly() {
    let tmp = tempdir().unwrap();
    let logs: Vec<_> = (0..500)
        .map(|n| json!({ "stream": "stdout", "message": format!("{n} {}", "x".repeat(400)), "createdAt": "2026-01-01T00:00:00Z" }))
        .collect();
    let body = json!({ "data": { "logs": logs } }).to_string();
    let server = spawn_mock_server(1, move |_, _| (200, body.clone()));
    let mut child = wec_cmd(tmp.path(), tmp.path())
        .args(["--api", &server.base_url, "logs", "dep-long"])
        .env("WEOND_TOKEN", "tok")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert!(!String::from_utf8_lossy(&output.stderr).contains("panicked"));
}

fn stdout_json(out: &std::process::Output) -> Value {
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn live_config_items_are_changed_by_store_name() {
    let tmp = tempdir().unwrap();
    let server = spawn_mock_server(3, |idx, req| match idx {
        0 => (
            200,
            json!({"data": {"workspaces": [{"id": "ws_1", "slug": "acme", "name": "Acme"}]}})
                .to_string(),
        ),
        1 => {
            assert_eq!(req.path, "/api/workspaces/ws_1/config-stores");
            (
                200,
                json!({"stores": [{"id": "cfg_9", "name": "Flags"}], "limit": 5}).to_string(),
            )
        }
        _ => (
            200,
            json!({"store": {"id": "cfg_9"}, "items": {}}).to_string(),
        ),
    });
    let out = wec_cmd(tmp.path(), tmp.path())
        .args(["--api", &server.base_url, "--token", "t", "--json"])
        .args(["config", "set", "flags", "greeting", "hello"])
        .output()
        .unwrap();
    assert_eq!(stdout_json(&out)["store"]["id"], "cfg_9");
    let calls = server.captured.lock().unwrap().clone();
    assert_eq!(calls[2].method, "PATCH");
    assert_eq!(
        calls[2].path,
        "/api/workspaces/ws_1/config-stores/cfg_9/items"
    );
    let body: Value = serde_json::from_str(&calls[2].body).unwrap();
    assert_eq!(
        body,
        json!({"items": [{"operation": "upsert", "key": "greeting", "value": "hello"}]})
    );
}

#[test]
fn deleting_needs_yes_when_nobody_can_answer() {
    let tmp = tempdir().unwrap();
    let out = wec_cmd(tmp.path(), tmp.path())
        .args(["--api", "http://127.0.0.1:9", "--token", "t", "--json"])
        .args(["workspaces", "delete", "--workspace", "acme"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let err: Value = serde_json::from_slice(
        out.stderr
            .split(|b| *b == b'\n')
            .rfind(|l| l.starts_with(b"{"))
            .unwrap(),
    )
    .unwrap();
    assert!(err["error"]["message"].as_str().unwrap().contains("--yes"));
}

#[test]
fn deployments_of_a_project_come_from_its_own_workspace() {
    let tmp = tempdir().unwrap();
    let server = spawn_mock_server(2, |idx, _| {
        if idx == 0 {
            (
                200,
                json!({"data": {"projects": [{"id": "p1", "slug": "shop", "workspaceId": "ws_2"}]}})
                    .to_string(),
            )
        } else {
            (200, json!({"data": {"catalog": {"projects": [
                {"id": "p0", "deployments": []},
                {"id": "p1", "deployments": [{"id": "d1", "status": "ready", "gitRef": "main", "createdAt": "2026-12-27T10:00:00Z"}]}
            ]}}}).to_string())
        }
    });
    let out = wec_cmd(tmp.path(), tmp.path())
        .args(["--api", &server.base_url, "--token", "t"])
        .args(["deployments", "list", "-p", "shop"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(out.status.success());
    assert!(text.starts_with("ID"), "{text}");
    assert!(
        text.contains("d1") && text.contains("2026-12-27 10:00 UTC"),
        "{text}"
    );
    assert!(!text.contains('\u{1b}'), "no colors in a pipe");
    let calls = server.captured.lock().unwrap().clone();
    let body: Value = serde_json::from_str(&calls[1].body).unwrap();
    assert_eq!(body["operationName"], "WorkspaceCatalog");
    assert_eq!(body["variables"], json!({"workspaceId": "ws_2"}));
}

#[test]
fn an_expired_session_ends_with_its_own_exit_code() {
    let tmp = tempdir().unwrap();
    let server = spawn_mock_server(1, |_, _| {
        (
            401,
            json!({"error": {"code": "unauthorized", "message": "Sign in."}}).to_string(),
        )
    });
    let out = wec_cmd(tmp.path(), tmp.path())
        .args([
            "--api",
            &server.base_url,
            "--token",
            "t",
            "templates",
            "list",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3));
}

#[test]
fn settings_without_a_change_are_refused_before_saving() {
    let tmp = tempdir().unwrap();
    let server = spawn_mock_server(1, |_, _| {
        (
            200,
            json!({"data": {"projects": [{"id": "p1", "slug": "shop", "workspaceId": "ws_2"}]}})
                .to_string(),
        )
    });
    let out = wec_cmd(tmp.path(), tmp.path())
        .args(["--api", &server.base_url, "--token", "t"])
        .args(["firewall", "set", "-p", "shop"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("nothing to change"));
}

#[test]
fn the_old_name_installs_the_new_one_next_to_it() {
    let tmp = tempdir().unwrap();
    let old = tmp
        .path()
        .join(if cfg!(windows) { "weonc.exe" } else { "weonc" });
    let new = tmp
        .path()
        .join(if cfg!(windows) { "wec.exe" } else { "wec" });
    std::fs::copy(env!("CARGO_BIN_EXE_wec"), &old).unwrap();
    let out = Command::new(&old).arg("--version").output().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("now called wec"));
    assert!(new.exists());
}
