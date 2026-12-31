#!/bin/bash
# Run only on newly created, disposable simulators. An existing simulator
# or a physical device is never selected, even when another device is booted.
set -euo pipefail
cd "$(dirname "$0")/.."
export DEVELOPER_DIR="${DEVELOPER_DIR:-/Applications/Xcode.app/Contents/Developer}"
export JOBS="${JOBS:-6}"
export DRIVE_IOS_TARGET_DIR="${DRIVE_IOS_TARGET_DIR:-$PWD/target/drive-ios}"
case "${1:-both}" in
    all) phones=(duo iphone tablet) ;;
    both) phones=(iphone duo) ;;
    *) phones=("$@") ;;
esac
for phone in "${phones[@]}"; do
    case "$phone" in
        duo|duo-inner|iphone|tablet) ;;
        *) echo "Usage: $0 [all|both|iphone|duo|duo-inner|tablet]" >&2; exit 1 ;;
    esac
done
(
    if [[ -n ${DRIVE_IOS_RUSTUP_HOME:-} ]]; then
        export RUSTUP_HOME="$DRIVE_IOS_RUSTUP_HOME"
        export RUSTUP_TOOLCHAIN="${DRIVE_IOS_RUSTUP_TOOLCHAIN:?}"
    fi
    DRIVE_IOS_TEST=1 ./iOS/build.sh simulator
)
# macOS ships Bash 3.2. Its errexit can ignore a failed subshell.
status=$?
if (( status != 0 )); then exit "$status"; fi
export DRIVE_IOS_APP="$PWD/iOS/build/Build/Products/Debug-iphonesimulator/Drive.app"
# Compile the server and test with the same dependency features. Run the
# resulting test binary directly so Cargo doesn't scan the workspace again
# with a live Simulator competing for memory on hosted Macs.
fixture=$(cargo build --locked -j "$JOBS" -p drive -p drive-desktop --bin drive --tests \
    --message-format=json-render-diagnostics |
    jq -ers '.[] | select(.target.name == "drive_desktop" and .profile.test and .executable) | .executable')
test_name=auth::interop::native_ios_roundtrip
# A Rust test filter matching zero tests would otherwise succeed.
"$fixture" --ignored --exact "$test_name" --list | grep -Fx "$test_name: test"
export DRIVE_BIN="${CARGO_TARGET_DIR:-$PWD/target}/debug/drive"
export DRIVE_IOS_SCREENSHOTS="${DRIVE_IOS_SCREENSHOTS:-$PWD/iOS/build/screenshots}"
mkdir -p "$DRIVE_IOS_SCREENSHOTS"
runtimes=$(xcrun simctl list runtimes --json)
run_model() (
    set -e
    local phone=$1 runtime status
    runtime=$(./iOS/Scripts/models.sh - "$phone" <<< "$runtimes")
    echo "Testing $phone with $runtime"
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
                ;;
            duo|duo-inner) device=iPhone-Duo ;;
            iphone) device=iPhone-17-Pro ;;
        esac
        name="Drive test $(uuidgen)"
        udid=$(xcrun simctl create "$name" \
            "com.apple.CoreSimulator.SimDeviceType.$device" "$runtime")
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
        if [[ $phone == duo ]]; then
            # simctl can stall for minutes immediately after the second boot.
            # Locate this installation while the installer is still responsive.
            DRIVE_DUO_APP_DATA=$(python3 -B iOS/Scripts/duo.py --app-data org.fsync.drive.ios) || {
                status=$?
                if [[ "${GITHUB_ACTIONS:-}" == true ]]; then
                    echo "::error file=iOS/test.sh,title=iOS Simulator::duo - locate app data" >&2
                fi
                exit "$status"
            }
            export DRIVE_DUO_APP_DATA
            # Boot again when the fixture is ready, so Drive can keep the
            # screen awake before the Duo's idle timer expires.
            xcrun simctl shutdown "$udid"
        elif [[ $phone == duo-inner ]]; then
            echo "In Device Hub, select $name and click Open below the bezel." >&2
            python3 -B iOS/Scripts/duo.py --wait-inner
        fi
        "$fixture" --ignored --exact "$test_name" --nocapture
    )
    status=$?
    if (( status != 0 )); then exit "$status"; fi
    if [[ $phone == tablet ]]; then
        xcrun --sdk macosx swift iOS/Tests/headers.swift "$DRIVE_IOS_SCREENSHOTS"
    fi
    printf 'Passed %s on %s\n' "$phone" "${runtime##*.}" >>"${GITHUB_STEP_SUMMARY:-/dev/null}"
)

# A Duo failure must not skip the other devices. Don't put run_model in
# an if or || list, as Bash would then ignore errexit inside the function.
result=0
for phone in "${phones[@]}"; do
    set +e
    run_model "$phone"
    status=$?
    set -e
    # simctl can also return high status codes for a single device.
    case "$status" in 129|130|143) exit "$status" ;; esac
    if (( status != 0 )); then
        printf 'Failed %s (exit %s)\n' "$phone" "$status" >>"${GITHUB_STEP_SUMMARY:-/dev/null}"
        if (( result == 0 )); then result=$status; fi
    fi
done
exit "$result"
