# PostgreSQL 19

For a new single-host installation with automatic provisioning, use [Docker Compose](../deploy/compose/README.md). For a Kubernetes cluster, use the [CloudNativePG chart](../charts/sync/README.md).

Drive and the standalone Sync API use SQLite by default. Set a database URL to put the account directory, invitations, login grants, sessions, encrypted metadata, namespace usage and protocol logs in PostgreSQL. Both backends implement the same ordered transactions and counters. This choice is independent of SQLite databases synced **by** client applications.

Encrypted chunks still live on a writable, persistent filesystem. Run **one Sync process** per database and volume. The process owns the local chunk locks, workers and live connections. A replicated database improves database availability without making the application horizontally scalable.

## Connect an empty database

Create a dedicated role and a UTF-8 database it owns. The role must be able to create tables in the target schema. It needs no superuser privileges. Restrict network access to the application. Use a private secret file containing the PostgreSQL connection URI, for example `postgresql://sync@db.example.org:5432/sync`. Put the password on its own line in a second file. If your hosting service gives you a full URI including the password, supply only the URI file.

```sh
export FSYNC_DATABASE_URL_FILE=/run/secrets/database-url
export FSYNC_DATABASE_PASSWORD_FILE=/run/secrets/database-password
export FSYNC_DATABASE_CA_FILE=/run/secrets/database-ca.crt
./drive --data /srv/drive --url https://drive.example.org --no-setup
```

Omit the CA setting for certificates issued by a public CA. In another terminal with the same environment, run `./drive --data /srv/drive invite` to issue the first registration link privately. Keep the database settings on every restart and operator command.

| Variable | Meaning |
| --- | --- |
| `FSYNC_DATABASE_URL_FILE` | File containing a connection URI or driver connection string. |
| `FSYNC_DATABASE_URL` | Inline alternative. Avoid embedding passwords in environment variables. |
| `FSYNC_DATABASE_PASSWORD_FILE` | Optional separate password. Supplying the password twice is an error. |
| `FSYNC_DATABASE_CA_FILE` | PEM trust roots for a private CA. The hostname must match the certificate. |
| `FSYNC_DATABASE_POOL_SIZE` | Maximum connections per process, 1–128, default 12. Leave spare capacity for operator commands and maintenance. |

The default requires TLS with server identity verification. The Rust connector also verifies both chain and host for `sslmode=require`. Use `sslmode=disable` only on a trusted isolated network or local socket. A CA file and disabled TLS are incompatible. Changing a connection secret requires a process restart.

Drive requires a writable database endpoint. For a newly provisioned primary you can pass `--wait-for-database 240` to allow up to four minutes for the initial connection. The driver checks that new connections accept writes, including replacements after a failover. Existing in-flight requests can still fail during an outage. Monitor readiness with `drive healthcheck --connect 127.0.0.1:8080`.

For the standalone server, the corresponding configuration is under `[database]` with keys `url_file`, `url`, `password_file`, `ca_file` and `pool_size`. Startup creates the schema inside a transaction protected by an advisory lock. The tables are `fsync_schema`, `fsync_kv` and `fsync_counter`. Values use the same encodings as the SQLite store. Application code performs multi-key changes at serializable isolation with bounded retries for transaction conflicts.

## Move an existing Drive from SQLite

1. Finish syncing devices and **stop Drive**. Back up the full data directory. Keep the exact public URL, build and configuration. Do a rehearsal on a private copy first.
2. Configure an empty destination using the variables above. Check available database space, including transaction log capacity. The copy uses a single transaction and can take a long time on a large instance.
3. Run `./drive --data /srv/drive migrate-postgres`. This copies metadata and counters and leaves chunks in place. Existing SQLite files remain on disk. An older standalone `drive.sqlite3` identity database is imported once at startup. Protect old files and backups as sensitive data.
4. Restart with the same data directory, PostgreSQL settings and public URL. Check a known file from another browser and confirm a new upload survives a restart. Keep the offline backup. The original SQLite files stop receiving updates.

A random `postgres-volume` marker ties the data directory to the database. A missing mount, changed database or missing connection settings stops startup. Keep the marker with the encrypted objects. If an import is interrupted, correct the underlying problem and rerun it with the same database and directory. Never remove the marker to bypass an error. To roll back before accepting further writes, restore the full pre-migration backup in a separate directory with the old settings.

## Back up and recover

Stop writes by stopping the application. Back up the entire volume and the database from that same pause. Use a consistent database backup such as `pg_dump -Fc` with a matching PostgreSQL client or a coordinated operator backup. Store the backup, credentials and deployment configuration securely. Restore the database and volume together in isolation, preserving permissions and public URL. Verify a recovery and a download before resuming service. A database-only restore loses the encrypted file data. A server backup cannot replace a user's recovery key.

## Integration tests

Use separate disposable databases for each test. The migration test requires an empty destination. Neither test reads the deployment connection variables.

```sh
FSYNC_TEST_DATABASE_URL_FILE=/private/test-uri cargo test --locked -p fsync-server --test store_postgres -- --include-ignored
./drive.sh bundle
(cd drive && DRIVE_TEST_BUNDLE=1 DRIVE_BIN=../target/drive-bundle/drive DRIVE_TEST_MIGRATION_URL_FILE=/private/migration-uri npm test -- tests/postgres.spec.ts)
```

The first test also accepts `FSYNC_TEST_DATABASE_CA_FILE`. The browser test migrates a live account, uses a fresh profile to recover its files, consumes a pre-migration invitation, verifies a post-migration upload after restart and checks volume mismatch protection.
