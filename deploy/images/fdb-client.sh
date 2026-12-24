#!/bin/sh
# Install only the native client and its upstream license in a build stage.
set -eu
arch=${1:?target architecture}
dest=${2:?output directory}
case "$arch" in
    amd64)
        lib=libfdb_c.x86_64.so
        digest=0a3bf7cbc4b95e47571976e282c01ef819cbecd4feb26786650e58155c744fd4
        ;;
    arm64)
        lib=libfdb_c.aarch64.so
        digest=727c69ff405dee4cec5f7377d84629da5e619503726f0efe0ae2665cf5269f28
        ;;
    *)
        echo "The FoundationDB image requires amd64 or arm64." >&2
        exit 1
        ;;
esac

fetch() {
    curl --proto '=https' -fsSL --retry 4 --max-time 180 "$1" -o "$2"
    printf '%s  %s\n' "$3" "$2" | sha256sum -c -
    chmod 0644 "$2"
}

mkdir -p "$dest"
fetch "https://github.com/apple/foundationdb/releases/download/7.4.8/$lib" \
    "$dest/libfdb_c.so" "$digest"
fetch https://raw.githubusercontent.com/apple/foundationdb/7.4.8/LICENSE \
    "$dest/LICENSE" 2f841c1cd8c117763475eb8317f4a4afa0172212f8684a84c38fb937a8c1b220
