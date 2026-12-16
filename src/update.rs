//! `geared update`: replaces the binary with the client of the newest
//! GitHub release, after it checks the SHA-256.

use serde_json::Value;
use std::cmp::Ordering;
use std::io::Read;
use std::path::Path;
use std::time::Duration;

/// The version of this binary: the Cargo version and the git commit.
pub const VERSION: &str = env!("GEARED_VERSION");

/// The largest client that `update` downloads.
const MAX_BYTES: u64 = 64 * 1024 * 1024;

/// The GitHub releases of the client. Each release has `latest.json` and
/// the binary `geared-<target>` of each target, under the tag `v<release>`.
pub const RELEASES: &str = "https://github.com/geared-team/geared-cli/releases";

/// The release of a version `MAJOR.MINOR.PATCH+commit`, without the commit.
fn release(version: &str) -> Option<(u64, u64, u64)> {
    let mut parts = core(version).split('.').map(|p| p.parse().ok());
    let release = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(release)
}

/// The version without the commit: `0.2.0` for `0.2.0+1a2b3c4d5e6f`.
fn core(version: &str) -> &str {
    version.split('+').next().unwrap_or(version)
}

/// The build target of this OS and CPU, as in `latest.json`.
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
    /// The newest release is the release of this binary.
    Current(String),
    /// The binary changed from the first version to the second.
    Replaced(String, String),
}

/// Reads `<releases>/latest/download/latest.json`. When its release is newer
/// than the release of `version`, downloads `geared-<target>` from the tag
/// of that release, checks the SHA-256 and renames the file over `exe`. An
/// older release is an error. The binary does not change when a step fails.
pub fn update(releases: &str, exe: &Path, version: &str, target: &str) -> Result<Updated, String> {
    let releases = releases.trim_end_matches('/');
    let agent = crate::agent(Duration::from_secs(10), Duration::from_secs(300));
    let url = format!("{releases}/latest/download/latest.json");
    let text = agent
        .get(&url)
        .call()
        .map_err(|e| format!("cannot read {url}: {e}"))?
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("cannot read {url}: {e}"))?;
    let latest: Value =
        serde_json::from_str(&text).map_err(|e| format!("{url} is not JSON: {e}"))?;
    let new = latest["version"]
        .as_str()
        .ok_or_else(|| format!("{url} has no version"))?;
    let (Some(have), Some(got)) = (release(version), release(new)) else {
        return Err(format!("cannot compare the versions {version} and {new}"));
    };
    match got.cmp(&have) {
        Ordering::Equal => return Ok(Updated::Current(version.into())),
        Ordering::Less => {
            return Err(format!(
                "the newest release is {new}, which is older than {version}. The binary did not change."
            ))
        }
        Ordering::Greater => {}
    }
    let Some(sha256) = latest["targets"][target]["sha256"].as_str() else {
        return Err(format!("the release {new} has no client for {target}"));
    };
    let file = format!("geared-{target}");

    let url = format!("{releases}/download/v{}/{file}", core(new));
    let mut bytes = vec![];
    agent
        .get(&url)
        .call()
        .map_err(|e| format!("cannot download {url}: {e}"))?
        .into_body()
        .into_reader()
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("cannot download {url}: {e}"))?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(format!("{url} is larger than {MAX_BYTES} bytes"));
    }
    let got = hex(aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, &bytes).as_ref());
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

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
