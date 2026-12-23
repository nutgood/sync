//! A transactional outbox for durable effects. PostgreSQL serializes the
//! commits of notifying transactions, including their synchronous standby
//! waits. Only ephemeral LIVE uses NOTIFY. A dedicated reader follows
//! changes in visibility, not the largest sequence number it happened to see.
//! The authoritative log is still the source of truth after a reconnect.

use std::io;
use std::time::Duration;

use futures_util::TryStreamExt;
use tokio::sync::mpsc;
use tokio::time::{Instant, interval, sleep, timeout};
use tokio_postgres::{Client, Statement};

use super::{TIMEOUT, disconnected};
use crate::hub::SpaceEvent;
use crate::{AppState, Effect, StoreError, WriteTx};

// Upgrade readers on every replica before enabling a new wire format
// in writers. On any unknown value close sockets and resynchronize.
const FORMAT: u8 = 1;
const MAX_INLINE: usize = 4096;
const MAX_LAG: Duration = Duration::from_secs(20);
// Longer than the maximum gap between two complete reads. The janitor
// must have *seen* a commit for at least this long before deleting it.
const GRACE: Duration = Duration::from_secs(45);

/// Keep small pushes inline. Replicas without subscribers never need to
/// fetch the (potentially many MiB) contents of a large log or key change.
fn compact(effect: &mut Effect, budget: &mut usize) {
    let Effect::Space(_, event) = effect else {
        return;
    };
    match event {
        SpaceEvent::Batches { records } if !records.is_empty() => {
            let bytes = records.iter().map(|r| r.2.len() + 80).sum::<usize>();
            if bytes > *budget {
                *event = SpaceEvent::LogAdvanced {
                    seq: records[records.len() - 1].0,
                };
            } else {
                *budget -= bytes;
            }
        }
        SpaceEvent::Keyring { first_n, entries } if !entries.is_empty() => {
            let bytes = entries.iter().map(|e| e.len() + 8).sum::<usize>();
            if bytes > *budget {
                *event = SpaceEvent::KeyringRange {
                    first_n: *first_n,
                    last_n: *first_n + (entries.len() as u32 - 1),
                };
            } else {
                *budget -= bytes;
            }
        }
        _ => {}
    }
}

/// Mail stays local and is never serialized, even for a mixed transaction.
/// Split large administrative operations into bounded batches. All rows
/// become visible in one snapshot or none do.
pub(crate) fn enqueue(tx: &mut dyn WriteTx, effects: &mut Vec<Effect>) -> Result<bool, StoreError> {
    let mut budget = MAX_INLINE;
    let shared: Vec<_> = effects
        .iter_mut()
        .filter(|e| !matches!(e, Effect::Mail(_)))
        .map(|e| {
            compact(e, &mut budget);
            &*e
        })
        .collect();
    if shared.is_empty() {
        return Ok(false);
    }
    let mut parts = Vec::new();
    for batch in shared.chunks(64) {
        let mut buf = vec![FORMAT];
        ciborium::into_writer(batch, &mut buf)
            .map_err(|_| StoreError::Backend("cannot encode cluster event".into()))?;
        parts.push(buf);
    }
    tx.broadcast(crate::store::Signal::Ordered(&parts))?;
    effects.retain(|e| matches!(e, Effect::Mail(_)));
    Ok(true)
}

pub(super) struct Ticket {
    pub payload: String,
    pub sender: i32,
    pub received: Instant,
}

