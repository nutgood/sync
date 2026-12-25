#!/usr/bin/env bash
# Exercise the release browser and the last pre-tree-v2 browser against the
# candidate server. A pinned bundle keeps CI independent of the latest tag.
set -euo pipefail
umask 077
cd "$(dirname "$0")/../.."
tmp=$(mktemp -d)
ids=()
cleanup() {
    if (( ${#ids[@]} )); then docker rm -f "${ids[@]}" >/dev/null; fi
    rm -rf "$tmp"
}
trap cleanup EXIT

# The signed 9f555ee multi-platform release, pinned to preserve its exact
# storage format and tree engine. Only copy its static files.
if [[ -z ${DRIVE_TEST_ROLLBACK_WEB:-} ]]; then
    previous=ghcr.io/nutgood/drive@sha256:83e08435cab61c160aed5bdbf04f8870deb6a5d2fe248868a9ac43ef29811151
    old=$(docker create "$previous")
    ids+=("$old")
    mkdir "$tmp/previous"
    docker cp "$old:/app/public" - | tar -x --no-same-owner --strip-components=1 -C "$tmp/previous"
    export DRIVE_TEST_ROLLBACK_WEB="$tmp/previous"
fi
test -s "$DRIVE_TEST_ROLLBACK_WEB/index.html"

# Compile test-only clock controls in the same build environment. This
# target is a local file export and is never tagged or published.
if [[ -z ${DRIVE_PROOF_HOST:-} ]]; then
    docker buildx build -f Dockerfile.drive --target proof-binary \
        --build-arg "CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-4}" \
        --output "type=local,dest=$tmp" .
    export DRIVE_PROOF_HOST="$tmp/drive-proof"
fi
test -x "$DRIVE_PROOF_HOST"

# Run the exact combined executable from the new image. The fixtures set
# --web when they need the previous UI, leaving the test profile intact.
candidate=$(docker create "${SYNC_HOST_IMAGE:-sync-ci/sync-host:local}")
ids+=("$candidate")
docker cp "$candidate:/usr/local/bin/drive" "$tmp/drive"
docker cp "$candidate:/usr/lib/libfdb_c.so" "$tmp/libfdb_c.so"
export DRIVE_BIN="$tmp/drive" DRIVE_TEST_BUNDLE=1
export LD_LIBRARY_PATH="$tmp${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
cd drive
node_modules/.bin/playwright test --workers=1 --output="$tmp/results" \
    tests/trash.spec.ts tests/refresh.spec.ts tests/release-tabs.spec.ts \
    --grep 'blocked upload|permanently deleted destination|shared worker can reopen|a refresh resumes|a rollback can|a tab updates while the previous build is open'
node_modules/.bin/playwright test --config playwright.proof.ts --output="$tmp/proof"
