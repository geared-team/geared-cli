//! The Geared client. Agent hooks call `geared hook`, which writes the event
//! to a local queue and starts `geared sync` in the background. `geared sync`
//! sends the queued events to the Geared server and removes each one only
//! after the server accepted it. A failed send stays in the queue for the
//! next sync, so an event is lost only when its file is deleted.
//!
//! The server ignores an event that it already has, so sending an event two
//! times is safe.

mod features;
pub mod install;
pub mod transcript;
pub mod update;

use features::{ends_with_question, prompt_features};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::thread::sleep;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The folder of the client: `GEARED_HOME`, or `~/.geared`.
pub fn home() -> PathBuf {
    if let Ok(dir) = std::env::var("GEARED_HOME") {
        return PathBuf::from(dir);
    }
    user_home().join(".geared")
}

/// The home folder of the person: `HOME`, or `USERPROFILE` on Windows.
pub fn user_home() -> PathBuf {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."))
}

fn queue_dir(home: &Path) -> PathBuf {
    home.join("queue")
}

fn failed_dir(home: &Path) -> PathBuf {
    home.join("failed")
}

/// Whether a shell command makes a git commit, by the rule of the server:
/// `git`, an optional `-C <folder>`, then `commit`.
pub fn commit_command(command: &str) -> bool {
    let words: Vec<&str> = command.split_whitespace().collect();
    words.iter().enumerate().any(|(i, w)| {
        let next = match words.get(i + 1) {
            Some(&"-C") => i + 3,
            _ => i + 1,
        };
        ends_with_word(w, "git")
            && words
                .get(next)
                .is_some_and(|c| starts_with_word(c, "commit"))
    })
}

/// Whether a shell command creates a pull request: `gh pr create`.
pub fn pr_command(command: &str) -> bool {
    let words: Vec<&str> = command.split_whitespace().collect();
    words
        .windows(3)
        .any(|w| ends_with_word(w[0], "gh") && w[1] == "pr" && starts_with_word(w[2], "create"))
}

fn word_char(c: Option<char>) -> bool {
    c.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// `word` ends with `name`, and no letter, digit or `_` comes before it.
fn ends_with_word(word: &str, name: &str) -> bool {
    word.strip_suffix(name)
        .is_some_and(|before| !word_char(before.chars().last()))
}

/// `word` starts with `name`, and no letter, digit or `_` comes after it.
fn starts_with_word(word: &str, name: &str) -> bool {
    word.strip_prefix(name)
        .is_some_and(|after| !word_char(after.chars().next()))
}

/// The short SHA in the output of `git commit`: the last word before the
/// first `]` of a line that starts with `[`, as `a07bb86` in
/// `[main a07bb86] Fix the parser`. 7 to 40 hex digits.
pub fn commit_sha(output: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let rest = line.strip_prefix('[')?;
        let inner = &rest[..rest.find(']')?];
        let start = inner
            .char_indices()
            .rev()
            .take_while(|(_, c)| word_char(Some(*c)))
            .last()
            .map_or(inner.len(), |(i, _)| i);
        let sha = &inner[start..];
        ((7..=40).contains(&sha.len()) && sha.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')))
            .then(|| sha.to_string())
    })
}

/// The pull request URLs in the output of `gh pr create`, each one once:
/// `https://github.com/<owner>/<name>/pull/<number>`.
pub fn pr_urls(output: &str) -> Vec<String> {
    let name = |s: &str| {
        s.find(|c: char| !(c.is_ascii_alphanumeric() || "_.-".contains(c)))
            .unwrap_or(s.len())
    };
    let mut urls: Vec<String> = vec![];
    for (at, _) in output.match_indices("https://github.com/") {
        let rest = &output[at + "https://github.com/".len()..];
        let owner = name(rest);
        let Some(rest2) = rest[owner..].strip_prefix('/') else {
            continue;
        };
        let repo = name(rest2);
        let Some(number) = rest2[repo..].strip_prefix("/pull/") else {
            continue;
        };
        let digits = number
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(number.len());
        if owner == 0 || repo == 0 || digits == 0 {
            continue;
        }
        let url = format!(
            "https://github.com/{}/{}/pull/{}",
            &rest[..owner],
            &rest2[..repo],
            &number[..digits]
        );
        if !urls.contains(&url) {
            urls.push(url);
        }
    }
    urls
}

// Claude Code, Codex and Gemini CLI send `tool_input.command`. Cursor
// sends `command` at the top level.
fn command_of(event: &Value) -> String {
    let command = if event["tool_input"]["command"].is_null() {
        &event["command"]
    } else {
        &event["tool_input"]["command"]
    };
    match command {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p.as_str())
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}

fn git(cwd: &str, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!text.is_empty()).then_some(text)
}

