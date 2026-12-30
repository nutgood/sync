//! One renewable database lease per space, including when several API
//! servers share storage. The volume also enforces exclusive or conditional
//! mutations. Receipts from an expired worker cannot advance the cursor.
//!
//! Every pass owns a slot until its blocking thread returns, even if the
//! loop that started it is gone. A hung mount can exhaust the slots of its
//! own volume. Other volumes keep publishing.
mod cleanup;
use super::*;
use moves::queue_key;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tokio::{sync::watch, task::JoinHandle};
use tree::{Checked, Failure};

const DUE: &[u8] = b"native/due/1/";
const RETRY_MS: Ms = 10_000;
const RETRY_LIMIT_MS: Ms = 60_000;
const SCAN_MS: Ms = 5_000;
const LEASE_MS: Ms = 120_000;
const ATTENTION: &str = "Some items couldn't sync. The rest of the space keeps syncing.";
/// A large tree that takes long to list waits at most this long.
const LISTING_LIMIT_MS: Ms = 3_600_000;
/// Ordinary concurrency, and the share of it that one volume can use.
const PARALLEL: usize = 8;
const PER_VOLUME: usize = 4;
/// Room for the first pass of every other volume while some are stuck.
const STUCK: usize = 16;
const PAGE: usize = 64;

/// Storage that can stall on its own: a pool, or a separately mounted import.
type Volume = (String, Option<String>);

/// The passes of this process. They outlive a lost coordination session.
pub(in crate::pools) struct Passes {
    active: watch::Sender<BTreeMap<Space, Volume>>,
    /// The longest pause between checks of a small unchanged tree.
    idle_ms: Ms,
    #[cfg(feature = "testing")]
    after_write: std::sync::Mutex<BTreeMap<Space, AfterWrite>>,
    /// Lets a test stop the blocking thread of a space like a hung mount.
    #[cfg(all(test, target_os = "linux"))]
    hung: (
        std::sync::Mutex<std::collections::BTreeSet<Space>>,
        std::sync::Condvar,
    ),
}

impl Passes {
    pub(in crate::pools) fn new(idle_ms: Ms) -> Self {
        Self {
            active: watch::Sender::default(),
            idle_ms,
            #[cfg(feature = "testing")]
            after_write: Default::default(),
            #[cfg(all(test, target_os = "linux"))]
            hung: Default::default(),
        }
    }
}

#[cfg(feature = "testing")]
struct AfterWrite {
    landed: tokio::sync::oneshot::Sender<()>,
    resume: tokio::sync::oneshot::Receiver<()>,
}

#[cfg(feature = "testing")]
impl crate::testing::TestServer {
    /// Pause the next external file write after its bytes land but before
    /// its receipt. Drop the second sender to simulate losing the reply.
    pub fn pause_native_write(
        &self,
        space: [u8; 16],
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (landed, ready) = tokio::sync::oneshot::channel();
        let (release, resume) = tokio::sync::oneshot::channel();
        let prior = self
            .server()
            .state()
            .pools
            .passes
            .after_write
            .lock()
            .unwrap()
            .insert(space, AfterWrite { landed, resume });
        assert!(prior.is_none());
        (ready, release)
    }
}

#[cfg(feature = "testing")]
impl Lease {
    pub(super) async fn after_write(&self) -> Checked<()> {
        let pause = self
            .st
            .pools
            .passes
            .after_write
            .lock()
            .unwrap()
            .remove(&self.space);
        if let Some(pause) = pause {
            let _ = pause.landed.send(());
            tokio::time::timeout(Duration::from_secs(20), pause.resume)
                .await
                .map_err(|_| Failure::Stopped)?
                .map_err(|_| Failure::Changed)?;
        }
        Ok(())
    }
}

impl Default for Passes {
    fn default() -> Self {
        Self::new(60_000)
    }
}

#[cfg(all(test, target_os = "linux"))]
impl Passes {
    fn hold(&self, space: Space) {
        self.hung.0.lock().unwrap().insert(space);
    }

    fn release(&self, space: &Space) {
        self.hung.0.lock().unwrap().remove(space);
        self.hung.1.notify_all();
    }

    fn hang(&self, space: &Space) {
        let held = self.hung.0.lock().unwrap();
        drop(self.hung.1.wait_while(held, |h| h.contains(space)).unwrap());
    }
}

