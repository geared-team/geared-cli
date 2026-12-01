# Geared client

`geared` sends Claude Code and Codex hook events to a [Geared](https://geared.team) server. Geared is self-hosted analytics for coding agents. The hook writes each event to a local queue, and a background process sends the queue with retries.

## Install

With Homebrew, on macOS or Linux:

```sh
brew install geared-team/tap/geared-cli
geared install --server <your Geared URL> --token <token>
```

From your Geared server, without Homebrew:

```sh
curl -fsSL <your Geared URL>/install.sh | sh -s -- <token>
```

The script puts the client in `~/.local/bin/geared`, checks its SHA-256 and runs `geared install`.

Restart Claude Code after the install. The token is an ingest token from the Setup page of your Geared server.

## Update

- Homebrew: run `brew upgrade geared-cli`.
- Other installs: run `geared update`. It gets the newest client from your Geared server.

## What the client sends

The client reads each event on the machine and sends only the fields that Geared uses.

- It sends no prompt text. For a prompt it sends only the length and fixed features, such as "has a stack trace".
- It sends no command text and no tool output. For `git commit` it sends only the commit SHA. For `gh pr create` it sends only the pull request URL.
- It sends no file content and no assistant text.

## Commands

```sh
geared install --server https://geared.example.com --token gt_...
geared hook --agent claude_code < event.json
geared sync
geared status
geared update
geared version
```

- `geared install` saves the server and the token in `~/.geared/config.json` (mode 0600). It adds the Geared hooks to `~/.claude/settings.json`, and to `~/.codex/hooks.json` when `~/.codex` exists. For Claude Code it also sets the telemetry variables in the `env` block, so cost and tokens reach the server. It keeps every other hook and key. It replaces only the hooks that run `geared hook`, so a second run gives the same file. The first run saves the old file as `settings.json.before-geared` (or `hooks.json.before-geared`).
- For a Homebrew install, the hooks run `<prefix>/bin/geared` (for example `/opt/homebrew/bin/geared`), so they still work after `brew upgrade`.
- `geared hook` reads the server and the token from the config. The `--server` and `--token` flags of older installs still work and win over the config. `--team` sets the team only on a server without tokens.
- `geared update` reads `<server>/client/latest.json`. When the version differs from its own, it downloads the file for this OS and CPU, checks the SHA-256 and renames the file over the binary. The binary does not change when a step fails. A Homebrew binary does not change: the command tells you to run `brew upgrade geared-cli`.
- `geared version` prints the Cargo version and the git commit of the build, for example `0.1.0+1a2b3c4d5e6f`.

The client stores the token with each queued event and sends it as `Authorization: Bearer <token>`. The token decides the team.

Set `GEARED_HOME` to use a folder other than `~/.geared`.

## Build and test

```sh
cargo test
cargo install --path .
```

To test against a running Geared server, run `GEARED_TEST_SERVER=http://localhost:4000 cargo test -- --ignored`. If the server has ingest tokens, also set `GEARED_TEST_TOKEN`.

## Release

1. Raise `version` in `Cargo.toml` and merge the change to `main`.
2. Push the tag `v<version>`, for example `v0.2.0`.

The release workflow builds `aarch64-apple-darwin` and `x86_64-apple-darwin` on macOS, and `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl` with `cross`. It publishes the GitHub Release with these files:

- `geared-<target>`: the binary. A Geared server serves it for its install script and for `geared update`.
- `geared-<target>.tar.gz`: the binary, `LICENSE` and a short README, for Homebrew.
- `checksums.txt`: the SHA-256 of each file.
- `latest.json`: the version, and the file name and SHA-256 of each binary.

Then it writes the formula from `packaging/geared-cli.rb.tmpl` and pushes it to `geared-team/homebrew-tap`. This step needs the `TAP_TOKEN` secret.

## License

The client is licensed under the Apache License, Version 2.0. See `LICENSE`.
