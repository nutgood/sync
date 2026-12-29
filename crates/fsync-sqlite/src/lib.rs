//! Local SQLite over end-to-end encrypted, replicated logical changes.
//!
//! Every client supplies its own schema and executes its own SQL. Only typed
//! row changes are transmitted. Queries, view definitions, triggers and SQL
//! text stay on this device. A fresh replica replays authenticated events from
//! the space tree, including any pending local changes.
//!
//! ```
//! # async fn demo(space: &fsync_client::Space) -> fsync_sqlite::Result<()> {
//! use fsync_sqlite::{Database, Merge, Schema, params};
//! let schema = Schema::new("CREATE TABLE tracks(id TEXT PRIMARY KEY, title TEXT, plays INTEGER)")
//!     .column("tracks", "plays", Merge::Counter);
//! let mut db = Database::open(space, "music", schema).await?;
//! db.transaction(|tx| {
//!     tx.execute("INSERT OR IGNORE INTO tracks VALUES(?,?,0)", params!["a","Example"])?;
//!     tx.execute("UPDATE tracks SET plays=plays+1 WHERE id=?", ["a"])?;
//!     Ok(())
//! }).await?;
//! // After syncing, combine independent inserts only when the application
//! // knows that their shared primary key represents the same entity.
//! db.refresh().await?;
//! if let [fsync_sqlite::Conflict::Insert { row, .. }] = db.conflicts() {
//!     let row = row.clone();
//!     db.combine(&row).await?;
//! }
//! let totals = db.query("SELECT title, plays FROM tracks ORDER BY plays DESC", [])?;
//! # Ok(()) }
//! ```
#![forbid(unsafe_code)]
#![warn(missing_docs)]

/// Maximum size of a standalone SQLite image accepted for local import.
pub const MAX_IMAGE_BYTES: usize = 32 * 1024 * 1024;

mod basis;
mod catalog;
mod functions;
mod history;
mod image;
mod incremental;
mod migration;
pub use migration::Migration;
mod model;
mod projection;
mod receipts;
mod recovery;
pub mod references;
mod replacement;
mod schema;
mod sequence;
pub use sequence::new_id;
mod sql;
mod timeline;
pub use timeline::{Change, Changes};

use fsync_client::{EventStream, Space, streams::EventLog};
use model::{Delta, Model};
use projection::Projection;
use schema::Layout;

pub use catalog::Descriptor;
pub use fsync_client::streams::BlockedEntry;
pub use history::Historical;
pub use model::Revision;
pub use projection::{Conflict, RowId};
pub use recovery::{RejectedChange, Rejection};
pub use rusqlite::{Params, params, params_from_iter, types::Value};
pub use schema::{Column, Merge, Rule, Schema, Table};
pub use sql::{Query, Transaction};

/// A failed operation never partially applies its logical transaction.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Host, encryption, membership or durable outbox failure.
    #[error(transparent)]
    Sync(#[from] fsync_client::Error),
    /// SQLite rejected a local schema, query or constraint.
    #[error(transparent)]
    Sql(#[from] rusqlite::Error),
    /// A local schema cannot be represented by this adapter.
    #[error("Invalid schema. {0}")]
    Schema(String),
    /// An application reused an existing name and version with different DDL or rules.
    #[error(
        "This database uses a different schema. Open it with the matching schema and merge rules."
    )]
    SchemaMismatch,
    /// Competing initial data was already published.
    #[error(
        "This database already has an initial state. Choose a new name or version to import another copy."
    )]
    AlreadyInitialized,
    /// The existing rows predate a no-history grant.
    #[error("Sharing changed. Refresh and publish the current rows before editing this database.")]
    NewMembers,
    /// Typed, encrypted changeset failed validation.
    #[error("Invalid SQLite changeset")]
    InvalidChange,
    /// A prerequisite was removed from the local outbox or ordered incorrectly.
    #[error("An earlier SQLite transaction is missing")]
    MissingDependency,
    /// Primary key was missing or unusable.
    #[error("Invalid row key. {0}")]
    Key(String),
    /// A SQL result exceeded the local adapter limits.
    #[error("{0}")]
    Query(String),
    /// A value does not match its configured merge policy.
    #[error("{0}")]
    Policy(&'static str),
    /// A text value isn't valid UTF-8.
    #[error("Invalid UTF-8 in TEXT. Use a BLOB for arbitrary bytes.")]
    Text,
    /// A text edit failed validation.
    #[error(transparent)]
    Document(#[from] fsync_document::Error),
    /// A merged counter is outside the SQLite integer range.
    #[error("Counter overflow")]
    Overflow,
    /// A merged constraint could not be satisfied.
    #[error("{0}")]
    Constraint(String),
    /// The selected edit's original dependencies are missing or predate
    /// the optional recovery metadata.
    #[error(
        "The original device view is unavailable. This change may depend on a discarded edit. Open the merged version instead."
    )]
    UnavailableBasis,
    /// A revision or row disappeared before it could be selected.
    #[error("Row or revision no longer exists")]
    Stale,
}

