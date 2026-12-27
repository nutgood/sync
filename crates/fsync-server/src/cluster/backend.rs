//! Database-dependent participation in an otherwise common API lifecycle.
//! The metadata handle and coordinator must always refer to the same store.

use super::Startup;
use crate::{
    AppState, Replica, StoreError,
    ratelimit::{Budget, Charge, Rate},
    store::DatabaseActivity,
};
use std::io;

#[async_trait::async_trait]
pub trait ClusterStore: Send + Sync {
    /// Establish admission and the relay cursor before notifying the
    /// listener. On loss of either condition, return to the supervisor.
    async fn participate(&self, state: &AppState, started: &mut Option<Startup>) -> io::Result<()>;
    fn disconnect(&self);
    /// Best-effort release after the HTTP listener drains.
    async fn shutdown(&self) {}
    /// Cheap local check, including any deadline that can expire while the
    /// heartbeat task is starved. Never poll the database here.
    fn active(&self) -> bool {
        true
    }
    fn check_replication(&self) -> Result<(), StoreError>;
    fn activity(&self) -> DatabaseActivity;
    fn report(&self, id: i32, body: &str) -> Result<(), StoreError>;
    fn replicas(&self, local: i32) -> Result<Vec<Replica>, StoreError>;
    /// Can a single traffic debit join the first write transaction?
    fn transactional_traffic(&self) -> bool {
        false
    }
    /// Only identical traffic requests for a single key may be grouped.
    fn traffic_batch_limit(&self) -> usize {
        1
    }
    /// Report which requests have been accounted for and whether the rest must wait.
    fn charge(
        &self,
        buckets: &mut [([u8; 32], Rate)],
        cost: f64,
        budget: Budget,
        requests: usize,
    ) -> Result<Charge, StoreError>;
    fn sweep_limits(&self) -> Result<u64, StoreError>;
    /// Concurrent background scans allowed on this backend.
    fn scan_lanes(&self) -> usize;
}
