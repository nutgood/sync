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
    // Reclamation restores a full burst. Require the same two independent
    // clocks as refill, including when a different replica runs the sweep.
    fn expired(&self, wall: i64, version: i64) -> bool {
        wall >= self.expires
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
        self.tokens = (self.tokens + elapsed as f64 * (rate.per_sec / 1000.)).min(rate.burst);
        // The faster clock can contribute only enough time to fill the
        // remaining room before the current debit. Otherwise the lagging
        // clock could catch up in steps and spend several bursts while
        // the faster clock stands still.
        let room_ms = ((rate.burst - self.tokens) / (rate.per_sec / 1000.)) as i64;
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
        requests: usize,
    ) -> Result<(usize, Duration)> {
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
        self.fence(tx)?;
        let mut accepted = requests;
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
            bucket.refill(*rate, wall, version);
            let per_ms = rate.per_sec / 1000.;
            // Use the same rounding as sequential charges. Partial
            // grants are possible only on a single traffic bucket.
            for n in 0..requests {
                if bucket.tokens < cost {
                    accepted = accepted.min(n);
                    wait = wait.max(Duration::from_millis(
                        (((cost - bucket.tokens) / per_ms).ceil() as u64).max(1),
                    ));
                    break;
                }
                bucket.tokens -= cost;
            }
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
        commit(raw)?;
        if matches!(budget, Budget::Traffic) {
            self.shared.record_traffic(accepted, false);
        }
        Ok((accepted, wait))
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
mod tests {
    use super::*;

    #[test]
    fn alternating_replica_offsets_preserve_subcapacity_traffic() {
        for (interval, offsets) in [
            (25, &[0, 50, 100][..]),
            (40, &[300, 0, 0, 0, 0, 0, 0, 0][..]),
        ] {
            let rate = Rate::per(50., 1., 200.);
            let mut b = Bucket {
                tokens: rate.burst,
                wall: 0,
                version: 0,
                expires: 0,
            };
            for i in 0..(120_000 / interval) {
                let now = i * interval;
                b.refill(rate, now + offsets[i as usize % offsets.len()], now * 1000);
                assert!(b.tokens >= 1., "false denial at {now} ms with {offsets:?}");
                b.tokens -= 1.;
            }
        }
    }

    #[test]
    fn a_stalled_clock_cannot_release_multiple_bursts_when_it_catches_up() {
        let rate = Rate::new(10., 10.);
        for wall_first in [false, true] {
            let mut b = Bucket {
                tokens: 0.,
                wall: 0,
                version: 0,
                expires: HOUR,
            };
            let mut spent = 0.;
            for step in 1..=20 {
                let early = 10_000;
                let late = 500 * step;
                let (wall, version) = if wall_first {
                    (early, late)
                } else {
                    (late, early)
                };
                b.refill(rate, wall, version * 1000);
                spent += b.tokens;
                b.tokens = 0.;
                assert!(spent <= rate.burst, "{spent} tokens on one clock tick");
            }
            assert_eq!(spent, rate.burst);
            b.refill(rate, 10_100, 10_100_000);
            assert_eq!(b.tokens, 1.);
        }
    }

    #[test]
    fn time_cannot_be_banked_past_the_burst_or_credited_twice() {
        let rate = Rate::per(100., 1., 5.);
        let mut b = Bucket {
            tokens: 0.,
            wall: 0,
            version: 0,
            expires: 0,
        };
        b.refill(rate, 60_000, 0);
        assert_eq!(b.tokens, 0.);
        b.refill(rate, 0, 60_000_000);
        assert_eq!(b.tokens, 0.);
        b.refill(rate, 60_000, 60_000_000);
        assert_eq!(b.tokens, 5.);
        b.tokens = 0.;
        for offset in [0, 0, 1000, 1000, 9999, 10_000] {
            b.refill(rate, 70_000, 60_000_000 + offset);
        }
        assert_eq!(b.tokens, 1.);
    }

    #[test]
    fn neither_clock_alone_can_restore_a_burst() {
        let b = Bucket {
            tokens: 0.,
            wall: 100,
            version: 1000,
            expires: 200,
        };
        assert!(!b.expired(200, 1000));
        assert!(!b.expired(100, 101_000));
        assert!(b.expired(200, 101_000));
    }
}
