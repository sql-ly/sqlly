//! The Search Lab's opening sentence: how the candidate's nDCG compares
//! with the baseline's, how many queries ranked differently, and how many
//! got worse on their own nDCG@K.

use sqlly_retrieval::lab::ExperimentResult;
use sqlly_retrieval::{MetricStatus, NDCG_AT_K, QueryDeltaReport, RankChange, query_deltas};

use super::search_lab_model::LabMetricRow;
use crate::lance::view_support::{VerdictTone, format_score};

/// What the verdict is made of, from the selected run and candidate.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct LabVerdictInputs {
    /// Candidate minus baseline nDCG@K, when both were measurable.
    pub ndcg_delta: Option<f64>,
    /// nDCG@K was scored but marked incomplete: some hits are judged,
    /// others are not, so the delta is withheld rather than "no judgments".
    pub ndcg_incomplete: bool,
    pub queries: usize,
    /// Queries whose candidate ranking differs from the baseline's.
    pub changed: usize,
    /// Queries whose own nDCG@K is lower for the candidate than for the
    /// baseline; `None` when no query was measurable on both sides.
    pub regressed: Option<usize>,
    /// Queries whose own nDCG@K is higher for the candidate; 0 when none
    /// was measurable on both sides.
    pub improved: usize,
    /// (baseline, candidate) dataset versions when the two lanes searched
    /// different versions of the table.
    pub versions: Option<(u64, u64)>,
}

/// The sentence and its tone: a key word (the signed delta, coloured by
/// direction) and the rest in ink. `None` key for a plain sentence.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct LabVerdict {
    pub key: Option<String>,
    pub rest: String,
    pub tone: VerdictTone,
}

/// Below this, an nDCG difference reads as "no change".
const NDCG_EPSILON: f64 = 0.0005;

pub(super) fn lab_verdict(inputs: Option<&LabVerdictInputs>) -> LabVerdict {
    let mut verdict = ndcg_verdict(inputs);
    if let Some((baseline, candidate)) = inputs.and_then(|inputs| inputs.versions) {
        let versions = crate::localization::format(
            "lance.search_lab.verdict_versions",
            &[
                ("baseline_version", &baseline.to_string()),
                ("candidate_version", &candidate.to_string()),
            ],
        );
        verdict.rest = format!("{} · {versions}", verdict.rest);
    }
    verdict
}

fn ndcg_verdict(inputs: Option<&LabVerdictInputs>) -> LabVerdict {
    let Some(inputs) = inputs else {
        return LabVerdict {
            key: None,
            rest: crate::localization::text("lance.search_lab.verdict_not_run"),
            tone: VerdictTone::Neutral,
        };
    };
    let changed_count = crate::localization::count(inputs.changed);
    // Rankings moved, yet no query's judged score did: the moved hits are
    // not judged, so a regression count of 0 would read as a verdict the
    // per-query panel below does not give. Say so and point at Judgments.
    let nothing_judged_moved = inputs.changed > 0
        && inputs.regressed.unwrap_or(0) == 0
        && inputs.improved == 0
        && inputs
            .ndcg_delta
            .is_none_or(|delta| delta.abs() < NDCG_EPSILON);
    if nothing_judged_moved {
        return LabVerdict {
            key: None,
            rest: crate::localization::format(
                "lance.search_lab.verdict_changed_unjudged",
                &[
                    ("changed", changed_count.as_str()),
                    ("queries", &crate::localization::count(inputs.queries)),
                ],
            ),
            tone: VerdictTone::Neutral,
        };
    }
    let queries = crate::localization::count(inputs.queries);
    let changed = match inputs.regressed {
        Some(regressed) => crate::localization::format(
            "lance.search_lab.verdict_changed_regressed",
            &[
                ("changed", changed_count.as_str()),
                ("queries", queries.as_str()),
                ("regressed", &crate::localization::count(regressed)),
            ],
        ),
        None => crate::localization::format(
            "lance.search_lab.verdict_changed",
            &[
                ("changed", changed_count.as_str()),
                ("queries", queries.as_str()),
            ],
        ),
    };
    match inputs.ndcg_delta {
        Some(delta) if delta.abs() < NDCG_EPSILON => LabVerdict {
            key: None,
            rest: crate::localization::format(
                "lance.search_lab.verdict_ndcg_same",
                &[("changed", changed.as_str())],
            ),
            tone: VerdictTone::Neutral,
        },
        Some(delta) => {
            let sign = if delta > 0.0 { "+" } else { "" };
            LabVerdict {
                key: Some(format!("{sign}{}", format_score(delta))),
                rest: crate::localization::format(
                    "lance.search_lab.verdict_ndcg_delta",
                    &[("changed", changed.as_str())],
                ),
                tone: if delta > 0.0 {
                    VerdictTone::Good
                } else {
                    VerdictTone::Warning
                },
            }
        }
        None => LabVerdict {
            key: None,
            rest: crate::localization::format(
                if inputs.ndcg_incomplete {
                    "lance.search_lab.verdict_ndcg_incomplete"
                } else {
                    "lance.search_lab.verdict_ndcg_unavailable"
                },
                &[("changed", changed.as_str())],
            ),
            tone: VerdictTone::Neutral,
        },
    }
}

