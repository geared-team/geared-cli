use geared::transcript::{claude_code, codex, read, server_of, Context, Server, Skill};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

/// A path in a test folder that no other call gets, for a transcript or a
/// state file that does not exist yet.
fn temp_file(name: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!("geared-test-transcript-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{}-{name}", NEXT.fetch_add(1, Ordering::Relaxed)));
    let _ = fs::remove_file(&path);
    path
}

/// The context of a whole transcript, read in one run with a new state.
fn once(path: &Path, servers: &[String]) -> Option<Context> {
    claude_code(path, &temp_file("state.json"), servers)
}

/// The lines of a fixture, each with its line break.
fn lines(name: &str) -> Vec<String> {
    fs::read_to_string(fixture(name))
        .unwrap()
        .split_inclusive('\n')
        .map(String::from)
        .collect()
}

fn server(name: &str, listed: (usize, usize), loaded: (usize, usize), deferred: bool) -> Server {
    Server {
        name: name.into(),
        listed_tools: listed.0,
        listed_bytes: listed.1,
        loaded_tools: loaded.0,
        loaded_bytes: loaded.1,
        deferred,
    }
}

fn skill(name: &str, listed_bytes: usize) -> Skill {
    Skill {
        name: name.into(),
        listed_bytes,
    }
}

#[test]
fn a_claude_code_transcript_gives_the_listed_and_loaded_sizes_of_each_server() {
    let context = once(&fixture("claude_code_transcript.jsonl"), &[]).unwrap();
    assert_eq!(
        context.servers,
        vec![
            // Deferred: search and fetch stay after the removal of index and
            // fetch and the re-add of fetch, at the name length plus 1 byte.
            // A search loaded the search tool: the record and the second
            // shape hold the same definition, so it counts once.
            server("docs", (2, 18 + 17), (1, 173), true),
            // Not deferred: only the tools of the latest shape, at the JSON
            // length of the definition. The list tool left the shape.
            server("notes", (1, 200), (0, 0), false),
            // Without the config names, the server is the part before the
            // next `__`.
            server("acme", (1, 24), (0, 0), true),
        ]
    );
    // Bash, CronCreate and advisor are not MCP tools.
    assert_eq!(
        context.skills,
        vec![
            // The entry has the cut that Claude Code applied: 1,536
            // characters, the last one a 3-byte `…`.
            skill("gamma", 9 + 1535 + 3),
            // A line that looks like an entry but whose name is not the
            // next listed name stays in the entry above.
            skill("beta", 72),
            // An entry can have an alias after the name. `ghost` is in the
            // names but has no entry, and the entries after it still count.
            skill("epsilon", 45),
            // A listing with `isInitial: false` adds to the one before.
            skill("delta", 32),
            skill("alpha", 28),
        ]
    );
}

#[test]
fn the_config_names_decide_a_server_name_with_two_underscores() {
    let config = ["acme".to_string(), "acme__wiki".to_string()];
    let context = once(&fixture("claude_code_transcript.jsonl"), &config).unwrap();
    let names: Vec<&str> = context.servers.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["docs", "notes", "acme__wiki"]);

    // Claude Code changes the characters of a name other than letters,
    // digits, `_` and `-` to `_`, and the tool name has that form.
    let config = ["Linear (prod)".to_string()];
    assert_eq!(
        server_of("mcp__Linear__prod___issues", &config).as_deref(),
        Some("Linear__prod_")
    );
    assert_eq!(
        server_of("mcp__Linear__x", &config).as_deref(),
        Some("Linear")
    );
    assert_eq!(server_of("Bash", &config), None);
}

#[test]
fn a_transcript_that_cannot_be_read_gives_no_context() {
    assert_eq!(once(&fixture("missing.jsonl"), &[]), None);
    // A line of a type that the reader uses is cut short.
    assert_eq!(
        once(&fixture("claude_code_transcript_broken.jsonl"), &[]),
        None
    );
    // A transcript without the lines that the reader uses, as from an
    // older Claude Code, says nothing about the context.
    assert_eq!(once(&fixture("claude_code_hooks.jsonl"), &[]), None);
    // An agent without a reader.
    let home = std::env::temp_dir().join("geared-test-no-home");
    assert_eq!(
        read(
            "cursor",
            &fixture("claude_code_transcript.jsonl"),
            &temp_file("state.json"),
            &home,
            &home
        ),
        None
    );
}

