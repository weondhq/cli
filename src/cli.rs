use clap::{Args, Parser, Subcommand, ValueEnum};
use std::path::PathBuf;
use zeroize::Zeroizing;

fn parse_zeroizing_string(raw: &str) -> Result<Zeroizing<String>, std::convert::Infallible> {
    Ok(Zeroizing::new(raw.to_string()))
}

pub const DEFAULT_API_BASE_URL: &str = "https://api.weond.com";

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum EnvTarget {
    Production,
    Preview,
    Development,
}

impl EnvTarget {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Production => "production",
            Self::Preview => "preview",
            Self::Development => "development",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum RegionPolicy {
    Global,
    Eu,
    Us,
}

impl RegionPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Eu => "eu",
            Self::Us => "us",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum EdgeModeArg {
    Pages,
    Workers,
    Containers,
    #[value(name = "background_worker", alias = "background-worker")]
    BackgroundWorker,
}

impl EdgeModeArg {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pages => "pages",
            Self::Workers => "workers",
            Self::Containers => "containers",
            Self::BackgroundWorker => "background_worker",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CronHttpMethod {
    #[value(name = "GET", alias = "get")]
    Get,
    #[value(name = "POST", alias = "post")]
    Post,
}

impl CronHttpMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum AnalyticsWindow {
    #[value(name = "24h")]
    Hours24,
    #[value(name = "7d")]
    Days7,
    #[value(name = "30d")]
    Days30,
}

impl AnalyticsWindow {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hours24 => "24h",
            Self::Days7 => "7d",
            Self::Days30 => "30d",
        }
    }
}

#[derive(Debug, Clone, Args)]
pub struct CreateArgs {
    /// GitHub repository in owner/name format (omit to launch interactive repo picker)
    #[arg(short, long)]
    pub repo: Option<String>,

    /// Desired project name / subdomain slug (defaults to normalized repository name)
    #[arg(short, long)]
    pub name: Option<String>,

    /// Production Git branch (defaults to repository default branch)
    #[arg(short, long)]
    pub branch: Option<String>,

    /// Target workspace ID or slug (defaults to saved CLI workspace or primary workspace)
    #[arg(short, long)]
    pub workspace: Option<String>,

    /// Optional repository root directory for monorepos (defaults to ".")
    #[arg(long)]
    pub root_dir: Option<String>,

    /// Optional framework override (auto-detected via InspectRepo when omitted)
    #[arg(long)]
    pub framework: Option<String>,

    /// Execution mode override (pages, workers, containers, background_worker)
    #[arg(long = "mode", visible_alias = "cf-mode", value_enum)]
    pub mode: Option<EdgeModeArg>,

    /// Optional install command override
    #[arg(long)]
    pub install_command: Option<String>,

    /// Optional build command override
    #[arg(long)]
    pub build_command: Option<String>,

    /// Optional start command override
    #[arg(long)]
    pub start_command: Option<String>,

    /// Optional pre-deploy release command
    #[arg(long)]
    pub release_command: Option<String>,

    /// Optional build output directory override
    #[arg(long)]
    pub output_dir: Option<String>,

    /// Optional container port override (1..=65535, or 0 for background_worker)
    #[arg(long)]
    pub port: Option<u16>,

    /// Optional edge region policy (global, eu, us)
    #[arg(long, value_enum)]
    pub region: Option<RegionPolicy>,

    /// Optional container compute tier (level-spark, level-core, level-pulse)
    #[arg(long)]
    pub container_level: Option<String>,

    /// Initial environment variables in KEY=VALUE format (repeatable)
    #[arg(short = 'e', long = "env")]
    pub env: Vec<String>,

    /// Load initial environment variables from a .env-style file (KEY=VALUE per line)
    #[arg(long = "env-file")]
    pub env_file: Option<PathBuf>,

    /// Always write .weond/project.json in the current directory
    #[arg(long, default_value_t = false)]
    pub link: bool,

    /// Return immediately after dispatching the build instead of streaming live build logs
    #[arg(long, default_value_t = false)]
    pub no_wait: bool,
}

