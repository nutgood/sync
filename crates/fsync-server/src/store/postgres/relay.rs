//! Garbage collection runs on the ordinary pool, off the heartbeat and
//! event connections. A transaction might wait arbitrarily long to commit,
//! so an old insertion timestamp alone cannot prove an event is disposable.
use super::{PostgresStore, Result, db_error, pool::Query};

impl PostgresStore {
    pub(crate) fn relay_snapshot(&self) -> Result<String> {
        self.get()?
            .query_one("SELECT pg_current_snapshot()::text", &[])?
            .try_get(0)
            .map_err(db_error)
    }

    pub(crate) fn expire_relay(&self, horizon: &str, limit: i64) -> Result<u64> {
        self.guarded_write(|| {
            let mut conn = self.get()?;
            self.recheck(&mut conn)?;
            conn.execute(
                "DELETE FROM fsync_relay WHERE id IN (
                 SELECT id FROM fsync_relay
                  WHERE created < statement_timestamp() - interval '90 seconds'
                    AND pg_visible_in_snapshot(xid, $1::text::pg_snapshot)
                  ORDER BY created LIMIT $2 FOR UPDATE SKIP LOCKED)",
                &[&horizon, &limit],
            )
        })
    }
}
