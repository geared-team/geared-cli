//! `geared install`: saves the server and the token in the config of the
//! client, and adds the Geared hooks to Claude Code, and to Codex when
//! `~/.codex` exists. For Claude Code it also sets the telemetry variables
//! in the `env` block (`telemetry_env/2`), so cost and tokens reach Geared
//! with no other step.

use serde_json::{json, Map, Value};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use toml_edit::{value, DocumentMut, InlineTable, Item, TableLike};

/// The default for a new installation.
pub const DEFAULT_SERVER: &str = "https://ingest.geared.team";

/// The server URL without a trailing slash, or an error when it is not an
/// http or https URL with a host and no path, such as `https:://host`.
pub fn server_url(server: &str) -> Result<String, String> {
    let trimmed = server.trim().trim_end_matches('/');
    let bad = || {
        format!("Use a server URL such as {DEFAULT_SERVER} without credentials, a path, a query, or a fragment.")
    };
    if trimmed.contains(['@', '#']) {
        return Err(bad());
    }
    let uri: ureq::http::Uri = trimmed.parse().map_err(|_| bad())?;
    let scheme_ok = matches!(uri.scheme_str(), Some("http" | "https"));
    let host_ok = uri.host().is_some_and(|h| !h.is_empty());
    let path_ok = matches!(uri.path(), "" | "/") && uri.query().is_none();
    if scheme_ok && host_ok && path_ok {
        Ok(trimmed.to_string())
    } else {
        Err(bad())
    }
}

/// The hook events of each agent, as on the Setup page of Geared.
const SHARED_HOOKS: [&str; 11] = [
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

pub fn hook_events(agent: &str) -> Vec<&'static str> {
    let extra: &[&str] = match agent {
        "claude_code" => &["Notification", "PostToolUseFailure", "StopFailure"],
        _ => &[],
    };
    SHARED_HOOKS.iter().chain(extra).copied().collect()
}

fn config_path(home: &Path) -> PathBuf {
    home.join("config.json")
}

pub fn valid_token(token: &str) -> bool {
    !token.is_empty() && token.bytes().all(|b| b.is_ascii_graphic())
}

/// Only a missing file means the client has no configuration.
pub fn read_config(home: &Path) -> Result<Value, String> {
    let path = config_path(home);
    let Some(text) = read_optional(&path)? else {
        return Ok(json!({}));
    };
    let mut config = read_object(&path, Some(&text))?;
    let server = config["server"]
        .as_str()
        .and_then(|s| server_url(s).ok())
        .ok_or_else(|| format!("invalid server in {}", path.display()))?;
    config["server"] = Value::String(server);
    if config
        .get("token")
        .is_some_and(|v| !v.as_str().is_some_and(valid_token))
    {
        return Err(format!("invalid token in {}", path.display()));
    }
    Ok(config)
}

/// The settings files that `install` changed.
pub fn install(
    home: &Path,
    user_home: &Path,
    exe: &Path,
    server: &str,
    token: Option<&str>,
) -> Result<Vec<PathBuf>, String> {
    install_selected(home, user_home, exe, server, token, None, false)
}

/// Return the selected settings paths. A dry run validates the same edits without saving them.
pub fn install_selected(
    home: &Path,
    user_home: &Path,
    exe: &Path,
    server: &str,
    token: Option<&str>,
    agent: Option<&str>,
    dry_run: bool,
) -> Result<Vec<PathBuf>, String> {
    configure(
        home,
        user_home,
        exe,
        server,
        Action::Install { agent, token },
        dry_run,
    )
}

enum Action<'a> {
    Install {
        agent: Option<&'a str>,
        token: Option<&'a str>,
    },
    SetServer,
}

/// Change the server for the client and agents with Geared hooks.
pub fn set_server(home: &Path, user_home: &Path, exe: &Path, server: &str) -> Result<(), String> {
    configure(home, user_home, exe, server, Action::SetServer, false).map(|_| ())
}

