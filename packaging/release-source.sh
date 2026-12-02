#!/usr/bin/env bash
# Archive only the Rust release source and its build prerequisites from a pinned Git object.
set -euo pipefail
if [[ $# != 2 || ! $1 =~ ^[0-9a-f]{40}$ || $2 != *.tar.gz || -e $2 || -L $2 ]]; then
    printf '%s\n' 'Usage: bash packaging/release-source.sh TREE_OR_COMMIT NEW_OUTPUT.tar.gz' >&2
    exit 2
fi
root=$(git rev-parse --show-toplevel)
source_paths=(
    .github AGENT.md Cargo.toml Cargo.lock LICENSE README.md README-CN.md deny.toml rust-toolchain.toml
    crates docs packaging vendor scripts/fixtures/rust-smoke-e2e.mjs scripts/fixtures/rust-smoke-mail.mjs
    scripts/rust-smoke.sh scripts/ui-evidence.sh
)
(set -o noclobber; git -C "$root" --no-replace-objects archive --format=tar --prefix=mailcollect-source/ "$1" -- "${source_paths[@]}" | gzip -n > "$2")
