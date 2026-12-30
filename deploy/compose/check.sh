#!/bin/sh
# Render disposable examples only. This check never creates containers.
set -eu
cd "$(dirname "$0")/../.."
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
# Ignore the checkout's .env and any existing project or origin settings.
unset COMPOSE_PROJECT_NAME COMPOSE_FILE DRIVE_PORT DRIVE_UI_PORT DRIVE_PUBLIC_URL \
    FSYNC_SHARED_REFS FSYNC_SHARED_REF_GRANTS \
    FSYNC_ALLOW_E2EE FSYNC_ALLOW_PLAINTEXT FSYNC_HOME_CONFIDENTIALITY FSYNC_PLAINTEXT_LOGIN \
    SYNC_POOL_CONFIG_DIR SYNC_POOL_ROOT SYNC_NATIVE_SOURCE FSYNC_FDB_PREFIX SYNC_LIBRARY_CONFIG SYNC_LIBRARY_INDEX SYNC_LIBRARY_ROOT \
    SYNC_API_REPLICAS SYNC_GATEWAY_SLOTS SYNC_NFS_VOLUME FSYNC_S3_BUCKET FSYNC_S3_REGION FSYNC_S3_PREFIX \
    FSYNC_S3_ENDPOINT FSYNC_PUBLIC_URL SYNC_PG_MAX_CONNECTIONS SYNC_PG_LOCKS_PER_TX \
    FSYNC_DATABASE_PARTITIONS SYNC_METRICS_TOKEN_FILE SYNC_PROMETHEUS_PORT \
    FSYNC_SHUTDOWN_TIMEOUT_SECS SYNC_STOP_GRACE_PERIOD
cat >"$tmp/example" <<'EOF'
FSYNC_S3_BUCKET=test-ciphertext
FSYNC_S3_REGION=us-east-1
FSYNC_S3_PREFIX=test/files
FSYNC_FDB_PREFIX=0123456789abcdef
FSYNC_S3_ENDPOINT=https://objects.example.org
SYNC_API_REPLICAS=3
SYNC_PG_MAX_CONNECTIONS=145
SYNC_PG_LOCKS_PER_TX=1056
FSYNC_DATABASE_PARTITIONS=256
DRIVE_PUBLIC_URL=https://drive.example.org
FSYNC_PUBLIC_URL=https://sync.example.org
SYNC_NFS_VOLUME=example-files
SYNC_POOL_CONFIG_DIR=/etc/sync/storage
SYNC_POOL_ROOT=/mnt/archive
SYNC_NATIVE_SOURCE=/mnt/team
SYNC_LIBRARY_ROOT=/mnt/library
SYNC_LIBRARY_INDEX=/var/lib/local-index
SYNC_LIBRARY_CONFIG=/etc/sync/spaces.toml
SYNC_METRICS_TOKEN_FILE=/private/example-scrape-token
EOF
render() {
    docker compose --project-name sync-check --env-file "$tmp/example" \
        -f compose.yaml "$@" config --format json >"$tmp/config"
}
check() {
    jq -e ".services | $1" "$tmp/config" >/dev/null || {
        echo "Unexpected Compose configuration for $1" >&2
        exit 1
    }
}
render
check '(.postgres.ports | not) and (.postgres.networks | keys == ["database"]) and
    (.drive.environment.FSYNC_METRICS_LISTEN | not) and (.drive.networks.metrics | not) and
    (.postgres.command | index("max_connections=145") and index("max_locks_per_transaction=1056")) and
    .drive.environment.FSYNC_DATABASE_PARTITIONS == "256" and
    .drive.ports[0].host_ip == "127.0.0.1" and
    any(.drive.volumes[]; .source == "objects" and .target == "/app/drive-data")'
check '.drive.init and .drive.stop_grace_period == "1m0s" and
    .drive.environment.FSYNC_SHUTDOWN_TIMEOUT_SECS == "40"'
SYNC_STOP_GRACE_PERIOD=10m FSYNC_SHUTDOWN_TIMEOUT_SECS=580 render \
    -f deploy/compose/split.yaml -f deploy/compose/s3.yaml -f deploy/compose/cluster.yaml
check 'all(.drive, .gateway; .stop_grace_period == "10m0s" and .environment.FSYNC_SHUTDOWN_TIMEOUT_SECS == "580")'
docker compose --project-name sync-check --env-file "$tmp/example" -f compose.drive.yaml config --format json >"$tmp/config"
check '.drive.init and .drive.stop_grace_period == "1m0s" and
    .drive.environment.FSYNC_SHUTDOWN_TIMEOUT_SECS == "40"'
