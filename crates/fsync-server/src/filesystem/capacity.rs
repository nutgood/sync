//! Space-local budgets. A limit never silently evicts history or deletes
//! live files. Time-based Trash expiration requires an explicit setting.
use fsync_proto::filesystem::{History, MAX_SIZE, Usage};
use rusqlite::params;

use super::catalog::Catalog;
use super::error::{Fault, Result};
use super::uploads::Principal;
use crate::clock::DAY;

impl Catalog {
    pub(super) fn available(&self) -> Result<u64> {
        let fs = rustix::fs::fstatvfs(&self.dirs.state)?;
        Ok(fs.f_bavail.saturating_mul(fs.f_frsize))
    }

    fn history_bytes(&self) -> Result<u64> {
        Ok(self
            .db
            .query_row("SELECT total FROM history_usage WHERE id=1", [], |r| {
                r.get(0)
            })?)
    }

    pub(super) fn working(&self) -> Result<u64> {
        Ok(self.db.query_row(
            "SELECT coalesce(sum(size),0) FROM transferring WHERE NOT history",
            [],
            |r| r.get(0),
        )?)
    }

    pub(super) fn copying(&self) -> Result<u64> {
        Ok(self
            .db
            .query_row("SELECT (SELECT coalesce(sum(size),0) FROM capturing)+(SELECT coalesce(sum(size),0) FROM transferring WHERE history)", [], |r| {
                r.get(0)
            })?)
    }

    pub(super) fn require_free(&self, size: u64) -> Result<()> {
        if size > 0 && self.available()? < self.info.min_free_bytes.saturating_add(size) {
            return Err(Fault::Full);
        }
        Ok(())
    }

    fn check_history(&self, size: u64) -> Result<()> {
        let limit = self.info.max_history_bytes.unwrap_or(MAX_SIZE);
        if self.history_bytes()?.saturating_add(size) > limit {
            return Err(Fault::Full);
        }
        Ok(())
    }

    pub(super) fn reserve_copy(&self, size: u64) -> Result<()> {
        let required = size.saturating_add(self.copying()?);
        self.check_history(required)?;
        self.require_free(required.saturating_add(self.working()?))
    }

    /// The largest copy that [`Self::reserve_copy`] accepts now.
    pub(super) fn history_room(&self) -> Result<u64> {
        let copying = self.copying()?;
        let budget = self.info.max_history_bytes.unwrap_or(MAX_SIZE);
        let disk = self
            .available()?
            .saturating_sub(self.info.min_free_bytes)
            .saturating_sub(self.working()?);
        Ok(budget
            .saturating_sub(self.history_bytes()?)
            .min(disk)
            .saturating_sub(copying))
    }

    pub(super) fn reserve_upload(&self, user: &Principal, size: u64, prior: u64) -> Result<()> {
        // Bound outstanding work across devices as well as across the
        // entire library. Receipts do not hold storage reservations.
        let (total, bytes, left, count, used): (u64, u64, u64, u64, u64) = self.db.query_row(
            "SELECT count(*),coalesce(sum(size),0),coalesce(sum(size-offset),0),
            count(*) FILTER (WHERE substr(principal,1,32)=?1),
            coalesce(sum(size) FILTER (WHERE substr(principal,1,32)=?1),0)
            FROM uploads WHERE receipt IS NULL",
            params![&user[..32]],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )?;
        let limit = self.info.max_staged_bytes;
        if total >= 256
            || count >= 64
            || bytes.saturating_add(size) > limit
            || used.saturating_add(size) > self.info.max_user_staged_bytes.unwrap_or(limit)
        {
            return Err(Fault::Full);
        }
        let history = if self.info.history == History::Full {
            size.saturating_add(prior)
        } else {
            prior
        };
        let copying = self.copying()?;
        if history > 0 {
            self.check_history(copying.saturating_add(history))?;
        }
        self.require_free(
            left.saturating_add(size)
                .saturating_add(history)
                .saturating_add(copying)
                .saturating_add(self.working()?),
        )
    }

    /// Only whole directly deleted items can expire. Separate deletions
    /// below an expired root retain their own age, exactly as in owner purge.
    pub(super) fn expire_trash(&self, limit: usize) -> Result<usize> {
        let Some(days) = self.info.trash_days else {
            return Ok(0);
        };
        let cutoff = self.clock.now_ms().saturating_sub(DAY * i64::from(days));
        let mut stmt = self.db.prepare_cached(
            "SELECT id,revision FROM items WHERE deleted<=? ORDER BY deleted,id LIMIT ?",
        )?;
        let targets = stmt
            .query_map(params![cutoff, limit], |r| {
                Ok(fsync_proto::filesystem::Target {
                    node: r.get(0)?,
                    revision: r.get(1)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for t in &targets {
            self.purge(Some(*t), None)?;
        }
        Ok(targets.len())
    }

    pub(super) fn usage(&self) -> Result<Usage> {
        // Count only live descendants of root. A directory moved to
        // physical Trash keeps its descendants' parent relationships.
        let (files,bytes,trash_bytes,missing):(u64,u64,u64,u64)=self.db.query_row(
            "WITH RECURSIVE tree(id,size,version,folder,trashed) AS (
              SELECT id,size,version,folder,trash IS NOT NULL FROM items
                WHERE trash IS NOT NULL OR (parent=0 AND deleted IS NULL AND NOT unsupported)
              UNION ALL
              SELECT i.id,i.size,i.version,i.folder,t.trashed FROM items i JOIN tree t ON i.parent=t.id
                WHERE i.deleted IS NULL AND NOT i.unsupported
            )
            SELECT count(*) FILTER (WHERE NOT trashed),
              coalesce(sum(size) FILTER (WHERE NOT trashed),0),
              coalesce(sum(size) FILTER (WHERE trashed),0),
              count(*) FILTER (WHERE NOT trashed AND ?1 AND NOT EXISTS (
                SELECT 1 FROM versions v WHERE v.node=tree.id AND v.version=tree.version))
            FROM tree WHERE NOT folder",
            [self.info.history==History::Full],|r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?;
        let number = |sql: &str| self.db.query_row(sql, [], |r| r.get::<_, u64>(0));
        Ok(Usage {
            files,
            bytes,
            trash_bytes,
            trash_items: number("SELECT count(*) FROM items WHERE deleted IS NOT NULL")?,
            trash_days: self.info.trash_days,
            history_bytes: self.history_bytes()?,
            max_history_bytes: self.info.max_history_bytes,
            pending_files: missing,
            staged_bytes: number(
                "SELECT coalesce(sum(size),0) FROM uploads WHERE receipt IS NULL",
            )?,
            max_staged_bytes: self.info.max_staged_bytes,
            available_bytes: self.available()?.min(MAX_SIZE),
            min_free_bytes: self.info.min_free_bytes,
            deferred: number(
                "SELECT (SELECT count(*) FROM reclaim WHERE retry>0)+(SELECT count(*) FROM displaced WHERE retry>0)+(SELECT count(*) FROM quarantine)",
            )?,
        })
    }
}
