#!/bin/bash
# Run only on newly created, disposable simulators. An existing simulator
# or a physical device is never selected, even when another device is booted.
set -euo pipefail
cd "$(dirname "$0")/.."
export DEVELOPER_DIR="${DEVELOPER_DIR:-/Applications/Xcode.app/Contents/Developer}"
export JOBS="${JOBS:-6}"
export DRIVE_IOS_TARGET_DIR="${DRIVE_IOS_TARGET_DIR:-$PWD/target/drive-ios}"
case "${1:-both}" in
    all) phones=(iphone duo tablet) ;;
    both) phones=(iphone duo) ;;
    duo|duo-inner|iphone|tablet) phones=("$1") ;;
    *) echo "Usage: $0 [all|both|iphone|duo|duo-inner|tablet]" >&2; exit 1 ;;
esac
(
    if [[ -n ${DRIVE_IOS_RUSTUP_HOME:-} ]]; then
        export RUSTUP_HOME="$DRIVE_IOS_RUSTUP_HOME"
        export RUSTUP_TOOLCHAIN="${DRIVE_IOS_RUSTUP_TOOLCHAIN:?}"
    fi
    DRIVE_IOS_TEST=1 ./iOS/build.sh simulator
)
export DRIVE_IOS_APP="$PWD/iOS/build/Build/Products/Debug-iphonesimulator/Drive.app"
# Select both packages for both commands. Building them separately compiles
# the same dependencies twice with different features. Build the fixture
# before booting the Simulator so it doesn't sit idle during compilation.
host=(--locked -j "$JOBS" -p drive -p drive-desktop)
cargo build "${host[@]}" --bin drive --tests
export DRIVE_BIN="${CARGO_TARGET_DIR:-$PWD/target}/debug/drive"
export DRIVE_IOS_SCREENSHOTS="${DRIVE_IOS_SCREENSHOTS:-$PWD/iOS/build/screenshots}"
mkdir -p "$DRIVE_IOS_SCREENSHOTS"
for phone in "${phones[@]}"; do
    (
        case "$phone" in
            tablet)
                # Check the regular-width UI even on a headless Mac where
                # simctl does not expose a change of iPhone Duo posture.
                device=$(xcrun simctl list devicetypes | awk '
                    /^iPad mini .*A17 Pro/ && !found {
                        sub(/^.*\.SimDeviceType\./, ""); sub(/\)$/, ""); print; found=1
                    }')
                [[ $device =~ ^iPad-mini-[A-Za-z0-9.-]+$ ]] || exit 1
                runtime=iOS-27-2
                ;;
            duo|duo-inner) device=iPhone-Duo; runtime=iOS-27-2-iPhone19-4 ;;
            iphone) device=iPhone-17-Pro; runtime=iOS-27-2 ;;
        esac
        name="Drive test $(uuidgen)"
        udid=$(xcrun simctl create "$name" \
            "com.apple.CoreSimulator.SimDeviceType.$device" "com.apple.CoreSimulator.SimRuntime.$runtime")
        [[ $udid =~ ^[A-Fa-f0-9-]{36}$ ]] || exit 1
        # shellcheck disable=SC2329 # called by the subshell EXIT trap
        cleanup() {
            xcrun simctl shutdown "$udid" >/dev/null 2>&1 || true
            xcrun simctl delete "$udid"
        }
        trap cleanup EXIT
        export DRIVE_SIMULATOR="$udid" DRIVE_PHONE="$phone"
        xcrun simctl boot "$udid"
        xcrun simctl bootstatus "$udid" -b
        xcrun simctl install "$udid" "$DRIVE_IOS_APP"
        if [[ $phone == duo-inner ]]; then
            echo "In Device Hub, select $name and click Open below the bezel." >&2
            python3 -B iOS/Scripts/duo.py --wait-inner
        fi
        cargo test "${host[@]}" --lib native_ios_roundtrip -- --ignored --nocapture
    )
    if [[ $phone == tablet ]]; then
        xcrun --sdk macosx swift iOS/Tests/headers.swift "$DRIVE_IOS_SCREENSHOTS"
    fi
done
