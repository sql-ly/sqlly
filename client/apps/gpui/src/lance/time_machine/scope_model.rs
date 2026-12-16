//! Compare scope controls: keyed exact full compare, bounded sample, or filtered predicate.

use sqlly_lance::history::{
    DEFAULT_HISTORY_DIFF_LIMIT, DEFAULT_HISTORY_ROW_BUDGET, HistoryCompareMode,
    HistoryCompareOptions,
};

/// Largest row budget the panel accepts per version.
pub const MAX_COMPARE_ROW_BUDGET: u64 = 50_000_000;
/// Full compares above this many rows per version show the cost warning in warning color.
pub const FULL_COMPARE_COST_WARNING_ROWS: u64 = 1_000_000;
const MAX_FILTER_BYTES: usize = 4_096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CompareScopeKind {
    /// Every keyed row of both versions, up to the budget; exact.
    #[default]
    KeyedFull,
    /// The first rows in key order, up to the budget; a sample, not the whole table.
    BoundedSample,
    /// Only rows matching a predicate, up to the budget; exact within that predicate.
    Filtered,
}

impl CompareScopeKind {
    pub const ALL: [Self; 3] = [Self::KeyedFull, Self::BoundedSample, Self::Filtered];

    pub fn index(self) -> usize {
        Self::ALL
            .iter()
            .position(|kind| *kind == self)
            .unwrap_or_default()
    }

    pub fn from_index(index: usize) -> Option<Self> {
        Self::ALL.get(index).copied()
    }

    pub fn label_key(self) -> &'static str {
        match self {
            Self::KeyedFull => "lance.time_machine.scope_full_option",
            Self::BoundedSample => "lance.time_machine.scope_sample_option",
            Self::Filtered => "lance.time_machine.scope_filtered_option",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeError {
    BudgetInvalid,
    BudgetOutOfRange,
    FilterRequired,
    FilterInvalid,
}

impl ScopeError {
    pub fn message_key(&self) -> &'static str {
        match self {
            Self::BudgetInvalid => "lance.time_machine.scope_budget_invalid",
            Self::BudgetOutOfRange => "lance.time_machine.scope_budget_out_of_range",
            Self::FilterRequired => "lance.time_machine.scope_filter_required",
            Self::FilterInvalid => "lance.time_machine.scope_filter_invalid",
        }
    }
}

/// The text the user typed into the scope controls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompareScopeDraft {
    pub kind: CompareScopeKind,
    pub budget: String,
    pub filter: String,
}

impl Default for CompareScopeDraft {
    fn default() -> Self {
        Self {
            kind: CompareScopeKind::KeyedFull,
            budget: DEFAULT_HISTORY_ROW_BUDGET.to_string(),
            filter: String::new(),
        }
    }
}

impl CompareScopeDraft {
    pub fn validate(&self) -> Result<CompareScope, ScopeError> {
        let row_budget =
            crate::localization::parse_count(&self.budget).ok_or(ScopeError::BudgetInvalid)?;
        if row_budget == 0 || row_budget > MAX_COMPARE_ROW_BUDGET {
            return Err(ScopeError::BudgetOutOfRange);
        }
        let filter = match self.kind {
            CompareScopeKind::Filtered => {
                let filter = self.filter.trim();
                if filter.is_empty() {
                    return Err(ScopeError::FilterRequired);
                }
                if filter.len() > MAX_FILTER_BYTES || filter.contains('\0') {
                    return Err(ScopeError::FilterInvalid);
                }
                Some(filter.to_owned())
            }
            CompareScopeKind::KeyedFull | CompareScopeKind::BoundedSample => None,
        };
        Ok(CompareScope {
            kind: self.kind,
            row_budget,
            filter,
        })
    }
}

/// A validated compare scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompareScope {
    pub kind: CompareScopeKind,
    pub row_budget: u64,
    pub filter: Option<String>,
}

impl Default for CompareScope {
    fn default() -> Self {
        Self {
            kind: CompareScopeKind::KeyedFull,
            row_budget: DEFAULT_HISTORY_ROW_BUDGET,
            filter: None,
        }
    }
}

impl CompareScope {
    pub fn options(&self) -> HistoryCompareOptions {
        HistoryCompareOptions {
            mode: match self.kind {
                CompareScopeKind::BoundedSample => HistoryCompareMode::Bounded,
                CompareScopeKind::KeyedFull | CompareScopeKind::Filtered => {
                    HistoryCompareMode::Full
                }
            },
            row_budget: self.row_budget,
            diff_limit: DEFAULT_HISTORY_DIFF_LIMIT,
            filter: self.filter.clone(),
            // Only real differences are listed; unchanged rows are counted, never shown, so
            // they cannot crowd the changed rows out of the display limit.
            include_unchanged: false,
        }
    }

