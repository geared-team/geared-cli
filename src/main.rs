mod browser;
mod doctor;

use clap::{Args, CommandFactory, Parser, Subcommand};
use geared::install::{self, DEFAULT_SERVER};
use geared::update::{self, Updated, VERSION};
use serde_json::{json, Value};
use std::path::Path;
use std::process::{Command, Stdio};

#[derive(Parser)]
#[command(version=VERSION, about="Collect coding agent telemetry with Geared.")]
struct Cli {
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Configure Claude Code and Codex on this machine.
    Install {
        /// Use the saved server by default. New installations use https://ingest.geared.team.
        #[arg(long, value_parser=install::server_url)]
        server: Option<String>,
        /// Configure only this agent.
        #[arg(long, value_parser=["claude-code","claude_code","codex"])]
        agent: Option<String>,
        /// Sign in through your browser for https://ingest.geared.team.
        #[arg(long, conflicts_with_all = ["token", "token_stdin"])]
        browser: bool,
        /// Read the ingestion token from standard input.
        #[arg(long, conflicts_with = "token")]
        token_stdin: bool,
        /// Set the ingestion token. Prefer --token-stdin.
        #[arg(long)]
        token: Option<String>,
        /// Validate settings and list the files without writing them.
        #[arg(long)]
        dry_run: bool,
    },
    /// Show local device, hook and queue information.
    Status(Output),
    /// Check local settings and test the ingestion endpoint.
    Doctor(Output),
    /// Send pending events and respect retry delays.
    Sync(Output),
    /// Send pending events and retry delayed and rejected events now.
    Retry {
        /// Count eligible events without sending them.
        #[arg(long)]
        dry_run: bool,
        #[command(flatten)]
        output: Output,
    },
    /// Inspect settings or change the ingestion server.
    #[command(subcommand)]
    Config(Config),
    /// Update the CLI to the latest release.
    Update,
    /// Read one hook event from standard input.
    Hook(Hook),
    /// Generate a shell completion script.
    Completions { shell: clap_complete::Shell },
    #[command(hide = true)]
    Version,
}

#[derive(Subcommand)]
enum Config {
    /// Show the server and whether a token is configured.
    Show,
    /// Print the ingestion server.
    Get {
        #[arg(value_parser=["server"])]
        key: String,
    },
    /// Change the server. A new destination clears the saved token.
    Set {
        #[arg(value_parser=["server"])]
        key: String,
        #[arg(value_parser=install::server_url)]
        server: String,
    },
    /// Print the configuration file path.
    Path,
}

