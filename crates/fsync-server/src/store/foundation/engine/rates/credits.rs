//! Short sequences of ordinary traffic on an active bucket need only one
//! replicated write. All permits are debited in advance. Until the common
//! deadline, the sum of free tokens and outstanding permits cannot exceed
//! the burst, even if no caller has used its permits yet.
use super::{Rate, Result, invalid};
use lru::LruCache;
use std::num::NonZeroUsize;
use std::sync::Mutex;

const WINDOW_MS: i64 = 250;
const WINDOW: i64 = WINDOW_MS * 1000;
const MAX_LOCAL: usize = 8192;

/// Part of the persisted balance. Spent permits count against the
/// ceiling until expiry or until their owner confirms all were spent
/// during a later debit. No individual use or eviction needs a write.
#[derive(Default)]
pub(super) struct Hold {
    until: i64,
    wall_until: i64,
    count: u64,
}

impl Hold {
    pub(super) fn parse(tail: &[[u8; 8]]) -> Result<Self> {
        match tail {
            [] => Ok(Self::default()),
            [until, wall, count] => {
                let hold = Self {
                    until: i64::from_be_bytes(*until),
                    wall_until: i64::from_be_bytes(*wall),
                    count: u64::from_be_bytes(*count),
                };
                if hold.count == 0 || hold.count > u32::MAX as u64 || hold.until <= 0 {
                    return Err(invalid("invalid held traffic balance"));
                }
                Ok(hold)
            }
            _ => Err(invalid("invalid held traffic balance")),
        }
    }

    pub(super) fn append(&self, bytes: &mut Vec<u8>) {
        if self.count > 0 {
            bytes.extend(self.until.to_be_bytes());
            bytes.extend(self.wall_until.to_be_bytes());
            bytes.extend(self.count.to_be_bytes());
        }
    }

    pub(super) fn expired(&self, version: i64) -> bool {
        version >= self.until
    }

    /// Only time *after* the cutoff can refill the held part of the burst.
    /// The normal wall/version refill calculation still bounds total credit.
    pub(super) fn ceiling(&mut self, rate: Rate, wall: i64, version: i64) -> f64 {
        if self.count == 0 {
            return rate.burst;
        }
        let free = (rate.burst - self.count as f64).max(0.);
        if !self.expired(version) {
            return free;
        }
        let since = (version.saturating_sub(self.until) / 1000)
            .min(wall.saturating_sub(self.wall_until))
            .max(0);
        *self = Self::default();
        (free + since as f64 * (rate.per_sec / 1000.)).min(rate.burst)
    }

    pub(super) fn time_left(&self, version: i64) -> bool {
        self.count == 0 || self.expired(version) || self.until.saturating_sub(version) >= WINDOW / 4
    }

    /// Reserve only with ample headroom on a recently charged bucket.
    /// Lost permits are never returned. Keep them within one tenth of a
    /// second of refill and cap the aggregate across all replicas at 1/16
    /// of the burst. Small and slow buckets continue charging exactly.
    pub(super) fn reserve(
        &mut self,
        rate: Rate,
        balance: &mut f64,
        wall: i64,
        version: i64,
        check: &Check,
    ) -> Option<Credit> {
        // Retire in the same transaction as a new charge and only AFTER
        // refill used the old ceiling. This opens room for future grants
        // but never returns tokens. Only a confirmed conflict can put
        // this proof of a spent grant back in the cache.
        let (threshold, maximum) = if let Some(receipt) = check.finished.as_ref() {
            debug_assert_eq!(receipt.remaining, 0);
            debug_assert_eq!(receipt.until, self.until);
            self.count -= receipt.issued;
            (0.25, 32.)
        } else if *balance < rate.burst * 0.75 && check.queued {
            // Even with less room, multiple requests already waiting
            // on this replica are a good signal to try one permit.
            (0.50, 1.)
        } else {
            // Start small on each replica. Only repeated local use
            // justifies larger debits on a load-balanced installation.
            (0.75, 2.)
        };
        if *balance < rate.burst * threshold || rate.burst < 64. || rate.per_sec < 20. {
            return None;
        }
        let limit = ((rate.burst / 16.) as u64).min(u32::MAX as u64);
        let count = (rate.per_sec / 10.).min(maximum) as u64;
        // Limit the grant to what this replica is likely to consume
        // before the shared cutoff. Leave a third of the time for
        // commit latency, variation in arrival times and scheduling.
        let left = if self.count == 0 {
            WINDOW
        } else {
            self.until.saturating_sub(version).clamp(0, WINDOW)
        };
        let expected = (left * 2 / 3 / check.spacing.max(1)) as u64;
        let count = count.min(expected).min(limit.saturating_sub(self.count));
        if count == 0 {
            return None;
        }
        if self.count == 0 {
            self.until = version.checked_add(WINDOW)?;
            self.wall_until = wall.saturating_add(WINDOW_MS);
        }
        *balance -= count as f64;
        self.count += count;
        Some(Credit {
            until: self.until,
            issued: count,
            remaining: count,
            rate,
        })
    }
}