fn full(active: &BTreeMap<Space, Volume>) -> bool {
    active.len() >= STUCK
}

fn fits(active: &BTreeMap<Space, Volume>, space: &Space, volume: &Volume) -> bool {
    let same = active.values().filter(|v| *v == volume).count();
    !active.contains_key(space)
        && !full(active)
        && same < PER_VOLUME
        && (same == 0 || active.len() < PARALLEL)
}

struct Slot {
    st: AppState,
    space: Space,
    /// Only a finished pass frees capacity worth another look at the queue.
    ran: AtomicBool,
}

impl Slot {
    fn reserve(st: &AppState, space: Space, volume: Volume) -> Option<Arc<Self>> {
        let mut reserved = false;
        st.pools.passes.active.send_if_modified(|active| {
            reserved = fits(active, &space, &volume);
            if reserved {
                active.insert(space, volume);
            }
            false
        });
        reserved.then(|| {
            Arc::new(Self {
                st: st.clone(),
                space,
                ran: AtomicBool::new(false),
            })
        })
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.st.pools.passes.active.send_if_modified(|active| {
            active.remove(&self.space);
            *self.ran.get_mut()
        });
    }
}

/// Double the pause for every repetition. Independently of that, spend at
/// most about a fifth of the time listing a tree.
fn backoff(base: Ms, repeated: u8, limit: Ms, listing: Ms) -> Ms {
    (base << repeated.min(16))
        .min(limit.max(base))
        .max(listing.saturating_mul(4).min(LISTING_LIMIT_MS))
}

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

    fn fail(&mut self, failure: Failure, listing: Ms) -> Ms {
        self.reason = Some(failure.reason().into());
        self.quiet = 0;
        let delay = backoff(RETRY_MS, self.failures, RETRY_LIMIT_MS, listing);
        self.failures = self.failures.saturating_add(1);
        delay
    }
}

/// What a pass has to publish: the log head, and the inventory of an
/// encrypted space. Either can move while the lease holds back a wakeup.
fn position(tx: &mut dyn ReadTx, space: &Space) -> Result<(u64, Option<u64>), StoreError> {
    let head = t::space_head::T
        .get(tx, &t::space_head::key(space))?
        .map_or(0, |h| h.seq);
    Ok((head, protected::head(tx, space).ok().flatten()))
}

/// Enough to act on, in a row that stays small on every metadata store.
const ISSUES_SHOWN: usize = 20;
const ISSUE_PATH: usize = 1024;

impl State {
    /// Keep the last complete publication when only some items are done.
    fn settle(
        &mut self,
        tx: &mut (impl WriteTx + ?Sized),
        space: &Space,
        scan: &reconcile::Scan,
    ) -> Result<(), StoreError> {
        self.set_issues(tx, space, &scan.issues)?;
        self.waiting = scan.waiting;
        self.passed |= scan.seq.is_some();
        self.reason = if scan.issues.iter().any(|(_, w)| *w == Failure::Protection) {
            // Every member can keep a copy before the file is replaced.
            Some(Failure::Protection.reason().into())
        } else {
            let any = scan.issues.iter().any(|(_, why)| !why.transient());
            any.then(|| ATTENTION.into())
        };
        if !scan.waiting && scan.issues.is_empty() && scan.seq.is_some() {
            self.published = scan.seq;
        }
        Ok(())
    }

    fn set_issues(
        &mut self,
        tx: &mut (impl WriteTx + ?Sized),
        space: &Space,
        issues: &[(String, Failure)],
    ) -> Result<(), StoreError> {
        if issues.is_empty() {
            if self.attention > 0 {
                tx.delete(Table::Host, &[ISSUES, space].concat())?;
            }
        } else {
            // Items which need a person come before ones that may clear.
            let (now, later): (Vec<_>, Vec<_>) =
                issues.iter().partition(|(_, why)| !why.transient());
            let shown: Vec<_> = now
                .into_iter()
                .chain(later)
                .take(ISSUES_SHOWN)
                .map(|(path, why)| StorageIssue {
                    path: shorten(path),
                    reason: why.detail().into(),
                })
                .collect();
            put(tx, ISSUES, space, &shown)?;
        }
        self.attention = issues.len() as u64;
        Ok(())
    }
}

