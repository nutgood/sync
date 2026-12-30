//! Access boundaries and historical reads for application databases.
use crate::{
    Conflict, Database, Error, Layout, Model, Params, Projection, Query, RejectedChange, Result,
    model::{Rows, baseline},
};
use fsync_client::{
    DeviceId,
    streams::{Entry, StreamReader},
};
use std::collections::BTreeMap;

/// A read-only snapshot of a verified space prefix, excluding queued writes.
pub struct Historical {
    through: u64,
    layout: Layout,
    view: Projection,
    rejected: Vec<RejectedChange>,
}

impl Historical {
    /// Position of this snapshot. For a writer's copy it identifies the
    /// selected transaction, which may exclude concurrent earlier entries.
    /// For a private draft, its verified basis (zero for a standalone seed).
    pub fn through(&self) -> u64 {
        self.through
    }
    /// Read with the same confined SQL engine as the live handle.
    pub fn query(&self, sql: &str, params: impl Params) -> Result<Query> {
        self.view.db.one(sql, params, true)
    }
    /// Number of visible rows across the base tables.
    pub fn rows(&self) -> usize {
        self.view.visible.len()
    }
    /// Preserved alternatives in this snapshot.
    pub fn conflicts(&self) -> &[Conflict] {
        &self.view.conflicts
    }
    /// Individually skipped events through this position.
    pub fn rejected(&self) -> &[RejectedChange] {
        &self.rejected
    }
    /// Save the visible historical rows as a standalone plaintext SQLite file.
    pub fn export_sqlite(&self) -> Result<Vec<u8>> {
        self.view.export_sqlite(&self.layout)
    }
}

#[derive(Default)]
pub(crate) struct Replay {
    pub model: Model,
    pub generation: u32,
    // Keep private copies separate even when another writer has already
    // started using this name in one or more later sharing periods.
    pub newer: BTreeMap<u32, Model>,
    pub rejected: Vec<RejectedChange>,
    pub pending: usize,
    pub receipts: Vec<crate::receipts::Receipt>,
    pub confirmed: Vec<u64>,
}

impl Replay {
    pub(crate) fn apply(&mut self, layout: &Layout, generation: u32, e: &Entry) -> Result<()> {
        if e.through != 0 {
            return Err(Error::InvalidChange);
        }
        self.receive(layout, generation, e.device, &e.data)
    }

    fn receive(
        &mut self,
        layout: &Layout,
        generation: u32,
        device: DeviceId,
        data: &[u8],
    ) -> Result<()> {
        if self.generation == generation || self.model.seen.is_empty() {
            self.model.apply_event(layout, device, generation, data)?;
            self.generation = generation;
            return Ok(());
        }
        if generation < self.generation {
            return Err(Error::InvalidChange);
        }
        // The author may have no way to know that an earlier, private
        // database even exists. Apply new work to its own generation.
        let (_, source) = match self.newer.entry(generation) {
            std::collections::btree_map::Entry::Vacant(e) => {
                let mut target = Model::default();
                let result = target.apply_received(layout, device, generation, data)?;
                e.insert(target);
                result
            }
            std::collections::btree_map::Entry::Occupied(mut e) => e
                .get_mut()
                .apply_received(layout, device, generation, data)?,
        };
        let Some(source) = source else { return Ok(()) };
        let Some(old) = (if source == self.generation {
            Some(&self.model)
        } else {
            self.newer.get(&source)
        }) else {
            return Ok(());
        };
        // A publication only retires the exact visible copy that was
        // published. A conflicting or incomplete payload, even if valid
        // in the new generation, cannot substitute for the earlier rows.
        // If this device cannot rebuild the copy now, that is no mismatch.
        let copy = Projection::build(layout, old)
            .and_then(|v| baseline::publication(layout, source, generation, &v.visible));
        let matches = match copy {
            Ok(bytes) => bytes == data,
            Err(e) if e.is_local() => return Err(e),
            Err(_) => false,
        };
        if matches {
            if source == self.generation {
                (self.generation, self.model) = self
                    .newer
                    .pop_first()
                    .expect("the destination is a later generation");
            } else {
                self.newer.remove(&source);
            }
        }
        Ok(())
    }

