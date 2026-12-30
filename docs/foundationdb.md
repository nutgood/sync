# FoundationDB storage

Choose this profile for a **new installation** where the operators already run FoundationDB and want distributed metadata. The application serves the same Sync API. Clients keep their keys and use the same protocol. FoundationDB stores metadata, account and coordination records. The [object store](object-storage.md) holds file objects in the selected privacy profile. Each API server uses local disk for a private upload spool.

For an existing SQLite or PostgreSQL installation, keep its current backend. There is no in-place conversion to FoundationDB. Changing the metadata prefix selects a different installation. An empty database cannot reconstruct the accounts, permissions or history from a bucket. The [native filesystem integration](filesystem.md) is a separate single-API profile.

## Single API with a file volume

For a new installation with one API process, configure the cluster file and
a fresh metadata prefix as below. Omit the default S3 configuration and
keep cluster mode off. Sync pairs the directory with that exact FoundationDB
installation through `foundationdb-volume`. Preserve the marker, metadata
and all object generations together. A wrong database, missing marker or
overlapping PostgreSQL configuration prevents startup. To require NFS for
the default directory use the [NFS mount checks](nfs.md).

[Named pools](space-storage.md) also work with a local data directory.
They can place different spaces on disk, NFS, SMB and S3. The examples
below use shared S3 for multiple API replicas.

## Before starting

