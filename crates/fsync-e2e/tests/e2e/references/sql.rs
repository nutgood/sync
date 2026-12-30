use super::*;
use fsync_client::references::{Access, RefId};
use fsync_e2e::{Action, Matcher};
use fsync_sqlite::{
    Error, Schema, Value as V,
    references::{Binding, Connection, Operation, Plan, SCHEMA, Tables},
};

fn scalar(binding: &Binding, sql: &str) -> V {
    let mut result = binding.query(sql, []).unwrap();
    assert_eq!(result.rows.len(), 1);
    assert_eq!(result.rows[0].len(), 1);
    result.rows.pop().unwrap().pop().unwrap()
}

fn blank() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(SCHEMA).unwrap();
    conn
}

async fn consume(binding: &mut Binding, reader: &Library) -> usize {
    let prior = binding.status().unwrap();
    for i in 1..=32 {
        let page = binding.follow(reader, 32768).await.unwrap();
        if page.complete {
            assert!(binding.status().unwrap().ready);
            return i;
        }
        if binding.status().unwrap().ready {
            assert!(prior.ready);
            assert_eq!(binding.status().unwrap().cut, prior.cut);
        } else {
            assert!(binding.query("SELECT count(*) FROM assets", []).is_err());
        }
    }
    panic!("reader did not catch up")
}

pub(super) async fn approve(owner: &TestDevice, plan: &Plan) -> (Library, RefId) {
    let source = owner.sync.space("Private library").await.unwrap();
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
    let sharing = match plan.access() {
        Access::Index => Sharing::IndexOnly,
        Access::ReadCurrent => Sharing::CurrentAndFutureMembers,
    };
    let policy = lib.declare(sharing, vec![]).await.unwrap();
    (lib, policy)
}

#[test]
fn one_photo_two_albums_durable_drafts_and_implicit_cascades() {
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let alice = device(&env, "alice").await;
        let bob = device(&env, "bob").await;
        let charlie = device(&env, "charlie").await;
        env.advance(Duration::from_secs(31 * 86400));
        let family = space(&owner, "Family", &[&alice, &bob]).await;
        let vacation = space(&owner, "Vacation", &[&alice, &charlie]).await;
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.sqlite");
        let local = dir.path().join("alice.sqlite");
        let conn = Connection::open(&source).unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        conn.execute_batch(
            "
          ALTER TABLE assets ADD COLUMN note TEXT;
          INSERT INTO assets VALUES(x'00ff','Morning',x'0001','Owner only');
          INSERT INTO albums VALUES(x'01','Family'),(x'02','Vacation');
          INSERT INTO album_assets VALUES(x'01',x'00ff',2,'Home'),(x'02',x'00ff',NULL,'Beach');
        ",
        )
        .unwrap();
        let plan = Plan::inspect(
            &conn,
            Tables::default(),
            Access::ReadCurrent,
            [(vec![1], family), (vec![2], vacation)].into(),
        )
        .unwrap();
        assert_eq!(plan.counts().assets, 1);
        assert_eq!(plan.counts().albums, 2);
        assert_eq!(plan.counts().links, 2);
        let (mut lib, policy) = approve(&owner, &plan).await;
        let mut db = Binding::publisher(conn, &lib, policy, plan).unwrap();
        assert_eq!(db.status().unwrap().pending, 5);
        assert!(db.query("SELECT * FROM __fsync_ref_queue", []).is_err());
        assert!(
            db.transaction(|t| t.execute("UPDATE __fsync_ref_state SET applying=1", []))
                .is_err()
        );
        assert!(
            db.transaction(|t| t.execute("UPDATE assets SET id=x'ff'", []))
                .is_err()
        );
        assert!(
            db.transaction(|t| t.execute("UPDATE assets SET title=printf('%040000d',1)", []))
                .is_err()
        );
        db.transaction(|t| t.execute("UPDATE assets SET note='Still private'", []))
            .unwrap();
        assert_eq!(db.status().unwrap().pending, 5);
        assert_eq!(db.flush(&mut lib, 2).await.unwrap().pending, 3);
        // Commit the remaining rows, interrupt the last link response.
        assert_eq!(db.flush(&mut lib, 2).await.unwrap().pending, 1);
        lib.certify(vacation).await.unwrap();
        let lost = owner
            .net
            .on_http(Matcher::any("/v1/references/commit"), |_, _| Action::Drop);
        assert!(db.flush(&mut lib, 1).await.is_err());
        owner.net.remove(lost);
        assert!(db.drafts(0, 1).unwrap()[0].operation.is_some());
        drop(db);
        assert!(matches!(
            Schema::from_sqlite(&std::fs::read(&source).unwrap()),
            Err(Error::Schema(_))
        ));
        let mut db = Binding::resume(Connection::open(&source).unwrap(), &lib).unwrap();
        assert_eq!(db.flush(&mut lib, 10).await.unwrap().pending, 0);
        assert!(lib.pending().await.unwrap().is_empty());
        let photo = db.object(&[0, 255]).unwrap();
        let scope = lib.scope();
        let a = alice.sync.reference_library(scope).unwrap();
        let b = bob.sync.reference_library(scope).unwrap();
        let c = charlie.sync.reference_library(scope).unwrap();
        assert!(Binding::resume(Connection::open(&source).unwrap(), &b).is_err());
        let file = Connection::open(&local).unwrap();
        file.execute_batch(SCHEMA).unwrap();
        let mut aa = Binding::reader(
            file,
            &a,
            lib.policy(policy).unwrap(),
            Tables::default(),
            &[family, vacation],
        )
        .unwrap();
        let mut bb = Binding::reader(
            blank(),
            &b,
            lib.policy(policy).unwrap(),
            Tables::default(),
            &[family],
        )
        .unwrap();
        let mut cc = Binding::reader(
            blank(),
            &c,
            lib.policy(policy).unwrap(),
            Tables::default(),
            &[vacation],
        )
        .unwrap();
        lib.checkpoint().await.unwrap();
        let lost = alice
            .net
            .on_http(Matcher::any("/v1/references/acknowledge"), |_, _| {
                Action::Drop
            });
        assert!(aa.follow(&a, 16384).await.is_err());
        alice.net.remove(lost);
        drop(aa);
        let mut aa = Binding::resume(Connection::open(&local).unwrap(), &a).unwrap();
        assert!(aa.query("SELECT * FROM assets", []).is_err());
        consume(&mut aa, &a).await;
        consume(&mut bb, &b).await;
        consume(&mut cc, &c).await;
        assert!(aa.status().unwrap().verified);
        let V::Blob(album) = scalar(&aa, "SELECT id FROM albums WHERE name='Family'") else {
            panic!("missing projected album")
        };
        assert_ne!(album, vec![1]);
        assert!(aa.links_in(&b, &album).is_err());
        let remote = aa.links_in(&a, &album).unwrap();
        assert_eq!(remote.count().await.unwrap(), 1);
        assert_eq!(
            remote.list().await.unwrap(),
            db.links_in(&lib, &[1]).unwrap().list().await.unwrap()
        );
        assert_eq!(scalar(&aa, "SELECT count(*) FROM assets"), V::Integer(1));
        assert_eq!(
            scalar(&aa, "SELECT count(*) FROM album_assets"),
            V::Integer(2)
        );
        assert_eq!(
            scalar(&bb, "SELECT caption FROM album_assets"),
            V::Text("Home".into())
        );
        assert_eq!(
            scalar(&cc, "SELECT caption FROM album_assets"),
            V::Text("Beach".into())
        );
        let V::Blob(key) = scalar(&aa, "SELECT id FROM assets") else {
            panic!()
        };
        assert_eq!(key.len(), 16);
        assert_eq!(aa.object(&key).unwrap(), photo);
        assert_ne!(key, photo.id.as_ref());
        assert!(aa.query("SELECT note FROM assets", []).is_err());
        for sql in [
            "DELETE FROM assets",
            "DELETE FROM album_assets",
            "UPDATE album_assets SET caption='Other'",
            "UPDATE assets SET title='Forbidden'",
        ] {
            assert!(aa.transaction(|t| t.execute(sql, [])).is_err());
        }
        assert_eq!(aa.status().unwrap().pending, 0);
        db.transaction(|t| t.execute("UPDATE assets SET title='First snow', revision=x'0002'", []))
            .unwrap();
        assert_eq!(db.flush(&mut lib, 10).await.unwrap().accepted, 1);
        for (view, reader) in [(&mut aa, &a), (&mut bb, &b), (&mut cc, &c)] {
            consume(view, reader).await;
            assert_eq!(
                scalar(view, "SELECT title FROM assets"),
                V::Text("First snow".into())
            );
            assert_eq!(
                scalar(view, "SELECT revision FROM assets"),
                V::Blob(vec![0, 2])
            );
            assert_eq!(view.status().unwrap().pending, 0);
        }
        assert_eq!(scalar(&aa, "SELECT id FROM assets"), V::Blob(key));
        db.transaction(|t| {
            t.execute(
                "UPDATE album_assets SET caption='Winter' WHERE album_id=x'01'",
                [],
            )
        })
        .unwrap();
        assert_eq!(db.flush(&mut lib, 10).await.unwrap().accepted, 1);
        consume(&mut bb, &b).await;
        consume(&mut cc, &c).await;
        assert_eq!(
            scalar(&bb, "SELECT caption FROM album_assets"),
            V::Text("Winter".into())
        );
        assert_eq!(
            scalar(&cc, "SELECT caption FROM album_assets"),
            V::Text("Beach".into())
        );
        db.transaction(|t| t.execute("DELETE FROM album_assets WHERE album_id=x'01'", []))
            .unwrap();
        assert_eq!(db.flush(&mut lib, 10).await.unwrap().accepted, 1);
        consume(&mut aa, &a).await;
        consume(&mut bb, &b).await;
        assert_eq!(scalar(&bb, "SELECT count(*) FROM assets"), V::Integer(0));
        assert_eq!(scalar(&bb, "SELECT count(*) FROM albums"), V::Integer(1));
        assert_eq!(bb.status().unwrap().pending, 0);
        assert_eq!(scalar(&aa, "SELECT count(*) FROM assets"), V::Integer(1));
        assert_eq!(
            scalar(&aa, "SELECT count(*) FROM album_assets"),
            V::Integer(1)
        );
        db.refresh(&mut lib).await.unwrap();
        assert_eq!(
            scalar(&db, "SELECT note FROM assets"),
            V::Text("Still private".into())
        );
        db.transaction(|tx| {
            tx.batch("INSERT INTO album_assets VALUES(x'01',x'00ff',0,'Welcome back');")
        })
        .unwrap();
        db.flush(&mut lib, 10).await.unwrap();
        db.transaction(|tx| tx.execute("DELETE FROM assets", []))
            .unwrap();
        let pending = db.drafts(0, 10).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].kind, Operation::Trash);
        let cut = lib.position();
        assert_eq!(db.flush(&mut lib, 10).await.unwrap().accepted, 1);
        assert_eq!(lib.position(), cut + 1);
        for (view, reader) in [(&mut aa, &a), (&mut bb, &b), (&mut cc, &c)] {
            consume(view, reader).await;
            assert_eq!(scalar(view, "SELECT count(*) FROM assets"), V::Integer(0));
            assert_eq!(
                scalar(view, "SELECT count(*) FROM album_assets"),
                V::Integer(0)
            );
            assert_eq!(view.status().unwrap().pending, 0);
        }
    });
}

async fn albums(
    owner: &TestDevice,
    reader: &TestDevice,
    roles: [Role; 2],
) -> (Library, Binding, Library, Binding) {
    let (lib, db, guest, view, _) = albums_with_db(owner, reader, roles, blank()).await;
    (lib, db, guest, view)
}

async fn albums_with_db(
    owner: &TestDevice,
    reader: &TestDevice,
    roles: [Role; 2],
    connection: Connection,
) -> (Library, Binding, Library, Binding, RefId) {
    let mut spaces = vec![];
    for (name, role) in ["Family", "Vacation"].into_iter().zip(roles) {
        let s = owner.sync.space(name).await.unwrap();
        put(&s, "/probe", name.as_bytes()).await;
        owner.flush().await;
        spaces.push(invite_and_join(owner, &s, "/", reader, role, "/probe").await);
    }
    let conn = blank();
    conn.execute_batch(
        "
        INSERT INTO assets VALUES(x'10','Morning',x'01'),(x'20','Snow',x'01');
        INSERT INTO albums VALUES(x'01','Family'),(x'02','Vacation');
        INSERT INTO album_assets SELECT albums.id,assets.id,1,'Original' FROM albums,assets;
    ",
    )
    .unwrap();
    let plan = Plan::inspect(
        &conn,
        Tables::default(),
        Access::ReadCurrent,
        [(vec![1], spaces[0]), (vec![2], spaces[1])].into(),
    )
    .unwrap();
    let (mut lib, policy) = approve(owner, &plan).await;
    let mut db = Binding::publisher(conn, &lib, policy, plan).unwrap();
    assert_eq!(db.flush(&mut lib, 8).await.unwrap().accepted, 8);
    lib.checkpoint().await.unwrap();
    let guest = reader.sync.reference_library(lib.scope()).unwrap();
    let mut view = Binding::reader(
        connection,
        &guest,
        lib.policy(policy).unwrap(),
        Tables::default(),
        &spaces,
    )
    .unwrap();
    consume(&mut view, &guest).await;
    (lib, db, guest, view, policy)
}

const FAMILY: &str = "album_id IN (SELECT id FROM albums WHERE name='Family')";
const MORNING: &str = "asset_id IN (SELECT id FROM assets WHERE title='Morning')";
const ALBUM_ROWS: &str = "SELECT count(*) FROM album_assets";

#[test]
fn local_captions_survive_projection_and_admin_removals_stay_removed() {
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let guest = device(&env, "guest").await;
        env.advance(Duration::from_secs(31 * 86400));
        let (mut lib, mut db, mut reader, mut view) =
            albums(&owner, &guest, [Role::Admin, Role::Writer]).await;
        let this = format!("{FAMILY} AND {MORNING}");
        let change = |view: &mut Binding, fields: &str| {
            view.transaction(|t| {
                t.execute(
                    &format!("UPDATE album_assets SET {fields} WHERE {this}"),
                    [],
                )
            })
            .unwrap();
        };
        let caption = |view: &Binding| {
            scalar(
                view,
                &format!("SELECT caption FROM album_assets WHERE {this}"),
            )
        };
        let position = |view: &Binding| {
            scalar(
                view,
                &format!("SELECT position FROM album_assets WHERE {this}"),
            )
        };
        guest.net.set_offline(true);
        change(&mut view, "caption='Offline'");
        db.transaction(|t| t.execute("UPDATE assets SET title='Dusk' WHERE id=x'20'", []))
            .unwrap();
        db.flush(&mut lib, 1).await.unwrap();
        guest.net.set_offline(false);
        consume(&mut view, &reader).await;
        assert_eq!(caption(&view), V::Text("Offline".into()));
        assert!(!view.status().unwrap().verified);
        change(&mut view, "position=42");
        assert_eq!(view.flush(&mut reader, 3).await.unwrap().pending, 0);
        assert_eq!(caption(&view), V::Text("Offline".into()));
        assert_eq!(position(&view), V::Integer(42));
        change(&mut view, "caption='Second'");
        db.transaction(|t| t.execute("UPDATE assets SET title='Rose' WHERE id=x'20'", []))
            .unwrap();
        db.flush(&mut lib, 1).await.unwrap();
        assert_eq!(view.flush(&mut reader, 1).await.unwrap().pending, 0);
        change(&mut view, "position=99");
        view.flush(&mut reader, 1).await.unwrap();
        consume(&mut view, &reader).await;
        db.refresh(&mut lib).await.unwrap();
        for v in [&view, &db] {
            assert_eq!(caption(v), V::Text("Second".into()));
            assert_eq!(position(v), V::Integer(99));
        }
        view.transaction(|t| t.execute(&format!("DELETE FROM album_assets WHERE {FAMILY}"), []))
            .unwrap();
        assert_eq!(view.status().unwrap().pending, 2);
        assert_eq!(view.flush(&mut reader, 2).await.unwrap().pending, 0);
        assert_eq!(scalar(&view, ALBUM_ROWS), V::Integer(2));
        consume(&mut view, &reader).await;
        db.refresh(&mut lib).await.unwrap();
        for v in [&view, &db] {
            assert_eq!(scalar(v, ALBUM_ROWS), V::Integer(2));
            assert_eq!(
                scalar(v, &format!("{ALBUM_ROWS} WHERE {FAMILY}")),
                V::Integer(0)
            );
        }
    })
}

