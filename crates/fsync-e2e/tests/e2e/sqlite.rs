//! Application databases on independently keyed devices with a real Sync server.
mod failures;
mod triggers;

use std::time::Duration;

use crate::sharing::invite_and_join;
use crate::util::{capture, data, put};
use fsync_client::{Delivery, KeyChoice, Role, Space};
use fsync_e2e::{DeviceOpts, Matcher, TestDevice, TestEnv, calls, eventually, run_local};
use fsync_sqlite::{Conflict, Database, Error, Merge, Schema, Value, params};

/// Accepting returns before the owner's background task has appended the
/// member. A current-only member has no private row to use as a read probe.
async fn join_current(owner: &TestDevice, guest: &TestDevice, space: &Space, role: Role) -> Space {
    let invite = space
        .share(
            "/",
            crate::sharing::opts(&guest.person.email, role, false, Delivery::SelfDelivered),
        )
        .await
        .unwrap();
    let id = guest.sync.accept_invite(&invite.link, None).await.unwrap();
    assert_eq!(id, space.id());
    let shared = eventually(&[owner, guest], "current-only membership", || async {
        match guest.sync.space_by_id(id).await {
            Ok(space) => Some(space),
            Err(fsync_client::Error::NotFound) => None,
            Err(e) => panic!("opening current-only space failed: {e:?}"),
        }
    })
    .await;
    owner.flush().await;
    guest.flush().await;
    shared
}

fn schema() -> Schema {
    Schema::new("CREATE TABLE releases_private(
        uid TEXT PRIMARY KEY,title TEXT NOT NULL,stars INTEGER NOT NULL,genres TEXT NOT NULL,
        notes TEXT NOT NULL,owner TEXT,format TEXT,cover BLOB) STRICT;
        CREATE TABLE tracks(release TEXT REFERENCES releases_private(uid) ON DELETE CASCADE,
        position INTEGER,title TEXT NOT NULL, PRIMARY KEY(release,position)) WITHOUT ROWID;
        CREATE VIEW playlist AS SELECT r.title,t.position,t.title AS track FROM releases_private r JOIN tracks t ON t.release=r.uid;")
      .column("releases_private","stars",Merge::Counter)
      .column("releases_private","genres",Merge::Set)
      .column("releases_private","notes",Merge::Text)
}
fn text(s: &str) -> Value {
    Value::Text(s.into())
}
fn all(db: &Database) -> Vec<Vec<Value>> {
    db.query("SELECT * FROM releases_private ORDER BY uid", [])
        .unwrap()
        .rows
}

#[test]
fn sql_crdts_merge_on_reconnect_restart_and_bootstrap_without_server_plaintext() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let d = env
            .account(
                &env.person("appsql@example.org"),
                "Desk",
                DeviceOpts::http_only(),
            )
            .await;
        let s = d.sync.space("library").await.unwrap();
        let sid = s.id();
        d.flush().await;
        let packets = capture(&d.net, Matcher::append());
        let pages = capture(&d.net, Matcher::call(calls::CHUNKS_PUT));
        let name = "unpublished audio catalogue";
        let mut a = Database::open(&s, name, schema()).await.unwrap();
        let cover = data("album photo", 84_011);
        let empty = s.log().read(0, 16).await.unwrap().through;
        a.transaction(|tx| {
            tx.execute(
                "INSERT INTO releases_private VALUES(?,?,?,?,?,?,?,?)",
                params![
                    "a",
                    "Private title",
                    7,
                    "[\"jazz\"]",
                    "A new record",
                    Value::Null,
                    "CD",
                    cover.as_slice()
                ],
            )?;
            for (i, title) in ["First", "Final"].iter().enumerate() {
                tx.execute(
                    "INSERT INTO tracks VALUES(?,?,?)",
                    params!["a", i as i64, title],
                )?;
            }
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(a.status().rows, 3);
        assert_eq!(a.status().transactions, 1);
        assert_eq!(a.query("SELECT * FROM playlist", []).unwrap().rows.len(), 2);
        d.flush().await;
        assert_eq!(a.refresh().await.unwrap().pending, 0);
        assert_eq!(
            s.log().read(empty, 16).await.unwrap().through,
            empty + 1,
            "one SQL transaction is one signed batch"
        );
        assert_eq!(packets.borrow().len(), 1);
        let e = env
            .second_device(&d, "Laptop", DeviceOpts::http_only(), KeyChoice::Primary)
            .await;
        let remote = e.sync.space_by_id(sid).await.unwrap();
        e.flush().await;
        let mut b = Database::open(&remote, name, schema()).await.unwrap();
        assert_eq!(all(&a), all(&b));
        assert!(matches!(
            Database::open(
                &remote,
                name,
                Schema::new("CREATE TABLE other(id INTEGER PRIMARY KEY)")
            )
            .await,
            Err(Error::SchemaMismatch)
        ));
        d.net.set_offline(true);
        e.net.set_offline(true);
        let requests = e.net.count(calls::SPACE_GET);
        assert_eq!(remote.verified_info().unwrap().role, Role::Owner);
        assert_eq!(remote.info().await.unwrap().role, Role::Owner);
        assert_eq!(e.net.count(calls::SPACE_GET), requests);
        a.execute(r#"UPDATE releases_private SET title=?,stars=stars+2,genres='["jazz","folk"]',notes='🎵 A new record',owner='Desk'"#,["Unreleased mix"]).await.unwrap();
        b.execute(r#"UPDATE releases_private SET title=?,stars=stars+4,genres='["soul"]',notes='A new record in stereo',format='Vinyl'"#,["Laptop mix"]).await.unwrap();
        assert_eq!(a.status().pending, 1);
        assert_eq!(b.status().pending, 1);
        drop((a, s));
        let d = d.restart(&env).await;
        let s = d.sync.space_by_id(sid).await.unwrap();
        let mut a = Database::open(&s, name, schema()).await.unwrap();
        assert_eq!(all(&a)[0][1], text("Unreleased mix"));
        assert_eq!(a.status().pending, 1);
        e.net.set_offline(false);
        e.flush().await;
        d.net.set_offline(false);
        d.flush().await;
        e.flush().await;
        a.refresh().await.unwrap();
        b.refresh().await.unwrap();
        assert_eq!(all(&a), all(&b));
        let row = &all(&a)[0];
        assert_eq!(row[2], Value::Integer(13));
        assert_eq!(row[3], text(r#"["folk","soul"]"#));
        assert_eq!(row[4], text("🎵 A new record in stereo"));
        assert_eq!(row[5], text("Desk"));
        assert_eq!(row[6], text("Vinyl"));
        assert_eq!(row[7], Value::Blob(cover.clone()));
        assert_eq!(a.conflicts(), b.conflicts());
        let [
            Conflict::Cell {
                row,
                column,
                alternatives,
            },
        ] = a.conflicts()
        else {
            panic!("unreported concurrent register edit")
        };
        assert_eq!(alternatives.len(), 2);
        assert_eq!(column, "title");
        let key = row.clone();
        a.resolve(&key, "title", text("Final mix")).await.unwrap();
        assert!(a.conflicts().is_empty());
        d.flush().await;
        e.flush().await;
        b.refresh().await.unwrap();
        assert_eq!(all(&a), all(&b));
        assert!(b.conflicts().is_empty());
        crate::util::assert_profile(
            &s,
            packets.borrow().iter().chain(pages.borrow().iter()),
            &[
                &cover[..50],
                name.as_bytes(),
                b"Private title",
                b"CREATE TABLE",
                b"releases_private",
            ],
        );
        s.checkpoint_now().await.unwrap();
        env.advance(Duration::from_secs(91 * 86_400));
        env.server.run_maintenance_once().await;
        env.server.run_maintenance_once().await;
        d.flush().await;
        let cold = env
            .second_device(&d, "New phone", DeviceOpts::http_only(), KeyChoice::Primary)
            .await;
        let cold_space = cold.sync.space_by_id(sid).await.unwrap();
        cold.flush().await;
        assert!(cold.net.count(calls::CHECKPOINTS) > 0);
        let mut c = Database::open(&cold_space, name, schema()).await.unwrap();
        assert_eq!(all(&c), all(&a));
        assert_eq!(c.status().transactions, 4);
        c.execute("DELETE FROM releases_private WHERE uid=?", ["a"])
            .await
            .unwrap();
        assert_eq!(c.status().rows, 0);
        cold.flush().await;
        d.flush().await;
        assert_eq!(a.refresh().await.unwrap().rows, 0);
        assert!(a.query("SELECT * FROM tracks", []).unwrap().rows.is_empty());
    });
}

#[test]
fn large_local_sql_transaction_reopens_offline_and_reaches_a_cold_device_as_one_change() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let sender = env
            .account(
                &env.person("library@example.org"),
                "Source",
                DeviceOpts::http_only(),
            )
            .await;
        let space = sender.sync.space("Library").await.unwrap();
        let id = space.id();
        sender.flush().await;
        let schema = Schema::new("CREATE TABLE media (id INTEGER PRIMARY KEY, art BLOB)");
        let mut db = Database::open(&space, "catalogue", schema.clone())
            .await
            .unwrap();
        let before = db.status().through;
        sender.net.set_offline(true);
        let bytes = data("cover art", 5_000_000);
        db.transaction(|tx| {
            for (i, cover) in bytes.chunks(2_500_000).enumerate() {
                tx.execute("INSERT INTO media VALUES(?,?)", params![i as i64, cover])?;
            }
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(db.status().pending, 1);
        let pending = space.pending().await.unwrap();
        assert_eq!(pending.len(), 1);
        assert!(pending[0].pending_bytes >= bytes.len() as u64);
        let check = |db: &Database| {
            let rows = db
                .query("SELECT art FROM media ORDER BY id", [])
                .unwrap()
                .rows;
            assert_eq!(rows.len(), 2);
            for (row, expected) in rows.iter().zip(bytes.chunks(2_500_000)) {
                assert!(matches!(row.as_slice(), [Value::Blob(b)] if b == expected));
            }
        };
        drop((db, space));
        let sender = sender.restart(&env).await;
        let space = sender.sync.space_by_id(id).await.unwrap();
        let db = Database::open(&space, "catalogue", schema.clone())
            .await
            .unwrap();
        check(&db);
        sender.net.set_offline(false);
        sender.flush().await;
        assert_eq!(space.log().read(before, 4).await.unwrap().entries.len(), 1);
        let receiver = env
            .second_device(
                &sender,
                "Destination",
                DeviceOpts::http_only(),
                KeyChoice::Primary,
            )
            .await;
        receiver.flush().await;
        let remote = receiver.sync.space_by_id(id).await.unwrap();
        let db = Database::open(&remote, "catalogue", schema).await.unwrap();
        assert_eq!(db.status().pending, 0);
        assert_eq!(db.status().transactions, 1);
        assert!(remote.blobs().list().await.unwrap().is_empty());
        check(&db);
    });
}

#[test]
fn sql_application_writes_obey_space_roles_and_failed_transactions_roll_back() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let owner = env
            .account(
                &env.person("database-owner@example.org"),
                "One",
                DeviceOpts::default(),
            )
            .await;
        let guest = env
            .account(
                &env.person("database-reader@example.org"),
                "Two",
                DeviceOpts::default(),
            )
            .await;
        env.advance(Duration::from_secs(31 * 86400));
        let space = owner.sync.space("jobs").await.unwrap();
        put(&space, "/intro", b"invitation").await;
        owner.flush().await;
        let schema =
            Schema::new("CREATE TABLE tasks(id TEXT PRIMARY KEY,name TEXT NOT NULL,score REAL)");
        let mut db = Database::open(&space, "work", schema.clone())
            .await
            .unwrap();
        db.batch("INSERT INTO tasks VALUES('desk','Local',3.5); INSERT INTO tasks VALUES('web','Browser',4)").await.unwrap();
        owner.flush().await;
        let sid = invite_and_join(&owner, &space, "/", &guest, Role::Reader, "/intro").await;
        let replica = guest.sync.space_by_id(sid).await.unwrap();
        let mut other = Database::open(&replica, "work", schema).await.unwrap();
        assert_eq!(other.status().rows, 2);
        assert!(other.execute("DELETE FROM tasks", []).await.is_err());
        assert_eq!(other.status().rows, 2);
        assert!(replica.pending().await.unwrap().is_empty());
        let q = "SELECT * FROM tasks ORDER BY id";
        assert!(
            db.batch("DELETE FROM tasks; INSERT INTO tasks VALUES('bad',NULL,0)")
                .await
                .is_err()
        );
        assert_eq!(other.query(q, []).unwrap(), db.query(q, []).unwrap());
        assert!(space.pending().await.unwrap().is_empty());
        assert!(
            db.execute("UPDATE tasks SET name=zeroblob(5000000)", [])
                .await
                .is_err()
        );
        assert_eq!(other.query(q, []).unwrap(), db.query(q, []).unwrap());
        assert!(space.pending().await.unwrap().is_empty());

        // Larger than the original single-batch inline limit. Still one atomic
        // edit and a single logical import on an independent database.
        let n = 2_032_761;
        db.execute("UPDATE tasks SET name=zeroblob(?) WHERE id='desk'", [n])
            .await
            .unwrap();
        owner.flush().await;
        guest.flush().await;
        other.refresh().await.unwrap();
        let len = "SELECT length(name) FROM tasks WHERE id='desk'";
        assert_eq!(other.query(len, []).unwrap().rows[0][0], Value::Integer(n));
        let bytes = db.export_sqlite().unwrap();
        let mut copy = Database::open(&space, "copy", Schema::from_sqlite(&bytes).unwrap())
            .await
            .unwrap();
        assert_eq!(copy.import_sqlite(&bytes).await.unwrap(), 2);
        assert_eq!(copy.status().transactions, 1);
        owner.flush().await;
        assert_eq!(copy.refresh().await.unwrap().pending, 0);
        assert_eq!(copy.query(len, []).unwrap().rows[0][0], Value::Integer(n));
    });
}

