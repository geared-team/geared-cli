use geared::install::{
    geared_hook, hook_events, install, install_selected, read_config, server_url, set_server,
};
use geared::update::{update, Updated};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("geared-install-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn read(path: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

/// The Geared commands on each event of a hooks file.
fn geared_commands(file: &Value) -> HashMap<String, Vec<String>> {
    file["hooks"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(event, groups)| {
            let commands = groups
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|g| g["hooks"].as_array().unwrap())
                .filter_map(|h| h["command"].as_str())
                .filter(|c| geared_hook(c))
                .map(String::from)
                .collect();
            (event.clone(), commands)
        })
        .collect()
}

#[test]
fn selected_install_previews_only_the_requested_agent() {
    let user = temp_dir("selected");
    let home = user.join(".geared");
    let exe = user.join("geared");
    let run =
        |agent, dry| install_selected(&home, &user, &exe, "https://old", None, Some(agent), dry);
    assert!(run("other", false).is_err());
    let codex = [
        user.join(".codex/hooks.json"),
        user.join(".codex/config.toml"),
    ];
    assert_eq!(run("codex", true).unwrap(), codex);
    assert_eq!(fs::read_dir(&user).unwrap().count(), 0);
    assert_eq!(run("codex", false).unwrap(), codex);
    assert!(!user.join(".claude").exists());
    fs::write(&codex[1], "[broken").unwrap();
    assert!(run("codex", true).is_err());
    assert_eq!(
        run("claude_code", false).unwrap(),
        [user.join(".claude/settings.json")]
    );
    assert_eq!(fs::read_to_string(&codex[1]).unwrap(), "[broken");
    assert!(!codex[0].with_added_extension("before-geared").exists());
}

#[test]
fn selected_agent_reuses_the_shared_token_only_for_the_same_server() {
    let user = temp_dir("shared-token");
    let home = user.join(".geared");
    let exe = user.join("geared");
    install(&home, &user, &exe, "https://old", Some("gt_old")).unwrap();
    let codex = user.join(".codex/config.toml");
    let run =
        |server| install_selected(&home, &user, &exe, server, None, Some("codex"), false).unwrap();
    run("https://old/");
    assert_eq!(read_config(&home).unwrap()["token"], "gt_old");
    assert_eq!(
        fs::read_to_string(&codex)
            .unwrap()
            .matches("Bearer gt_old")
            .count(),
        2
    );
    run("https://new");
    assert_eq!(read_config(&home).unwrap(), json!({"server":"https://new"}));
    assert!(!fs::read_to_string(&codex).unwrap().contains("gt_old"));
    let claude = read(&user.join(".claude/settings.json"));
    assert_eq!(claude["env"]["OTEL_EXPORTER_OTLP_ENDPOINT"], "https://new");
    assert!(claude["env"].get("OTEL_EXPORTER_OTLP_HEADERS").is_none());
}

#[test]
fn server_changes_clear_credentials_only_when_the_destination_changes() {
    let user = temp_dir("server-change");
    let home = user.join(".geared");
    let exe = user.join("geared");
    fs::create_dir(user.join(".codex")).unwrap();
    install(&home, &user, &exe, "https://old", Some("gt_secret")).unwrap();
    let claude = user.join(".claude/settings.json");
    let codex = user.join(".codex/config.toml");
    set_server(&home, &user, &exe, "https://old/").unwrap();
    assert_eq!(read_config(&home).unwrap()["token"], "gt_secret");
    for path in [&claude, &codex] {
        assert!(fs::read_to_string(path).unwrap().contains("gt_secret"));
    }
    set_server(&home, &user, &exe, "https://new/").unwrap();
    assert_eq!(
        read_config(&home).unwrap(),
        json!({"server": "https://new"})
    );
    let env = &read(&claude)["env"];
    assert_eq!(env["OTEL_EXPORTER_OTLP_ENDPOINT"], "https://new");
    assert!(env.get("OTEL_EXPORTER_OTLP_HEADERS").is_none());
    let doc = fs::read_to_string(codex)
        .unwrap()
        .parse::<toml_edit::DocumentMut>()
        .unwrap();
    for (key, signal) in [("exporter", "logs"), ("metrics_exporter", "metrics")] {
        let http = &doc["otel"][key]["otlp-http"];
        assert_eq!(
            http["endpoint"].as_str().unwrap(),
            format!("https://new/v1/{signal}")
        );
        assert!(http.get("headers").is_none());
    }
}

