//! Opt-in measurement of actual, signed requests and local application rows.
//! No background client loop or high-latency simulation during the import.
use super::*;
use fsync_client::references::Access;
use fsync_e2e::{Action, Matcher};
use fsync_server::{
    domain::references::{cleanup_page, measurement},
    run_read, run_write,
    store::{Dir, KeyRange, Table},
};
use fsync_sqlite::{
    Database, Schema, Value,
    references::{Binding, Connection, Plan, SCHEMA, Tables},
};
use std::time::Instant;

fn start(device: &TestDevice, latency: u64) -> Instant {
    device.net.take_traffic();
    device.net.set_round_trip(Duration::from_millis(latency));
    Instant::now()
}

fn report(
    n: usize,
    mode: &str,
    step: &str,
    ms: u64,
    device: &TestDevice,
    time: Instant,
    extra: serde_json::Value,
) {
    let elapsed = time.elapsed().as_secs_f64() * 1000.;
    device.net.set_round_trip(Duration::ZERO);
    let t = device.net.take_traffic();
    let data = serde_json::json!({"albums":n,"mode":mode,"phase":step,"rttMs":ms,"elapsedMs":elapsed,
        "requests":t.requests,"referenceRequests":t.references,"sent":t.sent,"received":t.received,
        "commits":t.commits,"deliveries":t.deliveries,"detail":extra});
    println!("REFERENCE {data}");
}

