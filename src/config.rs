use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use zeroize::{Zeroize, Zeroizing};

pub const MAX_CONFIG_FILE_BYTES: usize = 64 * 1024; // 64 KiB

fn read_bounded_regular_file(
    path: &Path,
    max_bytes: usize,
    missing_label: &str,
) -> Result<Zeroizing<Vec<u8>>> {
    let sym_meta = fs::symlink_metadata(path)
        .with_context(|| format!("{missing_label} at {}", path.display()))?;
    if sym_meta.file_type().is_symlink() {
        bail!("refusing symlinked file at {}", path.display());
    }
    if !sym_meta.file_type().is_file() {
        bail!("refusing non-regular file at {}", path.display());
    }
    if sym_meta.len() > max_bytes as u64 {
        bail!(
            "file at {} exceeds maximum allowed size ({max_bytes} bytes)",
            path.display()
        );
    }

    let file =
        fs::File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    let meta = file
        .metadata()
        .with_context(|| format!("failed to inspect {}", path.display()))?;
    if !meta.file_type().is_file() {
        bail!("refusing non-regular file at {}", path.display());
    }

    let mut buf = Zeroizing::new(Vec::new());
    file.take((max_bytes + 1) as u64)
        .read_to_end(&mut buf)
        .with_context(|| format!("failed to read {}", path.display()))?;
    if buf.len() > max_bytes {
        bail!(
            "file at {} exceeds maximum allowed size ({max_bytes} bytes)",
            path.display()
        );
    }
    Ok(buf)
}

#[derive(Debug, Clone, Serialize, Deserialize, Zeroize)]
#[zeroize(drop)]
pub struct StoredToken {
    pub access_token: String,
    #[serde(default = "default_token_type")]
    pub token_type: String,
    #[serde(default)]
    pub expires_in: i64,
    #[serde(default)]
    pub refresh_token: String,
}

fn default_token_type() -> String {
    "Bearer".to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenSource {
    CliFlag,
    EnvVar,
    StoredFile,
}

impl TokenSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::CliFlag => "flag: --token",
            Self::EnvVar => "env: WEOND_TOKEN",
            Self::StoredFile => "config: token.json",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedAuth {
    pub access_token: Zeroizing<String>,
    pub source: TokenSource,
}

pub fn resolve_token_from(
    override_token: Option<&str>,
    source_hint: Option<TokenSource>,
    token_path: Option<&Path>,
) -> Result<ResolvedAuth> {
    if let Some(raw) = override_token {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            bail!("provided API token is empty");
        }
        return Ok(ResolvedAuth {
            access_token: Zeroizing::new(trimmed.to_string()),
            source: source_hint.unwrap_or(TokenSource::EnvVar),
        });
    }

    let stored = match token_path {
        Some(p) => load_token_from(p),
        None => load_token(),
    }
    .map_err(|_| {
        crate::http::SignInNeeded(
            "not authenticated; run 'wec connect' or set WEOND_TOKEN / --token",
        )
    })?;

    Ok(ResolvedAuth {
        access_token: Zeroizing::new(stored.access_token.clone()),
        source: TokenSource::StoredFile,
    })
}

pub fn token_file_path() -> Result<PathBuf> {
    let base = dirs::config_dir().context("could not determine user configuration directory")?;
    Ok(base.join("weonc").join("token.json"))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CliConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_workspace_slug: Option<String>,
}

pub fn config_file_path() -> Result<PathBuf> {
    let base = dirs::config_dir().context("could not determine user configuration directory")?;
    Ok(base.join("weonc").join("config.json"))
}

pub fn load_cli_config() -> Result<CliConfig> {
    let path = config_file_path()?;
    load_cli_config_from(&path)
}

