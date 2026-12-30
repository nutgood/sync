#!/bin/sh
# Offline render tests. No kubectl, cluster access or actual credentials.
set -eu
cd "$(dirname "$0")/../.."
chart=charts/sync
out=$(mktemp)
trap 'rm -f "$out"' EXIT
render() {
    helm template team "$chart" --namespace files "$@" >"$out"
}
accept() {
    grep -Fq -- "$1" "$out" || { echo "Missing $1" >&2; exit 1; }
}
reject() {
    if grep -Fq -- "$1" "$out"; then echo "Unexpected $1" >&2; exit 1; fi
}
invalid() {
    if render "$@" 2>/dev/null; then echo "Accepted invalid settings $*" >&2; exit 1; fi
}

helm lint --strict "$chart"
render
accept 'kind: Cluster'
accept 'postgresql:19.0-system-trixie'
accept 'sync-named-pools: "false"'
accept 'sync-legacy-libraries: "false"'
reject 'name: FSYNC_ALLOW_PLAINTEXT'
reject 'name: FSYNC_STORAGE_FILE'
accept 'postgresql://sync@team-sync-db-rw.files.svc:5432/sync?sslmode=require'
accept 'failoverQuorum: true'
accept 'dataDurability: "required"'
accept 'key: "ca.crt"'
reject 'ca.key'
accept 'type: Recreate'
accept 'helm.sh/resource-policy: keep'
accept 'readOnlyRootFilesystem: true'
reject 'kind: Secret'
reject 'FSYNC_METRICS'
reject 'FSYNC_FILESYSTEM_SPACES_FILE'
reject 'library-files'
reject 'port: 9091'
reject 'FSYNC_OIDC_'
reject 'FSYNC_ADMIN_OIDC'
accept 'FSYNC_ADMIN_TOKEN_FILE'
accept 'name: FSYNC_UPLOAD_SPOOL_SIZE'
accept 'value: "2GiB"'
accept 'name: FSYNC_UPLOAD_MAX_CONCURRENT'
accept 'name: FSYNC_UPLOAD_MAX_PER_ACCOUNT'
accept 'name: FSYNC_UPLOAD_IDLE_TIMEOUT_SECS'
accept 'name: DRIVE_OFFICE'
accept 'value: "auto"'
reject '/opt/office'
render --set uploads.spoolSize=64MiB --set uploads.maxConcurrent=20 --set uploads.maxPerAccount=7 --set uploads.idleTimeoutSeconds=27
accept 'value: "64MiB"'
accept 'value: "20"'
accept 'value: "7"'
accept 'value: "27"'
invalid --set uploads.spoolSize=63MiB
invalid --set uploads.spoolSize=65535KiB
invalid --set uploads.spoolSize=99999999999TiB
invalid --set uploads.maxConcurrent=0
invalid --set uploads.maxPerAccount=0
invalid --set uploads.idleTimeoutSeconds=3601
render --set-string web.office.mode=ask
accept 'value: "ask"'
render --set-string web.office.mode=off
accept 'value: "off"'
render --set web.office.mode=local --set web.office.existingClaim=office-runtime
accept 'claimName: "office-runtime"'
accept 'mountPath: /opt/office'
render --set web.enabled=true --set image.repository=sync-api --set web.office.mode=local --set web.office.existingClaim=office-runtime
[ "$(grep -c 'name: DRIVE_OFFICE' "$out")" = 1 ]
[ "$(grep -c 'claimName: "office-runtime"' "$out")" = 1 ]
invalid --set web.office.mode=local
invalid --set web.office.mode=local --set web.office.existingClaim=team-sync-data
invalid --set web.office.existingClaim=office-runtime
invalid --set web.office.mode=download
render --set admin.oidc.enabled=true --set admin.oidc.issuer=https://id.example.org --set admin.oidc.clientId=ops \
    --set 'admin.oidc.groups[0]=operators' --set admin.oidc.existingSecret=sync-operators --set admin.keyLogin=false --set admin.publicUrl=https://ops.example.org
