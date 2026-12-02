#!/usr/bin/env bash
set -euo pipefail
out=${1:?Provide a new evidence directory}
status=0

run() {
  local name=$1
  shift
  local result=0
  "$@" >"$out/$name.log" 2>&1 || result=$?
  printf '%s\t%s\n' "$name" "$result" >>"$out/checks.tsv"
  if (( result != 0 )); then status=1; fi
}

focused() {
  local name=$1 crate=$2 test_filter=$3
  shift 3
  run "$name" cargo test --locked -p "$crate" "$@" "$test_filter" -- --test-threads=2
  if ! grep -Eq 'test result: ok\. [1-9][0-9]* passed' "$out/$name.log"; then
    printf '%s\t%s\n' "$name matched no passing tests" 1 >>"$out/checks.tsv"
    status=1
  fi
}

printf 'check\texit\n' >"$out/checks.tsv"
if [[ -x "${MC_SECURITY_SERVER:-}" ]]; then
  run baseline-and-m3-http python3 "$(dirname "${BASH_SOURCE[0]}")/security-http.py" \
    "$MC_SECURITY_SERVER" "$out/security-http.json" --m3
else
  printf '%s\t%s\n' 'MC_SECURITY_SERVER candidate executable missing' 1 >>"$out/checks.tsv"
  status=1
fi
focused local-secrets mc-store crypto::tests
focused auth-token mc-server auth::tests
focused account-secret mc-server crud_happy_path_never_returns_the_secret
focused redacted-sse mc-server offline_detail_returns_cached_text_and_publishes_a_sanitized_sse_error --test message_fallback_sse
focused html-sanitizer mc-mail mime::sanitize::tests
focused html-http mc-server detail_sanitizes_html_and_download_checks_attachment_ownership --test contract

if [[ -x "${MC_SECURITY_SERVER:-}" && -x "${MC_SECURITY_APP:-}" &&
      -x "${MC_SECURITY_EXTENSION_PROBE:-}" && -x "${MC_SECURITY_CRYPTO_PROBE:-}" ]]; then
  run extension-http "$MC_SECURITY_EXTENSION_PROBE" "$MC_SECURITY_APP" "$MC_SECURITY_SERVER" "$out"
  run crypto-http "$MC_SECURITY_CRYPTO_PROBE" "$MC_SECURITY_APP" "$MC_SECURITY_SERVER" "$out"
else
  printf '%s\t%s\n' 'M3 extension and crypto executable probes missing' 1 >>"$out/checks.tsv"
  status=1
fi
exit "$status"
