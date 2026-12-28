"""Check the CLI source and every locked package before publication."""

import json
import subprocess
import tomllib
from pathlib import Path

root = Path(__file__).resolve().parents[1]
with (root / "Cargo.lock").open("rb") as lock:
    expected = {(p["name"], p["version"]) for p in tomllib.load(lock)["package"]}

report = subprocess.check_output(
    [
        "trivy",
        "fs",
        "--scanners",
        "vuln,secret",
        "--format",
        "json",
        "--list-all-pkgs",
        "--disable-telemetry",
        "--skip-version-check",
        ".",
    ],
    cwd=root,
)
results = json.loads(report)["Results"]
scanned = {
    (p.get("Name"), p.get("Version"))
    for result in results
    if result["Target"] == "Cargo.lock" and result["Type"] == "cargo"
    for p in result["Packages"]
}
if not scanned or scanned != expected:
    raise SystemExit("Trivy did not report the exact package set in Cargo.lock.")

print(f"Trivy checked {len(scanned)} locked packages.")
failed = False
for result in results:
    for issue in result.get("Vulnerabilities", []):
        severity = issue["Severity"]
        print(
            f"{severity} {issue['VulnerabilityID']} {issue['PkgName']} {issue['InstalledVersion']}"
        )
        if severity in {"HIGH", "CRITICAL"}:
            failed = True
    for secret in result.get("Secrets", []):
        print(f"Secret rule {secret['RuleID']} at {result['Target']}:{secret['StartLine']}")
        failed = True

if failed:
    raise SystemExit("Trivy found a secret or a vulnerability with HIGH or CRITICAL severity.")
