# Geared CLI

`geared` configures Claude Code and Codex to send telemetry to a [Geared server](https://github.com/geared-team/geared). The CLI stores hook events in SQLite. A temporary worker sends them in batches and retries failed requests. The agents send OpenTelemetry logs and metrics directly to the server.

## Install

Use Homebrew on macOS or Linux.

```sh
brew install geared-team/tap/geared-cli
```

### Geared Community

Create a personal ingest token in **Setup**. Replace the URL below with your server address. Supply the token on the first line of a private file.

```sh
geared install --server https://geared.company.com --token-stdin < /path/to/token
```

To install without Homebrew, use the command from **Setup**. If your server hosts the client binaries, the installer prompts for the token in your terminal.

```sh
curl -fsSL https://geared.company.com/install.sh | sh -s -- --token-stdin
```

The script verifies the binary's SHA-256 checksum and installs it in `~/.local/bin`.

### Geared Cloud

```sh
geared install --browser
```

Sign in and confirm the code within 10 minutes. If the browser does not open, go to the [device page](https://app.geared.team/cloud/device).

Browser login requires `https://ingest.geared.team`. A new installation uses this address by default. Reinstalling keeps the saved server unless you pass `--server`.

## Verify the first event

1. Restart the configured agents.
2. Run `geared doctor` to check the configuration and server connection.
3. Start a session and complete a turn.
4. Run `geared status` to check the queue and last delivery.
5. Open **Setup** on your server and confirm that the event arrived.

The connection check sends an empty batch. Only the last step confirms that the server received your event.

## Configuration

To preview changes for one agent, run `geared install --agent codex --dry-run`. Use `--agent claude-code` for Claude Code.

| File | Contents |
|---|---|
| `~/.geared/config.json` | Server URL and token |
| `~/.geared/events.db` | Hook queue, device ID and delivery status |
| `~/.claude/settings.json` | Claude Code hooks and telemetry settings |
| `~/.codex/hooks.json` | Codex hooks |
| `~/.codex/config.toml` | Codex telemetry settings |

Set `GEARED_HOME` to change the CLI directory. Keep the configuration and database private. The first installation saves a `.before-geared` copy of each existing agent file that it changes.

## Troubleshoot delivery

| Command | Purpose |
|---|---|
| `geared config get server` | Check the destination without printing the token. |
| `geared status --json` | Inspect local queue counts and the last delivery error. |
| `geared sync` | Send pending events and respect retry delays. |
| `geared retry --dry-run` | Count events eligible for another attempt. |
| `geared retry` | Retry delayed and rejected events after you fix the cause. |

Check [queue behavior](docs/reference.md#queue-and-delivery) before you change servers or rotate a token. Queued events stay associated with their original destination and credentials.

See the [hook fields and context sizes](docs/reference.md#what-the-client-sends), [default hooks](docs/reference.md#default-hooks) and [automation options](docs/reference.md#diagnostics-and-automation).

## Update

Upgrade the server first. The CLI requires `POST /v1/hooks/batch`.

- For Homebrew, run `brew upgrade geared-cli`.
- For a standalone binary, run `geared update`. If GitHub is unavailable, use the installer from your server.

Run `geared install` again and restart the agents to load any new hooks.

## Build and test

Use stable Rust, Cargo and a C compiler for `aws-lc-rs`.

```sh
cargo build --locked
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

The optional integration test sends one synthetic event to a running server. Set `GEARED_TEST_TOKEN` if the test server requires a token.

```sh
GEARED_TEST_SERVER=http://localhost:4000 cargo test --locked -- --ignored
```

Use `cargo install --locked --path .` to install your build. See [releases](docs/releases.md) for build targets, checksums and signature verification.

## License

[Apache License 2.0](LICENSE)