    /// The pre-run cost note for this scope: what will be scanned and how exact it is.
    pub fn cost_note(&self) -> ScopeCostNote {
        match self.kind {
            CompareScopeKind::KeyedFull => ScopeCostNote::FullScan {
                row_budget: self.row_budget,
                expensive: self.row_budget > FULL_COMPARE_COST_WARNING_ROWS,
            },
            CompareScopeKind::BoundedSample => ScopeCostNote::Sample {
                row_budget: self.row_budget,
            },
            CompareScopeKind::Filtered => ScopeCostNote::Filtered {
                row_budget: self.row_budget,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeCostNote {
    /// Exact keyed compare of up to `row_budget` rows per version; sorted scans of both.
    FullScan { row_budget: u64, expensive: bool },
    /// Sample of the first `row_budget` keys; labelled as an approximation.
    Sample { row_budget: u64 },
    /// Exact only within the predicate.
    Filtered { row_budget: u64 },
}

/// Why a finished comparison does not describe every row of both versions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartialReason {
    RowBudget,
    Sample,
    Filtered,
}

impl PartialReason {
    pub const ROW_BUDGET_CODE: &'static str = "row_budget";
    pub const SAMPLE_CODE: &'static str = "sample";
    pub const FILTERED_CODE: &'static str = "filtered";

    pub fn code(self) -> &'static str {
        match self {
            Self::RowBudget => Self::ROW_BUDGET_CODE,
            Self::Sample => Self::SAMPLE_CODE,
            Self::Filtered => Self::FILTERED_CODE,
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            Self::ROW_BUDGET_CODE => Some(Self::RowBudget),
            Self::SAMPLE_CODE => Some(Self::Sample),
            Self::FILTERED_CODE => Some(Self::Filtered),
            _ => None,
        }
    }

    pub fn message_key(self) -> &'static str {
        match self {
            Self::RowBudget => "lance.time_machine.partial_reason_row_budget",
            Self::Sample => "lance.time_machine.partial_reason_sample",
            Self::Filtered => "lance.time_machine.partial_reason_filtered",
        }
    }

    /// A filtered compare always covers a subset. A bounded sample that read every row of both
    /// versions is complete; one that hit its budget is a sample. A full compare that hit its
    /// budget is partial.
    pub fn for_result(scope: &CompareScope, budget_exceeded: bool) -> Option<Self> {
        match scope.kind {
            CompareScopeKind::Filtered => Some(Self::Filtered),
            CompareScopeKind::BoundedSample => budget_exceeded.then_some(Self::Sample),
            CompareScopeKind::KeyedFull => budget_exceeded.then_some(Self::RowBudget),
        }
    }
}

/// Whether the compare-scope fields show in full or as one summary line.
/// They are part of the control band that stays above the scrolling diff,
/// so once a comparison is on screen they fold away unless the user opened
/// them; an invalid scope always shows, so its error is never hidden.
pub fn scope_controls_open(choice: Option<bool>, has_comparison: bool, has_error: bool) -> bool {
    has_error || choice.unwrap_or(!has_comparison)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_fields_fold_once_a_comparison_shows() {
        // Before the first compare the fields are out.
        assert!(scope_controls_open(None, false, false));
        // After it they fold into a summary line, so the band is short.
        assert!(!scope_controls_open(None, true, false));
        // The user's choice wins either way.
        assert!(scope_controls_open(Some(true), true, false));
        assert!(!scope_controls_open(Some(false), false, false));
        // An invalid scope is never folded away.
        assert!(scope_controls_open(Some(false), true, true));
    }

    fn draft(kind: CompareScopeKind, budget: &str, filter: &str) -> CompareScopeDraft {
        CompareScopeDraft {
            kind,
            budget: budget.into(),
            filter: filter.into(),
        }
    }

    #[test]
    fn default_scope_is_the_keyed_full_compare_with_the_default_budget() {
        let draft = CompareScopeDraft::default();
        assert!(
            draft.budget.chars().all(|c| c.is_ascii_digit()),
            "default budget input must use plain ungrouped ASCII digits, got {:?}",
            draft.budget
        );
        let scope = draft.validate().unwrap();
        assert_eq!(scope, CompareScope::default());
        let options = scope.options();
        assert_eq!(options.mode, HistoryCompareMode::Full);
        assert_eq!(options.row_budget, DEFAULT_HISTORY_ROW_BUDGET);
        assert_eq!(options.filter, None);
    }

    #[test]
    fn each_kind_maps_to_its_history_options() {
        let sample = draft(CompareScopeKind::BoundedSample, "1,000", "ignored")
            .validate()
            .unwrap();
        assert_eq!(sample.options().mode, HistoryCompareMode::Bounded);
        assert_eq!(sample.row_budget, 1_000);
        assert_eq!(
            sample.filter, None,
            "only the filtered scope sends a filter"
        );

        let filtered = draft(CompareScopeKind::Filtered, "5_000", "  label = 'cat' ")
            .validate()
            .unwrap();
        let options = filtered.options();
        assert_eq!(options.mode, HistoryCompareMode::Full);
        assert_eq!(options.filter.as_deref(), Some("label = 'cat'"));
        assert!(
            !options.include_unchanged,
            "unchanged rows are counted, not listed"
        );
    }

    #[test]
    fn budget_and_filter_errors_are_reported() {
        let cases = [
            (
                draft(CompareScopeKind::KeyedFull, "", ""),
                ScopeError::BudgetInvalid,
            ),
            (
                draft(CompareScopeKind::KeyedFull, "ten", ""),
                ScopeError::BudgetInvalid,
            ),
            (
                draft(CompareScopeKind::KeyedFull, "-5", ""),
                ScopeError::BudgetInvalid,
            ),
            (
                draft(CompareScopeKind::KeyedFull, "0", ""),
                ScopeError::BudgetOutOfRange,
            ),
            (
                draft(CompareScopeKind::KeyedFull, "50000001", ""),
                ScopeError::BudgetOutOfRange,
            ),
            (
                draft(CompareScopeKind::Filtered, "10", "  "),
                ScopeError::FilterRequired,
            ),
            (
                draft(CompareScopeKind::Filtered, "10", "a\0b"),
                ScopeError::FilterInvalid,
            ),
            (
                draft(
                    CompareScopeKind::Filtered,
                    "10",
                    &"x".repeat(MAX_FILTER_BYTES + 1),
                ),
                ScopeError::FilterInvalid,
            ),
        ];
        for (draft, expected) in cases {
            assert_eq!(draft.validate().unwrap_err(), expected, "{draft:?}");
            assert!(expected.message_key().starts_with("lance.time_machine."));
        }
    }

    #[test]
    fn cost_notes_warn_for_large_full_compares_and_label_samples() {
        let full = |budget| CompareScope {
            row_budget: budget,
            ..CompareScope::default()
        };
        assert_eq!(
            full(1_000).cost_note(),
            ScopeCostNote::FullScan {
                row_budget: 1_000,
                expensive: false
            }
        );
        assert_eq!(
            full(FULL_COMPARE_COST_WARNING_ROWS + 1).cost_note(),
            ScopeCostNote::FullScan {
                row_budget: FULL_COMPARE_COST_WARNING_ROWS + 1,
                expensive: true
            }
        );
        let sample = draft(CompareScopeKind::BoundedSample, "10", "")
            .validate()
            .unwrap();
        assert_eq!(sample.cost_note(), ScopeCostNote::Sample { row_budget: 10 });
    }

    #[test]
    fn partial_reasons_round_trip_and_follow_scope_and_budget() {
        for reason in [
            PartialReason::RowBudget,
            PartialReason::Sample,
            PartialReason::Filtered,
        ] {
            assert_eq!(PartialReason::from_code(reason.code()), Some(reason));
        }
        assert_eq!(PartialReason::from_code("free text"), None);
        let full = CompareScope::default();
        assert_eq!(PartialReason::for_result(&full, false), None);
        assert_eq!(
            PartialReason::for_result(&full, true),
            Some(PartialReason::RowBudget)
        );
        let sample = CompareScope {
            kind: CompareScopeKind::BoundedSample,
            ..CompareScope::default()
        };
        assert_eq!(PartialReason::for_result(&sample, false), None);
        assert_eq!(
            PartialReason::for_result(&sample, true),
            Some(PartialReason::Sample)
        );
        let filtered = CompareScope {
            kind: CompareScopeKind::Filtered,
            filter: Some("id > 1".into()),
            ..CompareScope::default()
        };
        assert_eq!(
            PartialReason::for_result(&filtered, false),
            Some(PartialReason::Filtered)
        );
        assert_eq!(
            CompareScopeKind::from_index(CompareScopeKind::Filtered.index()),
            Some(CompareScopeKind::Filtered)
        );
    }
}
