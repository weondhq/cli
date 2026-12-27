use crate::commands::Context;
use crate::http::{build_client, redact_url_for_log, verbose_log};
use crate::sanitize::sanitize_terminal_text;
use anyhow::{Context as _, Result, bail};
use reqwest::{StatusCode, blocking::Client};
use serde::Deserialize;
use serde_json::json;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use url::Url;

const DEFAULT_RELEASE_API_URL: &str = "https://api.github.com/repos/weondhq/cli/releases/latest";
const MAX_RELEASE_JSON_BYTES: usize = 2 * 1024 * 1024;
const MAX_ARCHIVE_BYTES: usize = 64 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;

#[derive(Debug, Deserialize)]
struct ReleaseInfo {
    tag_name: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    assets: Vec<ReleaseAsset>,
}

#[derive(Debug, Deserialize)]
struct ReleaseAsset {
    name: String,
    browser_download_url: String,
}

pub fn run(ctx: &Context, check_only: bool, force: bool) -> Result<()> {
    let current_version = env!("CARGO_PKG_VERSION");
    let release_url = std::env::var("WEC_UPDATE_URL")
        .or_else(|_| std::env::var("WEONC_UPDATE_URL"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_RELEASE_API_URL.to_string());

    validate_update_url(&release_url)?;
    let client = build_client(Duration::from_secs(30))?;

    verbose_log(
        ctx.verbose,
        &format!("GET {}", redact_url_for_log(&release_url)),
    );
    let release_bytes = fetch_trusted_bytes(&client, &release_url, MAX_RELEASE_JSON_BYTES, true)?;
    let release: ReleaseInfo = serde_json::from_slice(&release_bytes)
        .context("failed to decode latest release metadata")?;

    let latest_version = release.tag_name.trim().trim_start_matches('v');
    if latest_version.is_empty() || parse_version(latest_version).is_none() {
        bail!(
            "latest release metadata contained an unparseable semver tag '{}'",
            sanitize_terminal_text(&release.tag_name)
        );
    }

    let update_available = is_newer_version(current_version, latest_version);
    let same_version = versions_equal(current_version, latest_version);
    // Help text: --force reinstalls the current version when it is already current.
    // It does not install an older release.
    if !update_available && !same_version && is_newer_version(latest_version, current_version) {
        if ctx.json {
            return ctx.print_json(&json!({
                "currentVersion": current_version,
                "latestVersion": latest_version,
                "updateAvailable": false,
                "updated": false,
                "releaseUrl": release.html_url,
            }));
        }
        println!(
            "Installed wec v{current_version} is newer than the latest release v{}. Refusing to downgrade.",
            sanitize_terminal_text(latest_version)
        );
        return Ok(());
    }

    if check_only || (!update_available && !(force && same_version)) {
        if ctx.json {
            return ctx.print_json(&json!({
                "currentVersion": current_version,
                "latestVersion": latest_version,
                "updateAvailable": update_available,
                "updated": false,
                "releaseUrl": release.html_url,
            }));
        }
        if update_available {
            println!(
                "A new version of wec is available: v{current_version} -> v{}",
                sanitize_terminal_text(latest_version)
            );
            if !release.html_url.is_empty() {
                println!("  Release: {}", sanitize_terminal_text(&release.html_url));
            }
            println!("Run 'wec update' to install the latest release.");
        } else {
            println!("wec is already up to date (v{current_version}).");
        }
        return Ok(());
    }

    let archive_name = target_archive_name()?;
    let archive_asset = release
        .assets
        .iter()
        .find(|a| a.name == archive_name)
        .with_context(|| {
            format!(
                "no prebuilt release archive '{archive_name}' found in release v{latest_version}"
            )
        })?;

    if !ctx.json {
        if same_version {
            println!("Reinstalling wec v{current_version} ({archive_name})...");
        } else {
            println!(
                "Updating wec from v{current_version} to v{} ({archive_name})...",
                sanitize_terminal_text(latest_version)
            );
        }
    }

    verbose_log(
        ctx.verbose,
        &format_download_verbose_line(&archive_asset.browser_download_url),
    );
    let archive_bytes = fetch_trusted_bytes(
        &client,
        &archive_asset.browser_download_url,
        MAX_ARCHIVE_BYTES,
        false,
    )?;

    let checksum_asset = release
        .assets
        .iter()
        .find(|a| a.name == "checksums.txt")
        .with_context(|| {
            format!(
                "release v{latest_version} does not provide checksums.txt; refusing unverified update"
            )
        })?;
    let checksum_bytes = fetch_trusted_bytes(
        &client,
        &checksum_asset.browser_download_url,
        256 * 1024,
        false,
    )?;
    let checksum_text = String::from_utf8_lossy(&checksum_bytes);
    let expected_hex =
        parse_expected_checksum(&checksum_text, &archive_name).with_context(|| {
            format!("checksums.txt did not contain a SHA-256 entry for '{archive_name}'")
        })?;
    let actual_hex = sha256_hex(&archive_bytes);
    if !actual_hex.eq_ignore_ascii_case(&expected_hex) {
        bail!(
            "SHA-256 checksum mismatch for {archive_name} (expected {expected_hex}, got {actual_hex})"
        );
    }
    let checksum_verified = true;
    verbose_log(ctx.verbose, &format!("Verified SHA-256: {actual_hex}"));

    let current_exe = std::env::current_exe().context("failed to locate current wec binary")?;
    let exe_dir = current_exe
        .parent()
        .context("failed to determine current binary directory")?;

    let stage_dir = create_staging_dir(exe_dir)?;
    let install_result = (|| -> Result<PathBuf> {
        let archive_path = stage_dir.join(&archive_name);
        fs::write(&archive_path, &archive_bytes).context("failed to write release archive")?;
        extract_archive(&archive_path, &stage_dir)?;

        let bin_name = if cfg!(windows) { "wec.exe" } else { "wec" };
        let extracted_bin = stage_dir.join(bin_name);
        let extracted_meta = fs::symlink_metadata(&extracted_bin).with_context(|| {
            format!("release archive '{archive_name}' did not contain '{bin_name}'")
        })?;
        if extracted_meta.file_type().is_symlink() || !extracted_meta.file_type().is_file() {
            bail!(
                "release archive '{archive_name}' contained a non-regular entry for '{bin_name}'"
            );
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&extracted_bin, fs::Permissions::from_mode(0o755))
                .context("failed to mark updated binary executable")?;
        }

        replace_executable(&extracted_bin, &current_exe)?;
        refresh_other_name(&current_exe);
        Ok(current_exe.clone())
    })();

    let _ = fs::remove_dir_all(&stage_dir);
    let installed_path = install_result?;

    if ctx.json {
        return ctx.print_json(&json!({
            "currentVersion": current_version,
            "latestVersion": latest_version,
            "updateAvailable": update_available,
            "updated": true,
            "checksumVerified": checksum_verified,
            "binaryPath": installed_path.to_string_lossy(),
        }));
    }

    if checksum_verified {
        println!("Checksum verified (SHA-256).");
    }
    println!(
        "Successfully updated wec to v{} ({}).",
        sanitize_terminal_text(latest_version),
        sanitize_terminal_text(&installed_path.to_string_lossy())
    );
    Ok(())
}

