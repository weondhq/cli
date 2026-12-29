<a href="https://weond.com"><img align="right" src="https://weond.com/brand/badge/runs-on-weond-dark.svg" alt="Runs on Weond"></a>

# Weond CLI

`wec` runs your whole [Weond](https://weond.com) account from the terminal. Deploy projects, release in steps, change settings in running apps, read logs, manage domains, members and billing. You only need a browser once, to sign in.

```console
$ wec deploy --wait
✓ Deployment triggered.
…
✓ The deployment is ready.

$ wec config set flags maintenance true
✓ config set done
```

## Install

macOS and Linux:

```bash
curl -fsSL https://weond.com/cli | sh
```

The installer adds `wec` to your `PATH`. Open a new terminal before you go on.

Windows (PowerShell):

```powershell
irm https://weond.com/cli.ps1 | iex
```

From source, with Rust 1.88 or newer:

```bash
cargo install --locked --git https://github.com/weondhq/cli.git
```

`wec update` installs the latest release. Downloads are checked against their SHA-256 sums.

## First steps

```bash
wec connect                 # sign in: approve the code in your browser
wec create                  # pick a repository and deploy it
wec link my-app             # use this folder for my-app
wec deploy --wait           # deploy and wait until it is ready
wec logs my-app --runtime --follow
```

After `wec link`, commands in that folder work on the linked project. Elsewhere, add `--project my-app`.

## What it does

| Area | Commands |
| --- | --- |
| Projects | `create` `link` `projects` `repos` `templates` `region` |
| Deployments | `deploy` `deployments` `logs` `rollback` |
| Releases | `releases` `canary` `hooks` |
| Live Config | `config` |
| Variables | `env` `env-groups` |
| Settings | `settings` `workers` `domains` `certificates` `image` `crons` `traffic` `firewall` `cache` `drafts` `plugins` |
| Monitoring | `analytics` `usage` `alerts` `webhooks` `drains` `notifications` |
| Workspace | `workspaces` `members` `tokens` `security` `billing` |
| Local work | `dev` `gate` `open` |
| Tools | `mcp` `commands` `api` `completions` `update` |

`wec --help` shows them all, and `wec <command> --help` explains one. The [command reference](https://developers.weond.com/cli-reference) lists every option.

Some examples:

```bash
# Change a feature flag in running apps, without a deployment
wec config create flags
wec config connect flags --project my-app
wec config set flags new_checkout true

# Release on Monday morning, and go back if it fails
wec releases schedule --at 2027-01-18T09:00:00Z
wec releases set-auto-rollback --enabled true --percent 10

# Variables
wec env pull
printf '%s' "$STRIPE_KEY" | wec env set STRIPE_KEY --value-stdin -e production

# Show your local server to someone
wec gate localhost:5173

# Team and billing
wec members invite ada@example.com --role developer
wec billing credits
```

Two-factor authentication, sign-in providers, signed-in devices and deleting your account stay in the dashboard.

## Scripts and CI

Set `WEOND_TOKEN` to an access token. Create one with `wec tokens create ci --scopes projects:write,logs:read`.

```yaml
- run: curl -fsSL https://weond.com/cli | sh
- run: ~/.wec/bin/wec deploy my-app --branch "$GITHUB_REF_NAME" --wait
  env:
    WEOND_TOKEN: ${{ secrets.WEOND_TOKEN }}
```

- `--json` prints the answer as JSON. Errors are JSON on standard error, except for a wrong command or option (exit code 2), which is explained in plain text.
- Commands that delete or replace something ask first. In a script they stop unless you add `--yes`.
- `-` reads a secret or JSON value from standard input, `@file.json` reads JSON from a file.

| Exit code | Meaning |
| --- | --- |
| 0 | Done |
| 1 | The command failed |
| 2 | Wrong command or option |
| 3 | You need to sign in |

| Variable | Meaning |
| --- | --- |
| `WEOND_TOKEN` | Access token, used in place of the stored session |
| `WEOND_API_URL` | Other API address |
| `NO_COLOR` | No colors |
| `WEC_INSTALL_DIR` | Where the installer puts `wec` (default `~/.wec/bin`) |

## AI agents

Any agent that can run shell commands can use `wec`. `wec commands --json` describes every command, its options and whether it reads, changes or deletes.

For agents that speak MCP there is the [Weond MCP server](https://github.com/weondhq/mcp). It uses the session of `wec connect`. `wec mcp` prints the setup for Claude Code, Codex, Cursor, Gemini CLI, VS Code and Windsurf.

Rules and an example for `AGENTS.md`: [Weond for AI agents](https://developers.weond.com/ai-agents).

## Coming from weonc

Until version 1.4 the command was called `weonc`. Run `weonc update` once more. It installs `wec` next to it and you stay signed in. The old commands kept their names, so in scripts you only replace `weonc` with `wec`.

## Development

```bash
cargo test
cargo clippy --all-targets -- -D warnings
cargo run -- --help
```

Most commands are described in `src/operations.json`: name, request, options and output. The MCP server uses the same file. `src/catalog.rs` turns it into commands. Commands with their own logic, such as `deploy` and `gate`, are in `src/commands/`.

A tag such as `v2.0.0` builds the binaries for Linux, macOS and Windows and publishes them as a release.

## License

MIT
