# Monitor Sync

The `drive` and `fsync-server` executables can serve [Prometheus text metrics](https://prometheus.io/docs/instrumenting/exposition_formats/) on a separate HTTP listener. Both the listener and HTTP instrumentation are off by default. The Drive web container does not run a collector or receive its credentials. Public API routes, `/healthz` and `/readyz` are unchanged.

A scrape reads one process's counters, including while it has lost database admission. It makes no database queries or object storage requests. Counters restart at zero with the process. Monitor the database, object store, disk, gateway and backups separately.

## Enable the listener

Generate a dedicated random token. Keep it separate from operator, user and service account credentials. This example creates a private directory and refuses to overwrite an existing token.

```sh
install -d -m 700 "$HOME/.config/sync-monitor"
export SYNC_METRICS_TOKEN_FILE="$HOME/.config/sync-monitor/token"
(umask 077 && set -C && openssl rand -hex 32 > "$SYNC_METRICS_TOKEN_FILE")
```

Restrict access to the server and collector. The listener speaks plain HTTP. Keep traffic on a private host network or use an encrypted network or TLS proxy between hosts. Never publish this port through the Drive or API ingress. Restrict access to the collector as well. It retains operational history.

### Native server

Set these variables on each server process. Use a distinct local port per process on the same address.

```sh
export FSYNC_METRICS_LISTEN=127.0.0.1:9091
export FSYNC_METRICS_TOKEN_FILE="$SYNC_METRICS_TOKEN_FILE"
```

The standalone `fsync-server` also accepts a `[metrics]` table with `listen` and `token_file`. Both settings must be present together. Startup fails on an unreadable or invalid token file or a port conflict. The token is one line of 32–512 printable ASCII characters without spaces. The server reads it at startup. Rotate it by replacing the file and restarting the servers and collector with matching credentials.

Check the listener locally without putting the token on the command line.

```sh
printf 'Authorization: Bearer %s\n' "$(cat "$SYNC_METRICS_TOKEN_FILE")" |
  curl --noproxy '*' --fail --silent --show-error --header @- http://127.0.0.1:9091/metrics
```

Only `GET /metrics` accepts this credential. Keep the token out of query strings, logs and shell tracing. A missing or incorrect credential returns 401. The listener accepts up to eight simultaneous connections, each limited to five seconds.

### Docker Compose

Keep your existing project name, pins, environment files and storage or split-origin overlays. Append [metrics.yaml](../deploy/compose/metrics.yaml) to expose each API as `sync-api-metrics:9091` on the internal `metrics` network. Nothing publishes that port on the host. `SYNC_METRICS_TOKEN_FILE` must be an absolute path on the Docker host.

Compose mounts the host file read-only. Grant read access to the API user, UID 10001, and to your collector. For a rootful Linux daemon with the example collector and no UID remapping, a host with ACL support can use `setfacl -m u:10001:r,u:65534:r "$SYNC_METRICS_TOKEN_FILE"`. Verify the effective IDs for rootless or user namespace deployments. Keep the parent directory private.

For an existing collector, join it to this project's metrics network and adapt the [scrape job](../deploy/monitoring/prometheus.yaml). To run the example collector locally, also append [prometheus.yaml](../deploy/compose/prometheus.yaml). For example, on a fresh combined installation with prebuilt images, run

```sh
docker compose -f compose.yaml -f deploy/compose/metrics.yaml \
  -f deploy/compose/prometheus.yaml up --no-build -d --wait
```

Open [Prometheus targets](http://127.0.0.1:9090/targets) on the Docker host. Use `SYNC_PROMETHEUS_PORT` to change the loopback port. Only the collector joins the extra `console` bridge that Docker uses to publish this port. The console has no built-in sign-in in this example. Do not forward it to an untrusted network.

The `samples` volume holds history with seven-day and 2 GB block retention limits. Budget extra space for current samples, the write-ahead log and compaction. These samples are independent of the Sync backup. After replacing a bind-mounted token file, recreate the affected containers to pick up the new file.

### Kubernetes

Create an independent Secret in the API namespace and provision the same token for your private collector through its normal secret management. Keep the token out of values files. For example, if the namespace already exists, run

```sh
kubectl -n files create secret generic sync-monitor --from-file=token="$SYNC_METRICS_TOKEN_FILE"
```

Add the following settings to your [Helm values](../charts/sync/README.md). This example assumes you already use `networkPolicy.enabled` with the appropriate API gateway selectors and a network plugin that enforces the policy. Replace the collector labels with those actually deployed.

```yaml
metrics:
  enabled: true
  existingSecret: sync-monitor
  tokenKey: token
  ingressFrom:
    - namespaceSelector:
        matchLabels:
          kubernetes.io/metadata.name: monitoring
      podSelector:
        matchLabels:
          app.kubernetes.io/name: prometheus
```

If you enforce isolation outside the chart and leave `networkPolicy.enabled` off, omit `metrics.ingressFrom`. The separate headless `<fullname>-metrics` Service includes unready API pods so you can observe loss of admission. It does not route application requests. No monitoring Secret, Service or listener is configured on a maintenance pod.

Use [DNS service discovery](https://prometheus.io/docs/prometheus/latest/configuration/configuration/#dns_sd_config) with the headless Service name. This example assumes the `team` release in `files` and the standard cluster DNS suffix. Adjust the credential path to the collector's mount.

```yaml
scrape_configs:
  - job_name: sync
    authorization:
      credentials_file: /run/secrets/sync-metrics
    follow_redirects: false
    dns_sd_configs:
      - names: [team-sync-metrics.files.svc.cluster.local]
        type: A
        port: 9091
        refresh_interval: 15s
```

## Read the measurements

Scrape each backend independently. Sending requests through a load balancer mixes unrelated counters. Use one job per installation or add an installation label and group the rules accordingly. Always take a rate before summing counters across processes.

| Question | PromQL |
| --- | --- |
| How many targets can Prometheus reach? | `sum(up{job="sync"})` |
| How many processes admit API traffic? | `sum(fsync_admitted{job="sync"})` |
| How many processes are ready for traffic? | `sum(fsync_ready{job="sync"} == 1 and fsync_readiness_age_seconds{job="sync"} < 60)` |
| What makes a process unready? | `fsync_readiness_failing{job="sync"} == 1` |
| Which servers cannot use a named storage pool? | `fsync_storage_pools{job="sync",state="unavailable"} > 0` |
| How many maintenance leaders are there? | `sum(fsync_worker_leader{job="sync"})` |
| Where is time spent on a signed read, in seconds per completed operation? | `sum by (step) (rate(fsync_api_stage_seconds_total{job="sync"}[5m])) / sum by (step) (rate(fsync_api_stage_operations_total{job="sync"}[5m]))` |
| How many FoundationDB budget commits does each allowed traffic request need on average? | `sum(rate(fsync_foundationdb_traffic_commits_total{job="sync"}[5m])) / sum(rate(fsync_foundationdb_traffic_grants_total{job="sync"}[5m]))` |
| How long does each object upload step take, in seconds per group? | `sum by (step) (rate(fsync_object_upload_seconds_total{job="sync"}[5m])) / ignoring(step) group_left() (sum(rate(fsync_object_upload_groups_total{job="sync"}[5m])) > 0)` |
| How fast is the API handing off download bodies in MB/s? | `sum(rate(fsync_http_sent_bytes_total{job="sync",operation="download"}[5m])) / 1e6` |
| How much upload traffic is the API consuming in MB/s? | `sum(rate(fsync_http_received_bytes_total{job="sync",operation="upload"}[5m])) / 1e6` |
| What is p95 response duration in seconds by operation? | `histogram_quantile(0.95, sum by (le, operation) (rate(fsync_http_request_duration_seconds_bucket{job="sync"}[5m])))` |
| Are streams being interrupted? | `sum by (operation) (rate(fsync_http_interrupted_total{job="sync"}[5m]))` |
| Are servers returning errors? | `sum by (operation) (rate(fsync_http_responses_total{job="sync",class="5xx"}[5m]))` |
| Is the PostgreSQL pool saturated? | `(fsync_postgres_pool_open - fsync_postgres_pool_idle) / fsync_postgres_pool_capacity` |
| How often does FoundationDB interrupt a write? | `sum(rate(fsync_foundationdb_write_interruptions_total{job="sync"}[5m]))` |
| How often does a server lose its database admission? | `increase(fsync_coordination_disconnects_total{job="sync"}[1h])` |
| How often do writes to a busy counter queue inside a FoundationDB server? | `sum by (instance) (rate(fsync_foundationdb_write_local_waits_total{job="sync"}[5m]))` |
| How many FoundationDB write attempts conflict? | `sum(rate(fsync_foundationdb_write_conflicts_total{job="sync"}[5m])) / sum(rate(fsync_foundationdb_write_attempts_total{job="sync"}[5m]))` |
| How fast are native libraries reading and writing data in MB/s? | `sum(rate(fsync_http_sent_bytes_total{job="sync",operation="filesystem_download"}[5m])) / 1e6` and `sum(rate(fsync_http_received_bytes_total{job="sync",operation="filesystem_upload"}[5m])) / 1e6` |
| Are realtime clients being shed? | `increase(fsync_realtime_shed_total{job="sync"}[5m])` |

- `upload` and `download` count encrypted chunks. `filesystem_upload` and `filesystem_download` count the raw parts and range reads of [native libraries](filesystem.md), including replayed bytes. `commit` covers log appends. `other` covers the remaining HTTP requests except the two container probes. WebSocket traffic after the upgrade uses separate realtime measurements. HTTP labels contain only the operation and, for response counts, the status class. No paths, names, identifiers, bearer values or request contents are recorded.
- `session_lookup` and `session_budget` time the signed session header lookup and request limit check across endpoints. `chunk_authorize` measures a metadata check per download request, including link access. `object_read` measures one storage range fetch per chunk. Completed errors count, cancellations do not. Several fetches can overlap. Inspect the stages separately and use HTTP duration for the client's total wait on the server.
- On S3 uploads, `wait` measures the queue for a group slot, `prepare` records object intents, `put` covers concurrent writes and `publish` makes the stored objects available. A single request can include multiple groups. The denominator counts groups reaching preparation. Failures and groups spanning a scrape interval can skew the ratio. With no active groups the query returns no value. Compare these timers with the client-visible request times in the [file steps report](impl/benchmarks/README.md#signed-reads-and-writes). High queue time alongside slow writes can indicate an overloaded bucket. Adding slots also increases memory pressure and concurrent writes.
- A response counts when its headers are ready. Duration runs from request handling through the last response byte handed to the HTTP transport, including streamed bodies. It includes completed error responses. An interrupted stream can have a 2xx response but no completed duration. The byte counters include body framing inside the application payload and partial transfers. They exclude HTTP headers. Use the [browser benchmark](scale.md#measure-drive-in-a-browser) for file selection to peer visibility, decryption and final save times.
- Check `fsync_uploads_waiting` and `fsync_uploads_declined_total` against [spool limits](upload-limits.md) before raising them. Check pool timeouts, write retries and conflicts against actual PostgreSQL waits and lock use. A busy connection pool can coexist with healthy admission.
- In a FoundationDB cluster, `fsync_foundationdb_traffic_grants_total` counts successful ordinary budget checks. `fsync_foundationdb_traffic_commits_total` counts confirmed debit transactions. Several queued callers can share one write. `fsync_foundationdb_prepaid_grants_total` counts requests covered by a previous write. These counters exclude protected actions and do not indicate that the request later passed file authorization.
- For [FoundationDB](foundationdb.md), write errors include interrupted writes. An interruption can leave the outcome unknown. Check client receipts and database status before replaying a change. Requests rejected for their size or a superseded claim are not errors. Conflicts count attempts that need a new snapshot. They can resolve on retry, so compare them with user-visible failures and latency. `fsync_foundationdb_write_local_waits_total` counts writes that queued behind another write of the same process instead. Those are neither attempts nor conflicts. A quiet process has no meaningful conflict ratio. Monitor the database's own replication, transaction logs, storage queues, disk space and backup lag separately.
- `fsync_coordination_disconnects_total` counts each loss of an established admission once, however long the outage lasts. Failed attempts to reconnect and orderly shutdowns do not count. Use `fsync_admitted` to see how long a server stays out. It is also 0 while a server finishes requests during a [shutdown](replicas.md#stop-a-server).
- `fsync_admitted` reflects the local coordination decision and does not cover storage. `fsync_ready` also covers the latest `/readyz` probe of the `drive` executable by Kubernetes, Docker or a gateway. A scrape never starts a probe itself. Overlapping readiness requests share one check and its deadline. The first request after it finishes starts a fresh check. `fsync_readiness_age_seconds` shows how old the result is. `fsync_readiness_failing` names the failed or stalled `check` as `object_store`, `replication`, `volume` or `metadata`. These three metrics are absent until the first probe, and always on the standalone `fsync-server`, which has no `/readyz`. Keep external probes through the public origin and end-to-end file checks, since none of this covers the gateway. Compare discovered replica counts with the deployment's desired count. DNS can drop one dead replica while leaving others available.
- `fsync_storage_pools` counts [named pools](space-storage.md#when-a-pool-is-offline) by the result of the last check from each process. It has no pool names. Find those in the server log. An unavailable pool leaves readiness unchanged, so alert on this metric. It is absent without named pools and does not cover the default store.
- The [starter rules](../deploy/monitoring/rules.yaml) assume enabled workers and one installation named `sync`. They cover absent targets, scrape failure, failed readiness, admission loss, worker leadership, unavailable named pools, sustained upload pressure, PostgreSQL pool timeouts, FoundationDB write errors and sustained write conflicts. `SyncNoneReady` is critical and fires when no server has a passing probe from the last minute. Servers that failed to answer the scrape count as not ready, so a wrong metrics token on every server also triggers it. `SyncNotReady` is a warning for a single server. Without periodic probes, drop both rules. A [shutdown timeout](replicas.md#stop-a-server) above two minutes can trigger the readiness, admission and leadership alerts during an ordinary restart. The contention rule uses a 20% threshold and ignores processes averaging one attempt per second or less. Tune thresholds, configure your own notification routing and account for planned downtime. The sample collector evaluates rules locally without sending notifications.

Run `deploy/monitoring/check.sh` with Docker to lint the configuration and run the [rule tests](../deploy/monitoring/rules.test.yaml). Pass `--metrics` and pipe an authenticated scrape into the command to check the response format too.
