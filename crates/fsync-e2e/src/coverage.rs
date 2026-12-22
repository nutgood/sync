//! Coverage of the 40 calls (client.md C-20.5). Each scenario declares the calls it
//! covers here; the scenario asserts at its end that each listed call appears in its
//! devices' call logs, and [`tests::union_is_all_calls`] checks the union is all 40.

use crate::calls::*;

/// E-01 `signup_first_device`.
pub const E01: &[Call] = &[DISCOVERY, SESSION_CREATE, SESSION_PROVE, ACCOUNT_CREATE, ME];
/// E-02 `session_lifecycle`.
pub const E02: &[Call] = &[SESSION_CREATE, SESSION_PROVE, SESSION_DELETE];
/// E-03 `second_device_primary`.
pub const E03: &[Call] = &[
    ENROLL_CREATE,
    ENROLL_LIST,
    ENROLL_GET,
    CHAIN_GET,
    CHAIN_APPEND,
    NAMESPACE,
];
/// E-04 `second_device_own_and_decline`.
pub const E04: &[Call] = &[ENROLL_CREATE, ENROLL_GET, ENROLL_DELETE];
/// E-05 `self_enroll_own_key`.
pub const E05: &[Call] = &[CHAIN_GET, CHAIN_APPEND];
/// E-06 `recovery_with_master_key`.
pub const E06: &[Call] = &[RECOVERY_BLOB, MASTER_BLOB_PUT, CHAIN_GET, CHAIN_APPEND];
/// E-07 `reset_cancel_and_effect`.
pub const E07: &[Call] = &[RESET_START, RESET_CANCEL, ACCOUNT_CREATE, ME];
/// E-08 `namespaces_and_usage_dedup`.
pub const E08: &[Call] = &[NAMESPACE, ME_USAGE, CHUNKS_HAVE];
/// E-09 `create_and_find_space`.
pub const E09: &[Call] = &[SPACE_CREATE, SPACE_LIST, SPACE_GET, KEYRING_GET];
/// E-10 `put_read_roundtrip`.
pub const E10: &[Call] = &[RESERVE, CHUNKS_PUT, EDGES, LOG_APPEND, LOG_GET, CHUNKS_READ];
/// E-12 `invite_self_delivered_and_instance`.
pub const E12: &[Call] = &[
    KEYRING_APPEND,
    INVITE_SEND,
    INVITE_GET,
    INVITE_ACCEPT,
    INVITES_ADMIN,
    MY_INVITES,
];
/// E-13 `invite_without_history_new_account`.
pub const E13: &[Call] = &[SPACE_USAGE];
/// E-15 `realtime_raw_protocol`.
pub const E15: &[Call] = &[REALTIME];
/// E-16 `promotion_with_lease`.
pub const E16: &[Call] = &[LEASE, KEYRING_APPEND];
/// E-19 `delete_space`.
pub const E19: &[Call] = &[SPACE_DELETE];
/// E-20 `checkpoint_truncate_bootstrap`.
pub const E20: &[Call] = &[CHECKPOINTS, KEYRING_APPEND];
/// E-21 `checkpoint_objection`.
pub const E21: &[Call] = &[CHECKPOINTS];
/// E-22 `quota_and_writer_limits`.
pub const E22: &[Call] = &[ME_USAGE, SPACE_USAGE];
/// E-25 `device_revoke_rotation`.
pub const E25: &[Call] = &[CHAIN_APPEND];
/// E-28 `long_poll_mode`.
pub const E28: &[Call] = &[LOG_GET];

/// Every scenario's `COVERS`, by scenario ID.
pub const ALL_SCENARIOS: &[(&str, &[Call])] = &[
    ("E-01", E01),
    ("E-02", E02),
    ("E-03", E03),
    ("E-04", E04),
    ("E-05", E05),
    ("E-06", E06),
    ("E-07", E07),
    ("E-08", E08),
    ("E-09", E09),
    ("E-10", E10),
    ("E-12", E12),
    ("E-13", E13),
    ("E-15", E15),
    ("E-16", E16),
    ("E-19", E19),
    ("E-20", E20),
    ("E-21", E21),
    ("E-22", E22),
    ("E-25", E25),
    ("E-28", E28),
];

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    /// client.md C-20.5: the union of every scenario's `COVERS` is exactly the 40 calls.
    #[test]
    fn union_is_all_calls() {
        let union: BTreeSet<Call> = ALL_SCENARIOS
            .iter()
            .flat_map(|(_, c)| c.iter().copied())
            .collect();
        let all: BTreeSet<Call> = ALL.iter().copied().collect();
        let missing: Vec<String> = all.difference(&union).map(|c| c.to_string()).collect();
        assert!(
            missing.is_empty(),
            "calls covered by no scenario: {missing:?}"
        );
        assert_eq!(union, all);
    }

    /// C-20.5 table: the first-covering scenario of each call matches the table.
    #[test]
    fn table_first_cover() {
        let first = |c: Call| {
            ALL_SCENARIOS
                .iter()
                .find(|(_, cs)| cs.contains(&c))
                .map(|(id, _)| *id)
        };
        assert_eq!(first(DISCOVERY), Some("E-01"));
        assert_eq!(first(SESSION_DELETE), Some("E-02"));
        assert_eq!(first(ENROLL_DELETE), Some("E-04"));
        assert_eq!(first(RECOVERY_BLOB), Some("E-06"));
        assert_eq!(first(RESET_CANCEL), Some("E-07"));
        assert_eq!(first(CHUNKS_HAVE), Some("E-08"));
        assert_eq!(first(SPACE_CREATE), Some("E-09"));
        assert_eq!(first(CHUNKS_READ), Some("E-10"));
        assert_eq!(first(MY_INVITES), Some("E-12"));
        assert_eq!(first(SPACE_USAGE), Some("E-13"));
        assert_eq!(first(REALTIME), Some("E-15"));
        assert_eq!(first(LEASE), Some("E-16"));
        assert_eq!(first(SPACE_DELETE), Some("E-19"));
        assert_eq!(first(CHECKPOINTS), Some("E-20"));
    }
}
