//! Recurring per-space maintenance on top of the due index.
//!
//! [`super::schedule`] derives a deadline from one row. Retention and
//! truncation depend on many rows, so each space instead has at most one
//! *slot* per [`Queue`] recording when its next evaluation is useful. A
//! space without a slot costs nothing. Three records exist in `due`:
//!
//! - `[queue, at, row]`: the time-ordered index. A hint like every other
//!   deadline, only valid while the slot names the same time.
//! - `[0, queue, row]`: the slot itself, read and moved transactionally.
//! - `[0, queue]`: the [`Sweep`] which finds work predating the queue.
//!
//! Writers call [`touch`] in the transaction that creates work. It is one
//! point read while a space is already due, so repeated commits do not
//! rewrite the index. A worker settles the slot in a transaction which
//! proves that nothing changed since its evaluation. Failures move the slot
//! back, which keeps one bad space from holding up those behind it.
use super::{Due, Pass, key};
use crate::store::{
    Dir, KeyRange, KeyReader, MetaStore, ReadTx, StoreError, Table, WriteTx, run_read, run_write,
};
use crate::{ApiError, DAY, Ms};
use futures_util::{StreamExt, stream};
use std::future::Future;
use std::ops::Bound;
use std::sync::Arc;

/// Evaluations in flight at once. Leaves most of a small database pool to
/// requests while hiding the round trips to a remote server.
const PARALLEL: usize = 4;
/// This many failures in a row look like an outage, not a few bad spaces.
const OUTAGE: u32 = 32;
/// Individual failures reported per run.
const LOGGED: u64 = 8;
const RETRY_MIN: Ms = 60_000;
const RETRY_MAX: Ms = DAY / 4;

/// Rows per sweep page, and the bytes decoded at once.
const SWEEP: usize = 2_048;
const SWEEP_BYTES: usize = 16 << 20;
/// Slots created per transaction. Each touches up to three keys.
const GROUP: usize = 8;
/// Candidate spaces checked per snapshot.
const PROBE: usize = 64;
/// Repeat a finished sweep this often. Only reads for idle spaces. Repairs
/// anything written by an older server during a rolling upgrade.
const AUDIT: Ms = 7 * DAY;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Queue {
    Retention,
    Truncation,
    /// Accounts whose plan changed. Rows are account ids, not spaces.
    Owner,
}

impl Queue {
    /// Index entries are tagged with a table that has no deadline itself.
    const fn table(self) -> Table {
        match self {
            Queue::Retention => Table::RetentionCursor,
            Queue::Truncation => Table::Checkpoint,
            Queue::Owner => Table::SpaceByOwner,
        }
    }

