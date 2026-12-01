//! Sets `GEARED_VERSION` to the Cargo version and the git commit, as
//! `0.1.0+1a2b3c4d5e6f`. CI gives the commit in `GEARED_COMMIT`. A local
//! build asks git.

use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=GEARED_COMMIT");
    println!("cargo:rerun-if-changed=src");
    let commit = std::env::var("GEARED_COMMIT")
        .ok()
        .filter(|c| !c.is_empty())
        .or_else(|| {
            let out = Command::new("git")
                .args(["rev-parse", "--short=12", "HEAD"])
                .output()
                .ok()?;
            out.status
                .success()
                .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
        })
        .unwrap_or_else(|| "unknown".into());
    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_default();
    println!("cargo:rustc-env=GEARED_VERSION={version}+{commit}");
}
