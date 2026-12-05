//! Deterministic quantile and percentile calculations for benchmark samples.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Quantiles {
    pub p50: f64,
    pub p95: f64,
    pub p99: f64,
    pub max: f64,
    pub samples: usize,
}

/// Nearest-rank percentile on sorted microsecond samples. Keeping this local
/// avoids adding a statistics crate to the benchmark dependency graph.
pub fn quantiles(mut micros: Vec<u128>) -> Quantiles {
    micros.sort_unstable();
    Quantiles {
        p50: percentile(&micros, 0.50),
        p95: percentile(&micros, 0.95),
        p99: percentile(&micros, 0.99),
        max: micros.last().copied().unwrap_or(0) as f64,
        samples: micros.len(),
    }
}

fn percentile(sorted: &[u128], fraction: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let rank = (fraction * sorted.len() as f64).ceil() as usize;
    let index = rank.saturating_sub(1).min(sorted.len() - 1);
    sorted[index] as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantiles_use_nearest_rank() {
        let samples: Vec<u128> = (1..=100).collect();
        let summary = quantiles(samples);
        assert_eq!(summary.p50, 50.0);
        assert_eq!(summary.p95, 95.0);
        assert_eq!(summary.p99, 99.0);
        assert_eq!(summary.max, 100.0);
        assert_eq!(summary.samples, 100);
    }

    #[test]
    fn empty_samples_do_not_panic() {
        let summary = quantiles(Vec::new());
        assert_eq!(summary.samples, 0);
        assert_eq!(summary.p95, 0.0);
    }
}
