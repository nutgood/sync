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
cargo build --locked --release --lib -p drive-ios --target "$triple" -j "${JOBS:-6}"
