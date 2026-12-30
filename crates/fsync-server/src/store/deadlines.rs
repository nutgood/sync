//! Durable due-time index. Typed puts append a due key in the same
//! transaction. Keys are just hints: deletion, renewal and backfill may
//! leave old entries. Recheck the current row in the acting transaction.
use super::{
    Dir, K, KeyRange, KeyReader, MetaStore, StoreError, Table, WriteTx, run_read, run_write,
    tables::MapTable,
};
use crate::Ms;
use serde::{Serialize, de::DeserializeOwned};
use std::collections::HashMap;
use std::ops::Bound;
use std::sync::Arc;

pub(crate) mod wake;

pub(crate) const PAGE: usize = 512;
const IMPORT: usize = 24;
const WRITE: usize = 12;

fn key(table: Table, row: &[u8], at: Ms) -> Vec<u8> {
    K::new().id(&[table.id()]).ms(at).id(row).into_vec()
}

fn marker(table: Table) -> [u8; 2] {
    [0, table.id()]
}

pub fn schedule(
    tx: &mut (impl WriteTx + ?Sized),
    table: Table,
    row: &[u8],
    at: Ms,
) -> Result<(), StoreError> {
    tx.put(Table::Due, &key(table, row, at), &[])
}

/// Remove a row and its current hint when the caller already holds the
/// row in this write transaction. Older hints are still safe to sweep.
pub(crate) fn delete_indexed<V: Serialize + DeserializeOwned>(
    tx: &mut dyn WriteTx,
    table: MapTable<V>,
    row: &[u8],
    value: &V,
) -> Result<(), StoreError> {
    table.delete(tx, row)?;
    if let Some(at) = table.due(value) {
        tx.delete(Table::Due, &key(table.table, row, at))?;
    }
    Ok(())
}

#[derive(Clone)]
pub struct Due {
    pub index: Vec<u8>,
    pub row: Vec<u8>,
    pub deadline: Ms,
}

impl Due {
    fn decode(index: Vec<u8>) -> Result<Self, StoreError> {
        let mut reader = KeyReader::new(Table::Due, index.get(1..).unwrap_or_default());
        let deadline = reader.ms()?;
        let row = reader.rest().to_vec();
        Ok(Self {
            index,
            row,
            deadline,
        })
    }

    /// Check the current deadline in the acting transaction. A zero hint
    /// can also represent an unreadable primary row found during backfill.
    /// After repair, schedule its real deadline before deleting that hint.
    fn matches<V: Serialize + DeserializeOwned>(
        &self,
        tx: &mut dyn WriteTx,
        t: MapTable<V>,
    ) -> Result<Option<V>, StoreError> {
        let current = t.get(tx, &self.row)?;
        let due = current.as_ref().and_then(|r| t.due(r));
        if due == Some(self.deadline) {
            return Ok(current);
        }
        if self.deadline == 0
            && let Some(at) = due
        {
            schedule(tx, t.table, &self.row, at)?;
        }
        Ok(None)
    }
}

/// A fixed upper bound and an exclusive lower bound. Always advance past
/// deferred work. Never delete an unreadable key to make progress.
struct Pass {
    table: Table,
    start: Bound<Vec<u8>>,
    end: Vec<u8>,
    finished: bool,
}

impl Pass {
    fn due(table: Table, now: Ms) -> Self {
        Self {
            table: Table::Due,
            start: Bound::Included(vec![table.id()]),
            end: key(table, &[], now.saturating_add(1)),
            finished: false,
        }
    }
    async fn next(&mut self, db: &Arc<dyn MetaStore>) -> Result<Vec<Vec<u8>>, StoreError> {
        if self.finished {
            return Ok(Vec::new());
        }
        let start = std::mem::replace(&mut self.start, Bound::Unbounded);
        let end = self.end.clone();
        let table = self.table;
        let keys = run_read(db.clone(), move |tx| {
            let lower = start.as_ref().map(Vec::as_slice);
            let range = KeyRange::new(lower, Bound::Excluded(&end));
            Ok::<_, StoreError>(
                tx.scan(table, range, PAGE, Dir::Asc)?
                    .into_iter()
                    .map(|(k, _)| k)
                    .collect::<Vec<_>>(),
            )
        })
        .await?;
        self.finished = keys.len() < PAGE;
        if let Some(last) = keys.last() {
            self.start = Bound::Excluded(last.clone());
        }
        Ok(keys)
    }

