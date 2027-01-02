//! Colors, tables and symbols. Everything falls back to plain text when the output is not a terminal, so scripts,
//! agents and `grep` see the same words without control characters.

use crate::sanitize::sanitize_terminal_text;
use serde_json::Value;
use std::io::IsTerminal;
use std::sync::OnceLock;

#[derive(Clone, Copy)]
pub enum Tone {
    Good,
    Bad,
    Wait,
    Accent,
    Dim,
    Strong,
}

fn wants_color(is_terminal: bool) -> bool {
    is_terminal
        && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
        && std::env::var("TERM").map_or(true, |t| t != "dumb")
}

pub fn color_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| wants_color(std::io::stdout().is_terminal()))
}

pub fn color_on_stderr() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| wants_color(std::io::stderr().is_terminal()))
}

pub fn paint_if(on: bool, tone: Tone, text: &str) -> String {
    if !on {
        return text.to_string();
    }
    let code = match tone {
        Tone::Good => "32",
        Tone::Bad => "31",
        Tone::Wait => "33",
        Tone::Accent => "36",
        Tone::Dim => "2",
        Tone::Strong => "1",
    };
    format!("\x1b[{code}m{text}\x1b[0m")
}

pub fn paint(tone: Tone, text: &str) -> String {
    paint_if(color_on(), tone, text)
}

pub fn success(text: &str) {
    println!("{} {text}", paint(Tone::Good, "✓"));
}

/// The tone of a word that describes a state.
fn tone_of(word: &str) -> Option<Tone> {
    match word.to_ascii_lowercase().as_str() {
        "ready" | "live" | "active" | "passed" | "verified" | "ok" | "success" | "delivered"
        | "enabled" | "yes" | "issued" | "released" => Some(Tone::Good),
        "error" | "failed" | "canceled" | "cancelled" | "expired" | "suspended" | "revoked" => {
            Some(Tone::Bad)
        }
        "building" | "queued" | "pending" | "running" | "scheduled" | "staged" | "warn"
        | "warning" => Some(Tone::Wait),
        "no" | "-" | "disabled" | "idle" => Some(Tone::Dim),
        _ => None,
    }
}

/// `deployHookId` becomes `Deploy hook ID`.
pub fn label(key: &str) -> String {
    let key = sanitize_terminal_text(key);
    let mut out = String::new();
    for (i, ch) in key.chars().enumerate() {
        if ch.is_ascii_uppercase() && i > 0 {
            out.push(' ');
        }
        out.push(ch.to_ascii_lowercase());
    }
    let words: Vec<&str> = out
        .split_whitespace()
        .map(|w| match w {
            "id" => "ID",
            "url" => "URL",
            "ip" => "IP",
            "ssl" => "SSL",
            "sha" => "SHA",
            other => other,
        })
        .collect();
    let joined = words.join(" ");
    let mut chars = joined.chars();
    chars
        .next()
        .map(|c| c.to_ascii_uppercase().to_string() + chars.as_str())
        .unwrap_or_default()
}

fn is_timestamp(text: &str) -> bool {
    let b = text.as_bytes();
    b.len() >= 20
        && b[4] == b'-'
        && b[7] == b'-'
        && b[10] == b'T'
        && b[13] == b':'
        && b[..4].iter().all(u8::is_ascii_digit)
}

/// One value on one line.
pub fn cell(value: &Value) -> String {
    match value {
        Value::Null => "-".into(),
        Value::Bool(true) => "yes".into(),
        Value::Bool(false) => "no".into(),
        Value::String(s) if s.trim().is_empty() => "-".into(),
        Value::String(s) if is_timestamp(s) => {
            let zone = if s.ends_with('Z') { " UTC" } else { "" };
            sanitize_terminal_text(&format!("{} {}{zone}", &s[..10], &s[11..16]))
        }
        Value::String(s) => {
            let first = s.lines().next().unwrap_or("");
            sanitize_terminal_text(first)
        }
        Value::Array(items) if items.iter().all(|i| !i.is_object() && !i.is_array()) => {
            if items.is_empty() {
                "-".into()
            } else {
                items.iter().map(cell).collect::<Vec<_>>().join(", ")
            }
        }
        Value::Array(items) => format!("{} entries", items.len()),
        other => sanitize_terminal_text(&other.to_string()),
    }
}