#[derive(Debug, Parser)]
#[command(
    name = "wec",
    version,
    about = "Deploy projects and run your whole Weond account from the terminal"
)]
pub struct Cli {
    /// Other API address
    #[arg(long, global = true, help_heading = "Global options", env = "WEOND_API_URL", default_value = DEFAULT_API_BASE_URL)]
    pub api: String,

    /// Access token for this command. WEOND_TOKEN is safer
    #[arg(long, global = true, help_heading = "Global options", env = "WEOND_TOKEN", hide_env_values = true, value_parser = parse_zeroizing_string)]
    pub token: Option<Zeroizing<String>>,

    /// Answer as JSON
    #[arg(
        long,
        global = true,
        help_heading = "Global options",
        default_value_t = false
    )]
    pub json: bool,

    /// Show requests
    #[arg(
        short,
        long,
        global = true,
        help_heading = "Global options",
        default_value_t = false
    )]
    pub verbose: bool,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Sign in with your browser, or with an access token
    Connect {
        /// Read Personal Access Token from standard input and save after validation
        #[arg(long, default_value_t = false)]
        token_stdin: bool,
    },

    /// Show the account you are signed in with
    Whoami,

    /// Pick a repository and deploy it as a new project
    Create(CreateArgs),

    /// The same as 'wec create'
    Init(CreateArgs),

    /// Create, switch and manage workspaces
    Workspaces {
        #[command(subcommand)]
        command: Option<WorkspacesCommand>,
    },

    /// List, create, move and delete projects
    Projects {
        #[command(subcommand)]
        command: ProjectsCommand,
    },

    /// Link this folder to a project, so other commands need no --project
    Link {
        /// Project slug to link
        slug: String,
    },

    /// Deploy a project
    Deploy {
        /// Project slug to deploy (defaults to linked project in .weond/project.json)
        slug: Option<String>,

        /// Git branch to deploy (defaults to the project's production branch)
        #[arg(short, long)]
        branch: Option<String>,

        /// Show the build log and wait until the deployment is live. A failed build ends with exit code 1
        #[arg(long, default_value_t = false)]
        wait: bool,
    },

    /// Go back to an earlier deployment
    Rollback {
        /// Optional completed deployment ID to promote (omit to roll back the latest faulty deployment)
        deployment_id: Option<String>,

        /// Project slug (defaults to linked project in .weond/project.json)
        #[arg(short, long)]
        project: Option<String>,
    },

    /// Run your app locally with the variables and routes of the project
    Dev {
        /// Project slug (defaults to linked project in .weond/project.json)
        #[arg(short, long)]
        project: Option<String>,

        /// Target environment for pulled variables (development, preview, production)
        #[arg(
            short = 'e',
            long = "environment",
            visible_alias = "env",
            value_enum,
            default_value_t = EnvTarget::Development
        )]
        environment: EnvTarget,

        /// Local loopback port to listen on (1..=65535)
        #[arg(long, default_value_t = 3000, value_parser = clap::value_parser!(u16).range(1..=65535))]
        port: u16,

        /// Existing local loopback upstream server to proxy to (e.g. 127.0.0.1:5173)
        #[arg(long, conflicts_with = "command")]
        upstream: Option<String>,

        /// Child command to launch on an ephemeral loopback port with injected env vars
        #[arg(long, conflicts_with = "upstream")]
        command: Option<String>,

        /// Skip fetching remote environment variables and load .env.local only
        #[arg(long, default_value_t = false)]
        no_pull: bool,
    },

    /// Set, pull, import and restore environment variables
    Env {
        #[command(subcommand)]
        command: EnvCommand,
    },

    /// Add, verify and remove domains
    Domains {
        #[command(subcommand)]
        command: DomainsCommand,
    },

    /// Call a path of your app on a schedule
    Crons {
        #[command(subcommand)]
        command: CronsCommand,
    },

    /// Run processes in the background without a port
    Workers {
        #[command(subcommand)]
        command: WorkersCommand,
    },

    /// Build, preview, image and runtime settings
    Settings {
        #[command(subcommand)]
        command: SettingsCommand,
    },

    /// Choose where a project runs: global, eu or us
    Region {
        #[command(subcommand)]
        command: RegionCommand,
    },

    /// Show the plan, credit and what was used this month
    Usage {
        /// Workspace ID or slug (defaults to saved CLI workspace or primary workspace)
        #[arg(short, long)]
        workspace: Option<String>,
    },

    /// Show visits, speed, errors, bots and uptime
    Analytics {
        /// Project slug or ID (defaults to linked project)
        project: Option<String>,

        /// Time window for analytics aggregation (24h, 7d, 30d)
        #[arg(short, long, value_enum, default_value_t = AnalyticsWindow::Hours24)]
        window: AnalyticsWindow,
    },

    /// Share environment variables between projects
    EnvGroups {
        #[command(subcommand)]
        command: EnvGroupsCommand,
    },

    /// Connect databases and other services
    Plugins {
        #[command(subcommand)]
        command: Option<PluginsCommand>,
    },

    /// Show or follow build and runtime logs
    Logs {
        /// Deployment ID or project slug to inspect
        target: String,

        /// Stream live logs until deployment completes or interrupted
        #[arg(short, long, default_value_t = false)]
        follow: bool,

        /// Fetch runtime logs instead of build logs
        #[arg(long, default_value_t = false)]
        runtime: bool,

        /// Optional RFC3339/ISO-8601 timestamp lower bound (used with --runtime)
        #[arg(long)]
        since: Option<String>,

        /// Maximum number of initial log entries to display (1..=500)
        #[arg(short = 'n', long, default_value_t = 100, value_parser = clap::value_parser!(u16).range(1..=500))]
        limit: u16,
    },

    /// Give a local server a temporary https:// address
    #[command(args_conflicts_with_subcommands = true)]
    Gate {
        /// Local target to expose: 'localhost:5173', '127.0.0.1:3000', '[::1]:5173', 'http://localhost:5173', or just a port like '3000'
        target: Option<String>,

        /// Optional local loopback host override when target is only a port (127.0.0.1, localhost, or ::1)
        #[arg(long)]
        host: Option<String>,

        /// Target workspace ID or slug
        #[arg(short, long)]
        workspace: Option<String>,

        /// Optional lifetime in seconds (60..=10800, maximum 3 hours)
        #[arg(long, value_parser = clap::value_parser!(u64).range(60..=10800))]
        ttl: Option<u64>,

        #[command(subcommand)]
        command: Option<GateCommand>,
    },

    /// Send any request to the Weond API
    Api {
        /// HTTP method: GET, POST, PUT, PATCH or DELETE
        method: String,
        /// Path that starts with /api/ or /req
        path: String,
        /// JSON body. Use @file to read a file or - to read standard input
        #[arg(short, long)]
        data: Option<String>,
    },

    /// Open the live site of a project in the browser
    Open {
        /// Project slug (defaults to the linked project)
        project: Option<String>,
        /// Open the dashboard page of the project instead
        #[arg(long, default_value_t = false)]
        dashboard: bool,
    },

    /// Connect Claude, Cursor, Codex and other AI agents to Weond
    Mcp {
        /// claude, codex, cursor, gemini, vscode, windsurf or json
        client: Option<String>,
    },

    /// List every command. With --json for scripts and AI agents
    Commands,

    /// Print a completion script for your shell
    Completions {
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },

    /// Update wec to the latest release
    Update {
        /// Only check if a newer version is available without installing
        #[arg(long, default_value_t = false)]
        check: bool,

        /// Reinstall even if the current version is already up to date
        #[arg(long, default_value_t = false)]
        force: bool,
    },

    /// Sign out and delete the stored session
    Disconnect,
}

