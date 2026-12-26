//! Durable first-response replay. A short claim serializes duplicate
//! requests across servers. Its random owner id fences a late writer after
//! a takeover. Each successful handler replaces its own claim with the
//! wire response in the transaction that changes the resource.

use std::sync::Arc;
use std::time::Duration;

use crate::runtime::time::{Instant, sleep};
use serde::Serialize;

use super::{DAY, IdemRow, MAX_STORED_RESPONSE, Ms, run_write, tables};
use crate::{ApiError, ApiResult, AppState, StoreError, WriteTx};

// No valid HTTP response has status zero. In this state only, body holds
// the opaque claim id. It must never be returned over HTTP.
const PENDING: u16 = 0;
const CLAIM_MS: Ms = 30_000;
const WAIT: Duration = Duration::from_secs(5);

pub(super) struct Claim {
    key: Vec<u8>,
    expiry: Vec<u8>,
    owner: [u8; 16],
    hash: [u8; 32],
    at_ms: Ms,
}

pub(super) enum Start {
    Replay(IdemRow),
    Run(Arc<Claim>),
}

tokio::task_local! {
    // Only set for the lifetime of the authenticated HTTP handler. Capture
    // explicitly before moving a transaction onto the blocking pool.
    pub(super) static REQUEST: Arc<Claim>;
}

pub(crate) struct Receipt(Option<Arc<Claim>>);

pub(crate) fn receipt() -> Receipt {
    Receipt(REQUEST.try_with(Arc::clone).ok())
}

impl Receipt {
    pub(crate) fn json<T: Serialize>(
        &self,
        tx: &mut dyn WriteTx,
        value: &T,
    ) -> Result<(), StoreError> {
        if let Some(claim) = &self.0 {
            let body = serde_json::to_vec(value)
                .map_err(|_| StoreError::Backend("cannot encode saved response".into()))?;
            claim.commit(tx, 200, "application/json", body)?;
        }
        Ok(())
    }

    pub(crate) fn empty(&self, tx: &mut dyn WriteTx, status: u16) -> Result<(), StoreError> {
        if let Some(claim) = &self.0 {
            claim.commit(tx, status, "", vec![])?;
        }
        Ok(())
    }
}

impl Claim {
    fn owns(&self, row: &IdemRow) -> bool {
        row.status == PENDING && row.req_hash == self.hash && row.body == self.owner
    }

    fn commit(
        &self,
        tx: &mut dyn WriteTx,
        status: u16,
        content_type: &str,
        body: Vec<u8>,
    ) -> Result<(), StoreError> {
        if body.len() > MAX_STORED_RESPONSE {
            return Err(StoreError::Backend(
                "idempotent response exceeds limit".into(),
            ));
        }
        let current = tables::idem::T.get(tx, &self.key)?;
        if !current.as_ref().is_some_and(|row| self.owns(row)) {
            // Another holder may already have committed. Roll back this
            // mutation, even if the previous worker has only just resumed.
            return Err(StoreError::Superseded);
        }
        tables::idem::T.put(
            tx,
            &self.key,
            &IdemRow {
                req_hash: self.hash,
                status,
                content_type: content_type.into(),
                body,
                at_ms: self.at_ms,
            },
        )
    }

    /// Store non-mutating responses (including client errors) and release
    /// transient failures. Never overwrite a completed first response.
    pub(super) async fn finish(
        self: &Arc<Self>,
        st: &AppState,
        reply: Option<IdemRow>,
    ) -> ApiResult<Option<IdemRow>> {
        let claim = self.clone();
        run_write(st.meta.clone(), move |tx| {
            let Some(current) = tables::idem::T.get(tx, &claim.key)? else {
                return Err(ApiError::unavailable());
            };
            if current.status != PENDING && current.req_hash == claim.hash {
                return Ok(Some(current));
            }
            if !claim.owns(&current) {
                return Err(ApiError::unavailable());
            }
            if let Some(row) = &reply {
                tables::idem::T.put(tx, &claim.key, row)?;
            } else {
                tables::idem::T.delete(tx, &claim.key)?;
                tables::idem_expiry::T.delete(tx, &claim.expiry)?;
            }
            Ok(None)
        })
        .await
    }

    pub(super) fn reply(&self, status: u16, content_type: String, body: Vec<u8>) -> IdemRow {
        IdemRow {
            req_hash: self.hash,
            status,
            content_type,
            body,
            at_ms: self.at_ms,
        }
    }
}

