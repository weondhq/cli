#![forbid(unsafe_code)]

mod catalog;
mod cli;
mod commands;
mod config;
mod http;
mod overview;
mod sanitize;
mod tui;
mod ui;

use anyhow::Result;
use clap::{FromArgMatches, parser::ValueSource};
use cli::{
    Cli, Command, CronsCommand, DomainsCommand, EnvCommand, EnvGroupsCommand, GateCommand,
    PluginsCommand, ProjectsCommand, RegionCommand, SettingsCommand, WorkersCommand,
    WorkspacesCommand,
};
use config::TokenSource;

/// `wec logs app | head` closes our output early. That is a normal end, not a crash.
fn exit_quietly_on_closed_pipe() {
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let message = info.payload().downcast_ref::<String>();
        if message.is_some_and(|text| text.contains("Broken pipe")) {
            std::process::exit(0);
        }
        report(info);
    }));
}

/// Exit codes: 0 done, 1 failed, 2 wrong usage, 3 sign in needed.
fn main() {
    exit_quietly_on_closed_pipe();
    overview::greet_old_name();
    if let Err(err) = run() {
        let sign_in = err.chain().any(|e| e.is::<http::SignInNeeded>());
        if std::env::args().any(|a| a == "--json") {
            let code = err.downcast_ref::<http::ApiFailure>().map_or(
                if sign_in {
                    "sign_in_required"
                } else {
                    "failed"
                },
                |f| f.code.as_str(),
            );
            let answer =
                serde_json::json!({ "error": { "code": code, "message": format!("{err:#}") } });
            eprintln!("{}", sanitize::escape_json_controls(&answer.to_string()));
        } else {
            let word = ui::paint_if(ui::color_on_stderr(), ui::Tone::Bad, "Error:");
            eprintln!(
                "{word} {}",
                sanitize::sanitize_terminal_lines(&format!("{err:#}"))
            );
        }
        std::process::exit(if sign_in { 3 } else { 1 });
    }
}

fn resolve_token_source_hint(
    matches: &clap::ArgMatches,
    warn_cli_flag: bool,
) -> Option<TokenSource> {
    match matches.value_source("token") {
        Some(ValueSource::CommandLine) => {
            if warn_cli_flag {
                eprintln!(
                    "Warning: passing --token on the command line may expose your token in the process list or shell history; prefer WEOND_TOKEN or 'wec connect --token-stdin'."
                );
            }
            Some(TokenSource::CliFlag)
        }
        Some(ValueSource::EnvVariable) => Some(TokenSource::EnvVar),
        _ => None,
    }
}

