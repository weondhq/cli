use crate::commands::{Context, resolve_project};
use crate::sanitize::sanitize_terminal_text;
use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};

pub const LINK_FILE_NAME: &str = ".weond.json";
pub const DOT_WEOND_DIR: &str = ".weond";
pub const DOT_WEOND_PROJECT_FILE: &str = "project.json";
const MAX_LINK_FILE_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedTarget {
    pub project_slug: String,
    pub project_id: Option<String>,
    pub workspace_id: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LinkFile {
    project_slug: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace_id: Option<String>,
}

pub fn load_linked_target() -> Result<Option<LinkedTarget>> {
    let cwd = std::env::current_dir().context("unable to determine current directory")?;
    load_linked_target_in_dir(&cwd)
}

/// Loads the link the user wrote most recently.
///
/// `wec create` writes `.weond/project.json` and `wec link` writes `.weond.json`.
/// When both exist, the newer file is the effective link. An empty slug falls through
/// to the other file; invalid JSON does not.
pub fn load_linked_target_in_dir(dir: &Path) -> Result<Option<LinkedTarget>> {
    let dot_weond_path = dir.join(DOT_WEOND_DIR).join(DOT_WEOND_PROJECT_FILE);
    let legacy_path = dir.join(LINK_FILE_NAME);
    let (first, second) = preferred_link_paths(&dot_weond_path, &legacy_path);
    let Some(first) = first else {
        return Ok(None);
    };
    if let Some(target) = load_linked_target_from(&first)? {
        return Ok(Some(target));
    }
    if let Some(second) = second {
        return load_linked_target_from(&second);
    }
    Ok(None)
}

pub fn load_linked_target_from(path: &Path) -> Result<Option<LinkedTarget>> {
    if !path.exists() {
        return Ok(None);
    }
    let raw = read_link_file(path)?;
    let parsed: LinkFile = serde_json::from_str(&raw)
        .with_context(|| format!("invalid JSON in {}", path.display()))?;
    let slug = parsed.project_slug.trim().to_string();
    if slug.is_empty() {
        return Ok(None);
    }
    Ok(Some(LinkedTarget {
        project_slug: slug,
        project_id: nonempty_owned(parsed.project_id),
        workspace_id: nonempty_owned(parsed.workspace_id),
    }))
}

/// The file comes with the repository, so it can be anything, also a device that never ends.
fn read_link_file(path: &Path) -> Result<String> {
    let failed = || format!("failed to read {}", path.display());
    if !fs::metadata(path).with_context(failed)?.is_file() {
        bail!("{} is not a file", path.display());
    }
    let mut raw = String::new();
    fs::File::open(path)
        .with_context(failed)?
        .take(MAX_LINK_FILE_BYTES + 1)
        .read_to_string(&mut raw)
        .with_context(failed)?;
    if raw.len() as u64 > MAX_LINK_FILE_BYTES {
        bail!("{} is too large for a link file", path.display());
    }
    Ok(raw)
}

/// Writes a link file, but never through a symlink: a repository could point it at a file outside of its folder.
fn write_link_file(path: &Path, content: &str) -> Result<()> {
    for part in [path.parent(), Some(path)].into_iter().flatten() {
        let in_repository = part == path || part.ends_with(DOT_WEOND_DIR);
        if in_repository && fs::symlink_metadata(part).is_ok_and(|m| m.file_type().is_symlink()) {
            bail!(
                "{} is a symlink; remove it to link this folder",
                part.display()
            );
        }
    }
    fs::write(path, format!("{content}\n"))
        .with_context(|| format!("failed to write {}", path.display()))
}

fn nonempty_owned(value: Option<String>) -> Option<String> {
    value
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn nonempty_ref(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Returns `(preferred, fallback)`. The preferred path is the one modified later.
fn preferred_link_paths(dot_path: &Path, legacy_path: &Path) -> (Option<PathBuf>, Option<PathBuf>) {
    match (dot_path.is_file(), legacy_path.is_file()) {
        (false, false) => (None, None),
        (true, false) => (Some(dot_path.to_path_buf()), None),
        (false, true) => (Some(legacy_path.to_path_buf()), None),
        (true, true) => {
            let dot_modified = fs::metadata(dot_path).and_then(|m| m.modified()).ok();
            let legacy_modified = fs::metadata(legacy_path).and_then(|m| m.modified()).ok();
            let legacy_is_newer = match (dot_modified, legacy_modified) {
                (Some(dot), Some(legacy)) => legacy > dot,
                (None, Some(_)) => true,
                _ => false,
            };
            if legacy_is_newer {
                (
                    Some(legacy_path.to_path_buf()),
                    Some(dot_path.to_path_buf()),
                )
            } else {
                (
                    Some(dot_path.to_path_buf()),
                    Some(legacy_path.to_path_buf()),
                )
            }
        }
    }
}

pub fn save_link_file_at(
    path: &Path,
    project_slug: &str,
    project_id: &str,
    workspace_id: Option<&str>,
) -> Result<()> {
    let link = LinkFile {
        project_slug: project_slug.to_string(),
        project_id: nonempty_ref(project_id),
        workspace_id: workspace_id.and_then(nonempty_ref),
    };
    let content = serde_json::to_string_pretty(&link)?;
    write_link_file(path, &content)
}

fn persist_link(
    dir: &Path,
    project_slug: &str,
    project_id: &str,
    workspace_id: Option<&str>,
) -> Result<()> {
    save_link_file_at(
        &dir.join(LINK_FILE_NAME),
        project_slug,
        project_id,
        workspace_id,
    )?;
    // Keep the create-time file in agreement so either reader path sees this link.
    save_dot_weond_project_in_dir(dir, project_slug, project_id, workspace_id)?;
    Ok(())
}

pub fn save_dot_weond_project_in_dir(
    dir: &Path,
    project_slug: &str,
    project_id: &str,
    workspace_id: Option<&str>,
) -> Result<PathBuf> {
    let dot_dir = dir.join(DOT_WEOND_DIR);
    fs::create_dir_all(&dot_dir)
        .with_context(|| format!("failed to create {}", dot_dir.display()))?;
    let path = dot_dir.join(DOT_WEOND_PROJECT_FILE);
    let link = LinkFile {
        project_slug: project_slug.to_string(),
        project_id: if project_id.trim().is_empty() {
            None
        } else {
            Some(project_id.to_string())
        },
        workspace_id: workspace_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
    };
    let content = serde_json::to_string_pretty(&link)?;
    write_link_file(&path, &content)?;
    Ok(path)
}

/// Checks whether a git remote in `dir` points at `target_owner_repo` (`owner/repo`).
///
/// Linked worktrees store `.git` as a pointer. Remotes live in the common git dir
/// (`commondir`), not in the per-worktree git dir.
pub fn git_remote_matches_repo(dir: &Path, target_owner_repo: &str) -> bool {
    let target = target_owner_repo.trim().trim_matches('/');
    if target.is_empty() {
        return false;
    }
    let Some(git_dir) = resolve_git_dir(dir) else {
        return false;
    };
    for config_path in git_config_candidates(&git_dir) {
        if config_contains_github_remote(&config_path, target) {
            return true;
        }
    }
    false
}

fn resolve_git_dir(dir: &Path) -> Option<PathBuf> {
    let dot_git = dir.join(".git");
    if dot_git.is_dir() {
        return Some(dot_git);
    }
    if !dot_git.is_file() {
        return None;
    }
    let ptr = fs::read_to_string(&dot_git).ok()?;
    let gitdir_raw = ptr
        .lines()
        .find_map(|l| l.trim().strip_prefix("gitdir:"))
        .map(str::trim)?;
    if gitdir_raw.is_empty() {
        return None;
    }
    let resolved = Path::new(gitdir_raw);
    if resolved.is_absolute() {
        Some(resolved.to_path_buf())
    } else {
        Some(dir.join(resolved))
    }
}

fn git_config_candidates(git_dir: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(common) = read_common_git_dir(git_dir) {
        paths.push(common.join("config"));
    }
    paths.push(git_dir.join("config"));
    paths
}

fn read_common_git_dir(git_dir: &Path) -> Option<PathBuf> {
    let raw = fs::read_to_string(git_dir.join("commondir")).ok()?;
    let rel = raw.trim();
    if rel.is_empty() {
        return None;
    }
    let resolved = Path::new(rel);
    if resolved.is_absolute() {
        Some(resolved.to_path_buf())
    } else {
        Some(git_dir.join(resolved))
    }
}

fn config_contains_github_remote(config_path: &Path, target: &str) -> bool {
    let Ok(raw_cfg) = fs::read_to_string(config_path) else {
        return false;
    };
    for line in raw_cfg.lines() {
        let trimmed = line.trim();
        let Some((key, val)) = trimmed.split_once('=') else {
            continue;
        };
        if !key.trim().eq_ignore_ascii_case("url") {
            continue;
        }
        let url_val = val.trim().trim_matches('"').trim_matches('\'');
        if let Some(extracted) = extract_github_owner_repo(url_val)
            && extracted.eq_ignore_ascii_case(target)
        {
            return true;
        }
    }
    false
}

pub fn extract_github_owner_repo(raw_url: &str) -> Option<String> {
    let s = raw_url.trim().trim_end_matches('/');
    let rest = if let Some((left, right)) = s.split_once(':')
        && !s.contains("://")
    {
        let host = left.rsplit_once('@').map(|(_, h)| h).unwrap_or(left);
        if !host.eq_ignore_ascii_case("github.com") {
            return None;
        }
        right.to_string()
    } else {
        let candidate = if s.contains("://") {
            s.to_string()
        } else {
            format!("https://{s}")
        };
        let parsed = url::Url::parse(&candidate).ok()?;
        let host = parsed.host_str()?;
        if !host.eq_ignore_ascii_case("github.com") {
            return None;
        }
        parsed.path().to_string()
    };
    let clean = rest
        .trim_matches('/')
        .strip_suffix(".git")
        .unwrap_or(rest.trim_matches('/'))
        .trim_matches('/');
    let mut parts = clean.split('/');
    let owner = parts.next()?.trim();
    let repo = parts.next()?.trim();
    if parts.next().is_some() || owner.is_empty() || repo.is_empty() {
        return None;
    }
    Some(format!("{owner}/{repo}"))
}

pub fn run(ctx: &Context, slug: &str) -> Result<()> {
    let clean_slug = slug.trim();
    if clean_slug.is_empty() {
        bail!("project slug cannot be empty");
    }

    let auth = ctx.resolve_auth()?;
    let project = resolve_project(ctx, auth.access_token.as_str(), Some(clean_slug))?;

    let cwd = std::env::current_dir().context("unable to determine current directory")?;
    let workspace_id = project.workspace_id.trim();
    let workspace_id = (!workspace_id.is_empty()).then_some(workspace_id);
    persist_link(&cwd, &project.slug, &project.id, workspace_id)?;

    if ctx.json {
        return ctx.print_json(&serde_json::json!({
            "linked": true,
            "projectSlug": project.slug,
            "projectId": project.id,
            "file": LINK_FILE_NAME,
        }));
    }

    println!(
        "Linked directory to project '{}' ({}) in {}",
        sanitize_terminal_text(&project.slug),
        sanitize_terminal_text(&project.name),
        LINK_FILE_NAME
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn saves_and_loads_link_file() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join(LINK_FILE_NAME);
        assert!(load_linked_target_from(&path).unwrap().is_none());

        save_link_file_at(&path, "my-app", "proj-123", Some("ws-9")).unwrap();
        let loaded = load_linked_target_from(&path).unwrap().unwrap();
        assert_eq!(loaded.project_slug, "my-app");
        assert_eq!(loaded.project_id.as_deref(), Some("proj-123"));
        assert_eq!(loaded.workspace_id.as_deref(), Some("ws-9"));

        let dot_path =
            save_dot_weond_project_in_dir(tmp.path(), "dot-app", "proj-456", Some("ws-1")).unwrap();
        assert_eq!(dot_path, tmp.path().join(".weond").join("project.json"));
        let chosen = load_linked_target_in_dir(tmp.path()).unwrap().unwrap();
        assert_eq!(chosen.project_slug, "dot-app");
        assert_eq!(chosen.project_id.as_deref(), Some("proj-456"));
        assert_eq!(chosen.workspace_id.as_deref(), Some("ws-1"));
    }

    #[cfg(unix)]
    #[test]
    fn a_repository_cannot_point_the_link_elsewhere() {
        use std::os::unix::fs::symlink;
        let tmp = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let precious = outside.path().join("precious");
        fs::write(&precious, "keep").unwrap();
        let path = tmp.path().join(LINK_FILE_NAME);
        symlink(&precious, &path).unwrap();
        assert!(save_link_file_at(&path, "my-app", "", None).is_err());
        symlink(outside.path(), tmp.path().join(DOT_WEOND_DIR)).unwrap();
        assert!(save_dot_weond_project_in_dir(tmp.path(), "my-app", "", None).is_err());
        assert_eq!(fs::read_to_string(&precious).unwrap(), "keep");
        assert!(!outside.path().join(DOT_WEOND_PROJECT_FILE).exists());

        fs::remove_file(&path).unwrap();
        symlink("/dev/zero", &path).unwrap();
        assert!(load_linked_target_from(&path).is_err());
        fs::remove_file(&path).unwrap();
        fs::write(&path, " ".repeat(70_000)).unwrap();
        assert!(load_linked_target_from(&path).is_err());
    }

    #[test]
    fn newer_legacy_link_overrides_older_dot_weond_project() {
        let tmp = tempdir().unwrap();
        save_dot_weond_project_in_dir(tmp.path(), "old-app", "proj-old", Some("ws-1")).unwrap();
        let legacy = tmp.path().join(LINK_FILE_NAME);
        save_link_file_at(&legacy, "new-app", "proj-new", Some("ws-2")).unwrap();
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
        fs::File::options()
            .write(true)
            .open(&legacy)
            .unwrap()
            .set_modified(later)
            .unwrap();

        let chosen = load_linked_target_in_dir(tmp.path()).unwrap().unwrap();
        assert_eq!(chosen.project_slug, "new-app");
        assert_eq!(chosen.project_id.as_deref(), Some("proj-new"));
        assert_eq!(chosen.workspace_id.as_deref(), Some("ws-2"));
    }

    #[test]
    fn detects_matching_git_remote_urls() {
        let tmp = tempdir().unwrap();
        let git_dir = tmp.path().join(".git");
        fs::create_dir_all(&git_dir).unwrap();
        fs::write(
            git_dir.join("config"),
            "[remote \"origin\"]\n\turl = git@github.com:WeondHQ/My-App.git\n",
        )
        .unwrap();

        assert!(git_remote_matches_repo(tmp.path(), "weondhq/my-app"));
        assert!(!git_remote_matches_repo(tmp.path(), "weondhq/other-app"));
        assert_eq!(
            extract_github_owner_repo("https://github.com/acme/web.git").as_deref(),
            Some("acme/web")
        );
        assert_eq!(
            extract_github_owner_repo("ssh://git@github.com/acme/api").as_deref(),
            Some("acme/api")
        );
    }

    #[test]
    fn matches_remote_from_linked_worktree_common_git_dir() {
        let tmp = tempdir().unwrap();
        let common = tmp.path().join("repo").join(".git");
        let worktree_git = common.join("worktrees").join("feature");
        fs::create_dir_all(&worktree_git).unwrap();
        fs::write(
            common.join("config"),
            "[remote \"origin\"]\n\turl = https://github.com/WeondHQ/rocket-app.git\n",
        )
        .unwrap();
        fs::write(worktree_git.join("commondir"), "../..\n").unwrap();
        fs::write(
            worktree_git.join("config"),
            "[core]\n\trepositoryformatversion = 0\n",
        )
        .unwrap();

        let work = tmp.path().join("feature");
        fs::create_dir_all(&work).unwrap();
        fs::write(
            work.join(".git"),
            format!("gitdir: {}\n", worktree_git.display()),
        )
        .unwrap();

        assert!(git_remote_matches_repo(&work, "weondhq/rocket-app"));
        assert!(!git_remote_matches_repo(&work, "weondhq/other-app"));
    }
}
