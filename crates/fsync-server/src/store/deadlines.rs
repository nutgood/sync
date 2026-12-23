//! Durable due-time index. Typed puts append a due key in the same
//! transaction. Keys are just hints: deletion, renewal and backfill may
//! leave old entries. Recheck the current row in the acting transaction.
use super::{
    Dir, K, KeyRange, KeyReader, MetaStore, StoreError, Table, WriteTx, run_read, run_write,
    tables::MapTable,
};
use crate::Ms;
use serde::{Serialize, de::DeserializeOwned};
use std::sync::Arc;

pub(crate) mod wake;

pub(crate) const PAGE: usize = 512;
const IMPORT: usize = 24;
const WRITE: usize = 12;

fn key(table: Table, row: &[u8], at: Ms) -> Vec<u8> {
    K::new().id(&[table.id()]).ms(at).id(row).into_vec()
}

pub fn schedule(
    tx: &mut (impl WriteTx + ?Sized),
    table: Table,
    row: &[u8],
    at: Ms,
) -> Result<(), StoreError> {
    tx.put(Table::Due, &key(table, row, at), &[])
}

pub struct Due {
    pub index: Vec<u8>,
    pub row: Vec<u8>,
    pub deadline: Ms,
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
    let marker = [0, t.table.id()];
    loop {
        let Some((entries, next)) = run_read(db.clone(), move |tx| {
            let start = tx.get(Table::Due, &marker)?;
            let range = match start.as_deref() {
                None => KeyRange::all(),
                Some([]) => return Ok::<_, StoreError>(None),
                Some(k) => KeyRange::after(k),
            };
            let page = t.scan(tx, range, PAGE, Dir::Asc)?;
            let next = if page.len() == PAGE {
                page.last().unwrap().0.clone()
            } else {
                Vec::new()
            };
            let entries = page
                .into_iter()
                .filter_map(|(k, v)| t.due(&v).map(|at| key(t.table, &k, at)))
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

/// Markers start with zero. Every table id is nonzero.
pub async fn page(db: &Arc<dyn MetaStore>, table: Table, now: Ms) -> Result<Vec<Due>, StoreError> {
    page_after(db, table, now, None).await
}

/// The page following index entry `after`, for passes which leave failed or
/// renewed entries behind instead of draining from the front.
async fn page_after(
    db: &Arc<dyn MetaStore>,
    table: Table,
    now: Ms,
    after: Option<Vec<u8>>,
) -> Result<Vec<Due>, StoreError> {
    run_read(db.clone(), move |tx| {
        let start = [table.id()];
        let end = key(table, &[], now.saturating_add(1));
        let mut range = KeyRange::between(&start, &end);
        if let Some(k) = &after {
            range = range.with_start(std::ops::Bound::Excluded(k));
        }
        let mut out = Vec::new();
        for (index, _) in tx.scan(Table::Due, range, PAGE, Dir::Asc)? {
            let mut reader = KeyReader::new(Table::Due, &index[1..]);
            let deadline = reader.ms()?;
            let row = reader.rest().to_vec();
            out.push(Due {
                index,
                row,
                deadline,
            });
        }
        Ok(out)
    })
    .await
}

/// Reclaim expiring records. Selecting candidates is read-only. Each write
/// group covers only the indexed entries, the rows and optional reverse keys.
pub async fn expire<V, F>(
    db: &Arc<dyn MetaStore>,
    t: MapTable<V>,
    now: Ms,
    remove: F,
) -> Result<u64, StoreError>
where
    V: Serialize + DeserializeOwned + 'static,
    F: Fn(&mut dyn WriteTx, &[u8], &V) -> Result<(), StoreError> + Send + Copy + 'static,
{
    backfill(db, t).await?;
    let mut count = 0;
    loop {
        let entries = page(db, t.table, now).await?;
        let full = entries.len() == PAGE;
        let mut rest = entries.into_iter();
        while rest.len() > 0 {
            let part = rest.by_ref().take(WRITE).collect::<Vec<_>>();
            count += run_write(db.clone(), move |tx| {
                tx.prefetch_for_update(
                    &mut part
                        .iter()
                        .flat_map(|e| [(Table::Due, e.index.clone()), (t.table, e.row.clone())]),
                )?;
                let mut count = 0;
                for e in &part {
                    if let Some(row) = t.get(tx, &e.row)?
                        && t.due(&row) == Some(e.deadline)
                    {
                        remove(tx, &e.row, &row)?;
                        t.delete(tx, &e.row)?;
                        count += 1;
                    }
                    tx.delete(Table::Due, &e.index)?;
                }
                Ok::<_, StoreError>(count)
            })
            .await?;
        }
        if !full {
            return Ok(count);
        }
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
    use std::ops::Bound;
    let mut count = 0;
    loop {
        let until = end.clone();
        let keys = run_read(db.clone(), move |tx| {
            let range = KeyRange::new(Bound::Unbounded, Bound::Excluded(&until));
            index.scan_keys(tx, range, PAGE, Dir::Asc)
        })
        .await?;
        let full = keys.len() == PAGE;
        for batch in keys.chunks(group) {
            let items = batch
                .iter()
                .map(|k| Ok((k.clone(), decode(k)?)))
                .collect::<Result<Vec<_>, StoreError>>()?;
            count +=
                run_write(db.clone(), move |tx| {
                    tx.prefetch_for_update(&mut items.iter().flat_map(|(k, d)| {
                        std::iter::once((index.table, k.clone())).chain(rows(d))
                    }))?;
                    let mut n = 0;
                    for (k, d) in &items {
                        if index.exists(tx, k)? {
                            n += u64::from(act(tx, d)?);
                            index.delete(tx, k)?;
                        }
                    }
                    Ok::<_, StoreError>(n)
                })
                .await?;
        }
        if !full {
            return Ok(count);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{
        SqliteStore,
        tables::{self, LeaseRow},
    };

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
        assert_eq!(expire(&db, table, 999, |_, _, _| Ok(())).await.unwrap(), 1);
        assert_eq!(
            expire(&db, table, 1000, |_, _, _| Ok(())).await.unwrap(),
            647
        );
        assert!(page(&db, Table::Lease, 1000).await.unwrap().is_empty());
        assert_eq!(expire(&db, table, 1999, |_, _, _| Ok(())).await.unwrap(), 0);
        assert_eq!(expire(&db, table, 2000, |_, _, _| Ok(())).await.unwrap(), 1);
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
