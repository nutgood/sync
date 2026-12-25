#!/bin/bash
# Run only on newly created, disposable simulators. An existing simulator
# or a physical device is never selected, even when another device is booted.
set -euo pipefail
cd "$(dirname "$0")/.."
export DEVELOPER_DIR="${DEVELOPER_DIR:-/Applications/Xcode.app/Contents/Developer}"
export JOBS="${JOBS:-6}"
export DRIVE_IOS_TARGET_DIR="${DRIVE_IOS_TARGET_DIR:-$PWD/target/drive-ios}"
case "${1:-both}" in
    both) phones=(iphone duo) ;;
    duo|iphone) phones=("$1") ;;
    *) echo "Usage: $0 [both|iphone|duo]" >&2; exit 1 ;;
esac
(
    if [[ -n ${DRIVE_IOS_RUSTUP_HOME:-} ]]; then
        export RUSTUP_HOME="$DRIVE_IOS_RUSTUP_HOME"
        export RUSTUP_TOOLCHAIN="${DRIVE_IOS_RUSTUP_TOOLCHAIN:?}"
    fi
    DRIVE_IOS_TEST=1 ./iOS/build.sh simulator
)
export DRIVE_IOS_APP="$PWD/iOS/build/Build/Products/Debug-iphonesimulator/Drive.app"
cargo build --locked -j "$JOBS" -p drive
export DRIVE_BIN="${CARGO_TARGET_DIR:-$PWD/target}/debug/drive"
export DRIVE_IOS_SCREENSHOTS="${DRIVE_IOS_SCREENSHOTS:-$PWD/iOS/build/screenshots}"
mkdir -p "$DRIVE_IOS_SCREENSHOTS"
for phone in "${phones[@]}"; do
    (
        case "$phone" in
            duo) device=iPhone-Duo; runtime=iOS-27-2-iPhone19-4 ;;
            iphone) device=iPhone-17-Pro; runtime=iOS-27-2 ;;
        esac
        udid=$(xcrun simctl create "Drive test $(uuidgen)" \
            "com.apple.CoreSimulator.SimDeviceType.$device" "com.apple.CoreSimulator.SimRuntime.$runtime")
        [[ $udid =~ ^[A-Fa-f0-9-]{36}$ ]] || exit 1
        cleanup() {
            xcrun simctl shutdown "$udid" >/dev/null 2>&1 || true
            xcrun simctl delete "$udid"
        }
        trap cleanup EXIT
        export DRIVE_SIMULATOR="$udid" DRIVE_PHONE="$phone"
        xcrun simctl boot "$udid"
        xcrun simctl bootstatus "$udid" -b
        xcrun simctl install "$udid" "$DRIVE_IOS_APP"
        cargo test --locked -j "$JOBS" -p drive-desktop --lib native_ios_roundtrip -- --ignored --nocapture
    )
done
