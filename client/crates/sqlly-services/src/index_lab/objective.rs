//! Tuning advisor: recommends one approximate configuration against a
//! user-stated objective, using only the runs recorded in an
//! [`IndexLabReport`]. Nothing here is predicted or extrapolated: a
//! configuration without a completed run, measured recall, and a measured
//! p95 latency is excluded and counted, never estimated.

use serde::{Deserialize, Serialize};

use super::{
    ConfigurationOutcome, ConfigurationReport, FrontierPoint, IndexLabMode, IndexLabReport,
    SourcedMetric, StatSource, compare_frontier,
};

const NANOS_PER_MILLISECOND: f64 = 1_000_000.0;

/// What the user wants to optimise, with the other axis as a hard limit.
/// Latency is always the measured p95 of each configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObjectiveKind {
    /// Highest recall@K among configurations whose p95 latency is at most
    /// the threshold (milliseconds).
    MaximizeRecallWithinP95Latency,
    /// Lowest p95 latency among configurations whose recall@K is at least
    /// the threshold (a fraction in 0..=1).
    MinimizeP95LatencyWithRecallFloor,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuningObjective {
    pub kind: ObjectiveKind,
    /// Milliseconds for the latency limit, a 0..=1 fraction for the recall
    /// floor.
    pub threshold: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObjectiveInputError {
    Empty,
    NotANumber,
    /// The latency limit must be a finite number greater than zero.
    LatencyNotPositive,
    /// The recall floor must be within 0..=1 (or 0%..=100%).
    RecallOutOfRange,
}

impl TuningObjective {
    /// Parses the threshold typed for `kind`. The recall floor accepts a
    /// fraction (`0.9`) or a percentage (`90%`); the latency limit is in
    /// milliseconds and may carry a trailing `ms`.
    pub fn parse(kind: ObjectiveKind, raw: &str) -> Result<Self, ObjectiveInputError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(ObjectiveInputError::Empty);
        }
        let threshold = match kind {
            ObjectiveKind::MaximizeRecallWithinP95Latency => {
                let number = trimmed
                    .strip_suffix("ms")
                    .unwrap_or(trimmed)
                    .trim()
                    .parse::<f64>()
                    .map_err(|_| ObjectiveInputError::NotANumber)?;
                if !number.is_finite() || number <= 0.0 {
                    return Err(ObjectiveInputError::LatencyNotPositive);
                }
                number
            }
            ObjectiveKind::MinimizeP95LatencyWithRecallFloor => {
                let (digits, scale) = match trimmed.strip_suffix('%') {
                    Some(digits) => (digits.trim(), 100.0),
                    None => (trimmed, 1.0),
                };
                let number = digits
                    .parse::<f64>()
                    .map_err(|_| ObjectiveInputError::NotANumber)?
                    / scale;
                if !number.is_finite() || !(0.0..=1.0).contains(&number) {
                    return Err(ObjectiveInputError::RecallOutOfRange);
                }
                number
            }
        };
        Ok(Self { kind, threshold })
    }

    fn admits(&self, recall: f64, p95_nanos: f64) -> bool {
        match self.kind {
            ObjectiveKind::MaximizeRecallWithinP95Latency => {
                p95_nanos <= self.threshold * NANOS_PER_MILLISECOND
            }
            ObjectiveKind::MinimizeP95LatencyWithRecallFloor => recall >= self.threshold,
        }
    }
}

/// Why a recorded configuration cannot be considered.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecommendationExclusion {
    /// The exact lane is the recall reference, not a tuning candidate.
    ExactReference,
    /// Some queries failed or were skipped, so the run is incomplete.
    Partial,
    Cancelled,
    Censored,
    SkippedUnsupported,
    /// Completed, but recall was not measured for every query.
    RecallNotMeasured,
    /// Completed, but too few samples for a p95 under the latency policy.
    P95NotMeasured,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExcludedConfiguration {
    pub configuration_id: String,
    pub reason: RecommendationExclusion,
    pub detail: Option<String>,
}