accept 'FSYNC_ADMIN_OIDC_GROUPS'
accept 'FSYNC_ADMIN_PUBLIC_URL'
accept 'https://ops.example.org'
accept 'FSYNC_ADMIN_OIDC_CLIENT_SECRET_FILE'
accept 'secretName: "sync-operators"'
reject 'FSYNC_ADMIN_TOKEN_FILE'
reject 'name: admin-key'
reject 'FSYNC_OIDC_'
render -f deploy/helm/gateway.yaml --set admin.oidc.enabled=true --set admin.oidc.useDrive=true --set-string 'admin.oidc.subjects[0]=u23'
accept 'FSYNC_ADMIN_OIDC_USE_DRIVE'
accept 'FSYNC_ADMIN_OIDC_SUBJECTS'
accept 'FSYNC_ADMIN_TOKEN_FILE'
reject 'FSYNC_ADMIN_OIDC_CLIENT_ID'
render -f deploy/helm/gateway.yaml
accept 'kind: HTTPRoute'
accept 'kind: NetworkPolicy'
accept 'FSYNC_OIDC_CLIENT_SECRET_FILE'
accept 'drive.example.org'
reject 'kind: Ingress'
reject 'name: admin-key'
render -f deploy/helm/ingress.yaml -f deploy/helm/external.yaml
accept 'kind: Ingress'
accept 'host: "drive.example.org"'
accept 'secretName: "drive-tls"'
accept 'FSYNC_DATABASE_URL_FILE'
accept 'secretName: "sync-postgres"'
reject 'kind: Cluster'
render --set database.mode=sqlite --set persistence.existingClaim=drive-data --set admin.enabled=false
reject 'kind: Cluster'
reject 'kind: PersistentVolumeClaim'
reject 'FSYNC_DATABASE'
reject 'FSYNC_ADMIN'
accept 'claimName: "drive-data"'
render --set persistence.requireNfs=true --set persistence.existingClaim=sync-objects
accept 'FSYNC_REQUIRE_NFS'
accept 'claimName: "sync-objects"'
invalid --set persistence.requireNfs=true --set database.mode=sqlite
render --set maintenance=true
accept 'name: maintenance'
accept 'sync-serving: "false"'
reject 'FSYNC_DATABASE'
reject 'FSYNC_ADMIN'
reject 'secretName:'
reject 'helm.sh/hook: test'
render --set database.cnpg.instances=1
reject 'synchronous:'
render --set database.cnpg.synchronous=preferred
accept 'failoverQuorum: false'
render --set-string 'database.cnpg.scheduledBackup.schedule=0 0 2 * * *' --set database.cnpg.scheduledBackup.method=volumeSnapshot
accept 'kind: ScheduledBackup'
accept 'name: team-sync-db'

# Recovery replaces the empty database and nothing else.
render
accept 'initdb:'
reject 'recovery:'
reject 'externalClusters:'
recovery=deploy/helm/recovery.yaml
render -f "$recovery" --set maintenance=true
reject 'initdb:'
accept 'recovery:'
accept 'database: sync'
accept 'owner: sync'
accept 'source: origin'
reject 'recoveryTarget:'
reject 'targetTime:'
accept 'externalClusters:'
accept 'serverName: team-sync-db'
accept 'serverName: recovered-sync-db'
accept 'name: maintenance'
# Pass a private, edited copy last, just as in the recovery guide.
sed -e 's/^      # recoveryTarget:/      recoveryTarget:/' \
    -e 's/^      #   targetTime:.*/        targetTime: "2026-09-18T11:30:00Z"/' \
    -e 's/team-sync-db/original-db/' -e 's/recovered-sync-db/restored-db/' "$recovery" |
    render -f deploy/helm/cluster.yaml -f - --set maintenance=true
