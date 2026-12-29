#!/usr/bin/env bash
# Test the actual released SDK on a disposable loopback server. No live accounts.
set -euo pipefail
umask 077
cd "$(dirname "$0")/.."
baseline=9edf80f4f9829f89ad20dfba06799105ccbff196
git cat-file -e "$baseline^{commit}" || {
    echo "This check requires the release commit $baseline in local git history" >&2
    exit 1
}
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT
git archive "$baseline" Cargo.toml Cargo.lock LICENSE.md rust-toolchain.toml crates testvectors | tar -x -C "$tmp"
mkdir -p "$tmp/crates/fsync-e2e/examples"
cp scripts/legacy-reader.rs "$tmp/crates/fsync-e2e/examples/legacy-reader.rs"
out="$(pwd)/target/storage-compat"
(
    cd "$tmp"
    cargo build --locked -p fsync-e2e --example legacy-reader --target-dir "$out"
)
FSYNC_LEGACY_READER="$out/debug/examples/legacy-reader" cargo test --locked -p fsync-e2e --test e2e -- \
    --ignored --exact storage::legacy_reader --nocapture | tee "$tmp/result"
# Cargo also succeeds when a renamed test matches nothing.
grep -q '1 passed;' "$tmp/result" || {
    echo 'The test storage::legacy_reader did not run' >&2
    exit 1
}
