//! `LocalStore` conformance suite (client.md C-2.4).
//!
//! Every check takes an empty store and returns `Err` with a description on the first
//! deviation from the C-2.4 contract. [`run_all`] runs them all, each on a fresh store from
//! the factory. The suite is run in this crate against [`FileStore`](crate::FileStore) and
//! `fsync_client::MemoryStore`; other hosts can run it against their own stores.

use fsync_client::{BlobKind, LocalStore, StoreError, TableId, WriteBatch};

/// A failed conformance check.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{check}: {detail}")]
pub struct ConformanceFailure {
    /// The check's name.
    pub check: &'static str,
    /// What went wrong.
    pub detail: String,
}

type R = Result<(), ConformanceFailure>;

fn fail(check: &'static str, detail: impl Into<String>) -> ConformanceFailure {
    ConformanceFailure {
        check,
        detail: detail.into(),
    }
}

trait Ctx<T> {
    fn ctx(self, check: &'static str) -> Result<T, ConformanceFailure>;
}

impl<T> Ctx<T> for Result<T, StoreError> {
    fn ctx(self, check: &'static str) -> Result<T, ConformanceFailure> {
        self.map_err(|e| fail(check, format!("store error: {e}")))
    }
}

/// `ensure!(cond, "format", args..)`: fails the check named by the caller's `const C`.
macro_rules! ensure {
    ($cond:expr, $($fmt:tt)+) => {
        if !$cond {
            return Err(fail(C, format!($($fmt)+)));
        }
    };
}

const T0: TableId = TableId(0);
const T1: TableId = TableId(1);
const T2: TableId = TableId(2);
const TMAX: TableId = TableId(255);

fn keys(rows: &[(Vec<u8>, Vec<u8>)]) -> Vec<Vec<u8>> {
    rows.iter().map(|(k, _)| k.clone()).collect()
}

/// Every check, run on a fresh store each. Returns the number of checks run.
pub async fn run_all<S, F>(mut fresh: F) -> Result<usize, ConformanceFailure>
where
    S: LocalStore,
    F: FnMut() -> S,
{
    get_absent(&fresh()).await?;
    put_get_overwrite(&fresh()).await?;
    tables_isolated(&fresh()).await?;
    scan_bytewise_order(&fresh()).await?;
    scan_bounds_and_limits(&fresh()).await?;
    commit_ops_in_order(&fresh()).await?;
    delete_range_semantics(&fresh()).await?;
    noop_commits(&fresh()).await?;
    empty_key_and_value(&fresh()).await?;
    large_values(&fresh()).await?;
    paged_scan(&fresh()).await?;
    blob_roundtrip(&fresh()).await?;
    blob_kinds_isolated(&fresh()).await?;
    blob_idempotent(&fresh()).await?;
    blob_list_all(&fresh()).await?;
    Ok(15)
}

/// C-2.4: an absent key reads `None`; an empty table scans empty.
pub async fn get_absent<S: LocalStore>(s: &S) -> R {
    const C: &str = "get_absent";
    ensure!(
        s.get(T1, b"x").await.ctx(C)?.is_none(),
        "absent key read Some"
    );
    ensure!(
        s.scan(T1, b"", None, usize::MAX).await.ctx(C)?.is_empty(),
        "empty table scanned non-empty"
    );
    Ok(())
}

/// C-2.4: a committed value is read back; a later put replaces it.
pub async fn put_get_overwrite<S: LocalStore>(s: &S) -> R {
    const C: &str = "put_get_overwrite";
    let mut b = WriteBatch::default();
    b.put(T1, b"k".to_vec(), b"v1".to_vec());
    s.commit(b).await.ctx(C)?;
    ensure!(
        s.get(T1, b"k").await.ctx(C)? == Some(b"v1".to_vec()),
        "value not read back"
    );
    let mut b = WriteBatch::default();
    b.put(T1, b"k".to_vec(), b"v2".to_vec());
    s.commit(b).await.ctx(C)?;
    ensure!(
        s.get(T1, b"k").await.ctx(C)? == Some(b"v2".to_vec()),
        "overwrite not visible"
    );
    Ok(())
}

/// C-2.4: tables are independent key spaces; scans never cross a table boundary.
pub async fn tables_isolated<S: LocalStore>(s: &S) -> R {
    const C: &str = "tables_isolated";
    let mut b = WriteBatch::default();
    for (i, t) in [T0, T1, T2, TMAX].into_iter().enumerate() {
        b.put(t, b"same".to_vec(), vec![i as u8]);
        b.put(t, vec![0xff; 4], vec![i as u8]);
    }
    s.commit(b).await.ctx(C)?;
    for (i, t) in [T0, T1, T2, TMAX].into_iter().enumerate() {
        ensure!(
            s.get(t, b"same").await.ctx(C)? == Some(vec![i as u8]),
            "table {} sees another table's value",
            t.0
        );
        let rows = s.scan(t, b"", None, usize::MAX).await.ctx(C)?;
        ensure!(rows.len() == 2, "table {} scanned {} rows", t.0, rows.len());
        ensure!(
            rows.iter().all(|(_, v)| v == &vec![i as u8]),
            "scan of table {} crossed into another table",
            t.0
        );
    }
    let mut b = WriteBatch::default();
    b.delete(T1, b"same".to_vec());
    s.commit(b).await.ctx(C)?;
    ensure!(
        s.get(T2, b"same").await.ctx(C)?.is_some(),
        "delete in one table removed another table's key"
    );
    Ok(())
}

/// C-2.4: scans ascend by unsigned key bytes; a prefix sorts before its extensions.
pub async fn scan_bytewise_order<S: LocalStore>(s: &S) -> R {
    const C: &str = "scan_bytewise_order";
    let ks: Vec<Vec<u8>> = vec![
        vec![0xff],
        vec![0x00],
        vec![],
        vec![0x01, 0x00],
        vec![0x01],
        vec![0x80],
        vec![0x7f, 0xff, 0xff],
        vec![0x00, 0x00],
    ];
    let mut b = WriteBatch::default();
    for k in &ks {
        b.put(T1, k.clone(), k.clone());
    }
    s.commit(b).await.ctx(C)?;
    let mut want = ks.clone();
    want.sort();
    let rows = s.scan(T1, b"", None, usize::MAX).await.ctx(C)?;
    ensure!(keys(&rows) == want, "order {:?} != {:?}", keys(&rows), want);
    ensure!(
        rows.iter().all(|(k, v)| k == v),
        "values do not follow their keys"
    );
    Ok(())
}

/// C-2.4: `[start, end)` bounds, `end = None` to the end of the table, `limit`.
pub async fn scan_bounds_and_limits<S: LocalStore>(s: &S) -> R {
    const C: &str = "scan_bounds_and_limits";
    let mut b = WriteBatch::default();
    for i in 0u8..10 {
        b.put(T1, vec![i], vec![i]);
    }
    b.put(T2, vec![5], vec![50]);
    s.commit(b).await.ctx(C)?;
    let k = |r: Vec<(Vec<u8>, Vec<u8>)>| r.into_iter().map(|(k, _)| k[0]).collect::<Vec<u8>>();
    ensure!(
        k(s.scan(T1, &[3], Some(&[6]), usize::MAX).await.ctx(C)?) == vec![3, 4, 5],
        "half-open range wrong"
    );
    ensure!(
        k(s.scan(T1, &[8], None, usize::MAX).await.ctx(C)?) == vec![8, 9],
        "open-ended range wrong"
    );
    ensure!(
        k(s.scan(T1, &[2, 0], Some(&[4, 0]), usize::MAX)
            .await
            .ctx(C)?)
            == vec![3, 4],
        "bounds between keys wrong"
    );
    ensure!(
        k(s.scan(T1, &[], None, 3).await.ctx(C)?) == vec![0, 1, 2],
        "limit not applied from the start"
    );
    ensure!(
        s.scan(T1, &[], None, 0).await.ctx(C)?.is_empty(),
        "limit 0 returned rows"
    );
    ensure!(
        s.scan(T1, &[6], Some(&[3]), usize::MAX)
            .await
            .ctx(C)?
            .is_empty(),
        "inverted range returned rows"
    );
    ensure!(
        s.scan(T1, &[4], Some(&[4]), usize::MAX)
            .await
            .ctx(C)?
            .is_empty(),
        "empty range returned rows"
    );
    ensure!(
        s.scan(T1, &[20], None, usize::MAX).await.ctx(C)?.is_empty(),
        "start beyond the last key returned rows"
    );
    Ok(())
}

/// C-2.4: ops of one commit apply in order.
pub async fn commit_ops_in_order<S: LocalStore>(s: &S) -> R {
    const C: &str = "commit_ops_in_order";
    let mut b = WriteBatch::default();
    b.put(T1, b"a".to_vec(), b"1".to_vec());
    b.delete(T1, b"a".to_vec());
    b.delete(T1, b"b".to_vec());
    b.put(T1, b"b".to_vec(), b"2".to_vec());
    b.put(T1, b"c".to_vec(), b"x".to_vec());
    b.put(T1, b"c".to_vec(), b"3".to_vec());
    s.commit(b).await.ctx(C)?;
    ensure!(
        s.get(T1, b"a").await.ctx(C)?.is_none(),
        "put then delete left the key"
    );
    ensure!(
        s.get(T1, b"b").await.ctx(C)? == Some(b"2".to_vec()),
        "delete then put lost the key"
    );
    ensure!(
        s.get(T1, b"c").await.ctx(C)? == Some(b"3".to_vec()),
        "the last put did not win"
    );
    Ok(())
}

/// C-2.4: `DeleteRange` removes `start <= k < end` of its table only, including keys put
/// earlier in the same batch; puts after it in the batch survive; empty and inverted ranges
/// delete nothing.
pub async fn delete_range_semantics<S: LocalStore>(s: &S) -> R {
    const C: &str = "delete_range_semantics";
    let mut b = WriteBatch::default();
    for i in 0u8..8 {
        b.put(T1, vec![i], vec![i]);
        b.put(T2, vec![i], vec![i]);
    }
    s.commit(b).await.ctx(C)?;
    let mut b = WriteBatch::default();
    b.put(T1, vec![3, 7], vec![1]);
    b.delete_range(T1, vec![2], vec![5]);
    b.put(T1, vec![4, 1], vec![2]);
    b.delete_range(T1, vec![7], vec![6]);
    b.delete_range(T1, vec![6], vec![6]);
    s.commit(b).await.ctx(C)?;
    let got = keys(&s.scan(T1, b"", None, usize::MAX).await.ctx(C)?);
    let want: Vec<Vec<u8>> = vec![vec![0], vec![1], vec![4, 1], vec![5], vec![6], vec![7]];
    ensure!(got == want, "after DeleteRange {:?} != {:?}", got, want);
    ensure!(
        s.scan(T2, b"", None, usize::MAX).await.ctx(C)?.len() == 8,
        "DeleteRange touched another table"
    );
    // A range covering the whole table.
    let mut b = WriteBatch::default();
    b.delete_range(T1, vec![], vec![0xff, 0xff]);
    s.commit(b).await.ctx(C)?;
    ensure!(
        s.scan(T1, b"", None, usize::MAX).await.ctx(C)?.is_empty(),
        "full-range delete left keys"
    );
    Ok(())
}

/// C-2.4: an empty batch and deletes of absent keys succeed and change nothing.
pub async fn noop_commits<S: LocalStore>(s: &S) -> R {
    const C: &str = "noop_commits";
    s.commit(WriteBatch::default()).await.ctx(C)?;
    let mut b = WriteBatch::default();
    b.delete(T1, b"nothing".to_vec());
    b.delete_range(T1, b"a".to_vec(), b"z".to_vec());
    s.commit(b).await.ctx(C)?;
    ensure!(
        s.scan(T1, b"", None, usize::MAX).await.ctx(C)?.is_empty(),
        "no-op commit created rows"
    );
    Ok(())
}

/// C-2.4: the empty key and empty values are ordinary.
pub async fn empty_key_and_value<S: LocalStore>(s: &S) -> R {
    const C: &str = "empty_key_and_value";
    let mut b = WriteBatch::default();
    b.put(T1, vec![], vec![]);
    b.put(T1, vec![0], vec![]);
    s.commit(b).await.ctx(C)?;
    ensure!(
        s.get(T1, b"").await.ctx(C)? == Some(vec![]),
        "empty key/value lost"
    );
    ensure!(
        s.get(T1, &[0]).await.ctx(C)? == Some(vec![]),
        "empty value distinguished from absent wrongly"
    );
    let rows = s.scan(T1, b"", Some(&[0]), usize::MAX).await.ctx(C)?;
    ensure!(
        rows == vec![(vec![], vec![])],
        "scan of the empty key wrong: {rows:?}"
    );
    Ok(())
}

/// C-2.4: multi-megabyte values and blobs round-trip byte for byte.
pub async fn large_values<S: LocalStore>(s: &S) -> R {
    const C: &str = "large_values";
    let big: Vec<u8> = (0..(5usize << 20)).map(|i| (i * 31 % 251) as u8).collect();
    let mut b = WriteBatch::default();
    b.put(T1, b"big".to_vec(), big.clone());
    b.put(T1, vec![0x42; 4096], b"long key".to_vec());
    s.commit(b).await.ctx(C)?;
    ensure!(
        s.get(T1, b"big").await.ctx(C)?.as_deref() == Some(&big[..]),
        "large value changed"
    );
    ensure!(
        s.get(T1, &[0x42; 4096]).await.ctx(C)? == Some(b"long key".to_vec()),
        "long key lost"
    );
    s.blob_put(BlobKind::Cache, &[9; 32], &big).await.ctx(C)?;
    ensure!(
        s.blob_get(BlobKind::Cache, &[9; 32])
            .await
            .ctx(C)?
            .as_deref()
            == Some(&big[..]),
        "large blob changed"
    );
    Ok(())
}

/// C-2.4: paging a large table with `limit` and a successor start key sees every key once.
pub async fn paged_scan<S: LocalStore>(s: &S) -> R {
    const C: &str = "paged_scan";
    let n = 3000u32;
    let mut b = WriteBatch::default();
    for i in 0..n {
        b.put(T1, i.to_be_bytes().to_vec(), i.to_le_bytes().to_vec());
    }
    s.commit(b).await.ctx(C)?;
    let mut start: Vec<u8> = Vec::new();
    let mut seen = 0u32;
    loop {
        let page = s.scan(T1, &start, None, 499).await.ctx(C)?;
        if page.is_empty() {
            break;
        }
        for (k, v) in &page {
            ensure!(
                k == &seen.to_be_bytes().to_vec() && v == &seen.to_le_bytes().to_vec(),
                "page row {seen} wrong"
            );
            seen += 1;
        }
        let Some((last, _)) = page.last() else { break };
        start = last.clone();
        start.push(0);
    }
    ensure!(seen == n, "paged scan saw {seen} of {n} keys");
    Ok(())
}

/// C-2.4: blobs round-trip; absent blobs read `None`.
pub async fn blob_roundtrip<S: LocalStore>(s: &S) -> R {
    const C: &str = "blob_roundtrip";
    ensure!(
        s.blob_get(BlobKind::Pending, &[1; 32])
            .await
            .ctx(C)?
            .is_none(),
        "absent blob read Some"
    );
    s.blob_put(BlobKind::Pending, &[1; 32], b"chunk")
        .await
        .ctx(C)?;
    s.blob_put(BlobKind::Pending, &[2; 32], b"").await.ctx(C)?;
    ensure!(
        s.blob_get(BlobKind::Pending, &[1; 32]).await.ctx(C)? == Some(b"chunk".to_vec()),
        "blob not read back"
    );
    ensure!(
        s.blob_get(BlobKind::Pending, &[2; 32]).await.ctx(C)? == Some(vec![]),
        "empty blob not read back"
    );
    Ok(())
}

/// C-2.4: the three blob kinds are separate areas.
pub async fn blob_kinds_isolated<S: LocalStore>(s: &S) -> R {
    const C: &str = "blob_kinds_isolated";
    let id = [7u8; 32];
    s.blob_put(BlobKind::Cache, &id, b"c").await.ctx(C)?;
    s.blob_put(BlobKind::Pending, &id, b"p").await.ctx(C)?;
    ensure!(
        s.blob_get(BlobKind::Page, &id).await.ctx(C)?.is_none(),
        "Page sees another kind's blob"
    );
    ensure!(
        s.blob_get(BlobKind::Cache, &id).await.ctx(C)? == Some(b"c".to_vec()),
        "Cache blob wrong"
    );
    s.blob_delete(BlobKind::Cache, &id).await.ctx(C)?;
    ensure!(
        s.blob_get(BlobKind::Pending, &id).await.ctx(C)? == Some(b"p".to_vec()),
        "delete in Cache removed the Pending blob"
    );
    ensure!(
        s.blob_list(BlobKind::Cache).await.ctx(C)?.is_empty(),
        "Cache lists a deleted blob"
    );
    ensure!(
        s.blob_list(BlobKind::Pending).await.ctx(C)? == vec![id],
        "Pending list wrong"
    );
    Ok(())
}

/// C-2.4: re-putting the same bytes is a no-op; deleting an absent blob succeeds.
pub async fn blob_idempotent<S: LocalStore>(s: &S) -> R {
    const C: &str = "blob_idempotent";
    let id = [3u8; 32];
    s.blob_put(BlobKind::Page, &id, b"page").await.ctx(C)?;
    s.blob_put(BlobKind::Page, &id, b"page").await.ctx(C)?;
    ensure!(
        s.blob_get(BlobKind::Page, &id).await.ctx(C)? == Some(b"page".to_vec()),
        "re-put changed the blob"
    );
    ensure!(
        s.blob_list(BlobKind::Page).await.ctx(C)? == vec![id],
        "re-put duplicated the blob"
    );
    s.blob_delete(BlobKind::Page, &id).await.ctx(C)?;
    s.blob_delete(BlobKind::Page, &id).await.ctx(C)?;
    s.blob_delete(BlobKind::Page, &[0xee; 32]).await.ctx(C)?;
    ensure!(
        s.blob_get(BlobKind::Page, &id).await.ctx(C)?.is_none(),
        "deleted blob still readable"
    );
    Ok(())
}

/// C-2.4: `blob_list` returns every ID of a kind exactly once.
pub async fn blob_list_all<S: LocalStore>(s: &S) -> R {
    const C: &str = "blob_list_all";
    let mut want = Vec::new();
    for i in 0u8..=255 {
        let mut id = [0u8; 32];
        id[0] = i;
        id[31] = i.wrapping_mul(7);
        s.blob_put(BlobKind::Cache, &id, &[i]).await.ctx(C)?;
        want.push(id);
    }
    want.sort_unstable();
    let mut got = s.blob_list(BlobKind::Cache).await.ctx(C)?;
    got.sort_unstable();
    ensure!(
        got == want,
        "listed {} ids, expected {}",
        got.len(),
        want.len()
    );
    Ok(())
}
