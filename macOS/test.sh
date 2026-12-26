#!/bin/bash
# Runner uses a temporary account and test-only key, never the macOS login Keychain.
set -euo pipefail
cd "$(dirname "$0")/.."
export DEVELOPER_DIR="${DEVELOPER_DIR:-/Applications/Xcode.app/Contents/Developer}"
# shellcheck source=macOS/scripts/build-common.sh
source macOS/scripts/build-common.sh
drive_mac_sdk
jobs=${JOBS:-6}
# Build first so SwiftPM keeps its own manifest sandbox. AppKit can resolve
# the login home independently of HOME. Apply the test-only profile to the
# XCTest runners and their children after the build sandbox has exited.
drive_test_swift() (
    local profile directory runner bundle
    local -a run
    profile=$(mktemp -d "${TMPDIR:-/tmp}/drive-tests.XXXXXXXX")
    trap 'rm -rf -- "$profile"' EXIT
    mkdir -p "$profile/Library/Preferences" "$profile/Library/Caches" "$profile/tmp"
    runner=$(xcrun --find xctest)
    run=("$runner")
    if [[ -x /usr/bin/sandbox-exec ]]; then
        run=(/usr/bin/sandbox-exec
            -D "BOOK=$HOME/Library/Application Support/AddressBook"
            -D "CONTACTS=$HOME/Library/Contacts"
            -p '(version 1)
                (allow default)
                (deny file-read* file-write* (subpath (param "BOOK")) (subpath (param "CONTACTS")))
                (deny mach-lookup (global-name "com.apple.contactsd.persistence"))'
            "$runner")
    fi
    export HOME="$profile" CFFIXED_USER_HOME="$profile" TMPDIR="$profile/tmp"
    drive_mac_swift build --build-tests -j "$jobs"
    directory=$(drive_mac_swift build --show-bin-path)
    for bundle in "$directory"/*.xctest; do
        [[ -d "$bundle" ]] || continue
        if [[ -n ${DRIVE_MAC_FIXTURE:-} ]]; then
            "${run[@]}" -XCTest DriveUITests.DriveUITests/testLoopbackDrive "$bundle"
        else
            # The loopback case skips itself without its disposable fixture.
            "${run[@]}" "$bundle"
        fi
    done
)
if [[ ${1:-} == --loopback ]]; then
    : "${DRIVE_MAC_FIXTURE:?requires the native_mac_roundtrip fixture}"
    drive_test_swift
    exit 0
fi
bash macOS/scripts/test-signing.sh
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
drive_test_swift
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
