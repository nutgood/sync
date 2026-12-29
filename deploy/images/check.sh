#!/usr/bin/env bash
# Smoke-test the actual runtime images, including the origin boundary.
set -euo pipefail

tmp=$(mktemp -d)
ids=()
cleanup() {
    if (( ${#ids[@]} )); then docker rm -f "${ids[@]}" >/dev/null; fi
    rm -rf "$tmp"
}
trap cleanup EXIT
common=(--read-only --cap-drop ALL --security-opt no-new-privileges)
data=(--tmpfs "/app/drive-data:rw,noexec,nosuid,nodev,uid=10001,gid=10001,mode=0700")
start() {
    local image=$1 port=$2 id
    shift 2
    test "$(docker image inspect -f '{{.Config.User}}' "$image")" = 10001:10001
    id=$(docker run -d "${common[@]}" -p "127.0.0.1::$port" "$@" "$image")
    ids+=("$id")
    url=http://$(docker port "$id" "$port/tcp")
    for _ in {1..60}; do
        if curl --max-time 2 -fs "$url/readyz" >/dev/null; then return; fi
        if [[ $(docker inspect -f '{{.State.Running}}' "$id") != true ]]; then break; fi
        sleep 0.5
    done
    docker logs "$id" >&2
    return 1
}

check() {
    local got
    got=$(curl --max-time 5 -sS -D "$tmp/headers" -o "$tmp/body" -w '%{http_code}' -H "Host: $1" "$url$2")
    if [[ $got != "$3" ]]; then
        echo "Expected $3 from $1$2, received $got" >&2
        exit 1
    fi
}

# A successful HTML fallback is not a working service worker.
check_drive_assets() {
    check "$1" /drive-media.js 200
    grep -Eiq '^content-type:[[:space:]]*text/javascript([;[:space:]]|$)' "$tmp/headers"
    grep -Eiq '^cache-control:[[:space:]]*no-store[[:space:]]*$' "$tmp/headers"
    grep -Fq '/.drive-media/' "$tmp/body"
    check "$1" /office/v1/mode 200
    grep -Fxq auto "$tmp/body"
    check "$1" /office/v1/editor 200
}

# Every image lists its own dependencies with their license texts.
check_notices() {
    local image=$1
    shift
    docker run --rm "${common[@]}" --entrypoint sh "$image" -ec '
        test -s /app/LICENSE.md
        test -s /app/RUST-LIBRARY.html
        for package in "$@"; do
            if ! grep -Eq "^$package [0-9]" /app/THIRD-PARTY.txt; then
                echo "Missing notices for $package" >&2
                exit 1
            fi
        done
    ' check "$@"
}

api=127.0.0.1:8080
app=127.0.0.1:8081
admin=localhost:8080
# Test private cluster-file rotation as the runtime UID on read-only images.
docker run --rm "${common[@]}" "${data[@]}" --entrypoint sh \
    "${SYNC_API_IMAGE:-sync-ci/sync:local}" -ec '
    cd /app/drive-data
    test -r /usr/share/doc/foundationdb/LICENSE
    printf "%s\n" "test:abcd@127.0.0.1:4500:tls" >seed
    sync-fdb-seed seed client
    sed -i s/4500/4501/ client/fdb.cluster
    sync-fdb-seed seed client
    grep -q 4501 client/fdb.cluster
    sed -i s/4500/4502/ seed
    sync-fdb-seed seed client
    grep -q 4502 client/fdb.cluster
    echo "test:abcd@127.0.0.1:4500:tls,127.0.0.1:4501" >seed
    if sync-fdb-seed seed client 2>/dev/null; then exit 1; fi
    grep -q 4502 client/fdb.cluster
'
check_notices "${SYNC_API_IMAGE:-sync-ci/sync:local}" \
    "Rust +axum" "Rust +foundationdb" "npm +svelte"
check_notices "${DRIVE_WEB_IMAGE:-sync-ci/drive:local}" \
    "Rust +axum" "Rust +sqlite-wasm-rs" "npm +svelte"
check_notices "${SYNC_HOST_IMAGE:-sync-ci/sync-host:local}" \
    "Rust +foundationdb" "Rust +sqlite-wasm-rs" "npm +svelte"
start "${SYNC_API_IMAGE:-sync-ci/sync:local}" 8080 "${data[@]}" \
    -e "DRIVE_PUBLIC_URL=http://$app" -e "FSYNC_ADMIN_PUBLIC_URL=http://$admin"
check "$api" /.well-known/fsync.json 200
check "$api" /v1/identity/config 200
check "$api" / 404
check "$api" /drive-media.js 404
check "$api" /office/v1/mode 404
check "$admin" /admin/drive-media.js 403
check "$api" /admin/ 403
check "$admin" /v1/identity/config 403
check "$admin" /admin/ 200
grep -Fq "name=\"drive-origin\" content=\"http://$app\"" "$tmp/body"
check "$admin" "$(grep -oE '/admin/assets/[^"]+\.js' "$tmp/body" | head -1)" 200

start "${DRIVE_WEB_IMAGE:-sync-ci/drive:local}" 8081 -e "FSYNC_PUBLIC_URL=http://$api"
check "$app" / 200
grep -Fq "name=\"sync-api\" content=\"http://$api\"" "$tmp/body"
check "$app" "$(grep -oE '/assets/[^"]+\.js' "$tmp/body" | head -1)" 200
check_drive_assets "$app"
check "$app" /admin/ 404
check "$app" /v1/identity/config 404

start "${SYNC_HOST_IMAGE:-sync-ci/sync-host:local}" 8080 "${data[@]}"
check "$api" /.well-known/fsync.json 200
check "$api" / 200
check_drive_assets "$api"
check "$api" /admin/ 200
check "$api" /admin/drive-media.js 404
echo "Sync, Drive and combined image checks passed."
