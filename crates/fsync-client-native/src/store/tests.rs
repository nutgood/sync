//! FileStore tests: conformance, durability, the C-19.3 file format, crash safety.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use fsync_client::{BlobKind, LocalStore, MemoryStore, StoreError, TableId, WriteBatch};

use super::*;
use crate::conformance;

const T1: TableId = TableId(1);
const T2: TableId = TableId(2);

#[test]
fn file_store_distinguishes_exhausted_space_from_other_io_errors() {
    let path = Path::new("kv.log");
    for kind in [io::ErrorKind::StorageFull, io::ErrorKind::QuotaExceeded] {
        assert!(matches!(
            io_err("append", path, kind.into()),
            StoreError::QuotaExceeded
        ));
    }
    assert!(matches!(
        io_err("stage", path, io::ErrorKind::PermissionDenied.into()),
        StoreError::Io(_)
    ));
}

fn tmp() -> tempfile::TempDir {
    tempfile::tempdir().expect("tempdir")
}

fn put(t: TableId, k: &[u8], v: &[u8]) -> WriteBatch {
    let mut b = WriteBatch::default();
    b.put(t, k.to_vec(), v.to_vec());
    b
}

fn log_bytes(dir: &Path) -> Vec<u8> {
    fs::read(dir.join(KV_LOG)).unwrap()
}

/// Splits a log file into record payloads (panics on anything but a clean file).
fn records(file: &[u8]) -> Vec<Vec<u8>> {
    assert_eq!(&file[..8], kvlog::MAGIC);
    let mut out = Vec::new();
    let mut off = 8;
    loop {
        match kvlog::step(file, off) {
            kvlog::Step::End => return out,
            kvlog::Step::Record { payload, next } => {
                out.push(payload.to_vec());
                off = next;
            }
            other => panic!("unexpected {other:?} at {off}"),
        }
    }
}

// ------------------------------------------------------------------ conformance (C-2.4)

/// client.md C-2.4: FileStore passes the LocalStore conformance suite.
#[tokio::test]
async fn conformance_file_store() {
    let mut dirs = Vec::new();
    let n = conformance::run_all(|| {
        let d = tmp();
        let s = FileStore::open(d.path()).unwrap();
        dirs.push(d);
        s
    })
    .await
    .unwrap();
    assert_eq!(n, 15);
}

/// client.md C-2.4: the core's MemoryStore passes the same suite (shared contract).
#[tokio::test]
async fn conformance_memory_store() {
    conformance::run_all(MemoryStore::new).await.unwrap();
}

/// client.md C-2.4: the suite passes on stores that were written, closed and reopened
/// (replayed state behaves like live state).
#[tokio::test]
async fn conformance_after_reopen() {
    let mut dirs = Vec::new();
    conformance::run_all(|| {
        let d = tmp();
        {
            let s = FileStore::open(d.path()).unwrap();
            let mut b = WriteBatch::default();
            b.put(TableId(200), b"x".to_vec(), b"y".to_vec());
            b.put(TableId(200), b"z".to_vec(), b"y".to_vec());
            futures_util::FutureExt::now_or_never(s.commit(b))
                .unwrap()
                .unwrap();
            let mut b = WriteBatch::default();
            b.delete(TableId(200), b"x".to_vec());
            futures_util::FutureExt::now_or_never(s.commit(b))
                .unwrap()
                .unwrap();
        }
        let s = FileStore::open(d.path()).unwrap();
        dirs.push(d);
        s
    })
    .await
    .unwrap();
}

// ------------------------------------------------------------------ durability (C-19.3)

/// client.md C-19.3 / C-2.4: committed KV rows and blobs survive close and reopen.
#[tokio::test]
async fn reopen_preserves_kv_and_blobs() {
    let d = tmp();
    {
        let s = FileStore::open(d.path()).unwrap();
        s.commit(put(T1, b"a", b"1")).await.unwrap();
        s.commit(put(T1, b"b", b"2")).await.unwrap();
        s.commit(put(T1, b"a", b"3")).await.unwrap();
        let mut b = WriteBatch::default();
        b.put(T2, b"c".to_vec(), b"4".to_vec());
        b.delete(T1, b"b".to_vec());
        s.commit(b).await.unwrap();
        s.blob_put(BlobKind::Pending, &[5; 32], b"blob")
            .await
            .unwrap();
        s.blob_put(BlobKind::Page, &[6; 32], b"page").await.unwrap();
    }
    let s = FileStore::open(d.path()).unwrap();
    assert_eq!(s.get(T1, b"a").await.unwrap(), Some(b"3".to_vec()));
    assert_eq!(s.get(T1, b"b").await.unwrap(), None);
    assert_eq!(s.get(T2, b"c").await.unwrap(), Some(b"4".to_vec()));
    assert_eq!(
        s.blob_get(BlobKind::Pending, &[5; 32]).await.unwrap(),
        Some(b"blob".to_vec())
    );
    assert_eq!(s.blob_list(BlobKind::Page).await.unwrap(), vec![[6; 32]]);
    assert_eq!(s.stats().unwrap().truncated_at_open, 0);
}

/// client.md C-19.3: `LOCK` is held exclusively for the store's lifetime.
#[tokio::test]
async fn lock_is_exclusive() {
    let d = tmp();
    let s = FileStore::open(d.path()).unwrap();
    assert!(matches!(FileStore::open(d.path()), Err(StoreError::Locked)));
    drop(s);
    let s2 = FileStore::open(d.path()).unwrap();
    s2.commit(put(T1, b"k", b"v")).await.unwrap();
}

