//! The hook commits one event before it starts a short-lived sync worker.
//! No write transaction spans a network call.
use crate::{install, HookOptions, SyncOptions, SyncResult};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
const BATCH: usize = 100;

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn open(home: &Path) -> Result<Connection> {
    fs::create_dir_all(home)?;
    let path = home.join("events.db");
    let mut options = File::options();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.append(true).create(true).open(&path)?;
    let db = Connection::open(path)?;
    db.busy_timeout(Duration::from_secs(5))?;
    let version = || db.query_row("PRAGMA user_version", [], |r| r.get::<_, i32>(0));
    if version()? < 4 {
        let guard = options.open(home.join("init.lock"))?;
        guard.lock()?;
        if version()? >= 4 {
            return Ok(db);
        }
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
            BEGIN IMMEDIATE;
            CREATE TABLE IF NOT EXISTS destinations (
                id INTEGER PRIMARY KEY, server TEXT NOT NULL, auth TEXT NOT NULL,
                UNIQUE(server,auth)
            );
            CREATE TABLE IF NOT EXISTS events (
                id TEXT PRIMARY KEY DEFAULT (lower(hex(randomblob(16)))),
                destination INTEGER NOT NULL REFERENCES destinations(id),
                payload BLOB NOT NULL, attempts INTEGER NOT NULL DEFAULT 0,
                due INTEGER DEFAULT 0, error TEXT, updated INTEGER NOT NULL DEFAULT 0
            );
            CREATE INDEX IF NOT EXISTS ready ON events(due,attempts);
            CREATE INDEX IF NOT EXISTS delivery ON events(destination,due,attempts);
            CREATE TABLE IF NOT EXISTS metadata (
                key TEXT PRIMARY KEY, value TEXT NOT NULL
            );
            INSERT INTO metadata(key,value) VALUES('device_id',lower(hex(randomblob(16))))
                ON CONFLICT(key) DO NOTHING;
            CREATE TABLE IF NOT EXISTS delivery_errors (
                destination BLOB PRIMARY KEY, code TEXT NOT NULL, time INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS pending_time ON events(
                destination, CAST(json_extract(payload,'$.headers.x-geared-time') AS INTEGER)
            ) WHERE due IS NOT NULL AND json_valid(payload);
            CREATE TABLE IF NOT EXISTS delivery_limits (
                destination INTEGER PRIMARY KEY REFERENCES destinations(id) ON DELETE CASCADE,
                retry_at INTEGER NOT NULL DEFAULT 0,
                batch_size INTEGER
            );
            CREATE TRIGGER IF NOT EXISTS delay_new_events AFTER INSERT ON events
            WHEN NEW.due = 0
            BEGIN
                UPDATE events SET due=retry_at FROM delivery_limits AS limits
                WHERE events.rowid=NEW.rowid AND limits.destination=NEW.destination AND retry_at>0;
            END;",
        )?;
        if version()? < 3 {
            let mut query = db.prepare(
                "SELECT d.server,d.auth,e.error,e.updated FROM destinations d
             JOIN events e ON e.rowid=(
                SELECT rowid FROM events WHERE destination=d.id AND attempts>0 AND error IS NOT NULL
                ORDER BY updated DESC,rowid DESC LIMIT 1
             )",
            )?;
            let mut rows = query.query([])?;
            while let Some(row) = rows.next()? {
                save_error(
                    &db,
                    row.get_ref(0)?.as_str()?,
                    row.get_ref(1)?.as_str()?,
                    row.get_ref(2)?.as_str()?,
                    row.get(3)?,
                )?;
            }
        }
        db.execute_batch("PRAGMA user_version=4; COMMIT;")?;
    }
    Ok(db)
}

// Keep a fingerprint for configured tokens. Only legacy files and explicit
// --token overrides can require a credential that is absent from config.json.
fn binding(server: &str, auth: &str, config: &Value) -> String {
    if let (Some(url), Some(token)) = (config["server"].as_str(), config["token"].as_str()) {
        if url.trim_end_matches('/') == server.trim_end_matches('/')
            && auth.strip_prefix("Bearer ") == Some(token)
        {
            let hash = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, token.as_bytes());
            return format!("config:{}", crate::update::hex(hash.as_ref()));
        }
    }
    auth.to_owned()
}