#[test]
fn sqlite_schema_discovery_is_opt_in_and_plaintext_export_is_interoperable() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let d = env
            .account(
                &env.person("catalogue@example.org"),
                "Creator",
                DeviceOpts::http_only(),
            )
            .await;
        let s = d.sync.space("local apps").await.unwrap();
        let schema = Schema::new("CREATE TABLE tickets(id INTEGER PRIMARY KEY,notes TEXT);")
            .column("tickets", "notes", Merge::Text);
        let mut a = Database::open(&s, "work", schema.clone()).await.unwrap();
        a.execute("INSERT INTO tickets VALUES(?,?)", params![7_i64, "middle"])
            .await
            .unwrap();
        assert!(Database::catalogue(&s).await.unwrap().is_empty());
        a.publish_schema().await.unwrap();
        a.publish_schema().await.unwrap();
        assert_eq!(Database::catalogue(&s).await.unwrap().len(), 1);
        let mut b = Database::open(&s, "work", schema).await.unwrap();
        // Two handles on one device can start at the same frontier.
        a.execute("UPDATE tickets SET notes='before middle'", [])
            .await
            .unwrap();
        b.execute("UPDATE tickets SET notes='middle after'", [])
            .await
            .unwrap();
        d.flush().await;
        a.refresh().await.unwrap();
        b.refresh().await.unwrap();
        assert_eq!(
            a.query("SELECT notes FROM tickets", []).unwrap().rows[0][0],
            text("before middle after")
        );
        let bytes = b.export_sqlite().unwrap();
        assert!(bytes.starts_with(b"SQLite format 3\0"));
        let ddl = Schema::from_sqlite(&bytes).unwrap();
        let mut clone = Database::open(&s, "new app", ddl).await.unwrap();
        assert_eq!(clone.import_sqlite(&bytes).await.unwrap(), 1);
        assert!(clone.import_sqlite(&bytes).await.is_err());
        assert_eq!(
            a.query("SELECT * FROM tickets", []).unwrap(),
            clone.query("SELECT * FROM tickets", []).unwrap()
        );
        let peer = env
            .second_device(&d, "Other", DeviceOpts::http_only(), KeyChoice::Primary)
            .await;
        peer.flush().await;
        let remote = peer.sync.space_by_id(s.id()).await.unwrap();
        let catalog = Database::catalogue(&remote).await.unwrap();
        assert_eq!(catalog.len(), 1);
        assert_eq!(catalog[0].name, "work");
        assert_eq!(catalog[0].schema.fingerprint(), a.schema().fingerprint());
    });
}

