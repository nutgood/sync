//! Queue before dispatching blocking database work. Waiting requests
//! consume neither a read version nor a blocking executor thread.
use super::{MetaStore, StoreError};
use std::{future::Future, time::Duration};
use tokio::sync::OwnedSemaphorePermit;

/// Independent capacity classes for stores without a connection pool.
#[derive(Clone, Copy)]
pub enum Work {
    Read,
    Write,
    RateLimit,
    Report,
    Maintenance,
}

tokio::task_local! { static WORKER: (); }

pub(crate) async fn maintenance<F: Future>(work: F) -> F::Output {
    WORKER.scope((), work).await
}

pub(crate) async fn admit(
    store: &dyn MetaStore,
    work: Work,
) -> Result<Option<OwnedSemaphorePermit>, StoreError> {
    let work = if WORKER.try_with(|_| ()).is_ok() {
        Work::Maintenance
    } else {
        work
    };
    let Some(slots) = store.slots(work) else {
        return Ok(None);
    };
    let slot = crate::runtime::time::timeout(Duration::from_secs(4), slots.acquire_owned())
        .await
        .map_err(|_| StoreError::PoolBusy)?
        .map_err(|_| StoreError::PoolBusy)?;
    Ok(Some(slot))
}
