//! Per-process or cluster-wide token buckets (server.md S-7.12).
//!
//! Buckets are keyed by principal: the account for Session calls (`a:<hex>`), the link
//! token hash for Link calls (`l:<hex>`), the client IP otherwise (`p:<ip>`), plus the
//! per-call buckets of the S-7.12 table. Local time comes from the server [`Clock`],
//! cluster time from the active coordinator. Exceeding a bucket is `rate_limited` with
//! `retry_after = ceil(seconds until one token)`.

use crate::runtime::Instant;
use lru::LruCache;
use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fsync_proto::ErrorCode;

use crate::clock::{Clock, Ms};
use crate::config::RateLimitConfig;
use crate::error::ApiError;
use crate::state::AppState;
use crate::store::{ClusterStore, MetaStore, StoreError};

/// A refill rate and a burst size.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rate {
    /// Tokens per second.
    pub per_sec: f64,
    /// Bucket capacity.
    pub burst: f64,
}

impl Rate {
    pub const fn new(per_sec: f64, burst: f64) -> Self {
        Rate { per_sec, burst }
    }

    /// `n` per `secs` seconds, burst `burst`.
    pub fn per(n: f64, secs: f64, burst: f64) -> Self {
        Rate {
            per_sec: n / secs,
            burst,
        }
    }
}

/// `POST /v1/recovery/master-blob` per account: 10/hour, burst 10.
pub fn master_blob_rate() -> Rate {
    Rate::per(10.0, 3600.0, 10.0)
}
/// `POST /v1/me/reset` per account: 5/day, burst 5.
pub fn reset_rate() -> Rate {
    Rate::per(5.0, 86_400.0, 5.0)
}
/// `POST /v1/enrollments` per identity: 10/hour, burst 10.
pub fn enrollment_rate() -> Rate {
    Rate::per(10.0, 3600.0, 10.0)
}
/// Invite send per invite: 1 per 60 s.
pub fn invite_minute_rate() -> Rate {
    Rate::per(1.0, 60.0, 1.0)
}
/// Invite send per invite: 5 per day.
pub fn invite_day_rate() -> Rate {
    Rate::per(5.0, 86_400.0, 5.0)
}
/// Realtime `LIVE` per connection per space: 50/s, burst 100 (excess dropped silently).
pub fn live_rate() -> Rate {
    Rate::new(50.0, 100.0)
}

#[derive(Clone, Copy, Debug)]
struct Bucket {
    tokens: f64,
    at_ms: Ms,
    /// The rate the bucket was last charged at, so [`RateLimiter::sweep_idle`] can tell
    /// whether it has refilled.
    rate: Rate,
}

impl Bucket {
    fn refill(&mut self, now: Ms, r: Rate) {
        let dt = (now - self.at_ms).max(0) as f64 / 1000.0;
        self.tokens = (self.tokens + dt * r.per_sec).min(r.burst);
        self.at_ms = now.max(self.at_ms);
    }

    /// Seconds until `cost` tokens, rounded up (at least 1).
    fn wait_secs(&self, r: Rate, cost: f64) -> u64 {
        let missing = (cost - self.tokens).max(0.0);
        if r.per_sec <= 0.0 {
            return u64::MAX;
        }
        ((missing / r.per_sec).ceil() as u64).max(1)
    }
}

#[derive(Clone, Copy)]
pub enum Budget {
    Protected,
    Traffic,
}

/// The result of one shared admission check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Charge {
    /// A fresh debit or refusal. A nonempty remainder must wait.
    Charged {
        granted: usize,
        retry_after: Duration,
    },
    /// This many requests are covered by a previous debit. The rest
    /// still need a new check and have not been denied.
    Prepaid(usize),
}

// Serialize only identical checks on this process. This queue may cache
// denials. All positive decisions still require a current store check.
mod traffic;