    pub async fn read(
        &mut self,
        layout: &Layout,
        reader: &StreamReader,
        after: u64,
        through: Option<u64>,
    ) -> Result<()> {
        if self.pass(layout, reader, after, through, None).await? {
            return Ok(());
        }
        // The log put a withdrawal before a concurrent combination.
        // Replay the authenticated stream, retaining withdrawn values
        // only for keys with a later join. This rare path avoids storing
        // every deleted row (potentially a large BLOB) in each replica.
        let mut joins = BTreeMap::new();
        let mut cursor = 0;
        'plan: loop {
            let page = reader.read(cursor, 8).await?;
            if page.is_empty() {
                break;
            }
            for e in page {
                if through.is_some_and(|n| e.pending || e.seq > n) {
                    break 'plan;
                }
                cursor = e.seq;
                if let Ok(delta) = crate::Delta::decode(&e.data, layout) {
                    for key in delta.joined_births() {
                        joins.insert(key, e.seq);
                    }
                }
            }
        }
        let mut all = Self::default();
        all.pass(layout, reader, 0, through, Some(&joins)).await?;
        // The handle already indexes the verified prefix on an incremental
        // refresh. Only hand back the part it asked us to append.
        all.confirmed.retain(|&seq| seq > after);
        // Matching keys may exist in another sharing period.
        all.model.release_retired(None, 0);
        for future in all.newer.values_mut() {
            future.release_retired(None, 0);
        }
        *self = all;
        Ok(())
    }

    async fn pass(
        &mut self,
        layout: &Layout,
        reader: &StreamReader,
        mut after: u64,
        through: Option<u64>,
        joins: Option<&BTreeMap<crate::model::Revision, u64>>,
    ) -> Result<bool> {
        loop {
            if through.is_some_and(|limit| after >= limit) {
                break;
            }
            let page = reader.read(after, 8).await?;
            if page.is_empty() {
                break;
            }
            for e in page {
                if through.is_some_and(|limit| e.pending || e.seq > limit) {
                    return Ok(true);
                }
                let generation = reader.generation_at(e.seq).ok_or(Error::InvalidChange)?;
                if let Err(err) = self.apply(layout, generation, &e) {
                    if joins.is_none()
                        && matches!(err, Error::MissingDependency)
                        && crate::Delta::decode(&e.data, layout)
                            .is_ok_and(|delta| delta.joined_births().next().is_some())
                    {
                        return Ok(false);
                    }
                    self.rejected.push(RejectedChange::from_error(&e, err)?);
                }
                let current = if generation == self.generation {
                    Some(&mut self.model)
                } else {
                    self.newer.get_mut(&generation)
                };
                if let Some(m) = current {
                    m.release_retired(joins, e.seq);
                }
                after = e.seq;
                if e.pending {
                    self.receipts.push(crate::receipts::Receipt::from_entry(&e));
                    self.pending += 1;
                } else {
                    self.confirmed.push(e.seq);
                }
            }
        }
        Ok(true)
    }
}

impl Database {
    /// Open a verified prefix, for example the state just before a grant.
    /// Inaccessible history is never reconstructed from later copies.
    pub async fn at(&self, through: u64) -> Result<Historical> {
        let reader = self.log.reader().await?;
        if through > reader.verified() {
            return Err(Error::Stale);
        }
        let mut state = Replay::default();
        state.read(&self.layout, &reader, 0, Some(through)).await?;
        self.historical(through, state)
    }
    pub(crate) fn historical(&self, through: u64, state: Replay) -> Result<Historical> {
        let layout = Layout::compile(self.schema())?;
        let view = Projection::build(&layout, &state.model)?;
        Ok(Historical {
            through,
            layout,
            view,
            rejected: state.rejected,
        })
    }

    /// The most recent history-free grant as seen by this handle.
    pub fn history_generation(&self) -> u32 {
        self.current
    }

    /// Last space sequence before a grant without history, or zero.
    pub fn history_floor(&self) -> u64 {
        self.floor
    }

    /// The visible state predates a grant without history. It is read-only
    /// until deliberately republished or an authorized current copy arrives.
    pub fn needs_publication(&self) -> bool {
        !self.model.seen.is_empty() && self.generation != self.current
    }

    /// This device can see a grant boundary but no rows or initial state.
    /// An existing database's earlier rows may still await publication.
    /// This is a hint, since a genuinely new name looks exactly the same.
    pub fn may_await_publication(&self) -> bool {
        self.current != 0 && self.model.seen.is_empty()
    }

    /// Number of already populated sharing periods after the private
    /// copy on screen. Publishing joins their data, never replaces it.
    pub fn newer_copies(&self) -> usize {
        self.newer.len()
    }

