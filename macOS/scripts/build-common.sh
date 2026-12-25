#!/bin/bash
# Shared by the client and the optional standalone demo server.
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
