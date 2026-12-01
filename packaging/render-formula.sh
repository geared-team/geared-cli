#!/bin/sh
# Writes the Homebrew formula for VERSION to stdout. The SHA-256 of each
# archive comes from CHECKSUMS, in the format of sha256sum.
# Usage: packaging/render-formula.sh 0.2.0 checksums.txt
set -eu

version="$1"
checksums="$2"
script="s/@VERSION@/$version/"
for target in aarch64-apple-darwin x86_64-apple-darwin aarch64-unknown-linux-musl x86_64-unknown-linux-musl; do
  sum="$(awk -v f="geared-$target.tar.gz" '$2 == f { print $1 }' "$checksums")"
  if [ -z "$sum" ]; then
    echo "render-formula: $checksums has no geared-$target.tar.gz" >&2
    exit 1
  fi
  script="$script;s/@SHA256_$target@/$sum/"
done
sed "$script" "$(dirname "$0")/geared-cli.rb.tmpl"
