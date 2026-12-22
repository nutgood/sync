//! `NativeClock` (client.md C-19.4).

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fsync_client::Clock;

/// Wall clock from `SystemTime::now()`; sleeps with `tokio::time::sleep` (needs a tokio
/// runtime with the time driver enabled).
#[derive(Clone, Copy, Debug, Default)]
pub struct NativeClock;

impl NativeClock {
    /// A clock.
    pub fn new() -> Self {
        NativeClock
    }
}

impl Clock for NativeClock {
    fn now_unix_ms(&self) -> u64 {
        // A clock set before 1970 reads as the epoch; the core never relies on
        // monotonicity for correctness (C-2.5).
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0)
    }

    async fn sleep_ms(&self, ms: u64) {
        // tokio saturates deadlines that overflow `Instant` to "far future".
        tokio::time::sleep(Duration::from_millis(ms)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// client.md C-19.4: `now_unix_ms` is Unix time in milliseconds.
    #[test]
    fn now_is_unix_ms() {
        let c = NativeClock::new();
        let sys = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let n = c.now_unix_ms();
        assert!(n.abs_diff(sys) < 5_000);
        // After 2020-01-01 and before 2200.
        assert!(n > 1_577_836_800_000 && n < 7_258_118_400_000);
    }

    /// client.md C-2.5 / C-19.4: `sleep_ms` waits about the given time; huge values do not
    /// panic.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn sleep_waits() {
        let c = NativeClock::new();
        let t0 = tokio::time::Instant::now();
        c.sleep_ms(1_500).await;
        assert!(t0.elapsed() >= Duration::from_millis(1_500));
        let r = tokio::time::timeout(Duration::from_secs(1), c.sleep_ms(u64::MAX)).await;
        assert!(r.is_err(), "a u64::MAX sleep must still be pending");
    }
}
