#!/bin/bash
# Only called from native_ios_roundtrip. The fixture lives in the app's
# disposable sandbox. The test build discards it immediately after reading.
set -euo pipefail
: "${DRIVE_SIMULATOR:?Run iOS/test.sh}"
: "${DRIVE_IOS_SCREENSHOTS:?Run iOS/test.sh}"
: "${DRIVE_PHONE:?Run iOS/test.sh}"
[[ $DRIVE_SIMULATOR =~ ^[A-Fa-f0-9-]{36}$ && -f "$1" ]] || exit 1
case "$DRIVE_PHONE" in iphone|tablet|duo|duo-inner) ;; *) exit 1 ;; esac
step="locate app data"
if [[ "${GITHUB_ACTIONS:-}" == true ]]; then
    # Only include the known model, step and capture names. The fixture
    # and any error returned by the app stay out of public annotations.
    # shellcheck disable=SC2329 # called by the EXIT trap
    report_failure() {
        if (( $? != 0 )); then
            printf '::error file=iOS/Scripts/exercise.sh,title=iOS Simulator::%s - %s\n' "$DRIVE_PHONE" "$step" >&2
        fi
    }
    trap report_failure EXIT
fi
id=org.fsync.drive.ios
sim() { xcrun simctl "$1" "$DRIVE_SIMULATOR" "${@:2}"; }
if [[ "$DRIVE_PHONE" == duo ]]; then
    # test.sh shut down the installed Duo. Boot it just before launch.
    # The interactive inner-screen check must keep its selected posture.
    step="boot installed Duo"
    started=$SECONDS
    sim bootstatus -b
    echo "Installed Duo boot took $((SECONDS - started))s"
    ready=$SECONDS
    step="locate app data"
    # Rebooting keeps the installation. Do not ask simctl for it again
    # while the device is waking up or recreate a missing data directory.
    data=${DRIVE_DUO_APP_DATA:-}
else
    data=$(sim get_app_container "$id" data)
fi
data=${data%/}
[[ -d "$data" && "${data%/*}" == *"/$DRIVE_SIMULATOR/data/Containers/Data/Application" ]] || exit 1
cache="$data/Library/Caches"
mkdir -p "$cache"
install -m 600 "$1" "$cache/loopback.json"
launch() { SIMCTL_CHILD_DRIVE_SIMULATION=1 SIMCTL_CHILD_DRIVE_PHONE="$DRIVE_PHONE" sim launch "$id"; }
step=launch
launch
if [[ "$DRIVE_PHONE" == duo ]]; then
    echo "Duo launch finished $((SECONDS - ready))s after boot"
fi
last=
end=$((SECONDS + 390))
while (( SECONDS < end )); do
    progress=
    if [[ -f "$cache/progress" ]]; then progress=$(cat "$cache/progress"); fi
    case "$progress" in
        display)
            # The test app is now awake. The first devicectl query can be
            # slow on a new simulator, so finish it before the first shot.
            step="wait for display"
            [[ "$DRIVE_PHONE" == duo ]] || exit 1
            if [[ ! -f "$cache/display-ready" ]]; then
                started=$SECONDS
                python3 -B "$(dirname "$0")/duo.py" --wait-active
                touch "$cache/display-ready"
                end=$((end + SECONDS - started))
            fi
            ;;
        "capture "*)
            name=${progress#capture }
            [[ "$name" =~ ^[a-z-]+$ ]] || exit 1
            if [[ "$last" != "$name" ]]; then
                image="$DRIVE_IOS_SCREENSHOTS/$DRIVE_PHONE-$name.png"
                step="capture $name"
                started=$SECONDS
                if [[ "$DRIVE_PHONE" == duo || "$DRIVE_PHONE" == duo-inner ]]; then
                    python3 -B "$(dirname "$0")/duo.py" "$image"
                else
                    sim io screenshot --type=png "$image"
                fi
                step="check screenshot $name"
                test -s "$image"
                step="acknowledge screenshot $name"
                touch "$cache/captured-$name"
                elapsed=$((SECONDS - started))
                # Keep the navigation budget independent of time spent in
                # host tools. The app bounds each capture (240s on Duo, 90s
                # on the other devices). The Rust fixture bounds the whole
                # run, including captures.
                end=$((end + elapsed))
                if (( elapsed >= 10 )); then
                    echo "$DRIVE_PHONE $name screenshot took ${elapsed}s"
                fi
                last=$name
                step="waiting after $name"
            fi
            ;;
        "media "*)
            step="check media playback"
            if [[ ! -f "$cache/measured" ]]; then
                [[ "$progress" =~ ^media\ [0-9]+\ [0-9]+\ [0-9]+$ ]] || exit 1
                echo "$DRIVE_PHONE playback bytes before seek, after seek, total: $progress"
                touch "$cache/measured"
            fi
            ;;
        "failed "*)
            step="app check after ${last:-launch}"
            label=${progress%%$'\n'*}
            stage_format='^failed [a-z0-9 -]{1,80}$'
            if [[ "$progress" == *$'\n'* && "$label" =~ $stage_format ]]; then
                step=$label
            fi
            if [[ "${GITHUB_ACTIONS:-}" != true ]]; then echo "$progress" >&2; fi
            exit 1
            ;;
        restart)
            step=relaunch
            sim terminate "$id"
            rm "$cache/progress"
            launch
            ;;
        done)
            step="terminate simulator app"
            sim terminate "$id"
            echo "Verified $DRIVE_PHONE including relaunch, draft recovery, offline read and sign-out"
            exit 0
            ;;
    esac
    sleep 0.25
done
step="timed out after ${last:-launch}"
echo "iOS exercise $step" >&2
exit 1
