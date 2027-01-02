use crate::cli::EnvTarget;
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
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;
use zeroize::{Zeroize, Zeroizing};

const ARGV_VALUE_WARNING: &str = "Warning: passing an environment variable value on the command line may expose secrets in the process list or shell history; prefer '--value-stdin'.";

fn resolve_env_value<R: Read, W: std::io::Write>(
    value: Option<&str>,
    value_stdin: bool,
    mut stdin_reader: R,
    mut warn_writer: W,
) -> Result<Zeroizing<String>> {
    if value_stdin {
        let mut raw = Zeroizing::new(String::new());
        stdin_reader
            .read_to_string(&mut raw)
            .context("failed to read environment variable value from stdin")?;
        if raw.ends_with('\n') {
            raw.pop();
            if raw.ends_with('\r') {
                raw.pop();
            }
        }
        Ok(raw)
    } else {
        let raw = value.context("missing value; pass a value argument or --value-stdin")?;
        let _ = writeln!(warn_writer, "{ARGV_VALUE_WARNING}");
        Ok(Zeroizing::new(raw.to_string()))
    }
}

pub fn run_list(
    ctx: &Context,
    project_slug: Option<&str>,
    env_filter: Option<EnvTarget>,
) -> Result<()> {
    let auth = ctx.resolve_auth()?;
    let project = resolve_project(ctx, auth.access_token.as_str(), project_slug)?;

    let data = graphql_request(
        &ctx.api_base,
        auth.access_token.as_str(),
        ctx.verbose,
        "WorkspaceCatalog",
        "query WorkspaceCatalog($workspaceId: UUID) { catalog(workspaceId: $workspaceId) { projects { id env { id key environments values { environment fingerprint updatedAt readable } } } } }",
        json!({ "workspaceId": project.workspace_id }),
    )?;

    let empty = Vec::new();
    let projects = data
        .get("catalog")
        .and_then(|c| c.get("projects"))
        .and_then(|p| p.as_array())
        .unwrap_or(&empty);

    let envs = projects
        .iter()
        .find(|p| p.get("id").and_then(|v| v.as_str()) == Some(project.id.as_str()))
        .and_then(|p| p.get("env"))
        .and_then(|e| e.as_array())
        .unwrap_or(&empty);

    let filtered: Vec<_> = envs
        .iter()
        .filter(|item| match env_filter {
            None => true,
            Some(target) => item
                .get("environments")
                .and_then(|v| v.as_array())
                .is_some_and(|arr| arr.iter().any(|e| e.as_str() == Some(target.as_str()))),
        })
        .collect();

    if ctx.json {
        return ctx.print_json(&json!({
            "project": project.slug,
            "environment": env_filter.map(EnvTarget::as_str),
            "env": filtered,
        }));
    }

    if filtered.is_empty() {
        match env_filter {
            Some(target) => println!(
                "No environment variables configured for '{}' in '{}'.",
                sanitize_terminal_text(&project.slug),
                target.as_str()
            ),
            None => println!(
                "No environment variables configured for '{}'.",
                sanitize_terminal_text(&project.slug)
            ),
        }
        return Ok(());
    }

    println!(
        "Environment variables for '{}' (a fingerprint stands for each value):",
        sanitize_terminal_text(&project.slug)
    );
    for item in filtered {
        let key = item.get("key").and_then(|v| v.as_str()).unwrap_or("");
        let env_list: Vec<String> = item
            .get("environments")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|e| e.as_str())
                    .map(sanitize_terminal_text)
                    .collect()
            })
            .unwrap_or_default();
        let env_display = if env_list.is_empty() {
            "all".to_string()
        } else {
            env_list.join(", ")
        };
        println!("  {:<32}  [{}]", sanitize_terminal_text(key), env_display);
        for line in saved_value_lines(item, env_filter) {
            println!("    {line}");
        }
    }
    Ok(())
}

