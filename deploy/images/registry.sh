# shellcheck shell=bash
# Shared by the publishing scripts. Source this file from Bash.

# Each registry operation is idempotent for a given revision. Registries can
# briefly report missing blobs on a concurrent upload or index read.
registry() {
    local attempt output
    # Only the successful response belongs in a digest or commit comparison.
    for attempt in 1 2 3 4 5; do
        if output=$("$@"); then
            if [[ -n $output ]]; then printf '%s\n' "$output"; fi
            return 0
        fi
        if (( attempt == 5 )); then return 1; fi
        echo "Registry operation failed, retrying in $((attempt * 5)) seconds" >&2
        sleep "$((attempt * 5))"
    done
}

# Print the tags to move for this ref, one per line. The caller must check the
# status, since a failure inside a process substitution would be lost.
release_aliases() {
    case "$GITHUB_REF" in
        refs/heads/main) printf '%s\n' main latest ;;
        refs/tags/v*)
            if [[ ! $GITHUB_REF_NAME =~ ^v[0-9]+[.][0-9]+[.][0-9]+(-[a-zA-Z0-9.-]+)?$ ]]; then
                echo "Unsupported version tag $GITHUB_REF_NAME" >&2
                return 1
            fi
            echo "$GITHUB_REF_NAME" ;;
        *) echo "Only main and version tags can publish" >&2; return 1 ;;
    esac
}
