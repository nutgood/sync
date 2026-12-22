//! Distributions and number formatting (PT-11.8).

use hdrhistogram::Histogram;
use serde::{Deserialize, Serialize};

/// Summary of a distribution: count, mean, p50, p90, p99, max.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Summary {
    /// Samples.
    pub n: u64,
    /// Mean.
    pub mean: f64,
    /// Median.
    pub p50: u64,
    /// 90th percentile.
    pub p90: u64,
    /// 99th percentile.
    pub p99: u64,
    /// Maximum.
    pub max: u64,
    /// Sum of samples.
    pub sum: u64,
}

impl Summary {
    /// Percentiles clamped to the exact maximum (histogram buckets report the highest
    /// value equivalent to a sample, which can exceed the largest sample by < 0.1%).
    pub fn clamped(mut self) -> Summary {
        self.p50 = self.p50.min(self.max);
        self.p90 = self.p90.min(self.max);
        self.p99 = self.p99.min(self.max);
        self
    }
}

/// A recorder of non-negative integer samples (exact sum and max; percentiles at 3
/// significant digits).
#[derive(Clone, Debug)]
pub struct Dist {
    h: Histogram<u64>,
    sum: u64,
    max: u64,
}

impl Default for Dist {
    fn default() -> Self {
        Self::new()
    }
}

impl Dist {
    /// An empty distribution.
    pub fn new() -> Self {
        Dist {
            // 3 significant digits over the whole u64 range cannot fail.
            h: Histogram::new(3).unwrap_or_else(|_| unreachable_hist()),
            sum: 0,
            max: 0,
        }
    }

    /// Records one sample.
    pub fn record(&mut self, v: u64) {
        // Auto-resizing histogram: recording a u64 cannot fail.
        let _ = self.h.record(v);
        self.sum = self.sum.saturating_add(v);
        self.max = self.max.max(v);
    }

    /// Adds another distribution.
    pub fn merge(&mut self, o: &Dist) {
        let _ = self.h.add(&o.h);
        self.sum = self.sum.saturating_add(o.sum);
        self.max = self.max.max(o.max);
    }

    /// Number of samples.
    pub fn len(&self) -> u64 {
        self.h.len()
    }

    /// Whether empty.
    pub fn is_empty(&self) -> bool {
        self.h.is_empty()
    }

    /// The summary.
    pub fn summary(&self) -> Summary {
        let n = self.h.len();
        if n == 0 {
            return Summary::default();
        }
        Summary {
            n,
            mean: self.sum as f64 / n as f64,
            p50: self.h.value_at_quantile(0.50),
            p90: self.h.value_at_quantile(0.90),
            p99: self.h.value_at_quantile(0.99),
            max: self.max,
            sum: self.sum,
        }
        .clamped()
    }
}

fn unreachable_hist() -> Histogram<u64> {
    // `Histogram::new(3)` only fails for precision > 5.
    match Histogram::new_with_bounds(1, u64::MAX, 2) {
        Ok(h) => h,
        Err(e) => panic!("histogram: {e}"),
    }
}

/// Integer with thousands separators.
pub fn int(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// A float with 3 significant digits (thousands separators above 1000).
pub fn sig3(x: f64) -> String {
    if !x.is_finite() {
        return "–".into();
    }
    let a = x.abs();
    if a >= 1000.0 {
        return int(x.round() as u64);
    }
    if a == 0.0 {
        return "0".into();
    }
    let digits = 2 - a.log10().floor() as i32;
    let d = digits.clamp(0, 6) as usize;
    format!("{x:.d$}")
}

/// A duration in seconds with 3 significant digits and a unit.
pub fn dur(secs: f64) -> String {
    if secs >= 3600.0 {
        format!("{} h", sig3(secs / 3600.0))
    } else if secs >= 60.0 {
        format!("{} min", sig3(secs / 60.0))
    } else if secs >= 1.0 {
        format!("{} s", sig3(secs))
    } else if secs >= 1e-3 {
        format!("{} ms", sig3(secs * 1e3))
    } else {
        format!("{} µs", sig3(secs * 1e6))
    }
}

/// Bytes in B, KiB, MiB, GiB (powers of 1024), 3 significant digits.
pub fn bytes(b: f64) -> String {
    const K: f64 = 1024.0;
    if b >= K * K * K * K {
        format!("{} TiB", sig3(b / (K * K * K * K)))
    } else if b >= K * K * K {
        format!("{} GiB", sig3(b / (K * K * K)))
    } else if b >= K * K {
        format!("{} MiB", sig3(b / (K * K)))
    } else if b >= K {
        format!("{} KiB", sig3(b / K))
    } else {
        format!("{} B", sig3(b))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// PT-11.8 number formats.
    #[test]
    fn formats_pt_11_8() {
        assert_eq!(int(0), "0");
        assert_eq!(int(999), "999");
        assert_eq!(int(1000), "1,000");
        assert_eq!(int(1_234_567), "1,234,567");
        assert_eq!(sig3(4.56789), "4.57");
        assert_eq!(sig3(31.4159), "31.4");
        assert_eq!(sig3(314.159), "314");
        assert_eq!(sig3(0.0123456), "0.0123");
        assert_eq!(sig3(12345.6), "12,346");
        assert_eq!(dur(0.000_012_3), "12.3 µs");
        assert_eq!(dur(0.5), "500 ms");
        assert_eq!(dur(75.0), "1.25 min");
        assert_eq!(bytes(512.0), "512 B");
        assert_eq!(bytes(4096.0), "4.00 KiB");
        assert_eq!(bytes(3.0 * 1024.0 * 1024.0 * 1024.0), "3.00 GiB");
    }

    #[test]
    fn dist_summary() {
        let mut d = Dist::new();
        assert_eq!(d.summary(), Summary::default());
        for v in 1..=100 {
            d.record(v);
        }
        let s = d.summary();
        assert_eq!(s.n, 100);
        assert_eq!(s.max, 100);
        assert_eq!(s.sum, 5050);
        assert!((s.mean - 50.5).abs() < 1e-9);
        assert_eq!(s.p50, 50);
        assert_eq!(s.p99, 99);
        let mut e = Dist::new();
        e.record(1000);
        e.merge(&d);
        assert_eq!(e.summary().max, 1000);
        assert_eq!(e.len(), 101);
    }
}