#[derive(Default)]
struct Gate {
    serial: tokio::sync::Mutex<Option<Instant>>,
    traffic: Mutex<traffic::Pending>,
}
type Gates = LruCache<[u8; 32], Arc<Gate>>;

fn gate_key(buckets: &[([u8; 32], Rate)], cost: f64, budget: Budget) -> [u8; 32] {
    let mut hash = blake3::Hasher::new();
    hash.update(&[budget as u8]);
    hash.update(&cost.to_le_bytes());
    for (key, rate) in buckets {
        hash.update(key);
        hash.update(&rate.per_sec.to_le_bytes());
        hash.update(&rate.burst.to_le_bytes());
    }
    *hash.finalize().as_bytes()
}

pub(crate) fn limited(wait: Duration) -> ApiError {
    ApiError::new(ErrorCode::RateLimited).retry_after((wait.as_secs_f64().ceil() as u64).max(1))
}

/// The limiter. Disabled entirely when `rate_limit.enabled = false` (tests).
pub struct RateLimiter {
    enabled: bool,
    account: Rate,
    ip: Rate,
    clock: Arc<dyn Clock>,
    buckets: Mutex<HashMap<String, Bucket>>,
    gates: Mutex<Option<Gates>>,
}

impl RateLimiter {
    pub fn new(cfg: &RateLimitConfig, clock: Arc<dyn Clock>) -> Self {
        RateLimiter {
            enabled: cfg.enabled,
            account: Rate::new(
                f64::from(cfg.per_account_rps),
                f64::from(cfg.per_account_burst),
            ),
            ip: Rate::new(f64::from(cfg.per_ip_rps), f64::from(cfg.per_ip_burst)),
            clock,
            buckets: Mutex::new(HashMap::new()),
            gates: Mutex::new(None),
        }
    }

    fn gate(&self, id: [u8; 32]) -> Arc<Gate> {
        let mut gates = self.gates.lock().unwrap_or_else(|e| e.into_inner());
        let gates = gates.get_or_insert_with(|| Gates::new(NonZeroUsize::new(16_384).unwrap()));
        gates.get_or_insert(id, Arc::default).clone()
    }