// Only top-level transaction IDs are recorded. Relative to a previous
// snapshot a newly visible transaction either had no ID yet (>= xmax)
// or was in progress (xip). The sets are disjoint and indexable. A long
// open writer neither blocks later changes nor gets skipped at commit.
// Read the new snapshot and all effects under one statement snapshot.
// IDs order changes to the same head, assigned while still holding its
// row lock, and order the parts of a transaction. Independent commits can
// become visible in either order. No high-water ID cursor is involved.
const POLL: &str = "
    SELECT 0::bigint AS id, pg_current_snapshot()::text, NULL::bytea,
           (extract(epoch FROM statement_timestamp()) * 1000)::bigint
    UNION ALL
    SELECT id, NULL, payload, NULL FROM fsync_relay
        WHERE xid >= pg_snapshot_xmax($1::text::pg_snapshot)
    UNION ALL
    SELECT id, NULL, payload, NULL FROM fsync_relay
        WHERE xid = ANY(ARRAY(SELECT pg_snapshot_xip($1::text::pg_snapshot)))
    ORDER BY id";

fn decode(payload: &[u8]) -> io::Result<Vec<Effect>> {
    let Some((&FORMAT, body)) = payload.split_first() else {
        return Err(io::Error::other("incompatible cluster event version"));
    };
    ciborium::from_reader(body).map_err(|_| io::Error::other("invalid cluster event"))
}

struct Cursor {
    snapshot: String,
    at_ms: i64,
}

fn check_lag(previous_ms: i64, now_ms: i64) -> io::Result<()> {
    // An OS monotonic clock may stop advancing while a host is asleep.
    // Never deliver a partially retained backlog to existing sockets.
    if now_ms.abs_diff(previous_ms) > MAX_LAG.as_millis() as u64 {
        return Err(io::Error::other("stale cluster cursor"));
    }
    Ok(())
}

async fn poll(
    state: &AppState,
    client: &Client,
    query: &Statement,
    previous: &Cursor,
) -> io::Result<Cursor> {
    let rows = client
        .query_raw(query, [&previous.snapshot])
        .await
        .map_err(disconnected)?;
    tokio::pin!(rows);
    let header = rows
        .try_next()
        .await
        .map_err(disconnected)?
        .ok_or_else(|| disconnected(()))?;
    let snapshot = header.try_get(1).map_err(disconnected)?;
    let at_ms = header.try_get(3).map_err(disconnected)?;
    check_lag(previous.at_ms, at_ms)?;
    let mut count = 0u64;
    while let Some(row) = rows.try_next().await.map_err(disconnected)? {
        let payload: &[u8] = row.try_get(2).map_err(disconnected)?;
        state.apply_effects(decode(payload)?).await;
        count += 1;
    }
    use std::sync::atomic::Ordering::Relaxed;
    let c = &state.coordination;
    c.relay_polls.fetch_add(1, Relaxed);
    c.relay_records.fetch_add(count, Relaxed);
    c.relay_gap_ms
        .store(previous.at_ms.abs_diff(at_ms), Relaxed);
    Ok(Cursor { snapshot, at_ms })
}

async fn receive(
    state: &AppState,
    client: &Client,
    query: Statement,
    mut previous: Cursor,
    mut rx: mpsc::Receiver<Ticket>,
) -> io::Result<()> {
    let mut live = super::live::Buffer::default();
    let mut waiting = Vec::with_capacity(256);
    let mut last = Instant::now();
    loop {
        // Coalesce local wakeups and short bursts of presence. Remote
        // writers need no signalling. Also serve HTTP long polls promptly.
        let delay = if state.hub.connection_count() > 0 {
            25
        } else {
            100
        };
        tokio::select! {
            _ = sleep(Duration::from_millis(delay)) => {},
            _ = state.coordination.wake.notified() => {},
            Some(first) = rx.recv() => waiting.push(first),
        }
        if last.elapsed() < Duration::from_millis(2) {
            tokio::time::sleep_until(last + Duration::from_millis(2)).await;
        }
        while waiting.len() < 256 {
            let Ok(ticket) = rx.try_recv() else { break };
            waiting.push(ticket);
        }
        let now = Instant::now();
        if now.duration_since(last) > MAX_LAG {
            return Err(io::Error::other("stale cluster cursor"));
        }
        previous = timeout(TIMEOUT, poll(state, client, &query, &previous))
            .await
            .map_err(disconnected)??;
        last = now;
        // All durable changes committed before these notifications (including
        // removals) have been processed. Later frames wait for the next poll.
        for t in waiting.drain(..) {
            if t.received.elapsed() <= Duration::from_secs(2) {
                live.receive(state, t.sender, &t.payload);
            }
        }
    }
}

