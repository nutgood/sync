use super::*;
use crate::testing::{TestOptions, TestServer};

const A: Space = [22; 16];
const B: Space = [23; 16];

struct Fixture {
    server: TestServer,
    _dir: tempfile::TempDir,
}

/// Two pools. An encrypted space without an inventory has nothing to
/// publish, so its pass succeeds and only the scheduling matters.
async fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let mut settings = String::new();
    for pool in ["a", "b"] {
        let path = dir.path().join(pool);
        std::fs::create_dir(&path).unwrap();
        settings += &format!("[pools.{pool}]\ndriver='filesystem'\nroot={path:?}\nmount='local'\n");
    }
    let file = dir.path().join("storage.toml");
    std::fs::write(&file, settings).unwrap();
    let mut options = TestOptions::default();
    options
        .config
        .get_or_insert_with(Config::default)
        .storage_file = Some(file);
    Fixture {
        server: TestServer::start(options).await,
        _dir: dir,
    }
}

impl Fixture {
    fn state(&self) -> AppState {
        self.server.server().state().clone()
    }

    async fn write<T: Send + 'static>(
        &self,
        mut f: impl FnMut(&mut dyn WriteTx, Ms) -> Result<T, StoreError> + Send + 'static,
    ) -> T {
        let st = self.state();
        run_write(st.meta.clone(), move |tx| f(tx, st.now_ms()))
            .await
            .unwrap()
    }

    async fn add(&self, space: Space, pool: &'static str) {
        self.write(move |tx, now| {
            t::space::T.put(
                tx,
                &t::space::key(&space),
                &t::SpaceRow {
                    confidentiality: Confidentiality::E2ee,
                    namespace: "test".into(),
                    owner: [10; 32],
                    parent: None,
                    region: "default".into(),
                    status: "active".into(),
                    created_ms: 1,
                    deleted_ms: None,
                    min_suite: 1,
                },
            )?;
            put(
                tx,
                BINDING,
                &space,
                &Assignment {
                    pool: pool.into(),
                    layout: Layout::Native,
                },
            )?;
            State {
                enabled: true,
                ..Default::default()
            }
            .schedule(tx, &space, Some(now))
        })
        .await;
    }

    async fn saved(&self, space: Space) -> State {
        run_read(self.state().meta.clone(), move |tx| {
            get::<State>(tx, STATE, &space)
        })
        .await
        .unwrap()
        .unwrap()
    }

    /// The commit path: a durable wakeup, then the kick after the commit.
    async fn commit(&self, space: Space) {
        assert!(self.write(move |tx, now| wake(tx, &space, now)).await);
        self.state().kicks.kick(crate::Worker::NativeFiles);
    }

    async fn claim(&self) -> Option<Lease> {
        let st = self.state();
        let now = st.now_ms();
        let (key, space, _) = due(&st, now, None).await.unwrap().into_iter().next()?;
        let ctx = st.clone();
        run_write(st.meta.clone(), move |tx| {
            acquire(tx, &ctx, &key, space, now)
        })
        .await
        .unwrap()
    }

    async fn until(&self, what: &str, mut test: impl AsyncFnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(20), async {
            while !test().await {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out: {what}"));
    }

    async fn leased(&self, space: Space) {
        self.until("claimed", async || self.saved(space).await.lease.is_some())
            .await;
    }

    async fn checked(&self, space: Space) {
        self.until("checked", async || {
            let state = self.saved(space).await;
            state.checked_ms.is_some() && state.lease.is_none()
        })
        .await;
    }
}

#[tokio::test]
async fn one_claim_at_a_time_and_a_late_receipt_cannot_win() {
    let f = fixture().await;
    f.add(A, "a").await;
    let (a, b) = tokio::join!(f.claim(), f.claim());
    assert_ne!(a.is_some(), b.is_some());
    let old = a.or(b).unwrap();
    old.fence().await.unwrap();
    assert!(f.claim().await.is_none());
    f.server
        .clock
        .advance(Duration::from_millis(LEASE_MS as u64 + 1));
    let next = f.claim().await.unwrap();
    assert_ne!(next.token, old.token);
    assert_eq!(old.fence().await, Err(Failure::Lease));
    assert_eq!(old.commit(|_| Ok(())).await, Err(Failure::Lease));
    // The tree changed during publication. A replacement pass can be
    // claimed on the same clock tick without waiting for a periodic scan.
    next.finish(Ok(reconcile::Scan::untracked(Some(1))))
        .await
        .unwrap();
    let catch_up = f.claim().await.expect("follow-up should already be due");
    catch_up
        .finish(Ok(reconcile::Scan::untracked(Some(0))))
        .await
        .unwrap();
    old.finish(Ok(reconcile::Scan::untracked(Some(1234))))
        .await
        .unwrap();
    let saved = f.saved(A).await;
    assert_eq!(saved.published, Some(0));
    assert_eq!(saved.lease, None);
}

#[test]
fn pauses_grow_to_a_limit_and_leave_time_between_long_listings() {
    let idle = |n, listing| backoff(SCAN_MS, n, 60_000, listing);
    assert_eq!(
        (0..6).map(|n| idle(n, 0)).collect::<Vec<_>>(),
        [5_000, 10_000, 20_000, 40_000, 60_000, 60_000]
    );
    assert_eq!(idle(255, 0), 60_000);
    assert_eq!(idle(0, 200_000), 800_000);
    assert_eq!(idle(0, Ms::MAX), LISTING_LIMIT_MS);
    // An operator can keep the shortest interval, or allow a much longer one.
    assert_eq!(backoff(SCAN_MS, 200, 5_000, 1), 5_000);
    assert_eq!(backoff(SCAN_MS, 200, 86_400_000, 1), 86_400_000);
}

#[test]
fn stuck_volumes_leave_room_for_the_others() {
    let volume = |n: usize| (format!("pool-{n}"), None);
    let mut active = BTreeMap::new();
    let mut admit = |n: usize, id: u8| {
        let ok = fits(&active, &[id; 16], &volume(n));
        if ok {
            active.insert([id; 16], volume(n));
        }
        ok
    };
    // Two unresponsive volumes take their own share.
    assert_eq!((0..10).filter(|i| admit(0, *i)).count(), PER_VOLUME);
    assert_eq!((10..20).filter(|i| admit(1, *i)).count(), PER_VOLUME);
    // Everyone else still gets one pass at a time, up to a fixed total.
    assert!(admit(2, 20));
    assert!(!admit(2, 21));
    assert_eq!((3..40).filter(|n| admit(*n, 100 + *n as u8)).count(), 7);
    assert_eq!(active.len(), STUCK);
    assert!(!fits(&BTreeMap::from([(A, volume(0))]), &A, &volume(1)));
}

#[tokio::test]
async fn a_hung_pass_only_holds_up_its_own_volume() {
    let f = fixture().await;
    let st = f.state();
    let hung: Vec<Space> = (1..=4).map(|i| [i; 16]).collect();
    f.add(hung[0], "a").await;
    st.pools.passes.hold(hung[0]);
    let worker = tokio::spawn(serve(st.clone()));
    f.leased(hung[0]).await;
    // A space that becomes due later on the same volume does not wait.
    f.add(A, "a").await;
    f.commit(A).await;
    f.checked(A).await;
    assert!(f.saved(hung[0]).await.lease.is_some());
    // Now stall every slot of this volume.
    for space in &hung[1..] {
        st.pools.passes.hold(*space);
        f.add(*space, "a").await;
        f.commit(*space).await;
        f.leased(*space).await;
    }
    f.write(|tx, now| {
        let mut state = get::<State>(tx, STATE, &A)?.unwrap();
        state.checked_ms = None;
        state.schedule(tx, &A, Some(now))
    })
    .await;
    // This one sorts behind it in the queue.
    f.add(B, "b").await;
    f.commit(B).await;
    f.checked(B).await;
    assert!(f.saved(A).await.lease.is_none());
    assert_eq!(f.saved(A).await.checked_ms, None);
    // The wakeup of the skipped space is not lost.
    st.pools.passes.release(&hung[2]);
    f.checked(A).await;
    for space in &hung {
        st.pools.passes.release(space);
    }
    for space in &hung {
        f.checked(*space).await;
    }
    f.until("idle", async || idle(&st)).await;
    worker.abort();
}

#[tokio::test]
async fn an_idle_space_backs_off_until_a_commit() {
    let f = fixture().await;
    let st = f.state();
    f.add(A, "a").await;
    let mut pauses = Vec::new();
    for _ in 0..5 {
        assert_eq!(run(&st).await.unwrap(), 1);
        assert_eq!(run(&st).await.unwrap(), 0);
        let state = f.saved(A).await;
        let pause = state.due.unwrap() - state.checked_ms.unwrap() as Ms;
        pauses.push(pause);
        f.server.clock.advance(Duration::from_millis(pause as u64));
    }
    assert_eq!(pauses, [10_000, 20_000, 40_000, 60_000, 60_000]);
    assert_eq!(run(&st).await.unwrap(), 1);
    f.commit(A).await;
    assert_eq!(run(&st).await.unwrap(), 1);
}

#[tokio::test]
async fn failures_back_off_but_a_change_during_the_pass_does_not_wait() {
    let f = fixture().await;
    f.add(A, "a").await;
    let fail = async |change: bool| {
        let lease = f.claim().await.unwrap();
        if change {
            f.write(|tx, now| {
                assert!(!wake(tx, &A, now)?, "the running pass covers it");
                t::space_head::T.put(
                    tx,
                    &t::space_head::key(&A),
                    &t::HeadRow {
                        seq: 7,
                        head: [7; 32],
                        oldest_seq: 1,
                        keyring_len: 1,
                        keyring_hash: [7; 32],
                        epoch: 1,
                    },
                )
            })
            .await;
        }
        let now = f.state().now_ms();
        lease.finish(Err(Failure::Unavailable)).await.unwrap();
        let state = f.saved(A).await;
        assert!(state.reason.is_some());
        let pause = state.due.unwrap() - now;
        f.server
            .clock
            .advance(Duration::from_millis(pause as u64 + 1));
        pause / 1000
    };
    let mut pauses = Vec::new();
    for change in [false, false, false, false, false, true, false] {
        pauses.push(fail(change).await);
    }
    assert_eq!(pauses, [10, 20, 40, 60, 60, 5, 10]);
    // One success starts over.
    assert_eq!(run(&f.state()).await.unwrap(), 1);
    assert_eq!(f.saved(A).await.failures, 0);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn items_which_need_the_host_are_tried_less_often() {
    let f = fixture().await;
    f.add(A, "a").await;
    let mut pauses = Vec::new();
    for (why, seq) in [
        (Failure::Ownership, 0),
        (Failure::Permissions, 0),
        (Failure::Ownership, 0),
        (Failure::Ownership, 0),
        (Failure::Ownership, 0),
        // Other items keep their interval, and so does a space in use.
        (Failure::AccessDenied, 0),
        (Failure::Ownership, 0),
        (Failure::Ownership, 1),
        (Failure::Ownership, 0),
    ] {
        let lease = f.claim().await.unwrap();
        let now = f.state().now_ms();
        let scan = reconcile::Scan {
            waiting: true,
            issues: vec![("theirs".into(), why)],
            ..reconcile::Scan::untracked(Some(seq))
        };
        lease.finish(Ok(scan)).await.unwrap();
        let state = f.saved(A).await;
        assert!(state.passed && state.attention == 1);
        let pause = state.due.unwrap() - now;
        f.server
            .clock
            .advance(Duration::from_millis(pause as u64 + 1));
        pauses.push(pause / 1000);
    }
    assert_eq!(pauses, [10, 20, 40, 60, 60, 10, 10, 0, 10]);
}

#[tokio::test]
async fn stale_and_damaged_entries_do_not_hide_the_rest_of_the_queue() {
    let f = fixture().await;
    let st = f.state();
    f.write(|tx, now| {
        for i in 0..PAGE as u32 + 10 {
            let mut space = [1; 16];
            space[..4].copy_from_slice(&i.to_be_bytes());
            tx.put(Table::Host, &queue_key(DUE, now - 100, &space), &[1])?;
        }
        let broken = [2; 16];
        tx.put(Table::Host, &[STATE, &broken].concat(), b"damaged")?;
        tx.put(Table::Host, &queue_key(DUE, now - 50, &broken), &[1])
    })
    .await;
    f.add(A, "a").await;
    assert!(run(&st).await.is_err(), "the damaged record is reported");
    f.checked(A).await;
    let left = due(&st, st.now_ms(), None).await.unwrap();
    assert_eq!(left.len(), 1, "only the damaged entry remains");
}

#[tokio::test]
async fn shutdown_releases_running_passes_and_ignores_hung_ones() {
    let f = fixture().await;
    let st = f.state();
    for space in [A, B] {
        f.add(space, "a").await;
        st.pools.passes.hold(space);
    }
    let worker = tokio::spawn(serve(st.clone()));
    f.leased(A).await;
    f.leased(B).await;
    st.coordination.drain();
    tokio::time::timeout(Duration::from_secs(5), worker)
        .await
        .expect("the loop does not wait for storage")
        .unwrap();
    assert!(!idle(&st));
    st.pools.passes.release(&A);
    f.until("released", async || f.saved(A).await.lease.is_none())
        .await;
    // The next process can continue at once and reports no failure.
    let state = f.saved(A).await;
    assert!(state.due.unwrap() <= st.now_ms());
    assert_eq!((state.reason, state.failures), (None, 0));
    // An unresponsive mount keeps its lease until it expires.
    assert!(f.saved(B).await.lease.is_some());
    assert_eq!(run(&st).await.unwrap(), 0, "nothing starts while draining");
    st.pools.passes.release(&B);
    f.until("idle", async || idle(&st)).await;
}

#[tokio::test]
async fn an_interrupted_loop_does_not_strand_its_passes() {
    let f = fixture().await;
    let st = f.state();
    f.add(A, "a").await;
    st.pools.passes.hold(A);
    let first = tokio::spawn(serve(st.clone()));
    f.leased(A).await;
    // Lost coordination aborts the loop. Its successor sees the same slots.
    first.abort();
    let next = tokio::spawn(serve(st.clone()));
    assert!(!idle(&st));
    st.pools.passes.release(&A);
    f.checked(A).await;
    next.abort();
}

#[tokio::test]
async fn a_server_waits_for_passes_but_not_for_a_hung_mount() {
    for hung in [false, true] {
        let f = fixture().await;
        let st = f.state();
        f.add(A, "a").await;
        st.pools.passes.hold(A);
        let worker = tokio::spawn(serve(st.clone()));
        f.leased(A).await;
        let start = std::time::Instant::now();
        let http = async {
            st.coordination.drain();
            if !hung {
                let st = st.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    st.pools.passes.release(&A);
                });
            }
            Ok(())
        };
        crate::cluster::serve(&st, Duration::from_secs(60), http)
            .await
            .unwrap();
        assert!(start.elapsed() < Duration::from_secs(15));
        assert_eq!(idle(&st), !hung);
        assert_eq!(f.saved(A).await.lease.is_some(), hung);
        st.pools.passes.release(&A);
        worker.await.unwrap();
    }
}

