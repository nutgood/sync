//! Keep concurrent requests below the transport deadline on shared links.
//! A rate is a per-API hint, independent in each direction. No file data
//! or user identifiers are kept here.

use super::{Error, IN_FLIGHT, PART, Range};
use crate::host::Host;
use std::cell::Cell;

#[derive(Default)]
pub(crate) struct Rates {
    pub(super) upload: Pace,
    pub(super) download: Pace,
}

#[derive(Default)]
pub(super) struct Pace(Cell<Option<(u64, usize)>>);

impl Pace {
    fn width(&self, now: u64) -> usize {
        self.0
            .get()
            .filter(|(when, _)| now.checked_sub(*when).is_some_and(|age| age < 120_000))
            .map_or(1, |(_, n)| n)
    }
    fn observe(&self, start: u64, end: u64, bytes: u64) {
        if bytes < 256 * 1024 {
            return;
        }
        // A single 4 MiB part takes almost 17 s on a 2 Mbps uplink.
        // Target 20 seconds in flight, leaving room for delay and jitter.
        let elapsed = end.saturating_sub(start).max(1);
        let n = bytes.saturating_mul(20_000) / elapsed / u64::from(PART);
        self.0
            .set(Some((end, n.clamp(1, IN_FLIGHT as u64) as usize)));
    }
    pub(super) async fn stream(
        &self,
        host: &Host,
        range: Range<u64>,
        mut send: impl AsyncFnMut(Range<u64>, usize) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut at = range.start;
        loop {
            let start = host.now_ms();
            let width = self.width(start);
            // On fast links allow the request queue to refill immediately.
            // Slower links get a fresh estimate after every window.
            let count = if width == IN_FLIGHT { 4 * width } else { width };
            let next = range.end.min(at + count as u64 * u64::from(PART));
            if let Err(error) = send(at..next, width).await {
                if super::transient(&error) {
                    self.0.set(None);
                }
                return Err(error);
            }
            self.observe(start, host.now_ms(), next - at);
            if next == range.end {
                return Ok(());
            }
            at = next;
        }
    }
}

#[test]
fn delay_limits_parallelism_and_stale_samples_expire() {
    let rate = Pace::default();
    assert_eq!(rate.width(0), 1);
    rate.observe(0, 17_000, u64::from(PART));
    assert_eq!(rate.width(18_000), 1);
    rate.observe(18_000, 27_000, u64::from(PART));
    assert_eq!(rate.width(27_001), 2);
    rate.observe(28_000, 29_000, 2 * u64::from(PART));
    assert_eq!(rate.width(29_010), IN_FLIGHT);
    rate.observe(29_010, 45_000, 64);
    assert_eq!(rate.width(45_000), IN_FLIGHT);
    assert_eq!(rate.width(149_000), 1);
    assert_eq!(rate.width(1_000), 1);
}
