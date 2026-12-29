//! Notice space freed in the account. Work held back by a full account must
//! resume without waiting for the engine's slow periodic retry.
use super::*;
use fsync_client::ProtoErrorCode;

/// Another device can empty its Trash at any time and never tells this one.
const POLL: Duration = Duration::from_secs(60);
/// The server credits deleted files in the background, usually within seconds.
/// Look again after 1, 2, 4 and 8 seconds.
const QUICK: u32 = 4;

#[derive(Default)]
pub(super) struct Watch {
    /// The newest request. Late answers to earlier ones say nothing new.
    ticket: u64,
    asked: Option<Instant>,
    /// Quick looks left after a deletion on this device.
    quick: u32,
    /// Finder holds an edit until this app reports free space.
    finder: bool,
}

fn free((used, quota): (u64, u64)) -> u64 {
    // Zero means that the server sets no limit.
    if quota == 0 {
        u64::MAX
    } else {
        quota.saturating_sub(used)
    }
}

impl Worker {
    /// Whether something waits for free space in the account.
    pub(super) fn awaits_space(&self) -> bool {
        self.quota.finder
            || self.conn.as_ref().is_some_and(|sync| {
                sync.status()
                    .blocked
                    .iter()
                    .any(|(_, _, code)| *code == ProtoErrorCode::QuotaExceeded)
            })
    }

    pub(super) fn finder_needs_space(&mut self) -> Result<()> {
        self.quota.finder = true;
        self.read_usage()
    }

    /// Send whatever waited for the space that a deletion here freed.
    pub(super) fn space_freed(&mut self) -> Result<()> {
        self.quota.quick = QUICK;
        self.refresh(self.awaits_space())
    }

    pub(super) fn read_usage(&mut self) -> Result<()> {
        let sync = self.session()?.clone();
        self.quota.ticket += 1;
        self.quota.asked = Some(Instant::now());
        let ticket = self.quota.ticket;
        let tx = self.tx.clone();
        tokio::task::spawn_local(async move {
            if let Ok(u) = sync.usage().await {
                let _ = tx.send(Notice::Usage(ticket, u.account.used, u.account.quota));
            }
        });
        Ok(())
    }

    pub(super) fn usage_read(&mut self, ticket: u64, used: u64, quota: u64) -> Result<()> {
        if ticket != self.quota.ticket {
            return Ok(());
        }
        let next = (used, quota);
        let freed = self.usage.is_some_and(|last| free(next) > free(last));
        self.usage = Some(next);
        // An attempt under way may have been judged by the earlier amount.
        let trying = self.refreshing || self.session()?.status().pending_batches > 0;
        if freed && (trying || self.awaits_space()) {
            self.quota.finder = false;
            self.refresh(true)?;
        }
        Ok(())
    }

    pub(super) fn watch_usage(&mut self) -> Result<()> {
        let quick = self.quota.quick > 0;
        let wait = if quick {
            Duration::from_secs(1 << (QUICK - self.quota.quick))
        } else {
            POLL
        };
        if (quick || self.awaits_space())
            && self.quota.asked.is_none_or(|at| at.elapsed() >= wait)
            && !self.profile()?.paused
        {
            self.quota.quick = self.quota.quick.saturating_sub(1);
            self.read_usage()?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn usage_poll_due(&mut self) {
        self.quota.asked = None;
    }
}