fn configure(
    home: &Path,
    user_home: &Path,
    exe: &Path,
    server: &str,
    action: Action,
    dry_run: bool,
) -> Result<Vec<PathBuf>, String> {
    let server = server_url(server)?;
    let path = config_path(home);
    let mut config = read_config(home)?;
    let previous = config["server"].as_str().unwrap_or(DEFAULT_SERVER);
    let saved = config["token"].as_str().filter(|_| server == previous);

    let both = &["claude_code", "codex"][..];
    let (agents, token) = match action {
        Action::SetServer => (&both[..0], saved),
        Action::Install { agent: None, token } => {
            let agents = if user_home.join(".codex").is_dir() {
                both
            } else {
                &both[..1]
            };
            (agents, token)
        }
        Action::Install {
            agent: Some(agent),
            token,
        } => {
            let agents = match agent {
                "claude_code" => &both[..1],
                "codex" => &both[1..],
                _ => return Err(format!("unknown agent {agent}. Use claude_code or codex.")),
            };
            (agents, token.or(saved))
        }
    };
    let exe = hook_exe(exe);
    let mut files = vec![];
    let changed_target = previous != server || config["token"].as_str() != token;
    for &agent in both {
        let existing_only = !agents.contains(&agent);
        if existing_only && !changed_target && !matches!(action, Action::SetServer) {
            continue;
        }
        let claude = agent == "claude_code";
        let settings = user_home.join(if claude {
            ".claude/settings.json"
        } else {
            ".codex/hooks.json"
        });
        let original = read_optional(&settings)?;
        if existing_only && original.is_none() {
            continue;
        }
        let mut root = read_object(&settings, original.as_deref())?;
        let env = if claude {
            telemetry_env(&server, token)
        } else {
            vec![]
        };
        if !merge_hooks(
            &settings,
            &mut root,
            &hook_events(agent),
            &hook_command(&exe, agent),
            &env,
            existing_only,
        )? {
            continue;
        }
        let updated = serde_json::to_string_pretty(&root).map_err(|e| e.to_string())? + "\n";
        files.push((settings, original, updated));
        if !claude {
            let toml = user_home.join(".codex/config.toml");
            let original = read_optional(&toml)?;
            let updated = prepare_codex(&toml, original.as_deref(), previous, &server, token)?;
            files.push((toml, original, updated));
        }
    }
    let changed = files.iter().map(|(path, _, _)| path.clone()).collect();
    if !dry_run {
        let token = token.map(Value::from);
        config["server"] = json!(server);
        if let Some(token) = token {
            config["token"] = token;
        } else {
            config.as_object_mut().unwrap().shift_remove("token");
        }
        for (file, original, updated) in files {
            if let Some(dir) = file.parent() {
                fs::create_dir_all(dir)
                    .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
            }
            save_settings(&file, original, &updated)?;
        }
        write_private(&path, &config)
            .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    }
    Ok(changed)
}

fn read_optional(path: &Path) -> Result<Option<String>, String> {
    let shown = path.display();
    if path.is_symlink() {
        return Err(format!("cannot replace the symbolic link {shown}"));
    }
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read {shown}: {e}")),
    }
}

fn read_object(path: &Path, text: Option<&str>) -> Result<Value, String> {
    let Some(text) = text else {
        return Ok(json!({}));
    };
    let shown = path.display();
    let root: Value = serde_json::from_str(text)
        .map_err(|e| format!("{shown} is not JSON ({e}). Geared did not change it."))?;
    if !root.is_object() {
        return Err(format!(
            "{shown} is not a JSON object. Geared did not change it."
        ));
    }
    Ok(root)
}

