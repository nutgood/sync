#!/bin/bash
# Build locally without an Apple account. Install simulator builds by UDID.
set -euo pipefail
cd "$(dirname "$0")/.."
export DEVELOPER_DIR="${DEVELOPER_DIR:-/Applications/Xcode.app/Contents/Developer}"
case "${1:-simulator}" in
    simulator) destination='generic/platform=iOS Simulator'; sdk=iphonesimulator ;;
    device) destination='generic/platform=iOS'; sdk=iphoneos ;;
    *) echo "Usage: $0 [simulator|device]" >&2; exit 1 ;;
esac
sdk_version=$(xcrun --sdk "$sdk" --show-sdk-version)
(( ${sdk_version%%.*} >= 27 )) || { echo "Install Xcode 27 or newer." >&2; exit 1; }
config=Release
flags=("SWIFT_ACTIVE_COMPILATION_CONDITIONS=")
if [[ ${DRIVE_IOS_TEST:-0} == 1 ]]; then
    [[ $sdk == iphonesimulator ]] || { echo "The fixture requires a simulator." >&2; exit 1; }
    config=Debug
    flags=("SWIFT_ACTIVE_COMPILATION_CONDITIONS=DEBUG DRIVE_TEST")
fi
for key in RUSTUP_HOME RUSTUP_TOOLCHAIN RUSTUP_AUTO_INSTALL; do
    if [[ -n ${!key:-} ]]; then flags+=("$key=${!key}"); fi
done
derived="$PWD/iOS/build"
xcodebuild -project iOS/Drive.xcodeproj -scheme Drive -configuration "$config" \
    -destination "$destination" -derivedDataPath "$derived" \
    -jobs "${JOBS:-6}" CODE_SIGNING_ALLOWED=NO \
    "DRIVE_RUST_DIR=${DRIVE_IOS_TARGET_DIR:-$PWD/target/drive-ios}" "${flags[@]}" build
app="$derived/Build/Products/$config-$sdk/Drive.app"
test -x "$app/Drive"
xcrun vtool -show-build "$app/Drive"
if [[ $config == Release ]]; then
    xcrun strip -S -x "$app/Drive"
    if LC_ALL=C grep -aFq "$HOME/" "$app/Drive"; then
        echo "Unexpected build path in Drive" >&2
        exit 1
    fi
fi
if [[ "$sdk" == iphonesimulator ]]; then
    codesign --force --sign - --timestamp=none "$app"
    codesign --verify --strict "$app"
fi
echo "$app"