#[test]
fn undoing_an_offline_share_sends_no_grant_or_content() {
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let guest = device(&env, "reader").await;
        env.advance(Duration::from_secs(31 * 86400));
        let family = space(&owner, "Family", &[&guest]).await;
        let conn = blank();
        conn.execute_batch(
            "INSERT INTO albums VALUES(x'01','Family');
            INSERT INTO assets VALUES(x'02','Private',x'01');",
        )
        .unwrap();
        let plan = Plan::inspect(
            &conn,
            Tables::default(),
            Access::ReadCurrent,
            [(vec![1], family)].into(),
        )
        .unwrap();
        let (mut lib, policy) = approve(&owner, &plan).await;
        let mut db = Binding::publisher(conn, &lib, policy, plan).unwrap();
        db.flush(&mut lib, 8).await.unwrap();
        let cut = lib.position();
        owner.net.set_offline(true);
        db.transaction(|t| {
            t.batch(
                "
            INSERT INTO album_assets VALUES(x'01',x'02',1,'Wrong album');
            UPDATE album_assets SET caption='Still private';
            INSERT INTO assets VALUES(x'03','Never upload',x'02');
            INSERT INTO album_assets VALUES(x'01',x'03',2,'Private too');
            INSERT INTO albums VALUES(x'04','No audience');
            INSERT INTO album_assets VALUES(x'04',x'02',3,'Private too');
        ",
            )
        })
        .unwrap();
        db.transaction(|t| {
            t.batch(
                "
            DELETE FROM albums WHERE id=x'04';
            DELETE FROM assets WHERE id=x'03';
            DELETE FROM album_assets;
        ",
            )
        })
        .unwrap();
        assert_eq!(db.status().unwrap().pending, 0);
        owner.net.take_traffic();
        assert_eq!(db.flush(&mut lib, 8).await.unwrap().accepted, 0);
        assert_eq!(owner.net.take_traffic().requests, 0);
        assert_eq!(lib.position(), cut);
        db.transaction(|t| {
            t.batch(
                "
            INSERT OR REPLACE INTO albums VALUES(x'04','First name');
            INSERT OR REPLACE INTO albums VALUES(x'04','Second name');
            UPDATE albums SET name='Final name' WHERE id=x'04';
        ",
            )
        })
        .unwrap();
        assert_eq!(db.status().unwrap().pending, 1);
        db.bind_audience(&[4], family).unwrap();
        owner.net.set_offline(false);
        assert_eq!(db.flush(&mut lib, 8).await.unwrap().accepted, 1);
        lib.checkpoint().await.unwrap();
        let reader = guest.sync.reference_library(lib.scope()).unwrap();
        let mut view = Binding::reader(
            blank(),
            &reader,
            lib.policy(policy).unwrap(),
            Tables::default(),
            &[family],
        )
        .unwrap();
        consume(&mut view, &reader).await;
        assert_eq!(scalar(&view, "SELECT count(*) FROM assets"), V::Integer(0));
        assert_eq!(
            scalar(&view, "SELECT count(*) FROM albums WHERE name='Final name'"),
            V::Integer(1)
        );
    })
}

fn interrupt_before(device: &TestDevice, path: &'static str) {
    device.net.on_request(Matcher::any(path), |_| {
        Some(fsync_e2e::Pre::Fail(
            fsync_client::TransportError::Unavailable("paused before send".into()),
        ))
    });
}

// Stop a key request, never the admission. A readable library must
// finish without sending a key or leaving a delivery to retry.
async fn interrupt_delivery(
    owner: &TestDevice,
    db: &mut Binding,
    lib: &mut Library,
    endpoint: &'static str,
) {
    interrupt_before(owner, endpoint);
    let keys = encrypted(lib);
    let result = db.flush(lib, 1).await;
    if keys {
        assert!(matches!(
            result,
            Err(Error::Sync(fsync_client::Error::Offline))
        ));
    } else {
        assert_eq!(result.unwrap().accepted, 1);
    }
    let status = db.status().unwrap();
    assert_eq!((status.pending, status.deliveries), (0, usize::from(keys)));
}

#[test]
fn interrupted_delivery_only_withholds_rows_that_need_the_key() {
    use fsync_sqlite::references::PreparingKind;
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let guest = device(&env, "guest").await;
        env.advance(Duration::from_secs(31 * 86400));
        let (mut lib, mut db, reader, mut view) = albums(&owner, &guest, [Role::Reader; 2]).await;
        db.transaction(|t| {
            t.batch(
                "
           INSERT INTO assets VALUES(x'30','Evening',x'01');
           INSERT INTO album_assets VALUES(x'02',x'30',3,'Vacation only');
        ",
            )
        })
        .unwrap();
        db.flush(&mut lib, 1).await.unwrap();
        let third = db.object(&[0x30]).unwrap();
        interrupt_delivery(&owner, &mut db, &mut lib, "/v1/references/deliver").await;
        let cut = lib.position();
        let page = view.follow(&reader, 1_048_576).await.unwrap();
        assert_eq!((page.complete, page.items, page.paths), (true, 1, 1));
        let status = view.status().unwrap();
        assert!(status.ready && !status.verified);
        if encrypted(&lib) {
            assert_eq!(status.preparing, 2);
            let pending = view.preparing(0, 1).unwrap()[0];
            assert_eq!(pending.kind, PreparingKind::Object);
            assert_eq!(pending.alias, third.id);
            assert_eq!(
                view.preparing(pending.sequence, 1).unwrap()[0].kind,
                PreparingKind::Link
            );
            assert_eq!(scalar(&view, ALBUM_ROWS), V::Integer(4));
            assert_eq!(scalar(&view, "SELECT count(*) FROM assets"), V::Integer(2));
        } else {
            assert_eq!(status.preparing, 0);
            assert_eq!(scalar(&view, ALBUM_ROWS), V::Integer(5));
            assert_eq!(
                scalar(&view, "SELECT count(*) FROM assets WHERE title='Evening'"),
                V::Integer(1)
            );
        }
        // Crash-retry releases the same committed approval.
        let finished = db.flush(&mut lib, 1).await.unwrap();
        assert_eq!(
            (finished.accepted, finished.pending, finished.deliveries),
            (0, 0, 0)
        );
        assert_eq!(lib.position(), cut);
        consume(&mut view, &reader).await;
        assert_eq!(view.status().unwrap().preparing, 0);
        assert_eq!(scalar(&view, ALBUM_ROWS), V::Integer(5));
        assert_eq!(scalar(&view, "SELECT count(*) FROM assets"), V::Integer(3));

        // Remove the only path, consume that replacement, then add the
        // same object lifetime back. Its local ID is now inactive.
        let evening = "SELECT id FROM assets WHERE title='Evening'";
        let original = scalar(&view, evening);
        change(&mut db, "DELETE FROM album_assets WHERE asset_id=x'30'");
        assert_eq!(db.flush(&mut lib, 1).await.unwrap().accepted, 1);
        consume(&mut view, &reader).await;
        assert_eq!(
            scalar(&view, "SELECT count(*) FROM assets WHERE title='Evening'"),
            V::Integer(0)
        );
        change(
            &mut db,
            "INSERT INTO album_assets VALUES(x'01',x'30',4,'Family only')",
        );
        assert_eq!(db.flush(&mut lib, 1).await.unwrap().accepted, 1);
        lib.checkpoint().await.unwrap();
        let page = view.follow(&reader, 1_048_576).await.unwrap();
        assert!(page.complete && page.verified);
        assert_eq!((page.items, page.paths), (1, 1));
        assert_eq!(scalar(&view, evening), original);
        assert_eq!(scalar(&view, ALBUM_ROWS), V::Integer(5));
    })
}

#[test]
fn rejected_draft_is_rechecked_and_an_unrelated_album_can_advance() {
    use fsync_sqlite::references::Conflict;
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let guest = device(&env, "guest").await;
        let cousin = device(&env, "cousin").await;
        env.advance(Duration::from_secs(31 * 86400));
        let (mut lib, mut db, mut reader, mut view) =
            albums(&owner, &guest, [Role::Writer; 2]).await;
        db.transaction(|t| t.execute("UPDATE assets SET title='First edit' WHERE id=x'10'", []))
            .unwrap();
        interrupt_before(&owner, "/v1/references/commit");
        assert!(db.flush(&mut lib, 1).await.is_err());
        let attempt = db.drafts(0, 1).unwrap().pop().unwrap();
        let family = owner.sync.space("Family").await.unwrap();
        invite_and_join(&owner, &family, "/", &cousin, Role::Reader, "/probe").await;
        lib.refresh().await.unwrap();
        let base = lib.position();
        let report = db.flush(&mut lib, 1).await.unwrap();
        assert_eq!(
            (report.accepted, report.pending, report.conflicts),
            (1, 0, 0)
        );
        // Both logs contain one edit. Only an encrypted library needs
        // a replacement certificate for the new membership.
        assert_eq!(lib.position(), base + 1 + u64::from(encrypted(&lib)));
        assert!(
            lib.staged(attempt.operation.unwrap())
                .await
                .unwrap()
                .is_none()
        );
        lib.provision(family.id(), 32).await.unwrap();
        consume(&mut view, &reader).await;
        let edit = |v: &mut Binding, name: &str, value: &str| {
            v.transaction(|t|t.execute(
                "UPDATE album_assets SET caption=?2 WHERE album_id IN (SELECT id FROM albums WHERE name=?1)
                AND asset_id IN (SELECT id FROM assets WHERE title='First edit')",[name,value])).unwrap();
        };
        edit(&mut view, "Family", "Save my work");
        interrupt_before(&guest, "/v1/references/commit");
        assert!(view.flush(&mut reader, 1).await.is_err());
        edit(&mut view, "Vacation", "Vacation draft");
        family
            .set_role(guest.account(), Role::Reader)
            .await
            .unwrap();
        owner.flush().await;
        guest.flush().await;
        lib.refresh().await.unwrap();
        lib.provision(family.id(), 32).await.unwrap();
        let result = view.flush(&mut reader, 5).await.unwrap();
        assert_eq!(
            (result.accepted, result.pending, result.conflicts),
            (1, 1, 1)
        );
        let conflict = view.drafts(0, 1).unwrap().pop().unwrap();
        assert_eq!(conflict.caption.as_deref(), Some("Save my work"));
        assert_eq!(conflict.conflict, Some(Conflict::Permission));
        assert!(conflict.operation.is_none());
        db.refresh(&mut lib).await.unwrap();
        assert_eq!(
            scalar(
                &db,
                "SELECT count(*) FROM album_assets WHERE caption='Vacation draft'"
            ),
            V::Integer(1)
        );
        assert_eq!(
            scalar(
                &db,
                "SELECT count(*) FROM album_assets WHERE caption='Save my work'"
            ),
            V::Integer(0)
        );
        family
            .set_role(guest.account(), Role::Writer)
            .await
            .unwrap();
        owner.flush().await;
        guest.flush().await;
        lib.refresh().await.unwrap();
        lib.provision(family.id(), 32).await.unwrap();
        consume(&mut view, &reader).await;
        view.retry(&conflict).unwrap();
        assert!(view.retry(&conflict).is_err());
        let retried = view.flush(&mut reader, 1).await.unwrap();
        if encrypted(&lib) {
            // Membership rotation has replaced the signed caption. The old
            // revision cannot overwrite it without inspecting the current value.
            assert_eq!(
                (retried.accepted, retried.pending, retried.conflicts),
                (0, 1, 1)
            );
            let changed = view.drafts(0, 1).unwrap().pop().unwrap();
            assert_eq!(changed.conflict, Some(Conflict::Changed));
            assert!(view.discard_drafts(&mut reader, &[conflict]).await.is_err());
            view.discard_drafts(&mut reader, &[changed]).await.unwrap();
            assert_eq!(
                scalar(
                    &view,
                    "SELECT count(*) FROM album_assets WHERE caption='Save my work'"
                ),
                V::Integer(0)
            );
            edit(&mut view, "Family", "Save my work");
            assert_eq!(view.flush(&mut reader, 1).await.unwrap().pending, 0);
        } else {
            // Restoring permission did not change the readable caption.
            assert_eq!(
                (retried.accepted, retried.pending, retried.conflicts),
                (1, 0, 0)
            );
        }
        db.refresh(&mut lib).await.unwrap();
        assert_eq!(
            scalar(
                &db,
                "SELECT count(*) FROM album_assets WHERE caption='Save my work'"
            ),
            V::Integer(1)
        );
    })
}

#[test]
fn two_owner_devices_reconcile_duplicate_links_and_a_lost_receipt() {
    use fsync_client::KeyChoice;
    use fsync_sqlite::references::Conflict;
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let guest = device(&env, "guest").await;
        env.advance(Duration::from_secs(31 * 86400));
        let family = space(&owner, "Family", &[&guest]).await;
        let conn = blank();
        conn.execute_batch(
            "INSERT INTO assets VALUES(x'10','Snow',x'01');
            INSERT INTO albums VALUES(x'01','Family');",
        )
        .unwrap();
        let plan = Plan::inspect(
            &conn,
            Tables::default(),
            Access::ReadCurrent,
            [(vec![1], family)].into(),
        )
        .unwrap();
        let saved = plan.save().unwrap();
        let (mut lib, relation) = approve(&owner, &plan).await;
        drop(plan);
        let restored = Plan::restore(&conn, &saved).unwrap();
        let mut db = Binding::publisher(conn, &lib, relation, restored).unwrap();
        db.flush(&mut lib, 2).await.unwrap();
        let second = env
            .second_device(
                &owner,
                "Other device",
                DeviceOpts::default(),
                KeyChoice::Primary,
            )
            .await;
        let mut other = second.sync.reference_library(lib.scope()).unwrap();
        other.refresh().await.unwrap();
        let mut replica = Binding::replica(blank(), &other, relation, Tables::default()).unwrap();
        assert_eq!(replica.status().unwrap().pending, 0);
        let V::Blob(id) = scalar(&replica, "SELECT id FROM assets") else {
            panic!()
        };
        assert_eq!(replica.object(&id).unwrap(), db.object(&[16]).unwrap());
        assert_ne!(id, vec![16]);
        let add = |view: &mut Binding, caption: &str| {
            view.transaction(|t| {
                t.execute(
                    "INSERT INTO album_assets SELECT albums.id,assets.id,7,?1 FROM albums,assets",
                    [caption],
                )
            })
            .unwrap();
        };
        let remove = |view: &mut Binding| {
            view.transaction(|t| t.execute("DELETE FROM album_assets", []))
                .unwrap();
        };
        let caption = |view: &Binding| scalar(view, "SELECT caption FROM album_assets");
        add(&mut db, "First");
        add(&mut replica, "Second");
        db.flush(&mut lib, 1).await.unwrap();
        let shared = lib.position();
        let result = replica.flush(&mut other, 1).await.unwrap();
        assert_eq!(
            (result.accepted, result.pending, result.conflicts),
            (0, 1, 1)
        );
        assert_eq!(shared, other.position());
        let proposal = replica.drafts(0, 1).unwrap().pop().unwrap();
        assert_eq!(proposal.kind, Operation::Annotate);
        assert_eq!(proposal.conflict, Some(Conflict::Duplicate));
        assert_eq!(proposal.caption.as_deref(), Some("Second"));
        assert_eq!(caption(&db), V::Text("First".into()));
        replica.retry(&proposal).unwrap();
        assert_eq!(replica.flush(&mut other, 1).await.unwrap().accepted, 1);
        db.refresh(&mut lib).await.unwrap();
        assert_eq!(caption(&db), V::Text("Second".into()));
        remove(&mut db);
        db.flush(&mut lib, 1).await.unwrap();
        replica.refresh(&mut other).await.unwrap();
        add(&mut db, "Again");
        add(&mut replica, "Again");
        db.flush(&mut lib, 1).await.unwrap();
        let lost = second
            .net
            .on_http(Matcher::any("/v1/references/commit"), |_, _| Action::Drop);
        assert!(replica.flush(&mut other, 1).await.is_err());
        second.net.remove(lost);
        let ambiguous = replica.drafts(0, 1).unwrap();
        assert!(
            replica
                .discard_drafts(&mut other, &ambiguous)
                .await
                .is_err()
        );
        remove(&mut db);
        db.flush(&mut lib, 1).await.unwrap();
        let removed = lib.position();
        assert_eq!(replica.flush(&mut other, 1).await.unwrap().pending, 0);
        assert_eq!(scalar(&replica, ALBUM_ROWS), V::Integer(0));
        assert_eq!(other.position(), removed);
        // A stale owner edit cannot silently replace the other device's title.
        db.transaction(|t| t.execute("UPDATE assets SET title='Current'", []))
            .unwrap();
        replica
            .transaction(|t| t.execute("UPDATE assets SET title='Stale'", []))
            .unwrap();
        db.flush(&mut lib, 1).await.unwrap();
        assert_eq!(replica.flush(&mut other, 1).await.unwrap().conflicts, 1);
        let stale = replica.drafts(0, 1).unwrap();
        assert_eq!(stale[0].conflict, Some(Conflict::Changed));
        replica.discard_drafts(&mut other, &stale).await.unwrap();
        assert_eq!(
            scalar(&replica, "SELECT title FROM assets"),
            V::Text("Current".into())
        );
        let index = lib.declare(Sharing::IndexOnly, vec![]).await.unwrap();
        let reader = guest.sync.reference_library(lib.scope()).unwrap();
        assert!(matches!(
            Binding::reader(
                blank(),
                &reader,
                lib.policy(index).unwrap(),
                Tables::default(),
                &[family]
            ),
            Err(Error::Policy(_))
        ));
        let copy = Binding::replica(blank(), &lib, index, Tables::default()).unwrap();
        assert_eq!(scalar(&copy, "SELECT count(*) FROM assets"), V::Integer(1));
    })
}