#[test]
fn a_duplicated_handle_does_not_extend_the_store_lock() {
    let d = tmp();
    let store = FileStore::open(d.path()).unwrap();
    // A blocking blob write still owns the store. A child process between
    // fork and exec can hold a copy of the descriptor, but owns no work.
    let writer = Arc::clone(&store._lock);
    let inherited = writer.0.try_clone().unwrap();
    drop(store);
    assert!(matches!(FileStore::open(d.path()), Err(StoreError::Locked)));

    drop(writer);
    let reopened = FileStore::open(d.path()).unwrap();
    drop(inherited);
    assert!(matches!(FileStore::open(d.path()), Err(StoreError::Locked)));
    drop(reopened);
}

/// client.md C-19.3: one record per commit, `u32le(len) || payload || check`, payload the
/// deterministic CBOR list of changes; DeleteRange is expanded into explicit deletes.
#[tokio::test]
async fn commit_writes_exact_record() {
    let d = tmp();
    let s = FileStore::open(d.path()).unwrap();
    assert_eq!(log_bytes(d.path()), kvlog::MAGIC.to_vec());
    let mut b = WriteBatch::default();
    b.put(T2, b"z".to_vec(), b"1".to_vec());
    b.put(T1, b"b".to_vec(), b"2".to_vec());
    b.put(T1, b"a".to_vec(), b"3".to_vec());
    s.commit(b).await.unwrap();
    let mut b = WriteBatch::default();
    b.delete_range(T1, b"a".to_vec(), b"c".to_vec());
    b.delete(T1, b"absent".to_vec());
    s.commit(b).await.unwrap();

    let mut want = kvlog::MAGIC.to_vec();
    let p1 = kvlog::encode_payload([
        (1u8, &b"a"[..], Some(&b"3"[..])),
        (1, &b"b"[..], Some(&b"2"[..])),
        (2, &b"z"[..], Some(&b"1"[..])),
    ]);
    want.extend(kvlog::frame_record(&p1).unwrap());
    let p2 = kvlog::encode_payload([(1u8, &b"a"[..], None), (1, &b"b"[..], None)]);
    want.extend(kvlog::frame_record(&p2).unwrap());
    assert_eq!(log_bytes(d.path()), want);
    // A commit that changes nothing writes nothing.
    s.commit(WriteBatch::default()).await.unwrap();
    let mut b = WriteBatch::default();
    b.delete(T1, b"a".to_vec());
    s.commit(b).await.unwrap();
    assert_eq!(log_bytes(d.path()), want);
}

/// client.md C-19.3: blob paths are `blobs/<c|p|t>/<hh>/<hex id>`.
#[tokio::test]
async fn blob_layout() {
    let d = tmp();
    let s = FileStore::open(d.path()).unwrap();
    let mut id = [0u8; 32];
    id[0] = 0xab;
    id[31] = 0x01;
    for (k, letter) in [
        (BlobKind::Cache, "c"),
        (BlobKind::Pending, "p"),
        (BlobKind::Page, "t"),
        (BlobKind::Pinned, "o"),
    ] {
        s.blob_put(k, &id, letter.as_bytes()).await.unwrap();
        let p = d
            .path()
            .join("blobs")
            .join(letter)
            .join("ab")
            .join(hex::encode(id));
        assert_eq!(fs::read(&p).unwrap(), letter.as_bytes());
    }
    // Nothing left in the staging area.
    assert_eq!(fs::read_dir(d.path().join("blobs/tmp")).unwrap().count(), 0);
}

/// client.md C-19.3 adversarial: stray and misnamed files in the blob tree are not listed.
#[tokio::test]
async fn blob_list_ignores_strays() {
    let d = tmp();
    let s = FileStore::open(d.path()).unwrap();
    s.blob_put(BlobKind::Cache, &[0x11; 32], b"x")
        .await
        .unwrap();
    let c = d.path().join("blobs/c");
    fs::write(c.join("11").join("notes.txt"), b"").unwrap();
    fs::write(c.join("11").join("22".repeat(32)), b"").unwrap(); // wrong prefix dir
    fs::write(c.join("11").join("ZZ".repeat(32)), b"").unwrap(); // not hex
    fs::write(c.join("11").join("11".repeat(31) + "1A"), b"").unwrap(); // uppercase hex
    fs::create_dir(c.join("xyz")).unwrap();
    fs::write(c.join("stray"), b"").unwrap();
    assert_eq!(
        s.blob_list(BlobKind::Cache).await.unwrap(),
        vec![[0x11; 32]]
    );
}

// ------------------------------------------------------------------ crash safety (C-19.3)

async fn three_commits(dir: &Path) -> u64 {
    let s = FileStore::open(dir).unwrap();
    s.commit(put(T1, b"a", b"1")).await.unwrap();
    s.commit(put(T1, b"b", b"2")).await.unwrap();
    let before = s.stats().unwrap().log_bytes;
    let mut b = WriteBatch::default();
    b.put(T1, b"c".to_vec(), b"3".to_vec());
    b.put(T1, b"a".to_vec(), b"overwritten".to_vec());
    s.commit(b).await.unwrap();
    before
}

/// client.md C-19.3: a torn final record (every possible cut) is truncated at open; the
/// earlier commits stay and later commits append after the cut and survive.
#[tokio::test]
async fn torn_tail_is_truncated() {
    let d = tmp();
    let before_last = three_commits(d.path()).await;
    let full = log_bytes(d.path());
    for cut in before_last as usize + 1..full.len() {
        fs::write(d.path().join(KV_LOG), &full[..cut]).unwrap();
        let s = FileStore::open(d.path()).unwrap();
        assert_eq!(
            s.stats().unwrap().truncated_at_open,
            (cut as u64) - before_last
        );
        assert_eq!(
            s.get(T1, b"a").await.unwrap(),
            Some(b"1".to_vec()),
            "cut {cut}"
        );
        assert_eq!(s.get(T1, b"c").await.unwrap(), None);
        assert_eq!(
            fs::metadata(d.path().join(KV_LOG)).unwrap().len(),
            before_last
        );
        s.commit(put(T2, b"after", b"cut")).await.unwrap();
        drop(s);
        let s = FileStore::open(d.path()).unwrap();
        assert_eq!(s.get(T2, b"after").await.unwrap(), Some(b"cut".to_vec()));
        assert_eq!(s.get(T1, b"b").await.unwrap(), Some(b"2".to_vec()));
    }
}

