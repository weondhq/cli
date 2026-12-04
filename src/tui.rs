use crate::sanitize::sanitize_terminal_text;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::io::{self, BufRead, Write};

pub const VISIBLE_ROWS: usize = 10;

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GitHubRepoChoice {
    #[serde(default)]
    pub id: i64,
    pub full_name: String,
    #[serde(default)]
    pub private: bool,
    #[serde(default = "default_branch_name")]
    pub default_branch: String,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
}

fn default_branch_name() -> String {
    "main".to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickerKey {
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    Enter,
    Backspace,
    ClearLine,
    Char(char),
    Cancel,
    Ignore,
}

#[derive(Debug, Clone)]
pub struct RepoPickerState {
    pub query: String,
    pub cursor: usize,
    pub scroll_offset: usize,
}

impl RepoPickerState {
    pub fn new() -> Self {
        Self {
            query: String::new(),
            cursor: 0,
            scroll_offset: 0,
        }
    }

    pub fn filtered_indices(&self, repos: &[GitHubRepoChoice]) -> Vec<usize> {
        let q = self.query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return (0..repos.len()).collect();
        }
        let terms: Vec<&str> = q.split_whitespace().collect();
        repos
            .iter()
            .enumerate()
            .filter(|(_, r)| {
                let name = r.full_name.to_ascii_lowercase();
                let lang = r
                    .language
                    .as_deref()
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                let desc = r
                    .description
                    .as_deref()
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                terms
                    .iter()
                    .all(|t| name.contains(t) || lang.contains(t) || desc.contains(t))
            })
            .map(|(i, _)| i)
            .collect()
    }

    pub fn sync_bounds(&mut self, filtered_len: usize) {
        if filtered_len == 0 {
            self.cursor = 0;
            self.scroll_offset = 0;
            return;
        }
        if self.cursor >= filtered_len {
            self.cursor = filtered_len - 1;
        }
        if self.cursor < self.scroll_offset {
            self.scroll_offset = self.cursor;
        } else if self.cursor >= self.scroll_offset + VISIBLE_ROWS {
            self.scroll_offset = self.cursor + 1 - VISIBLE_ROWS;
        }
        let max_offset = filtered_len.saturating_sub(VISIBLE_ROWS);
        if self.scroll_offset > max_offset {
            self.scroll_offset = max_offset;
        }
    }

    /// Applies a single input key and returns `Ok(Some(repo_idx))` when Enter selects a repo.
    pub fn apply_key(
        &mut self,
        key: PickerKey,
        repos: &[GitHubRepoChoice],
    ) -> Result<Option<usize>> {
        let mut filtered = self.filtered_indices(repos);
        self.sync_bounds(filtered.len());

        match key {
            PickerKey::Cancel => bail!("project creation cancelled"),
            PickerKey::Up => {
                if !filtered.is_empty() {
                    if self.cursor == 0 {
                        self.cursor = filtered.len() - 1;
                    } else {
                        self.cursor -= 1;
                    }
                    self.sync_bounds(filtered.len());
                }
            }
            PickerKey::Down => {
                if !filtered.is_empty() {
                    self.cursor = (self.cursor + 1) % filtered.len();
                    self.sync_bounds(filtered.len());
                }
            }
            PickerKey::PageUp => {
                if !filtered.is_empty() {
                    self.cursor = self.cursor.saturating_sub(VISIBLE_ROWS);
                    self.sync_bounds(filtered.len());
                }
            }
            PickerKey::PageDown => {
                if !filtered.is_empty() {
                    self.cursor = (self.cursor + VISIBLE_ROWS).min(filtered.len() - 1);
                    self.sync_bounds(filtered.len());
                }
            }
            PickerKey::Home => {
                self.cursor = 0;
                self.sync_bounds(filtered.len());
            }
            PickerKey::End => {
                if !filtered.is_empty() {
                    self.cursor = filtered.len() - 1;
                    self.sync_bounds(filtered.len());
                }
            }
            PickerKey::Char(ch) => {
                if !ch.is_control() && self.query.len() < 120 {
                    self.query.push(ch);
                    self.cursor = 0;
                    self.scroll_offset = 0;
                    filtered = self.filtered_indices(repos);
                    self.sync_bounds(filtered.len());
                }
            }
            PickerKey::Backspace => {
                self.query.pop();
                filtered = self.filtered_indices(repos);
                self.sync_bounds(filtered.len());
            }
            PickerKey::ClearLine => {
                self.query.clear();
                self.cursor = 0;
                self.scroll_offset = 0;
                filtered = self.filtered_indices(repos);
                self.sync_bounds(filtered.len());
            }
            PickerKey::Enter => {
                if let Some(&repo_idx) = filtered.get(self.cursor) {
                    return Ok(Some(repo_idx));
                }
            }
            PickerKey::Ignore => {}
        }

        Ok(None)
    }
}