#[test]
fn server_changes_skip_agents_without_geared_hooks_and_reject_invalid_config() {
    let user = temp_dir("server-unmanaged");
    let home = user.join(".geared");
    let exe = user.join("geared");
    let config = home.join("config.json");
    fs::create_dir(user.join(".claude")).unwrap();
    let settings = user.join(".claude/settings.json");
    let before = r#"{"env":{"OTEL_EXPORTER_OTLP_ENDPOINT":"https://other"}}"#;
    fs::write(&settings, before).unwrap();
    set_server(&home, &user, &exe, "https://new").unwrap();
    assert_eq!(read_config(&home).unwrap(), json!({"server":"https://new"}));
    assert_eq!(fs::read_to_string(&settings).unwrap(), before);
    assert!(!user.join(".codex").exists());
    for bad in ["{", "[]", r#"{"server":3}"#, r#"{"token":[]}"#] {
        fs::write(&config, bad).unwrap();
        assert!(set_server(&home, &user, &exe, "https://new").is_err());
        assert_eq!(fs::read_to_string(&config).unwrap(), bad);
    }
}

#[test]
fn invalid_codex_settings_stop_all_writes() {
    let user = temp_dir("preflight");
    let home = user.join(".geared");
    let exe = user.join("geared");
    fs::create_dir(user.join(".codex")).unwrap();
    install(&home, &user, &exe, "https://old", Some("gt_old")).unwrap();
    let settings = user.join(".claude/settings.json");
    let before = fs::read(&settings).unwrap();
    fs::write(user.join(".codex/config.toml"), "[broken").unwrap();
    assert!(set_server(&home, &user, &exe, "https://new").is_err());
    fs::write(user.join(".codex/config.toml"), "").unwrap();
    fs::write(
        user.join(".codex/hooks.json"),
        r#"{"hooks":{"Stop":[false]}}"#,
    )
    .unwrap();
    assert!(set_server(&home, &user, &exe, "https://new").is_err());
    for dry in [true, false] {
        assert!(install_selected(&home, &user, &exe, "https://new", None, None, dry).is_err());
    }
    assert_eq!(fs::read(&settings).unwrap(), before);
    assert!(!settings.with_added_extension("before-geared").exists());
    assert_eq!(
        read_config(&home).unwrap(),
        json!({"server":"https://old","token":"gt_old"})
    );
}

