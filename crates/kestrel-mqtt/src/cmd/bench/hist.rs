//! A small latency histogram in the style of `HdrHistogram` (ADR-090).
//!
//! Values (nanoseconds) go into buckets whose width grows with the value, so
//! the *relative* error stays below 1/128 (0.8 %) from 1 ns to hours, in a
//! fixed 58 KiB. Recording is one shift, one add: cheap enough for the hot
//! path, and nothing is allocated after `new`.
//!
//! ```text
//!   value < 256            -> bucket = value                 (exact)
//!   256 <= value < 512     -> buckets of width 2
//!   512 <= value < 1024    -> buckets of width 4   ... and so on
//!   every doubling of the value gets 128 buckets
//! ```

/// Bits of precision: 2^8 = 256 buckets for the first range, 128 for each
/// further doubling.
const PRECISION_BITS: u32 = 8;
/// Values below this are stored exactly.
const EXACT_BELOW: u64 = 1 << PRECISION_BITS;
/// Buckets per doubling.
const HALF: u64 = EXACT_BELOW / 2;
/// Enough buckets for any `u64`: the largest shift is `63 - (PRECISION_BITS - 1)`.
const BUCKETS: usize = ((64 - PRECISION_BITS + 1) as usize) * (HALF as usize) + HALF as usize;

/// Counts of recorded values, by bucket.
#[derive(Clone, Debug)]
pub struct Histogram {
    counts: Vec<u64>,
    total: u64,
    min: u64,
    max: u64,
    sum: u128,
}

impl Default for Histogram {
    fn default() -> Self {
        Self::new()
    }
}

impl Histogram {
    /// An empty histogram.
    #[must_use]
    pub fn new() -> Self {
        Self {
            counts: vec![0; BUCKETS],
            total: 0,
            min: u64::MAX,
            max: 0,
            sum: 0,
        }
    }

    /// Which bucket `value` falls into.
    fn index(value: u64) -> usize {
        if value < EXACT_BELOW {
            return value as usize;
        }
        // `msb` is the position of the highest set bit; shifting right by
        // `shift` keeps the top PRECISION_BITS bits (a number in HALF..2*HALF).
        let msb = value.ilog2();
        let shift = msb - (PRECISION_BITS - 1);
        (HALF as usize) * (shift as usize) + (value >> shift) as usize
    }

    /// The largest value that falls into bucket `index`.
    fn upper_edge(index: usize) -> u64 {
        if (index as u64) < EXACT_BELOW {
            return index as u64;
        }
        let shift = (index as u64 / HALF) - 1;
        let sub = index as u64 - HALF * shift;
        // u128: the very last bucket would overflow a u64 by one.
        let upper = ((u128::from(sub) + 1) << shift) - 1;
        u64::try_from(upper).unwrap_or(u64::MAX)
    }

    /// Records one value.
    pub fn record(&mut self, value: u64) {
        if let Some(slot) = self.counts.get_mut(Self::index(value)) {
            *slot += 1;
        }
        self.total += 1;
        self.sum += u128::from(value);
        self.min = self.min.min(value);
        self.max = self.max.max(value);
    }

    /// Adds another histogram's counts (subscribers record separately, the
    /// report merges them).
    pub fn merge(&mut self, other: &Self) {
        for (mine, theirs) in self.counts.iter_mut().zip(&other.counts) {
            *mine += theirs;
        }
        self.total += other.total;
        self.sum += other.sum;
        self.min = self.min.min(other.min);
        self.max = self.max.max(other.max);
    }

    /// How many values were recorded.
    #[must_use]
    pub fn count(&self) -> u64 {
        self.total
    }

    /// Smallest recorded value (0 when empty).
    #[must_use]
    pub fn min(&self) -> u64 {
        if self.total == 0 { 0 } else { self.min }
    }

    /// Largest recorded value (exact).
    #[must_use]
    pub fn max(&self) -> u64 {
        self.max
    }

    /// Mean of the recorded values (exact).
    #[must_use]
    pub fn mean(&self) -> u64 {
        if self.total == 0 {
            return 0;
        }
        u64::try_from(self.sum / u128::from(self.total)).unwrap_or(u64::MAX)
    }

    /// The value below which a fraction `q` (0.0..=1.0) of the recordings
    /// fall, as the upper edge of its bucket (never above the real maximum).
    #[must_use]
    pub fn quantile(&self, q: f64) -> u64 {
        if self.total == 0 {
            return 0;
        }
        // The rank is the position of the wanted value in sorted order.
        let rank = ((q.clamp(0.0, 1.0) * self.total as f64).ceil() as u64).clamp(1, self.total);
        let mut seen = 0;
        for (index, &count) in self.counts.iter().enumerate() {
            seen += count;
            if seen >= rank {
                return Self::upper_edge(index).min(self.max).max(self.min);
            }
        }
        self.max
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_values_are_exact() {
        let mut h = Histogram::new();
        for v in 1..=100 {
            h.record(v);
        }
        assert_eq!(h.count(), 100);
        assert_eq!(h.quantile(0.5), 50);
        assert_eq!(h.quantile(0.99), 99);
        assert_eq!(h.quantile(1.0), 100);
        assert_eq!(h.min(), 1);
        assert_eq!(h.max(), 100);
    }

    #[test]
    fn relative_error_is_below_one_percent() {
        // Every value maps to a bucket whose upper edge is within 1/128 above it.
        for shift in 0..56 {
            for offset in [0u64, 1, 12_345, 999_999] {
                let v = (1u64 << shift) + offset;
                let edge = Histogram::upper_edge(Histogram::index(v));
                assert!(edge >= v, "edge {edge} below value {v}");
                assert!(
                    (edge - v) as f64 <= v as f64 / 128.0 + 1.0,
                    "value {v}: edge {edge}"
                );
            }
        }
    }

    #[test]
    fn extremes_do_not_overflow() {
        let mut h = Histogram::new();
        h.record(0);
        h.record(u64::MAX);
        assert_eq!(h.count(), 2);
        assert_eq!(h.max(), u64::MAX);
        assert_eq!(h.quantile(1.0), u64::MAX);
        assert_eq!(Histogram::index(u64::MAX) + 1, BUCKETS);
    }

    #[test]
    fn percentiles_are_monotonic_and_close() {
        let mut h = Histogram::new();
        // 1 ms .. 1 s, uniformly: the p99 must be near 0.99 s.
        for i in 1..=10_000u64 {
            h.record(i * 100_000);
        }
        let points = [0.5, 0.9, 0.99, 0.999, 1.0].map(|q| h.quantile(q));
        assert!(points.windows(2).all(|w| w[0] <= w[1]), "{points:?}");
        let p99 = h.quantile(0.99) as f64;
        assert!((p99 - 990_000_000.0).abs() < 990_000_000.0 * 0.01, "{p99}");
    }

    #[test]
    fn merge_adds_counts() {
        let (mut a, mut b) = (Histogram::new(), Histogram::new());
        a.record(10);
        b.record(1_000_000);
        a.merge(&b);
        assert_eq!(a.count(), 2);
        assert_eq!(a.min(), 10);
        assert_eq!(a.max(), 1_000_000);
        assert_eq!(a.quantile(1.0), 1_000_000);
    }

    #[test]
    fn empty_histogram_reports_zero() {
        let h = Histogram::new();
        assert_eq!(
            (h.count(), h.min(), h.max(), h.mean(), h.quantile(0.5)),
            (0, 0, 0, 0, 0)
        );
    }
}
