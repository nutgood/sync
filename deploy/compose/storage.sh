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
# This helper pairs a PostgreSQL dump with a persistent file volume. A
# container created with the S3 overlay has only disposable scratch files.
# Inspect the actual project even when called without its overlay arguments.
no_files() {
    fail "This project uses S3. Back up or restore the metadata database and bucket together. See docs/object-storage.md."
}
[ -z "${FSYNC_S3_BUCKET:-}" ] || no_files
external_storage() {
    fail "One file volume cannot capture named pools or legacy libraries. Pair the database, all pools, native roots and indexes. See docs/space-storage.md."
}
[ -z "${SYNC_POOL_CONFIG_DIR:-}${SYNC_POOL_ROOT:-}${FSYNC_STORAGE_FILE:-}${SYNC_LIBRARY_CONFIG:-}${FSYNC_FILESYSTEM_SPACES_FILE:-}" ] || external_storage
containers=$(stack ps --all --quiet drive)
for id in $containers; do
    storage=$(docker inspect -f '{{index .Config.Labels "org.nutgood.sync.storage"}}' "$id")
    [ "$storage" != s3 ] || no_files
    # Also detect previous releases and operator overlays without the label.
    # Only emit the matching names. Never print the container environment.
    extra=$(docker inspect -f '{{if or (eq (index .Config.Labels "org.nutgood.sync.named-pools") "true") (eq (index .Config.Labels "org.nutgood.sync.legacy-libraries") "true")}}external{{end}}{{range .Config.Env}}{{if or (eq (index (split . "=") 0) "FSYNC_STORAGE_FILE") (eq (index (split . "=") 0) "FSYNC_FILESYSTEM_SPACES_FILE")}}external{{end}}{{end}}' "$id")
    [ -z "$extra" ] || external_storage
done
running=$(stack ps --status running -q drive)

case "$1" in
    backup)
        case "${SYNC_BACKUP_KEEP_STOPPED:-false}" in
            true|false) ;;
            *) fail "SYNC_BACKUP_KEEP_STOPPED must be true or false." ;;
        esac
        [ -n "$running" ] || fail "Start Drive before backing up this project."
        case "$running" in
            *[[:space:]]*) fail "A file backup requires exactly one running Drive container." ;;
        esac
        mkdir -m 700 "$archive" || fail "Use a new backup directory."
        db pg_isready -q -d sync || fail "PostgreSQL is unavailable."
        resume() {
            # Run at most once, including when a start or health check fails.
            trap - EXIT
            echo "Restarting Drive." >&2
            # Older Compose releases lack 'start --wait'. Resume only the
            # original container, keeping its image, mounts and environment.
            docker start "$running" >/dev/null || fail "Could not restart Drive."
            deadline=$(($(date +%s) + 120))
            while [ "$(date +%s)" -lt "$deadline" ]; do
                state=$(docker inspect -f '{{.State.Status}} {{with .State.Health}}{{.Status}}{{end}}' "$running")
                case "$state" in
                    "running healthy") return 0 ;;
                    "running starting"|restarting*) sleep 1 ;;
                    *) fail "Drive did not recover after backup ($state). Check its logs." ;;
                esac
            done
            fail "Drive did not become healthy within 120 seconds after backup."
        }
        if [ "${SYNC_BACKUP_KEEP_STOPPED:-false}" = true ]; then
            echo "Leaving the API stopped after the backup, including on failure." >&2
        else
            trap resume EXIT
        fi
        trap 'exit 1' HUP INT TERM
        stack stop --timeout 60 drive
        [ -z "$(stack ps --status running -q drive)" ] || fail "Drive is still running."
        dump_pair "$archive"
        if [ "${SYNC_BACKUP_KEEP_STOPPED:-false}" != true ]; then resume; fi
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
