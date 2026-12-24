#!/bin/sh
# Validate the sample configuration and exercise the alert transitions.
# Pass --metrics to lint the actual API response on standard input as well.
set -eu
cd "$(dirname "$0")"
image=prom/prometheus:v3.12.0@sha256:69f5241418838263316593f7274a304b095c40bcf22e57272865da91bd60a8ac
tool() {
    docker run --rm --network none --read-only --cap-drop ALL --security-opt no-new-privileges \
        --tmpfs /tmp:rw,nosuid,nodev,noexec,size=64m,mode=1777 \
        -v "$PWD/prometheus.yaml:/etc/prometheus/prometheus.yaml:ro" \
        -v "$PWD/rules.yaml:/etc/prometheus/rules.yaml:ro" \
        -v "$PWD/rules.test.yaml:/etc/prometheus/rules.test.yaml:ro" \
        --workdir /etc/prometheus --entrypoint /bin/promtool "$image" "$@" </dev/null
}
tool check config --syntax-only prometheus.yaml
tool check rules rules.yaml
tool test rules rules.test.yaml
if [ "${1:-}" = --metrics ]; then
    docker run --rm -i --network none --read-only --cap-drop ALL --security-opt no-new-privileges \
        --entrypoint /bin/promtool "$image" check metrics
fi