pub fn run_set(
    ctx: &Context,
    key: &str,
    value: Option<&str>,
    value_stdin: bool,
    project_slug: Option<&str>,
    env_target: Option<EnvTarget>,
) -> Result<()> {
    let clean_key = super::validate_env_key(key)?;
    let resolved_value =
        resolve_env_value(value, value_stdin, std::io::stdin(), std::io::stderr())?;
    let auth = ctx.resolve_auth()?;
    let project = resolve_project(ctx, auth.access_token.as_str(), project_slug)?;

    let (query, variables) = match env_target {
        Some(target) => (
            "mutation SetEnvVar($projectId: UUID!, $key: String!, $value: String!, $environments: [String!]) { setEnvVar(projectId: $projectId, key: $key, value: $value, environments: $environments) { key } }",
            json!({
                "projectId": project.id,
                "key": clean_key,
                "value": resolved_value.as_str(),
                "environments": [target.as_str()],
            }),
        ),
        None => (
            "mutation SetEnvVar($projectId: UUID!, $key: String!, $value: String!) { setEnvVar(projectId: $projectId, key: $key, value: $value) { key } }",
            json!({
                "projectId": project.id,
                "key": clean_key,
                "value": resolved_value.as_str(),
            }),
        ),
    };

    graphql_request(
        &ctx.api_base,
        auth.access_token.as_str(),
        ctx.verbose,
        "SetEnvVar",
        query,
        variables,
    )?;
    drop(resolved_value);

    if ctx.json {
        return ctx.print_json(&json!({
            "project": project.slug,
            "key": clean_key,
            "environment": env_target.map(EnvTarget::as_str),
            "saved": true,
        }));
    }

    match env_target {
        Some(target) => println!(
            "Saved environment variable '{}' on project '{}' ({}).",
            sanitize_terminal_text(&clean_key),
            sanitize_terminal_text(&project.slug),
            target.as_str()
        ),
        None => println!(
            "Saved environment variable '{}' on project '{}'.",
            sanitize_terminal_text(&clean_key),
            sanitize_terminal_text(&project.slug)
        ),
    }
    Ok(())
}

pub fn run_rm(
    ctx: &Context,
    key: &str,
    project_slug: Option<&str>,
    env_target: Option<EnvTarget>,
) -> Result<()> {
    let clean_key = super::validate_env_key(key)?;
    let auth = ctx.resolve_auth()?;
    let project = resolve_project(ctx, auth.access_token.as_str(), project_slug)?;

    let (query, variables) = match env_target {
        Some(target) => (
            "mutation DeleteEnvVar($projectId: UUID!, $key: String!, $environments: [String!]) { deleteEnvVar(projectId: $projectId, key: $key, environments: $environments) { deleted } }",
            json!({
                "projectId": project.id,
                "key": clean_key,
                "environments": [target.as_str()],
            }),
        ),
        None => (
            "mutation DeleteEnvVar($projectId: UUID!, $key: String!) { deleteEnvVar(projectId: $projectId, key: $key) { deleted } }",
            json!({
                "projectId": project.id,
                "key": clean_key,
            }),
        ),
    };

    graphql_request(
        &ctx.api_base,
        auth.access_token.as_str(),
        ctx.verbose,
        "DeleteEnvVar",
        query,
        variables,
    )?;

    if ctx.json {
        return ctx.print_json(&json!({
            "project": project.slug,
            "key": clean_key,
            "environment": env_target.map(EnvTarget::as_str),
            "deleted": true,
        }));
    }

    match env_target {
        Some(target) => println!(
            "Removed environment variable '{}' from project '{}' ({}).",
            sanitize_terminal_text(&clean_key),
            sanitize_terminal_text(&project.slug),
            target.as_str()
        ),
        None => println!(
            "Removed environment variable '{}' from project '{}'.",
            sanitize_terminal_text(&clean_key),
            sanitize_terminal_text(&project.slug)
        ),
    }
    Ok(())
}

/// One line for each environment: when the value was saved, and the fingerprint that tells values apart.
fn saved_value_lines(item: &serde_json::Value, env_filter: Option<EnvTarget>) -> Vec<String> {
    let text = |value: &serde_json::Value, name: &str| {
        sanitize_terminal_text(value.get(name).and_then(|v| v.as_str()).unwrap_or(""))
    };
    let mut lines = Vec::new();
    for value in item
        .get("values")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
    {
        let (environment, fingerprint) = (text(value, "environment"), text(value, "fingerprint"));
        if fingerprint.is_empty() || env_filter.is_some_and(|only| only.as_str() != environment) {
            continue;
        }
        let day: String = text(value, "updatedAt").chars().take(10).collect();
        lines.push(format!("{environment:<12} {fingerprint}  {day}"));
    }
    lines
}