/// Establish a cursor before the first heartbeat can admit traffic. The
/// connection and driver have the same cancellation lifetime as the lease.
pub(super) async fn relay(
    state: &AppState,
    rx: mpsc::Receiver<Ticket>,
    token: i64,
    heartbeat: impl Future<Output = io::Result<()>>,
) -> io::Result<()> {
    let (mut options, tls) = state
        .meta
        .postgres()
        .ok_or_else(|| disconnected(()))?
        .target();
    options.application_name("fsync-events");
    let (client, driver) = timeout(TIMEOUT, options.connect(tls))
        .await
        .map_err(disconnected)?
        .map_err(disconnected)?;
    let work = async {
        super::compatible(&client).await?;
        let (query, row) = timeout(TIMEOUT, async {
            tokio::try_join!(client.prepare(POLL), async {
                client
                    .query_one(
                        "SELECT pg_current_snapshot()::text,
                        (extract(epoch FROM statement_timestamp()) * 1000)::bigint,
                        NOT pg_try_advisory_xact_lock_shared($1::bigint)",
                        &[&token],
                    )
                    .await
            })
        })
        .await
        .map_err(disconnected)?
        .map_err(disconnected)?;
        if !row.try_get::<_, bool>(2).map_err(disconnected)? {
            return Err(disconnected(()));
        }
        let initial = Cursor {
            snapshot: row.try_get(0).map_err(disconnected)?,
            at_ms: row.try_get(1).map_err(disconnected)?,
        };
        tokio::select! {
            result = heartbeat => result,
            result = receive(state, &client, query, initial, rx) => result,
            result = expire(state) => result,
        }
    };
    tokio::select! {
        _ = driver => Err(disconnected(())),
        result = work => result,
    }
}

/// Deletion never shares a connection with admission or event delivery.
/// On failure the next sweep retries and the log remains available.
async fn expire(state: &AppState) -> io::Result<()> {
    const LIMIT: i64 = 2048;
    let mut horizon = None::<String>;
    let mut candidate = None::<(Instant, String)>;
    let mut tick = interval(Duration::from_secs(5));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        if !state.serving() || (state.cfg.workers.enabled && !state.worker_leader()) {
            continue;
        }
        if candidate
            .as_ref()
            .is_some_and(|(at, _)| at.elapsed() >= GRACE)
        {
            horizon = candidate.take().map(|(_, s)| s);
        }
        if candidate.is_none() {
            let meta = state.meta.clone();
            match tokio::task::spawn_blocking(move || meta.postgres().unwrap().relay_snapshot())
                .await
            {
                Ok(Ok(s)) => candidate = Some((Instant::now(), s)),
                _ => tracing::warn!("cannot read cluster retention horizon"),
            }
        }
        if let Some(cursor) = &horizon {
            loop {
                let cursor = cursor.clone();
                let meta = state.meta.clone();
                let count = tokio::task::spawn_blocking(move || {
                    meta.postgres().unwrap().expire_relay(&cursor, LIMIT)
                })
                .await;
                match count {
                    Ok(Ok(n)) if n == LIMIT as u64 => tokio::task::yield_now().await,
                    Ok(Ok(_)) => break,
                    _ => {
                        tracing::warn!("cannot expire cluster events");
                        break;
                    }
                }
            }
        }
    }
}

#[test]
fn database_clock_gap_forces_resync_even_if_the_local_clock_was_suspended() {
    assert!(check_lag(4321, 4346).is_ok());
    assert!(check_lag(4321, 64_321).is_err());
    assert!(check_lag(64_321, 4321).is_err());
}
