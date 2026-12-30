# Running multiple Sync API servers

For Kubernetes, start with the [Helm cluster profile](../charts/sync/README.md#run-multiple-api-replicas). Choose the deployment by storage type. The Drive website can run on multiple hosts in every case. Browsers use a single stable Sync URL.

| Metadata | Default object store | Active API processes |
| --- | --- | --- |
| SQLite | Local filesystem | One |
| PostgreSQL | Local filesystem or [NFS](nfs.md) | One per installation, including on a shared mount |
| PostgreSQL | [S3-compatible object store](object-storage.md) | One by default, multiple in cluster mode |
| [FoundationDB](foundationdb.md) | Local file volume or NFS | One per installation |
| [FoundationDB](foundationdb.md) | [S3-compatible object store](object-storage.md) | One by default, multiple in cluster mode |

See [space storage](space-storage.md) for named pools, native layouts and per-space assignments. All replicas must use the same pool definitions.

Additional API processes can handle more connections and allow one process to restart while others serve requests. PostgreSQL installations still use **one writable primary**. FoundationDB installations share a distributed database. All servers use the same bucket, prefix and installation marker. Only one runs periodic maintenance at a time. Adding API processes does not split a busy space across databases, raise a shared request limit or multiply deletion throughput. Test [your actual load](scale.md) before and after scaling.

## Prepare the deployment

For an existing FoundationDB cluster and a new Sync installation, use the [FoundationDB preparation and deployment steps](foundationdb.md). The private spool, shared identity settings and [routing checklist](#route-and-observe-traffic) apply to both databases.

### PostgreSQL

For a single Docker host, the [Compose cluster profile](../deploy/compose/README.md#run-multiple-apis-on-one-host) includes HAProxy, local PostgreSQL and separate scratch storage per replica. For independent nodes use the [Helm profile](../charts/sync/README.md#run-multiple-api-replicas).

1. Choose a PostgreSQL primary endpoint with direct sessions. Use a dedicated database and role and require verified TLS for remote access. Follow [PostgreSQL setup](postgresql.md) and the [object store requirements](object-storage.md). Back up the database and bucket together. Test restores into an isolated destination. A database operator or failover manager must fence the old primary before promotion.
2. Reserve at least `FSYNC_DATABASE_POOL_SIZE + 2` primary connections per clustered server. For three replicas with the default pool of 12, budget 42 connections plus space for migrations, monitoring, administrative access, reconnects and any extra replica during a rollout. Each clustered API process opens a dedicated session for admission, leadership and presence and a second for committed changes. Outside cluster mode, every PostgreSQL server needs `FSYNC_DATABASE_POOL_SIZE + 1` connections for the pool and admission session, including with file storage. Avoid transaction or statement pooling and load balancing SQL across readers.
3. Supply **a private directory per API process**. It holds the local lock and temporary uploads. Never share it between replicas. Size local disk, memory, file descriptors and the [upload limits](upload-limits.md) for each instance. The object store and database hold the persistent data. Keep credentials outside the scratch directory.
4. Set identical origins, client IDs, issuer, claim rules, secrets, trusted proxy settings, storage configuration, quotas, limits and policies on every replica. The development issuer cannot be used. For private [admin](admin.md), use a common OIDC policy or mount the same operator key from a private secret. Disable key sign-in explicitly if the provider is the only way in. Do not generate different operator keys per pod.
5. For a new installation, start a single API with the intended settings first. For an upgrade or change of mode, **drain traffic and stop all APIs and administrative commands first**. Follow the [schema upgrade](postgresql.md#upgrade-an-existing-postgresql-deployment) before starting the other replicas. The server refuses to mix exclusive and clustered S3 processes on the same primary.

### Example with two API processes

Use the release `drive` executable from the repo root after `./drive.sh build` and `(cd drive && npm run build:admin)`. These commands assume database and S3 settings, a production OIDC provider or an explicit operator key, and private scratch directories owned by the server user. Configure the [separate browser client](browser-apps.md) using the same origins. Use a trusted TLS gateway that preserves the Host header and overwrites forwarded client addresses if proxy trust is enabled.

```sh
export FSYNC_CLUSTER=true
export FSYNC_API_ONLY=true
export FSYNC_WEB_DIR="$PWD/drive/dist-admin"
export FSYNC_PUBLIC_URL=https://sync.example.org
export DRIVE_PUBLIC_URL=https://drive.example.org
export FSYNC_ADMIN_PUBLIC_URL=https://admin.internal.example.org
export FSYNC_DATABASE_URL_FILE=/run/secrets/postgres-uri
export FSYNC_DATABASE_POOL_SIZE=12

FSYNC_REPLICA_NAME=api-a ./target/release/drive --no-setup \
    --data /var/lib/sync-a --listen 127.0.0.1:8080
```

In a second service with the same environment, run the following command after the first reports ready.

```sh
FSYNC_REPLICA_NAME=api-b ./target/release/drive --no-setup \
    --data /var/lib/sync-b --listen 127.0.0.1:8082
```

Use a distinct label of 1–128 ASCII letters, digits, dots, hyphens or underscores. The name is for operators. It does not select a leader. Create invitations in Sync admin. Keep `/admin` and `/admin/*` off the public route, allow the private hostname only on a trusted network and block direct access to the API listeners. The standalone `fsync-server` also accepts `FSYNC_CLUSTER` and `FSYNC_REPLICA_NAME`. The Drive console and browser login routes are part of the `drive` binary.

## Route and observe traffic

- [Collect per-process metrics](monitoring.md) directly from every API to detect loss of admission or leadership, interrupted transfers and pool saturation.
- Route to ready backends without sticky sessions. Forward WebSocket upgrades and allow long polls. Disable caching of API and callback responses. Preserve authorization and idempotency headers. Keep authentication codes, query strings, cookies, invitation URLs and bearer tokens out of logs. Avoid proxy buffering of large uploads.
- For the `drive` binary, probe `/healthz` for process liveness and `/readyz` for traffic eligibility. Readiness checks the database and storage identity as well as coordination. Liveness remains available during database recovery. Give a starting instance time to create or check schema and reconnect. Remove it from rotation before stopping it and [allow in-flight work to finish](#stop-a-server).
- In [Sync admin](admin.md#check-database-and-disk-capacity), open **API replicas**. Check the number of admitted servers, the worker leader, database and upload queues, conflicts, pool timeouts, sockets, relay progress and dropped presence. PostgreSQL uses session locks for admission and leadership. FoundationDB uses [transactional registrations and heartbeats](foundationdb.md#health-and-coordination). Peer samples can age independently. A missing sample alone does not prove a server has stopped.
- Check the database, bucket and gateway independently. Alert on no leader, repeated coordination loss, growing queue age, lagging standbys, blocked queries, connection exhaustion, persistent storage errors and frequent client reconnects. Track request rates and high-percentile latency for the busiest accounts as well as totals. On PostgreSQL monitor individual table and index sizes, WAL, vacuum, transaction and MultiXact age. Large partitions and hot shared rows need particular attention.

### Stop a server

These steps apply to every metadata backend, including a single server with SQLite. During startup, for example while it waits for the database or admission, the server exits within a few seconds of the signal. An interrupted migration rolls back and runs again on the next start. Once running, on `SIGTERM` or Ctrl-C the process:

1. Stops accepting connections and answers new requests on open connections with 503. It closes realtime sockets with code 1001 and ends long polls with an empty page. It stops periodic maintenance. [Native storage passes](space-storage.md#when-sync-checks-a-tree) stop before their next change.
2. Keeps its database admission while running uploads, downloads and commits finish, for up to `FSYNC_SHUTDOWN_TIMEOUT_SECS`, 40 by default. This includes commits whose client has already disconnected. Realtime sockets stay open for at most 5 seconds after the last HTTP connection. A commit sent over one still finishes, but its reply can be lost. The standalone server also accepts `shutdown_timeout_secs` at the top of its configuration file. A database session lost during this time interrupts the remaining requests.
3. Interrupts what is left, releases admission and exits. Clients see 503 or a closed connection. An interrupted write can still have been committed, so resolve it with the original idempotency key. The log reports interrupted requests, and separately how many commits or file operations were still running, even if their clients had already disconnected.

Until the old process exits, a replacement for a single server cannot start and another replica cannot take over its maintenance. A longer timeout therefore also means a longer worst-case restart. For slow or large uploads raise the timeout **and** the time your service manager waits before killing the process. Leave at least 10 seconds between them, plus any delay before the signal such as a Kubernetes pre-stop hook. With the [Helm chart](../charts/sync/README.md#start-update-and-recover) raise only `terminationGracePeriodSeconds`, and the server timeout follows. In [Compose](../deploy/compose/README.md#stop-and-restart) set `SYNC_STOP_GRACE_PERIOD` and `FSYNC_SHUTDOWN_TIMEOUT_SECS`. In systemd set `TimeoutStopSec`. A process killed early recovers like after a crash.

### PostgreSQL coordination

The admission heartbeat runs every two seconds with an eight-second SQL timeout. Measure end-to-end recovery independently. On a lost session the server stops admitting work, interrupts the old pool, closes affected sockets and attempts to rejoin with a delay of up to ten seconds between attempts. Another connected server can take the maintenance lock when the old session ends. PostgreSQL must [detect the broken session](postgresql.md#recover-from-a-lost-api-node) and the routing layer must remove unready backends.

A dedicated coordination connection holds a fresh exclusive advisory lock for each admission. Every new pool connection and event reader must see this same lock on the database it reaches. This catches a proxy that keeps a broken session open while routing replacement connections to a promoted standby. Pending pool checkouts cannot carry work across that change. Always [fence the former primary](https://www.postgresql.org/docs/19/warm-standby-failover.html) before promoting a standby. The application cannot arbitrate between two writable database servers.

## What survives a restart

| State | Behavior |
| --- | --- |
| Committed metadata, signed history and access changes | Persist in the metadata database. Objects are immutable generations. The installation marker must match. An interrupted upload may need a new reservation. |
| Sessions and receipts | A client can reconnect to any replica and prove its session. Use the original idempotency key and identical operation for a supported retry. Resolve ambiguous commits from durable state. Never blindly resubmit a mutation with a fresh key. |
| Space updates and revocations | A transaction records changes and delivery information together. Each server reads newly committed events, normally every 25 ms with open sockets or 100 ms at idle, with local wakeups. A stalled or interrupted reader closes sockets to force resynchronization from the authoritative log. |
| Cursors and presence | Best effort. Encrypted LIVE events use PostgreSQL notifications or private API peer connections with FoundationDB. Both transports use bounded queues. They may drop during bursts. They do not enter the signed log. |
| OIDC challenges and operator tickets | Shared across replicas with the same policy. An OIDC callback is one-use. Start sign-in again after a primary crash or promotion. Operator tickets can survive API restarts. End them explicitly. |
| Limits | Authentication and sensitive action budgets persist. Short request budgets are shared across APIs. Upload spools, concurrency and per-socket limits are local. |

PostgreSQL [unlogged tables](https://www.postgresql.org/docs/19/sql-createtable.html) hold disposable relay data, transient challenges and tickets, short traffic budgets, guard rows and telemetry. These can clear during a database crash or standby promotion. The API rebuilds guards and reconnects. Replicated protocol state comes from durable tables. A highly available database must enforce the durability and recovery point required by the installation.

The optional [shared reference index](impl/references.md) keeps its album
query cursor key in the durable reference table. API replicas load that
cluster-wide key at startup. Every continuation still requires a valid
session and current access. The short-lived feed delivery state is
disposable. Clients can recover it from their verified checkpoint.

## Rehearse recovery

Use the [FoundationDB failover and paired restore drill](foundationdb.md#back-up-and-recover) for that profile. For PostgreSQL start with the [isolated promotion drill](scale.md#test-a-primary-failure-under-load) to check signed writes across a primary crash, including a proxy with silent sockets. Then rehearse the full deployment.

For installations serving album queries, run
`python3 scripts/test-postgres-failover.py --references --partitions 4`
with Docker and boto3. This drill starts a disposable synchronous pair,
an object store and two API replicas. It reads one page, stops the primary,
promotes the standby and starts a third API. The three replicas exchange
continuations from before and after promotion. The test checks the exact
link sequence and end of the last page.

1. Use an isolated database and disposable bucket. Start two APIs and two private browser profiles. Register and pair a device. Route the second profile to the other instance and verify an upload by downloading and comparing the complete file.
2. Start sign-in on one backend and finish through another. Change access across servers. Stop the current worker leader, check the other becomes leader and verify client reconnection. Restart the first and check there is still one leader. Test ordinary and operator sign-out across both.
3. Trigger a controlled primary switchover. Track readiness, retry responses and time to reconnect. Check acknowledged writes, reauthenticate where necessary and verify both directions of file transfer. Restore the paired backup separately and repeat. Measure again with realistic traffic and a delayed or partially unavailable bucket.

For automated checks, export `FSYNC_TEST_DATABASE_URL_FILE` and the [test bucket settings](object-storage.md#checks) including a unique `FSYNC_TEST_S3_PREFIX`. Use a fresh disposable installation for each command. The library tests can interrupt their own PostgreSQL sessions and temporarily change schema version. Never run these tests on a live deployment.

```sh
cargo test --locked -p fsync-server --lib live_cluster_ -- --ignored --test-threads=1
cargo test --locked -p fsync-server --test realtime live_cluster_ -- --ignored
cargo test --locked -p fsync-server --test http_idempotency live_cluster_ -- --ignored
```

### Check Drive across two APIs

Playwright starts two API processes and a local OIDC provider. It splits sign-in between replicas, moves maintenance to the surviving process, verifies a download byte for byte and checks live edits and revocation across two browsers. The admin check uses metrics specific to the selected database.

Use a fresh set of [S3 test settings](object-storage.md#checks) and a unique object prefix for **each** run. Set only one of the two `DRIVE_TEST_CLUSTER_*` variables below. For PostgreSQL, use a separate empty database.

```sh
./drive.sh build
cd drive
npx playwright install chromium
DRIVE_TEST_CLUSTER_DATABASE_FILE="$FSYNC_TEST_DATABASE_URL_FILE" \
    npm test -- tests/replicas.spec.ts --workers=1
```

For [FoundationDB](foundationdb.md), start in the repository root with the 7.4.8 client installed and a disposable cluster running. Set `FSYNC_TEST_FDB_CLUSTER_FILE` to the seed file. Each run uses a random metadata prefix, a writable copy of the seed per process and separate loopback ports for live events. Dispose of the test database and bucket after the run.

```sh
./drive.sh build-web
cargo build --locked --release -p drive --features foundationdb
export DRIVE_BIN="$(realpath "${CARGO_TARGET_DIR:-target}/release/drive")"
export DRIVE_TEST_CLUSTER_FDB_FILE="$(realpath "$FSYNC_TEST_FDB_CLUSTER_FILE")"
cd drive
npx playwright install chromium
npm test -- tests/replicas.spec.ts --workers=1
```
