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
    if [ -n "${SYNC_NFS_VOLUME:-}" ]; then
        set -- -f "$root/deploy/compose/nfs.yaml" "$@"
    fi
    if [ "${SYNC_COMPOSE_SPLIT:-false}" = true ]; then
        set -- -f "$root/deploy/compose/split.yaml" "$@"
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
# shellcheck source=deploy/storage.sh
. "$root/deploy/storage.sh"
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
        dump_pair "$archive"
        resume
        trap - EXIT HUP INT TERM
        finish_pair "$archive"
        echo "Backup complete. Store the directory and your deployment settings privately."
        ;;
    restore)
        [ -z "$running" ] || fail "Drive is running. Restore to a new Compose project."
        verify_pair "$archive"
        stack up --wait -d postgres
        restore_pair "$archive"
        echo "Restored both stores. Check the public origin, secrets and backup configuration before starting Drive."
        ;;
    *) fail "Usage: $0 backup|restore DIRECTORY" ;;
esac