/// Keep the end of a very long path. That is where the item's name is.
fn shorten(path: &str) -> String {
    if path.len() <= ISSUE_PATH {
        return path.to_owned();
    }
    let mut start = path.len() - ISSUE_PATH;
    while !path.is_char_boundary(start) {
        start += 1;
    }
    format!("…{}", &path[start..])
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
    pub last: Option<(u64, tree::Digest)>,
    position: (u64, Option<u64>),
    listing_ms: Arc<AtomicU64>,
    token: [u8; 16],
}

/// Due spaces from the oldest, with the volume each would occupy.
async fn due(
    st: &AppState,
    now: Ms,
    after: Option<Vec<u8>>,
) -> Result<Vec<(Vec<u8>, Space, Option<Volume>)>, StoreError> {
    let ctx = st.clone();
    run_read(st.meta.clone(), move |tx| {
        let end = queue_key(DUE, now.saturating_add(1), &[]);
        let mut range = KeyRange::between(DUE, &end);
        if let Some(key) = &after {
            range = range.with_start(std::ops::Bound::Excluded(key));
        }
        let mut found = Vec::new();
        for (key, _) in tx.scan(Table::Host, range, PAGE, Dir::Asc)? {
            let space: Space = key
                .get(DUE.len() + 8..)
                .and_then(|s| s.try_into().ok())
                .ok_or_else(|| invalid("invalid publication queue"))?;
            // Only for sharing slots. The claim reports a damaged record.
            let pool = get::<Assignment>(tx, BINDING, &space)
                .ok()
                .flatten()
                .map_or_else(String::new, |a| a.pool);
            // Keep the row in the page for pagination even when only a
            // different replica has the selected source. A database error
            // still goes through the claim's normal retry and reporting.
            let volume = match ctx.pools.imports.lookup(tx, &space) {
                Ok(Err(_)) => None,
                Ok(Ok(source)) => {
                    Some((pool, source.filter(|s| s.mount.is_some()).map(|s| s.root)))
                }
                Err(_) => Some((pool, None)),
            };
            found.push((key, space, volume));
        }
        Ok(found)
    })
    .await
}

