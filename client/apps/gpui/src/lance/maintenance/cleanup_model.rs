//! Retained-version cleanup as a two-step state machine: a retention choice
//! becomes a dry-run plan, and the plan runs only after the table name is
//! typed back while the panel is still writable and at the planned head.

use std::time::Duration;

use sqlly_lance::history::{CleanupConfirmation, CleanupPlan, CleanupRetention};

const SECONDS_PER_DAY: u64 = 24 * 60 * 60;
const MAX_RETENTION_DAYS: u64 = 36_500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetentionMode {
    OlderThanDays,
    KeepLatest,
    BeforeVersion,
}

impl RetentionMode {
    pub const ALL: [Self; 3] = [Self::OlderThanDays, Self::KeepLatest, Self::BeforeVersion];

    pub fn index(self) -> usize {
        match self {
            Self::OlderThanDays => 0,
            Self::KeepLatest => 1,
            Self::BeforeVersion => 2,
        }
    }

    pub fn at(index: usize) -> Option<Self> {
        Self::ALL.get(index).copied()
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::OlderThanDays => "lance.maintenance.cleanup_mode_older_than",
            Self::KeepLatest => "lance.maintenance.cleanup_mode_keep_latest",
            Self::BeforeVersion => "lance.maintenance.cleanup_mode_before_version",
        }
    }

    pub fn value_label_key(self) -> &'static str {
        match self {
            Self::OlderThanDays => "lance.maintenance.cleanup_value_days",
            Self::KeepLatest => "lance.maintenance.cleanup_value_versions",
            Self::BeforeVersion => "lance.maintenance.cleanup_value_version",
        }
    }

    /// A conservative starting value: nothing newer than a month goes.
    pub fn default_value(self) -> &'static str {
        match self {
            Self::OlderThanDays => "30",
            Self::KeepLatest => "10",
            Self::BeforeVersion => "",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanupValidation {
    ReadOnly,
    HistoricalCheckout,
    Value,
    TableNameMismatch,
    PlanRequired,
    StaleHead { planned: u64, current: u64 },
}

impl CleanupValidation {
    /// The message for validations without arguments; a stale head names
    /// both versions and is formatted where it is shown.
    pub fn key(self) -> Option<&'static str> {
        match self {
            Self::ReadOnly => Some("lance.maintenance.validation_read_only"),
            Self::HistoricalCheckout => Some("lance.maintenance.validation_historical_checkout"),
            Self::Value => Some("lance.maintenance.cleanup_validation_value"),
            Self::TableNameMismatch => Some("lance.maintenance.cleanup_validation_table_name"),
            Self::PlanRequired => Some("lance.maintenance.cleanup_validation_plan_required"),
            Self::StaleHead { .. } => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupForm {
    pub mode: RetentionMode,
    pub value: String,
}

impl Default for CleanupForm {
    fn default() -> Self {
        let mode = RetentionMode::OlderThanDays;
        Self {
            mode,
            value: mode.default_value().to_owned(),
        }
    }
}

impl CleanupForm {
    pub fn set_mode(&mut self, mode: RetentionMode) {
        if mode != self.mode {
            self.mode = mode;
            self.value = mode.default_value().to_owned();
        }
    }

    pub fn retention(
        &self,
        writable: bool,
        historical: bool,
    ) -> Result<CleanupRetention, CleanupValidation> {
        if historical {
            return Err(CleanupValidation::HistoricalCheckout);
        }
        if !writable {
            return Err(CleanupValidation::ReadOnly);
        }
        let value = self
            .value
            .trim()
            .parse::<u64>()
            .map_err(|_| CleanupValidation::Value)?;
        match self.mode {
            RetentionMode::OlderThanDays if (1..=MAX_RETENTION_DAYS).contains(&value) => Ok(
                CleanupRetention::OlderThan(Duration::from_secs(value * SECONDS_PER_DAY)),
            ),
            RetentionMode::KeepLatest if value >= 1 => usize::try_from(value)
                .map(CleanupRetention::KeepLatest)
                .map_err(|_| CleanupValidation::Value),
            RetentionMode::BeforeVersion if value >= 2 => {
                Ok(CleanupRetention::BeforeVersion(value))
            }
            _ => Err(CleanupValidation::Value),
        }
    }
}

/// A plan on screen plus the table name the user has typed back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupReview {
    pub plan: CleanupPlan,
    pub typed_table_name: String,
}

impl CleanupReview {
    pub fn new(plan: CleanupPlan) -> Self {
        Self {
            plan,
            typed_table_name: String::new(),
        }
    }

    /// Exact match: the name is the confirmation, so no trimming or case
    /// folding.
    pub fn name_matches(&self) -> bool {
        self.typed_table_name == self.plan.table
    }

    /// The confirmation to execute, or why it may not run. `head` is the
    /// newest head the panel has observed, when it has seen one.
    pub fn confirmation(
        &self,
        writable: bool,
        historical: bool,
        head: Option<u64>,
    ) -> Result<CleanupConfirmation, CleanupValidation> {
        if historical {
            return Err(CleanupValidation::HistoricalCheckout);
        }
        if !writable {
            return Err(CleanupValidation::ReadOnly);
        }
        if let Some(current) = head
            && current != self.plan.observed_head_version
        {
            return Err(CleanupValidation::StaleHead {
                planned: self.plan.observed_head_version,
                current,
            });
        }
        if !self.name_matches() {
            return Err(CleanupValidation::TableNameMismatch);
        }
        Ok(CleanupConfirmation::for_plan(
            &self.plan,
            self.typed_table_name.clone(),
        ))
    }

    /// Versions the retention selects, newest last, capped for display.
    pub fn selected_versions_label(&self, limit: usize) -> (String, usize) {
        let versions = &self.plan.versions_selected_by_policy;
        let shown = versions
            .iter()
            .take(limit)
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        (shown, versions.len().saturating_sub(limit))
    }
}

/// The retention's number in the unit its rule uses (days, versions or a
/// version number).
pub fn retention_value(retention: &CleanupRetention) -> String {
    match retention {
        CleanupRetention::OlderThan(age) => (age.as_secs() / SECONDS_PER_DAY).to_string(),
        CleanupRetention::KeepLatest(count) => count.to_string(),
        CleanupRetention::BeforeVersion(version) => version.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use sqlly_lance::history::{
        CleanupCounts, HistoryLossNotice, ProtectedTag, ResolvedCleanupPolicy,
    };

    use super::*;

    fn plan() -> CleanupPlan {
        CleanupPlan {
            plan_id: 7,
            operation_hash: "hash".into(),
            table: "items".into(),
            observed_head_version: 9,
            retention: CleanupRetention::KeepLatest(3),
            policy: ResolvedCleanupPolicy {
                before_timestamp: None,
                before_version: Some(7),
            },
            versions_selected_by_policy: vec![1, 2, 3, 4, 5, 6],
            protected_tags: vec![ProtectedTag {
                name: "gold".into(),
                version: 2,
            }],
            branch_references: Vec::new(),
            dry_run: CleanupCounts::default(),
            candidates: Vec::new(),
            candidates_truncated: false,
            engine_warnings: Vec::new(),
            history_loss: HistoryLossNotice::RemovedVersionsCannotBeCheckedOutOrRestored,
            created_at: Utc::now(),
        }
    }

    #[test]
    fn retention_modes_parse_their_own_units() {
        let mut form = CleanupForm::default();
        assert_eq!(
            form.retention(true, false),
            Ok(CleanupRetention::OlderThan(Duration::from_secs(
                30 * SECONDS_PER_DAY
            )))
        );
        form.set_mode(RetentionMode::KeepLatest);
        assert_eq!(form.value, "10");
        assert_eq!(
            form.retention(true, false),
            Ok(CleanupRetention::KeepLatest(10))
        );
        form.set_mode(RetentionMode::BeforeVersion);
        assert_eq!(form.retention(true, false), Err(CleanupValidation::Value));
        form.value = " 5 ".into();
        assert_eq!(
            form.retention(true, false),
            Ok(CleanupRetention::BeforeVersion(5))
        );
    }

    #[test]
    fn zero_and_out_of_range_values_are_rejected() {
        let mut form = CleanupForm::default();
        for value in ["0", "-1", "abc", "36501"] {
            form.value = value.into();
            assert_eq!(form.retention(true, false), Err(CleanupValidation::Value));
        }
        form.set_mode(RetentionMode::KeepLatest);
        form.value = "0".into();
        assert_eq!(form.retention(true, false), Err(CleanupValidation::Value));
        form.set_mode(RetentionMode::BeforeVersion);
        form.value = "1".into();
        assert_eq!(form.retention(true, false), Err(CleanupValidation::Value));
    }

    #[test]
    fn read_only_and_historical_panels_never_plan() {
        let form = CleanupForm::default();
        assert_eq!(
            form.retention(false, false),
            Err(CleanupValidation::ReadOnly)
        );
        assert_eq!(
            form.retention(true, true),
            Err(CleanupValidation::HistoricalCheckout)
        );
    }

    #[test]
    fn only_the_exact_typed_table_name_confirms() {
        let mut review = CleanupReview::new(plan());
        assert_eq!(
            review.confirmation(true, false, None),
            Err(CleanupValidation::TableNameMismatch)
        );
        for typed in ["Items", " items", "items "] {
            review.typed_table_name = typed.into();
            assert_eq!(
                review.confirmation(true, false, Some(9)),
                Err(CleanupValidation::TableNameMismatch)
            );
        }
        review.typed_table_name = "items".into();
        let confirmation = review.confirmation(true, false, Some(9)).unwrap();
        assert_eq!(confirmation.plan_id, 7);
        assert_eq!(confirmation.operation_hash, "hash");
        assert_eq!(confirmation.typed_table_name, "items");
    }

    #[test]
    fn a_moved_head_or_lost_write_access_blocks_execution() {
        let mut review = CleanupReview::new(plan());
        review.typed_table_name = "items".into();
        assert_eq!(
            review.confirmation(true, false, Some(10)),
            Err(CleanupValidation::StaleHead {
                planned: 9,
                current: 10
            })
        );
        assert_eq!(
            review.confirmation(false, false, Some(9)),
            Err(CleanupValidation::ReadOnly)
        );
        assert_eq!(
            review.confirmation(true, true, Some(9)),
            Err(CleanupValidation::HistoricalCheckout)
        );
    }

    #[test]
    fn selected_versions_are_capped_for_display() {
        let review = CleanupReview::new(plan());
        assert_eq!(
            review.selected_versions_label(4),
            ("1, 2, 3, 4".to_owned(), 2)
        );
        assert_eq!(
            review.selected_versions_label(10),
            ("1, 2, 3, 4, 5, 6".to_owned(), 0)
        );
    }

    #[test]
    fn retention_values_use_the_chosen_unit() {
        assert_eq!(
            retention_value(&CleanupRetention::OlderThan(Duration::from_secs(
                2 * SECONDS_PER_DAY
            ))),
            "2"
        );
        assert_eq!(retention_value(&CleanupRetention::KeepLatest(3)), "3");
        assert_eq!(retention_value(&CleanupRetention::BeforeVersion(4)), "4");
        assert_eq!(
            CleanupValidation::StaleHead {
                planned: 1,
                current: 2
            }
            .key(),
            None
        );
        for mode in RetentionMode::ALL {
            assert_eq!(RetentionMode::at(mode.index()), Some(mode));
        }
    }
}
