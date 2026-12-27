//! The command tree as a whole: start screen, machine-readable list and shell completions.

use crate::catalog::{self, Kind};
use crate::cli::Cli;
use crate::commands::Context;
use crate::ui::{Tone, color_on, paint_if};
use anyhow::Result;
use clap::builder::styling::{AnsiColor, Styles};
use clap::{Arg, ArgAction, Command, CommandFactory};
use serde_json::{Value, json};

const SECTIONS: &[(&str, &[&str])] = &[
    (
        "Start",
        &[
            "connect",
            "whoami",
            "create",
            "link",
            "dev",
            "gate",
            "open",
            "templates",
            "repos",
        ],
    ),
    (
        "Deploy",
        &[
            "deploy",
            "deployments",
            "logs",
            "rollback",
            "releases",
            "canary",
            "hooks",
        ],
    ),
    (
        "Project",
        &[
            "projects",
            "env",
            "env-groups",
            "domains",
            "certificates",
            "image",
            "settings",
            "region",
            "regions",
            "workers",
            "crons",
            "plugins",
            "traffic",
            "cache",
            "drafts",
            "firewall",
        ],
    ),
    ("Storage", &["config"]),
    (
        "Watch",
        &[
            "analytics",
            "usage",
            "alerts",
            "webhooks",
            "drains",
            "notifications",
        ],
    ),
    (
        "Workspace",
        &["workspaces", "members", "billing", "security", "tokens"],
    ),
    (
        "Tools and AI agents",
        &[
            "mcp",
            "commands",
            "api",
            "completions",
            "update",
            "disconnect",
        ],
    ),
];

pub fn command() -> Command {
    let styles = Styles::styled()
        .header(AnsiColor::Cyan.on_default().bold())
        .usage(AnsiColor::Cyan.on_default().bold())
        .literal(AnsiColor::Green.on_default())
        .placeholder(AnsiColor::White.on_default().dimmed());
    let root = catalog::extend(Cli::command())
        .styles(styles)
        .arg_required_else_help(true);
    let start = start_screen(&root, color_on());
    root.override_help(start)
}

fn start_screen(root: &Command, color: bool) -> String {
    let mut out = format!(
        "{} {}\n{}\n\n{}  wec <command> [options]\n",
        paint_if(color, Tone::Strong, "Weond CLI"),
        paint_if(color, Tone::Dim, env!("CARGO_PKG_VERSION")),
        root.get_about()
            .map(ToString::to_string)
            .unwrap_or_default(),
        paint_if(color, Tone::Accent, "Usage"),
    );
    for (title, names) in SECTIONS {
        out.push_str(&format!("\n{}\n", paint_if(color, Tone::Accent, title)));
        for name in *names {
            let about = root
                .find_subcommand(name)
                .and_then(Command::get_about)
                .map(ToString::to_string)
                .unwrap_or_default();
            let padded = format!("{name:<15}");
            out.push_str(&format!(
                "  {}{about}\n",
                paint_if(color, Tone::Good, &padded)
            ));
        }
    }
    out.push_str(&format!(
        "\n{}\n  -h, --help       Help. Also works after a command: wec config --help\n  --json           Answer as JSON\n  --token <TOKEN>  Use an access token. WEOND_TOKEN is safer\n  --api <URL>      Other API address (WEOND_API_URL)\n  -v, --verbose    Show requests\n  -V, --version    Show the version\n\nDocumentation: https://developers.weond.com/cli\n",
        paint_if(color, Tone::Accent, "Options"),
    ));
    out
}

fn describe_arg(arg: &Arg) -> Value {
    let choices: Vec<String> = arg
        .get_possible_values()
        .iter()
        .map(|v| v.get_name().to_string())
        .collect();
    let mut out = json!({
        "name": arg.get_long().map_or_else(|| arg.get_id().to_string(), |l| format!("--{l}")),
        "positional": arg.is_positional(),
        "required": arg.is_required_set(),
        "takesValue": matches!(arg.get_action(), ArgAction::Set | ArgAction::Append),
        "about": arg.get_help().map(ToString::to_string).unwrap_or_default(),
    });
    if !choices.is_empty() {
        out["choices"] = json!(choices);
    }
    out
}

