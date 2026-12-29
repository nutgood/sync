//! Information about individually rejected, authenticated application events.
//! A faulty value must not make the rest of a member's database inaccessible.
use crate::{BlockedEntry, Conflict, Database, Error, Historical, Result};
use fsync_client::{
    DeviceId,
    streams::{Entry, EntryId},
};
use rusqlite::types::Value;

/// Why a complete transaction was left out of the local projection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejection {
    /// The same name and version was used with a different schema.
    Schema,
    /// An earlier dependency was discarded or is unavailable.
    Dependency,
    /// A collaborative text operation could not be merged.
    Document,
    /// A different device already initialized this schema generation.
    Initialized,
    /// The payload did not satisfy this contract.
    Invalid,
}

impl Rejection {
    /// Show a concise explanation without displaying remote payloads.
    pub fn message(self) -> &'static str {
        match self {
            Self::Schema => {
                "This change uses a different schema. Open the matching schema to see its data."
            }
            Self::Dependency => {
                "An earlier edit is missing. A device may have discarded it before syncing."
            }
            Self::Document => "A text edit could not be combined with the current document.",
            Self::Initialized => {
                "Another device already created this database with different data."
            }
            Self::Invalid => "This transaction does not match the database format.",
        }
    }
}

/// A transaction skipped during verified replay. Its original bytes can be
/// recovered with [Database::rejected_data] while retained by this space.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RejectedChange {
    /// Sequence in this snapshot. Pending positions can change on reconnect.
    pub seq: u64,
    /// Signer of the event.
    pub device: DeviceId,
    /// Stable event identifier, scoped by device.
    pub id: EntryId,
    /// True if the device has not yet received an acknowledgement.
    pub pending: bool,
    /// Length of the original logical changeset.
    pub bytes: usize,
    /// Local validation outcome.
    pub reason: Rejection,
}
impl RejectedChange {
    /// Only a verdict about the event itself is a rejection. If this device
    /// failed to read or merge the event, abort the scratch replay and keep
    /// the previous projection and cursor so the same event can be retried.
    pub(crate) fn from_error(entry: &Entry, err: Error) -> Result<Self> {
        if matches!(&err, Error::Sync(_) | Error::Sql(_))
            || matches!(&err, Error::Document(e) if e.is_local())
        {
            return Err(err);
        }
        Ok(Self {
            seq: entry.seq,
            id: entry.id,
            device: entry.device,
            pending: entry.pending,
            bytes: entry.data.len(),
            reason: match err {
                Error::SchemaMismatch => Rejection::Schema,
                Error::AlreadyInitialized => Rejection::Initialized,
                Error::MissingDependency => Rejection::Dependency,
                Error::Document(_) => Rejection::Document,
                _ => Rejection::Invalid,
            },
        })
    }
}

impl Database {
    /// This device's drafts withheld from a later sharing period. They stay
    /// in the durable outbox even after an earlier member publishes current
    /// rows. Read or export them before deliberately discarding the intent.
    pub fn blocked(&self) -> &[BlockedEntry] {
        &self.blocked
    }

    /// Original, unencrypted CBOR for a withheld draft. Also works if
    /// earlier dependencies needed by [Self::as_drafted] were discarded.
    pub async fn blocked_data(&self, draft: &BlockedEntry) -> Result<Vec<u8>> {
        if !self.blocked.contains(draft) {
            return Err(Error::Stale);
        }
        let reader = self.log.reader().await?;
        Ok(reader.blocked_entry(draft).await?.data)
    }

