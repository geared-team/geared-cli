# Geared client

`geared` sends Claude Code and Codex hook events to a [Geared](https://geared.team) server. Geared is self-hosted analytics for coding agents. The hook writes each event to a local queue, and a background process sends the queue with retries.

## Install

With Homebrew, on macOS or Linux:

```sh
brew install geared-team/tap/geared-cli
```

For Geared Cloud, run the following command.

```sh
geared install --browser
```

The CLI shows a confirmation code and opens [the device page](https://app.geared.team/cloud/device). Open the link manually if the browser does not start. Sign in and confirm the code within 10 minutes. The CLI checks for approval every 5 seconds. After approval, it saves the new token and configures the agents.

Only `https://ingest.geared.team` supports `--browser`. The CLI checks the saved server unless you specify `--server`. Do not combine `--browser` with `--token` or `--token-stdin`. With `--dry-run`, the CLI skips sign-in and writes no files.

For a self-hosted server, use an ingest token from the Setup page.

```sh
geared install --server https://geared.example.com --token-stdin < /path/to/token
```

Replace `https://geared.example.com` with your server URL.

From your Geared server, without Homebrew:

```sh
curl -fsSL <your Geared URL>/install.sh | sh -s -- <token>
```

The script puts the client in `~/.local/bin/geared`, checks its SHA-256 and runs `geared install`.

Keep the token file private. Restart the configured agents after installation.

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

The client adds installation details to new hook events. The client leaves previously queued events unchanged.

- `x-geared-device-id` identifies the installation. The client generates a random 128-bit ID and stores it in `events.db` under `GEARED_HOME` (default `~/.geared`). The ID has 32 lowercase hexadecimal digits. The client uses no hardware identifiers.
- `x-geared-hostname` contains the current OS hostname. The client removes control characters and limits the name to 255 UTF-8 bytes. It omits this header if the OS lookup fails or the resulting name is blank.
- `x-geared-client-version` contains the version and build ID of the CLI that queued the event, such as `0.5.0+5d7475058653`.

The client remembers the latest delivery error for each server and credential in `events.db`. It sends two headers together when it knows an error for that destination.

- `x-geared-last-error` contains `HTTP 400` through `HTTP 599`, `network`, `timeout`, `rejected`, or `other`. The client sends no error text.
- `x-geared-error-time` contains the time of the failed attempt in Unix milliseconds as a decimal string.

Each batch reports the queue for its server and credential before the server acknowledges the batch. The pending count includes the current batch and delayed events.

- `x-geared-queue-pending` counts pending events.
- `x-geared-queue-failed` counts failed events.
- `x-geared-queue-age-ms` gives the age of the oldest pending event in milliseconds when the event time is available.

Retries include the latest error for events from this installation. A successful delivery preserves the last error and its timestamp until another failure replaces them.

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
geared install --server https://geared.example.com --token-stdin < /path/to/token
geared hook --agent claude_code < event.json
geared sync
geared retry
geared status
geared update
geared version
```

- `geared install` saves the server and the token in `~/.geared/config.json` (mode 0600). It adds the Geared hooks to `~/.claude/settings.json`, and to `~/.codex/hooks.json` when `~/.codex` exists. For Claude Code it also sets the telemetry variables in the `env` block, so cost and tokens reach the server. It removes `OTEL_LOG_USER_PROMPTS` and separate log and metric endpoints and headers from the Claude Code settings. It replaces only the hooks that run `geared hook`, so a second run gives the same file. The first run saves the old file as `settings.json.before-geared` (or `hooks.json.before-geared`).
- For a Homebrew install, the hooks run `<prefix>/bin/geared` (for example `/opt/homebrew/bin/geared`), so they still work after `brew upgrade`.
- A new installation without `--server` uses `https://ingest.geared.team`. A reinstall keeps the saved server. To rotate the token on that server, run `geared install --token-stdin < /path/to/token`. Without a new token, the CLI keeps the saved token for the same server. `geared install` refuses a server that is not an http or https URL with a host and no path, such as `https:://host`, and changes no file.
- If the configuration file is invalid, fix it before you reinstall or send events. If the file is missing, reinstall with `--server` and your token. Hooks need a saved or explicit server.
- `geared hook` reads the server and the token from the config. The `--server` and `--token` flags of older installs still work and win over the config. `--team` sets the team only on a server without tokens.
- `geared update` reads `latest.json` of the newest GitHub release (`https://github.com/geared-team/geared-cli/releases/latest/download/latest.json`). When that release is newer than its own, it downloads `geared-<target>` for this OS and CPU from the same release, checks the SHA-256 and renames the file over the binary. When the release is the same, it does nothing. When the release is older, it stops with an error. The binary does not change when a step fails. A Homebrew binary does not change: the command tells you to run `brew upgrade geared-cli`.
- `geared version` prints the Cargo version and the git commit of the build, for example `0.5.0+1a2b3c4d5e6f`.

### Diagnostics and automation

Run `geared help` for the command list. Run `geared help install` for installation options.

- Run `geared install --agent codex --dry-run` to preview the files. Use `--agent claude-code` for Claude Code. Existing hooks can still use `claude_code`.
- Use `--token-stdin` to read one line from a pipe or file. The older `--token` option can expose credentials in shell history.
- Run `geared status` to show local hooks, the device ID, the hostname, queue counts and the last delivery. This command does not contact the server.
- Run `geared doctor` to check settings, hooks, OpenTelemetry and queue access. It sends an empty batch to check server access. This check does not confirm delivery of an event.
- Run `geared retry --dry-run` to count pending, delayed and rejected events that the client can send. The preview does not import files or send events.
- Add `--json` to `status`, `doctor`, `sync` or `retry` for scripts. The field `last_delivery_at_ms` uses Unix milliseconds. A null value means the time is unknown.
- Run `geared config show` to check the server and token presence. Use `geared config get server` or `geared config path` for scripts.
- Run `geared config set server https://geared.example.com` to change the server. A server change clears the saved token. All configured agents share the destination and credentials. Install the new token before restarting the agents.
- Run `geared completions zsh` to print a completion script. Use `bash` or `fish` for those shells.

The CLI returns 2 for invalid arguments. A failed diagnostic returns 1. A sync or retry returns 1 if events remain pending or failed. Check `last_error`, `rejected` and `left` in the JSON output.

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

The worker removes only events that the server acknowledges. It varies the retry delay after temporary failures. The delay increases up to 60 seconds. A server can require a longer wait with `Retry-After`. This wait applies to new events and manual retries for the same destination.

If a server rejects a batch with HTTP 413, the worker sends smaller batches. It keeps each event that exceeds the limit on its own in the failed queue.

If a hook cannot save an event, it prints a warning. The CLI tries to record the loss in `~/.geared/enqueue-loss`. The record contains only an error code and a timestamp. A full disk can prevent this write too. Check `geared doctor` and `geared status` after you free space. Remove only the loss marker after you review it. The CLI cannot recover an event that it could not save.

Run `geared status` to see pending, delayed and failed counts and the last error. Delayed events count as pending. Use `geared retry` to resubmit delayed and rejected events after you fix the cause. Invalid files stay in the database for inspection.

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

Each push to `main` runs CI. The workflow uses the Release Please library to read conventional commits since the last version tag.

- Use `fix:` or `perf:` for a patch release.
- Use `feat:` for a minor release.
- Use `!` before the colon for a breaking change. This change increments the minor version before 1.0 and the major version after that.

Documentation and CI changes alone do not trigger a release. After CI passes, the workflow updates both Cargo files and pushes the version commit and tag together. If the release fails, run the Release workflow again on that tag.

The release workflow builds `aarch64-apple-darwin` and `x86_64-apple-darwin` on macOS, and `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl` with `cargo zigbuild` on a Linux runner of each CPU. It publishes the GitHub Release with these files:

- `geared-<target>`: the binary. `geared update` downloads it from the release. A Geared server serves it for its install script.
- `<target>.cdx.json` contains the CycloneDX 1.6 software bill of materials (SBOM) and the binary hash.
- `<target>.NOTICES.txt` contains the license notices for that target.
- `CLI-LICENSE` is a copy of `LICENSE`.
- `geared-<target>.tar.gz` contains the binary, `LICENSE`, a short README, the SBOM and the notices. Homebrew installs the SBOM and notices under `share/geared-cli`.
- `latest.json` keeps the full version and the `file` and `sha256` fields for each binary. Each target also has `sbom_sha256` and `notices_sha256`. The top-level `license_sha256` covers `CLI-LICENSE`.
- `checksums.txt` lists the SHA-256 hashes of these 18 files, including `latest.json`.
- `checksums.txt.sigstore.json` contains the Cosign signature and verification material.

The workflow verifies the signature before publication. The Homebrew tap checks for new releases every 30 minutes. It verifies the signed checksums before it updates the formula.

A pull request that changes the build, or a manual run on a branch, builds the 4 targets and publishes nothing.

The inventory uses the locked Cargo graph for each target. It marks build dependencies and procedural macros as excluded from runtime scope. It does not inventory the Rust toolchain or the system libraries separately.

### Verify a release

The v0.6.1 release predates these signatures. Download all 20 release assets into an empty directory. Set `tag` to the exact release tag. Run these commands with Cosign 3 and GNU Coreutils in that directory.

```sh
: "${tag:?Set tag to a release with a signed inventory}"
cosign verify-blob --bundle checksums.txt.sigstore.json \
  --certificate-identity "https://github.com/geared-team/geared-cli/.github/workflows/release.yml@refs/tags/$tag" \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com checksums.txt &&
  sha256sum --strict -c checksums.txt
```

The built-in updater checks the binary hash in `latest.json`. It does not verify the Cosign signature.

## License

The client is licensed under the Apache License, Version 2.0. See `LICENSE`.