#[test]
fn cancelled_dependency_and_malformed_changes_do_not_poison_later_edits() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let opts = DeviceOpts {
            run: false,
            ..DeviceOpts::http_only()
        };
        let d = env
            .account(&env.person("sql-replay@example.org"), "Editor", opts)
            .await;
        let s = d.sync.space("replay").await.unwrap();
        d.flush().await;
        let ddl = Schema::new("CREATE TABLE messages(id TEXT PRIMARY KEY, body TEXT)");
        let mut db = Database::open(&s, "letters", ddl.clone()).await.unwrap();
        d.net.set_offline(true);
        db.batch("INSERT INTO messages VALUES('1','first')")
            .await
            .unwrap();
        let intent = s.pending().await.unwrap()[0].intent;
        db.batch("UPDATE messages SET body='skipped edit' WHERE id='1'")
            .await
            .unwrap();
        db.batch("INSERT INTO messages VALUES('2','unaffected')")
            .await
            .unwrap();
        s.cancel_pending(intent).await.unwrap();
        db.refresh().await.unwrap();
        assert_eq!(db.status().rejected, 1);
        assert_eq!(db.status().rows, 1);
        assert_eq!(db.rejected()[0].reason, fsync_sqlite::Rejection::Dependency);
        let orphan = db.rejected_data(&db.rejected()[0]).await.unwrap();
        assert!(orphan.windows(12).any(|w| w == b"skipped edit"));
        let bad = b"not cbor";
        s.log()
            .append("org.fsync.sqlite/letters", 1, bad)
            .await
            .unwrap();
        db.batch("INSERT INTO messages VALUES('3','after')")
            .await
            .unwrap();
        d.net.set_offline(false);
        d.flush().await;
        db.refresh().await.unwrap();
        assert_eq!(db.status().rows, 2);
        assert_eq!(db.status().pending, 0);
        assert_eq!(db.status().rejected, 2);
        assert_eq!(db.rejected_data(&db.rejected()[1]).await.unwrap(), bad);
        let history = db.history(None, 16).await.unwrap();
        assert_eq!(history.len(), 4);
        assert!(history[1].rejected.is_some());
        assert_eq!(history[1].changes, None);
        assert!(matches!(
            db.as_written(history[3].seq).await,
            Err(Error::UnavailableBasis)
        ));
        let other = env
            .second_device(&d, "Tablet", DeviceOpts::http_only(), KeyChoice::Primary)
            .await;
        other.flush().await;
        let remote = other.sync.space_by_id(s.id()).await.unwrap();
        let replica = Database::open(&remote, "letters", ddl).await.unwrap();
        assert_eq!(replica.rejected(), db.rejected());
        assert_eq!(
            replica.rejected_data(&replica.rejected()[0]).await.unwrap(),
            orphan
        );
        assert_eq!(
            replica
                .query("SELECT body FROM messages ORDER BY id", [])
                .unwrap()
                .rows,
            vec![vec![text("unaffected")], vec![text("after")]]
        );
    });
}

#[test]
fn concurrent_offline_schema_proposals_remain_individually_usable() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let d = env
            .account(
                &env.person("sql-schema@example.org"),
                "Desktop",
                DeviceOpts::http_only(),
            )
            .await;
        let s = d.sync.space("schema").await.unwrap();
        d.flush().await;
        let e = env
            .second_device(&d, "Laptop", DeviceOpts::http_only(), KeyChoice::Primary)
            .await;
        let t = e.sync.space_by_id(s.id()).await.unwrap();
        e.flush().await;
        let left = Schema::new("CREATE TABLE items(id INTEGER PRIMARY KEY, label TEXT);");
        let right = Schema::new("CREATE TABLE items(id INTEGER PRIMARY KEY, count INT);");
        d.net.set_offline(true);
        e.net.set_offline(true);
        let mut a = Database::open(&s, "work", left.clone()).await.unwrap();
        let mut b = Database::open(&t, "work", right.clone()).await.unwrap();
        a.publish_schema().await.unwrap();
        b.publish_schema().await.unwrap();
        a.batch("INSERT INTO items VALUES(1,'trip')").await.unwrap();
        b.batch("INSERT INTO items VALUES(1,42)").await.unwrap();
        d.net.set_offline(false);
        e.net.set_offline(false);
        d.flush().await;
        e.flush().await;
        d.flush().await;
        a.refresh().await.unwrap();
        b.refresh().await.unwrap();
        for space in [&s, &t] {
            assert_eq!(Database::catalogue(space).await.unwrap().len(), 2);
            for (schema, expected) in [
                (left.clone(), text("trip")),
                (right.clone(), Value::Integer(42)),
            ] {
                let db = Database::open(space, "work", schema).await.unwrap();
                assert_eq!(
                    db.query("SELECT * FROM items", []).unwrap().rows[0][1],
                    expected
                );
                assert_eq!(db.status().rejected, 1);
                assert_eq!(db.rejected()[0].reason, fsync_sqlite::Rejection::Schema);
            }
        }
        assert_eq!(a.status().rows, 1);
        assert_eq!(b.status().rows, 1);
    });
}

#[test]
fn publishing_after_a_grant_uses_only_visible_values_and_keeps_private_history_readable() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let owner = env
            .account(
                &env.person("sql-grant-owner@example.org"),
                "Owner",
                DeviceOpts::default(),
            )
            .await;
        let guest = env
            .account(
                &env.person("sql-grant-guest@example.org"),
                "Guest",
                DeviceOpts::default(),
            )
            .await;
        env.advance(Duration::from_secs(31 * 86400));
        let space = owner.sync.space("app").await.unwrap();
        let schema = Schema::new("CREATE TABLE records(id INT PRIMARY KEY,note TEXT,votes INT);")
            .column("records", "note", Merge::Text)
            .column("records", "votes", Merge::Counter);
        let mut db = Database::open(&space, "notes", schema.clone())
            .await
            .unwrap();
        db.publish_schema().await.unwrap();
        db.batch("INSERT INTO records VALUES(1,'removed words',3),(2,'deleted task',9)")
            .await
            .unwrap();
        owner.flush().await;
        let first = db.refresh().await.unwrap().through;
        db.batch("UPDATE records SET note='current' WHERE id=1; DELETE FROM records WHERE id=2")
            .await
            .unwrap();
        owner.flush().await;
        db.refresh().await.unwrap();
        let shared = join_current(&owner, &guest, &space, Role::Writer).await;
        // A stale handle must not write a delta referencing a private row.
        assert!(
            db.batch("UPDATE records SET note='not sent'")
                .await
                .is_err()
        );
        db.refresh().await.unwrap();
        assert!(db.needs_publication());
        assert!(matches!(
            db.batch("UPDATE records SET votes=0").await,
            Err(Error::NewMembers)
        ));
        assert_eq!(Database::catalogue(&space).await.unwrap().len(), 1);
        assert!(
            Database::current_catalogue(&space)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(Database::catalogue(&shared).await.unwrap().is_empty());
        let mut reader = Database::open(&shared, "notes", schema.clone())
            .await
            .unwrap();
        assert_eq!(reader.status().rows, 0);
        assert_eq!(reader.history_len(), 0);
        assert!(matches!(reader.as_written(first).await, Err(Error::Stale)));
        assert!(db.publish_current().await.unwrap());
        assert!(!db.publish_current().await.unwrap());
        db.publish_schema().await.unwrap();
        owner.flush().await;
        guest.flush().await;
        assert_eq!(Database::catalogue(&shared).await.unwrap().len(), 1);
        let rows = "SELECT note,votes FROM records ORDER BY id";
        reader.refresh().await.unwrap();
        assert_eq!(
            reader.query(rows, []).unwrap().rows,
            vec![vec![text("current"), Value::Integer(3)]]
        );
        let public = reader.history(None, 10).await.unwrap();
        assert_eq!(public.len(), 1);
        assert!(public[0].changes.unwrap().publication);
        assert_eq!(reader.as_written(public[0].seq).await.unwrap().rows(), 1);
        let events = shared
            .stream("org.fsync.sqlite/notes", 1)
            .unwrap()
            .reader()
            .await
            .unwrap()
            .read(0, 64)
            .await
            .unwrap();
        assert_eq!(events.len(), 1);
        for private in [b"removed words".as_slice(), b"deleted task", b"not sent"] {
            assert!(!events[0].data.windows(private.len()).any(|w| w == private));
        }
        assert!(
            reader
                .at(first)
                .await
                .unwrap()
                .query(rows, [])
                .unwrap()
                .rows
                .is_empty()
        );
        assert_eq!(
            db.at(first).await.unwrap().query(rows, []).unwrap().rows[0][0],
            text("removed words")
        );
        reader
            .batch("UPDATE records SET note=note || ' text',votes=votes+2")
            .await
            .unwrap();
        db.batch("UPDATE records SET note='new ' || note,votes=votes+4")
            .await
            .unwrap();
        guest.flush().await;
        owner.flush().await;
        guest.flush().await;
        db.refresh().await.unwrap();
        reader.refresh().await.unwrap();
        let reopened = Database::open(&space, "notes", schema).await.unwrap();
        for replica in [&db, &reopened, &reader] {
            assert_eq!(replica.status().rejected, 0);
            assert_eq!(
                replica.query(rows, []).unwrap().rows,
                vec![vec![text("new current text"), Value::Integer(9)]]
            );
        }
    });
}

