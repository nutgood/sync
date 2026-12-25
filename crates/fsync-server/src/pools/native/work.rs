//! One renewable database lease per space, including when several API
//! servers share storage. The volume also enforces exclusive or conditional
//! mutations. Receipts from an expired worker cannot advance the cursor.
use super::*;
use moves::{due_keys, queue_key};
use tree::{Checked, Failure};

const DUE: &[u8] = b"native/due/1/";
const RETRY_MS: Ms = 10_000;
const SCAN_MS: Ms = 5_000;
const LEASE_MS: Ms = 120_000;

impl State {
    pub(super) fn schedule(
        &mut self,
        tx: &mut (impl WriteTx + ?Sized),
        space: &Space,
        due: Option<Ms>,
    ) -> Result<(), StoreError> {
        if let Some(time) = self.due {
            tx.delete(Table::Host, &queue_key(DUE, time, space))?;
        }
        if let Some(time) = due {
            tx.put(Table::Host, &queue_key(DUE, time, space), &[1])?;
        }
        self.due = due;
        put(tx, STATE, space, self)
    }
}

/// Commit the publication request atomically with its new durable head.
pub(crate) fn wake(
    tx: &mut (impl WriteTx + ?Sized),
    space: &Space,
    now: Ms,
) -> Result<bool, StoreError> {
    if let Some(mut state) = get::<State>(tx, STATE, space)?
        && state.enabled
        && state.lease.is_none()
    {
        if state.due.is_none_or(|due| due > now) {
            state.schedule(tx, space, Some(now))?;
        }
        return Ok(true);
    }
    Ok(false)
}

#[derive(Clone)]
pub(super) struct Lease {
    pub st: AppState,
    pub space: Space,
    pub owner: Account,
    pub ns: String,
    pub writer: Option<AccountId>,
    pub root: Option<String>,
    pub target: Target,
    pub import: Option<config::Import>,
    pub pending: Option<fsync_proto::native::ImportPlan>,
    pub placement: u64,
    token: [u8; 16],
}

// The scheduled timestamp is part of the queue key. Keep it stable
// across transaction retries so Postgres can pre-lock the same keys.
fn acquire(tx: &mut dyn WriteTx, st: &AppState, now: Ms) -> Result<Option<Lease>, StoreError> {
    for key in due_keys(tx, DUE, now, 16)? {
        let space: Space = key
            .get(DUE.len() + 8..)
            .and_then(|s| s.try_into().ok())
            .ok_or_else(|| invalid("invalid publication queue"))?;
        let Some(mut state) = get::<State>(tx, STATE, &space)? else {
            tx.delete(Table::Host, &key)?;
            continue;
        };
        if !state.enabled
            || !state
                .due
                .is_some_and(|due| queue_key(DUE, due, &space) == key)
        {
            tx.delete(Table::Host, &key)?;
            continue;
        }
        let (Some(info), Some(place)) = (
            t::space::T
                .get(tx, &t::space::key(&space))?
                .filter(|s| s.status == "active"),
            get::<Assignment>(tx, BINDING, &space)?.filter(|a| a.layout == Layout::Native),
        ) else {
            state.lease = None;
            state.schedule(tx, &space, None)?;
            continue;
        };
        let allowed = match state.writer {
            Some(writer) if info.confidentiality == Confidentiality::Plaintext => {
                granted(&st.chains, tx, &space, info.owner, writer.0, now)?
            }
            None if info.confidentiality == Confidentiality::E2ee => true,
            _ => false,
        };
        if !allowed {
            state.lease = None;
            state.schedule(tx, &space, Some(now + 60_000))?;
            continue;
        }
        let pinned = adoption::binding(tx, &space)?;
        let import = if let Some(binding) = &pinned {
            let Some(source) = st.pools.imports.get(&space).filter(|s| {
                binding.matches(&space, s) && s.pool == place.pool && state.writer.is_some()
            }) else {
                state.lease = None;
                state.reason = Some(Failure::Identity.reason().into());
                state.schedule(tx, &space, Some(now + RETRY_MS))?;
                continue;
            };
            Some(source.clone())
        } else {
            None
        };
        let token = crate::ids::random_bytes().map_err(|_| invalid("lease unavailable"))?;
        state.lease = Some(token);
        state.schedule(tx, &space, Some(now + LEASE_MS))?;
        return Ok(Some(Lease {
            st: st.clone(),
            space,
            owner: info.owner,
            ns: info.namespace,
            writer: state.writer,
            root: state.root,
            token,
            target: place.target(space),
            import,
            pending: pinned.and_then(|b| b.pending),
            placement: state.placement,
        }));
    }
    Ok(None)
}

