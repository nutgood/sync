//! The two SQLite builds store a few numbers differently. A row must have
//! the same values, and be visible, on whichever device loads it.
use super::*;

const LOW: f64 = -9_223_372_036_854_775_808.0;

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn signed_zeros_and_the_lowest_integer_survive_a_replay() {
    let (l, m) = initial(
        Schema::new("CREATE TABLE t(id INTEGER PRIMARY KEY, i INTEGER, n NUMERIC, r REAL, x)"),
        "INSERT INTO t VALUES(1,0,0,0,0),(2,7,7,7,7)",
    );
    let int = Value::Integer;
    let real = Value::Real;
    let min = || int(i64::MIN);
    for (sql, expected) in [
        (
            "UPDATE t SET i=-0.0, n=-0.0, r=-0.0, x=-0.0 WHERE id=2",
            [int(0), int(0), real(0.0), real(0.0)],
        ),
        (
            "UPDATE t SET i=i*-0.0, n=n*-0.0, r=r*-0.0, x=x*-0.0 WHERE id=2",
            [int(0), int(0), real(0.0), real(0.0)],
        ),
        (
            "UPDATE t SET i=-9223372036854775808.0, n=-9223372036854775808.0,
             r=-9223372036854775808.0, x=-9223372036854775808.0 WHERE id=2",
            [min(), min(), real(LOW), real(LOW)],
        ),
        (
            "UPDATE t SET n='-9223372036854775900.0', r=9223372036854775807, x=1 WHERE id=2",
            [int(7), min(), real(-LOW), int(1)],
        ),
        (
            "UPDATE t SET n=-9e999, r=9e999, x=9e999 WHERE id=2",
            [
                int(7),
                real(f64::NEG_INFINITY),
                real(f64::INFINITY),
                real(f64::INFINITY),
            ],
        ),
        (
            "UPDATE t SET n=9223372036854775808.0, r=9e999-9e999, x=-9e999 WHERE id=2",
            [int(7), real(-LOW), Value::Null, real(f64::NEG_INFINITY)],
        ),
    ] {
        let edit = change(&l, &m, B, sql).unwrap();
        let (_, p) = merged(&l, &m, &[(B, &edit)]);
        assert!(p.conflicts.is_empty(), "{sql}: {:?}", p.conflicts);
        let rows = p.db.one("SELECT i,n,r,x FROM t WHERE id=2", [], true);
        assert_eq!(rows.unwrap().rows, [expected], "{sql}");
    }
    // Neither storage form of an unchanged value is an edit.
    let same = "UPDATE t SET i=i*-1.0, n=n*-1.0, r=r*-1.0 WHERE id=1";
    let p = Projection::build(&l, &m).unwrap();
    assert!(
        stage(&l, &m, &p, A, |tx| tx.batch(same))
            .unwrap()
            .1
            .is_none()
    );
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn a_key_keeps_its_identity_when_it_becomes_a_negative_zero() {
    let schema = Schema::new(
        "CREATE TABLE p(k NUMERIC PRIMARY KEY, n INTEGER);
         CREATE TABLE c(id INTEGER PRIMARY KEY, k NUMERIC REFERENCES p ON UPDATE CASCADE)",
    )
    .column("p", "n", Merge::Counter);
    let (l, m) = initial(
        schema,
        "INSERT INTO p VALUES(0,1),(5,2); INSERT INTO c VALUES(1,0),(2,5)",
    );
    let bump = change(&l, &m, B, "UPDATE p SET n=n+10").unwrap();
    for (sql, expected) in [
        ("UPDATE p SET k=k*-1.0, n=n+100 WHERE k=0", [0, 111, 5, 12]),
        (
            "DELETE FROM p WHERE k=0; UPDATE p SET k=k*-0.0, n=n+100 WHERE k=5",
            [0, 112, 0, 112],
        ),
    ] {
        let edit = format!("DELETE FROM c WHERE id=1; {sql}");
        let edit = change(&l, &m, A, &edit).unwrap();
        for order in [
            [(A, &edit[..]), (B, &bump[..])],
            [(B, &bump[..]), (A, &edit[..])],
        ] {
            let (_, p) = merged(&l, &m, &order);
            assert!(p.conflicts.is_empty(), "{sql}: {:?}", p.conflicts);
            let ends = "SELECT min(k),(SELECT n FROM p ORDER BY k LIMIT 1),
                        max(k),(SELECT n FROM p ORDER BY k DESC LIMIT 1) FROM p";
            assert_eq!(
                p.db.one(ends, [], true).unwrap().rows,
                [expected.map(Value::Integer)],
                "{sql}"
            );
        }
    }
    // An application can address the row with either form.
    let id = RowId::new("p", vec![Value::Real(-0.0)])
        .internal(&l)
        .unwrap();
    assert!(m.rows.contains_key(&id));
}

/// An application repairs a row with the values it would bind in an UPDATE.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn explicit_repairs_and_choices_convert_values_like_an_update() {
    let int = Value::Integer;
    let real = Value::Real;
    let blob = || Value::Blob(vec![b'7']);
    for (ty, options, given) in [
        (
            "REAL",
            "",
            vec![int(10), strv("10"), strv(" 1e1 "), real(2.5)],
        ),
        ("REAL", "STRICT", vec![int(10), strv("10"), real(-0.0)]),
        ("DOUBLE", "", vec![int(i64::MAX), strv("ten"), blob()]),
        ("TEXT", "", vec![int(10), real(10.0), real(2.5), blob()]),
        ("TEXT", "STRICT", vec![int(10), real(1e300)]),
        (
            "NUMERIC",
            "",
            vec![int(10), real(10.0), strv("10"), strv("x")],
        ),
        ("DECIMAL(9,2)", "", vec![real(2.5), real(-0.0), strv("1e2")]),
        ("INTEGER", "", vec![real(10.0), strv("10.0"), real(2.5)]),
        ("INTEGER", "STRICT", vec![real(10.0), strv("10")]),
        ("ANY", "STRICT", vec![real(10.0), int(10), strv("10")]),
        ("", "", vec![real(10.0), strv("10"), blob(), Value::Null]),
    ] {
        // Two valid edits hide the row until `open` is one again.
        let (l, base) = initial(
            Schema::new(format!(
                "CREATE TABLE t(id INTEGER PRIMARY KEY, x {ty}, a INTEGER, b INTEGER,
                     CHECK(a+b<2)) {options}"
            )),
            "INSERT INTO t VALUES(1,NULL,0,0)",
        );
        let a = change(&l, &base, A, "UPDATE t SET a=1").unwrap();
        let b = change(&l, &base, B, "UPDATE t SET b=1").unwrap();
        let (hidden, p) = merged(&l, &base, &[(A, &a), (B, &b)]);
        assert_eq!(p.conflicts.len(), 1);
        let key = base.rows.keys().next().unwrap();
        for value in given {
            let sql = "UPDATE t SET x=?1 RETURNING x";
            let expected = Projection::build(&l, &base)
                .unwrap()
                .db
                .one(sql, [value.clone()], false)
                .unwrap()
                .rows;
            // Only a replica turns a negative zero into zero.
            let expected = expected
                .into_iter()
                .map(|row| {
                    let stored = Atom::from_value(&row[0]).unwrap();
                    vec![l.tables[0].canonical(1, stored).value()]
                })
                .collect::<Vec<_>>();
            let repair = [("x", value.clone()), ("a", strv("0"))];
            let repair = hidden.repair(&l, A, key.clone(), &repair).unwrap();
            let choice = base.resolve(&l, A, key.clone(), 1, &value).unwrap();
            for (model, delta) in [(&hidden, repair), (&base, choice)] {
                let (_, p) = merged(&l, model, &[(A, &delta.encode().unwrap())]);
                assert!(p.conflicts.is_empty(), "{ty}: {value:?}");
                assert_eq!(
                    p.db.one("SELECT x FROM t", [], true).unwrap().rows,
                    expected,
                    "{ty} {options}: {value:?}"
                );
            }
        }
    }
}