#[test]
fn install_keeps_other_hooks_and_keys_and_runs_again_without_duplicates() {
    let dir = temp_dir("merge");
    let (home, user) = (dir.join("geared"), dir.join("user"));
    fs::create_dir_all(user.join(".claude")).unwrap();
    // A path with a space, so the command needs quotes.
    let exe = dir.join("my bin/geared");
    let settings = user.join(".claude/settings.json");
    let before = json!({
        "model": "opus",
        "env": { "A": "1" },
        "hooks": {
            "Stop": [{ "hooks": [{ "type": "command", "command": "/usr/local/bin/geared hook --agent claude_code --server http://old" }] }],
            "Elicitation": [{ "hooks": [{ "type": "command", "command": "geared hook --agent claude_code" }] }],
            "PostToolUse": [
                { "matcher": "Bash", "hooks": [
                    { "type": "command", "command": "lint.sh" },
                    { "type": "command", "command": "geared hook --agent claude_code --server http://old --token gt_old" }
                ] },
                { "hooks": [] }
            ],
            "PreToolUse": [{ "hooks": [{ "type": "command", "command": "guard.sh" }] }],
            "SessionEnd": []
        },
        "permissions": { "allow": [] }
    });
    let original = serde_json::to_string_pretty(&before).unwrap();
    fs::write(&settings, &original).unwrap();

    let changed = install(
        &home,
        &user,
        &exe,
        "https://geared.example/",
        Some("gt_new"),
    )
    .unwrap();
    assert_eq!(changed, vec![settings.clone()]);

    let after = read(&settings);
    // Other keys stay, in their order.
    let keys: Vec<&String> = after.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["model", "env", "hooks", "permissions"]);
    assert_eq!(after["env"]["A"], json!("1"));
    assert_eq!(after["env"]["CLAUDE_CODE_ENABLE_TELEMETRY"], json!("1"));
    assert_eq!(after["env"]["OTEL_LOGS_EXPORTER"], json!("otlp"));
    assert_eq!(after["env"]["OTEL_METRICS_EXPORTER"], json!("otlp"));
    assert_eq!(after["env"]["OTEL_LOG_TOOL_DETAILS"], json!("1"));
    // Other hooks stay. The group that had only the old Geared hook went
    // away, as did the event that only Geared used. The empty group of the
    // person stays.
    assert_eq!(after["hooks"]["PreToolUse"], before["hooks"]["PreToolUse"]);
    assert_eq!(
        after["hooks"]["PostToolUse"][0],
        json!({ "matcher": "Bash", "hooks": [{ "type": "command", "command": "lint.sh" }] })
    );
    assert_eq!(after["hooks"]["PostToolUse"][1], json!({ "hooks": [] }));
    assert_eq!(after["hooks"]["Stop"].as_array().unwrap().len(), 1);
    // The events keep their order, and the new ones come after them.
    let events: Vec<&String> = after["hooks"].as_object().unwrap().keys().collect();
    assert_eq!(
        events,
        [
            "Stop",
            "PostToolUse",
            "PreToolUse",
            "SessionEnd",
            "UserPromptSubmit",
            "SessionStart",
            "SubagentStart",
            "SubagentStop",
            "PermissionRequest",
            "Interrupt",
            "PreCompact",
            "PostCompact",
            "Notification",
            "PostToolUseFailure",
            "StopFailure"
        ]
    );

    let command = format!("'{}' hook --agent claude_code", exe.display());
    let commands = geared_commands(&after);
    let events = hook_events("claude_code");
    assert_eq!(
        commands.values().filter(|c| !c.is_empty()).count(),
        events.len()
    );
    for event in &events {
        assert_eq!(commands[*event], vec![command.clone()], "{event}");
    }
    assert_eq!(after["hooks"]["Stop"][0]["hooks"][0]["timeout"], json!(3));

    // The backup is the file before Geared, and no Codex file appears.
    assert_eq!(
        fs::read_to_string(user.join(".claude/settings.json.before-geared")).unwrap(),
        original
    );
    assert!(!user.join(".codex").exists());

    // The config holds the server and the token, and only the person can read it.
    assert_eq!(
        read_config(&home).unwrap(),
        json!({ "server": "https://geared.example", "token": "gt_new" })
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(home.join("config.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    // A second run gives the same file and keeps the first backup.
    let first = fs::read_to_string(&settings).unwrap();
    install(&home, &user, &exe, "https://geared.example", Some("gt_new")).unwrap();
    assert_eq!(fs::read_to_string(&settings).unwrap(), first);
    assert_eq!(
        fs::read_to_string(user.join(".claude/settings.json.before-geared")).unwrap(),
        original
    );
}

#[test]
fn install_refuses_a_server_that_is_not_a_url_and_writes_nothing() {
    let dir = temp_dir("bad-server");
    let (home, user) = (dir.join("geared"), dir.join("user"));
    for bad in [
        "https:://app.geared.team",
        "https://user:secret@app.geared.team",
        "https://app.geared.team/#fragment",
        "app.geared.team",
        "ftp://app.geared.team",
        "https://app.geared.team/setup",
        "https://",
    ] {
        assert!(
            install(&home, &user, &dir.join("geared"), bad, None).is_err(),
            "{bad}"
        );
    }
    assert!(!home.join("config.json").exists());
    assert!(!user.join(".claude/settings.json").exists());

    assert_eq!(
        server_url(" https://app.geared.team/ ").unwrap(),
        "https://app.geared.team"
    );
    assert_eq!(
        server_url("http://127.0.0.1:4000").unwrap(),
        "http://127.0.0.1:4000"
    );
}

#[test]
fn install_points_claude_code_telemetry_at_the_server_and_sends_the_token_only_when_there_is_one() {
    let dir = temp_dir("telemetry");
    let (home, user) = (dir.join("geared"), dir.join("user"));
    fs::create_dir_all(user.join(".codex")).unwrap();
    let exe = dir.join("geared");
    let settings = user.join(".claude/settings.json");

    install(
        &home,
        &user,
        &exe,
        "https://geared.example/",
        Some("gt_abc"),
    )
    .unwrap();
    let env = read(&settings)["env"].clone();
    assert_eq!(
        env["OTEL_EXPORTER_OTLP_ENDPOINT"],
        json!("https://geared.example")
    );
    assert_eq!(
        env["OTEL_EXPORTER_OTLP_HEADERS"],
        json!("Authorization=Bearer gt_abc")
    );
    // Codex reads its telemetry from config.toml, so its hooks file gets no env.
    assert!(read(&user.join(".codex/hooks.json")).get("env").is_none());

    let dir = temp_dir("telemetry-open");
    let (home, user) = (dir.join("geared"), dir.join("user"));
    install(&home, &user, &exe, "http://localhost:4000", None).unwrap();
    let env = read(&user.join(".claude/settings.json"))["env"].clone();
    assert_eq!(
        env["OTEL_EXPORTER_OTLP_ENDPOINT"],
        json!("http://localhost:4000")
    );
    assert!(env.get("OTEL_EXPORTER_OTLP_HEADERS").is_none());
}

#[test]
fn install_adds_the_codex_hooks_only_when_codex_is_there() {
    let dir = temp_dir("codex");
    let (home, user) = (dir.join("geared"), dir.join("user"));
    let exe = dir.join("geared");
    install(&home, &user, &exe, "http://127.0.0.1:4000", None).unwrap();
    assert!(!user.join(".codex").exists());
    assert_eq!(
        read_config(&home).unwrap(),
        json!({ "server": "http://127.0.0.1:4000" })
    );
    // No file before, so no backup.
    assert!(!user.join(".claude/settings.json.before-geared").exists());

    fs::create_dir_all(user.join(".codex")).unwrap();
    let hooks = user.join(".codex/hooks.json");
    let guard = json!({"matcher":"shell", "hooks":[{"type":"command","command":"guard.sh"}]});
    let legacy = json!({"hooks":[{"type":"command","command":"geared hook --agent codex"}]});
    let old = json!({"hooks":{
        "PreToolUse":[guard, legacy],
        "PreModelRequest":[legacy],
        "PostModelRequest":[legacy],
        "Interrupt":[{"hooks":[{"type":"command","command":"geared hook --agent codex --server http://old"}]}]
    }});
    fs::write(&hooks, old.to_string()).unwrap();
    let changed = install(&home, &user, &exe, "http://127.0.0.1:4000", None).unwrap();
    assert_eq!(changed[1], user.join(".codex/hooks.json"));
    assert_eq!(changed[2], user.join(".codex/config.toml"));
    let text = fs::read_to_string(&changed[2]).unwrap();
    let doc = text.parse::<toml_edit::DocumentMut>().unwrap();
    let otel = &doc["otel"];
    assert_eq!(otel["log_user_prompt"].as_bool(), Some(false));
    assert_eq!(otel["trace_exporter"].as_str(), Some("none"));
    assert_eq!(otel["tool_result"]["max_bytes"].as_integer(), Some(0));
    for (key, signal) in [("exporter", "logs"), ("metrics_exporter", "metrics")] {
        let http = &otel[key]["otlp-http"];
        assert_eq!(
            http["endpoint"].as_str().unwrap(),
            format!("http://127.0.0.1:4000/v1/{signal}")
        );
        assert_eq!(http["protocol"].as_str(), Some("binary"));
        assert!(http.get("headers").is_none());
    }
    let upgraded = read(&hooks);
    assert_eq!(upgraded["hooks"]["PreToolUse"], json!([guard]));
    let commands = geared_commands(&upgraded);
    let expected = [
        "PostToolUse",
        "UserPromptSubmit",
        "Stop",
        "SessionStart",
        "SessionEnd",
        "SubagentStart",
        "SubagentStop",
        "PermissionRequest",
        "Interrupt",
        "PreCompact",
        "PostCompact",
    ];
    assert_eq!(commands.len(), expected.len() + 1);
    for event in expected {
        assert_eq!(
            commands[event],
            [format!("{} hook --agent codex", exe.display())],
            "{event}"
        );
    }
    let first = fs::read(&hooks).unwrap();
    install(&home, &user, &exe, "http://127.0.0.1:4000", None).unwrap();
    assert_eq!(fs::read(&hooks).unwrap(), first);
    assert_eq!(read(&user.join(".codex/hooks.json.before-geared")), old);
}

#[test]
fn codex_rotates_credentials_and_keeps_the_original_private_backup() {
    let user = temp_dir("codex-otel");
    let home = user.join(".geared");
    fs::create_dir_all(user.join(".codex")).unwrap();
    let path = user.join(".codex/config.toml");
    let run = |token| {
        install(
            &home,
            &user,
            &user.join("geared"),
            "https://geared.example",
            token,
        )
    };
    let backup = path.with_added_extension("before-geared");
    let original = r#"# My settings
model = "gpt-5" # keep
[otel]
environment = 'prod' # keep
log_user_prompt = true
[otel.tool_result]
max_bytes = 2048
"#;
    fs::write(&path, original).unwrap();
    for token in ["gt_old", "gt_new"] {
        run(Some(token)).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains(original.split("log_user_prompt").next().unwrap()));
        let doc = text.parse::<toml_edit::DocumentMut>().unwrap();
        let otel = &doc["otel"];
        assert_eq!(otel["log_user_prompt"].as_bool(), Some(false));
        assert_eq!(otel["tool_result"]["max_bytes"].as_integer(), Some(0));
        for key in ["exporter", "metrics_exporter"] {
            assert_eq!(
                otel[key]["otlp-http"]["headers"]["Authorization"]
                    .as_str()
                    .unwrap(),
                format!("Bearer {token}")
            );
        }
    }
    run(None).unwrap();
    assert!(!fs::read_to_string(&path).unwrap().contains("Bearer"));
    assert_eq!(fs::read_to_string(&backup).unwrap(), original);
    #[cfg(unix)]
    for file in [path, backup] {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[test]
fn codex_refuses_invalid_toml_and_conflicting_exporters_before_writing() {
    let user = temp_dir("codex-conflict");
    let home = user.join(".geared");
    fs::create_dir_all(user.join(".codex")).unwrap();
    let path = user.join(".codex/config.toml");
    let run = |token| {
        install(
            &home,
            &user,
            &user.join("geared"),
            "https://geared.example",
            token,
        )
    };
    for setting in [
        "[broken",
        "exporter = { otlp-http = { endpoint = 'https://other/v1/logs', protocol = 'binary' } }",
        "metrics_exporter = 'statsig'",
        "trace_exporter = { otlp-grpc = { endpoint = 'https://other' } }",
        "headers_helper = 'secret-helper'",
    ] {
        let original = format!("[otel]\n{setting}\n");
        fs::write(&path, &original).unwrap();
        assert!(run(Some("gt_new")).is_err());
        assert!(!home.join("config.json").exists());
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert!(!path.with_added_extension("before-geared").exists());
    }
}

#[test]
fn install_leaves_a_settings_file_that_is_not_json_unchanged() {
    let dir = temp_dir("broken");
    let user = dir.join("user");
    fs::create_dir_all(user.join(".claude")).unwrap();
    let settings = user.join(".claude/settings.json");
    fs::write(&settings, "{ \"model\": ").unwrap();
    let error = install(
        &dir.join("geared"),
        &user,
        &dir.join("geared"),
        "http://x",
        None,
    )
    .unwrap_err();
    assert!(error.contains("is not JSON"), "{error}");
    assert_eq!(fs::read_to_string(&settings).unwrap(), "{ \"model\": ");
    assert!(!user.join(".claude/settings.json.before-geared").exists());
}

/// A real HTTP server on a free port that answers each path from `files`,
/// and 404 for any other path.
fn serve(files: HashMap<String, Vec<u8>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut request = vec![];
            let mut buf = [0; 1024];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => request.extend_from_slice(&buf[..n]),
                }
            }
            let line = String::from_utf8_lossy(&request);
            let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
            let (status, body) = match files.get(&path) {
                Some(body) => ("200 OK", body.clone()),
                None => ("404 Not Found", b"not found".to_vec()),
            };
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&body);
        }
    });
    url
}

