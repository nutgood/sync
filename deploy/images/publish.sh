#!/usr/bin/env bash
# Run only in the trusted publishing job, after both native builds succeed.
# This uploads and checks the images without moving any public tag. The job
# attests the digests next, then promote.sh releases them.
set -euo pipefail
dir=$(cd -- "$(dirname -- "$0")" && pwd)
# shellcheck source=deploy/images/registry.sh
source "$dir/registry.sh"

aliases=$(release_aliases)
echo "Publishing for ${aliases//$'\n'/, }"
owner=${GITHUB_REPOSITORY_OWNER,,}
echo "owner=$owner" >> "$GITHUB_OUTPUT"
# A push to main and a version tag can build the same commit at once. Only
# this attempt uses this name, so neither run can replace the other's images.
staging=build-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT

: > images.txt
for image in sync drive sync-host; do
    ref=ghcr.io/$owner/$image
    for arch in amd64 arm64; do
        local_tag=sync-ci/$image:$arch
        docker load -i "$image-$arch.tar.gz"
        platform=$(docker image inspect -f '{{.Os}}/{{.Architecture}}' "$local_tag")
        sha=$(docker image inspect -f '{{index .Config.Labels "org.opencontainers.image.revision"}}' "$local_tag")
        [[ "$platform" == "linux/$arch" && "$sha" == "$GITHUB_SHA" ]]
        docker tag "$local_tag" "$ref:$staging-$arch"
        registry docker push "$ref:$staging-$arch"
    done

    registry docker buildx imagetools create --tag "$ref:$staging" \
        "$ref:$staging-amd64" "$ref:$staging-arm64"
    digest=$(registry docker buildx imagetools inspect "$ref:$staging" | awk '/^Digest:/ { print $2 }')
    [[ $digest =~ ^sha256:[0-9a-f]{64}$ ]]
    registry docker buildx imagetools inspect --raw "$ref@$digest" |
        jq -e '[.manifests[].platform | .os + "/" + .architecture] | sort == ["linux/amd64","linux/arm64"]'
    echo "$ref@$digest" >> images.txt
    echo "$image=$digest" >> "$GITHUB_OUTPUT"
    echo "- $ref@$digest" >> "$GITHUB_STEP_SUMMARY"
    registry docker pull --platform linux/amd64 "$ref@$digest"
done

# Release only after all three published indexes can be pulled and run.
mapfile -t refs < images.txt
SYNC_API_IMAGE=${refs[0]} DRIVE_WEB_IMAGE=${refs[1]} SYNC_HOST_IMAGE=${refs[2]} \
    "$dir/check.sh"
