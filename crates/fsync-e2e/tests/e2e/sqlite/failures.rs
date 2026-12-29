//! Failures that leave a database usable: rows that cannot be stored after
//! a merge, and writes whose caller stopped waiting for the local commit.
use super::*;
use fsync_client::{
    BlobKind, BlobWrite, Host, HostError, IdTokenSource, LocalStore, StoreError, Sync, TableId,
    WriteBatch,
};
use fsync_client_native::FileStore;
use fsync_e2e::net::TamperTransport;
use std::{cell::RefCell, rc::Rc};
use tokio::sync::oneshot;

/// Two edits, each valid on its own device.
struct Merged {
    schema: Schema,
    seed: &'static str,
    edits: [&'static str; 2],
    repair: (&'static str, Value),
}

fn unstorable() -> Vec<Merged> {
    vec![
        Merged {
            schema: Schema::new(
                "CREATE TABLE docs(id TEXT PRIMARY KEY, body TEXT NOT NULL);
                 CREATE INDEX kinds ON docs(json_extract(body,'$.kind'));",
            )
            .column("docs", "body", Merge::Text),
            seed: r#"INSERT INTO docs VALUES('d','{"kind":"a"}'),('other','{}')"#,
            edits: [
                "UPDATE docs SET body='{}' WHERE id='d'",
                r#"UPDATE docs SET body='{"kind":"a","b":2}' WHERE id='d'"#,
            ],
            repair: ("body", text(r#"{"b":2}"#)),
        },
        Merged {
            schema: Schema::new("CREATE TABLE docs(id TEXT PRIMARY KEY, a BLOB, b BLOB)"),
            seed: "INSERT INTO docs(id) VALUES('d'),('other')",
            edits: [
                "UPDATE docs SET a=zeroblob(2500000) WHERE id='d'",
                "UPDATE docs SET b=zeroblob(2500000) WHERE id='d'",
            ],
            repair: ("b", Value::Null),
        },
    ]
}

async fn repair_across_devices(case: Merged, phone_first: bool) {
    let env = TestEnv::default_env().await;
    let desk = env
        .account(
            &env.person("unstorable@example.org"),
            "Desk",
            DeviceOpts::http_only(),
        )
        .await;
    let space = desk.sync.space("docs").await.unwrap();
    let mut a = Database::open(&space, "docs", case.schema.clone())
        .await
        .unwrap();
    a.initialize(case.seed).await.unwrap();
    desk.flush().await;
    a.refresh().await.unwrap();
    let phone = env
        .second_device(&desk, "Phone", DeviceOpts::http_only(), KeyChoice::Primary)
        .await;
    phone.flush().await;
    let remote = phone.sync.space_by_id(space.id()).await.unwrap();
    let mut b = Database::open(&remote, "docs", case.schema.clone())
        .await
        .unwrap();
    desk.net.set_offline(true);
    phone.net.set_offline(true);
    a.batch(case.edits[0]).await.unwrap();
    b.batch(case.edits[1]).await.unwrap();
    let mut order = [&desk, &phone];
    if phone_first {
        order.reverse();
    }
    for device in order {
        device.net.set_offline(false);
        device.flush().await;
    }
    desk.flush().await;

    let third = env
        .second_device(&desk, "Tablet", DeviceOpts::http_only(), KeyChoice::Primary)
        .await;
    third.flush().await;
    let new = third.sync.space_by_id(space.id()).await.unwrap();
    let mut c = Database::open(&new, "docs", case.schema.clone())
        .await
        .unwrap();
    let expected = c.conflicts().to_vec();
    let [Conflict::Constraint { row, .. }] = &expected[..] else {
        panic!("{expected:?}");
    };
    assert_eq!(row.key, [text("d")]);
    a.refresh().await.unwrap();
    b.refresh().await.unwrap();
    let cold = Database::open(&space, "docs", case.schema.clone())
        .await
        .unwrap();
    for db in [&a, &b, &c, &cold] {
        assert_eq!(db.conflicts(), expected);
        assert_eq!(
            db.query("SELECT id FROM docs", []).unwrap().rows,
            [[text("other")]]
        );
        let through = db.status().through;
        assert_eq!(db.at(through).await.unwrap().conflicts(), expected);
    }
    a.repair(row, std::slice::from_ref(&case.repair))
        .await
        .unwrap();
    desk.flush().await;
    for device in [&phone, &third] {
        device.flush().await;
    }
    for db in [&mut a, &mut b, &mut c] {
        db.refresh().await.unwrap();
    }
    let cold = Database::open(&remote, "docs", case.schema).await.unwrap();
    for db in [&a, &b, &c, &cold] {
        assert!(db.conflicts().is_empty());
        assert_eq!(db.status().rejected, 0);
        let sql = format!("SELECT {} FROM docs WHERE id='d'", case.repair.0);
        assert_eq!(db.query(&sql, []).unwrap().rows, [[case.repair.1.clone()]]);
    }
}

#[test]
fn merged_rows_sqlite_cannot_store_are_repaired_on_every_device() {
    run_local(async {
        for case in unstorable() {
            Box::pin(repair_across_devices(case, false)).await;
        }
    });
}

#[test]
fn unstorable_rows_do_not_depend_on_the_log_order() {
    run_local(async {
        for case in unstorable() {
            Box::pin(repair_across_devices(case, true)).await;
        }
    });
}

struct Tokens(Rc<fsync_server::testing::TestServer>, String);
impl IdTokenSource for Tokens {
    async fn id_token(&self, _fresh: bool) -> Result<String, HostError> {
        Ok(self.0.issue_id_token(&self.1))
    }
}

/// Like a browser, finish a commit without its caller. Once armed, the next
/// commit reports that it is durable and never returns to the client.
struct Detached {
    store: FileStore,
    armed: Rc<RefCell<Option<oneshot::Sender<()>>>>,
}
impl Detached {
    async fn finish(&self) {
        let armed = self.armed.borrow_mut().take();
        if let Some(durable) = armed {
            durable.send(()).unwrap();
            std::future::pending::<()>().await;
        }
    }
}
impl LocalStore for Detached {
    async fn get(&self, table: TableId, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        self.store.get(table, key).await
    }
    async fn scan(
        &self,
        table: TableId,
        start: &[u8],
        end: Option<&[u8]>,
        limit: usize,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, StoreError> {
        self.store.scan(table, start, end, limit).await
    }
    async fn commit(&self, batch: WriteBatch) -> Result<(), StoreError> {
        self.store.commit(batch).await?;
        self.finish().await;
        Ok(())
    }
    async fn blob_put(
        &self,
        kind: BlobKind,
        id: &[u8; 32],
        bytes: &[u8],
    ) -> Result<(), StoreError> {
        self.store.blob_put(kind, id, bytes).await
    }
    async fn commit_blobs(
        &self,
        kind: BlobKind,
        blobs: &[BlobWrite<'_>],
        batch: WriteBatch,
    ) -> Result<(), StoreError> {
        self.store.commit_blobs(kind, blobs, batch).await?;
        self.finish().await;
        Ok(())
    }
    async fn blob_get(&self, kind: BlobKind, id: &[u8; 32]) -> Result<Option<Vec<u8>>, StoreError> {
        self.store.blob_get(kind, id).await
    }
    async fn blob_delete(&self, kind: BlobKind, id: &[u8; 32]) -> Result<(), StoreError> {
        self.store.blob_delete(kind, id).await
    }
    async fn blob_list(&self, kind: BlobKind) -> Result<Vec<[u8; 32]>, StoreError> {
        self.store.blob_list(kind).await
    }
}

/// Start a write and stop waiting for it once the host has saved it.
macro_rules! abandon {
    ($armed:expr, $write:expr) => {{
        let (durable, saved) = oneshot::channel();
        *$armed.borrow_mut() = Some(durable);
        tokio::select! {
            biased;
            _ = $write => panic!("the write returned"),
            result = saved => result.unwrap(),
        }
    }};
}

/// Reopen the same device with a store that can strand its caller.
async fn detached(
    env: &TestEnv,
    d: fsync_e2e::StoppedDevice,
    armed: &Rc<RefCell<Option<oneshot::Sender<()>>>>,
) -> (Sync, fsync_e2e::StoppedDevice) {
    let host = Host::new(
        TamperTransport::new(d.net.clone()),
        Detached {
            store: FileStore::open(d.dir.path()).unwrap(),
            armed: armed.clone(),
        },
        env.clock(0),
    )
    .with_id_tokens(Tokens(env.server.clone(), d.person.email.clone()));
    // Nothing else commits, since the sync loop does not run.
    let sync = Sync::open(env.config(&d.label, &d.opts), host)
        .await
        .unwrap();
    (sync, d)
}

/// A durable write remains visible after the caller loses its callback,
/// even when no other operation forces a refresh of the cached outbox.
async fn write_after_cancellation(rows: usize, unrelated_refresh: bool) {
    let env = TestEnv::default_env().await;
    let d = env
        .account(
            &env.person("cancelled@example.org"),
            "Tab",
            DeviceOpts::http_only(),
        )
        .await;
    let id = d.sync.space("notes").await.unwrap().id();
    d.flush().await;
    let armed = Rc::new(RefCell::new(None));
    let (sync, d) = detached(&env, d.stop().await, &armed).await;
    let space = sync.space_by_id(id).await.unwrap();
    let schema =
        Schema::new("CREATE TABLE n(id INTEGER PRIMARY KEY, body TEXT, a INTEGER, b INTEGER)")
            .column("n", "body", Merge::Text)
            .column("n", "a", Merge::Counter);
    let open = async |space: &Space| Database::open(space, "n", schema.clone()).await.unwrap();
    let first = |db: &Database| {
        db.query("SELECT body,a,b FROM n WHERE id=1", [])
            .unwrap()
            .rows
    };
    let second = |db: &Database| db.query("SELECT b FROM n WHERE id=2", []).unwrap().rows;
    let row = |body: &str, a, b| [[text(body), Value::Integer(a), Value::Integer(b)]];
    // Cancelling an unrelated write makes the client read its outbox again.
    let mut unrelated = Vec::new();
    for _ in 0..2 {
        space.log().append("unrelated", 1, b"").await.unwrap();
        unrelated.push(space.pending().await.unwrap().last().unwrap().intent);
    }

    let mut db = open(&space).await;
    db.execute(
        "WITH RECURSIVE r(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM r WHERE n<?)
         INSERT INTO n SELECT n,'one',0,0 FROM r",
        [rows as i64],
    )
    .await
    .unwrap();
    let mut other = open(&space).await;
    abandon!(
        armed,
        db.execute("UPDATE n SET body='one two',a=a+1 WHERE id=1", [])
    );
    assert_eq!(first(&db), row("one", 0, 0));
    // The next write must not reveal what another handle did.
    other
        .execute("UPDATE n SET b=5 WHERE id=2", [])
        .await
        .unwrap();
    if unrelated_refresh {
        space.cancel_pending(unrelated[0]).await.unwrap();
    }
    db.execute("UPDATE n SET body='zero '||body,a=a+1,b=7 WHERE id=1", [])
        .await
        .unwrap();
    assert_eq!(first(&db), row("zero one two", 2, 7));
    assert_eq!(db.status().pending, 3);
    assert_eq!(second(&db), [[Value::Integer(0)]]);

    // A refresh settles a cancelled write just as well.
    abandon!(armed, db.execute("UPDATE n SET a=a+10 WHERE id=1", []));
    if unrelated_refresh {
        space.cancel_pending(unrelated[1]).await.unwrap();
    }
    db.refresh().await.unwrap();
    assert_eq!(second(&db), [[Value::Integer(5)]]);
    assert_eq!(first(&db), row("zero one two", 12, 7));
    db.execute("UPDATE n SET a=a+100,b=8 WHERE id=1", [])
        .await
        .unwrap();
    drop((db, other, space, sync));

    // Everything saved is present when the device starts again.
    let (sync, _d) = detached(&env, d, &armed).await;
    let cold = open(&sync.space_by_id(id).await.unwrap()).await;
    assert_eq!(cold.status().rejected, 0);
    assert!(cold.conflicts().is_empty());
    assert_eq!(cold.status().transactions, 6);
    assert_eq!(first(&cold), row("zero one two", 112, 8));
    assert_eq!(second(&cold), [[Value::Integer(5)]]);
}

#[test]
fn a_small_write_after_a_cancelled_one_keeps_both() {
    run_local(async {
        write_after_cancellation(3, true).await;
        write_after_cancellation(3, false).await;
    });
}

#[test]
fn a_tracked_write_after_a_cancelled_one_keeps_both() {
    run_local(async {
        write_after_cancellation(200, true).await;
        write_after_cancellation(200, false).await;
    });
}

#[test]
fn a_statement_has_the_same_effect_at_every_database_size() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let d = env
            .account(
                &env.person("sizes@example.org"),
                "Desk",
                DeviceOpts::http_only(),
            )
            .await;
        let space = d.sync.space("sizes").await.unwrap();
        d.flush().await;
        d.net.set_offline(true);
        for (name, link) in [
            ("self", ""),
            // The same loop through a second table.
            (
                "pair",
                "CREATE TABLE d(k TEXT PRIMARY KEY REFERENCES c(k)
                     ON DELETE CASCADE ON UPDATE CASCADE);",
            ),
        ] {
            let up = if link.is_empty() { "c" } else { "d" };
            let schema = Schema::new(format!(
                "CREATE TABLE c(k TEXT PRIMARY KEY, up TEXT REFERENCES {up}(k)
                     ON DELETE SET NULL ON UPDATE CASCADE);
                 {link}"
            ));
            let copy = if link.is_empty() {
                ""
            } else {
                "INSERT INTO d VALUES('k2');"
            };
            let mut expected = None;
            for rows in [100, 127, 128, 200] {
                let mut db = Database::open(&space, &format!("{name}-{rows}"), schema.clone())
                    .await
                    .unwrap();
                db.initialize(&format!(
                    "WITH RECURSIVE r(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM r WHERE n<{})
                     INSERT INTO c(k) SELECT 'k'||n FROM r; {copy}
                     UPDATE c SET up='k2' WHERE k='k3'",
                    rows - copy.len().min(1)
                ))
                .await
                .unwrap();
                assert_eq!(db.status().rows, rows);
                // SQLite rejects the longer loop, for its foreign key alone.
                let result = db
                    .execute("UPDATE OR REPLACE c SET k='k2' WHERE k='k3'", [])
                    .await
                    .map_err(|e| e.to_string());
                assert_eq!(result.is_ok(), link.is_empty(), "{name}: {result:?}");
                let sql = "SELECT k,up FROM c WHERE k<'k4' AND length(k)=2 ORDER BY k";
                let outcome = (result, db.query(sql, []).unwrap());
                assert_eq!(*expected.get_or_insert_with(|| outcome.clone()), outcome);
                let cold = Database::open(&space, &format!("{name}-{rows}"), schema.clone())
                    .await
                    .unwrap();
                let all = "SELECT k,up FROM c ORDER BY k";
                assert_eq!(cold.query(all, []).unwrap(), db.query(all, []).unwrap());
            }
        }
    });
}

/// Small and large databases take different write paths. Neither may show a
/// value that a restarted device would load differently.
#[test]
fn a_negative_zero_is_saved_as_the_value_every_device_stores() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let d = env
            .account(
                &env.person("zero@example.org"),
                "Desk",
                DeviceOpts::http_only(),
            )
            .await;
        let space = d.sync.space("zero").await.unwrap();
        d.flush().await;
        d.net.set_offline(true);
        let schema = Schema::new(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, n INTEGER, r REAL,
             s AS (r||'/'||n) VIRTUAL)",
        );
        for rows in [127, 128] {
            let name = format!("zero-{rows}");
            let mut db = Database::open(&space, &name, schema.clone()).await.unwrap();
            db.initialize(&format!(
                "WITH RECURSIVE r(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM r WHERE n<{rows})
                 INSERT INTO t(id,n,r) SELECT n,0,0 FROM r"
            ))
            .await
            .unwrap();
            // The first does not change a value and the second does.
            db.execute("UPDATE t SET n=n*-1.0, r=r*-1.0 WHERE id=1", [])
                .await
                .unwrap();
            db.execute("UPDATE t SET n=5, r=5 WHERE id=2", [])
                .await
                .unwrap();
            db.execute("UPDATE t SET n=n*-0.0, r=r*-0.0 WHERE id=2", [])
                .await
                .unwrap();
            let cold = Database::open(&space, &name, schema.clone()).await.unwrap();
            for db in [&db, &cold] {
                assert!(db.conflicts().is_empty(), "{rows}: {:?}", db.conflicts());
                assert_eq!(db.status().rows, rows);
                assert_eq!(
                    db.query("SELECT n,typeof(n),s FROM t WHERE id<3", [])
                        .unwrap()
                        .rows,
                    [
                        [Value::Integer(0), text("integer"), text("0.0/0")],
                        [Value::Integer(0), text("integer"), text("0.0/0")]
                    ]
                );
            }
        }
    });
}