    /// Recover the local SQLite snapshot at a private draft, including
    /// its dependencies from the old sharing period. No automatic share,
    /// retry or outbox mutation. If a dependency was lost, fail explicitly.
    pub async fn as_drafted(&self, draft: &BlockedEntry) -> Result<Historical> {
        if !self.blocked.contains(draft) {
            return Err(Error::Stale);
        }
        let reader = self.log.reader().await?;
        let entry = reader.blocked_entry(draft).await?;
        let generation = draft.generation;
        if matches!(entry.data.first(), Some(0x84..=0x86)) {
            let mut state = crate::history::Replay::default();
            state.apply(&self.layout, generation, &entry)?;
            return self.historical(0, state);
        }
        let basis = crate::Delta::decode(&entry.data, &self.layout)?
            .basis
            .ok_or(Error::UnavailableBasis)?;
        let state = basis
            .restore(&self.layout, &reader, &entry, generation)
            .await?;
        self.historical(basis.through, state)
    }

    /// Authenticated events that failed application-level validation. No part
    /// of these transactions is included in query results. A transport,
    /// verification or storage failure instead returns an error from refresh.
    pub fn rejected(&self) -> &[RejectedChange] {
        &self.rejected
    }

    /// Export one skipped change for local recovery. Returns plaintext CBOR,
    /// potentially containing private data. Never execute it as SQL.
    pub async fn rejected_data(&self, change: &RejectedChange) -> Result<Vec<u8>> {
        if !self.rejected.contains(change) {
            return Err(Error::Stale);
        }
        let reader = self.log.reader().await?;
        let mut after = if change.pending {
            0
        } else {
            change.seq.saturating_sub(1)
        };
        loop {
            let page = reader.read(after, 4).await?;
            if page.is_empty() {
                return Err(Error::Stale);
            }
            for e in page {
                if e.id == change.id && e.device == change.device {
                    return Ok(e.data);
                }
                if !change.pending {
                    return Err(Error::Stale);
                }
                after = e.seq;
            }
        }
    }
}

impl Conflict {
    /// Opaque token for an optimistic UI guard. Includes complete typed keys
    /// and values even when a UI rounds numbers or truncates large previews.
    /// It is not a credential or an authorization decision.
    pub fn token(&self) -> String {
        fn bytes(h: &mut blake3::Hasher, value: &[u8]) {
            h.update(&(value.len() as u64).to_be_bytes());
            h.update(value);
        }
        fn cells(h: &mut blake3::Hasher, values: &[Value]) {
            h.update(&(values.len() as u64).to_be_bytes());
            for v in values {
                match v {
                    Value::Null => {
                        h.update(&[0]);
                    }
                    Value::Integer(x) => {
                        h.update(&[1]).update(&x.to_be_bytes());
                    }
                    Value::Real(x) => {
                        h.update(&[2]).update(&x.to_bits().to_be_bytes());
                    }
                    Value::Text(x) => {
                        h.update(&[3]);
                        bytes(h, x.as_bytes());
                    }
                    Value::Blob(x) => {
                        h.update(&[4]);
                        bytes(h, x);
                    }
                }
            }
        }
        let mut h = blake3::Hasher::new_derive_key("fsync SQLite conflict token v1");
        let key = match self {
            Self::Cell {
                row,
                column,
                alternatives,
            } => {
                h.update(&[0]);
                bytes(&mut h, column.as_bytes());
                for (r, v) in alternatives {
                    bytes(&mut h, r.id().as_bytes());
                    cells(&mut h, core::slice::from_ref(v));
                }
                row
            }
            Self::Insert { row, alternatives } | Self::Key { row, alternatives } => {
                h.update(&[if matches!(self, Self::Insert { .. }) {
                    1
                } else {
                    3
                }]);
                for (r, v) in alternatives {
                    bytes(&mut h, r.id().as_bytes());
                    cells(&mut h, v);
                }
                row
            }
            Self::Constraint {
                row,
                reason,
                values,
            } => {
                h.update(&[2]);
                bytes(&mut h, reason.as_bytes());
                cells(&mut h, values);
                row
            }
        };
        bytes(&mut h, key.table.as_bytes());
        cells(&mut h, &key.key);
        h.finalize().to_hex().to_string()
    }
}
