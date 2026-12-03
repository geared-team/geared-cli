//! The context cost of a session, read from the transcript of the agent on
//! the machine: for each MCP server, the tools in the context and their
//! sizes, and for each skill, the size of its entry in the skill list. Only
//! names, counts and byte lengths leave the machine, never a description, a
//! schema, a prompt or other text of the transcript.
//!
//! Each agent format has its own reader, which returns the same `Context`.

use crate::clean_name;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::Path;

/// The most new bytes of a transcript that one run reads. A longer
/// transcript catches up over the next runs.
pub const MAX_NEW_BYTES: u64 = 64 * 1024 * 1024;
/// The most MCP servers that one event sends.
pub const MAX_SERVERS: usize = 50;
/// The most skills that one event sends.
pub const MAX_LISTED_SKILLS: usize = 200;

#[derive(Debug, Default, PartialEq)]
pub struct Context {
    pub servers: Vec<Server>,
    pub skills: Vec<Skill>,
}

#[derive(Debug, Default, PartialEq)]
pub struct Server {
    pub name: String,
    pub listed_tools: usize,
    pub loaded_tools: usize,
    pub listed_bytes: usize,
    pub loaded_bytes: usize,
    /// The agent lists at least one tool of the server by its name only,
    /// and loads its definition on demand.
    pub deferred: bool,
}

#[derive(Debug, PartialEq)]
pub struct Skill {
    pub name: String,
    pub listed_bytes: usize,
}

impl Context {
    pub fn to_json(&self) -> Value {
        json!({
            "mcp_servers": self.servers.iter().map(|s| json!({
                "name": s.name,
                "listed_tools": s.listed_tools,
                "loaded_tools": s.loaded_tools,
                "listed_bytes": s.listed_bytes,
                "loaded_bytes": s.loaded_bytes,
                "deferred": s.deferred,
            })).collect::<Vec<_>>(),
            "skills": self.skills.iter().map(|s| json!({
                "name": s.name,
                "listed_bytes": s.listed_bytes,
            })).collect::<Vec<_>>(),
        })
    }
}

/// The context of the session of `agent` in `cwd`, from the transcript at
/// `path` and the progress in the file `state` (`follow`), or None when the
/// agent has no reader or the transcript cannot be read. The MCP servers in
/// the configuration of the agent name the servers of the tools
/// (`server_of`). `home` is the home folder of the person.
pub fn read(agent: &str, path: &Path, state: &Path, cwd: &Path, home: &Path) -> Option<Context> {
    match agent {
        "claude_code" => claude_code(path, state, &crate::claude_server_names(cwd, home)),
        "codex" => codex(path, state),
        _ => None,
    }
}

/// The MCP server of a tool name `mcp__<server>__<tool>`, or None for a
/// tool that is not an MCP tool. Claude Code changes each character of a
/// server name other than a letter, a digit, `_` and `-` to `_`, so a
/// server name can hold `__`. The server is the longest such name in
/// `servers` that the tool name starts with (`mcp__<name>__`), else the part
/// before the next `__`. The Geared server reads tool names by the same rule.
pub fn server_of(tool: &str, servers: &[String]) -> Option<String> {
    let rest = tool.strip_prefix("mcp__")?;
    let normal = |name: &String| -> String {
        name.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    };
    let name = servers
        .iter()
        .map(normal)
        .filter(|n| {
            !n.is_empty()
                && rest
                    .strip_prefix(n.as_str())
                    .is_some_and(|after| after.starts_with("__"))
        })
        .max_by_key(String::len)
        .unwrap_or_else(|| rest.split("__").next().unwrap_or_default().to_string());
    Some(clean_name(&name)).filter(|n| !n.is_empty())
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Deferred,
    Listed,
    Loaded,
}

/// What a reader knows of a transcript after the bytes before `offset`: the
/// tool and skill sizes of the lines so far, by name, and whether a line
/// was of a type that the reader uses. The client keeps it in a state file
/// for each session, so each run reads only the new lines. Each reader uses
/// the maps that it needs.
#[derive(Debug, Default, PartialEq)]
struct Progress {
    path: String,
    offset: u64,
    seen: bool,
    deferred: BTreeMap<String, usize>,
    listed: BTreeMap<String, usize>,
    loaded: BTreeMap<String, usize>,
    skills: BTreeMap<String, usize>,
}

