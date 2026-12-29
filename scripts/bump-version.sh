#!/bin/sh
# Set the release version everywhere it is written down.
#   scripts/bump-version.sh 0.6.2
# The Rust workspace version (Cargo.toml) is the source: dl, dl-nmhost and
# the daemon report it, and the GUI's tauri.conf.json has no version of its
# own (Tauri falls back to gui/src-tauri/Cargo.toml). The extension manifest
# and the GUI crate (a separate workspace) cannot inherit it, so they are
# rewritten here; `cargo test -p dl-nmhost --test versions` and the
# extension's `node --test` fail if any of them drift.
set -eu
v="${1:?usage: $0 X.Y.Z}"
echo "$v" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$' || { echo "not a version: $v" >&2; exit 1; }
root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"
# first `version = ` line in each file is the package / workspace version
for f in Cargo.toml gui/src-tauri/Cargo.toml; do
  awk -v v="$v" '!done && /^version = "/ { print "version = \"" v "\""; done=1; next } { print }' "$f" > "$f.tmp" && mv "$f.tmp" "$f"
done
sed -E -i.bak 's/^(  "version": )"[^"]*"/\1"'"$v"'"/' extension/manifest.json && rm -f extension/manifest.json.bak
cargo update --workspace >/dev/null 2>&1 || true
grep -n "\"version\"\|^version" Cargo.toml gui/src-tauri/Cargo.toml extension/manifest.json
