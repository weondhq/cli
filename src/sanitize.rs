use url::Url;

fn is_bidi_control(ch: char) -> bool {
    matches!(
        ch,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

fn consume_csi_sequence(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    for c in chars.by_ref() {
        if ('@'..='~').contains(&c) {
            break;
        }
    }
}

fn consume_string_sequence(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    let mut prev_esc = false;
    for c in chars.by_ref() {
        if c == '\x07' || c == '\u{009c}' || (prev_esc && c == '\\') {
            break;
        }
        prev_esc = c == '\x1b';
    }
}

/// Escapes what JSON leaves as it is but a terminal acts on: C1 control characters and bidi overrides. They only occur
/// inside strings, so the JSON keeps its meaning.
pub fn escape_json_controls(encoded: &str) -> String {
    let mut out = String::with_capacity(encoded.len());
    for ch in encoded.chars() {
        if matches!(ch, '\u{007f}'..='\u{009f}') || is_bidi_control(ch) {
            out.push_str(&format!("\\u{:04x}", ch as u32));
        } else {
            out.push(ch);
        }
    }
    out
}

#[test]
fn json_output_escapes_terminal_controls() {
    let value = serde_json::json!({ "a": "x\u{009b}31m\u{202e}y\u{7f}é", "b": "line\nnext" });
    let safe = escape_json_controls(&serde_json::to_string_pretty(&value).unwrap());
    assert!(safe.contains("x\\u009b31m\\u202ey\\u007fé"));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&safe).unwrap(),
        value
    );
}

/// The same as `sanitize_terminal_text` for text that may have several lines.
pub fn sanitize_terminal_lines(raw: &str) -> String {
    raw.lines()
        .map(sanitize_terminal_text)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Strips ANSI escape sequences, C0/C1 control characters, and Unicode bidi overrides
/// from remote text before printing it to the terminal.
pub fn sanitize_terminal_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                // CSI sequence: ESC [ ... final byte 0x40..=0x7e
                Some('[') => {
                    chars.next();
                    consume_csi_sequence(&mut chars);
                }
                // OSC (]), DCS (P), SOS (X), PM (^), APC (_): terminated by BEL or ST
                Some(']' | 'P' | 'X' | '^' | '_') => {
                    chars.next();
                    consume_string_sequence(&mut chars);
                }
                // ISO-2022 character set designation: ESC ( <final> etc.
                Some('(' | ')' | '*' | '+' | '-' | '.' | '/') => {
                    chars.next();
                    chars.next();
                }
                // Two-byte escape sequence
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
            continue;
        }

        // 8-bit C1 CSI / string control introducers
        if ch == '\u{009b}' {
            consume_csi_sequence(&mut chars);
            continue;
        }
        if matches!(
            ch,
            '\u{0090}' | '\u{0098}' | '\u{009d}' | '\u{009e}' | '\u{009f}'
        ) {
            consume_string_sequence(&mut chars);
            continue;
        }

        if ch == '\t' {
            out.push(' ');
            continue;
        }
        let code = ch as u32;
        if code < 0x20 || code == 0x7f || (0x80..=0x9f).contains(&code) || is_bidi_control(ch) {
            continue;
        }
        out.push(ch);
    }

    out
}

/// Masks an access token for safe terminal display.
pub fn mask_access_token(token: &str) -> String {
    let clean = sanitize_terminal_text(token);
    let chars: Vec<char> = clean.chars().collect();
    if chars.len() <= 16 {
        return "****".to_string();
    }
    let head: String = chars[..8].iter().collect();
    let tail: String = chars[chars.len() - 8..].iter().collect();
    format!("{head}...{tail}")
}

