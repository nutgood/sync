#!/bin/sh
# Consistent offline backup and empty-project restore for compose.yaml.
set -eu
umask 077

fail() {
    echo "$*" >&2
    exit 1
}

[ "$#" -eq 2 ] || fail "Usage: $0 backup|restore DIRECTORY"
case "$2" in
    /*) archive=$2 ;;
    *) archive=$PWD/$2 ;;
esac
root=$(CDPATH='' cd -- "$(dirname "$0")/../.." && pwd)
cd "$root"
stack() {
    if [ -n "${COMPOSE_PROJECT_NAME:-}" ]; then
        set -- --project-name "$COMPOSE_PROJECT_NAME" "$@"
    fi
    docker compose -f "$root/compose.yaml" "$@"
}
db() {
    stack exec -T --user postgres postgres "$@"
}
objects() {
    executable=$1
    shift
    stack run --rm -T --no-deps --workdir /app/drive-data --entrypoint "$executable" drive "$@"
}
checksums() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$@"
    else
        shasum -a 256 "$@"
    fi
}
command -v sha256sum >/dev/null 2>&1 || command -v shasum >/dev/null 2>&1 || fail "Install sha256sum or shasum"
running=$(stack ps --status running -q drive)

case "$1" in
    backup)
        [ -n "$running" ] || fail "Start Drive before backing up this project."
        mkdir -m 700 "$archive" || fail "Use a new backup directory."
        db pg_isready -q -d sync || fail "PostgreSQL is unavailable."
        resume() {
            echo "Restarting Drive." >&2
            stack start --wait --wait-timeout 120 drive
        }
        trap resume EXIT
        trap 'exit 1' HUP INT TERM
        stack stop --timeout 60 drive
        [ -z "$(stack ps --status running -q drive)" ] || fail "Drive is still running."
        db pg_dump --format=custom --no-acl --no-owner -d sync > "$archive/metadata.dump"
        objects tar -cf - . > "$archive/objects.tar"
        resume
        trap - EXIT HUP INT TERM
        (
            cd "$archive"
            checksums metadata.dump objects.tar > SHA256SUMS.tmp
            mv SHA256SUMS.tmp SHA256SUMS
        )
        echo "Backup complete. Store the directory and your deployment settings privately."
        ;;
    restore)
        [ -z "$running" ] || fail "Drive is running. Restore to a new Compose project."
        (
            cd "$archive"
            # Verify only the two expected files. Never follow paths from a manifest.
            [ -s metadata.dump ] && [ -s objects.tar ] && [ -f SHA256SUMS ] || fail "Incomplete backup."
            actual=$(checksums metadata.dump objects.tar)
            [ "$actual" = "$(cat SHA256SUMS)" ] || fail "Backup checksum mismatch."
        )
        stack up --wait -d postgres
        count=$(db psql -XAtq -v ON_ERROR_STOP=1 -d sync -c \
            "SELECT count(*) FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname NOT LIKE 'pg_%' AND n.nspname <> 'information_schema'")
        [ "$count" = 0 ] || fail "The target database contains objects. Use a new project."
        # Evaluate the directory check in the container.
        # shellcheck disable=SC2016
        objects sh -ec 'test -z "$(ls -A /app/drive-data)"' || fail "The target object volume must be empty."
        objects tar --no-same-owner --keep-old-files -xf - < "$archive/objects.tar"
        db pg_restore --no-owner --no-acl --single-transaction --exit-on-error --role=sync -d sync < "$archive/metadata.dump"
        echo "Restored both stores. Check the public origin, secrets and backup configuration before starting Drive."
        ;;
    *) fail "Usage: $0 backup|restore DIRECTORY" ;;
esac
