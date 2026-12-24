#!/usr/bin/env bash
# Verify a single release and print the chosen deployment's image settings.
# This never starts a service or edits a deployment.
set -euo pipefail
umask 077

fail() {
    echo "$*" >&2
    exit 1
}

usage="Usage: $0 compose|helm-combined|helm-split COMMIT_SHA images.txt"
[[ $# == 3 ]] || fail "$usage"
format=$1
commit=$2
case $format in compose|helm-combined|helm-split) ;; *) fail "$usage" ;; esac
[[ $commit =~ ^[0-9a-f]{40}$ ]] || fail "Supply the full commit SHA from the trusted release."
[[ -f $3 ]] || fail "Supply the release-manifest artifact's images.txt file."
command -v gh >/dev/null || fail "Install GitHub CLI to verify attestations."

# Verify and read the same immutable copy, even if a download is replaced.
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
cat < "$3" > "$dir/images.txt"
verify() {
    GH_HOST=github.com gh attestation verify "$1" --repo nutgood/sync \
        --signer-workflow nutgood/sync/.github/workflows/images.yml \
        --source-digest "$commit" --deny-self-hosted-runners >&2
}
verify "$dir/images.txt"

# Only the fixed, signed repositories may reach the registry or the output.
api='' web='' combined=''
while IFS= read -r pin || [[ -n $pin ]]; do
    [[ $pin =~ ^ghcr\.io/nutgood/(sync|drive|sync-host)@sha256:[0-9a-f]{64}$ ]] || fail "Invalid image reference."
    case ${BASH_REMATCH[1]} in
        sync)      [[ -z $api ]]      || fail "Duplicate sync image.";      api=$pin ;;
        drive)     [[ -z $web ]]      || fail "Duplicate drive image.";     web=$pin ;;
        sync-host) [[ -z $combined ]] || fail "Duplicate sync-host image."; combined=$pin ;;
    esac
done < "$dir/images.txt"
[[ -n $api && -n $web && -n $combined ]] || fail "Incomplete image set."
for pin in "$api" "$web" "$combined"; do
    verify "oci://$pin"
done

# Delay all output until every verification succeeded.
printf '# Sync images at %s\n' "$commit"
if [[ $format == compose ]]; then
    printf 'SYNC_IMAGE=%s\nSYNC_API_IMAGE=%s\nDRIVE_WEB_IMAGE=%s\n' "$combined" "$api" "$web"
    exit 0
fi
image_values() {
    printf '%simage:\n%s  repository: %s\n%s  digest: %s\n' "$1" "$1" "${2%@*}" "$1" "${2#*@}"
}
if [[ $format == helm-split ]]; then
    image_values "" "$api"
    printf 'web:\n  enabled: true\n'
    image_values "  " "$web"
else
    image_values "" "$combined"
    printf 'web:\n  enabled: false\n'
fi
