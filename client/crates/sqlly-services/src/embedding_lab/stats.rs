//! Small deterministic statistics helpers shared by the Embedding Observatory
//! and the index lab's sampling estimates.

use serde::{Deserialize, Serialize};

use super::NormHistogramBin;

/// z for a two-sided 95% normal interval.
pub(crate) const Z_95: f64 = 1.959_963_984_540_054;

/// How an uncertainty interval was computed, so the UI can say it in words.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntervalMethod {
    /// Wilson score interval for a proportion.
    Wilson,
    /// Mean ± 1.96 standard errors (normal approximation).
    NormalApproximation,
    /// Welch standard error for a difference of two independent means.
    WelchDifference,
}

/// A 95% interval around an observed statistic. `None` bounds mean the
/// sample was too small to say anything.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Uncertainty {
    pub method: IntervalMethod,
    pub confidence: f64,
    pub lower: Option<f64>,
    pub upper: Option<f64>,
    pub sample_size: usize,
}

impl Uncertainty {
    pub(crate) fn unavailable(method: IntervalMethod, sample_size: usize) -> Self {
        Self {
            method,
            confidence: 0.95,
            lower: None,
            upper: None,
            sample_size,
        }
    }

    /// Whether the whole interval lies on one side of `threshold`.
    pub fn excludes(&self, threshold: f64) -> Option<bool> {
        match (self.lower, self.upper) {
            (Some(lower), Some(upper)) => Some(threshold < lower || threshold > upper),
            _ => None,
        }
    }
}

pub(crate) fn wilson_interval(successes: usize, trials: usize) -> Uncertainty {
    if trials == 0 {
        return Uncertainty::unavailable(IntervalMethod::Wilson, 0);
    }
    let successes = successes.min(trials);
    let n = trials as f64;
    let p = successes as f64 / n;
    let z2 = Z_95 * Z_95;
    let denom = 1.0 + z2 / n;
    let centre = (p + z2 / (2.0 * n)) / denom;
    let half = Z_95 * ((p * (1.0 - p) / n) + z2 / (4.0 * n * n)).sqrt() / denom;
    Uncertainty {
        method: IntervalMethod::Wilson,
        confidence: 0.95,
        lower: Some((centre - half).clamp(0.0, 1.0)),
        upper: Some((centre + half).clamp(0.0, 1.0)),
        sample_size: trials,
    }
}

/// Mean and normal-approximation interval of `values`.
pub(crate) fn mean_interval(values: &[f64]) -> (Option<f64>, Uncertainty) {
    let n = values.len();
    if n == 0 {
        return (
            None,
            Uncertainty::unavailable(IntervalMethod::NormalApproximation, 0),
        );
    }
    let mean = values.iter().sum::<f64>() / n as f64;
    if n < 2 {
        return (
            Some(mean),
            Uncertainty::unavailable(IntervalMethod::NormalApproximation, n),
        );
    }
    let variance = values.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / (n - 1) as f64;
    let half = Z_95 * (variance / n as f64).sqrt();
    (
        Some(mean),
        Uncertainty {
            method: IntervalMethod::NormalApproximation,
            confidence: 0.95,
            lower: Some(mean - half),
            upper: Some(mean + half),
            sample_size: n,
        },
    )
}

/// Interval for `mean_b - mean_a` from two independent summaries.
pub(crate) fn welch_difference_interval(
    a: (f64, Option<f64>, usize),
    b: (f64, Option<f64>, usize),
) -> Uncertainty {
    let (mean_a, sd_a, n_a) = a;
    let (mean_b, sd_b, n_b) = b;
    let (Some(sd_a), Some(sd_b)) = (sd_a, sd_b) else {
        return Uncertainty::unavailable(IntervalMethod::WelchDifference, n_a.min(n_b));
    };
    if n_a < 2 || n_b < 2 {
        return Uncertainty::unavailable(IntervalMethod::WelchDifference, n_a.min(n_b));
    }
    let se = (sd_a * sd_a / n_a as f64 + sd_b * sd_b / n_b as f64).sqrt();
    let delta = mean_b - mean_a;
    Uncertainty {
        method: IntervalMethod::WelchDifference,
        confidence: 0.95,
        lower: Some(delta - Z_95 * se),
        upper: Some(delta + Z_95 * se),
        sample_size: n_a.min(n_b),
    }
}