#[derive(Args)]
struct Output {
    /// Write the result as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
struct Hook {
    #[arg(long, value_parser=["claude-code","claude_code","codex","gemini_cli","cursor","opencode"])]
    agent: String,
    #[arg(long,value_parser=install::server_url)]
    server: Option<String>,
    #[arg(long,value_parser=clap::builder::NonEmptyStringValueParser::new())]
    team: Option<String>,
    #[arg(long)]
    token: Option<String>,
}

fn token_value(s: String) -> String {
    if !install::valid_token(&s) {
        clap::Error::raw(
            clap::error::ErrorKind::ValueValidation,
            "expected a nonempty token without spaces\n",
        )
        .exit();
    }
    s
}

fn stdin_token() -> String {
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .unwrap_or_else(|_| fail("cannot read token"));
    token_value(line.trim_end_matches(['\n', '\r']).to_owned())
}

fn read_config(home: &Path) -> Value {
    install::read_config(home).unwrap_or_else(|e| fail(&e))
}

fn target(config: &Value) -> &str {
    config["server"]
        .as_str()
        .unwrap_or_else(|| fail("missing config.json. Run geared install with --server."))
}

fn hook_target(args: Hook, config: &Value) -> geared::HookOptions {
    let server = args.server.unwrap_or_else(|| target(config).to_owned());
    let token = args.token.map(token_value).or_else(|| {
        config["token"]
            .as_str()
            .filter(|_| config["server"] == server)
            .map(String::from)
    });
    geared::HookOptions {
        agent: args.agent.replace('-', "_"),
        server,
        token,
        team: args.team,
        user_home: geared::user_home(),
    }
}

fn loss_json(loss: Option<(&str, i64)>) -> Option<Value> {
    loss.map(|(code, time)| json!({"code":code,"at_ms":time}))
}

fn status(home: &Path, output: Output) {
    let config = read_config(home);
    let server = target(&config);
    let agents = doctor::agents(&geared::user_home());
    let loss = geared::Status::enqueue_loss(home);
    if !output.json {
        if let Some((code, time)) = loss {
            println!("Lost hook event: {code} at {time} ms since Unix epoch. Run geared doctor.");
        }
    }
    let s = geared::status(home).unwrap_or_else(|e| {
        if output.json {
            println!(
                "{}",
                json!({"error":"queue_unavailable","enqueue_loss":loss_json(loss)})
            );
        }
        fail(&e.to_string())
    });
    if output.json {
        println!(
            "{}",
            json!({"device":{"hostname":s.hostname,"id":s.device_id},"version":VERSION,"server":server,
            "agents":agents.into_iter().collect::<std::collections::BTreeMap<_,_>>(),
            "queue":{"pending":s.queued,"delayed":s.delayed,"failed":s.failed},
            "enqueue_loss":loss_json(loss),"last_delivery_at_ms":s.last_delivery_at,"last_error":s.last_error})
        );
        return;
    }
    println!(
        "Device: {}\nID: {}\nVersion: {VERSION}\nServer: {server}",
        s.hostname.as_deref().unwrap_or("unknown"),
        s.device_id
    );
    for (agent, ok) in agents {
        println!("{agent}: {}", if ok { "configured" } else { "check hooks" });
    }
    println!(
        "queued: {}\nfailed: {}\nwaiting for retry: {}",
        s.queued, s.failed, s.delayed
    );
    if let Some(ms) = s.last_delivery_at {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        println!("Last delivery: {} seconds ago", (now - ms).max(0) / 1000);
    } else {
        println!("Last delivery: unknown");
    }
    if let Some(error) = s.last_error {
        println!("last error: {error}");
    }
}

fn main() {
    let action = Cli::parse().command;
    let home = geared::home();
    let user = geared::user_home();
    match action {
        Action::Completions { shell } => {
            clap_complete::generate(shell, &mut Cli::command(), "geared", &mut std::io::stdout())
        }
        Action::Config(command) => {
            let path = home.join("config.json");
            match command {
                Config::Path => println!("{}", path.display()),
                Config::Set { server, .. } => {
                    install::set_server(&home, &user, &current_exe(), &server)
                        .unwrap_or_else(|e| fail(&e));
                    println!("Server: {server}");
                }
                Config::Get { .. } => println!("{}", target(&read_config(&home))),
                Config::Show => {
                    let config = read_config(&home);
                    println!(
                        "Server: {}\nToken: {}",
                        target(&config),
                        if config["token"].is_string() {
                            "configured"
                        } else {
                            "not configured"
                        }
                    );
                }
            }
        }
        Action::Hook(args) => {
            let opts = hook_target(args, &read_config(&home));
            let input = match geared::read_hook(&home, std::io::stdin().lock()) {
                Ok(input) => input,
                Err(error) => {
                    eprintln!("geared: {error}. Event lost. Run geared doctor.");
                    return;
                }
            };
            match geared::queue_event(&home, &input, &opts) {
                Ok(Some(_)) => start_sync(),
                Ok(None) => (),
                Err(e) => {
                    eprintln!("geared: cannot queue event: {e}. Event lost. Run geared doctor.")
                }
            }
        }
        Action::Install {
            server,
            agent,
            token,
            token_stdin,
            browser,
            dry_run,
        } => {
            let config = read_config(&home);
            let server = server
                .as_deref()
                .or(config["server"].as_str())
                .unwrap_or_else(|| {
                    if !doctor::agents(&user).is_empty() || home.join("events.db").exists() {
                        fail("missing config.json for an existing installation. Specify --server.");
                    }
                    DEFAULT_SERVER
                });
            if browser && server != DEFAULT_SERVER {
                fail("Use --browser only with https://ingest.geared.team.");
            }
            let token = if browser && !dry_run {
                Some(browser::sign_in().unwrap_or_else(|e| fail(e)))
            } else if token_stdin {
                Some(stdin_token())
            } else {
                token.map(token_value)
            };
            let agent = agent.map(|v| v.replace('-', "_"));
            let files = install::install_selected(
                &home,
                &user,
                &current_exe(),
                server,
                token.as_deref().or_else(|| {
                    config["token"]
                        .as_str()
                        .filter(|_| config["server"] == server)
                }),
                agent.as_deref(),
                dry_run,
            )
            .unwrap_or_else(|e| fail(&e));
            println!("Server: {server}");
            let verb = if dry_run {
                "Would configure"
            } else {
                "Configured"
            };
            println!("{verb} {}", home.join("config.json").display());
            for file in &files {
                println!("{verb} {}", file.display());
            }
            if !dry_run && files.iter().any(|f| f.ends_with(".codex/hooks.json")) {
                println!("Open /hooks in Codex to trust new hooks.");
            }
        }
        Action::Status(output) => status(&home, output),
        Action::Doctor(output) => {
            let mut checks = doctor::check(&home, &user);
            let loss = geared::Status::enqueue_loss(&home);
            if let Some((code, _)) = loss {
                let advice = match code {
                    "input_too_large" => "Keep hook input at or below 4 MiB.",
                    "input_read_failed" => "Check the hook input and its UTF-8 encoding.",
                    _ => "Check disk space and queue permissions.",
                };
                checks.push((format!("Lost hook event ({code}). {advice} Remove enqueue-loss from the Geared data directory after review."), false));
            }
            let ok = checks.iter().all(|(_, ok)| *ok);
            if output.json {
                let rows: Vec<_> = checks
                    .iter()
                    .map(|(name, passed)| json!({"check":name,"ok":passed}))
                    .collect();
                println!(
                    "{}",
                    json!({"ok":ok,"checks":rows,"enqueue_loss":loss_json(loss)})
                );
            } else {
                for (name, passed) in checks {
                    println!("{}  {name}", if passed { "PASS" } else { "FAIL" });
                }
            }
            if !ok {
                std::process::exit(1);
            }
        }
        Action::Retry {
            dry_run: true,
            output,
        } => {
            let count = geared::retry_count(&home).unwrap_or_else(|e| fail(&e.to_string()));
            if output.json {
                println!("{}", json!({"dry_run":true,"eligible":count}));
            } else {
                println!("Would attempt to send {count} events.");
            }
        }
        Action::Sync(ref output) | Action::Retry { ref output, .. } => {
            let run = if matches!(action, Action::Sync(_)) {
                geared::sync
            } else {
                geared::retry
            };
            let (r, error) = run(&home, &geared::SyncOptions::default())
                .and_then(|r| Ok((r, geared::Status::outstanding_error(&home)?)))
                .unwrap_or_else(|e| {
                    if output.json {
                        println!("{}", json!({"ok":false,"error":"sync_failed"}));
                    }
                    fail(&e.to_string())
                });
            let ok = r.rejected == 0 && r.left == 0 && error.is_none();
            if output.json {
                println!(
                    "{}",
                    json!({"sent":r.sent,"rejected":r.rejected,"left":r.left,"ok":ok,"last_error":error})
                );
            } else {
                println!("sent {}, rejected {}, left {}", r.sent, r.rejected, r.left);
                if let Some(error) = error {
                    eprintln!("geared: undelivered events: {error}. Run geared status.");
                }
            }
            if !ok {
                std::process::exit(1);
            }
        }
        Action::Version => println!("{VERSION}"),
        Action::Update => {
            if geared::install::homebrew_prefix(&current_exe()).is_some() {
                println!("This client came from Homebrew. Run: brew upgrade geared-cli");
                return;
            }
            let Some(target) = update::target() else {
                fail("Geared has no client for this OS and CPU.");
            };
            match update::update(update::RELEASES, &current_exe(), VERSION, target) {
                Ok(Updated::Current(version)) => {
                    println!("geared {version} is the newest release.")
                }
                Ok(Updated::Replaced(old, new)) => println!("Updated geared from {old} to {new}."),
                Err(e) => fail(&e),
            }
        }
    }
}
fn fail(message: &str) -> ! {
    eprintln!("geared: {message}");
    std::process::exit(1);
}

fn current_exe() -> std::path::PathBuf {
    std::env::current_exe().unwrap_or_else(|e| fail(&format!("cannot find this binary: {e}")))
}

/// Starts `geared sync` in its own process group, with no shared input or
/// output, so the agent does not wait for it and does not stop it.
fn start_sync() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut cmd = Command::new(exe);
    cmd.arg("sync")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    detach(&mut cmd);
    let _ = cmd.spawn();
}

#[cfg(unix)]
fn detach(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    cmd.process_group(0);
}

#[cfg(windows)]
fn detach(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_override_does_not_forward_the_saved_token() {
        let config = json!({"server":"https://example.com","token":"gt_secret"});
        let options = |extra: &[&str]| {
            let Action::Hook(args) = Cli::try_parse_from(
                ["geared", "hook", "--agent", "claude_code"]
                    .into_iter()
                    .chain(extra.iter().copied()),
            )
            .unwrap()
            .command
            else {
                unreachable!()
            };
            hook_target(args, &config)
        };
        assert_eq!(options(&["--server=https://other.invalid"]).token, None);
        assert_eq!(
            options(&["--server", "https://other.invalid", "--token", "gt_other"])
                .token
                .as_deref(),
            Some("gt_other")
        );
        assert_eq!(options(&[]).token.as_deref(), Some("gt_secret"));
    }
}
