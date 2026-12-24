#!/usr/bin/env bash
# Copies the shared configuration of this repo to every OMS repo next to it, and writes their CI
# workflow with the repos that Cargo needs. Run it after you change a shared file or a dependency
# between repos.
#
# Usage: scripts/sync-repos.sh [--check]
# With --check it writes no shared file and fails if a repo differs. Cargo can still write Cargo.lock.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
source_repo="$PWD"
root="$(dirname "$source_repo")"

# For every repo, and for those with Rust code.
readonly SHARED_FILES=(.editorconfig .gitattributes)
readonly RUST_FILES=(clippy.toml rustfmt.toml taplo.toml)

check=false
case "${1:-}" in
    "") ;;
    --check) check=true ;;
    *) echo "usage: scripts/sync-repos.sh [--check]" >&2 && exit 2 ;;
esac

# Repos outside `$1` that Cargo reads to build and test it.
siblings() {
    local name
    name="$(basename "$1")"
    cargo metadata --format-version 1 --all-features --manifest-path "$1/Cargo.toml" |
        jq -r --arg root "$root/" --arg name "$name" '
            [.packages[] | select(.source == null) | .manifest_path | ltrimstr($root) | split("/")[0]]
            | unique - [$name] | join(" ")'
}

ci_workflow() {
    cat <<'YAML'
name: CI

on:
  push:
    branches: [main]
  pull_request:

permissions:
  contents: read

concurrency:
  group: ${{ github.workflow }}-${{ github.ref }}
  cancel-in-progress: ${{ github.event_name == 'pull_request' }}

jobs:
  rust:
    name: Rust
    uses: Oh-My-Soup/oms-next/.github/workflows/rust.yml@main
YAML
    if [[ -n "$1" ]]; then
        printf '    with:\n      siblings: %s\n' "$1"
    fi
}

changed=0
# Writes the text `$2` to the file `$1` if the content differs.
update() {
    local content="$2"
    if [[ -f "$1" && "$(<"$1")" == "$content" ]]; then
        return
    fi
    changed=1
    echo "${1#"$root"/}"
    if ! $check; then
        mkdir -p "$(dirname "$1")"
        printf '%s\n' "$content" >"$1"
    fi
}

for repo in "$root"/oms-*/; do
    repo="${repo%/}"
    [[ "$repo" != "$source_repo" ]] || continue
    for file in "${SHARED_FILES[@]}"; do
        update "$repo/$file" "$(<"$file")"
    done
    [[ -f "$repo/Cargo.toml" ]] || continue
    for file in "${RUST_FILES[@]}"; do
        update "$repo/$file" "$(<"$file")"
    done
    # Two repos add a target, so only the version is shared.
    channel="$(grep '^channel' rust-toolchain.toml)"
    toolchain="$(sed "s/^channel = .*/$channel/" "$repo/rust-toolchain.toml")"
    update "$repo/rust-toolchain.toml" "$toolchain"
    needed="$(siblings "$repo")"
    update "$repo/.github/workflows/ci.yml" "$(ci_workflow "$needed")"
done

if $check && ((changed)); then
    echo "error: these files differ, run scripts/sync-repos.sh" >&2
    exit 1
fi