fn destination(db: &Connection, server: &str, auth: &str) -> rusqlite::Result<i64> {
    let server = server.trim_end_matches('/');
    db.execute(
        "INSERT INTO destinations(server,auth) VALUES(?1,?2) ON CONFLICT DO NOTHING",
        params![server, auth],
    )?;
    db.query_row(
        "SELECT id FROM destinations WHERE server=?1 AND auth=?2",
        params![server, auth],
        |r| r.get(0),
    )
}

fn clean_hostname(mut name: String) -> Option<String> {
    name.retain(|c| !c.is_control());
    name.truncate(name.floor_char_boundary(255));
    (!name.trim().is_empty()).then_some(name)
}

fn device_id(db: &Connection) -> rusqlite::Result<String> {
    db.query_row(
        "SELECT value FROM metadata WHERE key='device_id'",
        [],
        |r| r.get(0),
    )
}

// Destination row IDs can be reused after the queue drains.
fn destination_key(server: &str, auth: &str) -> aws_lc_rs::digest::Digest {
    let key = json!([server.trim_end_matches('/'), auth]).to_string();
    aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, key.as_bytes())
}

fn error_code(reason: &str) -> &str {
    match reason {
        "network" | "timeout" | "rejected" => reason,
        "event rejected" => "rejected",
        _ if reason.strip_prefix("HTTP ").is_some_and(|code| {
            matches!(code.as_bytes(), [b'4' | b'5', b'0'..=b'9', b'0'..=b'9'])
        }) =>
        {
            reason
        }
        _ => "other",
    }
}

fn save_error(
    db: &Connection,
    server: &str,
    auth: &str,
    reason: &str,
    time: i64,
) -> rusqlite::Result<()> {
    db.execute(
        "INSERT INTO delivery_errors(destination,code,time) VALUES(?1,?2,?3)
         ON CONFLICT(destination) DO UPDATE SET code=excluded.code,time=excluded.time",
        params![
            destination_key(server, auth).as_ref(),
            error_code(reason),
            time
        ],
    )?;
    Ok(())
}

fn last_error(
    db: &Connection,
    server: &str,
    auth: &str,
) -> rusqlite::Result<Option<(String, i64)>> {
    db.query_row(
        "SELECT code,time FROM delivery_errors WHERE destination=?1",
        [destination_key(server, auth).as_ref()],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()
}

fn add_error(headers: &mut Value, error: &(String, i64)) {
    headers["x-geared-last-error"] = json!(error_code(&error.0));
    headers["x-geared-error-time"] = json!(error.1.to_string());
}

fn hostname() -> Option<String> {
    hostname::get()
        .ok()
        .and_then(|name| clean_hostname(name.to_string_lossy().into_owned()))
}

// Reserve the bytes on the first successful enqueue. A failure must not need
// another SQLite page. Never clear a loss when a later hook succeeds.
const LOSS_FILE: &str = "enqueue-loss";
const LOSS_BYTES: usize = 9;

/// Read one hook without parsing a truncated prefix as a complete event.
pub fn read_hook(home: &Path, input: impl Read) -> io::Result<String> {
    const MAX_BYTES: u64 = 4 * 1024 * 1024;
    let mut bytes = Vec::new();
    input
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .and_then(|size| {
            if size as u64 > MAX_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::FileTooLarge,
                    "hook input exceeds 4 MiB",
                ));
            }
            String::from_utf8(bytes)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "hook input is not UTF-8"))
        })
        .inspect_err(|error| {
            let code = if error.kind() == io::ErrorKind::FileTooLarge {
                3
            } else {
                4
            };
            save_loss(home, code);
        })
}