pub fn load_cli_config_from(path: &Path) -> Result<CliConfig> {
    match fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(CliConfig::default());
        }
        Err(err) => {
            return Err(err).with_context(|| format!("failed to inspect {}", path.display()));
        }
    }
    let raw = read_bounded_regular_file(path, MAX_CONFIG_FILE_BYTES, "failed to read config")?;
    let text = std::str::from_utf8(&raw)
        .with_context(|| format!("CLI config at {} is not valid UTF-8", path.display()))?;
    if text.trim().is_empty() {
        return Ok(CliConfig::default());
    }
    serde_json::from_str(text)
        .with_context(|| format!("malformed CLI config at {}", path.display()))
}

pub fn save_cli_config(cfg: &CliConfig) -> Result<()> {
    let path = config_file_path()?;
    save_cli_config_at(&path, cfg)
}

pub fn save_cli_config_at(path: &Path, cfg: &CliConfig) -> Result<()> {
    let dir = path
        .parent()
        .context("config path has no parent directory")?;
    fs::create_dir_all(dir)
        .with_context(|| format!("failed to create config directory {}", dir.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("failed to set 0700 permissions on {}", dir.display()))?;
    }

    let mut payload = serde_json::to_vec_pretty(cfg).context("failed to serialize CLI config")?;
    payload.push(b'\n');

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config.json");
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_path = dir.join(format!(".{file_name}.tmp.{pid}.{nanos}"));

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

        file.write_all(&payload)
            .with_context(|| format!("failed to write config to {}", tmp_path.display()))?;
        file.sync_all()
            .with_context(|| format!("failed to flush {}", tmp_path.display()))?;
        drop(file);
        fs::rename(&tmp_path, path)
            .with_context(|| format!("failed to atomically replace {}", path.display()))?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

pub fn save_token(token: &StoredToken) -> Result<()> {
    let path = token_file_path()?;
    save_token_at(&path, token)
}

pub fn save_token_at(path: &Path, token: &StoredToken) -> Result<()> {
    let dir = path
        .parent()
        .context("token path has no parent directory")?;
    fs::create_dir_all(dir)
        .with_context(|| format!("failed to create config directory {}", dir.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("failed to set 0700 permissions on {}", dir.display()))?;
    }

    let payload =
        Zeroizing::new(serde_json::to_vec_pretty(token).context("failed to serialize token")?);

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("token.json");
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_path = dir.join(format!(".{file_name}.tmp.{pid}.{nanos}"));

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

        file.write_all(&payload)
            .with_context(|| format!("failed to write token to {}", tmp_path.display()))?;
        file.sync_all()
            .with_context(|| format!("failed to flush {}", tmp_path.display()))?;
        drop(file);

        fs::rename(&tmp_path, path).with_context(|| {
            format!(
                "failed to atomically replace {} with {}",
                path.display(),
                tmp_path.display()
            )
        })?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

pub fn load_token() -> Result<StoredToken> {
    let path = token_file_path()?;
    load_token_from(&path)
}

pub fn load_token_from(path: &Path) -> Result<StoredToken> {
    let raw = read_bounded_regular_file(path, MAX_CONFIG_FILE_BYTES, "credentials not found")?;
    let token: StoredToken =
        serde_json::from_slice(&raw).context("stored credentials file is malformed")?;
    if token.access_token.trim().is_empty() {
        anyhow::bail!("stored access token is empty");
    }
    Ok(token)
}

pub fn remove_token() -> Result<bool> {
    let path = token_file_path()?;
    match fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err).with_context(|| format!("failed to remove {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn saves_and_loads_token_with_strict_permissions() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("weonc").join("token.json");
        let tok = StoredToken {
            access_token: "test_secret_token_1234567890".into(),
            token_type: "Bearer".into(),
            expires_in: 2_592_000,
            refresh_token: String::new(),
        };
        save_token_at(&path, &tok).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            let dir_mode = fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(file_mode, 0o600);
            assert_eq!(dir_mode, 0o700);
        }

        let loaded = load_token_from(&path).unwrap();
        assert_eq!(loaded.access_token, tok.access_token);
        assert_eq!(loaded.token_type, "Bearer");
    }

    #[test]
    fn stored_token_uses_serde_defaults_for_missing_fields() {
        let minimal = r#"{"access_token":"pat_minimal_123456"}"#;
        let parsed: StoredToken = serde_json::from_str(minimal).unwrap();
        assert_eq!(parsed.access_token, "pat_minimal_123456");
        assert_eq!(parsed.token_type, "Bearer");
        assert_eq!(parsed.expires_in, 0);
        assert_eq!(parsed.refresh_token, "");
    }

    #[test]
    fn resolve_token_prefers_override_over_stored_file_without_persisting() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("weonc").join("token.json");
        let tok = StoredToken {
            access_token: "stored_file_token".into(),
            token_type: "Bearer".into(),
            expires_in: 60,
            refresh_token: String::new(),
        };
        save_token_at(&path, &tok).unwrap();

        let from_override = resolve_token_from(
            Some("pat_override_999"),
            Some(TokenSource::EnvVar),
            Some(&path),
        )
        .unwrap();
        assert_eq!(from_override.access_token.as_str(), "pat_override_999");
        assert_eq!(from_override.source, TokenSource::EnvVar);

        // Stored file must remain untouched.
        let reloaded = load_token_from(&path).unwrap();
        assert_eq!(reloaded.access_token, "stored_file_token");

        // Fallback to stored file when override is None.
        let from_file = resolve_token_from(None, None, Some(&path)).unwrap();
        assert_eq!(from_file.access_token.as_str(), "stored_file_token");
        assert_eq!(from_file.source, TokenSource::StoredFile);

        // Empty override must fail rather than falling back silently.
        assert!(resolve_token_from(Some("   "), Some(TokenSource::CliFlag), Some(&path)).is_err());
    }

    #[test]
    fn saves_and_loads_cli_config_default_workspace() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("weonc").join("config.json");
        assert_eq!(load_cli_config_from(&path).unwrap(), CliConfig::default());

        let cfg = CliConfig {
            default_workspace_id: Some("ws-123".into()),
            default_workspace_slug: Some("acme".into()),
        };
        save_cli_config_at(&path, &cfg).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            let dir_mode = fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(file_mode, 0o600);
            assert_eq!(dir_mode, 0o700);
        }
        assert_eq!(load_cli_config_from(&path).unwrap(), cfg);
    }

    #[test]
    fn rejects_oversized_and_non_regular_config_and_token_files() {
        let tmp = tempdir().unwrap();

        let big_cfg = tmp.path().join("big_config.json");
        let big_tok = tmp.path().join("big_token.json");
        let oversized = vec![b' '; MAX_CONFIG_FILE_BYTES + 1];
        fs::write(&big_cfg, &oversized).unwrap();
        fs::write(&big_tok, &oversized).unwrap();

        let cfg_err = load_cli_config_from(&big_cfg).unwrap_err();
        assert!(cfg_err.to_string().contains("exceeds maximum allowed size"));
        let tok_err = load_token_from(&big_tok).unwrap_err();
        assert!(tok_err.to_string().contains("exceeds maximum allowed size"));

        let dir_path = tmp.path().join("dir_as_file");
        fs::create_dir_all(&dir_path).unwrap();
        assert!(
            load_cli_config_from(&dir_path)
                .unwrap_err()
                .to_string()
                .contains("non-regular file")
        );
        assert!(
            load_token_from(&dir_path)
                .unwrap_err()
                .to_string()
                .contains("non-regular file")
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let target = tmp.path().join("real.json");
            fs::write(&target, br#"{"access_token":"tok"}"#).unwrap();
            let sym_cfg = tmp.path().join("sym_config.json");
            let sym_tok = tmp.path().join("sym_token.json");
            symlink(&target, &sym_cfg).unwrap();
            symlink(&target, &sym_tok).unwrap();

            assert!(
                load_cli_config_from(&sym_cfg)
                    .unwrap_err()
                    .to_string()
                    .contains("symlinked file")
            );
            assert!(
                load_token_from(&sym_tok)
                    .unwrap_err()
                    .to_string()
                    .contains("symlinked file")
            );
        }
    }
}