impl Progress {
    /// The progress in the file `state`, or none when the file is missing
    /// or is not a state file.
    fn load(state: &Path) -> Progress {
        let json = crate::read_json(state);
        let map = |key: &str| -> BTreeMap<String, usize> {
            json[key]
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(name, size)| Some((name.clone(), size.as_u64()? as usize)))
                .collect()
        };
        Progress {
            path: json["path"].as_str().unwrap_or_default().to_string(),
            offset: json["offset"].as_u64().unwrap_or(0),
            seen: json["seen"].as_bool() == Some(true),
            deferred: map("deferred"),
            listed: map("listed"),
            loaded: map("loaded"),
            skills: map("skills"),
        }
    }

    /// Writes the progress to the file `state`, through a temporary file, so
    /// a run never reads half a state. A failed write only costs a new read.
    fn save(&self, state: &Path) {
        let json = json!({
            "path": self.path,
            "offset": self.offset,
            "seen": self.seen,
            "deferred": self.deferred,
            "listed": self.listed,
            "loaded": self.loaded,
            "skills": self.skills,
        });
        let tmp = state.with_extension("tmp");
        let _ = state
            .parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|_| fs::write(&tmp, json.to_string()))
            .and_then(|_| fs::rename(&tmp, state));
    }
}

/// The context of the transcript at `path`. The progress in the file
/// `state` says where the last run stopped. `use_line` adds each new line
/// that holds one of the quoted `types`, parsed as JSON, to the progress,
/// and says whether it used the line. `context` gives the context of the
/// progress. A line without one of the types is not parsed, so a long
/// transcript reads fast.
///
/// - A run reads the complete lines after the offset, at most
///   `MAX_NEW_BYTES`, and saves the new progress. A line that the agent
///   still writes waits for the next run.
/// - A transcript that is shorter than the offset, or at another path, is
///   new: the run reads it from the start.
/// - None, and the progress stays as it was, when the file is missing, or
///   a new line is not UTF-8, or a new line with one of the types is not
///   JSON.
/// - None also when no line so far was used: a transcript without these
///   lines comes from a version of the agent that does not write them, and
///   says nothing about the context.
fn follow(
    path: &Path,
    state: &Path,
    types: &[&str],
    use_line: impl Fn(&Value, &mut Progress) -> bool,
    context: impl FnOnce(&Progress) -> Context,
) -> Option<Context> {
    let mut file = fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let name = path.to_string_lossy();
    let mut progress = Progress::load(state);
    if len < progress.offset || progress.path != name {
        progress = Progress {
            path: name.into(),
            ..Default::default()
        };
    }
    file.seek(SeekFrom::Start(progress.offset)).ok()?;
    let start = progress.offset;
    let mut reader = BufReader::new(file);
    let mut bytes = vec![];
    while progress.offset - start < MAX_NEW_BYTES {
        bytes.clear();
        let read = reader.read_until(b'\n', &mut bytes).ok()?;
        if bytes.last() != Some(&b'\n') {
            break;
        }
        let line = std::str::from_utf8(&bytes).ok()?;
        if types.iter().any(|t| line.contains(t)) {
            let line = serde_json::from_str(line).ok()?;
            progress.seen |= use_line(&line, &mut progress);
        }
        progress.offset += read as u64;
    }
    progress.save(state);
    progress.seen.then(|| context(&progress))
}

/// The entry of the server `name`, added when it is not there.
fn server(servers: &mut BTreeMap<String, Server>, name: String) -> &mut Server {
    servers.entry(name.clone()).or_insert_with(|| Server {
        name,
        ..Default::default()
    })
}

/// The servers and the skills, each list the largest first and cut to its
/// cap, so a cap drops the smallest.
fn context(servers: BTreeMap<String, Server>, skills: BTreeMap<String, usize>) -> Context {
    let mut servers: Vec<Server> = servers.into_values().collect();
    servers.sort_by(|a, b| {
        (b.listed_bytes + b.loaded_bytes)
            .cmp(&(a.listed_bytes + a.loaded_bytes))
            .then_with(|| a.name.cmp(&b.name))
    });
    servers.truncate(MAX_SERVERS);
    let mut skills: Vec<Skill> = skills
        .into_iter()
        .map(|(name, listed_bytes)| Skill { name, listed_bytes })
        .collect();
    skills.sort_by(|a, b| {
        b.listed_bytes
            .cmp(&a.listed_bytes)
            .then_with(|| a.name.cmp(&b.name))
    });
    skills.truncate(MAX_LISTED_SKILLS);
    Context { servers, skills }
}

const CLAUDE_CODE_TYPES: [&str; 4] = [
    "\"api-request-shape\"",
    "\"deferred_tools_delta\"",
    "\"deferred_tools_record\"",
    "\"skill_listing\"",
];

