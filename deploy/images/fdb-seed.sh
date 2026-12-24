#!/bin/sh
# The native client rewrites its cluster file after coordinator changes.
# Keep its private learned copy until the operator changes the seed.
set -eu
umask 077
seed=${1:?input cluster file}
dir=${2:?private working directory}
mode=${3:-tls}
case "$mode" in tls|plain) ;; *) exit 2 ;; esac

check_file() {
    # Require every address on the active connection line to use the
    # configured transport. Never print the connection string on errors.
    awk -v mode="$mode" '
        { sub(/#.*/, ""); gsub(/[[:space:]]/, "") }
        !length { next }
        {
            lines++
            if (split($0, fields, "@") != 2 || !length(fields[1])) bad=1
            n=split(fields[2], addresses, ",")
            if (!n) bad=1
            for (i=1; i<=n; i++) {
                if (mode == "tls" && addresses[i] !~ /:[0-9]+:tls$/) bad=1
                if (mode == "plain" && addresses[i] !~ /:[0-9]+$/) bad=1
            }
        }
        END { exit (lines != 1 || bad) }
    ' "$1" || { echo "Invalid FoundationDB connection file or transport" >&2; exit 1; }
}

test -s "$seed"
mkdir -p "$dir"
temp=$(mktemp -d "$dir/init.XXXXXXXX")
trap 'rm -rf "$temp"' EXIT
cat "$seed" >"$temp/cluster"
check_file "$temp/cluster"
sha256sum <"$temp/cluster" >"$temp/seed"
if [ ! -s "$dir/fdb.cluster" ] || [ ! -s "$dir/seed" ] || [ "$(cat "$temp/seed")" != "$(cat "$dir/seed")" ]; then
    mv "$temp/cluster" "$dir/fdb.cluster"
    mv "$temp/seed" "$dir/seed"
fi
check_file "$dir/fdb.cluster"
