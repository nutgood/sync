#!/bin/bash
# Build for the current Mac. Nothing is installed or launched.
set -euo pipefail
cd "$(dirname "$0")/.."
export DEVELOPER_DIR="${DEVELOPER_DIR:-/Applications/Xcode.app/Contents/Developer}"
export MACOSX_DEPLOYMENT_TARGET=14.0
jobs=${JOBS:-6}
out="$PWD/macOS/build"
mkdir -p "$out" "${CARGO_TARGET_DIR:-target}"
CARGO_TARGET_DIR="$(cd "${CARGO_TARGET_DIR:-target}" && pwd -P)"
export CARGO_TARGET_DIR
# Rust panic locations can contain absolute paths from crates and build
# scripts. Keep diagnostic filenames while removing builder-specific prefixes.
flags=${RUSTFLAGS:-}
flags=${CARGO_ENCODED_RUSTFLAGS:-${flags// /$'\x1f'}}
for prefix in "$HOME" "$PWD" "${CARGO_HOME:-$HOME/.cargo}" "$CARGO_TARGET_DIR"; do
    flags="${flags:+$flags$'\x1f'}--remap-path-prefix=$prefix=/build"
done
CARGO_ENCODED_RUSTFLAGS="$flags" cargo build --locked --release -j "$jobs" -p drive-desktop
swift build --package-path macOS --configuration release -j "$jobs" --product Drive
swift_bin=$(swift build --package-path macOS --configuration release --show-bin-path)
stage=$(mktemp -d "$out/.pack.XXXXXXXX")
trap 'rm -rf "$stage"' EXIT
app="$stage/install/Drive.app"
bundle="$app/Contents"
mkdir -p "$bundle/MacOS" "$bundle/Helpers" "$bundle/Resources"
install -m 755 "$swift_bin/Drive" "$bundle/MacOS/Drive"
install -m 755 "$CARGO_TARGET_DIR/release/drive-desktop" "$bundle/Helpers/drive-desktop"
install -m 644 macOS/Resources/Info.plist "$bundle/Info.plist"
plutil -lint "$bundle/Info.plist"
install -m 644 LICENSE.md "$bundle/Resources/LICENSE.md"
rust_host=$(rustc -vV | awk '/^host:/ {print $2}')
python3 -B scripts/macos-notices.py "$bundle/Resources" --target "$rust_host"
swift macOS/scripts/icon.swift drive/src/art/mark.svg "$stage/Drive.iconset"
iconutil -c icns "$stage/Drive.iconset" -o "$bundle/Resources/Drive.icns"

# Remove linker debugging paths and Xcode-only runpaths before signing.
for binary in "$bundle/MacOS/Drive" "$bundle/Helpers/drive-desktop"; do
    xcrun strip -S -x "$binary"
    while IFS= read -r entry; do
        case "$entry" in
            "$DEVELOPER_DIR"/*|/Library/Developer/*)
                xcrun install_name_tool -delete_rpath "$entry" "$binary" ;;
        esac
    done < <(otool -l "$binary" | awk '$1 == "cmd" {rpath=($2 == "LC_RPATH")} rpath && $1=="path" {
        sub(/^[[:space:]]*path /, ""); sub(/ \(offset [0-9]+\)$/, ""); print
    }')
    if LC_ALL=C grep -aFq "$HOME/" "$binary"; then
        printf 'Unexpected build path in %s\n' "${binary##*/}" >&2
        exit 1
    fi
done

identity=${DRIVE_SIGN_IDENTITY:--}
sign=(--force --options runtime --sign "$identity")
if [[ "$identity" == "-" ]]; then
    sign+=(--timestamp=none)
else
    sign+=(--timestamp)
fi
codesign "${sign[@]}" --identifier org.fsync.drive.mac.helper "$bundle/Helpers/drive-desktop"
codesign "${sign[@]}" "$app"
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
if [[ "$identity" == "-" ]]; then
    printf '%s\n' "Ad hoc local build. This app has not been notarized."
fi
printf 'Built %s/Drive.app\n' "$out"
