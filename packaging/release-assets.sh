#!/usr/bin/env bash
# Verify and stage the four payloads and SHA256SUMS from the native release workflow.
set -euo pipefail
export LC_ALL=C

fail() {
    printf 'MailCollect release: %s\n' "$*" >&2
    exit 1
}

[[ $# == 2 ]] || fail 'Usage: bash packaging/release-assets.sh DOWNLOADED_ARTIFACTS NEW_OUTPUT_DIR'
[[ ${GITHUB_EVENT_NAME:-} == push && ${GITHUB_REF:-} == "refs/tags/${GITHUB_REF_NAME:-}" &&
   ${GITHUB_REF_NAME:-} =~ ^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ &&
   ${GITHUB_SHA:-} =~ ^[a-f0-9]{40}$ && ${GITHUB_RUN_ID:-} =~ ^[0-9]+$ &&
   $(git rev-parse HEAD) == "$GITHUB_SHA" ]] || fail 'Expected a release tag push and matching checkout'

artifacts=$(realpath -e -- "$1")
mkdir -- "$2"
release=$(realpath -e -- "$2")
version=${GITHUB_REF_NAME#v}

verify_installer() (
    os=$1 arch=$2 target=$3 filename=$4 container=$5
    cd "$artifacts/MailCollect-$os-$arch"
    sum=$(sha256sum -- "$filename")
    diff -u --strip-trailing-cr SHA256SUMS <(printf '%s\n' "$sum") || fail "$filename checksum mismatch"
    jq -e --slurpfile build BUILD-INFO.json \
        --arg sha "$GITHUB_SHA" --arg ref "$GITHUB_REF" --arg run "$GITHUB_RUN_ID" \
        --arg version "$version" --arg os "$os" --arg arch "$arch" --arg target "$target" \
        --arg name "$filename" --arg sha256 "${sum%% *}" --argjson bytes "$(wc -c < "$filename")" \
        --arg container "$container" '
        ($build | length) == 1 and .build == $build[0] and .build.githubSha == $sha and .build.version == $version and
        .build.target == $target and .build.host == $target and
        .runner.os == $os and .runner.arch == $arch and .runner.ref == $ref and
        .runner.runId == $run and .runner.event == "push" and
        .artifact == {name: $name, bytes: $bytes, sha256: $sha256} and
        .package.container == $container and
        .smoke.health == 200 and .smoke.unauthorizedProfile == 401 and .smoke.authorizedProfile == 200
    ' INSTALLER-RECEIPT.json >/dev/null || fail "$filename receipt does not match this release"
    suffix=
    if [[ $os == Windows ]]; then
        suffix=.exe
    fi
    expected_payload=$(jq -ers --arg suffix "$suffix" '
        if length == 1 then .[0].payload.files else error("expected one installer receipt") end |
        if type == "object" and keys == (["mailcollect", "mc-app", "mc-server"] | map(. + $suffix))
            and all(.[]; type == "string" and length == 64 and (test("[^a-f0-9]") | not))
        then to_entries[] | "\(.value)  \(.key)"
        else error("expected SHA-256 digests for the launcher, desktop, and server") end
    ' INSTALLER-RECEIPT.json | sort) || fail "$filename has an invalid payload receipt"
    sort PACKAGED-INPUTS.sha256 | diff -u --strip-trailing-cr - <(printf '%s\n' "$expected_payload") ||
        fail "$filename payload checksum mismatch"
    cp -- "$filename" "$release/"
)

linux_file="mailcollect_${version}_amd64.deb"
windows_file="mailcollect_${version}_x64-setup.exe"
macos_file="MailCollect_${version}_aarch64.dmg"
verify_installer Linux X64 x86_64-unknown-linux-gnu "$linux_file" 'Debian package'
verify_installer Windows X64 x86_64-pc-windows-msvc "$windows_file" 'NSIS PE'
verify_installer macOS ARM64 aarch64-apple-darwin "$macos_file" 'Apple Disk Image'

source_file=mailcollect-source.tar.gz
source_dir="$artifacts/MailCollect-source-$GITHUB_SHA"
(
    cd "$source_dir"
    diff -u SHA256SUMS <(sha256sum -- "$source_file") || fail 'Source checksum mismatch'
)
bash packaging/release-source.sh "$GITHUB_SHA" "$release/$source_file"
cmp -s -- "$source_dir/$source_file" "$release/$source_file" || fail 'Source archive differs from the tagged source tree'
(
    cd "$release"
    sha256sum -- "$linux_file" "$windows_file" "$macos_file" "$source_file" > SHA256SUMS
    sha256sum --strict --check SHA256SUMS
)