render -f deploy/compose/split.yaml -f deploy/compose/nfs.yaml
check '.drive.environment.FSYNC_REQUIRE_NFS == "true" and
    .drive.environment.FSYNC_API_ONLY == "true" and
    any(.drive.volumes[]; .source == "objects" and .volume.nocopy) and
    (.["drive-web"].volumes | not)'
check '(.drive.environment.FSYNC_FILESYSTEM_SPACES_FILE | not)'
check '.drive.environment.FSYNC_SHARED_REFS == "false" and
    .drive.environment.FSYNC_SHARED_REF_GRANTS == "false"'
check '.drive.environment.FSYNC_ALLOW_E2EE == "true" and
    .drive.environment.FSYNC_ALLOW_PLAINTEXT == "false" and
    .drive.environment.FSYNC_HOME_CONFIDENTIALITY == "e2ee" and
    .drive.environment.FSYNC_PLAINTEXT_LOGIN == "false" and
    (.drive.environment.FSYNC_STORAGE_FILE | not)'
FSYNC_SHARED_REFS=true render -f deploy/compose/split.yaml
check '.drive.environment.FSYNC_SHARED_REFS == "true" and
    .drive.environment.FSYNC_SHARED_REF_GRANTS == "false"'
FSYNC_SHARED_REFS=true FSYNC_SHARED_REF_GRANTS=true \
    FSYNC_ALLOW_PLAINTEXT=true FSYNC_HOME_CONFIDENTIALITY=plaintext FSYNC_PLAINTEXT_LOGIN=true \
    render -f deploy/compose/split.yaml -f deploy/compose/pools.yaml -f deploy/compose/pool-files.yaml
check '.drive.environment.FSYNC_SHARED_REFS == "true" and
    .drive.environment.FSYNC_SHARED_REF_GRANTS == "true" and
    (.["drive-web"].environment.FSYNC_SHARED_REFS | not) and
    (.["drive-web"].environment.FSYNC_SHARED_REF_GRANTS | not)'
check '.drive.environment.FSYNC_STORAGE_FILE == "/run/credentials/pools/pools.toml" and
    .drive.labels["org.nutgood.sync.named-pools"] == "true" and
    .drive.environment.FSYNC_ALLOW_PLAINTEXT == "true" and
    .drive.environment.FSYNC_HOME_CONFIDENTIALITY == "plaintext" and
    .drive.environment.FSYNC_PLAINTEXT_LOGIN == "true" and
    any(.drive.volumes[]; .target == "/pools/archive" and .source == "/mnt/archive") and
    any(.drive.volumes[]; .target == "/run/credentials/pools" and .source == "/etc/sync/storage" and .read_only) and
    all(.drive.volumes[]; .type != "bind" or (.bind.create_host_path | not)) and
    (.["drive-web"].volumes | not) and
    (.["drive-web"].environment.FSYNC_STORAGE_FILE | not) and
    all(.init.volumes[]; .target != "/pools/archive" and .target != "/run/credentials/pools")'
FSYNC_ALLOW_PLAINTEXT=true render -f deploy/compose/split.yaml -f deploy/compose/pools.yaml \
    -f deploy/compose/pool-files.yaml -f deploy/compose/native-source.yaml
check '.drive.environment.FSYNC_ALLOW_PLAINTEXT == "true" and
    .drive.environment.FSYNC_HOME_CONFIDENTIALITY == "e2ee" and
    any(.drive.volumes[]; .target == "/pools/media" and .source == "/mnt/team" and (.bind.create_host_path | not)) and
    any(.drive.volumes[]; .target == "/pools/archive" and .source == "/mnt/archive") and
    all(to_entries[]; .key == "drive" or all(.value.volumes[]?; .target != "/pools/media"))'
render -f deploy/compose/s3.yaml -f deploy/compose/foundationdb.yaml -f deploy/compose/pools.yaml
check '.drive.environment.FSYNC_STORAGE_FILE == "/run/credentials/pools/pools.toml" and
    .drive.environment.FSYNC_S3_BUCKET == "test-ciphertext" and
    any(.drive.volumes[]; .target == "/run/credentials/pools" and .read_only) and
    all(.drive.volumes[]; .target != "/pools/archive")'
render -f deploy/compose/split.yaml -f deploy/compose/filesystem.yaml
check '.drive.environment.FSYNC_FILESYSTEM_SPACES_FILE == "/run/sync/libraries/spaces.toml" and
    any(.drive.volumes[]; .type == "bind" and .target == "/libraries" and .source == "/mnt/library") and
    any(.drive.volumes[]; .type == "bind" and .target == "/var/lib/sync-index" and .source == "/var/lib/local-index") and
    any(.drive.volumes[]; .type == "bind" and .target == "/run/sync/libraries/spaces.toml" and .read_only) and
    all(.drive.volumes[]; .type != "bind" or (.bind.create_host_path | not)) and
    (.["drive-web"].volumes | not) and
    all(.init.volumes[]; .target != "/libraries")'
