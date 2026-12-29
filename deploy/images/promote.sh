#!/usr/bin/env bash
# Point the public tags at the images in images.txt. Run after attestation.
# The commit tag always moves. The main and latest tags only move forward, so
# repeating the job for an older commit cannot downgrade an installation.
set -euo pipefail
dir=$(cd -- "$(dirname -- "$0")" && pwd)
# shellcheck source=deploy/images/registry.sh
source "$dir/registry.sh"

aliases=$(release_aliases)
mapfile -t aliases <<< "$aliases"
if [[ $GITHUB_REF == refs/tags/* ]]; then
    # Retrying an unfinished release is fine. Once published, its archive and
    # pinned digests must still match the version tag after a workflow rerun.
    releases=$(registry gh api "repos/$GITHUB_REPOSITORY/releases?per_page=100" \
        --paginate --jq '.[].tag_name')
    if grep -Fxq -- "$GITHUB_REF_NAME" <<< "$releases"; then
        echo "Release $GITHUB_REF_NAME is already published. Use a new version." >&2
        exit 1
    fi
fi
mapfile -t pins < images.txt
[[ ${#pins[@]} == 3 ]]
errors=$(mktemp)
trap 'rm -f "$errors"' EXIT

# Print the commit behind a tag, or nothing if the tag does not exist yet.
published() {
    local attempt out
    for attempt in 1 2 3 4 5; do
        if out=$(docker buildx imagetools inspect "$1" --format '{{json .Image}}' 2>"$errors"); then
            jq -er '.["linux/amd64"].config.Labels["org.opencontainers.image.revision"]' <<< "$out"
            return
        fi
        if grep -q ': not found' "$errors"; then return 0; fi
        cat "$errors" >&2
        if (( attempt < 5 )); then sleep "$((attempt * 5))"; fi
    done
    return 1
}

# Succeed if this commit is at or after everything the tags point to.
newest() {
    local head current status pin alias
    head=$(registry gh api "repos/$GITHUB_REPOSITORY/git/ref/heads/main" --jq .object.sha) || exit 1
    if [[ $head == "$GITHUB_SHA" ]]; then return 0; fi
    for pin in "${pins[@]}"; do
        for alias in "${aliases[@]}"; do
            current=$(published "${pin%@*}:$alias") || exit 1
            if [[ -z $current || $current == "$GITHUB_SHA" ]]; then continue; fi
            status=$(registry gh api "repos/$GITHUB_REPOSITORY/compare/$current...$GITHUB_SHA" --jq .status) || exit 1
            if [[ $status != ahead ]]; then
                echo "${pin%@*}:$alias is at $current. This commit is $status." >&2
                return 1
            fi
        done
    done
}

tags=("sha-$GITHUB_SHA")
if [[ $GITHUB_REF != refs/heads/main ]] || newest; then
    tags+=("${aliases[@]}")
else
    echo "Kept ${aliases[*]} on newer images. Published sha-$GITHUB_SHA only." |
        tee -a "$GITHUB_STEP_SUMMARY"
fi
for pin in "${pins[@]}"; do
    args=()
    for tag in "${tags[@]}"; do args+=(--tag "${pin%@*}:$tag"); done
    registry docker buildx imagetools create "${args[@]}" "$pin"
done