pub fn format_repo_row(repo: &GitHubRepoChoice, highlighted: bool) -> String {
    let full_name = sanitize_terminal_text(&repo.full_name);
    let lang = repo
        .language
        .as_deref()
        .map(sanitize_terminal_text)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "auto".to_string());
    let visibility = if repo.private { "private" } else { "public" };
    let branch = {
        let b = sanitize_terminal_text(&repo.default_branch);
        if b.trim().is_empty() {
            "main".to_string()
        } else {
            b
        }
    };

    if highlighted {
        format!(
            "\x1b[1;36m❯ {full_name}\x1b[0m  \x1b[33m[{lang}]\x1b[0m  \x1b[2m({visibility})  {branch}\x1b[0m"
        )
    } else {
        format!("  {full_name}  [{lang}]  ({visibility})  {branch}")
    }
}

/// Selects a GitHub repository interactively using a `rustix::termios` TUI on Unix TTYs,
/// falling back cleanly to line-based selection on non-Unix or non-TTY streams.
pub fn select_github_repo(repos: &[GitHubRepoChoice]) -> Result<GitHubRepoChoice> {
    if repos.is_empty() {
        bail!("no repositories available to select");
    }

    #[cfg(unix)]
    {
        if is_interactive_unix_tty() {
            return run_unix_termios_picker(repos);
        }
    }

    run_line_fallback_picker(repos)
}

#[cfg(unix)]
fn is_interactive_unix_tty() -> bool {
    let stdin = io::stdin();
    let stderr = io::stderr();
    rustix::termios::isatty(&stdin) && rustix::termios::isatty(&stderr)
}

#[cfg(unix)]
struct RawTerminalGuard {
    orig_termios: rustix::termios::Termios,
    rendered_lines: usize,
}

#[cfg(unix)]
impl RawTerminalGuard {
    fn enter() -> Result<Self> {
        use rustix::termios::{OptionalActions, SpecialCodeIndex, tcgetattr, tcsetattr};

        let stdin = io::stdin();
        let orig_termios =
            tcgetattr(&stdin).context("failed to read terminal attributes via termios")?;
        let mut raw = orig_termios.clone();
        raw.make_raw();
        raw.special_codes[SpecialCodeIndex::VMIN] = 1;
        raw.special_codes[SpecialCodeIndex::VTIME] = 0;

        tcsetattr(&stdin, OptionalActions::Flush, &raw)
            .context("failed to enable raw terminal mode")?;

        let mut stderr = io::stderr().lock();
        let _ = write!(stderr, "\x1b[?25l");
        let _ = stderr.flush();

        Ok(Self {
            orig_termios,
            rendered_lines: 0,
        })
    }

    fn clear_rendered_block(&mut self, out: &mut dyn Write) {
        if self.rendered_lines > 0 {
            for i in 0..self.rendered_lines {
                let _ = write!(out, "\r\x1b[2K");
                if i + 1 < self.rendered_lines {
                    let _ = write!(out, "\x1b[1A");
                }
            }
            let _ = write!(out, "\r");
            self.rendered_lines = 0;
        }
    }
}