#[test]
fn identical_offline_initializations_share_one_baseline_across_devices() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let d = env
            .account(
                &env.person("sql-start@example.org"),
                "Desk",
                DeviceOpts::http_only(),
            )
            .await;
        let s = d.sync.space("apps").await.unwrap();
        d.flush().await;
        let e = env
            .second_device(&d, "Tablet", DeviceOpts::http_only(), KeyChoice::Primary)
            .await;
        let t = e.sync.space_by_id(s.id()).await.unwrap();
        e.flush().await;
        d.net.set_offline(true);
        e.net.set_offline(true);
        let schema = Schema::new(
            "CREATE TABLE stops(id TEXT PRIMARY KEY, votes INTEGER, notes TEXT, tags TEXT)",
        )
        .column("stops", "votes", Merge::Counter)
        .column("stops", "notes", Merge::Text)
        .column("stops", "tags", Merge::Set);
        let mut a = Database::open(&s, "trip", schema.clone()).await.unwrap();
        let mut b = Database::open(&t, "trip", schema).await.unwrap();
        for db in [&mut a, &mut b] {
            db.initialize("INSERT INTO stops VALUES('walk',4,'hike','[]')")
                .await
                .unwrap();
            db.publish_schema().await.unwrap();
        }
        a.batch("UPDATE stops SET votes=votes+1, notes='early hike'")
            .await
            .unwrap();
        b.batch("UPDATE stops SET votes=votes+1, notes='hike together'")
            .await
            .unwrap();
        d.net.set_offline(false);
        e.net.set_offline(false);
        d.flush().await;
        e.flush().await;
        d.flush().await;
        for db in [&mut a, &mut b] {
            let status = db.refresh().await.unwrap();
            assert_eq!(
                (
                    status.transactions,
                    status.rejected,
                    status.conflicts,
                    status.rows
                ),
                (3, 0, 0, 1)
            );
            assert_eq!(
                db.query("SELECT votes,notes FROM stops", []).unwrap().rows,
                vec![vec![Value::Integer(6), text("early hike together")]]
            );
        }
    });
}

#[test]
fn a_migration_is_previewable_idempotent_and_independent_on_cold_replay() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let d = env
            .account(
                &env.person("sql-migrate@example.org"),
                "Tablet",
                DeviceOpts::http_only(),
            )
            .await;
        let space = d.sync.space("my app").await.unwrap();
        let original = Schema::new("CREATE TABLE visits(site TEXT PRIMARY KEY, n INTEGER);");
        let target=Schema::new("CREATE TABLE sites(key TEXT PRIMARY KEY,title TEXT,visits INTEGER); CREATE VIEW popular AS SELECT title FROM sites WHERE visits>1;").version(2)
            .column("sites","visits",Merge::Counter);
        let mut db = Database::open(&space, "hikes", original.clone())
            .await
            .unwrap();
        db.publish_schema().await.unwrap();
        db.batch("INSERT INTO visits VALUES ('cove',3),('shore',1)")
            .await
            .unwrap();
        d.flush().await;
        db.refresh().await.unwrap();
        let sql = "INSERT INTO sites SELECT site,upper(site),n FROM previous.visits";
        let q = "SELECT * FROM popular";
        assert!(
            db.prepare_migration(target.clone(), "DELETE FROM previous.visits")
                .is_err()
        );
        let plan = db.prepare_migration(target.clone(), sql).unwrap();
        assert_eq!(plan.rows(), 2);
        assert_eq!(plan.query(q, []).unwrap().rows[0][0], text("COVE"));
        assert!(space.pending().await.unwrap().is_empty());
        let mut next = plan.commit().await.unwrap();
        assert_eq!(next.status().transactions, 1);
        next.publish_schema().await.unwrap();
        next.batch("UPDATE sites SET visits=visits+4 WHERE key='shore'")
            .await
            .unwrap();
        let same = db.migrate(target.clone(), sql).await.unwrap();
        assert_eq!(same.status().transactions, 2);
        assert_eq!(same.query(q, []).unwrap().rows.len(), 2);
        assert!(matches!(
            db.migrate(target.clone(), "INSERT INTO sites VALUES('k','OTHER',8)")
                .await,
            Err(Error::AlreadyInitialized)
        ));
        assert_eq!(
            db.query("SELECT sum(n) FROM visits", []).unwrap().rows[0][0],
            Value::Integer(4)
        );
        d.flush().await;
        let other = env
            .second_device(&d, "Phone", DeviceOpts::http_only(), KeyChoice::Primary)
            .await;
        let s = other.sync.space_by_id(space.id()).await.unwrap();
        other.flush().await;
        assert_eq!(Database::catalogue(&s).await.unwrap().len(), 2);
        let first = Database::open(&s, "hikes", original).await.unwrap();
        let second = Database::open(&s, "hikes", target).await.unwrap();
        assert_eq!(
            first.query("SELECT sum(n) FROM visits", []).unwrap().rows[0][0],
            Value::Integer(4)
        );
        assert_eq!(
            second
                .query("SELECT sum(visits) FROM sites", [])
                .unwrap()
                .rows[0][0],
            Value::Integer(8)
        );
        assert_eq!(second.query(q, []).unwrap(), next.query(q, []).unwrap());
    });
}

#[test]
fn oversized_concurrent_text_is_recoverable_and_does_not_disable_further_sql() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let d = env
            .account(
                &env.person("sql-long-note@example.org"),
                "Desk",
                DeviceOpts::http_only(),
            )
            .await;
        let space = d.sync.space("work").await.unwrap();
        let schema = Schema::new("CREATE TABLE notes(k TEXT PRIMARY KEY,v TEXT)").column(
            "notes",
            "v",
            Merge::Text,
        );
        let mut a = Database::open(&space, "journal", schema.clone())
            .await
            .unwrap();
        a.initialize("INSERT INTO notes VALUES ('n','')")
            .await
            .unwrap();
        let mut b = Database::open(&space, "journal", schema.clone())
            .await
            .unwrap();
        a.execute("UPDATE notes SET v=?", ["x".repeat(300_000)])
            .await
            .unwrap();
        b.execute("UPDATE notes SET v=?", ["y".repeat(300_000)])
            .await
            .unwrap();
        a.refresh().await.unwrap();
        assert_eq!(a.status().rejected, 1);
        assert_eq!(a.rejected()[0].reason, fsync_sqlite::Rejection::Document);
        assert!(!a.rejected_data(&a.rejected()[0]).await.unwrap().is_empty());
        a.batch("INSERT INTO notes VALUES ('k','later')")
            .await
            .unwrap();
        d.flush().await;
        let cold = Database::open(&space, "journal", schema).await.unwrap();
        assert_eq!(cold.status().rejected, 1);
        assert_eq!(
            cold.query("SELECT length(v) FROM notes ORDER BY k", [])
                .unwrap()
                .rows,
            vec![vec![Value::Integer(5)], vec![Value::Integer(300000)]]
        );
    });
}