/// The context of a Claude Code session, from its transcript:
///
/// - Listed MCP tools: a deferred tool sends only its name, from the
///   `deferred_tools_delta` attachments (`addedNames`, minus
///   `removedNames`, plus `readdedNames`), for the name length plus 1 byte
///   (the line break). A tool that is not deferred sends its definition,
///   from the `shape.tools` of the latest `api-request-shape` line without
///   `defer_loading`, for the JSON length of the definition.
/// - Loaded MCP tools: the definitions that a tool search loaded during the
///   session, from `deferred_tools_record.entries` and the shape tools with
///   `defer_loading: true`, each tool once, for the JSON length.
/// - Skills: the entry `- <name>: <description>` of each skill in the
///   latest `skill_listing` attachment, with the lines of a description
///   that has more than one. A listing with `isInitial: false` adds skills
///   to the one before. The entry has the cut that Claude Code applies to a
///   long description.
///
/// None when the transcript cannot be read (`follow`).
pub fn claude_code(path: &Path, state: &Path, servers: &[String]) -> Option<Context> {
    follow(path, state, &CLAUDE_CODE_TYPES, claude_code_line, |p| {
        let mut by_server: BTreeMap<String, Server> = BTreeMap::new();
        let tools = (p.deferred.iter().map(|t| (t, Kind::Deferred)))
            .chain(p.listed.iter().map(|t| (t, Kind::Listed)))
            .chain(p.loaded.iter().map(|t| (t, Kind::Loaded)));
        for ((tool, size), kind) in tools {
            let Some(name) = server_of(tool, servers) else {
                continue;
            };
            let server = server(&mut by_server, name);
            if kind == Kind::Loaded {
                server.loaded_tools += 1;
                server.loaded_bytes += size;
            } else {
                server.listed_tools += 1;
                server.listed_bytes += size;
                server.deferred |= kind == Kind::Deferred;
            }
        }
        context(by_server, p.skills.clone())
    })
}

/// Adds one line of a Claude Code transcript to the progress, as
/// `claude_code` says. False for a line of another type.
fn claude_code_line(line: &Value, p: &mut Progress) -> bool {
    let attachment = &line["attachment"];
    match (line["type"].as_str(), attachment["type"].as_str()) {
        (Some("api-request-shape"), _) => {
            p.listed.clear();
            for (name, lazy, size) in definitions(&line["shape"]["tools"]) {
                if lazy { &mut p.loaded } else { &mut p.listed }.insert(name, size);
            }
        }
        (Some("attachment"), Some("deferred_tools_delta")) => {
            for name in mcp_names(&attachment["removedNames"]) {
                p.deferred.remove(&name);
            }
            for key in ["addedNames", "readdedNames"] {
                for name in mcp_names(&attachment[key]) {
                    let size = name.len() + 1;
                    p.deferred.insert(name, size);
                }
            }
        }
        (Some("attachment"), Some("deferred_tools_record")) => {
            for (name, _, size) in definitions(&attachment["entries"]) {
                p.loaded.insert(name, size);
            }
        }
        (Some("attachment"), Some("skill_listing")) => {
            if attachment["isInitial"].as_bool() != Some(false) {
                p.skills.clear();
            }
            p.skills.extend(skill_entries(attachment));
        }
        _ => return false,
    }
    true
}

/// The MCP tool names in a list of names.
fn mcp_names(list: &Value) -> Vec<String> {
    list.as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|name| name.starts_with("mcp__"))
        .map(String::from)
        .collect()
}

/// The MCP tools in a list of tool definitions: the name, whether the
/// definition has `defer_loading: true`, and the JSON length.
fn definitions(tools: &Value) -> Vec<(String, bool, usize)> {
    tools
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tool| {
            let name = tool["name"].as_str().filter(|n| n.starts_with("mcp__"))?;
            let lazy = tool["defer_loading"].as_bool() == Some(true);
            Some((name.to_string(), lazy, tool.to_string().len()))
        })
        .collect()
}

const CODEX_TYPES: [&str; 2] = ["\"world_state\"", "\"custom_tool_call_output\""];

/// The context of a Codex session, from its rollout file:
///
/// - Listed MCP servers: Codex lists each server once, not its tools, as
///   the line `- mcp__<server>: <instructions>` from `payload.state.tools`
///   of the latest `world_state` line. A server counts that line and its
///   line break, has no listed tools and is always deferred.
/// - Loaded MCP tools: the model finds tools with code in the `exec` tool,
///   and the definitions come back in the text of a
///   `custom_tool_call_output`. Each JSON object in that text whose `name`
///   starts with `mcp__` counts once in the session, for its JSON length.
///   The listed server names decide the server of a tool (`server_of`).
/// - Skills: each line `- <name>: <description> (file: <path>)` of
///   `payload.state.host_skills.body` in the latest `world_state`. A skill
///   that is there twice, from two folders, counts its longest line.
///
/// None when the rollout cannot be read (`follow`).
pub fn codex(path: &Path, state: &Path) -> Option<Context> {
    follow(path, state, &CODEX_TYPES, codex_line, |p| {
        let names: Vec<String> = p.listed.keys().cloned().collect();
        let mut by_server: BTreeMap<String, Server> = BTreeMap::new();
        for (name, size) in &p.listed {
            let server = server(&mut by_server, name.clone());
            server.listed_bytes += size;
            server.deferred = true;
        }
        for (tool, size) in &p.loaded {
            if let Some(name) = server_of(tool, &names) {
                let server = server(&mut by_server, name);
                server.loaded_tools += 1;
                server.loaded_bytes += size;
            }
        }
        context(by_server, p.skills.clone())
    })
}