#[cfg(unix)]
impl Drop for RawTerminalGuard {
    fn drop(&mut self) {
        use rustix::termios::{OptionalActions, tcsetattr};

        let mut stderr = io::stderr();
        self.clear_rendered_block(&mut stderr);
        let _ = write!(stderr, "\x1b[?25h");
        let _ = stderr.flush();

        let stdin = io::stdin();
        let _ = tcsetattr(&stdin, OptionalActions::Now, &self.orig_termios);
    }
}

#[cfg(unix)]
fn read_next_key(orig_base: &rustix::termios::Termios) -> Result<PickerKey> {
    use io::Read;
    use rustix::termios::{OptionalActions, SpecialCodeIndex, tcsetattr};

    let mut stdin = io::stdin();
    let mut first = [0u8; 1];
    let n = stdin
        .read(&mut first)
        .context("failed to read from terminal")?;
    if n == 0 {
        return Ok(PickerKey::Cancel);
    }

    match first[0] {
        0x03 | 0x04 => Ok(PickerKey::Cancel), // Ctrl+C, Ctrl+D
        b'\r' | b'\n' => Ok(PickerKey::Enter),
        0x7f | 0x08 => Ok(PickerKey::Backspace),
        0x10 => Ok(PickerKey::Up),        // Ctrl+P
        0x0e => Ok(PickerKey::Down),      // Ctrl+N
        0x15 => Ok(PickerKey::ClearLine), // Ctrl+U
        0x1b => {
            // Temporarily set VMIN=0, VTIME=1 (100ms) to distinguish bare Esc from escape sequences.
            let mut timed = orig_base.clone();
            timed.make_raw();
            timed.special_codes[SpecialCodeIndex::VMIN] = 0;
            timed.special_codes[SpecialCodeIndex::VTIME] = 1;
            let _ = tcsetattr(&stdin, OptionalActions::Now, &timed);

            let mut seq = [0u8; 4];
            let seq_len = stdin.read(&mut seq).unwrap_or(0);

            let mut blocking = orig_base.clone();
            blocking.make_raw();
            blocking.special_codes[SpecialCodeIndex::VMIN] = 1;
            blocking.special_codes[SpecialCodeIndex::VTIME] = 0;
            let _ = tcsetattr(&stdin, OptionalActions::Now, &blocking);

            if seq_len == 0 {
                return Ok(PickerKey::Cancel);
            }
            match &seq[..seq_len] {
                [b'[', b'A', ..] | [b'O', b'A', ..] => Ok(PickerKey::Up),
                [b'[', b'B', ..] | [b'O', b'B', ..] => Ok(PickerKey::Down),
                [b'[', b'H', ..] | [b'O', b'H', ..] | [b'[', b'1', b'~', ..] => Ok(PickerKey::Home),
                [b'[', b'F', ..] | [b'O', b'F', ..] | [b'[', b'4', b'~', ..] => Ok(PickerKey::End),
                [b'[', b'5', b'~', ..] => Ok(PickerKey::PageUp),
                [b'[', b'6', b'~', ..] => Ok(PickerKey::PageDown),
                _ => Ok(PickerKey::Ignore),
            }
        }
        b if b < 0x80 => Ok(PickerKey::Char(b as char)),
        b => {
            // Multi-byte UTF-8 character
            let width = if b & 0b1110_0000 == 0b1100_0000 {
                2
            } else if b & 0b1111_0000 == 0b1110_0000 {
                3
            } else if b & 0b1111_1000 == 0b1111_0000 {
                4
            } else {
                1
            };
            let mut utf8_buf = [0u8; 4];
            utf8_buf[0] = b;
            if width > 1
                && stdin.read_exact(&mut utf8_buf[1..width]).is_ok()
                && let Ok(s) = std::str::from_utf8(&utf8_buf[..width])
                && let Some(ch) = s.chars().next()
            {
                return Ok(PickerKey::Char(ch));
            }
            Ok(PickerKey::Ignore)
        }
    }
}