#[test]
fn incremental_transactions_match_cold_replay_after_multiple_offline_edits() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let d = env
            .account(
                &env.person("sql-fast@example.org"),
                "Mobile",
                DeviceOpts::http_only(),
            )
            .await;
        let space = d.sync.space("sites").await.unwrap();
        let schema=Schema::new("CREATE TABLE site(id TEXT PRIMARY KEY,value INT CHECK(value>=0),labels TEXT) STRICT, WITHOUT ROWID")
            .column("site","value",Merge::Counter).column("site","labels",Merge::Set);
        let mut db = Database::open(&space, "events", schema.clone())
            .await
            .unwrap();
        db.initialize(
            "WITH RECURSIVE r(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM r WHERE n<200)
            INSERT INTO site SELECT 's'||n,0,'[]' FROM r",
        )
        .await
        .unwrap();
        d.flush().await;
        db.refresh().await.unwrap();
        d.net.set_offline(true);
        let query = "SELECT * FROM site ORDER BY id";
        let before = db.query(query, []).unwrap();
        assert!(
            db.batch(
                "UPDATE site SET value=7 WHERE id='s4'; UPDATE site SET value=-1 WHERE id='s44'"
            )
            .await
            .is_err()
        );
        assert!(
            db.batch("UPDATE site SET labels='bad' WHERE id='s1'")
                .await
                .is_err()
        );
        assert_eq!(db.query(query, []).unwrap(), before);
        assert_eq!(db.status().pending, 0);
        for i in 1..=10 {
            let result = db
                .execute(
                    "UPDATE site SET value=value+1 WHERE id=? RETURNING value",
                    ["s42"],
                )
                .await
                .unwrap();
            assert_eq!(result.rows, vec![vec![Value::Integer(i)]]);
        }
        db.batch(r#"UPDATE site SET labels='["z","a","a"]' WHERE id='s39'"#)
            .await
            .unwrap();
        db.batch("DELETE FROM site WHERE id='s1'; UPDATE site SET id='s0' WHERE id='s2'")
            .await
            .unwrap();
        let rows = db.query(query, []).unwrap();
        assert_eq!(rows.rows.len(), 199);
        assert_eq!(db.status().pending, 12);
        assert_eq!(
            db.query("SELECT labels FROM site WHERE id='s39'", [])
                .unwrap()
                .rows[0][0],
            text(r#"["a","z"]"#)
        );
        d.net.set_offline(false);
        d.flush().await;
        let cold = Database::open(&space, "events", schema).await.unwrap();
        assert_eq!(cold.query(query, []).unwrap(), rows);
        assert_eq!(cold.status().pending, 0);
        assert!(cold.conflicts().is_empty());
    });
}

#[test]
fn a_new_writers_first_transaction_cannot_displace_withheld_rows() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let owner = env
            .account(
                &env.person("previous@example.org"),
                "Owner",
                DeviceOpts::default(),
            )
            .await;
        let guest = env
            .account(
                &env.person("newwriter@example.org"),
                "Guest",
                DeviceOpts::default(),
            )
            .await;
        env.advance(Duration::from_secs(31 * 86400));
        let space = owner.sync.space("library").await.unwrap();
        let schema = Schema::new("CREATE TABLE notes(id INT PRIMARY KEY, title TEXT);");
        for name in ["ordinary", "seeded"] {
            let mut db = Database::open(&space, name, schema.clone()).await.unwrap();
            db.initialize(
                "WITH RECURSIVE n(k) AS (VALUES (1) UNION ALL SELECT k+1 FROM n WHERE k<100)
                INSERT INTO notes SELECT k,'Old '||k FROM n",
            )
            .await
            .unwrap();
            db.batch("UPDATE notes SET title='Private update' WHERE id=1")
                .await
                .unwrap();
        }
        owner.flush().await;
        let shared = join_current(&owner, &guest, &space, Role::Writer).await;
        for name in ["ordinary", "seeded"] {
            let mut db = Database::open(&shared, name, schema.clone()).await.unwrap();
            assert!(db.may_await_publication());
            assert_eq!(db.status().rows, 0);
            let insert = "INSERT INTO notes VALUES (101,'Guest')";
            if name == "ordinary" {
                db.batch(insert).await.unwrap();
            } else {
                db.initialize(insert).await.unwrap();
            }
            db.batch("UPDATE notes SET title='Guest edited'")
                .await
                .unwrap();
        }
        guest.flush().await;
        owner.flush().await;
        for name in ["ordinary", "seeded"] {
            let mut prior = Database::open(&space, name, schema.clone()).await.unwrap();
            assert!(prior.needs_publication());
            assert_eq!((prior.status().rows, prior.newer_copies()), (100, 1));
            let never = Database::open(&shared, name, schema.clone()).await.unwrap();
            assert_eq!(never.status().rows, 1);
            assert!(prior.publish_current().await.unwrap());
            assert!(!prior.needs_publication());
            assert_eq!(prior.status().rows, 101);
        }
        owner.flush().await;
        guest.flush().await;
        for replica in [&space, &shared] {
            for name in ["ordinary", "seeded"] {
                let db = Database::open(replica, name, schema.clone()).await.unwrap();
                assert!(!db.needs_publication());
                assert_eq!(
                    (
                        db.status().rows,
                        db.status().conflicts,
                        db.status().rejected
                    ),
                    (101, 0, 0)
                );
                assert_eq!(
                    db.query(
                        "SELECT title FROM notes WHERE id IN (1,101) ORDER BY id",
                        []
                    )
                    .unwrap()
                    .rows,
                    vec![vec![text("Private update")], vec![text("Guest edited")]]
                );
            }
        }
    });
}

#[test]
fn offline_migrations_join_common_rows_and_keep_independent_work_on_replay() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let x = env
            .account(
                &env.person("migration@example.org"),
                "X",
                DeviceOpts::http_only(),
            )
            .await;
        let s = x.sync.space("apps").await.unwrap();
        let source = Schema::new("CREATE TABLE notes(id TEXT PRIMARY KEY, title TEXT, n INT);");
        let target = source
            .clone()
            .version(2)
            .column("notes", "n", Merge::Counter)
            .column("notes", "title", Merge::Text);
        let mut prior = Database::open(&s, "notes", source.clone()).await.unwrap();
        prior
            .initialize("INSERT INTO notes VALUES('both','line',5),('different','before',1)")
            .await
            .unwrap();
        x.flush().await;
        prior.refresh().await.unwrap();
        let y = env
            .second_device(&x, "Y", DeviceOpts::http_only(), KeyChoice::Primary)
            .await;
        let t = y.sync.space_by_id(s.id()).await.unwrap();
        y.flush().await;
        let mut other = Database::open(&t, "notes", source).await.unwrap();
        x.net.set_offline(true);
        y.net.set_offline(true);
        prior.batch("INSERT INTO notes VALUES('x','west',2); UPDATE notes SET title='one' WHERE id='different'").await.unwrap();
        other.batch("INSERT INTO notes VALUES('y','east',3); UPDATE notes SET title='two' WHERE id='different'").await.unwrap();
        let script = "INSERT INTO notes SELECT * FROM previous.notes";
        let mut a = prior.migrate(target.clone(), script).await.unwrap();
        let mut b = other.migrate(target.clone(), script).await.unwrap();
        a.batch("UPDATE notes SET n=n+1,title='first line' WHERE id='both'; UPDATE notes SET n=12 WHERE id='x'").await.unwrap();
        b.batch("UPDATE notes SET n=n+2,title='line end' WHERE id='both'; UPDATE notes SET n=13 WHERE id='y'").await.unwrap();
        y.net.set_offline(false);
        y.flush().await;
        x.net.set_offline(false);
        x.flush().await;
        y.flush().await;
        let mut cold = Database::open(&t, "notes", target).await.unwrap();
        for db in [&mut a, &mut b, &mut cold] {
            let status = db.refresh().await.unwrap();
            assert_eq!((status.rows, status.conflicts, status.rejected), (4, 1, 0));
            assert_eq!(
                db.query(
                    "SELECT title,n FROM notes WHERE id!='different' ORDER BY id",
                    []
                )
                .unwrap()
                .rows,
                vec![
                    vec![text("first line end"), Value::Integer(8)],
                    vec![text("west"), Value::Integer(12)],
                    vec![text("east"), Value::Integer(13)]
                ]
            );
            let [Conflict::Insert { row, alternatives }] = db.conflicts() else {
                panic!("Expected competing copies")
            };
            assert_eq!(row.key, vec![text("different")]);
            assert_eq!(alternatives.len(), 2);
        }
        let [Conflict::Insert { row, .. }] = a.conflicts() else {
            panic!()
        };
        a.combine(&row.clone()).await.unwrap();
        assert!(a.conflicts().is_empty());
        assert_eq!(
            a.query("SELECT n FROM notes WHERE id='different'", [])
                .unwrap()
                .rows[0][0],
            Value::Integer(2)
        );
    });
}