fn record_loss(home: &Path, error: &(dyn std::error::Error + 'static)) {
    let full = error
        .downcast_ref::<rusqlite::Error>()
        .and_then(|e| e.sqlite_error_code())
        == Some(rusqlite::ErrorCode::DiskFull)
        || error
            .downcast_ref::<io::Error>()
            .is_some_and(|e| e.kind() == io::ErrorKind::StorageFull);
    save_loss(home, if full { 1 } else { 2 });
}

fn save_loss(home: &Path, code: u8) {
    if write_loss(home, code).is_err() {
        eprintln!("geared: could not save the event loss warning");
    }
}

fn write_loss(home: &Path, code: u8) -> io::Result<()> {
    fs::create_dir_all(home)?;
    let mut record = [0; LOSS_BYTES];
    record[0] = code;
    record[1..].copy_from_slice(&now().to_le_bytes());
    let path = home.join(LOSS_FILE);
    if path.symlink_metadata().is_ok_and(|m| !m.is_file()) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?
        .write_all(&record)
}

impl Status {
    /// Latest lost hook, as a stable code and Unix milliseconds. Independent of SQLite.
    pub fn enqueue_loss(home: &Path) -> Option<(&'static str, i64)> {
        let path = home.join(LOSS_FILE);
        if !path.symlink_metadata().ok()?.is_file() {
            return None;
        }
        let mut record = [0; LOSS_BYTES];
        File::open(path).ok()?.read_exact(&mut record).ok()?;
        let code = match record[0] {
            1 => "disk_full",
            2 => "enqueue_failed",
            3 => "input_too_large",
            4 => "input_read_failed",
            _ => return None,
        };
        Some((code, i64::from_le_bytes(record[1..].try_into().unwrap())))
    }

    /// Only errors on undelivered rows matter for the outcome of a sync.
    pub fn outstanding_error(home: &Path) -> Result<Option<String>> {
        let db =
            Connection::open_with_flags(home.join("events.db"), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let error = db.query_row(
            "SELECT error FROM events WHERE error IS NOT NULL ORDER BY updated DESC, rowid DESC LIMIT 1",
            [], |row| row.get::<_, String>(0)
        ).optional()?;
        Ok(error.map(|s| error_code(&s).to_owned()))
    }
}

pub(super) fn enqueue(
    home: &Path,
    opts: &HookOptions,
    headers: Value,
    body: Value,
) -> Result<String> {
    let result = insert_event(home, opts, headers, body);
    match &result {
        Ok(_) => {
            // Append so a concurrent failure can always write the first record.
            if let Ok(mut file) = File::options()
                .create_new(true)
                .append(true)
                .open(home.join(LOSS_FILE))
            {
                let _ = file.write_all(&[0; LOSS_BYTES]);
            }
        }
        Err(error) => record_loss(home, error.as_ref()),
    }
    result
}

fn insert_event(
    home: &Path,
    opts: &HookOptions,
    mut headers: Value,
    body: Value,
) -> Result<String> {
    if let Some(name) = hostname() {
        headers["x-geared-hostname"] = Value::String(name);
    }
    let mut db = open(home)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let auth = opts
        .token
        .as_ref()
        .map(|token| format!("Bearer {token}"))
        .unwrap_or_default();
    let auth = binding(&opts.server, &auth, &install::read_config(home)?);
    let target = destination(&tx, &opts.server, &auth)?;
    headers["x-geared-device-id"] = Value::String(device_id(&tx)?);
    headers["x-geared-client-version"] = json!(crate::update::VERSION);
    if let Some(error) = last_error(&tx, &opts.server, &auth)? {
        add_error(&mut headers, &error);
    }
    let payload = json!({"headers":headers,"body":body}).to_string();
    let id = tx.query_row(
        "INSERT INTO events(destination,payload) VALUES(?1,?2) RETURNING id",
        params![target, payload],
        |r| r.get(0),
    )?;
    tx.commit()?;
    Ok(id)
}

fn legacy_id(folder: &str, path: &Path) -> Result<String> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("invalid queue filename")?;
    Ok(format!("{folder}-{name}"))
}

fn valid_legacy_event(value: &Value) -> bool {
    value["headers"].is_object()
        && value["body"].is_object()
        && value["server"].as_str().is_some_and(|s| !s.is_empty())
        && value["headers"]
            .get("authorization")
            .is_none_or(|a| a.as_str().is_some_and(|s| s.starts_with("Bearer ")))
}

// A crash after commit can leave the file behind. Its name remains the
// same on the next import, so only one copy can enter the queue.
fn migrate(db: &mut Connection, home: &Path) -> Result<usize> {
    // Older workers use a PID file. A long upload can outlive its old
    // ten-minute timeout. Do not import any files that it can still send.
    #[cfg(unix)]
    if let Ok(pid) = fs::read_to_string(home.join("sync.lock")) {
        if let Ok(pid) = pid.trim().parse::<u32>() {
            let process = std::process::Command::new("/bin/ps")
                .args(["-p", &pid.to_string(), "-o", "comm="])
                .output()?;
            if process.status.success()
                && String::from_utf8_lossy(&process.stdout).contains("geared")
            {
                return Err("a previous Geared client is still sending files. Run geared sync after it finishes".into());
            }
        }
    }
    let config = install::read_config(home)?;
    let mut rejected = 0;
    for folder in ["queue", "failed"] {
        let dir = home.join(folder);
        if !dir.try_exists()? {
            continue;
        }
        let mut files = fs::read_dir(dir)?
            .map(|e| e.map(|f| f.path()))
            .collect::<std::io::Result<Vec<_>>>()?;
        files.retain(|p| p.extension().is_some_and(|e| e == "json"));
        files.sort();
        for chunk in files.chunks(BATCH) {
            let entries = chunk
                .iter()
                .map(fs::read)
                .collect::<std::io::Result<Vec<_>>>()?;
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            for (path, bytes) in chunk.iter().zip(entries) {
                let id = legacy_id(folder, path)?;
                let mut value = serde_json::from_slice::<Value>(&bytes).unwrap_or_default();
                let valid = valid_legacy_event(&value);
                let server = value["server"].as_str().unwrap_or_default().to_owned();
                let mut headers = value
                    .get_mut("headers")
                    .map(Value::take)
                    .unwrap_or_default();
                let auth = headers
                    .as_object_mut()
                    .and_then(|h| h.remove("authorization"));
                let auth = auth.as_ref().and_then(Value::as_str).unwrap_or_default();
                let target = destination(&tx, &server, &binding(&server, auth, &config))?;
                let payload = if valid {
                    rusqlite::types::Value::Text(
                        json!({"headers":headers,"body":value["body"]}).to_string(),
                    )
                } else {
                    rusqlite::types::Value::Blob(bytes)
                };
                let error = if !valid {
                    Some("invalid legacy file")
                } else if folder == "failed" {
                    Some("previously rejected")
                } else {
                    None
                };
                let added = tx.execute(
                    "INSERT INTO events(id,destination,payload,due,error,updated)
                    VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(id) DO NOTHING",
                    params![
                        id,
                        target,
                        payload,
                        error.is_none().then_some(0),
                        error,
                        now()
                    ],
                )?;
                if !valid && folder == "queue" {
                    rejected += added;
                }
            }
            tx.commit()?;
            for file in chunk {
                fs::remove_file(file)?;
            }
        }
    }
    Ok(rejected)
}

#[derive(Debug, Default, PartialEq)]
pub struct Status {
    pub queued: usize,
    pub failed: usize,
    pub delayed: usize,
    pub device_id: String,
    pub hostname: Option<String>,
    pub last_delivery_at: Option<i64>,
    pub last_error: Option<String>,
}

fn counts(db: &Connection) -> Result<Status> {
    Ok(db.query_row(
        "SELECT count(due),count(*)-count(due),count(*) FILTER(WHERE due>?1),
        (SELECT code FROM (
            SELECT error AS code, updated AS time FROM events WHERE error IS NOT NULL
            UNION ALL SELECT code, time FROM delivery_errors
        ) ORDER BY time DESC LIMIT 1),
        (SELECT CAST(value AS INTEGER) FROM metadata WHERE key='last_delivery_at')
        FROM events",
        [now()],
        |r| {
            Ok(Status {
                queued: r.get::<_, i64>(0)? as usize,
                failed: r.get::<_, i64>(1)? as usize,
                delayed: r.get::<_, i64>(2)? as usize,
                last_error: r
                    .get::<_, Option<String>>(3)?
                    .map(|s| error_code(&s).to_owned()),
                last_delivery_at: r.get(4)?,
                device_id: device_id(db)?,
                hostname: hostname(),
            })
        },
    )?)
}

// A concurrent fork can temporarily inherit an open descriptor. Unlock
// explicitly so a child cannot keep the worker lock after a sync returns.
struct WorkerLock(File);

impl Drop for WorkerLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn lock(home: &Path) -> Result<Option<WorkerLock>> {
    let file = File::options()
        .append(true)
        .create(true)
        .open(home.join("worker.lock"))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(WorkerLock(file))),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

pub fn status(home: &Path) -> Result<Status> {
    let mut db = open(home)?;
    if let Some(_guard) = lock(home)? {
        migrate(&mut db, home)?;
    }
    counts(&db)
}

struct Batch {
    target: i64,
    server: String,
    auth: String,
    events: Vec<Value>,
}

fn queue_snapshot(
    db: &Connection,
    target: i64,
    time: i64,
) -> Result<serde_json::Map<String, Value>> {
    let (pending, failed, oldest) = db.query_row(
        "SELECT count(due), count(*) - count(due),
          (SELECT min(CAST(json_extract(payload,'$.headers.x-geared-time') AS INTEGER))
           FROM events WHERE destination=?1 AND due IS NOT NULL AND json_valid(payload))
         FROM events WHERE destination=?1",
        [target],
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<i64>>(2)?,
            ))
        },
    )?;
    let mut snapshot = serde_json::Map::new();
    snapshot.insert("x-geared-queue-pending".into(), json!(pending.to_string()));
    snapshot.insert("x-geared-queue-failed".into(), json!(failed.to_string()));
    if let Some(at) = oldest.filter(|at| *at > 0) {
        snapshot.insert(
            "x-geared-queue-age-ms".into(),
            json!((time - at).max(0).to_string()),
        );
    }
    Ok(snapshot)
}

