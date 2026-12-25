#!/bin/bash
# Explicit, interactive-desktop integration test. Never called by test.sh.
# Use a unique bundle ID and only remove the matching disposable domain.
set -euo pipefail
if [[ $# != 1 || $1 != --temporary-domain ]]; then
    echo "Run $0 --temporary-domain to briefly add a disposable Finder location." >&2
    exit 2
fi
cd "$(dirname "$0")/.."
export DEVELOPER_DIR="${DEVELOPER_DIR:-/Applications/Xcode.app/Contents/Developer}"
source macOS/scripts/build-common.sh
drive_mac_sdk
export DRIVE_SIGN_IDENTITY=-
jobs=${JOBS:-6}
export CARGO_TARGET_DIR="$(cd "${CARGO_TARGET_DIR:-target}" && pwd -P)"
export DRIVE_BIN="$CARGO_TARGET_DIR/debug/drive"
cargo build --locked -p drive -j "$jobs"
swift build --package-path macOS --sdk "$SDKROOT" -j "$jobs" --product FinderProbe
bin=$(swift build --package-path macOS --sdk "$SDKROOT" --show-bin-path)
stage=$(mktemp -d "$CARGO_TARGET_DIR/drive-probe.XXXXXXXX")
app="$stage/FinderProbe.app"
contents="$app/Contents"
extension="$contents/PlugIns/DriveFileProvider.appex"
id="org.fsync.probe.$(uuidgen)"
register=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister
export DRIVE_FINDER_PROBE="$contents/MacOS/FinderProbe"
registered=false
finish() {
    if $registered; then
        if ! "$DRIVE_FINDER_PROBE" --cleanup; then
            echo "Could not verify removal. Keep $app and retry '$DRIVE_FINDER_PROBE' --cleanup." >&2
            exit 1
        fi
        "$register" -u "$app"
    fi
    rm -rf "$stage"
}
trap finish EXIT
# Use the shipped provider and worker without touching the installed app,
# its sign-in URL registration, profile, Keychain or previously pinned files.
ditto macOS/build/Drive.app "$app"
rm "$contents/MacOS/Drive"
install -m 755 "$bin/FinderProbe" "$DRIVE_FINDER_PROBE"
plutil -remove CFBundleURLTypes "$contents/Info.plist"
plutil -replace CFBundleExecutable -string FinderProbe "$contents/Info.plist"
plutil -replace CFBundleIdentifier -string "$id" "$contents/Info.plist"
plutil -replace CFBundleName -string FinderProbe "$contents/Info.plist"
plutil -replace CFBundleDisplayName -string "Drive test" "$contents/Info.plist"
plutil -insert LSUIElement -bool true "$contents/Info.plist"
plutil -replace CFBundleIdentifier -string "$id.provider" "$extension/Contents/Info.plist"
plutil -replace CFBundleDisplayName -string "Drive test" "$extension/Contents/Info.plist"
drive_mac_sign --entitlements macOS/Resources/Provider.entitlements "$extension"
drive_mac_sign "$app"
codesign --verify --deep --strict "$app"
"$register" -f "$app"
registered=true
cargo test --locked -j "$jobs" -p drive-desktop --lib native_mac_finder -- --ignored --nocapture