#[test]
fn writer_history_recovers_offline_edits_that_lost_to_a_delete() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let d = env
            .account(
                &env.person("history@example.org"),
                "Desk",
                DeviceOpts::http_only(),
            )
            .await;
        let s = d.sync.space("apps").await.unwrap();
        let schema = Schema::new("CREATE TABLE t(id TEXT PRIMARY KEY,title TEXT,n INT)")
            .column("t", "n", Merge::Counter)
            .column("t", "title", Merge::Text);
        let mut a = Database::open(&s, "tasks", schema.clone()).await.unwrap();
        a.initialize("INSERT INTO t VALUES ('k','Draft',3)")
            .await
            .unwrap();
        d.flush().await;
        a.refresh().await.unwrap();
        let e = env
            .second_device(&d, "Phone", DeviceOpts::http_only(), KeyChoice::Primary)
            .await;
        let t = e.sync.space_by_id(s.id()).await.unwrap();
        e.flush().await;
        let mut b = Database::open(&t, "tasks", schema.clone()).await.unwrap();
        let mut interleaved = Database::open(&t, "tasks", schema.clone()).await.unwrap();
        e.net.set_offline(true);
        b.batch("UPDATE t SET title='My Draft',n=n+1")
            .await
            .unwrap();
        interleaved
            .batch("INSERT INTO t VALUES('other','Parallel',0)")
            .await
            .unwrap();
        b.batch("UPDATE t SET title='My Draft saved',n=n+2")
            .await
            .unwrap();
        b.batch("UPDATE t SET title='My Draft saved locally',n=n+4")
            .await
            .unwrap();
        assert_eq!(b.history_len(), 1);
        b.refresh().await.unwrap();
        assert_eq!(b.status().pending, 4);
        b.batch("UPDATE t SET title=title||'!' WHERE id='k'")
            .await
            .unwrap();
        assert_eq!(b.history(None, 16).await.unwrap().len(), 1);
        // Upload the deletion first. A long poll already in flight when
        // the phone went offline cannot change what the writer observed.
        a.batch("DELETE FROM t").await.unwrap();
        d.flush().await;
        e.net.set_offline(false);
        e.flush().await;
        d.flush().await;
        let mut cold = Database::open(&s, "tasks", schema).await.unwrap();
        for db in [&mut a, &mut b, &mut cold] {
            db.refresh().await.unwrap();
            assert_eq!(db.history_len(), 7);
            assert!(db.history(None, 65).await.is_err());
            assert!(db.history(None, 0).await.is_err());
            let recent = db.history(None, 2).await.unwrap();
            let older = db.history(Some(recent[1].seq), 5).await.unwrap();
            assert_eq!(older.len(), 5);
            assert!(older[4].changes.unwrap().initial);
            assert_eq!(older[3].changes.unwrap().deleted, 1);
            assert_eq!(recent[1].changes.unwrap().updated, 1);
            assert!(recent[1].authored);
            assert_eq!(db.status().rows, 1);
            let query = "SELECT title,n FROM t ORDER BY id";
            assert_eq!(
                db.query(query, []).unwrap().rows,
                vec![vec![text("Parallel"), Value::Integer(0)]]
            );
            assert_eq!(db.at(recent[1].seq).await.unwrap().rows(), 1);
            let phone = db.as_written(recent[1].seq).await.unwrap();
            assert_eq!(
                phone.query(query, []).unwrap().rows,
                vec![vec![text("My Draft saved locally"), Value::Integer(10)]]
            );
            assert!(phone.query("DELETE FROM t", []).is_err());
            let image = phone.export_sqlite().unwrap();
            assert!(image.windows(22).any(|w| w == b"My Draft saved locally"));
            let both = db.as_written(recent[0].seq).await.unwrap();
            assert_eq!(both.rows(), 2);
            assert_eq!(
                both.query(query, []).unwrap().rows[0],
                [text("My Draft saved locally!"), Value::Integer(10)]
            );
            assert_eq!(db.status().rows, 1);
            assert!(matches!(
                db.as_written(recent[0].seq + 100).await,
                Err(Error::Stale)
            ));
        }
    });
}

#[test]
fn pinned_database_and_catalogue_reopen_after_pruning_and_offline_cache_eviction() {
    use fsync_client::PinState;
    run_local(async {
        let env = TestEnv::default_env().await;
        let writer = env
            .account(
                &env.person("field@example.org"),
                "Office",
                DeviceOpts::http_only(),
            )
            .await;
        let space = writer.sync.space("field").await.unwrap();
        let name = "Species";
        let descriptor =
            Schema::new("CREATE TABLE photo(id TEXT PRIMARY KEY, note TEXT, image BLOB) STRICT;");
        let mut desk = Database::open(&space, name, descriptor.clone())
            .await
            .unwrap();
        desk.publish_schema().await.unwrap();
        let bytes = data("hidden photo", 2_041_111);
        desk.execute(
            "INSERT INTO photo VALUES ('hawk', 'ridge', ?)",
            params![bytes.as_slice()],
        )
        .await
        .unwrap();
        writer.flush().await;
        let floor = space.checkpoint_now().await.unwrap();
        env.advance(Duration::from_secs(91 * 86_400));
        env.server.run_maintenance_once().await;
        env.server.run_maintenance_once().await;
        writer.flush().await;
        let device = env
            .second_device(
                &writer,
                "Field",
                DeviceOpts::http_only(),
                KeyChoice::Primary,
            )
            .await;
        let field = device.sync.space_by_id(space.id()).await.unwrap();
        device.flush().await;
        assert_eq!(field.log().read(0, 1).await.unwrap().base, floor.seq);
        let db = Database::open(&field, name, descriptor.clone())
            .await
            .unwrap();
        let pin = db.pin(true).await.unwrap().unwrap();
        assert_eq!((pin.state, pin.events), (PinState::Ready, 2));
        assert!(device.sync.pin_usage().0 > bytes.len() as u64);
        assert!(desk.pin_status().is_none());
        desk.execute("UPDATE photo SET note='forest'", [])
            .await
            .unwrap();
        writer.flush().await;
        device.flush().await;
        assert_eq!(db.pin_status().unwrap().events, 3);
        drop((field, db));

        let stopped = device.stop().await;
        stopped.net.set_offline(true);
        let cache = stopped.dir.path().join("blobs/c");
        std::fs::remove_dir_all(cache).unwrap();
        let reads = stopped.net.count(calls::CHUNKS_READ);
        let device = stopped
            .start_with(
                &env,
                DeviceOpts {
                    run: false,
                    ..DeviceOpts::http_only()
                },
            )
            .await;
        let field = device.sync.space_by_id(space.id()).await.unwrap();
        let saved = Database::catalogue(&field).await.unwrap().pop().unwrap();
        assert_eq!(saved.schema, descriptor);
        assert_eq!(saved.name, name);
        let mut db = Database::open(&field, &saved.name, saved.schema)
            .await
            .unwrap();
        assert_eq!(db.pin_status().unwrap().state, PinState::Ready);
        let rows = db.query("SELECT note, image FROM photo", []).unwrap().rows;
        assert_eq!(rows[0][0], text("forest"));
        assert!(matches!(&rows[0][1], Value::Blob(b) if *b == bytes));
        db.execute("UPDATE photo SET note='east'", [])
            .await
            .unwrap();
        assert_eq!(db.status().pending, 1);
        assert_eq!(device.net.count(calls::CHUNKS_READ), reads);
        db.pin(false).await.unwrap();
        assert_eq!(device.sync.pin_usage().0, 0);
        device.net.set_offline(false);
        device.flush().await;
        writer.flush().await;
        desk.refresh().await.unwrap();
        assert_eq!(
            desk.query("SELECT note FROM photo", []).unwrap().rows[0][0],
            text("east")
        );
    });
}

