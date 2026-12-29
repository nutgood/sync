use super::*;

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn update_triggers_touch_once_and_replacements_still_start_a_new_row() {
    let schema = Schema::new(
        "CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT, edits INTEGER DEFAULT 0, touched TEXT);
         CREATE TRIGGER touch AFTER UPDATE ON notes BEGIN
            UPDATE notes SET edits=edits+1, touched=datetime('now') WHERE id=NEW.id;
         END;"
    );
    let (l, m) = initial(schema, "INSERT INTO notes(id, body) VALUES(1,'first')");
    let update = change(&l, &m, A, "UPDATE notes SET body='revised'").unwrap();
    let (next, p) = merged(&l, &m, &[(A, &update)]);
    assert_eq!(
        p.db.one("SELECT body,edits,touched IS NOT NULL FROM notes", [], true)
            .unwrap()
            .rows,
        [[strv("revised"), Value::Integer(1), Value::Integer(1)]]
    );
    let upsert = change(&l,&next,A,"INSERT INTO notes(id,body) VALUES(1,'again') ON CONFLICT(id) DO UPDATE SET body=excluded.body").unwrap();
    let replaced = change(
        &l,
        &next,
        B,
        "INSERT OR REPLACE INTO notes(id,body) VALUES(1,'new')",
    )
    .unwrap();
    for updates in [
        [(A, &upsert[..]), (B, &replaced[..])],
        [(B, &replaced[..]), (A, &upsert[..])],
    ] {
        let (_, p) = merged(&l, &next, &updates);
        assert!(p.conflicts.is_empty());
        assert_eq!(
            p.db.one("SELECT body,edits,touched FROM notes", [], true)
                .unwrap()
                .rows,
            [[strv("new"), Value::Integer(0), Value::Null]]
        );
    }
}