/// The repository of a remote URL as `host/owner/name`, as
/// `github.com/acme/api` for `git@github.com:acme/api.git`. A user name, a
/// password or a token in the URL, a port and the `.git` end go away. A
/// remote without a host, such as a folder on the machine, gives None, so
/// no path leaves the machine. The Geared server reads the same form as a
/// remote URL.
pub fn repo_name(remote: &str) -> Option<String> {
    let remote = remote.trim();
    let (rest, scp) = match remote.split_once("://") {
        Some((_, rest)) => (rest, false),
        None => (remote, true),
    };
    let host_end = rest.find('/').unwrap_or(rest.len());
    let rest = match rest[..host_end].rfind('@') {
        Some(at) => &rest[at + 1..],
        None => rest,
    };
    // `git@host:owner/name` has a colon before the path. A URL can have a
    // port after the host.
    let (host, path) = match (scp, rest.split_once(':'), rest.split_once('/')) {
        (true, Some((host, path)), _) if !host.contains('/') => (host, path),
        (_, _, Some((host, path))) => (host.split(':').next().unwrap_or(host), path),
        _ => return None,
    };
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let parts: Vec<&str> = path.split('/').collect();
    let valid = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
    };
    (host.contains('.')
        && !host.starts_with('.')
        && valid(host)
        && parts.len() >= 2
        && parts.iter().all(|p| valid(p)))
    .then(|| format!("{}/{}", host.to_ascii_lowercase(), parts.join("/")))
}

pub struct HookOptions {
    pub agent: String,
    pub server: String,
    pub team: Option<String>,
    /// The ingest token. It decides the team on the server.
    pub token: Option<String>,
    /// The home folder of the person, where the agent keeps its settings.
    pub user_home: PathBuf,
}

/// The fields that the client sends from every event. A field that is not
/// in this list, or in the extra list of its kind of event, never leaves
/// the machine.
const KEPT: [&str; 11] = [
    "session_id",
    "conversation_id",
    "hook_event_name",
    "prompt_id",
    "turn_id",
    "agent_id",
    "agent_type",
    "model",
    "source",
    "user_email",
    "permission_mode",
];

/// Fields that hold a value from a fixed list of the agent. The client sends
/// any other value as `other`, so a field can never carry free text.
const ENUMS: [(&str, &[&str]); 3] = [
    (
        "permission_mode",
        &[
            "default",
            "plan",
            "acceptEdits",
            "auto",
            "dontAsk",
            "bypassPermissions",
        ],
    ),
    (
        "notification_type",
        &[
            "permission_prompt",
            "idle_prompt",
            "elicitation_dialog",
            "agent_needs_input",
            "agent_completed",
            "ToolPermission",
        ],
    ),
    ("status", &["completed", "aborted", "error"]),
];

/// The part of a hook event that the client sends, or None when the input
/// is not JSON. A prompt keeps only its length, its origin and the features
/// of `prompt_features`. A tool call keeps only its name and sizes, unless
/// it is a commit or a pull request, where it keeps only the SHA or the
/// URLs (`shell_facts`). Any other event keeps the fields in `KEPT`, the
/// extra fields of its kind, and counts instead of lists.
pub fn keep(input: &str) -> Option<Value> {
    let event: Value = serde_json::from_str(input).ok()?;
    let hook = event["hook_event_name"].as_str().unwrap_or("");
    let tool = matches!(
        hook,
        "PostToolUse" | "AfterTool" | "postToolUse" | "afterShellExecution"
    );
    let command = command_of(&event);
    Some(match hook {
        "UserPromptSubmit" | "BeforeAgent" | "beforeSubmitPrompt" => strip_prompt(&event),
        _ if tool && (commit_command(&command) || pr_command(&command)) => {
            shell_facts(&event, &command)
        }
        _ if tool => sizes_only(&event),
        _ => keep_other(&event, hook),
    })
}

/// The facts that the server keeps from a commit or a pull request: the
/// short SHA of `git commit` as `commit_sha`, and the URLs of `gh pr
/// create` as `pr_urls`. The command and its output stay on the machine.
fn shell_facts(event: &Value, command: &str) -> Value {
    let output = if event["tool_response"].is_null() {
        &event["output"]
    } else {
        &event["tool_response"]
    };
    let output = text_of(output);
    let mut kept = keep_keys(event, &["tool_use_id", "tool_name", "generation_id"]);
    if let Some(sha) = commit_sha(&output).filter(|_| commit_command(command)) {
        kept["commit_sha"] = json!(sha);
    }
    let urls = if pr_command(command) {
        pr_urls(&output)
    } else {
        vec![]
    };
    if !urls.is_empty() {
        kept["pr_urls"] = json!(urls);
    }
    kept
}

/// Every text value in a tool response, one per line. The shape of the
/// response is different for each agent and tool.
fn text_of(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Array(items) => items.iter().map(text_of).collect::<Vec<_>>().join("\n"),
        Value::Object(map) => map.values().map(text_of).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

fn keep_other(event: &Value, hook: &str) -> Value {
    // The field with the last response of the agent, which only gives
    // `ended_with_question`.
    let (extra, response): (&[&str], &str) = match hook {
        // The OpenCode plugin of Geared sends tokens and cost as a Usage event.
        "Usage" => (&["message_id", "tokens", "cost"], ""),
        "Notification" => (&["notification_type"], ""),
        "PermissionRequest" => (&["tool_name"], ""),
        "PostToolUseFailure" | "postToolUseFailure" => (&["tool_use_id", "tool_name"], ""),
        "Stop" => (&[], "last_assistant_message"),
        "AfterAgent" => (&[], "prompt_response"),
        "stop" => (&["generation_id", "status"], ""),
        "afterAgentResponse" => (&["generation_id"], "text"),
        _ => (&[], ""),
    };
    let mut kept = keep_keys(event, extra);
    for list in ["background_tasks", "session_crons"] {
        if let Some(items) = event[list].as_array() {
            kept[list] = json!(items.len());
        }
    }
    // Booleans: a tool failure by interrupt, and a Cursor background agent
    // (`sessionStart`, `sessionEnd`).
    for flag in ["is_interrupt", "is_background_agent"] {
        if let Some(value) = event[flag].as_bool() {
            kept[flag] = json!(value);
        }
    }
    if let Some(text) = event[response].as_str() {
        kept["ended_with_question"] = json!(ends_with_question(text));
    }
    kept
}

/// Claude Code sends hand-backs from subagents, messages from other
/// sessions and task notifications as prompts. Their text starts with a tag.
fn prompt_origin(text: &str) -> &'static str {
    let text = text.trim_start();
    [
        ("<agent-message", "agent"),
        ("<cross-session-message", "cross_session"),
        ("<task-notification", "task"),
    ]
    .iter()
    .find(|(tag, _)| text.starts_with(tag))
    .map_or("human", |(_, origin)| origin)
}

