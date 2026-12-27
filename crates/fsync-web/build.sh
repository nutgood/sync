#!/usr/bin/env bash
# Generate the browser worker bindings next to the TypeScript sources.
set -euo pipefail
target=${CARGO_TARGET_DIR:-}
if [[ -n $target && $target != /* ]]; then target="$PWD/$target"; fi
cd -- "$(dirname -- "$0")/../.."
export CARGO_TARGET_DIR="${target:-$PWD/target}"
package=fsync-web
format=web
name=sync
args=(--locked --profile drive-web --target wasm32-unknown-unknown)
if [[ ${1:-} == --drive ]]; then
    output=drive/src/wasm
elif [[ ${1:-} == --playground ]]; then
    # The playground combines the server and clients in a classic worker
    # so the bundled HTML also runs from a local file.
    package=fsync-playground
    output=drive/playground/wasm
    format=no-modules
    name=engine
else
    output=crates/fsync-web/browser/wasm
    args+=(--no-default-features)
    if [[ ${SYNC_WASM_SIMD:-1} == 1 ]]; then args+=(--features simd); fi
    if [[ ${SYNC_WASM_SQLITE:-1} == 1 ]]; then args+=(--features sqlite); fi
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
    args+=(--config "target.wasm32-unknown-unknown.rustflags=[$quoted]")
fi
cargo build "${args[@]}" -p "$package"
wasm-bindgen --target "$format" --remove-name-section --out-name "$name" \
    --out-dir "$output" \
    "$CARGO_TARGET_DIR/wasm32-unknown-unknown/drive-web/${package//-/_}.wasm"