    async fn batches(
        mut self,
        db: &Arc<dyn MetaStore>,
        size: usize,
        act: impl Fn(&mut dyn WriteTx, &[Vec<u8>]) -> Result<u64, StoreError> + Send + Copy + 'static,
    ) -> Result<u64, StoreError> {
        let mut count = 0;
        let mut failed = None;
        let mut consecutive = 0;
        while !self.finished {
            let page = self.next(db).await?;
            for batch in page.chunks(size) {
                let mut pending = vec![batch];
                while let Some(keys) = pending.pop() {
                    let group = keys.to_vec();
                    match run_write(db.clone(), move |tx| act(tx, &group)).await {
                        Ok(n) => {
                            count += n;
                            consecutive = 0;
                        }
                        Err(
                            StoreError::Corrupt { .. }
                            | StoreError::TooLarge
                            | StoreError::Conflict,
                        ) if keys.len() > 1 => {
                            // Isolate one bad item. Do not retry the offending
                            // row once per level of a binary split on conflict.
                            pending.extend(keys.rchunks(1));
                        }
                        Err(
                            error @ (StoreError::Corrupt { .. }
                            | StoreError::TooLarge
                            | StoreError::Conflict),
                        ) => {
                            if matches!(error, StoreError::Conflict) {
                                consecutive += 1;
                                if consecutive >= 8 {
                                    return Err(error);
                                }
                            }
                            failed.get_or_insert(error);
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
        }
        failed.map_or(Ok(count), Err)
    }
}

/// Multi-transaction work (account reset and space purge) must do its own
/// final deadline check. Failures retain their index entry for the next
/// pass, without preventing progress on the following pages.
pub(crate) async fn visit<V, F>(
    db: &Arc<dyn MetaStore>,
    t: MapTable<V>,
    now: Ms,
    act: impl Fn(Due) -> F,
) -> Result<u64, crate::ApiError>
where
    V: Serialize + DeserializeOwned + 'static,
    F: Future<Output = Result<u64, crate::ApiError>>,
{
    let mut pass = Pass::due(t.table, now);
    let mut count = 0;
    let mut failed = None;
    let mut streak = 0;
    while !pass.finished {
        for key in pass.next(db).await? {
            let work = async {
                let e = Due::decode(key)?;
                if e.deadline == 0 {
                    let probe = e.clone();
                    let valid = run_write(db.clone(), move |tx| {
                        if probe.matches(tx, t)?.is_some() {
                            return Ok::<_, StoreError>(true);
                        }
                        tx.delete(Table::Due, &probe.index)?;
                        Ok(false)
                    })
                    .await?;
                    if !valid {
                        return Ok(0);
                    }
                }
                act(e).await
            };
            match work.await {
                Ok(n) => {
                    count += n;
                    streak = 0;
                }
                Err(error) => {
                    streak += 1;
                    if streak >= 32 {
                        return Err(error);
                    }
                    failed.get_or_insert(error);
                }
            }
        }
    }
    failed.map_or(Ok(count), Err)
}

/// Store the last covered source key. A concurrent backfill may already
/// be further ahead. Never overwrite its progress with an earlier cursor.
pub(crate) async fn advance(
    db: &Arc<dyn MetaStore>,
    marker: [u8; 2],
    next: Vec<u8>,
) -> Result<(), StoreError> {
    run_write(db.clone(), move |tx| {
        if let Some(previous) = tx.get(Table::Due, &marker)?
            && (previous.is_empty() || (!next.is_empty() && previous >= next))
        {
            return Ok(());
        }
        tx.put(Table::Due, &marker, &next)
    })
    .await
}

/// Upgrade existing databases incrementally. A marker with an empty
/// value means the table has been covered once. New inserts behind the
/// cursor already maintain the index. If interrupted, at most one page
/// needs replay. No cursor or table scan takes a write-range lock.
pub async fn backfill<V>(db: &Arc<dyn MetaStore>, t: MapTable<V>) -> Result<(), StoreError>
where
    V: Serialize + DeserializeOwned + 'static,
{
    let marker = marker(t.table);
    loop {
        let Some((entries, next)) = run_read(db.clone(), move |tx| {
            let start = tx.get(Table::Due, &marker)?;
            let range = match start.as_deref() {
                None => KeyRange::all(),
                Some([]) => return Ok::<_, StoreError>(None),
                Some(k) => KeyRange::after(k),
            };
            let page = tx.scan(t.table, range, PAGE, Dir::Asc)?;
            let next = if page.len() == PAGE {
                page.last().unwrap().0.clone()
            } else {
                Vec::new()
            };
            let entries = page
                .into_iter()
                .filter_map(|(k, v)| {
                    // Schedule undecodable old rows immediately. The expiry
                    // transaction keeps reporting and retaining those hints
                    // until the operator repairs the row.
                    let at = match super::tables::decode_row(t.table, &v) {
                        Ok(row) => t.due(&row),
                        Err(_) => Some(0),
                    };
                    at.map(|at| key(t.table, &k, at))
                })
                .collect::<Vec<_>>();
            Ok(Some((entries, next)))
        })
        .await?
        else {
            return Ok(());
        };
        let finished = next.is_empty();
        for part in entries.chunks(IMPORT) {
            let part = part.to_vec();
            run_write(db.clone(), move |tx| {
                tx.prefetch_for_update(&mut part.iter().map(|k| (Table::Due, k.clone())))?;
                for k in &part {
                    tx.put(Table::Due, k, &[])?;
                }
                Ok::<_, StoreError>(())
            })
            .await?;
        }
        advance(db, marker, next).await?;
        if finished {
            return Ok(());
        }
    }
}

#[cfg(test)]
async fn page(db: &Arc<dyn MetaStore>, table: Table, now: Ms) -> Result<Vec<Due>, StoreError> {
    Pass::due(table, now)
        .next(db)
        .await?
        .into_iter()
        .map(Due::decode)
        .collect()
}

/// Read the upgrade cursors and the front of each queue in one snapshot.
/// A missing table needs its own backfill check. A covered table with no
/// key (or a future first key) needs no further work this pass.
pub(crate) struct ExpiryQueues<'a> {
    db: &'a Arc<dyn MetaStore>,
    now: Ms,
    first: HashMap<Table, Option<Vec<u8>>>,
}

impl<'a> ExpiryQueues<'a> {
    pub(crate) async fn prepare(
        db: &'a Arc<dyn MetaStore>,
        now: Ms,
        tables: &'static [Table],
    ) -> Self {
        let first = run_read(db.clone(), move |tx| {
            tx.prefetch(&mut tables.iter().map(|&t| (Table::Due, marker(t).to_vec())))?;
            let prefixes: Vec<_> = tables.iter().map(|t| vec![t.id()]).collect();
            let pages = tx.prefix_keys(Table::Due, &prefixes, 1)?;
            let mut first = HashMap::new();
            for (&t, page) in tables.iter().zip(pages) {
                if tx.get(Table::Due, &marker(t))?.as_deref() == Some(&[]) {
                    first.insert(t, page.into_iter().next());
                }
            }
            Ok::<_, StoreError>(first)
        })
        .await
        // If the shared read fails, try each queue independently. A bad
        // queue must still report its error without starving the others.
        .unwrap_or_default();
        Self { db, now, first }
    }

    /// Scan and lock only the due entries. Renewals between the snapshot
    /// and this pass are checked against the current primary row.
    pub(crate) async fn expire<V, F>(&self, t: MapTable<V>, remove: F) -> Result<u64, StoreError>
    where
        V: Serialize + DeserializeOwned + 'static,
        F: Fn(&mut dyn WriteTx, &[u8], &V) -> Result<(), StoreError> + Send + Copy + 'static,
    {
        let db = self.db;
        let pass = Pass::due(t.table, self.now);
        match self.first.get(&t.table) {
            Some(Some(key)) if key < &pass.end => {}
            Some(_) => return Ok(0),
            None => backfill(db, t).await?,
        }
        pass.batches(db, WRITE, move |tx, keys| {
            let entries = keys
                .iter()
                .cloned()
                .map(Due::decode)
                .collect::<Result<Vec<_>, _>>()?;
            tx.prefetch_for_update(
                &mut entries
                    .iter()
                    .flat_map(|e| [(Table::Due, e.index.clone()), (t.table, e.row.clone())]),
            )?;
            let mut count = 0;
            for e in entries {
                if let Some(row) = e.matches(tx, t)? {
                    remove(tx, &e.row, &row)?;
                    t.delete(tx, &e.row)?;
                    count += 1;
                }
                tx.delete(Table::Due, &e.index)?;
            }
            Ok(count)
        })
        .await
    }
}

type IndexRows<K, const N: usize> = fn(&K) -> [(Table, Vec<u8>); N];

/// Drain a time-ordered secondary index. A read-only snapshot supplies
/// candidates. The index and each small group of primary records are then
/// locked together. A renewal can remove the candidate between transactions,
/// so check both the entry here and the primary deadline in `act`.
pub(crate) async fn drain_index<K: Send + 'static, const N: usize>(
    db: &Arc<dyn MetaStore>,
    index: MapTable<super::tables::Empty>,
    end: Vec<u8>,
    group: usize,
    decode: fn(&[u8]) -> Result<K, StoreError>,
    rows: IndexRows<K, N>,
    act: impl Fn(&mut dyn WriteTx, &K) -> Result<bool, StoreError> + Send + Copy + 'static,
) -> Result<u64, StoreError> {
    Pass {
        table: index.table,
        start: Bound::Unbounded,
        end,
        finished: false,
    }
    .batches(db, group, move |tx, keys| {
        let items = keys
            .iter()
            .map(|k| Ok((k, decode(k)?)))
            .collect::<Result<Vec<_>, StoreError>>()?;
        tx.prefetch_for_update(
            &mut items
                .iter()
                .flat_map(|(k, d)| std::iter::once((index.table, (*k).clone())).chain(rows(d))),
        )?;
        let mut n = 0;
        for (k, d) in items {
            if index.exists(tx, k)? {
                n += u64::from(act(tx, &d)?);
                index.delete(tx, k)?;
            }
        }
        Ok(n)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{
        SqliteStore,
        tables::{self, LeaseRow},
    };

    async fn expire_leases(db: &Arc<dyn MetaStore>, now: Ms) -> Result<u64, StoreError> {
        ExpiryQueues::prepare(db, now, &[Table::Session, Table::Lease])
            .await
            .expire(tables::lease::T, |_, _, _| Ok(()))
            .await
    }

    async fn exercise(db: Arc<dyn MetaStore>) {
        let table = tables::lease::T;
        let lease = LeaseRow {
            lease_id: "held".into(),
            account_id: [1; 32],
            device_id: [3; 16],
            expires_ms: 1000,
        };
        // Simulate an existing deployment predating the secondary index.
        let bytes = tables::encode_row(table.table, &lease).unwrap();
        run_write(db.clone(), move |tx| {
            for i in 0..650u128 {
                tx.put(Table::Lease, &i.to_be_bytes(), &bytes)?;
            }
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
        backfill(&db, table).await.unwrap();
        assert_eq!(page(&db, Table::Lease, 1000).await.unwrap().len(), PAGE);
        // Renew, delete and insert behind the finished cursor. The old
        // index entry must never remove a newer lease at the same key.
        run_write(db.clone(), move |tx| {
            let mut row = lease.clone();
            row.expires_ms = 2000;
            table.put(tx, &5u128.to_be_bytes(), &row)?;
            table.delete(tx, &6u128.to_be_bytes())?;
            row.expires_ms = 999;
            table.put(tx, &7u128.to_be_bytes(), &row)
        })
        .await
        .unwrap();
        assert_eq!(expire_leases(&db, 999).await.unwrap(), 1);
        assert_eq!(expire_leases(&db, 1000).await.unwrap(), 647);
        assert!(page(&db, Table::Lease, 1000).await.unwrap().is_empty());
        assert_eq!(expire_leases(&db, 1999).await.unwrap(), 0);
        assert_eq!(expire_leases(&db, 2000).await.unwrap(), 1);
        assert!(page(&db, Table::Lease, 2000).await.unwrap().is_empty());

        // Exercise paging on an existing secondary index. One key was
        // reused before the sweep. Its old hint must leave the new reply.
        use tables::{Empty, IdemRow, idem, idem_expiry};
        run_write(db.clone(), |tx| {
            for i in 0..=PAGE {
                let scope = format!("a:{i}");
                let at_ms = if i == PAGE { 2000 } else { 1000 };
                let reply = IdemRow {
                    req_hash: [4; 32],
                    status: 201,
                    content_type: "text/plain".into(),
                    body: b"saved".to_vec(),
                    at_ms,
                };
                idem::T.put(tx, &idem::key(&scope, "test"), &reply)?;
                idem_expiry::T.put(tx, &idem_expiry::key(1000, &scope, "test"), &Empty {})?;
                if at_ms > 1000 {
                    idem_expiry::T.put(tx, &idem_expiry::key(at_ms, &scope, "test"), &Empty {})?;
                }
            }
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
        use crate::{DAY, idempotency::sweep};
        assert_eq!(sweep(&db, DAY + 999).await.unwrap(), 0);
        assert_eq!(sweep(&db, DAY + 1000).await.unwrap(), PAGE as u64);
        assert_eq!(sweep(&db, DAY + 1001).await.unwrap(), 0);
        assert_eq!(sweep(&db, DAY + 2000).await.unwrap(), 1);
        faults(db).await;
    }

    /// Cover a bad legacy value, a broken hint and a valid page after both.
    async fn faults(db: Arc<dyn MetaStore>) {
        use crate::store::tables::{Empty, idem_expiry};
        let table = tables::lease::T;
        let bad = [Table::Lease.id()];
        let row = LeaseRow {
            lease_id: "held".into(),
            account_id: [1; 32],
            device_id: [3; 16],
            expires_ms: 30,
        };
        let data = tables::encode_row(table.table, &row).unwrap();
        run_write(db.clone(), move |tx| {
            tx.delete(Table::Due, &[0, Table::Lease.id()])?;
            tx.put(Table::Due, &bad, &[])?;
            tx.put(Table::Lease, b"broken", &[0xff])?;
            for i in 0..=PAGE as u32 {
                tx.put(Table::Lease, &i.to_be_bytes(), &data)?;
                idem_expiry::T.put(
                    tx,
                    &idem_expiry::key(10, &format!("acct-{i}"), "op"),
                    &Empty {},
                )?;
            }
            // Sort before all valid entries. This is too short to decode.
            tx.put(idem_expiry::TABLE, &[0], &[])
        })
        .await
        .unwrap();
        assert!(matches!(
            expire_leases(&db, 30).await,
            Err(StoreError::Corrupt { .. })
        ));
        assert!(matches!(
            crate::idempotency::sweep(&db, crate::DAY + 10).await,
            Err(StoreError::Corrupt { .. })
        ));
        run_write(db.clone(), move |tx| {
            assert_eq!(
                tx.scan(Table::Lease, KeyRange::all(), 2, Dir::Asc)?,
                [(b"broken".to_vec(), vec![0xff])]
            );
            assert_eq!(
                tx.scan(idem_expiry::TABLE, KeyRange::all(), 2, Dir::Asc)?,
                [(vec![0], vec![])]
            );
            assert_eq!(tx.get(Table::Due, &[0, Table::Lease.id()])?, Some(vec![]));
            assert!(
                tx.get(Table::Due, &key(Table::Lease, b"broken", 0))?
                    .is_some()
            );
            assert!(tx.get(Table::Due, &bad)?.is_some());
            tx.delete(Table::Due, &bad)?;
            tx.delete(idem_expiry::TABLE, &[0])?;
            // Repair without rewriting the index. The next pass must
            // recover the real deadline and leave the renewed lease intact.
            let mut renewed = row.clone();
            renewed.expires_ms = 80;
            tx.put(
                Table::Lease,
                b"broken",
                &tables::encode_row(Table::Lease, &renewed)?,
            )
        })
        .await
        .unwrap();
        assert_eq!(expire_leases(&db, 79).await.unwrap(), 0);
        let due = page(&db, Table::Lease, 80).await.unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].deadline, 80);
        assert_eq!(expire_leases(&db, 80).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn existing_sqlite_rows_and_stale_deadlines() {
        let dir = tempfile::tempdir().unwrap();
        exercise(Arc::new(SqliteStore::open(dir.path().join("db")).unwrap())).await;
    }

    #[tokio::test]
    #[ignore = "requires empty disposable PostgreSQL"]
    async fn existing_postgres_rows_and_stale_deadlines() {
        let db = tokio::task::spawn_blocking(|| {
            crate::store::PostgresStore::open(&crate::store::DatabaseConfig {
                url_file: Some(
                    std::env::var_os("FSYNC_TEST_DATABASE_URL_FILE")
                        .unwrap()
                        .into(),
                ),
                ca_file: std::env::var_os("FSYNC_TEST_DATABASE_CA_FILE").map(Into::into),
                ..Default::default()
            })
            .unwrap()
        })
        .await
        .unwrap();
        exercise(Arc::new(db)).await;
    }
}
