"""Generate a CycloneDX 1.6 inventory and notices for one Geared CLI binary."""

import argparse
import hashlib
import json
import re
import subprocess
from pathlib import Path
from urllib.parse import quote

ROOT = Path(__file__).resolve().parents[1]
TARGETS = (
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
    "aarch64-unknown-linux-musl",
    "x86_64-unknown-linux-musl",
)

# Review complete expressions so a new AND obligation cannot pass unnoticed.
APPROVED = {
    "0BSD OR MIT OR Apache-2.0",
    "Apache-2.0",
    "Apache-2.0 OR ISC OR MIT",
    "Apache-2.0 OR MIT",
    "BSD-3-Clause",
    "CC0-1.0 OR MIT-0 OR Apache-2.0",
    "CDLA-Permissive-2.0",
    "ISC",
    "ISC AND (Apache-2.0 OR ISC)",
    (
        "ISC AND (Apache-2.0 OR ISC) AND Apache-2.0 AND MIT AND BSD-3-Clause "
        "AND (Apache-2.0 OR ISC OR MIT) AND (Apache-2.0 OR ISC OR MIT-0)"
    ),
    "MIT",
    "MIT OR Apache-2.0",
    "(MIT OR Apache-2.0) AND Unicode-3.0",
    "MIT OR Zlib OR Apache-2.0",
    "Unlicense OR MIT",
    "Zlib",
}
LICENSE_FILE = re.compile(
    r"^(licen[cs]e|unlicense|copying|copyright|notice|third[-_]party[-_]notices)([._-]|$)",
    re.IGNORECASE,
)


def cargo(*args):
    return subprocess.check_output(["cargo", *args], cwd=ROOT, text=True)


def tree(target, edges):
    output = cargo(
        "tree",
        "--locked",
        "--target",
        target,
        "--edges",
        edges,
        "--prefix",
        "none",
        "--format",
        "{p}",
    )
    return {
        (name, version.removeprefix("v"))
        for name, version, *_ in (line.split() for line in output.splitlines())
    }


def license_expression(expression):
    if expression == "MIT/Apache-2.0":
        expression = "MIT OR Apache-2.0"
    if expression not in APPROVED:
        raise ValueError(f"Unreviewed license expression: {expression!r}")
    return expression


def license_texts(directory):
    files = sorted(
        path for path in directory.rglob("*") if LICENSE_FILE.match(path.name) and path.is_file()
    )
    if not any(
        path.parent == directory and path.name.lower().startswith(("licen", "copying", "unlicense"))
        for path in files
    ):
        raise ValueError("Missing crate license file")
    texts = {}
    for path in files:
        text = path.read_text(encoding="utf-8")
        if not text.strip():
            raise ValueError(f"Empty notice file: {path.name}")
        texts.setdefault(text, []).append(path.relative_to(directory).as_posix())
    return "\n".join(f"{', '.join(names)}\n{text}" for text, names in texts.items())


def inventory(target):
    metadata = json.loads(
        cargo("metadata", "--locked", "--format-version", "1", "--filter-platform", target)
    )
    root = metadata["resolve"]["root"]
    selected = tree(target, "normal,build")
    runtime = tree(target, "normal,no-proc-macro")
    packages = {}
    for package in metadata["packages"]:
        key = (package["name"], package["version"])
        if key in selected:
            if key in packages:
                raise ValueError(f"Ambiguous Cargo sources for {key}")
            packages[key] = package
    if selected != packages.keys() or not runtime <= selected:
        raise ValueError("Cargo metadata and target dependency trees disagree")

    components = []
    notices = [
        f"Geared CLI licenses and third-party notices for {target}",
        (ROOT / "LICENSE").read_text(encoding="utf-8"),
    ]
    application = None
    for (name, version), package in sorted(packages.items()):
        try:
            expression = license_expression(package["license"])
            component = {"name": name, "version": version, "licenses": [{"expression": expression}]}
            if package["id"] == root:
                application = {
                    **component,
                    "type": "application",
                    "properties": [{"name": "geared:target", "value": target}],
                }
                continue
            texts = license_texts(Path(package["manifest_path"]).parent)
        except ValueError as error:
            raise ValueError(f"{name} {version}: {error}") from error

        scope = "required" if (name, version) in runtime else "excluded"
        components.append(
            {
                **component,
                "type": "library",
                "scope": scope,
                "purl": f"pkg:cargo/{name}@{quote(version)}",
            }
        )
        notices.append(f"{name} {version} ({expression})\n\n{texts}")

    if not application or not components:
        raise ValueError("Missing application or dependencies")
    return application, components, notices


def generate(target, binary, output):
    digest = hashlib.sha256(binary.read_bytes()).hexdigest()
    application, components, notices = inventory(target)
    application["hashes"] = [{"alg": "SHA-256", "content": digest}]
    bom = {
        "bomFormat": "CycloneDX",
        "specVersion": "1.6",
        "version": 1,
        "metadata": {"component": application},
        "components": components,
    }
    output.mkdir(parents=True, exist_ok=True)
    (output / f"{target}.cdx.json").write_text(json.dumps(bom, indent=2) + "\n", encoding="utf-8")
    (output / f"{target}.NOTICES.txt").write_text("\n\n".join(notices) + "\n", encoding="utf-8")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("target", choices=TARGETS)
    parser.add_argument("binary", type=Path)
    parser.add_argument("output_dir", type=Path)
    args = parser.parse_args()
    try:
        generate(args.target, args.binary, args.output_dir)
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        parser.error(str(error))
