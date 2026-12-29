use std::collections::BTreeMap;

/// Totals since this API process started. A rejected domain operation can
/// abort a transaction intentionally and does not count as a database error.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DatabaseActivity {
    pub attempts: u64,
    pub commits: u64,
    pub failures: u64,
    pub conflicts: u64,
    /// Attempts that waited for another write in this process before a commit.
    pub local_waits: u64,
    pub retries: u64,
    pub wait_us: u64,
    pub write_us: u64,
    pub pool_us: u64,
    pub checkouts: u64,
    pub timeouts: u64,
    pub table_writes: u64,
    pub reclaimed_generations: u64,
    pub traffic_commits: u64,
    pub traffic_grants: u64,
    pub prepaid_grants: u64,
    pub conflicts_by_table: BTreeMap<String, u64>,
    pub open: u32,
    pub idle: u32,
    pub capacity: u32,
}
