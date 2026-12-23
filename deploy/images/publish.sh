#!/usr/bin/env bash
# Run only in the trusted publishing job, after both native builds succeed.
set -euo pipefail
owner=${GITHUB_REPOSITORY_OWNER,,}
echo "owner=$owner" >> "$GITHUB_OUTPUT"
source=$GITHUB_SERVER_URL/$GITHUB_REPOSITORY
revision=sha-$GITHUB_SHA
case "$GITHUB_REF" in
    refs/heads/main) aliases=(main latest) ;;
    refs/tags/v*)
        [[ "$GITHUB_REF_NAME" =~ ^v[0-9]+[.][0-9]+[.][0-9]+(-[a-zA-Z0-9.-]+)?$ ]] || exit 1
        aliases=("$GITHUB_REF_NAME") ;;
    *) echo "Only main and version tags can publish" >&2; exit 1 ;;
esac

: > images.txt
for image in sync drive sync-host; do
    ref=ghcr.io/$owner/$image
    for arch in amd64 arm64; do
        local_tag=sync-ci/$image:$arch
        docker load -i "$image-$arch.tar.gz"
        platform=$(docker image inspect -f '{{.Os}}/{{.Architecture}}' "$local_tag")
        sha=$(docker image inspect -f '{{index .Config.Labels "org.opencontainers.image.revision"}}' "$local_tag")
        [[ "$platform" == "linux/$arch" && "$sha" == "$GITHUB_SHA" ]]
        docker tag "$local_tag" "$ref:$revision-$arch"
        docker push "$ref:$revision-$arch"
    done

    docker buildx imagetools create --tag "$ref:$revision" \
        --annotation "index:org.opencontainers.image.source=$source" \
        --annotation "index:org.opencontainers.image.revision=$GITHUB_SHA" \
        "$ref:$revision-amd64" "$ref:$revision-arm64"
    digest=$(docker buildx imagetools inspect "$ref:$revision" | awk '/^Digest:/ { print $2 }')
    [[ $digest =~ ^sha256:[0-9a-f]{64}$ ]]
    docker buildx imagetools inspect --raw "$ref@$digest" |
        jq -e '[.manifests[].platform | .os + "/" + .architecture] | sort == ["linux/amd64","linux/arm64"]'
    echo "$ref@$digest" >> images.txt
    echo "$image=$digest" >> "$GITHUB_OUTPUT"
    echo "- $ref@$digest" >> "$GITHUB_STEP_SUMMARY"
    docker pull --platform linux/amd64 "$ref@$digest"
done

# Promote only after all three published indexes can be pulled and run.
mapfile -t refs < images.txt
SYNC_API_IMAGE=${refs[0]} DRIVE_WEB_IMAGE=${refs[1]} SYNC_HOST_IMAGE=${refs[2]} \
    "$(dirname "$0")/check.sh"
for pin in "${refs[@]}"; do
    tags=()
    for alias in "${aliases[@]}"; do tags+=(--tag "${pin%@*}:$alias"); done
    docker buildx imagetools create "${tags[@]}" "$pin"
done