// The scheduled timestamp is part of the queue key. Keep it stable
// across transaction retries so Postgres can pre-lock the same keys.
fn acquire(
    tx: &mut dyn WriteTx,
    st: &AppState,
    key: &[u8],
    space: Space,
    now: Ms,
) -> Result<Option<Lease>, StoreError> {
    if tx.get(Table::Host, key)?.is_none() {
        // Claimed, or moved by a commit, since the queue was read.
        return Ok(None);
    }
    let Some(mut state) = get::<State>(tx, STATE, &space)? else {
        tx.delete(Table::Host, key)?;
        return Ok(None);
    };
    if !state.enabled
        || !state
            .due
            .is_some_and(|due| queue_key(DUE, due, &space) == key)
    {
        tx.delete(Table::Host, key)?;
        return Ok(None);
    }
    let (Some(info), Some(place)) = (
        t::space::T
            .get(tx, &t::space::key(&space))?
            .filter(|s| s.status == "active"),
        get::<Assignment>(tx, BINDING, &space)?.filter(|a| a.layout == Layout::Native),
    ) else {
        state.lease = None;
        state.schedule(tx, &space, None)?;
        return Ok(None);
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
        return Ok(None);
    }
    let pinned = adoption::binding(tx, &space)?;
    let import = if let Some(binding) = &pinned {
        // Missing settings affect only this space. A database error must
        // still abort the claim so the worker can retry the transaction.
        let source = st.pools.imports.lookup(tx, &space)?.ok().flatten();
        let Some(source) = source.filter(|s| {
            binding.matches(&space, s) && s.pool == place.pool && state.writer.is_some()
        }) else {
            // This replica cannot claim the work. Leave the shared due
            // time, lease and last result alone for one that can.
            return Ok(None);
        };
        Some(source)
    } else {
        None
    };
    let token = crate::ids::random_bytes().map_err(|_| invalid("lease unavailable"))?;
    // Consume the last complete listing at claim time. Even if this
    // process dies after only one receipt, takeover must reconcile.
    let position = position(tx, &space)?;
    let last = state
        .scanned
        .take()
        .or(state.published)
        .zip(state.listing.take())
        .filter(|(seq, _)| {
            *seq == position.0
                && (state.reason.is_none() || state.attention > 0)
                && state.root.is_some()
        });
    state.lease = Some(token);
    state.schedule(tx, &space, Some(now + LEASE_MS))?;
    Ok(Some(Lease {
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
        last,
        position,
        listing_ms: Arc::default(),
    }))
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

    fn stopping(&self) -> bool {
        self.st.coordination.stopping()
    }

    /// Measure a listing of the tree, successful or not.
    pub async fn listing<T>(&self, scan: impl Future<Output = T>) -> T {
        let start = std::time::Instant::now();
        let result = scan.await;
        let ms = start.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
        self.listing_ms.store(ms, Ordering::Relaxed);
        result
    }

    /// Checked before each external or signed change. Shutdown ends a pass
    /// here, between a completed change and the next one.
    pub async fn fence(&self) -> Checked<()> {
        self.prepare(|_| Ok(())).await
    }

    /// A native import uses a series of ordinary reservations. Refuse a
    /// file that cannot fit before any of its chunks become chargeable.
    /// The real reservations still enforce all limits if another client
    /// writes or the quota changes while we read the file.
    pub(super) async fn check_import(&self, bytes: u64) -> Checked<()> {
        if bytes > self.import_room().await? {
            return Err(Failure::Quota);
        }
        Ok(())
    }

    pub(super) async fn import_room(&self) -> Checked<u64> {
        #[cfg(feature = "testing")]
        self.st.pools.import_checks.fetch_add(1, Ordering::Relaxed);
        let lease = self.clone();
        self.prepare(move |tx| {
            let writer = lease.writer.ok_or(Failure::Identity)?.0;
            let limit = t::member::T
                .get(tx, &t::member::key(&lease.space, &writer))?
                .ok_or(Failure::Lease)?
                .writer_limit;
            crate::domain::quota::Upload {
                owner: lease.owner,
                ns: &lease.ns,
                space: lease.space,
                writer,
                limit,
            }
            .check(&lease.st, tx, 0, lease.st.now_ms())
            .map(|capacity| capacity.remaining)
            .or_else(|e| match e.code() {
                fsync_proto::ErrorCode::QuotaExceeded => Ok(0),
                _ => Err(Failure::Database),
            })
        })
        .await
    }

    /// Record the intended external write in the existing lease check.
    pub(super) async fn prepare<T: Send + 'static>(
        &self,
        f: impl FnMut(&mut dyn WriteTx) -> Checked<T> + Send + 'static,
    ) -> Checked<T> {
        if self.stopping() {
            return Err(Failure::Lease);
        }
        self.renew(f).await
    }

    async fn renew<T: Send + 'static>(
        &self,
        mut f: impl FnMut(&mut dyn WriteTx) -> Checked<T> + Send + 'static,
    ) -> Checked<T> {
        let lease = self.clone();
        let now = lease.st.now_ms();
        run_write(self.st.meta.clone(), move |tx| {
            let mut state = lease
                .current(tx, lease.st.now_ms())?
                .ok_or(Failure::Lease)?;
            if state.due.is_some_and(|time| time <= now + LEASE_MS / 2) {
                state.schedule(tx, &lease.space, Some(now + LEASE_MS))?;
            }
            f(tx)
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

    /// Record the outcome and choose the next check. `true` if it is due now.
    fn settle(
        &self,
        tx: &mut dyn WriteTx,
        outcome: &Checked<reconcile::Scan>,
    ) -> Result<bool, StoreError> {
        let now = self.st.now_ms();
        let Some(mut state) = self.current(tx, now)? else {
            return Ok(false);
        };
        state.lease = None;
        let position = position(tx, &self.space)?;
        let listing = Ms::try_from(self.listing_ms.load(Ordering::Relaxed)).unwrap_or(Ms::MAX);
        let delay = match outcome {
            Ok(scan) => {
                let (seq, found) = (scan.seq, scan.listing);
                let encrypted = self.writer.is_none();
                let unchanged = if encrypted {
                    seq.is_none()
                        || (seq == state.published && !scan.waiting && scan.issues.is_empty())
                } else {
                    self.last.is_some() && self.last == seq.zip(found)
                };
                state.quiet = if unchanged {
                    state.quiet.saturating_add(1)
                } else {
                    0
                };
                // Repeat expensive attempts as rarely as a failed pass. Any
                // commit starts over, and wakes the space right away.
                let stuck =
                    seq == Some(self.position.0) && scan.issues.iter().any(|(_, why)| why.costly());
                let failures = std::mem::take(&mut state.failures);
                state.listing = found;
                state.checked_ms = Some(now.max(0) as u64);
                state.scanned = seq;
                if !scan.unchanged {
                    state.settle(tx, &self.space, scan)?;
                }
                if seq.is_some_and(|published| published != position.0)
                    || (encrypted && position.1.is_some() && position.1 != seq)
                {
                    // A commit raced the scan. The kick can be consumed in
                    // this very millisecond, before a future due key exists.
                    0
                } else if stuck {
                    state.failures = failures.saturating_add(1);
                    backoff(RETRY_MS, failures, RETRY_LIMIT_MS, listing)
                } else {
                    let base = if state.attention > 0 {
                        RETRY_MS
                    } else {
                        SCAN_MS
                    };
                    backoff(base, state.quiet, self.st.pools.passes.idle_ms, listing)
                }
            }
            // Not a storage problem. The next process starts right away.
            Err(_) if self.stopping() => 0,
            Err(failure) => {
                state.set_issues(tx, &self.space, &[])?;
                state.waiting = false;
                let delay = state.fail(*failure, listing);
                if position == self.position {
                    delay
                } else {
                    // The lease absorbed a wakeup that may resolve this.
                    state.failures = 0;
                    SCAN_MS
                }
            }
        };
        state.schedule(tx, &self.space, Some(now + delay))?;
        Ok(delay == 0)
    }

    async fn finish(&self, outcome: Checked<reconcile::Scan>) -> ApiResult<()> {
        let outcome = Arc::new(outcome);
        let mut attempt = 0;
        let immediate = loop {
            let lease = self.clone();
            let outcome = outcome.clone();
            match run_write(self.st.meta.clone(), move |tx| lease.settle(tx, &outcome)).await {
                Ok(immediate) => break immediate,
                // Otherwise the space waits until this lease expires.
                Err(_) if attempt < 3 && !self.stopping() => {
                    attempt += 1;
                    tokio::time::sleep(Duration::from_secs(attempt)).await;
                }
                Err(e) => return Err(e.into()),
            }
        };
        if immediate {
            self.st.kicks.kick(crate::Worker::NativeFiles);
        }
        Ok(())
    }
}

/// The portable client is local to this blocking thread. Never hold a
/// transaction while scanning a mount or reading file bodies. Renewal on
/// the async runtime also covers long listings before the first file.
async fn process(lease: Lease, slot: Arc<Slot>) -> ApiResult<()> {
    let worker = lease.clone();
    let held = slot.clone();
    let mut work = tokio::task::spawn_blocking(move || {
        // A runtime cannot stop this thread. Count it until it returns.
        let _held = held;
        #[cfg(all(test, target_os = "linux"))]
        worker.st.pools.passes.hang(&worker.space);
        if worker.stopping() {
            return Err(Failure::Lease);
        }
        let task = tokio::task::LocalSet::new();
        tokio::runtime::Handle::current().block_on(task.run_until(reconcile::publish(&worker)))
    });
    let mut interval = LEASE_MS as u64 / 3;
    let outcome = loop {
        tokio::select! {
            finished = &mut work => break finished.unwrap_or(Err(Failure::Unavailable)),
            _ = tokio::time::sleep(Duration::from_millis(interval)) => {
                interval = match lease.renew(|_| Ok(())).await {
                    Ok(()) => LEASE_MS as u64 / 3,
                    Err(e @ Failure::Lease) => {
                        // The blocking code checks the same token before each
                        // mutation. Wait for its handles to close before returning.
                        let _ = work.await;
                        break Err(e);
                    }
                    // The database may recover before the lease expires.
                    Err(_) => 5_000,
                };
            }
        }
    };
    let result = lease.finish(outcome).await;
    slot.ran.store(true, Ordering::Relaxed);
    result
}

type Pass = JoinHandle<ApiResult<()>>;

/// Claim and run in a task of its own. A claim that commits while the
/// calling loop is being stopped still has someone to release it.
async fn start(st: &AppState, key: Vec<u8>, slot: Arc<Slot>, now: Ms) -> ApiResult<Option<Pass>> {
    let ctx = st.clone();
    tokio::spawn(crate::store::maintenance(async move {
        let space = slot.space;
        let st = ctx.clone();
        let lease = run_write(ctx.meta.clone(), move |tx| {
            acquire(tx, &st, &key, space, now)
        })
        .await?;
        Ok(lease.map(|lease| tokio::spawn(crate::store::maintenance(process(lease, slot)))))
    }))
    .await
    .unwrap_or_else(|_| Err(ApiError::unavailable()))
}

/// Start due passes in order while they fit, up to `limit`. Skip a busy
/// volume without hiding other spaces behind it in the queue.
async fn fill(st: &AppState, limit: usize, started: &mut Vec<Pass>) -> ApiResult<()> {
    let now = st.now_ms();
    let mut after = None;
    let mut failure = None;
    loop {
        let page = due(st, now, after.take()).await?;
        let more = page.len() == PAGE;
        for (key, space, volume) in page {
            if started.len() >= limit
                || st.coordination.stopping()
                || full(&st.pools.passes.active.borrow())
            {
                return failure.map_or(Ok(()), Err);
            }
            after = Some(key.clone());
            let Some(volume) = volume else { continue };
            let Some(slot) = Slot::reserve(st, space, volume) else {
                continue;
            };
            match start(st, key, slot, now).await {
                Ok(pass) => started.extend(pass),
                // One damaged record must not hold up the rest of the queue.
                Err(e) => {
                    tracing::warn!(space = %SpaceId(space), "could not schedule native files: {e}");
                    failure.get_or_insert(e);
                }
            }
        }
        if !more {
            return failure.map_or(Ok(()), Err);
        }
    }
}

/// Keep every free slot busy. The queue is durable, so a wakeup that finds
/// no room is picked up when a pass ends.
pub(crate) async fn serve(st: AppState) {
    if !st.pools.enabled() {
        return;
    }
    let worker = crate::Worker::NativeFiles;
    let mut freed = st.pools.passes.active.subscribe();
    let cleanup = cleanup::periodic(&st);
    tokio::pin!(cleanup);
    let mut tick = tokio::time::interval(worker.interval());
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            biased;
            () = st.coordination.draining() => return,
            () = &mut cleanup => return,
            _ = tick.tick() => {}
            () = st.kicks.wait(worker) => {}
            _ = freed.changed() => {}
        }
        freed.mark_unchanged();
        // Passes report their own errors.
        if let Err(e) = crate::store::maintenance(fill(&st, STUCK, &mut Vec::new())).await {
            tracing::warn!(worker = worker.name(), "worker failed: {e}");
        }
    }
}