fn seed(n: usize) -> String {
    format!("INSERT INTO assets VALUES(x'01','Snow',x'01');
        WITH RECURSIVE nums(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM nums WHERE i<{n})
        INSERT INTO albums SELECT CAST(printf('album-%08d',i) AS BLOB),printf('Album %d',i) FROM nums;
        INSERT INTO album_assets SELECT id,x'01',1,'At home' FROM albums;")
}

fn schema() -> Schema {
    Schema::new(SCHEMA.replace("PRAGMA foreign_keys = ON;", ""))
}

async fn private(n: usize, owner: &TestDevice) {
    let space = owner.sync.space(&format!("Private {n}")).await.unwrap();
    owner.flush().await;
    let mut db = Database::open(&space, "albums", schema()).await.unwrap();
    let start_at = start(owner, 0);
    db.initialize(&seed(n)).await.unwrap();
    let local = start_at.elapsed().as_secs_f64() * 1e3;
    owner.flush().await;
    db.refresh().await.unwrap();
    assert_eq!(db.status().rows, 1 + n * 2);
    report(
        n,
        "private",
        "import",
        0,
        owner,
        start_at,
        serde_json::json!({"localMs":local}),
    );
    let start_at = start(owner, 0);
    db.execute("UPDATE assets SET title='Dusk',revision=x'02'", [])
        .await
        .unwrap();
    let local = start_at.elapsed().as_secs_f64() * 1e3;
    owner.flush().await;
    db.refresh().await.unwrap();
    report(
        n,
        "private",
        "edit",
        0,
        owner,
        start_at,
        serde_json::json!({"localMs":local}),
    );
    let start_at = start(owner, 0);
    db.execute("DELETE FROM assets", []).await.unwrap();
    owner.flush().await;
    db.refresh().await.unwrap();
    assert_eq!(db.status().rows, n);
    report(
        n,
        "private",
        "trash",
        0,
        owner,
        start_at,
        serde_json::json!({}),
    );
}

async fn backlog(env: &TestEnv) -> usize {
    let state = env.server.server().state();
    run_read(state.meta.clone(), |tx| {
        let mut end = Vec::new();
        tx.scan(
            Table::Reference,
            KeyRange::prefix(&measurement::PATHS, &mut end),
            10_000,
            Dir::Asc,
        )
        .map(|rows| rows.len())
    })
    .await
    .unwrap()
}

async fn shared(
    n: usize,
    mode: &str,
    env: &TestEnv,
    owner: &TestDevice,
    guest: &TestDevice,
    family: SpaceId,
    delay: u64,
) {
    let grants = mode == "shared";
    let access = if grants {
        Access::ReadCurrent
    } else {
        Access::Index
    };
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(SCHEMA).unwrap();
    conn.execute_batch(&seed(n)).unwrap();
    let assignments = (1..=n)
        .map(|i| (format!("album-{i:08}").into_bytes(), family))
        .collect();
    let plan = Plan::inspect(&conn, Tables::default(), access, assignments).unwrap();
    let source = owner.sync.space(&format!("{mode}-{n}")).await.unwrap();
    owner.flush().await;
    let mut lib = owner
        .sync
        .create_reference_library(
            &source,
            Approval {
                migration: plan.digest(),
                confidentiality: source.confidentiality().unwrap(),
                retention_ms: 86_400_000,
            },
        )
        .await
        .unwrap();
    let relation = lib
        .declare(
            if grants {
                Sharing::CurrentAndFutureMembers
            } else {
                Sharing::IndexOnly
            },
            vec![],
        )
        .await
        .unwrap();
    let at = start(owner, 0);
    let mut db = Binding::publisher(conn, &lib, relation, plan).unwrap();
    let local = at.elapsed().as_secs_f64() * 1e3;
    let count = db.flush(&mut lib, usize::MAX).await.unwrap();
    assert_eq!((count.accepted, count.pending), (1 + 2 * n, 0));
    let object = db.object(&[1]).unwrap();
    report(
        n,
        mode,
        "import",
        0,
        owner,
        at,
        serde_json::json!({"localMs":local,"signedRows":count.accepted}),
    );
    let mut view = None;
    let reader = guest.sync.reference_library(lib.scope()).unwrap();
    if grants {
        let at = start(owner, 0);
        lib.checkpoint().await.unwrap();
        report(n, mode, "checkpoint", 0, owner, at, serde_json::json!({}));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reader.sqlite");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        let mut sub = Binding::reader(
            conn,
            &reader,
            lib.policy(relation).unwrap(),
            Tables::default(),
            &[family],
        )
        .unwrap();
        let at = start(guest, 0);
        let mut pages = 0;
        let mut items = 0;
        let mut paths = 0;
        loop {
            let p = sub.follow(&reader, 1_048_576).await.unwrap();
            pages += 1;
            items += p.items;
            paths += p.paths;
            if p.complete {
                break;
            }
            assert!(pages < n + 100 && !sub.status().unwrap().ready);
        }
        let status = sub.status().unwrap();
        assert!(status.ready && status.verified);
        assert_eq!((items, paths), (1, n));
        report(
            n,
            mode,
            "snapshot",
            0,
            guest,
            at,
            serde_json::json!({"pages":pages,"objects":items,"paths":paths}),
        );
        // Interrupt the first response after the SQL transaction was durable.
        sub.invalidate().unwrap();
        let lost = guest
            .net
            .on_http(Matcher::any("/v1/references/acknowledge"), |_, _| {
                Action::Drop
            });
        let at = start(guest, delay);
        assert!(sub.follow(&reader, 1_048_576).await.is_err());
        guest.net.remove(lost);
        drop(sub);
        let mut sub = Binding::resume(Connection::open(&path).unwrap(), &reader).unwrap();
        let mut resumed = 0;
        loop {
            let p = sub.follow(&reader, 1_048_576).await.unwrap();
            resumed += 1;
            if p.complete {
                break;
            }
            assert!(resumed < n + 100);
        }
        assert!(sub.status().unwrap().verified);
        assert_eq!(
            sub.query("SELECT COUNT(*) FROM album_assets", [])
                .unwrap()
                .rows,
            [[Value::Integer(n as i64)]]
        );
        report(
            n,
            mode,
            "reconnect",
            delay,
            guest,
            at,
            serde_json::json!({"pagesAfterRestart":resumed,"lostAcknowledgements":1}),
        );
        view = Some((sub, dir));
    }

    for (phase, title, rtt) in [
        ("rotate", "First", 0),
        ("edit", "Stable", 0),
        ("editRemote", "WAN", delay),
    ] {
        if !grants && phase != "edit" {
            continue;
        }
        let at = start(owner, rtt);
        db.transaction(|tx| tx.execute("UPDATE assets SET title=?1,revision=x'02'", [title]))
            .unwrap();
        let local = at.elapsed().as_secs_f64() * 1e3;
        let result = db.flush(&mut lib, 1).await.unwrap();
        assert_eq!((result.accepted, result.pending), (1, 0));
        assert_eq!(object, db.object(&[1]).unwrap());
        report(
            n,
            mode,
            phase,
            rtt,
            owner,
            at,
            serde_json::json!({"localMs":local}),
        );
        if let Some((sub, _)) = &mut view {
            let at = start(guest, rtt);
            let mut pages = 0;
            let mut items = 0;
            let mut paths = 0;
            loop {
                let p = sub.follow(&reader, 1_048_576).await.unwrap();
                pages += 1;
                items += p.items;
                paths += p.paths;
                if p.complete {
                    break;
                }
                assert!(pages < n + 100);
            }
            assert_eq!(items, 1);
            assert_eq!(
                sub.query("SELECT title FROM assets", []).unwrap().rows,
                [[Value::Text(title.to_owned())]]
            );
            assert_eq!(
                sub.query("SELECT COUNT(*) FROM album_assets", [])
                    .unwrap()
                    .rows,
                [[Value::Integer(n as i64)]]
            );
            report(
                n,
                mode,
                &format!("{phase}Read"),
                rtt,
                guest,
                at,
                serde_json::json!({"pages":pages,"objects":items,"paths":paths}),
            );
        }
    }
    let before = backlog(env).await;
    let at = start(owner, 0);
    db.transaction(|tx| tx.execute("DELETE FROM assets", []))
        .unwrap();
    let local = at.elapsed().as_secs_f64() * 1e3;
    let result = db.flush(&mut lib, 1).await.unwrap();
    assert_eq!((result.accepted, result.pending), (1, 0));
    report(
        n,
        mode,
        "trash",
        0,
        owner,
        at,
        serde_json::json!({"localMs":local,"before":before}),
    );
    if let Some((sub, _)) = &mut view {
        let at = start(guest, 0);
        let mut pages = 0;
        loop {
            let p = sub.follow(&reader, 1_048_576).await.unwrap();
            pages += 1;
            if p.complete {
                break;
            }
            assert!(pages < n + 100);
        }
        for table in ["assets", "album_assets"] {
            assert_eq!(
                sub.query(&format!("SELECT COUNT(*) FROM {table}"), [])
                    .unwrap()
                    .rows,
                [[Value::Integer(0)]]
            );
        }
        report(
            n,
            mode,
            "trashRead",
            0,
            guest,
            at,
            serde_json::json!({"pages":pages}),
        );
    }
    let state = env.server.server().state();
    let at = start(owner, 0);
    let mut pages = 0;
    let mut removed = 0;
    while run_read(state.meta.clone(), |tx| {
        let mut end = Vec::new();
        Ok::<_, fsync_server::StoreError>(
            !tx.scan(
                Table::Reference,
                KeyRange::prefix(&measurement::CLEANUP, &mut end),
                1,
                Dir::Asc,
            )?
            .is_empty(),
        )
    })
    .await
    .unwrap()
    {
        let now = state.now_ms();
        let rows = run_write(state.meta.clone(), move |tx| cleanup_page(tx, now, 128))
            .await
            .unwrap();
        assert!(rows <= 128);
        removed += rows;
        pages += 1;
        assert!(pages < 2 * n + 100);
    }
    let after = backlog(env).await;
    assert_eq!(after, 0);
    report(
        n,
        mode,
        "cleanup",
        0,
        owner,
        at,
        serde_json::json!({"pages":pages,"processed":removed,"before":before,"after":after}),
    );
}