/// The verdict inputs for `candidate` in `result`.
pub(super) fn lab_verdict_inputs(
    result: &ExperimentResult,
    candidate: &str,
    metrics: &[LabMetricRow],
) -> Option<LabVerdictInputs> {
    let comparison = result.comparisons().get(candidate)?;
    let ndcg_row = metrics.iter().find(|row| row.name == NDCG_AT_K);
    let ndcg_delta = ndcg_row
        .filter(|row| row.delta.status == MetricStatus::Available)
        .and_then(|row| row.delta.value);
    let ndcg_incomplete = ndcg_row.is_some_and(|row| row.delta.status == MetricStatus::Incomplete);
    let queries = comparison.per_query.len();
    let changed = comparison
        .per_query
        .values()
        .filter(|pair| {
            pair.ranking.as_ref().is_some_and(|ranking| {
                ranking
                    .rank_diff
                    .rows
                    .iter()
                    .any(|row| row.change != RankChange::Unchanged)
            })
        })
        .count();
    let regressed = regressed_queries(result, candidate);
    let improved = improved_queries(result, candidate);
    let spec = result.spec();
    let baseline_version = spec.lane_resolved_dataset(spec.baseline_lane_id()).version;
    let candidate_version = spec.lane_resolved_dataset(candidate).version;
    Some(LabVerdictInputs {
        ndcg_delta,
        ndcg_incomplete,
        queries,
        changed,
        regressed,
        improved,
        versions: (baseline_version != candidate_version)
            .then_some((baseline_version, candidate_version)),
    })
}

/// Queries whose per-query nDCG@K fell from the baseline lane to
/// `candidate`, from the per-query metrics each lane's evaluation records.
/// `None` when no query has nDCG@K on both sides (nothing judged).
pub(super) fn regressed_queries(result: &ExperimentResult, candidate: &str) -> Option<usize> {
    let report = delta_report(result, candidate)?;
    let comparable = report.largest_improvements.len()
        + report.largest_regressions.len()
        + report.unchanged.len();
    (comparable > 0).then(|| report.regression_count())
}

/// Queries whose per-query nDCG@K rose from the baseline lane to
/// `candidate`; 0 when nothing is comparable.
fn improved_queries(result: &ExperimentResult, candidate: &str) -> usize {
    delta_report(result, candidate).map_or(0, |report| report.largest_improvements.len())
}

