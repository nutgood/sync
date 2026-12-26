//! Fixed-cardinality timing for the work behind a signed read. Keep the
//! counters separate from HTTP totals since a request can read many objects.
use crate::runtime::Instant;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

#[derive(Default)]
pub struct Stages {
    pub(crate) session: Timer,
    pub(crate) request_budget: Timer,
    pub(crate) authorize: Timer,
    pub(crate) object: Timer,
}

#[derive(serde::Serialize)]
pub struct StageActivity {
    pub step: &'static str,
    pub operations: u64,
    pub elapsed_us: u64,
}

impl Stages {
    pub fn activity(&self) -> [StageActivity; 4] {
        [
            self.session.activity("session_lookup"),
            self.request_budget.activity("session_budget"),
            self.authorize.activity("chunk_authorize"),
            self.object.activity("object_read"),
        ]
    }
}

#[derive(Default)]
pub(crate) struct Timer {
    operations: AtomicU64,
    elapsed_us: AtomicU64,
}

impl Timer {
    /// Record completed attempts (including errors), excluding cancellations.
    pub(crate) async fn measure<T>(&self, work: impl Future<Output = T>) -> T {
        let start = Instant::now();
        let result = work.await;
        self.elapsed_us
            .fetch_add(start.elapsed().as_micros() as u64, Relaxed);
        self.operations.fetch_add(1, Relaxed);
        result
    }

    fn activity(&self, step: &'static str) -> StageActivity {
        StageActivity {
            step,
            operations: self.operations.load(Relaxed),
            elapsed_us: self.elapsed_us.load(Relaxed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::{pending, ready};

    #[tokio::test]
    async fn cancelled_operations_do_not_inflate_completed_timings() {
        let stages = Stages::default();
        assert!(
            tokio::time::timeout(
                std::time::Duration::ZERO,
                stages.object.measure(pending::<()>()),
            )
            .await
            .is_err()
        );
        let result = stages.object.measure(ready(Err::<(), _>("missing"))).await;
        assert_eq!(result, Err("missing"));
        assert_eq!(stages.object.measure(ready(42)).await, 42);
        let counters = stages.activity();
        assert_eq!(counters[3].operations, 2);
        assert!(counters[..3].iter().all(|c| c.operations == 0));
    }
}