fn prepare_codex(
    path: &Path,
    original: Option<&str>,
    previous: &str,
    server: &str,
    token: Option<&str>,
) -> Result<String, String> {
    let shown = path.display();
    let mut doc = original
        .unwrap_or_default()
        .parse::<DocumentMut>()
        .map_err(|_| format!("invalid TOML in {shown}"))?;
    let otel = doc
        .entry("otel")
        .or_insert_with(toml_edit::table)
        .as_table_like_mut()
        .ok_or_else(|| format!("expected an otel table in {shown}"))?;
    let conflict = |key: &str| format!("cannot replace existing otel.{key} in {shown}");
    if otel.contains_key("headers_helper") {
        return Err(conflict("headers_helper"));
    }
    if otel
        .get("trace_exporter")
        .is_some_and(|v| v.as_str() != Some("none"))
    {
        return Err(conflict("trace_exporter"));
    }
    for (key, signal) in [("exporter", "logs"), ("metrics_exporter", "metrics")] {
        let endpoint = format!("{server}/v1/{signal}");
        if otel.get(key).is_some_and(|v| v.as_str() == Some("none")) {
            otel.remove(key);
        }
        let exporter = subtable(otel, key).ok_or_else(|| conflict(key))?;
        if !exporter.is_empty() {
            let current = exporter
                .get("otlp-http")
                .and_then(|http| http.get("endpoint"))
                .and_then(Item::as_str)
                .ok_or_else(|| conflict(key))?;
            let previous_default = server == DEFAULT_SERVER
                && current == format!("https://app.geared.team/v1/{signal}");
            if exporter.len() != 1
                || (current != endpoint
                    && !previous_default
                    && current != format!("{previous}/v1/{signal}"))
            {
                return Err(conflict(key));
            }
        }
        let http = subtable(exporter, "otlp-http").ok_or_else(|| conflict(key))?;
        if http
            .get("headers")
            .is_some_and(|headers| !headers.is_table_like())
        {
            return Err(conflict(key));
        }
        if http
            .get("endpoint")
            .is_some_and(|v| v.as_str() != Some(&endpoint))
        {
            http.remove("headers");
        }
        http.insert("endpoint", value(endpoint));
        http.insert("protocol", value("binary"));
        let token = token.filter(|t| !t.is_empty());
        if token.is_some() || http.contains_key("headers") {
            let headers = subtable(http, "headers").ok_or_else(|| conflict(key))?;
            let auth: Vec<_> = headers
                .iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case("authorization"))
                .map(|(k, _)| k.to_owned())
                .collect();
            for name in auth {
                headers.remove(&name);
            }
            if let Some(token) = token {
                headers.insert("Authorization", value(format!("Bearer {token}")));
            } else if headers.is_empty() {
                http.remove("headers");
            }
        }
    }
    otel.insert("trace_exporter", value("none"));
    for key in [
        "log_user_prompt",
        "log_agent_responses",
        "log_guardian_assessments",
        "log_sse_deltas",
    ] {
        otel.insert(key, value(false));
    }
    subtable(otel, "tool_result")
        .ok_or_else(|| conflict("tool_result"))?
        .insert("max_bytes", value(0));

    Ok(doc.to_string())
}

fn save_settings(path: &Path, original: Option<String>, updated: &str) -> Result<(), String> {
    let shown = path.display();
    if let Some(text) = original {
        let backup = path.with_added_extension("before-geared");
        if !backup
            .try_exists()
            .map_err(|e| format!("cannot check {}: {e}", backup.display()))?
        {
            write_atomic(&backup, text.as_bytes(), Some(0o600))
                .map_err(|e| format!("cannot save {}: {e}", backup.display()))?;
        }
    }
    write_atomic(path, updated.as_bytes(), Some(0o600))
        .map_err(|e| format!("cannot write {shown}: {e}"))
}

fn subtable<'a>(parent: &'a mut dyn TableLike, key: &str) -> Option<&'a mut dyn TableLike> {
    parent
        .entry(key)
        .or_insert_with(|| value(InlineTable::new()))
        .as_table_like_mut()
}