/// client.md C-19.3 tampered: a final record whose check fails is a torn write.
#[tokio::test]
async fn bad_check_on_last_record_is_truncated() {
    let d = tmp();
    let before_last = three_commits(d.path()).await;
    let mut f = log_bytes(d.path());
    let n = f.len();
    f[n - 1] ^= 0x80;
    fs::write(d.path().join(KV_LOG), &f).unwrap();
    let s = FileStore::open(d.path()).unwrap();
    assert_eq!(s.get(T1, b"c").await.unwrap(), None);
    assert_eq!(s.stats().unwrap().log_bytes, before_last);
    // A flipped payload byte in the last record, likewise.
    drop(s);
    let d = tmp();
    let before_last = three_commits(d.path()).await;
    let mut f = log_bytes(d.path());
    f[before_last as usize + 6] ^= 1;
    fs::write(d.path().join(KV_LOG), &f).unwrap();
    let s = FileStore::open(d.path()).unwrap();
    assert_eq!(s.stats().unwrap().log_bytes, before_last);
}

/// client.md "Implementation note client-native-1": a record that fails its check while
/// more data follows is corruption, not a torn write; open refuses instead of dropping
/// committed records.
#[tokio::test]
async fn mid_file_corruption_is_refused() {
    let d = tmp();
    three_commits(d.path()).await;
    let mut f = log_bytes(d.path());
    f[8 + 6] ^= 1; // inside the first record's payload
    fs::write(d.path().join(KV_LOG), &f).unwrap();
    assert!(matches!(
        FileStore::open(d.path()),
        Err(StoreError::Corrupt(_))
    ));
    // The file is left untouched for inspection.
    assert_eq!(log_bytes(d.path()), f);
}

/// client.md C-19.3 adversarial: a record whose check verifies but whose payload is not a
/// canonical change list is `Corrupt` (never silently skipped).
#[tokio::test]
async fn undecodable_checked_record_is_corrupt() {
    for payload in [
        vec![0xff],                                     // break code
        vec![0x81, 0x83, 0x18, 0x01, 0x40, 0xf6],       // non-shortest table
        vec![0x81, 0x83, 0x01, 0x61, 0x61, 0xf6],       // text key
        vec![0x80, 0x00],                               // trailing byte
        vec![0x81, 0x83, 0x19, 0x01, 0x00, 0x40, 0xf6], // table 256
    ] {
        let d = tmp();
        drop(FileStore::open(d.path()).unwrap());
        let mut f = log_bytes(d.path());
        f.extend(kvlog::frame_record(&payload).unwrap());
        fs::write(d.path().join(KV_LOG), &f).unwrap();
        assert!(
            matches!(FileStore::open(d.path()), Err(StoreError::Corrupt(_))),
            "{payload:02x?}"
        );
    }
}

/// client.md C-19.3: a bad magic is `Corrupt`; an empty file or a prefix of the magic (a
/// log interrupted at creation) is recreated empty.
#[tokio::test]
async fn magic_handling() {
    let d = tmp();
    drop(FileStore::open(d.path()).unwrap());
    fs::write(d.path().join(KV_LOG), b"FSKVLOG2").unwrap();
    assert!(matches!(
        FileStore::open(d.path()),
        Err(StoreError::Corrupt(_))
    ));
    fs::write(d.path().join(KV_LOG), b"XYZ").unwrap();
    assert!(matches!(
        FileStore::open(d.path()),
        Err(StoreError::Corrupt(_))
    ));
    for prefix in [&b""[..], b"FS", b"FSKVLOG"] {
        fs::write(d.path().join(KV_LOG), prefix).unwrap();
        let s = FileStore::open(d.path()).unwrap();
        s.commit(put(T1, b"k", b"v")).await.unwrap();
        drop(s);
        let s = FileStore::open(d.path()).unwrap();
        assert_eq!(s.get(T1, b"k").await.unwrap(), Some(b"v".to_vec()));
    }
}

/// client.md C-19.3: `kv.log.tmp` and `blobs/tmp/*` left by an interrupted compaction or
/// blob write are deleted at open; the live log is used.
#[tokio::test]
async fn leftovers_are_removed_at_open() {
    let d = tmp();
    {
        let s = FileStore::open(d.path()).unwrap();
        s.commit(put(T1, b"k", b"v")).await.unwrap();
    }
    fs::write(d.path().join(KV_LOG_TMP), b"FSKVLOG1garbage").unwrap();
    fs::write(d.path().join("blobs/tmp/0123abcd"), b"half a blob").unwrap();
    fs::create_dir(d.path().join("blobs/tmp/dir")).unwrap();
    let s = FileStore::open(d.path()).unwrap();
    assert!(!d.path().join(KV_LOG_TMP).exists());
    assert_eq!(fs::read_dir(d.path().join("blobs/tmp")).unwrap().count(), 0);
    assert_eq!(s.get(T1, b"k").await.unwrap(), Some(b"v".to_vec()));
}

