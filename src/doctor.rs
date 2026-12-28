use geared::install;
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::{fs, path::Path, time::Duration};
use toml_edit::{DocumentMut, Item};

pub fn check(home: &Path, user_home: &Path) -> Vec<(String, bool)> {
    let config = install::read_config(home).ok();
    let target = config
        .as_ref()
        .and_then(|c| Some((c["server"].as_str()?, c["token"].as_str())));
    let mut checks = vec![
        ("Local configuration".into(), target.is_some()),
        ("Queue writability".into(), queue_writable(home)),
    ];

    let mut installed = configured(user_home).peekable();
    if installed.peek().is_none() {
        checks.push(("No Geared hooks found".into(), false));
    }
    for (name, ok, settings) in installed {
        checks.push((format!("{name} hooks"), ok));
        if let Some((server, token)) = target {
            let telemetry = if name == "Claude Code" {
                let env = &settings["env"];
                install::telemetry_env(server, token)
                    .iter()
                    .all(|(key, value)| env[key] == *value)
                    && (token.is_some() || env.get("OTEL_EXPORTER_OTLP_HEADERS").is_none())
            } else {
                codex_otel(&user_home.join(".codex/config.toml"), server, token)
            };
            checks.push((format!("{name} OpenTelemetry"), telemetry));
        }
    }
    if let Some((server, token)) = target {
        checks.push(probe(server, token));
    }
    checks
}

pub fn agents(user_home: &Path) -> Vec<(&'static str, bool)> {
    configured(user_home)
        .map(|(name, ok, _)| (name, ok))
        .collect()
}