/// A member's event can use up the size limit with an encoding that no
/// client produces. Its canonical form is longer than the limit.
#[test]
fn an_oversized_canonical_form_only_rejects_that_event() {
    run_local(async {
        const LIMIT: usize = 64 * 1024 * 1024;
        let env = TestEnv::default_env().await;
        let d = env
            .account(
                &env.person("canonical@example.org"),
                "Desk",
                DeviceOpts::http_only(),
            )
            .await;
        let space = d.sync.space("canonical").await.unwrap();
        d.flush().await;
        d.net.set_offline(true);
        let schema = Schema::new("CREATE TABLE t(id INTEGER PRIMARY KEY, body BLOB)");
        let mut db = Database::open(&space, "large", schema.clone())
            .await
            .unwrap();
        db.batch(
            "WITH RECURSIVE r(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM r WHERE n<256)
             INSERT INTO t SELECT n, CASE n WHEN 9 THEN CAST('MARK' AS BLOB) END FROM r",
        )
        .await
        .unwrap();
        let stream = space.stream("org.fsync.sqlite/large", 1).unwrap();
        let mut events = stream.reader().await.unwrap().read(0, 8).await.unwrap();
        let mut data = events.pop().unwrap().data;
        let find = |data: &[u8], part: &[u8]| {
            data.windows(part.len())
                .position(|w| w == part)
                .expect("known bytes")
        };
        // Leave the last field, a list of 256 changes, without a length.
        let at = find(&data, b"\x63ops\x99\x01\x00") + 4;
        data.splice(at..at + 3, [0x9f]);
        data.push(0xff);
        let at = find(&data, b"\x44MARK");
        let size = LIMIT - data.len();
        let mut blob = vec![0x5a];
        blob.extend((size as u32).to_be_bytes());
        blob.resize(5 + size, 0);
        data.splice(at..at + 5, blob);
        assert_eq!(data.len(), LIMIT);
        stream.append(&data).await.unwrap();
        db.refresh().await.unwrap();
        db.execute("UPDATE t SET body=x'01' WHERE id=1", [])
            .await
            .unwrap();
        let cold = Database::open(&space, "large", schema).await.unwrap();
        for db in [&db, &cold] {
            let [rejected] = db.rejected() else {
                panic!("{:?}", db.rejected());
            };
            assert_eq!(rejected.reason, fsync_sqlite::Rejection::Invalid);
            assert_eq!(rejected.bytes, LIMIT);
            assert_eq!(db.status().rows, 256);
            assert_eq!(
                db.query("SELECT body FROM t WHERE id=1", []).unwrap().rows,
                [[Value::Blob(vec![1])]]
            );
        }
    });
}

