#!/bin/bash
# Shared by the client and the optional standalone demo server.
drive_mac_sdk() {
    local sdk
    SDKROOT=$(xcrun --sdk macosx --show-sdk-path)
    sdk=$(xcrun --sdk macosx --show-sdk-version)
    if [[ ${sdk%%.*} -lt 27 ]]; then
        printf 'Drive requires the macOS 27 SDK or later. Selected SDK is %s.\n' "$sdk" >&2
        return 1
    fi
    export SDKROOT MACOSX_DEPLOYMENT_TARGET=27.0
    printf 'Building with macOS SDK %s for macOS %s or later\n' "$sdk" "$MACOSX_DEPLOYMENT_TARGET"
}

# Pass the SDK path through to Clang at link time. SwiftPM's --sdk by
# itself can stamp the deployment target as the SDK in LC_BUILD_VERSION.
drive_mac_swift() {
    local action=$1
    shift
    local -a compiler=(swift)
    # Some AppKit services resolve the login home independently of HOME
    # while rendering offscreen controls. Keep the real address book out
    # of reach of the test runner and its children on hosts with Seatbelt.
    if [[ "$action" == test && -n "${drive_test_login_home:-}" && -x /usr/bin/sandbox-exec ]]; then
        compiler=(/usr/bin/sandbox-exec
            -D "BOOK=$drive_test_login_home/Library/Application Support/AddressBook"
            -D "CONTACTS=$drive_test_login_home/Library/Contacts"
            -p '(version 1)(allow default)(deny file-read* file-write* (subpath (param "BOOK")) (subpath (param "CONTACTS")))'
            "$(command -v swift)")
    fi
    "${compiler[@]}" "$action" --package-path macOS --sdk "$SDKROOT" \
        -Xswiftc -Xclang-linker -Xswiftc -isysroot \
        -Xswiftc -Xclang-linker -Xswiftc "$SDKROOT" "$@"
}

# Validate the actual load commands. A plist alone does not select the SDK
# that controls AppKit and SwiftUI behavior.
drive_mac_verify_target() {
    local selected
    selected=$(xcrun --sdk macosx --show-sdk-version)
    xcrun vtool -show-build "$1" | awk -v expected="$selected" '
        function normalize(v, a) {
            split(v, a, /\./)
            return a[1] "." (a[2] + 0) "." (a[3] + 0)
        }
        $1 == "platform" { mac = ($2 == "MACOS") }
        $1 == "minos" { minimum = $2 }
        $1 == "sdk" { sdk = $2 }
        END {
            print "Mach-O deployment target", minimum, "SDK", sdk, "(selected " expected ")"
            if (!mac || minimum !~ /^27\.0(\.0)?$/ || sdk + 0 < 27 || normalize(sdk) != normalize(expected)) exit 1
        }'
}

drive_mac_cargo() {
    local flags prefix
    # Rust panic locations can contain absolute paths from crates and build
    # scripts. Keep diagnostic filenames while removing builder-specific prefixes.
    flags=${RUSTFLAGS:-}
    flags=${CARGO_ENCODED_RUSTFLAGS:-${flags// /$'\x1f'}}
    for prefix in "$HOME" "$PWD" "${CARGO_HOME:-$HOME/.cargo}" "$CARGO_TARGET_DIR"; do
        flags="${flags:+$flags$'\x1f'}--remap-path-prefix=$prefix=/build"
    done
    CARGO_ENCODED_RUSTFLAGS="$flags" cargo build --locked --release -j "${JOBS:-6}" -p "$1"
}

# Remove linker debugging paths and Xcode-only runpaths before signing.
drive_mac_strip() {
    local binary=$1 entry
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
}

drive_mac_sign() {
    local identity
    local -a sign
    identity=${DRIVE_SIGN_IDENTITY:--}
    sign=(--force --options runtime --sign "$identity")
    if [[ "$identity" == "-" ]]; then
        sign+=(--timestamp=none)
    else
        sign+=(--timestamp)
    fi
    codesign "${sign[@]}" "$@"
}
