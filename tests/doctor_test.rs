#[path = "../src/doctor.rs"]
mod doctor;

use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::Duration,
};

struct Home(PathBuf);
impl Home {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "geared-doctor-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn check(&self) -> Vec<(String, bool)> {
        doctor::check(&self.0.join(".geared"), &self.0)
    }
    fn install(&self, server: &str, token: Option<&str>) {
        geared::install::install(
            &self.0.join(".geared"),
            &self.0,
            Path::new("/test path/geared"),
            server,
            token,
        )
        .unwrap();
    }
}
impl Drop for Home {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn server(
    status: &'static str,
    body: &'static str,
    headers: String,
) -> (String, thread::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let worker = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut reader = BufReader::new(&socket);
        let mut request = String::new();
        while !request.ends_with("\r\n\r\n") {
            assert_ne!(reader.read_line(&mut request).unwrap(), 0);
        }
        assert!(request.starts_with("POST /v1/hooks/batch HTTP/1.1\r\n"));
        let request = request.to_ascii_lowercase();
        assert!(request.contains("\r\ncontent-type: application/json\r\n"));
        assert!(request.contains("\r\ncontent-length: 13\r\n"));
        let mut bytes = [0; 13];
        reader.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, br#"{"events":[]}"#);
        write!(socket,"HTTP/1.1 {status}\r\n{headers}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
        request
    });
    (url, worker)
}

const EMPTY_BATCH: &str = r#"{"error":"Send 1 to 100 events with unique nonempty string IDs."}"#;

#[test]
fn installed_agents_pass_without_creating_a_queue() {
    for token in [Some("gt_private"), None] {
        let home = Home::new();
        fs::create_dir(home.0.join(".codex")).unwrap();
        let (url, worker) = server("400 Bad Request", EMPTY_BATCH, String::new());
        home.install(&url, token);
        let checks = home.check();
        assert!(checks.iter().all(|(_, ok)| *ok), "{checks:?}");
        let request = worker.join().unwrap();
        assert_eq!(request.contains("authorization:"), token.is_some());
        if token.is_some() {
            assert!(request.contains("authorization: bearer gt_private\r\n"));
        }
        assert_eq!(fs::read_dir(home.0.join(".geared")).unwrap().count(), 1);
    }
}

#[test]
fn reports_broken_settings_and_rejected_credentials_without_disclosing_them() {
    let home = Home::new();
    fs::create_dir(home.0.join(".codex")).unwrap();
    let (url, worker) = server("401 Unauthorized", r#"{"error":"private"}"#, String::new());
    home.install(&url, Some("gt_private"));
    for file in [
        ".claude/settings.json",
        ".codex/hooks.json",
        ".codex/config.toml",
    ] {
        let path = home.0.join(file);
        let text = fs::read_to_string(&path)
            .unwrap()
            .replacen("hook --agent", "hook --wrong", 1)
            .replacen("gt_private", "wrong", 1);
        fs::write(path, text).unwrap();
    }
    let checks = home.check();
    assert!(!format!("{checks:?}").contains("private"));
    for label in [
        "Claude Code hooks",
        "Codex hooks",
        "Claude Code OpenTelemetry",
        "Codex OpenTelemetry",
        "Server and authentication (HTTP 401)",
    ] {
        assert!(checks.contains(&(label.into(), false)), "{checks:?}");
    }
    worker.join().unwrap();
}

#[test]
fn refuses_redirects_and_unrelated_bad_requests() {
    let destination = TcpListener::bind("127.0.0.1:0").unwrap();
    destination.set_nonblocking(true).unwrap();
    for status in ["307 Temporary Redirect", "400 Bad Request"] {
        let home = Home::new();
        let (url, worker) = server(
            status,
            "{}",
            format!(
                "Location: http://{}/private\r\n",
                destination.local_addr().unwrap()
            ),
        );
        home.install(&url, Some("gt_private"));
        let checks = home.check();
        assert!(checks
            .iter()
            .any(|(label, ok)| label.starts_with("Server") && !ok));
        assert!(!checks
            .iter()
            .any(|(label, _)| label.contains("private") || label.contains("Codex")));
        worker.join().unwrap();
        assert_eq!(
            destination.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
}

#[test]
fn invalid_configuration_and_unwritable_queue_stay_unchanged() {
    let home = Home::new();
    let dir = home.0.join(".geared");
    assert!(home
        .check()
        .contains(&("Local configuration".into(), false)));
    assert!(!dir.exists());
    fs::create_dir(&dir).unwrap();
    fs::write(
        dir.join("config.json"),
        r#"{"server":"bad","token":"private"}"#,
    )
    .unwrap();
    fs::write(dir.join("events.db"), b"untouched").unwrap();
    fs::create_dir(dir.join("events.db-wal")).unwrap();
    let checks = home.check();
    assert!(checks.contains(&("Queue writability".into(), false)));
    assert!(!checks
        .iter()
        .any(|(label, _)| label.contains("private") || label.starts_with("Server")));
    assert_eq!(fs::read(dir.join("events.db")).unwrap(), b"untouched");
}

#[test]
fn codex_alone_passes_and_unrelated_hooks_do_not_count() {
    let home = Home::new();
    let (url, worker) = server("400 Bad Request", EMPTY_BATCH, String::new());
    geared::install::install_selected(
        &home.0.join(".geared"),
        &home.0,
        Path::new("/bin/geared"),
        &url,
        None,
        Some("codex"),
        false,
    )
    .unwrap();
    fs::create_dir(home.0.join(".claude")).unwrap();
    fs::write(
        home.0.join(".claude/settings.json"),
        r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"other"}]}]}}"#,
    )
    .unwrap();
    assert_eq!(doctor::agents(&home.0), vec![("Codex", true)]);
    let checks = home.check();
    assert!(checks.iter().all(|(_, ok)| *ok), "{checks:?}");
    worker.join().unwrap();
    fs::remove_file(home.0.join(".codex/hooks.json")).unwrap();
    assert!(doctor::agents(&home.0).is_empty());
    assert!(home
        .check()
        .contains(&("No Geared hooks found".into(), false)));
}