/// Running out of memory here cannot decide which transactions are valid.
#[test]
fn replay_retries_a_text_column_after_local_memory_pressure() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let user = env
            .account(
                &env.person("memory@example.org"),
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
        let mut writer = Database::open(&space, "notes", schema.clone())
            .await
            .unwrap();
        writer
            .execute("INSERT INTO n VALUES(1,'before')", [])
            .await
            .unwrap();
        user.flush().await;
        let mut reader = Database::open(&space, "notes", schema).await.unwrap();
        let before = reader.status().through;
        writer
            .execute("UPDATE n SET body='after' WHERE id=1", [])
            .await
            .unwrap();
        user.flush().await;
        let limited = fsync_document::test_memory_budget(64);
        let result = reader.refresh().await;
        drop(limited);
        assert!(
            matches!(result, Err(Error::Document(fsync_document::Error::Memory))),
            "{result:?}"
        );
        assert_eq!(reader.status().through, before);
        assert!(reader.rejected().is_empty());
        assert_eq!(
            reader.query("SELECT body FROM n", []).unwrap().rows,
            [[text("before")]]
        );
        reader.refresh().await.unwrap();
        assert!(reader.rejected().is_empty());
        assert_eq!(
            reader.query("SELECT body FROM n", []).unwrap().rows,
            [[text("after")]]
        );
    });
}
