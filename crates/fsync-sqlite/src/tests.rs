mod failures;
mod moves;
mod triggers;
mod values;

use super::*;
use crate::model::Atom;
use fsync_client::DeviceId;

const A: DeviceId = DeviceId([1; 16]);
const B: DeviceId = DeviceId([2; 16]);
fn change(layout: &Layout, model: &Model, author: DeviceId, sql: &str) -> Result<Vec<u8>> {
    let p = Projection::build(layout, model)?;
    let (_, delta) = stage(layout, model, &p, author, |tx| tx.batch(sql))?;
    delta.ok_or(Error::InvalidChange)?.encode()
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn memory_native_and_browser() {
    let layout = Layout::compile(&Schema::new(
        "CREATE TABLE demo(id INTEGER PRIMARY KEY,value TEXT NOT NULL)",
    ))
    .unwrap();
    let mut model = Model::default();
    let bytes = change(
        &layout,
        &model,
        A,
        "INSERT INTO demo (value) VALUES ('real SQLite')",
    )
    .unwrap();
    model.apply(&layout, A, &bytes).unwrap();
    let db = Projection::build(&layout, &model).unwrap();
    assert_eq!(
        db.db
            .one("SELECT value FROM demo WHERE id=?", [1], true)
            .unwrap()
            .rows[0][0],
        Value::Text("real SQLite".into())
    );
}

fn merged(layout: &Layout, base: &Model, ops: &[(DeviceId, &[u8])]) -> (Model, Projection) {
    let mut model = base.clone();
    for (who, data) in ops {
        let rev = model.apply(layout, *who, data).unwrap();
        assert_eq!(model.apply(layout, *who, data).unwrap(), rev);
    }
    let p = Projection::build(layout, &model).unwrap();
    (model, p)
}
fn initial(schema: Schema, sql: &str) -> (Layout, Model) {
    let layout = Layout::compile(&schema).unwrap();
    let mut m = Model::default();
    let bytes = change(&layout, &m, A, sql).unwrap();
    m.apply(&layout, A, &bytes).unwrap();
    (layout, m)
}
fn strv(s: &str) -> Value {
    Value::Text(s.to_owned())
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn concurrent_crdts_in_one_atomic_row() {
    let (layout,m)=initial(Schema::new("CREATE TABLE docs(id TEXT PRIMARY KEY, title TEXT, rating INTEGER, tags TEXT, note TEXT, room TEXT, other BLOB) STRICT;")
        .column("docs","rating",Merge::Counter).column("docs","tags",Merge::Set).column("docs","note",Merge::Text),
        r#"INSERT INTO docs VALUES('track','old',10,'["jazz","live"]','🪴 at home','loft',X'00FF')"#);
    let a=change(&layout,&m,A,r#"UPDATE docs SET title='A',rating=rating+3,tags='["jazz","rock"]',note='🪴 outside at home',room='studio'"#).unwrap();
    let b=change(&layout,&m,B,r#"UPDATE docs SET title='B',rating=rating-1,tags='["live","folk"]',note='🪴 at home!',other=x'7C80'"#).unwrap();
    let (model, left) = merged(&layout, &m, &[(A, &a), (B, &b)]);
    let (_, right) = merged(&layout, &m, &[(B, &b), (A, &a)]);
    assert_eq!(left.visible, right.visible);
    assert_eq!(left.conflicts, right.conflicts);
    assert_eq!(
        left.db.one("SELECT * FROM docs", [], true).unwrap().rows[0],
        [
            strv("track"),
            strv("B"),
            Value::Integer(12),
            strv(r#"["folk","rock"]"#),
            strv("🪴 outside at home!"),
            strv("studio"),
            Value::Blob(vec![124, 128])
        ]
    );
    let [
        Conflict::Cell {
            row,
            column,
            alternatives,
        },
    ] = left.conflicts.as_slice()
    else {
        panic!("expected one register conflict")
    };
    assert_eq!(column, "title");
    assert_eq!(alternatives.len(), 2);
    let key = row.internal(&layout).unwrap();
    let bytes = model
        .resolve(&layout, A, key, 1, &strv("B"))
        .unwrap()
        .encode()
        .unwrap();
    let (_, done) = merged(&layout, &model, &[(A, &bytes)]);
    assert!(done.conflicts.is_empty());
    assert_eq!(done.visible, right.visible);
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn causal_reuse_and_concurrent_inserts() {
    let (layout, m) = initial(
        Schema::new("CREATE TABLE users(k INTEGER PRIMARY KEY, data TEXT);"),
        "INSERT INTO users VALUES(1,'old')",
    );
    let remove = change(&layout, &m, A, "DELETE FROM users").unwrap();
    let delayed = change(&layout, &m, B, "UPDATE users SET data='stale'").unwrap();
    let (deleted, _) = merged(&layout, &m, &[(A, &remove)]);
    let reinsert = change(&layout, &deleted, A, "INSERT INTO users VALUES(1,'new')").unwrap();
    let competing = change(
        &layout,
        &deleted,
        B,
        "INSERT INTO users VALUES(1,'competing')",
    )
    .unwrap();
    let (model, view) = merged(
        &layout,
        &m,
        &[(A, &remove), (A, &reinsert), (B, &delayed), (B, &competing)],
    );
    let (_, reverse) = merged(
        &layout,
        &m,
        &[(B, &delayed), (A, &remove), (B, &competing), (A, &reinsert)],
    );
    assert_eq!(view.visible, reverse.visible);
    let [Conflict::Insert { row, alternatives }] = view.conflicts.as_slice() else {
        panic!("missing insert alternatives")
    };
    assert_eq!(alternatives.len(), 2);
    assert_eq!(alternatives[0].1[1], strv("new"));
    let delta = model
        .retain(
            &layout,
            row.internal(&layout).unwrap(),
            Some(alternatives[0].0),
        )
        .unwrap();
    let (_, v) = merged(&layout, &model, &[(A, &delta.encode().unwrap())]);
    assert_eq!(
        v.db.one("SELECT data FROM users", [], true).unwrap().rows[0],
        [strv("new")]
    );
    assert!(v.conflicts.is_empty());
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn constraints_recover_and_dependencies_follow_composite_keys() {
    let schema=Schema::new("CREATE TABLE parent (a TEXT, b INTEGER, nickname TEXT UNIQUE, PRIMARY KEY(b,a)) WITHOUT ROWID;
        CREATE TABLE child(id BLOB PRIMARY KEY,x INTEGER,y TEXT,FOREIGN KEY(x,y) REFERENCES parent(b,a)) WITHOUT ROWID;
        CREATE INDEX by_name ON parent(nickname);
        CREATE VIEW joined AS SELECT child.id,parent.nickname FROM child JOIN parent ON x=b AND y=a;");
    let layout = Layout::compile(&schema).unwrap();
    let start = Model::default();
    let a = change(
        &layout,
        &start,
        A,
        "INSERT INTO parent VALUES('foo',1,'dup'); INSERT INTO child VALUES(x'21',1,'foo')",
    )
    .unwrap();
    let b = change(
        &layout,
        &start,
        B,
        "INSERT INTO parent VALUES('bar',2,'dup'); INSERT INTO child VALUES(x'22',2,'bar')",
    )
    .unwrap();
    let (model, view) = merged(&layout, &start, &[(A, &a), (B, &b)]);
    let (_, reverse) = merged(&layout, &start, &[(B, &b), (A, &a)]);
    assert_eq!(view.visible, reverse.visible);
    assert_eq!(view.conflicts.len(), 2);
    assert_eq!(
        view.db.one("SELECT id FROM joined", [], true).unwrap().rows,
        vec![vec![Value::Blob(vec![33])]]
    );
    let fix = change(
        &layout,
        &model,
        B,
        "UPDATE parent SET nickname='other' WHERE b=1",
    )
    .unwrap();
    let (_, fixed) = merged(&layout, &model, &[(B, &fix)]);
    assert!(fixed.conflicts.is_empty());
    assert_eq!(
        fixed
            .db
            .one("SELECT id FROM joined ORDER BY id", [], true)
            .unwrap()
            .rows
            .len(),
        2
    );
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn views_triggers_generated_columns_and_every_storage_class() {
    let schema = Schema::new(
        r#"CREATE TABLE "weird "" name"("order" INTEGER PRIMARY KEY, val TEXT, size INTEGER GENERATED ALWAYS AS(length(val)) STORED, score REAL, metadata BLOB);
        CREATE TABLE audit(stamp TEXT);
        CREATE TRIGGER record AFTER INSERT ON "weird "" name" BEGIN INSERT INTO audit VALUES (NEW.val); END;
        CREATE VIEW sizes AS SELECT "order",size,score,metadata FROM "weird "" name";"#,
    );
    let (layout, m) = initial(
        schema,
        r#"INSERT INTO "weird "" name" VALUES(9223372036854775807,'α🪴',-0.125,X'001AFF');
        INSERT INTO "weird "" name" VALUES(-9223372036854775808,NULL,1e100,NULL);"#,
    );
    let p = Projection::build(&layout, &m).unwrap();
    let rows =
        p.db.one("SELECT * FROM sizes ORDER BY 1", [], true)
            .unwrap()
            .rows;
    assert_eq!(
        rows[0],
        [
            Value::Integer(i64::MIN),
            Value::Null,
            Value::Real(1e100),
            Value::Null
        ]
    );
    assert_eq!(
        rows[1],
        [
            Value::Integer(i64::MAX),
            Value::Integer(2),
            Value::Real(-0.125),
            Value::Blob(vec![0, 26, 255])
        ]
    );
    assert_eq!(
        p.db.one("SELECT * FROM audit", [], true)
            .unwrap()
            .rows
            .len(),
        2,
        "triggers must run exactly once"
    );
    assert_eq!(p.visible.len(), 4);
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn transaction_rollback_schema_and_authorizer_boundaries() {
    for ddl in [
        "ATTACH ':memory:' AS external; CREATE TABLE x(k)",
        "PRAGMA user_version=5; CREATE TABLE x(k)",
        "CREATE TABLE x(k);INSERT INTO x VALUES(1)",
        "CREATE VIRTUAL TABLE x USING fts5(y)",
    ] {
        assert!(Schema::new(ddl).inspect().is_err(), "{ddl}");
    }
    let (layout, m) = initial(
        Schema::new("CREATE TABLE items(id TEXT PRIMARY KEY, n INTEGER CHECK(n>=0))").column(
            "items",
            "n",
            Merge::Counter,
        ),
        "INSERT INTO items VALUES ('one',1)",
    );
    let p = Projection::build(&layout, &m).unwrap();
    for sql in [
        "UPDATE items SET n=2; UPDATE items SET n=-10",
        "CREATE TABLE other(x INTEGER)",
        "PRAGMA writable_schema=1",
        "ATTACH ':memory:' AS extra",
        "COMMIT",
        "UPDATE items SET n='bad'",
        "INSERT INTO items VALUES (NULL,3)",
    ] {
        assert!(
            stage(&layout, &m, &p, A, |tx| tx.batch(sql)).is_err(),
            "accepted {sql}"
        );
        assert_eq!(
            p.db.one("SELECT n FROM items", [], true).unwrap().rows[0],
            [Value::Integer(1)]
        );
    }
    assert!(p.db.one("DELETE FROM items", [], true).is_err());
    assert!(p.db.one("SELECT 1; SELECT 2", [], true).is_err());
    let bytes = change(&layout, &m, A, "UPDATE items SET n=3").unwrap();
    let mut candidate = m.clone();
    let mut bad = bytes.clone();
    bad.push(0);
    assert!(candidate.apply(&layout, A, &bad).is_err());
    let other = Layout::compile(&Schema::new("CREATE TABLE x(k TEXT)")).unwrap();
    assert!(matches!(
        candidate.apply(&other, A, &bytes),
        Err(Error::SchemaMismatch)
    ));
    assert_eq!(candidate.seen, m.seen);
    assert_eq!(
        Projection::build(&layout, &candidate).unwrap().visible,
        p.visible
    );
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn projection_blockers_cannot_hide_local_writes_without_warning() {
    let schema = Schema::new("CREATE TABLE t(k INTEGER PRIMARY KEY, title TEXT UNIQUE)");
    let layout = Layout::compile(&schema).unwrap();
    let empty = Model::default();
    let a = change(&layout, &empty, A, "INSERT INTO t VALUES(1,'reserved')").unwrap();
    let b = change(&layout, &empty, B, "INSERT INTO t VALUES(2,'reserved')").unwrap();
    let (merged_rows, projection) = merged(&layout, &empty, &[(A, &a), (B, &b)]);
    assert_eq!(projection.visible.len(), 1);
    let (_, Some(delta)) = stage(&layout, &merged_rows, &projection, A, |tx| {
        tx.batch("UPDATE t SET title='free' WHERE k=1; INSERT INTO t VALUES(3,'reserved')")
    })
    .unwrap() else {
        panic!("missing transaction")
    };
    let mut candidate = merged_rows.clone();
    let revision = candidate
        .apply_local(&layout, A, &delta.encode().unwrap())
        .unwrap();
    let projected = Projection::build(&layout, &candidate).unwrap();
    assert!(matches!(
        delta.check_visible(&candidate, &projected, revision),
        Err(Error::Constraint(_))
    ));
    assert_eq!(
        projection.db.one("SELECT k FROM t", [], true).unwrap().rows,
        [[Value::Integer(1)]]
    );
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn counter_overflow_has_an_explicit_repair_and_affinities_are_checked() {
    for (ty, policy) in [
        ("REAL", Merge::Counter),
        ("CHAR(32)", Merge::Counter),
        ("STRING", Merge::Text),
        ("NUMERIC", Merge::Set),
    ] {
        let schema = Schema::new(format!("CREATE TABLE t(k INTEGER PRIMARY KEY, v {ty})"))
            .column("t", "v", policy);
        assert!(matches!(schema.inspect(), Err(Error::Schema(_))));
    }
    let ddl = "CREATE TABLE t(k INTEGER PRIMARY KEY, v INTEGER)";
    assert_eq!(
        Schema::new(ddl).fingerprint(),
        Schema::new(format!("\n{ddl}  \n")).fingerprint()
    );
    let (layout, initial) = initial(
        Schema::new(ddl).column("t", "v", Merge::Counter),
        "INSERT INTO t VALUES(1,0)",
    );
    let a = change(&layout, &initial, A, "UPDATE t SET v=9223372036854775807").unwrap();
    let b = change(&layout, &initial, B, "UPDATE t SET v=1").unwrap();
    let (model, p) = merged(&layout, &initial, &[(A, &a), (B, &b)]);
    assert!(p.visible.is_empty());
    assert_eq!(p.conflicts.len(), 1);
    assert!(matches!(
        change(&layout, &model, B, "INSERT INTO t VALUES(1,12)"),
        Err(Error::Constraint(_))
    ));
    let [Conflict::Constraint { row, .. }] = p.conflicts.as_slice() else {
        panic!()
    };
    let repair = model
        .repair(
            &layout,
            B,
            row.internal(&layout).unwrap(),
            &[("v", Value::Integer(12))],
        )
        .unwrap()
        .encode()
        .unwrap();
    let (_, now) = merged(&layout, &model, &[(B, &repair)]);
    assert!(now.conflicts.is_empty());
    assert_eq!(
        now.db.one("SELECT v FROM t", [], true).unwrap().rows,
        [[Value::Integer(12)]]
    );
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn conflict_tokens_include_the_sql_type_and_the_complete_value() {
    let make = |value| Conflict::Constraint {
        row: RowId::new("items", vec![text_value("one")]),
        values: vec![value],
        reason: "reserved".into(),
    };
    fn text_value(s: &str) -> Value {
        Value::Text(s.to_owned())
    }
    let float = make(Value::Real(3.0));
    let int = make(Value::Integer(3));
    assert_ne!(float.token(), int.token());
    let a = vec![0; 1001];
    let mut b = a.clone();
    b[1000] = 1;
    assert_ne!(make(Value::Blob(a)).token(), make(Value::Blob(b)).token());
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn implicit_rowids_keep_independent_rows_and_bind_delayed_writes_to_their_birth() {
    let layout = Layout::compile(&Schema::new("CREATE TABLE audit(message TEXT)")).unwrap();
    let base = Model::default();
    let a = change(&layout, &base, A, "INSERT INTO audit VALUES('a'),('aa')").unwrap();
    let b = change(&layout, &base, B, "INSERT INTO audit VALUES('b'),('bb')").unwrap();
    let (first, _) = merged(&layout, &base, &[(A, &a)]);
    let follow = change(
        &layout,
        &first,
        A,
        "UPDATE audit SET message='changed' WHERE rowid=1",
    )
    .unwrap();
    let (both, p) = merged(&layout, &base, &[(A, &a), (B, &b), (A, &follow)]);
    let (_, rev) = merged(&layout, &base, &[(B, &b), (A, &a), (A, &follow)]);
    assert_eq!(p.visible, rev.visible);
    assert!(p.conflicts.is_empty());
    assert_eq!(p.visible.len(), 4);
    let query = "SELECT message FROM audit ORDER BY message";
    assert_eq!(
        p.db.one(query, [], true).unwrap().rows,
        ["aa", "b", "bb", "changed"].map(|s| vec![strv(s)])
    );
    let rewrite = change(
        &layout,
        &both,
        A,
        "UPDATE audit SET message=message||'!';DELETE FROM audit WHERE message='bb!'",
    )
    .unwrap();
    let (mut model, after) = merged(&layout, &both, &[(A, &rewrite)]);
    assert_eq!(
        after.db.one(query, [], true).unwrap().rows,
        ["aa!", "b!", "changed!"].map(|s| vec![strv(s)])
    );
    let clear = change(&layout, &model, A, "DELETE FROM audit").unwrap();
    model.apply(&layout, A, &clear).unwrap();
    assert!(model.rows.is_empty());
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn automatic_integer_keys_keep_offline_children_with_their_parent_and_never_reuse() {
    let layout=Layout::compile(&Schema::new("CREATE TABLE places(id INTEGER PRIMARY KEY AUTOINCREMENT, label TEXT);
      CREATE TABLE notes(id INTEGER PRIMARY KEY AUTOINCREMENT,place INTEGER REFERENCES places(id) ON DELETE CASCADE,label TEXT);
      CREATE TABLE plain(id INTEGER PRIMARY KEY DEFAULT -1,payload TEXT);
      CREATE TABLE compound(id INTEGER, at INTEGER,PRIMARY KEY(id,at)) WITHOUT ROWID;")).unwrap();
    assert!(layout.table("places").unwrap().1.autoincrement);
    assert!(layout.table("plain").unwrap().1.integer_key);
    assert!(!layout.table("compound").unwrap().1.integer_key);
    let empty = Model::default();
    let sql = |s: &str| {
        format!(
            "INSERT INTO places(label) VALUES('{s}');INSERT INTO notes(place,label) VALUES(last_insert_rowid(),'{s}');INSERT INTO plain VALUES(fsync_id(),'{s}')"
        )
    };
    let a = change(&layout, &empty, A, &sql("park")).unwrap();
    let b = change(&layout, &empty, B, &sql("lake")).unwrap();
    let (m, p) = merged(&layout, &empty, &[(A, &a), (B, &b)]);
    let (_, q) = merged(&layout, &empty, &[(B, &b), (A, &a)]);
    assert_eq!(p.visible, q.visible);
    assert_eq!(p.visible.len(), 6);
    assert!(p.conflicts.is_empty());
    let query = "SELECT p.label,n.label FROM places p JOIN notes n ON n.place=p.id ORDER BY 1";
    assert_eq!(
        p.db.one(query, [], true).unwrap().rows,
        [
            vec![strv("lake"), strv("lake")],
            vec![strv("park"), strv("park")]
        ]
    );
    let high = "SELECT seq FROM sqlite_sequence WHERE name='places'";
    let seq =
        p.db.conn
            .query_row(high, [], |r| r.get::<_, i64>(0))
            .unwrap();
    let clear = change(&layout, &m, A, "DELETE FROM places").unwrap();
    let (deleted, p) = merged(&layout, &m, &[(A, &clear)]);
    assert_eq!(
        p.db.conn
            .query_row(high, [], |r| r.get::<_, i64>(0))
            .unwrap(),
        seq
    );
    let img = p.export_sqlite(&layout).unwrap();
    let raw = sql::Engine::image(&img).unwrap();
    assert_eq!(
        raw.conn
            .query_row(high, [], |r| r.get::<_, i64>(0))
            .unwrap(),
        seq
    );
    let next = change(&layout, &deleted, A, &sql("new")).unwrap();
    let (_, p) = merged(&layout, &deleted, &[(A, &next)]);
    assert!(
        p.db.conn
            .query_row(high, [], |r| r.get::<_, i64>(0))
            .unwrap()
            > seq
    );
    let mut old =
        sql::Engine::new("CREATE TABLE auto(id INTEGER PRIMARY KEY AUTOINCREMENT)").unwrap();
    old.conn
        .execute_batch("INSERT INTO auto VALUES(77); DELETE FROM auto;")
        .unwrap();
    let image = old.conn.serialize("main").unwrap().to_vec();
    let layout = Layout::compile(&Schema::from_sqlite(&image).unwrap()).unwrap();
    let positions = sequence::read(&old.conn, &layout).unwrap();
    let baseline = model::baseline::encode(&layout, 0, &model::Rows::new(), &positions).unwrap();
    let mut fresh = Model::default();
    fresh.apply_event(&layout, A, 0, &baseline).unwrap();
    let p = Projection::build(&layout, &fresh).unwrap();
    assert_eq!(
        p.db.conn
            .query_row(
                "SELECT seq FROM sqlite_sequence WHERE name='auto'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        77
    );
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn combining_inserts_is_idempotent_and_keeps_late_edits_and_conflicts() {
    let s = Schema::new(
        "CREATE TABLE tracks(id TEXT PRIMARY KEY, title TEXT, plays INTEGER, tags TEXT, note TEXT)",
    )
    .column("tracks", "plays", Merge::Counter)
    .column("tracks", "tags", Merge::Set)
    .column("tracks", "note", Merge::Text);
    let layout = Layout::compile(&s).unwrap();
    let empty = Model::default();
    let add = |actor, title: &str| {
        change(&layout,&empty,actor,&format!(r#"INSERT OR IGNORE INTO tracks VALUES('t','{title}',0,'["{title}"]','{title}');UPDATE tracks SET plays=plays+1"#)).unwrap()
    };
    let a = add(A, "desk");
    let b = add(B, "mobile");
    let (first, _) = merged(&layout, &empty, &[(A, &a)]);
    let late = change(
        &layout,
        &first,
        A,
        "UPDATE tracks SET note=note||'!',plays=plays+2,title='desktop'",
    )
    .unwrap();
    let (both, p) = merged(&layout, &empty, &[(B, &b), (A, &a)]);
    let [Conflict::Insert { row, .. }] = p.conflicts.as_slice() else {
        panic!()
    };
    let key = row.internal(&layout).unwrap();
    let join = both
        .combine(&layout, key.clone())
        .unwrap()
        .encode()
        .unwrap();
    let repeated = both
        .combine(&layout, key.clone())
        .unwrap()
        .encode()
        .unwrap();
    let (combined, once) = merged(&layout, &both, &[(A, &join), (B, &repeated)]);
    assert_eq!(
        once.db
            .one("SELECT plays FROM tracks", [], true)
            .unwrap()
            .rows[0][0],
        Value::Integer(2)
    );
    let (final_model, left) = merged(&layout, &combined, &[(A, &late)]);
    let (_, right) = merged(&layout, &both, &[(A, &late), (B, &repeated), (A, &join)]);
    assert_eq!(left.visible, right.visible);
    assert_eq!(left.conflicts, right.conflicts);
    let [
        Conflict::Cell {
            column,
            alternatives,
            ..
        },
    ] = left.conflicts.as_slice()
    else {
        panic!()
    };
    assert_eq!(column, "title");
    assert_eq!(alternatives.len(), 2);
    assert_eq!(alternatives[0].1, strv("desktop"));
    let r = &left
        .db
        .one("SELECT plays,tags,note FROM tracks", [], true)
        .unwrap()
        .rows[0];
    assert_eq!(r[0], Value::Integer(4));
    assert_eq!(r[1], strv(r#"["desk","mobile"]"#));
    let Value::Text(text) = &r[2] else { panic!() };
    assert!(text.contains("desk!") && text.contains("mobile"));
    let edit = change(
        &layout,
        &final_model,
        B,
        r#"UPDATE tracks SET title='final',tags='["mobile"]',note=note||' after'"#,
    )
    .unwrap();
    let (_, v) = merged(&layout, &final_model, &[(B, &edit)]);
    assert!(v.conflicts.is_empty());
    assert_eq!(
        v.db.one("SELECT title,tags FROM tracks", [], true)
            .unwrap()
            .rows[0],
        [strv("final"), strv(r#"["mobile"]"#)]
    );
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn ignored_rollback_cannot_continue_in_autocommit() {
    let (layout, model) = initial(
        Schema::new("CREATE TABLE t(id TEXT PRIMARY KEY)"),
        "INSERT INTO t VALUES ('original')",
    );
    let view = Projection::build(&layout, &model).unwrap();
    let result = stage(&layout, &model, &view, A, |tx| {
        tx.execute("INSERT INTO t VALUES (?)", ["first"])?;
        assert!(
            tx.batch("INSERT OR ROLLBACK INTO t VALUES ('original')")
                .is_err()
        );
        assert!(tx.execute("INSERT INTO t VALUES (?)", ["after"]).is_err());
        assert!(tx.batch("INSERT INTO t VALUES ('last')").is_err());
        Ok(())
    });
    assert!(matches!(result, Err(Error::Constraint(_))));
    assert_eq!(view.db.read_all(&layout).unwrap(), view.visible);
    let (_, next) = stage(&layout, &model, &view, A, |tx| {
        tx.batch("INSERT INTO t VALUES ('wanted')")
    })
    .unwrap();
    let (_, replayed) = merged(&layout, &model, &[(A, &next.unwrap().encode().unwrap())]);
    assert_eq!(replayed.visible.len(), 2);
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn opposite_insert_selections_reopen_the_conflict_and_never_delete_the_row() {
    let layout = Layout::compile(
        &Schema::new("CREATE TABLE t(id TEXT PRIMARY KEY,title TEXT,n INTEGER)").column(
            "t",
            "n",
            Merge::Counter,
        ),
    )
    .unwrap();
    let empty = Model::default();
    let a = change(&layout, &empty, A, "INSERT INTO t VALUES('k','first',2)").unwrap();
    let b = change(&layout, &empty, B, "INSERT INTO t VALUES('k','second',3)").unwrap();
    let (just_b, _) = merged(&layout, &empty, &[(B, &b)]);
    let late = change(&layout, &just_b, B, "UPDATE t SET title='edited', n=n+7").unwrap();
    let (both, start) = merged(&layout, &empty, &[(A, &a), (B, &b)]);
    let [Conflict::Insert { row, alternatives }] = start.conflicts.as_slice() else {
        panic!()
    };
    let key = row.internal(&layout).unwrap();
    let pick = |m: &Model, i: usize| {
        m.retain(&layout, key.clone(), Some(alternatives[i].0))
            .unwrap()
            .encode()
            .unwrap()
    };
    let first = pick(&both, 0);
    let second = pick(&both, 1);
    let also_first = pick(&both, 0);
    let combine = both
        .combine(&layout, key.clone())
        .unwrap()
        .encode()
        .unwrap();

    let counter = change(&layout, &just_b, B, "UPDATE t SET n=n+1").unwrap();
    for edit in [&late, &counter] {
        let (unseen, left) = merged(&layout, &both, &[(A, &first), (B, edit)]);
        let (_, right) = merged(&layout, &both, &[(B, edit), (A, &first)]);
        assert_eq!(left.visible, right.visible);
        assert_eq!(left.conflicts, right.conflicts);
        assert!(matches!(
            left.conflicts.as_slice(),
            [Conflict::Insert { .. }]
        ));
        // A second, informed decision may hide the edited version.
        let review = pick(&unseen, 0);
        let (_, chosen) = merged(&layout, &unseen, &[(A, &review)]);
        assert!(chosen.conflicts.is_empty());
        assert_eq!(
            chosen.db.one("SELECT title FROM t", [], true).unwrap().rows,
            [[strv("first")]]
        );
    }
    let (opposite, l) = merged(&layout, &both, &[(A, &first), (B, &late), (B, &second)]);
    let (_, r) = merged(&layout, &both, &[(B, &second), (B, &late), (A, &first)]);
    assert_eq!(l.visible, r.visible);
    assert_eq!(l.conflicts, r.conflicts);
    let [
        Conflict::Insert {
            alternatives: choices,
            ..
        },
    ] = l.conflicts.as_slice()
    else {
        panic!()
    };
    assert_eq!(choices.len(), 2);
    assert_eq!(choices[1].1[1], strv("edited"));
    assert_eq!(choices[1].1[2], Value::Integer(10));
    let final_pick = pick(&opposite, 0);
    let (chosen, resolved) = merged(&layout, &opposite, &[(A, &final_pick)]);
    let (_, same) = merged(&layout, &both, &[(A, &first), (B, &also_first)]);
    assert_eq!(resolved.visible, same.visible);
    assert!(resolved.conflicts.is_empty() && same.conflicts.is_empty());
    let remove = change(&layout, &chosen, A, "DELETE FROM t").unwrap();
    let (_, removed) = merged(&layout, &chosen, &[(A, &remove)]);
    assert!(removed.visible.is_empty());
    let (_, l) = merged(&layout, &both, &[(A, &first), (B, &combine), (B, &late)]);
    let (_, r) = merged(&layout, &both, &[(B, &late), (B, &combine), (A, &first)]);
    assert_eq!(l.visible, r.visible);
    assert_eq!(l.conflicts, r.conflicts);
    assert!(matches!(l.conflicts.as_slice(),[Conflict::Cell{column,..}] if column=="title"));
    assert_eq!(
        r.db.one("SELECT n FROM t", [], true).unwrap().rows[0],
        [Value::Integer(12)]
    );

    // A new independent birth must remain visible during every choice.
    let c = DeviceId([3; 16]);
    let fresh = change(&layout, &empty, c, "INSERT INTO t VALUES('k','third',9)").unwrap();
    let (three, third) = merged(&layout, &chosen, &[(c, &fresh)]);
    let [Conflict::Insert { alternatives, .. }] = third.conflicts.as_slice() else {
        panic!()
    };
    assert_eq!(alternatives.len(), 2);
    let keep = three
        .retain(&layout, key, Some(alternatives[1].0))
        .unwrap()
        .encode()
        .unwrap();
    let (_, v) = merged(&layout, &three, &[(c, &keep)]);
    assert!(v.conflicts.is_empty());
    assert_eq!(
        v.db.one("SELECT title FROM t", [], true).unwrap().rows[0],
        [strv("third")]
    );
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn replacing_a_deleted_row_does_not_inherit_its_birth() {
    for (ddl, implicit) in [
        ("CREATE TABLE t(v TEXT)", true),
        ("CREATE TABLE t(id INTEGER PRIMARY KEY,v TEXT)", false),
        (
            "CREATE TABLE t(id BLOB DEFAULT x'77',seq INTEGER DEFAULT 2,v TEXT,PRIMARY KEY(id,seq)) WITHOUT ROWID",
            false,
        ),
    ] {
        let (layout, m) = initial(Schema::new(ddl), "INSERT INTO t(v) VALUES('old')");
        let remove = change(&layout, &m, A, "DELETE FROM t").unwrap();
        let a = change(
            &layout,
            &m,
            A,
            "DELETE FROM t; INSERT INTO t(v) VALUES ('new-a')",
        )
        .unwrap();
        let b = change(
            &layout,
            &m,
            B,
            "DELETE FROM t; INSERT INTO t(v) VALUES ('new-b')",
        )
        .unwrap();
        for events in [[(A, &remove), (B, &b)], [(B, &b), (A, &remove)]] {
            let (_, preserved) = merged(
                &layout,
                &m,
                &events.map(|(author, data)| (author, data.as_slice())),
            );
            assert_eq!(
                preserved.db.one("SELECT v FROM t", [], true).unwrap().rows,
                vec![vec![strv("new-b")]]
            );
        }
        let (_, both) = merged(&layout, &m, &[(A, &a), (B, &b)]);
        let (_, reverse) = merged(&layout, &m, &[(B, &b), (A, &a)]);
        assert_eq!(both.visible, reverse.visible);
        assert_eq!(both.conflicts, reverse.conflicts);
        if implicit {
            assert_eq!(
                both.db
                    .one("SELECT v FROM t ORDER BY v", [], true)
                    .unwrap()
                    .rows,
                vec![vec![strv("new-a")], vec![strv("new-b")]]
            );
            assert!(both.conflicts.is_empty());
        } else {
            assert!(
                matches!(&both.conflicts[..],[Conflict::Insert{alternatives,..}] if alternatives.len()==2)
            );
        }
    }
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn a_rolled_back_replacement_is_not_a_fresh_birth() {
    let (layout,m)=initial(Schema::new("CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT);
      CREATE TRIGGER fail_after AFTER INSERT ON t WHEN new.v='fail' BEGIN SELECT raise(ABORT,'cancel'); END;"),
        "INSERT INTO t VALUES(1,'old')");
    let p = Projection::build(&layout, &m).unwrap();
    let (_, delta) = stage(&layout, &m, &p, A, |tx| {
        assert!(
            tx.batch("INSERT OR REPLACE INTO t VALUES(1,'fail')")
                .is_err()
        );
        tx.batch("UPDATE t SET v='changed'")?;
        Ok(())
    })
    .unwrap();
    let edit = delta.unwrap().encode().unwrap();
    let remove = change(&layout, &m, B, "DELETE FROM t").unwrap();
    let (_, result) = merged(&layout, &m, &[(A, &edit), (B, &remove)]);
    assert!(result.visible.is_empty());
    assert_eq!(
        p.db.one("SELECT count(*) FROM sqlite_temp_schema", [], true)
            .unwrap()
            .rows[0][0],
        Value::Integer(0)
    );
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn ordinary_inserts_do_not_edit_constraint_hidden_rows() {
    for key in ["id INTEGER PRIMARY KEY,", ""] {
        let (layout, start) = initial(Schema::new(format!(
            "CREATE TABLE folders(id TEXT PRIMARY KEY);
             CREATE TABLE notes({key} folder TEXT REFERENCES folders(id) ON DELETE CASCADE, body TEXT);"
        )), "INSERT INTO folders VALUES('work'),('home');
             INSERT INTO notes(folder,body) VALUES('home','one')");
        let a = change(&layout, &start, A, "DELETE FROM folders WHERE id='work'").unwrap();
        let b = change(
            &layout,
            &start,
            B,
            "INSERT INTO notes(folder,body) VALUES('work','private')",
        )
        .unwrap();
        let (hidden, view) = merged(&layout, &start, &[(A, &a), (B, &b)]);
        let [Conflict::Constraint { row, .. }] = view.conflicts.as_slice() else {
            panic!()
        };
        assert_eq!(row.key, [Value::Integer(2)]);
        let repair = hidden
            .repair(
                &layout,
                A,
                row.internal(&layout).unwrap(),
                &[("folder", strv("home"))],
            )
            .unwrap()
            .encode()
            .unwrap();
        let (_, repaired) = merged(&layout, &hidden, &[(A, &repair)]);
        assert!(repaired.conflicts.is_empty());
        assert_eq!(
            repaired
                .db
                .one(
                    "SELECT body FROM notes WHERE folder='home' ORDER BY body",
                    [],
                    true
                )
                .unwrap()
                .rows,
            [[strv("one")], [strv("private")]]
        );
        let insert = "INSERT INTO notes(folder,body) VALUES('home','milk')";
        let mut candidate = hidden.clone();
        let (_, delta) = if key.is_empty() {
            stage(&layout, &hidden, &view, A, |tx| tx.batch(insert)).unwrap()
        } else {
            assert!(matches!(
                change(&layout, &hidden, A, insert),
                Err(Error::Constraint(_))
            ));
            stage(&layout, &hidden, &view, A, |tx| {
                tx.batch("INSERT INTO notes VALUES(3,'home','milk')")
            })
            .unwrap()
        };
        let delta = delta.unwrap();
        let rev = candidate
            .apply_local(&layout, A, &delta.encode().unwrap())
            .unwrap();
        let next = Projection::build(&layout, &candidate).unwrap();
        delta.check_visible(&candidate, &next, rev).unwrap();
        assert_eq!(next.conflicts.len(), 1);
        let restore = change(&layout, &candidate, A, "INSERT INTO folders VALUES('work')").unwrap();
        let (_, after) = merged(&layout, &candidate, &[(A, &restore)]);
        assert!(after.conflicts.is_empty());
        assert_eq!(
            after
                .db
                .one("SELECT body FROM notes ORDER BY body", [], true)
                .unwrap()
                .rows,
            [[strv("milk")], [strv("one")], [strv("private")]]
        );
    }
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn moving_the_displayed_insert_keeps_the_other_choices_at_their_original_key() {
    let layout = Layout::compile(&Schema::new(
        "CREATE TABLE notes(id INTEGER PRIMARY KEY, body TEXT)",
    ))
    .unwrap();
    let empty = Model::default();
    let a = change(&layout, &empty, A, "INSERT INTO notes VALUES(2,'first')").unwrap();
    let b = change(&layout, &empty, B, "INSERT INTO notes VALUES(2,'second')").unwrap();
    let (both, snapshot) = merged(&layout, &empty, &[(A, &a), (B, &b)]);
    assert_eq!(snapshot.conflicts.len(), 1);
    let update = change(&layout, &both, A, "UPDATE notes SET id=3 WHERE id=2").unwrap();
    let (_, moved) = merged(&layout, &both, &[(A, &update)]);
    assert!(moved.conflicts.is_empty());
    assert_eq!(
        moved
            .db
            .one("SELECT * FROM notes ORDER BY id", [], true)
            .unwrap()
            .rows,
        [
            [Value::Integer(2), strv("first")],
            [Value::Integer(3), strv("second")]
        ]
    );
    let remove = change(&layout, &both, B, "DELETE FROM notes").unwrap();
    let (_, removed) = merged(&layout, &both, &[(B, &remove)]);
    assert_eq!(
        removed
            .db
            .one("SELECT * FROM notes", [], true)
            .unwrap()
            .rows,
        [[Value::Integer(2), strv("first")]]
    );
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn deleting_one_member_does_not_destroy_a_concurrent_combination() {
    let layout = Layout::compile(
        &Schema::new("CREATE TABLE t(id INTEGER PRIMARY KEY, n INTEGER, note TEXT)")
            .column("t", "n", Merge::Counter)
            .column("t", "note", Merge::Text),
    )
    .unwrap();
    let empty = Model::default();
    let a = change(&layout, &empty, A, "INSERT INTO t VALUES(2,4,'desk')").unwrap();
    let b = change(&layout, &empty, B, "INSERT INTO t VALUES(2,5,'phone')").unwrap();
    let (one, _) = merged(&layout, &empty, &[(A, &a)]);
    let (other, _) = merged(&layout, &empty, &[(B, &b)]);
    let (both, _) = merged(&layout, &empty, &[(A, &a), (B, &b)]);
    let key = both.rows.keys().next().unwrap().clone();
    let join = both.combine(&layout, key).unwrap().encode().unwrap();
    let late = change(&layout, &one, A, "UPDATE t SET n=n+2, note=note||'!'").unwrap();
    let left_only = change(&layout, &one, A, "DELETE FROM t").unwrap();
    let right_only = change(&layout, &other, B, "DELETE FROM t").unwrap();
    let (joined, first) = merged(&layout, &both, &[(B, &join), (A, &left_only), (A, &late)]);
    let (_, second) = merged(&layout, &both, &[(A, &left_only), (A, &late), (B, &join)]);
    let (_, third) = merged(&layout, &both, &[(A, &late), (A, &left_only), (B, &join)]);
    assert_eq!(first.visible, second.visible);
    assert_eq!(first.visible, third.visible);
    assert!(first.conflicts.is_empty() && second.conflicts.is_empty());
    let v = &first.db.one("SELECT n,note FROM t", [], true).unwrap().rows[0];
    assert_eq!(v[0], Value::Integer(11));
    assert!(matches!(&v[1], Value::Text(note) if note.contains("desk!") && note.contains("phone")));
    let remove_all = change(&layout, &joined, B, "DELETE FROM t").unwrap();
    let (_, removed) = merged(&layout, &joined, &[(B, &remove_all)]);
    assert!(removed.visible.is_empty());
    for order in [
        [(A, &left_only[..]), (B, &right_only[..]), (B, &join[..])],
        [(B, &join[..]), (B, &right_only[..]), (A, &left_only[..])],
    ] {
        assert!(merged(&layout, &both, &order).1.visible.is_empty());
    }
    let replace = change(
        &layout,
        &one,
        A,
        "INSERT OR REPLACE INTO t VALUES (2,8,'new')",
    )
    .unwrap();
    let (_, first) = merged(&layout, &both, &[(A, &replace), (B, &join)]);
    let (_, second) = merged(&layout, &both, &[(B, &join), (A, &replace)]);
    assert_eq!(first.conflicts, second.conflicts);
    assert!(matches!(
        first.conflicts.as_slice(),
        [Conflict::Insert { .. }]
    ));
    let rewrite = change(
        &layout,
        &joined,
        B,
        "INSERT OR REPLACE INTO t VALUES(2,11,'other')",
    )
    .unwrap();
    let (_, rewritten) = merged(&layout, &joined, &[(B, &rewrite)]);
    assert!(rewritten.conflicts.is_empty());
    assert_eq!(
        rewritten
            .db
            .one("SELECT note FROM t", [], true)
            .unwrap()
            .rows,
        [[strv("other")]]
    );
}

#[cfg(not(target_arch = "wasm32"))]
mod convergence;
