#!/usr/bin/env bash
set -euo pipefail
repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"
method="$repo/evidence/m3/perf-baseline"

case "${1:-}" in
  compare)
    shift
    export PYTHONDONTWRITEBYTECODE=1
    exec python3 "$method/perf_compare.py" "$@"
    ;;
  measure)
    shift
    if (( $# < 3 || $# > 4 )); then
      printf '%s\n' 'Usage: scripts/perf-rust.sh measure MC_APP MC_SERVER NEW_OUTPUT [M2_BASELINE_JSON]' >&2
      exit 2
    fi
    for tool in Xvfb xvfb-run xauth xwininfo python3 tesseract; do
      command -v "$tool" >/dev/null || { printf 'Missing executable %s\n' "$tool" >&2; exit 1; }
    done
    unset DISPLAY XAUTHORITY WAYLAND_DISPLAY DBUS_SESSION_BUS_ADDRESS
    export PYTHONDONTWRITEBYTECODE=1
    exec xvfb-run -a -s '-screen 0 1600x1000x24 -nolisten tcp' python3 "$method/measure.py" "$@"
    ;;
  security)
    shift
    if (( $# != 1 )); then
      printf '%s\n' 'Usage: scripts/perf-rust.sh security NEW_OUTPUT' >&2
      exit 2
    fi
    out="$(realpath -m -- "$1")"
    mkdir -- "$out"
    cd "$repo"
    results=0
    if bash "$method/security-gate.sh" "$out"; then :; else results=1; fi
    if cargo deny check licenses advisories >"$out/cargo-deny.log" 2>&1; then
      printf '%s\n' 'cargo deny licenses/advisories: pass'
    else
      printf 'cargo deny licenses/advisories: failed; see %s\n' "$out/cargo-deny.log" >&2
      results=1
    fi
    exit "$results"
    ;;
  *)
    printf '%s\n' 'Usage: scripts/perf-rust.sh {measure|compare|security} …' >&2
    exit 2
    ;;
esac
