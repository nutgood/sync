#!/bin/bash
# List the models CI can test, one per line, given the output of
# `simctl list runtimes --json`. CI must always exercise an iPhone. The Duo
# and iPad runs depend on the runner, so their absence is only a warning.
set -euo pipefail
available() {
    jq -e --arg id "com.apple.CoreSimulator.SimRuntime.$1" \
        'any(.runtimes[]; .identifier == $id and .isAvailable)' "$runtimes" >/dev/null
}
runtimes=${1:?Usage: $0 runtimes.json}
for model in duo iphone tablet; do
    runtime=iOS-27-2
    if [[ $model == duo ]]; then runtime=iOS-27-2-iPhone19-4; fi
    if available "$runtime"; then
        echo "$model"
    elif [[ $model == iphone ]]; then
        echo "::error::No $runtime Simulator runtime on this runner. The iPhone test is required." >&2
        exit 1
    else
        echo "::warning::Skipped $model because this runner has no $runtime Simulator runtime" >&2
        echo "Skipped $model because $runtime is absent" >>"${GITHUB_STEP_SUMMARY:-/dev/null}"
    fi
done
