#!/bin/bash
# Called by the app target. Build only the static library for this SDK.
set -euo pipefail
cd "$SRCROOT/.."
export PATH="$HOME/.cargo/bin:$PATH"
export CARGO_TARGET_DIR="$DRIVE_RUST_DIR"
export CARGO_PROFILE_RELEASE_DEBUG=0
case "$PLATFORM_NAME" in
    iphoneos) triple=aarch64-apple-ios ;;
    iphonesimulator) triple=aarch64-apple-ios-sim ;;
    *) echo "Unsupported SDK $PLATFORM_NAME" >&2; exit 1 ;;
esac
# Cargo selects its own SDK for build scripts that run on macOS.
unset SDKROOT CC CXX LD AR CFLAGS CPPFLAGS LDFLAGS
# Rust panic locations can contain absolute paths from crates and build
# scripts. Keep diagnostic filenames while removing builder-specific prefixes.
flags=${RUSTFLAGS:-}
flags=${CARGO_ENCODED_RUSTFLAGS:-${flags// /$'\x1f'}}
for prefix in "$HOME" "$PWD" "${CARGO_HOME:-$HOME/.cargo}" "$CARGO_TARGET_DIR"; do
    flags="${flags:+$flags$'\x1f'}--remap-path-prefix=$prefix=/build"
done
export CARGO_ENCODED_RUSTFLAGS="$flags"
cargo build --locked --release --lib -p drive-ios --target "$triple" -j "${JOBS:-6}"