fn next_batch(db: &Connection) -> Result<Option<Batch>> {
    let time = now();
    let Some(mut batch) = db
        .query_row(
            "SELECT id,server,auth FROM destinations WHERE id=(
        SELECT destination FROM events WHERE due<=?1 ORDER BY due,attempts,rowid LIMIT 1)",
            [time],
            |r| {
                Ok(Batch {
                    target: r.get(0)?,
                    server: r.get(1)?,
                    auth: r.get(2)?,
                    events: Vec::new(),
                })
            },
        )
        .optional()?
    else {
        return Ok(None);
    };
    let device = device_id(db)?;
    let error = last_error(db, &batch.server, &batch.auth)?;
    let snapshot = queue_snapshot(db, batch.target, time)?;
    let mut query = db.prepare(
        "SELECT id,payload FROM events WHERE destination=?1 AND due<=?2
         ORDER BY due,attempts,rowid LIMIT COALESCE(
             (SELECT batch_size FROM delivery_limits WHERE destination=?1), ?3)",
    )?;
    let mut rows = query.query(params![batch.target, time, BATCH as i64])?;
    let mut size = 0;
    while let Some(row) = rows.next()? {
        let payload: String = row.get(1)?;
        size += payload.len() + 128;
        if size > 1024 * 1024 && !batch.events.is_empty() {
            break;
        }
        let mut event: Value = serde_json::from_str(&payload)?;
        event["id"] = Value::String(row.get(0)?);
        if let Some(headers) = event["headers"].as_object_mut() {
            headers.retain(|key, _| {
                !key.eq_ignore_ascii_case("x-geared-last-error")
                    && !key.eq_ignore_ascii_case("x-geared-error-time")
                    && !key.starts_with("x-geared-queue-")
            });
            if headers.get("x-geared-device-id").and_then(Value::as_str) == Some(&device) {
                headers.extend(snapshot.clone());
            }
        }
        if let Some(error) = &error {
            if event["headers"]["x-geared-device-id"] == device {
                add_error(&mut event["headers"], error);
            }
        }
        batch.events.push(event);
    }
    Ok(Some(batch))
}