    fn slot_key(self, row: &[u8]) -> Vec<u8> {
        [&[0, self.table().id()], row].concat()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slot {
    pub at: Ms,
    /// Consecutive failures, reset by a successful evaluation.
    attempts: u32,
    /// Distinguishes repeated changes in the same millisecond.
    rev: u32,
}

impl Slot {
    fn encode(self) -> Vec<u8> {
        crate::store::K::new()
            .ms(self.at)
            .u32(self.attempts)
            .u32(self.rev)
            .into_vec()
    }

    /// The slot is derived data. Treat a damaged one as missing instead of
    /// failing the commit that touches it.
    fn decode(bytes: &[u8]) -> Option<Slot> {
        let mut r = KeyReader::new(Table::Due, bytes);
        let slot = Slot {
            at: r.ms().ok()?,
            attempts: r.u32().ok()?,
            rev: r.u32().ok()?,
        };
        r.finish().ok()?;
        Some(slot)
    }
}

pub fn slot(
    tx: &mut (impl ReadTx + ?Sized),
    queue: Queue,
    row: &[u8],
) -> Result<Option<Slot>, StoreError> {
    Ok(tx
        .get(Table::Due, &queue.slot_key(row))?
        .and_then(|b| Slot::decode(&b)))
}

fn place(
    tx: &mut (impl WriteTx + ?Sized),
    queue: Queue,
    row: &[u8],
    old: Option<Slot>,
    new: Option<Slot>,
) -> Result<(), StoreError> {
    if old == new {
        return Ok(());
    }
    let at = new.map(|s| s.at);
    if let Some(old) = old
        && Some(old.at) != at
    {
        tx.delete(Table::Due, &key(queue.table(), row, old.at))?;
    }
    match new {
        Some(new) => {
            if old.map(|s| s.at) != at {
                tx.put(Table::Due, &key(queue.table(), row, new.at), &[])?;
            }
            tx.put(Table::Due, &queue.slot_key(row), &new.encode())
        }
        None => tx.delete(Table::Due, &queue.slot_key(row)),
    }
}

/// Make `row` due at `now` unless it already is.
pub fn touch(
    tx: &mut (impl WriteTx + ?Sized),
    queue: Queue,
    row: &[u8],
    now: Ms,
) -> Result<(), StoreError> {
    let old = slot(tx, queue, row)?;
    if old.is_some_and(|s| s.at <= now) {
        return Ok(());
    }
    let new = Slot {
        at: now,
        ..old.unwrap_or(Slot {
            at: now,
            attempts: 0,
            rev: 0,
        })
    };
    place(tx, queue, row, old, Some(new))
}

/// Like [`touch`], but only for a row already waiting for something.
pub fn hasten(
    tx: &mut (impl WriteTx + ?Sized),
    queue: Queue,
    row: &[u8],
    now: Ms,
) -> Result<(), StoreError> {
    match slot(tx, queue, row)? {
        Some(s) if s.at > now => touch(tx, queue, row, now),
        _ => Ok(()),
    }
}

/// Like [`touch`], and invalidate an evaluation already in progress.
pub fn restart(
    tx: &mut (impl WriteTx + ?Sized),
    queue: Queue,
    row: &[u8],
    now: Ms,
) -> Result<(), StoreError> {
    let old = slot(tx, queue, row)?;
    let new = Slot {
        at: old.map_or(now, |s| s.at.min(now)),
        attempts: old.map_or(0, |s| s.attempts),
        rev: old.map_or(0, |s| s.rev.wrapping_add(1)),
    };
    place(tx, queue, row, old, Some(new))
}

/// Finish an evaluation. The caller read every input in this transaction or
/// verified that it is unchanged.
pub fn settle(
    tx: &mut (impl WriteTx + ?Sized),
    queue: Queue,
    row: &[u8],
    next: Option<Ms>,
) -> Result<(), StoreError> {
    let old = slot(tx, queue, row)?;
    let new = next.map(|at| Slot {
        at,
        attempts: 0,
        rev: old.map_or(0, |s| s.rev),
    });
    place(tx, queue, row, old, new)
}

fn backoff(attempts: u32) -> Ms {
    let doublings = attempts.saturating_sub(1).min(16);
    (RETRY_MIN << doublings).min(RETRY_MAX)
}

/// One index entry with the slot confirming it.
#[derive(Clone, Debug)]
pub struct Task {
    pub queue: Queue,
    pub row: Vec<u8>,
    pub slot: Slot,
}

impl Task {
    /// Whether this evaluation still owns the slot.
    pub fn current(&self, tx: &mut (impl ReadTx + ?Sized)) -> Result<bool, StoreError> {
        Ok(slot(tx, self.queue, &self.row)? == Some(self.slot))
    }

    async fn defer(self, db: &Arc<dyn MetaStore>, now: Ms) -> Result<(), StoreError> {
        run_write(db.clone(), move |tx| {
            if !self.current(tx)? {
                return Ok(());
            }
            let attempts = self.slot.attempts.saturating_add(1);
            let later = Slot {
                at: now.saturating_add(backoff(attempts)),
                attempts,
                ..self.slot
            };
            place(tx, self.queue, &self.row, Some(self.slot), Some(later))
        })
        .await
    }
}

/// Evaluate everything due by `cutoff` in time order, one page at a time.
/// Always moves forward in the index. A space that is due again right away
/// waits for the next run once the clock has passed `cutoff`, so constant
/// writes cannot keep a run from ending. Returns how many evaluations
/// failed, including unreadable keys retained for repair. An error means
/// the run stopped early.
pub async fn drain<F>(
    db: &Arc<dyn MetaStore>,
    queue: Queue,
    cutoff: Ms,
    clock: impl Fn() -> Ms,
    work: impl Fn(Task) -> F,
) -> Result<u64, ApiError>
where
    F: Future<Output = Result<(), ApiError>>,
{
    let mut pass = Pass::due(queue.table(), cutoff);
    let (mut failed, mut streak) = (0u64, 0u32);
    while !pass.finished {
        let mut page = Vec::new();
        for k in pass.next(db).await? {
            match Due::decode(k) {
                Ok(entry) => page.push(entry),
                Err(error) => {
                    // Keep unreadable keys for repair, never drop the rest
                    // of the page or prevent later spaces being evaluated.
                    failed += 1;
                    if failed <= LOGGED {
                        tracing::warn!(?queue, %error, "unreadable maintenance key");
                    }
                }
            }
        }
        if page.is_empty() {
            continue;
        }
        // Confirm the whole page in one snapshot. Entries left by a race or
        // a damaged slot are removed together and cost no evaluation.
        let (tasks, stale) = run_read(db.clone(), move |tx| {
            tx.prefetch(&mut page.iter().map(|e| (Table::Due, queue.slot_key(&e.row))))?;
            let (mut tasks, mut stale) = (Vec::new(), Vec::new());
            for e in &page {
                match slot(tx, queue, &e.row)? {
                    Some(slot) if slot.at == e.deadline => tasks.push(Task {
                        queue,
                        row: e.row.clone(),
                        slot,
                    }),
                    _ => stale.push((e.index.clone(), e.row.clone(), e.deadline)),
                }
            }
            Ok::<_, StoreError>((tasks, stale))
        })
        .await?;
        for group in stale.chunks(GROUP) {
            let group = group.to_vec();
            run_write(db.clone(), move |tx| {
                for (index, row, deadline) in &group {
                    if slot(tx, queue, row)?.is_none_or(|s| s.at != *deadline) {
                        tx.delete(Table::Due, index)?;
                    }
                }
                Ok::<_, StoreError>(())
            })
            .await?;
        }
        let mut results = stream::iter(tasks)
            .map(|task| {
                let result = work(task.clone());
                let clock = &clock;
                async move {
                    let Err(e) = result.await else {
                        return Ok(None);
                    };
                    let row = hex::encode(&task.row);
                    match task.defer(db, clock()).await {
                        // Another process owns it now, or will retry it.
                        Ok(()) | Err(StoreError::Conflict) => Ok(Some((row, e))),
                        Err(e) => Err(ApiError::from(e)),
                    }
                }
            })
            .buffer_unordered(PARALLEL);
        while let Some(result) = results.next().await {
            let Some((row, e)) = result? else {
                streak = 0;
                continue;
            };
            failed += 1;
            streak += 1;
            if failed <= LOGGED {
                tracing::warn!(?queue, row, "maintenance deferred: {e}");
            }
            if streak >= OUTAGE {
                tracing::warn!(
                    ?queue,
                    failed,
                    "maintenance stopped after repeated failures"
                );
                return Err(ApiError::unavailable());
            }
        }
    }
    Ok(failed)
}

/// Compare candidate spaces with their slots and make those due whose slot is
/// missing or too late. `next` computes when a space needs its evaluation,
/// from a snapshot. Correctly scheduled and idle spaces are only read.
///
/// The slot is always set to `now`, not to the computed time. An event since
/// the snapshot may have found no slot to move, so evaluate again in full.
pub async fn reconcile<N>(
    db: &Arc<dyn MetaStore>,
    queue: Queue,
    spaces: Vec<[u8; 16]>,
    now: Ms,
    next: N,
) -> Result<(), StoreError>
where
    N: Fn(&mut dyn ReadTx, &[u8; 16]) -> Result<Option<Ms>, StoreError> + Clone + Send + 'static,
{
    let groups = spaces.chunks(PROBE).map(<[_]>::to_vec).collect::<Vec<_>>();
    let mut results = stream::iter(groups)
        .map(|group| {
            let next = next.clone();
            async move {
                let late = run_read(db.clone(), move |tx| {
                    tx.prefetch(&mut group.iter().flat_map(|s| {
                        [
                            (Table::Due, queue.slot_key(s)),
                            (Table::Space, s.to_vec()),
                            (Table::SpaceHead, s.to_vec()),
                        ]
                    }))?;
                    let mut late = Vec::new();
                    for s in &group {
                        let at = slot(tx, queue, s)?.map(|slot| slot.at);
                        if at.is_some_and(|at| at <= now) {
                            continue;
                        }
                        let wanted = match next(tx, s) {
                            // Let the evaluation fail and be deferred alone.
                            Err(StoreError::Corrupt { .. }) => Some(now),
                            result => result?,
                        };
                        if wanted.is_some_and(|w| at.is_none_or(|at| w < at)) {
                            late.push(*s);
                        }
                    }
                    Ok::<_, StoreError>(late)
                })
                .await?;
                for part in late.chunks(GROUP) {
                    let part = part.to_vec();
                    run_write(db.clone(), move |tx| {
                        tx.prefetch_for_update(
                            &mut part.iter().map(|s| (Table::Due, queue.slot_key(s))),
                        )?;
                        for s in &part {
                            touch(tx, queue, s, now)?;
                        }
                        Ok::<_, StoreError>(())
                    })
                    .await?;
                }
                Ok(())
            }
        })
        .buffer_unordered(PARALLEL);
    while let Some(result) = results.next().await {
        result?;
    }
    Ok(())
}

/// Durable progress of a scan over all rows of a table.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Sweep {
    /// What the sweep looked for. A different tag starts over.
    tag: [u8; 16],
    finished: Option<Ms>,
    after: Vec<u8>,
}

impl Sweep {
    fn encode(&self) -> Vec<u8> {
        crate::store::K::new()
            .id(&self.tag)
            .id(&[u8::from(self.finished.is_some())])
            .ms(self.finished.unwrap_or(0))
            .id(&self.after)
            .into_vec()
    }