/// Queues one hook event. Returns the path of the queued file, or None when
/// the input is not JSON.
pub fn queue_event(home: &Path, input: &str, opts: &HookOptions) -> io::Result<Option<PathBuf>> {
    let Some(mut event) = keep(input) else {
        return Ok(None);
    };
    let start = matches!(
        event["hook_event_name"].as_str(),
        Some("SessionStart" | "sessionStart")
    );
    let end = matches!(
        event["hook_event_name"].as_str(),
        Some("Stop" | "SessionEnd")
    );
    // The folder stays on the machine. Cursor sends the workspace folders
    // instead of `cwd`.
    let raw: Value = serde_json::from_str(input).unwrap_or_default();
    let cwd = raw["cwd"]
        .as_str()
        .or_else(|| raw["workspace_roots"][0].as_str())
        .map(String::from)
        .unwrap_or_else(|| {
            std::env::current_dir()
                .map(|d| d.display().to_string())
                .unwrap_or_else(|_| ".".into())
        });

    // The time of the event in Unix milliseconds, so an event that waits in
    // the queue keeps it, and a hook time and an OpenTelemetry time of the
    // same second keep their order.
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let mut headers = json!({ "x-geared-agent": opts.agent, "x-geared-time": millis.to_string() });
    if let Some(team) = &opts.team {
        headers["x-geared-team"] = json!(team);
    }
    if let Some(token) = &opts.token {
        headers["authorization"] = json!(format!("Bearer {token}"));
    }
    if let Some(repo) = git(&cwd, &["remote", "get-url", "origin"]).and_then(|url| repo_name(&url))
    {
        headers["x-geared-repo"] = json!(repo);
    }
    if let Some(head) = git(&cwd, &["rev-parse", "HEAD"]) {
        headers["x-geared-head"] = json!(head);
    }

    if start {
        event["geared_config"] = config_fingerprint(Path::new(&cwd), &opts.user_home, &opts.agent);
    }
    if end {
        if let Some(context) = session_context(home, &raw, Path::new(&cwd), opts) {
            event["geared_context"] = context.to_json();
        }
    }

    let entry = json!({ "server": opts.server, "headers": headers, "body": event });
    let dir = queue_dir(home);
    fs::create_dir_all(&dir)?;

    // Write to a temporary name, then rename, so sync never reads half a file.
    let name = format!("{}-{}", now_nanos(), std::process::id());
    let tmp = dir.join(format!("{name}.tmp"));
    let path = dir.join(format!("{name}.json"));
    let mut file = fs::File::create(&tmp)?;
    file.write_all(entry.to_string().as_bytes())?;
    file.sync_all()?;
    fs::rename(&tmp, &path)?;
    Ok(Some(path))
}

/// How long the client keeps the transcript progress of a session that
/// had no turn end since.
const STATE_DAYS: u64 = 7;

/// The context sizes of the session of a turn end or a session end, from
/// its transcript (`transcript::read`). Only names, counts and byte sizes of
/// the transcript leave the machine.
///
/// The progress of each session is in `state/<hash>.json` in the client
/// folder, so each turn end reads only the new part of the transcript. A
/// session end removes the file of its session, and each run removes the
/// files older than `STATE_DAYS` days.
fn session_context(
    home: &Path,
    raw: &Value,
    cwd: &Path,
    opts: &HookOptions,
) -> Option<transcript::Context> {
    let dir = home.join("state");
    let max_age = Duration::from_secs(STATE_DAYS * 24 * 60 * 60);
    for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > max_age);
        if old {
            let _ = fs::remove_file(entry.path());
        }
    }
    let path = raw["transcript_path"].as_str()?;
    let session = raw["session_id"].as_str()?;
    let key = format!("{}:{session}", opts.agent);
    let state = dir.join(format!("{:016x}.json", fnv1a(key.as_bytes())));
    let context = transcript::read(&opts.agent, Path::new(path), &state, cwd, &opts.user_home);
    if raw["hook_event_name"] == "SessionEnd" {
        let _ = fs::remove_file(&state);
    }
    context
}

fn text_len(value: &Value) -> usize {
    match value {
        Value::Null => 0,
        Value::String(s) => s.len(),
        other => other.to_string().len(),
    }
}

