//! Transactional token buckets for a complete deployment. Never retry a
//! possibly committed debit. Ordinary traffic may use prepaid permits.
mod credits;
use super::*;
use crate::ratelimit::{Budget, Charge, Rate};
pub(super) use credits::Credits;
use credits::Hold;
use std::time::Duration;

const RATE: u8 = 0xd8;
const EXPIRY: u8 = 0xd9;
const PAGE: usize = 1024;
const HOUR: i64 = 3_600_000;

struct Bucket {
    tokens: f64,
    wall: i64,
    version: i64,
    expires: i64,
    hold: Hold,
}

#[derive(Clone, Copy)]
struct Demand {
    wall: i64,
    version: i64,
    cost: f64,
    requests: usize,
}

impl Bucket {
    /// A prepaid prefix is a separate read-only result. If the rest of
    /// the batch needs a write, a retry must not charge that prefix again.
    fn decide(
        &mut self,
        rate: Rate,
        demand: Demand,
        prepaid: Option<(&Credits, &[u8; 32])>,
    ) -> (Charge, Option<credits::Update>) {
        let Demand {
            wall,
            version,
            cost,
            requests,
        } = demand;
        let check = prepaid.map_or_else(credits::Check::default, |(cache, id)| {
            cache.consume(id, rate, &self.hold, version, requests)
        });
        if check.paid > 0 {
            return (Charge::Prepaid(check.paid), None);
        }
        let warm = check.recent && self.expires != 0 && self.hold.time_left(version);
        self.refill(rate, wall, version);
        // Use the same rounding as sequential charges. Partial grants
        // are possible only on a single traffic bucket.
        for granted in 0..requests {
            if self.tokens < cost {
                let delay = ((cost - self.tokens) / (rate.per_sec / 1000.)).ceil();
                return (
                    Charge::Charged {
                        granted,
                        retry_after: Duration::from_millis((delay as u64).max(1)),
                    },
                    None,
                );
            }
            self.tokens -= cost;
        }
        let credit = if warm {
            let new = self
                .hold
                .reserve(rate, &mut self.tokens, wall, version, &check);
            let finished = check.finished;
            (new.is_some() || finished.is_some()).then_some(credits::Update { new, finished })
        } else {
            None
        };
        (
            Charge::Charged {
                granted: requests,
                retry_after: Duration::ZERO,
            },
            credit,
        )
    }

    fn parse(bytes: &[u8]) -> Result<Self> {
        let ([a, b, c, d, tail @ ..], []) = bytes.as_chunks::<8>() else {
            return Err(invalid("invalid bucket"));
        };
        let tokens = f64::from_le_bytes(*a);
        if !tokens.is_finite() || tokens < 0. {
            return Err(invalid("invalid bucket balance"));
        }
        Ok(Self {
            tokens,
            wall: i64::from_be_bytes(*b),
            version: i64::from_be_bytes(*c),
            expires: i64::from_be_bytes(*d),
            hold: Hold::parse(tail)?,
        })
    }
    // Reclamation restores a full burst. Require the same two independent
    // clocks as refill, including when a different replica runs the sweep.
    fn expired(&self, wall: i64, version: i64) -> bool {
        wall >= self.expires
            && self.hold.expired(version)
            && version.saturating_sub(self.version) / 1000 >= self.expires.saturating_sub(self.wall)
    }
    // Charge only time corroborated by both clocks. Keep unused fractions and
    // elapsed time on the faster clock until the other catches up. Advancing
    // both to "now" after every debit loses refill when replicas alternate.
    fn refill(&mut self, rate: Rate, wall: i64, version: i64) {
        let elapsed = wall
            .saturating_sub(self.wall)
            .min(version.saturating_sub(self.version) / 1000)
            .max(0);
        let ceiling = self.hold.ceiling(rate, wall, version);
        self.tokens = (self.tokens + elapsed as f64 * (rate.per_sec / 1000.)).min(ceiling);
        // The faster clock can contribute only enough time to fill the
        // remaining room before the current debit. Otherwise the lagging
        // clock could catch up in steps and spend several bursts while
        // the faster clock stands still.
        let room_ms = ((ceiling - self.tokens) / (rate.per_sec / 1000.)) as i64;
        self.wall = self
            .wall
            .saturating_add(elapsed)
            .max(wall.saturating_sub(room_ms));
        self.version = self
            .version
            .saturating_add(elapsed.saturating_mul(1000))
            .max(version.saturating_sub(room_ms.saturating_mul(1000)));
    }

    fn bytes(&self) -> Vec<u8> {
        let mut bytes = [
            self.tokens.to_le_bytes(),
            self.wall.to_be_bytes(),
            self.version.to_be_bytes(),
            self.expires.to_be_bytes(),
        ]
        .concat();
        self.hold.append(&mut bytes);
        bytes
    }
}

impl FoundationStore {
    fn expiry_key(&self, key: &[u8], at: i64) -> Vec<u8> {
        self.key(
            EXPIRY,
            &[&at.to_be_bytes()[..], &key[TABLE_START..]].concat(),
        )
    }

