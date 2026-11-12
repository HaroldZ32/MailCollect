#!/usr/bin/env bash
# Boots the real mc-server binary on an ephemeral port with a throwaway data
# directory and asserts that GET /api/health answers a JSON ok payload.
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

cargo build -p mc-server --locked --quiet

tmp_dir="$(mktemp -d)"
addr_file="$tmp_dir/addr"
pid=""
cleanup() {
  if [ -n "${pid}" ] && kill -0 "$pid" 2>/dev/null; then
    kill "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  fi
  rm -rf "$tmp_dir"
}
trap cleanup EXIT

MC_BIND=127.0.0.1:0 MC_DATA_DIR="$tmp_dir/data" MC_ADDR_FILE="$addr_file" \
  target/debug/mc-server >"$tmp_dir/server.log" 2>&1 &
pid=$!

for _ in $(seq 1 100); do
  [ -s "$addr_file" ] && break
  if ! kill -0 "$pid" 2>/dev/null; then
    echo "rust-smoke: server exited before reporting an address" >&2
    cat "$tmp_dir/server.log" >&2
    exit 1
  fi
  sleep 0.05
done
if [ ! -s "$addr_file" ]; then
  echo "rust-smoke: server did not report an address" >&2
  cat "$tmp_dir/server.log" >&2
  exit 1
fi

address="$(cat "$addr_file")"
body=""
for _ in $(seq 1 50); do
  if body="$(curl -fsS --max-time 2 "http://$address/api/health" 2>/dev/null)"; then
    break
  fi
  sleep 0.1
done
if [ -z "$body" ]; then
  echo "rust-smoke: /api/health did not answer on $address" >&2
  cat "$tmp_dir/server.log" >&2
  exit 1
fi

echo "rust-smoke: GET /api/health -> $body"
case "$body" in
  *'"status":"ok"'*) ;;
  *)
    echo "rust-smoke: unexpected health payload: $body" >&2
    exit 1
    ;;
esac
echo "rust-smoke: ok ($address)"
