#!/usr/bin/env bash
# Run from the downloaded artifact directory on the Linux packaging runner.
set -euo pipefail

targets=(aarch64-apple-darwin x86_64-apple-darwin x86_64-unknown-linux-musl aarch64-unknown-linux-musl)
sha() {
  sha256sum "$1" | cut -d ' ' -f 1
}

chmod 755 geared-x86_64-unknown-linux-musl
full="$(./geared-x86_64-unknown-linux-musl version)"
if [[ "$full" != "$VERSION+${GITHUB_SHA::12}" ]]; then
  echo "The client version $full is not $VERSION+${GITHUB_SHA::12}." >&2
  exit 1
fi

stage="$(mktemp -d)"
trap 'rm -r "$stage"' EXIT
printf '# geared %s\n\nThe Geared client. Run: geared install --server https://geared.example.com --token-stdin < /path/to/token\nSource and documentation: https://github.com/%s\n' \
  "$VERSION" "$GITHUB_REPOSITORY" > "$stage/README.md"
cp ../LICENSE CLI-LICENSE
cp CLI-LICENSE "$stage/LICENSE"
jq -n --arg v "$full" --arg license "$(sha CLI-LICENSE)" \
  '{version: $v, license_sha256: $license, targets: {}}' > latest.json

assets=(CLI-LICENSE latest.json)
for target in "${targets[@]}"; do
  file="geared-$target"
  sbom="$target.cdx.json"
  notices="$target.NOTICES.txt"
  sum="$(sha "$file")"
  test -s "$notices"
  jq -e --arg sha "$sum" --arg target "$target" '
    .bomFormat == "CycloneDX" and .specVersion == "1.6" and
    any(.metadata.component.properties[]; .name == "geared:target" and .value == $target) and
    any(.metadata.component.hashes[]; .alg == "SHA-256" and .content == $sha)
  ' "$sbom" >/dev/null
  jq --arg t "$target" --arg f "$file" --arg s "$sum" \
    --arg bom "$(sha "$sbom")" --arg notices "$(sha "$notices")" \
    '.targets[$t] = {file: $f, sha256: $s, sbom_sha256: $bom, notices_sha256: $notices}' \
    latest.json > latest.tmp
  mv latest.tmp latest.json

  install -m 755 "$file" "$stage/geared"
  tar -czf "$file.tar.gz" -C "$stage" geared LICENSE README.md -C "$PWD" "$sbom" "$notices"
  assets+=("$file" "$file.tar.gz" "$sbom" "$notices")
done

sha256sum "${assets[@]}" > checksums.txt
[[ $(wc -l < checksums.txt) -eq 18 ]]
sha256sum -c checksums.txt