fn run() -> Result<()> {
    let matches = overview::command().get_matches();
    let text = |name: &str| matches.get_one::<String>(name).cloned();
    let ctx = commands::Context {
        api_base: http::validate_api_base_url(&text("api").unwrap_or_default())?,
        json: matches.get_flag("json"),
        verbose: matches.get_flag("verbose"),
        token_override: matches.get_one("token").cloned(),
        token_source_hint: resolve_token_source_hint(&matches, true),
    };
    if let Some((operation, own)) = catalog::find(&matches) {
        return catalog::run(&ctx, operation, own);
    }
    let args = Cli::from_arg_matches(&matches)?;

    match args.command {
        Command::Connect { token_stdin } => commands::connect::run(&ctx, token_stdin),
        Command::Whoami => commands::whoami::run(&ctx),
        Command::Create(create_args) | Command::Init(create_args) => {
            commands::create::run(&ctx, &create_args)
        }
        Command::Workspaces { command } => match command.unwrap_or(WorkspacesCommand::List) {
            WorkspacesCommand::List => commands::workspaces::run_list(&ctx),
            WorkspacesCommand::Use { target } => commands::workspaces::run_use(&ctx, &target),
        },
        Command::Projects { command } => match command {
            ProjectsCommand::List => commands::projects::run_list(&ctx),
            ProjectsCommand::Create(create_args) => commands::create::run(&ctx, &create_args),
            ProjectsCommand::Delete { project, yes } => {
                commands::projects::run_delete(&ctx, &project, yes)
            }
        },
        Command::Link { slug } => commands::link::run(&ctx, &slug),
        Command::Deploy { slug, branch, wait } => {
            commands::deploy::run(&ctx, slug.as_deref(), branch.as_deref(), wait)
        }
        Command::Rollback {
            deployment_id,
            project,
        } => commands::rollback::run(&ctx, deployment_id.as_deref(), project.as_deref()),
        Command::Dev {
            project,
            environment,
            port,
            upstream,
            command,
            no_pull,
        } => commands::dev::run(
            &ctx,
            commands::dev::DevOptions {
                project_slug: project.as_deref(),
                environment,
                port,
                upstream: upstream.as_deref(),
                command: command.as_deref(),
                no_pull,
            },
        ),
        Command::Env { command } => match command {
            EnvCommand::List { project, env } => {
                commands::env::run_list(&ctx, project.as_deref(), env)
            }
            EnvCommand::Set {
                key,
                value,
                value_stdin,
                project,
                env,
            } => commands::env::run_set(
                &ctx,
                &key,
                value.as_deref(),
                value_stdin,
                project.as_deref(),
                env,
            ),
            EnvCommand::Rm { key, project, env } => {
                commands::env::run_rm(&ctx, &key, project.as_deref(), env)
            }
            EnvCommand::Pull {
                file,
                project,
                environment,
                yes,
            } => {
                commands::env::run_pull(&ctx, file.as_deref(), project.as_deref(), environment, yes)
            }
        },
        Command::Domains { command } => match command {
            DomainsCommand::List { project } => {
                commands::domains::run_list(&ctx, project.as_deref())
            }
            DomainsCommand::Add { hostname, project } => {
                commands::domains::run_add(&ctx, &hostname, project.as_deref())
            }
            DomainsCommand::Verify { domain_id } => commands::domains::run_verify(&ctx, &domain_id),
            DomainsCommand::Update {
                domain_id,
                environment,
                branch,
                redirect_target,
                redirect_status,
            } => commands::domains::run_update(
                &ctx,
                &domain_id,
                environment.as_deref(),
                branch.as_deref(),
                redirect_target.as_deref(),
                redirect_status,
            ),
            DomainsCommand::Rm { domain_id } => commands::domains::run_rm(&ctx, &domain_id),
        },
        Command::Crons { command } => match command {
            CronsCommand::List { project } => commands::crons::run_list(&ctx, project.as_deref()),
            CronsCommand::Add {
                name,
                schedule,
                path,
                project,
                method,
                time_zone,
                retries,
                generate_secret,
            } => commands::crons::run_add(
                &ctx,
                project.as_deref(),
                &name,
                &schedule,
                &time_zone,
                &path,
                method,
                retries,
                generate_secret,
            ),
            CronsCommand::Rm { cron_id } => commands::crons::run_rm(&ctx, &cron_id),
            CronsCommand::Toggle {
                cron_id,
                enable,
                disable,
            } => {
                if !enable && !disable {
                    anyhow::bail!("specify either --enable or --disable");
                }
                let target = !disable;
                commands::crons::run_toggle(&ctx, &cron_id, target)
            }
            CronsCommand::Run { cron_id } => commands::crons::run_now(&ctx, &cron_id),
        },
        Command::Workers { command } => match command {
            WorkersCommand::List => commands::workers::run_list(&ctx),
            WorkersCommand::Status { project } => {
                commands::workers::run_status(&ctx, project.as_deref())
            }
            WorkersCommand::Enable {
                project,
                start_command,
            } => commands::workers::run_enable(&ctx, project.as_deref(), start_command.as_deref()),
            WorkersCommand::Disable { project, port } => {
                commands::workers::run_disable(&ctx, project.as_deref(), port)
            }
        },
        Command::Settings { command } => match command {
            SettingsCommand::Get { project } => {
                commands::settings::run_get(&ctx, project.as_deref())
            }
            SettingsCommand::Set {
                project,
                container_level,
                port,
                healthcheck_path,
                release_command,
                cf_mode,
                start_command,
                build_command,
                install_command,
                branch,
            } => commands::settings::run_set(
                &ctx,
                project.as_deref(),
                commands::settings::SettingsPatch {
                    container_level: container_level.as_deref(),
                    port,
                    healthcheck_path: healthcheck_path.as_deref(),
                    release_command: release_command.as_deref(),
                    cf_mode,
                    start_command: start_command.as_deref(),
                    build_command: build_command.as_deref(),
                    install_command: install_command.as_deref(),
                    branch: branch.as_deref(),
                },
            ),
        },
        Command::Region { command } => match command {
            RegionCommand::Get { project } => commands::region::run_get(&ctx, project.as_deref()),
            RegionCommand::Set { policy, project } => {
                commands::region::run_set(&ctx, project.as_deref(), policy)
            }
        },
        Command::Usage { workspace } => commands::usage::run(&ctx, workspace.as_deref()),
        Command::Analytics { project, window } => {
            commands::analytics::run(&ctx, project.as_deref(), window)
        }
        Command::EnvGroups { command } => match command {
            EnvGroupsCommand::List { workspace } => {
                commands::env_groups::run_list(&ctx, workspace.as_deref())
            }
            EnvGroupsCommand::Get { group, workspace } => {
                commands::env_groups::run_get(&ctx, &group, workspace.as_deref())
            }
            EnvGroupsCommand::Link {
                group,
                project_pos,
                project,
                workspace,
            } => commands::env_groups::run_link(
                &ctx,
                &group,
                project.as_deref().or(project_pos.as_deref()),
                workspace.as_deref(),
            ),
            EnvGroupsCommand::Unlink {
                group,
                project_pos,
                project,
                workspace,
            } => commands::env_groups::run_unlink(
                &ctx,
                &group,
                project.as_deref().or(project_pos.as_deref()),
                workspace.as_deref(),
            ),
        },
        Command::Plugins { command } => match command {
            Some(PluginsCommand::List { project, workspace }) => {
                commands::plugins::run_list(&ctx, project.as_deref(), workspace.as_deref())
            }
            None => commands::plugins::run_list(&ctx, None, None),
        },
        Command::Logs {
            target,
            follow,
            runtime,
            since,
            limit,
        } => commands::logs::run(&ctx, &target, follow, runtime, since.as_deref(), limit),
        Command::Gate {
            target,
            host,
            workspace,
            ttl,
            command,
        } => match command {
            Some(GateCommand::Open {
                target,
                host,
                workspace,
                ttl,
            }) => {
                commands::gate::run_open(&ctx, &target, host.as_deref(), workspace.as_deref(), ttl)
            }
            Some(GateCommand::List { workspace }) => {
                commands::gate::run_list(&ctx, workspace.as_deref())
            }
            Some(GateCommand::Usage { workspace }) => {
                commands::gate::run_usage(&ctx, workspace.as_deref())
            }
            Some(GateCommand::Close { gate_id }) => commands::gate::run_close(&ctx, &gate_id),
            None => match target {
                Some(t) => {
                    commands::gate::run_open(&ctx, &t, host.as_deref(), workspace.as_deref(), ttl)
                }
                None => anyhow::bail!(
                    "specify a local target (e.g. 'wec gate localhost:5173' or 'wec gate 3000') or a subcommand ('list', 'usage', 'close')"
                ),
            },
        },
        Command::Api { method, path, data } => {
            commands::api::run(&ctx, &method, &path, data.as_deref())
        }
        Command::Open { project, dashboard } => {
            commands::open::run(&ctx, project.as_deref(), dashboard)
        }
        Command::Mcp { client } => commands::agents::run_mcp(&ctx, client.as_deref()),
        Command::Commands => overview::list_commands(&ctx),
        Command::Completions { shell } => {
            overview::completions(shell);
            Ok(())
        }
        Command::Update { check, force } => commands::update::run(&ctx, check, force),
        Command::Disconnect => commands::disconnect::run(&ctx),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn resolves_token_source_hint_from_cli_and_default() {
        let cli_matches = Cli::command()
            .try_get_matches_from(["wec", "--token", "pat_123", "whoami"])
            .unwrap();
        assert_eq!(
            resolve_token_source_hint(&cli_matches, false),
            Some(TokenSource::CliFlag)
        );
        let parsed = Cli::from_arg_matches(&cli_matches).unwrap();
        assert_eq!(parsed.token.as_deref().map(String::as_str), Some("pat_123"));

        let no_tok_matches = Cli::command()
            .no_binary_name(false)
            .try_get_matches_from(["wec", "whoami"])
            .unwrap();
        if no_tok_matches.value_source("token").is_none() {
            assert_eq!(resolve_token_source_hint(&no_tok_matches, false), None);
        }
    }
}
