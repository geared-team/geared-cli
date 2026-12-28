use geared::{queue_event, retry, status, sync, HookOptions, SyncOptions};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::time::Duration;

struct Queue {
    home: PathBuf,
    listener: TcpListener,
}

impl Queue {
    fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let home = std::env::temp_dir().join(format!(
            "delivery-{}-{}",
            std::process::id(),
            listener.local_addr().unwrap().port()
        ));
        std::fs::create_dir(&home).unwrap();
        Self { home, listener }
    }

    fn add(&self, token: &str) -> String {
        let opts = HookOptions {
            agent: "claude_code".into(),
            server: format!("http://{}", self.listener.local_addr().unwrap()),
            team: None,
            token: Some(token.into()),
            user_home: self.home.clone(),
        };
        queue_event(
            &self.home,
            &json!({"hook_event_name":"Stop","session_id":"test","cwd":self.home}).to_string(),
            &opts,
        )
        .unwrap()
        .unwrap()
    }

    fn db(&self) -> Connection {
        Connection::open(self.home.join("events.db")).unwrap()
    }

    fn serve(&self, replies: &[(u16, &str, &[&str])], manual: bool) -> Vec<Vec<String>> {
        let opts = SyncOptions {
            budget: Duration::from_secs(4),
            first_wait: Duration::from_secs(10),
            ..Default::default()
        };
        std::thread::scope(|scope| {
            let server = scope.spawn(|| {
                let mut requests = Vec::new();
                loop {
                    let (socket, _) = self.listener.accept().unwrap();
                    socket.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                    if socket.peek(&mut [0]).unwrap() == 0 {
                        assert_eq!(requests.len(), replies.len());
                        return requests;
                    }
                    let (code, header, accepted) = replies[requests.len()];
                    let mut r = BufReader::new(socket);
                    let mut headers = String::new();
                    while !headers.ends_with("\r\n\r\n") {
                        assert_ne!(r.read_line(&mut headers).unwrap(), 0);
                    }
                    let size = headers.to_lowercase()
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length: ")?.parse().ok())
                        .unwrap();
                    let mut bytes = vec![0; size];
                    r.read_exact(&mut bytes).unwrap();
                    let body: Value = serde_json::from_slice(&bytes).unwrap();
                    requests.push(body["events"].as_array().unwrap().iter()
                        .map(|e| e["id"].as_str().unwrap().to_owned()).collect());
                    let reply = json!({"accepted":accepted,"rejected":[]}).to_string();
                    write!(
                        r.get_mut(),
                        "HTTP/1.1 {code} Test\r\n{header}Connection: close\r\nContent-Length: {}\r\n\r\n{reply}",
                        reply.len()
                    ).unwrap();
                }
            });
            let run = if manual { retry } else { sync };
            let result = run(&self.home, &opts);
            // Wake the listener if the worker made fewer requests than expected.
            let wake = TcpStream::connect(self.listener.local_addr().unwrap()).unwrap();
            drop(wake);
            let requests = server.join().unwrap();
            result.unwrap();
            requests
        })
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.home).unwrap();
    }
}

#[test]
fn split_isolates_the_oversized_event_and_preserves_ids() {
    let q = Queue::new();
    let a = q.add("one");
    let b = q.add("one");
    let c = q.add("one");
    let requests = q.serve(
        &[
            (413, "", &[]),
            (413, "", &[]),
            (200, "", &[&a]),
            (413, "", &[]),
            (200, "", &[&c]),
        ],
        false,
    );
    assert_eq!(
        requests,
        vec![
            vec![a.as_str(), b.as_str(), c.as_str()],
            vec![a.as_str(), b.as_str()],
            vec![a.as_str()],
            vec![b.as_str()],
            vec![c.as_str()]
        ]
    );
    let state = status(&q.home).unwrap();
    assert_eq!((state.queued, state.failed), (0, 1));
    assert_eq!(
        q.db()
            .query_row(
                "SELECT id FROM events WHERE due IS NULL AND error='HTTP 413'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
        b
    );
}

#[test]
fn rate_limit_during_split_covers_unsent_and_new_events_but_not_other_tokens() {
    let q = Queue::new();
    let a = q.add("one");
    let b = q.add("one");
    let other = q.add("two");
    let requests = q.serve(
        &[
            (413, "", &[]),
            (429, "Retry-After: 300\r\n", &[]),
            (200, "", &[&other]),
        ],
        false,
    );
    assert_eq!(
        requests,
        vec![
            vec![a.as_str(), b.as_str()],
            vec![a.as_str()],
            vec![other.as_str()]
        ]
    );
    q.add("one");
    let result = retry(
        &q.home,
        &SyncOptions {
            budget: Duration::from_secs(1),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!((result.sent, result.left), (0, 3));
    assert_eq!(status(&q.home).unwrap().delayed, 3);
    let db = q.db();
    let (wait, distinct, attempts): (i64, i64, i64) = db
        .query_row(
            "SELECT min(due)-max(updated),count(distinct due),sum(attempts) FROM events",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert!((299_900..=301_000).contains(&wait));
    assert_eq!((distinct, attempts), (1, 1));
}

#[test]
fn partial_acknowledgement_keeps_the_server_deadline_for_missing_ids() {
    let q = Queue::new();
    let a = q.add("one");
    let b = q.add("one");
    q.serve(
        &[(200, "Retry-After: Wed, 21 Oct 2099 07:28:00 GMT\r\n", &[&a])],
        false,
    );
    let db = q.db();
    let remaining: String = db
        .query_row(
            "SELECT id FROM events WHERE due>=unixepoch('2099-10-21 07:28:00')*1000",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(remaining, b);
    assert_eq!(status(&q.home).unwrap().queued, 1);
}

#[test]
fn malformed_limit_uses_bounded_backoff_and_allows_manual_recovery() {
    let q = Queue::new();
    let id = q.add("one");
    q.serve(
        &[(503, "Retry-After: 9999999999999999999999999\r\n", &[])],
        false,
    );
    let delay: i64 = q
        .db()
        .query_row("SELECT due-updated FROM events", [], |r| r.get(0))
        .unwrap();
    assert!((7500..10000).contains(&delay));
    q.serve(&[(200, "", &[&id])], true);
    assert_eq!(status(&q.home).unwrap().queued, 0);
}

#[test]
fn a_temporary_size_limit_delays_both_halves_and_then_drains_the_queue() {
    let q = Queue::new();
    let a = q.add("one");
    let b = q.add("one");
    let started = std::time::Instant::now();
    let requests = q.serve(
        &[
            (413, "Retry-After: 1\r\n", &[]),
            (200, "", &[&a]),
            (200, "", &[&b]),
        ],
        false,
    );
    assert!(started.elapsed() >= Duration::from_secs(1));
    assert_eq!(
        requests,
        vec![
            vec![a.as_str(), b.as_str()],
            vec![a.as_str()],
            vec![b.as_str()]
        ]
    );
    assert_eq!(status(&q.home).unwrap().queued, 0);
    let c = q.add("one");
    let d = q.add("one");
    q.serve(&[(200, "", &[&c, &d])], false);
    assert_eq!(status(&q.home).unwrap().queued, 0);
}
