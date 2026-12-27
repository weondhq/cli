use crate::commands::Context;
use crate::ui::{Tone, paint};
use anyhow::{Result, bail};
use serde_json::{Value, json};

const CLIENTS: &[(&str, &str)] = &[
    ("claude", "Claude Code"),
    ("codex", "Codex"),
    ("cursor", "Cursor"),
    ("gemini", "Gemini CLI"),
    ("vscode", "VS Code"),
    ("windsurf", "Windsurf"),
    ("json", "Claude Desktop and any other client"),
];

fn server() -> Value {
    json!({ "command": "npx", "args": ["-y", "@weond/mcp-server@latest"] })
}

/// Where the setup goes, and the setup.
fn setup(client: &str) -> Option<(&'static str, String)> {
    let in_file = |key: &str| {
        serde_json::to_string_pretty(&json!({ key: { "weond": server() } })).unwrap_or_default()
    };
    Some(match client {
        "claude" => (
            "Run this command",
            "claude mcp add weond -- npx -y @weond/mcp-server@latest".into(),
        ),
        "codex" => (
            "Run this command",
            "codex mcp add weond -- npx -y @weond/mcp-server@latest".into(),
        ),
        "gemini" => ("Add this to ~/.gemini/settings.json", in_file("mcpServers")),
        "cursor" => ("Add this to ~/.cursor/mcp.json", in_file("mcpServers")),
        "vscode" => ("Add this to .vscode/mcp.json", in_file("servers")),
        "windsurf" => (
            "Add this to ~/.codeium/windsurf/mcp_config.json",
            in_file("mcpServers"),
        ),
        "json" => (
            "Add this to the MCP settings of your client",
            in_file("mcpServers"),
        ),
        _ => return None,
    })
}

pub fn run_mcp(ctx: &Context, client: Option<&str>) -> Result<()> {
    let wanted = client.map(|c| c.trim().to_ascii_lowercase());
    if let Some(wanted) = &wanted
        && setup(wanted).is_none()
    {
        let names: Vec<&str> = CLIENTS.iter().map(|(id, _)| *id).collect();
        bail!("unknown client; choose one of {}", names.join(", "));
    }
    let shown = CLIENTS
        .iter()
        .filter(|(id, _)| wanted.as_deref().is_none_or(|w| w == *id));
    if ctx.json {
        let all: Vec<Value> = shown
            .filter_map(|(id, name)| {
                let (how, text) = setup(id)?;
                Some(json!({ "client": id, "name": name, "instruction": how, "setup": text }))
            })
            .collect();
        return ctx.print_json(&json!({ "server": server(), "clients": all }));
    }
    for (id, name) in shown {
        if let Some((how, text)) = setup(id) {
            println!("{}  {}", paint(Tone::Strong, name), paint(Tone::Dim, how));
            for line in text.lines() {
                println!("  {line}");
            }
            println!();
        }
    }
    println!("The MCP server uses the account you signed in to with 'wec connect'.");
    println!(
        "Agents without MCP can use the CLI: 'wec commands --json' lists everything it can do."
    );
    Ok(())
}
