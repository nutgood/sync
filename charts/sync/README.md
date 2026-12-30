# Sync on Kubernetes

The default deployment serves Drive, the Sync API and [Sync admin](../../docs/admin.md) in one pod. The [split deployment](#separate-drive-and-sync) gives Drive its own origin and stateless replicas. By default the chart provisions a three-instance PostgreSQL 19 cluster through CloudNativePG. The default API stores encrypted objects on a separate PVC. The [cluster profile](#run-multiple-api-replicas) supports multiple API pods sharing an object store. A database failover can interrupt requests. Drive reconnects through the writable service. Plan for downtime when the application moves, restarts or upgrades.

| Component | Default | Alternatives |
| --- | --- | --- |
| Database | CloudNativePG with 20 GiB per instance | [External PostgreSQL](#use-an-existing-database), SQLite or [FoundationDB with S3](../../docs/foundationdb.md#kubernetes) |
| Files | 100 GiB ReadWriteOnce PVC | A dedicated `persistence.existingClaim` or [S3](#run-multiple-api-replicas) |
| Access | ClusterIP and local port forwarding | Gateway API or Ingress with HTTPS |
| Sign-in | Local accounts by invitation | [OpenID Connect](../../docs/oidc.md), optionally alongside local sign-in |
| Administration | Private key generated once on the volume | [Operator OIDC](#administrator-sign-in), an existing Secret or `admin.enabled=false` |

## First installation

These commands run from the repository root. Use an isolated namespace, a dynamic storage class and an installed CloudNativePG operator with PostgreSQL 19 support. The tested setup used Kubernetes 1.36, Helm 3.20 and [CloudNativePG 1.31](https://github.com/cloudnative-pg/cloudnative-pg/releases/tag/v1.31.0). If you manage your own operator, install it once per cluster. Skip this step for an existing operator, external PostgreSQL or SQLite.

```sh
helm repo add cnpg https://cloudnative-pg.github.io/charts
helm repo update cnpg
helm upgrade --install cnpg cnpg/cloudnative-pg --version 0.30.0 \
  --namespace cnpg-system --create-namespace --wait
```

Build [the same image as Compose](../../Dockerfile.drive). For a local kind cluster, run these commands, replacing `my-cluster` with the cluster name.

```sh
docker build -f Dockerfile.drive -t sync-host:local .
kind load docker-image sync-host:local --name my-cluster
helm upgrade --install team charts/sync --namespace files --create-namespace \
  --wait --timeout 10m
kubectl -n files wait --for=condition=Ready cluster.postgresql.cnpg.io/team-sync-db --timeout=5m
helm test team -n files --logs
kubectl -n files port-forward service/team-sync 8080:8080
```

If `kind load docker-image` fails with `unknown containerd config version: 4`, use a compatible kind client or import the local image directly. On a disposable kind cluster with Docker, substitute your cluster name and run the following before `helm upgrade`.

```sh
set -o pipefail
for node in $(kind get nodes --name my-cluster); do
  docker save sync-host:local | docker exec -i "$node" ctr -n k8s.io images import - || exit 1
done
```

For a remote cluster, [generate a verified image overlay](../../deploy/images/README.md#pin-verified-images) and supply it after your private values file on install and every upgrade. For your own registry, set `image.repository` and `image.tag` or `image.digest` directly in `your-values.yaml`. A digest takes precedence over the tag. Use `imagePullSecrets` for private registries. The default `sync-host:local` refers to your build.

For the port-forwarded instance, read the operator key privately in another terminal.

```sh
kubectl -n files exec deploy/team-sync -c drive -- cat /data/operator/token
```

Use it at [Sync admin](http://127.0.0.1:8080/admin/). Create an invitation, open it in a separate profile and [save the recovery key](../../drive/INSTALL.md#first-account). Without the admin console, run `kubectl -n files exec deploy/team-sync -c drive -- drive --data /data/sync invite`. Keep invitations and keys out of logs. Choose the final public origin **before** registering real users.

## Separate Drive and Sync

Start from [homelab.yaml](../../deploy/helm/homelab.yaml). The example runs one Sync API on port 8080 with encrypted objects on [NFS](../../docs/nfs.md), three CloudNativePG instances with independent block volumes, and two stateless Drive pods on port 8081. The default combined deployment remains available with `web.enabled=false`.

1. Choose matching [API and Drive image digests](../../deploy/images/README.md) for `image` and `web.image`. Grant the cluster read access to both. Pre-create the NFS claim and verify the mount permissions. Pick a block storage class for the database.
2. Set the API `publicUrl`, Drive `web.publicUrl` and optional private `admin.publicUrl`. Keep these origins stable. Configure the public Gateway listener or switch to Ingress with `ingress.tlsSecret` and `web.tlsSecret`. These routes never add the private hostname.
3. For [Pocket ID](../../docs/oidc.md), create two clients and two Kubernetes Secrets, each containing the key `client-secret`. Register `/drive/oidc/callback` on the **Drive** origin and `/admin/oidc/callback` on the **admin** origin. Restrict the operator client in Pocket ID and set the exact signed group or subject allowlist in the chart. The sample uses OIDC only and requires invitations for new Drive accounts. Verify operator access before disabling an existing key or local login.
4. Route the private hostname through a separate, tailnet-only proxy to the **API** Service, preserving the original Host. Restrict the API Service to trusted proxies. Reject forged Host and forwarding headers at the public edge. The application also rejects operator paths on the public API when the private hostname is configured.
5. Copy the example into private values, then run the following from the repository root.

```sh
helm upgrade --install team charts/sync --namespace files --create-namespace \
  -f private.yaml --wait --timeout 10m
kubectl -n files wait --for=condition=Ready cluster.postgresql.cnpg.io/team-sync-db --timeout=10m
helm test team -n files --logs
```

The web pods have no storage mount by default. They receive no service account token, database access or OIDC credentials. Set `networkPolicy.enabled=true` and configure `networkPolicy.ingressFrom` to restrict inbound traffic and deny web pod egress on clusters that enforce NetworkPolicy. The browser talks to the API. List extra first-party [browser apps](../../docs/browser-apps.md) in `browserApps`, each with a unique `origin` and `clientId`. An additional application needs its own deployment. The chart only serves Drive.

For [Office](../../docs/impl/office.md#local-mirror), the default `web.office.mode: auto` downloads the full editor directly in the browser on first Office use. Choose `ask` to require a click before contacting the vendor. Use `"off"` to disable the optional suite. For a local mirror choose `local` and set `web.office.existingClaim` to a separate claim containing the four verified gzip files. The chart mounts it read-only on the web service. A split deployment needs a volume readable by every web replica.

Keep at least two web replicas for rolling updates. The API uses Recreate with a single writer when using a file volume. A PostgreSQL standby or another web replica cannot take over object writes. The [offline backup](#back-up-both-stores) procedure removes the web deployment during maintenance.

### Update the web pods without missing assets

Each release has its own hashed script and style names. While old and new web pods overlap, a browser can load the page from one and request its files from the other, which returns 404. Reloading after the rollout fixes the page. A tab left open can also fail later, when it first opens a viewer or editor from the replaced release.

`web.assetImages` lists other Drive web images whose hashed assets every pod serves in addition to its own. Init containers copy them into a temporary volume. The page itself always comes from `web.image`. To replace release A with B, run two upgrades and wait for each rollout to finish.

1. Keep `web.image` at A and set `web.assetImages` to B. Every pod can now serve both sets, and browsers still load A.
2. Set `web.image` to B and `web.assetImages` to A. Both page versions now find their files on every pod. Leave A listed until the next update to cover open tabs.

```yaml
web:
  image:
    repository: ghcr.io/nutgood/drive
    digest: sha256:<release A>
  assetImages:
    - repository: ghcr.io/nutgood/drive
      tag: main
      digest: sha256:<release B>
      pullPolicy: IfNotPresent
```

The registry must still hold every listed image. Each one adds about 25 MB to the memory of every web pod. Change the API `image` in the second upgrade. This covers only static files. It does not apply to the combined image, where a cluster rollout has the same overlap. Use the split deployment there.

## Run multiple API replicas

For a new installation on an existing FoundationDB cluster, follow the [FoundationDB checklist](../../docs/foundationdb.md#kubernetes) and [example values](../../deploy/helm/foundationdb.yaml). The chart provisions a StatefulSet with a writable coordinator file per API and a private peer port. The database is operated separately. PostgreSQL pool, partition and promotion settings do not apply.

Use the [cluster example](../../deploy/helm/cluster.yaml) with [PostgreSQL and a dedicated S3 prefix](../../docs/replicas.md). The API and the web app have independent replica counts. Keep the API hostname stable and send all requests, including WebSockets, to ready backends. No sticky sessions are required.

### Prepare the deployment

1. Start with an empty database and a new, empty prefix. Enabling S3 on a file installation cannot migrate the encrypted objects. Use the [object storage checklist](../../docs/object-storage.md) for bucket operations, retention and restore requirements. Keep the marker, bucket and metadata together.
2. Copy the example to `your-values.yaml`. Replace the example hosts, issuer, OIDC clients, allowed administrator group and Secret names. Set `image.digest` and `web.image.digest` from the same release. Configure the [private admin route](#separate-drive-and-sync) and both public origins at your gateway. The example leaves route creation to the operator.
3. Configure `s3.bucket`, `region`, `prefix` and the HTTPS `endpoint`. Leave the endpoint empty for AWS. Use `s3.caSecret` and `caKey` for private trust roots. Set `s3.bulkDelete: false` if the service lacks verbose multi-object deletion receipts. Bound concurrency with `s3.maxRequests` per API.
4. Choose a credential source below. Use operator OIDC with `admin.keyLogin: false` or supply an existing `admin.existingSecret`. S3 pods have no persistent shared directory for an automatically generated key.
5. Size [database connections and locks](#plan-capacity) and storage. Rehearse the backup and recovery procedure before routing users.

### Supply object credentials

The example uses `s3.auth: files`. Create `s3.existingSecret` with two keys. The chart projects only those entries into the API. Override their names with `accessKeyIdKey` and `secretAccessKeyKey`. For a fixed session token, set `sessionTokenKey` as well. Restart the pods after a rotation.

```sh
kubectl -n files create secret generic sync-objects \
  --from-file=access-key-id=secrets/access-key-id \
  --from-file=secret-access-key=secrets/secret-access-key
```

Alternatively, use `web-identity` with a pre-created ServiceAccount. Configure the role trust policy for the cluster's issuer, the exact namespace and ServiceAccount subject, and the expected audience. The chart projects a [short-lived token](https://kubernetes.io/docs/concepts/storage/projected-volumes/#serviceaccounttoken) with that audience. The standard Kubernetes API token remains disabled. Allow egress to the identity exchange endpoint.

```yaml
s3:
  auth: web-identity
  existingSecret: ""
  serviceAccountName: sync-objects
  roleArn: arn:aws:iam::123456789012:role/sync-objects
  audience: sts.amazonaws.com
```

### Plan capacity

- `cluster.replicas` defaults to 1. Set `cluster.enabled: true` to enable coordination, including when starting with one API. Keep it enabled as you scale. The chart rejects a second API on file storage.
- Each PostgreSQL API needs `database.poolSize + 1` connections for the pool and a dedicated admission session. Cluster mode needs `database.poolSize + 2` for a second dedicated session. A [rolling update](https://kubernetes.io/docs/concepts/workloads/controllers/deployment/#rolling-update-deployment) can leave terminating pods using connections beyond the surge. With CNPG, the chart budgets two generations for rolling updates, one for Recreate and ten extra connections. At the default pool size of 12 this requires 23 slots for one file server or 94 for three rolling replicas. Above 100 or with an explicit override, set `database.cnpg.parameters.max_connections` as a quoted string. Leave additional headroom for your other clients and repeated rollouts. Check external database limits yourself.
- `database.partitions: 0` detects an existing layout and creates an unpartitioned layout by default. Only a new database can select a different count. For a pinned partition count greater than one the chart checks the [PostgreSQL lock floor](../../docs/postgresql.md#size-the-metadata-tables) and raises the PostgreSQL 19 setting in CNPG if needed. Explicit database parameters take precedence and must meet the floor. Keep the same settings on every primary and standby.
- Each API uses a separate disk-backed `emptyDir` sized for `uploads.spoolSize` plus 128 MiB. The default [ephemeral storage request](https://kubernetes.io/docs/concepts/storage/ephemeral-storage/) reserves another 128 MiB for temporary files and logs. Set `resources.requests.ephemeral-storage` to override it. Account for all replicas and surge capacity. Set any storage limit high enough to avoid eviction under load.
- The scheduler prefers separate nodes for the API replicas. Provide `affinity` for a stricter placement policy. With two or more replicas a [disruption budget](https://kubernetes.io/docs/concepts/workloads/pods/disruptions/) allows one voluntary API disruption at a time. It cannot prevent a machine failure or limit a Deployment rollout.

### Start, update and recover

```sh
helm upgrade --install team charts/sync -n files -f your-values.yaml \
  --set cluster.replicas=1 --wait --timeout 10m
helm test team -n files
# Verify the first API and storage pairing before bringing up the other pods.
helm upgrade team charts/sync -n files -f your-values.yaml --wait --timeout 10m
helm test team -n files
kubectl -n files get pods -l app.kubernetes.io/instance=team -o wide
```

In [Sync admin](../../docs/admin.md), check the replica count and one active maintenance leader. Upload a test file, replace a pod and download the file from another browser. Also test revocation, identity redirects and failover through the real gateway.

- **Compatible restarts only.** With `cluster.rollingUpdate: true`, Kubernetes may add one new pod, waits for ten seconds of readiness and targets zero unavailable pods. A [pre-stop hook](https://kubernetes.io/docs/concepts/workloads/pods/pod-termination/) pauses for `cluster.drainSeconds` (default 5) before SIGTERM. The API then refuses new work, closes sockets and lets running requests [finish](../../docs/replicas.md#stop-a-server). Raise `cluster.drainSeconds` for slower load balancers and `terminationGracePeriodSeconds` (default 60) for slow uploads. The API may drain for the whole grace period except `cluster.drainSeconds` and 15 seconds to exit, so 40 seconds in the default cluster profile and 45 with a single API. `shutdownTimeoutSeconds` sets a fixed limit instead. Plan for client reconnects.
- **Schema, authentication policy or deployment mode changes.** Drain traffic, pause reconciliation and set `maintenance: true` using the **currently installed** chart and values. Verify every serving process has stopped, including outside this release. In the S3 profile the API scales to zero and the web deployment is removed. Complete a paired backup, follow the [schema upgrade instructions](../../docs/postgresql.md#upgrade-an-existing-postgresql-deployment), then start a single new API before scaling. Use your complete values with the new chart. Avoid `--reuse-values` across chart versions.
- **Restore or rollback.** Follow [object recovery](../../docs/object-storage.md#failure-and-recovery) for S3 deployments. The file-volume archive helper below does not copy a bucket. Restore the matching database and object versions in isolation, check a known file and verify access before switching traffic. Rolling back only an image after a schema change can leave the older build unable to start.

## Collect metrics

Follow [the monitoring guide](../../docs/monitoring.md#kubernetes) to enable the private headless metrics Service, set a dedicated token Secret and authorize the collector in NetworkPolicy. Prometheus discovers the individual API pods, including unready ones. The chart leaves metrics disabled by default.

## Route a public origin

Copy [the Gateway API example](../../deploy/helm/gateway.yaml) or [the Ingress example](../../deploy/helm/ingress.yaml). Replace the example domains, registry, route parent or class, storage and Secret references. Validate the configuration with the API server before installing it.

```sh
helm template team charts/sync -n files -f your-values.yaml | \
  kubectl apply --dry-run=server -n files -f -
```

- Set `publicUrl` to the exact HTTPS origin without a path or trailing slash. Both routing templates derive the hostname from it. Terminate TLS at your gateway or ingress controller. For Gateway API, permit routes from the release namespace on the specified HTTPS listener.
- Preserve Host, WebSocket upgrades, long-lived streams and encrypted upload bodies. Serve the root paths unchanged. Avoid logging query strings and caching private responses.
- By default Sync ignores forwarded addresses, so all anonymous requests through one gateway address share a single budget of 10 requests per second with a burst of 50. A busy sign-in period can then return 429 to unrelated users. Signed-in requests count against their account. Enable `trustProxy` to count each client separately, but only if the gateway **overwrites** `X-Forwarded-For` and is the only way to reach Drive. Sync uses the first address in that header, so a gateway that appends to it lets clients choose their own address and evade the limits. With `networkPolicy.enabled`, set `ingressFrom` to your actual gateway sources and use a policy-enforcing CNI. The chart also permits the Helm test pod. Egress is unrestricted unless you specify rules. Allow DNS, database, identity provider, object store and credential exchange traffic as needed. The web policy blocks egress.
- The pod runs as UID and GID 10001, drops Linux capabilities, uses a read-only root filesystem and has no Kubernetes API token. Ensure the storage driver honors `fsGroup` or pre-provision writable directories. Restrict access to Secrets, pod execution, volumes and backups.

### Supply credentials

Create Secrets in the release namespace with a secret manager or local files. The example below assumes an existing namespace, a private copy of the Drive executable and an OIDC client secret stored in a file.

```sh
umask 077
mkdir -p secrets
./drive admin-key --out secrets/admin-token
kubectl -n files create secret generic sync-admin --from-file=token=secrets/admin-token
kubectl -n files create secret generic sync-oidc --from-file=client-secret=secrets/oidc-client
```

Set `admin.existingSecret` and `oidc.existingSecret` to those names. Only the selected keys are mounted. Keep secret values out of Helm inputs and release history. Register the exact redirect URI `https://drive.example.org/drive/oidc/callback`. For a public PKCE client, omit `oidc.existingSecret`. Use `oidc.caSecret` for a private issuer CA. Keep `oidc.registration: invite` unless all users of that identity provider client may create accounts. Test recovery before disabling local login. See [OIDC settings and native clients](../../docs/oidc.md).

After rotating credentials or replacing a CA bundle, restart the application with `kubectl -n files rollout restart deployment/team-sync` and check readiness. A restart invalidates active administrator sessions. To rotate a generated operator key, switch to a new managed Secret. If you later switch back to volume-based authentication, the old key is still on the volume.

### Administrator sign-in

Register the exact callback `https://drive.example.org/admin/oidc/callback`. Mount a separate client Secret and configure [allowed subjects or groups](../../docs/admin.md#operator-sign-in-with-openid-connect). For example, the following uses a dedicated issuer and the `client-secret` key in an existing Kubernetes Secret.

```yaml
admin:
  enabled: true
  keyLogin: true
  oidc:
    enabled: true
    issuer: https://login.example.org
    clientId: sync-admin
    existingSecret: sync-admin-oidc
    clientSecretKey: client-secret
    groups: ["sync-operators"]
```

For a shared Drive client, set `admin.oidc.useDrive: true` and remove the admin provider credentials, issuer and client ID. Register both callbacks. To use subject IDs alone, replace `groups` with `subjects` and quote each ID. After a successful sign-in set `admin.keyLogin: false` to stop mounting or generating an operator key. This preserves previously issued keys on persistent storage. To disable the console, set both `admin.enabled` and `admin.oidc.enabled` to false.

## Configure storage

For an existing NAS, see [PostgreSQL and NFS](../../docs/nfs.md). Set `persistence.requireNfs: true` to reject an unmounted directory on startup. The NFS export and the PostgreSQL storage must be separate.

The default cluster uses the operator's `-rw` service, the application role `sync`, its generated password and the public CA certificate. The chart rejects non-TLS network connections to this database. The server verifies the database hostname and certificate and waits up to four minutes for a writable connection on startup.

With three or more database instances the default requires one synchronous standby and enables failover quorum. Losing the required quorum can stop writes. `database.cnpg.synchronous: preferred` allows writes when synchronous standbys are unavailable. Set it to `"off"` for asynchronous replication. With one or two instances the chart omits synchronous replication. See [replication and failure modes](https://github.com/cloudnative-pg/cloudnative-pg/blob/v1.31.0/docs/src/replication.md). Spread database instances over independent failure domains and provision storage for WAL and growth.

Policies that allow a local commit without a synchronous copy can lose acknowledged writes on promotion. A stale database can also reference deleted files. For [recovery without that loss](../../docs/postgresql.md#handle-a-missing-synchronous-standby), keep the synchronous requirement in force, fence the old primary and promote only a standby with all acknowledged transactions. For file volumes also fence a lost API node before mounting its volume elsewhere.

File storage uses one API replica with a Recreate strategy. Keep the data PVC mounted even with an external database. Set the per-account `quota` and provision enough aggregate capacity. Quotas do not reserve space in the volume.

### Space policy and named pools

The default encrypted policy needs no extra volumes or configuration.
`spaces.allowPlaintext` offers a new server-readable space type.
`spaces.home` chooses the initial home type. With OIDC and readable spaces
enabled, `spaces.plaintextLogin` lets a new device access a readable home
without access to encrypted spaces. Review the [disclosure and enrollment
rules](../../docs/space-storage.md#operator-defaults) before changing these values.

Set `spaces.sharedReferences` to `index` to offer owner-approved relation
indexing or `grants` to also offer current-revision read access. The default
is `disabled`. This is independent of space confidentiality. Review the
[disclosure and rollout guide](../../docs/impl/references.md) before enrolling
a library. Use the same setting on every API replica.

Use the [pool example](../../deploy/helm/spaces.yaml) as an additional values
file. Create a dedicated Secret in the release namespace with `pools.toml`
and **only** the credential files that it references. The API mounts these
keys read-only under `/run/credentials/pools`. List each credential key in
`spaces.credentialKeys`. The chart projects `pools.toml` automatically.

Every `spaces.mounts` entry requires an existing dedicated PVC. Match the
[configured mount and directory](../../docs/space-storage.md#deployment-paths)
and use a driver that preserves ownership and mode bits on existing files.
For multiple replicas use a shared read-write volume or a qualified S3 pool.
For just S3 pools leave `spaces.mounts` empty. Keep provider traffic
reachable through any egress policies. Restart API pods after changing
Secret contents and verify readiness on every replica before admitting writes.
Readiness does not cover named pools. Check `fsync_storage_pools` or the log of
each API for an [offline pool](../../docs/space-storage.md#when-a-pool-is-offline).

Maintenance mode leaves additional volumes and credentials unmounted.
Follow the [paired recovery procedure](../../docs/space-storage.md#backing-up-and-restoring-named-pools)
for deployments with extra stores.

### Import a mounted folder

The [mounted source example](../../deploy/helm/native-source.yaml) uses
two existing claims. `sync-archive` holds private Sync data and needs
an empty `managed` directory. `sync-media` contains the files you want to
import. Use a dedicated Secret named `sync-pools` with
[this configuration](../../deploy/native-source.example.toml) as
`pools.toml`. Match both mount types to the actual volumes. For multiple
replicas both claims must support shared reads and writes.

Before starting the API, mount `sync-media` at `/pools/media` in a setup
pod using the API image and UID/GID 10001. With the example's NFS volume
run `drive prepare-native-source --mount nfs /pools/media` once. Use a
storage driver that preserves the private `.sync-staging` directory's
owner and mode `0700`. Check how your driver handles `fsGroup` before
attaching an existing share. The chart uses `OnRootMismatch`.

Apply the extra values file and [offer the import in Sync Admin](../../docs/space-storage.md#import-and-share-in-drive).
Only the API pods receive these mounts. The owner reviews the files and
can share the space with all current and future users in Drive.

### Upload limits

The API pod stages uploads under `/data/sync/tmp`. Reserve room for `uploads.spoolSize` (default `2GiB`) plus other files on the data volume. `uploads.maxConcurrent`, `uploads.maxPerAccount` and `uploads.idleTimeoutSeconds` control admission and stalled transfers. See [upload limits](../../docs/upload-limits.md) for response codes and sizing.

### Use an existing database

Use [the external values file](../../deploy/helm/external.yaml) with an empty database owned by an unprivileged application role. Supply the database URI and password as files. A URI for the example might contain `postgresql://sync@db.example.org:5432/sync?sslmode=require`.

```sh
kubectl -n files create secret generic sync-postgres \
  --from-file=url=secrets/database-url --from-file=password=secrets/database-password
kubectl -n files create secret generic sync-postgres-ca --from-file=ca.crt=secrets/database-ca.crt
```

Omit `caSecret` for a publicly trusted certificate. Omit `passwordKey` if the password is already in the URI. For a small installation use `database.mode: sqlite`. The PostgreSQL operator is optional in both modes. Changing the mode does **not** copy existing data. Use the [offline migration procedure](../../docs/postgresql.md) and preserve the volume marker.

## Attach a filesystem library

A single Linux API can also expose ordinary files on a dedicated volume. Follow [the Kubernetes library guide](../../docs/filesystem.md#kubernetes) for the `filesystem` values, Secret, two existing claims and the permission checks **before** attaching existing data. The files and their history are plaintext. Only the API mounts these claims. The catalog must use storage with local SQLite locking. Include the exported directory, private history and index in one coordinated backup.

## Back up both stores

The [backup helper](../../deploy/helm/storage.sh) works with this chart's CloudNativePG mode and **file storage** and shares the [Compose backup format](../../deploy/compose/README.md). It needs Helm, kubectl, a SHA-256 utility and operator access to the two pods. It streams the dump and file archive to the local machine. Budget time and space for the full dataset. Keep credentials, chart version and private values separately. Pause GitOps reconciliation and any other writers for the entire operation.

Choose the context and **check the namespace and deployment**. Use the same chart version and values as the running release. The sample assumes context `my-cluster`, namespace `files`, release `team` and deployment `team-sync`.

```sh
mkdir -p -m 700 backups
context=my-cluster
kubectl --context "$context" -n files get deploy,cluster.postgresql.cnpg.io
helm upgrade team charts/sync -n files --kube-context "$context" \
  --reuse-values --set maintenance=true --wait --timeout 5m
deploy/helm/storage.sh backup ./backups/team-01 "$context" files team-sync
helm upgrade team charts/sync -n files --kube-context "$context" \
  --reuse-values --set maintenance=false --wait --timeout 5m
helm test team -n files --kube-context "$context" --logs
```

The backup directory itself must be new. Maintenance replaces Drive with an idle, non-serving container that mounts only the PVC. The helper never changes the selected context or exits maintenance automatically. If backup fails, inspect the error and explicitly start Drive again.

The archive contains `metadata.dump`, `objects.tar` and `SHA256SUMS`. It includes account and session data, the volume marker and encrypted objects. It excludes the operator key. Keep an encrypted copy off-cluster. Checksums detect corruption. Restore only trusted backups. Keep each user's recovery key separate from server backups.

For large installations, configure operator-native `database.cnpg.plugins`, `backup`, `scheduledBackup` and `monitoring` values as needed. The chart supplies the cluster reference. The [CloudNativePG backup guide](https://github.com/cloudnative-pg/cloudnative-pg/blob/v1.31.0/docs/src/backup.md) covers six-field schedules, the Barman Cloud plugin and volume snapshots. Install snapshot CRDs, a controller and a compatible CSI driver before relying on snapshots. The operator must detect snapshot support on startup. Coordinate the database recovery point with a snapshot of the Drive PVC while writers are stopped. A ScheduledBackup alone omits the files. [Rehearse the recovery](#recover-a-database-backup) before relying on it.

### Recover a database backup

Use this for backups taken by CloudNativePG, including every S3 deployment. The chart passes `database.cnpg.recovery` to the operator's `bootstrap.recovery` and `database.cnpg.externalClusters` to its field of the same name. The [recovery guide](https://github.com/cloudnative-pg/cloudnative-pg/blob/v1.31.0/docs/src/recovery.md) lists all settings. Start from the [example values](../../deploy/helm/recovery.yaml).

The operator reads these settings only when it creates a Cluster. They never change or rewind an existing one. The default chart also **keeps** the old Cluster after an uninstall. Recover under a new release name, which gives the database a new name as well.

1. **Fence the old installation.** Stop its API pods, routes and any automation that could restart them. Two installations must never use the same bucket prefix or file volume. The recovered server also deletes objects, so for a rehearsal use a **copy** of the objects under a separate prefix or volume.
2. **Choose matching objects.** They must include everything the database referenced at the recovery point. Deleted S3 objects stay for only seven days by default, so an older point needs retained object versions. Keep the installation marker. After losing just the database, the original prefix or data volume can be reused.
3. **Prepare the namespace.** Create the ObjectStore or VolumeSnapshot and its credentials, the S3, OIDC and operator Secrets, and the certificates that the values refer to. For file storage, set `persistence.existingClaim` to a volume that holds the matching files. The operator generates a new database password and CA for the recovered Cluster.
4. **Set the source.** Copy `deploy/helm/recovery.yaml` to a private `recovery-source.yaml` file. Edit that copy to point `externalClusters` at the old archive. Its `serverName` is the old Cluster, `<fullname>-db`. Give the new Cluster's own archive a different `serverName`. The operator refuses to archive into a location that already has data. Keep the PostgreSQL major version, and keep `max_connections`, `max_locks_per_transaction` and similar limits at least as high as before.
   By default the operator replays the whole archive. To stop at a specific time, set `database.cnpg.recovery.recoveryTarget.targetTime` in your copy. Check that the time matches the objects you retained.
5. **Create the database offline.** Keep the public origin and use the full private values in `recovery-values.yaml`. Pin the image release that wrote the backup. Pass your edited source file last. Helm takes the last value for each setting and replaces whole lists, including `externalClusters` and `plugins`.

```sh
helm install recovered charts/sync -n recovery --kube-context "$context" \
  --create-namespace -f recovery-values.yaml -f recovery-source.yaml \
  --set maintenance=true --set ingress.enabled=false --set httpRoute.enabled=false \
  --wait --timeout 10m
kubectl --context "$context" -n recovery wait --for=condition=Ready \
  cluster.postgresql.cnpg.io/recovered-sync-db --timeout=2h
```

With maintenance on, no API connects during the recovery. Check the recovered point before starting one.

6. **Start one API without routes.** Upgrade with the same files, `maintenance=false` and, in cluster mode, `cluster.replicas=1`. A missing or different installation marker stops the server. Then run `helm test`, recover an account in a fresh browser, download a known file and check access revocations made after the recovery point.
7. **Open traffic.** Enable the routes and remaining replicas and take a new base backup right away. Leave the recovery values in place for this release.

For an existing external cluster or a recovery that you run outside the chart, connect the result with [`database.mode: external`](#use-an-existing-database) instead.

### Restore to a new release

Use an isolated namespace with the same public origin, a **new** database, a **new** data volume, no active traffic and no other writers. Prepare the Secret references in advance. Remove any existing claim reference from the restore values. Keep routes disabled until cutover. The old and restored installations must never accept writes concurrently.

```sh
helm install recovered charts/sync -n recovery --kube-context "$context" \
  --create-namespace -f recovery-values.yaml --set maintenance=true \
  --set ingress.enabled=false --set httpRoute.enabled=false --wait --timeout 10m
deploy/helm/storage.sh restore ./backups/team-01 "$context" recovery recovered-sync
helm upgrade recovered charts/sync -n recovery --kube-context "$context" \
  --reuse-values --set maintenance=false --wait --timeout 10m
helm test recovered -n recovery --kube-context "$context" --logs
```

The helper checks the archive before writing and refuses a nonempty database or file directory. After an interrupted restore start over on fresh targets. Check user access, recover from a fresh browser and download a known file through the original origin before enabling traffic. A volume without an operator key gets a new one on normal startup. For external PostgreSQL or SQLite, use the same maintenance window with your own database backup and PVC tooling.

## Upgrades and removal

Back up before upgrades. Use a new immutable image tag or digest and keep the public origin stable. Run `helm upgrade` with the full private values file, check `kubectl -n files rollout status deploy/team-sync` and rerun `helm test`. Startup and liveness check `/healthz`. Readiness also checks metadata and the object directory through `/readyz`. Both return a status without account details.

By default Helm retains the application PVC **and the running database cluster** on uninstall. Deleting the namespace can delete both. The operator may still incur compute and storage costs. Inventory retained resources and verify backups before removing them. The completed Helm test pod remains available for logs until the next test. Reuse the same release and resource names to reattach retained objects. Avoid changing storage modes, release names or claim names during routine upgrades.

## Reproduce the checks

`deploy/helm/check.sh` lints the chart and checks valid and invalid configurations without a cluster. For the browser and database test, prepare a disposable kind cluster, the operator, the locally loaded image above, Node.js and Chromium. From the repository root run

```sh
DRIVE_TEST_KIND_CONTEXT=kind-my-cluster ./drive.sh test-helm
```

The test creates its own restricted namespace, checks encrypted database connections and a cold start, replaces the primary pod, writes again and compares the original download byte for byte. It backs up the stopped instance, restores to a fresh release, repeats the browser checks and removes only its test namespace. Use `DRIVE_TEST_HELM_IMAGE` for another locally loaded image tag. See [all chart values](values.yaml).