render -f deploy/compose/s3.yaml
check '(.drive.environment.FSYNC_CLUSTER | not) and
    .drive.environment.FSYNC_S3_BUCKET == "test-ciphertext" and
    .drive.environment.FSYNC_S3_SECRET_ACCESS_KEY_FILE == "/run/sync/admin/s3-secret-access-key" and
    any(.drive.volumes[]; .target == "/app/drive-data" and (.source | not))'
render -f deploy/compose/s3.yaml -f deploy/compose/foundationdb.yaml
check '(.postgres | not) and (.drive.depends_on | keys == ["init"]) and
    .init.command == ["init-foundationdb"] and
    (.drive.environment | keys | all(startswith("FSYNC_DATABASE_") | not)) and
    .drive.environment.FSYNC_FDB_PREFIX == "0123456789abcdef" and
    .drive.environment.FDB_TLS_KEY_FILE == "/run/sync/admin/fdb-key" and
    .drive.environment.FSYNC_S3_BUCKET == "test-ciphertext" and
    (.drive.networks | keys == ["default"]) and
    (.drive.environment.FSYNC_CLUSTER | not)'
render -f deploy/compose/split.yaml -f deploy/compose/s3.yaml -f deploy/compose/cluster.yaml -f deploy/compose/foundationdb.yaml -f deploy/compose/metrics.yaml
check '(.postgres | not) and .drive.environment.FSYNC_CLUSTER == "true" and
    .drive.deploy.replicas == 3 and (.drive.ports | not) and
    (.drive.entrypoint[2] | contains("sync-fdb-seed") and contains("FSYNC_FDB_LIVE_ADDR")) and
    (.drive.networks | keys == ["default","metrics"]) and
    (.["drive-web"].environment | keys | all(contains("FDB") | not)) and
    (.gateway.volumes | all(.source != "operator"))'
render -f deploy/compose/split.yaml -f deploy/compose/s3.yaml -f deploy/compose/cluster.yaml
check '(.drive.ports | not) and .drive.deploy.replicas == 3 and
    .drive.environment.FSYNC_CLUSTER == "true" and
    .drive.environment.FSYNC_S3_ENDPOINT == "https://objects.example.org" and
    (.gateway.environment.SYNC_API_REPLICAS | not) and
    .gateway.environment.SYNC_GATEWAY_SLOTS == "32" and
    .gateway.stop_grace_period == "1m0s" and
    .gateway.environment.FSYNC_SHUTDOWN_TIMEOUT_SECS == "40" and
    .gateway.ports[0].host_ip == "127.0.0.1" and
    (.gateway.networks | has("database") | not) and
    (.["drive-web"].networks | has("database") | not) and
    (.["drive-web"].environment | keys | all(startswith("FSYNC_S3_") | not)) and
    (.["drive-web"].volumes | not) and
    all(.drive.volumes[]; .target == "/app/drive-data" or .read_only)'
for mode in combined cluster; do
    set --
    if [ "$mode" = cluster ]; then
        set -- -f deploy/compose/split.yaml -f deploy/compose/s3.yaml -f deploy/compose/cluster.yaml
    fi
    render "$@" -f deploy/compose/metrics.yaml
    check '.drive.environment.FSYNC_METRICS_LISTEN == "0.0.0.0:9091" and
        .drive.secrets[0].target == .drive.environment.FSYNC_METRICS_TOKEN_FILE and
        .drive.networks.metrics.aliases == ["sync-api-metrics"] and
        (.drive.networks | has("database") and has("default")) and
        all(.[]; all(.ports[]?; .target != 9091)) and
        all(del(.drive)[]; (.networks | .metrics | not) and (.secrets | not))'
    jq -e '.networks.metrics.internal and .secrets["sync-metrics"].file == "/private/example-scrape-token"' "$tmp/config" >/dev/null
    render "$@" -f deploy/compose/metrics.yaml -f deploy/compose/prometheus.yaml
    check '.prometheus.ports[0].host_ip == "127.0.0.1" and
        .prometheus.ports[0].target == 9090 and
        (.prometheus.networks | keys == ["console", "metrics"]) and
        all(del(.prometheus)[]; .networks.console | not) and
        (.prometheus.secrets | map(.source) == ["sync-metrics"]) and
        all(.prometheus.volumes[]; .read_only or .source == "samples")'
done
echo "Sync Compose render checks passed."
