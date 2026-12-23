# Sync on Kubernetes

The default deployment serves Drive, the Sync API and [Sync admin](../../docs/admin.md) in one pod. The [split deployment](#separate-drive-and-sync) gives Drive its own origin and stateless replicas. By default the chart provisions a three-instance PostgreSQL 19 cluster through CloudNativePG. Drive stores encrypted objects on a separate PVC. A database failover can interrupt requests. Drive reconnects through the writable service. Plan for downtime when the application moves, restarts or upgrades.

| Component | Default | Alternatives |
| --- | --- | --- |
| Database | CloudNativePG with 20 GiB per instance | [External PostgreSQL](#use-an-existing-database) or SQLite |
| Files | 100 GiB ReadWriteOnce PVC | Set `persistence.existingClaim` to a dedicated writable PVC |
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

For a remote cluster, use the [published images](../../deploy/images/README.md) or your own registry. Set `image.repository` and `image.tag` or `image.digest` in a private values file and supply `-f your-values.yaml` on install and every upgrade. A digest takes precedence over the tag. Use `imagePullSecrets` for private registries. The default `sync-host:local` refers to your build.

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

For [Office](../../docs/impl/office.md#local-mirror), the default `web.office.mode: ask` lets each browser approve its own download of the full editor. Use `"off"` to disable the optional suite. For a local mirror choose `local` and set `web.office.existingClaim` to a separate claim containing the four verified gzip files. The chart mounts it read-only on the web service. A split deployment needs a volume readable by every web replica.

Keep at least two web replicas for rolling updates. The API uses Recreate with a single writer when using a file volume. A PostgreSQL standby or another web replica cannot take over object writes. The [offline backup](#back-up-both-stores) procedure removes the web deployment during maintenance.

## Route a public origin

Copy [the Gateway API example](../../deploy/helm/gateway.yaml) or [the Ingress example](../../deploy/helm/ingress.yaml). Replace the example domains, registry, route parent or class, storage and Secret references. Validate the configuration with the API server before installing it.

```sh
helm template team charts/sync -n files -f your-values.yaml | \
  kubectl apply --dry-run=server -n files -f -
```

- Set `publicUrl` to the exact HTTPS origin without a path or trailing slash. Both routing templates derive the hostname from it. Terminate TLS at your gateway or ingress controller. For Gateway API, permit routes from the release namespace on the specified HTTPS listener.
- Preserve Host, WebSocket upgrades, long-lived streams and encrypted upload bodies. Serve the root paths unchanged. Avoid logging query strings and caching private responses.
- Enable `trustProxy` only if the trusted proxy rewrites `X-Forwarded-For` and is the only way to reach Drive. With `networkPolicy.enabled`, set `ingressFrom` to your actual gateway sources and use a policy-enforcing CNI. The chart also permits the Helm test pod. Egress is unrestricted unless you specify rules. Allow DNS, database and identity provider traffic. The policy selects only the application pod.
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

Drive uses one replica and a Recreate strategy because file locks, local maintenance and live connections belong to one process. Keep the data PVC mounted even with an external database. Set the per-account `quota` and provision enough aggregate capacity. Quotas do not reserve space in the volume.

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

## Back up both stores

The [backup helper](../../deploy/helm/storage.sh) works with this chart's CloudNativePG mode and shares the [Compose backup format](../../deploy/compose/README.md). It needs Helm, kubectl, a SHA-256 utility and operator access to the two pods. It streams the dump and file archive to the local machine. Budget time and space for the full dataset. Keep credentials, chart version and private values separately. Pause GitOps reconciliation and any other writers for the entire operation.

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

For large installations, configure operator-native `database.cnpg.plugins`, `backup`, `scheduledBackup` and `monitoring` values as needed. The chart supplies the cluster reference. The [CloudNativePG backup guide](https://github.com/cloudnative-pg/cloudnative-pg/blob/v1.31.0/docs/src/backup.md) covers six-field schedules, the Barman Cloud plugin and volume snapshots. Install snapshot CRDs, a controller and a compatible CSI driver before relying on snapshots. The operator must detect snapshot support on startup. Coordinate the database recovery point with a snapshot of the Drive PVC while writers are stopped. A ScheduledBackup alone omits the files.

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