/// The Claude Code telemetry variables, as on the Setup page of Geared:
/// metrics and logs over OTLP to
/// `server`, with the token as a bearer header when there is one.
pub fn telemetry_env(server: &str, token: Option<&str>) -> Vec<(String, String)> {
    let mut vars = vec![
        ("CLAUDE_CODE_ENABLE_TELEMETRY", "1".to_string()),
        ("OTEL_METRICS_EXPORTER", "otlp".to_string()),
        ("OTEL_LOGS_EXPORTER", "otlp".to_string()),
        ("OTEL_LOG_TOOL_DETAILS", "1".to_string()),
        (
            "OTEL_EXPORTER_OTLP_ENDPOINT",
            server.trim_end_matches('/').to_string(),
        ),
    ];
    if let Some(token) = token.filter(|t| !t.is_empty()) {
        vars.push((
            "OTEL_EXPORTER_OTLP_HEADERS",
            format!("Authorization=Bearer {token}"),
        ));
    }
    vars.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

/// The Homebrew prefix when `exe` is the binary of the `geared-cli`
/// formula: the part of its real path before `/Cellar/geared-cli/`, as
/// `/opt/homebrew`. None for every other install.
pub fn homebrew_prefix(exe: &Path) -> Option<PathBuf> {
    let real = fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
    let parts: Vec<_> = real.components().collect();
    let at = parts
        .windows(2)
        .position(|w| w[0].as_os_str() == "Cellar" && w[1].as_os_str() == "geared-cli")?;
    Some(parts[..at].iter().collect())
}

/// The binary that the hooks run. `brew upgrade` moves the binary to a new
/// Cellar folder, so for Homebrew it is `<prefix>/bin/geared`, the link
/// that Homebrew keeps current. Other installs keep `exe`.
pub fn hook_exe(exe: &Path) -> PathBuf {
    homebrew_prefix(exe).map_or_else(|| exe.to_path_buf(), |p| p.join("bin").join("geared"))
}

/// The hook command: the absolute path of the binary, quoted for the shell
/// when it needs it. The server and the token come from the config.
pub fn hook_command(exe: &Path, agent: &str) -> String {
    format!(
        "{} hook --agent {agent}",
        shell_quote(&exe.to_string_lossy())
    )
}

fn shell_quote(text: &str) -> String {
    let plain = !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-+:@%=,".contains(c));
    if plain {
        text.to_string()
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

/// Whether a hook command runs `geared hook`: a word that ends with
/// `geared`, maybe in quotes, and then the word `hook`. This finds the
/// commands of `install`, of the Setup page and of older installs.
pub fn geared_hook(command: &str) -> bool {
    // A release asset can run under its download name before installation.
    static EXE: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    let exe = EXE.get_or_init(|| {
        std::env::current_exe()
            .ok()
            .map(|path| shell_quote(&hook_exe(&path).to_string_lossy()))
    });
    if exe
        .as_deref()
        .and_then(|path| command.strip_prefix(path))
        .is_some_and(|args| {
            args.starts_with(char::is_whitespace) && args.split_whitespace().next() == Some("hook")
        })
    {
        return true;
    }
    let words: Vec<&str> = command
        .split_whitespace()
        .map(|w| w.trim_matches(['\'', '"']))
        .collect();
    words
        .windows(2)
        .any(|w| super::ends_with_word(w[0], "geared") && w[1] == "hook")
}

/// Puts one Geared hook on each of `events` in the hooks file at `path`.
/// It removes the Geared hooks that are in the file, on any event, and
/// keeps every other hook and key. A group that only had Geared hooks goes
/// away. Each of `env` is set in the `env` object, and its other keys stay.
fn merge_hooks(
    path: &Path,
    settings: &mut Value,
    events: &[&str],
    command: &str,
    env: &[(String, String)],
    existing_only: bool,
) -> Result<bool, String> {
    let shown = path.display();
    let root = settings.as_object_mut().unwrap();
    let hooks = root.entry("hooks").or_insert_with(|| json!({}));
    let Some(hooks) = hooks.as_object_mut() else {
        return Err(format!(
            "\"hooks\" in {shown} is not an object. Geared did not change it."
        ));
    };

    for (event, groups) in hooks.iter() {
        let groups = groups
            .as_array()
            .ok_or_else(|| format!("hooks.{event} in {shown} is not a list"))?;
        for group in groups {
            if !group["hooks"]
                .as_array()
                .is_some_and(|handlers| handlers.iter().all(Value::is_object))
            {
                return Err(format!("invalid hook group in hooks.{event} in {shown}"));
            }
        }
    }
    let (found, emptied) = remove_geared_hooks(hooks);
    if existing_only && !found {
        return Ok(false);
    }
    for event in events {
        let groups = hooks.entry(*event).or_insert_with(|| json!([]));
        groups
            .as_array_mut()
            .unwrap()
            .push(json!({ "hooks": [{ "type": "command", "command": command, "timeout": 3 }] }));
    }
    // An event that only Geared used, and that is not in `events`, goes
    // away. `shift_remove` keeps the order of the other events.
    for event in emptied {
        if hooks[&event].as_array().is_some_and(Vec::is_empty) {
            hooks.shift_remove(&event);
        }
    }

    if !env.is_empty() {
        let vars = root.entry("env").or_insert_with(|| json!({}));
        let Some(vars) = vars.as_object_mut() else {
            return Err(format!(
                "\"env\" in {shown} is not an object. Geared did not change it."
            ));
        };
        for signal in ["LOGS", "METRICS"] {
            vars.shift_remove(&format!("OTEL_EXPORTER_OTLP_{signal}_HEADERS"));
            vars.shift_remove(&format!("OTEL_EXPORTER_OTLP_{signal}_ENDPOINT"));
        }
        vars.shift_remove("OTEL_LOG_USER_PROMPTS");
        vars.shift_remove("OTEL_EXPORTER_OTLP_HEADERS");
        for (key, value) in env {
            vars.insert(key.clone(), json!(value));
        }
    }
    Ok(true)
}

/// Removes every handler that runs `geared hook`. A group that becomes
/// empty this way goes away. Other groups stay as they are. Returns the
/// events whose list became empty.
fn remove_geared_hooks(hooks: &mut Map<String, Value>) -> (bool, Vec<String>) {
    let mut found = false;
    let mut emptied = vec![];
    for (event, groups) in hooks.iter_mut() {
        let Some(list) = groups.as_array_mut() else {
            continue;
        };
        let before = list.len();
        list.retain_mut(|group| {
            let Some(handlers) = group["hooks"].as_array_mut() else {
                return true;
            };
            let count = handlers.len();
            handlers.retain(|h| !geared_hook(h["command"].as_str().unwrap_or("")));
            found |= count != handlers.len();
            count == handlers.len() || !handlers.is_empty()
        });
        if before > 0 && list.is_empty() {
            emptied.push(event.clone());
        }
    }
    (found, emptied)
}

/// Writes the config with mode 0600, because it holds the token.
fn write_private(path: &Path, value: &Value) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    write_atomic(path, (value.to_string() + "\n").as_bytes(), Some(0o600))
}

/// Writes to a temporary file in the same folder, then renames it, so a
/// reader never sees half a file. `mode` sets the permissions exactly, also
/// under a strict umask.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8], mode: Option<u32>) -> std::io::Result<()> {
    let tmp = path.with_file_name(format!(
        ".{}.{}.tmp",
        path.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id()
    ));
    let _ = fs::remove_file(&tmp);
    let result = (|| {
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        if let Some(mode) = mode {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(mode);
        }
        let mut file = options.open(&tmp)?;
        #[cfg(unix)]
        if let Some(mode) = mode {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        #[cfg(not(unix))]
        let _ = mode;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}