reject 'initdb:'
accept 'targetTime: "2026-09-18T11:30:00Z"'
accept 'serverName: original-db'
accept 'serverName: restored-db'
reject 'serverName: team-sync-db'
accept 'replicas: 0'
render --set 'database.cnpg.recovery.volumeSnapshots.storage.name=db-1'
reject 'initdb:'
accept 'name: db-1'
render --set database.cnpg.recovery.backup.name=nightly
accept 'name: nightly'
invalid --set database.cnpg.recovery.source=origin
invalid --set database.cnpg.recovery.recoveryTarget.targetTime=now
invalid -f "$recovery" --set database.cnpg.recovery.backup.name=nightly
invalid -f "$recovery" --set database.cnpg.recovery.owner=other
invalid -f "$recovery" --set database.cnpg.recovery.secret.name=other
invalid -f "$recovery" -f deploy/helm/external.yaml

# The drain always ends before Kubernetes kills the pod.
drain() {
    want=$1
    shift
    render "$@"
    got=$(grep -A1 'name: FSYNC_SHUTDOWN_TIMEOUT_SECS' "$out" | sed -n 's/.*value: "\(.*\)"/\1/p')
    [ "$got" = "$want" ] || { echo "Drain is $got rather than $want for $*" >&2; exit 1; }
}
drain 45
drain 40 -f deploy/helm/cluster.yaml
drain 265 -f deploy/helm/cluster.yaml --set terminationGracePeriodSeconds=300,cluster.drainSeconds=20
drain 3600 --set terminationGracePeriodSeconds=86400
drain 1 --set terminationGracePeriodSeconds=5
drain 30 --set shutdownTimeoutSeconds=30
drain 50 --set shutdownTimeoutSeconds=50
# Values saved by an earlier chart lack the setting.
drain 45 --set shutdownTimeoutSeconds=null
invalid --set shutdownTimeoutSeconds=51
invalid -f deploy/helm/cluster.yaml --set shutdownTimeoutSeconds=46
invalid --set shutdownTimeoutSeconds=3601,terminationGracePeriodSeconds=9000

invalid --set replicas=2
invalid --set database.mode=postgresql
invalid --set database.mode=external
invalid --set database.poolSize=0
invalid --set database.poolSize=129
invalid --set database.poolSize=90
invalid --set-string database.cnpg.parameters.max_connections=22
render --set-string database.cnpg.parameters.max_connections=23
accept 'max_connections: "23"'
render --set database.poolSize=128 --set-string database.cnpg.parameters.max_connections=139
accept 'max_connections: "139"'
invalid --set database.cnpg.scheduledBackup.method=volumeSnapshot
invalid --set publicUrl=http://drive.example.org
invalid --set publicUrl=https://drive.example.org/share
invalid --set ingress.enabled=true
invalid --set httpRoute.enabled=true --set publicUrl=https://drive.example.org
invalid -f deploy/helm/gateway.yaml --set ingress.enabled=true
invalid --set networkPolicy.enabled=true
invalid --set metrics.enabled=true
invalid --set metrics.token=inline
invalid --set metrics.enabled=true --set metrics.existingSecret=monitor --set metrics.tokenKey=
invalid --set metrics.enabled=true --set metrics.existingSecret=monitor \
    --set networkPolicy.enabled=true --set 'networkPolicy.ingressFrom[0].podSelector.matchLabels.role=gateway'
invalid --set metrics.enabled=true --set metrics.existingSecret=monitor \
    --set 'metrics.ingressFrom[0].podSelector.matchLabels.role=collector'