- Provision and operate FoundationDB separately. Sync uses API version 740. The server images include the [7.4.8 native client](https://github.com/apple/foundationdb/releases/tag/7.4.8) on Linux amd64 and arm64. The examples and qualification suite use the same server release. For a native build, make `libfdb_c` available to the linker and loader and run `cargo build --locked --release -p drive --features foundationdb`.
- Supply a dedicated database or application key range and a fresh S3 bucket prefix. A key prefix separates records, but does not authorize database access. Restrict network access and [configure the database's TLS trust policy](https://apple.github.io/foundationdb/tls.html). API hosts must reach the published database process addresses as well as the coordinators. Use a private, writable copy of the [cluster file](https://apple.github.io/foundationdb/administration.html) on every API host. The native client updates that copy as coordinators change.
- Generate the installation prefix **once** with `openssl rand -hex 8`. Record all 16 digits with the database backup, bucket name and object prefix. All replicas use the same value. The coordinator file and S3 keys go only to the API.
- Plan for the loss of physical hosts, storage devices, network paths and power domains. Test a representative mix of files, simultaneous writers, large namespaces, frequent edits and restores on that topology. The [capacity measurements](scale.md) are sizing inputs. No petabyte-scale installation was exercised.

## Kubernetes

The [example](../deploy/helm/foundationdb.yaml) starts three API pods and a separate Drive web deployment. Copy the values to your private configuration. Set the two public URLs, private admin origin, FoundationDB prefix, S3 endpoint and prefix, storage class, ingress namespace, resources and matching [image digests](../deploy/images/README.md). Review the [S3 authentication options](../charts/sync/README.md) and [private admin setup](admin.md). Create the namespace first.

The default names in this example expect four Secrets. Supply the files from your secret manager. The admin token is a random 32-byte value encoded as 64 hex digits. Operator OIDC can replace token login.

```sh
kubectl -n files create secret generic sync-coordinators \
  --from-file=fdb.cluster=secrets/fdb.cluster
kubectl -n files create secret generic sync-database-tls \
  --from-file=ca.crt=secrets/ca.crt --from-file=tls.crt=secrets/tls.crt \
  --from-file=tls.key=secrets/tls.key
kubectl -n files create secret generic sync-objects \
  --from-file=access-key-id=secrets/access-key-id \
  --from-file=secret-access-key=secrets/secret-access-key
kubectl -n files create secret generic sync-admin --from-file=token=secrets/admin-token
helm upgrade --install team charts/sync --namespace files \
  --values your-values.yaml --wait --timeout 10m
helm test team --namespace files --logs
```

The API uses a StatefulSet. Each ordinal gets its own small ReadWriteOnce claim for the learned coordinator list. Keep the bootstrap Secret current so a new ordinal can join. An unchanged seed preserves learned coordinators on restart. Changing the seed replaces the learned file at the next initialization. Restart the API pods deliberately after rotating Secrets. The spool is separate and ephemeral. Avoid deleting a claim to fix a connectivity problem.

Allow TCP 7447 **only between API pods** for LIVE events. Keep it off the public gateway and admin ingress. The example enables the chart's ingress NetworkPolicy. If your cluster restricts egress, allow DNS, the database, the bucket, other API peers and any configured identity or workload-credential providers. Configure the external routes separately using the [chart guide](../charts/sync/README.md#route-a-public-origin).

## Docker Compose

For a single host, start a new Compose project with an existing TLS-enabled FoundationDB cluster. The last overlay replaces PostgreSQL and the API entrypoint. Use the same file order and project name for every command. Adapt the following non-secret settings in a private `.env`. Replace the example prefix with the value you generated above.

```dotenv
COMPOSE_PROJECT_NAME=team-hosted
FSYNC_PUBLIC_URL=https://sync.example.org
DRIVE_PUBLIC_URL=https://drive.example.org
FSYNC_ADMIN_PUBLIC_URL=https://sync-admin.example.org
FSYNC_FDB_PREFIX=0123456789abcdef
FSYNC_S3_BUCKET=sync-encrypted
FSYNC_S3_PREFIX=team/files
FSYNC_S3_REGION=us-east-1
FSYNC_S3_ENDPOINT=https://objects.example.org
SYNC_API_REPLICAS=2
```

Supply the TLS cluster file and credentials through standard input. Each coordinator address in the file must end in `:tls`. Use a Compose version with `!override` and `!reset` support. For [prebuilt images](../deploy/images/README.md) set `SYNC_API_IMAGE` and `DRIVE_WEB_IMAGE` and replace the build step with `sync_hosted pull`.

```sh
sync_hosted() {
    docker compose -f compose.yaml -f deploy/compose/split.yaml \
        -f deploy/compose/s3.yaml -f deploy/compose/cluster.yaml \
        -f deploy/compose/foundationdb.yaml "$@"
}
sync_hosted config --quiet
sync_hosted build
sync_hosted run --rm --no-deps -T init fdb-cluster < secrets/fdb.cluster
sync_hosted run --rm --no-deps -T init fdb-ca < secrets/ca.crt
sync_hosted run --rm --no-deps -T init fdb-cert < secrets/tls.crt
sync_hosted run --rm --no-deps -T init fdb-key < secrets/tls.key
sync_hosted run --rm --no-deps -T init s3-access-key-id < secrets/access-key-id
sync_hosted run --rm --no-deps -T init s3-secret-access-key < secrets/secret-access-key
sync_hosted up -d --wait
sync_hosted ps
```

The gateway listens on host loopback port 8080. Drive listens on 8081. Use the [Compose instructions](../deploy/compose/README.md) for proxying, optional private S3 CA, operator credentials and OIDC. Recreate the API containers after rotation. The gateway and host are shared failure domains. For one API omit `deploy/compose/cluster.yaml`. In both cases persist the operator volume and retain the current coordinator seed outside Compose.

## Native configuration

Combine [S3 settings](object-storage.md#start-a-new-installation) with the following environment variables. Omit PostgreSQL credentials, NFS options and any process-local development issuer in cluster mode.

| Setting | Value |
| --- | --- |
| `FSYNC_FDB_CLUSTER_FILE` | Absolute path to the API's writable cluster file |
| `FSYNC_FDB_PREFIX` | Common 16-digit hexadecimal installation prefix |
| `FDB_TLS_CA_FILE`, `FDB_TLS_CERTIFICATE_FILE`, `FDB_TLS_KEY_FILE` | Private paths used by the native client |
| `FSYNC_CLUSTER` | `true` for multiple APIs, unset for an exclusive API |
| `FSYNC_REPLICA_NAME` | Distinct name per API for operator reports |
| `FSYNC_FDB_LIVE_ADDR` | In cluster mode, a private address local to this API that peers can dial. A bare IP selects TCP 7447. An explicit IP and port are also accepted. |

All serving processes must agree on the installation, cluster mode, metadata format, object store, authentication, quotas and policies. To change a mode or storage format, stop every API and offline administrative writer. Avoid running an older binary against upgraded storage.

## Health and coordination

- Route traffic to `/readyz`. Reserve `/healthz` for liveness. Verify **API replicas** in Sync admin, one active maintenance leader, a successful encrypted upload, and a download from a second client. Check [per-process metrics](monitoring.md) and monitor the database itself.
- Admission is fenced by a transactional registration. A transaction checks that registration before it can write. Retiring a registration invalidates its outstanding writers. The local admission window is 7.5 seconds. The control loop targets one heartbeat per second. Expiring an observed peer requires both eight seconds of local observation and a gap of more than eight million database versions. Failover time includes detection, database recovery and reconnects. This is not an availability guarantee.
- One installation admits up to 128 API members. Include rolling replacements in the budget. Metadata transactions order change notifications by commit version and transaction position. LIVE events such as cursor positions travel separately over mutually authenticated connections with per-admission certificates. They are best effort and are never persisted as file history.
- Large metadata values use immutable parts and a published head. Normal operations still have [FoundationDB transaction and key limits](https://apple.github.io/foundationdb/known-limitations.html). Contention on a single counter or namespace can dominate while other users remain fast. Check write conflicts, timeouts, log and storage queues, free space and worker backlog before adding API replicas.

### Shared request limits

A clustered API can debit a small number of ordinary requests in advance. A later request can then read the current balance without waiting for a write. Every use still checks the API registration, schema and balance at a fresh database version. File authorization runs separately. Enrollment, recovery, other protected calls, multiple buckets and non-unit costs never use these grants. The default link and IP limits are too small to qualify.

At the default 50 requests per second and burst of 200, a replica starts by prepaying up to two requests. This requires recent local activity and at least 75% of the burst remaining after the current debit. With 50–75% left, a replica can start with just one prepaid request if several callers are already waiting. A replica that uses its entire grant can prepay up to five requests at a time while at least 25% remains. Grants shrink when the recent pace on that replica suggests they would otherwise expire unused. All replicas together can hold at most twelve requests for the account.

Grants expire after at most 250,000 database versions. If a grant expires with requests left over, that replica pauses new grants for four million versions. This limits waste when a load balancer spreads work across many replicas. A fully spent grant can make room for the next one without returning its tokens. Expiry, eviction or restart can lose unused allowance until the account refills. Rate settings must match across replicas.

Use [the traffic counters](monitoring.md) to distinguish time spent on shared budgets from authorization or storage latency. A short burst can exceed the sustained request rate. The single-account test in [the scale guide](scale.md#measure-a-default-account-burst) measures this separately.

## Back up and recover

1. Quiesce writes. Drain public traffic, stop all APIs and maintenance writers and verify that no second deployment can reach the same bucket prefix. The chart's `maintenance: true` scales S3 APIs to zero. Record the software release, configuration and identity settings, database version, installation prefix and matching object location.
2. Take a [native FoundationDB backup](https://apple.github.io/foundationdb/backups.html) and preserve all objects under the installation prefix, including the activation marker and referenced generations. Verify both copies before resuming service. On a large store use a tested point-in-time retention or snapshot procedure. Measure how long the freeze and recovery take.
3. Restore into an isolated database and a paired recovery bucket prefix. Keep the original installation prefix. Ensure the restored database version is at least the source recovery point. Sync refuses a regressed version watermark. A raw key copy can leave the restored clock behind. Use the native restore path and verify versions before admitting an API.
4. Start one API in the intended mode behind a closed ingress. Check admission, leadership, a known upload and its decrypted checksum on another device. Review revocations, account state, sessions and administrative access since the recovery point. Reopen traffic only after validation. Keep the old writer fenced and preserve the rollback pair until recovery is accepted.

Run `python3 scripts/test-foundationdb-failover.py --list` to check [the shared inventory](../scripts/drill_inventory.py) and print the selected conformance tests. This builds test binaries with the native FoundationDB client. It needs no running database or containers.

The [disposable recovery test](../scripts/test-foundationdb-failover.py) uses independent processes on one machine, a local S3-compatible store and test credentials. Install the 7.4.8 client, server, CLI and backup tools, Docker, Rust and Python with `boto3`. Run the following in a clean test environment with a new output path.

```sh
python3 scripts/test-foundationdb-failover.py --conformance --output /tmp/sync-fdb-drill.json
```

The drill checks acknowledged writes across loss of a combined log and storage process, leader suspension and resumption, native backup, object readback and paired restore. In the failover result, `single_loss_ack_gap_ms` is the longest silence for any writer between warm-up and 100 further acknowledgments after the process loss. The drill waits for full replication before the next event. `restart_ack_gap_ms` covers the second window, including nine seconds of forced downtime. `longest_ack_gap_ms` covers the entire run. These are per-writer observations. The test separately checks API admission and reads back every acknowledged batch.

Run the [two-replica browser test](replicas.md#check-drive-across-two-apis) to check Drive and the admin console against a disposable FoundationDB and S3 installation.

A local rehearsal cannot measure an independent zone failure. Repeat recovery with your actual routing, timeouts, keys and storage layout before a production cutover.
