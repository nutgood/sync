//! Checkpoints and truncation (server.md S-9.7; spec 6.7): the positions of the
//! truncation floor.
//!
//! - **Positions (S-9.7.1, SI-25).** [`record_position`] is called by every place a device
//!   of a current member presents a position: a committed batch's `seen_seq` (S-9.2 step
//!   15), `GET .../log` `after` (S-10.5.6) and realtime `SUBSCRIBE` (S-11.4). Links record
//!   nothing.
//! - **Checkpoint rows and objections** are written by the keyring path
//!   (`domain::keyring`, S-9.3.1 `checkpoint`) and the commit path (`domain::commit`,
//!   S-9.2 step 12 objections), and listed by `GET .../checkpoints`
//!   (`domain::spaces::checkpoints`).
//! - **The truncation pass** (S-9.7.2, S-9.7.3) is the `Truncation` worker of the storage
//!   component (`workers::storage`), which reads these rows.

use crate::clock::Ms;
use crate::store::tables::{self, PositionRow};
use crate::store::{StoreError, WriteTx};

/// `position[S, D] = {account, seq: max(old, presented), at_ms: now}` (S-9.7.1).
pub fn record_position(
    tx: &mut (impl WriteTx + ?Sized),
    space: &[u8; 16],
    account: &[u8; 32],
    device: &[u8; 16],
    seq: u64,
    now: Ms,
) -> Result<(), StoreError> {
    let k = tables::position::key(space, device);
    let old = tables::position::T.get(tx, &k)?;
    let seq = old.map_or(seq, |o| o.seq.max(seq));
    tables::position::T.put(
        tx,
        &k,
        &PositionRow {
            account_id: *account,
            seq,
            at_ms: now,
        },
    )
}
