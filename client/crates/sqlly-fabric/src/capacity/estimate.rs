//! Calculators for usage people want to know before they cause it. Each
//! result is an estimate from Microsoft's published rate.

use serde::Serialize;

use super::facts;
use crate::jobs::ActivityRun;

/// CU seconds of Copilot tokens. `cached` is the part of `input` served
/// from cache.
pub fn copilot_cu_seconds(input: f64, cached: f64, output: f64) -> f64 {
    let input = input.max(0.0);
    let cached = cached.clamp(0.0, input);
    ((input - cached) * facts::COPILOT_INPUT.value
        + cached * facts::COPILOT_CACHED_INPUT.value
        + output.max(0.0) * facts::COPILOT_OUTPUT.value)
        / 1000.0
}

/// How much of the free mirroring storage is left.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct MirrorHeadroom {
    pub free_tb: f64,
    pub used_tb: f64,
    pub over_tb: f64,
    /// Of the allowance, in percent. `None` without one.
    pub used_pct: Option<f64>,
    /// Extra charge for a month over the allowance.
    pub monthly_charge: Option<f64>,
}

/// `per_gb_month` is the region's price of mirrored storage. A paused
/// capacity and F0 have no allowance, so all of it is billed.
pub fn mirror_headroom(
    units: u32,
    paused: bool,
    used_gb: f64,
    per_gb_month: Option<f64>,
) -> MirrorHeadroom {
    let gb_per_tb = facts::GB_PER_TB.value;
    let free_tb = if paused {
        0.0
    } else {
        f64::from(units) * facts::MIRROR_FREE_TB_PER_CU.value
    };
    let used_tb = used_gb.max(0.0) / gb_per_tb;
    let over_tb = (used_tb - free_tb).max(0.0);
    MirrorHeadroom {
        free_tb,
        used_tb,
        over_tb,
        used_pct: (free_tb > 0.0).then(|| used_tb / free_tb * 100.0),
        monthly_charge: per_gb_month.map(|p| over_tb * gb_per_tb * p),
    }
}

/// CU seconds of copying for `hours` with `resources` units of throughput.
/// A copy job in incremental mode uses the higher rate for its first full
/// load too.
pub fn copy_cu_seconds(hours: f64, resources: f64, incremental: bool) -> f64 {
    let rate = if incremental {
        facts::COPY_INCREMENTAL_CU_HOURS
    } else {
        facts::COPY_FULL_CU_HOURS
    };
    hours.max(0.0) * resources.max(0.0) * rate.value * 3600.0
}

/// CU seconds of activity runs that are not copies.
pub fn orchestration_cu_seconds(runs: f64) -> f64 {
    runs.max(0.0) * facts::ORCHESTRATION_CU_HOURS.value * 3600.0
}

/// What a pipeline run used by its own activity output.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct PipelineEstimate {
    pub copy_cu_seconds: f64,
    pub orchestration_cu_seconds: f64,
    pub copies: usize,
    /// Copies whose output lacks a duration or throughput; not in the sum.
    pub copies_without_detail: usize,
}

impl PipelineEstimate {
    pub fn cu_seconds(&self) -> f64 {
        self.copy_cu_seconds + self.orchestration_cu_seconds
    }
}

/// Estimates a run from `copyDuration` and `usedDataIntegrationUnits`, the
/// throughput the copy activity reports. Items the pipeline starts, such as
/// notebooks, bill their own usage and are not included.
pub fn pipeline_estimate(activities: &[ActivityRun]) -> PipelineEstimate {
    let mut out = PipelineEstimate::default();
    let mut others = 0.0;
    for a in activities {
        if !a.activity_type.eq_ignore_ascii_case("Copy") {
            others += 1.0;
            continue;
        }
        out.copies += 1;
        let field = |k: &str| a.output.get(k).and_then(serde_json::Value::as_f64);
        match (field("copyDuration"), field("usedDataIntegrationUnits")) {
            (Some(secs), Some(units)) => {
                out.copy_cu_seconds += copy_cu_seconds(secs / 3600.0, units, false);
            }
            _ => out.copies_without_detail += 1,
        }
    }
    out.orchestration_cu_seconds = orchestration_cu_seconds(others);
    out
}