#[cfg(unix)]
fn render_picker(
    guard: &mut RawTerminalGuard,
    state: &RepoPickerState,
    repos: &[GitHubRepoChoice],
) -> Result<()> {
    let mut stderr = io::stderr().lock();
    guard.clear_rendered_block(&mut stderr);

    let filtered = state.filtered_indices(repos);
    let mut lines: Vec<String> = Vec::with_capacity(VISIBLE_ROWS + 3);

    let query_display = if state.query.is_empty() {
        "\x1b[2mtype to filter...\x1b[0m".to_string()
    } else {
        sanitize_terminal_text(&state.query)
    };
    lines.push(format!(
        "\x1b[1;32m?\x1b[0m \x1b[1mSelect a GitHub repository\x1b[0m \x1b[2m(↑/↓ move, Enter select, Esc cancel)\x1b[0m: {query_display}"
    ));

    if filtered.is_empty() {
        lines.push("  \x1b[33mNo repositories match your filter.\x1b[0m".to_string());
    } else {
        let end = (state.scroll_offset + VISIBLE_ROWS).min(filtered.len());
        for (vis_idx, &repo_idx) in filtered[state.scroll_offset..end].iter().enumerate() {
            let actual_idx = state.scroll_offset + vis_idx;
            lines.push(format_repo_row(
                &repos[repo_idx],
                actual_idx == state.cursor,
            ));
        }
        lines.push(format!(
            "  \x1b[2mShowing {}-{} of {} repositories\x1b[0m",
            state.scroll_offset + 1,
            end,
            filtered.len()
        ));
    }

    for (idx, line) in lines.iter().enumerate() {
        if idx + 1 < lines.len() {
            write!(stderr, "{line}\r\n")?;
        } else {
            write!(stderr, "{line}")?;
        }
    }
    stderr.flush()?;
    guard.rendered_lines = lines.len();
    Ok(())
}

#[cfg(unix)]
fn run_unix_termios_picker(repos: &[GitHubRepoChoice]) -> Result<GitHubRepoChoice> {
    let mut guard = RawTerminalGuard::enter()?;
    let orig_snapshot = guard.orig_termios.clone();
    let mut state = RepoPickerState::new();
    state.sync_bounds(repos.len());

    loop {
        render_picker(&mut guard, &state, repos)?;
        let key = read_next_key(&orig_snapshot)?;
        if let Some(chosen_idx) = state.apply_key(key, repos)? {
            let chosen = repos[chosen_idx].clone();
            drop(guard);
            eprintln!(
                "✔ Selected repository: {}",
                sanitize_terminal_text(&chosen.full_name)
            );
            return Ok(chosen);
        }
    }
}

