#!/bin/sh
# The official image runs this once, on an empty data volume. Use a
# separate unprivileged role and avoid putting the password on a command line.
(
    set -eu
    psql -X -v ON_ERROR_STOP=1 --username "$POSTGRES_USER" --dbname "$POSTGRES_DB" <<'SQL'
\set app_password `cat /run/sync/app/password`
CREATE ROLE sync LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION PASSWORD :'app_password';
CREATE DATABASE sync OWNER sync;
REVOKE CONNECT ON DATABASE sync FROM PUBLIC;
GRANT CONNECT ON DATABASE sync TO sync;
SQL
)
