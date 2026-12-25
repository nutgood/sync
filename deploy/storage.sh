#!/bin/sh
# Shared backup format for PostgreSQL deployments. The caller supplies
# fail, db and objects. Run only with all application writers stopped.
checksums() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$@"
    else
        shasum -a 256 "$@"
    fi
}
command -v sha256sum >/dev/null 2>&1 || command -v shasum >/dev/null 2>&1 || fail "Install sha256sum or shasum"

# File installations pair their volume with Table::Host (66), storage/volume.
# Match the same 32 bytes as the server. A marker from a different volume
# can be well formed even when the wrong mount was supplied for maintenance.
check_volume_pair() {
    # A Helm values reset or a missing Compose overlay can hide a pool
    # whose current or retired generations still live outside this volume.
    # Check every registry version by key range, without reading credentials.
    extra=$(db psql -XAtq -v ON_ERROR_STOP=1 -d sync -c \
        "SELECT EXISTS (SELECT 1 FROM fsync_kv WHERE t = 66
         AND k >= convert_to('storage/pool/','UTF8') AND k < convert_to('storage/pool0','UTF8'))")
    [ "$extra" = f ] || fail "Metadata refers to named storage pools. Back up and restore all stores together. See docs/space-storage.md."
    expected=$(db psql -XAtq -v ON_ERROR_STOP=1 -d sync -c \
        "SELECT encode(sha256(v),'hex') FROM fsync_kv
         WHERE t = 66 AND k = convert_to('storage/volume','UTF8') AND octet_length(v) = 32")
    actual=$(objects sha256sum postgres-volume) || fail "Missing PostgreSQL volume marker."
    [ -n "$expected" ] && [ "${actual%% *}" = "$expected" ] || \
        fail "PostgreSQL and the object volume do not match. Check the database and volume before continuing."
}

dump_pair() {
    check_volume_pair
    # Recreate the unlogged tables empty. Old tickets, replica events and
    # physical lock rows do not belong to the recovered installation.
    db pg_dump --format=custom --no-acl --no-owner --no-unlogged-table-data \
        -d sync > "$1/metadata.dump"
    objects tar -cf - . > "$1/objects.tar"
}

finish_pair() (
    cd "$1" || exit 1
    checksums metadata.dump objects.tar > SHA256SUMS.tmp
    mv SHA256SUMS.tmp SHA256SUMS
)

verify_pair() (
    cd "$1" || exit 1
    # Never follow paths supplied by a checksum manifest.
    for part in metadata.dump objects.tar SHA256SUMS; do
        [ -f "$part" ] && [ -s "$part" ] && [ ! -L "$part" ] || fail "Incomplete backup."
    done
    actual=$(checksums metadata.dump objects.tar)
    [ "$actual" = "$(cat SHA256SUMS)" ] || fail "Backup checksum mismatch."
)

restore_pair() {
    count=$(db psql -XAtq -v ON_ERROR_STOP=1 -d sync -c \
        "SELECT count(*) FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname NOT LIKE 'pg_%' AND n.nspname <> 'information_schema'")
    [ "$count" = 0 ] || fail "The target database contains objects. Use a new database."
    # Evaluate the directory check in the container.
    # shellcheck disable=SC2016
    objects sh -ec 'files=$(ls -A .) && test -z "$files"' || fail "The target object volume must be empty."
    objects tar --no-same-owner --keep-old-files -xf - < "$1/objects.tar"
    objects test -s postgres-volume || fail "Missing PostgreSQL volume marker."
    db pg_restore --no-owner --no-acl --single-transaction --exit-on-error --role=sync -d sync < "$1/metadata.dump"
    check_volume_pair
}
