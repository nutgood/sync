#!/bin/bash
# Build for the current Mac. Nothing is installed or launched.
set -euo pipefail
cd "$(dirname "$0")/.."
export DEVELOPER_DIR="${DEVELOPER_DIR:-/Applications/Xcode.app/Contents/Developer}"
jobs=${JOBS:-6}
out="$PWD/macOS/build"
mkdir -p "$out" "${CARGO_TARGET_DIR:-target}"
CARGO_TARGET_DIR="$(cd "${CARGO_TARGET_DIR:-target}" && pwd -P)"
export CARGO_TARGET_DIR
# shellcheck source=macOS/scripts/build-common.sh
source macOS/scripts/build-common.sh
drive_mac_sdk
drive_mac_cargo drive-desktop
swift build --package-path macOS --sdk "$SDKROOT" --configuration release -j "$jobs" --product Drive
swift build --package-path macOS --sdk "$SDKROOT" --configuration release -j "$jobs" --product DriveFileProvider
swift_bin=$(swift build --package-path macOS --sdk "$SDKROOT" --configuration release --show-bin-path)
stage=$(mktemp -d "$out/.pack.XXXXXXXX")
trap 'rm -rf "$stage"' EXIT
app="$stage/install/Drive.app"
bundle="$app/Contents"
mkdir -p "$bundle/MacOS" "$bundle/Helpers" "$bundle/Resources"
install -m 755 "$swift_bin/Drive" "$bundle/MacOS/Drive"
install -m 755 "$CARGO_TARGET_DIR/release/drive-desktop" "$bundle/Helpers/drive-desktop"
install -m 644 macOS/Resources/Info.plist "$bundle/Info.plist"
provider="$bundle/PlugIns/DriveFileProvider.appex"
mkdir -p "$provider/Contents/MacOS"
install -m 755 "$swift_bin/DriveFileProvider" "$provider/Contents/MacOS/DriveFileProvider"
install -m 644 macOS/Resources/Provider.plist "$provider/Contents/Info.plist"
plutil -lint "$provider/Contents/Info.plist" macOS/Resources/Provider.entitlements
[[ "$(plutil -extract CFBundleVersion raw "$bundle/Info.plist")" == "$(plutil -extract CFBundleVersion raw "$provider/Contents/Info.plist")" ]]
plutil -lint "$bundle/Info.plist"
[[ "$(plutil -extract LSMinimumSystemVersion raw "$bundle/Info.plist")" == "$MACOSX_DEPLOYMENT_TARGET" ]]
install -m 644 LICENSE.md "$bundle/Resources/LICENSE.md"
rust_host=$(rustc -vV | awk '/^host:/ {print $2}')
python3 -B scripts/macos-notices.py "$bundle/Resources" --target "$rust_host"
swift macOS/scripts/icon.swift drive/src/art/mark.svg "$stage/Drive.iconset"
iconutil -c icns "$stage/Drive.iconset" -o "$bundle/Resources/Drive.icns"

drive_mac_strip "$bundle/MacOS/Drive"
drive_mac_strip "$bundle/Helpers/drive-desktop"
drive_mac_verify_target "$bundle/MacOS/Drive"
drive_mac_verify_target "$bundle/Helpers/drive-desktop"
drive_mac_strip "$provider/Contents/MacOS/DriveFileProvider"
drive_mac_verify_target "$provider/Contents/MacOS/DriveFileProvider"
drive_mac_sign --entitlements macOS/Resources/Provider.entitlements "$provider"
drive_mac_sign --identifier org.fsync.drive.mac.helper "$bundle/Helpers/drive-desktop"
drive_mac_sign "$app"
codesign --verify --deep --strict --verbose=2 "$app"
ln -s /Applications "$stage/install/Applications"
name="Drive-$(uname -m)"
ditto -c -k --sequesterRsrc --keepParent "$app" "$stage/$name.zip"
hdiutil create -quiet -format UDZO -ov -volname "Drive" -srcfolder "$stage/install" "$stage/$name.dmg"
hdiutil verify "$stage/$name.dmg"
# Replace only artifacts in this script's disposable build directory.
rm -rf "$out/Drive.app"
mv "$app" "$out/Drive.app"
mv "$stage/$name.dmg" "$stage/$name.zip" "$out/"
(cd "$out" && shasum -a 256 "$name.dmg" "$name.zip" | tee "$name.sha256")
if [[ "${DRIVE_SIGN_IDENTITY:--}" == "-" ]]; then
    printf '%s\n' "Ad hoc local build. This app has not been notarized."
fi
printf 'Built %s/Drive.app\n' "$out"
