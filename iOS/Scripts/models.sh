#!/bin/bash
# List the models CI can test, one per line, given the output of
# `simctl list runtimes --json`. CI must always exercise an iPhone. The Duo
# and iPad runs depend on the runner, so their absence is only a warning.
set -euo pipefail
# With an explicit model, return the runtime identifier for simctl create.
# The Duo has a separate image. Minor and patch versions can differ.
runtimes=${1:?Usage: models.sh runtimes.json [iphone|duo|duo-inner|tablet]}
select_runtime() {
    local duo=false
    case "$1" in
        duo|duo-inner) duo=true ;;
        iphone|tablet) ;;
        *) echo "Unknown simulator model $1" >&2; return 1 ;;
    esac
    jq -er --argjson duo "$duo" '
        [.runtimes[] | select(.isAvailable == true)
         | .identifier | select(type == "string")
         | {id: ., parts: capture("^com[.]apple[.]CoreSimulator[.]SimRuntime[.]iOS-27-(?<version>[0-9]+(?:-[0-9]+)?)(?<duo>-iPhone19-4)?$")}
         | select((.parts.duo != null) == $duo)
        ] | max_by(.parts.version | split("-") | map(tonumber)) | .id // empty
    ' "$runtimes"
}
if [[ $# == 2 ]]; then
    select_runtime "$2" || { echo "No available iOS 27 runtime for $2" >&2; exit 1; }
    exit 0
fi
for model in duo iphone tablet; do
    if select_runtime "$model" >/dev/null; then
        echo "$model"
    elif [[ $model == iphone ]]; then
        echo "::error::No available iOS 27 Simulator runtime. The iPhone test is required." >&2
        exit 1
    else
        echo "::warning::Skipped $model because this runner has no compatible iOS 27 runtime" >&2
        echo "Skipped $model because its iOS 27 runtime is absent" >>"${GITHUB_STEP_SUMMARY:-/dev/null}"
    fi
done