impl Lease {
    fn current(&self, tx: &mut dyn ReadTx, now: Ms) -> Result<Option<State>, StoreError> {
        let space = &self.space;
        let Some(state) = get::<State>(tx, STATE, space)?.filter(|s| {
            s.enabled && s.lease == Some(self.token) && s.due.is_some_and(|due| due > now)
        }) else {
            return Ok(None);
        };
        let Some(info) = t::space::T
            .get(tx, &t::space::key(space))?
            .filter(|s| s.status == "active" && s.owner == self.owner)
        else {
            return Ok(None);
        };
        if !get::<Assignment>(tx, BINDING, space)?
            .is_some_and(|p| p.layout == Layout::Native && p.target(*space) == self.target)
        {
            return Ok(None);
        }
        if state.placement != self.placement {
            return Ok(None);
        }
        match (adoption::binding(tx, space)?, &self.import) {
            (None, None) => {}
            (Some(b), Some(source)) if b.matches(space, source) => {}
            _ => return Ok(None),
        }
        match state.writer {
            Some(id)
                if info.confidentiality == Confidentiality::Plaintext
                    && granted(&self.st.chains, tx, space, info.owner, id.0, now)? => {}
            None if info.confidentiality == Confidentiality::E2ee => {}
            _ => return Ok(None),
        }
        Ok(Some(state))
    }

    pub async fn fence(&self) -> Checked<()> {
        let lease = self.clone();
        let now = lease.st.now_ms();
        run_write(self.st.meta.clone(), move |tx| {
            let mut state = lease
                .current(tx, lease.st.now_ms())?
                .ok_or(Failure::Lease)?;
            if state.due.is_some_and(|time| time <= now + LEASE_MS / 2) {
                state.schedule(tx, &lease.space, Some(now + LEASE_MS))?;
            }
            Ok(())
        })
        .await
    }

    pub async fn commit<T: Send + 'static>(
        &self,
        mut f: impl FnMut(&mut dyn WriteTx) -> Checked<T> + Send + 'static,
    ) -> Checked<T> {
        let lease = self.clone();
        run_write(self.st.meta.clone(), move |tx| {
            lease
                .current(tx, lease.st.now_ms())?
                .ok_or(Failure::Lease)?;
            f(tx)
        })
        .await
    }

    pub async fn bind(&self, identity: String) -> Checked<()> {
        if self.root.as_ref() == Some(&identity) {
            return Ok(());
        }
        let space = self.space;
        self.commit(move |tx| {
            let mut state = get::<State>(tx, STATE, &space)?.ok_or(Failure::Lease)?;
            if state.root.as_ref().is_some_and(|id| *id != identity) {
                return Err(Failure::Identity);
            }
            state.root = Some(identity.clone());
            put(tx, STATE, &space, &state)?;
            Ok(())
        })
        .await
    }

    async fn finish(self, outcome: Checked<Option<u64>>) -> ApiResult<()> {
        let st = self.st.clone();
        let now = st.now_ms();
        let immediate = run_write(st.meta.clone(), move |tx| {
            let Some(mut state) = self.current(tx, self.st.now_ms())? else {
                return Ok::<_, StoreError>(false);
            };
            state.lease = None;
            let delay = match outcome {
                Ok(seq) => {
                    state.checked_ms = Some(now.max(0) as u64);
                    state.reason = None;
                    state.published = seq;
                    let current = t::space_head::T
                        .get(tx, &t::space_head::key(&self.space))?
                        .map_or(0, |h| h.seq);
                    if seq.is_some_and(|published| published != current) {
                        1
                    } else {
                        SCAN_MS
                    }
                }
                Err(failure) => {
                    state.reason = Some(failure.reason().into());
                    RETRY_MS
                }
            };
            state.schedule(tx, &self.space, Some(now + delay))?;
            Ok(delay == 1)
        })
        .await?;
        if immediate {
            st.kicks.kick(crate::Worker::NativeFiles);
        }
        Ok(())
    }
}