    /// Share only the visible, resolved SQL values with all current space
    /// members after a history-free grant. Never reissues schema, SQL,
    /// tombstones, old text operations or hidden alternatives. Call
    /// [Self::publish_schema] separately to opt in to interactive discovery.
    /// Returns false if there is no earlier copy to publish. If several
    /// grants took place, review the next copy before publishing again.
    pub async fn publish_current(&mut self) -> Result<bool> {
        self.recover().await?;
        if !self.needs_publication() {
            return Ok(false);
        }
        if self.pending != 0 {
            return Err(Error::Stale);
        }
        let bytes = baseline::publication(
            &self.layout,
            self.generation,
            self.current,
            &self.view.visible,
        )?;
        let mut next = self.replay();
        next.receive(&self.layout, self.current, self.log.device_id()?, &bytes)?;
        if next.generation == self.generation {
            return Err(Error::Stale);
        }
        let view = Projection::build(&self.layout, &next.model)?;
        self.enqueue(&bytes).await?;
        self.view = view;
        self.model = next.model;
        self.generation = next.generation;
        self.newer = next.newer;
        Ok(true)
    }

    /// Seed a new database with local SQL. Two independent devices creating
    /// the exact same initial state produce one logical baseline, so subsequent
    /// offline edits already have common ancestors. Empty seeds are allowed.
    /// Fails without saving anything if [crate::Schema::inspect] would.
    pub async fn initialize(&mut self, sql: &str) -> Result<()> {
        self.recover().await?;
        if !self.model.seen.is_empty() {
            return Err(Error::AlreadyInitialized);
        }
        let tx = self.view.db.conn.unchecked_transaction()?;
        self.view.db.batch(sql)?;
        if tx.is_autocommit() {
            return Err(Error::Constraint("Transaction was rolled back".into()));
        }
        self.view.db.validate_foreign_keys()?;
        let rows = self.view.db.read_all(&self.layout)?;
        let sequences = crate::sequence::read(&tx, &self.layout)?;
        tx.rollback()?;
        self.start_rows(&rows, &sequences).await
    }

    pub(crate) async fn start_rows(
        &mut self,
        rows: &Rows,
        sequences: &crate::sequence::Sequences,
    ) -> Result<()> {
        self.recover().await?;
        if !self.model.seen.is_empty() {
            return Err(Error::AlreadyInitialized);
        }
        self.schema().inspect()?;
        let bytes = baseline::encode(&self.layout, self.current, rows, sequences)?;
        self.start(&bytes).await
    }

    pub(crate) async fn start(&mut self, bytes: &[u8]) -> Result<()> {
        let mut model = Model::default();
        model.apply_event(&self.layout, self.log.device_id()?, self.current, bytes)?;
        let view = Projection::build(&self.layout, &model)?;
        self.enqueue(bytes).await?;
        self.model = model;
        self.view = view;
        self.generation = self.current;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Schema, sql::Engine};

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn each_publication_retires_only_its_exact_private_copy() {
        let schema = Schema::new("CREATE TABLE t(id TEXT PRIMARY KEY)");
        let layout = Layout::compile(&schema).unwrap();
        let rows = |v: &str| {
            let db = Engine::new(&schema.ddl).unwrap();
            db.one("INSERT INTO t VALUES(?)", [v], false).unwrap();
            db.read_all(&layout).unwrap()
        };
        let author = DeviceId([1; 16]);
        let mut replay = Replay::default();
        for (period, name) in [(0, "a"), (3, "b"), (4, "c")] {
            let bytes =
                baseline::encode(&layout, period, &rows(name), &Default::default()).unwrap();
            replay.receive(&layout, period, author, &bytes).unwrap();
        }
        assert_eq!(replay.generation, 0);
        assert_eq!(replay.newer.len(), 2);
        for (source, name, expect) in [(0, "wrong", 0), (0, "a", 3), (3, "b", 4)] {
            let bytes = baseline::publication(&layout, source, 4, &rows(name)).unwrap();
            replay.receive(&layout, 4, author, &bytes).unwrap();
            assert_eq!(replay.generation, expect);
        }
        assert_eq!(replay.model.rows.len(), 4);
        assert!(replay.newer.is_empty());
    }

