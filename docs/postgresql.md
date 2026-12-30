# PostgreSQL 19

For a new single-host installation with automatic provisioning, use [Docker Compose](../deploy/compose/README.md). For a Kubernetes cluster, use the [CloudNativePG chart](../charts/sync/README.md).

Drive and the standalone Sync API use SQLite by default. Set a database URL to put the account directory, invitations, login grants, sessions, encrypted metadata, namespace usage and protocol logs in PostgreSQL. Both backends implement the same ordered transactions and counters. This choice is independent of SQLite databases synced **by** client applications.

Encrypted chunks live on a [persistent filesystem](nfs.md) or in [object storage](object-storage.md). Run **one Sync process** for a filesystem, including NFS. The process owns the chunk locks for that volume. Multiple active processes require shared object storage, a common PostgreSQL primary and [explicit cluster mode](replicas.md).

## Connect an empty database

Create a dedicated role and a UTF-8 database it owns. The role must be able to create tables and a PL/pgSQL function in the target schema. It needs no superuser privileges. Restrict network access to the application. Use a private secret file containing the PostgreSQL connection URI, for example `postgresql://sync@db.example.org:5432/sync`. Put the password on its own line in a second file. If your hosting service gives you a full URI including the password, supply only the URI file.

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
| `FSYNC_DATABASE_PARTITIONS` | Optional fixed count per metadata table. Default 1 on an empty database. See [sizing](#size-the-metadata-tables). |
| `FSYNC_DATABASE_POOL_SIZE` | Pooled connections per API process, 1–128, default 12. Add one dedicated session per process and a second in cluster mode. After an interrupted write each process can briefly open one more to [check replication](#handle-a-missing-synchronous-standby). Leave spare capacity for reconnects, maintenance and operators. |

The default requires TLS with server identity verification. The Rust connector also verifies both chain and host for `sslmode=require`. Use `sslmode=disable` only on a trusted isolated network or local socket. A CA file and disabled TLS are incompatible. Changing a connection secret requires a process restart.

Drive requires a writable database endpoint. For a newly provisioned primary you can pass `--wait-for-database 240` to allow up to four minutes for the initial connection. The driver checks that new connections accept writes, including replacements after a failover. Existing in-flight requests can still fail during an outage. Monitor readiness with `drive healthcheck --connect 127.0.0.1:8080`.

The URL can list several hosts, for example `postgresql://sync@db1.example.org,db2.example.org/sync`, and a name can resolve to several addresses. Sync tries them in order and uses the first one that accepts writes. An address that has not answered after 250 ms stays in the race while the next one starts. A standby, a slow name lookup or a host that is down therefore does not hide the primary. An attempt can briefly open a connection to more than one member. With `load_balance_hosts=random` the order is random. If you set `hostaddr`, give one address per host. A list only finds the primary. It does not protect against two writable ones.

**Fence the old primary before promoting a standby.** Prevent it from accepting database writes even through existing connections. Every PostgreSQL API, including a single process with local or NFS files, keeps an admission session on the primary. When it loses that session or a replacement connection reaches a different primary, the API discards the old pool and must regain admission. An application cannot ensure that only one database is writable.

For failover without loss of acknowledged data, require synchronous replication to durable storage and promote only a standby known to contain every acknowledged commit. Maintain that requirement during recovery, including after a restart. With asynchronous replication or a policy that falls back to local commits, a promoted database can still reference files already removed from storage. Restore a matched backup if the database and volume have diverged.

For the standalone server, the corresponding configuration is under `[database]` with keys `url_file`, `url`, `password_file`, `ca_file`, `pool_size` and `partitions`. Startup creates the schema inside a transaction protected by an advisory lock. Durable protocol records use `fsync_kv` and `fsync_counter`, with the same value encodings as the SQLite store. `fsync_schema` records the storage and coordination version. Use a direct connection to the writable primary. Session-level admission and worker locks and the LIVE listener require session affinity.

## Recover from a lost API node

Admission and maintenance are held by locks of a PostgreSQL session. When a node loses power or its network, the session stays open until PostgreSQL notices. With common system defaults that can take about two hours. Sync therefore requests these [connection settings](https://www.postgresql.org/docs/19/runtime-config-connection.html) for its own sessions.

| Setting | Value |
| --- | --- |
| `tcp_keepalives_idle`, `tcp_keepalives_interval`, `tcp_keepalives_count` | 10 s, 3 s, 3 |
| `tcp_user_timeout` | 15 s |

PostgreSQL then drops a vanished node after about 16 seconds. A partitioned API stops serving on its own within about 10 seconds. To choose other values add them to the connection URI, for example `?options=-c%20tcp_keepalives_idle%3D30`. They replace these defaults. Keep detection above the 10 seconds an API needs to fence itself. The keepalive parameters in the URI, such as `keepalives_idle`, only configure the API's side of the connection.

These settings cover direct TCP connections on systems that support them. **Behind a TCP proxy or service mesh PostgreSQL only sees the proxy**, which can keep a session open for a node that is gone. Configure the proxy to close both sides when its client disappears. Sync does not set an idle limit on the session itself. That could release the lock of a paused server whose other connections still work.

A single server that starts too early reports that another server still holds the database and exits. Have the service manager restart it. If the lock remains, first **fence the old node** so that it cannot reach the database, the file volume or the bucket. Then find its session as the Sync role.

```sql
SELECT a.pid, a.client_addr, a.backend_start, a.state_change,
       bool_or(l.objid = 3) AS maintenance
FROM pg_locks l JOIN pg_stat_activity a USING (pid)
WHERE l.locktype = 'advisory' AND l.classid = 65109 AND l.objsubid = 2
  AND l.objid IN (2, 3) AND l.granted AND a.datname = current_database()
GROUP BY a.pid, a.client_addr, a.backend_start, a.state_change;
```

A live server's `state_change` is at most a few seconds old. Run `SELECT pg_terminate_backend(<pid>)` for the stale session only.

## Size the metadata tables

A fresh database uses a single table for maps and a single table for counters. Start there for a personal or homelab deployment. For larger installations, measure the expected number of retained chunks, versions and signed log entries. A petabyte of large media files can require much less database space than a petabyte of small files. Run the [storage measurements](scale.md) against disposable infrastructure before choosing a layout.

For **a fresh PostgreSQL database only**, set `FSYNC_DATABASE_PARTITIONS` to a power of two from 1 to 256 before first startup. The same setting works on an empty PostgreSQL destination for a SQLite import. A value of 1 means ordinary tables. Larger values split each of `fsync_kv` and `fsync_counter` into that many [range partitions](https://www.postgresql.org/docs/19/ddl-partitioning.html) on the binary key, using equal ranges of its first byte. Each partition has a primary index on the logical table number and key. The result keeps the same transaction and ordering rules on one primary. Rates, locks and event delivery stay in separate tables.

Omitting the variable on later starts detects the layout. An explicit mismatch or a missing range fails startup. Changing a setting cannot repartition an existing store. Back up and restore **every** partition, its indexes and the matching file volume or object prefix. Never drop or detach a partition to reclaim space. It contains live rows from multiple users and logical tables.

Plan for the **largest individual relation**, including its growth during maintenance. With standard 8 KiB blocks the [PostgreSQL limits](https://www.postgresql.org/docs/19/limits.html) include 32 TB per relation and fewer than 2³² separately stored large values per table in practice. Check each partition's heap, primary index and [TOAST](https://www.postgresql.org/docs/19/storage-toast.html) storage independently. Keys can concentrate under one owner, namespace, space or timestamp. Count and monitor actual data per partition. More partitions add planning and locking work. Test peak traffic and restore times and provision [lock capacity](https://www.postgresql.org/docs/19/runtime-config-locks.html) on primary and standbys before adopting a high count.

Sync checks `max_locks_per_transaction` before initializing a partitioned store and on each new pool connection. For **N > 1** the minimum is **4 × N + 32**. A wide query can open the heap and primary index of every partition in both tables. The extra 32 covers parent relations and common auxiliary locks. Ordinary tables have no extra minimum.

| Partitions per table | 2 | 4 | 8 | 16 | 32 | 64 | 128 | 256 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Minimum setting | 40 | 48 | 64 | 96 | 160 | 288 | 544 | 1,056 |

Run `SHOW max_locks_per_transaction` on every member. PostgreSQL 19 defaults to 128. This parameter sizes a shared pool. Other databases, extra indexes, migrations and concurrent maintenance may require more capacity. Increasing it requires restarting PostgreSQL and increases shared memory use. Raise standby settings first and keep them at least as high as the primary. [Exercise simultaneous wide reads](scale.md#test-partition-lock-capacity) before directing traffic to the database.

To check the size of each leaf and its indexes, run the following query.

```sql
WITH roots AS (
  SELECT oid FROM pg_class
  WHERE oid IN ('fsync_kv'::regclass, 'fsync_counter'::regclass)
), leaves AS (
  SELECT coalesce(p.relid, roots.oid) AS oid FROM roots
  LEFT JOIN LATERAL pg_partition_tree(roots.oid) p ON p.isleaf
)
SELECT c.oid::regclass AS relation,
       pg_relation_size(c.oid) AS heap_bytes,
       pg_indexes_size(c.oid) AS index_bytes,
       coalesce(pg_total_relation_size(nullif(c.reltoastrelid, 0)), 0) AS toast_bytes,
       pg_total_relation_size(c.oid) AS total_bytes
FROM leaves JOIN pg_class c USING (oid)
ORDER BY total_bytes DESC;
```

## Upgrade an existing PostgreSQL deployment

**Upgrading PostgreSQL schemas 1 through 4 to schema 5 requires a full stop.** The locking protocols are incompatible. No application data copy is required. Budget about 60 MiB per database for a disposable lock table which the application also rebuilds after primary failover.

1. Drain clients. Stop every API replica, worker, migration and administrative CLI using the database. Prevent old processes from restarting during the upgrade. Static Drive web servers can stay online.
2. Back up the database, deployment configuration and encrypted objects as a consistent set. Test restoring into an isolated environment.
3. Start one new API. It upgrades the version in a transaction under an exclusive admission lock and checks for old pools. A disconnected old process can escape that check. Leave every old instance stopped. Confirm `SELECT version FROM fsync_schema WHERE singleton` returns `5`, check readiness, then verify login and download before enabling traffic.
4. Start any additional replicas in the same mode. Older binaries refuse the new version. To revert, stop the new version and restore the pre-upgrade backup together with its original binaries. Rolling back a backup discards later writes. Never force a downgrade by changing the version field.

Schema 5 uses PostgreSQL snapshots for reads. Writers take advisory locks for table access and lock rows in `fsync_guard` for individual key prefixes. For the reverse chunk-to-space index, a point write takes shared intent on the chunk and exclusive access to the space. Reads inside a writer and range deletions exclude writers across the chunk prefix. This lets separate spaces create many links concurrently while protecting cleanup against missing or newly added links.

A device can record its position in a shared space while other devices update theirs. Point accesses take shared intent on the space and lock the full space and device pair. This allows a single device to update unrelated spaces concurrently. A truncation scan of that space excludes position updates, including inserts. A range crossing prefixes takes the whole logical table. Locks also cover missing rows.

Writers that encounter a busy lock queue locally before borrowing another connection. With at least four connections, a retry that takes the exclusive lock lets the next writer in that queue start waiting in PostgreSQL. This prevents new arrivals from repeatedly passing an older request between commits. Smaller pools and shared locks keep the local turn through commit. The four-second wait budget includes both queues.

A waiting writer temporarily prevents new readers in other write transactions from taking its slot. On a retry, the `fsync_prelock` function takes the ordered locks in a single statement under the caller’s privileges. One deadline covers the entire list. The pool discards a connection interrupted while holding a gate. The protected SQL statement runs at READ COMMITTED after lock acquisition. Locks stay held through commit or rollback. This preserves serializable operations across cooperating writers, including empty scans and missing keys. Never modify the live protocol tables directly. Imports use the same interface. Incompatible changes to lock keys or event encoding require another coordinated upgrade. Relay readers must understand any new event format before a writer emits it.

## Keep commits durable

Leave [`synchronous_commit`](https://www.postgresql.org/docs/19/runtime-config-wal.html#GUC-SYNCHRONOUS-COMMIT) at `on` for the Sync role and database. With `off`, PostgreSQL acknowledges a commit before it reaches the disk. A database crash can then lose acknowledged changes and the record of a file that Sync already removed. Sync logs a warning at startup in this case and does not change the setting. The value `local` protects against a crash of the primary only. A failover without data loss needs `on` or `remote_apply` and a synchronous standby.

## Handle a missing synchronous standby

With [synchronous replication](https://www.postgresql.org/docs/19/warm-standby.html#SYNCHRONOUS-REPLICATION), a transaction can already be committed on the primary while the server is still waiting for a standby. Losing the application connection does not settle the outcome. PostgreSQL can keep that backend and its locks. A snapshot taken before the wait ends can miss an uploaded chunk.

After an interrupted write, Sync checks for [IPC SyncRep waits](https://www.postgresql.org/docs/19/monitoring-stats.html) on this role and database. A wait on a Sync session older than one second pauses further application writes and fails the readiness check. The process tests again on demand, at most once a second while stalled. Writes resume only after a check finds no such wait.

The check asks on an idle pool connection first. Stalled commits can hold the whole pool, so it otherwise opens a short connection of its own, and then waits briefly for the pool. It takes about two seconds at most. A write that already has a connection asks on that one before it starts. The results mean:

| Check | Writes |
| --- | --- |
| No wait older than a second | Continue, or resume after a pause. |
| A wait older than a second | Pause. |
| The server has no connection left and the pool has none free | Pause, unless another write got an answer in the meantime. Replication may be healthy. The log names this reason. |
| No answer, for example because new connections are blocked | Continue as before. This neither starts nor ends a pause. |
| The primary no longer holds this server's admission | Stop until the server is admitted again. |

A commit that has waited for less than a second when the check runs goes unnoticed until the next interrupted write. Liveness is independent. Requests that already started can still wait, including up to 65 seconds for a driver operation. Leave database connections available for diagnosis, recovery and in-flight work from terminated pods. The check relies on session statistics and direct connections.

```sql
SELECT pid, application_name, clock_timestamp() - query_start AS age
FROM pg_stat_activity
WHERE datname = current_database() AND wait_event_type = 'IPC'
  AND wait_event = 'SyncRep'
ORDER BY age DESC;
```

Alert on sustained waits and check standby health, disk space and WAL delivery. Restore the configured replication quorum. Avoid repeated application restarts during the outage. Check readiness, new writes and a known download after recovery. A timeout can surface as HTTP 503. Reconcile an ambiguous mutation using its original operation identity.

Before removing a file, Sync locks the ownership record used by uploads and checks for references. If none remain, it writes a durable deletion record, even when one already exists. This forces the database to apply its synchronous commit policy before the unlink. A pending publication or a locally recovered deletion that never reached the standby must not cause early removal. Run the [file recovery drills](scale.md#check-file-safety-when-replication-stalls) on a disposable installation.

## Move an existing Drive from SQLite

1. Finish syncing devices and **stop Drive**. Back up the full data directory. Keep the exact public URL, build and configuration. Do a rehearsal on a private copy first.
2. Configure an empty destination using the variables above. Check available database space, including transaction log capacity. The copy uses a single transaction and can take a long time on a large instance.
3. Run `./drive --data /srv/drive migrate-postgres`. This copies metadata and counters and leaves chunks in place. Existing SQLite files remain on disk. An older standalone `drive.sqlite3` identity database is imported once at startup. Protect old files and backups as sensitive data.
4. Restart with the same data directory, PostgreSQL settings and public URL. Check a known file from another browser and confirm a new upload survives a restart. Keep the offline backup. The original SQLite files stop receiving updates.

A random `postgres-volume` marker ties the data directory to the database. A missing mount, changed database or missing connection settings stops startup. Keep the marker with the encrypted objects. An interrupted first start leaves a pending marker and the next start resumes from it. If an import is interrupted, correct the underlying problem and rerun it with the same database and directory. Never remove the marker to bypass an error. To roll back before accepting further writes, restore the full pre-migration backup in a separate directory with the old settings.

## Back up and recover

Stop writes by stopping the application. Back up the entire volume and the database from that same pause. Use a consistent database backup such as [`pg_dump -Fc --no-unlogged-table-data`](https://www.postgresql.org/docs/19/app-pgdump.html) with a matching PostgreSQL client or a coordinated operator backup. Store the backup, credentials and deployment configuration securely. Restore the database and volume together in isolation, preserving permissions and public URL. Verify a recovery and a download before resuming service. A database-only restore loses the encrypted file data. A server backup cannot replace a user's recovery key.

The Compose and Helm helpers omit the contents of unlogged tables in the dedicated Sync database. The schema and durable records, including account sessions and revocations, remain in the dump. Startup rebuilds the row lock table. Pending sign-ins and administrator tickets expire, and clients recover missing notifications from the durable log. For an older backup or a storage snapshot that includes transient data, restart sign-ins and check session policy before restoring access.

## Integration tests

To run every live PostgreSQL test, use Docker and Python with `boto3`. [The script](../scripts/test-postgres.py) starts a temporary PostgreSQL 19 and object store, and gives each test its own database. CI runs the same command. Run `python3 scripts/test-postgres.py --list` to check the compiled workspace and print the selection without starting containers. Register new ignored tests in [the shared inventory](../scripts/drill_inventory.py). The check names any test it cannot place.

```sh
python3 scripts/test-postgres.py
```

To use your own server instead, follow the steps below.
Use separate disposable databases for each test. The migration test requires an empty destination. Neither test reads the deployment connection variables.

```sh
FSYNC_TEST_DATABASE_URL_FILE=/private/test-uri cargo test --locked -p fsync-server --test store_postgres -- --include-ignored
./drive.sh bundle
(cd drive && DRIVE_TEST_BUNDLE=1 DRIVE_BIN=../target/drive-bundle/drive DRIVE_TEST_MIGRATION_URL_FILE=/private/migration-uri npm test -- tests/postgres.spec.ts)
```

The first test also accepts `FSYNC_TEST_DATABASE_CA_FILE`. The browser test migrates a live account, uses a fresh profile to recover its files, consumes a pre-migration invitation, verifies a post-migration upload after restart and checks volume mismatch protection.