/// The portable client is local to this blocking thread. Never hold a
/// transaction while scanning a mount or reading file bodies.
pub(crate) async fn run(st: &AppState) -> ApiResult<u64> {
    if !st.pools.enabled() {
        return Ok(0);
    }
    let mut completed = 0;
    for _ in 0..16 {
        let ctx = st.clone();
        let now = st.now_ms();
        let Some(lease) = run_write(st.meta.clone(), move |tx| acquire(tx, &ctx, now)).await?
        else {
            break;
        };
        let worker = lease.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            let task = tokio::task::LocalSet::new();
            tokio::runtime::Handle::current().block_on(task.run_until(reconcile::publish(&worker)))
        })
        .await
        .unwrap_or(Err(Failure::Unavailable));
        lease.finish(outcome).await?;
        completed += 1;
    }
    Ok(completed)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::testing::{TestOptions, TestServer};
    use std::time::Duration;

    #[tokio::test]
    async fn one_claim_at_a_time_and_a_late_receipt_cannot_win() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pool");
        std::fs::create_dir(&path).unwrap();
        let file = dir.path().join("storage.toml");
        std::fs::write(
            &file,
            format!("[pools.a]\ndriver='filesystem'\nroot={path:?}\nmount='local'\n"),
        )
        .unwrap();
        let mut options = TestOptions::default();
        options
            .config
            .get_or_insert_with(Config::default)
            .storage_file = Some(file);
        let server = TestServer::start(options).await;
        let st = server.server().state().clone();
        let space = [22; 16];
        let now = st.now_ms();
        run_write(st.meta.clone(), move |tx| {
            t::space::T.put(
                tx,
                &t::space::key(&space),
                &t::SpaceRow {
                    confidentiality: Confidentiality::E2ee,
                    namespace: "test".into(),
                    owner: [10; 32],
                    parent: None,
                    region: "default".into(),
                    status: "active".into(),
                    created_ms: 1,
                    deleted_ms: None,
                    min_suite: 1,
                },
            )?;
            put(
                tx,
                BINDING,
                &space,
                &Assignment {
                    pool: "a".into(),
                    layout: Layout::Native,
                },
            )?;
            State {
                enabled: true,
                ..Default::default()
            }
            .schedule(tx, &space, Some(now))
        })
        .await
        .unwrap();
        let claim = || {
            let ctx = st.clone();
            let now = st.now_ms();
            run_write(st.meta.clone(), move |tx| acquire(tx, &ctx, now))
        };
        let (a, b) = tokio::join!(claim(), claim());
        let (a, b) = (a.unwrap(), b.unwrap());
        assert_ne!(a.is_some(), b.is_some());
        let old = a.or(b).unwrap();
        old.fence().await.unwrap();
        assert!(claim().await.unwrap().is_none());
        server
            .clock
            .advance(Duration::from_millis(LEASE_MS as u64 + 1));
        let next = claim().await.unwrap().unwrap();
        assert_ne!(next.token, old.token);
        assert_eq!(old.fence().await, Err(Failure::Lease));
        assert_eq!(old.commit(|_| Ok(())).await, Err(Failure::Lease));
        next.finish(Ok(Some(0))).await.unwrap();
        old.finish(Ok(Some(1234))).await.unwrap();
        let saved = run_read(st.meta.clone(), move |tx| get::<State>(tx, STATE, &space))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.published, Some(0));
        assert_eq!(saved.lease, None);
    }
}
