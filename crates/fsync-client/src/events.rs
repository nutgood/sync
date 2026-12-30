//! Event fan-out and status (client.md C-3.9).

use core::cell::RefCell;
use std::collections::BTreeSet;
use std::rc::Rc;

use fsync_proto::ErrorCode;
use fsync_proto::ids::{InviteId, NodeId, SpaceId, VersionId};
use futures::StreamExt;
use futures::channel::mpsc;

use crate::error::TamperReport;

/// Overall status (C-3.9).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    /// When a pending account reset takes effect, in Unix milliseconds. An
    /// enrolled device can still sync and cancel the reset before this time.
    pub reset_at_ms: Option<u64>,
    /// The server answered the last request.
    pub online: bool,
    /// The realtime channel is connected.
    pub realtime: bool,
    /// Intents waiting in the outbox.
    pub pending_batches: u64,
    /// Ciphertext bytes still to upload.
    pub pending_bytes: u64,
    /// Blocked intents `(space, intent, code)`.
    pub blocked: Vec<(SpaceId, u64, ErrorCode)>,
    /// Faulted spaces.
    pub faulted: Vec<SpaceId>,
    /// Followed spaces whose verified policy requires a newer client.
    /// These spaces can stop receiving changes even with an empty outbox.
    pub update_required: BTreeSet<SpaceId>,
    /// Spaces waiting to retry a document that exceeded this device's memory budget.
    pub waiting_for_memory: BTreeSet<SpaceId>,
    /// Spaces where the local document engine stopped. The previous state is intact.
    pub document_errors: BTreeSet<SpaceId>,
    /// Spaces that this device could not replay because retained records,
    /// keys or objects are missing or unreadable. Their files and edits keep
    /// syncing, but this device neither checks nor writes checkpoints of them.
    /// Pairing it again with a clean store solves this.
    pub history_incomplete: BTreeSet<SpaceId>,
    /// The background loop could not store a change, even after making room
    /// in the cache. It keeps retrying. Queued writes stay on this device.
    pub storage_full: bool,
}

/// A warning shown before completing an invitation to a new account (C-13.4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewAccountWarning {
    /// The safety number of this account and the invitee's (C-6.6), to compare out of band.
    pub safety_number: String,
    /// When the invitee's account was created (ms).
    pub account_created_ms: u64,
    /// When it was reset, if ever (ms).
    pub account_reset_ms: Option<u64>,
}

/// Something that happened (C-3.9).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// This device lost its identity. Stop using handles to its local replica.
    DeviceRemoved,
    /// A device proof was rejected and membership could not be verified.
    /// Lock the UI until sign-in. Do not discard local data on this signal.
    DeviceVerificationRequired,
    /// Ephemeral presence or provisional ops changed. Read a fresh snapshot
    /// via `Space::presence` or `Space::live_ops`. Notifications may coalesce.
    LiveChanged {
        /// Space whose live data changed.
        space: SpaceId,
    },
    /// An offline selection was saved, released or needs attention.
    PinsChanged {
        /// Space whose selection changed.
        space: SpaceId,
    },
    /// New verified log position.
    SpaceUpdated {
        /// Space.
        space: SpaceId,
        /// Verified seq.
        seq: u64,
    },
    /// Fresh totals for this account at a verified write position.
    AccountUsageUpdated {
        /// Space containing this write.
        space: SpaceId,
        /// Position confirmed by the receipt.
        seq: u64,
        /// Usage across this account's namespaces.
        account: fsync_proto::api::AccountUsage,
    },
    /// Refresh the space and its permissions. A membership change can
    /// arrive without a new file or a change to the log position.
    SpaceAccessChanged {
        /// Space whose verified membership or visibility changed.
        space: SpaceId,
    },
    /// A space is now followed.
    SpaceAdded {
        /// Space.
        space: SpaceId,
    },
    /// A tamper finding (C-9.4).
    Tamper {
        /// Space, if any.
        space: Option<SpaceId>,
        /// The report.
        report: TamperReport,
    },
    /// An op had no effect because it failed to open (C-9.3).
    FaultyOp {
        /// Space.
        space: SpaceId,
        /// Seq of its batch.
        seq: u64,
        /// Index in the batch.
        index: u32,
        /// Reason.
        reason: String,
    },
    /// A version's edge list differs from its manifest (spec 5.3).
    FaultyWriter {
        /// Space.
        space: SpaceId,
        /// Version.
        version: VersionId,
    },
    /// A node has several heads.
    Conflict {
        /// Space.
        space: SpaceId,
        /// Node.
        node: NodeId,
    },
    /// An intent is blocked (C-16.4).
    WriteBlocked {
        /// Space.
        space: SpaceId,
        /// Intent.
        intent: u64,
        /// Code.
        code: ErrorCode,
    },
    /// An intent's batch was verified in the log.
    WriteCommitted {
        /// Space.
        space: SpaceId,
        /// Intent.
        intent: u64,
        /// Its seq.
        seq: u64,
    },
    /// An invitation addressed to this account.
    InviteReceived {
        /// Invitation.
        invite: InviteId,
    },
    /// An accepted invitation waits for confirmation (C-13.4).
    InviteAwaitingConfirmation {
        /// Space.
        space: SpaceId,
        /// Invitation.
        invite: InviteId,
        /// New-account warning.
        warning: Option<NewAccountWarning>,
    },
    /// Another device asks to be enrolled.
    EnrollmentRequested {
        /// Enrollment ID.
        enrollment_id: String,
    },
    /// A checkpoint was objected to (spec 6.7).
    CheckpointObjection {
        /// Space.
        space: SpaceId,
        /// Keyring index of the checkpoint entry.
        keyring_n: u32,
    },
    /// The client learned of a pending account reset or a new deadline.
    /// Repeated confirmations of the same pending deadline emit no event.
    ResetStarted {
        /// When it takes effect (ms).
        effective_at_ms: u64,
    },
    /// The master blob was fetched (someone started a recovery).
    MasterBlobFetched,
    /// Status changed. The account status may have changed as well, for example when a
    /// reset was cancelled. Read `Sync::account_status`.
    StatusChanged(Status),
}