/// Validates that a verification URL is safe to open automatically in the user's browser.
/// Only allows HTTPS URLs (or loopback HTTP for local development) without shell metacharacters,
/// embedded credentials, or untrusted hosts outside Weond / the configured API host.
pub fn is_safe_browser_url(raw: &str, api_base: &str) -> bool {
    if raw.chars().any(|c| c.is_control() || is_bidi_control(c)) {
        return false;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().any(|c| {
            c.is_control()
                || c.is_whitespace()
                || is_bidi_control(c)
                || " \t\r\n\"'<>\\`;&|".contains(c)
        })
    {
        return false;
    }
    if let Some(after_scheme) = trimmed.split("://").nth(1) {
        let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
        if authority.contains('@') {
            return false;
        }
    }

    let Ok(parsed) = Url::parse(trimmed) else {
        return false;
    };
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    let Some(host) = parsed.host_str().map(|h| h.to_ascii_lowercase()) else {
        return false;
    };

    let is_loopback = matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1" | "[::1]");
    let api_is_loopback = Url::parse(api_base)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .is_some_and(|h| matches!(h.as_str(), "localhost" | "127.0.0.1" | "::1" | "[::1]"));

    match parsed.scheme() {
        "https" => {}
        "http" if is_loopback && api_is_loopback => return true,
        _ => return false,
    }

    if host == "weond.com" || host.ends_with(".weond.com") {
        return true;
    }

    if let Ok(api_url) = Url::parse(api_base)
        && let Some(api_host) = api_url.host_str().map(|h| h.to_ascii_lowercase())
        && host == api_host
    {
        return true;
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_ansi_and_control_chars() {
        let input = "\x1b[31mred\x1b[0m\x1b]0;evil-title\x07\r\nok\tline\x7f";
        assert_eq!(sanitize_terminal_text(input), "redok line");
    }

    #[test]
    fn masks_tokens() {
        assert_eq!(mask_access_token("short"), "****");
        assert_eq!(
            mask_access_token("12345678abcdefgh98765432"),
            "12345678...98765432"
        );
    }

    #[test]
    fn validates_browser_urls() {
        let api = "https://api.weond.com";
        assert!(is_safe_browser_url(
            "https://weond.com/cli/connect?user_code=ABCD",
            api
        ));
        assert!(is_safe_browser_url(
            "http://localhost:5173/cli/connect",
            "http://localhost:3000"
        ));
        assert!(!is_safe_browser_url(
            "http://localhost:5173/cli/connect",
            api
        ));
        assert!(!is_safe_browser_url("javascript:alert(1)", api));
        assert!(!is_safe_browser_url("https://evil.example.com/phish", api));
        assert!(!is_safe_browser_url(
            "https://user:pass@weond.com/cli/connect",
            api
        ));
        assert!(!is_safe_browser_url(
            "https://weond.com/cli/connect;whoami",
            api
        ));
        assert!(!is_safe_browser_url(
            "https://weond.com/cli/connect\u{00a0}evil",
            api
        ));
        assert!(!is_safe_browser_url(
            "https://weond.com/cli/connect\u{202e}evil",
            api
        ));
        assert!(!is_safe_browser_url("https://@weond.com/cli/connect", api));
        assert!(!is_safe_browser_url(
            "https://evilweond.com/cli/connect",
            api
        ));
        assert!(!is_safe_browser_url("", api));
    }

    #[test]
    fn strips_c1_bidi_dcs_and_incomplete_sequences() {
        // C1 CSI & C1 OSC
        assert_eq!(
            sanitize_terminal_text("\u{009b}31mhello\u{009d}0;title\u{009c} world"),
            "hello world"
        );
        // DCS / APC terminated by ST
        assert_eq!(
            sanitize_terminal_text("a\x1bPignored\x1b\\b\x1b_apc\x07c"),
            "abc"
        );
        // Bidi overrides & isolates
        assert_eq!(
            sanitize_terminal_text("safe\u{202e}evil\u{202c}\u{2066}iso\u{2069}\u{200f}text"),
            "safeevilisotext"
        );
        // Incomplete CSI / OSC / trailing ESC
        assert_eq!(sanitize_terminal_text("hi\x1b[31;2"), "hi");
        assert_eq!(sanitize_terminal_text("hi\x1b]0;unclosed"), "hi");
        assert_eq!(sanitize_terminal_text("hi\x1b"), "hi");
    }

    #[test]
    fn masks_tokens_with_control_chars_safely() {
        assert_eq!(
            mask_access_token("\x1b[31m12345678abcdefgh98765432"),
            "12345678...98765432"
        );
        assert_eq!(mask_access_token("short\x1b[31msecret"), "****");
    }
}