#[derive(Clone, Debug)]
enum Outcome {
    Accepted,
    Failed(String),
    Retry(String),
}

fn http_error(error: ureq::Error) -> Outcome {
    use ureq::Error::*;
    match error {
        StatusCode(code) if code >= 500 || matches!(code, 404 | 405 | 408 | 429) => {
            Outcome::Retry(format!("HTTP {code}"))
        }
        StatusCode(code) => Outcome::Failed(format!("HTTP {code}")),
        Http(_) | BadUri(_) => Outcome::Failed("invalid request".into()),
        Timeout(_) => Outcome::Retry("timeout".into()),
        Io(e) if e.kind() == std::io::ErrorKind::TimedOut => Outcome::Retry("timeout".into()),
        Io(_) | ConnectionFailed | HostNotFound | Tls(_) | Rustls(_) => {
            Outcome::Retry("network".into())
        }
        _ => Outcome::Retry(error.to_string()),
    }
}

fn response(
    mut response: ureq::http::Response<ureq::Body>,
) -> std::result::Result<Value, ureq::Error> {
    if response.status().is_client_error() || response.status().is_server_error() {
        return Err(ureq::Error::StatusCode(response.status().as_u16()));
    }
    if !response.status().is_success() {
        return Ok(Value::Null);
    }
    let bytes = response
        .body_mut()
        .with_config()
        .limit(65536)
        .read_to_vec()?;
    Ok(serde_json::from_slice(&bytes).unwrap_or_default())
}

