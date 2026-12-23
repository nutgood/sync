#!/usr/bin/env bash
# Generate the standalone worker bindings next to the TypeScript sources.
set -euo pipefail
target=${CARGO_TARGET_DIR:-}
if [[ -n $target && $target != /* ]]; then target="$PWD/$target"; fi
cd -- "$(dirname -- "$0")/../.."
export CARGO_TARGET_DIR="${target:-$PWD/target}"
features=()
if [[ ${SYNC_WASM_SIMD:-1} == 1 ]]; then features=(--features simd); fi
if [[ ${SYNC_WASM_SQLITE:-1} == 1 ]]; then features+=(--features sqlite); fi
cargo build --locked --profile drive-web --target wasm32-unknown-unknown \
    -p fsync-web --no-default-features "${features[@]}"
wasm-bindgen --target web --remove-name-section --out-name sync \
    --out-dir crates/fsync-web/browser/wasm \
    "$CARGO_TARGET_DIR/wasm32-unknown-unknown/drive-web/fsync_web.wasm"
