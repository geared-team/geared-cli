use std::{fs, process::Command};

#[test]
fn invalid_commands_and_previews_do_not_change_the_installation_or_queue() {
    let home = std::env::temp_dir().join(format!("geared-cli-{}", std::process::id()));
    fs::create_dir(&home).unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_geared"))
            .env("HOME", &home)
            .env("GEARED_HOME", home.join(".geared"))
            .args(args)
            .output()
            .unwrap()
    };
    for args in [
        &["retry", "--unknown"][..],
        &["install", "--servr", "https://example.test"],
        &["install", "--server"],
        &[
            "install",
            "--server",
            "https://one",
            "--server",
            "https://two",
        ],
        &["install", "--token", "secret invalid"],
        &["install", "--token-stdin", "--token", "secret"],
        &["hook", "--agent", "invalid"],
        &["config", "set", "server", "bad"],
        &["update", "--unexpected"],
    ] {
        let output = run(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(!String::from_utf8_lossy(&output.stderr).contains("secret"));
        assert!(output.stdout.is_empty());
    }
    for args in [
        &["install", "--agent", "codex", "--dry-run"][..],
        &["install", "--help"],
        &["retry", "--dry-run", "--json"],
        &["help", "config", "set"],
    ] {
        assert!(run(args).status.success(), "{args:?}");
    }
    assert_eq!(fs::read_dir(&home).unwrap().count(), 0);
    fs::remove_dir(home).unwrap();
}

#[test]
fn reinstalling_a_renamed_binary_keeps_one_hook_per_event() {
    let home = std::env::temp_dir().join(format!("geared-renamed-{}", std::process::id()));
    fs::create_dir(&home).unwrap();
    let bin = home.join("downloaded client");
    fs::copy(env!("CARGO_BIN_EXE_geared"), &bin).unwrap();
    let run = |args: &[&str]| {
        Command::new(&bin)
            .env("HOME", &home)
            .env("GEARED_HOME", home.join(".geared"))
            .args(args)
            .output()
            .unwrap()
    };
    for _ in 0..2 {
        assert!(run(&["install", "--agent", "codex"]).status.success());
    }
    let hooks: serde_json::Value =
        serde_json::from_slice(&fs::read(home.join(".codex/hooks.json")).unwrap()).unwrap();
    assert_eq!(hooks["hooks"]["Stop"].as_array().unwrap().len(), 1);
    let status: serde_json::Value =
        serde_json::from_slice(&run(&["status", "--json"]).stdout).unwrap();
    assert_eq!(status["agents"]["Codex"], true);
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn sync_distinguishes_outstanding_rejections_from_resolved_errors() {
    let home = std::env::temp_dir().join(format!("geared-sync-{}", std::process::id()));
    fs::create_dir(&home).unwrap();
    geared::status(&home).unwrap();
    let db = rusqlite::Connection::open(home.join("events.db")).unwrap();
    db.execute_batch(
        "INSERT INTO destinations VALUES(1,'http://127.0.0.1','');
         INSERT INTO events(destination,payload,due,error) VALUES(1,'{}',NULL,'HTTP 401');
         INSERT INTO delivery_errors VALUES(x'00','HTTP 413',1);",
    )
    .unwrap();
    let sync = || {
        let output = Command::new(env!("CARGO_BIN_EXE_geared"))
            .env("HOME", &home)
            .env("GEARED_HOME", &home)
            .args(["sync", "--json"])
            .output()
            .unwrap();
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        (output.status.code(), report)
    };
    let (code, report) = sync();
    assert_eq!(code, Some(1));
    assert_eq!(report["last_error"], "HTTP 401");
    db.execute("DELETE FROM events", []).unwrap();
    let (code, report) = sync();
    assert_eq!(code, Some(0));
    assert_eq!(report["ok"], true);
    assert!(report["last_error"].is_null());
    drop(db);
    fs::remove_dir_all(home).unwrap();
}
