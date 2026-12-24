#!/bin/sh
# Runs as the same unprivileged UID as Drive. The two PostgreSQL password
# volumes are separate so the application never sees a database owner key.
set -eu
umask 077
operator=/run/sync/admin
owner=/run/sync/postgres/password
client=/run/sync/app/password

generate() {
    target=$1
    mode=$2
    if [ ! -e "$target" ]; then
        drive admin-key --out "$target.new"
        chmod "$mode" "$target.new"
        mv "$target.new" "$target"
    fi
    if ! grep -Eq '^[a-f0-9]{64}$' "$target"; then
        echo "Missing or incomplete credential at $target. Restore the matching backup." >&2
        exit 1
    fi
}

case "${1:-init}" in
    init-foundationdb)
        generate "$operator/token" 0600
        ;;
    init)
        # The database and application run under different UIDs. Only the
        # containers that consume a given password mount its read-only volume.
        generate "$owner" 0444
        generate "$client" 0444
        generate "$operator/token" 0600
        ;;
    rotate-admin)
        drive admin-key --out "$operator/token.new"
        mv "$operator/token.new" "$operator/token"
        echo "Restart Drive to apply the new administrator key."
        ;;
    oidc-secret|oidc-ca|admin-oidc-secret|admin-oidc-ca|s3-access-key-id|s3-secret-access-key|s3-session-token|s3-ca|fdb-cluster|fdb-ca|fdb-cert|fdb-key)
        # Accept via stdin. Neither the shell arguments nor Compose need the value.
        cat > "$operator/$1.new"
        if [ ! -s "$operator/$1.new" ]; then
            rm -f "$operator/$1.new"
            echo "Empty input. The previous file is unchanged." >&2
            exit 1
        fi
        mv "$operator/$1.new" "$operator/$1"
        ;;
    *)
        echo "Use init, init-foundationdb, rotate-admin, oidc-secret, oidc-ca, admin-oidc-secret, admin-oidc-ca, s3-access-key-id, s3-secret-access-key, s3-session-token, s3-ca, fdb-cluster, fdb-ca, fdb-cert or fdb-key." >&2
        exit 2
        ;;
esac