/// Type-7 percentile over already-sorted `f64` samples; `None` when nothing
/// was sampled or `percentile` is non-finite.
pub(crate) fn sorted_percentile(sorted: &[f64], percentile: f64) -> Option<f64> {
    if sorted.is_empty() || !percentile.is_finite() {
        return None;
    }
    let clamped = percentile.clamp(0.0, 1.0);
    let position = (sorted.len() - 1) as f64 * clamped;
    let lower = position.floor() as usize;
    let upper = position.ceil() as usize;
    let fraction = position - lower as f64;
    Some(sorted[lower] + fraction * (sorted[upper] - sorted[lower]))
}

pub(crate) fn build_histogram(
    sorted: &[f64],
    min: f64,
    max: f64,
    bins: usize,
) -> Vec<NormHistogramBin> {
    if sorted.is_empty() || bins == 0 || !min.is_finite() || !max.is_finite() || max < min {
        return Vec::new();
    }
    let span = (max - min).max(1e-9);
    if !span.is_finite() {
        return Vec::new();
    }
    let width = span / (bins as f64);
    let mut counts = vec![0usize; bins];
    for &value in sorted {
        if !value.is_finite() {
            continue;
        }
        let idx = (((value - min) / width).floor().max(0.0) as usize).min(bins - 1);
        counts[idx] += 1;
    }
    (0..bins)
        .map(|i| NormHistogramBin {
            lower: min + (i as f64) * width,
            upper: if i + 1 == bins {
                max
            } else {
                min + ((i + 1) as f64) * width
            },
            count: counts[i],
        })
        .collect()
}

pub(crate) fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

pub(crate) fn dot(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b.iter()).map(|(x, y)| x * y).sum()
}

pub(crate) fn cosine_similarity(a: &[f32], b: &[f32]) -> Option<f64> {
    crate::lance_util::cosine_similarity(a, b)
}

pub(crate) fn squared_l2(a: &[f32], b: &[f32]) -> f64 {
    crate::lance_util::squared_l2(a, b).unwrap_or(f64::INFINITY)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sorted_percentile_interpolates_like_type_7_and_handles_empty_input() {
        assert_eq!(sorted_percentile(&[], 0.5), None);
        let sorted = [1.0, 2.0, 3.0, 4.0];
        assert_eq!(sorted_percentile(&sorted, 0.0), Some(1.0));
        assert_eq!(sorted_percentile(&sorted, 0.5), Some(2.5));
        assert_eq!(sorted_percentile(&sorted, 1.0), Some(4.0));
        assert_eq!(sorted_percentile(&sorted, 0.25), Some(1.75));
    }

    #[test]
    fn wilson_interval_brackets_the_observed_rate_and_stays_in_range() {
        let interval = wilson_interval(2, 100);
        let (lower, upper) = (interval.lower.unwrap(), interval.upper.unwrap());
        assert!(lower > 0.0 && lower < 0.02 && upper > 0.02 && upper < 0.08);
        let none = wilson_interval(0, 10);
        assert_eq!(none.lower, Some(0.0));
        assert!(wilson_interval(0, 0).lower.is_none());
    }

    #[test]
    fn welch_interval_needs_spread_and_two_observations_per_side() {
        let interval = welch_difference_interval((1.0, Some(0.1), 50), (1.2, Some(0.1), 50));
        assert!(interval.excludes(0.0).unwrap());
        assert!(
            welch_difference_interval((1.0, None, 50), (1.2, Some(0.1), 50))
                .lower
                .is_none()
        );
    }

    #[test]
    fn percentile_wilson_and_vector_helpers_guard_invalid_inputs() {
        let sorted = [1.0, 2.0, 3.0];
        assert_eq!(sorted_percentile(&sorted, f64::NAN), None);
        assert_eq!(sorted_percentile(&sorted, -1.0), Some(1.0));
        assert_eq!(sorted_percentile(&sorted, 2.0), Some(3.0));

        let clamped = wilson_interval(20, 10);
        assert!(clamped.lower.unwrap().is_finite());
        assert!((clamped.upper.unwrap() - 1.0).abs() < 1e-12);

        assert_eq!(cosine_similarity(&[1.0, 0.0], &[1.0]), None);
        assert_eq!(squared_l2(&[1.0, 0.0], &[1.0]), f64::INFINITY);

        assert!(build_histogram(&[1.0, 2.0], f64::NAN, 2.0, 4).is_empty());
        assert!(build_histogram(&[1.0, 2.0], 1.0, f64::INFINITY, 4).is_empty());
        assert!(build_histogram(&[1.0, 2.0], 3.0, 1.0, 4).is_empty());
        assert!(build_histogram(&[0.0], -1e308, 1e308, 4).is_empty());
        let hist = build_histogram(&[0.0, f64::NAN, f64::INFINITY, 1.0], 0.0, 1.0, 2);
        let total: usize = hist.iter().map(|b| b.count).sum();
        assert_eq!(total, 2);
    }
}