fn sha256(bytes: &[u8]) -> String {
    aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn latest(version: &str, sha: &str) -> Vec<u8> {
    json!({
        "version": version,
        // `update` builds the file name from the target and ignores `file`.
        "targets": { "aarch64-apple-darwin": { "file": "not-this-file", "sha256": sha } }
    })
    .to_string()
    .into_bytes()
}

#[test]
fn update_replaces_the_binary_only_with_a_newer_release_and_the_right_sha256() {
    let dir = temp_dir("update");
    let exe = dir.join("geared");
    fs::write(&exe, b"old binary").unwrap();
    let new = b"new binary".to_vec();
    let target = "aarch64-apple-darwin";
    let check = |releases: &str| update(releases, &exe, "0.1.0+a", target);
    // The files of a GitHub release: `latest.json` of the newest release and
    // the binary under the tag of the release, without the commit.
    let releases = |version: &str, sha: &str| {
        serve(HashMap::from([
            ("/latest/download/latest.json".into(), latest(version, sha)),
            (
                "/download/v0.2.0/geared-aarch64-apple-darwin".into(),
                new.clone(),
            ),
        ]))
    };
    let sha = sha256(&new);

    // A wrong SHA-256.
    let error = check(&releases("0.2.0+b", &sha256(b"other"))).unwrap_err();
    assert!(error.contains("SHA-256"), "{error}");

    // The same release, also from another commit: nothing to download.
    for version in ["0.1.0+a", "0.1.0+z"] {
        assert_eq!(
            check(&releases(version, "x")).unwrap(),
            Updated::Current("0.1.0+a".into())
        );
    }

    // An older release, and a version that is not MAJOR.MINOR.PATCH.
    let good = releases("0.2.0+b", &sha);
    let error = update(&good, &exe, "0.3.0+a", target).unwrap_err();
    assert!(error.contains("older"), "{error}");
    let error = check(&releases("latest", &sha)).unwrap_err();
    assert!(error.contains("cannot compare"), "{error}");

    // A target that the release does not have.
    assert!(update(&good, &exe, "0.1.0+a", "x86_64-apple-darwin").is_err());
    assert_eq!(fs::read(&exe).unwrap(), b"old binary");

    // A newer release with the right SHA-256: the new file replaces the binary.
    assert_eq!(
        check(&format!("{good}/")).unwrap(),
        Updated::Replaced("0.1.0+a".into(), "0.2.0+b".into())
    );
    assert_eq!(fs::read(&exe).unwrap(), new);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&exe).unwrap().permissions().mode() & 0o777,
            0o755
        );
    }
    // No temporary file stays next to the binary.
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
}