impl Error {
    /// Whether this device failed, not the data it was given. Such a result
    /// must never decide the outcome of an event. [Projection] already turns
    /// anything SQLite reports about a single row into a conflict.
    pub(crate) fn is_local(&self) -> bool {
        match self {
            // The only client error that a payload determines by itself.
            Self::Sync(e) => !matches!(e, fsync_client::Error::TxTooLarge),
            Self::Sql(_) => true,
            Self::Document(e) => e.is_local(),
            _ => false,
        }
    }
}

/// Adapter result.
pub type Result<T> = std::result::Result<T, Error>;

/// Counts for the snapshot currently being queried.
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Status {
    /// Highest verified space log position seen by this snapshot.
    pub through: u64,
    /// Unique transactions applied, including pending local transactions.
    pub transactions: usize,
    /// Local transactions waiting for acknowledgement.
    pub pending: usize,
    /// Private drafts withheld because of a history-free grant. They are
    /// excluded from the visible database. See [Database::blocked].
    pub blocked: usize,
    /// Number of visible base-table rows.
    pub rows: usize,
    /// Number of unresolved alternatives or suppressed rows.
    pub conflicts: usize,
    /// Authenticated events excluded from the projection. See [Database::rejected].
    pub rejected: usize,
}

/// An independently refreshable database in a Sync space. A handle represents
/// the exact snapshot the user edited. A write observes only that snapshot,
/// even if another device has synced in the meantime.
pub struct Database {
    name: String,
    log: EventLog,
    layout: Layout,
    model: Model,
    view: Projection,
    rejected: Vec<RejectedChange>,
    through: u64,
    pending: usize,
    blocked: Vec<BlockedEntry>,
    receipts: Vec<receipts::Receipt>,
    /// Digest of a write that may or may not have been saved.
    uncertain: Option<[u8; 32]>,
    confirmed: Vec<u64>,
    generation: u32,
    newer: std::collections::BTreeMap<u32, Model>,
    current: u32,
    floor: u64,
}

impl Database {
    /// Open a named database. The name and generation select a stream. The
    /// schema fingerprint is checked on every transaction, including replay.
    pub async fn open(space: &Space, name: &str, schema: Schema) -> Result<Self> {
        if name.trim().is_empty() {
            return Err(Error::Schema("Choose a database name".into()));
        }
        let log = space.stream(&format!("org.fsync.sqlite/{name}"), schema.version)?;
        let layout = Layout::compile(&schema)?;
        let mut db = Self {
            name: name.to_owned(),
            log,
            view: Projection::build(&layout, &Model::default())?,
            layout,
            model: Model::default(),
            rejected: Vec::new(),
            through: 0,
            pending: 0,
            blocked: Vec::new(),
            receipts: Vec::new(),
            uncertain: None,
            confirmed: Vec::new(),
            generation: 0,
            newer: Default::default(),
            current: 0,
            floor: 0,
        };
        db.refresh().await?;
        // A wrong local schema is actionable when there is no matching
        // history. Concurrent offline proposals can nevertheless coexist.
        if db.model.seen.is_empty()
            && db.rejected.iter().any(|c| c.reason == Rejection::Schema)
            && !Self::catalogue(space)
                .await?
                .iter()
                .any(|d| d.name == name && d.schema.fingerprint() == db.layout.hash)
        {
            return Err(Error::SchemaMismatch);
        }
        Ok(db)
    }
    /// Name supplied by the app.
    pub fn name(&self) -> &str {
        &self.name
    }
    /// Trusted local schema.
    pub fn schema(&self) -> &Schema {
        &self.layout.schema
    }
    /// Introspected base tables.
    pub fn tables(&self) -> &[Table] {
        &self.layout.tables
    }
    /// Visible unresolved changes and constraint diagnostics.
    pub fn conflicts(&self) -> &[Conflict] {
        &self.view.conflicts
    }
    /// Receive host events. Refresh on space updates or outbox status changes.
    pub fn subscribe(&self) -> EventStream {
        self.log.subscribe()
    }
    /// Snapshot statistics.
    pub fn status(&self) -> Status {
        Status {
            through: self.through,
            pending: self.pending,
            blocked: self.blocked.len(),
            transactions: self.model.transactions,
            rows: self.view.visible.len(),
            conflicts: self.view.conflicts.len(),
            rejected: self.rejected.len(),
        }
    }

