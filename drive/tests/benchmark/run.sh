#!/usr/bin/env bash
# Called from drive.sh bench-sdk after building the API, web host and both apps.
set -euo pipefail
umask 077

trials=${DRIVE_BENCH_REPEAT:-5}
if [[ ! $trials =~ ^([1-9][0-9]?|100)$ ]]; then
    echo 'Set DRIVE_BENCH_REPEAT to a number from 1 to 100.' >&2
    exit 2
fi
if [[ -n ${DRIVE_BENCH_DATABASE_FILE:-} || -n ${DRIVE_BENCH_DATA_ROOT:-} ||
      ${DRIVE_BENCH_S3:-} == 1 || ${DRIVE_BENCH_FDB:-} == 1 || ${DRIVE_BENCH_NFS:-} == 1 ]]; then
    echo 'This command creates disposable local stores. For PostgreSQL, FoundationDB and S3 see docs/impl/transfers.md.' >&2
    exit 2
fi
unset DRIVE_TEST_BUNDLE DRIVE_BENCH_WEB
export DRIVE_BENCH_WEB_BIN="$DRIVE_WEB_BIN" DRIVE_BENCH_REPEAT=1
export DRIVE_BENCH_NETWORKS="${DRIVE_BENCH_NETWORKS:-fiber}"
export DRIVE_TRANSFER_BENCH=1 DRIVE_SELECTION_BENCH=1
if [[ ${DRIVE_BENCH_SLOWDOWN:-} == 1 ]]; then
    export DRIVE_BENCH_MB="${DRIVE_BENCH_MB:-200}" DRIVE_SELECTION_BENCH=0
else
    export DRIVE_BENCH_MB="${DRIVE_BENCH_MB:-1,10,100}"
fi

out=$(mktemp -d "$CARGO_TARGET_DIR/sdk-benchmark.XXXXXXXX")
printf 'Saving measurements in %s\n' "$out"
inputs=$(mktemp -d "$out/input.XXXXXXXX")
trap 'rm -rf -- "$inputs"' EXIT
for ((i=1; i<=trials; i++)); do
    # The apps take turns going first. Each pair uses the same generated
    # bytes, new accounts and cold receiving devices.
    export DRIVE_BENCH_FIRST="$i" DRIVE_BENCH_FILES="$inputs/$i"
    if ((i % 2)); then order=(drive sdk); else order=(sdk drive); fi
    for app in "${order[@]}"; do
        export DRIVE_BENCH_REPORT="$out/$app.jsonl"
        if [[ $app == sdk ]]; then
            export DRIVE_SDK_BENCH=1
            specs=(tests/sdk-bench.spec.ts)
        else
            export DRIVE_SDK_BENCH=0
            specs=(tests/selection-bench.spec.ts tests/transfer-bench.spec.ts)
        fi
        npm test -- --workers=1 --output "$out/results" "${specs[@]}"
    done
    rm -rf -- "$DRIVE_BENCH_FILES"
done
node tests/benchmark/compare.mjs "$out/drive.jsonl" "$out/sdk.jsonl" \
    --html "$out/comparison.html" | tee "$out/comparison.txt"