/// A receiver of events; each [`crate::Sync::events`] call gets its own.
#[derive(Debug)]
pub struct EventStream {
    rx: mpsc::UnboundedReceiver<Event>,
    pending_live: Rc<RefCell<BTreeSet<SpaceId>>>,
}

impl EventStream {
    /// The next event; `None` when the client was dropped.
    pub async fn next(&mut self) -> Option<Event> {
        let e = self.rx.next().await?;
        Some(self.received(e))
    }

    /// The next event if one is queued, without waiting.
    pub fn try_next(&mut self) -> Option<Event> {
        let e = self.rx.try_recv().ok()?;
        Some(self.received(e))
    }

    fn received(&self, e: Event) -> Event {
        if let Event::LiveChanged { space } = e {
            self.pending_live.borrow_mut().remove(&space);
        }
        e
    }
}

struct Subscriber {
    tx: mpsc::UnboundedSender<Event>,
    pending_live: Rc<RefCell<BTreeSet<SpaceId>>>,
}

/// Fan-out to every live [`EventStream`].
#[derive(Default)]
pub(crate) struct Events {
    subs: RefCell<Vec<Subscriber>>,
}

impl Events {
    pub(crate) fn subscribe(&self) -> EventStream {
        let (tx, rx) = mpsc::unbounded();
        let pending_live = Rc::new(RefCell::new(BTreeSet::new()));
        self.subs.borrow_mut().push(Subscriber {
            tx,
            pending_live: pending_live.clone(),
        });
        EventStream { rx, pending_live }
    }

    pub(crate) fn emit(&self, e: Event) {
        self.subs.borrow_mut().retain(|s| {
            if let Event::LiveChanged { space } = e {
                // A paused subscriber cannot grow an unbounded queue of live
                // notifications. Durable events retain their original semantics.
                let mut pending = s.pending_live.borrow_mut();
                if pending.len() >= 256 || !pending.insert(space) {
                    return !s.tx.is_closed();
                }
            }
            s.tx.unbounded_send(e.clone()).is_ok()
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fan_out_and_drop() {
        let ev = Events::default();
        let mut a = ev.subscribe();
        let b = ev.subscribe();
        drop(b);
        ev.emit(Event::MasterBlobFetched);
        assert_eq!(a.try_next(), Some(Event::MasterBlobFetched));
        assert_eq!(a.try_next(), None);
        assert_eq!(ev.subs.borrow().len(), 1);
    }
}
