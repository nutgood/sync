# Self-host with Docker Compose

The default stack runs one Drive process, PostgreSQL 19 and the [Sync admin console](../../docs/admin.md). The browser client and the protocol API come from the same executable. The [object storage profile](#use-object-storage) also supports separate origins and [multiple APIs](#run-multiple-apis-on-one-host). The first build needs Docker with BuildKit, a recent Compose implementation and network access. The host does not need Rust or Node.js.

## Start

From a source checkout, run the following in a private terminal.

```sh
docker compose up --build -d --wait
docker compose ps
docker compose exec -T drive cat /run/sync/admin/token
```

If you already have a trusted image archive for the same release, load it with `docker load -i sync-host-linux-amd64.tar.gz`. With `sync-host:local` available in Docker, use `docker compose up --no-build -d --wait` for the first command. The PostgreSQL 19 image must also be present or available to pull. Keep the source checkout or its exported files, including the scripts under `deploy/compose`.

1. Open [Sync admin](http://127.0.0.1:8080/admin/) and enter the key printed by the third command. Keep that key private.
2. Go to **Invitations**, create a one-use link, and open it in a browser. Alternatively, run `docker compose exec -T drive drive invite` to print a one-use link.
3. Complete registration and save the recovery key outside Drive. Open [Drive](http://127.0.0.1:8080/) to sign in later.

The stack binds the web port to host loopback. PostgreSQL is on a separate, internal Docker network and has no published host port. For access over a network use a trusted TLS reverse proxy with WebSocket support. See [HTTPS and other devices](../../drive/INSTALL.md#https-and-other-devices). Keep the same public URL, including the port, across upgrades and restores.

The default Compose project is `sync-host`. Running the older [SQLite Compose file](../../compose.drive.yaml) or the native launcher uses separate storage. Follow the [PostgreSQL migration guide](../../docs/postgresql.md) before switching the storage backend of an existing installation.

## Configure

Compose looks for `.env` in the checkout. This example assumes a proxy accepting HTTPS on the public host and forwarding to loopback port 9090.

```dotenv
DRIVE_PUBLIC_URL=https://drive.example.org
DRIVE_PORT=9090
DRIVE_TRUST_PROXY=false
SYNC_QUOTA=100GiB
FSYNC_DATABASE_POOL_SIZE=12
```

The proxy must preserve Host. By default all anonymous requests through a proxy share one budget of 10 requests per second with a burst of 50, so a busy sign-in period can return 429 to unrelated users. Set `DRIVE_TRUST_PROXY=true` to count each client separately, but only if the outermost proxy **overwrites** `X-Forwarded-For` and is the only route to Drive. The [cluster gateway](#run-multiple-apis-on-one-host) passes this header on unchanged. Restrict `/admin` and `/admin/*` at the proxy. Do not log authorization headers, request bodies or OIDC callback queries.

Use the [image guide](../images/README.md#pin-verified-images) to generate a verified env file for the published combined or split containers. For local builds the default application image is `sync-host:local`. Pin an approved PostgreSQL 19 image with `SYNC_POSTGRES_IMAGE` if needed. For a routine source upgrade, [check migration requirements](#upgrade-an-existing-deployment), back up first, update the checkout, run `docker compose up --build -d --wait` again and check **Instance** in the console. Use `docker compose down` to stop. **Do not run `down -v` on data you want to keep.**

### Stop and restart

On `docker compose stop`, `up` or `down` the server refuses new work and lets running uploads and downloads [finish](../../docs/replicas.md#stop-a-server) for up to 40 seconds. Docker kills it after 60. For slow or large uploads raise both in `.env` and keep at least 10 seconds between them.

```dotenv
FSYNC_SHUTDOWN_TIMEOUT_SECS=280
SYNC_STOP_GRACE_PERIOD=300s
```

In a cluster, the HAProxy gateway uses the same two limits when it stops or restarts. Leave enough time for the gateway and the API containers to stop in sequence. Drive runs under Docker's init process. A container that is still waiting for its database stops at once.

### Upload limits

Leave room for the upload spool on the data volume. Both Compose files accept `FSYNC_UPLOAD_SPOOL_SIZE`, `FSYNC_UPLOAD_MAX_CONCURRENT`, `FSYNC_UPLOAD_MAX_PER_ACCOUNT` and `FSYNC_UPLOAD_IDLE_TIMEOUT_SECS` in `.env`. See [upload limits](../../docs/upload-limits.md) for sizing, defaults and retry behavior.

### OpenID Connect

First start the default stack, then follow [the provider setup](../../docs/oidc.md). Set the following in `.env`, using values for your registered client.

```dotenv
FSYNC_OIDC_ISSUER=https://id.example.org/realms/team
FSYNC_OIDC_CLIENT_ID=drive
FSYNC_OIDC_NAME=Team
FSYNC_OIDC_REGISTRATION=invite
FSYNC_OIDC_CLIENT_SECRET_FILE=/run/sync/admin/oidc-secret
```

For a confidential client, import its secret without passing its contents in arguments or environment variables.

```sh
docker compose run --rm --no-deps -T init oidc-secret < /private/oidc-secret
docker compose up -d --force-recreate --no-deps --wait drive
```

For a public client, omit the file setting and import step. For a private CA, import a PEM bundle with `docker compose run --rm --no-deps -T init oidc-ca < /private/ca.crt` and set `FSYNC_OIDC_CA_FILE=/run/sync/admin/oidc-ca`. Keep the source files in a secret store. Optional settings include `FSYNC_LOCAL_LOGIN=false` and `FSYNC_OIDC_SYNC_CLIENT_IDS`. Verify enrollment and recovery before disabling local sign-in.

### Administrator sign-in

Register `https://drive.example.org/admin/oidc/callback` for your public origin. For a dedicated confidential admin client, add these settings to the Compose environment file. Choose a group you control and have the provider include it in the signed ID token.

```dotenv
FSYNC_ADMIN_OIDC_ISSUER=https://login.example.org
FSYNC_ADMIN_OIDC_CLIENT_ID=sync-admin
FSYNC_ADMIN_OIDC_CLIENT_SECRET_FILE=/run/sync/admin/admin-oidc-secret
FSYNC_ADMIN_OIDC_GROUPS='["sync-operators"]'
```

```sh
docker compose run --rm --no-deps -T init admin-oidc-secret < /private/admin-client-secret
docker compose up -d --wait
```

For a private CA use `init admin-oidc-ca` and `FSYNC_ADMIN_OIDC_CA_FILE=/run/sync/admin/admin-oidc-ca`. To share the Drive provider instead, register both callback URLs and set only `FSYNC_ADMIN_OIDC_USE_DRIVE=true` and the [operator allowlist](../../docs/admin.md#operator-sign-in-with-openid-connect). Once you have tested a separate sign-in, set `FSYNC_ADMIN_DISABLE_KEY=true` and run `docker compose up -d --wait` to require OIDC. The existing key stays on the operator volume for recovery. To restore access, remove that flag, fix or remove the admin OIDC settings and recreate the service.

## Optional deployment profiles

[Monitor each API](../../docs/monitoring.md#docker-compose) with `-f deploy/compose/metrics.yaml` and a dedicated token file. Add `-f deploy/compose/prometheus.yaml` to run the example collector and a loopback-only console. Both profiles are optional.

Run [the API and Drive on separate origins](../../docs/browser-apps.md) with `-f deploy/compose/split.yaml`. Use a [PostgreSQL and NFS deployment](../../docs/nfs.md) with the additional `-f deploy/compose/nfs.yaml` file. For backups and restores export `SYNC_COMPOSE_SPLIT=true` when using the split profile and `SYNC_NFS_VOLUME` when using NFS. Always use the same Compose project name.

The [Office guide](../../docs/impl/office.md#local-mirror) shows how to prepare a verified local mirror. Set `DRIVE_OFFICE_DIR` to its absolute path and add `-f deploy/compose/office.yaml` for the combined host or `-f deploy/compose/office-split.yaml` after the split profile. Without a mirror, `DRIVE_OFFICE=auto` (the default) downloads the suite directly in the browser on first Office use. Choose `DRIVE_OFFICE=ask` to wait for explicit installation. Use `DRIVE_OFFICE=off` to keep only built-in viewing and Quick edit.

### Use object storage

Use a current Docker Compose plugin with `!override` and `!reset` support. Start with a new project, a fresh database and a dedicated empty bucket prefix. Check [object storage requirements](../../docs/object-storage.md), including TLS, consistency and deletion policy. An overlay cannot move data from a file volume. Keep the NFS and S3 profiles separate.

Set these non-secret values in the private deployment's `.env` file. Omit the endpoint for the default regional AWS service.

```dotenv
COMPOSE_PROJECT_NAME=team-sync
FSYNC_S3_BUCKET=sync-ciphertext
FSYNC_S3_REGION=us-east-1
FSYNC_S3_PREFIX=team/files
FSYNC_S3_ENDPOINT=https://objects.example.org
```

Import the keys from private files. For temporary credentials also import `s3-session-token` and set `FSYNC_S3_SESSION_TOKEN_FILE=/run/sync/admin/s3-session-token`. To trust a private CA, import `s3-ca` and set `FSYNC_S3_CA_FILE=/run/sync/admin/s3-ca`. Recreate the API containers after rotation.

```sh
sync_objects() {
    docker compose -f compose.yaml -f deploy/compose/s3.yaml "$@"
}
sync_objects run --rm --no-deps -T init s3-access-key-id < /private/access-key-id
sync_objects run --rm --no-deps -T init s3-secret-access-key < /private/secret-access-key
```

For one combined API and web server run `sync_objects up --build -d --wait`. For multiple replicas continue below before starting the server. Use the same Compose files and project name for every subsequent command. Each API gets private temporary storage. Only the bucket and PostgreSQL hold user data. Keep the credential volumes safe and check free space for each replica's [upload spool](../../docs/upload-limits.md).

### Run multiple APIs on one host

If you already operate a separate FoundationDB cluster, use the [FoundationDB overlay and bootstrap procedure](../../docs/foundationdb.md#docker-compose) for a new installation. It replaces the local database. Keep existing PostgreSQL projects on their current profile.

The cluster profile uses [PostgreSQL and S3](../../docs/replicas.md) with HAProxy on loopback. It spreads requests across ready backends without sticky sessions and supports WebSockets. The gateway removes a backend after three failed readiness checks, so a brief storage stall does not empty the pool. It retries on another backend at once if a connection is refused. The host, proxy and database are each a single point of failure. For redundant hosts use a highly available database, object store and load balancer, for example with [Kubernetes](../../charts/sync/README.md#run-multiple-api-replicas).

Use the object storage setup above. This example also puts [Drive on its own origin](../../docs/browser-apps.md). For a combined origin omit `-f deploy/compose/split.yaml` and set only `DRIVE_PUBLIC_URL`. Keep the outside proxy's Host and WebSocket forwarding intact, restrict admin access and configure the same OIDC settings for every replica.

```dotenv
FSYNC_PUBLIC_URL=https://sync.example.org
DRIVE_PUBLIC_URL=https://drive.example.org
SYNC_API_REPLICAS=3
FSYNC_DATABASE_POOL_SIZE=12
SYNC_PG_MAX_CONNECTIONS=100
```

```sh
sync_cluster() {
    docker compose -f compose.yaml -f deploy/compose/split.yaml \
        -f deploy/compose/s3.yaml -f deploy/compose/cluster.yaml "$@"
}
sync_cluster config --quiet
SYNC_API_REPLICAS=1 sync_cluster up --build -d --wait
sync_cluster up -d --wait
sync_cluster ps
```

The API listens on host loopback port 8080 and Drive on 8081 by default. Change `SYNC_API_REPLICAS` and rerun `sync_cluster up -d --wait` to resize the API pool. Docker DNS tells the running gateway which replicas are available. Connections to a replica you remove may reconnect. Check **API replicas** in Sync admin for a single maintenance leader.

HAProxy can route to 32 API replicas by default. If you plan to run more, set `SYNC_GATEWAY_SLOTS` to at least your highest planned replica count before you start. Changing the slot count replaces the gateway. Schedule that change for a maintenance window. Until the old gateway finishes draining, new connections can fail for up to `FSYNC_SHUTDOWN_TIMEOUT_SECS` seconds.

For prebuilt [pinned images](../images/README.md) set `SYNC_API_IMAGE` and `DRIVE_WEB_IMAGE` and use `--no-build` in place of `--build`.

Budget the pool size plus two dedicated connections per clustered API, or plus one for a single server. Leave additional connections for operators, restarts and backups. For a new large database, `FSYNC_DATABASE_PARTITIONS` can pin the layout. Set `SYNC_PG_LOCKS_PER_TX` to at least `4 × partitions + 32` for a partitioned database. Read [the sizing guidance](../../docs/postgresql.md#size-the-metadata-tables) before provisioning. The default is a single partition.

### Upgrade an existing deployment

For the [schema 5 upgrade](../../docs/postgresql.md#upgrade-an-existing-postgresql-deployment) or a change of API mode, plan an outage. Preserve the deployed Compose files, environment, secrets and image digests. Drain traffic and pause any automation that could restart the old containers. Stop all other writers, including maintenance jobs.

**Files and NFS.** Leave the single API running for the [backup helper](#back-up-and-restore). Use the current deployment's project name and volume. Export `SYNC_NFS_VOLUME` for NFS and `SYNC_COMPOSE_SPLIT=true` for split deployments. The helper stops the API and leaves it stopped even if the dump fails.

```sh
SYNC_BACKUP_KEEP_STOPPED=true ./deploy/compose/storage.sh backup /private/pre-upgrade
```

**S3.** Stop every API replica and take a [matched database and bucket backup](../../docs/object-storage.md#failure-and-recovery). The file backup helper cannot archive a bucket.

Confirm the backup completed and all writers are stopped before changing images. Start one new API. Check readiness, the schema version, a known download and a new upload before adding replicas and admitting client traffic.

To roll back, stop the new APIs and restore both pre-upgrade stores to fresh targets. Use the original images **and** configuration, including the original public URLs. For example, older Drive images accept `DRIVE_OFFICE=ask` and reject the current `auto` default. Verify a known download from a fresh browser before switching traffic. Writes made after the snapshot will be absent from the restored installation.

### Choose how new spaces are stored

The default is end-to-end encrypted. To also offer server-readable spaces,
set `FSYNC_ALLOW_PLAINTEXT=true` in the API environment. Keep
`FSYNC_HOME_CONFIDENTIALITY=e2ee` unless new homes should be readable by
the operator. For a readable home and OIDC login without primary device
approval, set `FSYNC_HOME_CONFIDENTIALITY=plaintext` and
`FSYNC_PLAINTEXT_LOGIN=true`. Encrypted spaces still require approval or
recovery. These defaults never convert existing data.

For extra pools, create a private directory readable by UID 10001 containing
only `pools.toml` and its credential files. Set `SYNC_POOL_CONFIG_DIR` to
its absolute host path. The API sees it at `/run/credentials/pools`. Add
`-f deploy/compose/pools.yaml` after any overlays that replace the volume
list, including the S3 and FoundationDB overlays. For a filesystem
pool also supply `SYNC_POOL_ROOT` and `-f deploy/compose/pool-files.yaml`.
The example mounts one pre-existing directory at `/pools/archive`.

```sh
docker compose -f compose.yaml -f deploy/compose/split.yaml \
  -f deploy/compose/pools.yaml -f deploy/compose/pool-files.yaml config --quiet
```

[Configure the pool paths and credentials](../../docs/space-storage.md#deployment-paths)
and [back up all storage together](../../docs/space-storage.md#backing-up-and-restoring-named-pools).
The single-volume backup helper refuses these extra stores.

### Import a mounted folder

Start with an existing Linux mount. This example uses a local private
pool and a separate NFS export. Back up the export and pause outside
writers. Put [this example](../native-source.example.toml) in
`/etc/sync/pools/pools.toml` and create an empty private directory at
`/srv/sync-archive/managed`. UID 10001 needs read access to the settings
and read/write access to both trees. Keep the two paths separate.

From the checkout root, add these settings to your Compose environment.
Keep the same overlays on subsequent runs.

```sh
export FSYNC_ALLOW_PLAINTEXT=true
export SYNC_POOL_CONFIG_DIR=/etc/sync/pools
export SYNC_POOL_ROOT=/srv/sync-archive
export SYNC_NATIVE_SOURCE=/mnt/team
export COMPOSE_FILE=compose.yaml:deploy/compose/pools.yaml:deploy/compose/pool-files.yaml:deploy/compose/native-source.yaml
docker compose config --quiet
docker compose run --rm --no-deps drive prepare-native-source --mount nfs /pools/media
docker compose up -d
```

If you already use other overlays, keep those before the three storage
overlays. Prepare the source once using the same Sync image as the API.
For a different filesystem change the source's `mount` in the TOML and
the command together. Only the API receives the bind mount. The host
must mount the share before Compose starts.

[Offer the import in Sync Admin and choose who can use it in Drive](../../docs/space-storage.md#import-and-share-in-drive).
The default home stays encrypted. Publishing files and granting access
to everyone are separate decisions.

### Offer shared object references

Both switches default to false. Set `FSYNC_SHARED_REFS=true` on the API for
owner-approved indexing. To also support current-revision read grants,
set `FSYNC_SHARED_REF_GRANTS=true` alongside it. Restart all API replicas
with matching settings. Existing spaces keep their current behavior.
See [what the operator can learn and how to enroll a library](../../docs/impl/references.md).

### Attach an existing directory

To let other applications read and write ordinary files on the same server, [configure a filesystem library](../../docs/filesystem.md#docker-compose) and add `-f deploy/compose/filesystem.yaml` to the existing Compose command. The API needs one writer, a dedicated directory for the export and its private sibling, and persistent local storage for the index. These files and retained versions are unencrypted. Include all three directories in the backup.

## Data and credentials

| Volume | Contents | Mounted by |
| --- | --- | --- |
| `objects` | Encrypted objects and installation identity | Drive |
| `metadata` | PostgreSQL 19 data under `/var/lib/postgresql` | PostgreSQL |
| `operator` | Administrator key and optional OIDC files | Init, Drive (read-only) |
| `db-client` | Password for the unprivileged `sync` role | Init, Drive and PostgreSQL (read-only) |
| `db-owner` | PostgreSQL bootstrap password | Init, PostgreSQL (read-only) |

Init has no network access. It generates separate credentials on the first run and reuses them later. Database password files are readable across the different container UIDs in the containers mounting each secret volume. Protect access to the Docker daemon and its volume storage. The connection to PostgreSQL uses SCRAM on the private single-host bridge. For an external database configure [verified TLS](../../docs/postgresql.md).

Rotate the admin key and invalidate active operator sessions with

```sh
docker compose run --rm --no-deps -T init rotate-admin
docker compose restart drive
docker compose exec -T drive cat /run/sync/admin/token
```

Changing a database password file by itself does not change the PostgreSQL role. Keep all five volumes when replacing containers. The [official image](https://github.com/docker-library/docs/blob/master/postgres/README.md) runs database initialization scripts on an empty volume only.

## Back up and restore

The script below is for files and NFS. It compares the volume marker with the database before dumping and after restoring. For S3, stop **all** APIs and protect the [database and bucket together](../../docs/object-storage.md). Record the database recovery point and matching object versions. Test restoring to an isolated destination before accepting uploads.

A matching build of the [CloudNativePG chart](../../charts/sync/README.md#back-up-both-stores) uses the same archive format. Keep the original public URL and stop writers on the source before moving between deployments. Supply the operator key and OIDC configuration separately.

Use a trusted host and private storage. The backup script stops Drive briefly, takes a PostgreSQL custom-format dump and archives the matching object volume. It resumes Drive before checksumming the two files. Budget space for both stores. Metadata, identity records and operational labels are sensitive even though object contents are encrypted.

```sh
./deploy/compose/storage.sh backup /private/sync-snapshot
```

Use a **new** destination directory each time. Keep the whole directory, `.env`, OIDC settings and the deployed image versions. Keep copies of external secrets separately. Checksums detect damage and do not authenticate a backup. Restore only trusted archives. A server backup cannot replace user recovery keys.

Restore to an empty Compose project. Use a separate host or stop the source before reusing its public origin. Keep the source volumes until the restore has been tested.

```sh
export COMPOSE_PROJECT_NAME=sync-restored
docker compose build
./deploy/compose/storage.sh restore /private/sync-snapshot
# Import any OIDC files again before starting Drive.
docker compose up -d --wait
docker compose exec -T drive cat /run/sync/admin/token
```

This creates new database and administrator credentials. The script refuses a running Drive, a populated destination or a damaged backup. Test access in a fresh browser profile, recover an account and compare a downloaded file with the original. Pin the new project name for future operations.

## Troubleshoot

- `docker compose ps --all` should show a successful, exited init service and healthy Drive and PostgreSQL services.
- Use `docker compose logs --tail=100 drive postgres` for startup diagnostics. Keep logs private. `docker compose exec -T drive drive healthcheck` checks the local readiness endpoint.
- If the origin check fails, verify `DRIVE_PUBLIC_URL`, the forwarded Host header and the public port. If storage identity checks fail, stop and restore a matching pair of stores.
- With `mkpasswd` installed, run `docker build -f Dockerfile.drive -t sync-test:dex .` and `DRIVE_DEMO_IMAGE=sync-test:dex ./drive.sh test-compose tests/compose-dex.smoke.ts` to test operator OIDC with a private Dex instance.
- Run `./drive.sh test-compose tests/compose-postgres.smoke.ts` to exercise initialization, admin rotation, snapshot safeguards, full restore and a byte-for-byte download using disposable projects.

### Rehearse recovery and replica handoff

From the repository root, use a local Docker engine with Compose and Buildx, Node.js 24, OpenSSL and curl with `--aws-sigv4`. This builds all three runtime images under the `sync-ci/*:local` tags and tests them in isolated projects. The tests create a private TLS object store and bind test ports to loopback. They never need your deployment settings or bucket credentials.

```sh
docker buildx bake -f deploy/images/docker-bake.hcl --load
DRIVE_TEST_COMPOSE_TAG=local ./drive.sh test-compose \
  tests/compose-postgres.smoke.ts tests/compose-cluster.smoke.ts
```

The cluster test starts one API, opens Drive on a separate origin and adds two API replicas while the tab is subscribed. It checks that HAProxy keeps running, uploads a file and stops the elected maintenance worker. It writes through the two surviving APIs and brings the third back. A fresh browser recovers the account and checks both downloads byte for byte. Prometheus discovers all three targets and checks leadership. The test also checks transfer counters and that the file backup helper refuses S3 scratch storage. It scales back down to one API and checks that the same gateway still serves requests. It removes the disposable projects and keeps the prebuilt images.