invalid --set oidc.localLogin=false
invalid --set oidc.enabled=true
invalid --set admin.publicUrl=https://ops.example.org/admin
invalid --set admin.keyLogin=false
invalid --set admin.oidc.enabled=true --set admin.oidc.useDrive=true --set 'admin.oidc.groups[0]=operators'
invalid --set admin.oidc.enabled=true --set 'admin.oidc.groups[0]=operators'
invalid -f deploy/helm/gateway.yaml --set admin.oidc.enabled=true --set admin.oidc.useDrive=true
invalid -f deploy/helm/gateway.yaml --set admin.oidc.enabled=true --set admin.oidc.useDrive=true --set 'admin.oidc.groups[0]=*'
invalid -f deploy/helm/gateway.yaml --set admin.oidc.enabled=true --set admin.oidc.useDrive=true --set 'admin.oidc.groups[0]=ops' --set admin.oidc.clientId=bad
invalid -f deploy/helm/gateway.yaml --set admin.oidc.enabled=true --set admin.oidc.useDrive=true --set 'admin.oidc.groups[0]=ops' --set admin.enabled=false
invalid -f deploy/helm/gateway.yaml --set 'oidc.syncClientIds[0]=drive'
invalid -f deploy/helm/gateway.yaml --set oidc.clientSecret=inline
invalid -f deploy/helm/external.yaml --set database.external.password=inline
libraries=deploy/helm/filesystem.yaml
render -f "$libraries" --set web.enabled=true --set image.repository=sync-api
accept 'name: FSYNC_FILESYSTEM_SPACES_FILE'
accept 'mountPath: /libraries'
accept 'mountPath: /var/lib/sync-index'
accept 'key: "spaces.toml"'
accept 'claimName: "sync-library-files"'
accept 'claimName: "sync-library-index"'
accept 'type: Recreate'
if awk '/^# Source: / {web=($0 ~ /templates\/web.yaml$/)} web' "$out" |
    grep -Eq 'FSYNC_FILESYSTEM|library-files|library-index|library-config'; then exit 1; fi
render -f "$libraries" --set maintenance=true
reject 'FSYNC_FILESYSTEM_SPACES_FILE'
reject 'library-files'
accept 'sync-legacy-libraries: "true"'
invalid --set filesystem.enabled=true
invalid -f "$libraries" --set filesystem.indexClaim=sync-library-files
invalid -f "$libraries" --set persistence.existingClaim=sync-library-files
invalid -f "$libraries" --set filesystem.indexClaim=team-sync-data
invalid -f "$libraries" --set filesystem.existingSecret=
invalid -f "$libraries" -f deploy/helm/cluster.yaml
spaces=deploy/helm/spaces.yaml
render
reject 'name: FSYNC_SHARED_REFS'
reject 'name: FSYNC_SHARED_REF_GRANTS'
render --set spaces.sharedReferences=index
accept 'name: FSYNC_SHARED_REFS'
reject 'name: FSYNC_SHARED_REF_GRANTS'
reject 'name: FSYNC_ALLOW_PLAINTEXT'
invalid --set spaces.sharedReferences=unknown
render -f "$spaces" --set web.enabled=true --set image.repository=sync-api --set spaces.sharedReferences=grants
accept 'name: FSYNC_SHARED_REFS'
accept 'name: FSYNC_SHARED_REF_GRANTS'
accept 'sync-named-pools: "true"'
accept 'name: FSYNC_ALLOW_PLAINTEXT'
accept 'name: FSYNC_ALLOW_E2EE'
accept 'name: FSYNC_HOME_CONFIDENTIALITY'
accept 'name: FSYNC_STORAGE_FILE'
accept 'value: /run/credentials/pools/pools.toml'
accept 'secretName: "sync-pools"'
accept 'key: pools.toml'
accept 'key: "pool-key-secret"'
accept 'claimName: "sync-archive"'
accept 'mountPath: /pools/archive'
if awk '/^# Source: / {web=($0 ~ /templates\/web.yaml$/)} web' "$out" |
    grep -Eq 'FSYNC_(STORAGE|ALLOW|HOME_CONFIDENTIALITY|PLAINTEXT_LOGIN|SHARED_REF)|pool-settings|pool-data|pools.toml'; then
    echo "Unexpected access to pools from the web application" >&2
    exit 1
fi
render -f deploy/helm/native-source.yaml --set web.enabled=true --set image.repository=sync-api
accept 'mountPath: /pools/archive'
accept 'mountPath: /pools/media'
accept 'claimName: "sync-media"'
accept 'secretName: "sync-pools"'
accept 'name: FSYNC_ALLOW_PLAINTEXT'
if awk '/^# Source: / {web=($0 ~ /templates\/web.yaml$/)} web' "$out" | grep -q '/pools/media'; then
    echo "Unexpected access to the import from the web application" >&2
    exit 1
