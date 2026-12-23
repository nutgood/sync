//! Ordered realtime relay. A transaction writes its effects once, without
//! mail, and NOTIFY carries only a random row identifier. All replicas,
//! including the sender, deliver in PostgreSQL commit order. The durable
//! log remains authoritative on reconnect. The relay keeps no file chunks,
//! session credentials, mail or plaintext documents.

use std::io;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::time::{Instant, interval, timeout};
use tokio_postgres::{Client, Notification};

use super::{TIMEOUT, disconnected};
use crate::{AppState, Effect, StoreError, WriteTx};

/// Mails are never serialized. Mixed calls leave them on the submitting
/// node, and a failed/retried transaction does not send any effects.
pub(crate) fn enqueue(tx: &mut dyn WriteTx, effects: &mut Vec<Effect>) -> Result<(), StoreError> {
    let shared: Vec<_> = effects
        .iter()
        .filter(|e| !matches!(e, Effect::Mail(_)))
        .collect();
    if !shared.is_empty() {
        let mut buf = Vec::new();
        ciborium::into_writer(&shared, &mut buf)
            .map_err(|_| StoreError::Backend("cannot encode cluster event".into()))?;
        tx.broadcast(crate::store::Signal::Ordered(&buf))?;
        effects.retain(|e| matches!(e, Effect::Mail(_)));
    }
    Ok(())
}

pub(super) struct Ticket {
    signal: Signal,
    sender: i32,
    received: Instant,
}

enum Signal {
    Ordered([u8; 16]),
    Live(String),
}

pub(super) fn ticket(n: Notification) -> Option<Ticket> {
    let signal = match n.channel() {
        "fsync_events_v1" if n.payload().len() == 32 => {
            let mut key = [0; 16];
            hex::decode_to_slice(n.payload(), &mut key).ok()?;
            Signal::Ordered(key)
        }
        "fsync_live_v1" => Signal::Live(n.payload().to_owned()),
        _ => return None,
    };
    Some(Ticket {
        signal,
        sender: n.process_id(),
        received: Instant::now(),
    })
}

pub(super) async fn receive(
    state: &AppState,
    client: &Client,
    mut rx: mpsc::Receiver<Ticket>,
) -> io::Result<()> {
    let query = timeout(
        TIMEOUT,
        client.prepare("SELECT payload FROM fsync_relay WHERE id=$1 AND pid=$2"),
    )
    .await
    .map_err(disconnected)?
    .map_err(disconnected)?;
    let mut live = super::live::Buffer::default();
    while let Some(t) = rx.recv().await {
        let key = match t.signal {
            Signal::Ordered(key) => key,
            Signal::Live(part) => {
                if t.received.elapsed() <= Duration::from_secs(2) {
                    live.receive(state, t.sender, &part);
                }
                continue;
            }
        };
        if t.received.elapsed() > Duration::from_secs(20) {
            return Err(io::Error::other("stale cluster event backlog"));
        }
        // The backend PID is supplied by PostgreSQL. A notification sent
        // from a different backend cannot replay a captured row id.
        let Some(row) = timeout(TIMEOUT, client.query_opt(&query, &[&&key[..], &t.sender]))
            .await
            .map_err(disconnected)?
            .map_err(disconnected)?
        else {
            continue;
        };
        let payload: &[u8] = row.try_get(0).map_err(disconnected)?;
        let effects: Vec<Effect> = ciborium::from_reader(payload)
            .map_err(|_| io::Error::other("incompatible cluster event"))?;
        state.apply_effects(effects).await;
    }
    Err(disconnected(()))
}

/// Bound retention even if normal storage maintenance has been disabled.
pub(super) async fn expire(state: &AppState, client: &Client) -> io::Result<()> {
    let mut tick = interval(Duration::from_secs(5));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        if !state.serving() || (state.cfg.workers.enabled && !state.worker_leader()) {
            continue;
        }
        loop {
            let n = timeout(
                TIMEOUT,
                client.execute(
                    "DELETE FROM fsync_relay WHERE id IN (
                   SELECT id FROM fsync_relay
                   WHERE created < statement_timestamp() - interval '90 seconds'
                   ORDER BY created LIMIT 2048 FOR UPDATE SKIP LOCKED)",
                    &[],
                ),
            )
            .await
            .map_err(disconnected)?
            .map_err(disconnected)?;
            if n < 2048 {
                break;
            }
        }
    }
}
