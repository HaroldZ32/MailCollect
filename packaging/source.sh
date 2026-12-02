#!/usr/bin/env bash
# Pack the stated Git tree using the reviewed manifest, without reading worktree product files.
set -euo pipefail

if [[ $# != 4 ]]; then
    printf 'Usage: bash packaging/source.sh TREE INPUTS.sha256 MANIFEST_SHA256 OUTPUT.tar.gz\n' >&2
    exit 2
fi
export GIT_LITERAL_PATHSPECS=1

tree=$1
manifest=$(realpath -e -- "$2")
expected=$3
output=$(realpath -ms -- "$4")
repo=$(git rev-parse --show-toplevel)
[[ "$tree" =~ ^[0-9a-f]{40}$ && "$expected" =~ ^[0-9a-f]{64}$ ]]
[[ $(git -C "$repo" cat-file -t "$tree") == tree ]]
[[ "$output" == *.tar.gz && ! -e "$output" && ! -L "$output" && ! -e "$output.sha256" && ! -L "$output.sha256" ]]
[[ $(sha256sum -- "$manifest" | cut -d ' ' -f 1) == "$expected" ]]

paths=()
declare -A selected=()
while IFS= read -r line; do
    hash=${line:0:64}
    path=${line:66}
    [[ "$hash" =~ ^[0-9a-f]{64}$ && "${line:64:2}" == '  ' && -n "$path" ]]
    case "/$path/" in
        //*|*/../*|*/./*|*/.git/*|*/.mpd/*|*/.data/*|*/.cargo/*|*/.cache/*|*/.env*/*|*/target/*|*/node_modules/*)
            printf 'Unsafe or private source member: %s\n' "$path" >&2
            exit 1 ;;
    esac
    case "$path" in
        *\\*|*.sqlite|*.sqlite3|*.db|*.p12|*.pfx|*/secret.key|*/id_rsa|*/id_ed25519|SOURCE.sha256)
            printf 'Source manifest contains a forbidden member: %s\n' "$path" >&2
            exit 1 ;;
        *.key)
            # Exact public Sequoia 2.5.1 test fixtures verified for the M3 source archive.
            case "$hash  $path" in
                '0e9fde2dcf7a10b8e2188cffd4091bbbeefb5e8c9e9dd18a40fe72403760dd7b  vendor/openpgp/sequoia-openpgp-2.5.1/tests/data/crypto-refresh/v6-minimal-cert.key'|\
                '03342799f0124c0c05ac59c61c0367c7c2f4af6966c40afe52cfe10b887aa038  vendor/openpgp/sequoia-openpgp-2.5.1/tests/data/crypto-refresh/v6-minimal-secret-locked-for-constrained-envs.key'|\
                '0dffb0fa727cfeb57fe9f05b9a8401d18af583d58d31e22c712380d717bdbdb9  vendor/openpgp/sequoia-openpgp-2.5.1/tests/data/crypto-refresh/v6-minimal-secret-locked.key'|\
                'dffcd8609f1ddc8f2165ba14477b34d6c17c8119fca62501069ed5cf85f4bdbb  vendor/openpgp/sequoia-openpgp-2.5.1/tests/data/crypto-refresh/v6-minimal-secret.key') ;;
                *) printf 'Unapproved key fixture path or SHA-256: %s\n' "$path" >&2; exit 1 ;;
            esac
            actual=$(git -C "$repo" --no-replace-objects cat-file blob "$tree:$path" | sha256sum)
            if [[ ${actual:0:64} != "$hash" ]]; then
                printf 'Key fixture bytes differ from the approved SHA-256: %s\n' "$path" >&2
                exit 1
            fi ;;
        *.pem)
            case "$path" in
                crates/mc-mail/src/pop3/fixtures/tls/*.pem|crates/mc-mail/src/smtp/testdata/*.pem) ;;
                *) printf 'Unapproved key or certificate path: %s\n' "$path" >&2; exit 1 ;;
            esac ;;
    esac
    mode=$(git -C "$repo" ls-tree "$tree" -- "$path" | cut -d ' ' -f 1)
    [[ "$mode" == 100644 || "$mode" == 100755 ]]
    [[ ! ${selected[$path]+present} ]]
    selected["$path"]=1
    paths+=("$path")
done < "$manifest"
for file in Cargo.toml Cargo.lock rust-toolchain.toml LICENSE .github/workflows/build.yml packaging/launcher/Cargo.lock packaging/package.py; do
    [[ ${selected[$file]+present} ]] || { printf 'Required source member missing: %s\n' "$file" >&2; exit 1; }
done

parent=$(dirname -- "$output")
mkdir -p -- "$parent"
scratch=$(mktemp -d "$parent/.mailcollect-source.XXXXXX")
cleanup() {
    if [[ "$scratch" == "$parent"/.mailcollect-source.* && $(realpath -e -- "$scratch") == "$scratch" ]]; then
        rm -r -- "$scratch"
    fi
}
trap cleanup EXIT
git -C "$repo" --no-replace-objects archive --format=tar --prefix=MailCollect/ "$tree" -- "${paths[@]}" |
    tar -xf - -C "$scratch"
(cd "$scratch/MailCollect" && sha256sum --quiet -c "$manifest")
cp -- "$manifest" "$scratch/MailCollect/SOURCE.sha256"
(
    set -o noclobber
    tar --sort=name --format=posix --pax-option=delete=atime,delete=ctime --mtime=@0 --owner=0 --group=0 --numeric-owner \
        --mode='a+rX,go-w' -C "$scratch" -cf - MailCollect | gzip -n > "$output"
)
(cd "$parent" && basename=${output##*/} && (set -o noclobber; sha256sum -- "$basename" > "$basename.sha256"))
printf 'Source tree %s; %s manifest inputs\n' "$tree" "${#paths[@]}"
sha256sum -- "$output"