/// client.md C-2.4 / C-19.3: a failed append (partial write, failed sync) reports `Io`,
/// changes nothing visible, rolls the file back, and the store keeps working.
#[tokio::test]
async fn failed_append_rolls_back() {
    for fault in [Fault::PartialWrite, Fault::SyncFail] {
        let d = tmp();
        let s = FileStore::open(d.path()).unwrap();
        s.commit(put(T1, b"a", b"1")).await.unwrap();
        let len = s.stats().unwrap().log_bytes;
        s.inject_fault(fault);
        let mut b = WriteBatch::default();
        b.put(T1, b"a".to_vec(), b"2".to_vec());
        b.put(T1, b"b".to_vec(), b"2".to_vec());
        assert!(
            matches!(s.commit(b).await, Err(StoreError::Io(_))),
            "{fault:?}"
        );
        assert_eq!(s.get(T1, b"a").await.unwrap(), Some(b"1".to_vec()));
        assert_eq!(s.get(T1, b"b").await.unwrap(), None);
        assert_eq!(fs::metadata(d.path().join(KV_LOG)).unwrap().len(), len);
        s.commit(put(T1, b"c", b"3")).await.unwrap();
        drop(s);
        let s = FileStore::open(d.path()).unwrap();
        assert_eq!(s.get(T1, b"b").await.unwrap(), None);
        assert_eq!(s.get(T1, b"c").await.unwrap(), Some(b"3".to_vec()));
        assert_eq!(s.stats().unwrap().truncated_at_open, 0);
    }
}

/// client.md C-19.3: when the rollback fails too, the store refuses further commits (so no
/// record is ever appended after garbage) until reopened; reopening repairs the tail.
#[tokio::test]
async fn failed_rollback_poisons_until_reopen() {
    let d = tmp();
    let s = FileStore::open(d.path()).unwrap();
    s.commit(put(T1, b"a", b"1")).await.unwrap();
    s.inject_fault(Fault::PartialWriteNoRollback);
    assert!(s.commit(put(T1, b"a", b"2")).await.is_err());
    assert!(matches!(
        s.commit(put(T1, b"b", b"x")).await,
        Err(StoreError::Io(_))
    ));
    assert!(s.compact_now().is_err());
    // Reads keep working from the committed state.
    assert_eq!(s.get(T1, b"a").await.unwrap(), Some(b"1".to_vec()));
    drop(s);
    let s = FileStore::open(d.path()).unwrap();
    assert!(s.stats().unwrap().truncated_at_open > 0);
    assert_eq!(s.get(T1, b"a").await.unwrap(), Some(b"1".to_vec()));
    assert_eq!(s.get(T1, b"b").await.unwrap(), None);
    s.commit(put(T1, b"b", b"y")).await.unwrap();
}

// ------------------------------------------------------------------ compaction (C-19.3)

/// client.md C-19.3: compaction triggers when the log exceeds the minimum size and twice
/// the live bytes, writes records of bounded payload, and preserves every live pair.
#[tokio::test]
async fn compaction_rewrites_live_pairs() {
    let d = tmp();
    let opts = FileStoreOptions {
        compact_min_bytes: 64 << 10,
        compact_record_bytes: 1 << 10,
    };
    let s = FileStore::open_with(d.path(), opts.clone()).unwrap();
    for round in 0u32..40 {
        let mut b = WriteBatch::default();
        for i in 0u32..20 {
            b.put(T1, i.to_be_bytes().to_vec(), vec![round as u8; 200]);
        }
        b.put(T2, round.to_be_bytes().to_vec(), b"kept".to_vec());
        s.commit(b).await.unwrap();
    }
    let st = s.stats().unwrap();
    assert!(st.compactions >= 1, "{st:?}");
    assert!(
        st.log_bytes <= 64 << 10 || st.log_bytes <= 2 * st.live_bytes,
        "{st:?}"
    );
    let file = log_bytes(d.path());
    assert_eq!(file.len() as u64, st.log_bytes);
    let recs = records(&file);
    assert!(!recs.is_empty());
    drop(s);
    let s = FileStore::open_with(d.path(), opts).unwrap();
    for i in 0u32..20 {
        assert_eq!(
            s.get(T1, &i.to_be_bytes()).await.unwrap(),
            Some(vec![39u8; 200])
        );
    }
    assert_eq!(s.scan(T2, b"", None, usize::MAX).await.unwrap().len(), 40);
    assert!(!d.path().join(KV_LOG_TMP).exists());
}

/// client.md C-19.3: `compact_now` produces exactly `magic || records` of the live pairs in
/// key order, each payload within the record limit (a single larger pair stands alone).
#[tokio::test]
async fn compaction_record_bounds() {
    let d = tmp();
    let opts = FileStoreOptions {
        compact_min_bytes: u64::MAX,
        compact_record_bytes: 300,
    };
    let s = FileStore::open_with(d.path(), opts).unwrap();
    let mut b = WriteBatch::default();
    for i in 0u8..10 {
        b.put(T1, vec![i], vec![i; 100]);
    }
    b.put(T2, b"huge".to_vec(), vec![7; 1000]);
    s.commit(b).await.unwrap();
    s.commit(put(T1, &[3], b"new")).await.unwrap();
    s.compact_now().unwrap();
    let recs = records(&log_bytes(d.path()));
    let mut all = Vec::new();
    for r in &recs {
        let e = kvlog::decode_payload(r).unwrap();
        if e.len() > 1 {
            assert!(r.len() <= 300 + 16, "record of {} bytes", r.len());
        }
        assert!(
            e.iter().all(|(_, _, v)| v.is_some()),
            "compaction writes no deletes"
        );
        all.extend(e);
    }
    let keys: Vec<(u8, Vec<u8>)> = all.iter().map(|(t, k, _)| (*t, k.clone())).collect();
    let mut sorted = keys.clone();
    sorted.sort();
    assert_eq!(keys, sorted);
    assert_eq!(all.len(), 11);
    assert_eq!(s.get(T1, &[3]).await.unwrap(), Some(b"new".to_vec()));
    s.commit(put(T1, b"post", b"compaction")).await.unwrap();
    drop(s);
    let s = FileStore::open(d.path()).unwrap();
    assert_eq!(
        s.get(T1, b"post").await.unwrap(),
        Some(b"compaction".to_vec())
    );
    assert_eq!(s.get(T2, b"huge").await.unwrap(), Some(vec![7; 1000]));
}

