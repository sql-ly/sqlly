//! Pure state for the Observatory's validation-rule editor, batch-repair
//! policy and the display text of sampled verdicts. The rule types, their
//! evaluation and the repair planning all live in `sqlly_services`; this
//! module only edits drafts and shapes rows. Nothing here touches GPUI.

use std::collections::BTreeSet;
use std::sync::Arc;

use chrono::Utc;
use sqlly_services::embedding_lab::{
    AnomalyClass, BatchRepairPlan, DEFAULT_MAX_PREDICATE_IDS, EvidenceScope, IntervalMethod,
    MAX_REPAIR_IDS, MAX_VALIDATION_RULES, ObservatoryRerunKey, RepairPolicy,
    RepairPredicatePreview, RuleCheck, RuleEvaluation, RuleResult, RuleStatus, Uncertainty,
    ValidationRule, ValidationRuleSet,
};

/// Why a rules file could not be loaded or saved. A malformed file is
/// rejected whole; the editor keeps its current rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RulesError {
    /// The file could not be read or written; carries the path and OS error.
    Unreadable(String),
    /// The JSON is not a valid rule set (schema, ids, thresholds).
    Invalid(String),
}

/// Every [`RuleCheck`] variant, in the order the kind picker lists them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleKind {
    MaxAnomalyFraction,
    NormMeanRange,
    ExpectedDimensions,
    RequireModelProvenance,
    MaxLabelShare,
    MinLabelShare,
    MaxAbsMeanNormShift,
    MinMeanCosineToBaseline,
    MinNeighborhoodAgreement,
    MaxChangedFraction,
    MaxLabelShareShift,
}

impl RuleKind {
    pub const ALL: [Self; 11] = [
        Self::MaxAnomalyFraction,
        Self::NormMeanRange,
        Self::ExpectedDimensions,
        Self::RequireModelProvenance,
        Self::MaxLabelShare,
        Self::MinLabelShare,
        Self::MaxAbsMeanNormShift,
        Self::MinMeanCosineToBaseline,
        Self::MinNeighborhoodAgreement,
        Self::MaxChangedFraction,
        Self::MaxLabelShareShift,
    ];

    pub fn of(check: &RuleCheck) -> Self {
        match check {
            RuleCheck::MaxAnomalyFraction { .. } => Self::MaxAnomalyFraction,
            RuleCheck::NormMeanRange { .. } => Self::NormMeanRange,
            RuleCheck::ExpectedDimensions { .. } => Self::ExpectedDimensions,
            RuleCheck::RequireModelProvenance => Self::RequireModelProvenance,
            RuleCheck::MaxLabelShare { .. } => Self::MaxLabelShare,
            RuleCheck::MinLabelShare { .. } => Self::MinLabelShare,
            RuleCheck::MaxAbsMeanNormShift { .. } => Self::MaxAbsMeanNormShift,
            RuleCheck::MinMeanCosineToBaseline { .. } => Self::MinMeanCosineToBaseline,
            RuleCheck::MinNeighborhoodAgreement { .. } => Self::MinNeighborhoodAgreement,
            RuleCheck::MaxChangedFraction { .. } => Self::MaxChangedFraction,
            RuleCheck::MaxLabelShareShift { .. } => Self::MaxLabelShareShift,
        }
    }

