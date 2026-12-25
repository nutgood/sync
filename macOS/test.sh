#!/bin/bash
# Runner uses a temporary account and test-only key, never the macOS login Keychain.
set -euo pipefail
cd "$(dirname "$0")/.."
export DEVELOPER_DIR="${DEVELOPER_DIR:-/Applications/Xcode.app/Contents/Developer}"
# shellcheck source=macOS/scripts/build-common.sh
source macOS/scripts/build-common.sh
drive_mac_sdk
jobs=${JOBS:-6}
mkdir -p "${CARGO_TARGET_DIR:-target}"
target_dir=$(cd "${CARGO_TARGET_DIR:-target}" && pwd -P)
export CARGO_TARGET_DIR="$target_dir"
# Check without server dev-dependencies, matching the shipped feature set.
cargo check --locked -j "$jobs" -p drive-desktop --lib
cargo build --locked -j "$jobs" -p drive -p drive-desktop
export DRIVE_DESKTOP_BIN="${DRIVE_DESKTOP_BIN:-$target_dir/debug/drive-desktop}"
export DRIVE_BIN="$target_dir/debug/drive"
unset DRIVE_MAC_FIXTURE
cargo test --locked -j "$jobs" -p drive-desktop
swift build --package-path macOS --sdk "$SDKROOT" -j "$jobs" --product DriveFileProvider
swift test --package-path macOS --sdk "$SDKROOT" -j "$jobs" --skip testLoopbackDrive
cargo test --locked -j "$jobs" -p drive-desktop --lib native_mac_roundtrip -- --ignored --nocapture