#[test]
fn a_codex_rollout_gives_the_listed_servers_and_the_tools_that_exec_loaded() {
    let context = codex(&fixture("codex_rollout.jsonl"), &temp_file("state.json")).unwrap();
    assert_eq!(
        context.servers,
        vec![
            // The line `- mcp__docs: <instructions>` and its line break. The
            // search tool came back from exec in two outputs and counts once.
            server("docs", (0, 46), (1, 147), true),
            // The listed name decides a server name with `__`. The tool was
            // in other text and in an indented object.
            server("acme__wiki", (0, 32), (1, 78), true),
            server("plain", (0, 15), (0, 0), true),
        ]
    );
    // The first world state is not the latest, so `old` is gone. Prose that
    // names a tool loads nothing, and `exec_command` is not an MCP tool.
    assert_eq!(
        context.skills,
        vec![
            // The name is the text before the first `: `.
            skill("team:review", 85),
            // The same skill from two folders counts its longest line once.
            skill("alpha", 81),
        ]
    );
    assert_eq!(
        codex(
            &fixture("codex_rollout_broken.jsonl"),
            &temp_file("state.json")
        ),
        None
    );
    // A rollout without a world state, as from an older Codex.
    assert_eq!(
        codex(&fixture("codex_hooks.jsonl"), &temp_file("state.json")),
        None
    );
}

#[test]
fn two_runs_with_an_append_between_give_the_context_of_one_run() {
    let lines = lines("claude_code_transcript.jsonl");
    let (first, rest) = lines.split_at(5);
    let transcript = temp_file("transcript.jsonl");
    let state = temp_file("state.json");

    // The agent still writes the sixth line: the run stops before it.
    let half = rest[0].len() / 2;
    fs::write(&transcript, first.concat() + &rest[0][..half]).unwrap();
    assert!(claude_code(&transcript, &state, &[]).is_some());

    // A second run reads only the new bytes. An edit of a line that the
    // first run read, at the same length, does not change the context: a
    // new read would not find the entry of alpha.
    let read = fs::read_to_string(&transcript).unwrap();
    let edited = read.replacen("- alpha: ", "- ALPHA: ", 1);
    assert_ne!(read, edited);
    fs::write(&transcript, edited + &rest[0][half..] + &rest[1..].concat()).unwrap();
    assert_eq!(
        claude_code(&transcript, &state, &[]),
        once(&fixture("claude_code_transcript.jsonl"), &[])
    );
}

#[test]
fn a_transcript_shorter_than_the_last_run_is_read_again_from_the_start() {
    let lines = lines("claude_code_transcript.jsonl");
    let transcript = temp_file("transcript.jsonl");
    let state = temp_file("state.json");
    fs::write(&transcript, lines.concat()).unwrap();
    claude_code(&transcript, &state, &[]).unwrap();

    fs::write(&transcript, lines[..4].concat()).unwrap();
    let short = temp_file("short.jsonl");
    fs::write(&short, lines[..4].concat()).unwrap();
    let context = claude_code(&transcript, &state, &[]).unwrap();
    assert_eq!(Some(&context), once(&short, &[]).as_ref());
    // Before the first shape, notes is not there.
    assert!(context.servers.iter().all(|s| s.name != "notes"));
}

#[test]
fn a_run_reads_at_most_the_byte_cap_and_the_next_run_goes_on() {
    let lines = lines("claude_code_transcript.jsonl");
    let (first, rest) = lines.split_at(4);
    let filler = format!(
        "{{\"type\":\"filler\",\"pad\":\"{}\"}}\n",
        "x".repeat(1 << 20)
    );
    let transcript = temp_file("transcript.jsonl");
    let state = temp_file("state.json");
    let size = geared::transcript::MAX_NEW_BYTES as usize;
    fs::write(
        &transcript,
        first.concat() + &filler.repeat(size / filler.len() + 2) + &rest.concat(),
    )
    .unwrap();

    // The first run stops in the filler, before the first shape.
    let early = claude_code(&transcript, &state, &[]).unwrap();
    assert!(early.servers.iter().all(|s| s.name != "notes"));
    assert_eq!(
        claude_code(&transcript, &state, &[]),
        once(&fixture("claude_code_transcript.jsonl"), &[])
    );
    let _ = fs::remove_file(&transcript);
}