/// `cu_seconds` as a share of everything `units` provide in a day.
pub fn day_share_pct(cu_seconds: f64, units: u32) -> Option<f64> {
    (units > 0).then(|| cu_seconds / (f64::from(units) * 86_400.0) * 100.0)
}

/// What Microsoft's SKU estimator asks for. It is a web page without an
/// API, so SQLLY gathers the answers and the user types them there.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct EstimatorInputs {
    /// Compressed data in OneLake.
    pub data_gb: Option<f64>,
    pub tables: Option<usize>,
    pub batches_per_day: Option<f64>,
    /// Fabric item types in use.
    pub workloads: Vec<String>,
}

impl EstimatorInputs {
    /// Text for the clipboard. Unknown answers say so.
    pub fn to_text(&self) -> String {
        let or_unknown = |v: Option<String>| v.unwrap_or_else(|| "not known".to_string());
        format!(
            "Compressed data (GB): {}\nTables: {}\nDaily batch cycles: {}\nWorkloads: {}\n",
            or_unknown(self.data_gb.map(|g| format!("{g:.1}"))),
            or_unknown(self.tables.map(|t| t.to_string())),
            or_unknown(self.batches_per_day.map(|b| format!("{b:.0}"))),
            if self.workloads.is_empty() {
                "not known".to_string()
            } else {
                self.workloads.join(", ")
            }
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copilot_matches_microsofts_example() {
        // 2,000 input and 500 output tokens use 400 CU seconds.
        assert_eq!(copilot_cu_seconds(2000.0, 0.0, 500.0), 400.0);
        assert_eq!(copilot_cu_seconds(2000.0, 1000.0, 0.0), 110.0);
        assert_eq!(copilot_cu_seconds(100.0, 900.0, -5.0), 1.0);
    }

    #[test]
    fn mirroring_is_free_up_to_a_terabyte_per_unit() {
        let h = mirror_headroom(64, false, 32.0 * 1024.0, Some(0.023));
        assert_eq!((h.free_tb, h.used_pct), (64.0, Some(50.0)));
        assert_eq!(h.monthly_charge, Some(0.0));
        let over = mirror_headroom(2, false, 3.0 * 1024.0, Some(0.023));
        assert_eq!(over.over_tb, 1.0);
        assert!((over.monthly_charge.unwrap() - 23.552).abs() < 1e-9);
        let paused = mirror_headroom(64, true, 1024.0, None);
        assert_eq!((paused.over_tb, paused.used_pct), (1.0, None));
        assert_eq!(paused.monthly_charge, None);
        assert_eq!(mirror_headroom(0, false, 1024.0, None).free_tb, 0.0);
    }

    #[test]
    fn incremental_copies_cost_twice_a_full_one() {
        assert_eq!(copy_cu_seconds(1.0, 4.0, false), 21_600.0);
        assert_eq!(copy_cu_seconds(1.0, 4.0, true), 43_200.0);
        assert!((orchestration_cu_seconds(100.0) - 2016.0).abs() < 1e-9);
        assert_eq!(day_share_pct(86_400.0, 2), Some(50.0));
        assert_eq!(day_share_pct(1.0, 0), None);
    }

    fn activity(kind: &str, output: serde_json::Value) -> ActivityRun {
        ActivityRun {
            name: kind.into(),
            activity_type: kind.into(),
            status: "Succeeded".into(),
            input: serde_json::Value::Null,
            output,
        }
    }

    #[test]
    fn a_copy_without_detail_is_counted_not_guessed() {
        let e = pipeline_estimate(&[
            activity(
                "Copy",
                serde_json::json!({"copyDuration": 3600, "usedDataIntegrationUnits": 4}),
            ),
            activity("Copy", serde_json::json!({})),
            activity("TridentNotebook", serde_json::Value::Null),
        ]);
        assert_eq!((e.copies, e.copies_without_detail), (2, 1));
        assert_eq!(e.copy_cu_seconds, 21_600.0);
        assert!((e.orchestration_cu_seconds - 20.16).abs() < 1e-9);
    }

    #[test]
    fn unknown_estimator_answers_are_not_zero() {
        let text = EstimatorInputs::default().to_text();
        assert_eq!(text.matches("not known").count(), 4);
    }
}