/// Until 2.0 the command was called `weonc`. When both names are installed they get the same version.
/// The update itself is done at this point, so a failure here is not an error.
fn refresh_other_name(updated: &Path) {
    let other = match updated.file_stem().and_then(|s| s.to_str()) {
        Some("wec") => "weonc",
        Some("weonc") => "wec",
        _ => return,
    };
    let mut other = updated.with_file_name(other);
    if cfg!(windows) {
        other.set_extension("exe");
    }
    if fs::symlink_metadata(&other).is_ok_and(|m| m.is_file()) {
        let _ = fs::copy(updated, &other);
    }
}

fn target_archive_name() -> Result<String> {
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x86_64",
        "aarch64" => "aarch64",
        other => bail!("unsupported CPU architecture for self-update: {other}"),
    };
    let (os_part, ext) = match std::env::consts::OS {
        "linux" => ("unknown-linux-gnu", "tar.gz"),
        "macos" => ("apple-darwin", "tar.gz"),
        "windows" => ("pc-windows-msvc", "zip"),
        other => bail!("unsupported operating system for self-update: {other}"),
    };
    Ok(format!("wec-{arch}-{os_part}.{ext}"))
}

#[cfg(any(test, debug_assertions))]
fn allow_insecure_test_loopback() -> bool {
    cfg!(test)
        || std::env::var("WEC_ALLOW_INSECURE_TEST_UPDATE")
            .map(|v| v.trim() == "1")
            .unwrap_or(false)
}