/// What a project hands out: the values that stay readable, and the names of the secret ones.
pub(crate) struct PulledEnv {
    pub(crate) vars: BTreeMap<String, Zeroizing<String>>,
    pub(crate) secret: Vec<String>,
}

const DEFAULT_ENV_PULL_FILE: &str = ".env.local";
const MAX_LOCAL_ENV_FILE_BYTES: usize = 1024 * 1024; // 1 MiB

#[derive(Debug, Deserialize, Default)]
struct PulledEnvFields {
    #[serde(default)]
    env: Option<BTreeMap<String, String>>,
    #[serde(default)]
    variables: Option<BTreeMap<String, String>>,
    #[serde(default)]
    vars: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Deserialize, Default)]
struct PulledEnvEnvelope {
    #[serde(default)]
    secret: Vec<String>,
    #[serde(default)]
    data: Option<PulledEnvFields>,
    #[serde(default)]
    env: Option<BTreeMap<String, String>>,
    #[serde(default)]
    variables: Option<BTreeMap<String, String>>,
    #[serde(default)]
    vars: Option<BTreeMap<String, String>>,
}

fn zeroize_raw_map(map: &mut BTreeMap<String, String>) {
    for val in map.values_mut() {
        val.zeroize();
    }
    map.clear();
}

pub(crate) fn zeroize_env_map(map: &mut BTreeMap<String, Zeroizing<String>>) {
    for val in map.values_mut() {
        val.zeroize();
    }
    map.clear();
}

fn is_valid_dotenv_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 128
        && !key
            .chars()
            .any(|c| c == '=' || c == '#' || c.is_whitespace() || c.is_control())
}

fn parse_pulled_env_response(body: &[u8]) -> Result<PulledEnv> {
    let mut envelope: PulledEnvEnvelope =
        serde_json::from_slice(body).context("failed to decode environment pull response")?;

    let chosen = envelope
        .data
        .as_mut()
        .and_then(|d| {
            d.env
                .take()
                .or_else(|| d.variables.take())
                .or_else(|| d.vars.take())
        })
        .or_else(|| envelope.env.take())
        .or_else(|| envelope.variables.take())
        .or_else(|| envelope.vars.take())
        .context("environment pull response is missing variables map")?;

    // Zeroize any leftover duplicate maps in the envelope.
    if let Some(ref mut data) = envelope.data {
        if let Some(ref mut m) = data.env {
            zeroize_raw_map(m);
        }
        if let Some(ref mut m) = data.variables {
            zeroize_raw_map(m);
        }
        if let Some(ref mut m) = data.vars {
            zeroize_raw_map(m);
        }
    }
    if let Some(ref mut m) = envelope.env {
        zeroize_raw_map(m);
    }
    if let Some(ref mut m) = envelope.variables {
        zeroize_raw_map(m);
    }
    if let Some(ref mut m) = envelope.vars {
        zeroize_raw_map(m);
    }

    let mut out = BTreeMap::new();
    for (raw_key, mut raw_val) in chosen {
        let key = raw_key.trim().to_string();
        if !is_valid_dotenv_key(&key) {
            raw_val.zeroize();
            bail!(
                "server returned invalid environment variable key '{}'",
                sanitize_terminal_text(&key)
            );
        }
        out.insert(key, Zeroizing::new(raw_val));
    }
    let secret = envelope
        .secret
        .into_iter()
        .filter(|name| is_valid_dotenv_key(name))
        .collect();
    Ok(PulledEnv { vars: out, secret })
}

pub(crate) fn fetch_project_env_vars(
    ctx: &Context,
    access_token: &str,
    project_id: &str,
    environment: EnvTarget,
) -> Result<PulledEnv> {
    let encoded_id = utf8_percent_encode(project_id, NON_ALPHANUMERIC).to_string();
    let endpoint = format!(
        "{}/api/projects/{encoded_id}/env/pull?environment={}",
        ctx.api_base,
        environment.as_str()
    );
    verbose_log(ctx.verbose, &format!("GET {endpoint}"));
    let client = build_client(Duration::from_secs(20))?;
    let resp = client
        .get(&endpoint)
        .bearer_auth(access_token)
        .send()
        .context("failed to pull environment variables")?;

    let status = resp.status();
    verbose_log(
        ctx.verbose,
        &format!("GET {endpoint} -> HTTP {}", status.as_u16()),
    );
    let body = Zeroizing::new(read_bounded_body(resp)?);
    if status == StatusCode::UNAUTHORIZED {
        return Err(crate::http::sign_in_again());
    }
    if status != StatusCode::OK {
        bail!(
            "failed to pull environment variables ({})",
            format_rest_error(status, &body)
        );
    }
    parse_pulled_env_response(&body)
}

