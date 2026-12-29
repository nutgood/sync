#!/bin/bash
# Only called from native_ios_roundtrip. The fixture lives in the app's
# disposable sandbox. The test build discards it immediately after reading.
set -euo pipefail
: "${DRIVE_SIMULATOR:?Run iOS/test.sh}"
: "${DRIVE_IOS_SCREENSHOTS:?Run iOS/test.sh}"
: "${DRIVE_PHONE:?Run iOS/test.sh}"
[[ $DRIVE_SIMULATOR =~ ^[A-Fa-f0-9-]{36}$ && -f "$1" ]] || exit 1
id=org.fsync.drive.ios
sim() { xcrun simctl "$1" "$DRIVE_SIMULATOR" "${@:2}"; }
data=$(sim get_app_container "$id" data)
[[ "$data" == *"/$DRIVE_SIMULATOR/data/Containers/Data/Application/"* ]] || exit 1
cache="$data/Library/Caches"
mkdir -p "$cache"
install -m 600 "$1" "$cache/loopback.json"
launch() { SIMCTL_CHILD_DRIVE_SIMULATION=1 sim launch "$id"; }
launch
last=
end=$((SECONDS + 390))
while (( SECONDS < end )); do
    progress=
    if [[ -f "$cache/progress" ]]; then progress=$(cat "$cache/progress"); fi
    case "$progress" in
        "capture "*)
            name=${progress#capture }
            [[ "$name" =~ ^[a-z-]+$ ]] || exit 1
            if [[ "$last" != "$name" ]]; then
                image="$DRIVE_IOS_SCREENSHOTS/$DRIVE_PHONE-$name.png"
                started=$SECONDS
                if [[ "$DRIVE_PHONE" == duo || "$DRIVE_PHONE" == duo-inner ]]; then
                    python3 -B "$(dirname "$0")/duo.py" "$image"
                else
                    sim io screenshot --type=png "$image"
                fi
                test -s "$image"
                touch "$cache/captured-$name"
                elapsed=$((SECONDS - started))
                # Keep the navigation budget independent of time spent in
                # host tools. The app limits each capture to 90 seconds and
                # the Rust fixture bounds the whole run, including captures.
                end=$((end + elapsed))
                if (( elapsed >= 10 )); then
                    echo "$DRIVE_PHONE $name screenshot took ${elapsed}s"
                fi
                last=$name
            fi
            ;;
        "media "*)
            if [[ ! -f "$cache/measured" ]]; then
                [[ "$progress" =~ ^media\ [0-9]+\ [0-9]+\ [0-9]+$ ]] || exit 1
                echo "$DRIVE_PHONE playback bytes before seek, after seek, total: $progress"
                touch "$cache/measured"
            fi
            ;;
        "failed "*) echo "$progress" >&2; exit 1 ;;
        restart)
            sim terminate "$id"
            rm "$cache/progress"
            launch
            ;;
        done)
            sim terminate "$id"
            echo "Verified $DRIVE_PHONE including relaunch, draft recovery, offline read and sign-out"
            exit 0
            ;;
    esac
    sleep 0.25
done
echo "iOS exercise timed out between captures after ${last:-launch}" >&2
exit 1