/// client.md C-19.3: a compaction that fails before its rename leaves the old log in use;
/// the commit that triggered it still succeeds.
#[tokio::test]
async fn failed_compaction_keeps_old_log() {
    let d = tmp();
    let opts = FileStoreOptions {
        compact_min_bytes: 1,
        compact_record_bytes: 1 << 20,
    };
    let s = FileStore::open_with(d.path(), opts).unwrap();
    s.commit(put(T1, b"a", &[1; 100])).await.unwrap();
    s.commit(put(T1, b"a", &[2; 100])).await.unwrap();
    let before = s.stats().unwrap().compactions;
    s.inject_fault(Fault::CompactBeforeRename);
    s.commit(put(T1, b"a", &[3; 100])).await.unwrap();
    assert_eq!(s.stats().unwrap().compactions, before);
    assert!(!d.path().join(KV_LOG_TMP).exists());
    // A failed rename: the store goes back to the old log and keeps appending to it.
    s.inject_fault(Fault::CompactRenameFail);
    s.commit(put(T1, b"a", &[4; 100])).await.unwrap();
    assert_eq!(s.stats().unwrap().compactions, before);
    assert!(!d.path().join(KV_LOG_TMP).exists());
    s.commit(put(T1, b"b", &[5; 10])).await.unwrap();
    assert_eq!(
        s.stats().unwrap().log_bytes,
        fs::metadata(d.path().join(KV_LOG)).unwrap().len()
    );
    drop(s);
    let s = FileStore::open(d.path()).unwrap();
    assert_eq!(s.get(T1, b"a").await.unwrap(), Some(vec![4; 100]));
    assert_eq!(s.get(T1, b"b").await.unwrap(), Some(vec![5; 10]));
    assert_eq!(s.stats().unwrap().truncated_at_open, 0);
}

// ------------------------------------------------------------------ secret wipe (note client-native-2)

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

const SECRET: &[u8] = b"FSMK1-SECRETMASTERKEYTEXT-ABCD";

/// Implementation note client-native-2 (C-3.2 "wipes the local copy of the master key"):
/// deleting a `secrets` value erases its bytes from `kv.log` before `commit` returns.
#[tokio::test]
async fn deleted_secret_is_erased_from_log() {
    let d = tmp();
    let s = FileStore::open(d.path()).unwrap();
    s.commit(put(T1, b"other", b"kept")).await.unwrap();
    s.commit(put(T2, b"master-pending", SECRET)).await.unwrap();
    assert!(contains(&log_bytes(d.path()), SECRET));
    let before = s.stats().unwrap().compactions;
    let mut b = WriteBatch::default();
    b.delete(T2, b"master-pending".to_vec());
    s.commit(b).await.unwrap();
    assert_eq!(s.stats().unwrap().compactions, before + 1);
    assert!(!contains(&log_bytes(d.path()), SECRET));
    assert_eq!(s.get(T2, b"master-pending").await.unwrap(), None);
    assert_eq!(s.get(T1, b"other").await.unwrap(), Some(b"kept".to_vec()));
    drop(s);
    let s = FileStore::open(d.path()).unwrap();
    assert_eq!(s.get(T2, b"master-pending").await.unwrap(), None);
    assert_eq!(s.get(T1, b"other").await.unwrap(), Some(b"kept".to_vec()));
    assert!(!contains(&log_bytes(d.path()), SECRET));
}

/// Note client-native-2: overwriting a secret (session refresh, key rotation) and
/// `DeleteRange` over secrets erase the old bytes too.
#[tokio::test]
async fn overwritten_and_range_deleted_secrets_are_erased() {
    let d = tmp();
    let s = FileStore::open(d.path()).unwrap();
    s.commit(put(T2, b"session", b"OLD-SESSION-TOKEN-0001"))
        .await
        .unwrap();
    s.commit(put(T2, b"session", b"NEW-SESSION-TOKEN-0002"))
        .await
        .unwrap();
    let log = log_bytes(d.path());
    assert!(!contains(&log, b"OLD-SESSION-TOKEN-0001"));
    assert!(contains(&log, b"NEW-SESSION-TOKEN-0002"));

    s.commit(put(T2, b"account-key\0a", b"AKEY-GENERATION-ONE-0001"))
        .await
        .unwrap();
    s.commit(put(T2, b"account-key\0b", b"AKEY-GENERATION-TWO-0002"))
        .await
        .unwrap();
    let mut b = WriteBatch::default();
    b.delete_range(T2, b"account-key".to_vec(), b"account-kez".to_vec());
    s.commit(b).await.unwrap();
    let log = log_bytes(d.path());
    assert!(!contains(&log, b"AKEY-GENERATION-ONE-0001"));
    assert!(!contains(&log, b"AKEY-GENERATION-TWO-0002"));
    assert!(contains(&log, b"NEW-SESSION-TOKEN-0002"));
}

/// Note client-native-2: only superseded secrets trigger the wipe; other tables and
/// same-value rewrites of a secret stay plain appends.
#[tokio::test]
async fn non_secret_changes_do_not_compact() {
    let d = tmp();
    let s = FileStore::open(d.path()).unwrap();
    s.commit(put(T1, b"a", b"1")).await.unwrap();
    s.commit(put(T1, b"a", b"2")).await.unwrap();
    let mut b = WriteBatch::default();
    b.delete(T1, b"a".to_vec());
    s.commit(b).await.unwrap();
    s.commit(put(T2, b"device", b"DEV")).await.unwrap();
    s.commit(put(T2, b"device", b"DEV")).await.unwrap();
    assert_eq!(s.stats().unwrap().compactions, 0);
    assert_eq!(records(&log_bytes(d.path())).len(), 5);
}