#[tokio::test]
async fn issues_and_churn_keep_the_last_publication_and_old_rows_load() {
    // The row as written by releases without partial progress.
    #[derive(Serialize)]
    struct Old {
        placement: u64,
        writer: Option<AccountId>,
        enabled: bool,
        due: Option<Ms>,
        lease: Option<[u8; 16]>,
        root: Option<String>,
        published: Option<u64>,
        listing: Option<tree::Digest>,
        checked_ms: Option<u64>,
        reason: Option<String>,
    }
    let old = Old {
        placement: 2,
        writer: None,
        enabled: true,
        due: None,
        lease: None,
        root: Some("root".into()),
        published: Some(7),
        listing: Some([1; 32]),
        checked_ms: Some(1),
        reason: None,
    };
    let bytes = encode_row(Table::Host, &old).unwrap();
    let state: State = decode_row(Table::Host, &bytes).unwrap();
    assert!(state.complete_at(7) && !state.complete_at(8) && state.ready());
    assert_eq!((state.scanned, state.attention), (None, 0));

    let (_dir, _cfg, db) = crate::pools::tests::fixture();
    let space = [4; 16];
    let step = |issues: Vec<(&str, Failure)>, waiting| {
        let scan = reconcile::Scan {
            waiting,
            issues: issues.into_iter().map(|(p, e)| (p.into(), e)).collect(),
            ..reconcile::Scan::untracked(Some(8))
        };
        let bytes = bytes.clone();
        run_write(db.clone(), move |tx| {
            let mut state = match get::<State>(tx, STATE, &space)? {
                Some(state) => state,
                None => decode_row(Table::Host, &bytes)?,
            };
            state.settle(tx, &space, &scan)?;
            put(tx, STATE, &space, &state)?;
            let shown = get::<Vec<StorageIssue>>(tx, ISSUES, &space)?;
            Ok::<_, StoreError>((state, shown.unwrap_or_default()))
        })
    };
    // A missing file waits for its second scan.
    let (state, shown) = step(vec![], true).await.unwrap();
    assert!(shown.is_empty() && state.reason.is_none());
    assert_eq!(state.published, Some(7));
    assert!(!state.complete_at(7) && !state.complete_at(8));
    // A busy file may finish by itself. A link needs a person.
    let (state, shown) = step(vec![("a", Failure::Changed)], true).await.unwrap();
    assert!(state.reason.is_none() && shown.len() == 1);
    let mut many = vec![("a", Failure::Changed); 30];
    many.push(("link", Failure::Unsupported));
    let (state, shown) = step(many, true).await.unwrap();
    assert!(state.reason.is_some_and(|r| !r.contains("link")));
    assert_eq!((state.attention, shown.len()), (31, ISSUES_SHOWN));
    assert_eq!(shown[0].path, "link");
    assert_eq!(state.published, Some(7));
    let (state, shown) = step(vec![], false).await.unwrap();
    assert!(state.complete_at(8) && shown.is_empty());
}

#[test]
fn long_paths_keep_their_names() {
    assert_eq!(shorten("a/b"), "a/b");
    let long = format!("{}/é/name.txt", "é/".repeat(2000));
    let short = shorten(&long);
    assert!(short.len() <= ISSUE_PATH + 4);
    assert!(short.starts_with('…') && short.ends_with("/é/name.txt"));
}