#[derive(Debug, Subcommand)]
pub enum GateCommand {
    /// Open a temporary authenticated HTTPS preview Gate to a local loopback target (max 3 hours)
    Open {
        /// Local target to expose: 'localhost:5173', '127.0.0.1:3000', '[::1]:5173', or a port like '3000'
        target: String,

        /// Optional local loopback host override when target is only a port (127.0.0.1, localhost, or ::1)
        #[arg(long)]
        host: Option<String>,

        /// Target workspace ID or slug
        #[arg(short, long)]
        workspace: Option<String>,

        /// Optional lifetime in seconds (60..=10800, maximum 3 hours)
        #[arg(long, value_parser = clap::value_parser!(u64).range(60..=10800))]
        ttl: Option<u64>,
    },

    /// List your active and recent Weond Gates along with monthly quota usage
    List {
        /// Optional workspace ID or slug
        #[arg(short, long)]
        workspace: Option<String>,
    },

    /// Show your monthly Weond Gate quota (max 20/month) and transfer totals
    Usage {
        /// Optional workspace ID or slug
        #[arg(short, long)]
        workspace: Option<String>,
    },

    /// Immediately close an active Weond Gate
    #[command(visible_alias = "rm")]
    Close {
        /// Gate ID to close (e.g. gate_...)
        gate_id: String,
    },
}

