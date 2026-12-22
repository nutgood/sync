#!/usr/bin/env bash
# ARM64 Rust type checks only. Never use these flags to build a mobile app.
set -euo pipefail

usage() {
    echo "Usage: scripts/portable-check.sh [aarch64-linux-android] [aarch64-apple-ios]"
    echo "Defaults to both targets. Requires cached dependencies and installed Rust targets."
    echo "Checks Rust types only. No mobile SDK, SQLite C compilation, linking or device tests."
}

if [[ ${1:-} == --help ]]; then
    usage
    exit 0
fi
if [[ $# == 0 ]]; then
    set -- aarch64-linux-android aarch64-apple-ios
fi

cd -- "$(dirname -- "$0")/.."
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target/portable-checks}"
for target in "$@"; do
    case "$target" in
        aarch64-linux-android|aarch64-apple-ios) ;;
        *) usage >&2; exit 2 ;;
    esac
    libdir=$(rustc --print target-libdir --target "$target")
    if ! compgen -G "$libdir/libstd-*.rlib" >/dev/null; then
        echo "Missing Rust standard library for $target." >&2
        exit 1
    fi
done

for target in "$@"; do
    echo "Checking $target Rust types only (portable BLAKE3, external SQLite declarations)"
    # libsqlite3-sys 0.41 selects its linked path and uses the bundled Rust
    # declarations. Disable probing the build host for a target SQLite library.
    LIBSQLITE3_SYS_USE_PKG_CONFIG=1 SQLITE3_NO_PKG_CONFIG=1 \
        cargo check --frozen --lib --target "$target" \
        -p fsync-client -p fsync-sqlite \
        --features fsync-crypto/blake3-pure
done
echo "Rust type checks passed. No mobile binary was linked or run."
