use super::*;

fn check(l: &Layout, m: &Model, changes: &[(DeviceId, &[u8])], sql: &str, expected: &[Vec<Value>]) {
    let (_, p) = merged(l, m, changes);
    assert!(p.conflicts.is_empty(), "{:?}", p.conflicts);
    assert_eq!(p.db.one(sql, [], true).unwrap().rows, expected);
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn a_move_carries_unseen_edits_and_respects_earlier_selections() {
    let l = Layout::compile(
        &Schema::new("CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, votes INTEGER, body TEXT)")
            .column("t", "votes", Merge::Counter)
            .column("t", "body", Merge::Text),
    )
    .unwrap();
    let empty = Model::default();
    let a = change(&l, &empty, A, "INSERT INTO t VALUES(7,'A',1,'desk')").unwrap();
    let b = change(&l, &empty, B, "INSERT INTO t VALUES(7,'B',2,'phone')").unwrap();
    let (left, _) = merged(&l, &empty, &[(A, &a)]);
    let (right, _) = merged(&l, &empty, &[(B, &b)]);
    let la = change(&l, &left, A, "UPDATE t SET name='new A', body=body||'!'").unwrap();
    let lb = change(
        &l,
        &right,
        B,
        "UPDATE t SET name='new B',votes=votes+3,body=body||'!'",
    )
    .unwrap();
    let (both, p) = merged(&l, &empty, &[(A, &a), (B, &b)]);
    let [Conflict::Insert { row, alternatives }] = &p.conflicts[..] else {
        panic!()
    };
    let choose = both
        .retain(&l, row.internal(&l).unwrap(), Some(alternatives[1].0))
        .unwrap()
        .encode()
        .unwrap();
    let (chosen, _) = merged(&l, &both, &[(A, &choose)]);
    let sql = "SELECT * FROM t ORDER BY id";
    let moved = vec![
        Value::Integer(9),
        strv("new B"),
        Value::Integer(6),
        strv("phone!"),
    ];
    let first = vec![
        Value::Integer(7),
        strv("A"),
        Value::Integer(1),
        strv("desk"),
    ];
    let edited = vec![
        Value::Integer(7),
        strv("new A"),
        Value::Integer(1),
        strv("desk!"),
    ];
    for (base, chosen) in [(&both, false), (&chosen, true)] {
        let mv = change(&l, base, A, "UPDATE t SET id=9,votes=votes+1 WHERE id=7").unwrap();
        for order in [[(A, &mv[..]), (B, &lb[..])], [(B, &lb[..]), (A, &mv[..])]] {
            if !chosen {
                check(&l, base, &order, sql, &[first.clone(), moved.clone()]);
            } else {
                check(&l, base, &order, sql, std::slice::from_ref(&moved));
            }
        }
        for order in [
            [(A, &mv[..]), (B, &lb[..]), (A, &la[..])],
            [(A, &la[..]), (B, &lb[..]), (A, &mv[..])],
        ] {
            check(&l, base, &order, sql, &[edited.clone(), moved.clone()]);
        }
    }
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn swapping_keys_keeps_a_counter_and_text_on_their_original_rows() {
    let (l, m) = initial(
        Schema::new("CREATE TABLE t(pos INTEGER PRIMARY KEY,name TEXT,n INTEGER)").column(
            "t",
            "n",
            Merge::Counter,
        ),
        "INSERT INTO t VALUES(1,'milk',1),(2,'eggs',100)",
    );
    let a = change(
        &l,
        &m,
        A,
        "UPDATE t SET pos=-1 WHERE pos=1;
        UPDATE t SET pos=1 WHERE pos=2;UPDATE t SET pos=2 WHERE pos=-1",
    )
    .unwrap();
    let b = change(&l, &m, B, "UPDATE t SET n=n+5,name='oat milk' WHERE pos=1").unwrap();
    for order in [[(A, &a[..]), (B, &b[..])], [(B, &b[..]), (A, &a[..])]] {
        check(
            &l,
            &m,
            &order,
            "SELECT * FROM t ORDER BY pos",
            &[
                vec![Value::Integer(1), strv("eggs"), Value::Integer(100)],
                vec![Value::Integer(2), strv("oat milk"), Value::Integer(6)],
            ],
        );
    }
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn cascaded_keys_and_their_parent_both_keep_concurrent_edits() {
    let (l, m) = initial(
        Schema::new(
            "CREATE TABLE album(name TEXT PRIMARY KEY,notes TEXT);
         CREATE TABLE track(album TEXT REFERENCES album ON UPDATE CASCADE,no INT,title TEXT,
             PRIMARY KEY(album,no)) WITHOUT ROWID",
        ),
        "INSERT INTO album VALUES('x','');INSERT INTO track VALUES('x',1,'one')",
    );
    let a = change(&l, &m, A, "UPDATE album SET name='y'").unwrap();
    let b = change(
        &l,
        &m,
        B,
        "UPDATE track SET title='edited';UPDATE album SET notes='notes'",
    )
    .unwrap();
    for order in [[(A, &a[..]), (B, &b[..])], [(B, &b[..]), (A, &a[..])]] {
        check(
            &l,
            &m,
            &order,
            "SELECT name,notes,no,title FROM track JOIN album ON album=name",
            &[vec![
                strv("y"),
                strv("notes"),
                Value::Integer(1),
                strv("edited"),
            ]],
        );
    }
}

#[test]
fn moving_a_row_does_not_resolve_unrelated_cell_conflicts() {
    let (l, m) = initial(
        Schema::new("CREATE TABLE t(id TEXT PRIMARY KEY,name TEXT)"),
        "INSERT INTO t VALUES('x','old')",
    );
    let a = change(&l, &m, A, "UPDATE t SET name='A'").unwrap();
    let b = change(&l, &m, B, "UPDATE t SET name='B'").unwrap();
    let (both, p) = merged(&l, &m, &[(A, &a), (B, &b)]);
    let [Conflict::Cell { alternatives, .. }] = &p.conflicts[..] else {
        panic!()
    };
    let mv = change(&l, &both, A, "UPDATE t SET id='y'").unwrap();
    let (_, p) = merged(&l, &both, &[(A, &mv)]);
    let [
        Conflict::Cell {
            row,
            alternatives: after,
            ..
        },
    ] = &p.conflicts[..]
    else {
        panic!()
    };
    assert_eq!(row.key, [strv("y")]);
    assert_eq!(alternatives, after);
}

#[test]
fn composite_key_races_expose_whole_addresses_and_resolve_without_cloning_rows() {
    let (l, m) = initial(
        Schema::new("CREATE TABLE t(k INT,region TEXT,name TEXT,PRIMARY KEY(region,k))"),
        "INSERT INTO t VALUES(1,'sky','bird')",
    );
    let a = change(&l, &m, A, "UPDATE t SET region='desk',k=7").unwrap();
    let b = change(&l, &m, B, "UPDATE t SET region='phone',k=9").unwrap();
    let (both, x) = merged(&l, &m, &[(A, &a), (B, &b)]);
    let (_, y) = merged(&l, &m, &[(B, &b), (A, &a)]);
    assert_eq!(x.conflicts, y.conflicts);
    assert_eq!(x.visible.len(), 1);
    let [Conflict::Key { row, alternatives }] = &x.conflicts[..] else {
        panic!()
    };
    assert_eq!(alternatives[0].1, [strv("desk"), Value::Integer(7)]);
    assert_eq!(alternatives[1].1, [strv("phone"), Value::Integer(9)]);
    for (revision, address) in alternatives {
        let pick = both
            .resolve_key(&l, row.internal(&l).unwrap(), *revision)
            .unwrap()
            .encode()
            .unwrap();
        check(
            &l,
            &both,
            &[(A, &pick)],
            "SELECT region,k FROM t",
            std::slice::from_ref(address),
        );
    }
}

#[test]
fn same_transaction_births_that_meet_after_moves_remain_independent() {
    let (l, m) = initial(
        Schema::new("CREATE TABLE t(id INTEGER PRIMARY KEY,name TEXT,n INT)").column(
            "t",
            "n",
            Merge::Counter,
        ),
        "INSERT INTO t VALUES(1,'milk',1),(2,'eggs',100)",
    );
    let a = change(&l, &m, A, "UPDATE t SET id=3 WHERE id=1").unwrap();
    let b = change(&l, &m, B, "UPDATE t SET id=3 WHERE id=2").unwrap();
    let (both, x) = merged(&l, &m, &[(A, &a), (B, &b)]);
    let (_, y) = merged(&l, &m, &[(B, &b), (A, &a)]);
    assert_eq!(x.conflicts, y.conflicts);
    let [Conflict::Insert { row, alternatives }] = &x.conflicts[..] else {
        panic!()
    };
    assert_ne!(alternatives[0].0, alternatives[1].0);
    let join = both
        .combine(&l, row.internal(&l).unwrap())
        .unwrap()
        .encode()
        .unwrap();
    let late = change(&l, &m, B, "UPDATE t SET n=n+8 WHERE id=2").unwrap();
    for order in [
        [(A, &join[..]), (B, &late[..])],
        [(B, &late[..]), (A, &join[..])],
    ] {
        let (_, p) = merged(&l, &both, &order);
        assert_eq!(
            p.db.one("SELECT id,n FROM t", [], true).unwrap().rows,
            [[Value::Integer(3), Value::Integer(109)]]
        );
        assert!(matches!(p.conflicts.as_slice(), [Conflict::Cell { .. }]));
    }
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn a_transaction_refilling_a_contested_key_reads_its_own_write() {
    let c = DeviceId([3; 16]);
    // A always sorts below B and C. This makes the prior random failure
    // deterministic even when nonce generation changes.
    for initial_rows in [
        "INSERT INTO s VALUES('other','o')",
        "INSERT INTO s VALUES('other','o'),('theme','zero')",
    ] {
        let (l, m) = initial(
            Schema::new("CREATE TABLE s(k TEXT PRIMARY KEY, v TEXT)"),
            initial_rows,
        );
        let b = change(&l, &m, B, "REPLACE INTO s VALUES('theme','b')").unwrap();
        let other = change(&l, &m, c, "REPLACE INTO s VALUES('theme','c')").unwrap();
        let (both, p) = merged(&l, &m, &[(c, &other), (B, &b)]);
        assert!(matches!(&p.conflicts[..], [Conflict::Insert { .. }]));
        let (one, _) = merged(&l, &m, &[(B, &b)]);
        let late = change(&l, &one, B, "UPDATE s SET v='unseen' WHERE k='theme'").unwrap();
        for script in [
            "INSERT OR REPLACE INTO s VALUES('theme','new') RETURNING v",
            "DELETE FROM s WHERE k='theme'; INSERT INTO s VALUES('theme','new') RETURNING v",
            "DELETE FROM s WHERE k='theme'; UPDATE s SET k='theme',v='new' WHERE k='other' RETURNING v",
            "UPDATE OR REPLACE s SET k='theme',v='new' WHERE k='other' RETURNING v",
        ] {
            let (result, delta) = stage(&l, &both, &p, A, |tx| tx.batch(script)).unwrap();
            let delta = delta.unwrap();
            let bytes = delta.encode().unwrap();
            let mut candidate = both.clone();
            let rev = candidate.apply_local(&l, A, &bytes).unwrap();
            let view = Projection::build(&l, &candidate).unwrap();
            delta.check_visible(&candidate, &view, rev).unwrap();
            assert_eq!(result.rows, [[strv("new")]]);
            assert!(view.conflicts.is_empty(), "{script}: {:?}", view.conflicts);
            let read = "SELECT v FROM s WHERE k='theme'";
            assert_eq!(view.db.one(read, [], true).unwrap().rows, result.rows);
            let next = change(&l, &candidate, A, "UPDATE s SET v=v||'!' WHERE k='theme'").unwrap();
            check(
                &l,
                &both,
                &[(A, &bytes), (A, &next)],
                read,
                &[vec![strv("new!")]],
            );
            // The other insert was only set aside. An unseen change to
            // that row brings it back for review in either delivery order.
            for order in [
                [(A, &bytes[..]), (B, &late[..])],
                [(B, &late[..]), (A, &bytes[..])],
            ] {
                let (_, r) = merged(&l, &both, &order);
                let [Conflict::Insert { alternatives, .. }] = &r.conflicts[..] else {
                    panic!("{script}: {:?}", r.conflicts);
                };
                assert_eq!(alternatives.len(), 2);
                assert_eq!(alternatives[0].1[1], strv("new"));
                assert_eq!(alternatives[1].1[1], strv("unseen"));
            }
        }
    }
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn a_concurrent_combination_follows_the_moved_member() {
    let l = Layout::compile(
        &Schema::new("CREATE TABLE counts(k INTEGER PRIMARY KEY, n INTEGER)").column(
            "counts",
            "n",
            Merge::Counter,
        ),
    )
    .unwrap();
    let empty = Model::default();
    let a = change(&l, &empty, A, "INSERT INTO counts VALUES(7,2)").unwrap();
    let b = change(&l, &empty, B, "INSERT INTO counts VALUES(7,5)").unwrap();
    let (both, _) = merged(&l, &empty, &[(A, &a), (B, &b)]);
    let join = both
        .combine(&l, both.rows.keys().next().unwrap().clone())
        .unwrap()
        .encode()
        .unwrap();
    let mv = change(&l, &both, B, "UPDATE counts SET k=9 WHERE k=7").unwrap();
    for order in [
        [(A, &join[..]), (B, &mv[..])],
        [(B, &mv[..]), (A, &join[..])],
    ] {
        check(
            &l,
            &both,
            &order,
            "SELECT * FROM counts",
            &[vec![Value::Integer(9), Value::Integer(7)]],
        );
    }
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn shifting_contested_addresses_keeps_unmatched_rows_available() {
    let (l, base) = initial(
        Schema::new("CREATE TABLE s(k INT PRIMARY KEY, n INTEGER)").column(
            "s",
            "n",
            Merge::Counter,
        ),
        "INSERT INTO s VALUES(1,10)",
    );
    let c = DeviceId([3; 16]);
    let b = change(&l, &base, B, "INSERT INTO s VALUES(2,20)").unwrap();
    let third = change(&l, &base, c, "INSERT INTO s VALUES(2,30)").unwrap();
    let (both, _) = merged(&l, &base, &[(B, &b), (c, &third)]);
    // Even with lower revision order, A's row should move from 1 to 2
    // and remain the target of the next write. Keep B's 20 up for review.
    let shift = change(&l, &both, A, "UPDATE s SET k=-k-1; UPDATE s SET k=-k").unwrap();
    let (m, p) = merged(&l, &both, &[(A, &shift)]);
    let sql = "SELECT k,n FROM s ORDER BY k";
    let i = Value::Integer;
    assert_eq!(
        p.db.one(sql, [], true).unwrap().rows,
        [[i(2), i(10)], [i(3), i(30)]]
    );
    let inc = change(&l, &m, A, "UPDATE s SET n=n+1 WHERE k=2").unwrap();
    let (m, p) = merged(&l, &m, &[(A, &inc)]);
    let [Conflict::Insert { row, alternatives }] = &p.conflicts[..] else {
        panic!()
    };
    assert_eq!(alternatives[0].1, [i(2), i(20)]);
    assert_eq!(alternatives[1].1, [i(2), i(11)]);
    let key = row.internal(&l).unwrap();
    let drop = m.retain(&l, key.clone(), None).unwrap().encode().unwrap();
    check(
        &l,
        &m,
        &[(A, &drop)],
        sql,
        &[vec![i(2), i(20)], vec![i(3), i(30)]],
    );
    let join = m.combine(&l, key).unwrap().encode().unwrap();
    check(
        &l,
        &m,
        &[(A, &join)],
        sql,
        &[vec![i(2), i(31)], vec![i(3), i(30)]],
    );
}
