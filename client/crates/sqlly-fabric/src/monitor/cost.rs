//! Capacity units for a query, from its CPU time.
//!
//! Microsoft publishes the capacity units one warehouse core uses
//! (<https://learn.microsoft.com/en-us/fabric/enterprise/fabric-operations>)
//! and reads `allocated_cpu_time_ms / 1000` as core seconds
//! (<https://learn.microsoft.com/en-us/fabric/data-warehouse/usage-reporting>).
//! The bill itself is for the time compute nodes are active, so a query's
//! figure is an estimate of its share, not a charge. No rate is published
//! for data scanned, so scanned data is never turned into a cost.

use super::history::HistoryRow;

/// Capacity units one warehouse core uses.
pub const CU_PER_CORE: f64 = 0.538;
/// The same with query acceleration.
pub const CU_PER_CORE_ACCELERATED: f64 = 3.446;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoEstimate {
    /// Fabric reported no CPU time.
    NoCpu,
    /// Fabric did not say whether the query was accelerated, and the two
    /// rates differ more than six times.
    AccelerationUnknown,
}

/// Capacity-unit seconds for `cpu_ms` of allocated CPU time.
pub fn cu_seconds(cpu_ms: Option<i64>, accelerated: Option<bool>) -> Result<f64, NoEstimate> {
    let cpu_ms = cpu_ms.filter(|ms| *ms >= 0).ok_or(NoEstimate::NoCpu)?;
    if cpu_ms == 0 {
        return Ok(0.0);
    }
    let rate = match accelerated.ok_or(NoEstimate::AccelerationUnknown)? {
        true => CU_PER_CORE_ACCELERATED,
        false => CU_PER_CORE,
    };
    Ok(cpu_ms as f64 / 1000.0 * rate)
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CostTotal {
    pub cu_seconds: f64,
    pub estimated: usize,
    /// Queries left out of the total because they have no estimate.
    pub left_out: usize,
}

pub fn total<'a>(rows: impl IntoIterator<Item = &'a HistoryRow>) -> CostTotal {
    let mut out = CostTotal::default();
    for row in rows {
        match row.cu_seconds() {
            Ok(cu) => {
                out.cu_seconds += cu;
                out.estimated += 1;
            }
            Err(_) => out.left_out += 1,
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_core_hour_uses_the_published_rate() {
        assert!((cu_seconds(Some(3_600_000), Some(false)).unwrap() - 1936.8).abs() < 1e-6);
        assert!((cu_seconds(Some(1000), Some(true)).unwrap() - 3.446).abs() < 1e-9);
    }

    #[test]
    fn a_missing_input_gives_no_number() {
        assert_eq!(cu_seconds(None, Some(false)), Err(NoEstimate::NoCpu));
        assert_eq!(cu_seconds(Some(-1), Some(false)), Err(NoEstimate::NoCpu));
        assert_eq!(
            cu_seconds(Some(10), None),
            Err(NoEstimate::AccelerationUnknown)
        );
        assert_eq!(cu_seconds(Some(0), None), Ok(0.0), "no CPU at either rate");
    }

    #[test]
    fn a_total_says_what_it_left_out() {
        let row = |cpu, accelerated| HistoryRow {
            cpu_ms: cpu,
            accelerated,
            ..HistoryRow::default()
        };
        let rows = [
            row(Some(1000), Some(false)),
            row(None, Some(false)),
            row(Some(1000), None),
        ];
        let sum = total(&rows);
        assert_eq!((sum.estimated, sum.left_out), (1, 2));
        assert!((sum.cu_seconds - CU_PER_CORE).abs() < 1e-9);
    }
}
