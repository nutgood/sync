//! Valid edits can merge into a row that SQLite refuses to store. Only that
//! row may leave the projection, whatever kind of error SQLite reports.
use super::*;

struct Case {
    name: &'static str,
    schema: Schema,
    seed: &'static str,
    edits: [&'static str; 2],
    repair: (&'static str, Value),
}

fn cases() -> Vec<Case> {
    let json = |ddl: &str| Schema::new(ddl).column("t", "body", Merge::Text);
    let text = "INSERT INTO t(id,body) VALUES('row','{\"kind\":\"a\"}'),('other','{}')";
    let clear = r#"UPDATE t SET body='{}' WHERE id='row'"#;
    let extend = r#"UPDATE t SET body='{"kind":"a","b":2}' WHERE id='row'"#;
    let repair = || ("body", strv(r#"{"b":2}"#));
    vec![
        Case {
            name: "expression index",
            schema: json(
                "CREATE TABLE t(id TEXT PRIMARY KEY, body TEXT NOT NULL);
                 CREATE INDEX kinds ON t(json_extract(body,'$.kind'))",
            ),
            seed: text,
            edits: [clear, extend],
            repair: repair(),
        },
        Case {
            name: "partial index",
            schema: json(
                "CREATE TABLE t(id TEXT PRIMARY KEY, body TEXT NOT NULL);
                 CREATE INDEX kinds ON t(id) WHERE json_extract(body,'$.kind')='a'",
            ),
            seed: text,
            edits: [clear, extend],
            repair: repair(),
        },
        Case {
            name: "virtual column",
            schema: json(
                "CREATE TABLE t(id TEXT PRIMARY KEY, body TEXT NOT NULL,
                 kind AS (json_extract(body,'$.kind')) VIRTUAL)",
            ),
            seed: text,
            edits: [clear, extend],
            repair: repair(),
        },
        Case {
            name: "virtual foreign key",
            schema: json(
                "CREATE TABLE k(id TEXT PRIMARY KEY);
                 CREATE TABLE t(id TEXT PRIMARY KEY, body TEXT NOT NULL,
                 kind AS (json_extract(body,'$.kind')) REFERENCES k(id)) WITHOUT ROWID",
            ),
            seed: "INSERT INTO k VALUES('a');
                 INSERT INTO t(id,body) VALUES('row','{\"kind\":\"a\"}'),('other','{}')",
            edits: [clear, extend],
            repair: repair(),
        },
        Case {
            name: "check expression",
            schema: json(
                "CREATE TABLE t(id TEXT PRIMARY KEY,
                 body TEXT NOT NULL CHECK(json_type(body)='object'))",
            ),
            seed: text,
            edits: [clear, extend],
            repair: repair(),
        },
        Case {
            name: "integer overflow",
            schema: Schema::new(
                "CREATE TABLE t(id TEXT PRIMARY KEY, n INTEGER NOT NULL CHECK(abs(n)>=0))",
            )
            .column("t", "n", Merge::Counter),
            seed: "INSERT INTO t VALUES('row',0),('other',0)",
            edits: ["UPDATE t SET n=n-4611686018427387904 WHERE id='row'"; 2],
            repair: ("n", Value::Integer(-5)),
        },
        Case {
            name: "large row",
            schema: Schema::new("CREATE TABLE t(id TEXT PRIMARY KEY, a BLOB, b BLOB)"),
            seed: "INSERT INTO t(id) VALUES('row'),('other')",
            edits: [
                "UPDATE t SET a=zeroblob(2500000) WHERE id='row'",
                "UPDATE t SET b=zeroblob(2500000) WHERE id='row'",
            ],
            repair: ("b", Value::Null),
        },
        Case {
            name: "large set",
            schema: Schema::new("CREATE TABLE t(id TEXT PRIMARY KEY, tags TEXT NOT NULL)").column(
                "t",
                "tags",
                Merge::Set,
            ),
            seed: "INSERT INTO t VALUES('row','[]'),('other','[]')",
            edits: [
                "UPDATE t SET tags=json_array(printf('%.*c',2500000,'x')) WHERE id='row'",
                "UPDATE t SET tags=json_array(printf('%.*c',2500000,'y')) WHERE id='row'",
            ],
            repair: ("tags", strv(r#"["z"]"#)),
        },
        Case {
            name: "large generated value",
            schema: Schema::new(
                "CREATE TABLE t(id TEXT PRIMARY KEY, a TEXT DEFAULT '', b TEXT DEFAULT '',
                 c AS (a||a||b||b) VIRTUAL)",
            ),
            seed: "INSERT INTO t(id) VALUES('row'),('other')",
            edits: [
                "UPDATE t SET a=printf('%.*c',1200000,'x') WHERE id='row'",
                "UPDATE t SET b=printf('%.*c',1200000,'y') WHERE id='row'",
            ],
            repair: ("a", strv("short")),
        },
    ]
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn a_merged_row_that_sqlite_cannot_store_is_one_repairable_conflict() {
    for case in cases() {
        let name = case.name;
        let (l, base) = initial(case.schema, case.seed);
        let rows = Projection::build(&l, &base).unwrap().visible.len();
        let a = change(&l, &base, A, case.edits[0]).unwrap();
        let b = change(&l, &base, B, case.edits[1]).unwrap();
        let mut conflicts = Vec::new();
        for order in [[(A, &a[..]), (B, &b[..])], [(B, &b[..]), (A, &a[..])]] {
            let (m, p) = merged(&l, &base, &order);
            assert_eq!(p.visible.len(), rows - 1, "{name}");
            let [Conflict::Constraint { row, values, .. }] = &p.conflicts[..] else {
                panic!("{name}: {:?}", p.conflicts);
            };
            assert_eq!(row.key, [strv("row")], "{name}");
            // The conflict carries the complete merged row.
            let (versions, key) = (&m.rows, row.internal(&l).unwrap());
            let exact = model::values(versions[&key].values().next().unwrap()).unwrap();
            assert_eq!(*values, exact.iter().map(Atom::value).collect::<Vec<_>>());
            assert_eq!(p.export_sqlite(&l).map(|_| ()).ok(), Some(()), "{name}");
            // Other rows remain editable.
            change(&l, &m, B, "DELETE FROM t WHERE id='other'").unwrap();
            let fix = m
                .repair(&l, A, key, std::slice::from_ref(&case.repair))
                .unwrap()
                .encode()
                .unwrap();
            let (_, fixed) = merged(&l, &m, &[(A, &fix)]);
            assert!(fixed.conflicts.is_empty(), "{name}");
            assert_eq!(fixed.visible.len(), rows, "{name}");
            conflicts.push(p.conflicts);
        }
        assert_eq!(conflicts[0], conflicts[1], "{name}");
    }
}

// The stored form of a row can fit while its RETURNING copy, which includes
// the rowid, does not. SQLite must then undo the insert it already made.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn a_row_at_the_length_limit_is_either_visible_or_a_conflict() {
    let limit = 4 * 1024 * 1024;
    let mut seen = [false; 2];
    for slack in 0..24 {
        let (l, m) = initial(
            Schema::new("CREATE TABLE t(id INTEGER PRIMARY KEY, a BLOB, b BLOB)"),
            "INSERT INTO t(id) VALUES(4611686018427387904)",
        );
        let half = limit / 2;
        let a = change(&l, &m, A, &format!("UPDATE t SET a=zeroblob({half})")).unwrap();
        let size = half - slack;
        let b = change(&l, &m, B, &format!("UPDATE t SET b=zeroblob({size})")).unwrap();
        let (_, p) = merged(&l, &m, &[(A, &a), (B, &b)]);
        assert_eq!(p.visible.len() + p.conflicts.len(), 1);
        seen[p.visible.len()] = true;
    }
    assert_eq!(seen, [true, true]);
}

// Uses several copies of 140 MB, so leave it out of the browser suite.
#[cfg(not(target_arch = "wasm32"))]
#[test]
fn concurrent_bulk_inserts_above_the_page_budget_still_open() {
    let l = Layout::compile(&Schema::new(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, body BLOB)",
    ))
    .unwrap();
    let empty = Model::default();
    let insert = |who, from: i64| {
        let sql = format!(
            "WITH RECURSIVE r(n) AS (VALUES({from}) UNION ALL SELECT n+1 FROM r WHERE n<{})
             INSERT INTO t SELECT n, zeroblob(3900000) FROM r",
            from + 11
        );
        change(&l, &empty, who, &sql).unwrap()
    };
    let events = [(A, insert(A, 0)), (B, insert(B, 100)), (A, insert(A, 200))];
    let events = events
        .iter()
        .map(|(who, data)| (*who, &data[..]))
        .collect::<Vec<_>>();
    let (m, p) = merged(&l, &empty, &events);
    assert!(p.conflicts.is_empty());
    assert_eq!(p.visible.len(), 36);
    // Local SQL can edit or shrink this database and not grow it further.
    let grow = change(&l, &m, A, "INSERT INTO t VALUES(-1,zeroblob(3900000))");
    assert!(matches!(grow, Err(Error::Sql(e))
        if e.sqlite_error_code() == Some(rusqlite::ErrorCode::DiskFull)));
    let shrink = change(&l, &m, A, "DELETE FROM t WHERE id<100").unwrap();
    let (m, p) = merged(&l, &m, &[(A, &shrink)]);
    assert_eq!(p.visible.len(), 24);
    change(&l, &m, A, "INSERT INTO t VALUES(-1,zeroblob(3900000))").unwrap();
}

/// A write whose saved copy this handle never saw, followed by another.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn a_forgotten_peer_makes_an_unseen_text_edit_concurrent() {
    let l =
        Layout::compile(
            &Schema::new("CREATE TABLE t(id INTEGER PRIMARY KEY, body TEXT, other INTEGER)")
                .column("t", "body", Merge::Text),
        )
        .unwrap();
    let mut handle = Model::default();
    let seed = change(&l, &handle, A, "INSERT INTO t VALUES(1,'one',0)").unwrap();
    handle.apply_local(&l, A, &seed).unwrap();
    let mut replay = Model::default();
    replay.apply(&l, A, &seed).unwrap();

    let unseen = change(&l, &handle, A, "UPDATE t SET body='one two'").unwrap();
    let next = "UPDATE t SET body='zero one',other=7";
    let stale = change(&l, &handle, A, next).unwrap();
    let mut broken = replay.clone();
    broken.apply(&l, A, &unseen).unwrap();
    assert!(matches!(
        broken.apply(&l, A, &stale),
        Err(Error::Document(_))
    ));

    handle.forget_peers();
    let fresh = change(&l, &handle, A, next).unwrap();
    for order in [
        [(A, &unseen[..]), (A, &fresh[..])],
        [(A, &fresh[..]), (A, &unseen[..])],
    ] {
        let (_, p) = merged(&l, &replay, &order);
        assert_eq!(
            p.db.one("SELECT body,other FROM t", [], true).unwrap().rows,
            [[strv("zero one two"), Value::Integer(7)]]
        );
    }
}

/// Each peer counts towards the lifetime limit of a text cell.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn a_replay_continues_the_text_peers_of_its_handle() {
    let l = Layout::compile(
        &Schema::new("CREATE TABLE t(id INTEGER PRIMARY KEY, body TEXT)").column(
            "t",
            "body",
            Merge::Text,
        ),
    )
    .unwrap();
    let replay = |log: &[(DeviceId, Vec<u8>)], previous: &Model| {
        let mut m = Model::default();
        for (who, data) in log {
            m.apply(&l, *who, data).unwrap();
        }
        m.keep_peers(previous);
        m
    };
    let doc = |m: &Model| {
        let row = m.rows.values().next().unwrap().values().next().unwrap();
        let model::Cell::Text { doc, .. } = &row[1] else {
            panic!()
        };
        (doc.content().text(), doc.content().frontier.len())
    };
    let mut handles = [(A, Model::default()), (B, Model::default())];
    let seed = change(&l, &handles[0].1, A, "INSERT INTO t VALUES(1,'')").unwrap();
    let mut log = vec![(A, seed)];
    let edit = "UPDATE t SET body=body||'x'";
    for _ in 0..50 {
        // Both save before they see the other change.
        let seen = log.clone();
        for (who, model) in &mut handles {
            *model = replay(&seen, model);
            let data = change(&l, model, *who, edit).unwrap();
            model.apply_local(&l, *who, &data).unwrap();
            log.push((*who, data));
        }
    }
    let [(_, a), _] = &mut handles;
    *a = replay(&log, a);
    assert_eq!(doc(a), ("x".repeat(100), 2));

    // The outbox no longer has this write. Its counters are not used again,
    // even if it reaches the log after all.
    let cancelled = change(&l, a, A, edit).unwrap();
    a.apply_local(&l, A, &cancelled).unwrap();
    *a = replay(&log, a);
    let next = change(&l, a, A, edit).unwrap();
    log.extend([(A, next), (A, cancelled)]);
    assert_eq!(doc(&replay(&log, a)), ("x".repeat(102), 3));
}