#[cfg(not(any(test, debug_assertions)))]
fn allow_insecure_test_loopback() -> bool {
    false
}

fn validate_update_url_inner(raw: &str, allow_asset_hosts: bool) -> Result<Url> {
    let parsed = Url::parse(raw).with_context(|| format!("invalid update URL: {raw}"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        bail!("update URL must not contain embedded credentials");
    }
    let host = parsed
        .host_str()
        .context("update URL must include a host")?
        .to_ascii_lowercase();
    let is_loopback =
        host == "localhost" || host == "127.0.0.1" || host == "::1" || host == "[::1]";
    let path = parsed.path();
    let is_trusted_metadata = match host.as_str() {
        "api.github.com" => path.starts_with("/repos/weondhq/cli/"),
        "github.com" => path.starts_with("/weondhq/cli/"),
        _ => false,
    };
    let is_trusted_asset_cdn = matches!(
        host.as_str(),
        "objects.githubusercontent.com"
            | "release-assets.githubusercontent.com"
            | "github-releases.githubusercontent.com"
    );
    let is_trusted = is_trusted_metadata || (allow_asset_hosts && is_trusted_asset_cdn);
    let loopback_allowed = is_loopback && allow_insecure_test_loopback();

    match parsed.scheme() {
        "https" if is_trusted || loopback_allowed => Ok(parsed),
        "http" if loopback_allowed => Ok(parsed),
        _ => bail!(
            "refusing to fetch update from untrusted URL '{raw}' (only trusted HTTPS GitHub release hosts are permitted)"
        ),
    }
}

fn validate_update_url(raw: &str) -> Result<Url> {
    validate_update_url_inner(raw, false)
}

fn validate_asset_download_url(raw: &str) -> Result<Url> {
    validate_update_url_inner(raw, true)
}

fn fetch_trusted_bytes(
    client: &Client,
    initial_url: &str,
    max_bytes: usize,
    is_github_api: bool,
) -> Result<Vec<u8>> {
    let validate = |u: &str| {
        if is_github_api {
            validate_update_url(u)
        } else {
            validate_asset_download_url(u)
        }
    };
    let mut current_url = validate(initial_url)?;
    for _ in 0..=MAX_REDIRECTS {
        let mut req = client.get(current_url.as_str());
        if is_github_api {
            req = req.header("Accept", "application/vnd.github+json");
        }
        let resp = req.send().with_context(|| {
            format!(
                "failed to request {}",
                redact_url_for_log(current_url.as_str())
            )
        })?;
        let status = resp.status();
        if status.is_redirection() {
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .context("redirect response missing Location header")?;
            let next = current_url
                .join(loc)
                .context("invalid redirect Location URL")?;
            current_url = validate(next.as_str())?;
            continue;
        }
        if status != StatusCode::OK {
            bail!(
                "update request failed (HTTP {}) for {}",
                status.as_u16(),
                redact_url_for_log(current_url.as_str())
            );
        }
        let mut buf = Vec::new();
        let limit = (max_bytes as u64).saturating_add(1);
        resp.take(limit)
            .read_to_end(&mut buf)
            .context("failed to read update payload")?;
        if buf.len() > max_bytes {
            bail!("update payload exceeded safety size limit ({max_bytes} bytes)");
        }
        return Ok(buf);
    }
    bail!("too many redirects while fetching update")
}

fn create_staging_dir(parent: &Path) -> Result<PathBuf> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = parent.join(format!(".wec-update-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir)
        .with_context(|| format!("failed to create staging directory {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("failed to set 0700 permissions on {}", dir.display()))?;
    }
    Ok(dir)
}

fn format_download_verbose_line(raw_url: &str) -> String {
    format!("Downloading {}", redact_url_for_log(raw_url))
}

#[cfg(not(windows))]
fn validate_tar_entry_list(names: &str) -> Result<()> {
    use std::path::Component;

    for raw_entry in names.lines() {
        let entry = raw_entry.trim_end_matches('\r');
        if entry.is_empty() {
            continue;
        }
        if entry.contains('\0')
            || entry.starts_with('/')
            || entry.starts_with('\\')
            || entry.contains('\\')
            || Path::new(entry).components().any(|c| {
                matches!(
                    c,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            })
        {
            bail!(
                "refusing to extract archive entry with unsafe path '{}'",
                sanitize_terminal_text(entry)
            );
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn inspect_tar_archive(archive_path: &Path) -> Result<()> {
    let list_out = Command::new("tar")
        .arg("-tzf")
        .arg(archive_path)
        .output()
        .context("failed to inspect tar.gz archive entries")?;
    if !list_out.status.success() {
        bail!(
            "failed to list tar.gz archive entries (exit {})",
            list_out.status
        );
    }
    let names = String::from_utf8_lossy(&list_out.stdout);
    validate_tar_entry_list(&names)?;

    let verbose_out = Command::new("tar")
        .arg("-tvzf")
        .arg(archive_path)
        .output()
        .context("failed to inspect tar.gz archive entry types")?;
    if !verbose_out.status.success() {
        bail!(
            "failed to inspect tar.gz archive entry types (exit {})",
            verbose_out.status
        );
    }
    let listing = String::from_utf8_lossy(&verbose_out.stdout);
    for line in listing.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let first = trimmed.chars().next().unwrap_or('?');
        if first != '-' && first != 'd' {
            bail!(
                "refusing to extract non-regular/non-directory archive entry '{}'",
                sanitize_terminal_text(trimmed)
            );
        }
    }
    Ok(())
}

fn extract_archive(archive_path: &Path, dest_dir: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        let status = Command::new("powershell")
            .env("WEC_ARCHIVE_PATH", archive_path)
            .env("WEC_DEST_DIR", dest_dir)
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Add-Type -AssemblyName System.IO.Compression.FileSystem; $zip = [System.IO.Compression.ZipFile]::OpenRead($env:WEC_ARCHIVE_PATH); try { foreach ($e in $zip.Entries) { if ($e.FullName -match '(^|[\\\\/])\\.\\.([\\\\/]|$)' -or [System.IO.Path]::IsPathRooted($e.FullName)) { throw \"Unsafe zip entry: $($e.FullName)\" } } } finally { $zip.Dispose() }; Expand-Archive -LiteralPath $env:WEC_ARCHIVE_PATH -DestinationPath $env:WEC_DEST_DIR -Force",
            ])
            .status()
            .context("failed to invoke PowerShell Expand-Archive")?;
        if !status.success() {
            bail!("failed to extract zip archive (exit {})", status);
        }
        Ok(())
    }

    #[cfg(not(windows))]
    {
        inspect_tar_archive(archive_path)?;
        let status = Command::new("tar")
            .arg("--no-same-owner")
            .arg("--no-same-permissions")
            .arg("-xzf")
            .arg(archive_path)
            .arg("-C")
            .arg(dest_dir)
            .status()
            .context("failed to invoke 'tar' to extract update archive")?;
        if !status.success() {
            bail!("failed to extract tar.gz archive (exit {status})");
        }
        Ok(())
    }
}

fn replace_executable(new_bin: &Path, target_exe: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        let backup = target_exe.with_extension("exe.old");
        let _ = fs::remove_file(&backup);
        fs::rename(target_exe, &backup)
            .context("failed to move current wec.exe aside during update")?;
        if let Err(install_err) = fs::rename(new_bin, target_exe) {
            match restore_windows_executable(&backup, target_exe) {
                Ok(()) => {
                    return Err(install_err).context(
                        "failed to install updated wec.exe; the previous binary was restored",
                    );
                }
                Err(restore_err) => {
                    bail!(
                        "failed to install updated wec.exe ({install_err}); restoring the previous binary also failed ({restore_err}). The previous executable is still at '{}'",
                        backup.display()
                    );
                }
            }
        }
        Ok(())
    }

    #[cfg(not(windows))]
    {
        fs::rename(new_bin, target_exe).with_context(|| {
            format!(
                "failed to replace '{}' (check write permissions on the install directory)",
                target_exe.display()
            )
        })
    }
}

#[cfg(windows)]
fn restore_windows_executable(backup: &Path, target_exe: &Path) -> std::io::Result<()> {
    if let Err(rename_err) = fs::rename(backup, target_exe) {
        fs::copy(backup, target_exe)
            .map(|_| ())
            .map_err(|copy_err| {
                std::io::Error::other(format!("rename: {rename_err}; copy: {copy_err}"))
            })
    } else {
        Ok(())
    }
}

pub fn parse_expected_checksum(checksums_txt: &str, archive_name: &str) -> Option<String> {
    for line in checksums_txt.lines() {
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else { continue };
        let Some(file) = parts.next() else { continue };
        let mut clean_file = file.trim_start_matches('*');
        while let Some(stripped) = clean_file.strip_prefix("./") {
            clean_file = stripped;
        }
        if clean_file == archive_name
            && hash.len() == 64
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PreReleaseId {
    Num(u64),
    Text(String),
}

struct ParsedVersion {
    major: u64,
    minor: u64,
    patch: u64,
    pre: Vec<PreReleaseId>,
}

fn parse_version(raw: &str) -> Option<ParsedVersion> {
    let trimmed = raw.trim().trim_start_matches('v');
    let without_build = trimmed
        .split_once('+')
        .map(|(core, _)| core)
        .unwrap_or(trimmed);
    if without_build.is_empty() {
        return None;
    }
    let (core, pre_raw) = match without_build.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (without_build, None),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    let mut pre = Vec::new();
    if let Some(pre_raw) = pre_raw {
        if pre_raw.is_empty() {
            return None;
        }
        for id in pre_raw.split('.') {
            if id.is_empty() {
                return None;
            }
            if id.bytes().all(|b| b.is_ascii_digit()) {
                pre.push(PreReleaseId::Num(id.parse().ok()?));
            } else {
                pre.push(PreReleaseId::Text(id.to_string()));
            }
        }
    }
    Some(ParsedVersion {
        major,
        minor,
        patch,
        pre,
    })
}

fn cmp_pre(left: &[PreReleaseId], right: &[PreReleaseId]) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let shared = left.len().min(right.len());
    for idx in 0..shared {
        let ord = match (&left[idx], &right[idx]) {
            (PreReleaseId::Num(a), PreReleaseId::Num(b)) => a.cmp(b),
            (PreReleaseId::Text(a), PreReleaseId::Text(b)) => a.cmp(b),
            (PreReleaseId::Num(_), PreReleaseId::Text(_)) => Ordering::Less,
            (PreReleaseId::Text(_), PreReleaseId::Num(_)) => Ordering::Greater,
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    left.len().cmp(&right.len())
}

fn cmp_versions(left: &ParsedVersion, right: &ParsedVersion) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let core = (left.major, left.minor, left.patch).cmp(&(right.major, right.minor, right.patch));
    if core != Ordering::Equal {
        return core;
    }
    match (left.pre.is_empty(), right.pre.is_empty()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => cmp_pre(&left.pre, &right.pre),
    }
}

fn compare_versions(current: &str, latest: &str) -> Option<std::cmp::Ordering> {
    Some(cmp_versions(
        &parse_version(current)?,
        &parse_version(latest)?,
    ))
}

pub fn is_newer_version(current: &str, latest: &str) -> bool {
    matches!(
        compare_versions(current, latest),
        Some(std::cmp::Ordering::Less)
    )
}

fn versions_equal(current: &str, latest: &str) -> bool {
    matches!(
        compare_versions(current, latest),
        Some(std::cmp::Ordering::Equal)
    )
}

/// Pure-Rust, zero-unsafe FIPS 180-4 SHA-256 implementation (avoids external crate dependencies).
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = String::with_capacity(64);
    for word in h {
        out.push_str(&format!("{word:08x}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_semver_versions_correctly() {
        assert!(is_newer_version("1.1.0", "1.2.0"));
        assert!(is_newer_version("1.1.0", "v1.1.1"));
        assert!(is_newer_version("1.1.0", "2.0.0"));
        assert!(!is_newer_version("1.1.0", "1.1.0"));
        assert!(!is_newer_version("1.2.0", "1.1.9"));
        assert!(is_newer_version("1.2.0-rc.1", "1.2.0"));
        assert!(!is_newer_version("1.2.0", "1.2.0-rc.1"));
        assert!(is_newer_version("1.2.0-rc.1", "1.2.0-rc.2"));
        assert!(is_newer_version("1.2.0-alpha", "1.2.0-alpha.1"));
        assert!(is_newer_version("1.2.0-alpha.1", "1.2.0-alpha.beta"));
        assert!(is_newer_version("1.2.0", "1.2.1+build.4"));
        assert!(!is_newer_version("1.2.0", "1.2.0+build.4"));
        assert!(!is_newer_version("1.2.0+build.1", "1.2.0+build.9"));
        assert!(versions_equal("1.2.0", "v1.2.0+build.4"));
        assert!(!versions_equal("1.2.0-rc.1", "1.2.0"));
    }

    #[test]
    fn computes_standard_sha256_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn parses_checksums_txt_and_validates_trusted_urls() {
        let sample = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  wec-x86_64-unknown-linux-gnu.tar.gz\n";
        assert_eq!(
            parse_expected_checksum(sample, "wec-x86_64-unknown-linux-gnu.tar.gz").as_deref(),
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
        assert!(validate_update_url(DEFAULT_RELEASE_API_URL).is_ok());
        assert!(validate_update_url("http://127.0.0.1:9999/release").is_ok());
        assert!(validate_update_url("https://objects.githubusercontent.com/wec.tar.gz").is_err());
        assert!(
            validate_asset_download_url("https://objects.githubusercontent.com/wec.tar.gz").is_ok()
        );
        assert!(validate_update_url("https://evil.example.com/wec.tar.gz").is_err());
        assert!(validate_update_url("http://github.com/weondhq/cli").is_err());
    }

    #[test]
    fn normalizes_dot_slash_and_binary_prefixes_in_checksums() {
        let hash = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let name = "wec-x86_64-unknown-linux-gnu.tar.gz";

        assert_eq!(
            parse_expected_checksum(&format!("{hash}  ./{name}\n"), name).as_deref(),
            Some(hash)
        );
        assert_eq!(
            parse_expected_checksum(&format!("{hash}  *./{name}\n"), name).as_deref(),
            Some(hash)
        );
        assert_eq!(
            parse_expected_checksum(&format!("{hash}  *{name}\n"), name).as_deref(),
            Some(hash)
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn rejects_nul_bytes_and_traversal_in_tar_entries() {
        assert!(validate_tar_entry_list("wec\n").is_ok());
        assert!(validate_tar_entry_list("./wec\n").is_ok());
        assert!(validate_tar_entry_list("wec\0evil\n").is_err());
        assert!(validate_tar_entry_list("../wec\n").is_err());
        assert!(validate_tar_entry_list("/usr/bin/wec\n").is_err());
    }

    #[test]
    fn redacts_signed_query_and_control_chars_from_download_verbose_log() {
        let line = format_download_verbose_line(
            "https://objects.githubusercontent.com/pkg.tar.gz?X-Amz-Signature=secret_sig&token=abc\x1b[31m#frag",
        );
        assert_eq!(
            line,
            "Downloading https://objects.githubusercontent.com/pkg.tar.gz"
        );
        assert!(!line.contains("secret_sig"));
        assert!(!line.contains("token="));
        assert!(!line.contains('\x1b'));
    }
}