pub(super) async fn start(
    st: &AppState,
    scope: String,
    name: String,
    hash: [u8; 32],
) -> ApiResult<Start> {
    let owner = crate::ids::random_bytes::<16>()?;
    let key = tables::idem::key(&scope, &name);
    let until = Instant::now() + WAIT;
    let mut delay = Duration::from_millis(10);
    loop {
        let scope = scope.clone();
        let name = name.clone();
        let key = key.clone();
        let now = st.now_ms();
        let item = run_write(st.meta.clone(), move |tx| {
            if let Some(row) = tables::idem::T.get(tx, &key)? {
                if row.at_ms.saturating_add(DAY) > now {
                    if row.req_hash != hash {
                        return Err(ApiError::invalid(
                            "Idempotency-Key reused with a different request",
                        ));
                    }
                    if row.status != PENDING {
                        return Ok(Some(Start::Replay(row)));
                    }
                    if row.at_ms.saturating_add(CLAIM_MS) > now {
                        return Ok(None);
                    }
                }
                tables::idem_expiry::T
                    .delete(tx, &tables::idem_expiry::key(row.at_ms, &scope, &name))?;
            }
            let claim = Claim {
                key: key.clone(),
                expiry: tables::idem_expiry::key(now, &scope, &name),
                hash,
                owner,
                at_ms: now,
            };
            tables::idem::T.put(
                tx,
                &key,
                &claim.reply(PENDING, String::new(), owner.to_vec()),
            )?;
            tables::idem_expiry::T.put(tx, &claim.expiry, &tables::Empty {})?;
            Ok(Some(Start::Run(Arc::new(claim))))
        })
        .await?;
        if let Some(item) = item {
            return Ok(item);
        }
        if Instant::now() >= until {
            return Err(ApiError::unavailable());
        }
        sleep(delay).await;
        delay = (delay * 2).min(Duration::from_millis(250));
    }
}

#[cfg(all(test, feature = "testing"))]
mod tests {
    use super::*;
    use crate::{Table, run_read, testing::TestServer};

    #[tokio::test]
    async fn a_late_writer_cannot_charge_after_another_server_took_over() {
        let server = TestServer::start(Default::default()).await;
        let state = server.server().state();
        let begin = || start(state, "a:test".into(), "hold".into(), [4; 32]);
        let Start::Run(first) = begin().await.unwrap() else {
            panic!("expected new claim")
        };
        server
            .clock
            .advance(Duration::from_millis(CLAIM_MS as u64 + 1));
        let Start::Run(second) = begin().await.unwrap() else {
            panic!("expected takeover")
        };
        let old = first.clone();
        // A delayed transaction must roll back both the operation and its
        // attempted receipt. Direct write here avoids retrying a stale owner.
        let store = state.meta.clone();
        let result = crate::runtime::blocking(move || {
            store.write(&mut |tx| {
                tx.add(Table::AcctReserved, b"hold", 4000)?;
                old.commit(tx, 200, "application/json", b"4000".to_vec())
            })
        })
        .await
        .unwrap();
        assert!(matches!(result, Err(StoreError::Superseded)));
        assert!(!StoreError::Superseded.is_retryable());
        assert!(first.finish(state, None).await.is_err());

        REQUEST
            .scope(second.clone(), async {
                let receipt = receipt();
                run_write(state.meta.clone(), move |tx| {
                    tx.add(Table::AcctReserved, b"hold", 4000)?;
                    receipt.json(tx, &4000_u64)
                })
                .await
                .unwrap();
            })
            .await;
        // Simulate process loss after the commit, with no middleware
        // finalization and no HTTP response seen by the caller.
        let Start::Replay(saved) = begin().await.unwrap() else {
            panic!("missing response")
        };
        assert_eq!(saved.status, 200);
        assert_eq!(saved.body, b"4000");
        let total = run_read(state.meta.clone(), |tx| {
            tx.counter(Table::AcctReserved, b"hold")
        })
        .await
        .unwrap();
        assert_eq!(total, 4000);
        assert!(
            start(state, "a:test".into(), "hold".into(), [0; 32])
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn failure_releases_only_the_callers_own_claim() {
        let server = TestServer::start(Default::default()).await;
        let state = server.server().state();
        let begin = || start(state, "a:test".into(), "retry".into(), [1; 32]);
        let Start::Run(first) = begin().await.unwrap() else {
            panic!("expected claim")
        };
        first.finish(state, None).await.unwrap();
        let Start::Run(next) = begin().await.unwrap() else {
            panic!("expected retry")
        };
        assert_ne!(first.owner, next.owner);
        assert!(first.finish(state, None).await.is_err());
        let bad = next.reply(400, "application/problem+json".into(), vec![1]);
        next.finish(state, Some(bad)).await.unwrap();
        let Start::Replay(row) = begin().await.unwrap() else {
            panic!("expected cached error")
        };
        assert_eq!(row.status, 400);
    }
}