    /// All HTTP and authenticated realtime requests use the deployment's
    /// shared quota. A LIVE allowance belongs to just one socket and stays local.
    pub fn requests<'a>(&'a self, state: &'a AppState) -> Requests<'a> {
        Requests {
            local: self,
            cluster: state.cfg.cluster.then_some(&state.meta),
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// The per-account rate (all Session calls and realtime requests).
    pub fn account_rate(&self) -> Rate {
        self.account
    }

    /// The per-IP rate (Public, ID token and Link calls).
    pub fn ip_rate(&self) -> Rate {
        self.ip
    }

    /// Takes one token from every bucket, or none if any is empty (then `rate_limited`
    /// with the longest wait).
    pub fn check_many(&self, buckets: &[(&str, Rate)]) -> Result<(), ApiError> {
        self.check_many_cost(buckets, 1.0)
    }

    /// Takes `cost` tokens from one bucket (capped at its burst, so any request can
    /// eventually pass), or none (`rate_limited`). Used to charge large requests by size
    /// (implementation note server-review-1, `POST /v1/keyring`).
    pub fn check_cost(&self, key: &str, rate: Rate, cost: f64) -> Result<(), ApiError> {
        self.check_many_cost(&[(key, rate)], cost.min(rate.burst).max(0.0))
    }

    fn check_many_cost(&self, buckets: &[(&str, Rate)], cost: f64) -> Result<(), ApiError> {
        if !self.enabled {
            return Ok(());
        }
        let now = self.clock.now_ms();
        let mut g = match self.buckets.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let mut wait = 0u64;
        let mut states = Vec::with_capacity(buckets.len());
        for (k, r) in buckets {
            let mut b = g.get(*k).copied().unwrap_or(Bucket {
                tokens: r.burst,
                at_ms: now,
                rate: *r,
            });
            b.refill(now, *r);
            b.rate = *r;
            if b.tokens < cost {
                wait = wait.max(b.wait_secs(*r, cost));
            }
            states.push(b);
        }
        if wait > 0 {
            for ((k, _), b) in buckets.iter().zip(states) {
                g.insert((*k).to_string(), b);
            }
            return Err(ApiError::new(ErrorCode::RateLimited).retry_after(wait));
        }
        for ((k, _), mut b) in buckets.iter().zip(states) {
            b.tokens -= cost;
            g.insert((*k).to_string(), b);
        }
        Ok(())
    }

    /// Takes one token from one bucket.
    pub fn check(&self, key: &str, rate: Rate) -> Result<(), ApiError> {
        self.check_many(&[(key, rate)])
    }

    /// Like [`check`](Self::check) but reports only whether a token was taken (LIVE
    /// frames are dropped silently, S-11.4).
    pub fn try_take(&self, key: &str, rate: Rate) -> bool {
        self.check(key, rate).is_ok()
    }

    /// Drops buckets idle for more than an hour that have refilled completely
    /// (housekeeping, S-12.1), so a dropped bucket is indistinguishable from a new one and
    /// long-period limits (5/day) are not refilled early. Returns how many.
    pub fn sweep_idle(&self) -> usize {
        let now = self.clock.now_ms();
        let mut g = match self.buckets.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let before = g.len();
        g.retain(|_, b| {
            if now - b.at_ms <= 3_600_000 {
                return true;
            }
            let mut full = *b;
            full.refill(now, b.rate);
            full.tokens < b.rate.burst
        });
        before - g.len()
    }
}

pub struct Requests<'a> {
    local: &'a RateLimiter,
    cluster: Option<&'a Arc<dyn MetaStore>>,
}

impl AppState {
    pub fn limits(&self) -> Requests<'_> {
        self.rate.requests(self)
    }
}

impl Requests<'_> {
    pub async fn check(&self, key: &str, rate: Rate) -> Result<(), ApiError> {
        self.check_many(&[(key, rate)]).await
    }

    pub async fn check_many(&self, buckets: &[(&str, Rate)]) -> Result<(), ApiError> {
        self.charge(buckets, 1., Budget::Protected).await
    }

    pub async fn check_cost(&self, key: &str, rate: Rate, cost: f64) -> Result<(), ApiError> {
        self.charge(
            &[(key, rate)],
            cost.min(rate.burst).max(0.),
            Budget::Protected,
        )
        .await
    }

    /// Only for the short per-account, link and IP HTTP/WS budgets.
    /// Security-sensitive and per-operation limits stay on logged storage.
    pub(crate) async fn request(&self, key: &str, rate: Rate) -> Result<(), ApiError> {
        self.request_cost(key, rate, 1.).await
    }

    pub(crate) async fn request_cost(
        &self,
        key: &str,
        rate: Rate,
        cost: f64,
    ) -> Result<(), ApiError> {
        self.charge(
            &[(key, rate)],
            cost.min(rate.burst).max(0.),
            Budget::Traffic,
        )
        .await
    }

    async fn charge(
        &self,
        buckets: &[(&str, Rate)],
        cost: f64,
        budget: Budget,
    ) -> Result<(), ApiError> {
        if !self.local.enabled || cost <= 0. || buckets.is_empty() {
            return Ok(());
        }
        let Some(store) = self.cluster else {
            return self.local.check_many_cost(buckets, cost);
        };
        let mut keys: Vec<_> = buckets
            .iter()
            .map(|(k, rate)| (*blake3::hash(k.as_bytes()).as_bytes(), *rate))
            .collect();
        let gate = self.local.gate(gate_key(&keys, cost, budget));
        if matches!(budget, Budget::Traffic)
            && let [bucket] = keys.as_slice()
            && let Some(backend) = store.cluster_store()
            && backend.traffic_batch_limit() > 1
        {
            return gate
                .submit(store.clone(), *bucket, cost, backend.traffic_batch_limit())
                .await;
        }
        let mut denied = gate.serial.lock().await;
        let start = Instant::now();
        if let Some(wait) = denied.and_then(|until| until.checked_duration_since(start)) {
            return Err(limited(wait));
        }
        // Count from before the round trip. Network latency may force an
        // extra primary check but can never extend a denial.
        let wait = match shared(store.clone(), move |db| {
            db.charge(&mut keys, cost, budget, 1)
        })
        .await?
        {
            Charge::Charged {
                granted: 1,
                retry_after: Duration::ZERO,
            }
            | Charge::Prepaid(1) => Duration::ZERO,
            Charge::Charged {
                granted: 0,
                retry_after,
            } if !retry_after.is_zero() => retry_after,
            _ => return Err(ApiError::unavailable()),
        };
        if wait.is_zero() {
            *denied = None;
            Ok(())
        } else {
            *denied = start.checked_add(wait);
            Err(limited(wait))
        }
    }

    pub(crate) async fn sweep(&self) -> Result<u64, ApiError> {
        self.local.sweep_idle();
        let Some(store) = self.cluster else {
            return Ok(0);
        };
        let mut total = 0;
        loop {
            let n = shared(store.clone(), |db| db.sweep_limits()).await?;
            total += n;
            if n == 0 {
                return Ok(total);
            }
        }
    }
}