fn delta_report(result: &ExperimentResult, candidate: &str) -> Option<QueryDeltaReport> {
    let evaluations = result.evaluations();
    let baseline = evaluations.get(result.spec().baseline_lane_id())?;
    let candidate = evaluations.get(candidate)?;
    Some(query_deltas(&candidate.per_query, &baseline.per_query))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inputs(delta: Option<f64>, changed: usize) -> LabVerdictInputs {
        LabVerdictInputs {
            ndcg_delta: delta,
            ndcg_incomplete: false,
            queries: 3,
            changed,
            regressed: None,
            improved: 0,
            versions: None,
        }
    }

    #[test]
    fn lanes_on_different_versions_name_both_versions() {
        let verdict = lab_verdict(Some(&LabVerdictInputs {
            versions: Some((7, 5)),
            ..inputs(Some(-0.05), 1)
        }));
        let expected = crate::localization::format(
            "lance.search_lab.verdict_versions",
            &[("baseline_version", "7"), ("candidate_version", "5")],
        );
        assert!(verdict.rest.ends_with(&expected), "{}", verdict.rest);
        assert_eq!(verdict.tone, VerdictTone::Warning);
        let same = lab_verdict(Some(&inputs(Some(-0.05), 1)));
        assert!(!same.rest.contains(&expected));
    }

    #[test]
    fn the_sentence_counts_regressed_queries_when_they_were_measured() {
        let verdict = lab_verdict(Some(&LabVerdictInputs {
            regressed: Some(2),
            ..inputs(Some(0.01), 3)
        }));
        let expected = crate::localization::format(
            "lance.search_lab.verdict_changed_regressed",
            &[("changed", "3"), ("queries", "3"), ("regressed", "2")],
        );
        assert!(verdict.rest.contains(&expected), "{}", verdict.rest);
        let unmeasured = lab_verdict(Some(&inputs(Some(0.01), 3)));
        assert!(!unmeasured.rest.contains(&expected));
    }

    #[test]
    fn partly_judged_hits_read_as_incomplete_not_as_unjudged() {
        let partial = lab_verdict(Some(&LabVerdictInputs {
            ndcg_incomplete: true,
            ..inputs(None, 0)
        }));
        let incomplete = crate::localization::text("lance.search_lab.verdict_ndcg_incomplete");
        let prefix = incomplete.split('{').next().unwrap_or_default();
        assert!(partial.rest.starts_with(prefix), "{}", partial.rest);
        let unjudged = lab_verdict(Some(&inputs(None, 0)));
        assert!(!unjudged.rest.starts_with(prefix), "{}", unjudged.rest);
    }

    #[test]
    fn moved_rankings_with_no_judged_change_point_at_judgments() {
        // The Search Lab case: 1 of 1 queries ranked differently, nDCG@K
        // incomplete, 0 regressed and 0 improved.
        let verdict = lab_verdict(Some(&LabVerdictInputs {
            ndcg_incomplete: true,
            regressed: Some(0),
            queries: 1,
            ..inputs(None, 1)
        }));
        let expected = crate::localization::format(
            "lance.search_lab.verdict_changed_unjudged",
            &[("changed", "1"), ("queries", "1")],
        );
        assert_eq!(verdict.rest, expected);
        assert_eq!(verdict.tone, VerdictTone::Neutral);
        let regressed = crate::localization::format(
            "lance.search_lab.verdict_changed_regressed",
            &[("changed", "1"), ("queries", "1"), ("regressed", "0")],
        );
        assert!(!verdict.rest.contains(&regressed), "{}", verdict.rest);
        // A judged improvement keeps the normal sentence.
        let improved = lab_verdict(Some(&LabVerdictInputs {
            regressed: Some(0),
            improved: 1,
            ..inputs(Some(0.0001), 1)
        }));
        assert_ne!(improved.rest, expected);
    }

    #[test]
    fn an_improvement_leads_with_a_positive_delta() {
        let verdict = lab_verdict(Some(&inputs(Some(0.08), 2)));
        assert_eq!(verdict.key.as_deref(), Some("+0.0800"));
        assert_eq!(verdict.tone, VerdictTone::Good);
        assert!(verdict.rest.contains('2') && verdict.rest.contains('3'));
    }

    #[test]
    fn a_regression_is_a_warning_with_a_negative_delta() {
        let verdict = lab_verdict(Some(&inputs(Some(-0.05), 1)));
        assert_eq!(verdict.key.as_deref(), Some("-0.0500"));
        assert_eq!(verdict.tone, VerdictTone::Warning);
    }

    #[test]
    fn no_change_unjudged_and_not_run_read_as_plain_sentences() {
        let same = lab_verdict(Some(&inputs(Some(0.0001), 0)));
        assert_eq!((same.key, same.tone), (None, VerdictTone::Neutral));
        let unjudged = lab_verdict(Some(&inputs(None, 1)));
        assert_eq!(unjudged.key, None);
        assert!(unjudged.rest.contains('1'));
        let not_run = lab_verdict(None);
        assert_eq!(not_run.key, None);
        assert!(!not_run.rest.is_empty());
    }
}