#[test]
fn replace_does_not_run_user_delete_trigger_with_default_recursion() {
    let (l, m) = initial(
        Schema::new(
            "CREATE TABLE notes (id INTEGER PRIMARY KEY, name TEXT UNIQUE);
         CREATE TABLE gone(id INTEGER PRIMARY KEY);
         CREATE TRIGGER removed AFTER DELETE ON notes BEGIN INSERT INTO gone VALUES(old.id); END;",
        ),
        "INSERT INTO notes VALUES(1,'one'),(2,'two')",
    );
    let replace = change(&l, &m, A, "REPLACE INTO notes VALUES(2,'one')").unwrap();
    let (_, p) = merged(&l, &m, &[(A, &replace)]);
    assert_eq!(
        p.db.one("SELECT id, name FROM notes", [], true)
            .unwrap()
            .rows,
        [[Value::Integer(2), strv("one")]]
    );
    assert!(
        p.db.one("SELECT * FROM gone", [], true)
            .unwrap()
            .rows
            .is_empty()
    );
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn a_delete_or_discard_withdraws_only_the_addressed_insert() {
    for cascade in [" ON DELETE CASCADE", ""] {
        let schema=Schema::new(format!(
            "CREATE TABLE folders(id TEXT PRIMARY KEY);
             CREATE TABLE notes(id INTEGER PRIMARY KEY, folder TEXT REFERENCES folders(id){cascade}, body TEXT)"
        ));
        let (l, base) = initial(schema, "INSERT INTO folders VALUES('home'),('work')");
        let a = change(&l, &base, A, "INSERT INTO notes VALUES(2,'home','desk')").unwrap();
        let b = change(&l, &base, B, "INSERT INTO notes VALUES(2,'work','phone')").unwrap();
        let (both, p) = merged(&l, &base, &[(A, &a), (B, &b)]);
        assert!(matches!(&p.conflicts[..], [Conflict::Insert { .. }]));
        let deletion = change(&l, &both, A, "DELETE FROM notes WHERE body='phone'").unwrap();
        let remove_parent = change(
            &l,
            if cascade.is_empty() { &base } else { &both },
            A,
            "DELETE FROM folders WHERE id='work'",
        )
        .unwrap();
        let mut cases = vec![merged(&l, &both, &[(A, &deletion)]).1];
        let (missing, p) = merged(&l, &both, &[(A, &remove_parent)]);
        if cascade.is_empty() {
            let Some(Conflict::Constraint { row, .. }) = p
                .conflicts
                .iter()
                .find(|c| matches!(c, Conflict::Constraint { .. }))
            else {
                panic!()
            };
            let drop = missing
                .retain(&l, row.internal(&l).unwrap(), None)
                .unwrap()
                .encode()
                .unwrap();
            cases.push(merged(&l, &missing, &[(B, &drop)]).1);
        } else {
            cases.push(p);
        }
        for result in cases {
            assert!(result.conflicts.is_empty());
            assert_eq!(
                result
                    .db
                    .one("SELECT body FROM notes", [], true)
                    .unwrap()
                    .rows,
                [[strv("desk")]]
            );
        }
    }
}

fn both_orders(l: &Layout, m: &Model, a: &str, b: &str, sql: &str, expected: &[Vec<Value>]) {
    let a = change(l, m, A, a).unwrap();
    let b = change(l, m, B, b).unwrap();
    for order in [[(A, &a[..]), (B, &b[..])], [(B, &b[..]), (A, &a[..])]] {
        let (_, p) = merged(l, m, &order);
        assert!(p.conflicts.is_empty(), "{:?}", p.conflicts);
        assert_eq!(p.db.one(sql, [], true).unwrap().rows, expected);
    }
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn a_row_reinserted_by_a_cascade_is_a_new_row() {
    for (action, event, edit, expected) in [
        (
            "ON DELETE CASCADE",
            "DELETE",
            "DELETE FROM parent WHERE k='p'",
            vec![vec![strv("p"), Value::Integer(100)]],
        ),
        // The old row keeps its edits at the new key.
        (
            "ON UPDATE CASCADE",
            "UPDATE",
            "UPDATE parent SET k='q' WHERE k='p'",
            vec![
                vec![strv("p"), Value::Integer(100)],
                vec![strv("q"), Value::Integer(11)],
            ],
        ),
    ] {
        let schema = Schema::new(format!(
            "CREATE TABLE parent(k TEXT PRIMARY KEY, n INTEGER);
             CREATE TABLE child(id INTEGER PRIMARY KEY, k TEXT REFERENCES parent {action});
             CREATE TRIGGER restore AFTER {event} ON child
             BEGIN INSERT INTO parent VALUES(OLD.k,100); END;"
        ))
        .column("parent", "n", Merge::Counter);
        let (l, m) = initial(
            schema,
            "INSERT INTO parent VALUES('p',10); INSERT INTO child VALUES(1,'p')",
        );
        both_orders(
            &l,
            &m,
            edit,
            "UPDATE parent SET n=n+1",
            "SELECT k,n FROM parent ORDER BY k",
            &expected,
        );
    }
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn skipped_and_nested_updates_of_a_referenced_key_keep_each_identity() {
    let ddl = "CREATE TABLE slot(pos INTEGER PRIMARY KEY, n INTEGER);
         CREATE TABLE item(id INTEGER PRIMARY KEY, pos INTEGER REFERENCES slot ON UPDATE CASCADE);";
    // Make room at the new position before the update takes place.
    let shift = "CREATE TRIGGER room BEFORE UPDATE OF pos ON slot
         BEGIN UPDATE slot SET pos=pos+100 WHERE pos=NEW.pos AND pos<>OLD.pos; END;";
    // The cascade of an update moves its row on, or another one away.
    let hop = "CREATE TRIGGER audit AFTER UPDATE ON slot BEGIN SELECT 1; END;
         CREATE TRIGGER hop AFTER UPDATE OF pos ON item WHEN NEW.pos<100
         BEGIN UPDATE slot SET pos=pos+100 WHERE pos=NEW.pos; END;";
    // A row can come and go at the new key before the update.
    let evict = "CREATE TRIGGER room BEFORE UPDATE OF pos ON slot WHEN NEW.pos<>OLD.pos
         BEGIN DELETE FROM slot WHERE pos=NEW.pos; INSERT INTO slot VALUES(NEW.pos,0); END;
         CREATE TRIGGER refill AFTER UPDATE OF pos ON item
         BEGIN INSERT INTO slot VALUES(OLD.pos,0); END;";
    for (trigger, edit, expected) in [
        (
            hop,
            "UPDATE slot SET pos=7 WHERE pos=1",
            vec![[2, 22], [107, 11]],
        ),
        (
            hop,
            "DELETE FROM item WHERE id=2; UPDATE slot SET pos=9 WHERE pos=2;
             UPDATE slot SET pos=2 WHERE pos=1",
            vec![[9, 22], [102, 11]],
        ),
        (
            "",
            "UPDATE OR IGNORE slot SET pos=1 WHERE pos=2; UPDATE slot SET pos=3 WHERE pos=2",
            vec![[1, 11], [3, 22]],
        ),
        (
            "",
            "UPDATE slot SET pos=9 WHERE pos=1; UPDATE slot SET pos=1 WHERE pos=2;
             UPDATE slot SET pos=2 WHERE pos=9",
            vec![[1, 22], [2, 11]],
        ),
        // REPLACE removes the row at the new key without a trigger. The
        // cascade then moves the arriving row on.
        (
            hop,
            "UPDATE OR REPLACE slot SET pos=2 WHERE pos=1",
            vec![[102, 11]],
        ),
        (
            evict,
            "UPDATE OR REPLACE slot SET pos=2 WHERE pos=1",
            vec![[1, 0], [2, 11]],
        ),
        (
            shift,
            "UPDATE slot SET pos=1 WHERE pos=2",
            vec![[1, 22], [101, 11]],
        ),
    ] {
        let schema = Schema::new(format!("{ddl}{trigger}")).column("slot", "n", Merge::Counter);
        let (l, m) = initial(
            schema,
            "INSERT INTO slot VALUES(1,10),(2,20); INSERT INTO item VALUES(1,1),(2,2)",
        );
        both_orders(
            &l,
            &m,
            edit,
            "UPDATE slot SET n=n+pos",
            "SELECT pos,n FROM slot ORDER BY pos",
            &expected
                .into_iter()
                .map(|row| row.map(Value::Integer).to_vec())
                .collect::<Vec<_>>(),
        );
    }
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn moving_a_row_of_a_tree_never_swaps_its_identity_with_its_parent() {
    let table = "CREATE TABLE node(k INTEGER PRIMARY KEY, n INTEGER,
         up INTEGER REFERENCES node ON UPDATE CASCADE ON DELETE SET NULL);";
    for (room, expected) in [
        (
            "UPDATE node SET k=k+100 WHERE k=NEW.k",
            vec![[1, 11], [2, 33], [102, 22]],
        ),
        ("DELETE FROM node WHERE k=NEW.k", vec![[1, 11], [2, 33]]),
    ] {
        let schema = Schema::new(format!(
            "{table} CREATE TRIGGER room BEFORE UPDATE OF k ON node WHEN OLD.k<>NEW.k
             BEGIN {room}; END;"
        ))
        .column("node", "n", Merge::Counter);
        let (l, m) = initial(
            schema,
            "INSERT INTO node VALUES(1,10,NULL),(2,20,1),(3,30,2)",
        );
        both_orders(
            &l,
            &m,
            "UPDATE node SET k=2 WHERE k=3",
            "UPDATE node SET n=n+k",
            "SELECT k,n FROM node ORDER BY k",
            &expected
                .into_iter()
                .map(|row| row.map(Value::Integer).to_vec())
                .collect::<Vec<_>>(),
        );
    }
}
