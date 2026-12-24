//! Transactional token buckets for a complete deployment. Per-process
//! caches coalesce denials only. Never retry a possibly committed debit.
use super::*;
use crate::ratelimit::{Budget, Rate};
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
}

impl Bucket {
    fn parse(bytes: &[u8]) -> Result<Self> {
        let [a, b, c, d] = bytes.as_chunks::<8>().0 else {
            return Err(invalid("invalid bucket"));
        };
        let tokens = f64::from_le_bytes(*a);
        if bytes.len() != 32 || !tokens.is_finite() || tokens < 0. {
            return Err(invalid("invalid bucket balance"));
        }
        Ok(Self {
            tokens,
            wall: i64::from_be_bytes(*b),
            version: i64::from_be_bytes(*c),
            expires: i64::from_be_bytes(*d),
        })
    }
    fn bytes(&self) -> Vec<u8> {
        [
            self.tokens.to_le_bytes(),
            self.wall.to_be_bytes(),
            self.version.to_be_bytes(),
            self.expires.to_be_bytes(),
        ]
        .concat()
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
    ) -> Result<Duration> {
        let tag = match budget {
            Budget::Traffic => 0,
            Budget::Protected => 1,
        };
        self.retry(|tx| {
            self.fence(tx)?;
            let wall = crate::clock::system_ms();
            let version = block_on(tx.get_read_version()).map_err(classify)?;
            let mut wait = Duration::ZERO;
            let mut updates = HashMap::new();
            for (id, rate) in buckets.iter() {
                if !(rate.per_sec.is_finite()
                    && rate.per_sec > 0.
                    && rate.burst.is_finite()
                    && rate.burst >= cost
                    && cost.is_finite()
                    && cost >= 0.)
                {
                    return Err(invalid("invalid rate limit"));
                }
                let key = self.key(RATE, &[&[tag][..], id].concat());
                let (previous, mut bucket) = if let Some(entry) = updates.remove(&key) {
                    entry
                } else {
                    match get(tx, &key)? {
                        None => (
                            None,
                            Bucket {
                                tokens: rate.burst,
                                wall,
                                version,
                                expires: 0,
                            },
                        ),
                        Some(v) => {
                            let b = Bucket::parse(&v)?;
                            (Some(b.expires), b)
                        }
                    }
                };
                // A fast node clock or database version jump alone cannot
                // refill a protected budget. Never count an interval twice.
                let elapsed = (wall.saturating_sub(bucket.wall))
                    .min(version.saturating_sub(bucket.version) / 1000)
                    .max(0);
                let per_ms = rate.per_sec / 1000.;
                bucket.tokens = (bucket.tokens + elapsed as f64 * per_ms).min(rate.burst);
                if bucket.tokens < cost {
                    wait = wait.max(Duration::from_millis(
                        (((cost - bucket.tokens) / per_ms).ceil() as u64).max(1),
                    ));
                } else {
                    bucket.tokens -= cost;
                }
                bucket.wall = bucket.wall.max(wall);
                bucket.version = bucket.version.max(version);
                let ttl = ((rate.burst / per_ms).ceil() as i64).max(HOUR);
                bucket.expires = bucket
                    .wall
                    .saturating_add(ttl)
                    .saturating_div(HOUR)
                    .saturating_add(1)
                    .saturating_mul(HOUR);
                updates.insert(key, (previous, bucket));
            }
            if wait.is_zero() {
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
            Ok(wait)
        })
    }

    pub(crate) fn sweep_limits(&self) -> Result<u64> {
        self.retry(|tx| {
            self.fence(tx)?;
            let now = crate::clock::system_ms();
            let expiry = self.key(EXPIRY, &now.to_be_bytes());
            let rows = range(tx, self.key(EXPIRY, &[]), expiry, PAGE, false)?;
            // Every debit updates the expiry index in the same transaction.
            // A concurrent extension conflicts with our range read.
            for (index, _) in &rows {
                let suffix = index
                    .get(TABLE_START + 8..)
                    .filter(|v| v.len() == 33)
                    .ok_or_else(|| invalid("invalid rate expiry"))?;
                tx.clear(&self.key(RATE, suffix));
                tx.clear(index);
            }
            Ok(rows.len() as u64)
        })
    }
}
