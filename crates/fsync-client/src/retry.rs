//! Retries (client.md C-17): backoff (C-17.2) and idempotency keys (C-17.3).

use fsync_crypto::rng;

use crate::config::{BACKOFF_BASE_MS, BACKOFF_CAP_MS};
use crate::error::Error;

/// C-17.2: `delay = min(CAP, BASE * 2^attempt) * (0.5 + 0.5 * r)`, `r = rng::u32() / 2^32`;
/// `attempt` resets after a success.
#[derive(Clone, Debug, Default)]
pub(crate) struct Backoff {
    attempt: u32,
}

impl Backoff {
    pub(crate) fn new() -> Self {
        Backoff { attempt: 0 }
    }

    /// The delay for the current attempt, then counts it.
    pub(crate) fn next_delay(&mut self) -> u64 {
        let r = rng::u32().unwrap_or(u32::MAX / 2);
        let d = delay(self.attempt, r);
        self.attempt = self.attempt.saturating_add(1);
        d
    }

    pub(crate) fn reset(&mut self) {
        self.attempt = 0;
    }
}

/// The C-17.2 formula with an explicit random value.
pub(crate) fn delay(attempt: u32, r: u32) -> u64 {
    let exp = BACKOFF_BASE_MS.saturating_mul(1u64.checked_shl(attempt.min(63)).unwrap_or(u64::MAX));
    let capped = exp.min(BACKOFF_CAP_MS);
    // capped * (0.5 + 0.5 * r / 2^32), in integers.
    let half = capped / 2;
    half + ((half as u128 * u128::from(r)) >> 32) as u64
}

/// C-17.3: hex of 16 bytes from `rng::fill`.
pub(crate) fn idempotency_key() -> Result<String, Error> {
    let mut b = [0u8; 16];
    rng::fill(&mut b)?;
    Ok(hex::encode(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// client.md C-17.2: exponential from 500 ms, capped at 60 s, jitter in [0.5, 1.0).
    #[test]
    fn backoff_formula() {
        assert_eq!(delay(0, 0), 250);
        assert_eq!(delay(0, u32::MAX), 499);
        assert_eq!(delay(1, 0), 500);
        assert_eq!(delay(3, 0), 2000);
        assert_eq!(delay(20, 0), 30_000);
        assert!(delay(20, u32::MAX) < 60_000);
        assert_eq!(delay(200, 0), 30_000);
        let mut b = Backoff::new();
        let d0 = b.next_delay();
        assert!((250..500).contains(&d0));
        b.reset();
        assert!(b.next_delay() < 500);
    }

    /// client.md C-17.3: 32 lowercase hex digits, fresh each time.
    #[test]
    fn idempotency_keys() {
        let a = idempotency_key().unwrap();
        let b = idempotency_key().unwrap();
        assert_eq!(a.len(), 32);
        assert!(
            a.bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
        assert_ne!(a, b);
    }
}