    fn entry(seq: u64, data: Vec<u8>) -> Entry {
        Entry {
            seq,
            pending: false,
            account: fsync_proto::ids::AccountId([1; 32]),
            device: DeviceId([1; 16]),
            id: [seq as u8; 16],
            data,
            through: 0,
        }
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_publication_waits_for_enough_memory_to_compare_the_private_copy() {
        let layout = Layout::compile(&Schema::new("CREATE TABLE t(id TEXT PRIMARY KEY)")).unwrap();
        let db = Engine::new(&layout.schema.ddl).unwrap();
        db.batch("INSERT INTO t VALUES('a')").unwrap();
        let rows = db.read_all(&layout).unwrap();
        let mut replay = Replay::default();
        let private = baseline::encode(&layout, 0, &rows, &Default::default()).unwrap();
        replay.apply(&layout, 0, &entry(1, private)).unwrap();
        // The new period already has a copy, so only the comparison fails.
        let shared = baseline::encode(&layout, 2, &rows, &Default::default()).unwrap();
        replay.apply(&layout, 2, &entry(2, shared)).unwrap();
        let next = entry(3, baseline::publication(&layout, 0, 2, &rows).unwrap());
        // Its rows are known, so receiving it again only compares.
        let shared = replay.newer.get_mut(&2).unwrap();
        let known = shared
            .clone()
            .apply_event(&layout, next.device, 2, &next.data)
            .unwrap();
        shared.seen.insert(known);
        crate::projection::NO_MEMORY.set(true);
        let result = replay.apply(&layout, 2, &next);
        crate::projection::NO_MEMORY.set(false);
        let err = RejectedChange::from_error(&next, result.unwrap_err()).unwrap_err();
        assert!(matches!(err, Error::Sql(_)), "{err:?}");
        assert_eq!(replay.generation, 0);
        replay.apply(&layout, 2, &next).unwrap();
        assert_eq!(replay.generation, 2);
    }

    /// Replace the placeholder BLOB so that the event has the largest valid
    /// size. An open-ended list of 256 items saves one byte, which makes the
    /// canonical form too long.
    #[cfg(not(target_arch = "wasm32"))]
    fn inflate(mut data: Vec<u8>, list: &[u8], open: &[u8]) -> Vec<u8> {
        let find = |data: &[u8], part: &[u8]| {
            data.windows(part.len())
                .position(|w| w == part)
                .expect("known bytes")
        };
        let at = find(&data, list);
        data.splice(at..at + list.len(), open.iter().copied());
        data.push(0xff);
        let at = find(&data, b"\x44MARK");
        let size = fsync_client::streams::MAX_ENTRY_BYTES - data.len();
        let mut blob = vec![0x5a];
        blob.extend((size as u32).to_be_bytes());
        blob.resize(5 + size, 0);
        data.splice(at..at + 5, blob);
        assert_eq!(data.len(), fsync_client::streams::MAX_ENTRY_BYTES);
        data
    }

    // Holds several copies of 64 MiB, so leave it out of the browser suite.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn an_event_whose_canonical_form_is_too_long_is_rejected() {
        let layout = Layout::compile(&Schema::new(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, body BLOB)",
        ))
        .unwrap();
        let db = Projection::build(&layout, &Model::default()).unwrap();
        let author = DeviceId([1; 16]);
        let (_, delta) = crate::stage(&layout, &Model::default(), &db, author, |tx| {
            tx.batch(
                "WITH RECURSIVE r(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM r WHERE n<256)
                 INSERT INTO t SELECT n, CASE n WHEN 9 THEN CAST('MARK' AS BLOB) END FROM r",
            )
        })
        .unwrap();
        let change = delta.unwrap().encode().unwrap();
        let mut whole = Replay::default();
        whole.apply(&layout, 0, &entry(1, change.clone())).unwrap();
        let view = Projection::build(&layout, &whole.model).unwrap();
        let start = baseline::encode(&layout, 0, &view.visible, &Default::default()).unwrap();
        for data in [
            inflate(change.clone(), b"\x63ops\x99\x01\x00", b"\x63ops\x9f"),
            inflate(start, b"\xb9\x01\x00", b"\xbf"),
        ] {
            let mut replay = Replay::default();
            let faulty = entry(1, data);
            let err = replay.apply(&layout, 0, &faulty).unwrap_err();
            let rejected = RejectedChange::from_error(&faulty, err).unwrap();
            assert_eq!(rejected.reason, crate::Rejection::Invalid);
            assert!(replay.model.seen.is_empty());
            // Later events still apply.
            replay.apply(&layout, 0, &entry(2, change.clone())).unwrap();
            assert_eq!(replay.model.rows.len(), 256);
        }
    }
}