    fn replay(&self) -> history::Replay {
        history::Replay {
            model: self.model.clone(),
            generation: self.generation,
            newer: self.newer.clone(),
            rejected: self.rejected.clone(),
            pending: 0,
            receipts: Vec::new(),
            confirmed: Vec::new(),
        }
    }

    /// Merge newly arrived transactions from the local replica. A prior
    /// provisional tail is re-read so cancelled writes cannot survive as ghosts.
    /// The previous projection remains usable if verification fails.
    pub async fn refresh(&mut self) -> Result<Status> {
        let reader = self.log.reader().await?;
        let uncertain = self.uncertain.is_some();
        if !uncertain && self.pending != 0 && self.acknowledge(&reader).await? {
            self.blocked = reader.blocked().to_vec();
            return Ok(self.status());
        }
        let rebuild = uncertain || self.pending != 0 || self.through > reader.verified();
        let after = if rebuild { 0 } else { self.through };
        if !rebuild && reader.read(after, 1).await?.is_empty() {
            self.through = reader.verified();
            self.current = reader.history_generation();
            self.floor = reader.history_floor();
            self.log = reader.guarded();
            self.blocked = reader.blocked().to_vec();
            return Ok(self.status());
        }
        let mut replay = if rebuild {
            history::Replay::default()
        } else {
            self.replay()
        };
        replay.read(&self.layout, &reader, after, None).await?;
        if !uncertain {
            replay.model.keep_peers(&self.model);
        }
        if rebuild || replay.model.seen != self.model.seen || replay.generation != self.generation {
            let view = Projection::build(&self.layout, &replay.model)?;
            self.view = view;
            self.model = replay.model;
        }
        self.generation = replay.generation;
        self.newer = replay.newer;
        self.current = reader.history_generation();
        self.floor = reader.history_floor();
        self.log = reader.guarded();
        self.blocked = reader.blocked().to_vec();
        self.through = reader.verified();
        self.pending = replay.pending;
        if rebuild {
            self.confirmed.clear();
        }
        self.confirmed.extend(replay.confirmed);
        self.receipts = replay.receipts;
        self.rejected = replay.rejected;
        self.uncertain = None;
        Ok(self.status())
    }

    /// A parameterized read of the current snapshot. This performs no I/O.
    pub fn query(&self, sql: &str, params: impl Params) -> Result<Query> {
        self.view.db.one(sql, params, true)
    }

    /// One parameterized SQL statement and at most one durable sync transaction.
    pub async fn execute(&mut self, sql: &str, params: impl Params) -> Result<Query> {
        self.transaction(|tx| tx.execute(sql, params)).await
    }

    /// A sequence of statements as one atomic transaction. SQLite parses the
    /// script, including SQL strings containing semicolons.
    pub async fn batch(&mut self, sql: &str) -> Result<Query> {
        self.transaction(|tx| tx.batch(sql)).await
    }

