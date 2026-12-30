use super::*;

fn full(rate: Rate) -> Bucket {
    Bucket {
        tokens: rate.burst,
        wall: 0,
        version: 0,
        expires: HOUR,
        hold: Hold::default(),
    }
}

// The first grant can reserve one or two requests depending on the
// interval between debits. Check the balance against the actual hold.
fn check_initial_debit(debit: &[u8], rate: Rate, requests: usize) -> Result<()> {
    assert_eq!(debit.len(), 56);
    let bucket = Bucket::parse(debit)?;
    let reserved = u64::from_be_bytes(*debit.last_chunk().unwrap());
    assert!((1..=2).contains(&reserved));
    assert!(bucket.tokens <= rate.burst - requests as f64 - reserved as f64);
    Ok(())
}

#[test]
#[ignore = "requires FSYNC_TEST_FDB_CLUSTER_FILE"]
fn prepaid_traffic_still_checks_the_persisted_balance_and_admission() -> Result<()> {
    let store = super::super::tests::open()?;
    let a = membership::Admission::new(None)?;
    store.pulse(&a, true, true)?;
    store.bind(&a, Instant::now())?;
    let rate = Rate::new(50., 200.);
    let charge = |id, kind| store.charge(&mut [(id, rate)], 1., kind, 1);
    let read = |key: &[u8]| get(&store.begin()?, key).map(Option::unwrap);

    let charged = Charge::Charged {
        granted: 1,
        retry_after: Duration::ZERO,
    };
    // A permit that expires unused suppresses grants for four seconds.
    // Try a fresh bucket if the commit took us past the 250 ms window.
    let mut observed = None;
    for index in 0..4 {
        let id = [17 + index; 32];
        let key = store.key(RATE, &[&[0u8][..], &id].concat());
        assert_eq!(charge(id, Budget::Traffic)?, charged);
        assert_eq!(read(&key)?.len(), 32);
        assert_eq!(charge(id, Budget::Traffic)?, charged);
        let debit = read(&key)?;
        let before = store.activity();
        match charge(id, Budget::Traffic)? {
            Charge::Prepaid(1) => {
                let after = store.activity();
                assert_eq!(after.traffic_commits, before.traffic_commits);
                assert_eq!(after.prepaid_grants, before.prepaid_grants + 1);
                check_initial_debit(&debit, rate, 1)?;
                assert_eq!(read(&key)?, debit);
                observed = Some((id, key));
                break;
            }
            other => assert_eq!(other, charged),
        }
    }
    let (id, key) = observed.expect("no live permit in four fresh traffic buckets");
    let protected = store.key(RATE, &[&[1u8][..], &id].concat());
    let charge = |kind| charge(id, kind);
    // Removing the persisted balance also invalidates any unspent
    // credits. This call must establish a new bucket from scratch.
    store.retry(|tx| {
        tx.clear(&key);
        Ok(())
    })?;
    assert_eq!(charge(Budget::Traffic)?, charged);
    assert_eq!(read(&key)?.len(), 32);
    for _ in 0..3 {
        assert_eq!(charge(Budget::Protected)?, charged);
        assert_eq!(read(&protected)?.len(), 32);
    }

    // Revoke the actual gate and schema independently while the
    // in-process admission remains current. Neither failure is a 429.
    for fence in [
        store.key(SCHEMA, &[]),
        store.key(membership::GATE, &a.id().to_be_bytes()),
    ] {
        let original = read(&fence)?;
        for _ in 0..2 {
            assert!(matches!(
                charge(Budget::Traffic)?,
                Charge::Prepaid(1) | Charge::Charged { granted: 1, .. }
            ));
        }
        let before = store.activity();
        store.retry(|tx| {
            tx.clear(&fence);
            Ok(())
        })?;
        assert!(matches!(
            charge(Budget::Traffic),
            Err(StoreError::Interrupted)
        ));
        assert_eq!(before.traffic_grants, store.activity().traffic_grants);
        store.retry(|tx| {
            tx.set(&fence, &original);
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn partial_credit_completes_before_a_conflict_or_denial() {
    let rate = Rate::new(50., 200.);
    let cache = Credits::default();
    let key = [9; 32];
    let mut bucket = full(rate);
    let charge = |bucket: &mut Bucket, requests| {
        bucket.decide(
            rate,
            Demand {
                wall: 0,
                version: 0,
                cost: 1.,
                requests,
            },
            Some((&cache, &key)),
        )
    };
    assert!(charge(&mut full(rate), 1).1.is_none());
    let (decision, grant) = charge(&mut bucket, 4);
    assert_eq!(
        decision,
        Charge::Charged {
            granted: 4,
            retry_after: Duration::ZERO
        }
    );
    assert_eq!(bucket.tokens, 194.);
    cache.finish(key, grant.unwrap(), &Ok(()));
    // Two paid requests finish as a read. Only the remaining
    // three need another attempt when they lose a write conflict.
    let debit = bucket.bytes();
    assert!(matches!(charge(&mut bucket, 5), (Charge::Prepaid(2), None)));
    assert_eq!(bucket.bytes(), debit);
    let mut lost = Bucket::parse(&debit).unwrap();
    let (decision, update) = charge(&mut lost, 3);
    assert!(matches!(decision, Charge::Charged { granted: 3, .. }));
    cache.finish(key, update.unwrap(), &Err(StoreError::Conflict));
    // A competing replica consumed the free balance. The uncommitted
    // grant from the failed attempt must not enter the credit cache.
    bucket.tokens = 1.;
    assert!(
        matches!(charge(&mut bucket, 3), (Charge::Charged {granted: 1, retry_after},None) if !retry_after.is_zero())
    );
    assert_eq!(bucket.tokens, 0.);
}

#[test]
fn shared_cutoff_can_roll_forward_on_the_next_fresh_debit() {
    let rate = Rate::new(50., 200.);
    let cache = Credits::default();
    let mut bucket = full(rate);
    cache.consume(&[8; 32], rate, &bucket.hold, 0, 1);
    for ms in [0, 100, 250] {
        let (_, grant) = bucket.decide(
            rate,
            Demand {
                wall: ms,
                version: ms * 1000,
                cost: 1.,
                requests: 2,
            },
            Some((&cache, &[8; 32])),
        );
        assert!(grant.is_some(), "no grant at {ms}");
    }
}

#[test]
fn reserved_tokens_cannot_refill_before_the_permits_expire() {
    let rate = Rate::new(50., 200.);
    let mut bucket = full(rate);
    let legacy = bucket.bytes();
    assert_eq!(legacy.len(), 32);
    bucket = Bucket::parse(&legacy).unwrap();
    let cache = Credits::default();
    let replica = Credits::default();
    // Six processes debit in the same window. Only a total of 12
    // extra credits can be held in this 200-token bucket.
    for _ in 0..6 {
        bucket.tokens -= 1.;
        let grant = bucket
            .hold
            .reserve(rate, &mut bucket.tokens, 0, 0, &Default::default())
            .unwrap();
        cache.insert([1; 32], grant);
    }
    assert_eq!(bucket.tokens, 182.);
    assert!(
        bucket
            .hold
            .reserve(rate, &mut bucket.tokens, 0, 0, &Default::default())
            .is_none()
    );
    let encoded = bucket.bytes();
    assert!(Bucket::parse(&encoded[..encoded.len() - 1]).is_err());
    bucket = Bucket::parse(&encoded).unwrap();
    bucket.refill(rate, 200, 200_000);
    assert_eq!(bucket.tokens, 188.);
    assert_eq!(
        replica
            .consume(&[1; 32], rate, &bucket.hold, 200_000, 8)
            .paid,
        0
    );
    assert_eq!(
        cache.consume(&[2; 32], rate, &bucket.hold, 200_000, 8).paid,
        0
    );
    assert_eq!(
        cache.consume(&[1; 32], rate, &bucket.hold, 249_999, 8).paid,
        2
    );
    assert_eq!(
        cache.consume(&[1; 32], rate, &bucket.hold, 249_999, 8).paid,
        0
    );
    // A full free pool cannot bank refill time while the holds are active.
    bucket.refill(rate, 270, 270_000);
    assert_eq!(bucket.tokens, 189.);
    assert_eq!(bucket.bytes().len(), 32);
    bucket.refill(rate, 1_000, 1_000_000);
    assert_eq!(bucket.tokens, 200.);
}

#[test]
fn traffic_credits_stay_within_the_shared_bucket_over_many_windows() {
    let rate = Rate::new(50., 200.);
    for offsets in [[0, 0, 0, 0], [1100, 0, 125, 200]] {
        let mut replicas: [_; 4] = std::array::from_fn(|_| Credits::default());
        let mut bucket = full(rate);
        let mut available = rate.burst;
        let mut used = 0;
        for ms in 0..40_000i64 {
            let version = ms * 1000;
            available = (available + 0.05).min(rate.burst);
            let index = (ms as usize / 3) % replicas.len();
            let wall = ms + offsets[index];
            // Alternate sparse periods, bursts and replica replacements.
            if ms % 509 == 0 {
                replicas[index] = Default::default();
            }
            let n = match ms % 4000 {
                0..=1550 if ms % 20 == 0 => 1,
                1551..=1580 => 18,
                1581..=2799 if ms % 20 == 0 => 1,
                _ => continue,
            };
            let cache = &replicas[index];
            let mut spent = 0;
            while spent < n {
                let mut next = Bucket::parse(&bucket.bytes()).unwrap();
                let (result, grant) = next.decide(
                    rate,
                    Demand {
                        wall,
                        version,
                        cost: 1.,
                        requests: n - spent,
                    },
                    Some((cache, &[1; 32])),
                );
                match result {
                    Charge::Prepaid(paid) => {
                        assert!(paid > 0);
                        assert!(grant.is_none());
                        spent += paid;
                    }
                    Charge::Charged { granted, .. } => {
                        if granted > 0 {
                            bucket = next;
                        }
                        if let Some(grant) = grant {
                            cache.finish([1; 32], grant, &Ok(()));
                        }
                        spent += granted;
                        break;
                    }
                }
            }
            used += spent;
            available -= spent as f64;
            assert!(
                available > -0.000001,
                "overdrawn at {ms} with offsets {offsets:?}"
            );
        }
        assert!(used > 1500, "{used} grants");
    }
}

#[test]
fn a_renewal_never_returns_tokens_even_when_writes_are_lost() {
    // Independent ideal buckets count only the requests we actually
    // served. Neither clock alone should let us spend a second burst.
    for rate in [
        Rate::new(50., 200.),
        Rate::new(1000., 500.),
        Rate::new(20., 64.),
    ] {
        let mut replicas: [_; 4] = std::array::from_fn(|_| Credits::default());
        let mut bucket = full(rate);
        let mut now = [0i64; 2];
        let mut available = [rate.burst; 2];
        let mut prepaid = 0;
        let mut seed = 7907u32;
        for i in 0..40_000 {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let index = (seed >> 30) as usize;
            if i % 97 == 0 {
                replicas[index] = Credits::default();
            }
            let pause = (i / 40) % 3;
            for clock in 0..2 {
                // Periodic idle intervals refill both clocks. Without
                // them the sustained overload keeps prepayment disabled.
                let elapsed = if i % 211 == 0 {
                    10_000
                } else if clock == pause {
                    0
                } else {
                    seed % 50
                };
                now[clock] += i64::from(elapsed);
                available[clock] =
                    (available[clock] + f64::from(elapsed) * rate.per_sec / 1000.).min(rate.burst);
            }
            let demand = Demand {
                wall: now[0],
                version: now[1] * 1000,
                cost: 1.,
                requests: if i % 8 == 0 {
                    1 + seed as usize % 18
                } else {
                    1
                },
            };
            let cache = &replicas[index];
            let mut next = Bucket::parse(&bucket.bytes()).unwrap();
            let (decision, grant) = next.decide(rate, demand, Some((cache, &[0; 32])));
            let used = match decision {
                Charge::Prepaid(n) => {
                    prepaid += n;
                    n
                }
                // A conflicting transaction did not commit. An ambiguous
                // commit can spend tokens but never creates local permits.
                Charge::Charged { .. } if i % 17 == 0 => {
                    if let Some(grant) = grant {
                        cache.finish([0; 32], grant, &Err(StoreError::Conflict));
                    }
                    continue;
                }
                Charge::Charged { granted, .. } => {
                    if granted > 0 {
                        bucket = next;
                    }
                    let result = if i % 23 == 0 {
                        Err(StoreError::Interrupted)
                    } else {
                        Ok(())
                    };
                    if let Some(grant) = grant {
                        cache.finish([0; 32], grant, &result);
                    }
                    if result.is_err() {
                        continue;
                    }
                    granted
                }
            };
            for (clock, tokens) in available.iter_mut().enumerate() {
                *tokens -= used as f64;
                assert!(
                    *tokens >= -0.000001,
                    "clock {clock} overdrawn at {i} for {rate:?}"
                );
            }
        }
        assert!(prepaid > 100, "only {prepaid} prepaid grants for {rate:?}");
    }
}

#[test]
fn concurrent_credit_consumption_is_single_use_and_rate_bound() {
    let rate = Rate::new(50., 200.);
    let mut bucket = full(rate);
    let cache = Credits::default();
    let grant = bucket
        .hold
        .reserve(rate, &mut bucket.tokens, 0, 0, &Default::default())
        .unwrap();
    cache.insert([9; 32], grant);
    let other = Rate::new(49., 200.);
    assert_eq!(cache.consume(&[9; 32], other, &bucket.hold, 1, 8).paid, 0);
    let (used, mut receipts) = std::thread::scope(|scope| {
        (0..32)
            .map(|_| scope.spawn(|| cache.consume(&[9; 32], rate, &bucket.hold, 1, 1)))
            .collect::<Vec<_>>()
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .fold((0, Vec::new()), |(spent, mut receipts), check| {
                receipts.extend(check.finished);
                (spent + check.paid, receipts)
            })
    });
    assert_eq!(used, 2);
    assert_eq!(receipts.len(), 1);
    // A spent grant can make room for another reservation exactly once,
    // even when all the callers hit the same bucket concurrently.
    bucket.refill(rate, 100, 100_000);
    assert_eq!(bucket.tokens, 198.);
    let grant = bucket
        .hold
        .reserve(
            rate,
            &mut bucket.tokens,
            100,
            100_000,
            &credits::Check {
                finished: receipts.pop(),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(bucket.tokens, 193.);
    cache.insert([9; 32], grant);
    bucket.refill(rate, 400, 400_000);
    assert_eq!(
        cache.consume(&[9; 32], rate, &bucket.hold, 400_000, 9).paid,
        0
    );
}

#[test]
fn size_a_grant_to_the_local_pace_and_available_balance() {
    let rate = Rate::new(50., 200.);
    for (interval, balance, requests, reserved) in [
        // A 250 ms window fits two fast requests, one slower one,
        // or no requests at all if this replica sees little traffic.
        (25, 200., 1, 2),
        (120, 200., 1, 1),
        (190, 200., 1, 0),
        // A busy account can prepay just one more request when a
        // group is already waiting. Low balances pay exactly.
        (25, 130., 1, 0),
        (25, 130., 4, 1),
        (25, 103., 4, 0),
    ] {
        let cache = Credits::default();
        let key = [8; 32];
        let mut b = full(rate);
        cache.consume(&key, rate, &b.hold, 0, 1);
        b.wall = interval;
        b.version = interval * 1000;
        b.tokens = balance;
        let (_, grant) = b.decide(
            rate,
            Demand {
                wall: b.wall,
                version: b.version,
                cost: 1.,
                requests,
            },
            Some((&cache, &key)),
        );
        assert_eq!(b.tokens, balance - (requests + reserved) as f64);
        if reserved > 0 {
            check_initial_debit(&b.bytes(), rate, requests).unwrap();
        }
        if let Some(update) = grant {
            cache.finish(key, update, &Ok(()));
        }
        assert_eq!(
            cache.consume(&key, rate, &b.hold, b.version + 1, 8).paid,
            reserved
        );
    }
}

#[test]
fn dispersed_requests_retain_burst_room_after_unused_grants() {
    let rate = Rate::new(50., 200.);
    for (n, target) in [1, 2, 4, 8, 16, 64]
        .into_iter()
        .flat_map(|n| [40, 48, 49, 50].map(|target| (n, target)))
    {
        let replicas: Vec<Credits> = (0..n).map(|_| Credits::default()).collect();
        let mut bucket = full(rate);
        let mut seed = 6753831u32;
        let mut prepaid = 0;
        let mut minimum = rate.burst;
        let mut sum = 0.;
        let ticks = 180 * target;
        for tick in 0..ticks {
            // Route at random for three simulated minutes, up to the full limit.
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let cache = &replicas[((u64::from(seed) * n as u64) >> 32) as usize];
            let wall = 1000 * tick / target;
            let (decision, update) = bucket.decide(
                rate,
                Demand {
                    wall,
                    version: wall * 1000,
                    cost: 1.,
                    requests: 1,
                },
                Some((cache, &[0; 32])),
            );
            match decision {
                Charge::Prepaid(1) => prepaid += 1,
                Charge::Charged { granted: 1, .. } => {
                    if let Some(update) = update {
                        cache.finish([0; 32], update, &Ok(()));
                    }
                }
                _ => panic!("denied {target}/s with {n} replicas at {wall} ms"),
            }
            minimum = minimum.min(bucket.tokens);
            sum += bucket.tokens;
        }
        let mean = sum / ticks as f64;
        eprintln!(
            "{n} replicas at {target}/s: {prepaid} prepaid, {mean:.1} free on average, low {minimum:.1}"
        );
        assert!(
            mean > if target == 40 { 185. } else { 140. },
            "at {target}/s, only {mean} free with {n} replicas"
        );
        if n == 1 && target == 40 {
            assert!(prepaid >= 5000);
        }
    }
}

#[test]
fn only_a_confirmed_conflict_can_restore_a_spent_receipt() {
    let rate = Rate::new(50., 200.);
    for (result, should_retry) in [
        (Err(StoreError::Conflict), true),
        (Err(StoreError::Interrupted), false),
    ] {
        let mut bucket = full(rate);
        let cache = Credits::default();
        let key = [3; 32];
        let demand = Demand {
            wall: 0,
            version: 1,
            cost: 1.,
            requests: 1,
        };
        let run = |b: &mut Bucket| b.decide(rate, demand, Some((&cache, &key)));
        assert!(run(&mut bucket).1.is_none());
        let (_, grant) = run(&mut bucket);
        cache.finish(key, grant.unwrap(), &Ok(()));
        for _ in 0..2 {
            assert!(matches!(run(&mut bucket), (Charge::Prepaid(1), None)));
        }
        // Below the initial reservation threshold only a successful
        // renewal of the previous spent grant can prepay anything.
        bucket.tokens = 100.;
        let mut attempt = Bucket::parse(&bucket.bytes()).unwrap();
        let (_, update) = run(&mut attempt);
        cache.finish(key, update.unwrap(), &result);
        let (charge, retry) = run(&mut bucket);
        assert!(matches!(charge, Charge::Charged { granted: 1, .. }));
        assert_eq!(retry.is_some(), should_retry);
        assert_eq!(bucket.tokens, if should_retry { 94. } else { 99. });
    }
}

#[test]
fn alternating_replica_offsets_preserve_subcapacity_traffic() {
    for (interval, offsets) in [
        (25, &[0, 50, 100][..]),
        (40, &[300, 0, 0, 0, 0, 0, 0, 0][..]),
    ] {
        let rate = Rate::per(50., 1., 200.);
        let mut b = Bucket {
            tokens: rate.burst,
            wall: 0,
            version: 0,
            expires: 0,
            hold: Hold::default(),
        };
        for i in 0..(120_000 / interval) {
            let now = i * interval;
            b.refill(rate, now + offsets[i as usize % offsets.len()], now * 1000);
            assert!(b.tokens >= 1., "false denial at {now} ms with {offsets:?}");
            b.tokens -= 1.;
        }
    }
}

#[test]
fn a_stalled_clock_cannot_release_multiple_bursts_when_it_catches_up() {
    let rate = Rate::new(10., 10.);
    for wall_first in [false, true] {
        let mut b = full(rate);
        b.tokens = 0.;
        let mut spent = 0.;
        for step in 1..=20 {
            let early = 10_000;
            let late = 500 * step;
            let (wall, version) = if wall_first {
                (early, late)
            } else {
                (late, early)
            };
            b.refill(rate, wall, version * 1000);
            spent += b.tokens;
            b.tokens = 0.;
            assert!(spent <= rate.burst, "{spent} tokens on one clock tick");
        }
        assert_eq!(spent, rate.burst);
        b.refill(rate, 10_100, 10_100_000);
        assert_eq!(b.tokens, 1.);
    }
}

#[test]
fn time_cannot_be_banked_past_the_burst_or_credited_twice() {
    let rate = Rate::per(100., 1., 5.);
    let mut b = Bucket {
        tokens: 0.,
        wall: 0,
        version: 0,
        expires: 0,
        hold: Hold::default(),
    };
    b.refill(rate, 60_000, 0);
    assert_eq!(b.tokens, 0.);
    b.refill(rate, 0, 60_000_000);
    assert_eq!(b.tokens, 0.);
    b.refill(rate, 60_000, 60_000_000);
    assert_eq!(b.tokens, 5.);
    b.tokens = 0.;
    for offset in [0, 0, 1000, 1000, 9999, 10_000] {
        b.refill(rate, 70_000, 60_000_000 + offset);
    }
    assert_eq!(b.tokens, 1.);
}

#[test]
fn neither_clock_alone_can_restore_a_burst() {
    let b = Bucket {
        tokens: 0.,
        wall: 100,
        version: 1000,
        expires: 200,
        hold: Hold::default(),
    };
    assert!(!b.expired(200, 1000));
    assert!(!b.expired(100, 101_000));
    assert!(b.expired(200, 101_000));
}
