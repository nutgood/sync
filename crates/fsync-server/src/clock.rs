//! Injectable time source (server.md S-2.1).
//!
//! Every protocol-relevant time decision (expiry of sessions, leases, reservations,
//! invitations and enrollments; retention; truncation; GC; request-timestamp skew; ID
//! token `exp`; grant expiry) MUST read a [`Clock`]. Only transport timers use
//! `tokio::time`.

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;
#[cfg(not(target_arch = "wasm32"))]
use std::time::{SystemTime, UNIX_EPOCH};
#[cfg(target_arch = "wasm32")]
use web_time::{SystemTime, UNIX_EPOCH};

/// Unix epoch milliseconds, UTC.
pub type Ms = i64;

/// One day in milliseconds (server.md S-2.1).
pub const DAY: Ms = 86_400_000;

/// A source of "now". Implementations MUST be cheap and thread-safe.
pub trait Clock: Send + Sync + 'static {
    fn now_ms(&self) -> Ms;
}

/// Current system time in [`Ms`]. Times before the epoch read as 0, times past
/// `i64::MAX` ms saturate.
pub fn system_ms() -> Ms {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => duration_ms(d),
        Err(_) => 0,
    }
}

/// A `Duration` as whole milliseconds, saturating at `i64::MAX`.
pub fn duration_ms(d: Duration) -> Ms {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

/// `a += delta`, saturating, atomically.
fn saturating_add_atomic(a: &AtomicI64, delta: i64) {
    let mut cur = a.load(Ordering::SeqCst);
    loop {
        match a.compare_exchange_weak(
            cur,
            cur.saturating_add(delta),
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) => return,
            Err(actual) => cur = actual,
        }
    }
}

/// The production clock: `SystemTime::now()`.
#[derive(Copy, Clone, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> Ms {
        system_ms()
    }
}

/// A frozen clock moved only by the test. Unit tests only: it never moves by itself, so
/// it must not be used with HTTP request MACs or `Date` headers (server.md S-2.1).
#[derive(Debug)]
pub struct ManualClock(AtomicI64);

impl ManualClock {
    pub fn new(start: Ms) -> Arc<Self> {
        Arc::new(ManualClock(AtomicI64::new(start)))
    }

    pub fn set(&self, t: Ms) {
        self.0.store(t, Ordering::SeqCst);
    }

    /// Moves the clock forward by `d` (saturating).
    pub fn advance(&self, d: Duration) {
        saturating_add_atomic(&self.0, duration_ms(d));
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> Ms {
        self.0.load(Ordering::SeqCst)
    }
}

/// System time plus a shared, monotonically growing offset (server.md S-2.1). Used by
/// E2E and integration tests (`TestServer`, S-16): clients build their test clock from
/// [`OffsetClock::offset_handle`], so client and server time move together on
/// [`OffsetClock::advance`].
#[derive(Debug, Clone)]
pub struct OffsetClock {
    offset_ms: Arc<AtomicI64>,
}

impl OffsetClock {
    pub fn new(initial_offset_ms: i64) -> Arc<Self> {
        Arc::new(OffsetClock {
            offset_ms: Arc::new(AtomicI64::new(initial_offset_ms)),
        })
    }

    /// `offset += d`. Durations are non-negative, so the clock never moves back.
    pub fn advance(&self, d: Duration) {
        saturating_add_atomic(&self.offset_ms, duration_ms(d));
    }

    pub fn offset_ms(&self) -> i64 {
        self.offset_ms.load(Ordering::SeqCst)
    }

    /// The same atomic the clock reads, for client test clocks.
    pub fn offset_handle(&self) -> Arc<AtomicI64> {
        Arc::clone(&self.offset_ms)
    }
}

impl Clock for OffsetClock {
    fn now_ms(&self) -> Ms {
        system_ms().saturating_add(self.offset_ms())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// server.md S-2.1: ManualClock only moves when told to.
    #[test]
    fn manual_clock_set_and_advance() {
        let c = ManualClock::new(1_000);
        assert_eq!(c.now_ms(), 1_000);
        assert_eq!(c.now_ms(), 1_000);
        c.advance(Duration::from_secs(2));
        assert_eq!(c.now_ms(), 3_000);
        c.set(DAY);
        assert_eq!(c.now_ms(), 86_400_000);
        c.set(i64::MAX - 1);
        c.advance(Duration::from_secs(1));
        assert_eq!(c.now_ms(), i64::MAX, "advance saturates");
    }

    /// server.md S-2.1: OffsetClock = system time + shared offset; advance is monotone
    /// and visible through the offset handle.
    #[test]
    fn offset_clock_shares_offset() {
        let c = OffsetClock::new(10 * DAY);
        let before = system_ms();
        let now = c.now_ms();
        assert!(now >= before + 10 * DAY);
        let handle = c.offset_handle();
        c.advance(Duration::from_secs(3_600));
        assert_eq!(handle.load(Ordering::SeqCst), 10 * DAY + 3_600_000);
        assert_eq!(c.offset_ms(), 10 * DAY + 3_600_000);
        assert!(c.now_ms() >= now + 3_600_000);
        // A client advancing through the shared handle moves the server too.
        handle.fetch_add(1_000, Ordering::SeqCst);
        assert_eq!(c.offset_ms(), 10 * DAY + 3_601_000);
    }

    #[test]
    fn system_clock_is_close_to_system_time() {
        let a = system_ms();
        let b = SystemClock.now_ms();
        assert!(b >= a && b - a < 60_000);
        assert!(a > 1_700_000_000_000, "clock is after 2023");
    }

    #[test]
    fn clock_is_object_safe() {
        let c: Arc<dyn Clock> = ManualClock::new(5);
        assert_eq!(c.now_ms(), 5);
    }
}
