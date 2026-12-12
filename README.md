# weonc — Weond CLI

Official Rust command-line interface for [Weond](https://weond.com). Authenticate with OAuth 2.0 Device Authorization Flow or Personal Access Tokens (`WEOND_TOKEN` / `--token`), interactively import and deploy GitHub repositories (`weonc create`), link local directories, manage workspaces, inspect usage & edge analytics, configure encrypted environment variables and shared env groups, manage custom domains, cron jobs, background workers, runtime settings, plugins, and stream live build & runtime logs directly from your terminal.

## Installation

### macOS & Linux (Recommended)

```bash
curl -fsSL https://weond.com/cli | sh
```

### Windows (PowerShell)

```powershell
irm https://weond.com/cli.ps1 | iex
```

### Build from source (Rust 1.85+)

```bash
cargo install --git https://github.com/weondhq/cli.git
```

Or clone directly:

```bash
git clone https://github.com/weondhq/cli.git
cd cli
cargo install --path .
```

Verify installation:

```bash
weonc --version
# weonc 1.4.4
```

## Zero-Friction Interactive Project Creation (`weonc create`)

Launch the interactive GitHub repository picker (arrow keys / `Ctrl+P` / `Ctrl+N`, live type-to-filter search, `Enter` to select, `Esc` to cancel), automatically inspect framework/runtime/build settings via `InspectRepo`, allocate an available `<slug>.weond.app` subdomain, link `.weond/project.json` when inside a matching Git clone, and stream live build logs until your app is live:

```bash
# Interactive TUI GitHub repository picker + auto-detection + live build log stream
weonc create
# Also available via aliases:
weonc init
weonc projects create

# Non-interactive / CI provisioning from any GitHub repository
weonc create --repo owner/my-app --name my-app --branch main --env NODE_ENV=production --link

# Return immediately after dispatching the initial build without waiting for logs
weonc create --repo owner/my-app --no-wait
```

## Quickstart & Commands

```bash
# 1. Connect your Weond account via browser (Device Code Flow) or Personal Access Token
weonc connect
weonc connect --token <TOKEN>
printf '%s' "$WEOND_TOKEN" | weonc connect --token-stdin
weonc whoami

# 2. Manage workspaces & set default CLI workspace
weonc workspaces list
weonc workspaces use my-team-slug

# 3. Manage projects & local directory links (.weond/project.json or .weond.json)
weonc projects list
weonc projects create --repo owner/my-app
weonc projects delete my-app --yes
weonc link my-app

# 4. Trigger deployments & instant zero-downtime rollbacks
weonc deploy [slug] [--branch staging]
weonc rollback <deployment-id> [-p my-app]

# 5. View workspace usage, credits, quotas, and project edge analytics / 90d uptime
weonc usage [--workspace my-team-slug]
weonc analytics [my-app] [--window 24h|7d|30d]

# 6. Manage project environment variables & shared workspace env groups
weonc env list [-p my-app] [-e production]
weonc env set API_URL https://api.example.com [-p my-app] [-e production|preview|development]
weonc env rm API_URL [-p my-app] [-e production]

weonc env-groups list [--workspace my-team-slug]
weonc env-groups get shared-secrets
weonc env-groups link shared-secrets [-p my-app]
weonc env-groups unlink shared-secrets [-p my-app]

# 7. Inspect workspace plugins & project bindings
weonc plugins list [-p my-app] [--workspace my-team-slug]

# 8. Manage custom domains, scheduled UTC cron jobs, background workers, settings & regions
weonc domains list [-p my-app]
weonc domains add example.com [-p my-app]
weonc domains verify <domain-id>
weonc domains update <domain-id> [--environment production] [--redirect-target www.example.com] [--redirect-status 308]
weonc domains rm <domain-id>

weonc crons list [-p my-app]
weonc crons add nightly "0 0 * * *" /api/cron [-p my-app] [--method POST] [--retries 2] [--generate-secret]
weonc crons toggle <cron-id> --enable|--disable
weonc crons run <cron-id>
weonc crons rm <cron-id>

weonc workers list
weonc workers status [-p my-worker]
weonc workers enable [-p my-worker] [--start-command "node worker.js"]
weonc workers disable [-p my-worker] [--port 8080]

weonc settings get [-p my-app]
weonc settings set [-p my-app] [--container-level level-core] [--port 8080] [--healthcheck-path /healthz] [--release-command "npm run migrate"]
weonc region get [-p my-app]
weonc region set eu [-p my-app]

# 9. Open a temporary authenticated HTTPS preview Gate (max 3 hours, 20/month)
weonc gate localhost:5173
weonc gate 3000
weonc gate open 127.0.0.1:8080 --ttl 3600
weonc gate list
weonc gate usage
weonc gate close <gate-id>

# 10. View or live-stream deployment build or runtime logs
weonc logs <deployment-id-or-slug> [-n 100] [--follow]
weonc logs <deployment-id-or-slug> --runtime [--since 2026-11-26T00:00:00Z] [--follow]

# 11. Self-update CLI binary or disconnect session
weonc update [--check] [--force]
weonc disconnect
```

Gate passes WebSocket hot updates from the local development server. Use the preview host over WSS for HMR. If a framework uses a fixed localhost socket, refresh the preview to load the latest build. Versioned Vite dependencies can be reused between loads.

## CI/CD Usage

Set `WEOND_TOKEN` in your CI environment or pass `--token <TOKEN>` on any command. When `WEOND_TOKEN` or `--token` is provided, it takes precedence over `<config_dir>/weonc/token.json` and is never written to disk unless you explicitly run `weonc connect --token`.

```bash
WEOND_TOKEN="$CI_WEOND_TOKEN" weonc deploy my-app
```

## Configuration

| Flag / Environment Variable | Default | Description |
| --- | --- | --- |
| `--api` / `WEOND_API_URL` | `https://api.weond.com` | Control plane API base URL (`https://` required for remote hosts; `http://localhost` / `127.0.0.1` allowed for local development) |
| `--token` / `WEOND_TOKEN` | — | Personal Access Token or API bearer token (overrides `token.json` without persisting to disk) |
| `--json` | `false` | Output machine-readable JSON |
| `-v` / `--verbose` | `false` | Enable verbose diagnostic output on `stderr` |

## Security Design

- `#![forbid(unsafe_code)]` across the entire crate.
- **Safe terminal state management**: Interactive repository selection uses `rustix::termios` with an RAII `Drop` guard that restores terminal raw mode and cursor visibility even on `Ctrl+C`, `Esc`, or errors.
- **No off-origin token leaks**: HTTP redirects are strictly disabled so Bearer tokens are never forwarded to untrusted hosts.
- **TLS enforced**: Plaintext `http://` is rejected for all non-loopback hosts; embedded URL credentials are forbidden.
- **Hardened local credentials**: Tokens and config are stored in `<config_dir>/weonc/` with `0700` directory and `0600` file permissions on Unix, and token memory is zeroized on drop.
- **Terminal injection protection**: All remote strings are stripped of ANSI escape sequences and C0/C1 control characters before printing.
- **Safe browser launch**: Verification URLs are validated against strict scheme, host, and character rules before launching the system browser.

## License

MIT — see [LICENSE](LICENSE).