pub(crate) fn validate_env_target_path(raw: &Path) -> Result<PathBuf> {
    if raw.as_os_str().is_empty() {
        bail!("target file path cannot be empty");
    }
    for comp in raw.components() {
        if matches!(comp, Component::ParentDir) {
            bail!(
                "refusing path with parent directory traversal ('..'): {}",
                raw.display()
            );
        }
    }
    if raw.file_name().is_none() {
        bail!("invalid target file path: {}", raw.display());
    }

    // For relative paths, ensure no intermediate existing directory component is a symlink.
    if raw.is_relative() {
        let mut prefix = PathBuf::new();
        for comp in raw.components() {
            prefix.push(comp);
            match fs::symlink_metadata(&prefix) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        bail!("refusing symlinked path at {}", prefix.display());
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => break,
                Err(err) => {
                    return Err(err)
                        .with_context(|| format!("failed to inspect {}", prefix.display()));
                }
            }
        }
    }

    match fs::symlink_metadata(raw) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                bail!("refusing symlinked target file at {}", raw.display());
            }
            if !meta.file_type().is_file() {
                bail!("refusing non-regular target file at {}", raw.display());
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err).with_context(|| format!("failed to inspect {}", raw.display()));
        }
    }

    Ok(raw.to_path_buf())
}

pub(crate) fn format_dotenv_value(val: &str) -> String {
    let needs_quotes = val.is_empty()
        || val.bytes().any(|b| {
            !matches!(
                b,
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-' | b'.' | b'/' | b':' | b'@'
            )
        });
    if !needs_quotes {
        return val.to_string();
    }
    // Inside single quotes neither a shell nor the dotenv libraries replace anything.
    if val.contains(['$', '`']) && !val.contains(['\'', '\n', '\r', '\0']) {
        return format!("'{val}'");
    }
    let mut out = String::with_capacity(val.len() + 4);
    out.push('"');
    for ch in val.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '$' => out.push_str("\\$"),
            '`' => out.push_str("\\`"),
            '\0' => {}
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub(crate) fn serialize_dotenv(
    vars: &BTreeMap<String, Zeroizing<String>>,
    header_comment: Option<&str>,
) -> Zeroizing<String> {
    let mut buf = Zeroizing::new(String::new());
    if let Some(comment) = header_comment {
        let clean = sanitize_terminal_text(comment);
        if !clean.is_empty() {
            buf.push_str("# ");
            buf.push_str(&clean);
            buf.push('\n');
        }
    }
    for (k, v) in vars {
        buf.push_str(k);
        buf.push('=');
        let mut formatted = format_dotenv_value(v.as_str());
        buf.push_str(&formatted);
        formatted.zeroize();
        buf.push('\n');
    }
    buf
}

/// Reads the value part of a dotenv line. It is the inverse of `format_dotenv_value`.
pub(crate) fn decode_dotenv_value(raw_val: &str) -> Zeroizing<String> {
    let val_trimmed = raw_val.trim_start();
    let value = if let Some(after_open) = val_trimmed.strip_prefix('"') {
        let mut decoded = String::new();
        let mut chars = after_open.chars();
        while let Some(ch) = chars.next() {
            if ch == '"' {
                break;
            }
            if ch == '\\' {
                match chars.next() {
                    Some('n') => decoded.push('\n'),
                    Some('r') => decoded.push('\r'),
                    Some('t') => decoded.push('\t'),
                    Some('\\') => decoded.push('\\'),
                    Some('"') => decoded.push('"'),
                    Some('$') => decoded.push('$'),
                    Some('`') => decoded.push('`'),
                    Some(other) => {
                        decoded.push('\\');
                        decoded.push(other);
                    }
                    None => break,
                }
            } else {
                decoded.push(ch);
            }
        }
        decoded
    } else if let Some(after_open) = val_trimmed.strip_prefix('\'') {
        match after_open.split_once('\'') {
            Some((inner, _)) => inner.to_string(),
            None => after_open.to_string(),
        }
    } else {
        let mut unquoted = val_trimmed.trim_end();
        if let Some(idx) = unquoted.find(" #") {
            unquoted = unquoted[..idx].trim_end();
        }
        unquoted.to_string()
    };
    Zeroizing::new(value)
}

pub(crate) fn parse_dotenv_str(raw: &str) -> BTreeMap<String, Zeroizing<String>> {
    let mut out = BTreeMap::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let body = trimmed
            .strip_prefix("export ")
            .map(str::trim_start)
            .unwrap_or(trimmed);
        let Some((raw_key, raw_val)) = body.split_once('=') else {
            continue;
        };
        let key = raw_key.trim();
        if !is_valid_dotenv_key(key) {
            continue;
        }
        out.insert(key.to_string(), decode_dotenv_value(raw_val));
    }
    out
}