fn configured(user_home: &Path) -> impl Iterator<Item = (&'static str, bool, Value)> + '_ {
    [
        ("Claude Code", "claude_code", ".claude/settings.json"),
        ("Codex", "codex", ".codex/hooks.json"),
    ]
    .into_iter()
    .filter_map(move |(name, agent, path)| {
        let settings = settings(&user_home.join(path));
        let events = settings["hooks"].as_object()?;
        if !events
            .values()
            .any(|groups| handlers(groups).next().is_some())
        {
            return None;
        }
        let suffix = format!(" hook --agent {agent}");
        let ok = settings["disableAllHooks"] != true
            && install::hook_events(agent).into_iter().all(|event| {
                handlers(&settings["hooks"][event]).any(|(group, hook, cmd)| {
                    (group.get("matcher").is_none() || group["matcher"] == "*")
                        && hook["type"] == "command"
                        && cmd.ends_with(&suffix)
                })
            });
        Some((name, ok, settings))
    })
}

fn handlers(groups: &Value) -> impl Iterator<Item = (&Value, &Value, &str)> {
    groups.as_array().into_iter().flatten().flat_map(|group| {
        group["hooks"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(move |hook| {
                let cmd = hook["command"].as_str()?;
                install::geared_hook(cmd).then_some((group, hook, cmd))
            })
    })
}

fn settings(path: &Path) -> Value {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn codex_otel(path: &Path, server: &str, token: Option<&str>) -> bool {
    let Some(doc) = fs::read_to_string(path)
        .ok()
        .and_then(|s| s.parse::<DocumentMut>().ok())
    else {
        return false;
    };
    let Some(otel) = doc.get("otel") else {
        return false;
    };
    let auth = token.map(|t| format!("Bearer {t}"));
    otel.get("headers_helper").is_none()
        && otel.get("trace_exporter").and_then(Item::as_str) == Some("none")
        && [
            "log_user_prompt",
            "log_agent_responses",
            "log_guardian_assessments",
            "log_sse_deltas",
        ]
        .iter()
        .all(|k| otel.get(*k).and_then(Item::as_bool) == Some(false))
        && otel
            .get("tool_result")
            .and_then(|v| v.get("max_bytes"))
            .and_then(Item::as_integer)
            == Some(0)
        && [("exporter", "logs"), ("metrics_exporter", "metrics")]
            .iter()
            .all(|(key, signal)| {
                let Some(exporter) = otel.get(*key).and_then(Item::as_table_like) else {
                    return false;
                };
                let Some(http) = exporter.get("otlp-http") else {
                    return false;
                };
                let headers_ok = match http.get("headers") {
                    None => auth.is_none(),
                    Some(headers) => headers.as_table_like().is_some_and(|h| {
                        h.iter()
                            .filter(|(k, _)| k.eq_ignore_ascii_case("authorization"))
                            .map(|(_, v)| v.as_str())
                            .eq(auth.as_deref().map(Some))
                    }),
                };
                exporter.len() == 1
                    && headers_ok
                    && http.get("protocol").and_then(Item::as_str) == Some("binary")
                    && http.get("endpoint").and_then(Item::as_str)
                        == Some(format!("{server}/v1/{signal}").as_str())
            })
}

fn queue_writable(home: &Path) -> bool {
    if !home.is_dir() || !writable_dir(home) {
        return false;
    }
    [
        "events.db",
        "events.db-wal",
        "events.db-shm",
        "worker.lock",
        "init.lock",
    ]
    .iter()
    .all(|name| {
        let path = home.join(name);
        match path.symlink_metadata() {
            Ok(meta) => {
                meta.is_file()
                    && !meta.permissions().readonly()
                    && fs::File::options()
                        .read(true)
                        .write(true)
                        .open(path)
                        .is_ok()
            }
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        }
    }) && probe_queue(home)
}

fn probe_queue(home: &Path) -> bool {
    let path = home.join("events.db");
    if path.exists() {
        return Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)
            .and_then(|mut db| probe_write(&mut db))
            .is_ok();
    }

    // A new installation has no queue. Test the same filesystem without creating one.
    let scratch = home.join(format!(".doctor-{}.db", std::process::id()));
    if fs::File::create_new(&scratch).is_err() {
        return false;
    }
    let result = Connection::open(&scratch).and_then(|db| {
        db.execute_batch("CREATE TABLE probe(value); INSERT INTO probe VALUES(zeroblob(8192))")
    });
    fs::remove_file(scratch).is_ok() && result.is_ok()
}

fn probe_write(db: &mut Connection) -> rusqlite::Result<()> {
    let tx = db.transaction()?;
    // Force a page allocation and flush dirty pages without committing any queue data.
    tx.execute(
        "INSERT INTO metadata(key,value) VALUES(hex(randomblob(16)),zeroblob(8192))",
        [],
    )?;
    tx.cache_flush()?;
    tx.rollback()
}

#[cfg(unix)]
fn writable_dir(path: &Path) -> bool {
    use std::{
        ffi::{c_char, c_int, CString},
        os::unix::ffi::OsStrExt,
    };
    unsafe extern "C" {
        fn access(path: *const c_char, mode: c_int) -> c_int;
    }
    let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: The NUL-terminated path lives through access(W_OK | X_OK).
    unsafe { access(path.as_ptr(), 2 | 1) == 0 }
}

#[cfg(not(unix))]
fn writable_dir(path: &Path) -> bool {
    path.metadata().is_ok_and(|m| !m.permissions().readonly())
}

fn probe(server: &str, token: Option<&str>) -> (String, bool) {
    if token.is_some() {
        let Ok(uri) = server.parse::<ureq::http::Uri>() else {
            return ("Invalid server".into(), false);
        };
        if uri.scheme_str() == Some("http")
            && !matches!(uri.host(), Some("localhost" | "127.0.0.1" | "[::1]"))
        {
            return (
                "Server authentication requires HTTPS outside localhost".into(),
                false,
            );
        }
    }
    let client = geared::agent(Duration::from_secs(2), Duration::from_secs(5));
    let mut request = client
        .post(format!("{server}/v1/hooks/batch"))
        .config()
        .max_redirects(0)
        .http_status_as_error(false)
        .build()
        .header("content-type", "application/json");
    if let Some(token) = token {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    // IngestAuth runs before HookController rejects an empty batch.
    let Ok(mut response) = request.send(r#"{"events":[]}"#) else {
        return ("Server connection".into(), false);
    };
    let status = response.status().as_u16();
    if status == 400 {
        let body = response.body_mut().with_config().limit(4096).read_to_vec();
        if let Some(reply) = body
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        {
            if reply["error"] == "Send 1 to 100 events with unique nonempty string IDs." {
                return ("Server and authentication".into(), true);
            }
        }
    }
    (format!("Server and authentication (HTTP {status})"), false)
}

#[test]
fn sqlite_probe_detects_full_database_and_rolls_back() {
    let mut db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE metadata(key TEXT PRIMARY KEY, value TEXT); PRAGMA max_page_count=3",
    )
    .unwrap();
    assert_eq!(
        probe_write(&mut db).unwrap_err().sqlite_error_code(),
        Some(rusqlite::ErrorCode::DiskFull)
    );
    db.execute_batch("PRAGMA max_page_count=32").unwrap();
    probe_write(&mut db).unwrap();
    assert_eq!(
        db.query_row("SELECT count(*) FROM metadata", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
}