fi
invalid -f deploy/helm/native-source.yaml --set 'spaces.mounts[1].claim=sync-archive'
render -f "$spaces" --set maintenance=true
accept 'sync-named-pools: "true"'
reject 'name: FSYNC_STORAGE_FILE'
reject 'name: pool-data-archive'
reject 'secretName: "sync-pools"'
render -f deploy/helm/cluster.yaml --set spaces.existingSecret=hosted-pools
accept 'secretName: "hosted-pools"'
reject 'name: FSYNC_ALLOW_PLAINTEXT'
render -f "$spaces" -f deploy/helm/homelab.yaml --set spaces.allowE2ee=false,spaces.home=plaintext,spaces.plaintextLogin=true
accept 'value: "plaintext"'
accept 'name: FSYNC_PLAINTEXT_LOGIN'
invalid --set spaces.allowE2ee=false
invalid --set spaces.home=plaintext
invalid --set spaces.plaintextLogin=true
invalid --set spaces.home=unknown
invalid -f "$spaces" --set spaces.existingSecret=
invalid -f "$spaces" --set 'spaces.credentialKeys[0]=pools.toml'
invalid -f "$spaces" --set 'spaces.credentialKeys[0]=../key'
invalid -f "$spaces" --set 'spaces.mounts[0].name=../files,spaces.mounts[0].claim=other'
invalid -f "$spaces" --set 'spaces.mounts[0].name=archive,spaces.mounts[0].claim=team-sync-data'
invalid -f "$spaces" --set 'spaces.mounts[0].name=a,spaces.mounts[0].claim=one,spaces.mounts[1].name=a,spaces.mounts[1].claim=two'
invalid -f "$spaces" --set 'spaces.mounts[0].name=a,spaces.mounts[0].claim=one,spaces.mounts[1].name=b,spaces.mounts[1].claim=one'
invalid -f "$spaces" -f "$libraries" --set filesystem.indexClaim=sync-archive
invalid -f "$spaces" --set web.office.mode=local,web.office.existingClaim=sync-archive
lab=deploy/helm/homelab.yaml
render -f "$lab"
accept 'image: "ghcr.io/nutgood/sync:main"'
accept 'image: "ghcr.io/nutgood/drive:main"'
accept 'name: FSYNC_API_ONLY'
accept 'name: FSYNC_REQUIRE_NFS'
accept 'name: FSYNC_ADMIN_DISABLE_KEY'
accept 'name: FSYNC_ADMIN_OIDC_CLIENT_SECRET_FILE'
accept 'name: FSYNC_OIDC_CLIENT_SECRET_FILE'
accept 'value: "https://sync-admin.example.ts.net"'
accept 'name: team-sync-web'
accept 'kind: PodDisruptionBudget'
accept 'port: 8081'
accept 'team-sync-web:8081'
reject 'name: admin-key'
reject 'kind: PersistentVolumeClaim'
reject 'name: FSYNC_ADMIN_TOKEN_FILE'
test "$(grep -c '^kind: HTTPRoute$' "$out")" -eq 2
test "$(grep -c 'sync-admin.example.ts.net' "$out")" -eq 1
# A fresh web replica has no Secret, database connection or volume.
if awk '/^# Source: / {web=($0 ~ /templates\/web.yaml$/)} web' "$out" |
    grep -Eq 'secretName|volumeMounts|FSYNC_(OIDC|DATABASE|ADMIN)|serviceAccountName'; then
    echo 'Unexpected credential or storage access for web' >&2
    exit 1
fi
render -f "$lab" --set httpRoute.enabled=false --set ingress.enabled=true \
    --set web.tlsSecret=drive-cert --set ingress.tlsSecret=api-cert --set web.replicas=1 \
    --set 'browserApps[0].origin=https://music.example.org' --set 'browserApps[0].clientId=music'
accept 'name: FSYNC_BROWSER_APPS'
accept 'host: "drive.example.org"'
accept 'secretName: "drive-cert"'
accept 'secretName: "api-cert"'
reject 'kind: PodDisruptionBudget'
reject 'host: "sync-admin.example.ts.net"'
render -f "$lab" --set maintenance=true
reject 'name: drive-web'
reject 'kind: PodDisruptionBudget'
reject 'name: FSYNC_ADMIN_OIDC_CLIENT_SECRET_FILE'
render -f "$lab" --set web.image.digest=sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
accept 'ghcr.io/nutgood/drive@sha256:aaaa'
render -f "$lab" --set metrics.enabled=true --set metrics.existingSecret=monitor --set metrics.tokenKey=scrape \
    --set networkPolicy.enabled=true --set 'networkPolicy.ingressFrom[0].podSelector.matchLabels.role=gateway' \
    --set 'metrics.ingressFrom[0].podSelector.matchLabels.role=collector'