    /// Which draft fields the kind reads: (value, maximum, label, class).
    pub fn fields(self) -> (bool, bool, bool, bool) {
        match self {
            Self::MaxAnomalyFraction => (true, false, false, true),
            Self::NormMeanRange => (true, true, false, false),
            Self::RequireModelProvenance => (false, false, false, false),
            Self::MinLabelShare => (true, false, true, false),
            _ => (true, false, false, false),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleDraftError {
    Value,
    Range,
    Label,
    TooMany,
}

/// The editor's input row. Thresholds are typed text so a half-typed number
/// is kept until the user fixes it; [`RuleDraft::build`] parses them.
#[derive(Debug, Clone, PartialEq)]
pub struct RuleDraft {
    pub kind: RuleKind,
    pub class: AnomalyClass,
    /// The threshold, or the minimum for a norm range (may be empty there).
    pub value: String,
    /// The maximum for a norm range (may be empty).
    pub maximum: String,
    pub label: String,
    pub description: String,
}

impl Default for RuleDraft {
    fn default() -> Self {
        Self {
            kind: RuleKind::MaxAnomalyFraction,
            class: AnomalyClass::Missing,
            value: String::new(),
            maximum: String::new(),
            label: String::new(),
            description: String::new(),
        }
    }
}

fn number(raw: &str) -> Result<Option<f64>, RuleDraftError> {
    match raw.trim() {
        "" => Ok(None),
        text => crate::localization::parse_decimal(text)
            .filter(|value| value.is_finite())
            .map(Some)
            .ok_or(RuleDraftError::Value),
    }
}

fn fraction(raw: &str) -> Result<f64, RuleDraftError> {
    number(raw)?
        .filter(|value| (0.0..=1.0).contains(value))
        .ok_or(RuleDraftError::Value)
}

impl RuleDraft {
    pub fn check(&self) -> Result<RuleCheck, RuleDraftError> {
        let required = |raw: &str| number(raw)?.ok_or(RuleDraftError::Value);
        Ok(match self.kind {
            RuleKind::MaxAnomalyFraction => RuleCheck::MaxAnomalyFraction {
                class: self.class,
                max_fraction: fraction(&self.value)?,
            },
            RuleKind::NormMeanRange => {
                let (min, max) = (number(&self.value)?, number(&self.maximum)?);
                if min.is_none() && max.is_none() {
                    return Err(RuleDraftError::Value);
                }
                if let (Some(min), Some(max)) = (min, max)
                    && min > max
                {
                    return Err(RuleDraftError::Range);
                }
                RuleCheck::NormMeanRange { min, max }
            }
            RuleKind::ExpectedDimensions => RuleCheck::ExpectedDimensions {
                dimensions: crate::lance::view_support::parse_bounded_usize(
                    &self.value,
                    1,
                    usize::MAX,
                )
                .ok_or(RuleDraftError::Value)?,
            },
            RuleKind::RequireModelProvenance => RuleCheck::RequireModelProvenance,
            RuleKind::MaxLabelShare => RuleCheck::MaxLabelShare {
                max_fraction: fraction(&self.value)?,
            },
            RuleKind::MinLabelShare => {
                let label = self.label.trim();
                if label.is_empty() {
                    return Err(RuleDraftError::Label);
                }
                RuleCheck::MinLabelShare {
                    label: label.to_owned(),
                    min_fraction: fraction(&self.value)?,
                }
            }
            RuleKind::MaxAbsMeanNormShift => RuleCheck::MaxAbsMeanNormShift {
                max_abs_delta: required(&self.value)?.abs(),
            },
            RuleKind::MinMeanCosineToBaseline => RuleCheck::MinMeanCosineToBaseline {
                min: required(&self.value)?,
            },
            RuleKind::MinNeighborhoodAgreement => RuleCheck::MinNeighborhoodAgreement {
                min: fraction(&self.value)?,
            },
            RuleKind::MaxChangedFraction => RuleCheck::MaxChangedFraction {
                max_fraction: fraction(&self.value)?,
            },
            RuleKind::MaxLabelShareShift => RuleCheck::MaxLabelShareShift {
                max_abs_delta: fraction(&self.value)?,
            },
        })
    }
}

/// Short, data-only rendering of a check's parameters for the rules grid.
pub fn check_parameters(check: &RuleCheck) -> String {
    let opt = |value: Option<f64>| value.map(|v| v.to_string()).unwrap_or_else(|| "-".into());
    match check {
        RuleCheck::MaxAnomalyFraction {
            class,
            max_fraction,
        } => format!("{} <= {max_fraction}", anomaly_class_name(*class)),
        RuleCheck::NormMeanRange { min, max } => format!("[{}, {}]", opt(*min), opt(*max)),
        RuleCheck::ExpectedDimensions { dimensions } => dimensions.to_string(),
        RuleCheck::RequireModelProvenance => String::new(),
        RuleCheck::MaxLabelShare { max_fraction } => format!("<= {max_fraction}"),
        RuleCheck::MinLabelShare {
            label,
            min_fraction,
        } => format!("{label} >= {min_fraction}"),
        RuleCheck::MaxAbsMeanNormShift { max_abs_delta }
        | RuleCheck::MaxLabelShareShift { max_abs_delta } => format!("|Δ| <= {max_abs_delta}"),
        RuleCheck::MinMeanCosineToBaseline { min }
        | RuleCheck::MinNeighborhoodAgreement { min } => {
            format!(">= {min}")
        }
        RuleCheck::MaxChangedFraction { max_fraction } => format!("<= {max_fraction}"),
    }
}

/// The serialized (snake_case) class name, as it appears in rule files.
pub fn anomaly_class_name(class: AnomalyClass) -> String {
    serde_json::to_value(class)
        .ok()
        .and_then(|value| value.as_str().map(ToOwned::to_owned))
        .unwrap_or_default()
}

pub fn anomaly_class_key(class: AnomalyClass) -> &'static str {
    match class {
        AnomalyClass::Missing => "lance.observatory.anomaly_missing",
        AnomalyClass::DimensionMismatch => "lance.observatory.anomaly_dimension",
        AnomalyClass::NonFinite => "lance.observatory.anomaly_non_finite",
        AnomalyClass::Zero => "lance.observatory.anomaly_zero",
        AnomalyClass::NearZero => "lance.observatory.anomaly_near_zero",
        AnomalyClass::Constant => "lance.observatory.anomaly_constant",
        AnomalyClass::NormOutlier => "lance.observatory.anomaly_outlier",
        AnomalyClass::DuplicateVector => "lance.observatory.anomaly_duplicate",
    }
}

/// Edits one [`ValidationRuleSet`]. The first edit after a load or save
/// starts the next revision; further edits stay in that revision until it is
/// saved, so a saved file names exactly the rules a report was checked with.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RuleEditor {
    pub set: Option<ValidationRuleSet>,
    pub dirty: bool,
}

impl RuleEditor {
    pub fn rules(&self) -> &[ValidationRule] {
        self.set.as_ref().map_or(&[], |set| set.rules.as_slice())
    }