fn strip_prompt(event: &Value) -> Value {
    let text = ["prompt", "user_prompt", "message"]
        .iter()
        .filter_map(|k| event[*k].as_str())
        .max_by_key(|s| s.chars().count())
        .unwrap_or("");
    let mut kept = keep_keys(event, &["generation_id"]);
    kept["prompt_length"] = json!(text.chars().count());
    kept["prompt_origin"] = json!(prompt_origin(text));
    if let (Value::Object(kept), Value::Object(features)) = (&mut kept, prompt_features(text)) {
        kept.extend(features);
    }
    kept
}

/// The session, the tool and the sizes in bytes of the input and output.
/// The code of an `exec` call (Codex code mode) also gives the MCP tools
/// that it calls, as `mcp_tools` (`exec_mcp_tools`), when it calls one.
fn sizes_only(event: &Value) -> Value {
    let input = if event["tool_input"].is_null() {
        &event["command"]
    } else {
        &event["tool_input"]
    };
    let output = if event["tool_response"].is_null() {
        &event["output"]
    } else {
        &event["tool_response"]
    };
    let mut kept = keep_keys(event, &["tool_use_id"]);
    kept["tool_name"] = event["tool_name"].clone();
    kept["tool_input_bytes"] = json!(text_len(input));
    kept["tool_result_bytes"] = json!(text_len(output));
    if event["tool_name"] == "exec" {
        let tools = exec_mcp_tools(input);
        if !tools.is_empty() {
            kept["mcp_tools"] = json!(tools);
        }
    }
    kept
}

/// The most MCP tool names that one `exec` call sends.
pub const MAX_EXEC_TOOLS: usize = 50;

/// The MCP tools that the code in the strings of `value` calls, with the
/// number of references to each: `tools.mcp__<id>`, `tools["mcp__<id>"]`
/// and `tools['mcp__<id>']`, where `<id>` has letters, digits and `_`, and
/// no letter, digit or `_` comes before `tools`. A reference in a comment
/// or a string literal counts too. The first `MAX_EXEC_TOOLS` names in
/// sorted order. The code never leaves the machine.
pub fn exec_mcp_tools(value: &Value) -> BTreeMap<String, usize> {
    fn scan(value: &Value, found: &mut BTreeMap<String, usize>) {
        match value {
            Value::String(code) => {
                for (at, _) in code.match_indices("tools") {
                    if word_char(code[..at].chars().last()) {
                        continue;
                    }
                    let rest = &code[at + "tools".len()..];
                    let (rest, close) = match rest.as_bytes().first() {
                        Some(b'.') => (&rest[1..], None),
                        Some(b'[') => match rest.as_bytes().get(1) {
                            Some(q @ (b'"' | b'\'')) => (&rest[2..], Some(*q as char)),
                            _ => continue,
                        },
                        _ => continue,
                    };
                    let end = rest
                        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                        .unwrap_or(rest.len());
                    let id = &rest[..end];
                    let closed = close.is_none_or(|q| rest[end..].starts_with(q));
                    if closed && id.len() > "mcp__".len() && id.starts_with("mcp__") {
                        *found.entry(id.to_string()).or_insert(0) += 1;
                    }
                }
            }
            Value::Array(items) => items.iter().for_each(|v| scan(v, found)),
            Value::Object(map) => map.values().for_each(|v| scan(v, found)),
            _ => {}
        }
    }
    let mut found = BTreeMap::new();
    scan(value, &mut found);
    found.into_iter().take(MAX_EXEC_TOOLS).collect()
}

/// The fields in `KEPT` and in `extra` that the event has.
fn keep_keys(event: &Value, extra: &[&str]) -> Value {
    let mut kept = serde_json::Map::new();
    for &key in KEPT.iter().chain(extra) {
        let value = &event[key];
        if value.is_null() {
            continue;
        }
        let value = match ENUMS.iter().find(|(name, _)| *name == key) {
            Some((_, known)) => json!(value
                .as_str()
                .filter(|v| known.contains(v))
                .unwrap_or("other")),
            None => value.clone(),
        };
        kept.insert(key.into(), value);
    }
    Value::Object(kept)
}

/// The most skills that one session start sends.
pub const MAX_SKILLS: usize = 100;
/// The most characters of a skill name or folder.
pub const MAX_SKILL_NAME: usize = 64;
/// The largest `description_bytes` that a skill reports.
pub const MAX_DESCRIPTION_BYTES: usize = 100_000;
/// The largest `body_bytes` that a skill reports.
pub const MAX_BODY_BYTES: usize = 1_000_000;

/// The most MCP servers, plugins or plugin skills that one session start
/// sends. Each list has its own cap, so plugin skills never push out the
/// skills of the project and of the person.
pub const MAX_NAMES: usize = 100;

/// Hashes of the files that shape how an agent works, and the names of the
/// installed skills, so Geared can compare sessions with different
/// configurations. Only the hashes, the skill names and the lengths of the
/// skill descriptions and texts leave the machine, never the content. A
/// missing file has no entry.
///
/// A Claude Code session also sends its toolset (`toolset`): the names of
/// the MCP servers and of the enabled plugins, the skills of the plugins in
/// the skill list, and the number of allow and deny rules. Other agents keep
/// their MCP servers and rules in other files, so they send none of these.
pub fn config_fingerprint(cwd: &Path, home: &Path, agent: &str) -> Value {
    let files = [
        ("CLAUDE.md", cwd.join("CLAUDE.md")),
        ("AGENTS.md", cwd.join("AGENTS.md")),
        ("user CLAUDE.md", home.join(".claude/CLAUDE.md")),
        ("user AGENTS.md", home.join(".codex/AGENTS.md")),
    ];
    let mut parts = serde_json::Map::new();
    for (name, path) in files {
        if let Ok(bytes) = fs::read(&path) {
            parts.insert(name.into(), json!(format!("{:016x}", fnv1a(&bytes))));
        }
    }
    let root = git(&cwd.to_string_lossy(), &["rev-parse", "--show-toplevel"]).map(PathBuf::from);
    // Always a list, so the server can tell "no skills" from an older client.
    let mut skills = installed_skills(cwd, root.as_deref(), home);
    if agent == "claude_code" {
        let (fields, plugin_skills) = toolset(cwd, root.as_deref(), home);
        skills.extend(plugin_skills);
        parts.extend(fields);
    }
    parts.insert("skills".into(), Value::Array(skills));
    Value::Object(parts)
}

