#!/usr/bin/env bash
# Test the pin helper without a GitHub token, registry or running services.
set -euo pipefail
cd "$(dirname "$0")/../.."
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
unset SYNC_IMAGE SYNC_API_IMAGE DRIVE_WEB_IMAGE COMPOSE_FILE
export PATH="$tmp:$PATH" LOG="$tmp/verified" MANIFEST="$tmp/images.txt"
export EXPECTED=bcdefabcdebcdefabcdebcdefabcdebcdefabcde
api="ghcr.io/nutgood/sync@sha256:$(printf '%064d' 1)"
web="ghcr.io/nutgood/drive@sha256:$(printf '%064d' 2)"
combined="ghcr.io/nutgood/sync-host@sha256:$(printf '%064d' 3)"

cat > "$tmp/gh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
[[ $GH_HOST == github.com && $1 == attestation && $2 == verify ]]
subject=$3
shift 3
[[ $* == "--repo nutgood/sync --signer-workflow nutgood/sync/.github/workflows/images.yml --source-digest $EXPECTED --deny-self-hosted-runners" ]]
if [[ $subject != oci://* ]]; then
    cmp "$subject" "$MANIFEST"
    subject=manifest
fi
echo "$subject" >> "$LOG"
[[ $subject != "${FAIL_SUBJECT:-}" ]]
echo "verification output must stay off stdout"
EOF
chmod +x "$tmp/gh"

printf '%s\n' "$web" "$combined" "$api" > "$MANIFEST"
printf '%s\n' manifest "oci://$api" "oci://$web" "oci://$combined" > "$tmp/expected"
for mode in compose helm-combined helm-split; do
    : > "$LOG"
    deploy/images/pin.sh "$mode" "$EXPECTED" "$MANIFEST" > "$tmp/$mode" 2> "$tmp/diagnostics"
    diff -u "$tmp/expected" "$LOG"
    [[ $(grep -c 'verification output' "$tmp/diagnostics") == 4 ]]
done
compose() {
    docker compose --project-name sync-pins --env-file "$tmp/compose" \
        -f compose.yaml "$@" config --format json
}
compose | jq -e --arg host "$combined" '.services | .init.image == $host and .drive.image == $host' >/dev/null
compose -f deploy/compose/split.yaml | jq -e --arg api "$api" --arg web "$web" \
    '.services | .init.image == $api and .drive.image == $api and .["drive-web"].image == $web' >/dev/null
check_chart() {
    helm template demo charts/sync "$@" | awk '$1 == "image:" { gsub(/"/, "", $2); print $2 }' | sort -u
}
check_chart -f "$tmp/helm-combined" > "$tmp/actual"
diff -u <(echo "$combined") "$tmp/actual"
check_chart -f deploy/helm/homelab.yaml -f "$tmp/helm-split" > "$tmp/actual"
diff -u <(printf '%s\n' "$web" "$api" | sort) "$tmp/actual"

reject() {
    : > "$LOG"
    if deploy/images/pin.sh "$@" > "$tmp/result" 2>/dev/null || [[ -s $tmp/result ]]; then
        echo "Printed pins or accepted invalid input" >&2
        exit 1
    fi
}
reject unknown "$EXPECTED" "$MANIFEST"
reject compose abcdef "$MANIFEST"
reject compose 0000000000000000000000000000000000000000 "$MANIFEST"
for subject in manifest "oci://$api" "oci://$web" "oci://$combined"; do
    FAIL_SUBJECT=$subject reject compose "$EXPECTED" "$MANIFEST"
    grep -Fxq "$subject" "$LOG"
done
invalid() {
    printf '%s\n' "$@" > "$MANIFEST"
    reject compose "$EXPECTED" "$MANIFEST"
    # Verify the manifest before parsing it. Never ask a registry about bad input.
    diff -u <(echo manifest) "$LOG"
}
invalid "$api" "$web"
invalid "$api" "$web" "$combined" "$api"
invalid "$api" "$web" "${combined%?}"
invalid "$api" "$web" "${combined/ghcr.io/example.org}"
invalid "$api" "$web" "$combined" 'EXTRA=value'
echo 'Image pin checks passed.'