/// Adds one line of a Codex rollout to the progress, as `codex` says.
/// False for a line of another type.
fn codex_line(line: &Value, p: &mut Progress) -> bool {
    let payload = &line["payload"];
    match (line["type"].as_str(), payload["type"].as_str()) {
        (Some("world_state"), _) => {
            let state = &payload["state"];
            if let Some(tools) = state["tools"].as_object() {
                p.listed = tools
                    .iter()
                    .filter_map(|(key, text)| {
                        let name = clean_name(key.strip_prefix("mcp__")?);
                        let text = text.as_str().unwrap_or_default();
                        let size = format!("- {key}: {text}\n").len();
                        (!name.is_empty()).then_some((name, size))
                    })
                    .collect();
            }
            if let Some(body) = state["host_skills"]["body"].as_str() {
                p.skills = codex_skills(body);
            }
        }
        (Some("response_item"), Some("custom_tool_call_output")) => {
            let output = &payload["output"];
            let texts: Vec<&str> = match output.as_array() {
                Some(items) => items.iter().filter_map(|i| i["text"].as_str()).collect(),
                None => output.as_str().into_iter().collect(),
            };
            for text in texts {
                p.loaded.extend(tool_objects(text));
            }
        }
        _ => return false,
    }
    true
}

/// The JSON objects in `text` whose `name` starts with `mcp__`, as the name
/// and the JSON length. The text can hold other text around the JSON, so
/// the function tries to parse an object at each `{`. Text that holds no
/// such object gives an empty list.
fn tool_objects(text: &str) -> Vec<(String, usize)> {
    let mut found = vec![];
    if !text.contains("\"mcp__") {
        return found;
    }
    let mut at = 0;
    while let Some(i) = text[at..].find('{') {
        let start = at + i;
        at = start + 1;
        let mut values = serde_json::Deserializer::from_str(&text[start..]).into_iter::<Value>();
        if let Some(Ok(value)) = values.next() {
            if let Some(name) = value["name"].as_str().filter(|n| n.starts_with("mcp__")) {
                found.push((name.to_string(), value.to_string().len()));
                at = start + values.byte_offset();
            }
        }
    }
    found
}

/// The byte length of each skill line `- <name>: <description> (file:
/// <path>)` of a Codex skill list, by the skill name, the longest line of
/// each name. The name is the text before the first `: `. Other lines, such
/// as the skill folders, do not count. The path never leaves the machine.
fn codex_skills(body: &str) -> BTreeMap<String, usize> {
    let mut skills = BTreeMap::new();
    let entries = body.lines().filter_map(|line| {
        let rest = line.strip_prefix("- ")?;
        if !(line.ends_with(')') && line.contains(" (file: ")) {
            return None;
        }
        let name = clean_name(rest.split_once(": ")?.0);
        (!name.is_empty()).then_some((name, line.len()))
    });
    for (name, size) in entries {
        let longest = skills.entry(name).or_insert(0);
        *longest = size.max(*longest);
    }
    skills
}

/// The byte length of each entry of a `skill_listing` attachment, by the
/// skill name. An entry starts with a line `- <name>:`, `- <name> (<alias>):`
/// or `- <name>`, where `<name>` is a name of `names` after the name of the
/// entry above, and goes on to the next entry. A description line that
/// looks like an entry of another name stays in the entry above, so no
/// description text can become a name. A name without an entry is skipped.
fn skill_entries(attachment: &Value) -> Vec<(String, usize)> {
    let names: Vec<&str> = attachment["names"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let starts = |line: &str, name: &str| {
        line.strip_prefix("- ")
            .and_then(|rest| rest.strip_prefix(name))
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(':') || rest.starts_with(" ("))
    };
    let mut left = &names[..];
    let mut entries: Vec<(String, usize)> = vec![];
    for line in attachment["content"]
        .as_str()
        .unwrap_or("")
        .trim_end_matches('\n')
        .split('\n')
    {
        if let Some(i) = left.iter().position(|name| starts(line, name)) {
            entries.push((left[i].to_string(), line.len()));
            left = &left[i + 1..];
        } else if let Some((_, size)) = entries.last_mut() {
            *size += 1 + line.len();
        }
    }
    entries
        .into_iter()
        .map(|(name, size)| (clean_name(&name), size))
        .filter(|(name, _)| !name.is_empty())
        .collect()
}
