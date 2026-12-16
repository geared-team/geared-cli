//! geared install [--server URL] [--token TOKEN]
//!     Saves the server and the token in ~/.geared/config.json and adds the
//!     Geared hooks to Claude Code, and to Codex when ~/.codex exists.
//!     Without --server, the server is https://ingest.geared.team.
//! geared hook --agent claude_code|codex [--server URL] [--team NAME] [--token TOKEN]
//!     Reads a hook event on stdin, keeps only the fields that Geared uses
//!     and queues them. The server and the token come from the flags, else
//!     from the config. Without both, the server is https://ingest.geared.team. Always exits 0, so the agent never sees an error.
//! geared sync
//!     Sends the queued events to the server, with retries.
//! geared retry
//!     Retries failed and delayed events now.
//! geared status
//!     Shows the queued and failed events and the last error.
//! geared update
//!     Replaces this binary with the client of the newest GitHub release of
//!     geared-team/geared-cli, when that release is newer. It needs access
//!     to github.com. A Homebrew binary does not change: Homebrew updates it.
//! geared version
//!     Shows the version.

use geared::install::{read_config, DEFAULT_SERVER};
use geared::update::{self, Updated, VERSION};
use std::io::Read;
use std::process::{Command, Stdio};

const USAGE: &str = "usage: geared install [--server URL] [--token TOKEN] | geared hook --agent AGENT [--server URL] [--team NAME] [--token TOKEN] | geared sync | geared retry | geared status | geared update | geared version";

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .cloned()
        .filter(|v| !v.is_empty())
}

fn fail(message: &str) -> ! {
    eprintln!("geared: {message}");
    std::process::exit(1);
}

fn current_exe() -> std::path::PathBuf {
    std::env::current_exe().unwrap_or_else(|e| fail(&format!("cannot find this binary: {e}")))
}

fn hook_target(args: &[String], config: &serde_json::Value) -> (String, Option<String>) {
    let saved = |key: &str| config[key].as_str().map(String::from);

    let configured = saved("server").unwrap_or_else(|| DEFAULT_SERVER.to_owned());
    let server = arg(args, "--server").unwrap_or_else(|| configured.clone());
    let token = arg(args, "--token").or_else(|| {
        if configured.trim_end_matches('/') == server.trim_end_matches('/') {
            saved("token")
        } else {
            None
        }
    });

    (server, token)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let home = geared::home();
    let config = read_config(&home);
    match args.get(1).map(String::as_str) {
        Some("hook") => {
            let (server, token) = hook_target(&args, &config);
            let opts = geared::HookOptions {
                agent: arg(&args, "--agent").unwrap_or_default(),
                server,
                team: arg(&args, "--team"),
                token,
                user_home: geared::user_home(),
            };
            let mut input = String::new();
            let _ = std::io::stdin()
                .take(4 * 1024 * 1024)
                .read_to_string(&mut input);
            match geared::queue_event(&home, &input, &opts) {
                Ok(Some(_)) => start_sync(),
                Ok(None) => (),
                Err(e) => eprintln!("geared: cannot queue event: {e}"),
            }
        }
        Some("install") => {
            let server = arg(&args, "--server").unwrap_or_else(|| DEFAULT_SERVER.to_string());
            let token = arg(&args, "--token");
            let user_home = geared::user_home();
            match geared::install::install(
                &home,
                &user_home,
                &current_exe(),
                &server,
                token.as_deref(),
            ) {
                Ok(files) => {
                    println!(
                        "Saved the server in {}.",
                        home.join("config.json").display()
                    );
                    for file in &files {
                        println!("Configured Geared in {}.", file.display());
                    }
                    if files.iter().any(|f| f.ends_with(".codex/hooks.json")) {
                        println!("Codex runs a new hook only after you trust it. Open /hooks in Codex once.");
                    }
                }
                Err(e) => fail(&e),
            }
        }
        Some("update") => {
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
        Some("version") => println!("{VERSION}"),
        Some(command @ ("sync" | "retry")) => {
            let run = if command == "retry" {
                geared::retry
            } else {
                geared::sync
            };
            match run(&home, &geared::SyncOptions::default()) {
                Ok(r) => println!("sent {}, rejected {}, left {}", r.sent, r.rejected, r.left),
                Err(e) => fail(&e.to_string()),
            }
        }
        Some("status") => {
            let geared::Status {
                queued,
                failed,
                delayed,
                last_error,
            } = geared::status(&home).unwrap_or_else(|e| fail(&e.to_string()));
            println!("queued: {queued}\nfailed: {failed}\nwaiting for retry: {delayed}");
            if let Some(last) = last_error {
                println!("last error: {last}");
            }
        }
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    }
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
        let config = serde_json::json!({"server":"https://example.com","token":"gt_secret"});
        let mut args = vec!["--server".into(), "https://other.invalid".into()];
        assert_eq!(hook_target(&args, &config).1, None);
        args.extend(["--token".into(), "gt_other".into()]);
        assert_eq!(hook_target(&args, &config).1.as_deref(), Some("gt_other"));
        assert_eq!(hook_target(&[], &config).1.as_deref(), Some("gt_secret"));
    }
}