/// The toolset of a Claude Code session in `cwd`, as the fields
/// `mcp_servers`, `plugins` and `rules`, and the skills of the enabled
/// plugins. Each list is always there, also when it is empty, so the server
/// can tell "none" from an older client. Only names and counts leave the
/// machine: the commands, the arguments, the environment values and the
/// rules stay on it.
///
/// - `mcp_servers`: `{name, scope}` for each server in `.mcp.json` of the
///   project (`project`), in `mcpServers` of `~/.claude.json` (`user`) and
///   in the entry of the project in `projects` of `~/.claude.json`
///   (`local`). Sorted, at most `MAX_NAMES`.
/// - `plugins`: the keys (`name@marketplace`) that `enabledPlugins` turns
///   on in the settings of the person, then of the project, then in the
///   local settings of the project. A later file wins. Sorted, at most
///   `MAX_NAMES`.
/// - `rules`: `{allow, deny}`, the number of `permissions.allow` and
///   `permissions.deny` rules in these settings files together.
/// - The plugin skills: the skills in `skills/` of the folder where Claude
///   Code installed each enabled plugin (`~/.claude/plugins/
///   installed_plugins.json`), with the scope `plugin` and the name
///   `plugin:skill`, which is the name that Claude Code reports when the
///   skill runs. At most `MAX_NAMES`.
///
/// The project is `cwd` and the repository `root`.
pub fn toolset(
    cwd: &Path,
    root: Option<&Path>,
    home: &Path,
) -> (serde_json::Map<String, Value>, Vec<Value>) {
    let projects = claude_projects(cwd, root);
    let servers = mcp_servers(&projects, home);

    let mut settings = vec![read_json(&home.join(".claude/settings.json"))];
    for name in ["settings.json", "settings.local.json"] {
        for dir in &projects {
            settings.push(read_json(&dir.join(".claude").join(name)));
        }
    }
    let rules = |kind: &str| -> usize {
        settings
            .iter()
            .map(|s| s["permissions"][kind].as_array().map_or(0, Vec::len))
            .sum()
    };
    let mut enabled = std::collections::BTreeMap::new();
    for file in &settings {
        if let Some(map) = file["enabledPlugins"].as_object() {
            for (key, on) in map {
                enabled.insert(clean_name(key), on.as_bool() == Some(true));
            }
        }
    }
    let plugins: Vec<String> = enabled
        .into_iter()
        .filter(|(key, on)| *on && !key.is_empty())
        .map(|(key, _)| key)
        .take(MAX_NAMES)
        .collect();

    let mut fields = serde_json::Map::new();
    fields.insert(
        "mcp_servers".into(),
        servers
            .into_iter()
            .take(MAX_NAMES)
            .map(|(name, scope)| json!({ "name": name, "scope": scope }))
            .collect(),
    );
    fields.insert(
        "rules".into(),
        json!({ "allow": rules("allow"), "deny": rules("deny") }),
    );
    let skills = plugin_skills(home, &plugins);
    fields.insert("plugins".into(), json!(plugins));
    (fields, skills)
}

/// The folders whose Claude Code settings apply to a session in `cwd`: `cwd`,
/// and the repository `root` when it is another folder.
fn claude_projects(cwd: &Path, root: Option<&Path>) -> Vec<PathBuf> {
    // Git gives the real path of the root, so a folder behind a symlink
    // compares by its real path too, and its settings count once.
    let real = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let mut projects = vec![cwd.to_path_buf()];
    if let Some(root) = root.filter(|r| real(r) != real(cwd)) {
        projects.push(root.to_path_buf());
    }
    projects
}

/// The names of the MCP servers of a Claude Code session in `cwd`.
pub(crate) fn claude_server_names(cwd: &Path, home: &Path) -> Vec<String> {
    let root = git(&cwd.to_string_lossy(), &["rev-parse", "--show-toplevel"]).map(PathBuf::from);
    mcp_servers(&claude_projects(cwd, root.as_deref()), home)
        .into_iter()
        .map(|(name, _)| name)
        .collect()
}

/// The MCP servers of a Claude Code session in the `projects` folders, as
/// `(name, scope)` pairs, sorted and without empty names (`toolset`).
fn mcp_servers(projects: &[PathBuf], home: &Path) -> Vec<(String, &'static str)> {
    let user = read_json(&home.join(".claude.json"));
    let mut servers: Vec<(String, &str)> = vec![];
    let mut add = |list: &Value, scope| {
        if let Some(map) = list.as_object() {
            servers.extend(map.keys().map(|name| (clean_name(name), scope)));
        }
    };
    add(&user["mcpServers"], "user");
    for dir in projects {
        add(&read_json(&dir.join(".mcp.json"))["mcpServers"], "project");
        let canonical = fs::canonicalize(dir).unwrap_or_else(|_| dir.clone());
        for key in [dir, &canonical] {
            add(
                &user["projects"][key.to_string_lossy().as_ref()]["mcpServers"],
                "local",
            );
        }
    }
    servers.retain(|(name, _)| !name.is_empty());
    servers.sort();
    servers.dedup();
    servers
}