#[test]
fn failed_hook_keeps_previous_events_and_reports_loss_after_recovery() {
    use std::process::{Command, Stdio};
    let home = Home::new();
    let dir = home.0.join(".geared");
    let (url, worker) = server("400 Bad Request", EMPTY_BATCH, String::new());
    home.install(&url, Some("gt_private"));
    let command = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_geared"));
        cmd.current_dir(&home.0)
            .env("HOME", &home.0)
            .env("GEARED_HOME", &dir)
            .args(args);
        cmd
    };
    let opts = geared::HookOptions {
        server: url,
        agent: "claude_code".into(),
        token: None,
        team: None,
        user_home: home.0.clone(),
    };
    let event = r#"{"hook_event_name":"Stop","session_id":"test"}"#;
    let enqueue = || geared::queue_event(&dir, event, &opts).unwrap().unwrap();
    let first = enqueue();
    assert_eq!(geared::Status::enqueue_loss(&dir), None);
    let db = rusqlite::Connection::open(dir.join("events.db")).unwrap();
    db.execute_batch("CREATE TRIGGER stop_insert BEFORE INSERT ON events BEGIN SELECT RAISE(FAIL, 'write failed'); END;").unwrap();
    let mut hook = command(&["hook", "--agent", "claude_code"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    hook.stdin
        .take()
        .unwrap()
        .write_all(event.as_bytes())
        .unwrap();
    let output = hook.wait_with_output().unwrap();
    assert!(output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("Event lost"));
    db.execute_batch("DROP TRIGGER stop_insert").unwrap();
    assert_eq!(
        db.query_row("SELECT id FROM events", [], |r| r.get::<_, String>(0))
            .unwrap(),
        first
    );
    enqueue();
    let status = command(&["status", "--json"]).output().unwrap();
    let state: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(state["queue"]["pending"], 2);
    assert_eq!(state["enqueue_loss"]["code"], "enqueue_failed");
    assert!(state["enqueue_loss"]["at_ms"].as_i64().unwrap() > 0);
    let doctor = command(&["doctor", "--json"]).output().unwrap();
    worker.join().unwrap();
    assert_eq!(doctor.status.code(), Some(1));
    let report: serde_json::Value = serde_json::from_slice(&doctor.stdout).unwrap();
    assert_eq!(report["enqueue_loss"], state["enqueue_loss"]);
    assert!(report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["check"] == "Queue writability" && c["ok"] == true));
}

#[test]
fn hook_reports_a_truncated_input_even_when_the_prefix_is_valid() {
    let home = Home::new();
    let dir = home.0.join(".geared");
    let mut input = br#"{"hook_event_name":"Stop","session_id":"test"}"#.to_vec();
    input.resize(4 * 1024 * 1024, b' ');
    assert_eq!(
        geared::read_hook(&dir, input.as_slice()).unwrap().len(),
        input.len()
    );
    assert_eq!(geared::Status::enqueue_loss(&dir), None);
    input.push(b' ');
    let err = geared::read_hook(&dir, input.as_slice()).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::FileTooLarge);
    assert_eq!(
        geared::Status::enqueue_loss(&dir).unwrap().0,
        "input_too_large"
    );
}