#[test]
fn a_hidden_primary_key_needs_explicit_repair_across_replicas() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let d = env
            .account(
                &env.person("notes@example.org"),
                "Office",
                DeviceOpts::http_only(),
            )
            .await;
        let space = d.sync.space("notebook").await.unwrap();
        let s = Schema::new(
            "CREATE TABLE folders(id TEXT PRIMARY KEY);
             CREATE TABLE notes(id INTEGER PRIMARY KEY,folder TEXT REFERENCES folders ON DELETE CASCADE,body TEXT);"
        );
        let mut first = Database::open(&space, "Work", s.clone()).await.unwrap();
        first
            .batch(
                "INSERT INTO folders VALUES('work'),('home');
            INSERT INTO notes VALUES(1,'home','tea')",
            )
            .await
            .unwrap();
        d.flush().await;
        let phone = env
            .second_device(&d, "Phone", DeviceOpts::http_only(), KeyChoice::Primary)
            .await;
        phone.flush().await;
        let remote = phone.sync.space_by_id(space.id()).await.unwrap();
        let mut second = Database::open(&remote, "Work", s.clone()).await.unwrap();
        phone.net.set_offline(true);
        first
            .batch("DELETE FROM folders WHERE id='work'")
            .await
            .unwrap();
        second
            .batch("INSERT INTO notes(folder,body) VALUES ('work','planning')")
            .await
            .unwrap();
        d.flush().await;
        phone.net.set_offline(false);
        phone.flush().await;
        d.flush().await;
        first.refresh().await.unwrap();
        let [Conflict::Constraint { row, .. }] = first.conflicts() else {
            panic!()
        };
        let row = row.clone();
        assert_eq!(row.key, [Value::Integer(2)]);
        assert!(matches!(
            first
                .batch("INSERT INTO notes(folder,body) VALUES('home','milk')")
                .await,
            Err(Error::Constraint(_))
        ));
        assert!(matches!(
            first.repair(&row, &[("folder", text("missing"))]).await,
            Err(Error::Constraint(_))
        ));
        assert_eq!(first.status().pending, 0);
        first
            .repair(&row, &[("folder", text("home"))])
            .await
            .unwrap();
        assert!(matches!(
            first.repair(&row, &[("folder", text("work"))]).await,
            Err(Error::Stale)
        ));
        first
            .batch("INSERT INTO notes(folder,body) VALUES('home','milk')")
            .await
            .unwrap();
        d.flush().await;
        phone.flush().await;
        second.refresh().await.unwrap();
        let cold = Database::open(&remote, "Work", s).await.unwrap();
        for db in [&first, &second, &cold] {
            assert!(db.conflicts().is_empty());
            assert_eq!(
                db.query("SELECT body FROM notes WHERE folder='home' ORDER BY id", [])
                    .unwrap()
                    .rows,
                [[text("tea")], [text("planning")], [text("milk")]]
            );
        }
    });
}

#[test]
fn combined_rows_survive_concurrent_partial_deletion_on_incremental_and_cold_replay() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let a = env
            .account(
                &env.person("group@example.org"),
                "Desk",
                DeviceOpts::http_only(),
            )
            .await;
        let space = a.sync.space("library").await.unwrap();
        let schema = Schema::new("CREATE TABLE counts(k TEXT PRIMARY KEY, n INTEGER, tags TEXT)")
            .column("counts", "n", Merge::Counter)
            .column("counts", "tags", Merge::Set);
        let name = "counters";
        let mut left = Database::open(&space, name, schema.clone()).await.unwrap();
        a.flush().await;
        let b = env
            .second_device(&a, "Phone", DeviceOpts::http_only(), KeyChoice::Primary)
            .await;
        b.flush().await;
        let remote = b.sync.space_by_id(space.id()).await.unwrap();
        let mut right = Database::open(&remote, name, schema.clone()).await.unwrap();
        b.net.set_offline(true);
        left.batch(r#"INSERT INTO counts VALUES('track', 3, '["desk"]')"#)
            .await
            .unwrap();
        a.flush().await;
        left.refresh().await.unwrap();
        right
            .batch(r#"INSERT INTO counts VALUES('track', 5, '["phone"]')"#)
            .await
            .unwrap();
        b.net.set_offline(false);
        b.flush().await;
        right.refresh().await.unwrap();
        let [Conflict::Insert { row, .. }] = right.conflicts() else {
            panic!()
        };
        let key = row.clone();
        b.net.set_offline(true);
        right.combine(&key).await.unwrap();
        // The desk saw only its own insert. Its deletion reaches the log
        // first and is included in the next incremental refresh's prefix.
        left.batch("DELETE FROM counts").await.unwrap();
        a.flush().await;
        left.refresh().await.unwrap();
        assert_eq!(
            left.query("SELECT n FROM counts", []).unwrap().rows,
            [[Value::Integer(5)]]
        );
        let deleted_at = left.status().through;
        b.net.set_offline(false);
        b.flush().await;
        a.flush().await;
        left.refresh().await.unwrap();
        right.refresh().await.unwrap();
        let cold = Database::open(&space, name, schema).await.unwrap();
        for db in [&left, &right, &cold] {
            assert!(db.rejected().is_empty());
            assert_eq!(db.history_len(), 4);
            assert_eq!(
                db.query("SELECT n,tags FROM counts", []).unwrap().rows,
                [[Value::Integer(8), text(r#"["desk","phone"]"#)]]
            );
            let before = db.at(deleted_at).await.unwrap();
            assert_eq!(
                before.query("SELECT n FROM counts", []).unwrap().rows,
                [[Value::Integer(5)]]
            );
            let history = db.history(None, 4).await.unwrap();
            let merge = history.first().unwrap();
            assert_eq!(merge.changes.as_ref().unwrap().combined, 1);
            let authored = db.as_written(merge.seq).await.unwrap();
            assert_eq!(
                authored.query("SELECT n FROM counts", []).unwrap().rows,
                [[Value::Integer(8)]]
            );
        }
        left.batch("DELETE FROM counts").await.unwrap();
        a.flush().await;
        b.flush().await;
        assert_eq!(right.refresh().await.unwrap().rows, 0);
        assert!(right.conflicts().is_empty());
        assert!(right.rejected().is_empty());
    });
}

#[test]
fn current_only_invite_withholds_offline_edits_and_recovers_the_author_database_locally() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let owner = env
            .account(
                &env.person("notebook@example.org"),
                "Desk",
                DeviceOpts::default(),
            )
            .await;
        let guest = env
            .account(
                &env.person("listener@example.org"),
                "Guest",
                DeviceOpts::default(),
            )
            .await;
        env.advance(Duration::from_secs(31 * 86400));
        let schema = Schema::new(
            "CREATE TABLE notes(id INTEGER PRIMARY KEY, title TEXT, qty INTEGER, sample BLOB)",
        )
        .column("notes", "qty", Merge::Counter);
        let space = owner.sync.space("survey").await.unwrap();
        let mut db = Database::open(&space, "research", schema.clone())
            .await
            .unwrap();
        db.initialize("INSERT INTO notes VALUES(1,'Published note',3,NULL)")
            .await
            .unwrap();
        db.publish_schema().await.unwrap();
        owner.flush().await;
        let field = env
            .second_device(&owner, "Field", DeviceOpts::http_only(), KeyChoice::Primary)
            .await;
        field.flush().await;
        let field_space = field.sync.space_by_id(space.id()).await.unwrap();
        let mut offline = Database::open(&field_space, "research", schema.clone())
            .await
            .unwrap();
        field.net.set_offline(true);
        let sample = data("field recording", 1_115_100);
        offline
            .execute(
                "UPDATE notes SET title='Secret location',sample=?,qty=qty+1",
                params![sample.as_slice()],
            )
            .await
            .unwrap();
        offline.batch("UPDATE notes SET qty=qty+7").await.unwrap();
        assert_eq!(offline.status().pending, 2);
        assert_eq!(offline.status().blocked, 0);
        let shared = join_current(&owner, &guest, &space, Role::Reader).await;
        let id = shared.id();
        db.refresh().await.unwrap();
        assert!(db.publish_current().await.unwrap());
        db.publish_schema().await.unwrap();
        owner.flush().await;
        field.net.set_offline(false);
        field.flush().await;
        let status = offline.refresh().await.unwrap();
        assert_eq!(status.pending, 0);
        assert_eq!(status.blocked, 2);
        assert_eq!(status.rejected, 0);
        let sql = "SELECT title,qty,length(sample) FROM notes";
        let public = vec![vec![text("Published note"), Value::Integer(3), Value::Null]];
        assert_eq!(offline.query(sql, []).unwrap().rows, public);
        drop((offline, field_space));
        field.net.set_offline(true);
        let field = field.restart(&env).await;
        let field_space = field.sync.space_by_id(id).await.unwrap();
        let mut offline = Database::open(&field_space, "research", schema.clone())
            .await
            .unwrap();
        let drafts = offline.blocked().to_vec();
        assert_eq!(drafts.len(), 2);
        for (draft, qty) in drafts.iter().zip([4, 11]) {
            let private = offline.as_drafted(draft).await.unwrap();
            assert_eq!(
                private.query(sql, []).unwrap().rows,
                [[
                    text("Secret location"),
                    Value::Integer(qty),
                    Value::Integer(sample.len() as i64)
                ]]
            );
            assert!(
                private
                    .export_sqlite()
                    .unwrap()
                    .starts_with(b"SQLite format 3")
            );
        }
        assert_eq!(offline.query(sql, []).unwrap().rows, public);
        field_space.cancel_pending(drafts[0].intent).await.unwrap();
        assert_eq!(offline.refresh().await.unwrap().blocked, 1);
        assert!(matches!(
            offline.as_drafted(&drafts[0]).await,
            Err(Error::Stale)
        ));
        assert!(matches!(
            offline.as_drafted(&drafts[1]).await,
            Err(Error::UnavailableBasis)
        ));
        assert!(!offline.blocked_data(&drafts[1]).await.unwrap().is_empty());
        field_space.cancel_pending(drafts[1].intent).await.unwrap();
        assert_eq!(offline.refresh().await.unwrap().blocked, 0);
        guest.flush().await;
        let reader = Database::open(&shared, "research", schema).await.unwrap();
        assert!(reader.blocked().is_empty());
        assert_eq!(reader.query(sql, []).unwrap().rows, public);
        assert_eq!(reader.history_len(), 1);
    });
}

