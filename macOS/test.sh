#!/bin/bash
# Runner uses a temporary account and test-only key, never the macOS login Keychain.
set -euo pipefail
cd "$(dirname "$0")/.."
export DEVELOPER_DIR="${DEVELOPER_DIR:-/Applications/Xcode.app/Contents/Developer}"
# shellcheck source=macOS/scripts/build-common.sh
source macOS/scripts/build-common.sh
drive_mac_sdk
jobs=${JOBS:-6}
# Give AppKit, Foundation and SwiftPM their own preferences and Library on
# every invocation, including the independently launched loopback tests.
# Keep Cargo and rustup in the caller's already configured toolchain home.
drive_test_swift() (
    local profile drive_test_login_home="$HOME"
    profile=$(mktemp -d "${TMPDIR:-/tmp}/drive-tests.XXXXXXXX")
    trap 'rm -rf -- "$profile"' EXIT
    mkdir -p "$profile/Library/Preferences" "$profile/Library/Caches" "$profile/tmp"
    export HOME="$profile" CFFIXED_USER_HOME="$profile" TMPDIR="$profile/tmp"
    drive_mac_swift test -j "$jobs" "$@"
)
if [[ ${1:-} == --loopback ]]; then
    : "${DRIVE_MAC_FIXTURE:?requires the native_mac_roundtrip fixture}"
    drive_test_swift --filter DriveUITests.testLoopbackDrive
    exit 0
fi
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
drive_mac_swift build -j "$jobs" --product DriveFileProvider
drive_test_swift --skip testLoopbackDrive
test_bin=$(drive_mac_swift build --show-bin-path)
bundles=0
for test_bundle in "$test_bin"/*.xctest/Contents/MacOS/*; do
    if [[ -f "$test_bundle" && -x "$test_bundle" ]]; then
        drive_mac_verify_target "$test_bundle"
        bundles=$((bundles + 1))
    fi
done
if [[ $bundles == 0 ]]; then
    echo "Missing macOS test bundle for SDK verification" >&2
    exit 1
fi
cargo test --locked -j "$jobs" -p drive-desktop --lib native_mac_roundtrip -- --ignored --nocapture