/// A Homebrew prefix in `dir` as `brew install` makes it: the binary in
/// `Cellar/geared-cli/<version>/bin` and a link to it in `bin`. Returns the
/// real prefix and the binary in the Cellar.
#[cfg(unix)]
fn homebrew_layout(dir: &Path, binary: &[u8]) -> (PathBuf, PathBuf) {
    let prefix = dir.join("homebrew");
    let cellar = prefix.join("Cellar/geared-cli/0.1.0/bin");
    fs::create_dir_all(&cellar).unwrap();
    fs::create_dir_all(prefix.join("bin")).unwrap();
    let exe = cellar.join("geared");
    fs::write(&exe, binary).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::os::unix::fs::symlink(
        "../Cellar/geared-cli/0.1.0/bin/geared",
        prefix.join("bin/geared"),
    )
    .unwrap();
    (fs::canonicalize(&prefix).unwrap(), exe)
}

#[cfg(unix)]
#[test]
fn install_from_homebrew_writes_the_link_that_brew_upgrade_keeps() {
    let dir = temp_dir("homebrew");
    let (prefix, exe) = homebrew_layout(&dir, b"binary");
    let (home, user) = (dir.join("geared"), dir.join("user"));
    let want = format!(
        "{} hook --agent claude_code",
        prefix.join("bin/geared").display()
    );

    // Linux gives the real path of the binary, macOS the path that ran it.
    for ran in [exe, dir.join("homebrew/bin/geared")] {
        install(&home, &user, &ran, "https://geared.example", None).unwrap();
        let commands = geared_commands(&read(&user.join(".claude/settings.json")));
        assert_eq!(commands["Stop"], vec![want.clone()], "{}", ran.display());
    }

    // Another formula in the same Cellar is not this client.
    let other = dir.join("homebrew/Cellar/geared-cli-old/1.0/bin/geared");
    assert_eq!(geared::install::hook_exe(&other), other);
}

