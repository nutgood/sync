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
# shellcheck source=macOS/scripts/build-common.sh
source macOS/scripts/build-common.sh
drive_mac_sdk
export DRIVE_SIGN_IDENTITY=-
jobs=${JOBS:-6}
CARGO_TARGET_DIR="$(cd "${CARGO_TARGET_DIR:-target}" && pwd -P)"
export CARGO_TARGET_DIR
export DRIVE_BIN="$CARGO_TARGET_DIR/debug/drive"
cargo build --locked -p drive -j "$jobs"
# Build and verify the selection before registering anything. Keep the
# interactive run attached to the terminal so its progress stays visible.
finder_test=auth::interop::native_mac_finder
runner=(cargo test --locked -j "$jobs" -p drive-desktop --lib -- --ignored --exact "$finder_test")
listing=$("${runner[@]}" --list --color never)
if ! grep -Fxq "$finder_test: test" <<< "$listing"; then
    echo "Missing Finder integration test: $finder_test" >&2
    exit 1
fi
drive_mac_swift build -j "$jobs" --product FinderProbe
bin=$(drive_mac_swift build --show-bin-path)
stage=$(mktemp -d "$CARGO_TARGET_DIR/drive-probe.XXXXXXXX")
app="$stage/FinderProbe.app"
contents="$app/Contents"
extension="$contents/PlugIns/DriveFileProvider.appex"
id="org.fsync.probe.$(uuidgen)"
name="Drive test ${id: -8}"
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
plutil -replace CFBundleDisplayName -string "$name" "$contents/Info.plist"
plutil -insert LSUIElement -bool true "$contents/Info.plist"
plutil -replace CFBundleIdentifier -string "$id.provider" "$extension/Contents/Info.plist"
plutil -replace CFBundleDisplayName -string "$name" "$extension/Contents/Info.plist"
drive_mac_sign --entitlements macOS/Resources/Provider.entitlements "$extension"
drive_mac_sign "$app"
codesign --verify --deep --strict "$app"
echo "Temporary File Provider: $name. Keep System Settings → General → Login Items & Extensions → File Providers open."
"$register" -f "$app"
registered=true
"${runner[@]}" --nocapture