fn acknowledgements(events: &[Value], reply: Value) -> Vec<Outcome> {
    events
        .iter()
        .map(|event| {
            let id = &event["id"];
            match (reply["accepted"].as_array(), reply["rejected"].as_array()) {
                (Some(a), Some(r)) if a.contains(id) && !r.contains(id) => Outcome::Accepted,
                (Some(a), Some(r)) if r.contains(id) && !a.contains(id) => {
                    Outcome::Failed("event rejected".into())
                }
                _ => Outcome::Retry("missing or ambiguous acknowledgement".into()),
            }
        })
        .collect()
}

type Reply = std::result::Result<ureq::http::Response<ureq::Body>, Outcome>;

impl Batch {
    fn send(&self, client: &ureq::Agent, config: &Value) -> Reply {
        let Ok(server) = install::server_url(&self.server) else {
            return Err(Outcome::Failed("invalid server URL".into()));
        };
        let mut req = client
            .post(format!("{server}/v1/hooks/batch"))
            .config()
            .http_status_as_error(false)
            .max_redirects(0)
            .build()
            .header("content-type", "application/json");
        if self.auth.starts_with("config:") {
            let auth = format!("Bearer {}", config["token"].as_str().unwrap_or_default());
            if binding(&server, &auth, config) != self.auth {
                return Err(Outcome::Failed(
                    "original server or credential changed".into(),
                ));
            }
            req = req.header("authorization", auth);
        } else if !self.auth.is_empty() {
            req = req.header("authorization", &self.auth);
        }
        let body = json!({"events":self.events}).to_string();
        req.send(&body).map_err(http_error)
    }
}

fn retry_at(db: &Connection, header: &str, time: i64) -> Option<i64> {
    let value = header.trim();
    if value.bytes().all(|b| b.is_ascii_digit()) {
        return time.checked_add(value.parse::<i64>().ok()?.checked_mul(1000)?);
    }

    // Convert the standard HTTP date to UTC with SQLite's calendar.
    let [_, day, month, year, clock, "GMT"] =
        value.split_ascii_whitespace().collect::<Vec<_>>()[..]
    else {
        return None;
    };
    let month = "Jan Feb Mar Apr May Jun Jul Aug Sep Oct Nov Dec"
        .split_whitespace()
        .position(|m| m == month)?
        + 1;
    let date = format!("{year}-{month:02}-{day} {clock}");
    db.query_row("SELECT unixepoch(?1)*1000", [date], |r| r.get(0))
        .ok()
}