/// Runs the built client from `exe` with a temporary home, so it never reads
/// or changes the real `~/.geared` or `~/.claude`.
#[cfg(unix)]
fn run(exe: &Path, home: &Path, args: &[&str]) -> std::process::Output {
    std::process::Command::new(exe)
        .args(args)
        .env("HOME", home)
        .env("GEARED_HOME", home.join(".geared"))
        .output()
        .unwrap()
}

#[cfg(unix)]
#[test]
fn update_from_homebrew_changes_nothing_and_names_brew_upgrade() {
    let dir = temp_dir("homebrew-update");
    let built = fs::read(env!("CARGO_BIN_EXE_geared")).unwrap();
    let (prefix, exe) = homebrew_layout(&dir, &built);
    let home = dir.join("user");
    fs::create_dir_all(&home).unwrap();

    for ran in [exe.clone(), prefix.join("bin/geared")] {
        let out = run(&ran, &home, &["update"]);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "This client came from Homebrew. Run: brew upgrade geared-cli\n"
        );
    }
    assert_eq!(fs::read(&exe).unwrap(), built);

    // The same binary outside a Cellar is not a Homebrew binary, so
    // `geared update` downloads from GitHub. The test does not run it.
    let plain = dir.join("plain-geared");
    fs::copy(&exe, &plain).unwrap();
    assert_eq!(geared::install::homebrew_prefix(&plain), None);
}