// Never clone a grant. Each one belongs to a single admission session.
// Dropping an entry can discard unused allowance but cannot create any.
pub(super) struct Credit {
    until: i64,
    issued: u64,
    remaining: u64,
    rate: Rate,
}

#[derive(Default)]
struct Slot {
    last: Option<i64>,
    spacing: i64,
    defer_until: i64,
    credit: Option<Credit>,
}

#[derive(Default)]
pub(in super::super) struct Credits(Mutex<Option<LruCache<[u8; 32], Slot>>>);

#[derive(Default)]
pub(super) struct Check {
    pub paid: usize,
    pub finished: Option<Credit>,
    pub recent: bool,
    pub(super) spacing: i64,
    pub(super) queued: bool,
}

/// The receipt and the new allowance are mutually exclusive on disk.
/// A confirmed conflict keeps the receipt. A successful write activates
/// the new allowance. An uncertain outcome loses both.
pub(super) struct Update {
    pub new: Option<Credit>,
    pub finished: Option<Credit>,
}

impl Credits {
    pub(super) fn finish(&self, key: [u8; 32], update: Update, outcome: &Result<()>) {
        let mut slots = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let Some(slot) = slots.as_mut().and_then(|slots| slots.get_mut(&key)) else {
            return;
        };
        match outcome {
            Ok(()) => {
                if update.new.is_some() {
                    slot.credit = update.new;
                }
            }
            Err(super::StoreError::Conflict) if slot.credit.is_none() => {
                slot.credit = update.finished;
            }
            _ => {}
        }
    }

    /// Read the admission fence and persisted hold at the same fresh
    /// version first. The first caller after the last prepaid request
    /// takes ownership of the spent grant, even under concurrent access.
    pub(super) fn consume(
        &self,
        key: &[u8; 32],
        rate: Rate,
        hold: &Hold,
        version: i64,
        requested: usize,
    ) -> Check {
        if rate.per_sec < 20. || rate.burst < 64. {
            return Check::default();
        }
        let mut slots = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let slots =
            slots.get_or_insert_with(|| LruCache::new(NonZeroUsize::new(MAX_LOCAL).unwrap()));
        let slot = slots.get_or_insert_mut(*key, Slot::default);
        let gap = slot.last.map(|last| version.saturating_sub(last).max(0));
        let recent = gap.is_some_and(|gap| gap <= WINDOW);
        // Estimate the local interval in database versions. An idle
        // window forgets the old pace. A retry may look like an arrival,
        // but this hint can only reduce the size of a prepaid debit.
        if let Some(elapsed) = gap.filter(|_| recent) {
            let per_request = (elapsed / requested as i64).max(1);
            slot.spacing = if slot.spacing == 0 {
                per_request
            } else {
                (3 * slot.spacing + per_request) / 4
            };
        } else {
            slot.spacing = 0;
        }
        slot.last = Some(version.max(slot.last.unwrap_or_default()));

        if let Some(grant) = slot.credit.as_mut() {
            if version >= grant.until {
                // A dispersed account might never return here before the
                // next cutoff. Skip speculation for a while after a miss.
                if grant.remaining > 0 {
                    slot.defer_until = version.saturating_add(16 * WINDOW);
                }
                slot.credit = None;
            } else if grant.until == hold.until && grant.rate == rate && grant.issued <= hold.count
            {
                if grant.remaining == 0 {
                    return Check {
                        paid: 0,
                        finished: slot.credit.take(),
                        recent: true,
                        spacing: slot.spacing,
                        queued: requested > 1,
                    };
                }
                let paid = requested.min(grant.remaining as usize);
                grant.remaining -= paid as u64;
                return Check {
                    paid,
                    ..Check::default()
                };
            }
        }
        Check {
            recent: recent && version >= slot.defer_until,
            spacing: slot.spacing,
            queued: requested > 1,
            ..Check::default()
        }
    }

    #[cfg(test)]
    pub(super) fn insert(&self, key: [u8; 32], grant: Credit) {
        let mut slots = self.0.lock().unwrap();
        let slots =
            slots.get_or_insert_with(|| LruCache::new(NonZeroUsize::new(MAX_LOCAL).unwrap()));
        slots.get_or_insert_mut(key, Slot::default).credit = Some(grant);
    }
}