fn run_line_fallback_picker(repos: &[GitHubRepoChoice]) -> Result<GitHubRepoChoice> {
    eprintln!("Connected GitHub repositories:");
    let preview_count = repos.len().min(VISIBLE_ROWS);
    for (idx, repo) in repos.iter().take(preview_count).enumerate() {
        let lang = repo
            .language
            .as_deref()
            .map(sanitize_terminal_text)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "auto".to_string());
        let vis = if repo.private { "private" } else { "public" };
        eprintln!(
            "  [{:>2}] {}  [{}]  ({})  {}",
            idx + 1,
            sanitize_terminal_text(&repo.full_name),
            lang,
            vis,
            sanitize_terminal_text(&repo.default_branch)
        );
    }
    if repos.len() > preview_count {
        eprintln!(
            "  ... and {} more repositories",
            repos.len() - preview_count
        );
    }
    eprint!(
        "Enter repository number (1-{}) or owner/repo: ",
        repos.len()
    );
    let _ = io::stderr().flush();

    let mut line = String::new();
    let bytes = io::stdin()
        .lock()
        .read_line(&mut line)
        .context("failed to read repository selection from stdin")?;
    if bytes == 0 {
        bail!("no repository selected; pass --repo <owner/name> in non-interactive environments");
    }
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(repos[0].clone());
    }
    if let Ok(num) = trimmed.parse::<usize>() {
        if (1..=repos.len()).contains(&num) {
            return Ok(repos[num - 1].clone());
        }
        bail!("selection {num} is out of range (1..={})", repos.len());
    }
    if let Some(exact) = repos
        .iter()
        .find(|r| r.full_name.eq_ignore_ascii_case(trimmed))
    {
        return Ok(exact.clone());
    }
    let q = trimmed.to_ascii_lowercase();
    if let Some(partial) = repos
        .iter()
        .find(|r| r.full_name.to_ascii_lowercase().contains(&q))
    {
        return Ok(partial.clone());
    }
    bail!(
        "repository '{}' not found in your connected GitHub repositories",
        sanitize_terminal_text(trimmed)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_repos(count: usize) -> Vec<GitHubRepoChoice> {
        (0..count)
            .map(|i| GitHubRepoChoice {
                id: i as i64 + 1,
                full_name: format!("acme/service-{i:02}"),
                private: i % 2 == 0,
                default_branch: "main".to_string(),
                language: Some(if i % 3 == 0 {
                    "Rust".to_string()
                } else {
                    "TypeScript".to_string()
                }),
                description: Some(format!("Service number {i}")),
            })
            .collect()
    }

    #[test]
    fn picker_state_filters_scrolls_and_selects_cleanly() {
        let repos = sample_repos(25);
        let mut state = RepoPickerState::new();

        // Navigate down past VISIBLE_ROWS (10) and verify viewport scrolls
        for _ in 0..12 {
            assert_eq!(state.apply_key(PickerKey::Down, &repos).unwrap(), None);
        }
        assert_eq!(state.cursor, 12);
        assert_eq!(state.scroll_offset, 3);

        // PageUp brings cursor back up
        assert_eq!(state.apply_key(PickerKey::PageUp, &repos).unwrap(), None);
        assert_eq!(state.cursor, 2);
        assert_eq!(state.scroll_offset, 2);

        // Type-to-filter narrows results in real time
        for ch in "rust".chars() {
            state.apply_key(PickerKey::Char(ch), &repos).unwrap();
        }
        let filtered = state.filtered_indices(&repos);
        assert_eq!(filtered.len(), 9); // 0, 3, 6, 9, 12, 15, 18, 21, 24
        assert_eq!(state.cursor, 0);

        // Move down once (index 3) and press Enter
        state.apply_key(PickerKey::Down, &repos).unwrap();
        let selected_idx = state.apply_key(PickerKey::Enter, &repos).unwrap();
        assert_eq!(selected_idx, Some(3));
        assert_eq!(repos[selected_idx.unwrap()].full_name, "acme/service-03");
    }

    #[test]
    fn picker_backspace_and_cancel_behave_deterministically() {
        let repos = sample_repos(5);
        let mut state = RepoPickerState::new();

        for ch in "zzz".chars() {
            state.apply_key(PickerKey::Char(ch), &repos).unwrap();
        }
        assert!(state.filtered_indices(&repos).is_empty());
        // Enter on empty match does not panic or select anything
        assert_eq!(state.apply_key(PickerKey::Enter, &repos).unwrap(), None);

        // Backspace x3 restores full list
        for _ in 0..3 {
            state.apply_key(PickerKey::Backspace, &repos).unwrap();
        }
        assert_eq!(state.filtered_indices(&repos).len(), 5);

        // Cancel returns clean error
        assert!(state.apply_key(PickerKey::Cancel, &repos).is_err());
    }

    #[test]
    fn format_repo_row_sanitizes_control_sequences() {
        let repo = GitHubRepoChoice {
            id: 1,
            full_name: "owner/repo\x1b[31m".to_string(),
            private: true,
            default_branch: "main".to_string(),
            language: Some("Go\x07".to_string()),
            description: None,
        };
        let row = format_repo_row(&repo, false);
        assert!(!row.contains("\x1b[31m"));
        assert!(!row.contains('\x07'));
        assert!(row.contains("owner/repo"));
        assert!(row.contains("[Go]"));
        assert!(row.contains("(private)"));
    }
}