/// No thread of this process still works on native files.
pub(crate) fn idle(st: &AppState) -> bool {
    st.pools.passes.active.borrow().is_empty()
}

/// Run what is due to completion. Bound the work of one maintenance turn.
pub(crate) async fn run(st: &AppState) -> ApiResult<u64> {
    use futures_util::{StreamExt, stream::FuturesUnordered};
    if !st.pools.enabled() {
        return Ok(0);
    }
    const LIMIT: usize = 16;
    let mut pending = FuturesUnordered::new();
    let mut scheduled = 0;
    let mut stopped = false;
    let mut error = None;
    loop {
        if scheduled < LIMIT && !stopped {
            let mut started = Vec::new();
            if let Err(e) = fill(st, LIMIT - scheduled, &mut started).await {
                stopped = true;
                error.get_or_insert(e);
            }
            scheduled += started.len();
            pending.extend(started);
        }
        match pending.next().await {
            None => break,
            Some(result) => {
                if let Err(e) = result.unwrap_or_else(|_| Err(ApiError::unavailable())) {
                    error.get_or_insert(e);
                }
            }
        }
    }
    if scheduled == LIMIT {
        st.kicks.kick(crate::Worker::NativeFiles);
    }
    error.map_or(Ok(scheduled as u64), Err)
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
