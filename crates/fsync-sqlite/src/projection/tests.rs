//! Projection invariants on the same bundled SQLite in native and browser builds.
use super::*;
use crate::{Merge, Schema, stage};
use fsync_client::DeviceId;

const A: DeviceId = DeviceId([3; 16]);
const B: DeviceId = DeviceId([4; 16]);

// Each INSERT is valid on a separate branch. Their union represents concurrent
// inserts and parent deletions that SQLite could not accept in a single script.
fn union(layout: &Layout, statements: &[&str]) -> Model {
    let mut rows = Rows::new();
    for statement in statements {
        let db = scratch(layout).unwrap();
        db.conn.execute_batch(statement).unwrap();
        rows.extend(db.read_all(layout).unwrap());
    }
    from_rows(layout, &rows)
}

fn from_rows(layout: &Layout, rows: &Rows) -> Model {
    let mut model = Model::default();
    let event = model
        .diff(layout, A, &Rows::new(), rows)
        .unwrap()
        .unwrap()
        .encode()
        .unwrap();
    model.apply(layout, A, &event).unwrap();
    model
}

fn query(view: &Projection, sql: &str) -> Vec<Vec<Value>> {
    view.db.one(sql, [], true).unwrap().rows
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn export_contains_only_visible_rows_and_never_replays_triggers() {
    let layout = Layout::compile(&Schema::new(
        "CREATE TABLE owner(id INTEGER PRIMARY KEY);
         CREATE TABLE entry(id INTEGER PRIMARY KEY AUTOINCREMENT, owner INTEGER REFERENCES owner, body TEXT);
         CREATE TABLE audit(body TEXT);
         CREATE TRIGGER audit_entry AFTER INSERT ON entry BEGIN INSERT INTO audit VALUES (new.body); END;",
    )).unwrap();
    let model = union(
        &layout,
        &["INSERT INTO owner VALUES(4);
         INSERT INTO entry VALUES (5,4,'visible payload'),(90,7,'private orphan marker');
         INSERT INTO audit VALUES ('recorded once');"],
    );
    let view = Projection::build(&layout, &model).unwrap();
    assert_eq!(view.conflicts.len(), 1);
    view.db
        .conn
        .execute_batch(
            "PRAGMA secure_delete=OFF;
         BEGIN;
         INSERT INTO entry VALUES(91,4,'uncommitted marker');
         ROLLBACK;",
        )
        .unwrap();
    let bytes = view.export_sqlite(&layout).unwrap();
    for marker in ["private orphan marker", "uncommitted marker"] {
        assert!(!bytes.windows(marker.len()).any(|w| w == marker.as_bytes()));
    }
    assert!(bytes.windows(15).any(|w| w == b"visible payload"));
    let restored = Engine::image(&bytes).unwrap();
    assert_eq!(restored.read_all(&layout).unwrap(), view.visible);
    restored.validate_foreign_keys().unwrap();
    let seq: i64 = restored
        .conn
        .query_row(
            "SELECT seq FROM sqlite_sequence WHERE name='entry'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(seq, 5, "an orphan must not reserve IDs in the export");
    assert_eq!(
        query(&view, "SELECT count(*) FROM audit"),
        [[Value::Integer(1)]]
    );
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn retry_unique_losers_after_removing_orphans_and_retain_their_children() {
    let layout = Layout::compile(&Schema::new(
        "CREATE TABLE owner(k INTEGER PRIMARY KEY);
         CREATE TABLE seat(id INTEGER PRIMARY KEY, code TEXT UNIQUE COLLATE NOCASE,
             owner_id INTEGER REFERENCES owner ON DELETE CASCADE);
         CREATE TABLE ticket(k TEXT PRIMARY KEY, seat_id INTEGER REFERENCES seat(id) ON DELETE CASCADE)
             WITHOUT ROWID;
         CREATE TABLE removed(k TEXT);
         CREATE TRIGGER notice AFTER DELETE ON ticket BEGIN INSERT INTO removed VALUES(old.k); END;",
    )).unwrap();
    let statements = [
        "INSERT INTO owner VALUES(3); INSERT INTO seat VALUES (1,'AA',1);",
        "INSERT INTO seat VALUES (2,'aA',2); INSERT INTO ticket VALUES('old',1);",
        "INSERT INTO seat VALUES (3,'Aa',3); INSERT INTO ticket VALUES('reserved',3);",
        "INSERT INTO seat VALUES (4,'aa',3);",
    ];
    let view = Projection::build(&layout, &union(&layout, &statements)).unwrap();
    let mut reverse = statements;
    reverse.reverse();
    let reversed = Projection::build(&layout, &union(&layout, &reverse)).unwrap();
    assert_eq!(reversed.visible, view.visible);
    assert_eq!(reversed.conflicts, view.conflicts);
    assert_eq!(view.conflicts.len(), 4);
    assert_eq!(query(&view, "SELECT id FROM seat"), [[Value::Integer(3)]]);
    assert_eq!(
        query(&view, "SELECT k FROM ticket"),
        [[Value::Text("reserved".into())]]
    );
    assert_eq!(view.visible.len(), 3);
    // No cascades or trigger writes during replay. Both return for user SQL.
    assert!(query(&view, "SELECT k FROM removed").is_empty());
    view.db
        .one("DELETE FROM owner WHERE k=3", [], false)
        .unwrap();
    assert!(query(&view, "SELECT id FROM seat").is_empty());
    assert!(query(&view, "SELECT k FROM ticket").is_empty());
    assert_eq!(
        query(&view, "SELECT k FROM removed"),
        [[Value::Text("reserved".into())]]
    );
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn mutually_blocking_parents_converge_and_keep_valid_cycles() {
    let layout = Layout::compile(&Schema::new(
        "CREATE TABLE item(id INTEGER PRIMARY KEY, code TEXT UNIQUE,
         parent INTEGER REFERENCES item(id) DEFERRABLE INITIALLY DEFERRED);",
    ))
    .unwrap();
    let model = union(
        &layout,
        &[
            "INSERT INTO item VALUES (1,'A',4),(3,'B',2),(5,'C',6),(7,'D',7);",
            "INSERT INTO item VALUES (2,'A',3),(4,'B',1),(6,'C',5);",
        ],
    );
    let view = Projection::build(&layout, &model).unwrap();
    // Either (1,4) or (2,3) is a valid cycle. The earlier key has priority.
    // (5,6) cannot coexist and neither can satisfy its own missing reference.
    assert_eq!(
        query(&view, "SELECT id FROM item ORDER BY id"),
        [
            [Value::Integer(1)],
            [Value::Integer(4)],
            [Value::Integer(7)]
        ]
    );
    assert_eq!(view.conflicts.len(), 4);
    for conflict in view.conflicts {
        let Conflict::Constraint { row, .. } = conflict else {
            panic!("row constraint expected");
        };
        assert!(!view.visible.contains_key(&row.internal(&layout).unwrap()));
    }
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn parent_unblocked_by_a_cascade_can_restore_its_original_child() {
    let layout = Layout::compile(&Schema::new(
        "CREATE TABLE parent(id INTEGER PRIMARY KEY, code TEXT UNIQUE, kid INTEGER REFERENCES child);
         CREATE TABLE child(id INTEGER PRIMARY KEY, parent INTEGER REFERENCES parent);",
    )).unwrap();
    // Parent 1 hides 2, child 3 needs parent 2 and parent 1 needs child 3.
    let model = union(
        &layout,
        &[
            "INSERT INTO parent VALUES(1,'x',3); INSERT INTO child VALUES(3,2);",
            "INSERT INTO parent VALUES(2,'x',NULL);",
        ],
    );
    let view = Projection::build(&layout, &model).unwrap();
    assert_eq!(view.conflicts.len(), 1);
    assert_eq!(query(&view, "SELECT id FROM parent"), [[Value::Integer(2)]]);
    assert_eq!(query(&view, "SELECT id FROM child"), [[Value::Integer(3)]]);
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn independently_valid_text_edits_can_merge_into_numeric_text() {
    let mut layout = Layout::compile(&Schema::new(
        "CREATE TABLE notes(id INTEGER PRIMARY KEY, body NUMERIC UNIQUE);",
    ))
    .unwrap();
    // Modern schema validation rejects this combination. Exercise a legacy
    // layout directly to ensure projection still isolates the affected row.
    layout.tables[0].columns[1].merge = Merge::Text;
    let model = union(
        &layout,
        &["INSERT INTO notes VALUES(1,'A13B'),(2,'unchanged');"],
    );
    let base = Projection::build(&layout, &model).unwrap();
    let update = |device, text: &str| {
        let (_, op) = stage(&layout, &model, &base, device, |tx| {
            tx.execute("UPDATE notes SET body=? WHERE id=1", [text])
        })
        .unwrap();
        op.unwrap().encode().unwrap()
    };
    let left = update(A, "13B");
    let right = update(B, "A13");
    for order in [[(A, &left), (B, &right)], [(B, &right), (A, &left)]] {
        let mut merged = model.clone();
        for (device, event) in order {
            merged.apply(&layout, device, event).unwrap();
        }
        let view = Projection::build(&layout, &merged).unwrap();
        assert_eq!(
            query(&view, "SELECT body FROM notes"),
            [[Value::Text("unchanged".into())]]
        );
        let [
            Conflict::Constraint {
                row,
                values,
                reason,
            },
        ] = view.conflicts.as_slice()
        else {
            panic!("expected a recoverable row constraint");
        };
        assert_eq!(row.key, [Value::Integer(1)]);
        assert_eq!(values, &[Value::Integer(1), Value::Text("13".into())]);
        assert!(reason.contains("affinity"));
    }
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn coercion_of_a_key_and_rowid_type_mismatch_are_row_local() {
    let layout = Layout::compile(&Schema::new(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT UNIQUE);",
    ))
    .unwrap();
    let mut rows = Rows::new();
    for (id, name) in [
        (Atom::Text("02".into()), "released"),
        (Atom::Text("unknown".into()), "invalid"),
        (Atom::Integer(3), "valid"),
    ] {
        let cells = vec![id, Atom::Text(name.into())];
        rows.insert(layout.tables[0].key(0, &cells).unwrap(), cells);
    }
    let view = Projection::build(&layout, &from_rows(&layout, &rows)).unwrap();
    assert_eq!(view.conflicts.len(), 2);
    assert_eq!(query(&view, "SELECT id FROM t"), [[Value::Integer(3)]]);
}