/// Note client-native-2 adversarial: a wipe whose compaction fails refuses later commits;
/// the next open finishes the wipe before the store is usable.
#[tokio::test]
async fn failed_wipe_poisons_and_open_finishes_it() {
    let d = tmp();
    let s = FileStore::open(d.path()).unwrap();
    s.commit(put(T2, b"master-pending", SECRET)).await.unwrap();
    s.inject_fault(Fault::CompactBeforeRename);
    let mut b = WriteBatch::default();
    b.delete(T2, b"master-pending".to_vec());
    assert!(matches!(s.commit(b).await, Err(StoreError::Io(_))));
    assert!(contains(&log_bytes(d.path()), SECRET));
    assert!(s.commit(put(T1, b"x", b"y")).await.is_err());
    drop(s);
    let s = FileStore::open(d.path()).unwrap();
    assert_eq!(s.stats().unwrap().compactions, 1);
    assert!(!contains(&log_bytes(d.path()), SECRET));
    // The delete itself was durable.
    assert_eq!(s.get(T2, b"master-pending").await.unwrap(), None);
    s.commit(put(T1, b"x", b"y")).await.unwrap();
}

/// Note client-native-2: a log whose stale secret survived a crash between the commit and
/// its wipe (written here record by record) is compacted at open.
#[tokio::test]
async fn crash_before_wipe_is_finished_at_open() {
    let d = tmp();
    let mut file = kvlog::MAGIC.to_vec();
    for p in [
        kvlog::encode_payload([(2u8, &b"master-pending"[..], Some(SECRET))]),
        kvlog::encode_payload([(1u8, &b"k"[..], Some(&b"v"[..]))]),
        kvlog::encode_payload([(2u8, &b"master-pending"[..], None)]),
    ] {
        file.extend_from_slice(&kvlog::frame_record(&p).unwrap());
    }
    fs::write(d.path().join(KV_LOG), &file).unwrap();
    let s = FileStore::open(d.path()).unwrap();
    assert_eq!(s.stats().unwrap().compactions, 1);
    let log = log_bytes(d.path());
    assert!(!contains(&log, SECRET));
    assert_eq!(records(&log).len(), 1);
    assert_eq!(s.get(T1, b"k").await.unwrap(), Some(b"v".to_vec()));
}

// ------------------------------------------------------------------ directory durability

/// Implementation note client-native-2: when the directory fsync after a compaction's
/// rename fails, no commit is appended to the new log until a directory fsync succeeds.
#[tokio::test]
async fn failed_dir_sync_after_compaction_blocks_commits_until_synced() {
    let d = tmp();
    let s = FileStore::open(d.path()).unwrap();
    s.commit(put(T1, b"a", b"1")).await.unwrap();
    s.inject_fault(Fault::CompactDirSyncFail);
    assert!(s.compact_now().is_err());
    assert!(s.is_dir_dirty());
    let len = s.stats().unwrap().log_bytes;
    s.set_fault(Some(Fault::DirSyncAlwaysFails));
    assert!(matches!(
        s.commit(put(T1, b"b", b"2")).await,
        Err(StoreError::Io(_))
    ));
    assert_eq!(s.stats().unwrap().log_bytes, len);
    assert_eq!(s.get(T1, b"b").await.unwrap(), None);
    s.set_fault(None);
    s.commit(put(T1, b"b", b"2")).await.unwrap();
    assert!(!s.is_dir_dirty());
    drop(s);
    let s = FileStore::open(d.path()).unwrap();
    assert_eq!(s.get(T1, b"a").await.unwrap(), Some(b"1".to_vec()));
    assert_eq!(s.get(T1, b"b").await.unwrap(), Some(b"2".to_vec()));
}

// ------------------------------------------------- blob directory durability (C-2.4)

impl FileStore {
    fn blob_fail_next_sync(&self, dir: &Path) {
        self.blobs.lock().unwrap().fail_sync = Some(dir.to_path_buf());
    }

    fn blob_take_synced(&self) -> Vec<PathBuf> {
        std::mem::take(&mut self.blobs.lock().unwrap().synced)
    }
}

/// client.md C-2.4 / C-19.3, Implementation note client-native-3: a put that creates the
/// prefix directory but fails to fsync `blobs/<kind>` leaves the prefix not durable, so a
/// later put into the same (already existing) prefix fsyncs `blobs/<kind>` before it is
/// acknowledged; once that succeeded, further puts fsync only the prefix directory.
#[tokio::test]
async fn blob_put_resyncs_kind_dir_after_failed_fsync() {
    let d = tmp();
    let s = FileStore::open(d.path()).unwrap();
    let kdir = d.path().join("blobs/p");
    let pdir = kdir.join("ab");
    let a = [0xab; 32];
    let mut b = [0xab; 32];
    b[1] = 0;
    let mut c = [0xab; 32];
    c[1] = 1;

    s.blob_fail_next_sync(&kdir);
    assert!(matches!(
        s.blob_put(BlobKind::Pending, &a, b"A").await,
        Err(StoreError::Io(_))
    ));
    assert!(pdir.is_dir(), "the prefix directory was created");
    s.blob_take_synced();

    s.blob_put(BlobKind::Pending, &b, b"B").await.unwrap();
    assert_eq!(s.blob_take_synced(), vec![kdir.clone(), pdir.clone()]);

    s.blob_put(BlobKind::Pending, &c, b"C").await.unwrap();
    assert_eq!(s.blob_take_synced(), vec![pdir.clone()]);
    assert_eq!(
        s.blob_get(BlobKind::Pending, &c).await.unwrap(),
        Some(b"C".to_vec())
    );
}

