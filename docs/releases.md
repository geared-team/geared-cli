# Geared CLI releases

[Version workflow](../.github/workflows/release-please.yml) · [Release workflow](../.github/workflows/release.yml)

Each push to `main` runs CI. The workflow uses the Release Please library to read conventional commits since the last version tag.

- Use `fix:` or `perf:` for a patch release.
- Use `feat:` for a minor release.
- Use `!` before the colon for a breaking change. This change increments the minor version before 1.0 and the major version after that.

Documentation and CI changes alone do not trigger a release. After CI passes, the workflow updates both Cargo files and pushes the version commit and tag together. If the release fails, run the Release workflow again on that tag.

The release workflow builds `aarch64-apple-darwin` and `x86_64-apple-darwin` on macOS, and `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl` with `cargo zigbuild` on a Linux runner of each CPU. It publishes the GitHub Release with these files:

- `geared-<target>`: the binary. `geared update` downloads it from the release. A Geared server serves it for its install script.
- `<target>.cdx.json` contains the CycloneDX 1.6 software bill of materials (SBOM) and the binary hash.
- `<target>.NOTICES.txt` contains the license notices for that target.
- `CLI-LICENSE` is a copy of `LICENSE`.
- `geared-<target>.tar.gz` contains the binary, `LICENSE`, a short README, the SBOM and the notices. Homebrew installs the SBOM and notices under `share/geared-cli`.
- `latest.json` keeps the full version and the `file` and `sha256` fields for each binary. Each target also has `sbom_sha256` and `notices_sha256`. The top-level `license_sha256` covers `CLI-LICENSE`.
- `checksums.txt` lists the SHA-256 hashes of these 18 files, including `latest.json`.
- `checksums.txt.sigstore.json` contains the Cosign signature and verification material.

The workflow verifies the signature before publication. The Homebrew tap verifies the signed checksums before it updates the formula.

A pull request that changes the build, or a manual run on a branch, builds the 4 targets and publishes nothing.

The inventory uses the locked Cargo graph for each target. It marks build dependencies and procedural macros as excluded from runtime scope. It does not inventory the Rust toolchain or the system libraries separately.

## Verify a release

The v0.6.1 release predates these signatures. Download all 20 release assets into an empty directory. Set `tag` to the exact release tag. Run these commands with Cosign 3 and GNU Coreutils in that directory.

```sh
: "${tag:?Set tag to a release with a signed inventory}"
cosign verify-blob --bundle checksums.txt.sigstore.json \
  --certificate-identity "https://github.com/geared-team/geared-cli/.github/workflows/release.yml@refs/tags/$tag" \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com checksums.txt &&
  sha256sum --strict -c checksums.txt
```

The built-in updater checks the binary hash in `latest.json`. It does not verify the Cosign signature.
