use super::*;
use crate::ratelimit::{Budget, Charge, Rate};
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
    let granted = Charge::Charged {
        granted: 1,
        retry_after: std::time::Duration::ZERO,
    };
    let denied = |result| matches!(result, Charge::Charged { granted: 0, retry_after } if !retry_after.is_zero());
    assert_eq!(store.charge(&mut [a], 1., Budget::Traffic, 1)?, granted);
    assert_eq!(store.charge(&mut [a], 1., Budget::Protected, 1)?, granted);
    assert!(denied(store.charge(
        &mut [b, a],
        1.,
        Budget::Protected,
        1
    )?));
    assert_eq!(store.charge(&mut [b], 1., Budget::Protected, 1)?, granted);
    assert!(denied(store.charge(&mut [b], 1., Budget::Protected, 1)?));
    let c = ([3; 32], rate);
    // Only pending traffic may be grouped. A fractional charge cannot
    // issue a credit in excess of one bucket or leak across classes.
    assert!(
        matches!(store.charge(&mut [c], 0.25, Budget::Traffic, 9)?, Charge::Charged { granted: 4, retry_after } if !retry_after.is_zero())
    );
    assert!(store.charge(&mut [c], 0.25, Budget::Protected, 2).is_err());
    assert!(store.charge(&mut [c, a], 0.25, Budget::Traffic, 2).is_err());
    assert_eq!(store.charge(&mut [c], 1., Budget::Protected, 1)?, granted);
    assert!(denied(store.charge(
        &mut [c],
        0.25,
        Budget::Traffic,
        128
    )?));
    assert_eq!(store.sweep_limits()?, 0);
    Ok(())
}

#[test]
#[ignore = "requires FSYNC_TEST_FDB_CLUSTER_FILE"]
fn only_reports_advance_past_their_original_snapshot() -> Result<()> {
    let db = open()?;
    let change = |i| db.write(&mut |tx| tx.put(Table::Log, b"row", &[i]));
    change(1)?;
    db.read(&mut |tx| {
        assert_eq!(tx.get(Table::Log, b"row")?, Some(vec![1]));
        change(2)?;
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let page = tx.scan(
            Table::Log,
            crate::store::KeyRange::all(),
            1,
            crate::store::Dir::Asc,
        )?;
        assert_eq!(page[0].1, [1]);
        Ok(())
    })?;
    db.read_report(&mut |tx| {
        assert_eq!(tx.get(Table::Log, b"row")?, Some(vec![2]));
        change(3)?;
        std::thread::sleep(std::time::Duration::from_millis(1100));
        assert_eq!(tx.get(Table::Log, b"row")?, Some(vec![3]));
        Ok(())
    })
}

#[test]
#[ignore = "requires FSYNC_TEST_FDB_CLUSTER_FILE"]
fn a_busy_local_queue_counts_as_a_wait_and_not_a_conflict() -> Result<()> {
    let store = open()?;
    let gate = store.limits.gate(Table::AcctReserved, b"busy");
    let turn = gate.try_lock_owned().unwrap();
    let mut add = |tx: &mut dyn crate::WriteTx| tx.add(Table::AcctReserved, b"busy", 1);
    let blocked = store.write_attempt(&mut WriteRetry::default(), &mut add);
    assert!(matches!(blocked, Err(StoreError::Conflict)));
    drop(turn);
    store.write_attempt(&mut WriteRetry::default(), &mut add)?;
    let seen = store.activity();
    assert_eq!(
        (
            seen.attempts,
            seen.commits,
            seen.conflicts,
            seen.local_waits
        ),
        (1, 1, 0, 1)
    );
    Ok(())
}
