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
