//! Operator-only, best-effort process samples. Membership and worker
//! leadership come directly from the admission and worker locks. Slow or
//! missing samples never affect the coordinator or a user's access.
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use crate::{AppState, StoreError, store::DatabaseActivity};

#[derive(serde::Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Replica {
    /// Per-admission replica id. Zero denotes a standalone process.
    pub id: i32,
    pub local: bool,
    pub leader: bool,
    pub age_ms: Option<i64>,
    pub sample: Option<ReplicaSample>,
}

#[derive(serde::Serialize, serde::Deserialize, Debug, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct ReplicaSample {
    pub name: Option<String>,
    pub uptime_secs: u64,
    pub connections: usize,
    pub reconnects: u64,
    pub relay_polls: u64,
    pub relay_records: u64,
    pub relay_gap_ms: u64,
    pub live_dropped: u64,
    pub database: Option<DatabaseActivity>,
    pub uploads: Option<crate::http::storage::UploadActivity>,
}

impl AppState {
    pub fn activity(&self) -> ReplicaSample {
        let c = &self.coordination;
        ReplicaSample {
            name: self.cfg.replica_name.clone(),
            uptime_secs: c.started.elapsed().as_secs(),
            connections: self.hub.connection_count(),
            reconnects: c.disconnects.load(Relaxed),
            relay_polls: c.relay_polls.load(Relaxed),
            relay_records: c.relay_records.load(Relaxed),
            relay_gap_ms: c.relay_gap_ms.load(Relaxed),
            live_dropped: c.live_dropped.load(Relaxed),
            database: self.meta.cluster_store().map(|db| db.activity()),
            uploads: Some(self.uploads.activity()),
        }
    }

    /// On-demand view for a trusted operator. May check out a database
    /// connection. Call on a blocking thread and never on the probe path.
    pub fn replicas(&self) -> Result<Vec<Replica>, StoreError> {
        if self.cfg.cluster {
            let shared = self
                .meta
                .cluster_store()
                .ok_or_else(|| StoreError::Backend("missing cluster database".into()))?;
            let mut nodes = shared.replicas(self.coordination.publisher())?;
            if let Some(node) = nodes.iter_mut().find(|r| r.local) {
                node.sample = Some(self.activity());
                node.age_ms = Some(0);
            }
            Ok(nodes)
        } else {
            Ok(vec![Replica {
                id: 0,
                local: true,
                leader: self.worker_leader(),
                age_ms: Some(0),
                sample: Some(self.activity()),
            }])
        }
    }
}

/// One report at most every two seconds. Skip a sample if the
/// pool is busy. Never queue reports or block the election heartbeat.
pub(super) async fn publish(state: AppState) {
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        if !state.serving() {
            continue;
        }
        let pid = state.coordination.publisher();
        let sample = state.activity();
        let meta = state.meta.clone();
        let _ = tokio::task::spawn_blocking(move || {
            if let Some(shared) = meta.cluster_store()
                && let Ok(body) = serde_json::to_string(&sample)
            {
                let _ = shared.report(pid, &body);
            }
        })
        .await;
    }
}
