#!/usr/bin/env bash
# Copy the programs and web builds out of the local images, so the complete
# browser suite can test exactly what the images contain. The output is one
# archive because workflow artifacts drop the executable bits.
set -euo pipefail
out=$(realpath -- "${1:?supply an output archive}")
cd -- "$(dirname -- "$0")/../.."
tmp=$(mktemp -d)
ids=()
cleanup() {
    if (( ${#ids[@]} )); then docker rm -f "${ids[@]}" >/dev/null; fi
    rm -rf "$tmp"
}
trap cleanup EXIT

copy() {
    local id=$1
    shift
    while (( $# )); do
        docker cp "$id:$1" "$tmp/$2"
        shift 2
    done
}
container() {
    id=$(docker create "$1")
    ids+=("$id")
}
mkdir "$tmp/bin"
container "${SYNC_HOST_IMAGE:-sync-ci/sync-host:local}"
copy "$id" /usr/local/bin/drive bin/drive /usr/lib/libfdb_c.so bin/libfdb_c.so
container "${DRIVE_WEB_IMAGE:-sync-ci/drive:local}"
copy "$id" /usr/local/bin/drive-web bin/drive-web /app/public dist-drive
container "${SYNC_API_IMAGE:-sync-ci/sync:local}"
copy "$id" /app/admin dist-admin

# The combined server embeds these files. This reuses the cached image build.
docker buildx build -f Dockerfile.drive --target web-assets \
    --build-arg "CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-4}" \
    --output "type=local,dest=$tmp/dist" .
tar -C "$tmp" -cf "$out" bin dist dist-drive dist-admin