#[test]
fn offline_contributor_replay_and_busy_application_commit_keep_the_cursor() {
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let writer = device(&env, "writer").await;
        let reader = device(&env, "reader").await;
        env.advance(Duration::from_secs(31 * 86400));
        let s = owner.sync.space("Family").await.unwrap();
        put(&s, "/probe", b"member").await;
        owner.flush().await;
        let family = invite_and_join(&owner, &s, "/", &writer, Role::Writer, "/probe").await;
        invite_and_join(&owner, &s, "/", &reader, Role::Reader, "/probe").await;
        let conn = blank();
        conn.execute_batch(
            "INSERT INTO albums VALUES(x'01','Family');
            INSERT INTO assets VALUES(x'02','Snow',x'01');
            INSERT INTO album_assets VALUES(x'01',x'02',7,'First');",
        )
        .unwrap();
        let plan = Plan::inspect(
            &conn,
            Tables::default(),
            Access::ReadCurrent,
            [(vec![1], family)].into(),
        )
        .unwrap();
        let (mut lib, policy) = approve(&owner, &plan).await;
        let mut db = Binding::publisher(conn, &lib, policy, plan).unwrap();
        db.flush(&mut lib, 4).await.unwrap();
        lib.checkpoint().await.unwrap();
        let mut author = writer.sync.reference_library(lib.scope()).unwrap();
        let mut drafts = Binding::reader(
            blank(),
            &author,
            lib.policy(policy).unwrap(),
            Tables::default(),
            &[family],
        )
        .unwrap();
        consume(&mut drafts, &author).await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("read.sqlite");
        let conn = Connection::open(&file).unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        conn.busy_timeout(Duration::ZERO).unwrap();
        let guest = reader.sync.reference_library(lib.scope()).unwrap();
        let mut sub = Binding::reader(
            conn,
            &guest,
            lib.policy(policy).unwrap(),
            Tables::default(),
            &[family],
        )
        .unwrap();
        consume(&mut sub, &guest).await;
        let probe = Connection::open(&file).unwrap();
        let pages = || {
            probe
                .query_row("SELECT pages FROM __fsync_ref_state", [], |r| {
                    r.get::<_, u64>(0)
                })
                .unwrap()
        };
        assert_eq!(pages(), 1);
        drafts
            .transaction(|t| t.execute("UPDATE album_assets SET caption='Contributor'", []))
            .unwrap();
        drafts.flush(&mut author, 1).await.unwrap();
        // Another application transaction owns the only SQLite write slot.
        probe.execute_batch("BEGIN IMMEDIATE").unwrap();
        assert!(matches!(
            sub.follow(&guest, 32768).await,
            Err(Error::Sql(_))
        ));
        probe.execute_batch("ROLLBACK").unwrap();
        assert_eq!(pages(), 1);
        assert!(sub.replay(&guest).await.unwrap().verified);
        assert_eq!(
            scalar(&sub, "SELECT caption FROM album_assets"),
            V::Text("First".into())
        );
        consume(&mut sub, &guest).await;
        assert_eq!(pages(), 2);
        assert_eq!(
            scalar(&sub, "SELECT caption FROM album_assets"),
            V::Text("Contributor".into())
        );
        drop(sub);
        drop(guest);
        reader.net.set_offline(true);
        let reader = reader
            .stop()
            .await
            .start_with(
                &env,
                DeviceOpts {
                    run: false,
                    ..Default::default()
                },
            )
            .await;
        let guest = reader.sync.reference_library(lib.scope()).unwrap();
        let mut sub = Binding::resume(Connection::open(&file).unwrap(), &guest).unwrap();
        reader.net.take_traffic();
        assert!(sub.replay(&guest).await.unwrap().complete);
        assert_eq!(reader.net.take_traffic().requests, 0);
        assert_eq!(
            scalar(&sub, "SELECT caption FROM album_assets"),
            V::Text("Contributor".into())
        );
        assert!(sub.follow(&guest, 32768).await.is_err());
        assert_eq!(pages(), 2);
        assert!(sub.status().unwrap().ready);
        // Cancelling a follow may leave an in-memory page half-applied. All
        // reads stay fenced until the durable prefix is validated again.
        reader.net.set_offline(false);
        reader.net.set_round_trip(Duration::from_millis(40));
        {
            let mut running = std::pin::pin!(sub.follow(&guest, 32768));
            assert!(futures::poll!(&mut running).is_pending());
        }
        reader.net.set_round_trip(Duration::ZERO);
        assert!(sub.query("SELECT title FROM assets", []).is_err());
        sub.replay(&guest).await.unwrap();
        assert!(sub.status().unwrap().ready);
        let edits = std::env::var("FSYNC_REF_CAPTIONS")
            .ok()
            .map(|v| v.parse().unwrap())
            .unwrap_or(65u64);
        for i in 1..=edits {
            drafts
                .transaction(|t| t.execute("UPDATE album_assets SET position=?1", [100 + i]))
                .unwrap();
            assert_eq!(drafts.flush(&mut author, 1).await.unwrap().accepted, 1);
            consume(&mut sub, &guest).await;
            assert!(pages() <= 65);
        }
        let before = std::time::Instant::now();
        let mut restored = Binding::resume(Connection::open(&file).unwrap(), &guest).unwrap();
        reader.net.set_offline(true);
        restored.replay(&guest).await.unwrap();
        assert_eq!(
            scalar(&restored, "SELECT position FROM album_assets"),
            V::Integer(100 + edits as i64)
        );
        println!(
            "REPLAY edits={edits} retained_pages={} elapsed_ms={}",
            pages(),
            before.elapsed().as_millis()
        );
    })
}

#[test]
fn deleted_audience_rejects_a_lost_caption_without_blocking_other_albums() {
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let guest = device(&env, "guest").await;
        env.advance(Duration::from_secs(31 * 86400));
        let (mut lib, mut db, mut reader, mut view) =
            albums(&owner, &guest, [Role::Writer; 2]).await;
        let edit = |b: &mut Binding, album: &str, asset: &str| {
            b.transaction(|t| {
                t.execute(
                    &format!("UPDATE album_assets SET caption='Draft' WHERE {album} AND {asset}"),
                    [],
                )
            })
            .unwrap();
        };
        edit(&mut view, FAMILY, MORNING);
        edit(&mut db, FAMILY, &format!("NOT ({MORNING})"));
        interrupt_before(&guest, "/v1/references/commit");
        interrupt_before(&owner, "/v1/references/commit");
        assert!(view.flush(&mut reader, 1).await.is_err());
        assert!(db.flush(&mut lib, 1).await.is_err());
        edit(&mut view, &format!("NOT ({FAMILY})"), MORNING);
        edit(
            &mut db,
            &format!("NOT ({FAMILY})"),
            &format!("NOT ({MORNING})"),
        );
        owner
            .sync
            .space("Family")
            .await
            .unwrap()
            .delete()
            .await
            .unwrap();
        for (v, library) in [(&mut view, &mut reader), (&mut db, &mut lib)] {
            let result = v.flush(library, 4).await.unwrap();
            assert_eq!(
                (result.accepted, result.pending, result.conflicts),
                (1, 1, 1)
            );
            let draft = v.drafts(0, 1).unwrap().pop().unwrap();
            assert!(draft.operation.is_none());
            assert_eq!(
                draft.conflict,
                Some(fsync_sqlite::references::Conflict::Changed)
            );
            v.discard_drafts(library, &[draft]).await.unwrap();
        }
        consume(&mut view, &reader).await;
        for v in [&view, &db] {
            assert_eq!(scalar(v, ALBUM_ROWS), V::Integer(2));
            assert_eq!(
                scalar(v, "SELECT count(*) FROM album_assets WHERE caption='Draft'"),
                V::Integer(2)
            );
        }
    })
}

#[test]
fn preparing_a_revision_keeps_private_columns_but_hides_stale_values() {
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let guest = device(&env, "reader").await;
        env.advance(Duration::from_secs(31 * 86400));
        let conn = blank();
        conn.execute_batch(
            "ALTER TABLE assets ADD COLUMN starred INTEGER NOT NULL DEFAULT 0;
            ALTER TABLE album_assets ADD COLUMN local_tag BLOB;
            ALTER TABLE albums ADD COLUMN my_sort TEXT DEFAULT 'Old';",
        )
        .unwrap();
        let (mut lib, mut db, reader, mut view, policy) =
            albums_with_db(&owner, &guest, [Role::Reader; 2], conn).await;
        let blocked = blank();
        blocked
            .execute_batch("CREATE TABLE viewed (asset BLOB REFERENCES assets(id));")
            .unwrap();
        assert!(matches!(
            Binding::reader(
                blocked,
                &reader,
                lib.policy(policy).unwrap(),
                Tables::default(),
                &[]
            ),
            Err(Error::Schema(_))
        ));
        view.transaction(|t| t.batch("UPDATE assets SET starred=1 WHERE title='Morning';
            UPDATE album_assets SET local_tag=x'000aff' WHERE asset_id IN (SELECT id FROM assets WHERE starred=1);
            UPDATE albums SET my_sort=NULL;")).unwrap();
        assert_eq!(view.status().unwrap().pending, 0);
        db.transaction(|t| t.execute("UPDATE assets SET title='Noon' WHERE title='Morning'", []))
            .unwrap();
        interrupt_delivery(&owner, &mut db, &mut lib, "/v1/references/deliver-batch").await;
        // Several polls during an outage must not overwrite private values.
        for _ in 0..2 {
            consume(&mut view, &reader).await;
            assert_eq!(
                scalar(&view, "SELECT count(*) FROM assets WHERE title='Morning'"),
                V::Integer(0)
            );
            if encrypted(&lib) {
                assert_eq!(
                    scalar(&view, "SELECT count(*) FROM assets WHERE title!='Snow'"),
                    V::Integer(0)
                );
                assert_eq!(scalar(&view, ALBUM_ROWS), V::Integer(2));
            } else {
                assert_eq!(view.status().unwrap().preparing, 0);
                assert_eq!(
                    scalar(&view, "SELECT starred FROM assets WHERE title='Noon'"),
                    V::Integer(1)
                );
                assert_eq!(scalar(&view, ALBUM_ROWS), V::Integer(4));
            }
            assert!(view.query("SELECT * FROM __fsync_ref_private", []).is_err());
        }
        assert_eq!(db.flush(&mut lib, 1).await.unwrap().deliveries, 0);
        consume(&mut view, &reader).await;
        assert_eq!(
            scalar(&view, "SELECT starred FROM assets WHERE title='Noon'"),
            V::Integer(1)
        );
        assert_eq!(
            scalar(
                &view,
                "SELECT count(*) FROM album_assets WHERE local_tag=x'000aff'"
            ),
            V::Integer(2)
        );
        assert_eq!(
            scalar(&view, "SELECT count(*) FROM albums WHERE my_sort IS NULL"),
            V::Integer(2)
        );
        db.transaction(|t| {
            t.batch(
                "DELETE FROM album_assets WHERE asset_id=x'10';
            INSERT INTO album_assets VALUES(x'01',x'10',2,'Different');",
            )
        })
        .unwrap();
        assert_eq!(db.flush(&mut lib, 3).await.unwrap().pending, 0);
        consume(&mut view, &reader).await;
        assert_eq!(
            scalar(
                &view,
                "SELECT local_tag FROM album_assets WHERE caption='Different'"
            ),
            V::Null
        );
    })
}

fn change(view: &mut Binding, sql: &str) {
    view.transaction(|t| t.batch(sql)).unwrap();
}

#[test]
fn removals_survive_caption_conflicts_rekey_and_duplicate_tombstones() {
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let guest = device(&env, "reader").await;
        let cousin = device(&env, "cousin").await;
        env.advance(Duration::from_secs(31 * 86400));
        let (mut lib, mut db, mut reader, mut view, policy) =
            albums_with_db(&owner, &guest, [Role::Admin; 2], blank()).await;
        let mut replica = Binding::replica(blank(), &lib, policy, Tables::default()).unwrap();
        let family = owner.sync.space("Family").await.unwrap();
        let path = format!("{FAMILY} AND {MORNING}");
        let unlink = format!("DELETE FROM album_assets WHERE {path}");
        let annotate = format!("UPDATE album_assets SET caption='Other' WHERE {path}");
        change(&mut db, &unlink);
        change(&mut view, &annotate);
        assert_eq!(view.flush(&mut reader, 1).await.unwrap().accepted, 1);
        invite_and_join(&owner, &family, "/", &cousin, Role::Reader, "/probe").await;
        lib.refresh().await.unwrap();
        lib.provision(family.id(), 32).await.unwrap();
        assert_eq!(db.flush(&mut lib, 1).await.unwrap().pending, 0);
        let unlinked = lib.position();
        change(&mut replica, &unlink);
        assert_eq!(replica.flush(&mut lib, 1).await.unwrap().pending, 0);
        assert_eq!(lib.position(), unlinked);
        db.refresh(&mut lib).await.unwrap();
        consume(&mut view, &reader).await;
        for binding in [&view, &db] {
            assert_eq!(
                scalar(binding, &format!("{ALBUM_ROWS} WHERE {path}")),
                V::Integer(0)
            );
        }
        // A changed annotation remains a draft until its author explicitly
        // removes this very association. The unlink has no caption precondition.
        let path = format!("NOT ({FAMILY}) AND {MORNING}");
        change(
            &mut view,
            &format!("UPDATE album_assets SET caption='Mine' WHERE {path}"),
        );
        change(
            &mut db,
            &format!("UPDATE album_assets SET caption='Theirs' WHERE {path}"),
        );
        db.flush(&mut lib, 1).await.unwrap();
        assert_eq!(view.flush(&mut reader, 1).await.unwrap().conflicts, 1);
        change(&mut view, &format!("DELETE FROM album_assets WHERE {path}"));
        assert_eq!(view.status().unwrap().pending, 1);
        change(
            &mut db,
            &format!("UPDATE album_assets SET caption='Newer' WHERE {path}"),
        );
        db.flush(&mut lib, 1).await.unwrap();
        assert_eq!(view.flush(&mut reader, 1).await.unwrap().pending, 0);
        consume(&mut view, &reader).await;
        assert_eq!(scalar(&view, "SELECT count(*) FROM assets"), V::Integer(1));
        db.refresh(&mut lib).await.unwrap();
        replica.refresh(&mut lib).await.unwrap();
        for binding in [&mut db, &mut replica] {
            change(binding, "DELETE FROM assets WHERE title='Snow'");
        }
        assert_eq!(replica.flush(&mut lib, 1).await.unwrap().pending, 0);
        let end = lib.position();
        assert_eq!(db.flush(&mut lib, 1).await.unwrap().pending, 0);
        assert_eq!(lib.position(), end);
        consume(&mut view, &reader).await;
        assert_eq!(scalar(&view, "SELECT count(*) FROM assets"), V::Integer(0));
    })
}

#[test]
fn rekeyed_add_duplicate_then_remove_and_independent_unlink_before_trash() {
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let guest = device(&env, "reader").await;
        let cousin = device(&env, "cousin").await;
        env.advance(Duration::from_secs(31 * 86400));
        let (mut lib, mut db, reader, mut view, policy) =
            albums_with_db(&owner, &guest, [Role::Reader; 2], blank()).await;
        let family = owner.sync.space("Family").await.unwrap();
        change(&mut db, "DELETE FROM album_assets WHERE album_id=x'01'");
        assert_eq!(db.flush(&mut lib, 2).await.unwrap().pending, 0);
        let mut replica = Binding::replica(blank(), &lib, policy, Tables::default()).unwrap();
        change(
            &mut db,
            "INSERT INTO album_assets VALUES(x'01',x'10',1,'First')",
        );
        change(
            &mut replica,
            "UPDATE albums SET name='Friends' WHERE name='Family'",
        );
        replica.flush(&mut lib, 1).await.unwrap();
        invite_and_join(&owner, &family, "/", &cousin, Role::Reader, "/probe").await;
        lib.refresh().await.unwrap();
        lib.provision(family.id(), 32).await.unwrap();
        assert_eq!(db.flush(&mut lib, 1).await.unwrap().pending, 0);
        db.refresh(&mut lib).await.unwrap();
        change(
            &mut replica,
            "INSERT INTO album_assets SELECT albums.id,assets.id,2,'Other'
            FROM albums,assets WHERE name='Friends' AND title='Morning'",
        );
        assert_eq!(replica.flush(&mut lib, 1).await.unwrap().conflicts, 1);
        change(
            &mut replica,
            "DELETE FROM album_assets WHERE album_id IN (SELECT id FROM albums WHERE name='Friends')",
        );
        let cut = lib.position();
        assert_eq!(replica.flush(&mut lib, 2).await.unwrap().pending, 0);
        assert_eq!(lib.position(), cut + 1);
        db.refresh(&mut lib).await.unwrap();
        change(
            &mut db,
            "DELETE FROM album_assets WHERE asset_id=x'10';
            DELETE FROM assets WHERE id=x'10';",
        );
        assert_eq!(db.status().unwrap().pending, 2);
        change(
            &mut replica,
            "UPDATE assets SET title='Updated' WHERE title='Morning'",
        );
        replica.flush(&mut lib, 1).await.unwrap();
        let result = db.flush(&mut lib, 4).await.unwrap();
        assert_eq!(
            (result.accepted, result.pending, result.conflicts),
            (1, 1, 1)
        );
        assert_eq!(db.drafts(0, 1).unwrap()[0].kind, Operation::Trash);
        consume(&mut view, &reader).await;
        assert_eq!(scalar(&view, "SELECT count(*) FROM assets"), V::Integer(1));
        assert_eq!(
            scalar(&view, "SELECT title FROM assets"),
            V::Text("Snow".into())
        );
    })
}