/// Implementation note client-native-3: a blob whose rename landed but whose prefix
/// directory fsync failed is not reported as stored by the next put of the same id
/// without fsyncing the prefix (and kind) directory first.
#[tokio::test]
async fn blob_put_existing_resyncs_after_failed_parent_fsync() {
    let d = tmp();
    let s = FileStore::open(d.path()).unwrap();
    let kdir = d.path().join("blobs/c");
    let pdir = kdir.join("42");
    let id = [0x42; 32];
    let mut other = [0x42; 32];
    other[31] = 0;

    // Make the prefix durable first, so only the parent-fsync failure clears it.
    s.blob_put(BlobKind::Cache, &other, b"o").await.unwrap();
    s.blob_take_synced();

    s.blob_fail_next_sync(&pdir);
    assert!(s.blob_put(BlobKind::Cache, &id, b"x").await.is_err());
    assert!(pdir.join(hex::encode(id)).exists(), "the rename landed");
    s.blob_take_synced();

    // Already present: acknowledged only after the directories are fsynced.
    s.blob_fail_next_sync(&pdir);
    assert!(s.blob_put(BlobKind::Cache, &id, b"x").await.is_err());
    s.blob_put(BlobKind::Cache, &id, b"x").await.unwrap();
    assert_eq!(s.blob_take_synced(), vec![pdir.clone(), kdir.clone()]);

    // Now known durable: a repeated put is a no-op.
    s.blob_put(BlobKind::Cache, &id, b"x").await.unwrap();
    assert!(s.blob_take_synced().is_empty());
}

/// Implementation note client-native-3: durability is per process. A blob already present
/// when the store is opened (possibly left by a put whose fsync failed before a crash of
/// the process, not of the machine) is fsynced on the first put that finds it.
#[tokio::test]
async fn blob_put_existing_after_reopen_syncs_once() {
    let d = tmp();
    let id = [0x07; 32];
    {
        let s = FileStore::open(d.path()).unwrap();
        s.blob_put(BlobKind::Page, &id, b"p").await.unwrap();
    }
    let s = FileStore::open(d.path()).unwrap();
    let kdir = d.path().join("blobs/t");
    s.blob_put(BlobKind::Page, &id, b"p").await.unwrap();
    assert_eq!(s.blob_take_synced(), vec![kdir.join("07"), kdir.clone()]);
    s.blob_put(BlobKind::Page, &id, b"p").await.unwrap();
    assert!(s.blob_take_synced().is_empty());
    // Other kinds and prefixes are tracked separately.
    s.blob_put(BlobKind::Cache, &id, b"c").await.unwrap();
    assert_eq!(
        s.blob_take_synced(),
        vec![d.path().join("blobs/c"), d.path().join("blobs/c/07")]
    );
}

#[tokio::test]
async fn grouped_blobs_retry_failed_directory_flush_before_committing_any_rows() {
    let dir = tmp();
    let store = FileStore::open(dir.path()).unwrap();
    let kind = BlobKind::Pending;
    let base = dir.path().join("blobs/p");
    let mut second = [0x10; 32];
    second[1] = 5;
    let blobs = [
        BlobWrite {
            id: &[0x10; 32],
            bytes: b"one",
        },
        BlobWrite {
            id: &second,
            bytes: b"two",
        },
        BlobWrite {
            id: &[0x88; 32],
            bytes: b"three",
        },
        BlobWrite {
            id: &second,
            bytes: b"two",
        },
    ];
    let row = || put(T1, b"group", b"ready");
    store.blob_fail_next_sync(&base.join("88"));
    assert!(matches!(
        store.commit_blobs(kind, &blobs, row()).await,
        Err(StoreError::Io(_))
    ));
    assert_eq!(store.get(T1, b"group").await.unwrap(), None);
    for b in &blobs {
        assert_eq!(
            store.blob_get(kind, b.id).await.unwrap().as_deref(),
            Some(b.bytes)
        );
    }
    store.blob_take_synced();
    store.commit_blobs(kind, &blobs, row()).await.unwrap();
    assert_eq!(
        store.blob_take_synced(),
        [base.join("10"), base.join("88"), base]
    );
    store
        .commit_blobs(kind, &blobs, WriteBatch::default())
        .await
        .unwrap();
    assert!(store.blob_take_synced().is_empty());
    drop(store);
    let reopened = FileStore::open(dir.path()).unwrap();
    assert_eq!(
        reopened.get(T1, b"group").await.unwrap(),
        Some(b"ready".to_vec())
    );
    for b in blobs {
        assert_eq!(
            reopened.blob_get(kind, b.id).await.unwrap().as_deref(),
            Some(b.bytes)
        );
    }
}

#[tokio::test]
async fn grouped_blobs_flush_each_directory_once_and_never_expose_a_failed_batch() {
    let dir = tmp();
    let store = FileStore::open(dir.path()).unwrap();
    let kind = BlobKind::Cache;
    let base = dir.path().join("blobs/c");
    let mut other = [7; 32];
    other[19] = 1;
    let blobs = [
        BlobWrite {
            id: &[7; 32],
            bytes: b"one",
        },
        BlobWrite {
            id: &other,
            bytes: b"two",
        },
        BlobWrite {
            id: &[8; 32],
            bytes: b"three",
        },
    ];
    store.inject_fault(Fault::PartialWrite);
    let row = put(T1, b"batch", b"done");
    assert!(store.commit_blobs(kind, &blobs, row).await.is_err());
    assert_eq!(store.get(T1, b"batch").await.unwrap(), None);
    let paths = store.blob_take_synced();
    assert_eq!(paths, [base.clone(), base.join("07"), base.join("08")]);
    assert_eq!(
        fs::read_dir(dir.path().join("blobs/tmp")).unwrap().count(),
        0
    );
}

// ------------------------------------------------------------------ permissions (C-2.4)