    pub(crate) fn charge(
        &self,
        buckets: &mut [([u8; 32], Rate)],
        cost: f64,
        budget: Budget,
        requests: usize,
    ) -> Result<Charge> {
        if !(1..=128).contains(&requests)
            || buckets.is_empty()
            || (requests > 1 && (!matches!(budget, Budget::Traffic) || buckets.len() != 1))
        {
            return Err(invalid("invalid rate limit batch"));
        }
        let tag = match budget {
            Budget::Traffic => 0,
            Budget::Protected => 1,
        };
        let raw = self.begin()?;
        let tx = &raw;
        // The keys are known before admission. Start their reads along
        // with the gate and schema reads at one version, but make no
        // decisions until all the admission checks succeed.
        let pending: Vec<_> = buckets
            .iter()
            .map(|(id, rate)| {
                let key = self.key(RATE, &[&[tag][..], id].concat());
                let read = tx.get(&key, false);
                (id, rate, key, read)
            })
            .collect();
        let admission = self.fence(tx)?;
        // Only unit-cost traffic can use a reservation. Never pre-authorize
        // recovery, enrollment, invite or any other protected operation.
        let credits = admission
            .as_ref()
            .filter(|_| matches!(budget, Budget::Traffic) && buckets.len() == 1 && cost == 1.)
            .map(|a| &a.credits);
        let mut grant = None;
        let mut accepted = requests;
        let wall = crate::clock::system_ms();
        let version = block_on(tx.get_read_version()).map_err(classify)?;
        let mut wait = Duration::ZERO;
        let mut updates = HashMap::new();
        for (id, rate, key, read) in pending {
            if !(rate.per_sec.is_finite()
                && rate.per_sec > 0.
                && rate.burst.is_finite()
                && rate.burst >= cost
                && cost.is_finite()
                && cost >= 0.)
            {
                return Err(invalid("invalid rate limit"));
            }
            let (previous, mut bucket) = if let Some(entry) = updates.remove(&key) {
                entry
            } else {
                match block_on(read).map_err(classify)? {
                    None => (
                        None,
                        Bucket {
                            tokens: rate.burst,
                            wall,
                            version,
                            expires: 0,
                            hold: Hold::default(),
                        },
                    ),
                    Some(v) => {
                        let b = Bucket::parse(&v)?;
                        (Some(b.expires), b)
                    }
                }
            };
            let (decision, credit) = bucket.decide(
                *rate,
                Demand {
                    wall,
                    version,
                    cost,
                    requests,
                },
                credits.map(|cache| (cache, id)),
            );
            match decision {
                Charge::Prepaid(paid) => {
                    self.recheck(&admission)?;
                    self.shared.record_traffic(paid, true);
                    return Ok(decision);
                }
                Charge::Charged {
                    granted,
                    retry_after,
                } => {
                    accepted = accepted.min(granted);
                    wait = wait.max(retry_after);
                }
            }
            if let (Some(cache), Some(credit)) = (credits, credit) {
                grant = Some((cache, *id, credit));
            }
            let per_ms = rate.per_sec / 1000.;
            let ttl = ((rate.burst / per_ms).ceil() as i64).max(HOUR);
            bucket.expires = bucket
                .wall
                .saturating_add(ttl)
                .saturating_div(HOUR)
                .saturating_add(1)
                .saturating_mul(HOUR);
            updates.insert(key, (previous, bucket));
        }
        if accepted != 0 {
            for (key, (old, bucket)) in updates {
                if old != Some(bucket.expires) {
                    if let Some(old) = old {
                        tx.clear(&self.expiry_key(&key, old));
                    }
                    tx.set(&self.expiry_key(&key, bucket.expires), &[]);
                }
                tx.set(&key, &bucket.bytes());
            }
        }
        self.recheck(&admission)?;
        let outcome = commit(raw);
        if let Some((cache, id, update)) = grant {
            cache.finish(id, update, &outcome);
        }
        outcome?;
        if matches!(budget, Budget::Traffic) {
            self.shared.record_traffic(accepted, false);
        }
        Ok(Charge::Charged {
            granted: accepted,
            retry_after: wait,
        })
    }

    pub(crate) fn sweep_limits(&self) -> Result<u64> {
        self.retry(|tx| {
            self.fence(tx)?;
            let now = crate::clock::system_ms();
            let expiry = self.key(EXPIRY, &now.to_be_bytes());
            let rows = range(tx, self.key(EXPIRY, &[]), expiry, PAGE, false)?;
            let version = block_on(tx.get_read_version()).map_err(classify)?;
            let mut reads = Vec::with_capacity(rows.len());
            for (index, _) in &rows {
                let suffix = index
                    .get(TABLE_START + 8..)
                    .filter(|v| v.len() == 33)
                    .ok_or_else(|| invalid("invalid rate expiry"))?;
                let key = self.key(RATE, suffix);
                reads.push((index, tx.get(&key, false), key));
            }
            let mut removed = 0;
            for (index, read, key) in reads {
                if let Some(body) = block_on(read).map_err(classify)? {
                    let bucket = Bucket::parse(&body)?;
                    if self.expiry_key(&key, bucket.expires) == *index {
                        if !bucket.expired(now, version) {
                            continue;
                        }
                        tx.clear(&key);
                    }
                }
                tx.clear(index);
                removed += 1;
            }
            Ok(removed)
        })
    }
}

#[cfg(test)]
mod tests;