fn record(
    db: &mut Connection,
    opts: &SyncOptions,
    batch: &Batch,
    reply: Reply,
    result: &mut SyncResult,
) -> Result<()> {
    let count = batch.events.len();
    let deadline = reply
        .as_ref()
        .ok()
        .and_then(|r| r.headers().get("retry-after"))
        .and_then(|h| h.to_str().ok())
        .and_then(|h| retry_at(db, h, now()));
    let split = count > 1 && reply.as_ref().is_ok_and(|r| r.status() == 413);
    // Finish reading the response before taking the SQLite write lock.
    let outcomes = if split {
        Vec::new()
    } else {
        match reply.and_then(|r| response(r).map_err(http_error)) {
            Ok(value) => acknowledgements(&batch.events, value),
            Err(error) => vec![error; count],
        }
    };
    let mut random = [0; 2];
    let _ = aws_lc_rs::rand::fill(&mut random);
    let jitter = u16::from_ne_bytes(random) as f64 / 65536.0;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let time = now();
    if split {
        // The next worker iteration checks the budget and credentials again.
        tx.execute(
            "INSERT INTO delivery_limits(destination,batch_size) VALUES(?1,?2)
             ON CONFLICT(destination) DO UPDATE SET batch_size=excluded.batch_size",
            params![batch.target, count.div_ceil(2) as i64],
        )?;
    }
    let unavailable = !split && outcomes.iter().all(|o| matches!(o, Outcome::Retry(_)));
    if outcomes.iter().any(|o| matches!(o, Outcome::Accepted)) {
        tx.execute(
            "INSERT OR REPLACE INTO metadata(key,value) VALUES('last_delivery_at',?1)",
            [time],
        )?;
    }
    let mut earliest = i64::MAX;
    let mut latest = None;
    for (event, outcome) in batch.events.iter().zip(outcomes) {
        let id = event["id"].as_str().unwrap();
        let (due, reason) = match outcome {
            Outcome::Accepted => {
                tx.execute("DELETE FROM events WHERE id=?1", [id])?;
                result.sent += 1;
                continue;
            }
            Outcome::Failed(reason) => {
                result.rejected += 1;
                (None, reason)
            }
            Outcome::Retry(reason) => {
                let attempts: u32 =
                    tx.query_row("SELECT attempts FROM events WHERE id=?1", [id], |r| {
                        r.get(0)
                    })?;
                let wait = opts
                    .first_wait
                    .saturating_mul(1 << attempts.min(30))
                    .min(opts.max_wait);
                let wait_ms = (wait.as_millis() as f64 * (0.75 + jitter * 0.25)) as i64;
                let due = time.saturating_add(wait_ms.max(1));
                earliest = earliest.min(due);
                (Some(due), reason)
            }
        };
        tx.execute(
            "UPDATE events SET attempts=attempts+1,due=?1,error=?2,updated=?3 WHERE id=?4",
            params![due, reason, time, id],
        )?;
        latest = Some(reason);
    }
    if let Some(reason) = latest {
        save_error(&tx, &batch.server, &batch.auth, &reason, time)?;
    }
    // A server outage should cost one failed request per backoff interval.
    if unavailable {
        tx.execute(
            "UPDATE events SET due=?1 WHERE destination=?2 AND due<=?3",
            params![earliest, batch.target, time],
        )?;
    }
    if let Some(until) = deadline.filter(|&d| d > time) {
        let until = until.saturating_add((jitter * 1000.0) as i64);
        tx.execute(
            "INSERT INTO delivery_limits(destination,retry_at) VALUES(?1,?2)
             ON CONFLICT(destination) DO UPDATE SET retry_at=excluded.retry_at",
            params![batch.target, until],
        )?;
        tx.execute(
            "UPDATE events SET due=?1 WHERE destination=?2 AND due<?1",
            params![until, batch.target],
        )?;
    }
    // A rejected row can outlive the pending queue. Do not keep its reduced batch size.
    tx.execute(
        "DELETE FROM delivery_limits WHERE destination=?1 AND retry_at<=?2 AND NOT EXISTS
            (SELECT 1 FROM events WHERE destination=?1 AND due IS NOT NULL)",
        params![batch.target, time],
    )?;
    tx.execute(
        "DELETE FROM destinations WHERE id=?1 AND NOT EXISTS
            (SELECT 1 FROM events WHERE destination=?1)",
        [batch.target],
    )?;
    tx.commit()?;
    Ok(())
}

/// Count events that manual retry can send without importing files or opening a writer.
pub fn retry_count(home: &Path) -> Result<usize> {
    let path = home.join("events.db");
    let mut count = 0;
    let db = if path.try_exists()? {
        // SQLite can create sidecar files even for a read-only connection.
        // Read a live WAL with a read-only index, or use the checkpointed database alone.
        let mode = if home.join("events.db-wal").try_exists()? {
            "readonly_shm=1"
        } else {
            "immutable=1"
        };
        let path = path.canonicalize()?;
        let name = path
            .to_str()
            .ok_or("invalid database path")?
            .replace('%', "%25")
            .replace('?', "%3F")
            .replace('#', "%23");
        let db = Connection::open_with_flags(
            format!("file:{name}?{mode}"),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        )?;
        db.execute_batch("BEGIN")?;
        count = db.query_row(
            "SELECT count(*) FROM events WHERE typeof(payload)='text'",
            [],
            |r| Ok(r.get::<_, i64>(0)? as usize),
        )?;
        Some(db)
    } else {
        None
    };

    for folder in ["queue", "failed"] {
        let dir = home.join(folder);
        if !dir.try_exists()? {
            continue;
        }
        for file in fs::read_dir(dir)? {
            let path = file?.path();
            if path.extension().is_none_or(|e| e != "json") {
                continue;
            }
            let id = legacy_id(folder, &path)?;
            if let Some(db) = &db {
                if db
                    .prepare("SELECT 1 FROM events WHERE id=?1")?
                    .exists([&id])?
                {
                    continue;
                }
            }
            if serde_json::from_slice(&fs::read(path)?).is_ok_and(|v| valid_legacy_event(&v)) {
                count += 1;
            }
        }
    }
    Ok(count)
}

pub fn retry(home: &Path, opts: &SyncOptions) -> Result<SyncResult> {
    run(home, opts, true)
}
pub fn sync(home: &Path, opts: &SyncOptions) -> Result<SyncResult> {
    run(home, opts, false)
}

