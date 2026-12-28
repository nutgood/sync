#!/bin/sh
# Install only the native client and its upstream license in a build stage.
set -eu
arch=${1:?target architecture}
dest=${2:?output directory}
version=7.4.8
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

mkdir -p "$dest"
# Check the bundled license against its upstream digest before downloading
# the library. Packaging no longer needs a second host for this file.
install -m 0644 "$(dirname "$0")/foundationdb-$version.LICENSE" "$dest/LICENSE"
printf '%s  %s\n' 2f841c1cd8c117763475eb8317f4a4afa0172212f8684a84c38fb937a8c1b220 \
    "$dest/LICENSE" | sha256sum -c -
curl --proto '=https' -fsSL --retry 4 --max-time 180 \
    "https://github.com/apple/foundationdb/releases/download/$version/$lib" -o "$dest/libfdb_c.so"
printf '%s  %s\n' "$digest" "$dest/libfdb_c.so" | sha256sum -c -
chmod 0644 "$dest/libfdb_c.so"