#[test]
fn undo_a_grant_before_admission_after_a_lost_receipt_and_before_key_delivery() {
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let guest = device(&env, "guest").await;
        env.advance(Duration::from_secs(31 * 86400));
        let (mut lib, mut db, reader, mut view) = albums(&owner, &guest, [Role::Reader; 2]).await;
        change(&mut db, "DELETE FROM album_assets WHERE asset_id=x'10'");
        assert_eq!(db.flush(&mut lib, 2).await.unwrap().pending, 0);
        for scenario in 0..4 {
            let before = lib.position();
            change(
                &mut db,
                "INSERT INTO album_assets VALUES(x'01',x'10',1,'Oops')",
            );
            let lost = match scenario {
                0 => {
                    interrupt_before(&owner, "/v1/references/commit");
                    None
                }
                1 | 3 => Some(
                    owner
                        .net
                        .on_http(Matcher::any("/v1/references/commit"), |_, _| Action::Drop),
                ),
                _ => {
                    interrupt_before(&owner, "/v1/references/deliver");
                    None
                }
            };
            let result = db.flush(&mut lib, 1).await;
            if scenario == 2 && !encrypted(&lib) {
                // There is no key to hold back. Undo must revoke a live grant.
                assert_eq!(result.unwrap().accepted, 1);
                consume(&mut view, &reader).await;
                assert_eq!(
                    scalar(&view, "SELECT count(*) FROM assets WHERE title='Morning'"),
                    V::Integer(1)
                );
            } else {
                assert!(result.is_err());
            }
            if let Some(rule) = lost {
                owner.net.remove(rule);
            }
            let op = if let Some(draft) = db.drafts(0, 1).unwrap().first() {
                lib.staged(draft.operation.unwrap()).await.unwrap()
            } else {
                None
            };
            if scenario == 3 {
                change(&mut db, "DELETE FROM assets WHERE id=x'10'");
            } else {
                change(&mut db, "DELETE FROM album_assets WHERE asset_id=x'10'");
            }
            owner.net.take_traffic();
            if scenario == 0 || scenario == 1 {
                // Lose the cancellation result too. Both outcomes are durable.
                let drop = owner
                    .net
                    .on_http(Matcher::any("/v1/references/withdraw-link"), |_, _| {
                        Action::Drop
                    });
                assert!(db.flush(&mut lib, 4).await.is_err());
                owner.net.remove(drop);
            }
            let result = db.flush(&mut lib, 4).await.unwrap();
            assert_eq!(
                (result.pending, result.deliveries, result.conflicts),
                (0, 0, 0)
            );
            let traffic = owner.net.take_traffic();
            assert_eq!(traffic.deliveries, 0, "scenario {scenario}");
            assert_eq!(
                traffic.commits,
                match scenario {
                    0 => 0,
                    3 => 2,
                    _ => 1,
                },
                "unexpected submission for scenario {scenario}"
            );
            lib.refresh().await.unwrap();
            assert_eq!(
                lib.position(),
                before
                    + match scenario {
                        0 => 0,
                        3 => 3,
                        _ => 2,
                    }
            );
            if let Some(pending) = op {
                assert!(lib.staged(pending.id()).await.unwrap().is_none());
                if scenario == 0 {
                    assert_eq!(
                        lib.authorize(&pending).await.unwrap_err().code(),
                        Some(&ErrorCode::Gone)
                    );
                    lib.discard(pending.id()).await.unwrap();
                }
            }
            consume(&mut view, &reader).await;
            assert_eq!(
                scalar(&view, "SELECT count(*) FROM assets WHERE title='Morning'"),
                V::Integer(0)
            );
        }
    })
}

#[test]
fn discarding_a_reader_draft_offline_preserves_recent_acceptances() {
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let guest = device(&env, "admin").await;
        env.advance(Duration::from_secs(31 * 86400));
        let (mut lib, mut db, mut reader, mut view) =
            albums(&owner, &guest, [Role::Admin; 2]).await;
        for unlink in [false, true] {
            let first = format!("NOT ({FAMILY}) AND {MORNING}");
            let second = format!("{FAMILY} AND {MORNING}");
            let value = if unlink { "Again" } else { "Current" };
            change(
                &mut view,
                &format!("UPDATE album_assets SET caption='Private draft' WHERE {first}"),
            );
            change(
                &mut db,
                &format!("UPDATE album_assets SET caption='{value}' WHERE {first}"),
            );
            db.flush(&mut lib, 1).await.unwrap();
            if unlink {
                change(
                    &mut view,
                    &format!("DELETE FROM album_assets WHERE {second}"),
                );
            } else {
                change(
                    &mut view,
                    &format!("UPDATE album_assets SET caption='Accepted' WHERE {second}"),
                );
            }
            let result = view.flush(&mut reader, 2).await.unwrap();
            assert_eq!((result.conflicts, result.accepted), (1, 1));
            guest.net.set_offline(true);
            let rejected = view.drafts(0, 1).unwrap();
            view.discard_drafts(&mut reader, &rejected).await.unwrap();
            assert_eq!(
                scalar(
                    &view,
                    &format!("SELECT caption FROM album_assets WHERE {first}")
                ),
                V::Text(value.into())
            );
            assert_eq!(
                scalar(&view, &format!("{ALBUM_ROWS} WHERE {second}")),
                V::Integer(i64::from(!unlink))
            );
            if !unlink {
                let caption = || format!("SELECT caption FROM album_assets WHERE {second}");
                assert_eq!(scalar(&view, &caption()), V::Text("Accepted".into()));
                change(
                    &mut view,
                    &format!("UPDATE album_assets SET caption='Later' WHERE {second}"),
                );
                let later = view.drafts(0, 1).unwrap();
                view.discard_drafts(&mut reader, &later).await.unwrap();
                assert_eq!(scalar(&view, &caption()), V::Text("Accepted".into()));
            }
            guest.net.set_offline(false);
            consume(&mut view, &reader).await;
            db.refresh(&mut lib).await.unwrap();
        }
    })
}

#[test]
fn interrupted_compaction_keeps_offline_views_only_while_authority_is_unchanged() {
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let guest = device(&env, "reader").await;
        env.advance(Duration::from_secs(31 * 86400));
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("albums.sqlite");
        let conn = Connection::open(&file).unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        let (mut lib, mut db, reader, mut view, policy) =
            albums_with_db(&owner, &guest, [Role::Reader; 2], conn).await;
        let expected = [
            owner.sync.space("Family").await.unwrap().id(),
            owner.sync.space("Vacation").await.unwrap().id(),
        ];
        let mut sdk = reader.subscribe(None, expected).await.unwrap();
        let big = 1_048_576;
        // A readable snapshot lacks key envelopes. Keep both snapshots
        // large enough to interrupt, including after the final unlink.
        let small = if encrypted(&lib) { 32_768 } else { 16_384 };
        assert!(reader.follow(&mut sdk, big).await.unwrap().complete);
        let value = |v: &Binding| scalar(v, "SELECT max(position) FROM album_assets");
        for n in 0..64 {
            change(
                &mut db,
                &format!(
                    "UPDATE album_assets SET position={n}+2 WHERE album_id=x'02' AND asset_id=x'10'"
                ),
            );
            assert_eq!(db.flush(&mut lib, 1).await.unwrap().accepted, 1);
            assert!(view.follow(&reader, big).await.unwrap().complete);
            assert!(reader.follow(&mut sdk, big).await.unwrap().complete);
            assert_eq!(sdk.acknowledges_on_follow(&reader).unwrap(), n < 63);
        }
        // A private audience changed the library control head, but the
        // reader's audiences are intact. The ordinary feed advances first.
        let private = space(&owner, "Private", &[]).await;
        let hidden = lib.collection(private, b"Not shared").await.unwrap();
        let photo = lib.create(b"Private photo").await.unwrap();
        lib.link(policy, &hidden, &photo, b"Private", vec![])
            .await
            .unwrap();
        assert!(view.follow(&reader, small).await.unwrap().complete);
        assert!(reader.follow(&mut sdk, small).await.unwrap().complete);
        assert_eq!(sdk.catalog().unwrap().links.len(), 4);
        assert_eq!(scalar(&view, ALBUM_ROWS), V::Integer(4));
        let prior = view.status().unwrap().cut;
        assert_eq!(value(&view), V::Integer(65));
        change(
            &mut db,
            "UPDATE album_assets SET position=70 WHERE album_id=x'02' AND asset_id=x'10'",
        );
        db.flush(&mut lib, 1).await.unwrap();
        let part = view.follow(&reader, small).await.unwrap();
        assert!(!part.complete && part.cut > prior);
        assert!(!reader.follow(&mut sdk, small).await.unwrap().complete);
        assert_eq!(sdk.retained().unwrap().cut, prior);
        assert_eq!(sdk.catalog().unwrap().links.len(), 4);
        assert_eq!(value(&view), V::Integer(65));
        assert_eq!(view.status().unwrap().cut, prior);
        guest.net.set_offline(true);
        drop(view);
        drop(sdk);
        let mut view = Binding::resume(Connection::open(&file).unwrap(), &reader).unwrap();
        let mut sdk = reader.subscribe(None, expected).await.unwrap();
        assert!(!view.replay(&reader).await.unwrap().complete);
        assert_eq!(sdk.retained().unwrap().cut, prior);
        assert_eq!(view.status().unwrap().cut, prior);
        assert_eq!(value(&view), V::Integer(65));
        assert!(view.follow(&reader, small).await.is_err());
        assert_eq!(value(&view), V::Integer(65));
        guest.net.set_offline(false);
        for _ in 0..12 {
            if view.follow(&reader, small).await.unwrap().complete {
                break;
            }
        }
        assert_eq!(value(&view), V::Integer(70));
        assert_eq!(view.status().unwrap().cut, part.cut);
        let probe = Connection::open(&file).unwrap();
        assert!(
            probe
                .query_row("SELECT count(*) FROM __fsync_ref_pages", [], |r| r
                    .get::<_, usize>(0))
                .unwrap()
                < 12
        );
        // The independent SDK journal is still compacting. A control change
        // must drop its prior generation immediately, even on page one.
        change(
            &mut db,
            "DELETE FROM album_assets WHERE album_id=x'02' AND asset_id=x'10'",
        );
        db.flush(&mut lib, 1).await.unwrap();
        for _ in 0..12 {
            let next = reader.follow(&mut sdk, small).await.unwrap();
            assert!(sdk.retained().is_none());
            if next.complete {
                break;
            }
            assert!(sdk.catalog().is_none());
        }
        assert_eq!(sdk.catalog().unwrap().links.len(), 3);
        let reopened = reader.subscribe(None, expected).await.unwrap();
        assert_eq!(reopened.catalog().unwrap().links.len(), 3);
        let part = view.follow(&reader, small).await.unwrap();
        assert!(!part.complete);
        assert!(!view.status().unwrap().ready);
        consume(&mut view, &reader).await;
        assert_eq!(scalar(&view, ALBUM_ROWS), V::Integer(3));
    })
}

#[test]
fn lost_replacement_after_cursor_expiry_cannot_expose_the_old_view_on_restart() {
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let guest = device(&env, "reader").await;
        env.advance(Duration::from_secs(31 * 86400));
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("view.sqlite");
        let conn = Connection::open(&file).unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        let (mut lib, mut db, reader, mut view, _) =
            albums_with_db(&owner, &guest, [Role::Reader; 2], conn).await;
        let mut sdk = reader.subscribe(None, []).await.unwrap();
        assert!(reader.follow(&mut sdk, 1_048_576).await.unwrap().complete);
        let prior = sdk.progress().cut;
        change(&mut db, "DELETE FROM assets WHERE id=x'10'");
        db.flush(&mut lib, 1).await.unwrap();
        env.advance(Duration::from_secs(86_401));
        let lose_snapshot = || {
            let mut n = 0;
            guest
                .net
                .on_request(Matcher::any("/v1/references/follow"), move |_| {
                    n += 1;
                    (n == 2).then(|| {
                        fsync_e2e::Pre::Fail(fsync_client::TransportError::Unavailable(
                            "offline".into(),
                        ))
                    })
                });
        };
        lose_snapshot();
        assert!(reader.follow(&mut sdk, 1_048_576).await.is_err());
        assert!(sdk.catalog().is_none());
        lose_snapshot();
        assert!(view.follow(&reader, 1_048_576).await.is_err());
        assert!(!view.status().unwrap().ready);
        drop(sdk);
        drop(view);
        guest.net.set_offline(true);
        let mut sdk = reader.subscribe(None, []).await.unwrap();
        assert!(sdk.needs_snapshot() && sdk.catalog().is_none());
        assert_eq!(sdk.progress().cut, prior);
        let mut view = Binding::resume(Connection::open(file).unwrap(), &reader).unwrap();
        assert!(!view.replay(&reader).await.unwrap().complete);
        assert!(!view.status().unwrap().ready);
        guest.net.set_offline(false);
        assert!(reader.follow(&mut sdk, 1_048_576).await.unwrap().complete);
        assert_eq!(sdk.catalog().unwrap().objects.len(), 1);
        consume(&mut view, &reader).await;
        assert_eq!(
            scalar(&view, "SELECT title FROM assets"),
            V::Text("Snow".into())
        );
    })
}

#[test]
fn failed_chain_fetch_preserves_the_verified_cut_and_stale_handles_recover() {
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let guest = device(&env, "reader").await;
        env.advance(Duration::from_secs(31 * 86400));
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("view.sqlite");
        let conn = Connection::open(&file).unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        let (lib, _db, reader, mut view, policy) =
            albums_with_db(&owner, &guest, [Role::Reader; 2], conn).await;
        let big = 1_048_576;
        let mut sdk = reader.subscribe(None, []).await.unwrap();
        assert!(reader.follow(&mut sdk, big).await.unwrap().complete);
        let prior = sdk.progress().cut;

        // An update signed by a newly enrolled second device requires
        // fetching the new chain during verification of the delta.
        let second = env
            .second_device(
                &owner,
                "Other",
                DeviceOpts::default(),
                fsync_client::KeyChoice::Primary,
            )
            .await;
        let mut other = second.sync.reference_library(lib.scope()).unwrap();
        other.refresh().await.unwrap();
        let mut replica = Binding::replica(blank(), &other, policy, Tables::default()).unwrap();
        change(
            &mut replica,
            "UPDATE assets SET title='After' WHERE title='Morning'",
        );
        assert_eq!(replica.flush(&mut other, 1).await.unwrap().accepted, 1);

        let chain = "/v1/accounts/{account_id}/chain";
        let visible = "SELECT count(*) FROM assets WHERE title='Morning'";
        interrupt_before(&guest, chain);
        assert!(view.follow(&reader, big).await.is_err());
        assert_eq!(scalar(&view, visible), V::Integer(1));
        interrupt_before(&guest, chain);
        assert!(reader.follow(&mut sdk, big).await.is_err());
        assert_eq!(sdk.catalog().unwrap().objects.len(), 2);
        drop(view);
        drop(sdk);
        guest.net.set_offline(true);
        let mut sdk = reader.subscribe(None, []).await.unwrap();
        let mut stale = reader.subscribe(None, []).await.unwrap();
        assert_eq!(sdk.progress().cut, prior);
        assert_eq!(sdk.catalog().unwrap().objects.len(), 2);
        let mut view = Binding::resume(Connection::open(file).unwrap(), &reader).unwrap();
        assert!(view.replay(&reader).await.unwrap().complete);
        assert_eq!(view.status().unwrap().cut, prior);
        assert_eq!(scalar(&view, visible), V::Integer(1));

        guest.net.set_offline(false);
        let next = reader.follow(&mut sdk, big).await.unwrap();
        assert!(next.complete && next.cut > prior);
        // Simulate losing the in-memory update after committing to disk.
        assert_eq!(
            reader.follow(&mut stale, big).await.unwrap_err().code(),
            Some(&ErrorCode::PolicyChanged)
        );
        assert_eq!(reader.follow(&mut stale, big).await.unwrap().cut, next.cut);
        assert_eq!(stale.catalog().unwrap().objects.len(), 2);
        consume(&mut view, &reader).await;
        assert_eq!(scalar(&view, visible), V::Integer(0));
        assert_eq!(
            scalar(&view, "SELECT count(*) FROM assets WHERE title='After'"),
            V::Integer(1)
        );
    })
}

