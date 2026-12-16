use serde::{Deserialize, Serialize};

use crate::error::{Result, RetrievalError};
use crate::evidence::{LatencyMeasurement, LatencySource};
use crate::metric::MetricValue;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LatencyPercentile {
    P50,
    P95,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LatencyPercentiles {
    pub p50_nanos: f64,
    pub p95_nanos: f64,
}

pub fn type_7_percentile(samples: &[u64], percentile: f64) -> Result<MetricValue<f64>> {
    if !percentile.is_finite() || !(0.0..=1.0).contains(&percentile) {
        return Err(RetrievalError::InvalidDomain(
            "percentile must be finite and between zero and one".into(),
        ));
    }
    if samples.is_empty() {
        return Ok(MetricValue::not_applicable(
            "no latency samples were supplied",
        ));
    }
    let mut samples = samples.to_vec();
    samples.sort_unstable();
    let value = type_7_percentile_sorted(&samples, percentile)?;
    Ok(MetricValue::available(value))
}

fn type_7_percentile_sorted(sorted: &[u64], percentile: f64) -> Result<f64> {
    let position = (sorted.len() - 1) as f64 * percentile;
    let lower = position.floor() as usize;
    let upper = position.ceil() as usize;
    let fraction = position - lower as f64;
    let lower = sorted[lower] as f64;
    let upper = sorted[upper] as f64;
    let value = lower + fraction * (upper - lower);
    if !value.is_finite() {
        return Err(RetrievalError::InvalidDomain(
            "latency interpolation produced a non-finite value".into(),
        ));
    }
    Ok(value)
}

pub fn measured_latency_percentiles(
    timings: &[LatencyMeasurement],
) -> Result<MetricValue<LatencyPercentiles>> {
    let mut samples: Vec<_> = timings
        .iter()
        .filter(|timing| timing.source == LatencySource::Measured)
        .map(|timing| timing.nanos)
        .collect();
    if samples.is_empty() {
        return Ok(MetricValue::not_applicable(
            "no measured latency samples; declared fixture timings are not benchmark evidence",
        ));
    }
    samples.sort_unstable();
    let p50 = type_7_percentile_sorted(&samples, 0.50)?;
    let p95 = type_7_percentile_sorted(&samples, 0.95)?;
    Ok(MetricValue::available(LatencyPercentiles {
        p50_nanos: p50,
        p95_nanos: p95,
    }))
}