pub(crate) fn load_dotenv_file_if_present(
    path: &Path,
) -> Result<Option<BTreeMap<String, Zeroizing<String>>>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                bail!("refusing symlinked dotenv file at {}", path.display());
            }
            if !meta.file_type().is_file() {
                bail!("refusing non-regular dotenv file at {}", path.display());
            }
            if meta.len() > MAX_LOCAL_ENV_FILE_BYTES as u64 {
                bail!(
                    "dotenv file at {} exceeds maximum allowed size ({MAX_LOCAL_ENV_FILE_BYTES} bytes)",
                    path.display()
                );
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(err).with_context(|| format!("failed to inspect {}", path.display()));
        }
    }

    let file =
        fs::File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    let mut raw_bytes = Zeroizing::new(Vec::new());
    file.take((MAX_LOCAL_ENV_FILE_BYTES + 1) as u64)
        .read_to_end(&mut raw_bytes)
        .with_context(|| format!("failed to read {}", path.display()))?;
    if raw_bytes.len() > MAX_LOCAL_ENV_FILE_BYTES {
        bail!(
            "dotenv file at {} exceeds maximum allowed size ({MAX_LOCAL_ENV_FILE_BYTES} bytes)",
            path.display()
        );
    }
    let text = Zeroizing::new(
        String::from_utf8(std::mem::take(&mut *raw_bytes))
            .with_context(|| format!("dotenv file at {} is not valid UTF-8", path.display()))?,
    );
    Ok(Some(parse_dotenv_str(&text)))
}

fn confirm_overwrite_if_needed(path: &Path, yes: bool, json_mode: bool) -> Result<()> {
    let exists = match fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(err) if err.kind() == io::ErrorKind::NotFound => false,
        Err(err) => {
            return Err(err).with_context(|| format!("failed to inspect {}", path.display()));
        }
    };
    if !exists || yes {
        return Ok(());
    }
    if json_mode {
        bail!(
            "target file '{}' already exists; pass --yes to overwrite",
            sanitize_terminal_text(&path.display().to_string())
        );
    }
    eprint!(
        "File '{}' already exists. Overwrite it? [y/N]: ",
        sanitize_terminal_text(&path.display().to_string())
    );
    let _ = io::stderr().flush();
    let mut input = String::new();
    let n = io::stdin()
        .lock()
        .read_line(&mut input)
        .context("failed to read confirmation from stdin")?;
    if n == 0 {
        bail!(
            "target file '{}' already exists; pass --yes to overwrite",
            sanitize_terminal_text(&path.display().to_string())
        );
    }
    let ans = input.trim();
    if !ans.eq_ignore_ascii_case("y") && !ans.eq_ignore_ascii_case("yes") {
        bail!(
            "aborted without modifying '{}'",
            sanitize_terminal_text(&path.display().to_string())
        );
    }
    Ok(())
}