async fn shared<T: Send + 'static>(
    store: Arc<dyn MetaStore>,
    f: impl FnOnce(&dyn ClusterStore) -> Result<T, StoreError> + Clone + Send + 'static,
) -> Result<T, ApiError> {
    retry_conflicts(move || {
        let (db, operation) = (store.clone(), f.clone());
        async move {
            let permit = crate::store::admit(db.as_ref(), crate::store::Work::RateLimit).await?;
            crate::runtime::blocking(move || {
                let _permit = permit;
                let backend = db
                    .cluster_store()
                    .ok_or_else(|| StoreError::Backend("missing cluster coordinator".into()))?;
                operation(backend)
            })
            .await
            .map_err(|_| ApiError::unavailable())
        }
    })
    .await
}

// Admission and executor errors are final. Only a confirmed database
// conflict can safely repeat the same group of callers.
async fn retry_conflicts<T, F>(mut attempt: impl FnMut() -> F) -> Result<T, ApiError>
where
    F: Future<Output = Result<Result<T, StoreError>, ApiError>>,
{
    // No process-local fallback on a database error. Never translate a
    // coordination failure into an incorrect "too many requests" response.
    let start = Instant::now();
    let mut retry = 0;
    loop {
        match attempt().await? {
            // A confirmed conflict has applied no debit. Release both the
            // blocking worker and the rate slot before retrying with jitter.
            Err(StoreError::Conflict) if retry < 32 && start.elapsed() < Duration::from_secs(4) => {
                crate::runtime::time::sleep(crate::store::write_backoff(retry.min(3))).await;
                retry += 1;
            }
            Err(err) => {
                tracing::warn!("shared request limit unavailable: {err}");
                return Err(ApiError::unavailable());
            }
            Ok(value) => return Ok(value),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::ManualClock;
    use std::time::Duration;

    fn limiter(clock: Arc<ManualClock>) -> RateLimiter {
        RateLimiter::new(&RateLimitConfig::default(), clock)
    }

    /// server.md S-7.12: a bucket allows `burst` calls, then `rate_limited` with
    /// `retry_after = ceil(seconds until one token)`, and refills with the clock.
    #[test]
    fn burst_then_limited_then_refill() {
        let clock = ManualClock::new(1_000_000);
        let rl = limiter(clock.clone());
        let r = Rate::per(10.0, 3600.0, 10.0);
        for _ in 0..10 {
            rl.check("a:x", r).unwrap();
        }
        let e = rl.check("a:x", r).unwrap_err();
        assert_eq!(e.code(), &ErrorCode::RateLimited);
        assert_eq!(e.problem().retry_after, Some(360));
        clock.advance(Duration::from_secs(359));
        assert!(rl.check("a:x", r).is_err());
        clock.advance(Duration::from_secs(1));
        rl.check("a:x", r).unwrap();
        // Other keys are independent.
        rl.check("a:y", r).unwrap();
    }

    /// DOS-2: a large request costs several tokens, capped at the burst so it can always
    /// pass eventually.
    #[test]
    fn cost_is_charged_and_capped() {
        let clock = ManualClock::new(0);
        let rl = limiter(clock.clone());
        let r = Rate::new(1.0, 10.0);
        rl.check_cost("a:x", r, 6.0).unwrap();
        let e = rl.check_cost("a:x", r, 6.0).unwrap_err();
        assert_eq!(e.problem().retry_after, Some(2));
        clock.advance(Duration::from_secs(2));
        rl.check_cost("a:x", r, 6.0).unwrap();
        clock.advance(Duration::from_secs(100));
        rl.check_cost("a:x", r, 1_000.0).unwrap();
        assert!(
            rl.check("a:x", r).is_err(),
            "the capped cost emptied the bucket"
        );
    }

    /// server.md S-7.12: two buckets (invite send 1/60 s and 5/day) are all-or-nothing.
    #[test]
    fn check_many_all_or_nothing() {
        let clock = ManualClock::new(0);
        let rl = limiter(clock.clone());
        let pair = [("i:m", invite_minute_rate()), ("i:d", invite_day_rate())];
        rl.check_many(&pair).unwrap();
        let e = rl.check_many(&pair).unwrap_err();
        assert_eq!(e.problem().retry_after, Some(60));
        for _ in 0..4 {
            clock.advance(Duration::from_secs(60));
            rl.check_many(&pair).unwrap();
        }
        clock.advance(Duration::from_secs(60));
        // Day bucket now empty: wait is the day bucket's.
        let e = rl.check_many(&pair).unwrap_err();
        assert!(e.problem().retry_after.unwrap() > 60);
    }

    /// server.md S-7.12: disabled limiter never limits; idle buckets are swept.
    #[test]
    fn disabled_and_sweep() {
        let clock = ManualClock::new(0);
        let cfg = RateLimitConfig {
            enabled: false,
            ..RateLimitConfig::default()
        };
        let rl = RateLimiter::new(&cfg, clock.clone());
        for _ in 0..1000 {
            rl.check("p:1", Rate::new(1.0, 1.0)).unwrap();
        }
        let rl = limiter(clock.clone());
        rl.check("p:1", Rate::new(1.0, 1.0)).unwrap();
        clock.advance(Duration::from_secs(3601));
        assert_eq!(rl.sweep_idle(), 1);
        assert!(rl.try_take("p:1", live_rate()));
    }

    /// server.md S-7.12 / S-12.1: sweeping must not refill a long-period bucket early.
    /// Regression: a drained 5/day reset bucket was dropped after 1 h idle.
    #[test]
    fn sweep_keeps_partially_empty_buckets() {
        let clock = ManualClock::new(0);
        let rl = limiter(clock.clone());
        for _ in 0..5 {
            rl.check("reset:x", reset_rate()).unwrap();
        }
        assert!(rl.check("reset:x", reset_rate()).is_err());
        clock.advance(Duration::from_secs(7200));
        assert_eq!(rl.sweep_idle(), 0);
        // 2 h at 5/day is ~0.42 tokens: still limited.
        assert!(rl.check("reset:x", reset_rate()).is_err());
        // Once it has fully refilled (and is idle), it is dropped.
        clock.advance(Duration::from_secs(2 * 86_400));
        assert_eq!(rl.sweep_idle(), 1);
        rl.check("reset:x", reset_rate()).unwrap();
    }
}
