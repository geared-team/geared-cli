//! `geared update`: replaces the binary with the client that the Geared
//! server serves, after it checks the SHA-256.

use serde_json::Value;
use std::io::Read;
use std::path::Path;
use std::time::Duration;

/// The version of this binary: the Cargo version and the git commit.
pub const VERSION: &str = env!("GEARED_VERSION");

/// The largest client that `update` downloads.
const MAX_BYTES: u64 = 64 * 1024 * 1024;

/// The build target of this OS and CPU, as in `latest.json` of the server.
/// The Linux builds are static (musl), so they run on every distribution.
pub fn target() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Some("aarch64-apple-darwin"),
        ("macos", "x86_64") => Some("x86_64-apple-darwin"),
        ("linux", "aarch64") => Some("aarch64-unknown-linux-musl"),
        ("linux", "x86_64") => Some("x86_64-unknown-linux-musl"),
        _ => None,
    }
}

#[derive(Debug, PartialEq)]
pub enum Updated {
    /// The server has the same version.
    Current(String),
    /// The binary changed from the first version to the second.
    Replaced(String, String),
}

/// Reads `<server>/client/latest.json`. When its version differs from
/// `version`, downloads the file for `target`, checks its SHA-256, and
/// renames it over `exe`. The binary does not change when a step fails.
pub fn update(server: &str, exe: &Path, version: &str, target: &str) -> Result<Updated, String> {
    let server = server.trim_end_matches('/');
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout(Duration::from_secs(300))
        .build();
    let url = format!("{server}/client/latest.json");
    let text = agent
        .get(&url)
        .call()
        .map_err(|e| format!("cannot read {url}: {e}"))?
        .into_string()
        .map_err(|e| format!("cannot read {url}: {e}"))?;
    let latest: Value =
        serde_json::from_str(&text).map_err(|e| format!("{url} is not JSON: {e}"))?;
    let new = latest["version"]
        .as_str()
        .ok_or_else(|| format!("{url} has no version"))?;
    if new == version {
        return Ok(Updated::Current(version.into()));
    }
    let entry = &latest["targets"][target];
    let (Some(file), Some(sha256)) = (entry["file"].as_str(), entry["sha256"].as_str()) else {
        return Err(format!("the server has no client for {target}"));
    };

    let url = format!("{server}/client/{file}");
    let mut bytes = vec![];
    agent
        .get(&url)
        .call()
        .map_err(|e| format!("cannot download {url}: {e}"))?
        .into_reader()
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("cannot download {url}: {e}"))?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(format!("{url} is larger than {MAX_BYTES} bytes"));
    }
    let got = hex(ring::digest::digest(&ring::digest::SHA256, &bytes).as_ref());
    if !got.eq_ignore_ascii_case(sha256) {
        return Err(format!(
            "the SHA-256 of {file} is {got}, not {sha256}. The binary did not change."
        ));
    }

    // Replace the file itself, also when `exe` is a symlink to it.
    let exe =
        std::fs::canonicalize(exe).map_err(|e| format!("cannot find {}: {e}", exe.display()))?;
    crate::install::write_atomic(&exe, &bytes, Some(0o755))
        .map_err(|e| format!("cannot replace {}: {e}", exe.display()))?;
    Ok(Updated::Replaced(version.into(), new.into()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
