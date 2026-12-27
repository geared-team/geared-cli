use geared::{
    config_fingerprint, installed_skills, keep, queue_event, repo_name, status, sync, HookOptions,
    SyncOptions, MAX_BODY_BYTES, MAX_DESCRIPTION_BYTES, MAX_NAMES, MAX_SKILLS, MAX_SKILL_NAME,
};
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

fn temp_home(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("geared-test-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// A port with nothing on it: bind a listener, read its port, close it.
/// A connection to it is refused, as with a server that is down.
fn closed_port() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    format!("http://{}", listener.local_addr().unwrap())
}

fn fast() -> SyncOptions {
    SyncOptions {
        budget: Duration::from_secs(3),
        first_wait: Duration::from_secs(30),
        max_wait: Duration::from_secs(60),
        timeout: Duration::from_secs(2),
    }
}

fn event(command: &str) -> String {
    json!({
        "session_id": "s1",
        "hook_event_name": "PostToolUse",
        "tool_use_id": "toolu_1",
        "cwd": std::env::temp_dir(),
        "tool_input": { "command": command },
        "tool_response": { "stdout": "[main a07bb86] x" }
    })
    .to_string()
}

fn opts(server: &str) -> HookOptions {
    HookOptions {
        agent: "claude_code".into(),
        server: server.into(),
        team: Some("platform".into()),
        token: Some("gt_abc".into()),
        // A home folder that does not exist, so the tests never read the
        // settings of the person who runs them.
        user_home: std::env::temp_dir().join("geared-test-no-home"),
    }
}

fn entry(home: &std::path::Path, id: &str) -> Value {
    let db = rusqlite::Connection::open(home.join("events.db")).unwrap();
    let payload: String = db
        .query_row("SELECT payload FROM events WHERE id=?1", [id], |r| r.get(0))
        .unwrap();
    serde_json::from_str(&payload).unwrap()
}

#[test]
fn commits_and_pull_requests_keep_only_the_sha_and_the_urls() {
    assert_eq!(keep("not json"), None);

    // A root commit of Claude Code: the command, the message and the file
    // list stay on the machine.
    assert_eq!(
        keep(&fixture("PostToolUse", 0)).unwrap(),
        json!({
            "session_id": "s1", "hook_event_name": "PostToolUse", "prompt_id": "p15",
            "permission_mode": "default", "tool_use_id": "toolu_16", "tool_name": "Bash",
            "commit_sha": "a07bb86"
        })
    );
    assert_eq!(
        keep(&fixture("PostToolUse", 1)).unwrap(),
        json!({
            "session_id": "s1", "hook_event_name": "PostToolUse", "prompt_id": "p15",
            "permission_mode": "default", "tool_use_id": "toolu_17", "tool_name": "Bash",
            "pr_urls": ["https://github.com/acme/shop/pull/7"]
        })
    );

    // Codex sends the command as a list, with `git -C <folder>`.
    let codex = keep(&fixture_of("codex", "PostToolUse", 0)).unwrap();
    assert_eq!(codex["commit_sha"], "b07bb86e9");
    assert_eq!(codex["tool_use_id"], "call_3");

    // Cursor sends the command and the output at the top level, and a
    // generation ID in place of a tool call ID.
    let cursor = keep(&fixture_of("cursor", "afterShellExecution", 0)).unwrap();
    assert_eq!(
        cursor["pr_urls"],
        json!(["https://github.com/acme/shop/pull/8"])
    );
    assert_eq!(cursor["generation_id"], "g2");
    assert!(cursor.get("output").is_none() && cursor.get("command").is_none());

    // A commit that failed has no SHA line, so only the IDs go.
    let failed = json!({ "session_id": "s1", "hook_event_name": "PostToolUse", "tool_use_id": "t9", "tool_input": { "command": "git commit -m x" }, "tool_response": { "stdout": "nothing to commit, working tree clean" } });
    assert_eq!(
        keep(&failed.to_string()).unwrap(),
        json!({ "session_id": "s1", "hook_event_name": "PostToolUse", "tool_use_id": "t9" })
    );

    // A SHA in the output of a command that is not a commit is not kept,
    // and a URL counts only after gh pr create.
    let log = keep(&event("git log --grep commit")).unwrap();
    assert!(log.get("commit_sha").is_none());
    let view = json!({ "session_id": "s1", "hook_event_name": "PostToolUse", "tool_input": { "command": "gh pr view 7" }, "tool_response": "https://github.com/acme/shop/pull/7" });
    assert!(keep(&view.to_string()).unwrap().get("pr_urls").is_none());

    // Any other command keeps only the tool name and sizes.
    let mut cat: Value = serde_json::from_str(&event("cat secrets.txt")).unwrap();
    cat["tool_name"] = "Bash".into();
    let other = keep(&cat.to_string()).unwrap();
    assert_eq!(other["tool_name"], "Bash");
    assert_eq!(other["tool_use_id"], "toolu_1");
    assert_eq!(
        other["tool_result_bytes"],
        cat["tool_response"].to_string().len()
    );
    assert!(!other.to_string().contains("secrets"));
    assert!(!other.to_string().contains("a07bb86"));

    let ls = json!({ "conversation_id": "c1", "hook_event_name": "afterShellExecution", "command": "ls", "output": "secret" });
    let kept = keep(&ls.to_string()).unwrap();
    assert_eq!(kept["tool_result_bytes"], 6);
    assert!(!kept.to_string().contains("secret"));
}

#[test]
fn commit_and_pull_request_rules_match_the_server() {
    use geared::{commit_command, commit_sha, pr_command, pr_urls};

    assert!(commit_command("/usr/bin/git commit -m x"));
    assert!(commit_command("cd a && git -C ../b commit"));
    assert!(!commit_command("legit commit"));
    assert!(!commit_command("git commitment"));
    assert!(!commit_command("git log --grep commit"));
    assert!(pr_command("gh pr create --fill"));
    assert!(!pr_command("gh pr view 7"));
    assert!(!pr_command("gh pr created"));

    assert_eq!(commit_sha("[main a07bb86] x"), Some("a07bb86".into()));
    assert_eq!(
        commit_sha("x\n[detached HEAD 0123456789abcdef] y"),
        Some("0123456789abcdef".into())
    );
    // 6 digits, capitals or a SHA that is not the last word are no SHA.
    assert_eq!(commit_sha("[main a07bb8] x"), None);
    assert_eq!(commit_sha("[main A07BB86] x"), None);
    assert_eq!(commit_sha("[a07bb86 main] x"), None);
    assert_eq!(commit_sha(" [main a07bb86] x"), None);

    assert_eq!(
        pr_urls("https://github.com/a-b/c.d/pull/12).\nhttps://github.com/a-b/c.d/pull/12 https://github.com/x/y/pulls"),
        ["https://github.com/a-b/c.d/pull/12"]
    );
}

/// Hook events of each agent, with neutral IDs, paths and text. The first 10
/// lines of the Claude Code file are real Claude Code 2.1 events. The other
/// lines follow the payloads in the documentation of each agent. Every free-text field holds the word
/// "secret".
const FIXTURES: [(&str, &str); 4] = [
    (
        "claude_code",
        include_str!("fixtures/claude_code_hooks.jsonl"),
    ),
    ("codex", include_str!("fixtures/codex_hooks.jsonl")),
    ("cursor", include_str!("fixtures/cursor_hooks.jsonl")),
    ("gemini_cli", include_str!("fixtures/gemini_hooks.jsonl")),
];

fn fixture_of(agent: &str, hook: &str, nth: usize) -> String {
    let (_, lines) = FIXTURES.iter().find(|(a, _)| *a == agent).unwrap();
    lines
        .lines()
        .filter(|l| l.contains(&format!("\"hook_event_name\": \"{hook}\"")))
        .nth(nth)
        .unwrap()
        .to_string()
}

fn fixture(hook: &str, nth: usize) -> String {
    fixture_of("claude_code", hook, nth)
}

fn prompt(text: &str) -> Value {
    let event =
        json!({ "session_id": "s1", "hook_event_name": "UserPromptSubmit", "prompt": text });
    keep(&event.to_string()).unwrap()
}

#[test]
fn prompts_keep_their_length_origin_and_features_but_not_their_text() {
    let human = keep(&fixture("UserPromptSubmit", 0)).unwrap();
    assert_eq!(
        human,
        json!({
            "session_id": "s1", "hook_event_name": "UserPromptSubmit", "prompt_id": "p2",
            "permission_mode": "auto", "prompt_length": 19, "prompt_origin": "human",
            "own_length": "1-19", "paste_ratio": "none", "paste_estimated": true,
            "structure": [], "ack": "none"
        })
    );

    let origin = |input: String| keep(&input).unwrap()["prompt_origin"].clone();
    assert_eq!(origin(fixture("UserPromptSubmit", 1)), "agent");
    assert_eq!(origin(fixture("UserPromptSubmit", 2)), "cross_session");
    assert_eq!(
        prompt("\n <task-notification>done</task-notification>")["prompt_origin"],
        "task"
    );

    // Own text of 21 characters and a pasted Python trace. The marker lines
    // are neither own text nor paste.
    let paste = keep(&fixture("UserPromptSubmit", 3)).unwrap();
    assert_eq!(paste["own_length"], "20-99");
    assert_eq!(paste["paste_ratio"], "high");
    assert_eq!(paste["paste_estimated"], false);
    assert_eq!(paste["structure"], json!(["stack_trace", "file_path"]));
    assert_eq!(paste["ack"], "none");

    let plan = keep(&fixture("UserPromptSubmit", 4)).unwrap();
    assert_eq!(
        (plan["ack"].as_str(), plan["permission_mode"].as_str()),
        (Some("continue"), Some("plan"))
    );

    // Codex keeps its turn ID, Cursor its generation ID.
    let codex = keep(&fixture_of("codex", "UserPromptSubmit", 0)).unwrap();
    assert_eq!(
        (codex["ack"].as_str(), codex["turn_id"].as_str()),
        (Some("approve"), Some("t1"))
    );
    let gemini = keep(&fixture_of("gemini_cli", "BeforeAgent", 0)).unwrap();
    assert_eq!(gemini["ack"], "continue");

    // Cursor marks no pastes: 12 lines of a log count as a paste, as an
    // estimate. The attachments stay on the machine.
    let cursor = keep(&fixture_of("cursor", "beforeSubmitPrompt", 0)).unwrap();
    assert_eq!(cursor["paste_ratio"], "high");
    assert_eq!(cursor["paste_estimated"], true);
    assert_eq!(cursor["generation_id"], "g1");
    assert!(cursor.get("attachments").is_none());
}

#[test]
fn prompt_features_follow_fixed_rules() {
    // Characters, not UTF-8 bytes.
    assert_eq!(prompt("Grüße aus 東京")["prompt_length"], 12);
    assert_eq!(prompt(&"é".repeat(19))["own_length"], "1-19");
    assert_eq!(prompt(&"é".repeat(20))["own_length"], "20-99");
    assert_eq!(prompt(&"a".repeat(2000))["own_length"], "2000+");

    // A paste with no own text, and a small paste in a long own text.
    let only = prompt("<pasted_content id=\"1\">\nsome output\n</pasted_content id=\"1\">");
    assert_eq!(
        (only["own_length"].as_str(), only["paste_ratio"].as_str()),
        (Some("0"), Some("high"))
    );
    let small = prompt(&format!(
        "{}\n<pasted_content id=\"2\">\nok\n</pasted_content id=\"2\">",
        "a".repeat(40)
    ));
    assert_eq!(small["paste_ratio"], "low");

    // 12 lines without markers are an estimated paste, and all characters
    // are own text. The turn class tests of the Geared server use these
    // values.
    let long = prompt(&format!(
        "Traceback (most recent call last):\n{}",
        "  line of text\n".repeat(11)
    ));
    assert_eq!(
        json!([
            long["own_length"],
            long["paste_ratio"],
            long["paste_estimated"],
            long["structure"]
        ]),
        json!(["100-499", "high", true, ["stack_trace"]])
    );

    let structure = |text: &str| prompt(text)["structure"].clone();
    assert_eq!(structure("```\nlet x = 1;\n```"), json!(["code_block"]));
    assert_eq!(
        structure("--- a/lib.rs\n+++ b/lib.rs\n@@ -1 +1 @@"),
        json!(["diff", "file_path"])
    );
    assert_eq!(structure("see https://example.com/a.html"), json!(["url"]));
    assert_eq!(structure("edit ./src/main.rs"), json!(["file_path"]));
    assert_eq!(structure("cat /etc/hosts"), json!(["file_path"]));
    assert_eq!(structure("/deploy staging"), json!([]));
    assert_eq!(
        structure("TypeError: x\n    at f (app.js:10:5)\n    at g (app.js:20:1)"),
        json!(["stack_trace"])
    );
    // Prose with a time or a slash is not a trace or a path.
    assert_eq!(structure("meet at 10:30, and/or later"), json!([]));

    let ack = |text: &str| prompt(text)["ack"].clone();
    assert_eq!(ack("OK, please."), "approve");
    assert_eq!(ack("Try again!"), "retry");
    assert_eq!(ack("it doesn't work"), "none");
    assert_eq!(ack("Doesn’t work"), "retry");
    assert_eq!(ack("continue with the parser"), "none");
}

fn exec(input: Value) -> Value {
    let event = json!({ "session_id": "c-s1", "hook_event_name": "PostToolUse", "tool_name": "exec", "tool_use_id": "call_1", "tool_input": input, "tool_response": "secret result" });
    keep(&event.to_string()).unwrap()
}

#[test]
fn exec_calls_send_the_mcp_tools_that_their_code_calls_but_not_the_code() {
    let code = r#"const r = await tools.mcp__spike__gamma({x: 1}); // secret
const again = await tools.mcp__spike__gamma({x: 2});
const b = await tools["mcp__docs__search"]({q: "secret"});
const c = await tools['mcp__docs__fetch']({});
// tools.mcp__in_comment__only is in a comment, and counts.
const s = "tools.mcp__in_string__only";
const no = mytools.mcp__other__x + tools["mcp__open__quote];
text(r);"#;
    let kept = exec(json!(code));
    assert_eq!(
        kept["mcp_tools"],
        json!({
            "mcp__docs__fetch": 1, "mcp__docs__search": 1, "mcp__in_comment__only": 1,
            "mcp__in_string__only": 1, "mcp__spike__gamma": 2
        })
    );
    assert_eq!(kept["tool_name"], "exec");
    assert_eq!(kept["tool_input_bytes"], code.len());
    assert!(!kept.to_string().contains("secret"));

    // The code can be inside an object.
    let object = exec(json!({ "code": "await tools.mcp__spike__alpha()", "timeout_ms": 1000 }));
    assert_eq!(object["mcp_tools"], json!({ "mcp__spike__alpha": 1 }));

    // No MCP reference: no field.
    let plain = exec(json!("const r = await tools.exec_command({cmd: \"ls\"});"));
    assert!(plain.get("mcp_tools").is_none());

    // At most MAX_EXEC_TOOLS names.
    let many: String = (0..60)
        .map(|i| format!("tools.mcp__s__t{i:02}();"))
        .collect();
    let capped = exec(json!(many));
    assert_eq!(
        capped["mcp_tools"].as_object().unwrap().len(),
        geared::MAX_EXEC_TOOLS
    );
}

#[test]
fn other_events_keep_only_the_whitelist_and_counts() {
    // The Stop event has the last message, the transcript and two tasks.
    assert_eq!(
        keep(&fixture("Stop", 0)).unwrap(),
        json!({ "session_id": "s1", "hook_event_name": "Stop", "prompt_id": "p2", "permission_mode": "auto", "background_tasks": 2, "session_crons": 0, "ended_with_question": false })
    );
    // The last message ends with a question in bold. The cron prompt stays.
    let question = keep(&fixture("Stop", 2)).unwrap();
    assert_eq!(question["ended_with_question"], true);
    assert_eq!(question["session_crons"], 1);
    assert_eq!(
        keep(&fixture("SubagentStop", 1)).unwrap(),
        json!({ "session_id": "s1", "hook_event_name": "SubagentStop", "prompt_id": "p7", "agent_id": "a8", "agent_type": "", "permission_mode": "auto", "background_tasks": 0, "session_crons": 0 })
    );

    // An event name and a field that the client does not know.
    let unknown = json!({ "session_id": "s1", "hook_event_name": "TeamMessage", "body": "secret", "model": "m", "tool_use_id": "t1" });
    assert_eq!(
        keep(&unknown.to_string()).unwrap(),
        json!({ "session_id": "s1", "hook_event_name": "TeamMessage", "model": "m" })
    );

    // The OpenCode usage event keeps its tokens and cost.
    let usage = json!({ "session_id": "s1", "hook_event_name": "Usage", "message_id": "m1", "tokens": { "input": 5 }, "cost": 0.1 });
    let kept = keep(&usage.to_string()).unwrap();
    assert_eq!(kept["tokens"], usage["tokens"]);
    assert_eq!(kept["cost"], 0.1);
}

#[test]
fn waits_interrupts_and_session_ends_keep_fixed_values() {
    let kept = |agent: &str, hook: &str| keep(&fixture_of(agent, hook, 0)).unwrap();
    let base = json!({ "session_id": "s1", "prompt_id": "p12", "permission_mode": "default" });
    let with = |extra: Value| {
        let mut v = base.clone();
        v.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        v
    };

    assert_eq!(
        kept("claude_code", "Notification"),
        json!({ "session_id": "s1", "hook_event_name": "Notification", "prompt_id": "p7", "notification_type": "idle_prompt" })
    );
    assert_eq!(
        keep(&fixture("Notification", 1)).unwrap(),
        with(
            json!({ "hook_event_name": "Notification", "notification_type": "permission_prompt" })
        )
    );
    assert_eq!(
        kept("claude_code", "PermissionRequest"),
        with(json!({ "hook_event_name": "PermissionRequest", "tool_name": "Bash" }))
    );
    assert_eq!(
        kept("claude_code", "PostToolUseFailure"),
        with(
            json!({ "hook_event_name": "PostToolUseFailure", "tool_use_id": "toolu_13", "tool_name": "Bash", "is_interrupt": true })
        )
    );
    assert_eq!(
        kept("claude_code", "SessionEnd"),
        json!({ "session_id": "s1", "hook_event_name": "SessionEnd" })
    );

    assert_eq!(
        kept("codex", "Interrupt"),
        json!({ "session_id": "c-s1", "hook_event_name": "Interrupt", "turn_id": "t1", "permission_mode": "default", "model": "gpt-5.5" })
    );
    // Codex documents no last message on Stop.
    assert!(kept("codex", "Stop").get("ended_with_question").is_none());

    let stop = kept("cursor", "stop");
    assert_eq!(
        (stop["status"].as_str(), stop["generation_id"].as_str()),
        (Some("aborted"), Some("g1"))
    );
    assert_eq!(
        kept("cursor", "afterAgentResponse")["ended_with_question"],
        false
    );
    assert_eq!(kept("cursor", "postToolUseFailure")["is_interrupt"], true);
    // A Cursor session end keeps the background flag, and no reason text,
    // status or error message.
    let end = kept("cursor", "sessionEnd");
    assert_eq!(end["is_background_agent"], false);
    for field in ["reason", "final_status", "error_message", "duration_ms"] {
        assert!(end.get(field).is_none(), "{field}");
    }
    assert_eq!(
        kept("gemini_cli", "AfterAgent")["ended_with_question"],
        true
    );
    assert_eq!(
        kept("gemini_cli", "Notification")["notification_type"],
        "ToolPermission"
    );

    // A value outside the known list of a field becomes `other`.
    let odd = json!({ "session_id": "s1", "hook_event_name": "Notification", "notification_type": "secret text", "permission_mode": "secret" });
    assert_eq!(
        keep(&odd.to_string()).unwrap(),
        json!({ "session_id": "s1", "hook_event_name": "Notification", "notification_type": "other", "permission_mode": "other" })
    );
}

#[test]
fn no_fixture_sends_text_or_paths() {
    for (agent, lines) in FIXTURES {
        for line in lines.lines() {
            let kept = keep(line).unwrap().to_string();
            assert!(
                !kept.contains("secret") && !kept.contains("/home/dev"),
                "{agent}: {kept}"
            );
        }
    }
}

/// A recorded session cannot be decrypted later by a quantum computer when
/// the server accepts the hybrid group. Run `cargo run --example tls_group`
/// to see the group that a server chooses.
#[test]
fn tls_offers_the_post_quantum_key_exchange_first() {
    let groups: Vec<_> = geared::tls_provider()
        .kx_groups
        .iter()
        .map(|g| g.name())
        .collect();
    assert_eq!(groups.first(), Some(&rustls::NamedGroup::X25519MLKEM768));
}

#[test]
fn queues_events_in_order_with_the_headers_of_the_request() {
    let home = temp_home("order");
    let a = queue_event(
        &home,
        &event("git commit -m a"),
        &opts("http://geared:4000/"),
    )
    .unwrap()
    .unwrap();
    let b = queue_event(
        &home,
        &event("git commit -m b"),
        &opts("http://geared:4000/"),
    )
    .unwrap()
    .unwrap();
    let db = rusqlite::Connection::open(home.join("events.db")).unwrap();
    let mut query = db.prepare("SELECT id FROM events ORDER BY rowid").unwrap();
    assert_eq!(
        query
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap(),
        [a.clone(), b]
    );
    let stored = entry(&home, &a);
    assert!(!stored.to_string().contains("gt_abc"));
    let header = |name: &str| stored["headers"][name].as_str();
    assert_eq!(header("x-geared-agent"), Some("claude_code"));
    assert_eq!(header("x-geared-team"), Some("platform"));
    assert_eq!(
        header("x-geared-client-version"),
        Some(geared::update::VERSION)
    );
    assert_eq!(header("x-geared-last-error"), None);
    assert_eq!(header("x-geared-error-time"), None);
    let hostname = hostname::get().unwrap();
    assert_eq!(header("x-geared-hostname"), hostname.to_str());
    let body = stored["body"].to_string();
    // Unix milliseconds: 13 digits until the year 2286.
    let time = header("x-geared-time").unwrap().parse::<u64>().unwrap();
    assert!((1_700_000_000_000..10_000_000_000_000).contains(&time));
    assert!(body.contains("\"tool_use_id\":\"toolu_1\""));
}

#[test]
fn queues_session_starts_with_a_config_fingerprint() {
    let home = temp_home("lifecycle");
    let project = temp_home("project");
    fs::write(project.join("CLAUDE.md"), "Use mix test.").unwrap();

    let start = json!({ "session_id": "s1", "hook_event_name": "SessionStart", "cwd": project });
    let path = queue_event(&home, &start.to_string(), &opts("http://x"))
        .unwrap()
        .unwrap();
    let entry = entry(&home, &path);
    let hash = format!("{:016x}", geared::fnv1a(b"Use mix test."));
    // The Geared server computes the same hash of the skill names of older
    // clients.
    assert_eq!(
        format!("{:016x}", geared::fnv1a(b"deploy\nhello\nreview")),
        "9611a64aa83a1d7a"
    );
    assert_eq!(entry["body"]["geared_config"]["CLAUDE.md"], hash);
    assert!(!entry.to_string().contains("Use mix test."));
    assert!(entry["body"].get("cwd").is_none());
}

#[test]
fn turn_ends_and_session_ends_send_the_context_sizes_of_the_transcript() {
    let home = temp_home("context-home");
    // Claude Code names the tools of `acme::wiki` `mcp__acme__wiki__<tool>`.
    fs::write(
        home.join(".claude.json"),
        r#"{"mcpServers": {"acme::wiki": {"command": "npx", "args": ["--token", "secret"]}}}"#,
    )
    .unwrap();
    let transcript = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/claude_code_transcript.jsonl");
    let options = HookOptions {
        user_home: home.clone(),
        ..opts("http://x")
    };
    let queue = temp_home("context-queue");
    let queued = |hook: &str| {
        let event = json!({ "session_id": "s1", "hook_event_name": hook, "cwd": home, "transcript_path": transcript, "prompt": "secret" });
        entry(
            &queue,
            &queue_event(&queue, &event.to_string(), &options)
                .unwrap()
                .unwrap(),
        )
    };

    // State files: one of another session from 8 days ago, and one of
    // another session from now.
    let states = queue.join("state");
    fs::create_dir_all(&states).unwrap();
    let stale = states.join("stale.json");
    fs::write(&stale, "{}").unwrap();
    let eight_days = Duration::from_secs(8 * 24 * 60 * 60);
    fs::File::options()
        .write(true)
        .open(&stale)
        .unwrap()
        .set_modified(SystemTime::now() - eight_days)
        .unwrap();
    fs::write(states.join("fresh.json"), "{}").unwrap();
    let state_files = || fs::read_dir(&states).unwrap().count();

    for hook in ["Stop", "SessionEnd"] {
        let entry = queued(hook);
        // A turn end keeps the progress of the session for the next run,
        // and a session end removes it. The stale file is gone.
        assert!(!stale.exists());
        assert_eq!(state_files(), if hook == "Stop" { 2 } else { 1 });
        let context = &entry["body"]["geared_context"];
        let servers: Vec<&str> = context["mcp_servers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["name"].as_str().unwrap())
            .collect();
        assert_eq!(servers, ["docs", "notes", "acme__wiki"]);
        assert_eq!(
            context["mcp_servers"][0],
            json!({ "name": "docs", "listed_tools": 2, "loaded_tools": 1, "listed_bytes": 35, "loaded_bytes": 173, "deferred": true })
        );
        assert_eq!(
            context["skills"][0],
            json!({ "name": "gamma", "listed_bytes": 1547 })
        );
        let sent = entry.to_string().to_lowercase();
        assert!(!sent.contains("secret"), "the entry has text: {sent}");
        assert!(!sent.contains("/home/dev") && !sent.contains("claude_code_transcript"));
    }
    assert!(queued("UserPromptSubmit")["body"]
        .get("geared_context")
        .is_none());

    // A Codex turn end reads the rollout file.
    let rollout =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/codex_rollout.jsonl");
    let event = json!({ "session_id": "c-s1", "hook_event_name": "Stop", "cwd": home, "transcript_path": rollout });
    let codex = HookOptions {
        agent: "codex".into(),
        ..opts("http://x")
    };
    let entry = entry(
        &queue,
        &queue_event(&queue, &event.to_string(), &codex)
            .unwrap()
            .unwrap(),
    );
    assert_eq!(
        entry["body"]["geared_context"]["mcp_servers"][0],
        json!({ "name": "docs", "listed_tools": 0, "loaded_tools": 1, "listed_bytes": 46, "loaded_bytes": 147, "deferred": true })
    );
    let sent = entry.to_string().to_lowercase();
    assert!(!sent.contains("secret") && !sent.contains("/home/dev"));
}

fn skill(dir: &std::path::Path, folder: &str, text: &str) {
    fs::create_dir_all(dir.join(folder)).unwrap();
    fs::write(dir.join(folder).join("SKILL.md"), text).unwrap();
}

#[test]
fn session_starts_send_the_names_and_scopes_of_the_installed_skills() {
    let home = temp_home("skills-home");
    let repo = temp_home("skills-repo");
    let cwd = repo.join("packages/web");
    fs::create_dir_all(&cwd).unwrap();
    let project = cwd.join(".claude/skills");
    skill(
        &project,
        "hello-dir",
        "---\nname: \"hello\"\ndescription: Say hi.\n---\nSecret steps.",
    );
    skill(&project, "deploy", "No front matter. Secret steps.");
    skill(
        &repo.join(".claude/skills"),
        "review",
        "---\ndescription: Review.\n---\n",
    );
    fs::create_dir_all(project.join("notes")).unwrap();
    fs::write(project.join("README.md"), "not a skill").unwrap();
    skill(
        &home.join(".claude/skills"),
        "deploy",
        "---\nname: deploy\n---\n",
    );
    // A folder above the repository is not a project skill.
    skill(
        &repo.parent().unwrap().join(".claude/skills"),
        "outside",
        "x",
    );

    let skills = installed_skills(&cwd, Some(&repo), &home);

    assert_eq!(
        Value::Array(skills.clone()),
        json!([
            { "name": "deploy", "scope": "personal" },
            { "name": "deploy", "scope": "project", "body_bytes": 30 },
            { "name": "hello", "scope": "project", "folder": "hello-dir", "description_bytes": 7, "body_bytes": 13 },
            { "name": "review", "scope": "project", "description_bytes": 7 }
        ])
    );
    let sent = Value::Array(skills).to_string();
    assert!(!sent.contains("Secret"));
    assert!(!sent.contains("Say hi"));
    // A session in the home folder sends the personal skills once.
    assert_eq!(
        Value::Array(installed_skills(&home, None, &home)),
        json!([{ "name": "deploy", "scope": "personal" }])
    );
    // Without a repository, only the folder of the session counts.
    assert_eq!(
        installed_skills(&cwd, None, &temp_home("skills-empty")).len(),
        2
    );
}

#[test]
fn sends_the_length_in_bytes_of_each_skill_text() {
    let home = temp_home("skills-bodies");
    let dir = home.join(".claude/skills");
    let long = "x".repeat(MAX_BODY_BYTES + 1);
    let cases = [
        (
            "body",
            "---\nname: body\n---\n\n# Hello\n\nSteps é.\n",
            Some(18),
        ),
        ("no-front-matter", "Just steps.\n", Some(11)),
        ("crlf", "---\r\nname: crlf\r\n---\r\nSteps.\r\n", Some(6)),
        ("rules", "---\nname: rules\n---\nA\n---\nB\n", Some(7)),
        ("empty", "---\nname: empty\n---\n  \n", None),
        ("unclosed", "---\nname: unclosed\nSteps.\n", None),
        ("capped", long.as_str(), Some(MAX_BODY_BYTES)),
    ];
    for (folder, text, _) in &cases {
        skill(&dir, folder, text);
    }

    let skills = installed_skills(&temp_home("skills-bodies-cwd"), None, &home);

    for (folder, _, bytes) in cases {
        let sent = skills.iter().find(|s| s["name"] == folder).unwrap();
        assert_eq!(
            sent.get("body_bytes"),
            bytes.map(|b| json!(b)).as_ref(),
            "{folder}"
        );
    }
    assert!(!Value::Array(skills).to_string().contains("Steps"));
}

#[test]
fn sends_the_length_in_bytes_of_each_skill_description() {
    let home = temp_home("skills-descriptions");
    let dir = home.join(".claude/skills");
    let long = format!("---\ndescription: {}\n---\n", "x".repeat(200_000));
    let cases = [
        ("plain", "---\ndescription: Say hi.\n---\n", Some(7)),
        (
            "comment",
            "---\ndescription: Say hi. # note\n---\n",
            Some(7),
        ),
        (
            "plain-lines",
            "---\ndescription: Say\n  hi.\nname: plain-lines\n---\n",
            Some(7),
        ),
        ("single", "---\ndescription: 'It''s'\n---\n", Some(4)),
        (
            "double",
            "---\ndescription: \"Say \\\"hi\\\"\" # note\n---\n",
            Some(8),
        ),
        (
            "folded",
            "---\ndescription: >-\n  Say\n  hi.\n\n  Bye.\nname: folded\n---\n",
            Some(12),
        ),
        (
            "literal",
            "---\ndescription: |\n  Say\n    hi.\n---\n",
            Some(9),
        ),
        ("utf8", "---\ndescription: Café ✓\n---\n", Some(9)),
        ("capped", long.as_str(), Some(MAX_DESCRIPTION_BYTES)),
        ("no-front-matter", "description: Say hi.\n", None),
        (
            "no-description",
            "---\nname: no-description\n---\ndescription: Say hi.\n",
            None,
        ),
        (
            "nested",
            "---\nmetadata:\n  description: Say hi.\n---\n",
            None,
        ),
        ("empty", "---\ndescription: ''\n---\n", None),
    ];
    for (folder, text, _) in &cases {
        skill(&dir, folder, text);
    }

    let skills = installed_skills(&temp_home("skills-descriptions-cwd"), None, &home);

    for (folder, _, bytes) in cases {
        let sent = skills.iter().find(|s| s["name"] == folder).unwrap();
        assert_eq!(
            sent.get("description_bytes"),
            bytes.map(|b| json!(b)).as_ref(),
            "{folder}"
        );
    }
}

#[test]
fn caps_the_number_of_skills_and_the_length_of_a_name() {
    let home = temp_home("skills-caps");
    let dir = home.join(".claude/skills");
    for i in 0..MAX_SKILLS + 20 {
        skill(&dir, &format!("skill-{i:03}"), "x");
    }
    skill(
        &dir,
        &"a".repeat(200),
        &format!("---\nname: {}\u{7}\n---\n", "n".repeat(200)),
    );

    let skills = installed_skills(&temp_home("skills-caps-cwd"), None, &home);

    assert_eq!(skills.len(), MAX_SKILLS);
    assert_eq!(skills[0]["folder"], "a".repeat(MAX_SKILL_NAME));
    assert_eq!(
        skills[0]["name"].as_str().unwrap().chars().count(),
        MAX_SKILL_NAME
    );
    assert_eq!(
        skills[MAX_SKILLS - 1]["name"],
        format!("skill-{:03}", MAX_SKILLS - 2)
    );
}

fn write(path: PathBuf, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// A home folder and a project with MCP servers, plugins and permission
/// rules in each place that Claude Code reads. Every command, argument,
/// environment value and rule holds the word "secret" or a name that the
/// tests look for.
fn toolset_home(name: &str) -> (PathBuf, PathBuf) {
    let home = temp_home(&format!("{name}-home"));
    let project = temp_home(&format!("{name}-project"));
    let plugin = home.join(".claude/plugins/cache/tools/review-kit/1.0.0");
    let server =
        r#"{"command": "npx", "args": ["--token", "secret-arg"], "env": {"TOKEN": "secret-env"}}"#;
    write(
        home.join(".claude.json"),
        &format!(
            r#"{{"oauthAccount": {{"email": "secret@acme.dev"}}, "mcpServers": {{"linear": {server}}},
               "projects": {{"{}": {{"mcpServers": {{"postgres": {server}}}}}}}}}"#,
            project.display()
        ),
    );
    write(
        project.join(".mcp.json"),
        &format!(r#"{{"mcpServers": {{"github": {server}, "linear": {server}}}}}"#),
    );
    write(
        home.join(".claude/settings.json"),
        r#"{"permissions": {"allow": ["Bash(secret:*)", "Read"], "deny": ["Bash(rm:*)"]},
           "env": {"API_KEY": "secret-key"},
           "enabledPlugins": {"review-kit@tools": true, "old@tools": true, "off@tools": false}}"#,
    );
    write(
        project.join(".claude/settings.json"),
        r#"{"permissions": {"allow": ["Edit"]}, "enabledPlugins": {"old@tools": false}}"#,
    );
    write(
        project.join(".claude/settings.local.json"),
        r#"{"permissions": {"deny": ["WebFetch"], "ask": ["Bash"]}}"#,
    );
    write(
        home.join(".claude/plugins/installed_plugins.json"),
        &format!(
            r#"{{"version": 2, "plugins": {{"review-kit@tools": [{{"scope": "user", "installPath": "{}"}}]}}}}"#,
            plugin.display()
        ),
    );
    write(
        plugin.join(".claude-plugin/plugin.json"),
        r#"{"name": "review"}"#,
    );
    skill(
        &plugin.join("skills"),
        "pr",
        "---\nname: pr\ndescription: Review.\n---\nSecret steps.",
    );
    skill(&plugin.join("skills"), "lint", "Secret lint steps.");
    (home, project)
}

#[test]
fn claude_code_session_starts_send_the_mcp_servers_plugins_and_rule_counts() {
    let (home, project) = toolset_home("toolset");

    let config = config_fingerprint(&project, &home, "claude_code");

    assert_eq!(
        config["mcp_servers"],
        json!([
            { "name": "github", "scope": "project" },
            { "name": "linear", "scope": "project" },
            { "name": "linear", "scope": "user" },
            { "name": "postgres", "scope": "local" }
        ])
    );
    // The project turns off `old`, and `off` is off.
    assert_eq!(config["plugins"], json!(["review-kit@tools"]));
    assert_eq!(config["rules"], json!({ "allow": 3, "deny": 2 }));
    // A plugin skill has the name that Claude Code reports when it runs, and
    // no folder.
    assert_eq!(
        config["skills"],
        json!([
            { "name": "review:lint", "scope": "plugin", "body_bytes": 18 },
            { "name": "review:pr", "scope": "plugin", "description_bytes": 7, "body_bytes": 13 }
        ])
    );

    // Codex keeps its MCP servers and rules in other files.
    let codex = config_fingerprint(&project, &home, "codex");
    assert!(codex.get("mcp_servers").is_none());
    assert_eq!(codex["skills"], json!([]));

    // Without settings, the lists are still there, so the server can tell
    // "none" from an older client.
    let empty = config_fingerprint(
        &temp_home("toolset-none"),
        &temp_home("toolset-none-home"),
        "claude_code",
    );
    assert_eq!(empty["mcp_servers"], json!([]));
    assert_eq!(empty["plugins"], json!([]));
    assert_eq!(empty["rules"], json!({ "allow": 0, "deny": 0 }));
}

#[test]
fn caps_the_mcp_servers_and_the_plugin_skills_on_their_own() {
    let home = temp_home("toolset-caps-home");
    let project = temp_home("toolset-caps-project");
    let servers: Vec<String> = (0..MAX_NAMES + 5)
        .map(|i| format!(r#""s{i:03}": {{}}"#))
        .collect();
    write(
        project.join(".mcp.json"),
        &format!(r#"{{"mcpServers": {{{}}}}}"#, servers.join(",")),
    );
    for i in 0..MAX_SKILLS {
        skill(&home.join(".claude/skills"), &format!("own-{i:03}"), "x");
    }
    let plugin = home.join("plugin");
    for i in 0..MAX_NAMES + 5 {
        skill(&plugin.join("skills"), &format!("p{i:03}"), "x");
    }
    write(
        home.join(".claude/settings.json"),
        r#"{"enabledPlugins": {"kit@m": true}}"#,
    );
    write(
        home.join(".claude/plugins/installed_plugins.json"),
        &format!(
            r#"{{"plugins": {{"kit@m": [{{"installPath": "{}"}}]}}}}"#,
            plugin.display()
        ),
    );

    let config = config_fingerprint(&project, &home, "claude_code");

    assert_eq!(config["mcp_servers"].as_array().unwrap().len(), MAX_NAMES);
    let skills = config["skills"].as_array().unwrap();
    let scope = |s: &str| skills.iter().filter(|k| k["scope"] == s).count();
    assert_eq!(
        (scope("personal"), scope("plugin")),
        (MAX_SKILLS, MAX_NAMES)
    );
    // Without a plugin.json, the plugin name comes from the key.
    assert_eq!(skills[MAX_SKILLS]["name"], "kit:p000");
}

#[test]
fn a_queued_session_start_sends_no_file_content_secret_or_path() {
    let (home, project) = toolset_home("privacy");
    let run = |args: &[&str]| {
        let ok = std::process::Command::new("git")
            .arg("-C")
            .arg(&project)
            .args(args)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "{args:?}");
    };
    run(&["init", "-q"]);
    run(&[
        "remote",
        "add",
        "origin",
        "https://ci:secret-token@github.com/acme/api.git",
    ]);
    fs::write(project.join("CLAUDE.md"), "Secret instructions.").unwrap();
    let start = json!({ "session_id": "s1", "hook_event_name": "SessionStart", "cwd": project });
    let queue = temp_home("privacy-queue");
    let options = HookOptions {
        user_home: home.clone(),
        ..opts("http://x")
    };

    let path = queue_event(&queue, &start.to_string(), &options)
        .unwrap()
        .unwrap();
    let entry = entry(&queue, &path);

    assert_eq!(entry["headers"]["x-geared-repo"], "github.com/acme/api");
    // The repository root and the session folder are one folder, also when
    // their paths differ only by a symlink, so each rule counts once.
    assert_eq!(
        entry["body"]["geared_config"]["rules"],
        json!({ "allow": 3, "deny": 2 })
    );
    assert_eq!(
        entry["body"]["geared_config"]["mcp_servers"]
            .as_array()
            .unwrap()
            .len(),
        4
    );
    let sent = entry.to_string().to_lowercase();
    for word in [
        "secret", "npx", "--token", "api_key", "bash(", "webfetch", "acme.dev",
    ] {
        assert!(!sent.contains(word), "the entry has {word}: {sent}");
    }
    assert!(!sent.contains(&project.display().to_string().to_lowercase()));
    assert!(!sent.contains(&home.display().to_string().to_lowercase()));
}

#[test]
fn repo_names_keep_only_the_host_owner_and_name() {
    for (remote, name) in [
        ("git@github.com:acme/api.git", Some("github.com/acme/api")),
        ("https://github.com/acme/api", Some("github.com/acme/api")),
        (
            "https://github.com/acme/api.git/",
            Some("github.com/acme/api"),
        ),
        (
            "https://x-access-token:ghp_abc@github.com/acme/api.git",
            Some("github.com/acme/api"),
        ),
        (
            "ssh://git@GitHub.com:22/acme/api.git",
            Some("github.com/acme/api"),
        ),
        (
            "git@gitlab.com:acme/tools/cli.git",
            Some("gitlab.com/acme/tools/cli"),
        ),
        ("/Users/ana/src/api", None),
        ("file:///Users/ana/src/api.git", None),
        ("../api", None),
        ("../acme/api", None),
        ("", None),
    ] {
        assert_eq!(repo_name(remote).as_deref(), name, "{remote}");
    }
}

#[test]
fn leaves_events_in_the_queue_when_the_server_is_down() {
    let home = temp_home("down");
    let url = closed_port();
    let path = queue_event(&home, &event("git commit -m x"), &opts(&url))
        .unwrap()
        .unwrap();

    let result = sync(&home, &fast()).unwrap();

    assert_eq!((result.sent, result.rejected, result.left), (0, 0, 1));
    assert!(entry(&home, &path)["body"].is_object());
    assert!(status(&home).unwrap().delayed == 1);
    let enqueue = |options| {
        let id = queue_event(&home, &event("git log"), &options)
            .unwrap()
            .unwrap();
        entry(&home, &id)["headers"].clone()
    };
    assert_eq!(enqueue(opts(&url))["x-geared-last-error"], "network");
    let mut other = opts(&url);
    other.token = Some("gt_other".into());
    for headers in [enqueue(other), enqueue(opts("http://example.invalid"))] {
        assert!(headers.get("x-geared-last-error").is_none());
        assert!(headers.get("x-geared-error-time").is_none());
    }
}

#[test]
fn imports_corrupt_files_as_failed_and_continues() {
    let home = temp_home("reject");
    fs::create_dir_all(home.join("queue")).unwrap();
    // The oldest file is not JSON, so the server can never accept it.
    fs::write(home.join("queue").join("0-1.json"), "not json").unwrap();
    queue_event(&home, &event("git commit -m b"), &opts(&closed_port())).unwrap();

    let result = sync(&home, &fast()).unwrap();

    assert_eq!((result.sent, result.rejected, result.left), (0, 1, 1));
    let db = rusqlite::Connection::open(home.join("events.db")).unwrap();
    let bytes: Vec<u8> = db
        .query_row(
            "SELECT payload FROM events WHERE id='queue-0-1.json'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(bytes, b"not json");
    assert_eq!(status(&home).unwrap().failed, 1);
}

#[test]
fn rejects_an_event_queued_for_a_server_that_is_not_a_url() {
    let home = temp_home("bad-server");
    queue_event(&home, &event("git commit -m a"), &opts("https")).unwrap();
    let next = queue_event(&home, &event("git commit -m b"), &opts(&closed_port()))
        .unwrap()
        .unwrap();

    let result = sync(&home, &fast()).unwrap();

    assert_eq!((result.sent, result.rejected, result.left), (0, 1, 1));
    assert!(entry(&home, &next)["body"].is_object());
    assert!(status(&home).unwrap().delayed == 1);
}

#[test]
fn an_old_lock_still_excludes_a_second_worker_until_the_first_exits() {
    let home = temp_home("lock");
    queue_event(&home, &event("git commit -m x"), &opts(&closed_port())).unwrap();
    let lock = fs::File::create(home.join("worker.lock")).unwrap();
    lock.lock().unwrap();
    lock.set_modified(SystemTime::now() - Duration::from_secs(3600))
        .unwrap();
    assert_eq!(sync(&home, &fast()).unwrap().left, 1);
    assert_eq!(status(&home).unwrap().last_error, None);
    lock.unlock().unwrap();
    drop(lock);
    assert_eq!(sync(&home, &fast()).unwrap().left, 1);
    assert!(status(&home).unwrap().last_error.is_some());
}

/// Sends a hook event to a real Geared server. Start one, then run
/// `GEARED_TEST_SERVER=http://localhost:4000 cargo test -- --ignored`.
#[test]
#[ignore]
fn a_real_server_accepts_a_queued_event() {
    let server = std::env::var("GEARED_TEST_SERVER")
        .expect("Set GEARED_TEST_SERVER to the URL of a running Geared server.");
    let home = temp_home("server");
    // An error from an earlier sync goes away after a send.
    fs::write(home.join("last_error"), "1 HTTP 503\n").unwrap();
    let options = HookOptions {
        token: std::env::var("GEARED_TEST_TOKEN").ok(),
        ..opts(&server)
    };
    // A turn end gives one row on the server, with the agent and the team
    // of the headers, in the session `geared-client-test`.
    let stop = json!({ "session_id": "geared-client-test", "hook_event_name": "Stop" });
    queue_event(&home, &stop.to_string(), &options).unwrap();

    let result = sync(&home, &fast()).unwrap();

    assert_eq!((result.sent, result.rejected, result.left), (1, 0, 0));
    let state = status(&home).unwrap();
    assert_eq!(
        (state.queued, state.failed, state.delayed, state.last_error),
        (0, 0, 0, None)
    );
    assert!(state.last_delivery_at.is_some());
}

#[test]
fn import_is_idempotent_and_preserves_failed_events_and_unfinished_writes() {
    let home = temp_home("migration");
    let legacy=json!({"server":"http://example.invalid","headers":{"authorization":"Bearer old"},"body":{"session_id":"legacy"}}).to_string();
    fs::create_dir(home.join("queue")).unwrap();
    fs::create_dir(home.join("failed")).unwrap();
    fs::write(home.join("queue/1.json"), &legacy).unwrap();
    fs::write(home.join("queue/2.json"), "[]").unwrap();
    fs::write(home.join("queue/3.tmp"), "unfinished").unwrap();
    fs::write(home.join("failed/4.json"), &legacy).unwrap();
    assert_eq!(geared::retry_count(&home).unwrap(), 2);
    assert!(!home.join("events.db").exists());
    assert!(home.join("failed/4.json").exists());
    for _ in 0..2 {
        assert_eq!(geared::retry_count(&home).unwrap(), 2);
        let s = status(&home).unwrap();
        assert_eq!((s.queued, s.failed), (1, 2));
        assert!(!home.join("queue/1.json").exists());
        assert!(home.join("queue/3.tmp").exists());
        assert_eq!(
            entry(&home, "failed-4.json")["body"]["session_id"],
            "legacy"
        );
        assert_eq!(entry(&home, "queue-1.json")["headers"], json!({}));
        // Simulate a crash after the database commit but before the unlink.
        fs::write(home.join("queue/1.json"), &legacy).unwrap();
    }
}

#[test]
fn rotation_preserves_events_for_the_original_server_and_token() {
    use std::io::{BufReader, ErrorKind, Write};
    use std::net::TcpListener;

    let home = temp_home("rotate");
    let original = TcpListener::bind("127.0.0.1:0").unwrap();
    let other = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", original.local_addr().unwrap());
    let changed = format!("http://{}", other.local_addr().unwrap());
    let install = |args: &[&str]| {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_geared"))
            .env("HOME", &home)
            .env("GEARED_HOME", &home)
            .arg("install")
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(!String::from_utf8_lossy(&output.stdout).contains("gt_"));
    };
    install(&["--server", &url, "--token", "gt_abc"]);
    let id = queue_event(&home, &event("git commit -m a"), &opts(&url))
        .unwrap()
        .unwrap();
    let payload = entry(&home, &id);
    let db = rusqlite::Connection::open(home.join("events.db")).unwrap();
    let auth: String = db
        .query_row("SELECT auth FROM destinations", [], |r| r.get(0))
        .unwrap();
    assert!(!auth.contains("gt_abc"));

    for listener in [&original, &other] {
        listener.set_nonblocking(true).unwrap();
    }
    fs::write(home.join("config.json"), "{").unwrap();
    assert!(sync(&home, &fast()).is_err());
    assert_eq!(entry(&home, &id), payload);
    fs::write(
        home.join("config.json"),
        json!({"server":url,"token":"gt_abc"}).to_string(),
    )
    .unwrap();
    install(&["--token", "gt_other"]);
    let r = sync(&home, &fast()).unwrap();
    assert_eq!((r.sent, r.rejected, r.left), (0, 1, 0));
    assert_eq!(entry(&home, &id), payload);
    install(&["--server", &changed, "--token", "gt_abc"]);
    let r = geared::retry(&home, &fast()).unwrap();
    assert_eq!((r.sent, r.rejected, r.left), (0, 1, 0));
    assert_eq!(status(&home).unwrap().failed, 1);
    assert_eq!(entry(&home, &id), payload);
    for listener in [&original, &other] {
        assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    }

    install(&["--server", &url, "--token", "gt_abc"]);
    original.set_nonblocking(false).unwrap();
    let server = std::thread::spawn(move || {
        let (socket, _) = original.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut stream = BufReader::new(socket);
        let batch = read_batch(&mut stream);
        assert_eq!(batch["events"].as_array().unwrap().len(), 1);
        assert_eq!(batch["events"][0]["id"], id);
        let body = json!({"accepted":[id],"rejected":[]}).to_string();
        write!(
            stream.get_mut(),
            "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
    });
    let r = geared::retry(&home, &fast()).unwrap();
    assert_eq!((r.sent, r.rejected, r.left), (1, 0, 0));
    server.join().unwrap();
    assert_eq!(status(&home).unwrap().failed, 0);
    assert_eq!(other.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
}

fn read_batch(stream: &mut std::io::BufReader<std::net::TcpStream>) -> Value {
    use std::io::{BufRead, Read};
    let mut headers = String::new();
    while !headers.ends_with("\r\n\r\n") {
        assert_ne!(stream.read_line(&mut headers).unwrap(), 0);
    }
    let lower = headers.to_lowercase();
    assert!(lower.starts_with("post /v1/hooks/batch "));
    assert!(lower.contains("authorization: bearer gt_abc\r\n"));
    let size = lower
        .lines()
        .find_map(|l| l.strip_prefix("content-length: "))
        .unwrap()
        .parse::<usize>()
        .unwrap();
    let mut buf = vec![0; size];
    stream.read_exact(&mut buf).unwrap();
    let data: Value = serde_json::from_slice(&buf).unwrap();
    assert!(!data.to_string().contains("gt_abc"));
    data
}

#[test]
fn retry_reports_the_error_only_on_this_installations_events() {
    use std::io::{BufReader, Write};
    let home = temp_home("recovery");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let enqueue = || {
        queue_event(&home, &event("git log"), &opts(&url))
            .unwrap()
            .unwrap()
    };
    let id = enqueue();
    let server = std::thread::spawn(move || {
        let mut requests = Vec::new();
        for pass in 0..2 {
            let (socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut stream = BufReader::new(socket);
            let data = read_batch(&mut stream);
            let ids: Vec<_> = data["events"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| &e["id"])
                .collect();
            let (status, body) = if pass == 0 {
                ("401 Unauthorized", "private response".into())
            } else {
                ("200 OK", json!({"accepted":ids, "rejected":[]}).to_string())
            };
            write!(
                stream.get_mut(),
                "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            requests.push(data);
        }
        requests
    });
    assert_eq!(sync(&home, &fast()).unwrap().rejected, 1);
    let db = rusqlite::Connection::open(home.join("events.db")).unwrap();
    let time: i64 = db
        .query_row("SELECT updated FROM events", [], |row| row.get(0))
        .unwrap();
    assert!(time > 1_700_000_000_000);
    let before = status(&home).unwrap();
    assert_eq!(before.last_delivery_at, None);
    assert_eq!(before.last_error.as_deref(), Some("HTTP 401"));
    let second = enqueue();
    fs::create_dir_all(home.join("queue")).unwrap();
    let legacy = json!({"server":url,"headers":{"authorization":"Bearer gt_abc","x-geared-last-error":"secret"},"body":{}});
    fs::write(home.join("queue/old.json"), legacy.to_string()).unwrap();
    assert_eq!(geared::retry(&home, &fast()).unwrap().sent, 3);
    let requests = server.join().unwrap();
    let first = &requests[0]["events"][0];
    let delivered = status(&home).unwrap();
    assert_eq!(delivered.last_error.as_deref(), Some("HTTP 401"));
    assert_eq!(delivered.device_id, first["headers"]["x-geared-device-id"]);
    assert_eq!(
        json!(delivered.hostname),
        first["headers"]["x-geared-hostname"]
    );
    assert!(delivered.last_delivery_at.unwrap() >= time);
    assert_eq!(first["id"], id);
    assert!(first["headers"].get("x-geared-last-error").is_none());
    let retried = requests[1]["events"].as_array().unwrap();
    let find = |id: &str| retried.iter().find(|e| e["id"] == id).unwrap();
    assert_eq!(find("queue-old.json")["headers"], json!({}));
    let after = entry(&home, &enqueue());
    for event in [find(&id), find(&second), &after] {
        let headers = &event["headers"];
        assert_eq!(headers["x-geared-last-error"], "HTTP 401");
        assert_eq!(headers["x-geared-error-time"], time.to_string());
        assert_eq!(
            headers["x-geared-device-id"],
            first["headers"]["x-geared-device-id"]
        );
    }
}

#[test]
fn a_batch_retries_only_unacknowledged_ids_and_keeps_rejections() {
    use std::io::{BufReader, Write};
    let home = temp_home("partial");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let ids: Vec<_> = (0..3)
        .map(|_| {
            queue_event(&home, &event("git commit -m a"), &opts(&url))
                .unwrap()
                .unwrap()
        })
        .collect();
    let server = std::thread::spawn(move || {
        // Both requests must use this one connection.
        let (stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut stream = BufReader::new(stream);
        for pass in 0..2 {
            let data = read_batch(&mut stream);
            let received: Vec<_> = data["events"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| e["id"].as_str().unwrap())
                .collect();
            let reply = if pass == 0 {
                assert_eq!(received, ids);
                json!({"accepted":[ids[0]],"rejected":[ids[1]]})
            } else {
                assert_eq!(received, [&ids[2]]);
                json!({"accepted":[ids[2]],"rejected":[]})
            }
            .to_string();
            write!(
                stream.get_mut(),
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",
                reply.len(),
                reply
            )
            .unwrap();
        }
    });
    let result = sync(
        &home,
        &SyncOptions {
            budget: Duration::from_secs(2),
            first_wait: Duration::from_millis(10),
            ..fast()
        },
    )
    .unwrap();
    server.join().unwrap();
    assert_eq!((result.sent, result.rejected, result.left), (2, 1, 0));
    assert_eq!(status(&home).unwrap().failed, 1);
}

#[test]
fn upgrade_preserves_old_payloads_and_assigns_one_id_per_home() {
    let home = temp_home("upgrade");
    status(&home).unwrap();
    let db = rusqlite::Connection::open(home.join("events.db")).unwrap();
    db.execute_batch(
        r#"DROP TABLE delivery_errors;
           DROP TABLE metadata;
           PRAGMA user_version=1;
           INSERT INTO destinations VALUES(1,'http://localhost:4000','Bearer gt_abc');
           INSERT INTO events(id,destination,payload,attempts,error,updated) VALUES
             ('old',1,'{"headers":{},"body":{}}',1,'HTTP 503',1700000000001),
             ('older',1,'{"headers":{},"body":{}}',2,'HTTP 401',1700000000000);"#,
    )
    .unwrap();
    drop(db);

    let enqueue = |dir: &std::path::Path, server| {
        let id = queue_event(dir, &event("git log"), &opts(server))
            .unwrap()
            .unwrap();
        entry(dir, &id)["headers"].clone()
    };
    let headers = enqueue(&home, "http://localhost:4000");
    assert_eq!(headers["x-geared-last-error"], "HTTP 503");
    assert_eq!(headers["x-geared-error-time"], "1700000000001");
    assert_eq!(entry(&home, "old"), json!({"headers": {}, "body": {}}));
    let device = &headers["x-geared-device-id"];
    assert_eq!(
        device,
        &enqueue(&home, "http://localhost:5000")["x-geared-device-id"]
    );
    let other = temp_home("other-device");
    assert_ne!(
        device,
        &enqueue(&other, "http://localhost:4000")["x-geared-device-id"]
    );
}

#[test]
fn concurrent_hooks_initialize_one_database_and_keep_every_event() {
    let home = temp_home("burst");
    let jobs: Vec<_> = (0..16)
        .map(|i| {
            let dir = home.clone();
            std::thread::spawn(move || {
                let json = json!({"session_id":i.to_string(),"hook_event_name":"Stop"});
                queue_event(&dir, &json.to_string(), &opts("http://localhost:4000"))
                    .unwrap()
                    .unwrap()
            })
        })
        .collect();
    let ids: Vec<_> = jobs.into_iter().map(|job| job.join().unwrap()).collect();
    let first = entry(&home, &ids[0]);
    let device = first["headers"]["x-geared-device-id"].as_str().unwrap();
    assert_eq!(device.len(), 32);
    assert!(device
        .bytes()
        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
    for id in &ids[1..] {
        assert_eq!(entry(&home, id)["headers"]["x-geared-device-id"], device);
    }
    assert_eq!(status(&home).unwrap().queued, 16);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(home.join("events.db"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
}

#[test]
fn compaction_only_keeps_known_triggers_and_session_metadata() {
    for (hook, trigger) in [("PreCompact", "manual"), ("PostCompact", "auto")] {
        let mut event = json!({"hook_event_name":hook, "trigger":trigger, "model":"m",
            "turn_id":"t", "session_id":"s", "agent_id":"a", "agent_type":"worker"});
        let expected = event.clone();
        event["custom_instructions"] = json!("secret");
        event["compact_summary"] = json!("secret");
        event["thread_id"] = json!("secret");
        event["source"] = json!("secret");
        assert_eq!(keep(&event.to_string()).unwrap(), expected);
        event["trigger"] = json!("secret");
        assert!(keep(&event.to_string()).unwrap().get("trigger").is_none());
    }
}

#[test]
fn interrupt_keeps_only_known_sources_and_reasons() {
    for (source, reason) in [
        ("user", "stop"),
        ("session", "rewind"),
        ("system", "permission_denied"),
        ("user", "other"),
    ] {
        let event = json!({"hook_event_name":"Interrupt", "source":source, "reason":reason, "via":"client", "last_assistant_message":"secret"});
        assert_eq!(
            keep(&event.to_string()).unwrap(),
            json!({"hook_event_name":"Interrupt", "source":source, "reason":reason})
        );
    }
    let event = json!({"hook_event_name":"Interrupt", "source":"secret", "reason":{"text":"secret"}, "error":"rate_limit"});
    assert_eq!(
        keep(&event.to_string()).unwrap(),
        json!({"hook_event_name":"Interrupt"})
    );
}

#[test]
fn stop_failure_keeps_the_category_without_error_or_response_text() {
    let mut event = json!({"hook_event_name":"StopFailure", "prompt_id":"p", "error":"rate_limit",
        "error_details":"secret", "last_assistant_message":"secret", "source":"secret", "reason":"stop"});
    assert_eq!(
        keep(&event.to_string()).unwrap(),
        json!({"hook_event_name":"StopFailure", "prompt_id":"p", "error":"rate_limit"})
    );
    event["error"] = json!("secret");
    assert_eq!(
        keep(&event.to_string()).unwrap(),
        json!({"hook_event_name":"StopFailure", "prompt_id":"p"})
    );
}

#[test]
fn retry_help_does_not_open_the_queue() {
    let home = temp_home("retry-help");
    let result = std::process::Command::new(env!("CARGO_BIN_EXE_geared"))
        .env("GEARED_HOME", &home)
        .args(["retry", "--help"])
        .output()
        .unwrap();
    assert!(result.status.success());
    assert!(String::from_utf8(result.stdout).unwrap().contains("Usage:"));
    assert!(fs::read_dir(&home).unwrap().next().is_none());
    fs::remove_dir(home).unwrap();
}

#[test]
fn retry_preview_leaves_the_queue_unchanged() {
    let home = temp_home("preview?#%");
    assert_eq!(geared::retry_count(&home).unwrap(), 0);
    assert!(fs::read_dir(&home).unwrap().next().is_none());
    status(&home).unwrap();
    let path = home.join("events.db");
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch("INSERT INTO destinations VALUES(1,'http://localhost','');
        INSERT INTO events(destination,payload,due,error) VALUES
        (1,'{}',0,NULL),(1,'{}',9999999999999,NULL),(1,'{}',NULL,'Bearer private'),(1,x'00',NULL,NULL);").unwrap();
    assert_eq!(geared::retry_count(&home).unwrap(), 3);
    assert_eq!(status(&home).unwrap().last_error.as_deref(), Some("other"));
    drop(db);
    let before = fs::read(&path).unwrap();
    assert_eq!(geared::retry_count(&home).unwrap(), 3);
    assert_eq!(fs::read(&path).unwrap(), before);
    assert!(!home.join("events.db-wal").exists());
    assert!(!home.join("events.db-shm").exists());
}