/// Query-level outcomes summed over every approximate configuration, so a
/// failed or censored run is visible even when its configuration is
/// excluded as a whole.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExcludedQueryCounts {
    pub failed: usize,
    pub cancelled: usize,
    pub censored: usize,
    pub skipped_unsupported: usize,
}

impl ExcludedQueryCounts {
    pub fn total(&self) -> usize {
        self.failed + self.cancelled + self.censored + self.skipped_unsupported
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecommendationCandidate {
    pub configuration_id: String,
    pub recall_at_k: f64,
    pub p95_nanos: f64,
    pub measured_sample_count: usize,
    pub meets_objective: bool,
    /// Configurations with at least the recall and at most the p95 latency,
    /// better on one; empty on the Pareto frontier.
    pub dominated_by: Vec<String>,
}

impl RecommendationCandidate {
    pub fn dominated(&self) -> bool {
        !self.dominated_by.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum RecommendationOutcome {
    Recommended {
        configuration_id: String,
    },
    /// Eligible runs exist but none satisfies the constraint.
    NoConfigurationMeetsObjective,
    /// No approximate configuration has a complete recorded run.
    NoEligibleRuns,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObjectiveRecommendation {
    pub objective: TuningObjective,
    pub outcome: RecommendationOutcome,
    /// Eligible configurations in configuration-id order.
    pub candidates: Vec<RecommendationCandidate>,
    /// Configurations left out, in configuration-id order.
    pub excluded: Vec<ExcludedConfiguration>,
    pub excluded_queries: ExcludedQueryCounts,
    pub source: StatSource,
}

impl ObjectiveRecommendation {
    pub fn chosen(&self) -> Option<&RecommendationCandidate> {
        match &self.outcome {
            RecommendationOutcome::Recommended { configuration_id } => self
                .candidates
                .iter()
                .find(|candidate| &candidate.configuration_id == configuration_id),
            _ => None,
        }
    }

    pub fn excluded_count(&self, reason: RecommendationExclusion) -> usize {
        self.excluded
            .iter()
            .filter(|excluded| excluded.reason == reason)
            .count()
    }
}

/// Recommends one recorded approximate configuration for `objective`.
///
/// Only completed runs with measured recall and a measured p95 are
/// eligible. Ties are broken deterministically: for the recall objective by
/// lower p95, then configuration id; for the latency objective by higher
/// recall, then configuration id. The chosen configuration is never
/// dominated, because anything dominating it would also satisfy the
/// constraint and win the comparison.
pub fn recommend_configuration(
    report: &IndexLabReport,
    objective: TuningObjective,
) -> ObjectiveRecommendation {
    let mut excluded = Vec::new();
    let mut excluded_queries = ExcludedQueryCounts::default();
    let mut eligible = Vec::new();
    for configuration in &report.configurations {
        if configuration.configuration.mode == IndexLabMode::Exact {
            excluded.push(ExcludedConfiguration {
                configuration_id: configuration.configuration.id.clone(),
                reason: RecommendationExclusion::ExactReference,
                detail: None,
            });
            continue;
        }
        excluded_queries.failed += configuration.counts.failed;
        excluded_queries.cancelled += configuration.counts.cancelled;
        excluded_queries.censored += configuration.counts.censored;
        excluded_queries.skipped_unsupported += configuration.counts.skipped_unsupported;
        match eligibility(configuration) {
            Ok((recall, p95)) => eligible.push((configuration, recall, p95)),
            Err((reason, detail)) => excluded.push(ExcludedConfiguration {
                configuration_id: configuration.configuration.id.clone(),
                reason,
                detail,
            }),
        }
    }
    excluded.sort_by(|left, right| left.configuration_id.cmp(&right.configuration_id));

    let points = eligible
        .iter()
        .map(|(configuration, recall, p95)| FrontierPoint {
            configuration_id: configuration.configuration.id.clone(),
            recall_at_k: SourcedMetric::available(*recall, StatSource::Derived),
            latency_nanos: SourcedMetric::available(*p95, StatSource::Derived),
            exclusion_reason: None,
        })
        .collect::<Vec<_>>();
    let frontier = compare_frontier(&points);
    let mut candidates = eligible
        .iter()
        .map(|(configuration, recall, p95)| {
            let id = &configuration.configuration.id;
            RecommendationCandidate {
                configuration_id: id.clone(),
                recall_at_k: *recall,
                p95_nanos: *p95,
                measured_sample_count: configuration.latency.measured_sample_count,
                meets_objective: objective.admits(*recall, *p95),
                dominated_by: frontier
                    .iter()
                    .find(|entry| &entry.configuration_id == id)
                    .map(|entry| {
                        let mut ids = entry.dominated_by.clone();
                        ids.sort();
                        ids
                    })
                    .unwrap_or_default(),
            }
        })
        .collect::<Vec<_>>();
    candidates.sort_by(|left, right| left.configuration_id.cmp(&right.configuration_id));

    let best = candidates
        .iter()
        .filter(|candidate| candidate.meets_objective)
        .min_by(|left, right| match objective.kind {
            ObjectiveKind::MaximizeRecallWithinP95Latency => right
                .recall_at_k
                .total_cmp(&left.recall_at_k)
                .then(left.p95_nanos.total_cmp(&right.p95_nanos))
                .then(left.configuration_id.cmp(&right.configuration_id)),
            ObjectiveKind::MinimizeP95LatencyWithRecallFloor => left
                .p95_nanos
                .total_cmp(&right.p95_nanos)
                .then(right.recall_at_k.total_cmp(&left.recall_at_k))
                .then(left.configuration_id.cmp(&right.configuration_id)),
        });
    let outcome = match best {
        Some(candidate) => RecommendationOutcome::Recommended {
            configuration_id: candidate.configuration_id.clone(),
        },
        None if candidates.is_empty() => RecommendationOutcome::NoEligibleRuns,
        None => RecommendationOutcome::NoConfigurationMeetsObjective,
    };
    ObjectiveRecommendation {
        objective,
        outcome,
        candidates,
        excluded,
        excluded_queries,
        source: StatSource::Derived,
    }
}

type Exclusion = (RecommendationExclusion, Option<String>);

fn eligibility(configuration: &ConfigurationReport) -> Result<(f64, f64), Exclusion> {
    let reason = match configuration.outcome {
        ConfigurationOutcome::Completed => None,
        ConfigurationOutcome::Partial => Some(RecommendationExclusion::Partial),
        ConfigurationOutcome::Cancelled => Some(RecommendationExclusion::Cancelled),
        ConfigurationOutcome::Censored => Some(RecommendationExclusion::Censored),
        ConfigurationOutcome::SkippedUnsupported => {
            Some(RecommendationExclusion::SkippedUnsupported)
        }
    };
    if let Some(reason) = reason {
        return Err((reason, configuration.skip_reason.clone()));
    }
    let recall = configuration
        .recall_at_k
        .value
        .filter(|recall| recall.is_finite() && (0.0..=1.0).contains(recall));
    let recall = match recall {
        Some(recall) if configuration.counts.quality_excluded == 0 => recall,
        _ => {
            return Err((
                RecommendationExclusion::RecallNotMeasured,
                configuration.recall_at_k.reason.clone(),
            ));
        }
    };
    let p95 = &configuration.latency.p95_nanos;
    match p95.value.filter(|p95| p95.is_finite() && *p95 >= 0.0) {
        Some(p95) => Ok((recall, p95)),
        None => Err((RecommendationExclusion::P95NotMeasured, p95.reason.clone())),
    }
}

#[cfg(test)]
#[path = "objective_tests.rs"]
mod tests;