    pub fn load(&mut self, set: ValidationRuleSet) {
        self.set = Some(set);
        self.dirty = false;
    }

    fn edit(&mut self, table: &str, column: &str, change: impl FnOnce(&mut Vec<ValidationRule>)) {
        let mut set = self.set.take().unwrap_or_else(|| {
            ValidationRuleSet::new(
                format!("{table}.{column}"),
                format!("{table} / {column}"),
                Vec::new(),
            )
        });
        let mut rules = set.rules.clone();
        change(&mut rules);
        if self.dirty || set.rules.is_empty() && set.revision == 1 {
            set.rules = rules;
            set.updated_at = Utc::now();
        } else {
            set = set.revised(rules);
        }
        self.set = Some(set);
        self.dirty = true;
    }

    /// Adds the draft as a new rule with the next free `rule-N` id.
    pub fn add(
        &mut self,
        table: &str,
        column: &str,
        draft: &RuleDraft,
    ) -> Result<(), RuleDraftError> {
        if self.rules().len() >= MAX_VALIDATION_RULES {
            return Err(RuleDraftError::TooMany);
        }
        let check = draft.check()?;
        let mut next = self.rules().len() + 1;
        while self
            .rules()
            .iter()
            .any(|rule| rule.id == format!("rule-{next}"))
        {
            next += 1;
        }
        let rule = ValidationRule {
            id: format!("rule-{next}"),
            description: draft.description.trim().to_owned(),
            check,
        };
        self.edit(table, column, |rules| rules.push(rule));
        Ok(())
    }

    pub fn remove(&mut self, table: &str, column: &str, index: usize) -> bool {
        if index >= self.rules().len() {
            return false;
        }
        self.edit(table, column, |rules| {
            rules.remove(index);
        });
        true
    }

    pub fn mark_saved(&mut self) {
        self.dirty = false;
    }
}

/// Status counts for the evaluation summary line.
pub fn status_counts(evaluation: &RuleEvaluation) -> [(RuleStatus, usize); 4] {
    let count = |status| {
        evaluation
            .results
            .iter()
            .filter(|result| result.status == status)
            .count()
    };
    [
        (RuleStatus::Pass, count(RuleStatus::Pass)),
        (RuleStatus::Fail, count(RuleStatus::Fail)),
        (RuleStatus::Inconclusive, count(RuleStatus::Inconclusive)),
        (RuleStatus::NotEvaluable, count(RuleStatus::NotEvaluable)),
    ]
}

pub fn drift_flags(evaluation: Option<&RuleEvaluation>) -> Vec<RuleResult> {
    evaluation
        .map(|evaluation| evaluation.drift_flags().cloned().collect())
        .unwrap_or_default()
}

/// `(lower, upper, confidence percent, sample size)` of an interval, or
/// `None` when the sample was too small to bound it.
pub fn interval_parts(uncertainty: &Uncertainty) -> Option<(String, String, String, String)> {
    let (lower, upper) = (uncertainty.lower?, uncertainty.upper?);
    Some((
        crate::lance::view_support::grid_decimal(lower, 4),
        crate::lance::view_support::grid_decimal(upper, 4),
        format!("{:.0}", uncertainty.confidence * 100.0),
        crate::lance::view_support::grid_count(uncertainty.sample_size),
    ))
}

pub fn interval_method_key(method: IntervalMethod) -> &'static str {
    match method {
        IntervalMethod::Wilson => "lance.observatory.interval_wilson",
        IntervalMethod::NormalApproximation => "lance.observatory.interval_normal",
        IntervalMethod::WelchDifference => "lance.observatory.interval_welch",
    }
}

