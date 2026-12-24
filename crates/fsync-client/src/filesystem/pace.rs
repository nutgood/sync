//! Keep bulk traffic from filling seconds of a shared link's queue.
//! These per-API estimates are independent in each direction. No file
//! data or user identifiers are kept here.

use super::{IN_FLIGHT, PART};
use std::cell::Cell;

#[derive(Default)]
pub(crate) struct Rates {
    pub(super) upload: Pace,
    pub(super) download: Pace,
}

// Start small enough for slow mobile uplinks. One 4 MiB request already
// exceeds the browser's 60 s deadline at 0.5 Mbps.
pub(super) const PROBE: u64 = 1024 * 1024;
pub(super) const MIN_PART: u64 = 64 * 1024;
const QUEUE_MS: u64 = 1250;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Window {
    pub(super) part: u64,
    pub(super) width: usize,
}

const FIRST: Window = Window {
    part: PROBE,
    width: 1,
};

#[derive(Default)]
pub(super) struct Pace(Cell<Option<(u64, Window)>>);

impl Pace {
    pub(super) fn window(&self, now: u64) -> Window {
        self.0
            .get()
            .filter(|(when, _)| now.checked_sub(*when).is_some_and(|age| age < 120_000))
            .map_or(FIRST, |(_, window)| window)
    }
    pub(super) fn observe(&self, start: u64, end: u64, bytes: u64) {
        if bytes < MIN_PART {
            return;
        }
        // Four full parts take over 11 seconds on a 12 Mbps uplink.
        // Aim for about a second of queued data, while overlapping
        // requests to hide network round trips. Refill as replies arrive.
        let budget = bytes.saturating_mul(QUEUE_MS) / end.saturating_sub(start).max(1);
        let mut part = u64::from(PART);
        while part > MIN_PART && 2 * part > budget {
            part /= 2;
        }
        // Even a very slow line benefits from overlapping the next
        // request with the preceding flush, within the deadline.
        let min_width = if budget >= MIN_PART / 2 { 2 } else { 1 };
        let width = (budget / part).clamp(min_width, IN_FLIGHT as u64) as usize;
        self.0.set(Some((end, Window { part, width })));
    }
    pub(super) fn slow_start(&self, now: u64) {
        self.0.set(Some((
            now,
            Window {
                part: MIN_PART,
                width: 1,
            },
        )));
    }
}

#[test]
fn limit_queued_bytes_and_expire_stale_speed_samples() {
    let rate = Pace::default();
    assert_eq!(rate.window(0), FIRST);
    for elapsed in [17_000, 4_200, 2_800, 700, 180, 50] {
        let start = 100;
        rate.observe(start, start + elapsed, u64::from(PART));
        let Window { part, width } = rate.window(start + elapsed);
        assert!((1..=IN_FLIGHT).contains(&width));
        assert!((MIN_PART..=u64::from(PART)).contains(&part));
        assert!(width as u64 * part * elapsed <= QUEUE_MS * u64::from(PART));
        if elapsed < 200 {
            assert_eq!(width, IN_FLIGHT);
            assert_eq!(part, u64::from(PART));
        } else {
            assert!(width >= 2);
        }
    }
    rate.observe(150, 45_000, 64);
    assert_eq!(rate.window(45_000).width, IN_FLIGHT);
    assert_eq!(rate.window(120_150), FIRST);
    assert_eq!(rate.window(100), FIRST);
    rate.observe(100, 60_100, MIN_PART);
    assert_eq!(
        rate.window(60_100),
        Window {
            part: MIN_PART,
            width: 1
        }
    );
}