    /// Execute arbitrary local SQL against this snapshot. Evaluate triggers
    /// once. Validate the resulting projection before enqueueing one batch.
    /// A no-op or read-only callback produces no network traffic.
    ///
    /// Dropping the returned future does not undo a write the host has begun
    /// to save. The next write through this handle, or [Self::refresh], picks
    /// it up if it was saved. Queries show the previous snapshot until then.
    pub async fn transaction<T>(
        &mut self,
        job: impl FnOnce(&Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        self.recover().await?;
        if self.can_track()? {
            return self.tracked(job).await;
        }
        let author = self.log.device_id()?;
        let (result, delta) = stage(&self.layout, &self.model, &self.view, author, job)?;
        if let Some(d) = delta {
            self.commit(d).await?;
        }
        Ok(result)
    }

    async fn commit(&mut self, mut delta: Delta) -> Result<Revision> {
        if self.needs_publication() {
            return Err(Error::NewMembers);
        }
        delta.basis = Some(basis::Basis::capture(self));
        let bytes = delta.encode()?;
        let mut model = self.model.clone();
        let revision = model.apply_local(&self.layout, self.log.device_id()?, &bytes)?;
        model.release_retired(None, 0);
        let view = Projection::build(&self.layout, &model)?;
        delta.check_visible(&model, &view, revision)?;
        // No fallible SQLite work remains after the durability boundary.
        self.enqueue(&bytes).await?;
        self.model = model;
        self.view = view;
        self.generation = self.current;
        Ok(revision)
    }

    /// Write a chosen or new value, observing all current alternatives. Use
    /// this when the intended value already matches the displayed winner.
    /// SQLite converts the value to the column's type, as in an UPDATE.
    pub async fn resolve(&mut self, row: &RowId, column: &str, value: Value) -> Result<Revision> {
        self.recover().await?;
        let key = row.internal(&self.layout)?;
        let index = self.layout.tables[key.table]
            .columns
            .iter()
            .position(|c| c.name == column)
            .ok_or(Error::Stale)?;
        let delta = self
            .model
            .resolve(&self.layout, self.log.device_id()?, key, index, &value)?;
        self.commit(delta).await
    }

    /// Repair non-key columns of a row suppressed by a constraint or
    /// counter overflow. Every named column uses its configured merge rule.
    /// SQLite converts each value to its column's type, as in an UPDATE.
    /// The row must pass constraints and become visible before the change
    /// can be saved. Like other conflict resolutions, this does not fire
    /// application triggers. A normal INSERT never replaces a hidden row.
    pub async fn repair(&mut self, row: &RowId, values: &[(&str, Value)]) -> Result<Revision> {
        self.recover().await?;
        if !self
            .conflicts()
            .iter()
            .any(|c| matches!(c, Conflict::Constraint { row: hidden, .. } if hidden == row))
        {
            return Err(Error::Stale);
        }
        let key = row.internal(&self.layout)?;
        let delta = self
            .model
            .repair(&self.layout, self.log.device_id()?, key, values)?;
        self.commit(delta).await
    }

    /// Combine all observed inserts at this primary key into one logical row.
    /// Adds counters (including initial values), unions observed sets and joins
    /// independent text histories. Differing registers remain explicit alternatives.
    /// Useful for independently created records that represent the same entity.
    /// A concurrent deletion of only one member cannot remove the group.
    /// Keep all joined contributions until every member has been withdrawn.
    /// Use [Self::choose] when only one of the records should survive.
    pub async fn combine(&mut self, row: &RowId) -> Result<Revision> {
        self.recover().await?;
        let key = row.internal(&self.layout)?;
        self.commit(self.model.combine(&self.layout, key)?).await
    }

    /// Select one of several independently inserted rows with the same key.
    pub async fn choose(&mut self, row: &RowId, revision: Revision) -> Result<Revision> {
        self.recover().await?;
        let key = row.internal(&self.layout)?;
        self.commit(self.model.retain(&self.layout, key, Some(revision))?)
            .await
    }

    /// Keep independent inserts by moving the displayed row to a free
    /// primary key. Supply the typed values in key order. This performs an
    /// ordinary SQL UPDATE, including triggers and ON UPDATE actions. Other
    /// inserts stay at the old key. Repeat for additional alternatives.
    pub async fn move_insert(&mut self, row: &RowId, key: &[Value]) -> Result<()> {
        self.recover().await?;
        if !self
            .conflicts()
            .iter()
            .any(|c| matches!(c, Conflict::Insert { row: conflicted, .. } if conflicted == row))
        {
            return Err(Error::Stale);
        }
        self.assign_key(row, key).await
    }

    /// Resolve two concurrent key moves using a revision from [Conflict::Key].
    /// Selecting the displayed address also acknowledges the alternatives.
    /// A move of a visible row runs ordinary update triggers and cascades.
    pub async fn resolve_key(&mut self, row: &RowId, revision: Revision) -> Result<()> {
        self.recover().await?;
        let target = self
            .conflicts()
            .iter()
            .find_map(|c| {
                let Conflict::Key {
                    row: current,
                    alternatives,
                } = c
                else {
                    return None;
                };
                if current != row {
                    return None;
                }
                alternatives
                    .iter()
                    .find(|(rev, _)| *rev == revision)
                    .map(|(_, key)| key.clone())
            })
            .ok_or(Error::Stale)?;
        let current = row.internal(&self.layout)?;
        if target != row.key && self.view.visible.contains_key(&current) {
            return self.assign_key(row, &target).await;
        }
        // A suppressed row is absent from SQLite. As with repair, it can
        // only re-enter if its chosen address passes every constraint.
        let delta = self.model.resolve_key(&self.layout, current, revision)?;
        self.commit(delta).await?;
        Ok(())
    }

    async fn assign_key(&mut self, row: &RowId, key: &[Value]) -> Result<()> {
        let address = row.internal(&self.layout)?;
        if !self.view.visible.contains_key(&address) {
            return Err(Error::Constraint(
                "Repair the hidden row before moving it.".into(),
            ));
        }
        if key.len() != row.key.len() || key.contains(&Value::Null) || key == row.key {
            return Err(Error::Key(
                "Supply a new, non-null value for the primary key".into(),
            ));
        }
        let table = &self.layout.tables[address.table];
        let names = table
            .key_indices()
            .into_iter()
            .map(|i| schema::ident(&table.columns[i].name))
            .collect::<Vec<_>>();
        let set = names
            .iter()
            .map(|name| format!("{name}=?"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "UPDATE OR ABORT {} SET {set} WHERE {} RETURNING {}",
            schema::ident(&table.name),
            table.predicate(),
            names.join(", ")
        );
        self.transaction(|tx| {
            let result = tx.execute(&sql, params_from_iter(key.iter().chain(&row.key)))?;
            if result.rows.len() != 1 || result.rows[0] == row.key {
                return Err(Error::Key(
                    "The key did not change. Choose a different value.".into(),
                ));
            }
            Ok(())
        })
        .await
    }

    /// Remove the current row even when a constraint keeps it out of SQL.
    /// Other independent inserts keep their claim on the key. Use SQL DELETE
    /// for ordinary edits that need trigger or foreign-key effects.
    pub async fn discard(&mut self, row: &RowId) -> Result<Revision> {
        self.recover().await?;
        let key = row.internal(&self.layout)?;
        self.commit(self.model.retain(&self.layout, key, None)?)
            .await
    }
}

fn stage<T>(
    layout: &Layout,
    model: &Model,
    view: &Projection,
    author: fsync_client::DeviceId,
    job: impl FnOnce(&Transaction<'_>) -> Result<T>,
) -> Result<(T, Option<Delta>)> {
    let tx = view.db.conn.unchecked_transaction()?;
    let reserved = sequence::reserve(&tx, layout)?;
    let journal = replacement::Journal::begin(&tx, layout)?;
    let start = tx.total_changes();
    let result = job(&Transaction { db: &view.db })?;
    if tx.is_autocommit() {
        return Err(Error::Constraint("Transaction was rolled back".into()));
    }
    if tx.total_changes() == start {
        tx.rollback()?;
        return Ok((result, None));
    }
    view.db.validate_foreign_keys()?;
    let after = view.db.read_all(layout)?;
    let trace = journal.finish(&tx, layout)?;
    let delta = model.diff_traced(layout, author, &view.visible, &after, &trace)?;
    let delta = Delta::with_sequences(layout, delta, sequence::changes(&tx, layout, reserved)?)?;
    // The working SQL transaction is disposable. The authoritative local commit
    // is the encrypted outbox entry, from which the projection is reproducible.
    tx.rollback()?;
    Ok((result, delta))
}

#[cfg(test)]
mod tests;