/// Items of a Live Config store arrive as JSON text with their original spacing.
fn json_text(value: &Value) -> String {
    let parsed = value
        .as_str()
        .and_then(|text| serde_json::from_str::<Value>(text).ok());
    sanitize_terminal_text(&parsed.as_ref().unwrap_or(value).to_string())
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Prints a table. The last column is not padded, and long cells are only cut on a terminal.
pub fn table<S: AsRef<str>>(headers: &[&str], rows: &[Vec<S>]) {
    indented_table(headers, rows, 0);
}

fn indented_table<S: AsRef<str>>(headers: &[&str], rows: &[Vec<S>], indent: usize) {
    let limit = if color_on() { 60 } else { usize::MAX };
    let cells: Vec<Vec<String>> = rows
        .iter()
        .map(|row| row.iter().map(|c| clip(c.as_ref(), limit)).collect())
        .collect();
    let mut widths: Vec<usize> = headers.iter().map(|h| h.chars().count()).collect();
    for row in &cells {
        for (i, c) in row.iter().enumerate().take(widths.len()) {
            widths[i] = widths[i].max(c.chars().count());
        }
    }
    let line = |row: &[String], header: bool| {
        let mut out = " ".repeat(indent);
        for (i, c) in row.iter().enumerate().take(widths.len()) {
            let last = i + 1 == widths.len();
            let pad = if last {
                0
            } else {
                widths[i] - c.chars().count() + 2
            };
            let tone = if header {
                Some(Tone::Dim)
            } else {
                tone_of(c).or((i == 0).then_some(Tone::Strong))
            };
            out.push_str(&tone.map_or_else(|| c.clone(), |t| paint(t, c)));
            out.push_str(&" ".repeat(pad));
        }
        println!("{}", out.trim_end());
    };
    line(
        &headers.iter().map(|h| h.to_string()).collect::<Vec<_>>(),
        true,
    );
    for row in &cells {
        line(row, false);
    }
}

fn table_of(items: &[Value], columns: &[String], indent: usize) {
    let picked: Vec<String> = if columns.is_empty() {
        let mut keys: Vec<String> = Vec::new();
        for item in items {
            for (k, v) in item.as_object().into_iter().flatten() {
                let flat = !v.is_object()
                    && !v
                        .as_array()
                        .is_some_and(|a| a.iter().any(|x| x.is_object() || x.is_array()));
                if flat && !keys.contains(k) {
                    keys.push(k.clone());
                }
            }
        }
        keys.sort_by_key(|k| match k.as_str() {
            "id" => 0,
            "name" | "slug" | "key" | "path" => 1,
            "status" => 2,
            _ => 3,
        });
        keys.truncate(6);
        keys
    } else {
        columns.to_vec()
    };
    let headers: Vec<String> = picked.iter().map(|k| label(k).to_uppercase()).collect();
    let rows: Vec<Vec<String>> = items
        .iter()
        .map(|item| {
            picked
                .iter()
                .map(|k| cell(item.get(k).unwrap_or(&Value::Null)))
                .collect()
        })
        .collect();
    indented_table(
        &headers.iter().map(String::as_str).collect::<Vec<_>>(),
        &rows,
        indent,
    );
}

/// `verbatim` keeps the keys as they are, for objects whose keys the user chose.
fn pairs(object: &serde_json::Map<String, Value>, indent: usize, verbatim: bool) {
    let label = |key: &str| {
        if verbatim {
            sanitize_terminal_text(key)
        } else {
            label(key)
        }
    };
    let pad = " ".repeat(indent);
    let simple: Vec<(String, String)> = object
        .iter()
        .filter(|(_, v)| {
            !v.is_object()
                && !v
                    .as_array()
                    .is_some_and(|a| a.iter().any(|x| x.is_object() || x.is_array()))
        })
        .map(|(k, v)| (label(k), if verbatim { json_text(v) } else { cell(v) }))
        .collect();
    let width = simple
        .iter()
        .map(|(k, _)| k.chars().count())
        .max()
        .unwrap_or(0);
    for (k, v) in &simple {
        let gap = " ".repeat(width - k.chars().count() + 2);
        let shown = tone_of(v).map_or_else(|| v.clone(), |t| paint(t, v));
        println!("{pad}{}{gap}{shown}", paint(Tone::Dim, k));
    }
    for (k, v) in object {
        match v {
            Value::Object(inner) if !inner.is_empty() => {
                println!("\n{pad}{}", paint(Tone::Strong, &label(k)));
                pairs(inner, indent + 2, verbatim || k == "items");
            }
            Value::Array(items) if items.iter().any(|x| x.is_object() || x.is_array()) => {
                println!("\n{pad}{}", paint(Tone::Strong, &label(k)));
                if items.iter().all(Value::is_object) {
                    table_of(items, &[], indent + 2);
                } else {
                    for item in items {
                        println!("{pad}  {}", cell(item));
                    }
                }
            }
            _ => {}
        }
    }
}

/// Shows an object whose keys the user chose, such as the items of a Live Config store.
pub fn answer_verbatim(value: &Value) {
    match value.as_object() {
        Some(object) if !object.is_empty() => pairs(object, 0, true),
        _ => answer(value, &[]),
    }
}

/// Shows any API answer in a form a person can read.
pub fn answer(value: &Value, columns: &[String]) {
    match value {
        Value::Array(items) if items.is_empty() => println!("Nothing here yet."),
        Value::Array(items) if items.iter().all(Value::is_object) => table_of(items, columns, 0),
        Value::Array(items) => {
            for item in items {
                println!("{}", cell(item));
            }
        }
        Value::Object(object) if object.is_empty() => println!("Nothing here yet."),
        Value::Object(object) if columns.iter().any(|c| object.contains_key(c)) => {
            let picked = object.iter().filter(|(k, _)| columns.contains(k));
            pairs(
                &picked.map(|(k, v)| (k.clone(), v.clone())).collect(),
                0,
                false,
            );
        }
        Value::Object(object) => pairs(object, 0, false),
        other => println!("{}", cell(other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn names_and_values_read_like_text() {
        assert_eq!(label("lastTriggeredAt"), "Last triggered at");
        assert_eq!(label("deploymentId"), "Deployment ID");
        assert_eq!(cell(&json!("2027-01-15T09:00:00Z")), "2027-01-15 09:00 UTC");
        assert_eq!(cell(&json!(["build", "edge"])), "build, edge");
        assert_eq!(cell(&json!(null)), "-");
        assert_eq!(cell(&json!("a\u{1b}[31mb")), "ab");
        assert_eq!(json_text(&json!("{\n  \"a\": [1, 2]\n}")), r#"{"a":[1,2]}"#);
    }
}