pub fn evidence_key(scope: EvidenceScope) -> &'static str {
    match scope {
        EvidenceScope::CompleteScan => "lance.observatory.evidence_complete",
        EvidenceScope::Sampled => "lance.observatory.evidence_sampled",
        EvidenceScope::Metadata => "lance.observatory.evidence_metadata",
    }
}

/// The repair policy draft: which anomaly classes to list and how many IDs a
/// predicate may inline. Starts with the verified-invalid classes only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepairDraft {
    pub classes: BTreeSet<AnomalyClass>,
    pub max_ids: String,
}

impl Default for RepairDraft {
    fn default() -> Self {
        Self {
            classes: RepairPolicy::verified_invalid().classes,
            max_ids: DEFAULT_MAX_PREDICATE_IDS.to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepairDraftError {
    NoClasses,
    MaxIds,
}

impl RepairDraft {
    pub fn toggle(&mut self, class: AnomalyClass, selected: bool) {
        if selected {
            self.classes.insert(class);
        } else {
            self.classes.remove(&class);
        }
    }

    pub fn policy(&self) -> Result<RepairPolicy, RepairDraftError> {
        if self.classes.is_empty() {
            return Err(RepairDraftError::NoClasses);
        }
        let max_predicate_ids =
            crate::lance::view_support::parse_bounded_usize(&self.max_ids, 1, MAX_REPAIR_IDS)
                .ok_or(RepairDraftError::MaxIds)?;
        Ok(RepairPolicy {
            classes: self.classes.clone(),
            max_predicate_ids,
        })
    }
}

/// Repair stages. The hand-off to Management needs a predicate whose match
/// count was previewed against the same plan.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RepairState {
    pub plan: Option<Arc<BatchRepairPlan>>,
    pub preview: Option<RepairPredicatePreview>,
}

impl RepairState {
    pub fn set_plan(&mut self, plan: BatchRepairPlan) {
        self.plan = Some(Arc::new(plan));
        self.preview = None;
    }

    pub fn clear(&mut self) {
        self.plan = None;
        self.preview = None;
    }

    pub fn can_preview(&self) -> bool {
        self.plan
            .as_ref()
            .is_some_and(|plan| plan.predicate.is_some())
    }

    /// The predicate to hand to Management, only once its count is known.
    pub fn approved_predicate(&self) -> Option<&str> {
        let plan = self.plan.as_ref()?;
        let preview = self.preview.as_ref()?;
        (preview.version == plan.resolved_version)
            .then_some(plan.predicate.as_deref())
            .flatten()
    }
}

/// The rerun key as pretty JSON, for display and copying.
pub fn rerun_key_json(key: &ObservatoryRerunKey) -> String {
    serde_json::to_string_pretty(key).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use sqlly_services::embedding_lab::RepairCoverage;

    use super::*;

    #[test]
    fn drafts_build_every_check_kind_and_reject_bad_values() {
        let mut draft = RuleDraft {
            value: "0.01".into(),
            ..RuleDraft::default()
        };
        for kind in RuleKind::ALL {
            draft.kind = kind;
            draft.label = "boots".into();
            draft.value = if kind == RuleKind::ExpectedDimensions {
                "128".into()
            } else {
                "0.25".into()
            };
            let check = draft.check().unwrap_or_else(|_| panic!("{kind:?}"));
            assert_eq!(RuleKind::of(&check), kind);
        }
        draft.kind = RuleKind::MaxAnomalyFraction;
        draft.value = "1.5".into();
        assert_eq!(draft.check(), Err(RuleDraftError::Value));
        draft.kind = RuleKind::NormMeanRange;
        draft.value = "2".into();
        draft.maximum = "1".into();
        assert_eq!(draft.check(), Err(RuleDraftError::Range));
        draft.value.clear();
        draft.maximum.clear();
        assert_eq!(draft.check(), Err(RuleDraftError::Value));
        draft.kind = RuleKind::MinLabelShare;
        draft.value = "0.1".into();
        draft.label = "  ".into();
        assert_eq!(draft.check(), Err(RuleDraftError::Label));
    }

    #[test]
    fn editor_starts_one_new_revision_per_saved_edit() {
        let mut editor = RuleEditor::default();
        let draft = RuleDraft {
            value: "0".into(),
            ..RuleDraft::default()
        };
        editor.add("products", "vector", &draft).unwrap();
        editor.add("products", "vector", &draft).unwrap();
        let set = editor.set.clone().unwrap();
        assert_eq!(set.revision, 1, "edits before the first save stay at 1");
        assert_eq!(
            set.rules
                .iter()
                .map(|rule| rule.id.as_str())
                .collect::<Vec<_>>(),
            ["rule-1", "rule-2"]
        );
        set.validate().unwrap();
        editor.mark_saved();
        assert!(editor.remove("products", "vector", 0));
        assert!(editor.remove("products", "vector", 0));
        assert_eq!(editor.set.as_ref().unwrap().revision, 2);
        assert!(!editor.remove("products", "vector", 0));
        editor.add("products", "vector", &draft).unwrap();
        assert_eq!(editor.rules()[0].id, "rule-1");
        assert_eq!(editor.set.as_ref().unwrap().revision, 2);

        let loaded = ValidationRuleSet::new("x", "y", Vec::new());
        editor.load(loaded.clone());
        assert!(!editor.dirty);
        editor.add("products", "vector", &draft).unwrap();
        assert_eq!(editor.set.as_ref().unwrap().id, "x");
    }

    #[test]
    fn repair_draft_defaults_to_verified_invalid_classes_and_validates_bounds() {
        let mut draft = RepairDraft::default();
        let policy = draft.policy().unwrap();
        assert!(
            policy
                .classes
                .iter()
                .all(|class| class.is_verified_invalid())
        );
        assert_eq!(policy.max_predicate_ids, DEFAULT_MAX_PREDICATE_IDS);
        draft.max_ids = "0".into();
        assert_eq!(draft.policy(), Err(RepairDraftError::MaxIds));
        draft.max_ids = "10".into();
        for class in AnomalyClass::ALL {
            draft.toggle(class, false);
        }
        assert_eq!(draft.policy(), Err(RepairDraftError::NoClasses));
        draft.toggle(AnomalyClass::DuplicateVector, true);
        assert_eq!(draft.policy().unwrap().max_predicate_ids, 10);
    }

    fn plan(predicate: Option<&str>, coverage: RepairCoverage) -> BatchRepairPlan {
        BatchRepairPlan {
            table: "products".into(),
            resolved_version: 7,
            id_column: "id".into(),
            classes: RepairPolicy::verified_invalid().classes,
            predicate: predicate.map(ToOwned::to_owned),
            coverage,
            class_counts: BTreeMap::new(),
            listed_ids: 2,
            review_queue: Vec::new(),
            caveats: Vec::new(),
            caveat_kinds: Vec::new(),
        }
    }

    #[test]
    fn repair_hand_off_needs_a_preview_of_the_same_plan() {
        let mut state = RepairState::default();
        state.set_plan(plan(
            Some("\"id\" IN (1, 2)"),
            RepairCoverage::CompleteTable,
        ));
        assert!(state.can_preview());
        assert_eq!(state.approved_predicate(), None);
        state.preview = Some(RepairPredicatePreview {
            version: 7,
            matched_rows: 2,
            listed_ids: 2,
            id_column_not_unique: false,
        });
        assert_eq!(state.approved_predicate(), Some("\"id\" IN (1, 2)"));
        state.set_plan(plan(
            None,
            RepairCoverage::PartialReviewQueue {
                listed: 10,
                total: 40,
            },
        ));
        assert!(!state.can_preview());
        assert_eq!(state.approved_predicate(), None);
    }

    #[test]
    fn intervals_render_only_with_both_bounds() {
        let _english = crate::localization::test_language(sqlly_i18n::Language::English);
        let mut uncertainty = Uncertainty {
            method: IntervalMethod::Wilson,
            confidence: 0.95,
            lower: Some(0.1),
            upper: Some(0.2),
            sample_size: 512,
        };
        assert_eq!(
            interval_parts(&uncertainty),
            Some(("0.1000".into(), "0.2000".into(), "95".into(), "512".into()))
        );
        uncertainty.upper = None;
        assert_eq!(interval_parts(&uncertainty), None);
    }

    #[test]
    fn check_parameters_use_rule_file_class_names() {
        assert_eq!(
            check_parameters(&RuleCheck::MaxAnomalyFraction {
                class: AnomalyClass::NonFinite,
                max_fraction: 0.5,
            }),
            "non_finite <= 0.5"
        );
        assert_eq!(
            check_parameters(&RuleCheck::NormMeanRange {
                min: None,
                max: Some(2.0),
            }),
            "[-, 2]"
        );
    }
}
