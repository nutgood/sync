//! Shared token buckets. Only short-lived, per-request traffic allowances
//! can reset on primary loss. All sign-in, invitation, enrollment, reset and
//! recovery limits use logged rows with the normal durability policy.
use super::{PostgresStore, Result, pool::Query};
use crate::ratelimit::{Budget, Rate};
use std::time::Duration;
use tokio_postgres::types::Type;

// ON CONFLICT DO UPDATE ... WHERE false still takes the row lock and
// generates WAL. A materialized denial skips the INSERT altogether. The
// upsert rechecks tokens under lock for competing successful callers.
// The common path, including denial, is a single typed round trip.
macro_rules! take_sql {
    ($table:literal) => {
        concat!(
            "WITH stamp AS MATERIALIZED (
                 SELECT floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint ms
             ), denied AS MATERIALIZED (
                 SELECT greatest(1::bigint, ceil(($3 - b.tokens - greatest(0, ms - b.at_ms) * $4) / $4)::bigint) wait_ms
                 FROM ", $table, " b CROSS JOIN stamp
                 WHERE b.k=$1 AND b.tokens + greatest(0, ms - b.at_ms) * $4 < $3
             ), charged AS (
                 INSERT INTO ", $table, " AS b (k, tokens, at_ms, sweep_hour)
                 SELECT $1, $2 - $3, ms, (ms + $5) / 3600000 + 1
                 FROM stamp WHERE NOT EXISTS (SELECT FROM denied)
                 ON CONFLICT (k) DO UPDATE SET
                   tokens = least($2, b.tokens + greatest(0, excluded.at_ms - b.at_ms) * $4) - $3,
                   at_ms = greatest(b.at_ms, excluded.at_ms),
                   sweep_hour = greatest(b.sweep_hour, excluded.sweep_hour)
                 WHERE least($2, b.tokens + greatest(0, excluded.at_ms - b.at_ms) * $4) >= $3
                 RETURNING 0::bigint
             ) SELECT coalesce((SELECT * FROM denied), (SELECT * FROM charged))"
        )
    }
}

impl Budget {
    fn table(self) -> &'static str {
        match self {
            Self::Protected => "fsync_rate",
            Self::Traffic => "fsync_traffic",
        }
    }
}

