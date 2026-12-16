//! The hook commits one event before it starts a short-lived sync worker.
//! No write transaction spans a network call.
use crate::{install, HookOptions, SyncOptions, SyncResult};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use std::fs::{self, File};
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
    if db.query_row("PRAGMA user_version", [], |r| r.get::<_, i32>(0))? == 0 {
        let guard = options.open(home.join("init.lock"))?;
        guard.lock()?;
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
            PRAGMA user_version=1;
            COMMIT;",
        )?;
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

pub(super) fn enqueue(
    home: &Path,
    opts: &HookOptions,
    headers: Value,
    body: Value,
) -> Result<String> {
    let mut db = open(home)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let auth = opts
        .token
        .as_ref()
        .map(|token| format!("Bearer {token}"))
        .unwrap_or_default();
    let target = destination(
        &tx,
        &opts.server,
        &binding(&opts.server, &auth, &install::read_config(home)),
    )?;
    let payload = json!({"headers":headers,"body":body}).to_string();
    let id = tx.query_row(
        "INSERT INTO events(destination,payload) VALUES(?1,?2) RETURNING id",
        params![target, payload],
        |r| r.get(0),
    )?;
    tx.commit()?;
    Ok(id)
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
    let config = install::read_config(home);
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
                let id = format!(
                    "{folder}-{}",
                    path.file_name()
                        .unwrap()
                        .to_str()
                        .ok_or("invalid queue filename")?
                );
                let mut value = serde_json::from_slice::<Value>(&bytes).unwrap_or_default();
                let server = value["server"].as_str().unwrap_or_default().to_owned();
                let mut headers = value
                    .get_mut("headers")
                    .map(Value::take)
                    .unwrap_or_default();
                let auth = headers
                    .as_object_mut()
                    .and_then(|h| h.remove("authorization"));
                let target = destination(
                    &tx,
                    &server,
                    &binding(
                        &server,
                        auth.as_ref().and_then(Value::as_str).unwrap_or(""),
                        &config,
                    ),
                )?;
                let valid = headers.is_object()
                    && value["body"].is_object()
                    && !server.is_empty()
                    && auth
                        .as_ref()
                        .is_none_or(|a| a.as_str().is_some_and(|s| s.starts_with("Bearer ")));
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
    pub last_error: Option<String>,
}

fn counts(db: &Connection) -> Result<Status> {
    Ok(db.query_row("SELECT count(due),count(*)-count(due),count(*) FILTER(WHERE due>?1),
        (SELECT id||' ('||attempts||' attempts): '||error FROM events WHERE error IS NOT NULL ORDER BY updated DESC LIMIT 1)
        FROM events",
        [now()],
        |r| {
            Ok(Status {
                queued: r.get::<_, i64>(0)? as usize,
                failed: r.get::<_, i64>(1)? as usize,
                delayed: r.get::<_, i64>(2)? as usize,
                last_error: r.get(3)?,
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
    let mut query = db.prepare(
        "SELECT id,payload FROM events WHERE destination=?1 AND due<=?2
         ORDER BY due,attempts,rowid LIMIT ?3",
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
        StatusCode(code) if code >= 500 || matches!(code, 408 | 429) => {
            Outcome::Retry(format!("HTTP {code}"))
        }
        StatusCode(code) => Outcome::Failed(format!("HTTP {code}")),
        Http(_) | BadUri(_) => Outcome::Failed("invalid request".into()),
        _ => Outcome::Retry(error.to_string()),
    }
}

fn response(mut response: ureq::http::Response<ureq::Body>) -> Option<Value> {
    if !response.status().is_success() {
        return None;
    }
    let bytes = response
        .body_mut()
        .with_config()
        .limit(65536)
        .read_to_vec()
        .ok()?;
    serde_json::from_slice(&bytes).ok()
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

impl Batch {
    fn send(&self, client: &ureq::Agent, config: &Value) -> Vec<Outcome> {
        let all = |outcome: Outcome| vec![outcome; self.events.len()];
        let Ok(server) = install::server_url(&self.server) else {
            return all(Outcome::Failed("invalid server URL".into()));
        };
        let mut req = client
            .post(format!("{server}/v1/hooks/batch"))
            .config()
            .max_redirects(0)
            .build()
            .header("content-type", "application/json");
        if self.auth.starts_with("config:") {
            let auth = format!("Bearer {}", config["token"].as_str().unwrap_or_default());
            if binding(&server, &auth, config) != self.auth {
                return all(Outcome::Failed(
                    "original server or credential changed".into(),
                ));
            }
            req = req.header("authorization", auth);
        } else if !self.auth.is_empty() {
            req = req.header("authorization", &self.auth);
        }
        let body = json!({"events":self.events}).to_string();
        match req.send(&body) {
            Ok(r) => acknowledgements(&self.events, response(r).unwrap_or_default()),
            Err(ureq::Error::StatusCode(404 | 405)) => {
                all(Outcome::Retry("server needs /v1/hooks/batch".into()))
            }
            Err(e) => all(http_error(e)),
        }
    }
}

fn record(
    db: &mut Connection,
    opts: &SyncOptions,
    batch: &Batch,
    outcomes: Vec<Outcome>,
    result: &mut SyncResult,
) -> Result<()> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let time = now();
    let unavailable = outcomes.iter().all(|o| matches!(o, Outcome::Retry(_)));
    let mut earliest = i64::MAX;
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
                let due = time + wait.as_millis() as i64;
                earliest = earliest.min(due);
                (Some(due), reason)
            }
        };
        tx.execute(
            "UPDATE events SET attempts=attempts+1,due=?1,error=?2,updated=?3 WHERE id=?4",
            params![due, reason, time, id],
        )?;
    }
    // A server outage should cost one failed request per backoff interval.
    // New events and other destinations remain eligible.
    if unavailable {
        tx.execute(
            "UPDATE events SET due=?1 WHERE destination=?2 AND due<=?3",
            params![earliest, batch.target, time],
        )?;
    }
    tx.execute(
        "DELETE FROM destinations WHERE id=?1 AND NOT EXISTS
            (SELECT 1 FROM events WHERE destination=?1)",
        [batch.target],
    )?;
    tx.commit()?;
    Ok(())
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
            "UPDATE events SET due=0 WHERE typeof(payload)='text' AND (due IS NULL OR due>0)",
            [],
        )?;
    }
    let client = crate::agent(opts.timeout, opts.timeout);
    let config = install::read_config(home);
    while started.elapsed() < opts.budget {
        if let Some(batch) = next_batch(&db)? {
            let outcomes = batch.send(&client, &config);
            record(&mut db, opts, &batch, outcomes, &mut result)?;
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
