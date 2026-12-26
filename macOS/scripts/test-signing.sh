#!/bin/bash
# No keychain or Apple account is needed to exercise identity selection.
set -euo pipefail
cd "$(dirname "$0")/../.."
source macOS/scripts/build-common.sh

team=ABC123XYZ9
first=11223344556677889900AABBCCDDEEFF00112233
second=ABBA11223344556677889900AABBCCDDEEFF0011
security() {
    [[ "$*" == "find-identity -v -p codesigning" ]] || return 2
    printf '%s\n' "$identities"
    return "${keychain_status:-0}"
}
reject() {
    if drive_mac_developer_id "$@" >/dev/null 2>&1; then
        echo "Unexpected identity selection for $*" >&2
        exit 1
    fi
}

identities="
  1) $second \"Developer ID Application: Other Team (ABCD123456)\"
  2) $second \"Apple Development: Example ($team)\"
  3) $second \"Developer ID Installer: Example ($team)\"
  4) $second \"Apple Distribution: Example ($team)\"
  5) $second \"Developer ID Application: Example ($team) (ABCD123456)\""
reject "$team"
identities="$identities
  6) $first \"Developer ID Application: Example, Inc. ($team)\"
  7) $first \"Developer ID Application: Example, Inc. ($team)\""
[[ $(drive_mac_developer_id "$team") == "$first" ]]
reject "$team" "$second"
reject "$team" -
reject "$team" "Developer ID Application"
reject ""
reject "ABC123XYZ."
keychain_status=1 reject "$team"
identities="$identities
  8) $second \"Developer ID Application: $team\""
reject "$team"
[[ $(drive_mac_developer_id "$team" "$(echo "$second" | tr A-F a-f)") == "$second" ]]
echo "Developer ID selection checks passed."