#[test]
fn deleting_an_album_survives_rekeying_and_a_lost_rename() {
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let guest = device(&env, "reader").await;
        let cousin = device(&env, "cousin").await;
        env.advance(Duration::from_secs(31 * 86400));
        let (mut lib, mut db, reader, mut view, policy) =
            albums_with_db(&owner, &guest, [Role::Reader; 2], blank()).await;
        let family = owner.sync.space("Family").await.unwrap();
        change(&mut db, "DELETE FROM albums WHERE name='Family'");
        invite_and_join(&owner, &family, "/", &cousin, Role::Reader, "/probe").await;
        lib.refresh().await.unwrap();
        lib.provision(family.id(), 32).await.unwrap();
        assert_eq!(db.flush(&mut lib, 1).await.unwrap().pending, 0);
        consume(&mut view, &reader).await;
        assert_eq!(scalar(&view, ALBUM_ROWS), V::Integer(2));
        let other_reader = cousin.sync.reference_library(lib.scope()).unwrap();
        let mut feed = other_reader.subscribe(None, [family.id()]).await.unwrap();
        assert!(
            other_reader
                .follow(&mut feed, 1_048_576)
                .await
                .unwrap()
                .complete
        );
        assert!(feed.catalog().unwrap().links.is_empty());

        let mut replica = Binding::replica(blank(), &lib, policy, Tables::default()).unwrap();
        change(
            &mut db,
            "UPDATE albums SET name='Mine' WHERE name='Vacation'",
        );
        interrupt_before(&owner, "/v1/references/commit");
        assert!(db.flush(&mut lib, 1).await.is_err());
        change(&mut db, "DELETE FROM albums WHERE name='Mine'");
        change(
            &mut replica,
            "UPDATE albums SET name='Theirs' WHERE name='Vacation'",
        );
        assert_eq!(replica.flush(&mut lib, 1).await.unwrap().accepted, 1);
        let result = db.flush(&mut lib, 2).await.unwrap();
        assert_eq!((result.pending, result.conflicts), (0, 0));
        consume(&mut view, &reader).await;
        assert_eq!(scalar(&view, "SELECT count(*) FROM albums"), V::Integer(0));
        assert_eq!(scalar(&view, ALBUM_ROWS), V::Integer(0));
    })
}

#[test]
fn withdrawing_an_uncertain_add_restores_an_independent_share() {
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let guest = device(&env, "guest").await;
        env.advance(Duration::from_secs(31 * 86400));
        let (mut lib, mut db, reader, mut view, policy) =
            albums_with_db(&owner, &guest, [Role::Reader; 2], blank()).await;
        let pair = format!("{FAMILY} AND {MORNING}");
        let remove = format!("DELETE FROM album_assets WHERE {pair}");
        change(&mut db, &remove);
        assert_eq!(db.flush(&mut lib, 1).await.unwrap().pending, 0);
        let second = env
            .second_device(
                &owner,
                "Other",
                DeviceOpts::default(),
                fsync_client::KeyChoice::Primary,
            )
            .await;
        let mut other = second.sync.reference_library(lib.scope()).unwrap();
        other.refresh().await.unwrap();
        let mut replica = Binding::replica(blank(), &other, policy, Tables::default()).unwrap();
        change(
            &mut db,
            "INSERT INTO album_assets VALUES(x'01',x'10',2,'Mine')",
        );
        interrupt_before(&owner, "/v1/references/commit");
        assert!(db.flush(&mut lib, 1).await.is_err());
        change(
            &mut replica,
            "INSERT INTO album_assets SELECT albums.id,assets.id,3,'Independent' FROM albums,assets WHERE albums.name='Family' AND assets.title='Morning'",
        );
        assert_eq!(replica.flush(&mut other, 1).await.unwrap().accepted, 1);
        change(&mut db, &remove);
        let status = db.flush(&mut lib, 2).await.unwrap();
        assert_eq!((status.conflicts, status.pending), (0, 0));
        consume(&mut view, &reader).await;
        for b in [&view, &db] {
            assert_eq!(
                scalar(b, &format!("SELECT caption FROM album_assets WHERE {pair}")),
                V::Text("Independent".into())
            );
            assert_eq!(scalar(b, ALBUM_ROWS), V::Integer(4));
        }
        // The restored row also needs the independent association's
        // identity and revision for the next local operation.
        change(&mut db, &remove);
        assert_eq!(db.flush(&mut lib, 1).await.unwrap().pending, 0);
        consume(&mut view, &reader).await;
        assert_eq!(scalar(&view, ALBUM_ROWS), V::Integer(3));
    })
}

#[test]
fn a_durable_reader_commits_once_and_recovers_an_unsent_receipt_on_follow() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let guest = device(&env, "reader").await;
        env.advance(Duration::from_secs(31 * 86400));
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("view.sqlite");
        let commits = Arc::new(AtomicUsize::new(0));
        let open = || {
            let mut conn = Connection::open(&file).unwrap();
            let count = commits.clone();
            conn.commit_hook(Some(move || {
                count.fetch_add(1, Ordering::Relaxed);
                false
            }))
            .unwrap();
            conn
        };
        let conn = open();
        conn.execute_batch(SCHEMA).unwrap();
        let (mut lib, mut db, reader, mut view, _) =
            albums_with_db(&owner, &guest, [Role::Reader; 2], conn).await;
        let big = 1_048_576;
        change(&mut db, "UPDATE assets SET title='Sunrise' WHERE id=x'10'");
        assert_eq!(db.flush(&mut lib, 1).await.unwrap().accepted, 1);
        commits.store(0, Ordering::Relaxed);
        assert!(view.follow(&reader, big).await.unwrap().complete);
        assert_eq!(commits.swap(0, Ordering::Relaxed), 1);
        assert!(view.follow(&reader, big).await.unwrap().idle);
        assert_eq!(commits.load(Ordering::Relaxed), 0);

        // A crash between the durable page and the ACK should need only
        // the ordinary FOLLOW after a restart.
        change(&mut db, "UPDATE assets SET title='Sunset' WHERE id=x'10'");
        assert_eq!(db.flush(&mut lib, 1).await.unwrap().accepted, 1);
        interrupt_before(&guest, "/v1/references/acknowledge");
        assert!(view.follow(&reader, big).await.is_err());
        assert_eq!(commits.load(Ordering::Relaxed), 1);
        drop(view);
        let mut view = Binding::resume(open(), &reader).unwrap();
        commits.store(0, Ordering::Relaxed);
        guest.net.clear_calls();
        assert!(view.follow(&reader, big).await.unwrap().idle);
        assert_eq!(commits.load(Ordering::Relaxed), 0);
        let receipts = |guest: &TestDevice| {
            guest
                .calls()
                .iter()
                .filter(|(_, route)| *route == "/v1/references/acknowledge")
                .count()
        };
        assert_eq!(receipts(&guest), 0);
        assert_eq!(
            scalar(&view, "SELECT count(*) FROM assets WHERE title='Sunset'"),
            V::Integer(1)
        );

        // Reopen that same database after discovery has stopped advertising
        // inline acknowledgements. Retry the durable receipt exactly once.
        drop(view);
        drop(reader);
        guest
            .net
            .on_http(Matcher::any("/.well-known/fsync.json"), |_, resp| {
                let mut doc: fsync_proto::api::InstanceDocument =
                    serde_json::from_slice(&resp.body).unwrap();
                assert!(doc.limits.shared_ref_pages.take().is_some());
                resp.body = serde_json::to_vec(&doc).unwrap();
                Action::Done
            });
        let guest = guest.restart(&env).await;
        let reader = guest.sync.reference_library(lib.scope()).unwrap();
        let mut view = Binding::resume(open(), &reader).unwrap();
        for _ in 0..2 {
            assert!(view.follow(&reader, big).await.unwrap().idle);
            assert_eq!(receipts(&guest), 1);
        }
        change(&mut db, "UPDATE assets SET title='Evening' WHERE id=x'10'");
        assert_eq!(db.flush(&mut lib, 1).await.unwrap().accepted, 1);
        assert!(view.follow(&reader, big).await.unwrap().complete);
        assert_eq!(receipts(&guest), 2);
    });
}

#[test]
fn a_data_delta_writes_only_changed_rows_across_pages_and_restart() {
    use std::sync::{Arc, Mutex};
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let guest = device(&env, "reader").await;
        env.advance(Duration::from_secs(31 * 86400));
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("view.sqlite");
        let writes = Arc::new(Mutex::new(Vec::new()));
        let open = || {
            let mut conn = Connection::open(&file).unwrap();
            let log = writes.clone();
            conn.update_hook(Some(move |_, _: &str, table: &str, _| {
                if matches!(table, "assets" | "albums" | "album_assets") {
                    log.lock().unwrap().push(table.to_owned());
                }
            }))
            .unwrap();
            conn
        };
        let conn = open();
        conn.execute_batch(SCHEMA).unwrap();
        let (mut lib, mut db, reader, mut view, _) =
            albums_with_db(&owner, &guest, [Role::Reader; 2], conn).await;
        let take = || std::mem::take(&mut *writes.lock().unwrap());
        assert_eq!(take().len(), 8);
        for (sql, table) in [
            ("UPDATE assets SET title='Sunrise' WHERE id=x'10'", "assets"),
            (
                "UPDATE album_assets SET caption='Red' WHERE album_id=x'01' AND asset_id=x'10'",
                "album_assets",
            ),
            ("UPDATE albums SET name='Summer' WHERE id=x'02'", "albums"),
        ] {
            change(&mut db, sql);
            assert_eq!(db.flush(&mut lib, 1).await.unwrap().accepted, 1);
            consume(&mut view, &reader).await;
            assert_eq!(take(), [table], "{sql}");
        }
        let mut sdk = reader.subscribe(None, []).await.unwrap();
        assert!(reader.follow(&mut sdk, 1_048_576).await.unwrap().complete);
        let revisions = |s: &Subscription| {
            s.catalog()
                .unwrap()
                .objects
                .values()
                .map(|item| item.revision)
                .collect::<Vec<_>>()
        };
        let old = revisions(&sdk);
        let updated = "SELECT count(*) FROM assets WHERE length(revision)=16000";
        assert_eq!(scalar(&view, updated), V::Integer(0));
        change(&mut db, "UPDATE assets SET revision=zeroblob(16000)");
        assert_eq!(db.flush(&mut lib, 2).await.unwrap().accepted, 2);
        let prior = view.status().unwrap().cut;
        assert!(matches!(view.follow(&reader, 1024).await,
            Err(Error::Sync(error)) if error.code() == Some(&ErrorCode::BatchTooLarge)));
        assert_eq!(view.status().unwrap().cut, prior);
        let page = view.follow(&reader, 49152).await.unwrap();
        assert!(!page.complete);
        assert!(!reader.follow(&mut sdk, 49152).await.unwrap().complete);
        assert_eq!(revisions(&sdk), old);
        assert_eq!(sdk.retained().unwrap().cut, prior);
        assert_eq!(scalar(&view, updated), V::Integer(0));
        assert_eq!(view.status().unwrap().cut, prior);
        assert!(take().is_empty());
        drop(view);
        drop(sdk);
        guest.net.set_offline(true);
        let mut view = Binding::resume(open(), &reader).unwrap();
        assert!(!view.replay(&reader).await.unwrap().complete);
        let mut sdk = reader.subscribe(None, []).await.unwrap();
        assert!(reader.follow(&mut sdk, 49152).await.is_err());
        assert!(view.follow(&reader, 49152).await.is_err());
        assert_eq!(revisions(&sdk), old);
        assert_eq!(sdk.retained().unwrap().cut, prior);
        assert_eq!(scalar(&view, updated), V::Integer(0));
        assert_eq!(view.status().unwrap().cut, prior);
        guest.net.set_offline(false);
        assert!(reader.follow(&mut sdk, 1_048_576).await.unwrap().complete);
        assert!(sdk.retained().is_none());
        assert!(revisions(&sdk).iter().all(|hash| !old.contains(hash)));
        assert!(view.follow(&reader, 1_048_576).await.unwrap().complete);
        assert_eq!(take(), ["assets", "assets"]);
        assert_eq!(
            scalar(
                &view,
                "SELECT count(*) FROM assets WHERE length(revision)=16000"
            ),
            V::Integer(2)
        );
        assert_eq!(
            scalar(
                &view,
                "SELECT count(*) FROM album_assets WHERE caption='Red'"
            ),
            V::Integer(1)
        );
        assert_eq!(
            scalar(&view, "SELECT count(*) FROM albums WHERE name='Summer'"),
            V::Integer(1)
        );

        // A new object and its first link get local IDs in the same
        // transaction. Adding another link must reuse the object.
        change(
            &mut db,
            "INSERT INTO assets VALUES(x'30','Moon',x'01');
            INSERT INTO album_assets VALUES(x'01',x'30',3,'Night')",
        );
        assert_eq!(db.flush(&mut lib, 2).await.unwrap().accepted, 2);
        lib.checkpoint().await.unwrap();
        let page = view.follow(&reader, 32_768).await.unwrap();
        assert!(page.complete && page.verified);
        assert_eq!((page.items, page.paths), (1, 1));
        assert_eq!(take(), ["assets", "album_assets"]);
        let moon = "SELECT id FROM assets WHERE title='Moon'";
        let original_id = scalar(&view, moon);
        drop(view);
        let mut view = Binding::resume(open(), &reader).unwrap();
        guest.net.set_offline(true);
        assert!(view.replay(&reader).await.unwrap().verified);
        assert_eq!(scalar(&view, moon), original_id);
        guest.net.set_offline(false);
        change(
            &mut db,
            "INSERT INTO album_assets VALUES(x'02',x'30',4,'Waves')",
        );
        assert_eq!(db.flush(&mut lib, 1).await.unwrap().accepted, 1);
        let page = view.follow(&reader, 32_768).await.unwrap();
        assert!(page.complete && !page.verified);
        assert_eq!(take(), ["album_assets"]);
        assert_eq!(scalar(&view, moon), original_id);
        assert_eq!(scalar(&view, ALBUM_ROWS), V::Integer(6));
    })
}

#[test]
fn lost_group_reply_defers_repair_until_the_cancelled_share_is_gone() {
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let guest = device(&env, "guest").await;
        env.advance(Duration::from_secs(31 * 86400));
        let (mut lib, mut db, reader, mut view) = albums(&owner, &guest, [Role::Reader; 2]).await;
        change(&mut db, "DELETE FROM album_assets");
        assert_eq!(db.flush(&mut lib, 4).await.unwrap().pending, 0);
        consume(&mut view, &reader).await;
        change(
            &mut db,
            "INSERT INTO album_assets SELECT id,x'10',1,'New' FROM albums",
        );
        owner.net.take_traffic();
        let lost = owner
            .net
            .on_http(Matcher::any("/v1/references/commit-batch"), |_, _| {
                Action::Drop
            });
        assert!(db.flush(&mut lib, 2).await.is_err());
        owner.net.remove(lost);
        let traffic = owner.net.take_traffic();
        assert_eq!((traffic.commits, traffic.deliveries), (1, 0));
        assert!(
            db.drafts(0, 2)
                .unwrap()
                .iter()
                .all(|d| d.operation.is_some())
        );
        change(&mut db, "DELETE FROM album_assets WHERE album_id=x'02'");
        // With only one row of budget the first operation can be
        // confirmed but must not repair both missing envelopes.
        let partial = db.flush(&mut lib, 1).await.unwrap();
        let keys = encrypted(&lib);
        assert_eq!(
            (partial.accepted, partial.deliveries),
            (1, usize::from(keys))
        );
        assert_eq!(owner.net.take_traffic().deliveries, 0);
        consume(&mut view, &reader).await;
        // Both readable grants took effect even though the reply was lost.
        assert_eq!(
            scalar(&view, ALBUM_ROWS),
            V::Integer(if keys { 0 } else { 2 })
        );
        let result = db.flush(&mut lib, 4).await.unwrap();
        assert_eq!(
            (result.pending, result.deliveries, result.conflicts),
            (0, 0, 0)
        );
        assert_eq!(owner.net.take_traffic().deliveries, u64::from(keys));
        consume(&mut view, &reader).await;
        assert_eq!(scalar(&view, ALBUM_ROWS), V::Integer(1));
        assert_eq!(
            scalar(&view, &format!("{ALBUM_ROWS} WHERE {FAMILY}")),
            V::Integer(1)
        );
    })
}