fn run(home: &Path, opts: &SyncOptions, manual: bool) -> Result<SyncResult> {
    let mut db = open(home)?;
    let Some(mut guard) = lock(home)? else {
        if manual {
            return Err("sync already running".into());
        }
        return Ok(SyncResult {
            left: counts(&db)?.queued,
            ..Default::default()
        });
    };
    let started = Instant::now();
    let mut result = SyncResult {
        rejected: migrate(&mut db, home)?,
        ..Default::default()
    };
    if manual {
        db.execute(
            "UPDATE events SET due=COALESCE(
                (SELECT retry_at FROM delivery_limits WHERE destination=events.destination),0)
             WHERE typeof(payload)='text' AND (due IS NULL OR due>0)",
            [],
        )?;
    }
    let client = crate::agent(opts.timeout, opts.timeout);
    while started.elapsed() < opts.budget {
        if let Some(batch) = next_batch(&db)? {
            let reply = batch.send(&client, &install::read_config(home)?);
            record(&mut db, opts, &batch, reply, &mut result)?;
        } else {
            let next: Option<i64> =
                db.query_row("SELECT min(due) FROM events", [], |r| r.get(0))?;
            let Some(next) = next else {
                // Let a hook that races the empty check start a new worker.
                drop(guard);
                if db
                    .query_row("SELECT min(due) FROM events", [], |r| {
                        r.get::<_, Option<i64>>(0)
                    })?
                    .is_none()
                {
                    return Ok(result);
                }
                let Some(acquired) = lock(home)? else {
                    break;
                };
                guard = acquired;
                continue;
            };
            let wait = Duration::from_millis((next - now()).max(0) as u64);
            if started.elapsed() + wait >= opts.budget {
                break;
            }
            std::thread::sleep(wait.min(Duration::from_secs(1)));
        }
    }
    result.left = counts(&db)?.queued;
    Ok(result)
}

#[test]
fn hostname_removes_controls_and_respects_utf8_boundaries() {
    assert_eq!(
        clean_hostname("a\r\nb\u{7f}\u{85}c".into()).as_deref(),
        Some("abc")
    );
    assert_eq!(clean_hostname(String::new()), None);
    assert_eq!(clean_hostname("\0 \t".into()), None);
    let prefix = "a".repeat(253);
    assert_eq!(
        clean_hostname(format!("{prefix}é!")),
        Some(format!("{prefix}é"))
    );
    assert_eq!(clean_hostname(format!("{prefix}猫")), Some(prefix));
}

#[test]
fn only_delivery_codes_can_leave_the_queue() {
    for reason in [
        "HTTP 399",
        "HTTP 600",
        "HTTP 401 token",
        "timeout: secret",
        "https://private",
    ] {
        assert_eq!(error_code(reason), "other");
    }
    assert_eq!(error_code("event rejected"), "rejected");
    assert_eq!(error_code("HTTP 599"), "HTTP 599");
    let timeout = std::io::Error::from(std::io::ErrorKind::TimedOut);
    assert!(
        matches!(http_error(ureq::Error::Io(timeout)), Outcome::Retry(code) if code == "timeout")
    );
}

#[test]
fn queue_report_includes_deferred_events_only_for_this_destination() {
    let home = std::env::temp_dir().join(format!("geared-report-{}-{}", std::process::id(), now()));
    let db = open(&home).unwrap();
    let device = device_id(&db).unwrap();
    db.execute_batch("INSERT INTO destinations VALUES (1,'a',''),(2,'b','');")
        .unwrap();
    for (target, at, due) in [
        (1, 90, Some(0)),
        (1, 50, Some(i64::MAX)),
        (1, 15, None),
        (2, 1, Some(0)),
    ] {
        let payload =
            json!({"headers":{"x-geared-device-id":device,"x-geared-time": at.to_string()}})
                .to_string();
        db.execute(
            "INSERT INTO events(destination,payload,due) VALUES(?1,?2,?3)",
            params![target, payload, due],
        )
        .unwrap();
    }
    let batch = next_batch(&db).unwrap().unwrap();
    assert_eq!(batch.events.len(), 1);
    let headers = &batch.events[0]["headers"];
    assert_eq!(headers["x-geared-queue-pending"], "2");
    assert_eq!(headers["x-geared-queue-failed"], "1");
    assert_eq!(
        queue_snapshot(&db, 1, 100).unwrap()["x-geared-queue-age-ms"],
        "50"
    );
    drop(db);
    fs::remove_dir_all(home).unwrap();
}
