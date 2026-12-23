//! Shared token buckets. One atomic statement for the common successful
//! request. Only multi-bucket charges need an explicit transaction. These
//! rows are logged so failover doesn't refill a day's worth of attempts.

use super::{PostgresStore, Result, db_error};
use crate::ratelimit::Rate;
use postgres::GenericClient;

/// Charge the account, IP or per-call bucket. The key is a digest, never a
/// username, address or credential. Clock and comparison are on the primary.
/// Never write on denial. Keep the expiry index stable within each hour so
/// repeated charges on hot accounts can use heap-only updates.
const TAKE: &str = "
    INSERT INTO fsync_rate AS b (k, tokens, at_ms, sweep_hour)
    SELECT $1, $2::float8 - $3::float8, ms,
           (ms + $5::bigint) / 3600000 + 1
    FROM (SELECT floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint ms) t
    ON CONFLICT (k) DO UPDATE SET
      tokens = least($2, b.tokens + greatest(0, excluded.at_ms - b.at_ms) * $4::float8) - $3,
      at_ms = greatest(b.at_ms, excluded.at_ms),
      sweep_hour = greatest(b.sweep_hour, excluded.sweep_hour)
    WHERE least($2, b.tokens + greatest(0, excluded.at_ms - b.at_ms) * $4) >= $3";

fn take(conn: &mut impl GenericClient, key: &[u8; 32], rate: Rate, cost: f64) -> Result<u64> {
    let per_ms = rate.per_sec / 1000.0;
    // Even a fully depleted bucket must be full at deletion time.
    let ttl = ((rate.burst / per_ms).ceil() as i64).max(3_600_000);
    let charged = conn
        .execute(TAKE, &[&&key[..], &rate.burst, &cost, &per_ms, &ttl])
        .map_err(db_error)?;
    if charged == 1 {
        return Ok(0);
    }
    // The response is a hint. Another single-key transaction could have
    // charged or expired the row between the denial and this query.
    let row = conn.query_opt(
        "SELECT tokens + greatest(0, floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint - at_ms) * $2::float8
           FROM fsync_rate WHERE k = $1",
        &[&&key[..], &per_ms],
    ).map_err(db_error)?;
    let tokens: f64 = row.map_or(rate.burst, |r| r.get(0));
    Ok((((cost - tokens) / rate.per_sec).ceil() as u64).max(1))
}

impl PostgresStore {
    /// Zero means success. On denial return the longest wait in seconds.
    /// Always lock in key order, even if callers specified a different order.
    pub(crate) fn charge(&self, buckets: &mut [([u8; 32], Rate)], cost: f64) -> Result<u64> {
        let mut conn = self.get()?;
        if let [(key, rate)] = buckets {
            return take(&mut *conn, key, *rate, cost);
        }
        buckets.sort_unstable_by_key(|(k, _)| *k);
        let mut tx = conn.transaction().map_err(db_error)?;
        let mut wait = 0;
        for (key, rate) in buckets {
            wait = wait.max(take(&mut tx, key, *rate, cost)?);
        }
        if wait == 0 {
            tx.commit().map_err(db_error)?;
        } else {
            tx.rollback().map_err(db_error)?;
        }
        Ok(wait)
    }

    pub(crate) fn sweep_limits(&self) -> Result<u64> {
        self.get()?
            .execute(
                "DELETE FROM fsync_rate WHERE k IN (
              SELECT k FROM fsync_rate
              WHERE sweep_hour <= floor(extract(epoch FROM statement_timestamp()) / 3600)::bigint
              ORDER BY sweep_hour LIMIT 4096 FOR UPDATE SKIP LOCKED)",
                &[],
            )
            .map_err(db_error)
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
        let attempt = |db: &PostgresStore, key, cost| db.charge(&mut [(key, r)], cost).unwrap();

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
                jobs.push(s.spawn(move || db.charge(&mut pair, 1.).unwrap()));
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
        assert!(b.charge(&mut [(first, r), (second, r)], 1.).unwrap() > 3500);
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
    }
}
