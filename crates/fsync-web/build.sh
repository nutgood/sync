#!/usr/bin/env bash
# Generate the browser worker bindings next to the TypeScript sources.
set -euo pipefail
target=${CARGO_TARGET_DIR:-}
if [[ -n $target && $target != /* ]]; then target="$PWD/$target"; fi
cd -- "$(dirname -- "$0")/../.."
export CARGO_TARGET_DIR="${target:-$PWD/target}"
if [[ ${1:-} == --drive ]]; then
    output=drive/src/wasm
    features=()
else
    output=crates/fsync-web/browser/wasm
    features=(--no-default-features)
    if [[ ${SYNC_WASM_SIMD:-1} == 1 ]]; then features+=(--features simd); fi
    if [[ ${SYNC_WASM_SQLITE:-1} == 1 ]]; then features+=(--features sqlite); fi
fi

# Panic locations in dependencies otherwise publish the builder's home
# directory. Keep Cargo's target flags and handle paths containing spaces.
home=${CARGO_HOME:-$HOME/.cargo}
remap="--remap-path-prefix=${home%/}=/cargo"
if [[ ${CARGO_ENCODED_RUSTFLAGS+x} || ${RUSTFLAGS+x} ]]; then
    # Explicit flags override Cargo's target configuration.
    if [[ ! ${CARGO_ENCODED_RUSTFLAGS+x} ]]; then
        read -ra flags <<< "$RUSTFLAGS"
        CARGO_ENCODED_RUSTFLAGS=$(IFS=$'\x1f'; printf '%s' "${flags[*]}")
    fi
    export CARGO_ENCODED_RUSTFLAGS="${CARGO_ENCODED_RUSTFLAGS:+$CARGO_ENCODED_RUSTFLAGS$'\x1f'}$remap"
else
    quoted=$(node -p 'JSON.stringify(process.argv[1])' -- "$remap")
    features+=(--config "target.wasm32-unknown-unknown.rustflags=[$quoted]")
fi
cargo build --locked --profile drive-web --target wasm32-unknown-unknown \
    -p fsync-web "${features[@]}"
wasm-bindgen --target web --remove-name-section --out-name sync \
    --out-dir "$output" \
    "$CARGO_TARGET_DIR/wasm32-unknown-unknown/drive-web/fsync_web.wasm"