accept 'name: team-sync-metrics'
accept 'publishNotReadyAddresses: true'
accept 'clusterIP: None'
accept 'port: metrics'
accept 'role: collector'
accept 'containerPort: 9091'
accept 'name: FSYNC_METRICS_TOKEN_FILE'
accept 'secretName: "monitor"'
accept 'key: "scrape"'
if awk '/^# Source: / {public=($0 ~ /templates\/(service|web|routes).yaml$/)} public' "$out" |
    grep -Eq '9091|[mM][eE][tT][rR][iI][cC][sS]|secretName: "monitor"'; then
    echo 'Unexpected monitoring settings on public or static services' >&2
    exit 1
fi
render -f "$lab" --set metrics.enabled=true --set metrics.existingSecret=monitor --set maintenance=true
reject 'team-sync-metrics'
reject 'FSYNC_METRICS'
reject 'secretName: "monitor"'
invalid --set web.enabled=true
invalid -f "$lab" --set web.publicUrl=https://sync.example.org
invalid -f "$lab" --set web.publicUrl=https://sync.example.org:9090
invalid -f "$lab" --set web.publicUrl=http://localhost:8081
invalid -f "$lab" --set web.replicas=0
invalid -f "$lab" --set admin.publicUrl=https://drive.example.org
invalid -f "$lab" --set 'browserApps[0].origin=https://music.example.org' --set 'browserApps[0].clientId=drive-web'
invalid -f "$lab" --set 'browserApps[0].origin=https://sync-admin.example.ts.net' --set 'browserApps[0].clientId=other'
# Pods that overlap in a rollout can serve each other's hashed assets.
render -f "$lab"
reject 'name: assets'
reject '/web/public'
render -f "$lab" --set 'web.assetImages[0].repository=ghcr.io/nutgood/drive,web.assetImages[0].tag=next,web.assetImages[0].pullPolicy=IfNotPresent'
accept 'image: "ghcr.io/nutgood/drive:next"'
accept 'args: ["--listen", "0.0.0.0:8081", "--web", "/web/public"]'
test "$(grep -c 'image: "ghcr.io/nutgood/drive:main"' "$out")" -eq 2
test "$(grep -c 'readOnlyRootFilesystem: true' "$out")" -ge 4
# The current release supplies the index and wins on equal names.
[ "$(grep -n 'maxdepth 1' "$out" | cut -d: -f1)" -gt "$(grep -n 'name: assets-1' "$out" | cut -d: -f1)" ]
render -f "$lab" --set 'web.assetImages[0].repository=ghcr.io/nutgood/drive,web.assetImages[0].tag=next,web.assetImages[0].pullPolicy=IfNotPresent' \
    --set web.office.mode=local --set web.office.existingClaim=office-runtime
