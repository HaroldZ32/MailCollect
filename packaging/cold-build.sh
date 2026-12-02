#!/usr/bin/env bash
# Execute in a Linux build environment with the pinned official Rust toolchain installed.
set -euo pipefail

if [[ $# != 3 ]]; then
    printf 'Usage: bash packaging/cold-build.sh SOURCE_DIR NEW_OUTPUT_DIR OFFICIAL_TOOLCHAIN_BIN\n' >&2
    exit 2
fi
[[ $(id -u) != 0 && $(uname -s) == Linux ]]
if ! command -v pkg-config >/dev/null || ! pkg-config --exists fontconfig freetype2; then
    printf '%s\n' 'Install pkg-config, libfontconfig1-dev (or libfontconfig-dev), and libfreetype-dev before the cold build.' >&2
    exit 2
fi
source=$(realpath -e -- "$1")
output=$(realpath -ms -- "$2")
toolchain=$(realpath -e -- "$3")
[[ ! -e "$output" && -x "$toolchain/cargo" && -x "$toolchain/rustc" ]]
[[ $("$toolchain/rustc" --version) == 'rustc 1.99.0 '* ]]
mkdir -- "$output"
mkdir -- "$output"/{cargo-home,target,data}
cd "$source"
sha256sum --quiet -c SOURCE.sha256
uname -sm
"$toolchain/cargo" --version
"$toolchain/rustc" -Vv
printf 'UID %s; fresh Cargo home, target and data directories\n' "$(id -u)"
env -i PATH="$toolchain:/usr/bin:/bin" LC_ALL=C TZ=UTC CARGO_HOME="$output/cargo-home" \
    CARGO_TARGET_DIR="$output/target" CARGO_BUILD_BUILD_DIR="$output/target" CARGO_BUILD_JOBS=3 \
    CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0 cargo build --workspace --locked
sha256sum --quiet -c SOURCE.sha256
for binary in mc-app mc-server; do
    [[ -x "$output/target/debug/$binary" ]]
    sha256sum -- "$output/target/debug/$binary"
done
env -i PATH=/usr/bin:/bin LC_ALL=C TZ=UTC MC_BIND=127.0.0.1:0 MC_DATA_DIR="$output/data" \
    MC_ADDR_FILE="$output/addr" "$output/target/debug/mc-server" > "$output/server.log" 2>&1 &
pid=$!
trap 'kill "$pid" 2>/dev/null || true; wait "$pid" 2>/dev/null || true' EXIT
for ((attempt=0; attempt<100; attempt++)); do
    [[ ! -s "$output/addr" ]] || break
    kill -0 "$pid"
    sleep .1
done
[[ -s "$output/addr" ]]
address=$(<"$output/addr")
[[ "$address" =~ ^127\.0\.0\.1:[0-9]+$ ]]
status=$(curl --noproxy '*' -fsS --max-time 5 --output "$output/health.json" --write-out '%{http_code}' "http://$address/api/health")
[[ "$status" == 200 ]]
grep -Eq '"ok"[[:space:]]*:[[:space:]]*true' "$output/health.json"
grep -Eq '"accountCount"[[:space:]]*:[[:space:]]*0([,}]|$)' "$output/health.json"
kill "$pid"
wait "$pid"
trap - EXIT
printf 'Cold build passed; HTTP %s; temporary instance stopped.\n' "$status"