pub(crate) fn write_env_file_atomic(
    path: &Path,
    vars: &BTreeMap<String, Zeroizing<String>>,
    header_comment: Option<&str>,
    yes: bool,
    json_mode: bool,
) -> Result<()> {
    let validated = validate_env_target_path(path)?;
    confirm_overwrite_if_needed(&validated, yes, json_mode)?;

    let parent_dir = match validated.parent() {
        Some(p) if !p.as_os_str().is_empty() => {
            fs::create_dir_all(p)
                .with_context(|| format!("failed to create directory {}", p.display()))?;
            p.to_path_buf()
        }
        _ => PathBuf::from("."),
    };

    let payload = serialize_dotenv(vars, header_comment);
    let file_name = validated
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(".env.local");
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_path = parent_dir.join(format!(".{file_name}.tmp.{pid}.{nanos}"));

    let write_res = (|| -> Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }

        let mut file = opts
            .open(&tmp_path)
            .with_context(|| format!("failed to open {} for writing", tmp_path.display()))?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))
                .with_context(|| {
                    format!(
                        "failed to enforce 0600 permissions on {}",
                        tmp_path.display()
                    )
                })?;
        }

        file.write_all(payload.as_bytes())
            .with_context(|| format!("failed to write {}", tmp_path.display()))?;
        file.sync_all()
            .with_context(|| format!("failed to flush {}", tmp_path.display()))?;
        drop(file);

        fs::rename(&tmp_path, &validated)
            .with_context(|| format!("failed to atomically write {}", validated.display()))?;
        Ok(())
    })();

    drop(payload);
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

fn build_pull_json_metadata(
    file: &str,
    project_slug: &str,
    environment: EnvTarget,
    count: usize,
    secret: &[String],
) -> serde_json::Value {
    json!({
        "file": file,
        "project": project_slug,
        "environment": environment.as_str(),
        "count": count,
        "secret": secret,
    })
}

pub fn run_pull(
    ctx: &Context,
    file: Option<&Path>,
    project_slug: Option<&str>,
    environment: EnvTarget,
    yes: bool,
) -> Result<()> {
    let target_path = file.unwrap_or_else(|| Path::new(DEFAULT_ENV_PULL_FILE));
    let validated_path = validate_env_target_path(target_path)?;
    confirm_overwrite_if_needed(&validated_path, yes, ctx.json)?;

    let auth = ctx.resolve_auth()?;
    let project = resolve_project(ctx, auth.access_token.as_str(), project_slug)?;
    let PulledEnv { mut vars, secret } =
        fetch_project_env_vars(ctx, auth.access_token.as_str(), &project.id, environment)?;
    let count = vars.len();

    let header = format!(
        "Pulled by wec for '{}' ({})",
        project.slug,
        environment.as_str()
    );
    let write_result = write_env_file_atomic(&validated_path, &vars, Some(&header), true, ctx.json);
    zeroize_env_map(&mut vars);
    write_result?;

    let display_file = validated_path.display().to_string();
    if ctx.json {
        return ctx.print_json(&build_pull_json_metadata(
            &display_file,
            &project.slug,
            environment,
            count,
            &secret,
        ));
    }

    println!(
        "Pulled {count} environment variable{} for '{}' ({}) into {}.",
        if count == 1 { "" } else { "s" },
        sanitize_terminal_text(&project.slug),
        environment.as_str(),
        sanitize_terminal_text(&display_file)
    );
    if let Some(note) = secret_note(&secret) {
        println!("{note}");
    }
    Ok(())
}

