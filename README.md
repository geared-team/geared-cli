# Geared client

`geared` sends Claude Code and Codex hook events to a [Geared](https://geared.team) server. Geared is self-hosted analytics for coding agents. The hook writes each event to a local queue, and a background process sends the queue with retries.

## Install

With Homebrew, on macOS or Linux:

```sh
brew install geared-team/tap/geared-cli
geared install --token <token>
```

For a self-hosted server, add `--server <your Geared URL>`.

From your Geared server, without Homebrew:

```sh
curl -fsSL <your Geared URL>/install.sh | sh -s -- <token>
```

The script puts the client in `~/.local/bin/geared`, checks its SHA-256 and runs `geared install`.

Restart Claude Code after the install. The token is an ingest token from the Setup page of your Geared server.

## Update

- Homebrew: run `brew upgrade geared-cli`.
- Other installs: run `geared update`. It gets the newest client from the GitHub releases of geared-team/geared-cli, so it needs access to github.com. A machine without access to github.com runs the install command of its Geared server again.

## What the client sends

The client reads each event on the machine and sends only the fields that Geared uses.

- It sends no prompt text. For a prompt it sends only the length and fixed features, such as "has a stack trace".
- It sends no command text and no tool output. For `git commit` it sends only the commit SHA. For `gh pr create` it sends only the pull request URL.
- It sends no file content and no assistant text.
- For an `exec` call in `PostToolUse`, Codex runs the JavaScript of the model, and the hook shows only the tool name `exec`. The client sends `mcp_tools`: the MCP tools that the code calls (`tools.mcp__<id>`, `tools["mcp__<id>"]` or `tools['mcp__<id>']`) and the number of references to each, at most 50 names. A reference in a comment or a string counts too. It sends no code. Without a reference, the event has no `mcp_tools`.
- At the end of a Claude Code or Codex turn (`Stop`) and session (`SessionEnd`), it reads the session transcript on the machine. It sends only names, counts and byte sizes from it, never descriptions, schemas, prompts or other transcript text.

### Context sizes

The client adds `geared_context` to `Stop` and `SessionEnd` events of Claude Code and Codex. It reads the file at `transcript_path` line by line: the session transcript of Claude Code, or the rollout file of Codex.

| Field | Values |
|---|---|
| `mcp_servers` | A list of `{name, listed_tools, loaded_tools, listed_bytes, loaded_bytes, deferred}`, the largest first, at most 50 servers |
| `mcp_servers[].listed_tools`, `listed_bytes` | The MCP tools in the tool list of the context. A deferred tool counts its name and a line break. A tool that is not deferred counts the JSON of its definition in the latest request. |
| `mcp_servers[].loaded_tools`, `loaded_bytes` | The definitions of deferred tools that a tool search loaded in the session, each tool once, as JSON |
| `mcp_servers[].deferred` | `true` when the context lists at least one tool of the server by its name only |
| `skills` | A list of `{name, listed_bytes}`, the largest first, at most 200 skills. `listed_bytes` is the length of the entry of the skill in the skill list, with the cut that Claude Code applies to a long description. |

- The server name is the part of the tool name `mcp__<server>__<tool>` between `mcp__` and the next `__`. When a known server name matches a longer part, the longest such name is the server. Claude Code knows the names in the MCP configuration of the session. Codex knows the servers that it lists.
- The client reads each transcript once. It keeps the progress of each session in `~/.geared/state/<hash>.json`: the byte offset that it read and the sizes and names so far. Each run reads only the complete lines after the offset, at most 64 MB, and sends the full summary. A longer transcript catches up over the next turns. A transcript that is shorter than the offset is read again from the start.
- `SessionEnd` removes the state file of its session. Each run removes state files older than 7 days. The state files stay on the machine.
- The client sends no `geared_context` when the transcript is missing, when a new line that it uses is not JSON, or when the transcript has no such line so far. It does not parse lines of other types.
- Claude Code: the client uses the `api-request-shape` lines and the `deferred_tools_delta`, `deferred_tools_record` and `skill_listing` attachments.
- Codex: the client uses the `world_state` and `custom_tool_call_output` lines. Codex lists each MCP server once, as `- mcp__<server>: <instructions>`, and not its tools. So `listed_tools` is 0, `listed_bytes` is the length of that line and its line break, and `deferred` is `true`. A loaded tool is a JSON object with an `mcp__` name in the output of an `exec` call. A skill is a line `- <name>: <description> (file: <path>)`. A skill in two folders counts its longest line once. The client never sends the path.
- Other agents send no `geared_context`.

## Commands

```sh
geared install --server https://geared.example.com --token gt_...
geared hook --agent claude_code < event.json
geared sync
geared retry
geared status
geared update
geared version
```

- `geared install` saves the server and the token in `~/.geared/config.json` (mode 0600). It adds the Geared hooks to `~/.claude/settings.json`, and to `~/.codex/hooks.json` when `~/.codex` exists. For Claude Code it also sets the telemetry variables in the `env` block, so cost and tokens reach the server. It keeps every other hook and key. It replaces only the hooks that run `geared hook`, so a second run gives the same file. The first run saves the old file as `settings.json.before-geared` (or `hooks.json.before-geared`).
- For a Homebrew install, the hooks run `<prefix>/bin/geared` (for example `/opt/homebrew/bin/geared`), so they still work after `brew upgrade`.
- Without `--server`, `geared install` uses `https://ingest.geared.team`. A self-hosted server needs `--server`. `geared install` refuses a server that is not an http or https URL with a host and no path, such as `https:://host`, and changes no file.
- `geared hook` reads the server and the token from the config. The `--server` and `--token` flags of older installs still work and win over the config. `--team` sets the team only on a server without tokens.
- `geared update` reads `latest.json` of the newest GitHub release (`https://github.com/geared-team/geared-cli/releases/latest/download/latest.json`). When that release is newer than its own, it downloads `geared-<target>` for this OS and CPU from the same release, checks the SHA-256 and renames the file over the binary. When the release is the same, it does nothing. When the release is older, it stops with an error. The binary does not change when a step fails. A Homebrew binary does not change: the command tells you to run `brew upgrade geared-cli`.
- `geared version` prints the Cargo version and the git commit of the build, for example `0.5.0+1a2b3c4d5e6f`.

### Default hooks

Run `geared install` again after an upgrade. Restart the agents to load the changes.

Geared installs 11 hooks for [Codex](https://developers.openai.com/codex/hooks/) and 14 hooks for [Claude Code](https://code.claude.com/docs/en/hooks).

- Both agents use `SessionStart`, `SessionEnd`, `UserPromptSubmit`, `PermissionRequest`, `PostToolUse`, `SubagentStart`, `SubagentStop`, `Stop`, `Interrupt`, `PreCompact` and `PostCompact`.
- Claude Code also uses `Notification`, `PostToolUseFailure` and `StopFailure`.

#### Interrupt, failure and compaction events

Each event below includes `hook_event_name`. The client keeps `session_id`, `prompt_id`, `turn_id`, `agent_id`, `agent_type` and `model` only when they are strings. It accepts `default`, `plan`, `acceptEdits`, `auto`, `dontAsk` and `bypassPermissions` for `permission_mode`.

| Event | Additional JSON field | Accepted strings |
| --- | --- | --- |
| `Interrupt` | `source` | `user`, `session`, `system` |
| `Interrupt` | `reason` | `stop`, `permission_denied`, `rewind`, `other` |
| `StopFailure` | `error` | `rate_limit`, `authentication_failed`, `oauth_org_not_allowed`, `account_on_hold`, `billing_error`, `invalid_request`, `model_not_found`, `server_error`, `max_output_tokens`, `cloud_credential_error`, `unknown` |
| `PreCompact`, `PostCompact` | `trigger` | `manual`, `auto` |

The client omits missing fields, nulls, values of the wrong type and unrecognized categories. It sends no other input fields for these events. Error details, assistant messages, compaction instructions and summaries stay on the machine.

### Codex telemetry

When `~/.codex` exists, `geared install` configures the native Codex logs and metrics exporters in `~/.codex/config.toml`. Restart Codex to load the settings. The client saves the original file as `config.toml.before-geared`. It refuses to replace a different exporter or a header helper.

Codex sends OTLP over HTTP directly to `/v1/logs` and `/v1/metrics`. The installer disables prompt text, agent responses, approval rationales, stream deltas and traces. It sets the tool result limit to zero bytes. The hook queue covers hook events only.

### Delivery

Upgrade the Geared server before you upgrade the client. The client needs `POST /v1/hooks/batch`. An older server that returns HTTP 404 or 405 leaves events pending.

Each hook saves its event in `~/.geared/events.db` and starts a temporary worker. One worker sends up to 100 events per request over a shared HTTP connection. It stops when the queue empties or after a five-minute budget. A later hook or `geared sync` resumes delivery.

The first sync or status check imports older JSON files from `queue/` and `failed/`. The client removes each file only after the SQLite transaction commits. Failed events stay failed. A second import after a crash uses the same event IDs.

The worker removes only events that the server acknowledges. It retries temporary failures with increasing delays of up to 60 seconds. Run `geared status` to see pending, delayed and failed counts and the last error. Delayed events count as pending. Use `geared retry` to resubmit delayed and rejected events after you fix the cause. Invalid files stay in the database for inspection.

The worker checks the configured server and token fingerprint before sending each batch. A changed credential cannot claim older events. Restore the original credentials before you retry. For explicit token overrides and legacy credentials absent from the configuration, the private database stores one credential per destination. Protect this file like `config.json` (mode 0600).

The client connects to the server and to GitHub with TLS through rustls and aws-lc-rs. It offers the post-quantum hybrid key exchange `X25519MLKEM768` first, and `X25519` next. The server chooses the group. To see the group that a server chooses, run `cargo run --example tls_group -- <host>`.

Set `GEARED_HOME` to use a folder other than `~/.geared`.

## Build and test

```sh
cargo test
cargo install --path .
```

The build needs a C compiler for aws-lc-rs.

To test against a running Geared server, run `GEARED_TEST_SERVER=http://localhost:4000 cargo test -- --ignored`. If the server has ingest tokens, also set `GEARED_TEST_TOKEN`.

## Release

1. Raise `version` in `Cargo.toml` and merge the change to `main`.
2. Push the tag `v<version>`, for example `v0.2.0`.

The release workflow builds `aarch64-apple-darwin` and `x86_64-apple-darwin` on macOS, and `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl` with `cargo zigbuild` on a Linux runner of each CPU. It publishes the GitHub Release with these files:

- `geared-<target>`: the binary. `geared update` downloads it from the release. A Geared server serves it for its install script.
- `geared-<target>.tar.gz`: the binary, `LICENSE` and a short README, for Homebrew.
- `checksums.txt`: the SHA-256 of each file.
- `latest.json`: the version, and the file name and SHA-256 of each binary.

Then it writes the formula from `packaging/geared-cli.rb.tmpl` and pushes it to `geared-team/homebrew-tap`. This step needs the `TAP_TOKEN` secret.

A pull request that changes the build, or a manual run of the workflow, builds the 4 targets and publishes nothing.

## License

The client is licensed under the Apache License, Version 2.0. See `LICENSE`.