accept 'mountPath: /opt/office'
accept 'name: assets-0'
invalid --set 'web.assetImages[0].repository=drive-web,web.assetImages[0].tag=next,web.assetImages[0].pullPolicy=Never'
invalid -f "$lab" --set 'web.assetImages[0].repository=ghcr.io/nutgood/drive,web.assetImages[0].tag=main,web.assetImages[0].pullPolicy=Always'
# Shared S3 storage and PostgreSQL use the cluster settings on API pods only.
cluster=deploy/helm/cluster.yaml
helm lint --strict "$chart" -f "$cluster"
render -f "$cluster"
test "$(grep -c '^kind: PodDisruptionBudget$' "$out")" -eq 2
accept 'maxUnavailable: 1'
accept 'replicas: 3'
accept 'minReadySeconds: 10'
accept 'maxUnavailable: 0'
accept 'name: FSYNC_S3_ACCESS_KEY_ID_FILE'
accept 'name: FSYNC_S3_SECRET_ACCESS_KEY_FILE'
accept 'secretName: "sync-objects"'
accept 'name: FSYNC_DATABASE_PARTITIONS'
accept 'name: FSYNC_REPLICA_NAME'
accept 'fieldPath: metadata.name'
accept 'name: FSYNC_CLUSTER'
accept 'name: FSYNC_S3_BULK_DELETE'
accept 'sizeLimit: "2281701376"'
accept 'ephemeral-storage: "2415919104"'
accept 'podAntiAffinity:'
accept 'preStop:'
reject 'kind: PersistentVolumeClaim'
reject 'persistentVolumeClaim:'
reject 'kind: Secret'
reject 'name: admin-key'
reject 'FSYNC_S3_ALLOW_HTTP'
reject 'FSYNC_S3_SESSION_TOKEN_FILE'
if sed -n '/^# Source: sync\/templates\/web.yaml$/,/^---/p' "$out" |
    grep -Eq 'secretName|volumeMounts|FSYNC_(S3|CLUSTER|DATABASE|ADMIN)|serviceAccountName'; then
    echo 'Object access exposed to Drive web' >&2
    exit 1
fi
render -f "$cluster" --set cluster.replicas=1 --set cluster.rollingUpdate=false \
    --set s3.caSecret=objects-ca --set s3.sessionTokenKey=token --set s3.maxRequests=22 \
    --set database.partitions=256 --set s3.bulkDelete=false
test "$(grep -c '^kind: PodDisruptionBudget$' "$out")" -eq 1
accept 'type: Recreate'
accept 'max_locks_per_transaction: "1056"'
accept 'name: FSYNC_S3_CA_FILE'
accept 'secretName: "objects-ca"'
accept 'name: FSYNC_S3_SESSION_TOKEN_FILE'
accept 'path: session-token'
accept 'value: "22"'
render -f "$cluster" --set s3.auth=web-identity --set s3.existingSecret= \
    --set s3.roleArn=arn:aws:iam::123456789012:role/sync --set s3.serviceAccountName=sync-objects
accept 'serviceAccountName: "sync-objects"'
accept 'audience: "sts.amazonaws.com"'
accept 'name: FSYNC_S3_WEB_IDENTITY_TOKEN_FILE'
accept 'serviceAccountToken:'
reject 'secretName: "sync-objects"'
reject 'FSYNC_S3_ACCESS_KEY_ID_FILE'
reject 'FSYNC_S3_SECRET_ACCESS_KEY_FILE'
render -f "$cluster" --set maintenance=true
accept 'replicas: 0'
reject 'secretName:'
reject 'name: FSYNC_'
reject 'name: drive-web'
reject 'kind: PodDisruptionBudget'
reject 'helm.sh/hook: test'
render -f deploy/helm/external.yaml --set s3.enabled=true --set s3.bucket=sync-test \
    --set s3.existingSecret=sync-store --set admin.existingSecret=sync-admin \
    --set uploads.spoolSize=64MiB --set database.partitions=32
accept 'name: FSYNC_S3_BUCKET'
accept 'type: Recreate'
accept 'sizeLimit: "201326592"'
reject 'FSYNC_CLUSTER'
reject 'kind: Cluster'
reject 'persistentVolumeClaim:'
render -f "$cluster" --set cluster.replicas=5 --set-string database.cnpg.parameters.max_connections=160 \
    --set-string database.cnpg.parameters.max_locks_per_transaction=2000 --set database.partitions=128