fn collect(command: &Command, prefix: &str, out: &mut Vec<Value>) {
    for sub in command
        .get_subcommands()
        .filter(|c| c.get_name() != "help" && !c.is_hide_set())
    {
        let name = format!("{prefix}{}", sub.get_name());
        let runs_alone = !sub.is_subcommand_required_set();
        if !sub.has_subcommands() || (runs_alone && sub.get_positionals().next().is_some()) {
            let known = catalog::catalog().operations.iter().find(|o| o.id == name);
            let arguments: Vec<Value> = sub
                .get_arguments()
                .filter(|a| !a.is_global_set() && a.get_id() != "help")
                .map(describe_arg)
                .collect();
            let mut item = json!({
                "command": format!("wec {name}"),
                "about": sub.get_about().map(ToString::to_string).unwrap_or_default(),
                "arguments": arguments,
            });
            if let Some(op) = known {
                item["kind"] = json!(op.kind);
                item["needsConfirmation"] = json!(op.kind == Kind::Delete);
                item["accessTokens"] = json!(!op.personal);
            }
            out.push(item);
        }
        collect(sub, &format!("{name} "), out);
    }
}

pub fn list_commands(ctx: &Context) -> Result<()> {
    let mut all = Vec::new();
    collect(&command(), "", &mut all);
    if ctx.json {
        return ctx.print_json(&json!({
            "name": "wec",
            "version": env!("CARGO_PKG_VERSION"),
            "documentation": "https://developers.weond.com/cli",
            "globalOptions": ["--json", "--token", "--api", "--verbose"],
            "exitCodes": { "0": "done", "1": "failed", "2": "wrong usage", "3": "sign in needed" },
            "commands": all,
        }));
    }
    let rows: Vec<Vec<String>> = all
        .iter()
        .map(|c| {
            ["command", "about"]
                .iter()
                .map(|k| c[*k].as_str().unwrap_or_default().to_string())
                .collect()
        })
        .collect();
    crate::ui::table(&["COMMAND", "WHAT IT DOES"], &rows);
    Ok(())
}

pub fn completions(shell: clap_complete::Shell) {
    clap_complete::generate(shell, &mut command(), "wec", &mut std::io::stdout());
}

/// The command was called `weonc` before 2.0. Whoever still types the old name gets the new one next to it.
pub fn greet_old_name() {
    let Ok(current) = std::env::current_exe() else {
        return;
    };
    if current.file_stem().is_none_or(|name| name != "weonc") {
        return;
    }
    let renamed = current.with_file_name(if cfg!(windows) { "wec.exe" } else { "wec" });
    let ready = renamed.exists() || std::fs::copy(&current, &renamed).is_ok();
    if std::env::args().any(|a| a == "--json") {
        return;
    }
    if ready {
        eprintln!("weonc is now called wec. It is installed next to weonc, with the same session.");
    } else {
        eprintln!(
            "weonc is now called wec. Install it with: curl -fsSL https://weond.com/cli | sh"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_start_screen_shows_every_command_once() {
        let root = catalog::extend(Cli::command());
        let shown: Vec<&str> = SECTIONS
            .iter()
            .flat_map(|(_, n)| n.iter().copied())
            .collect();
        for command in root.get_subcommands() {
            let name = command.get_name();
            // `init` is another name for `create`.
            let expected = usize::from(name != "init");
            assert_eq!(
                shown.iter().filter(|s| **s == name).count(),
                expected,
                "{name}"
            );
        }
        for name in shown {
            assert!(
                root.find_subcommand(name).is_some(),
                "{name} does not exist"
            );
        }
    }
}
