#!/bin/sh
# Operators explicitly select the target and put the chart in maintenance
# mode. This command never changes the cluster context or starts writers.
set -eu
umask 077
fail() {
    echo "$*" >&2
    exit 1
}
usage="Usage: $0 backup|restore DIRECTORY CONTEXT NAMESPACE DEPLOYMENT"
[ "$#" -eq 5 ] || fail "$usage"
case "$1" in backup|restore) ;; *) fail "$usage" ;; esac
archive=$2
context=$3
namespace=$4
deployment=$5
[ -n "$context" ] && [ -n "$namespace" ] && [ -n "$deployment" ] || fail "$usage"
root=$(CDPATH='' cd -- "$(dirname "$0")/../.." && pwd)
# shellcheck source=deploy/storage.sh
. "$root/deploy/storage.sh"
kube() {
    kubectl --context "$context" --namespace "$namespace" "$@"
}
db() {
    kube exec -i "$primary" -c postgres -- env PGUSER=postgres "$@"
}
objects() {
    # shellcheck disable=SC2016
    kube exec -i "deploy/$deployment" -c maintenance -- sh -ec \
        'umask 077; mkdir -p /data/sync; cd /data/sync; exec "$@"' sh "$@"
}

if [ "$1" = restore ]; then verify_pair "$archive"; fi
kube rollout status "deployment/$deployment" --timeout=180s
layout=$(kube get "deployment/$deployment" -o 'jsonpath={.metadata.labels.sync-named-pools}/{.metadata.labels.sync-legacy-libraries}')
[ "$layout" = "false/false" ] || fail "One file volume cannot capture additional storage. Check the chart version and pair all pools, native roots and legacy indexes. See docs/space-storage.md."
state=$(kube get "deployment/$deployment" -o 'jsonpath={.metadata.labels.sync-database}/{.spec.template.spec.containers[*].name}/{.status.readyReplicas}')
[ "$state" = "cnpg/maintenance/1" ] || fail "Use the CloudNativePG chart with maintenance=true."
cluster=cluster.postgresql.cnpg.io/$deployment-db
kube wait --for=condition=Ready "$cluster" --timeout=5m
primary=$(kube get "$cluster" -o 'jsonpath={.status.currentPrimary}')
case "$primary" in "$deployment"-db-[1-9]*) ;; *) fail "No database primary." ;; esac
case "$1" in
    backup)
        mkdir -m 700 "$archive" || fail "Use a new backup directory."
        dump_pair "$archive"
        finish_pair "$archive"
        echo "Backup complete. Keep the deployment settings and credentials separately."
        ;;
    restore)
        restore_pair "$archive"
        echo "Both stores restored. Check the public origin and deployment settings."
        ;;
esac
echo "Drive remains offline until you set maintenance=false."