#[test]
#[ignore = "opt-in signed overlapping album benchmark"]
fn overlapping_albums() {
    run_local(async {
        let delay = std::env::var("FSYNC_REF_RTT_MS")
            .ok()
            .map(|v| v.parse().unwrap())
            .unwrap_or(150);
        for size in std::env::var("FSYNC_REF_ALBUMS")
            .unwrap_or_else(|_| "1,10,100,1000".into())
            .split(',')
        {
            let n: usize = size.parse().unwrap();
            assert!((1..=10_000).contains(&n));
            let env = TestEnv::start(options()).await;
            let owner = device(&env, "owner").await;
            let guest = device(&env, "guest").await;
            env.advance(Duration::from_secs(31 * 86400));
            let family = space(&owner, "Family", &[&guest]).await;
            let indexed = owner.sync.space("Index").await.unwrap().id();
            owner.flush().await;
            let quiet = DeviceOpts {
                run: false,
                ..Default::default()
            };
            let owner = owner.stop().await.start_with(&env, quiet.clone()).await;
            let guest = guest.stop().await.start_with(&env, quiet).await;
            private(n, &owner).await;
            shared(n, "index", &env, &owner, &guest, indexed, delay).await;
            shared(n, "shared", &env, &owner, &guest, family, delay).await;
        }
    });
}