/// The skills of the enabled `plugins`, as `toolset` says. A plugin without
/// an install folder gives no skills.
fn plugin_skills(home: &Path, plugins: &[String]) -> Vec<Value> {
    let installed = read_json(&home.join(".claude/plugins/installed_plugins.json"));
    let mut skills: Vec<(String, String)> = vec![];
    for key in plugins {
        let Some(dir) = installed["plugins"][key.as_str()]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|install| install["installPath"].as_str())
            .map(PathBuf::from)
            .find(|dir| dir.is_dir())
        else {
            continue;
        };
        let plugin = read_json(&dir.join(".claude-plugin/plugin.json"))["name"]
            .as_str()
            .map(String::from)
            .unwrap_or_else(|| key.split('@').next().unwrap_or(key).to_string());
        for (folder, text) in skill_files(&dir.join("skills")) {
            let name = front_matter_name(&text)
                .map(|n| clean_name(&n))
                .filter(|n| !n.is_empty())
                .unwrap_or(folder);
            skills.push((clean_name(&format!("{plugin}:{name}")), text));
        }
    }
    skills.sort();
    skills.dedup_by(|a, b| a.0 == b.0);
    skills
        .into_iter()
        .take(MAX_NAMES)
        .map(|(name, text)| skill_entry(json!({ "name": name, "scope": "plugin" }), &text))
        .collect()
}

/// The JSON of a file, or null when the file is missing or is not JSON.
pub(crate) fn read_json(path: &Path) -> Value {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(Value::Null)
}

/// The skills in a skills folder: the folder name and the text of each
/// subfolder with a `SKILL.md`.
fn skill_files(dir: &Path) -> Vec<(String, String)> {
    let Ok(entries) = fs::read_dir(dir) else {
        return vec![];
    };
    entries
        .filter_map(|e| e.ok())
        .filter_map(|entry| {
            let text = fs::read_to_string(entry.path().join("SKILL.md")).ok()?;
            Some((clean_name(&entry.file_name().to_string_lossy()), text))
        })
        .collect()
}

/// A skill with the lengths of its description and of its text, each only
/// when it is not empty.
fn skill_entry(mut skill: Value, text: &str) -> Value {
    if let Some(bytes) = description_bytes(text) {
        skill["description_bytes"] = json!(bytes);
    }
    if let Some(bytes) = body_bytes(text) {
        skill["body_bytes"] = json!(bytes);
    }
    skill
}

/// The skills that Claude Code loads at the start of a session in `cwd`:
/// `.claude/skills` in `cwd` and in each parent folder up to the repository
/// `root` (project), and `~/.claude/skills` (personal). The home folder
/// gives only personal skills. A skill is a folder
/// with a `SKILL.md`. Its name is the `name` of the front matter, else the
/// folder name, as in Claude Code. `folder` is there only when it differs
/// from the name, because Claude Code reports a skill under both names.
/// `description_bytes` is the length of the front matter `description`, and
/// `body_bytes` the length of the text after the front matter. Each is there
/// only when it is not empty. Sorted by name and scope, at most
/// `MAX_SKILLS`, each name and folder cut to `MAX_SKILL_NAME` characters.
pub fn installed_skills(cwd: &Path, root: Option<&Path>, home: &Path) -> Vec<Value> {
    let cwd = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let root = root.map(|r| fs::canonicalize(r).unwrap_or_else(|_| r.to_path_buf()));
    let home = fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
    // A session in the home folder has the personal skills there, not
    // project skills.
    let mut dirs: Vec<(&str, PathBuf)> = vec![];
    for dir in cwd.ancestors() {
        if dir != home {
            dirs.push(("project", dir.join(".claude/skills")));
        }
        if root.as_deref().is_none_or(|root| dir == root) {
            break;
        }
    }
    dirs.push(("personal", home.join(".claude/skills")));

    let mut skills: Vec<(String, &str, String, String)> = vec![];
    for (scope, dir) in dirs {
        for (folder, text) in skill_files(&dir) {
            let name = front_matter_name(&text)
                .map(|n| clean_name(&n))
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| folder.clone());
            skills.push((name, scope, folder, text));
        }
    }
    skills.sort();
    skills.dedup_by(|a, b| a.0 == b.0 && a.1 == b.1);
    skills
        .into_iter()
        .take(MAX_SKILLS)
        .map(|(name, scope, folder, text)| {
            let mut skill = json!({ "name": name, "scope": scope });
            if folder != name {
                skill["folder"] = json!(folder);
            }
            skill_entry(skill, &text)
        })
        .collect()
}

/// The YAML front matter between the `---` lines at the top of a `SKILL.md`,
/// and the body after it. Without front matter, the whole text is the body.
fn split_front_matter(text: &str) -> (Option<&str>, &str) {
    let mut lines = text.split_inclusive('\n');
    let Some(first) = lines.next().filter(|line| line.trim_end() == "---") else {
        return (None, text);
    };
    let start = first.len();
    let mut end = start;
    for line in lines {
        if line.trim_end() == "---" {
            return (Some(&text[start..end]), &text[end + line.len()..]);
        }
        end += line.len();
    }
    (Some(&text[start..]), "")
}