#[cfg(unix)]
#[test]
fn install_uses_the_ingest_host_for_hooks_and_both_exporters() {
    let exe = Path::new(env!("CARGO_BIN_EXE_geared"));
    for (case, args, expected) in [
        ("default", vec!["install"], "https://ingest.geared.team"),
        ("upgrade", vec!["install"], "https://app.geared.team"),
        (
            "explicit",
            vec!["install", "--server", "https://self.example"],
            "https://self.example",
        ),
    ] {
        let user = temp_dir(case);
        fs::create_dir(user.join(".codex")).unwrap();
        if case == "upgrade" {
            assert!(run(
                exe,
                &user,
                &["install", "--server", "https://app.geared.team"]
            )
            .status
            .success());
        }
        let output = run(exe, &user, &args);
        assert!(output.status.success(), "{output:?}");
        assert_eq!(read(&user.join(".geared/config.json"))["server"], expected);
        assert_eq!(
            read(&user.join(".claude/settings.json"))["env"]["OTEL_EXPORTER_OTLP_ENDPOINT"],
            expected
        );
        let config = fs::read_to_string(user.join(".codex/config.toml"))
            .unwrap()
            .parse::<toml_edit::DocumentMut>()
            .unwrap();
        for (key, signal) in [("exporter", "logs"), ("metrics_exporter", "metrics")] {
            assert_eq!(
                config["otel"][key]["otlp-http"]["endpoint"]
                    .as_str()
                    .unwrap(),
                format!("{expected}/v1/{signal}")
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn reinstall_keeps_private_hooks_and_exporters_on_the_saved_server() {
    let exe = Path::new(env!("CARGO_BIN_EXE_geared"));
    let user = temp_dir("private-reinstall");
    fs::create_dir(user.join(".codex")).unwrap();
    let server = "https://private.example:8443";
    let claude = user.join(".claude/settings.json");
    fs::create_dir(user.join(".claude")).unwrap();
    fs::write(
        &claude,
        json!({"env":{
            "OTEL_LOG_USER_PROMPTS":"1",
            "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT":"https://ingest.geared.team/v1/logs",
            "OTEL_EXPORTER_OTLP_METRICS_HEADERS":"Authorization=Bearer gt_stale"
        }})
        .to_string(),
    )
    .unwrap();
    assert!(run(exe, &user, &["config", "set", "server", server])
        .status
        .success());
    for args in [
        &["install", "--token", "gt_first"][..],
        &["install"],
        &["install", "--agent", "codex", "--token", "gt_second"],
    ] {
        let output = run(exe, &user, args);
        assert!(output.status.success(), "{output:?}");
        assert!(!String::from_utf8_lossy(&output.stdout).contains("gt_"));
        let token = if args.contains(&"gt_second") {
            "gt_second"
        } else {
            "gt_first"
        };
        assert_eq!(
            read(&user.join(".geared/config.json")),
            json!({"server":server,"token":token})
        );
        let settings = read(&claude);
        let env = &settings["env"];
        assert_eq!(env["OTEL_EXPORTER_OTLP_ENDPOINT"], server);
        assert_eq!(
            env["OTEL_EXPORTER_OTLP_HEADERS"],
            format!("Authorization=Bearer {token}")
        );
        assert!(env.get("OTEL_LOG_USER_PROMPTS").is_none());
        assert!(!env.to_string().contains("geared.team"));
        assert!(!env.to_string().contains("gt_stale"));
        for file in [settings, read(&user.join(".codex/hooks.json"))] {
            let hooks = file["hooks"].to_string();
            assert!(hooks.contains(" hook --agent "));
            assert!(!hooks.contains("--server") && !hooks.contains("gt_"));
        }
        let doc = fs::read_to_string(user.join(".codex/config.toml"))
            .unwrap()
            .parse::<toml_edit::DocumentMut>()
            .unwrap();
        let otel = &doc["otel"];
        for (key, signal) in [("exporter", "logs"), ("metrics_exporter", "metrics")] {
            let http = &otel[key]["otlp-http"];
            assert_eq!(
                http["endpoint"].as_str().unwrap(),
                format!("{server}/v1/{signal}")
            );
            assert_eq!(
                http["headers"]["Authorization"].as_str().unwrap(),
                format!("Bearer {token}")
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn broken_or_lost_configuration_never_selects_a_hosted_server() {
    let exe = Path::new(env!("CARGO_BIN_EXE_geared"));
    let user = temp_dir("broken-config");
    let home = user.join(".geared");
    let path = home.join("config.json");
    assert!(run(
        exe,
        &user,
        &["install", "--server", "https://private.example"]
    )
    .status
    .success());
    let settings = user.join(".claude/settings.json");
    let before = fs::read(&settings).unwrap();
    fs::remove_file(&path).unwrap();
    for bad in [
        None,
        Some("{"),
        Some("[]"),
        Some("{}"),
        Some(r#"{"token":"gt_secret"}"#),
        Some(r#"{"server":false}"#),
        Some(r#"{"server":"https://private.example","token":"gt_secret bad"}"#),
    ] {
        if let Some(text) = bad {
            fs::write(&path, text).unwrap();
        }
        for args in [
            &["install"][..],
            &["install", "--browser"],
            &["hook", "--agent", "claude_code"],
            &["config", "show"],
            &["status", "--json"],
        ] {
            let out = run(exe, &user, args);
            assert!(!out.status.success(), "{args:?} {bad:?}");
            assert!(out.stdout.is_empty());
            assert!(!String::from_utf8_lossy(&out.stderr).contains("gt_secret"));
        }
        assert_eq!(fs::read_to_string(&path).ok().as_deref(), bad);
        assert_eq!(fs::read(&settings).unwrap(), before);
        assert!(!home.join("events.db").exists());
    }
}

#[cfg(unix)]
#[test]
fn browser_install_checks_credentials_and_destination_before_sign_in() {
    let exe = Path::new(env!("CARGO_BIN_EXE_geared"));
    let user = temp_dir("browser");
    for args in [
        &["install", "--browser", "--token", "gt_secret"][..],
        &["install", "--browser", "--token-stdin"],
    ] {
        let out = run(exe, &user, args);
        assert_eq!(out.status.code(), Some(2));
        assert!(!String::from_utf8_lossy(&out.stderr).contains("gt_secret"));
    }
    assert!(run(exe, &user, &["install", "--browser", "--dry-run"])
        .status
        .success());
    assert_eq!(fs::read_dir(&user).unwrap().count(), 0);
    let home = user.join(".geared");
    fs::create_dir(&home).unwrap();
    let config = home.join("config.json");
    let saved = r#"{"server":"https://private.example","token":"gt_old"}"#;
    fs::write(&config, saved).unwrap();
    for args in [
        &["install", "--browser"][..],
        &[
            "install",
            "--browser",
            "--server",
            "https://ingest.geared.team.example",
        ],
    ] {
        let out = run(exe, &user, args);
        assert!(!out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("only with https://ingest.geared.team")
        );
        assert_eq!(fs::read_to_string(&config).unwrap(), saved);
    }
}
