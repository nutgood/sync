//! Exercise the production deletion path against real disposable PostgreSQL
//! and S3 storage. Include a partial last page and verify each key independently.
mod common;

use bytes::Bytes;
use common::{H, rand32};
use fsync_server::{
    BlobKey,
    store::{
        Dir, KeyRange, StoreError, Table, run_read, run_write, tables::ObjectReapRow,
        tables::object_reap,
    },
    workers::storage::run_blob_deletes,
};
use futures_util::{StreamExt, stream};
use std::{fs::OpenOptions, io::Write, time::Instant};

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "fresh disposable PG and object namespace, see docs/scale.md"]
async fn delete_retired_objects() {
    let n: usize = std::env::var("FSYNC_BENCH_OBJECTS").map_or(4097, |s| s.parse().unwrap());
    assert!((1..=1_000_000).contains(&n));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(std::env::var_os("FSYNC_BENCH_OUTPUT").unwrap())
        .unwrap();
    let (a, b) = H::cluster_pair().await;
    let state = a.srv.server().state();
    let observer = b.srv.server().state();
    let empty = || {
        run_read(observer.meta.clone(), |tx| {
            for t in [Table::Blob, Table::ObjectReap] {
                assert!(
                    tx.scan(t, KeyRange::all(), 1, Dir::Asc)?.is_empty(),
                    "requires an empty disposable store"
                );
            }
            Ok::<_, StoreError>(())
        })
    };
    empty().await.unwrap();
    let objects: Vec<_> = (0..n).map(|_| BlobKey(rand32())).collect();
    let sentinel = BlobKey(rand32());
    let seed = Instant::now();
    stream::iter(objects.iter().copied().chain([sentinel]))
        .for_each_concurrent(32, |object| async move {
            state
                .blobs
                .put(object, Bytes::from_static(b"retired"))
                .await
                .unwrap();
        })
        .await;
    let due = state.now_ms() - 1;
    for group in objects.chunks(256) {
        let group = group.to_vec();
        run_write(state.meta.clone(), move |tx| {
            tx.prepare_writes(
                &mut group
                    .iter()
                    .map(|o| (Table::ObjectReap, object_reap::key(due, &o.0))),
            )?;
            for o in &group {
                object_reap::T.put(
                    tx,
                    &object_reap::key(due, &o.0),
                    &ObjectReapRow {
                        placement: None,
                        pending: false,
                        attempts: 0,
                    },
                )?;
            }
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
    }
    let seed_seconds = seed.elapsed().as_secs_f64();
    let before = state.activity().database.unwrap();
    let start = Instant::now();
    assert_eq!(run_blob_deletes(state).await.unwrap(), n as u64);
    let seconds = start.elapsed().as_secs_f64();
    let after = state.activity().database.unwrap();
    assert_eq!(after.table_writes, before.table_writes);
    empty().await.unwrap();
    assert_eq!(run_blob_deletes(observer).await.unwrap(), 0);
    stream::iter(objects)
        .for_each_concurrent(32, |o| async move {
            assert_eq!(observer.blobs.len(o).await.unwrap(), None);
        })
        .await;
    assert_eq!(observer.blobs.len(sentinel).await.unwrap(), Some(7));
    observer.blobs.delete(sentinel).await.unwrap();
    let result = serde_json::json!({
        "objects":n,"seed_seconds":seed_seconds,"seconds":seconds,"objects_per_sec":n as f64/seconds,
        "commits":after.commits-before.commits,"retries":after.retries-before.retries
    });
    println!("{result}");
    writeln!(file, "{result}").unwrap();
}
