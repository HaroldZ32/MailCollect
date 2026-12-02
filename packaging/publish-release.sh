#!/usr/bin/env bash
# Publish the verified assets through a resumable draft on the canonical repository.
set -euo pipefail

fail() {
    printf 'MailCollect release: %s\n' "$*" >&2
    exit 1
}

repo=HaroldZ32/MailCollect
[[ $# == 1 ]] || fail 'Usage: bash packaging/publish-release.sh VERIFIED_ASSETS'
[[ ${GITHUB_REPOSITORY:-} == "$repo" && ${GITHUB_EVENT_NAME:-} == push &&
   ${GITHUB_REF_NAME:-} =~ ^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ &&
   ${GITHUB_REF:-} == "refs/tags/$GITHUB_REF_NAME" && ${GITHUB_SHA:-} =~ ^[a-f0-9]{40}$ ]] ||
    fail 'Expected a canonical version-tag push'
jq -e --arg ref "$GITHUB_REF" '.ref == $ref and .created == true and .deleted == false and .forced == false' \
    "$GITHUB_EVENT_PATH" >/dev/null || fail 'Expected a newly created tag'

releases="repos/$repo/releases"
marker="<!-- mailcollect-release $GITHUB_REF_NAME $GITHUB_SHA -->"
version=${GITHUB_REF_NAME#v}
files=("mailcollect_${version}_amd64.deb" "mailcollect_${version}_x64-setup.exe"
       "MailCollect_${version}_aarch64.dmg" mailcollect-source.tar.gz SHA256SUMS)
cd -- "$1"
for file in "${files[@]}"; do
    [[ -f $file && -s $file ]] || fail "Missing verified asset $file"
done

check_tag() {
    local remote_sha
    remote_sha=$(git ls-remote --exit-code "https://github.com/$repo.git" "$GITHUB_REF" "$GITHUB_REF^{}" |
        awk -v ref="$GITHUB_REF" '$2 == ref {tag=$1} $2 == ref "^{}" {commit=$1} END {if (tag) print commit ? commit : tag}') ||
        fail "Could not resolve remote tag $GITHUB_REF_NAME"
    [[ $remote_sha == "$GITHUB_SHA" ]] || fail "Release tag no longer points to $GITHUB_SHA"
}

owned_draft() {
    jq -e --arg tag "$GITHUB_REF_NAME" --arg sha "$GITHUB_SHA" --arg marker "$marker" '
        .draft == true and .prerelease == false and .tag_name == $tag and .target_commitish == $sha and
        ((.body // "") | split("\n") | index($marker) != null)
    ' >/dev/null <<< "$1" || fail 'Found a draft without this tag and commit ownership marker'
}

inspect_assets() {
    local asset_list file asset asset_id bytes digest remote_digest matched=0
    asset_list=$(gh api --paginate --slurp "$releases/$release_id/assets?per_page=100" | jq -ec 'add // []')
    missing=() starters=()
    for file in "${files[@]}"; do
        asset=$(jq -c --arg name "$file" 'map(select(.name == $name)) |
            if length > 1 then error("duplicate release asset: " + $name) else .[0] end' <<< "$asset_list")
        if [[ $asset == null ]]; then
            missing+=("$file")
            continue
        fi
        ((matched+=1))
        asset_id=$(jq -er '.id | select(type == "number" and . > 0 and floor == .)' <<< "$asset")
        if [[ $1 == draft ]] && jq -e '.state == "starter" and .size == 0' >/dev/null <<< "$asset"; then
            starters+=("$asset_id")
            missing+=("$file")
            continue
        fi
        bytes=$(wc -c < "$file")
        jq -e --argjson bytes "$bytes" '.state == "uploaded" and .size == $bytes' >/dev/null <<< "$asset" ||
            fail "Release asset $file has a conflicting state or size"
        digest=$(sha256sum -- "$file")
        remote_digest=$(jq -r '.digest' <<< "$asset")
        if [[ $remote_digest == null ]]; then
            remote_digest=$(gh api -H 'Accept: application/octet-stream' "$releases/assets/$asset_id" | sha256sum)
            remote_digest="sha256:${remote_digest%% *}"
        fi
        [[ $remote_digest == "sha256:${digest%% *}" ]] || fail "Release asset $file has a conflicting SHA-256"
    done
    (( matched == $(jq 'length' <<< "$asset_list") )) ||
        fail 'Release has unexpected assets'
}

verify_published() {
    local current
    current=$(gh api "$releases/$release_id")
    jq -e --arg tag "$GITHUB_REF_NAME" '.draft == false and .prerelease == false and .tag_name == $tag' \
        >/dev/null <<< "$current" || fail 'Expected a published release for this tag'
    inspect_assets published
    (( ${#missing[@]} == 0 )) || fail 'Published release is missing verified assets'
    check_tag
}

check_tag
release=$(gh api --paginate --slurp "$releases?per_page=100" | jq -c --arg tag "$GITHUB_REF_NAME" '
    (add // []) | map(select(.tag_name == $tag)) | (map(select(.draft == false)) // []) as $published |
    (if ($published | length) > 0 then $published else . end) |
    if length > 1 then error("multiple releases for " + $tag) else .[0] end
')
if [[ $release == null ]]; then
    release=$(gh api --method POST "$releases" -f "tag_name=$GITHUB_REF_NAME" -f "target_commitish=$GITHUB_SHA" \
        -f "name=MailCollect $GITHUB_REF_NAME" -f "body=$marker" -F draft=true -F generate_release_notes=true)
fi
release_id=$(jq -er '.id | select(type == "number" and . > 0 and floor == .)' <<< "$release")
if jq -e '.draft == false' >/dev/null <<< "$release"; then
    verify_published
    printf 'MailCollect release %s already matches the verified assets.\n' "$GITHUB_REF_NAME"
    exit 0
fi

current=$(gh api "$releases/$release_id")
owned_draft "$current"
inspect_assets draft
# GitHub can leave an empty starter after a failed upload. Remove it only from our draft.
for asset_id in "${starters[@]}"; do
    gh api --method DELETE "$releases/assets/$asset_id"
done
for file in "${missing[@]}"; do
    printf 'Authorization: Bearer %s\n' "$GH_TOKEN" |
        curl --silent --show-error --fail --header @- --header 'Content-Type: application/octet-stream' \
            --data-binary "@$file" "https://uploads.github.com/$releases/$release_id/assets?name=$file" >/dev/null
done
inspect_assets draft
(( ${#missing[@]} == 0 )) || fail 'Draft is missing verified assets'
current=$(gh api "$releases/$release_id")
owned_draft "$current"
check_tag
gh api --method PATCH "$releases/$release_id" -f "target_commitish=$GITHUB_SHA" -F draft=false >/dev/null
verify_published
printf 'Published MailCollect %s for %s.\n' "$GITHUB_REF_NAME" "$GITHUB_SHA"