/// Says which variables are missing from a download, and how to get a value for local work.
pub(crate) fn secret_note(secret: &[String]) -> Option<String> {
    let first = secret.first()?;
    Some(format!(
        "Not included, because nobody can read them again: {}.\nFor local work, save a value for development only: wec env set {first} --value-stdin -e development",
        secret.join(", "),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_written_value_never_runs_in_a_shell() {
        for value in ["`id`", "$(id)", "it's `id`", "a\n`id` $HOME", "'`\"\\"] {
            let written = format_dotenv_value(value);
            assert_eq!(decode_dotenv_value(&written).as_str(), value, "{written}");
            let bare = written.replace("\\`", "").replace("\\$", "");
            assert!(
                written.starts_with('\'') || !bare.contains(['`', '$']),
                "{written}"
            );
        }
    }

    #[test]
    fn rejects_invalid_env_keys_on_set_and_rm() {
        let ctx = Context {
            api_base: "https://api.weond.com".into(),
            json: false,
            verbose: false,
            token_override: Some(Zeroizing::new("tok_test".into())),
            token_source_hint: None,
        };
        for bad_key in ["", "   ", "1BAD", "BAD-KEY", "BAD KEY"] {
            assert!(
                run_set(&ctx, bad_key, Some("val"), false, Some("app"), None)
                    .unwrap_err()
                    .to_string()
                    .contains("invalid environment variable key")
            );
            assert!(
                run_rm(&ctx, bad_key, Some("app"), None)
                    .unwrap_err()
                    .to_string()
                    .contains("invalid environment variable key")
            );
        }
    }

    #[test]
    fn positional_value_warns_and_stdin_strips_single_trailing_newline() {
        let mut warn_buf = Vec::new();
        let val =
            resolve_env_value(Some("my-secret"), false, std::io::empty(), &mut warn_buf).unwrap();
        assert_eq!(val.as_str(), "my-secret");
        let warning = String::from_utf8(warn_buf).unwrap();
        assert!(warning.contains("--value-stdin"));

        let mut warn_stdin = Vec::new();
        let stdin_val = resolve_env_value(
            None,
            true,
            std::io::Cursor::new(b"stdin-secret\r\n"),
            &mut warn_stdin,
        )
        .unwrap();
        assert_eq!(stdin_val.as_str(), "stdin-secret");
        assert!(warn_stdin.is_empty());

        let mut warn_lf = Vec::new();
        let lf_val = resolve_env_value(
            None,
            true,
            std::io::Cursor::new(b"line1\nline2\n"),
            &mut warn_lf,
        )
        .unwrap();
        assert_eq!(lf_val.as_str(), "line1\nline2");
        assert!(warn_lf.is_empty());
    }

    #[test]
    fn quotes_and_roundtrips_dotenv_special_characters() {
        let mut vars = BTreeMap::new();
        vars.insert("PLAIN".into(), Zeroizing::new("hello_world-1.0".into()));
        vars.insert("EMPTY".into(), Zeroizing::new(String::new()));
        vars.insert("SPACES".into(), Zeroizing::new("hello world".into()));
        vars.insert("DOLLAR".into(), Zeroizing::new("p@ss$word".into()));
        vars.insert("QUOTES_SLASH".into(), Zeroizing::new("a\"b\\c".into()));
        vars.insert(
            "MULTILINE".into(),
            Zeroizing::new("line1\nline2\r\nline3".into()),
        );

        let serialized = serialize_dotenv(&vars, Some("Pulled test"));
        assert!(serialized.contains("PLAIN=hello_world-1.0\n"));
        assert!(serialized.contains("EMPTY=\"\"\n"));
        assert!(serialized.contains("DOLLAR='p@ss$word'\n"));
        assert!(serialized.contains("QUOTES_SLASH=\"a\\\"b\\\\c\"\n"));
        assert!(serialized.contains("MULTILINE=\"line1\\nline2\\r\\nline3\"\n"));

        let parsed = parse_dotenv_str(&serialized);
        assert_eq!(
            parsed.get("PLAIN").map(|s| s.as_str()),
            Some("hello_world-1.0")
        );
        assert_eq!(parsed.get("EMPTY").map(|s| s.as_str()), Some(""));
        assert_eq!(
            parsed.get("SPACES").map(|s| s.as_str()),
            Some("hello world")
        );
        assert_eq!(parsed.get("DOLLAR").map(|s| s.as_str()), Some("p@ss$word"));
        assert_eq!(
            parsed.get("QUOTES_SLASH").map(|s| s.as_str()),
            Some("a\"b\\c")
        );
        assert_eq!(
            parsed.get("MULTILINE").map(|s| s.as_str()),
            Some("line1\nline2\r\nline3")
        );

        zeroize_env_map(&mut vars);
        assert!(vars.is_empty());
    }

    #[test]
    fn pull_rejects_traversal_symlinks_and_enforces_0600_and_no_json_secret_leak() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;
        use tempfile::tempdir;

        let tmp = tempdir().unwrap();

        // Reject path traversal before network.
        assert!(
            validate_env_target_path(Path::new("../.env.local"))
                .unwrap_err()
                .to_string()
                .contains("traversal")
        );
        assert!(
            validate_env_target_path(Path::new("sub/../.env.local"))
                .unwrap_err()
                .to_string()
                .contains("traversal")
        );

        // Reject symlinked target files and directories.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let real = tmp.path().join("real.txt");
            fs::write(&real, "keep").unwrap();
            let sym = tmp.path().join("sym.env");
            symlink(&real, &sym).unwrap();
            assert!(
                validate_env_target_path(&sym)
                    .unwrap_err()
                    .to_string()
                    .contains("symlink")
            );
        }

        // Write atomically with 0o600 permissions and overwrite protection.
        let target = tmp.path().join(".env.local");
        let mut vars = BTreeMap::new();
        vars.insert("SECRET_KEY".into(), Zeroizing::new("s3cr3t$val".into()));
        write_env_file_atomic(&target, &vars, None, false, true).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Refuses overwrite without --yes.
        assert!(
            write_env_file_atomic(&target, &vars, None, false, true)
                .unwrap_err()
                .to_string()
                .contains("already exists")
        );
        // Overwrites cleanly with --yes and leaves no temp files.
        write_env_file_atomic(&target, &vars, None, true, true).unwrap();
        let entries: Vec<String> = fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        assert!(!entries.iter().any(|n| n.contains(".tmp.")));
        assert!(entries.contains(&".env.local".to_string()));

        // Full pull HTTP roundtrip against mock server.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            for idx in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let body = if idx == 0 {
                    assert!(req.starts_with("GET /api/projects "));
                    json!({
                        "data": {
                            "projects": [{
                                "id": "proj-env-1",
                                "slug": "my-app",
                                "workspaceId": "ws-1"
                            }]
                        }
                    })
                    .to_string()
                } else {
                    assert!(req.starts_with(
                        "GET /api/projects/proj%2Denv%2D1/env/pull?environment=preview "
                    ));
                    json!({
                        "data": {
                            "env": {
                                "API_SECRET": "top$ecret\nline2",
                                "PUBLIC_NAME": "weond"
                            }
                        },
                        "secret": ["STRIPE_KEY", "bad name"]
                    })
                    .to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(resp.as_bytes()).unwrap();
            }
        });

        let pulled_path = tmp.path().join(".env.preview");
        let ctx = Context {
            api_base: format!("http://{addr}"),
            json: true,
            verbose: false,
            token_override: Some(Zeroizing::new("tok_test".into())),
            token_source_hint: None,
        };
        run_pull(
            &ctx,
            Some(&pulled_path),
            Some("my-app"),
            EnvTarget::Preview,
            false,
        )
        .unwrap();
        handle.join().unwrap();

        let disk_content = fs::read_to_string(&pulled_path).unwrap();
        assert!(disk_content.contains("API_SECRET=\"top\\$ecret\\nline2\""));
        assert!(disk_content.contains("PUBLIC_NAME=weond"));

        let meta_json = build_pull_json_metadata(
            &pulled_path.display().to_string(),
            "my-app",
            EnvTarget::Preview,
            2,
            &["STRIPE_KEY".to_string()],
        );
        let meta_str = meta_json.to_string();
        assert_eq!(meta_json["project"], "my-app");
        assert_eq!(meta_json["environment"], "preview");
        assert_eq!(meta_json["count"], 2);
        assert!(!meta_str.contains("top$ecret"));
        assert!(!meta_str.contains("API_SECRET"));
        assert_eq!(meta_json["secret"], json!(["STRIPE_KEY"]));
    }

    #[test]
    fn names_secret_variables_that_a_download_leaves_out() {
        let pulled = parse_pulled_env_response(
            br#"{"env":{"VITE_NAME":"shop"},"secret":["STRIPE_KEY","bad name"]}"#,
        )
        .unwrap();
        assert_eq!(pulled.vars.len(), 1);
        assert_eq!(pulled.secret, ["STRIPE_KEY"]);
        assert!(
            secret_note(&pulled.secret)
                .unwrap()
                .contains("STRIPE_KEY --value-stdin -e development")
        );
        assert!(secret_note(&[]).is_none());
        // An API from before does not know the field.
        assert!(
            parse_pulled_env_response(br#"{"env":{}}"#)
                .unwrap()
                .secret
                .is_empty()
        );
    }

    #[test]
    fn lists_a_fingerprint_for_each_environment() {
        let item = json!({"key": "A", "values": [
            {"environment": "production", "fingerprint": "9f2c41d07be3", "updatedAt": "2026-12-30T08:00:00Z"},
            {"environment": "preview", "fingerprint": "", "updatedAt": "2026-12-30T08:00:00Z"}
        ]});
        assert_eq!(
            saved_value_lines(&item, None),
            ["production   9f2c41d07be3  2026-12-30"]
        );
        assert!(saved_value_lines(&item, Some(EnvTarget::Preview)).is_empty());
        assert!(saved_value_lines(&json!({"key": "A"}), None).is_empty());
    }
}
