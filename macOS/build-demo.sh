#!/usr/bin/env bash
# Package the loopback-only companion separately. Drive.app never starts a
# server. The browser build can run on a different machine from the Mac.
set -euo pipefail
cd "$(dirname "$0")/.."
out="$PWD/macOS/build"
web="$out/demo-web"
mkdir -p "$out"
stage=$(mktemp -d "$out/.demo.XXXXXXXX")
trap 'rm -rf "$stage"' EXIT
MODE=${1:-all}
case "$MODE" in
    all|--web-only)
        ./drive.sh build-web
        mkdir "$stage/web"
        cp -R drive/dist "$stage/web/dist"
        python3 -B scripts/macos-notices.py "$stage/web" --web
        rm -rf "$web"
        mv "$stage/web" "$web"
        if [[ "$MODE" == --web-only ]]; then
            printf 'Browser assets and notices ready in %s\n' "$web"
            exit 0
        fi
        ;;
    --package-only) ;;
    *) printf 'Usage: %s [--web-only | --package-only]\n' "$0" >&2; exit 2 ;;
esac

if [[ "$(uname -s)" != Darwin ]] || [[ ! -f "$web/dist/index.html" || ! -s "$web/WEB-NOTICES.txt" ]]; then
    printf 'Packaging requires a Mac and the demo-web directory from --web-only.\n' >&2
    exit 1
fi
export DEVELOPER_DIR="${DEVELOPER_DIR:-/Applications/Xcode.app/Contents/Developer}"
mkdir -p "${CARGO_TARGET_DIR:-target}"
CARGO_TARGET_DIR="$(cd "${CARGO_TARGET_DIR:-target}" && pwd -P)"
export CARGO_TARGET_DIR
# shellcheck source=macOS/scripts/build-common.sh
source macOS/scripts/build-common.sh
drive_mac_sdk
DRIVE_EMBED_WEB="$web/dist" drive_mac_cargo drive

dir="$stage/Drive Demo"
mkdir "$dir"
install -m 755 "$CARGO_TARGET_DIR/release/drive" "$dir/drive"
install -m 755 "macOS/Resources/Start Drive Demo.command" "$dir/"
install -m 644 macOS/Resources/demo.txt "$dir/README.txt"
install -m 644 LICENSE.md "$web/WEB-NOTICES.txt" "$dir/"
rust_host=$(rustc -vV | awk '/^host:/ {print $2}')
python3 -B scripts/macos-notices.py "$dir" --target "$rust_host" --server
drive_mac_strip "$dir/drive"
drive_mac_verify_target "$dir/drive"
drive_mac_sign --identifier org.fsync.drive.mac.demo "$dir/drive"
codesign --verify --strict "$dir/drive"
name="Drive-Demo-$(uname -m)"
ditto -c -k --sequesterRsrc --keepParent "$dir" "$stage/$name.zip"
mv "$stage/$name.zip" "$out/"
(cd "$out" && shasum -a 256 "$name.zip" | tee "$name.sha256") || exit "$?"
printf 'Built %s/%s.zip\n' "$out" "$name"
