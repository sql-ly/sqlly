//! User-defined, versioned validation rules for embedding quality and drift.
//!
//! SQLLY ships no default thresholds: every limit here comes from the user's
//! own domain knowledge. Each verdict carries its evidence scope and, when the
//! observation is sampled, a 95% interval; a verdict whose interval straddles
//! the threshold is reported as inconclusive instead of pass/fail.

use std::collections::BTreeSet;
use std::path::Path;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::drift::DriftStatistics;
use super::stats::{IntervalMethod, Uncertainty, Z_95, wilson_interval};
use super::{AnomalyClass, EmbeddingLabError, EmbeddingProfileReport};

pub const VALIDATION_RULE_SET_SCHEMA_VERSION: u32 = 1;
pub const MAX_VALIDATION_RULES: usize = 128;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValidationRuleSet {
    pub schema_version: u32,
    pub id: String,
    pub name: String,
    /// Bumped on every saved edit so a report can name the exact rules it was
    /// checked against.
    pub revision: u32,
    pub updated_at: DateTime<Utc>,
    pub rules: Vec<ValidationRule>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValidationRule {
    pub id: String,
    pub description: String,
    pub check: RuleCheck,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum RuleCheck {
    MaxAnomalyFraction {
        class: AnomalyClass,
        max_fraction: f64,
    },
    NormMeanRange {
        min: Option<f64>,
        max: Option<f64>,
    },
    ExpectedDimensions {
        dimensions: usize,
    },
    RequireModelProvenance,
    MaxLabelShare {
        max_fraction: f64,
    },
    MinLabelShare {
        label: String,
        min_fraction: f64,
    },
    MaxAbsMeanNormShift {
        max_abs_delta: f64,
    },
    MinMeanCosineToBaseline {
        min: f64,
    },
    MinNeighborhoodAgreement {
        min: f64,
    },
    MaxChangedFraction {
        max_fraction: f64,
    },
    MaxLabelShareShift {
        max_abs_delta: f64,
    },
}

impl RuleCheck {
    pub fn is_drift(&self) -> bool {
        matches!(
            self,
            Self::MaxAbsMeanNormShift { .. }
                | Self::MinMeanCosineToBaseline { .. }
                | Self::MinNeighborhoodAgreement { .. }
                | Self::MaxChangedFraction { .. }
                | Self::MaxLabelShareShift { .. }
        )
    }

    fn thresholds(&self) -> Vec<f64> {
        match self {
            Self::MaxAnomalyFraction { max_fraction, .. }
            | Self::MaxLabelShare { max_fraction }
            | Self::MaxChangedFraction { max_fraction } => vec![*max_fraction],
            Self::MinLabelShare { min_fraction, .. } => vec![*min_fraction],
            Self::NormMeanRange { min, max } => min.iter().chain(max.iter()).copied().collect(),
            Self::MaxAbsMeanNormShift { max_abs_delta }
            | Self::MaxLabelShareShift { max_abs_delta } => vec![*max_abs_delta],
            Self::MinMeanCosineToBaseline { min } | Self::MinNeighborhoodAgreement { min } => {
                vec![*min]
            }
            Self::ExpectedDimensions { .. } | Self::RequireModelProvenance => Vec::new(),
        }
    }
}

impl ValidationRuleSet {
    pub fn new(id: impl Into<String>, name: impl Into<String>, rules: Vec<ValidationRule>) -> Self {
        Self {
            schema_version: VALIDATION_RULE_SET_SCHEMA_VERSION,
            id: id.into(),
            name: name.into(),
            revision: 1,
            updated_at: Utc::now(),
            rules,
        }
    }

    /// Returns the next revision with `rules` replacing the current ones.
    pub fn revised(&self, rules: Vec<ValidationRule>) -> Self {
        Self {
            revision: self.revision.saturating_add(1),
            updated_at: Utc::now(),
            rules,
            ..self.clone()
        }
    }

    pub fn validate(&self) -> Result<(), EmbeddingLabError> {
        let invalid = |msg: String| Err(EmbeddingLabError::InvalidInput(msg));
        if self.schema_version != VALIDATION_RULE_SET_SCHEMA_VERSION {
            return invalid(format!(
                "validation rule set schema {} is not supported (expected {VALIDATION_RULE_SET_SCHEMA_VERSION})",
                self.schema_version
            ));
        }
        if self.id.trim().is_empty() || self.name.trim().is_empty() {
            return invalid("rule set id and name must not be empty".to_owned());
        }
        if self.revision == 0 {
            return invalid("rule set revision starts at 1".to_owned());
        }
        if self.rules.len() > MAX_VALIDATION_RULES {
            return invalid(format!("at most {MAX_VALIDATION_RULES} rules are allowed"));
        }
        let mut ids = BTreeSet::new();
        for rule in &self.rules {
            if rule.id.trim().is_empty() || !ids.insert(rule.id.as_str()) {
                return invalid(format!("rule id `{}` is empty or duplicated", rule.id));
            }
            if rule.check.thresholds().iter().any(|t| !t.is_finite()) {
                return invalid(format!("rule `{}` has a non-finite threshold", rule.id));
            }
            match &rule.check {
                RuleCheck::NormMeanRange {
                    min: None,
                    max: None,
                } => {
                    return invalid(format!("rule `{}` needs a minimum or a maximum", rule.id));
                }
                RuleCheck::NormMeanRange {
                    min: Some(lo),
                    max: Some(hi),
                } if lo > hi => {
                    return invalid(format!(
                        "rule `{}` has minimum ({lo}) greater than maximum ({hi})",
                        rule.id
                    ));
                }
                RuleCheck::MaxAnomalyFraction {
                    max_fraction: f, ..
                }
                | RuleCheck::MaxLabelShare { max_fraction: f }
                | RuleCheck::MinLabelShare {
                    min_fraction: f, ..
                }
                | RuleCheck::MaxChangedFraction { max_fraction: f }
                | RuleCheck::MinNeighborhoodAgreement { min: f }
                    if !(0.0..=1.0).contains(f) =>
                {
                    return invalid(format!(
                        "rule `{}` threshold ({f}) must be within 0.0..=1.0",
                        rule.id
                    ));
                }
                RuleCheck::MinMeanCosineToBaseline { min } if !(-1.0..=1.0).contains(min) => {
                    return invalid(format!(
                        "rule `{}` cosine threshold ({min}) must be within -1.0..=1.0",
                        rule.id
                    ));
                }
                RuleCheck::MaxAbsMeanNormShift { max_abs_delta: d }
                | RuleCheck::MaxLabelShareShift { max_abs_delta: d }
                    if *d < 0.0 =>
                {
                    return invalid(format!(
                        "rule `{}` delta ({d}) must be non-negative",
                        rule.id
                    ));
                }
                _ => {}
            }
        }
        Ok(())
    }

    pub fn to_json_pretty(&self) -> Result<String, EmbeddingLabError> {
        self.validate()?;
        serde_json::to_string_pretty(self)
            .map_err(|err| EmbeddingLabError::InvalidInput(err.to_string()))
    }

    pub fn from_json(text: &str) -> Result<Self, EmbeddingLabError> {
        let set: Self = serde_json::from_str(text)
            .map_err(|err| EmbeddingLabError::InvalidInput(format!("rule set JSON: {err}")))?;
        set.validate()?;
        Ok(set)
    }

    /// Writes the rule set through a temporary sibling file and a rename so a
    /// crash never leaves a half-written file. Blocking I/O: call it from a
    /// background task.
    pub fn save(&self, path: &Path) -> Result<(), EmbeddingLabError> {
        self.validate()?;
        crate::lance_util::write_json_atomic(path, self)
            .map_err(|err| EmbeddingLabError::InvalidInput(err.to_string()))
    }

    pub fn load(path: &Path) -> Result<Self, EmbeddingLabError> {
        let text = std::fs::read_to_string(path)
            .map_err(|err| EmbeddingLabError::InvalidInput(err.to_string()))?;
        Self::from_json(&text)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleStatus {
    Pass,
    Fail,
    /// The 95% interval contains the threshold: the data cannot decide.
    Inconclusive,
    /// The evidence the rule needs was not collected (for example no
    /// comparison version for a drift rule).
    NotEvaluable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceScope {
    /// Every row at the version was examined.
    CompleteScan,
    /// The row budget or a sample bounded the observation.
    Sampled,
    /// Schema or metadata fact.
    Metadata,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuleResult {
    pub rule_id: String,
    pub description: String,
    pub is_drift_rule: bool,
    pub status: RuleStatus,
    pub observed: Option<f64>,
    pub uncertainty: Option<Uncertainty>,
    pub evidence: EvidenceScope,
    /// English summary of `detail_kind`, kept for JSON and the CLI.
    pub detail: String,
    /// The same detail as data, so a UI can word it in its own language.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail_kind: Option<RuleDetail>,
}

/// What a rule result's detail says, with its numbers, independent of
/// language. [`RuleDetail::english`] is the text `RuleResult::detail` holds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RuleDetail {
    NoValidVectors,
    MeanNorm { mean: f64 },
    Dimensions { actual: usize, expected: usize },
    NoModelProvenance,
    ModelProvenance { model: String },
    NoLabelColumn,
    LargestLabel { label: String },
    NoComparisonVersion,
    NoValidVectorsInVersion,
    MeanNormShift { delta: f64 },
    LabelShareShift { label: String },
    NotEnoughMatchedIds,
    NoRowsProfiled,
    ProfiledRows { count: usize, total: usize },
}

impl RuleDetail {
    pub fn english(&self) -> String {
        match self {
            Self::NoValidVectors => "no valid vectors were profiled".to_owned(),
            Self::MeanNorm { mean } => format!("mean L2 norm {mean:.6}"),
            Self::Dimensions { actual, expected } => {
                format!("column dimensions {actual}, rule expects {expected}")
            }
            Self::NoModelProvenance => {
                "no model provenance in the vector field metadata".to_owned()
            }
            Self::ModelProvenance { model } => format!("model provenance `{model}`"),
            Self::NoLabelColumn => "no label column was profiled".to_owned(),
            Self::LargestLabel { label } => format!("largest label `{label}`"),
            Self::NoComparisonVersion => "drift rules need a comparison version".to_owned(),
            Self::NoValidVectorsInVersion => "no valid vectors in one of the versions".to_owned(),
            Self::MeanNormShift { delta } => format!("mean norm shift {delta:+.6}"),
            Self::LabelShareShift { label } => format!(
                "largest label share shift on `{label}`; computed from the profiled rows without an interval"
            ),
            Self::NotEnoughMatchedIds => "not enough matched IDs between the versions".to_owned(),
            Self::NoRowsProfiled => "no rows were profiled".to_owned(),
            Self::ProfiledRows { count, total } => format!("{count} of {total} profiled rows"),
        }
    }
}

impl RuleResult {
    fn set_detail(&mut self, detail: RuleDetail) {
        self.detail = detail.english();
        self.detail_kind = Some(detail);
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuleEvaluation {
    pub rule_set_id: String,
    pub rule_set_revision: u32,
    pub resolved_version: u64,
    pub results: Vec<RuleResult>,
}

impl RuleEvaluation {
    /// Drift rules that failed or could not be decided.
    pub fn drift_flags(&self) -> impl Iterator<Item = &RuleResult> {
        self.results.iter().filter(|r| {
            r.is_drift_rule && matches!(r.status, RuleStatus::Fail | RuleStatus::Inconclusive)
        })
    }
}

pub fn evaluate_rules(
    report: &EmbeddingProfileReport,
    drift: Option<&DriftStatistics>,
    rules: &ValidationRuleSet,
) -> Result<RuleEvaluation, EmbeddingLabError> {
    rules.validate()?;
    let scope = if report.bounded_by_row_budget {
        EvidenceScope::Sampled
    } else {
        EvidenceScope::CompleteScan
    };
    let results = rules
        .rules
        .iter()
        .map(|rule| evaluate_one(rule, report, drift, scope))
        .collect();
    Ok(RuleEvaluation {
        rule_set_id: rules.id.clone(),
        rule_set_revision: rules.revision,
        resolved_version: report.resolved_version,
        results,
    })
}

fn evaluate_one(
    rule: &ValidationRule,
    report: &EmbeddingProfileReport,
    drift: Option<&DriftStatistics>,
    scope: EvidenceScope,
) -> RuleResult {
    let mut result = RuleResult {
        rule_id: rule.id.clone(),
        description: rule.description.clone(),
        is_drift_rule: rule.check.is_drift(),
        status: RuleStatus::NotEvaluable,
        observed: None,
        uncertainty: None,
        evidence: scope,
        detail: String::new(),
        detail_kind: None,
    };
    let rows = report.scanned_rows;
    match &rule.check {
        RuleCheck::MaxAnomalyFraction {
            class,
            max_fraction,
        } => {
            let count = anomaly_count(report, *class);
            proportion(&mut result, count, rows, scope, *max_fraction, true);
        }
        RuleCheck::NormMeanRange { min, max } => {
            let dist = &report.norm_distribution;
            let Some(mean) = dist.mean else {
                result.set_detail(RuleDetail::NoValidVectors);
                return result;
            };
            result.observed = Some(mean);
            let interval = match dist.std_dev {
                Some(sd) if dist.valid_count >= 2 && scope == EvidenceScope::Sampled => {
                    let half = Z_95 * sd / (dist.valid_count as f64).sqrt();
                    Some(Uncertainty {
                        method: IntervalMethod::NormalApproximation,
                        confidence: 0.95,
                        lower: Some(mean - half),
                        upper: Some(mean + half),
                        sample_size: dist.valid_count,
                    })
                }
                _ => None,
            };
            let (lo, hi) = interval
                .as_ref()
                .map_or((mean, mean), |u| (u.lower.unwrap(), u.upper.unwrap()));
            let below = min.map(|m| (hi < m, lo < m));
            let above = max.map(|m| (lo > m, hi > m));
            let certain_fail = below.is_some_and(|b| b.0) || above.is_some_and(|a| a.0);
            let possible_fail = below.is_some_and(|b| b.1) || above.is_some_and(|a| a.1);
            result.status = if certain_fail {
                RuleStatus::Fail
            } else if possible_fail {
                RuleStatus::Inconclusive
            } else {
                RuleStatus::Pass
            };
            result.uncertainty = interval;
            result.set_detail(RuleDetail::MeanNorm { mean });
        }
        RuleCheck::ExpectedDimensions { dimensions } => {
            result.evidence = EvidenceScope::Metadata;
            result.observed = Some(report.expected_dimensions as f64);
            result.status = pass_if(report.expected_dimensions == *dimensions);
            result.set_detail(RuleDetail::Dimensions {
                actual: report.expected_dimensions,
                expected: *dimensions,
            });
        }
        RuleCheck::RequireModelProvenance => {
            result.evidence = EvidenceScope::Metadata;
            result.status = pass_if(report.model_provenance.is_some());
            result.set_detail(
                report
                    .model_provenance
                    .clone()
                    .map_or(RuleDetail::NoModelProvenance, |model| {
                        RuleDetail::ModelProvenance { model }
                    }),
            );
        }
        RuleCheck::MaxLabelShare { max_fraction } => {
            let total: usize = report.label_counts.values().sum();
            let Some((label, count)) = report.label_counts.iter().max_by_key(|(_, c)| **c) else {
                result.set_detail(RuleDetail::NoLabelColumn);
                return result;
            };
            proportion(&mut result, *count, total, scope, *max_fraction, true);
            result.set_detail(RuleDetail::LargestLabel {
                label: label.clone(),
            });
        }
        RuleCheck::MinLabelShare {
            label,
            min_fraction,
        } => {
            let total: usize = report.label_counts.values().sum();
            if total == 0 {
                result.set_detail(RuleDetail::NoLabelColumn);
                return result;
            }
            let count = report.label_counts.get(label).copied().unwrap_or(0);
            proportion(&mut result, count, total, scope, *min_fraction, false);
        }
        drift_check => evaluate_drift(&mut result, drift_check, drift),
    }
    result
}

fn evaluate_drift(result: &mut RuleResult, check: &RuleCheck, drift: Option<&DriftStatistics>) {
    let Some(drift) = drift else {
        result.set_detail(RuleDetail::NoComparisonVersion);
        return;
    };
    result.evidence = EvidenceScope::Sampled;
    let (observed, interval, threshold, upper_bound) = match check {
        RuleCheck::MaxAbsMeanNormShift { max_abs_delta } => {
            let interval = drift.mean_norm_delta_interval.clone();
            let observed = drift.mean_norm_delta;
            // Compare |delta| against the limit using the signed interval:
            // fail only when the whole interval sits beyond ±limit.
            result.observed = observed;
            result.uncertainty = Some(interval.clone());
            let Some(delta) = observed else {
                result.set_detail(RuleDetail::NoValidVectorsInVersion);
                return;
            };
            result.status = match (interval.lower, interval.upper) {
                (Some(lo), Some(hi)) if lo > *max_abs_delta || hi < -max_abs_delta => {
                    RuleStatus::Fail
                }
                (Some(lo), Some(hi)) if lo >= -max_abs_delta && hi <= *max_abs_delta => {
                    RuleStatus::Pass
                }
                _ => RuleStatus::Inconclusive,
            };
            result.set_detail(RuleDetail::MeanNormShift { delta });
            return;
        }
        RuleCheck::MinMeanCosineToBaseline { min } => (
            drift.mean_cosine_similarity,
            drift.mean_cosine_interval.clone(),
            *min,
            false,
        ),
        RuleCheck::MinNeighborhoodAgreement { min } => (
            drift.neighborhood_agreement_at_5,
            drift.neighborhood_agreement_interval.clone(),
            *min,
            false,
        ),
        RuleCheck::MaxChangedFraction { max_fraction } => (
            drift.changed_fraction,
            drift.changed_fraction_interval.clone(),
            *max_fraction,
            true,
        ),
        RuleCheck::MaxLabelShareShift { max_abs_delta } => {
            let worst = drift
                .label_share_shift
                .iter()
                .map(|(label, (a, b))| (label, (b - a).abs()))
                .max_by(|x, y| x.1.total_cmp(&y.1));
            let Some((label, shift)) = worst else {
                result.set_detail(RuleDetail::NoLabelColumn);
                return;
            };
            result.observed = Some(shift);
            result.status = pass_if(shift <= *max_abs_delta);
            result.set_detail(RuleDetail::LabelShareShift {
                label: label.clone(),
            });
            return;
        }
        _ => unreachable!("non-drift checks are handled by evaluate_one"),
    };
    result.observed = observed;
    if observed.is_none() {
        result.set_detail(RuleDetail::NotEnoughMatchedIds);
        return;
    }
    result.status = interval_verdict(&interval, threshold, upper_bound);
    result.uncertainty = Some(interval);
}

fn proportion(
    result: &mut RuleResult,
    count: usize,
    total: usize,
    scope: EvidenceScope,
    threshold: f64,
    upper_bound: bool,
) {
    if total == 0 {
        result.set_detail(RuleDetail::NoRowsProfiled);
        return;
    }
    let observed = count as f64 / total as f64;
    result.observed = Some(observed);
    result.set_detail(RuleDetail::ProfiledRows { count, total });
    if scope == EvidenceScope::CompleteScan {
        let ok = if upper_bound {
            observed <= threshold
        } else {
            observed >= threshold
        };
        result.status = pass_if(ok);
        return;
    }
    let interval = wilson_interval(count, total);
    result.status = interval_verdict(&interval, threshold, upper_bound);
    result.uncertainty = Some(interval);
}

/// `upper_bound`: the rule is "observed must be at most threshold".
fn interval_verdict(interval: &Uncertainty, threshold: f64, upper_bound: bool) -> RuleStatus {
    let (Some(lo), Some(hi)) = (interval.lower, interval.upper) else {
        return RuleStatus::Inconclusive;
    };
    let (certain_ok, certain_fail) = if upper_bound {
        (hi <= threshold, lo > threshold)
    } else {
        (lo >= threshold, hi < threshold)
    };
    if certain_ok {
        RuleStatus::Pass
    } else if certain_fail {
        RuleStatus::Fail
    } else {
        RuleStatus::Inconclusive
    }
}

fn pass_if(ok: bool) -> RuleStatus {
    if ok {
        RuleStatus::Pass
    } else {
        RuleStatus::Fail
    }
}

pub(super) fn anomaly_count(report: &EmbeddingProfileReport, class: AnomalyClass) -> usize {
    match class {
        AnomalyClass::Missing => report.missing_vectors.count,
        AnomalyClass::DimensionMismatch => report.dimension_mismatches.count,
        AnomalyClass::NonFinite => report.non_finite_vectors.count,
        AnomalyClass::Zero => report.zero_vectors.count,
        AnomalyClass::NearZero => report.near_zero_vectors.count,
        AnomalyClass::Constant => report.constant_vectors.count,
        AnomalyClass::NormOutlier => report.suspicious_norm_outliers.count,
        AnomalyClass::DuplicateVector => report
            .duplicate_groups
            .iter()
            .map(|g| g.count.saturating_sub(1))
            .sum(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule_set(check: RuleCheck) -> ValidationRuleSet {
        ValidationRuleSet::new(
            "rs1",
            "test",
            vec![ValidationRule {
                id: "r1".into(),
                description: "check".into(),
                check,
            }],
        )
    }

    #[test]
    fn validate_rejects_inverted_bounds_out_of_range_fractions_and_negative_deltas() {
        assert!(
            rule_set(RuleCheck::NormMeanRange {
                min: Some(2.0),
                max: Some(1.0),
            })
            .validate()
            .is_err()
        );
        assert!(
            rule_set(RuleCheck::MaxLabelShare { max_fraction: 1.5 })
                .validate()
                .is_err()
        );
        assert!(
            rule_set(RuleCheck::MaxAbsMeanNormShift {
                max_abs_delta: -0.1,
            })
            .validate()
            .is_err()
        );
        assert!(
            rule_set(RuleCheck::NormMeanRange {
                min: Some(0.5),
                max: Some(1.5),
            })
            .validate()
            .is_ok()
        );
    }
}