accept 'max_locks_per_transaction: "2000"'
accept 'max_connections: "160"'
invalid -f "$cluster" --set-string database.cnpg.parameters.max_connections=93
render -f "$cluster" --set-string database.cnpg.parameters.max_connections=94
accept 'max_connections: "94"'
render -f "$cluster" --set cluster.rollingUpdate=false --set-string database.cnpg.parameters.max_connections=52
accept 'max_connections: "52"'
invalid -f "$cluster" --set cluster.rollingUpdate=false --set-string database.cnpg.parameters.max_connections=51
invalid --set cluster.enabled=true
invalid --set cluster.replicas=2
invalid --set s3.existingSecret=oops
invalid --set database.mode=sqlite --set database.partitions=16
invalid -f "$cluster" --set cluster.replicas=0
invalid -f "$cluster" --set cluster.replicas=5
invalid -f "$cluster" --set cluster.enabled=false
invalid -f "$cluster" --set database.mode=sqlite
invalid -f "$cluster" --set database.partitions=3
invalid -f "$cluster" --set database.partitions=512
invalid -f "$cluster" --set database.partitions=64 --set-string database.cnpg.parameters.max_locks_per_transaction=287
invalid -f "$cluster" --set terminationGracePeriodSeconds=5
invalid -f "$cluster" --set persistence.requireNfs=true
invalid -f "$cluster" --set persistence.existingClaim=old-volume
invalid -f "$cluster" --set admin.keyLogin=true
invalid -f "$cluster" --set s3.endpoint=http://objects.example.org
invalid -f "$cluster" --set s3.endpoint=https://user:pass@objects.example.org
invalid -f "$cluster" --set s3.bucket=127.0.0.1
invalid -f "$cluster" --set s3.prefix=sync/../other
invalid -f "$cluster" --set s3.auth=web-identity
invalid -f "$cluster" --set s3.existingSecret=
invalid -f "$cluster" --set s3.secretAccessKey=inline
invalid -f "$cluster" --set s3.accessKeyIdKey=secret-access-key
invalid -f "$cluster" --set s3.sessionTokenKey=secret-access-key
invalid -f "$cluster" --set s3.maxRequests=2049
invalid -f "$cluster" --set s3.roleArn=arn:aws:iam::123456789012:role/sync
fdb=deploy/helm/foundationdb.yaml
render -f "$fdb"
accept 'kind: StatefulSet'
accept 'serviceName: team-sync-peers'
accept 'name: foundationdb-client'
accept 'volumeClaimTemplates:'
accept 'storage: "64Mi"'
accept 'name: FSYNC_FDB_CLUSTER_FILE'
accept 'name: FSYNC_FDB_LIVE_ADDR'
accept 'name: FSYNC_FDB_PREFIX'
accept 'fieldPath: status.podIP'
accept 'value: "0123456789abcdef"'
accept 'containerPort: 7447'
accept 'port: live'
accept 'name: FDB_TLS_KEY_FILE'
accept 'name: FDB_TLS_CERTIFICATE_FILE'
accept 'name: FDB_TLS_CA_FILE'
reject 'kind: Cluster'
reject 'FSYNC_DATABASE_'
reject 'kind: Secret'
render -f "$fdb" --set 'networkPolicy.egress[0].ports[0].port=4500'
accept 'port: 4500'
accept 'port: 7447'
render -f "$fdb" --set maintenance=true
accept 'replicas: 0'
reject 'FSYNC_FDB_'
reject 'name: fdb-tls'
reject 'name: fdb-seed'
render -f "$fdb" --set cluster.replicas=1 --set cluster.enabled=false
reject 'FSYNC_FDB_LIVE_ADDR'
reject 'containerPort: 7447'
render -f "$fdb" --set database.foundationdb.tlsSecret= --set database.foundationdb.allowPlaintext=true
reject 'FDB_TLS_'
accept '"/run/foundationdb/state", "plain"'
invalid --set database.mode=foundationdb
invalid --set database.foundationdb.existingSecret=stale
invalid -f "$fdb" --set database.mode=sqlite
invalid -f "$fdb" --set database.mode=cnpg
invalid -f "$fdb" --set database.external.existingSecret=other
invalid -f "$fdb" --set database.partitions=16
invalid -f "$fdb" --set database.foundationdb.prefix=abc
invalid -f "$fdb" --set database.foundationdb.existingSecret=
invalid -f "$fdb" --set database.foundationdb.tlsSecret=
invalid -f "$fdb" --set database.foundationdb.allowPlaintext=true
invalid -f "$fdb" --set cluster.replicas=129
echo "Sync chart render checks passed."