// One shared collection growing by a single object or by a full import.
// Compare the negotiated formats against exactly the same graph cut.
#[test]
#[ignore = "opt-in signed reader cost for one growing album"]
fn adding_photos() {
    use fsync_proto::{
        from_slice,
        references::{FollowWithReferences, VERSION},
    };
    run_local(async {
        let n: usize = std::env::var("FSYNC_REF_PHOTOS")
            .map(|s| s.parse().unwrap())
            .unwrap_or(1_000);
        assert!((1..=10_000).contains(&n));
        let delay = std::env::var("FSYNC_REF_RTT_MS")
            .map(|s| s.parse().unwrap())
            .unwrap_or(0);
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let old = device(&env, "v1").await;
        let complete = device(&env, "v2").await;
        let current = device(&env, "current").await;
        env.advance(Duration::from_secs(31 * 86400));
        let family = space(&owner, "Family", &[&old, &complete, &current]).await;
        let quiet = DeviceOpts {
            run: false,
            ..Default::default()
        };
        for (guest, version) in [
            (&old, VERSION),
            (&complete, FollowWithReferences::ADDITIONS),
        ] {
            guest
                .net
                .on_http(Matcher::any("/.well-known/fsync.json"), move |_, resp| {
                    let mut doc: fsync_proto::api::InstanceDocument =
                        serde_json::from_slice(&resp.body).unwrap();
                    assert_eq!(doc.limits.shared_ref_preparing.take(), Some(3));
                    if version == VERSION {
                        assert_eq!(doc.limits.shared_ref_additions.take(), Some(2));
                    }
                    resp.body = serde_json::to_vec(&doc).unwrap();
                    Action::Done
                });
        }
        let old = old.stop().await.start_with(&env, quiet.clone()).await;
        let complete = complete.stop().await.start_with(&env, quiet.clone()).await;
        let current = current.stop().await.start_with(&env, quiet).await;
        let add = |first: usize, last: usize| {
            format!("
            WITH RECURSIVE nums(i) AS (VALUES({first}) UNION ALL SELECT i+1 FROM nums WHERE i<{last})
            INSERT INTO assets SELECT CAST(printf('image-%08d',i) AS BLOB),printf('Photo %d',i),x'01' FROM nums;
            INSERT INTO album_assets SELECT x'01',id,1,'Home' FROM assets
              WHERE id >= CAST(printf('image-%08d',{first}) AS BLOB);")
        };
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        conn.execute_batch("INSERT INTO albums VALUES(x'01','Family');")
            .unwrap();
        conn.execute_batch(&add(1, n)).unwrap();
        let plan = Plan::inspect(
            &conn,
            Tables::default(),
            Access::ReadCurrent,
            [(vec![1], family)].into(),
        )
        .unwrap();
        let (mut lib, policy) = super::sql::approve(&owner, &plan).await;
        let mut db = Binding::publisher(conn, &lib, policy, plan).unwrap();
        let mut readers = Vec::new();
        for (expected, guest) in [
            (VERSION, &old),
            (FollowWithReferences::ADDITIONS, &complete),
            (FollowWithReferences::PREPARING, &current),
        ] {
            let reader = guest.sync.reference_library(lib.scope()).unwrap();
            let conn = Connection::open_in_memory().unwrap();
            conn.execute_batch(SCHEMA).unwrap();
            let binding = Binding::reader(
                conn,
                &reader,
                lib.policy(policy).unwrap(),
                Tables::default(),
                &[family],
            )
            .unwrap();
            let calls = crate::util::capture(&guest.net, Matcher::any("/v1/references/follow"));
            readers.push((expected, guest, reader, binding, calls));
        }

        let mut total = 0;
        for count in [n, 1, 32] {
            let initial = total == 0;
            if !initial {
                db.transaction(|t| t.batch(&add(total + 1, total + count)))
                    .unwrap();
            }
            let flushed = db.flush(&mut lib, usize::MAX).await.unwrap();
            assert_eq!(
                (flushed.accepted, flushed.pending),
                (2 * count + usize::from(initial), 0)
            );
            lib.checkpoint().await.unwrap();
            total += count;
            for (expected, guest, reader, binding, calls) in &mut readers {
                calls.borrow_mut().clear();
                let (mut pages, mut items, mut paths, mut hidden) = (0, 0, 0, false);
                let at = start(guest, if initial { 0 } else { delay });
                loop {
                    let page = binding.follow(reader, 1_048_576).await.unwrap();
                    pages += 1;
                    items += page.items;
                    paths += page.paths;
                    if page.complete {
                        assert!(page.verified);
                        break;
                    }
                    hidden |= !binding.status().unwrap().ready;
                    assert!(pages <= total + 10);
                }
                let ms = at.elapsed().as_secs_f64() * 1000.;
                guest.net.set_round_trip(Duration::ZERO);
                let traffic = guest.net.take_traffic();
                assert!(binding.status().unwrap().ready);
                assert_eq!(
                    binding
                        .query("SELECT count(*) FROM album_assets", [])
                        .unwrap()
                        .rows,
                    vec![vec![Value::Integer(total as i64)]]
                );
                if initial {
                    assert_eq!((items, paths), (total, total));
                    continue;
                }
                // The first request negotiates additions. Continuations use
                // the base format. Report what this reader actually sent.
                let version = from_slice::<FollowWithReferences>(&calls.borrow()[0].body)
                    .unwrap()
                    .version;
                assert_eq!(version, *expected);
                if version >= FollowWithReferences::ADDITIONS {
                    assert_eq!((pages, hidden, items, paths), (1, false, count, count));
                } else {
                    assert_eq!((items, paths), (total, total));
                }
                let row = serde_json::json!({
                    "before":total-count, "added":count, "format":version, "rttMs":delay,
                    "pages":pages, "items":items, "paths":paths, "hidden":hidden,
                    "requests":traffic.requests, "received":traffic.received, "elapsedMs":ms,
                });
                println!("ALBUM {row}");
            }
            readers.rotate_left(1);
        }
    });
}
