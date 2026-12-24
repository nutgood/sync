//! Durable, transaction-ordered effects shared by all cluster backends.
use crate::{Effect, StoreError, WriteTx, hub::SpaceEvent};
use std::io;

// Upgrade readers on every replica before enabling a new wire format
// in writers. On any unknown value close sockets and resynchronize.
const FORMAT: u8 = 1;
const MAX_INLINE: usize = 4096;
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

pub(super) fn decode(payload: &[u8]) -> io::Result<Vec<Effect>> {
    let Some((&FORMAT, body)) = payload.split_first() else {
        return Err(io::Error::other("incompatible cluster event version"));
    };
    ciborium::from_reader(body).map_err(|_| io::Error::other("invalid cluster event"))
}
