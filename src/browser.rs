use geared::install::valid_token;
use serde_json::{json, Value};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const DEVICE_URL: &str = "https://app.geared.team/cloud/device";
const INVALID: &str = "Invalid response from Geared during browser sign-in.";
const EXPIRED: &str = "Browser sign-in expired or was denied. Run geared install --browser again.";

pub fn sign_in() -> Result<String, &'static str> {
    authorize(DEVICE_URL, |code, url| {
        eprintln!("Confirmation code: {code}\nOpen {url} if your browser does not open.");
        let mut command = if cfg!(target_os = "macos") {
            Command::new("open")
        } else if cfg!(windows) {
            let mut cmd = Command::new("rundll32.exe");
            cmd.arg("url.dll,FileProtocolHandler");
            cmd
        } else {
            Command::new("xdg-open")
        };
        let _ = command
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    })
}

fn authorize(base: &str, prompt: impl FnOnce(&str, &str)) -> Result<String, &'static str> {
    let client = geared::agent(Duration::from_secs(5), Duration::from_secs(15));
    let post = |path: &str, body: &str, timeout: Duration| {
        client
            .post(format!("{base}/{path}"))
            .config()
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_global(Some(timeout.min(Duration::from_secs(15))))
            .build()
            .header("content-type", "application/json")
            .send(body)
            .map_err(|_| "Cannot contact Geared for browser sign-in.")
    };

    let started = Instant::now();
    let response = post("start", "{}", Duration::from_secs(15))?;
    let start = read_success(response)?;
    let device = field(&start, "device_code")?;
    let code = field(&start, "user_code")?;
    let seconds = |key: &str| {
        start[key]
            .as_u64()
            .filter(|n| *n > 0)
            .map(Duration::from_secs)
            .ok_or(INVALID)
    };
    let lifetime = seconds("expires_in")?.min(Duration::from_secs(600));
    let interval = seconds("interval")?;
    let body = json!({"device_code": device}).to_string();
    prompt(code, DEVICE_URL);
    loop {
        let remaining = lifetime.saturating_sub(started.elapsed());
        if remaining <= interval {
            return Err(EXPIRED);
        }
        std::thread::sleep(interval);
        let remaining = lifetime.checked_sub(started.elapsed()).ok_or(EXPIRED)?;
        let response = post("token", &body, remaining)?;
        if started.elapsed() >= lifetime {
            return Err(EXPIRED);
        }
        match response.status().as_u16() {
            202 => continue,
            410 => return Err(EXPIRED),
            _ => return Ok(field(&read_success(response)?, "token")?.to_owned()),
        }
    }
}

fn read_success(mut response: ureq::http::Response<ureq::Body>) -> Result<Value, &'static str> {
    if response.status() != 200 {
        return Err("Geared could not complete browser sign-in.");
    }
    let bytes = response
        .body_mut()
        .with_config()
        .limit(8192)
        .read_to_vec()
        .map_err(|_| INVALID)?;
    serde_json::from_slice(&bytes).map_err(|_| INVALID)
}

fn field<'a>(value: &'a Value, name: &str) -> Result<&'a str, &'static str> {
    value[name]
        .as_str()
        .filter(|s| valid_token(s))
        .ok_or(INVALID)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    const START: &str = r#"{"device_code":"private","user_code":"AB-CD","expires_in":600,"interval":1,"verification_uri":"https://other.invalid"}"#;

    fn exchange(replies: Vec<(u16, &'static str)>) -> Result<String, &'static str> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/cloud/device", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let mut last = Instant::now();
            for (i, (status, body)) in replies.into_iter().enumerate() {
                let (mut socket, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(&socket);
                let mut headers = String::new();
                while !headers.ends_with("\r\n\r\n") {
                    assert_ne!(reader.read_line(&mut headers).unwrap(), 0);
                }
                let (path, expected) = if i == 0 {
                    ("start", "{}")
                } else {
                    assert!(last.elapsed() >= Duration::from_secs(1));
                    ("token", r#"{"device_code":"private"}"#)
                };
                assert!(headers.starts_with(&format!("POST /cloud/device/{path} HTTP/1.1\r\n")));
                let headers = headers.to_ascii_lowercase();
                assert!(headers.contains("content-type: application/json\r\n"));
                assert!(headers.contains(&format!("content-length: {}\r\n", expected.len())));
                let mut data = vec![0; expected.len()];
                reader.read_exact(&mut data).unwrap();
                assert_eq!(data, expected.as_bytes());
                last = Instant::now();
                write!(socket, "HTTP/1.1 {status} Test\r\nLocation: /redirect\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
            listener
        });
        let mut prompted = false;
        let result = authorize(&base, |code, url| {
            assert_eq!(code, "AB-CD");
            assert_eq!(url, "https://app.geared.team/cloud/device");
            prompted = true;
        });
        let listener = server.join().unwrap();
        listener.set_nonblocking(true).unwrap();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        if result.is_ok() {
            assert!(prompted);
        }
        result
    }

    #[test]
    fn polls_after_each_interval_until_approved() {
        let token = exchange(vec![
            (200, START),
            (202, ""),
            (200, r#"{"token":"gt_new"}"#),
        ]);
        assert_eq!(token.as_deref(), Ok("gt_new"));
    }

    #[test]
    fn stops_on_denial_or_expiry() {
        assert_eq!(exchange(vec![(200, START), (410, "")]), Err(EXPIRED));
        let short = r#"{"device_code":"private","user_code":"AB-CD","expires_in":1,"interval":5}"#;
        assert_eq!(exchange(vec![(200, short)]), Err(EXPIRED));
    }

    #[test]
    fn rejects_invalid_credentials_and_timing() {
        let bad = r#"{"device_code":"private","user_code":"AB-CD","expires_in":600,"interval":0}"#;
        assert_eq!(exchange(vec![(200, bad)]), Err(INVALID));
        assert_eq!(
            exchange(vec![(200, START), (200, r#"{"token":"bad secret"}"#)]),
            Err(INVALID)
        );
    }

    #[test]
    fn refuses_redirects_on_both_requests() {
        assert!(exchange(vec![(307, START)]).is_err());
        assert!(exchange(vec![(200, START), (307, "private")]).is_err());
    }
}
