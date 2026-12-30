#!/bin/bash
# Build and verify a portable, ad hoc signed Simulator archive.
set -euo pipefail
cd "$(dirname "$0")/.."

DRIVE_IOS_TEST=0 ./iOS/build.sh simulator
product=iOS/build/Build/Products/Release-iphonesimulator/Drive.app
stage=$(mktemp -d "$PWD/iOS/build/package.XXXXXXXX")
trap 'rm -rf "$stage"' EXIT
bundle="$stage/Drive-Simulator"
name=Drive-iOS-arm64-Simulator.zip
mkdir "$bundle" "$stage/verify"
ditto --norsrc "$product" "$bundle/Drive.app"
cp LICENSE.md iOS/README.md "$bundle"
python3 -B scripts/macos-notices.py "$bundle" --target aarch64-apple-ios-sim

ditto -c -k --norsrc --keepParent "$bundle" "$stage/$name"
ditto -x -k "$stage/$name" "$stage/verify"
checked="$stage/verify/Drive-Simulator"
codesign --verify --strict "$checked/Drive.app"
diff -r "$bundle" "$checked"
(cd "$stage" && shasum -a 256 "$name" > "$name.sha256") || exit "$?"
mv "$stage/$name" "$stage/$name.sha256" iOS/build/
(cd iOS/build && shasum -a 256 -c "$name.sha256") || exit "$?"
echo "iOS/build/$name"
