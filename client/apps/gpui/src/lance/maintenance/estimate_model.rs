//! How an index build estimate is worded. A whole-table measurement and a
//! sample extrapolation read differently, and an unavailable estimate says
//! why instead of showing a number.

use std::time::Duration;

use sqlly_lance::index_estimate::{EstimateMethod, EstimateUnavailable, IndexBuildEstimate};

/// What an estimate says, with its numbers already formatted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EstimateText {
    MeasuredWholeTable {
        rows: String,
        duration: String,
    },
    Extrapolated {
        estimate: String,
        sample_rows: String,
        rows: String,
        duration: String,
    },
    EmptyTable,
    SampleTooSmall {
        sample_rows: String,
        required_rows: String,
    },
}

pub fn estimate_text(estimate: &IndexBuildEstimate) -> EstimateText {
    match estimate {
        IndexBuildEstimate::Measured {
            sample_rows,
            total_rows,
            measured,
            estimated_total,
            method,
        } => match method {
            EstimateMethod::MeasuredWholeTable => EstimateText::MeasuredWholeTable {
                rows: crate::localization::count(*total_rows),
                duration: seconds(*measured),
            },
            EstimateMethod::LinearExtrapolationFromSample => EstimateText::Extrapolated {
                estimate: seconds(*estimated_total),
                sample_rows: crate::localization::count(*sample_rows),
                rows: crate::localization::count(*total_rows),
                duration: seconds(*measured),
            },
        },
        IndexBuildEstimate::Unavailable(EstimateUnavailable::EmptyTable) => {
            EstimateText::EmptyTable
        }
        IndexBuildEstimate::Unavailable(EstimateUnavailable::SampleTooSmall {
            sample_rows,
            required_rows,
        }) => EstimateText::SampleTooSmall {
            sample_rows: crate::localization::count(*sample_rows),
            required_rows: crate::localization::count(*required_rows),
        },
    }
}

/// Extrapolations carry an extra caveat line.
pub fn is_extrapolated(estimate: &IndexBuildEstimate) -> bool {
    matches!(
        estimate,
        IndexBuildEstimate::Measured {
            method: EstimateMethod::LinearExtrapolationFromSample,
            ..
        }
    )
}

/// Seconds with two decimals below ten, whole seconds above: the
/// measurement is one run, so more precision would overstate it.
fn seconds(duration: Duration) -> String {
    let value = duration.as_secs_f64();
    if value < 10.0 {
        crate::localization::decimal(value, 2)
    } else {
        crate::localization::decimal(value, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_table_measurements_are_not_labelled_estimates() {
        let _english = crate::localization::test_language(sqlly_i18n::Language::English);
        let estimate = IndexBuildEstimate::Measured {
            sample_rows: 500,
            total_rows: 500,
            measured: Duration::from_millis(1_250),
            estimated_total: Duration::from_millis(1_250),
            method: EstimateMethod::MeasuredWholeTable,
        };
        assert_eq!(
            estimate_text(&estimate),
            EstimateText::MeasuredWholeTable {
                rows: "500".into(),
                duration: "1.25".into(),
            }
        );
        assert!(!is_extrapolated(&estimate));
    }

    #[test]
    fn extrapolations_name_the_sample_and_carry_a_caveat() {
        let _english = crate::localization::test_language(sqlly_i18n::Language::English);
        let estimate = IndexBuildEstimate::Measured {
            sample_rows: 5_000,
            total_rows: 100_000,
            measured: Duration::from_millis(800),
            estimated_total: Duration::from_secs(16),
            method: EstimateMethod::LinearExtrapolationFromSample,
        };
        assert_eq!(
            estimate_text(&estimate),
            EstimateText::Extrapolated {
                estimate: "16".into(),
                sample_rows: "5,000".into(),
                rows: "100,000".into(),
                duration: "0.80".into(),
            }
        );
        assert!(is_extrapolated(&estimate));
    }

    #[test]
    fn unavailable_estimates_explain_without_a_time() {
        assert_eq!(
            estimate_text(&IndexBuildEstimate::Unavailable(
                EstimateUnavailable::EmptyTable
            )),
            EstimateText::EmptyTable
        );
        assert_eq!(
            estimate_text(&IndexBuildEstimate::Unavailable(
                EstimateUnavailable::SampleTooSmall {
                    sample_rows: 4,
                    required_rows: 16,
                }
            )),
            EstimateText::SampleTooSmall {
                sample_rows: "4".into(),
                required_rows: "16".into(),
            }
        );
    }
}