async fn grouped_delivery_with_concurrent_unlink(before_refresh: bool) {
    let env = TestEnv::start(options()).await;
    let owner = device(&env, "owner").await;
    let guest = device(&env, "guest").await;
    env.advance(Duration::from_secs(31 * 86400));
    let (mut lib, mut db, reader, mut view, policy) =
        albums_with_db(&owner, &guest, [Role::Reader; 2], blank()).await;
    change(&mut db, "DELETE FROM album_assets");
    db.flush(&mut lib, 4).await.unwrap();
    consume(&mut view, &reader).await;
    change(
        &mut db,
        "INSERT INTO album_assets SELECT x'01',id,1,'Group' FROM assets ORDER BY id",
    );
    let target = if before_refresh {
        db.drafts(0, 2).unwrap().pop().unwrap().asset.unwrap()
    } else {
        vec![16]
    };
    let obj = db.object(&target).unwrap();
    let album = db.collection(&[1]).unwrap();
    let mut other = owner.sync.reference_library(lib.scope()).unwrap();
    let keys = encrypted(&lib);
    let mut gate = if before_refresh {
        owner.net.hold(Matcher::any("/v1/references/commit-batch"))
    } else if keys {
        owner.net.hold(Matcher::any("/v1/references/deliver-links"))
    } else {
        // A readable publication ends at admission. Race the next read.
        guest.net.hold(Matcher::any("/v1/references/follow"))
    };
    let (result, ()) = tokio::join!(
        async {
            let result = db.flush(&mut lib, 2).await.unwrap();
            consume(&mut view, &reader).await;
            result
        },
        async {
            gate.arrived().await;
            if before_refresh {
                let mut history = owner.net.hold(Matcher::any("/v1/references/history"));
                gate.release();
                history.arrived().await;
                gate = history;
            }
            other.refresh().await.unwrap();
            let key = other.association(policy, &album, &obj).unwrap().clone();
            other.unlink(&key).await.unwrap();
            gate.release();
        }
    );
    assert_eq!(
        (result.accepted, result.pending, result.deliveries),
        (2, 0, if keys { 2 } else { 0 })
    );
    assert_eq!(
        scalar(&view, ALBUM_ROWS),
        V::Integer(if keys { 0 } else { 1 })
    );
    let result = db.flush(&mut lib, 2).await.unwrap();
    assert_eq!(result.deliveries, 0);
    consume(&mut view, &reader).await;
    assert_eq!(scalar(&view, ALBUM_ROWS), V::Integer(1));
    assert_eq!(
        scalar(&view, "SELECT title FROM assets"),
        V::Text((if target == [16] { "Snow" } else { "Morning" }).into())
    );
}

#[test]
fn grouped_delivery_must_still_end_at_the_current_policy() {
    run_local(grouped_delivery_with_concurrent_unlink(false))
}

#[test]
fn grouped_delivery_reports_admission_if_the_last_link_disappears_before_refresh() {
    run_local(grouped_delivery_with_concurrent_unlink(true))
}

#[test]
fn a_duplicate_in_a_group_rolls_back_the_prefix_before_independent_retries() {
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let guest = device(&env, "guest").await;
        env.advance(Duration::from_secs(31 * 86400));
        let (mut lib, mut db, reader, mut view, policy) =
            albums_with_db(&owner, &guest, [Role::Reader; 2], blank()).await;
        change(&mut db, "DELETE FROM album_assets");
        db.flush(&mut lib, 4).await.unwrap();
        let mut replica = Binding::replica(blank(), &lib, policy, Tables::default()).unwrap();
        change(
            &mut replica,
            "INSERT INTO album_assets SELECT albums.id,assets.id,1,'Same' FROM albums,assets WHERE albums.name='Vacation' AND assets.title='Morning'",
        );
        replica.flush(&mut lib, 1).await.unwrap();
        change(
            &mut db,
            "INSERT INTO album_assets SELECT id,x'10',1,'Same' FROM albums ORDER BY id",
        );
        let before = lib.position();
        interrupt_before(&owner, "/v1/references/commit");
        assert!(db.flush(&mut lib, 2).await.is_err());
        lib.refresh().await.unwrap();
        assert_eq!(lib.position(), before);
        let result = db.flush(&mut lib, 2).await.unwrap();
        assert_eq!(
            (result.accepted, result.conflicts, result.pending),
            (2, 0, 0)
        );
        assert_eq!(lib.position(), before + 1);
        consume(&mut view, &reader).await;
        assert_eq!(scalar(&view, ALBUM_ROWS), V::Integer(2));
    })
}

async fn cancel_replacement<F: std::future::Future>(guest: &TestDevice, expired: bool, follow: F) {
    let request = Matcher::any("/v1/references/follow");
    let first = expired.then(|| guest.net.hold(request.clone()));
    let mut gate = guest.net.hold(if expired {
        request
    } else {
        Matcher::any("/v1/accounts/{account_id}/chain")
    });
    tokio::select! {
        _ = follow => panic!("replacement completed before cancellation"),
        () = async {
            if let Some(mut first) = first {
                first.arrived().await;
                first.release();
            }
            gate.arrived().await;
        } => {}
    }
}

async fn dropped_follow_during_invalidation(expired: bool, stale: bool) {
    let env = TestEnv::start(options()).await;
    let owner = device(&env, "owner").await;
    let guest = device(&env, "reader").await;
    env.advance(Duration::from_secs(31 * 86400));
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("view.sqlite");
    let conn = Connection::open(&file).unwrap();
    conn.execute_batch(SCHEMA).unwrap();
    let (mut lib, mut db, reader, mut view, policy) =
        albums_with_db(&owner, &guest, [Role::Reader; 2], conn).await;
    let big = 1_048_576;
    let mut sdk = reader.subscribe(None, []).await.unwrap();
    assert!(reader.follow(&mut sdk, big).await.unwrap().complete);
    // Advance the shared journal via a second handle under the same policy.
    // A replacement seen by the lagging handle must suspend that newer cut.
    let mut ahead = reader.subscribe(None, []).await.unwrap();
    if stale {
        change(
            &mut db,
            "UPDATE assets SET title='Earlier' WHERE title='Snow'",
        );
        assert_eq!(db.flush(&mut lib, 1).await.unwrap().accepted, 1);
        assert!(reader.follow(&mut ahead, big).await.unwrap().complete);
        assert!(ahead.progress().cut > sdk.progress().cut);
    }
    let floor = ahead.progress().cut;
    assert_eq!(sdk.catalog().unwrap().objects.len(), 2);
    assert_eq!(scalar(&view, "SELECT count(*) FROM assets"), V::Integer(2));

    // A newly enrolled device signs a deletion and updates the surviving
    // photo, forcing a chain fetch while verifying the replacement page.
    let second = env
        .second_device(
            &owner,
            "Other",
            DeviceOpts::default(),
            fsync_client::KeyChoice::Primary,
        )
        .await;
    let mut other = second.sync.reference_library(lib.scope()).unwrap();
    other.refresh().await.unwrap();
    let mut replica = Binding::replica(blank(), &other, policy, Tables::default()).unwrap();
    change(
        &mut replica,
        "UPDATE assets SET title='After' WHERE title IN ('Snow','Earlier')",
    );
    change(&mut replica, "DELETE FROM assets WHERE title='Morning'");
    assert_eq!(replica.flush(&mut other, 4).await.unwrap().accepted, 2);
    if expired {
        env.advance(Duration::from_secs(86_401));
    }
    cancel_replacement(&guest, expired, reader.follow(&mut sdk, big)).await;
    cancel_replacement(&guest, expired, view.follow(&reader, big)).await;
    assert!(sdk.catalog().is_none());
    assert!(ahead.catalog().is_none());
    assert!(!view.status().unwrap().ready);
    guest.net.set_offline(true);
    assert!(reader.follow(&mut sdk, big).await.is_err());
    assert!(reader.follow(&mut ahead, big).await.is_err());
    assert!(ahead.catalog().is_none());
    assert!(view.follow(&reader, big).await.is_err());
    assert!(sdk.catalog().is_none());
    assert!(!view.status().unwrap().ready);
    assert!(view.query("SELECT * FROM assets", []).is_err());
    drop(sdk);
    drop(view);
    let mut sdk = reader.subscribe(None, []).await.unwrap();
    let mut view = Binding::resume(Connection::open(file).unwrap(), &reader).unwrap();
    assert!(sdk.needs_snapshot() && sdk.catalog().is_none());
    assert_eq!(sdk.progress().cut, floor);
    assert!(!view.replay(&reader).await.unwrap().complete);
    assert!(!view.status().unwrap().ready);
    assert!(view.query("SELECT * FROM assets", []).is_err());
    guest.net.set_offline(false);
    assert!(reader.follow(&mut sdk, big).await.unwrap().complete);
    assert_eq!(sdk.catalog().unwrap().objects.len(), 1);
    consume(&mut view, &reader).await;
    assert_eq!(
        scalar(&view, "SELECT title FROM assets"),
        V::Text("After".into())
    );
}

#[test]
fn cancellation_after_expiry_suspends_offline_access_before_refetch() {
    run_local(dropped_follow_during_invalidation(true, false))
}

#[test]
fn cancellation_during_replacement_suspends_offline_access_before_verification() {
    run_local(dropped_follow_during_invalidation(false, false))
}

#[test]
fn deletion_holds_repair_of_an_album_link_created_on_another_owner_device() {
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let guest = device(&env, "guest").await;
        env.advance(Duration::from_secs(31 * 86400));
        let (mut lib, mut db, reader, mut view, policy) =
            albums_with_db(&owner, &guest, [Role::Reader; 2], blank()).await;
        change(&mut db, "DELETE FROM album_assets");
        db.flush(&mut lib, 4).await.unwrap();
        consume(&mut view, &reader).await;
        // Commit an add to Vacation but drop its receipt. The local owner
        // remains unaware of both accepted links.
        change(
            &mut db,
            "INSERT INTO album_assets VALUES(x'02',x'10',1,'Trip')",
        );
        let lost = owner
            .net
            .on_http(Matcher::any("/v1/references/commit"), |_, _| Action::Drop);
        assert!(db.flush(&mut lib, 1).await.is_err());
        owner.net.remove(lost);
        let second = env
            .second_device(
                &owner,
                "Other",
                DeviceOpts::default(),
                fsync_client::KeyChoice::Primary,
            )
            .await;
        let mut other = second.sync.reference_library(lib.scope()).unwrap();
        other.refresh().await.unwrap();
        let mut replica = Binding::replica(blank(), &other, policy, Tables::default()).unwrap();
        change(
            &mut replica,
            "INSERT INTO album_assets SELECT albums.id,assets.id,1,'Family' FROM albums,assets
            WHERE albums.name='Family' AND assets.title='Morning'",
        );
        interrupt_delivery(&second, &mut replica, &mut other, "/v1/references/deliver").await;
        change(&mut db, "DELETE FROM albums WHERE id=x'01'");
        // The stale receipt triggers repair from the owner journal, which
        // knows about Family even though it has never reached the SQL view.
        let result = db.flush(&mut lib, 1).await.unwrap();
        assert_eq!((result.accepted, result.pending), (1, 1));
        consume(&mut view, &reader).await;
        assert_eq!(
            scalar(&view, &format!("{ALBUM_ROWS} WHERE {FAMILY}")),
            V::Integer(if encrypted(&lib) { 0 } else { 1 })
        );
        let result = db.flush(&mut lib, 4).await.unwrap();
        assert_eq!(
            (result.deliveries, result.pending, result.conflicts),
            (0, 0, 0)
        );
        consume(&mut view, &reader).await;
        assert_eq!(scalar(&view, ALBUM_ROWS), V::Integer(1));
        assert_eq!(
            scalar(&view, "SELECT name FROM albums"),
            V::Text("Vacation".into())
        );
    })
}

#[test]
fn only_verified_reencryption_preserves_owner_caption_and_label_drafts() {
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let guest = device(&env, "reader").await;
        let cousin = device(&env, "cousin").await;
        env.advance(Duration::from_secs(31 * 86400));
        let (mut lib, mut db, reader, mut view, policy) =
            albums_with_db(&owner, &guest, [Role::Reader; 2], blank()).await;
        let family = owner.sync.space("Family").await.unwrap();
        let collection = db.collection(&[1]).unwrap();
        let key = lib
            .association(policy, &collection, &db.object(&[16]).unwrap())
            .unwrap()
            .clone();
        let before = (
            lib.collection_revision(&collection).unwrap(),
            lib.link_revision(&key).unwrap(),
        );
        let draft = |db: &mut Binding, label: &str, caption: &str| {
            db.transaction(|t| {
                t.execute("UPDATE albums SET name=?1 WHERE id=x'01'", [label])?;
                t.execute(
                    "UPDATE album_assets SET caption=?1 WHERE album_id=x'01' AND asset_id=x'10'",
                    [caption],
                )?;
                Ok(())
            })
            .unwrap();
        };
        draft(&mut db, "Trips", "Mine");
        // A failed dispatch must also pass through the verified base check
        // before it can retry under a different membership.
        interrupt_before(&owner, "/v1/references/commit");
        assert!(db.flush(&mut lib, 1).await.is_err());
        invite_and_join(&owner, &family, "/", &cousin, Role::Reader, "/probe").await;
        let work = lib.provision(family.id(), 32).await.unwrap();
        assert_eq!(work.collections, usize::from(encrypted(&lib)));
        let mut lib = owner.sync.reference_library(lib.scope()).unwrap();
        lib.refresh().await.unwrap();
        let after = (
            lib.collection_revision(&collection).unwrap(),
            lib.link_revision(&key).unwrap(),
        );
        if encrypted(&lib) {
            assert_ne!(before.0, after.0);
            assert_ne!(before.1, after.1);
        } else {
            assert_eq!(work, Default::default());
            assert_eq!(before, after);
        }
        assert!(lib.unchanged_metadata(before.0, after.0));
        assert!(lib.unchanged_metadata(before.1, after.1));
        assert!(!lib.unchanged_metadata(before.0, after.1));
        let accepted = db.flush(&mut lib, 2).await.unwrap();
        assert_eq!(
            (accepted.accepted, accepted.conflicts, accepted.pending),
            (2, 0, 0)
        );
        draft(&mut db, "Trips again", "Saved");
        assert_eq!(db.flush(&mut lib, 2).await.unwrap().accepted, 2);
        consume(&mut view, &reader).await;
        assert_eq!(
            scalar(
                &view,
                "SELECT count(*) FROM album_assets JOIN albums ON albums.id=album_id WHERE name='Trips again' AND caption='Saved'"
            ),
            V::Integer(1)
        );

        // A genuine edit in the intervening chain is a conflict even if
        // the final visible values happen to match the original text.
        let mut replica = Binding::replica(blank(), &lib, policy, Tables::default()).unwrap();
        draft(&mut db, "New name", "Keep this");
        for (name, caption) in [("Other", "Other caption"), ("Trips again", "Saved")] {
            replica.transaction(|t|{
                t.execute("UPDATE albums SET name=?1 WHERE name!='Vacation'",[name])?;
                t.execute("UPDATE album_assets SET caption=?1 WHERE album_id IN (SELECT id FROM albums WHERE name!='Vacation') AND asset_id IN (SELECT id FROM assets WHERE title='Morning')",[caption])?;
                Ok(())
            }).unwrap();
            assert_eq!(replica.flush(&mut lib, 2).await.unwrap().accepted, 2);
        }
        let blocked = db.flush(&mut lib, 2).await.unwrap();
        assert_eq!(
            (blocked.pending, blocked.conflicts, blocked.accepted),
            (2, 2, 0)
        );
        assert!(
            db.drafts(0, 2)
                .unwrap()
                .iter()
                .all(|d| d.conflict == Some(fsync_sqlite::references::Conflict::Changed))
        );
        // The same retry used after a second racing renewal cannot
        // authorize a genuine edit, including a change followed by undo.
        for pending in db.drafts(0, 2).unwrap() {
            db.retry(&pending).unwrap();
        }
        let blocked = db.flush(&mut lib, 2).await.unwrap();
        assert_eq!(
            (blocked.pending, blocked.conflicts, blocked.accepted),
            (2, 2, 0)
        );
    })
}