/// The lines of the YAML front matter at the top of a `SKILL.md`.
fn front_matter(text: &str) -> Option<std::str::Lines<'_>> {
    split_front_matter(text).0.map(str::lines)
}

/// The length in bytes of the text of a `SKILL.md` after its front matter,
/// without the whitespace around it. None when the body is empty.
fn body_bytes(text: &str) -> Option<usize> {
    let body = split_front_matter(text).1.trim();
    (!body.is_empty()).then(|| body.len().min(MAX_BODY_BYTES))
}

/// The `name` in the YAML front matter at the top of a `SKILL.md`.
fn front_matter_name(text: &str) -> Option<String> {
    front_matter(text)?
        .find_map(|line| line.strip_prefix("name:"))
        .map(|value| value.trim().trim_matches(['"', '\'']).to_string())
}

/// The length in bytes of the front matter `description`, read as YAML
/// reads a plain, quoted, folded (`>`) or literal (`|`) scalar, without the
/// whitespace around it. None when the description is missing or empty.
fn description_bytes(text: &str) -> Option<usize> {
    let mut lines = front_matter(text)?;
    let first = lines
        .find_map(|line| line.strip_prefix("description:"))?
        .trim();
    let rest: Vec<&str> = lines
        .take_while(|line| line.trim().is_empty() || line.starts_with([' ', '\t']))
        .collect();
    let value = match first.chars().next() {
        Some('|') => {
            let indent = rest
                .iter()
                .find(|line| !line.trim().is_empty())
                .map_or(0, |line| line.len() - line.trim_start().len());
            rest.iter()
                .map(|line| line.get(indent..).unwrap_or(line.trim_start()))
                .collect::<Vec<_>>()
                .join("\n")
        }
        Some('>') => fold(rest),
        Some(quote @ ('"' | '\'')) => unquote(quote, &fold(std::iter::once(first).chain(rest))),
        _ => {
            let first = first.split(" #").next().unwrap_or_default();
            fold(std::iter::once(first).chain(rest))
        }
    };
    let value = value.trim();
    (!value.is_empty()).then(|| value.len().min(MAX_DESCRIPTION_BYTES))
}

/// Lines folded as in YAML: a line break becomes a space, and an empty line
/// becomes a line break.
fn fold<'a>(lines: impl IntoIterator<Item = &'a str>) -> String {
    let mut text = String::new();
    for line in lines.into_iter().map(str::trim) {
        if line.is_empty() {
            text.push('\n');
        } else {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push(' ');
            }
            text.push_str(line);
        }
    }
    text
}

/// The text between the opening `quote` and its closing quote. In double
/// quotes, a backslash escape counts as its one character. In single
/// quotes, `''` is one quote.
fn unquote(quote: char, raw: &str) -> String {
    let mut chars = raw.chars().skip(1).peekable();
    let mut text = String::new();
    while let Some(c) = chars.next() {
        if quote == '"' && c == '\\' {
            text.extend(chars.next());
        } else if quote == '\'' && c == '\'' && chars.peek() == Some(&'\'') {
            text.push(chars.next().unwrap_or(c));
        } else if c == quote {
            break;
        } else {
            text.push(c);
        }
    }
    text
}

/// A name without control characters, cut to `MAX_SKILL_NAME` characters.
pub(crate) fn clean_name(name: &str) -> String {
    name.chars()
        .filter(|c| !c.is_control())
        .take(MAX_SKILL_NAME)
        .collect::<String>()
        .trim()
        .to_string()
}

/// FNV-1a, 64 bits: small and stable across versions. Not for security.
pub fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, b| {
        (hash ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
    })
}

fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

/// The queued files, oldest first.
pub fn queued(home: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(queue_dir(home))
        .map(|rd| {
            rd.filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.extension().is_some_and(|x| x == "json"))
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    files
}

#[derive(Debug, PartialEq)]
pub enum Sent {
    /// The server accepted the event.
    Accepted,
    /// The server will never accept the event, for example a 400.
    Rejected(String),
    /// Try again later: a network error, a 429 or a 5xx.
    Retry(String),
}

/// What to do with the answer of the server: the HTTP status, or the
/// error when no answer came. A request that cannot be built, such as one
/// to the server `https`, fails the same way on every try, so it is rejected.
pub fn outcome(answer: Result<u16, ureq::Error>) -> Sent {
    match answer {
        Ok(code) if code < 400 => Sent::Accepted,
        Ok(code) if code >= 500 || code == 429 => Sent::Retry(format!("HTTP {code}")),
        Ok(code) => Sent::Rejected(format!("HTTP {code}")),
        Err(error @ (ureq::Error::Http(_) | ureq::Error::BadUri(_))) => {
            Sent::Rejected(error.to_string())
        }
        Err(error) => Sent::Retry(error.to_string()),
    }
}

/// The URL, the headers and the body of the request for a queued entry.
pub fn request(entry: &Value) -> (String, Vec<(String, String)>, String) {
    let server = entry["server"].as_str().unwrap_or("").trim_end_matches('/');
    let mut headers = vec![("content-type".to_string(), "application/json".to_string())];
    if let Some(map) = entry["headers"].as_object() {
        for (k, v) in map {
            if let Some(v) = v.as_str() {
                headers.push((k.clone(), v.to_string()));
            }
        }
    }
    (
        format!("{server}/v1/hooks"),
        headers,
        entry["body"].to_string(),
    )
}

/// The TLS crypto of every connection, to the server and to GitHub: rustls
/// with aws-lc-rs, which offers the post-quantum key exchange X25519MLKEM768
/// first.
pub fn tls_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

/// The HTTP client of every request, to the server and to GitHub. `timeout`
/// covers the whole request. The client uses no proxy from the environment.
pub fn agent(connect: Duration, timeout: Duration) -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder()
        .unversioned_rustls_crypto_provider(tls_provider())
        .build();
    ureq::Agent::config_builder()
        .tls_config(tls)
        .proxy(None)
        .timeout_connect(Some(connect))
        .timeout_global(Some(timeout))
        .build()
        .into()
}

