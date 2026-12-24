use super::*;
use crate::ratelimit::{Budget, Rate};
use crate::store::{MetaStore, Signal, WriteRetry};
use membership::Admission;

pub(super) fn open() -> Result<FoundationStore> {
    FoundationStore::open(&FoundationConfig {
        cluster_file: Some(
            std::env::var_os("FSYNC_TEST_FDB_CLUSTER_FILE")
                .unwrap()
                .into(),
        ),
        prefix: Some(hex::encode(crate::ids::random_bytes::<8>().unwrap())),
        ..Default::default()
    })
}

#[test]
#[ignore = "requires FSYNC_TEST_FDB_CLUSTER_FILE"]
fn admission_loss_fences_an_inflight_write_and_live_authorization() -> Result<()> {
    let store = open()?;
    let a = Admission::new(None)?;
    store.pulse(&a, true, true)?;
    store.bind(&a, Instant::now())?;
    let mut received = a.live.subscribe();
    let raw = store.begin()?;
    store.fence(&raw)?;
    raw.set(&store.key(Table::Host.id(), b"in-flight"), b"must abort");
    let result = store.write_attempt(&mut WriteRetry::default(), &mut |tx| {
        tx.broadcast(Signal::Live {
            message: &a.id().to_be_bytes(),
            seal: &|_| unreachable!(),
        })?;
        let gate = store.key(Table::Host.id(), b"authz");
        tx.get(Table::Host, b"authz")?;
        store.retry(|other| {
            other.set(&gate, b"revoked");
            Ok(())
        })?;
        Ok(())
    });
    assert!(matches!(result, Err(StoreError::Conflict)), "{result:?}");
    assert!(received.try_recv().is_err());
    store.offline();
    let b = Admission::new(None)?;
    assert!(store.pulse(&b, true, true)?.leader);
    store.bind(&b, Instant::now())?;
    assert!(matches!(commit(raw), Err(StoreError::Conflict)));
    store.read(&mut |tx| {
        assert!(tx.get(Table::Host, b"in-flight")?.is_none());
        Ok(())
    })?;
    assert!(store.pulse(&a, false, true).is_err());
    Ok(())
}

#[test]
#[ignore = "requires FSYNC_TEST_FDB_CLUSTER_FILE"]
fn cursor_pages_same_transaction_retention_and_live_never_stored() -> Result<()> {
    let store = open()?;
    let a = Admission::new(Some(("127.0.0.1:1".parse().unwrap(), vec![1])))?;
    let mut cursor = store.after(store.pulse(&a, true, false)?.version);
    store.bind(&a, Instant::now())?;
    let mut live = a.live.subscribe();
    let marker = crate::ids::random_bytes::<48>().unwrap();
    let frame = [&a.id().to_be_bytes()[..], &marker].concat();
    let records = (0..1025u32)
        .map(|n| n.to_be_bytes().to_vec())
        .collect::<Vec<_>>();
    store.write(&mut |tx| {
        tx.broadcast(Signal::Ordered(&records[..100]))?;
        tx.broadcast(Signal::Ordered(&records[100..]))?;
        tx.broadcast(Signal::Live {
            message: &frame,
            seal: &|_| unreachable!(),
        })?;
        assert!(live.try_recv().is_err());
        Ok(())
    })?;
    assert_eq!(live.try_recv().unwrap().as_ref(), frame);
    let mut got = Vec::new();
    let mut pages = 0;
    let old = cursor.clone();
    loop {
        let page = store.poll(&cursor)?;
        got.extend(page.records);
        pages += 1;
        cursor = page.cursor;
        if page.caught_up {
            break;
        }
    }
    assert_eq!(pages, 3);
    assert_eq!(got, records);
    let (lo, hi) = prefix_range(&store.root);
    for (_, v) in range(&store.begin()?, lo, hi, 2000, false)? {
        assert!(!v.windows(marker.len()).any(|x| x == marker));
    }
    store.expire_relay(cursor.version)?;
    assert!(matches!(store.poll(&old), Err(StoreError::Interrupted)));
    assert!(store.poll(&cursor)?.records.is_empty());
    Ok(())
}

#[test]
#[ignore = "requires FSYNC_TEST_FDB_CLUSTER_FILE"]
fn token_buckets_are_atomic_across_classes_and_failures() -> Result<()> {
    let store = open()?;
    let rate = Rate::per(1., 3600., 1.);
    let a = ([1; 32], rate);
    let b = ([2; 32], rate);
    assert!(store.charge(&mut [a], 1., Budget::Traffic)?.is_zero());
    assert!(store.charge(&mut [a], 1., Budget::Protected)?.is_zero());
    assert!(!store.charge(&mut [b, a], 1., Budget::Protected)?.is_zero());
    assert!(store.charge(&mut [b], 1., Budget::Protected)?.is_zero());
    assert!(!store.charge(&mut [b], 1., Budget::Protected)?.is_zero());
    assert_eq!(store.sweep_limits()?, 0);
    Ok(())
}
