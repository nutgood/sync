#!/usr/bin/env bash
# Preserve the exact images that passed the native smoke tests. Each tag
# includes its architecture so importing a second archive cannot replace it.
set -euo pipefail
arch=${1:?supply amd64 or arm64}
dest=${2:?supply an output directory}
mkdir -p -- "$dest"
for image in sync drive sync-host; do
    tag=sync-ci/$image:$arch
    if [[ $(docker image inspect -f '{{.Architecture}}' "sync-ci/$image:local") != "$arch" ]]; then
        echo "$image does not match $arch" >&2
        exit 1
    fi
    docker tag "sync-ci/$image:local" "$tag"
    docker save "$tag" | gzip -1n >"$dest/$image-$arch.tar.gz"
done