pub fn send(path: &Path, timeout: Duration) -> Sent {
    let entry: Value = match fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
    {
        Some(v) => v,
        None => return Sent::Rejected("the queued file is not JSON".into()),
    };
    let (url, headers, body) = request(&entry);
    let mut req = agent(timeout, timeout).post(&url);
    for (k, v) in &headers {
        req = req.header(k, v);
    }
    outcome(match req.send(&body) {
        Ok(response) => Ok(response.status().as_u16()),
        Err(ureq::Error::StatusCode(code)) => Ok(code),
        Err(e) => Err(e),
    })
}

/// The wait after one more failure: double the last wait, up to `max`.
pub fn next_wait(wait: Duration, max: Duration) -> Duration {
    (wait * 2).min(max)
}

pub struct SyncOptions {
    /// How long one sync may run before it leaves the rest for the next one.
    pub budget: Duration,
    /// The first wait after a failure. Each failure doubles it, up to `max_wait`.
    pub first_wait: Duration,
    pub max_wait: Duration,
    pub timeout: Duration,
}

impl Default for SyncOptions {
    fn default() -> Self {
        SyncOptions {
            budget: Duration::from_secs(300),
            first_wait: Duration::from_secs(1),
            max_wait: Duration::from_secs(60),
            timeout: Duration::from_secs(10),
        }
    }
}

#[derive(Debug, Default, PartialEq)]
pub struct SyncResult {
    pub sent: usize,
    pub rejected: usize,
    pub left: usize,
}

/// Sends the queue in order. Only one sync runs at a time. A rejected event
/// moves to `failed/`, so it cannot block the queue.
pub fn sync(home: &Path, opts: &SyncOptions) -> io::Result<SyncResult> {
    let _lock = match Lock::take(home)? {
        Some(lock) => lock,
        None => {
            return Ok(SyncResult {
                left: queued(home).len(),
                ..Default::default()
            })
        }
    };
    let started = std::time::Instant::now();
    let mut result = SyncResult::default();
    let mut wait = opts.first_wait;

    'outer: loop {
        let files = queued(home);
        if files.is_empty() {
            break;
        }
        for path in files {
            loop {
                match send(&path, opts.timeout) {
                    Sent::Accepted => {
                        let _ = fs::remove_file(&path);
                        let _ = fs::remove_file(home.join("last_error"));
                        result.sent += 1;
                        wait = opts.first_wait;
                        break;
                    }
                    Sent::Rejected(reason) => {
                        fs::create_dir_all(failed_dir(home))?;
                        let _ = fs::rename(&path, failed_dir(home).join(path.file_name().unwrap()));
                        note_error(home, &reason);
                        result.rejected += 1;
                        break;
                    }
                    Sent::Retry(reason) => {
                        note_error(home, &reason);
                        if started.elapsed() + wait > opts.budget {
                            break 'outer;
                        }
                        sleep(wait);
                        wait = next_wait(wait, opts.max_wait);
                    }
                }
            }
        }
    }

    result.left = queued(home).len();
    Ok(result)
}

fn note_error(home: &Path, reason: &str) {
    let _ = fs::write(
        home.join("last_error"),
        format!("{} {reason}\n", now_nanos() / 1_000_000_000),
    );
}

/// A lock file that one sync holds. A lock older than 10 minutes belongs to
/// a sync that died, so the next sync takes it over.
struct Lock(PathBuf);

impl Lock {
    fn take(home: &Path) -> io::Result<Option<Lock>> {
        fs::create_dir_all(home)?;
        let path = home.join("sync.lock");
        if let Ok(meta) = fs::metadata(&path) {
            let stale = meta
                .modified()
                .ok()
                .and_then(|m| m.elapsed().ok())
                .is_some_and(|age| age > Duration::from_secs(600));
            if stale {
                let _ = fs::remove_file(&path);
            }
        }
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut f) => {
                let _ = write!(f, "{}", std::process::id());
                Ok(Some(Lock(path)))
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(None),
            Err(e) => Err(e),
        }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// The number of queued and failed events, and the last error.
pub fn status(home: &Path) -> (usize, usize, Option<String>) {
    let failed = fs::read_dir(failed_dir(home))
        .map(|rd| rd.count())
        .unwrap_or(0);
    let last = fs::read_to_string(home.join("last_error"))
        .ok()
        .map(|s| s.trim().to_string());
    (queued(home).len(), failed, last)
}