    fn decode(bytes: &[u8]) -> Option<Sweep> {
        let mut r = KeyReader::new(Table::Due, bytes);
        let tag = r.id::<16>().ok()?;
        let [done] = r.id::<1>().ok()?;
        let at = r.ms().ok()?;
        Some(Sweep {
            tag,
            finished: (done == 1).then_some(at),
            after: r.rest().to_vec(),
        })
    }
}

/// Find work which predates its queue: an older store, or every space after
/// `tag` changes. Scans `source`, whose keys start with a space id, and
/// passes the space of each row matching `hit` to [`reconcile`]. The rest of
/// that space is skipped. An interrupted sweep resumes from its last page.
/// Returns true if this call covered the entire table from the start.
pub async fn sweep<N>(
    db: &Arc<dyn MetaStore>,
    queue: Queue,
    source: Table,
    tag: [u8; 16],
    now: Ms,
    hit: fn(&[u8]) -> bool,
    next: N,
) -> Result<bool, StoreError>
where
    N: Fn(&mut dyn ReadTx, &[u8; 16]) -> Result<Option<Ms>, StoreError> + Clone + Send + 'static,
{
    let marker = [0, queue.table().id()];
    let mut whole = false;
    loop {
        let seen = run_read(db.clone(), move |tx| tx.get(Table::Due, &marker)).await?;
        let progress = seen
            .as_deref()
            .and_then(Sweep::decode)
            .filter(|s| s.tag == tag);
        let start = match progress {
            Some(Sweep {
                finished: Some(at), ..
            }) if now.saturating_sub(at).saturating_abs() < AUDIT => return Ok(whole),
            Some(Sweep {
                finished: None,
                after,
                ..
            }) if !after.is_empty() => after,
            _ => {
                whole = true;
                Vec::new()
            }
        };
        let (spaces, after) = run_read(db.clone(), move |tx| {
            let range = KeyRange::new(Bound::Excluded(&start), Bound::Unbounded);
            let rows = tx.scan_capped(source, range, SWEEP, Dir::Asc, SWEEP_BYTES)?;
            let mut spaces: Vec<[u8; 16]> = Vec::new();
            for (k, v) in &rows {
                if let Some(space) = k.first_chunk::<16>()
                    && spaces.last() != Some(space)
                    && hit(v)
                {
                    spaces.push(*space);
                }
            }
            let after = rows.last().map(|(k, _)| match spaces.last() {
                // Longer than any key of this space.
                Some(s) if k.starts_with(s) => [s.as_slice(), &[0xff; 64]].concat(),
                _ => k.clone(),
            });
            Ok::<_, StoreError>((spaces, after))
        })
        .await?;
        reconcile(db, queue, spaces, now, next.clone()).await?;
        let progress = Sweep {
            tag,
            finished: after.is_none().then_some(now),
            after: after.unwrap_or_default(),
        }
        .encode();
        // Only extend the progress this page was read from. A second worker
        // may have advanced or restarted the sweep in the meantime.
        let advanced = run_write(db.clone(), move |tx| {
            if tx.get(Table::Due, &marker)? != seen {
                return Ok::<_, StoreError>(false);
            }
            tx.put(Table::Due, &marker, &progress)?;
            Ok(true)
        })
        .await?;
        whole &= advanced;
    }
}

#[cfg(test)]
mod tests;
