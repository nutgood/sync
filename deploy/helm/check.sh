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
accept 'postgresql://sync@team-sync-db-rw.files.svc:5432/sync?sslmode=require'
accept 'failoverQuorum: true'
accept 'dataDurability: "required"'
accept 'key: "ca.crt"'
reject 'ca.key'
accept 'type: Recreate'
accept 'helm.sh/resource-policy: keep'
accept 'readOnlyRootFilesystem: true'
reject 'kind: Secret'
reject 'FSYNC_OIDC_'
reject 'FSYNC_ADMIN_OIDC'
accept 'FSYNC_ADMIN_TOKEN_FILE'
accept 'name: FSYNC_UPLOAD_SPOOL_SIZE'
accept 'value: "2GiB"'
accept 'name: FSYNC_UPLOAD_MAX_CONCURRENT'
accept 'name: FSYNC_UPLOAD_MAX_PER_ACCOUNT'
accept 'name: FSYNC_UPLOAD_IDLE_TIMEOUT_SECS'
accept 'name: DRIVE_OFFICE'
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

invalid --set replicas=2
invalid --set database.mode=postgresql
invalid --set database.mode=external
invalid --set database.poolSize=0
invalid --set database.poolSize=129
invalid --set database.cnpg.scheduledBackup.method=volumeSnapshot
invalid --set publicUrl=http://drive.example.org
invalid --set publicUrl=https://drive.example.org/share
invalid --set ingress.enabled=true
invalid --set httpRoute.enabled=true --set publicUrl=https://drive.example.org
invalid -f deploy/helm/gateway.yaml --set ingress.enabled=true
invalid --set networkPolicy.enabled=true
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
invalid --set web.enabled=true
invalid -f "$lab" --set web.publicUrl=https://sync.example.org
invalid -f "$lab" --set web.publicUrl=https://sync.example.org:9090
invalid -f "$lab" --set web.publicUrl=http://localhost:8081
invalid -f "$lab" --set web.replicas=0
invalid -f "$lab" --set admin.publicUrl=https://drive.example.org
invalid -f "$lab" --set 'browserApps[0].origin=https://music.example.org' --set 'browserApps[0].clientId=drive-web'
invalid -f "$lab" --set 'browserApps[0].origin=https://sync-admin.example.ts.net' --set 'browserApps[0].clientId=other'
echo "Sync chart render checks passed."