#[derive(Debug, Subcommand)]
#[allow(clippy::large_enum_variant)]
pub enum ProjectsCommand {
    /// List workspace projects
    List,
    /// Interactively or non-interactively create and deploy a new project
    Create(CreateArgs),
    /// Permanently delete a project
    #[command(visible_alias = "rm")]
    Delete {
        /// Project slug or ID to delete
        project: String,
        /// Skip interactive confirmation prompt
        #[arg(short, long, default_value_t = false)]
        yes: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum WorkspacesCommand {
    /// List accessible workspaces
    List,
    /// Set the default workspace in local CLI config
    Use {
        /// Workspace ID or slug
        target: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum EnvGroupsCommand {
    /// List shared environment groups in a workspace
    List {
        /// Workspace ID or slug
        #[arg(short, long)]
        workspace: Option<String>,
    },
    /// Inspect variables and linked projects for an environment group
    Get {
        /// Environment group ID or name
        group: String,
        /// Workspace ID or slug
        #[arg(short, long)]
        workspace: Option<String>,
    },
    /// Link a shared environment group to a project
    Link {
        /// Environment group ID or name
        group: String,
        /// Optional positional project slug or ID
        #[arg(conflicts_with = "project")]
        project_pos: Option<String>,
        /// Project slug or ID (defaults to linked project)
        #[arg(short, long)]
        project: Option<String>,
        /// Workspace ID or slug
        #[arg(short, long)]
        workspace: Option<String>,
    },
    /// Unlink a shared environment group from a project
    Unlink {
        /// Environment group ID or name
        group: String,
        /// Optional positional project slug or ID
        #[arg(conflicts_with = "project")]
        project_pos: Option<String>,
        /// Project slug or ID (defaults to linked project)
        #[arg(short, long)]
        project: Option<String>,
        /// Workspace ID or slug
        #[arg(short, long)]
        workspace: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum PluginsCommand {
    /// List available workspace plugins, connections, and project bindings
    List {
        /// Filter bindings by project slug or ID
        #[arg(short, long)]
        project: Option<String>,
        /// Workspace ID or slug
        #[arg(short, long)]
        workspace: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum EnvCommand {
    /// List environment variable keys for a project
    List {
        /// Project slug (defaults to linked project in .weond.json)
        #[arg(short, long)]
        project: Option<String>,
        /// Filter by target environment (production, preview, development)
        #[arg(short = 'e', long = "env", value_enum)]
        env: Option<EnvTarget>,
    },
    /// Set or update an environment variable
    Set {
        /// Environment variable key (e.g. API_URL)
        key: String,
        /// Environment variable value (omit when using --value-stdin)
        #[arg(
            required_unless_present = "value_stdin",
            conflicts_with = "value_stdin"
        )]
        value: Option<String>,
        /// Read environment variable value from standard input (avoids exposing secrets on argv)
        #[arg(long, default_value_t = false)]
        value_stdin: bool,
        /// Project slug (defaults to linked project in .weond.json)
        #[arg(short, long)]
        project: Option<String>,
        /// Target environment (production, preview, development)
        #[arg(short = 'e', long = "env", value_enum)]
        env: Option<EnvTarget>,
    },
    /// Remove an environment variable
    Rm {
        /// Environment variable key to delete
        key: String,
        /// Project slug (defaults to linked project in .weond.json)
        #[arg(short, long)]
        project: Option<String>,
        /// Target environment (production, preview, development)
        #[arg(short = 'e', long = "env", value_enum)]
        env: Option<EnvTarget>,
    },
    /// Download decrypted project environment variables to a local dotenv file
    Pull {
        /// Destination file path (defaults to .env.local)
        file: Option<PathBuf>,
        /// Project slug (defaults to linked project in .weond/project.json)
        #[arg(short, long)]
        project: Option<String>,
        /// Target environment (production, preview, development)
        #[arg(
            short = 'e',
            long = "environment",
            visible_alias = "env",
            value_enum,
            default_value_t = EnvTarget::Development
        )]
        environment: EnvTarget,
        /// Overwrite destination file if it already exists
        #[arg(short, long, default_value_t = false)]
        yes: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum DomainsCommand {
    /// List domains for a project
    List {
        /// Project slug (defaults to linked project in .weond.json)
        #[arg(short, long)]
        project: Option<String>,
    },
    /// Attach a custom domain to a project
    Add {
        /// Hostname to attach (e.g. example.com or app.example.com)
        hostname: String,
        /// Project slug (defaults to linked project in .weond.json)
        #[arg(short, long)]
        project: Option<String>,
    },
    /// Trigger DNS and TLS verification for a domain ID
    Verify {
        /// Domain ID returned by 'wec domains list' or 'wec domains add'
        domain_id: String,
    },
    /// Update domain routing, branch pinning, or redirect target
    Update {
        /// Domain ID (or alias:<projectId>)
        domain_id: String,
        /// Target deployment environment (production or preview)
        #[arg(long)]
        environment: Option<String>,
        /// Pin preview domain to a specific Git branch
        #[arg(long)]
        branch: Option<String>,
        /// Redirect target hostname (pass empty string to clear)
        #[arg(long)]
        redirect_target: Option<String>,
        /// Redirect HTTP status code (307 or 308)
        #[arg(long)]
        redirect_status: Option<u16>,
    },
    /// Remove a custom domain by ID
    Rm {
        /// Domain ID to delete
        domain_id: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum CronsCommand {
    /// List scheduled cron jobs for a project
    List {
        /// Project slug (defaults to linked project in .weond.json)
        #[arg(short, long)]
        project: Option<String>,
    },
    /// Create a new 5-field cron job
    Add {
        /// Cron job display name
        name: String,
        /// 5-field cron expression (e.g. "*/15 * * * *")
        schedule: String,
        /// HTTP path starting with "/" (e.g. "/api/cron")
        path: String,
        /// Project slug (defaults to linked project in .weond.json)
        #[arg(short, long)]
        project: Option<String>,
        /// HTTP method (GET or POST)
        #[arg(long, value_enum, default_value_t = CronHttpMethod::Get)]
        method: CronHttpMethod,
        /// Time zone of the schedule (e.g. Europe/Istanbul)
        #[arg(long, default_value = "UTC")]
        time_zone: String,
        /// Maximum retry attempts on failure (0..=5)
        #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(u8).range(0..=5))]
        retries: u8,
        /// Generate an HMAC signing secret (printed once on creation)
        #[arg(long, default_value_t = false)]
        generate_secret: bool,
    },
    /// Delete a cron job by ID
    Rm {
        /// Cron job ID to delete
        cron_id: String,
    },
    /// Enable or disable a cron job
    Toggle {
        /// Cron job ID
        cron_id: String,
        /// Enable the cron job
        #[arg(long, conflicts_with = "disable")]
        enable: bool,
        /// Disable the cron job
        #[arg(long, conflicts_with = "enable")]
        disable: bool,
    },
    /// Trigger a cron job immediately
    Run {
        /// Cron job ID to run now
        cron_id: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum WorkersCommand {
    /// List background_worker projects across your workspaces
    List,
    /// Show background worker status and runtime configuration for a project
    Status {
        /// Project slug (defaults to linked project in .weond.json)
        #[arg(short, long)]
        project: Option<String>,
    },
    /// Switch a project to portless always-on background_worker mode
    Enable {
        /// Project slug (defaults to linked project in .weond.json)
        #[arg(short, long)]
        project: Option<String>,
        /// Optional start command for the worker process
        #[arg(long)]
        start_command: Option<String>,
    },
    /// Switch a background worker back to standard HTTP containers mode
    Disable {
        /// Project slug (defaults to linked project in .weond.json)
        #[arg(short, long)]
        project: Option<String>,
        /// HTTP container port to restore (1..=65535)
        #[arg(long, default_value_t = 8080, value_parser = clap::value_parser!(u16).range(1..=65535))]
        port: u16,
    },
}

#[derive(Debug, Subcommand)]
pub enum SettingsCommand {
    /// Show current runtime, build, and edge settings for a project
    Get {
        /// Project slug (defaults to linked project in .weond/project.json)
        #[arg(short, long)]
        project: Option<String>,
    },
    /// Update project runtime, container, and build settings
    Set {
        /// Project slug (defaults to linked project in .weond/project.json)
        #[arg(short, long)]
        project: Option<String>,
        /// Container compute tier (level-spark, level-core, level-pulse)
        #[arg(long)]
        container_level: Option<String>,
        /// Listening port (1..=65535, or 0 for background_worker)
        #[arg(long)]
        port: Option<u16>,
        /// HTTP healthcheck path starting with "/"
        #[arg(long)]
        healthcheck_path: Option<String>,
        /// Pre-deploy release command (pass empty string to clear)
        #[arg(long)]
        release_command: Option<String>,
        /// Execution mode (pages, workers, containers, background_worker)
        #[arg(long, value_enum)]
        cf_mode: Option<EdgeModeArg>,
        /// Start command override (pass empty string to clear)
        #[arg(long)]
        start_command: Option<String>,
        /// Build command override (pass empty string to clear)
        #[arg(long)]
        build_command: Option<String>,
        /// Install command override (pass empty string to clear)
        #[arg(long)]
        install_command: Option<String>,
        /// Production Git branch
        #[arg(long)]
        branch: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum RegionCommand {
    /// Show current edge region policy for a project
    Get {
        /// Project slug (defaults to linked project in .weond/project.json)
        #[arg(short, long)]
        project: Option<String>,
    },
    /// Set edge region policy for a project (global, eu, us)
    Set {
        /// Target region policy
        #[arg(value_enum)]
        policy: RegionPolicy,
        /// Project slug (defaults to linked project in .weond/project.json)
        #[arg(short, long)]
        project: Option<String>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn clap_command_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn parses_global_token_json_and_connect_token_stdin() {
        let cli = Cli::try_parse_from(["wec", "--json", "--token", "pat_abc", "whoami"]).unwrap();
        assert!(cli.json);
        assert_eq!(cli.token.as_deref().map(String::as_str), Some("pat_abc"));
        assert!(matches!(cli.command, Command::Whoami));

        let connect_tok =
            Cli::try_parse_from(["wec", "connect", "--token", "pat_save_123"]).unwrap();
        assert_eq!(
            connect_tok.token.as_deref().map(String::as_str),
            Some("pat_save_123")
        );
        assert!(matches!(
            connect_tok.command,
            Command::Connect { token_stdin: false }
        ));

        let connect_stdin = Cli::try_parse_from(["wec", "connect", "--token-stdin"]).unwrap();
        assert!(matches!(
            connect_stdin.command,
            Command::Connect { token_stdin: true }
        ));
    }

    #[test]
    fn parses_new_subcommands_and_flags() {
        let dep = Cli::try_parse_from(["wec", "deploy", "my-app", "--branch", "staging"]).unwrap();
        assert!(matches!(
            dep.command,
            Command::Deploy {
                slug: Some(_),
                branch: Some(_),
                wait: false
            }
        ));

        let rt_logs = Cli::try_parse_from([
            "wec",
            "logs",
            "my-app",
            "--runtime",
            "--since",
            "2026-11-26T00:00:00Z",
            "-n",
            "50",
        ])
        .unwrap();
        assert!(matches!(
            rt_logs.command,
            Command::Logs {
                runtime: true,
                limit: 50,
                ..
            }
        ));

        assert!(Cli::try_parse_from(["wec", "crons", "list", "-p", "my-app"]).is_ok());
        assert!(
            Cli::try_parse_from(["wec", "crons", "add", "nightly", "0 0 * * *", "/api/cron"])
                .is_ok()
        );
        assert!(Cli::try_parse_from(["wec", "domains", "rm", "dom-1"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "wec",
                "domains",
                "update",
                "dom-1",
                "--redirect-status",
                "308"
            ])
            .is_ok()
        );
        assert!(Cli::try_parse_from(["wec", "workers", "status", "-p", "my-worker"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "wec",
                "settings",
                "set",
                "-p",
                "my-app",
                "--container-level",
                "level-core",
                "--release-command",
                "npm run migrate"
            ])
            .is_ok()
        );
        assert!(Cli::try_parse_from(["wec", "region", "set", "eu", "-p", "my-app"]).is_ok());
        assert!(Cli::try_parse_from(["wec", "update", "--check"]).is_ok());
        assert!(Cli::try_parse_from(["wec", "create", "--repo", "acme/web", "--no-wait"]).is_ok());
        assert!(
            Cli::try_parse_from(["wec", "init", "--repo", "acme/api", "--mode", "containers"])
                .is_ok()
        );
        assert!(
            Cli::try_parse_from(["wec", "projects", "create", "--repo", "acme/worker"]).is_ok()
        );
        assert!(Cli::try_parse_from(["wec", "projects", "delete", "my-app", "--yes"]).is_ok());
        assert!(Cli::try_parse_from(["wec", "workspaces", "list"]).is_ok());
        assert!(Cli::try_parse_from(["wec", "workspaces", "use", "acme"]).is_ok());
        assert!(Cli::try_parse_from(["wec", "usage", "--workspace", "acme"]).is_ok());
        assert!(Cli::try_parse_from(["wec", "analytics", "my-app", "--window", "7d"]).is_ok());
        assert!(Cli::try_parse_from(["wec", "env-groups", "list"]).is_ok());
        assert!(Cli::try_parse_from(["wec", "env-groups", "get", "shared"]).is_ok());
        assert!(
            Cli::try_parse_from(["wec", "env-groups", "link", "shared", "-p", "my-app"]).is_ok()
        );
        assert!(
            Cli::try_parse_from(["wec", "env-groups", "unlink", "shared", "-p", "my-app"]).is_ok()
        );
        assert!(Cli::try_parse_from(["wec", "plugins", "list", "-p", "my-app"]).is_ok());
        assert!(Cli::try_parse_from(["wec", "gate", "3000"]).is_ok());
        assert!(Cli::try_parse_from(["wec", "gate", "localhost:5173"]).is_ok());
        assert!(Cli::try_parse_from(["wec", "gate", "http://localhost:5173"]).is_ok());
        assert!(Cli::try_parse_from(["wec", "gate", "127.0.0.1:8080"]).is_ok());
        assert!(Cli::try_parse_from(["wec", "gate", "[::1]:5173"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "wec",
                "gate",
                "open",
                "8080",
                "--host",
                "localhost",
                "--ttl",
                "3600"
            ])
            .is_ok()
        );
        assert!(Cli::try_parse_from(["wec", "gate", "list"]).is_ok());
        assert!(Cli::try_parse_from(["wec", "gate", "usage"]).is_ok());
        assert!(Cli::try_parse_from(["wec", "gate", "close", "gate_abc123"]).is_ok());
        assert!(Cli::try_parse_from(["wec", "gate", "open", "3000", "--ttl", "10801"]).is_err());
    }

    #[test]
    fn parses_env_target_and_validates_logs_limit_bounds() {
        let env_set = Cli::try_parse_from([
            "wec", "env", "set", "API_KEY", "val", "-p", "my-app", "-e", "preview",
        ])
        .unwrap();
        match env_set.command {
            Command::Env {
                command:
                    EnvCommand::Set {
                        key,
                        value,
                        value_stdin,
                        project,
                        env,
                    },
            } => {
                assert_eq!(key, "API_KEY");
                assert_eq!(value.as_deref(), Some("val"));
                assert!(!value_stdin);
                assert_eq!(project.as_deref(), Some("my-app"));
                assert_eq!(env, Some(EnvTarget::Preview));
            }
            other => panic!("unexpected parsed command: {other:?}"),
        }

        assert!(Cli::try_parse_from(["wec", "logs", "dep-1", "-n", "1"]).is_ok());
        assert!(Cli::try_parse_from(["wec", "logs", "dep-1", "-n", "500"]).is_ok());
        assert!(Cli::try_parse_from(["wec", "logs", "dep-1", "-n", "0"]).is_err());
        assert!(Cli::try_parse_from(["wec", "logs", "dep-1", "-n", "501"]).is_err());
    }

    #[test]
    fn env_groups_link_and_unlink_reject_conflicting_project_args() {
        let link_conflict = Cli::try_parse_from([
            "wec",
            "env-groups",
            "link",
            "shared",
            "proj-pos",
            "--project",
            "proj-flag",
        ])
        .unwrap_err();
        assert_eq!(
            link_conflict.kind(),
            clap::error::ErrorKind::ArgumentConflict
        );

        let unlink_conflict = Cli::try_parse_from([
            "wec",
            "env-groups",
            "unlink",
            "shared",
            "proj-pos",
            "-p",
            "proj-flag",
        ])
        .unwrap_err();
        assert_eq!(
            unlink_conflict.kind(),
            clap::error::ErrorKind::ArgumentConflict
        );

        let link_pos =
            Cli::try_parse_from(["wec", "env-groups", "link", "shared", "proj-pos"]).unwrap();
        assert!(matches!(
            link_pos.command,
            Command::EnvGroups {
                command: EnvGroupsCommand::Link {
                    project_pos: Some(_),
                    project: None,
                    ..
                }
            }
        ));

        let unlink_flag =
            Cli::try_parse_from(["wec", "env-groups", "unlink", "shared", "-p", "proj-flag"])
                .unwrap();
        assert!(matches!(
            unlink_flag.command,
            Command::EnvGroups {
                command: EnvGroupsCommand::Unlink {
                    project_pos: None,
                    project: Some(_),
                    ..
                }
            }
        ));
    }

    #[test]
    fn parses_env_pull_dev_and_optional_rollback() {
        let pull_default = Cli::try_parse_from(["wec", "env", "pull"]).unwrap();
        assert!(matches!(
            pull_default.command,
            Command::Env {
                command: EnvCommand::Pull {
                    file: None,
                    project: None,
                    environment: EnvTarget::Development,
                    yes: false,
                }
            }
        ));

        let pull_custom = Cli::try_parse_from([
            "wec",
            "env",
            "pull",
            ".env.preview",
            "-p",
            "my-app",
            "-e",
            "preview",
            "-y",
        ])
        .unwrap();
        match pull_custom.command {
            Command::Env {
                command:
                    EnvCommand::Pull {
                        file,
                        project,
                        environment,
                        yes,
                    },
            } => {
                assert_eq!(file, Some(PathBuf::from(".env.preview")));
                assert_eq!(project.as_deref(), Some("my-app"));
                assert_eq!(environment, EnvTarget::Preview);
                assert!(yes);
            }
            other => panic!("unexpected parsed command: {other:?}"),
        }

        let dev_cmd = Cli::try_parse_from([
            "wec",
            "dev",
            "-p",
            "my-app",
            "-e",
            "preview",
            "--port",
            "4000",
            "--command",
            "npm run dev",
            "--no-pull",
        ])
        .unwrap();
        match dev_cmd.command {
            Command::Dev {
                project,
                environment,
                port,
                upstream,
                command,
                no_pull,
            } => {
                assert_eq!(project.as_deref(), Some("my-app"));
                assert_eq!(environment, EnvTarget::Preview);
                assert_eq!(port, 4000);
                assert_eq!(upstream, None);
                assert_eq!(command.as_deref(), Some("npm run dev"));
                assert!(no_pull);
            }
            other => panic!("unexpected parsed command: {other:?}"),
        }

        let dev_conflict = Cli::try_parse_from([
            "wec",
            "dev",
            "--upstream",
            "127.0.0.1:5173",
            "--command",
            "npm run dev",
        ])
        .unwrap_err();
        assert_eq!(
            dev_conflict.kind(),
            clap::error::ErrorKind::ArgumentConflict
        );

        let rb_auto = Cli::try_parse_from(["wec", "rollback", "-p", "my-app"]).unwrap();
        assert!(matches!(
            rb_auto.command,
            Command::Rollback {
                deployment_id: None,
                project: Some(_),
            }
        ));

        let rb_explicit = Cli::try_parse_from(["wec", "rollback", "dep-99"]).unwrap();
        assert!(matches!(
            rb_explicit.command,
            Command::Rollback {
                deployment_id: Some(_),
                project: None,
            }
        ));
    }
}