#[test]
fn contributor_drafts_follow_only_an_adjacent_unchanged_owner_renewal() {
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let guest = device(&env, "contributor").await;
        let cousin = device(&env, "cousin").await;
        env.advance(Duration::from_secs(31 * 86400));
        let (mut lib, mut db, mut reader, mut view) =
            albums(&owner, &guest, [Role::Writer; 2]).await;
        guest.net.set_offline(true);
        change(
            &mut view,
            &format!("UPDATE album_assets SET caption='Offline' WHERE {FAMILY}"),
        );
        assert_eq!(view.status().unwrap().pending, 2);
        // A genuine intervening edit to just one of the two records.
        change(
            &mut db,
            "UPDATE album_assets SET caption='Remote' WHERE album_id=x'01' AND asset_id=x'20'",
        );
        db.flush(&mut lib, 1).await.unwrap();
        let family = owner.sync.space("Family").await.unwrap();
        invite_and_join(&owner, &family, "/", &cousin, Role::Reader, "/probe").await;
        lib.provision(family.id(), 32).await.unwrap();
        guest.net.set_offline(false);
        guest.flush().await;
        let result = view.flush(&mut reader, 4).await.unwrap();
        assert_eq!(
            (result.accepted, result.conflicts, result.pending),
            (1, 1, 1)
        );
        let draft = view.drafts(0, 1).unwrap().pop().unwrap();
        assert_eq!(
            draft.conflict,
            Some(fsync_sqlite::references::Conflict::Changed)
        );
        assert_eq!(draft.caption.as_deref(), Some("Offline"));
        db.refresh(&mut lib).await.unwrap();
        for (id, name) in [(16, "Offline"), (32, "Remote")] {
            assert_eq!(
                scalar(
                    &db,
                    &format!(
                        "SELECT caption FROM album_assets WHERE album_id=x'01' AND asset_id=x'{id:02x}'"
                    )
                ),
                V::Text(name.into())
            );
        }
    })
}

#[test]
fn stale_handle_suspends_newest_same_policy_cut_during_replacement() {
    run_local(dropped_follow_during_invalidation(false, true))
}

#[test]
fn stale_handle_suspends_newest_same_policy_cut_on_expiry() {
    run_local(dropped_follow_during_invalidation(true, true))
}

#[test]
fn a_partial_feed_cannot_certify_a_caption_ahead_of_its_checkpoint() {
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let guest = device(&env, "contributor").await;
        env.advance(Duration::from_secs(31 * 86400));
        let (mut lib, mut db, mut reader, mut view) =
            albums(&owner, &guest, [Role::Writer; 2]).await;
        assert!(view.status().unwrap().verified);
        change(
            &mut view,
            &format!("UPDATE album_assets SET caption='New' WHERE {FAMILY} AND {MORNING}"),
        );
        assert_eq!(view.flush(&mut reader, 1).await.unwrap().accepted, 1);
        let previous = view.status().unwrap();
        assert!(previous.ready && !previous.verified);
        change(&mut db, "UPDATE assets SET revision=zeroblob(16000)");
        assert_eq!(db.flush(&mut lib, 2).await.unwrap().accepted, 2);
        assert!(!view.follow(&reader, 49152).await.unwrap().complete);
        let partial = view.status().unwrap();
        assert!(partial.ready && !partial.verified);
        assert_eq!(partial.cut, previous.cut);
        assert_eq!(
            scalar(
                &view,
                "SELECT count(*) FROM album_assets WHERE caption='New'"
            ),
            V::Integer(1)
        );
        assert!(view.follow(&reader, 1_048_576).await.unwrap().complete);
        lib.checkpoint().await.unwrap();
        consume(&mut view, &reader).await;
        assert!(view.status().unwrap().verified);
    });
}

async fn contributor_renewal_with_interruption(uncertain_dispatch: bool, concurrent_edit: bool) {
    let env = TestEnv::start(options()).await;
    let owner = device(&env, "owner").await;
    let guest = device(&env, "contributor").await;
    let cousin = device(&env, "cousin").await;
    env.advance(Duration::from_secs(31 * 86400));
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("draft.sqlite");
    let conn = Connection::open(&file).unwrap();
    conn.execute_batch(SCHEMA).unwrap();
    let (mut lib, mut db, mut reader, mut view, _) =
        albums_with_db(&owner, &guest, [Role::Writer; 2], conn).await;
    change(
        &mut db,
        "DELETE FROM album_assets WHERE album_id=x'02' AND asset_id=x'10'",
    );
    assert_eq!(db.flush(&mut lib, 2).await.unwrap().accepted, 1);
    consume(&mut view, &reader).await;
    change(
        &mut view,
        &format!("UPDATE album_assets SET caption='Keep this' WHERE {FAMILY} AND {MORNING}"),
    );
    if uncertain_dispatch {
        interrupt_before(&guest, "/v1/references/commit");
        assert!(view.flush(&mut reader, 1).await.is_err());
    }
    let pending = view.drafts(0, 1).unwrap().pop().unwrap();
    assert_eq!(pending.operation.is_some(), uncertain_dispatch);
    // Upgrade a version-one projection with an unsent draft or an
    // unconfirmed operation. Neither the base nor its dispatch may change.
    drop(view);
    let conn = Connection::open(&file).unwrap();
    conn.execute_batch("ALTER TABLE __fsync_ref_queue DROP COLUMN renewed")
        .unwrap();
    view = Binding::resume(conn, &reader).unwrap();
    view.replay(&reader).await.unwrap();
    assert!(view.drafts(0, 1).unwrap().first() == Some(&pending));
    if concurrent_edit {
        // The owner edits the same caption before the audience changes.
        // The contributor has only seen the much earlier base.
        change(
            &mut db,
            "UPDATE album_assets SET caption='From owner' WHERE album_id=x'01' AND asset_id=x'10'",
        );
        assert_eq!(db.flush(&mut lib, 1).await.unwrap().accepted, 1);
    }
    let family = owner.sync.space("Family").await.unwrap();
    invite_and_join(&owner, &family, "/", &cousin, Role::Reader, "/probe").await;
    guest.flush().await;
    let keys = encrypted(&lib);
    if !uncertain_dispatch {
        let check_visibility = |v: &Binding| {
            assert_eq!(v.status().unwrap().preparing > 0, keys);
            assert_eq!(scalar(v, ALBUM_ROWS), V::Integer(if keys { 2 } else { 3 }));
            assert_eq!(
                scalar(v, &format!("{ALBUM_ROWS} WHERE {MORNING}")),
                V::Integer(if keys { 0 } else { 1 })
            );
        };
        consume(&mut view, &reader).await;
        check_visibility(&view);
        change(
            &mut view,
            "UPDATE album_assets SET caption='Unrelated' WHERE album_id IN (SELECT id FROM albums WHERE name='Vacation')",
        );
        if keys {
            // The blocked caption must not stall the unrelated album.
            let waiting = view.flush(&mut reader, 1).await.unwrap();
            assert_eq!(
                (waiting.accepted, waiting.conflicts, waiting.pending),
                (1, 0, 1)
            );
        } else {
            // Both drafts can be sent immediately. Restart before sending either.
            assert_eq!(view.status().unwrap().pending, 2);
        }
        assert!(view.drafts(0, 1).unwrap().first() == Some(&pending));
        drop(view);
        view = Binding::resume(Connection::open(&file).unwrap(), &reader).unwrap();
        view.replay(&reader).await.unwrap();
        check_visibility(&view);
    }
    let unrelated_pending = !uncertain_dispatch && !keys;
    lib.provision(family.id(), 32).await.unwrap();
    consume(&mut view, &reader).await;
    if concurrent_edit {
        let status = view.flush(&mut reader, 2).await.unwrap();
        assert_eq!(
            (status.accepted, status.pending, status.conflicts),
            (usize::from(unrelated_pending), 1, 1)
        );
        let held = view.drafts(0, 1).unwrap().pop().unwrap();
        assert_eq!(
            held.conflict,
            Some(fsync_sqlite::references::Conflict::Changed)
        );
        assert_eq!(held.caption.as_deref(), Some("Keep this"));
        db.refresh(&mut lib).await.unwrap();
        if !uncertain_dispatch {
            assert_eq!(
                scalar(&db, "SELECT caption FROM album_assets WHERE album_id=x'02'"),
                V::Text("Unrelated".into())
            );
        }
        assert_eq!(
            scalar(
                &db,
                "SELECT caption FROM album_assets WHERE album_id=x'01' AND asset_id=x'10'"
            ),
            V::Text("From owner".into())
        );
        return;
    }
    if uncertain_dispatch {
        // A lost response is not proof of rejection. Editing the position
        // must carry the tentative caption forward to the next draft.
        let title = format!("SELECT caption FROM album_assets WHERE {FAMILY} AND {MORNING}");
        assert_eq!(scalar(&view, &title), V::Text("Keep this".into()));
        change(
            &mut view,
            &format!("UPDATE album_assets SET position=9 WHERE {FAMILY} AND {MORNING}"),
        );
        assert_eq!(view.status().unwrap().pending, 2);
        assert!(view.drafts(0, 1).unwrap().first() == Some(&pending));
    }
    drop(view);
    let mut view = Binding::resume(Connection::open(file).unwrap(), &reader).unwrap();
    view.replay(&reader).await.unwrap();
    let status = view.flush(&mut reader, 2).await.unwrap();
    assert_eq!(
        (status.accepted, status.conflicts, status.pending),
        (
            1 + usize::from(uncertain_dispatch || unrelated_pending),
            0,
            0
        )
    );
    db.refresh(&mut lib).await.unwrap();
    if uncertain_dispatch {
        assert_eq!(
            scalar(
                &db,
                "SELECT position FROM album_assets WHERE album_id=x'01' AND asset_id=x'10'"
            ),
            V::Integer(9)
        );
    } else {
        assert_eq!(
            scalar(&db, "SELECT caption FROM album_assets WHERE album_id=x'02'"),
            V::Text("Unrelated".into())
        );
    }
    assert_eq!(
        scalar(
            &db,
            "SELECT caption FROM album_assets WHERE album_id=x'01' AND asset_id=x'10'"
        ),
        V::Text("Keep this".into())
    );
}

#[test]
fn a_withheld_link_preserves_the_base_for_contributor_renewal() {
    run_local(contributor_renewal_with_interruption(false, false))
}

#[test]
fn a_withheld_link_still_conflicts_on_a_genuine_edit() {
    run_local(contributor_renewal_with_interruption(false, true))
}

#[test]
fn a_dispatched_caption_still_conflicts_on_a_genuine_edit() {
    run_local(contributor_renewal_with_interruption(true, true))
}

#[test]
fn a_rejected_dispatch_uses_the_renewal_only_after_a_definite_answer() {
    run_local(contributor_renewal_with_interruption(true, false))
}

#[test]
fn an_offline_reader_keeps_a_same_policy_replacement_from_a_sibling() {
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let guest = device(&env, "guest").await;
        env.advance(Duration::from_secs(31 * 86400));
        let (_, _, reader, _) = albums(&owner, &guest, [Role::Reader; 2]).await;
        let mut original = reader.subscribe(None, []).await.unwrap();
        let big = 1_048_576;
        reader.follow(&mut original, big).await.unwrap();
        env.advance(Duration::from_secs(86_401));
        cancel_replacement(&guest, true, reader.follow(&mut original, big)).await;
        let mut first = reader.subscribe(None, []).await.unwrap();
        let mut second = reader.subscribe(None, []).await.unwrap();
        assert!(first.needs_snapshot() && second.needs_snapshot());
        assert!(reader.follow(&mut first, big).await.unwrap().complete);
        guest.net.set_offline(true);
        assert!(reader.follow(&mut second, big).await.is_err());
        let reopened = reader.subscribe(None, []).await.unwrap();
        for sibling in [&first, &second, &reopened] {
            assert!(sibling.progress().complete);
            assert_eq!(sibling.catalog().unwrap().objects.len(), 2);
        }
    });
}

#[test]
fn hidden_control_changes_cannot_keep_a_revoked_journal_alive() {
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let guest = device(&env, "guest").await;
        env.advance(Duration::from_secs(31 * 86400));
        let (mut lib, db, reader, _) = albums(&owner, &guest, [Role::Reader; 2]).await;
        let hidden = owner.sync.space("Private").await.unwrap();
        owner.flush().await;
        let big = 1_048_576;
        let mut first = reader.subscribe(None, []).await.unwrap();
        reader.follow(&mut first, big).await.unwrap();
        let mut second = reader.subscribe(None, []).await.unwrap();
        lib.collection(hidden.id(), b"Private").await.unwrap();
        let page = reader.follow(&mut second, big).await.unwrap();
        assert!(page.complete && page.cut > first.progress().cut);
        assert_eq!(second.catalog().unwrap().collections.len(), 2);
        assert_eq!(first.catalog().unwrap().objects.len(), 2);
        lib.trash(&db.object(&[0x10]).unwrap()).await.unwrap();
        assert!(reader.follow(&mut first, big).await.unwrap().complete);
        assert!(second.catalog().is_none());
        guest.net.set_offline(true);
        let reopened = reader.subscribe(None, []).await.unwrap();
        assert_eq!(reopened.catalog().unwrap().objects.len(), 1);
    });
}

async fn contributor_caption_after_lost_reply(renew: bool) {
    let env = TestEnv::start(options()).await;
    let owner = device(&env, "owner").await;
    let guest = device(&env, "guest").await;
    let cousin = device(&env, "cousin").await;
    env.advance(Duration::from_secs(31 * 86400));
    let (mut lib, mut db, mut reader, mut view) = albums(&owner, &guest, [Role::Writer; 2]).await;
    change(
        &mut view,
        &format!("UPDATE album_assets SET caption='First' WHERE {FAMILY} AND {MORNING}"),
    );
    let lost = guest
        .net
        .on_http(Matcher::any("/v1/references/commit"), |_, _| Action::Drop);
    assert!(view.flush(&mut reader, 1).await.is_err());
    guest.net.remove(lost);
    let sent = view.drafts(0, 1).unwrap().pop().unwrap();
    assert!(sent.operation.is_some());
    change(
        &mut view,
        &format!("UPDATE album_assets SET caption='Second' WHERE {FAMILY} AND {MORNING}"),
    );
    db.refresh(&mut lib).await.unwrap();
    let remote = "SELECT caption FROM album_assets WHERE album_id=x'01' AND asset_id=x'10'";
    assert_eq!(scalar(&db, remote), V::Text("First".into()));
    if renew {
        let family = owner.sync.space("Family").await.unwrap();
        invite_and_join(&owner, &family, "/", &cousin, Role::Reader, "/probe").await;
        lib.provision(family.id(), 32).await.unwrap();
        guest.flush().await;
    }
    consume(&mut view, &reader).await;
    assert!(view.drafts(0, 1).unwrap().first() == Some(&sent));
    assert_eq!(
        scalar(
            &view,
            &format!("SELECT caption FROM album_assets WHERE {FAMILY} AND {MORNING}")
        ),
        V::Text("Second".into())
    );
    // A position-only edit captures the visible caption too. Replacing
    // the pending overlay with the first response would lose "Second".
    change(
        &mut view,
        &format!("UPDATE album_assets SET position=77 WHERE {FAMILY} AND {MORNING}"),
    );
    // Adjacent unsent edits with the same base coalesce.
    let expected = view.status().unwrap().pending;
    let result = view.flush(&mut reader, 3).await.unwrap();
    assert_eq!(
        (result.accepted, result.pending, result.conflicts),
        (expected, 0, 0)
    );
    db.refresh(&mut lib).await.unwrap();
    assert_eq!(scalar(&db, remote), V::Text("Second".into()));
    assert_eq!(
        scalar(
            &db,
            "SELECT position FROM album_assets WHERE album_id=x'01' AND asset_id=x'10'"
        ),
        V::Integer(77)
    );
}

#[test]
fn acknowledged_by_renewal_keeps_the_next_local_caption_edit() {
    run_local(contributor_caption_after_lost_reply(true));
}

#[test]
fn acknowledged_by_follow_keeps_the_next_local_caption_edit() {
    run_local(contributor_caption_after_lost_reply(false));
}

#[test]
fn blocked_captions_share_one_feed_check_per_flush() {
    use std::{cell::Cell, rc::Rc};
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let guest = device(&env, "guest").await;
        let cousin = device(&env, "cousin").await;
        env.advance(Duration::from_secs(31 * 86400));
        let (mut lib, mut db, mut reader, mut view) =
            albums(&owner, &guest, [Role::Writer; 2]).await;
        // Give each of the two Family photos a single path so that
        // both need current keys. Vacation remains independently usable.
        change(
            &mut db,
            "DELETE FROM album_assets WHERE album_id=x'02';
            INSERT INTO assets VALUES(x'30','Other',x'03');
            INSERT INTO album_assets VALUES(x'02',x'30',3,'Trip');",
        );
        assert_eq!(db.flush(&mut lib, 8).await.unwrap().accepted, 4);
        consume(&mut view, &reader).await;
        change(
            &mut view,
            &format!("UPDATE album_assets SET caption='Edit' WHERE {FAMILY}"),
        );
        change(
            &mut view,
            &format!("UPDATE album_assets SET caption='Other' WHERE NOT ({FAMILY})"),
        );
        let family = owner.sync.space("Family").await.unwrap();
        invite_and_join(&owner, &family, "/", &cousin, Role::Reader, "/probe").await;
        guest.flush().await;
        consume(&mut view, &reader).await;
        let keys = encrypted(&lib);
        if keys {
            assert!(view.status().unwrap().preparing >= 2);
        } else {
            assert_eq!(view.status().unwrap().preparing, 0);
        }
        let calls = Rc::new(Cell::new(0u32));
        let count = calls.clone();
        let rule = guest
            .net
            .on_http(Matcher::any("/v1/references/follow"), move |_, _| {
                count.set(count.get() + 1);
                Action::Keep
            });
        let waiting = view.flush(&mut reader, 1).await.unwrap();
        assert_eq!(
            (waiting.accepted, waiting.conflicts, waiting.pending),
            (1, 0, 2)
        );
        assert_eq!(calls.replace(0), 1);
        let waiting = view.flush(&mut reader, 1).await.unwrap();
        assert_eq!(
            (waiting.accepted, waiting.conflicts, waiting.pending),
            if keys { (0, 0, 2) } else { (1, 0, 1) }
        );
        assert_eq!(calls.get(), 1);
        guest.net.remove(rule);
        lib.provision(family.id(), 32).await.unwrap();
        for _ in 0..waiting.pending {
            assert_eq!(view.flush(&mut reader, 1).await.unwrap().accepted, 1);
        }
        assert_eq!(view.status().unwrap().pending, 0);
        db.refresh(&mut lib).await.unwrap();
        assert_eq!(
            scalar(
                &db,
                "SELECT count(*) FROM album_assets WHERE caption='Edit'"
            ),
            V::Integer(2)
        );
        assert_eq!(
            scalar(
                &db,
                "SELECT count(*) FROM album_assets WHERE caption='Other'"
            ),
            V::Integer(1)
        );
    });
}