pub(super) fn take(
    conn: &mut impl Query,
    key: &[u8; 32],
    rate: Rate,
    cost: f64,
    budget: Budget,
) -> Result<Duration> {
    let per_ms = rate.per_sec / 1000.0;
    // Even a fully depleted bucket must have refilled by deletion time.
    let ttl = ((rate.burst / per_ms).ceil() as i64).max(3_600_000);
    let sql = match budget {
        Budget::Protected => take_sql!("fsync_rate"),
        Budget::Traffic => take_sql!("fsync_traffic"),
    };
    let row = conn.query_typed_one(
        sql,
        &[
            (&&key[..], Type::BYTEA),
            (&rate.burst, Type::FLOAT8),
            (&cost, Type::FLOAT8),
            (&per_ms, Type::FLOAT8),
            (&ttl, Type::INT8),
        ],
    )?;
    if let Some(ms) = row.get::<_, Option<i64>>(0) {
        return Ok(Duration::from_millis(ms.max(0) as u64));
    }
    // Another replica took the last token after our snapshot. Read again
    // for an accurate Retry-After, without acquiring another row lock.
    let row = conn.query_opt(
        &format!("SELECT tokens + greatest(0, floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint - at_ms) * $2::float8
           FROM {} WHERE k = $1", budget.table()),
        &[&&key[..], &per_ms],
    )?;
    let tokens: f64 = row.map_or(rate.burst, |r| r.get(0));
    Ok(Duration::from_millis(
        (((cost - tokens) / per_ms).ceil() as u64).max(1),
    ))
}

impl PostgresStore {
    /// Return zero on success or the longest time needed for a retry.
    pub(crate) fn charge(
        &self,
        buckets: &mut [([u8; 32], Rate)],
        cost: f64,
        budget: Budget,
    ) -> Result<Duration> {
        self.guarded_write(|| {
            let mut conn = self.get()?;
            self.recheck(&mut conn)?;
            if let [(key, rate)] = buckets {
                return take(&mut *conn, key, *rate, cost, budget);
            }
            buckets.sort_unstable_by_key(|(k, _)| *k);
            let mut tx = conn.transaction()?;
            let mut wait = Duration::ZERO;
            for (key, rate) in buckets {
                wait = wait.max(take(&mut tx, key, *rate, cost, budget)?);
            }
            if wait.is_zero() {
                tx.commit()?;
            } else {
                tx.rollback()?;
            }
            Ok(wait)
        })
    }

    pub(crate) fn sweep_limits(&self) -> Result<u64> {
        self.guarded_write(|| {
            let mut conn = self.get()?;
            self.recheck(&mut conn)?;
            let mut total = 0;
            for budget in [Budget::Protected, Budget::Traffic] {
                let table = budget.table();
                let sql = format!(
                    "DELETE FROM {table} WHERE k IN (
                      SELECT k FROM {table}
                      WHERE sweep_hour <= floor(extract(epoch FROM statement_timestamp()) / 3600)::bigint
                      ORDER BY sweep_hour LIMIT 4096 FOR UPDATE SKIP LOCKED)"
                );
                total += conn.execute(&sql, &[])?;
            }
            Ok(total)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::DatabaseConfig;
    use std::sync::Arc;

    #[test]
    #[ignore = "requires FSYNC_TEST_DATABASE_URL_FILE pointing to a disposable PostgreSQL database"]
    fn shared_limits_compete_refill_rollback_and_expire() {
        let cfg = DatabaseConfig {
            url_file: Some(
                std::env::var_os("FSYNC_TEST_DATABASE_URL_FILE")
                    .expect("test database")
                    .into(),
            ),
            ca_file: std::env::var_os("FSYNC_TEST_DATABASE_CA_FILE").map(Into::into),
            ..Default::default()
        };
        let a = Arc::new(PostgresStore::open(&cfg).unwrap());
        let b = Arc::new(PostgresStore::open(&cfg).unwrap());
        let r = Rate::per(1., 3600., 10.);
        let mut k = [0; 32];
        getrandom::fill(&mut k).unwrap();
        let next = *blake3::hash(&k).as_bytes();
        let attempt = |db: &PostgresStore, key, cost| {
            db.charge(&mut [(key, r)], cost, Budget::Protected)
                .unwrap()
                .as_secs()
        };

        // Distinct pools, opposite ordering. At most ten concurrent attempts
        // can pass, and the transactions never take locks in opposite order.
        let results = std::thread::scope(|s| {
            let mut jobs = Vec::new();
            for i in 0..24 {
                let mut pair = [(k, r), (next, r)];
                let db = if i % 2 == 0 {
                    a.clone()
                } else {
                    pair.reverse();
                    b.clone()
                };
                jobs.push(s.spawn(move || {
                    db.charge(&mut pair, 1., Budget::Protected)
                        .unwrap()
                        .as_secs()
                }));
            }
            jobs.into_iter()
                .map(|j| j.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(results.iter().filter(|w| **w == 0).count(), 10);
        assert!(
            results
                .iter()
                .copied()
                .filter(|w| *w > 0)
                .all(|w| (3500..=3600).contains(&w))
        );
        assert!(attempt(&a, k, 1.) > 3500);
        // Simulate two elapsed hours without sleeping. A denial on the
        // second bucket must roll back the first debit in the same batch.
        let (first, second) = (k.min(next), k.max(next));
        a.get()
            .unwrap()
            .execute(
                "UPDATE fsync_rate SET at_ms=at_ms-7200000 WHERE k=$1",
                &[&&first[..]],
            )
            .unwrap();
        assert!(
            b.charge(&mut [(first, r), (second, r)], 1., Budget::Protected)
                .unwrap()
                .as_secs()
                > 3500
        );
        assert_eq!(attempt(&b, first, 2.), 0);
        assert!(attempt(&a, first, 1.) > 3500);
        a.get()
            .unwrap()
            .execute(
                "UPDATE fsync_rate SET sweep_hour=0 WHERE k=$1",
                &[&&first[..]],
            )
            .unwrap();
        assert!(b.sweep_limits().unwrap() >= 1);
        assert_eq!(attempt(&a, first, 10.), 0);
        assert!(attempt(&a, second, 1.) > 3500);
        // Exhaustion on this key leaves the short-lived traffic budget
        // untouched. Two processes draw from exactly one traffic bucket.
        assert!(
            a.charge(&mut [(second, r)], 9., Budget::Traffic)
                .unwrap()
                .is_zero()
        );
        assert!(
            b.charge(&mut [(second, r)], 1., Budget::Traffic)
                .unwrap()
                .is_zero()
        );
        for budget in [Budget::Protected, Budget::Traffic] {
            let mut conn = a.get().unwrap();
            let mut tx = conn.transaction().unwrap();
            for _ in 0..8 {
                let denied = take(&mut tx, &second, r, 1., budget).unwrap();
                assert!((3500..=3600).contains(&denied.as_secs()));
            }
            // The old ON CONFLICT WHERE false path acquired a row lock
            // and transaction ID on *every* denial, even without updates.
            let clean: bool = tx
                .query_one("SELECT pg_current_xact_id_if_assigned() IS NULL", &[])
                .unwrap()
                .get(0);
            assert!(clean, "a known denial took a write lock");
            tx.rollback().unwrap();
        }
    }
}