#[test]
fn both_offline_inserts_survive_a_typed_composite_key_move() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let a = env
            .account(
                &env.person("observations@example.org"),
                "Desk",
                DeviceOpts::http_only(),
            )
            .await;
        let space = a.sync.space("library").await.unwrap();
        let schema = Schema::new(
            "CREATE TABLE observations(num INTEGER, location TEXT, species TEXT, PRIMARY KEY(location, num)) WITHOUT ROWID",
        );
        let mut left = Database::open(&space, "sightings", schema.clone())
            .await
            .unwrap();
        left.batch("INSERT INTO observations VALUES(1,'Lake','Egret')")
            .await
            .unwrap();
        a.flush().await;
        let b = env
            .second_device(&a, "Phone", DeviceOpts::http_only(), KeyChoice::Primary)
            .await;
        b.flush().await;
        let remote = b.sync.space_by_id(space.id()).await.unwrap();
        let mut right = Database::open(&remote, "sightings", schema.clone())
            .await
            .unwrap();
        b.net.set_offline(true);
        left.batch("INSERT INTO observations VALUES(2,'Lake','Osprey')")
            .await
            .unwrap();
        right
            .batch("INSERT INTO observations VALUES(2,'Lake','Heron')")
            .await
            .unwrap();
        a.flush().await;
        b.net.set_offline(false);
        b.flush().await;
        right.refresh().await.unwrap();
        let [Conflict::Insert { row, .. }] = right.conflicts() else {
            panic!()
        };
        let original = row.clone();
        for invalid in [
            vec![Value::Null, Value::Integer(5)],
            vec![text("Lake")],
            vec![text("Lake"), Value::Integer(1)],
            vec![text("Lake"), text("02")],
        ] {
            assert!(right.move_insert(&original, &invalid).await.is_err());
            assert_eq!(right.conflicts().len(), 1);
        }
        a.flush().await;
        left.refresh().await.unwrap();
        // Editing the displayed row on the stale replica must follow its
        // birth across the key change, no matter which insert is displayed.
        a.net.set_offline(true);
        left.batch("UPDATE observations SET species=species||' seen' WHERE num=2")
            .await
            .unwrap();
        right
            .move_insert(&original, &[text("L'Etang"), Value::Integer(3)])
            .await
            .unwrap();
        assert!(matches!(
            right
                .move_insert(&original, &[text("Lake"), Value::Integer(4)])
                .await,
            Err(Error::Stale)
        ));
        b.flush().await;
        a.net.set_offline(false);
        a.flush().await;
        b.flush().await;
        left.refresh().await.unwrap();
        right.refresh().await.unwrap();
        let cold = Database::open(&space, "sightings", schema.clone())
            .await
            .unwrap();
        for db in [&left, &right, &cold] {
            assert!(db.rejected().is_empty());
            assert!(db.conflicts().is_empty());
            assert_eq!(
                db.query(
                    "SELECT replace(species,' seen','') FROM observations ORDER BY species",
                    []
                )
                .unwrap()
                .rows,
                [[text("Egret")], [text("Heron")], [text("Osprey")]]
            );
            assert_eq!(
                db.query(
                    "SELECT num FROM observations WHERE species LIKE '% seen'",
                    []
                )
                .unwrap()
                .rows,
                [[Value::Integer(3)]]
            );
            assert_eq!(
                db.query("SELECT location,num FROM observations ORDER BY num", [])
                    .unwrap()
                    .rows,
                [
                    [text("Lake"), Value::Integer(1)],
                    [text("Lake"), Value::Integer(2)],
                    [text("L'Etang"), Value::Integer(3)]
                ]
            );
        }

        b.net.set_offline(true);
        left.batch("UPDATE observations SET location='River',num=4 WHERE num=3")
            .await
            .unwrap();
        right
            .batch("UPDATE observations SET location='Marsh',num=5 WHERE num=3")
            .await
            .unwrap();
        a.flush().await;
        b.net.set_offline(false);
        b.flush().await;
        a.flush().await;
        left.refresh().await.unwrap();
        right.refresh().await.unwrap();
        assert_eq!(left.conflicts(), right.conflicts());
        let [Conflict::Key { row, alternatives }] = left.conflicts() else {
            panic!()
        };
        let (resolved, expected) = alternatives[0].clone();
        let row = row.clone();
        left.resolve_key(&row, resolved).await.unwrap();
        assert!(matches!(
            left.resolve_key(&row, resolved).await,
            Err(Error::Stale)
        ));
        a.flush().await;
        b.flush().await;
        right.refresh().await.unwrap();
        let cold = Database::open(&space, "sightings", schema).await.unwrap();
        for db in [&left, &right, &cold] {
            assert!(db.rejected().is_empty());
            assert!(db.conflicts().is_empty());
            assert_eq!(
                db.query(
                    "SELECT location,num FROM observations WHERE species LIKE '% seen'",
                    []
                )
                .unwrap()
                .rows,
                std::slice::from_ref(&expected)
            );
        }
    });
}

/// The number of peers in the only text cell of a database.
async fn text_peers(space: &Space, name: &str) -> usize {
    let stream = space.stream(&format!("org.fsync.sqlite/{name}"), 1);
    let entries = stream.unwrap().reader().await.unwrap().read(0, 64).await;
    let mut doc = fsync_document::Replica::default();
    for e in entries.unwrap() {
        let Some(at) = e.data.windows(4).position(|w| w == b"loro") else {
            continue;
        };
        // A CBOR byte string of up to 255 or up to 65,535 bytes.
        let len = match e.data[..at] {
            [.., 0x59, hi, lo] => usize::from(u16::from_be_bytes([hi, lo])),
            [.., 0x58, n] => usize::from(n),
            _ => panic!("unexpected length"),
        };
        doc = doc.apply(e.device, &e.data[at..at + len]).unwrap();
    }
    doc.content().frontier.len()
}

#[test]
fn interleaved_saves_do_not_use_up_the_peers_of_a_text_cell() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let user = env
            .account(
                &env.person("autosave@example.org"),
                "Desk",
                DeviceOpts::http_only(),
            )
            .await;
        let space = user.sync.space("notes").await.unwrap();
        let schema = Schema::new("CREATE TABLE n(id INTEGER PRIMARY KEY, body TEXT)").column(
            "n",
            "body",
            Merge::Text,
        );
        let mut a = Database::open(&space, "notes", schema.clone())
            .await
            .unwrap();
        a.execute("INSERT INTO n VALUES(1,'')", []).await.unwrap();
        let mut b = Database::open(&space, "notes", schema).await.unwrap();
        for round in 0..8 {
            // Each handle finds the other's write among its pending ones
            // and has to replay the stream.
            for db in [&mut a, &mut b] {
                db.execute("UPDATE n SET body=body||'x'", []).await.unwrap();
            }
            if round % 3 == 0 {
                user.flush().await;
            }
            for db in [&mut a, &mut b] {
                db.refresh().await.unwrap();
                assert_eq!(
                    db.query("SELECT body FROM n", []).unwrap().rows,
                    [[text(&"x".repeat(2 * (round + 1)))]]
                );
            }
        }
        assert_eq!(text_peers(&space, "notes").await, 2);
    });
}
