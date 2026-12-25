//! Optional fixed range partitions for the two large metadata tables.
//! Only a fresh install creates a layout. A restart or configuration change
//! can never detach a live range or create an empty replacement for lost data.
use super::{Query, Result, Transaction, db_error, failure};
use std::fmt::Write;

const TABLES: [(&str, &str); 2] = [("fsync_kv", "v bytea"), ("fsync_counter", "n bigint")];

pub(super) fn validate(n: u16) -> Result<()> {
    if !n.is_power_of_two() || n > 256 {
        return Err(failure(
            "database partitions must be a power of two from 1 to 256",
        ));
    }
    Ok(())
}

/// MINVALUE also covers empty keys. Bytea uses unsigned lexicographic order.
fn bound(i: u16, n: u16) -> String {
    match i {
        0 => "MINVALUE".into(),
        _ if i == n => "MAXVALUE".into(),
        _ => format!("'\\x{:02x}'", i * (256 / n)),
    }
}

fn bounds(i: u16, n: u16) -> String {
    format!("FOR VALUES FROM ({}) TO ({})", bound(i, n), bound(i + 1, n))
}

fn create(tx: &mut Transaction<'_>, n: u16) -> Result<()> {
    let mut sql = format!(
        "CREATE TABLE fsync_schema (
            singleton boolean PRIMARY KEY CHECK (singleton), version integer NOT NULL
         );
         INSERT INTO fsync_schema VALUES (true, {});",
        super::VERSION
    );
    for (name, value) in TABLES {
        let layout = if n > 1 { " PARTITION BY RANGE (k)" } else { "" };
        writeln!(
            sql,
            "CREATE TABLE {name} (t smallint NOT NULL, k bytea NOT NULL, \
             {value} NOT NULL, PRIMARY KEY (t,k)){layout};"
        )
        .unwrap();
        if n > 1 {
            for i in 0..n {
                writeln!(
                    sql,
                    "CREATE TABLE {name}_p{i:03} PARTITION OF {name} {};",
                    bounds(i, n)
                )
                .unwrap();
            }
        }
    }
    tx.batch_execute(&sql)?;
    tx.batch_execute(super::SCHEMA)
}

/// Verify the small coordination tables through the catalog. In particular,
/// CREATE INDEX IF NOT EXISTS would request ShareLock even when the index
/// already exists, queuing all relay and budget updates behind a new process.
pub(super) fn check_auxiliary(tx: &mut Transaction<'_>) -> Result<()> {
    let valid: bool = tx
        .query_one(
            "WITH expected(name, unlogged) AS (VALUES
            ('fsync_transient', true), ('fsync_replica_stats', true),
            ('fsync_relay', true), ('fsync_rate', false),
            ('fsync_traffic', true), ('fsync_guard', true)
        ), indexes(tbl, idx) AS (VALUES
            ('fsync_relay', 'fsync_relay_xid'),
            ('fsync_relay', 'fsync_relay_expiry'),
            ('fsync_rate', 'fsync_rate_expiry'),
            ('fsync_traffic', 'fsync_traffic_expiry')
        )
        SELECT EXISTS (
            SELECT FROM pg_proc p WHERE p.oid = to_regprocedure('fsync_prelock(bigint[],boolean[],boolean)')
            AND p.pronamespace = (SELECT relnamespace FROM pg_class WHERE oid = 'fsync_schema'::regclass)
            AND p.prorettype = 'boolean'::regtype AND NOT p.prosecdef
        ) AND NOT EXISTS (
            SELECT FROM expected e WHERE NOT EXISTS (
                SELECT FROM pg_class c JOIN pg_index i ON i.indrelid = c.oid
                WHERE c.oid = to_regclass(e.name) AND c.relkind = 'r'
                AND c.relnamespace = (SELECT relnamespace FROM pg_class
                                      WHERE oid = 'fsync_schema'::regclass)
                AND ((e.unlogged AND c.relpersistence = 'u')
                     OR (NOT e.unlogged AND c.relpersistence = 'p'))
                AND i.indisprimary AND i.indisvalid AND i.indisready
            )
        ) AND NOT EXISTS (
            SELECT FROM indexes x WHERE NOT EXISTS (
                SELECT FROM pg_index i WHERE i.indrelid = to_regclass(x.tbl)
                AND i.indexrelid = to_regclass(x.idx)
                AND i.indisvalid AND i.indisready
            )
        )",
            &[],
        )?
        .try_get(0)
        .map_err(db_error)?;
    if !valid {
        return Err(failure(
            "incomplete PostgreSQL coordination tables, indexes or functions, check the database and restore a consistent backup",
        ));
    }
    Ok(())
}