/// client.md C-2.4 / C-19.3: files 0600 and directories 0700 on unix.
#[cfg(unix)]
#[tokio::test]
async fn private_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let d = tmp();
    let root = d.path().join("store");
    let s = FileStore::open(&root).unwrap();
    s.commit(put(T1, b"k", b"v")).await.unwrap();
    s.blob_put(BlobKind::Pending, &[1; 32], b"x").await.unwrap();
    s.compact_now().unwrap();
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&root), 0o700);
    assert_eq!(mode(&root.join("blobs")), 0o700);
    assert_eq!(mode(&root.join("blobs/p")), 0o700);
    assert_eq!(mode(&root.join("blobs/p/01")), 0o700);
    assert_eq!(mode(&root.join(KV_LOG)), 0o600);
    assert_eq!(mode(&root.join(LOCK_FILE)), 0o600);
    assert_eq!(
        mode(&root.join("blobs/p/01").join(hex::encode([1u8; 32]))),
        0o600
    );
}

// ------------------------------------------------------------------ process crash (C-19.3)

const CRASH_ENV: &str = "FSYNC_NATIVE_CRASH_DIR";

/// Child half of `killed_writer_keeps_atomic_prefix`: commits forever, printing each
/// acknowledged commit number. Does nothing unless run by the parent.
#[tokio::test]
#[ignore = "spawned by killed_writer_keeps_atomic_prefix"]
async fn crash_child_writer() {
    let Ok(dir) = std::env::var(CRASH_ENV) else {
        return;
    };
    let s = FileStore::open_with(
        &dir,
        FileStoreOptions {
            // Compact often so kills land inside compactions too.
            compact_min_bytes: 16 << 10,
            compact_record_bytes: 4 << 10,
        },
    )
    .unwrap();
    let mut n = match s.get(T1, b"n").await.unwrap() {
        Some(v) => u64::from_be_bytes(v.try_into().unwrap()),
        None => 0,
    };
    let mut out = std::io::stdout();
    loop {
        n += 1;
        let id = {
            let mut id = [0u8; 32];
            id[..8].copy_from_slice(&n.to_be_bytes());
            id
        };
        // Blob first, then the KV rows that reference it (C-2.4).
        s.blob_put(BlobKind::Pending, &id, &n.to_be_bytes())
            .await
            .unwrap();
        let mut b = WriteBatch::default();
        b.put(T1, b"n".to_vec(), n.to_be_bytes().to_vec());
        b.put(T1, b"m".to_vec(), n.to_be_bytes().to_vec());
        b.put(T2, n.to_be_bytes().to_vec(), vec![(n % 251) as u8; 300]);
        b.delete_range(T2, vec![], n.saturating_sub(20).to_be_bytes().to_vec());
        s.commit(b).await.unwrap();
        writeln!(out, "acked {n}").unwrap();
        out.flush().unwrap();
    }
}

/// client.md C-2.4 / C-19.3: a writer killed with SIGKILL at arbitrary points leaves a
/// store that opens, holds every acknowledged commit, and shows each commit entirely or
/// not at all; blobs written before a commit exist for every committed row.
#[tokio::test]
async fn killed_writer_keeps_atomic_prefix() {
    let d = tmp();
    let exe = std::env::current_exe().unwrap();
    let mut last_acked = 0u64;
    for round in 0..6u64 {
        let mut child = Command::new(&exe)
            .args([
                "store::tests::crash_child_writer",
                "--exact",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CRASH_ENV, d.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if let Some(n) = line.strip_prefix("acked ") {
                    let _ = tx.send(n.trim().parse::<u64>().unwrap());
                }
            }
        });
        // Let it run for a while (different lengths per round), then kill it mid-flight.
        let want = 30 + round * 17;
        let t0 = Instant::now();
        let mut acked_this_round = 0;
        while acked_this_round < want && t0.elapsed() < Duration::from_secs(60) {
            if let Ok(n) = rx.recv_timeout(Duration::from_millis(100)) {
                last_acked = last_acked.max(n);
                acked_this_round += 1;
            }
        }
        std::thread::sleep(Duration::from_micros(round * 731));
        child.kill().unwrap();
        child.wait().unwrap();
        reader.join().unwrap();
        while let Ok(n) = rx.try_recv() {
            last_acked = last_acked.max(n);
        }
        assert!(acked_this_round > 0, "child made no progress");

        let s = FileStore::open(d.path()).unwrap();
        let n = u64::from_be_bytes(s.get(T1, b"n").await.unwrap().unwrap().try_into().unwrap());
        let m = u64::from_be_bytes(s.get(T1, b"m").await.unwrap().unwrap().try_into().unwrap());
        assert_eq!(n, m, "a commit was applied partially");
        assert!(
            n >= last_acked,
            "acknowledged commit {last_acked} lost (have {n})"
        );
        let rows = s.scan(T2, b"", None, usize::MAX).await.unwrap();
        let lo = n.saturating_sub(20).max(1);
        assert_eq!(rows.len() as u64, n - lo + 1, "round {round}");
        for (k, v) in rows {
            let i = u64::from_be_bytes(k.try_into().unwrap());
            assert!(i >= lo && i <= n);
            assert_eq!(v, vec![(i % 251) as u8; 300]);
            let mut id = [0u8; 32];
            id[..8].copy_from_slice(&i.to_be_bytes());
            assert_eq!(
                s.blob_get(BlobKind::Pending, &id).await.unwrap(),
                Some(i.to_be_bytes().to_vec())
            );
        }
        last_acked = n;
    }
}

// ------------------------------------------------------------------ test vectors

/// client.md C-21.1: the KV record check reproduces `testvectors/client.json`
/// `local_record` (generated by fsync-client).
#[test]
fn local_record_vectors() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testvectors/client.json");
    let v: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let recs = v["local_record"].as_array().unwrap();
    assert!(!recs.is_empty());
    for r in recs {
        let p = hex::decode(r["payload"].as_str().unwrap()).unwrap();
        assert_eq!(
            hex::encode(kvlog::record_check(&p)),
            r["check"].as_str().unwrap()
        );
    }
}