#[test]
fn an_explicit_owner_retry_recovers_after_two_racing_key_renewals() {
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let guest = device(&env, "guest").await;
        let cousin = device(&env, "cousin").await;
        let sibling = device(&env, "sibling").await;
        env.advance(Duration::from_secs(31 * 86400));
        let (mut lib, mut db, reader, mut view) = albums(&owner, &guest, [Role::Reader; 2]).await;
        let family = owner.sync.space("Family").await.unwrap();
        let mut other = owner.sync.reference_library(lib.scope()).unwrap();
        change(
            &mut db,
            "UPDATE album_assets SET caption='Saved after retry' WHERE album_id=x'01' AND asset_id=x'10'",
        );
        let route = Matcher::any("/v1/references/commit");
        let mut gate = owner.net.hold(route.clone());
        let (attempt, ()) = tokio::join!(db.flush(&mut lib, 1), async {
            for (i, member) in [&cousin, &sibling].into_iter().enumerate() {
                gate.arrived().await;
                invite_and_join(&owner, &family, "/", member, Role::Reader, "/probe").await;
                other.refresh().await.unwrap();
                other.provision(family.id(), 32).await.unwrap();
                if i == 0 {
                    let next = owner.net.hold(route.clone());
                    gate.release();
                    gate = next;
                } else {
                    gate.release();
                }
            }
        });
        let failed = attempt.unwrap();
        assert_eq!(
            (failed.accepted, failed.pending, failed.conflicts),
            (0, 1, 1)
        );
        let blocked = db.drafts(0, 1).unwrap().pop().unwrap();
        assert!(matches!(
            blocked.conflict,
            Some(
                fsync_sqlite::references::Conflict::Policy
                    | fsync_sqlite::references::Conflict::Changed
            )
        ));
        db.retry(&blocked).unwrap();
        assert_eq!(db.flush(&mut lib, 1).await.unwrap().accepted, 1);
        guest.flush().await;
        consume(&mut view, &reader).await;
        assert_eq!(
            scalar(
                &view,
                &format!("SELECT caption FROM album_assets WHERE {FAMILY} AND {MORNING}")
            ),
            V::Text("Saved after retry".into())
        );
    });
}

#[test]
fn a_malformed_caption_affects_only_its_own_link() {
    use fsync_proto::{Bytes, references::Action as Shared};
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let guest = device(&env, "contributor").await;
        let cousin = device(&env, "cousin").await;
        env.advance(Duration::from_secs(31 * 86400));
        let (mut lib, mut db, mut reader, mut view, policy) =
            albums_with_db(&owner, &guest, [Role::Reader, Role::Writer], blank()).await;
        let key = lib
            .association(
                policy,
                &db.collection(&[2]).unwrap(),
                &db.object(&[16]).unwrap(),
            )
            .unwrap()
            .clone();
        let vacation = owner.sync.space("Vacation").await.unwrap();
        let captions = "SELECT count(*) FROM album_assets WHERE caption IS NOT NULL";
        let garbled = vec![0xa5; 40];
        // Text sealed by the object API, no body, then bytes nobody can open.
        for (raw, repair_as_owner) in [
            (Some(vec![]), false),
            (None, false),
            (None, true),
            (Some(garbled), false),
        ] {
            let other_format = raw.is_none();
            let empty = raw.as_ref().is_some_and(Vec::is_empty);
            let opaque = encrypted(&lib) && raw.as_ref().is_some_and(|b| !b.is_empty());
            let mut sub = reader.subscribe(None, []).await.unwrap();
            follow(&reader, &mut sub, 1_048_576).await;
            let mut edit = sub
                .prepare_annotation(&reader, key.id, b"Just text", vec![])
                .unwrap();
            if let Some(raw) = raw {
                edit = reader
                    .resign(edit, |s| {
                        let Shared::Annotate(a) = &mut s.action else {
                            panic!()
                        };
                        a.attributes.body = Bytes(raw);
                    })
                    .unwrap();
            }
            reader.submit(edit).await.unwrap();
            follow(&reader, &mut sub, 1_048_576).await;
            let link = sub.catalog().unwrap().links.get(&key.id).unwrap();
            assert_eq!(
                (link.malformed, link.attributes.is_none()),
                (opaque, opaque)
            );
            consume(&mut view, &reader).await;
            assert_eq!(scalar(&view, ALBUM_ROWS), V::Integer(4));
            assert_eq!(scalar(&view, captions), V::Integer(3));
            assert_eq!(view.invalid_links(&reader).unwrap().len(), 1);
            db.refresh(&mut lib).await.unwrap();
            assert_eq!(scalar(&db, captions), V::Integer(3));
            assert_eq!(db.invalid_links(&lib).unwrap(), [(vec![2], vec![16])]);
            assert_eq!(lib.malformed_link(&key).unwrap(), opaque);
            if empty {
                change(
                    &mut view,
                    "UPDATE album_assets SET position=6 WHERE caption IS NULL",
                );
                let report = view.flush(&mut reader, 1).await.unwrap();
                assert_eq!((report.accepted, report.conflicts), (1, 0));
                db.refresh(&mut lib).await.unwrap();
                assert_eq!(
                    scalar(
                        &db,
                        "SELECT position FROM album_assets WHERE caption IS NULL"
                    ),
                    V::Integer(6)
                );
            }
            if other_format {
                // A position-only edit must preserve an SDK caption which
                // has no SQLite representation, from either side.
                for (binding, handle) in [(&mut view, &mut reader), (&mut db, &mut lib)] {
                    change(
                        binding,
                        "UPDATE album_assets SET position=7 WHERE caption IS NULL",
                    );
                    let report = binding.flush(handle, 1).await.unwrap();
                    assert_eq!((report.accepted, report.conflicts), (0, 1));
                    let draft = binding.drafts(0, 1).unwrap().pop().unwrap();
                    assert_eq!(
                        draft.conflict,
                        Some(fsync_sqlite::references::Conflict::Changed)
                    );
                    assert_eq!(draft.position, Some(7));
                    assert!(draft.operation.is_none());
                    binding.discard_drafts(handle, &[draft]).await.unwrap();
                }
                db.refresh(&mut lib).await.unwrap();
                assert_eq!(
                    lib.link_attributes(&key).unwrap(),
                    Some(b"Just text".to_vec())
                );
                // Supplying a replacement caption also resolves the blocked
                // move. Neither side needs to discard its other drafts.
                let (binding, handle) = if repair_as_owner {
                    (&mut db, &mut lib)
                } else {
                    (&mut view, &mut reader)
                };
                change(
                    binding,
                    "UPDATE album_assets SET position=8 WHERE caption IS NULL",
                );
                assert_eq!(binding.flush(handle, 1).await.unwrap().conflicts, 1);
                // Another move can be queued behind the blocked draft. Test
                // both transaction boundaries and the two SQL statements
                // issued together by apps that save position and caption.
                let again = "UPDATE album_assets SET position=9 WHERE caption IS NULL";
                let caption = "UPDATE album_assets SET caption='Repaired' WHERE caption IS NULL";
                if repair_as_owner {
                    change(binding, &format!("{again}; {caption}"));
                } else {
                    change(binding, again);
                    change(binding, caption);
                }
                let report = binding.flush(handle, 1).await.unwrap();
                assert_eq!(
                    (report.accepted, report.conflicts, report.pending),
                    (1, 0, 0)
                );
                db.refresh(&mut lib).await.unwrap();
                consume(&mut view, &reader).await;
                for binding in [&db, &view] {
                    assert_eq!(
                        scalar(
                            binding,
                            "SELECT position FROM album_assets WHERE caption='Repaired'"
                        ),
                        V::Integer(9)
                    );
                }
            }
            // The signed head stays in the coverage of the whole library.
            lib.checkpoint().await.unwrap();
            consume(&mut view, &reader).await;
            assert!(view.status().unwrap().verified);
            if opaque {
                // It cannot hold back a new member of either album.
                let joined =
                    invite_and_join(&owner, &vacation, "/", &cousin, Role::Reader, "/probe").await;
                while lib.provision(joined, 32).await.unwrap().more {}
                lib.checkpoint().await.unwrap();
                let late = cousin.sync.reference_library(lib.scope()).unwrap();
                let mut sub = late.subscribe(None, [joined]).await.unwrap();
                follow(&late, &mut sub, 1_048_576).await;
                assert!(sub.progress().verified);
                let links = &sub.catalog().unwrap().links;
                assert_eq!(links.len(), 2);
                for (id, link) in links {
                    assert_eq!(link.malformed, *id == key.id);
                    assert_eq!(link.attributes.is_none(), *id == key.id);
                }
                db.refresh(&mut lib).await.unwrap();
            }
            change(
                &mut db,
                "UPDATE album_assets SET caption='Fixed' WHERE album_id=x'02' AND asset_id=x'10'",
            );
            assert_eq!(db.flush(&mut lib, 1).await.unwrap().accepted, 1);
            consume(&mut view, &reader).await;
            assert_eq!(scalar(&view, captions), V::Integer(4));
            assert!(view.invalid_links(&reader).unwrap().is_empty());
        }
    })
}

#[test]
fn a_deleted_new_audience_does_not_hold_up_other_drafts() {
    use fsync_sqlite::references::Conflict;
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let guest = device(&env, "reader").await;
        env.advance(Duration::from_secs(31 * 86400));
        let (mut lib, mut db, _, _) = albums(&owner, &guest, [Role::Reader; 2]).await;
        let ended = space(&owner, "Trip", &[]).await;
        change(&mut db, "INSERT INTO albums VALUES(x'03','Trip')");
        db.bind_audience(&[3], ended).unwrap();
        interrupt_before(&owner, "/v1/references/commit");
        assert!(db.flush(&mut lib, 1).await.is_err());
        assert!(db.drafts(0, 1).unwrap()[0].operation.is_some());
        let second = env
            .second_device(
                &owner,
                "Other",
                DeviceOpts::default(),
                fsync_client::KeyChoice::Primary,
            )
            .await;
        let trip = second.sync.space("Trip").await.unwrap();
        assert_eq!(trip.id(), ended);
        trip.delete().await.unwrap();
        change(
            &mut db,
            "INSERT INTO assets VALUES(x'30','Later',x'01');
             INSERT INTO album_assets VALUES(x'03',x'30',1,'Held')",
        );
        let result = db.flush(&mut lib, 4).await.unwrap();
        assert_eq!(
            (result.accepted, result.pending, result.conflicts),
            (1, 2, 1)
        );
        let draft = db.drafts(0, 1).unwrap().pop().unwrap();
        assert_eq!(draft.conflict, Some(Conflict::Audience));
        assert!(draft.audience.is_none() && draft.operation.is_none());
        // The same choice is refused before anything is sent, also when it
        // is the first of a group.
        let live = space(&owner, "Next trip", &[]).await;
        change(
            &mut db,
            "INSERT INTO albums VALUES(x'04','Another'),(x'05','Third')",
        );
        for (album, space) in [(3, ended), (4, ended), (5, live)] {
            db.bind_audience(&[album], space).unwrap();
        }
        let result = db.flush(&mut lib, 8).await.unwrap();
        assert_eq!(
            (result.accepted, result.pending, result.conflicts),
            (1, 3, 2)
        );
        db.bind_audience(&[3], live).unwrap();
        db.bind_audience(&[4], live).unwrap();
        let result = db.flush(&mut lib, 8).await.unwrap();
        assert_eq!((result.accepted, result.pending), (3, 0));
    })
}

#[test]
fn an_idle_feed_restores_coverage_after_discarding_a_draft() {
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let guest = device(&env, "contributor").await;
        env.advance(Duration::from_secs(31 * 86400));
        let (_, _, mut reader, mut view) = albums(&owner, &guest, [Role::Writer; 2]).await;
        assert!(view.status().unwrap().verified);
        for caption in ["Dropped", "Kept"] {
            change(
                &mut view,
                &format!("UPDATE album_assets SET caption='{caption}' WHERE {FAMILY}"),
            );
        }
        let drafts = view.drafts(0, 8).unwrap();
        view.discard_drafts(&mut reader, &drafts[..1])
            .await
            .unwrap();
        assert!(view.follow(&reader, 32768).await.unwrap().idle);
        // The remaining draft still differs from the signed view.
        assert!(!view.status().unwrap().verified);
        view.discard_drafts(&mut reader, &drafts[1..])
            .await
            .unwrap();
        assert!(!view.status().unwrap().verified);
        assert!(view.follow(&reader, 32768).await.unwrap().idle);
        let status = view.status().unwrap();
        assert!(status.ready && status.verified);
        assert_eq!(
            scalar(&view, &format!("{ALBUM_ROWS} WHERE caption='Original'")),
            V::Integer(4)
        );
    })
}

#[test]
fn changes_for_other_audiences_and_long_sessions_keep_a_reader_in_place() {
    use std::sync::{Arc, Mutex};
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let guest = device(&env, "reader").await;
        env.advance(Duration::from_secs(31 * 86400));
        let writes = Arc::new(Mutex::new(Vec::new()));
        let mut conn = Connection::open_in_memory().unwrap();
        let log = writes.clone();
        conn.update_hook(Some(move |_, _: &str, table: &str, _| {
            if matches!(table, "assets" | "albums" | "album_assets") {
                log.lock().unwrap().push(table.to_owned());
            }
        }))
        .unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        let (mut lib, mut db, reader, mut view, policy) =
            albums_with_db(&owner, &guest, [Role::Reader; 2], conn).await;
        let hidden = space(&owner, "Private", &[]).await;
        let take = || std::mem::take(&mut *writes.lock().unwrap());
        assert_eq!(take().len(), 8);
        // Any replacement of the view would write every row again.
        macro_rules! unaffected {
            () => {
                consume(&mut view, &reader).await;
                assert_eq!(take(), Vec::<String>::new());
            };
        }
        let album = lib.collection(hidden, b"Private").await.unwrap();
        unaffected!();
        let unshared = lib.create(b"Never shared").await.unwrap();
        lib.trash(&unshared).await.unwrap();
        unaffected!();
        let photo = lib.create(b"Shared elsewhere").await.unwrap();
        lib.link(policy, &album, &photo, b"", vec![]).await.unwrap();
        lib.grant(&photo, hidden).await.unwrap();
        lib.trash(&photo).await.unwrap();
        unaffected!();
        lib.restore(&photo).await.unwrap();
        lib.declare(Sharing::IndexOnly, vec![]).await.unwrap();
        unaffected!();
        // Stay connected for more than the lifetime of one cursor.
        for _ in 0..4 {
            env.advance(Duration::from_secs(13 * 3600));
            unaffected!();
        }
        lib.purge(&unshared).await.unwrap();
        unaffected!();
        // The view stays readable through a long delta even though its
        // window also contains a control change for somebody else.
        change(&mut db, "UPDATE assets SET revision=zeroblob(16000)");
        assert_eq!(db.flush(&mut lib, 2).await.unwrap().accepted, 2);
        lib.collection(hidden, b"Another").await.unwrap();
        assert!(!view.follow(&reader, 49152).await.unwrap().complete);
        assert!(view.status().unwrap().ready);
        assert!(take().is_empty());
        while !view.follow(&reader, 1_048_576).await.unwrap().complete {}
        assert_eq!(take(), ["assets", "assets"]);
        // Deleting something this reader can see still takes effect.
        change(&mut db, "DELETE FROM assets WHERE id=x'10'");
        assert_eq!(db.flush(&mut lib, 1).await.unwrap().accepted, 1);
        while !view.follow(&reader, 1_048_576).await.unwrap().complete {}
        assert_eq!(scalar(&view, "SELECT count(*) FROM assets"), V::Integer(1));
    })
}