/// Two parents, each with one heap and its primary index per range.
/// A wide scan or a generic prepared plan can open every leaf. Reserve
/// another 32 objects for parent relations and common auxiliary locks.
/// This is a deployment floor for a dedicated cluster, not a PostgreSQL
/// per-transaction limit. Ordinary tables keep their existing behavior.
pub(super) fn lock_capacity(partitions: u16, capacity: i32) -> Result<()> {
    let need = 4 * i32::from(partitions) + 32;
    if partitions > 1 && capacity < need {
        return Err(failure(format!(
            "{partitions} partitions require max_locks_per_transaction >= {need} (found {capacity}), configure the primary and all standbys before starting Sync"
        )));
    }
    Ok(())
}

fn check_capacity(tx: &mut Transaction<'_>, partitions: u16) -> Result<()> {
    if partitions > 1 {
        let capacity: i32 = tx
            .query_one(
                "SELECT current_setting('max_locks_per_transaction')::int",
                &[],
            )?
            .try_get(0)
            .map_err(db_error)?;
        lock_capacity(partitions, capacity)?;
    }
    Ok(())
}

/// Under the same migration lock and transaction as the schema version.
/// Refuse mismatched settings and partial restores, even if the new replica
/// has no explicit partition setting. Never silently change the layout.
pub(super) fn ensure(tx: &mut Transaction<'_>, requested: Option<u16>) -> Result<u16> {
    let present = tx.query_one(
        "SELECT to_regclass('fsync_schema') IS NOT NULL,
              to_regclass('fsync_kv') IS NOT NULL,
              to_regclass('fsync_counter') IS NOT NULL",
        &[],
    )?;
    let versioned: bool = present.try_get(0).map_err(db_error)?;
    let kv: bool = present.try_get(1).map_err(db_error)?;
    let counters: bool = present.try_get(2).map_err(db_error)?;
    if !kv && !counters && !versioned {
        tx.batch_execute("SET LOCAL standard_conforming_strings=on")?;
        let n = requested.unwrap_or(1);
        check_capacity(tx, n)?;
        create(tx, n)?;
        return Ok(n);
    }
    if !versioned || !kv || !counters {
        return Err(failure(
            "incomplete PostgreSQL metadata tables, restore a consistent backup",
        ));
    }
    tx.batch_execute("SET LOCAL bytea_output='hex'; SET LOCAL standard_conforming_strings=on")?;
    let mut expected = requested;
    for (table, _) in TABLES {
        let rows = tx.query(
            "SELECT p.relkind='r' AND NOT p.relispartition,
                p.relkind='p' AND NOT p.relispartition AND pg_get_partkeydef(p.oid)='RANGE (k)',
                c.relkind='r' AND c.relispartition AND NOT i.inhdetachpending,
                pg_get_expr(c.relpartbound,c.oid)
             FROM pg_class p LEFT JOIN pg_inherits i ON i.inhparent=p.oid
             LEFT JOIN pg_class c ON c.oid=i.inhrelid
             WHERE p.oid=to_regclass($1)",
            &[&table],
        )?;
        let err = || {
            failure(
                "incomplete or unsupported metadata partitions, check the database and restore all ranges",
            )
        };
        let first = rows.first().ok_or_else(err)?;
        let plain: bool = first.try_get(0).map_err(db_error)?;
        let range: bool = first.try_get(1).map_err(db_error)?;
        let n = if plain
            && rows.len() == 1
            && first
                .try_get::<_, Option<String>>(3)
                .map_err(db_error)?
                .is_none()
        {
            1
        } else if range && (2..=256).contains(&rows.len()) {
            let n = rows.len() as u16;
            validate(n)?;
            // Names can change during a restore. Verify the complete set of
            // bounds using the server's canonical hex bytea representation.
            let mut required: std::collections::HashSet<_> = (0..n).map(|i| bounds(i, n)).collect();
            for row in rows {
                if row.try_get::<_, Option<bool>>(2).map_err(db_error)? != Some(true)
                    || !required.remove(
                        &row.try_get::<_, Option<String>>(3)
                            .map_err(db_error)?
                            .ok_or_else(err)?,
                    )
                {
                    return Err(err());
                }
            }
            n
        } else {
            return Err(err());
        };
        if expected.is_some_and(|want| want != n) {
            return Err(failure(
                "PostgreSQL partition count mismatch, use the original layout or a fresh database",
            ));
        }
        expected = Some(n);
    }
    let n = expected.expect("both metadata tables were inspected");
    check_capacity(tx, n)?;
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::super::{DatabaseConfig, PostgresStore};
    use super::*;

    #[test]
    fn allow_for_both_heaps_and_indexes_in_a_wide_transaction() {
        assert!(lock_capacity(1, 10).is_ok());
        for n in [2, 4, 8, 16, 32, 64, 128, 256] {
            let floor = i32::from(n) * 4 + 32;
            assert!(lock_capacity(n, floor).is_ok());
            assert!(lock_capacity(n, floor - 1).is_err());
        }
    }

    #[test]
    fn binary_key_boundaries() {
        assert!(validate(1).is_ok());
        assert!(validate(256).is_ok());
        assert!(validate(512).is_err());
        assert_eq!(bounds(0, 16), r"FOR VALUES FROM (MINVALUE) TO ('\x10')");
        assert_eq!(bounds(15, 16), r"FOR VALUES FROM ('\xf0') TO (MAXVALUE)");
        assert_eq!(bounds(127, 256), r"FOR VALUES FROM ('\x7f') TO ('\x80')");
    }

    #[test]
    #[ignore = "requires a disposable FSYNC_TEST_DATABASE_URL_FILE"]
    fn detects_existing_ranges_and_fails_closed_on_missing_data() {
        let config = DatabaseConfig {
            url_file: Some(
                std::env::var_os("FSYNC_TEST_DATABASE_URL_FILE")
                    .unwrap()
                    .into(),
            ),
            ca_file: std::env::var_os("FSYNC_TEST_DATABASE_CA_FILE").map(Into::into),
            ..Default::default()
        };
        let db = PostgresStore::open(&config).unwrap();
        let mut conn = db.get().unwrap();
        // Shadow the real tables. Everything here rolls back.
        let mut tx = conn.transaction().unwrap();
        tx.batch_execute(
            "CREATE SCHEMA check_layout;
             SET LOCAL search_path=check_layout,pg_catalog;
             SET LOCAL bytea_output='escape'",
        )
        .unwrap();
        ensure(&mut tx, Some(16)).unwrap();
        check_auxiliary(&mut tx).unwrap();
        tx.batch_execute(
            "ALTER FUNCTION fsync_prelock(bigint[],boolean[],boolean) RENAME TO missing_prelock",
        )
        .unwrap();
        assert!(check_auxiliary(&mut tx).is_err());
        tx.batch_execute(
            "ALTER FUNCTION missing_prelock(bigint[],boolean[],boolean) RENAME TO fsync_prelock",
        )
        .unwrap();
        tx.batch_execute("ALTER INDEX fsync_relay_xid RENAME TO missing_xid")
            .unwrap();
        assert!(check_auxiliary(&mut tx).is_err());
        tx.batch_execute("ALTER INDEX missing_xid RENAME TO fsync_relay_xid; ALTER TABLE fsync_traffic RENAME TO missing_traffic").unwrap();
        assert!(check_auxiliary(&mut tx).is_err());
        tx.batch_execute("ALTER TABLE missing_traffic RENAME TO fsync_traffic")
            .unwrap();
        check_auxiliary(&mut tx).unwrap();
        ensure(&mut tx, None).unwrap();
        ensure(&mut tx, Some(16)).unwrap();
        for n in [1, 8, 32] {
            assert!(ensure(&mut tx, Some(n)).is_err());
        }
        // Include empty, NUL, exact partition boundaries and arbitrarily
        // long 0xff prefixes. Map and counter must use the same key order.
        tx.batch_execute(
            "INSERT INTO fsync_kv
            SELECT 1, decode(lpad(to_hex(i),2,'0'),'hex'),'x' FROM generate_series(0,255) i;
            INSERT INTO fsync_kv VALUES (1,''::bytea,'x'),(1,decode('ffff','hex'),'x');
            INSERT INTO fsync_counter SELECT t,k,1 FROM fsync_kv;",
        )
        .unwrap();
        let count = tx
            .query_one(
                "SELECT count(*), count(distinct m.tableoid),
              count(distinct c.tableoid) FROM fsync_kv m JOIN fsync_counter c USING(t,k)",
                &[],
            )
            .unwrap();
        assert_eq!(
            (
                count.get::<_, i64>(0),
                count.get::<_, i64>(1),
                count.get::<_, i64>(2)
            ),
            (258, 16, 16)
        );
        tx.batch_execute("ALTER TABLE fsync_schema RENAME TO missing_version")
            .unwrap();
        assert!(ensure(&mut tx, None).is_err());
        tx.batch_execute("ALTER TABLE missing_version RENAME TO fsync_schema")
            .unwrap();
        tx.batch_execute("ALTER TABLE fsync_counter DETACH PARTITION fsync_counter_p004")
            .unwrap();
        assert!(ensure(&mut tx, None).is_err());
        tx.batch_execute("DROP TABLE fsync_counter").unwrap();
        assert!(ensure(&mut tx, Some(16)).is_err());
        tx.rollback().unwrap();
    }
}
