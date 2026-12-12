//! Every planner and run state the debugger shows, mapped to a catalog key.
//! Exhaustive matches: a new enum variant fails to compile until it has
//! words, and the tests check each key exists in the catalog.

use sqlly_lang::kql::debug_plan::{
    ApprovalReason, NondeterminismSource, PlanRefusal, Provenance, Refusal, RefusalReason,
    StageWarning,
};

use sqlly_lang::kql::join_detective::{
    JoinFix, JoinKind, JoinOperator, JoinParseError, JoinProbeKind, JoinSide,
};
use sqlly_lang::kql::lost_row::{AmbiguityReason, FailureReason, FilterVerdict, ValueKind};
use sqlly_lang::kql::what_if::{CompareError, ForkError};

use super::lost_row::{Evidence, NotChecked, Presence, PresenceKind};
use super::model::{Failure, Notice, RowStatus};
use super::what_if::{ApplyError, WhatIfError};
use crate::localization;

/// A catalog key with its placeholder values, rendered at paint time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Msg {
    pub key: &'static str,
    pub args: Vec<(&'static str, String)>,
}

impl Msg {
    pub fn key(key: &'static str) -> Self {
        Self {
            key,
            args: Vec::new(),
        }
    }

    pub fn with(mut self, name: &'static str, value: impl ToString) -> Self {
        self.args.push((name, value.to_string()));
        self
    }

    pub fn render(&self) -> String {
        if self.args.is_empty() {
            localization::text(self.key)
        } else {
            let args: Vec<(&str, &str)> = self.args.iter().map(|(k, v)| (*k, v.as_str())).collect();
            localization::format(self.key, &args)
        }
    }
}

pub fn plan_refusal_title(r: PlanRefusal) -> Msg {
    Msg::key(match r {
        PlanRefusal::ManagementCommand => "kql_debugger.plan.management_title",
        PlanRefusal::NoTabularStatement => "kql_debugger.plan.no_statement_title",
    })
}

pub fn plan_refusal_body(r: PlanRefusal) -> Msg {
    Msg::key(match r {
        PlanRefusal::ManagementCommand => "kql_debugger.plan.management_body",
        PlanRefusal::NoTabularStatement => "kql_debugger.plan.no_statement_body",
    })
}

pub fn refusal_reason(r: &RefusalReason) -> Msg {
    match r {
        RefusalReason::MultipleOutputs => Msg::key("kql_debugger.refusal.multiple_outputs"),
        RefusalReason::SideEffectPlugin(plugin) => {
            Msg::key("kql_debugger.refusal.side_effect_plugin").with("plugin", plugin)
        }
        RefusalReason::AfterRender => Msg::key("kql_debugger.refusal.after_render"),
    }
}

pub fn approval_reason(a: &ApprovalReason) -> Msg {
    match a {
        ApprovalReason::ExternalData => Msg::key("kql_debugger.approval.external_data"),
        ApprovalReason::ExternalTable => Msg::key("kql_debugger.approval.external_table"),
        ApprovalReason::CrossCluster => Msg::key("kql_debugger.approval.cross_cluster"),
        ApprovalReason::UnknownPlugin(plugin) => {
            Msg::key("kql_debugger.approval.unknown_plugin").with("plugin", plugin)
        }
    }
}

pub fn warning(w: &StageWarning) -> Msg {
    Msg::key(match w {
        StageWarning::Nondeterministic(source) => match source {
            NondeterminismSource::Sample => "kql_debugger.warning.sample",
            NondeterminismSource::UnorderedTake => "kql_debugger.warning.unordered_take",
            NondeterminismSource::RandomFunction => "kql_debugger.warning.random_function",
            NondeterminismSource::ArbitraryAggregate => "kql_debugger.warning.arbitrary_aggregate",
        },
        StageWarning::NoOutput => "kql_debugger.warning.no_output",
        StageWarning::Presentation => "kql_debugger.warning.presentation",
    })
}

pub fn request_refusal(r: &Refusal) -> Msg {
    match r {
        Refusal::Plan(p) => plan_refusal_title(*p),
        Refusal::StageOutOfRange => Msg::key("kql_debugger.refusal.stage_out_of_range"),
        Refusal::Stage(reason) => refusal_reason(reason),
        Refusal::NeedsApproval(reason) => approval_reason(reason),
        Refusal::InvalidQueryNow => Msg::key("kql_debugger.refusal.invalid_query_now"),
    }
}

pub fn failure(f: &Failure) -> Msg {
    match f {
        Failure::Server(message) => {
            Msg::key("kql_debugger.failure.server").with("message", message)
        }
        Failure::Unreachable(detail) => {
            Msg::key("kql_debugger.failure.unreachable").with("detail", detail)
        }
        Failure::ClientTimeout { secs } => {
            Msg::key("kql_debugger.failure.client_timeout").with("seconds", secs)
        }
        Failure::NotConnected => Msg::key("kql_debugger.failure.not_connected"),
        Failure::Refused(r) => request_refusal(r),
        Failure::CountUnreadable => Msg::key("kql_debugger.failure.count_unreadable"),
        Failure::Lost => Msg::key("kql_debugger.failure.lost"),
    }
}

/// A duration for the timing line: whole milliseconds under a second,
/// tenths of a second from there (`340 ms` / `1.2 s` in English). The unit
/// and its placement come from the catalog.
pub fn duration(ms: f64) -> Msg {
    if ms >= 1000.0 {
        Msg::key("kql_debugger.detail.duration_seconds")
            .with("value", format!("{:.1}", ms / 1000.0))
    } else {
        Msg::key("kql_debugger.detail.duration_milliseconds").with("value", ms.round() as u64)
    }
}

/// How a null cell reads in the What-if row differences.
pub fn null_cell() -> Msg {
    Msg::key("kql_debugger.what_if.null_cell")
}

/// The short provenance word beside a stage row's count.
pub fn provenance_word(p: Provenance) -> Msg {
    Msg::key(match p {
        Provenance::Exact => "kql_debugger.provenance.exact",
        Provenance::PreviewLowerBound => "kql_debugger.provenance.preview",
        Provenance::Metadata => "kql_debugger.provenance.metadata",
        Provenance::Unavailable => "kql_debugger.provenance.unavailable",
    })
}

/// The full count line of the stage detail.
pub fn provenance_detail(p: Provenance, rows: u64, limit: u32) -> Msg {
    let rows = crate::license::format_thousands(rows);
    match p {
        Provenance::Exact => Msg::key("kql_debugger.provenance.exact_detail").with("count", rows),
        Provenance::PreviewLowerBound => Msg::key("kql_debugger.provenance.preview_detail")
            .with("count", rows)
            .with("limit", limit),
        Provenance::Metadata => {
            Msg::key("kql_debugger.provenance.metadata_detail").with("count", rows)
        }
        Provenance::Unavailable => Msg::key("kql_debugger.provenance.unavailable_detail"),
    }
}

pub fn row_status(s: RowStatus) -> Msg {
    Msg::key(match s {
        RowStatus::Pending => "kql_debugger.status.pending",
        RowStatus::Queued => "kql_debugger.status.queued",
        RowStatus::Running => "kql_debugger.status.running",
        RowStatus::Ok => "kql_debugger.status.ok",
        RowStatus::Warning => "kql_debugger.status.warning",
        RowStatus::CountFailed => "kql_debugger.status.count_failed",
        RowStatus::Partial => "kql_debugger.status.partial",
        RowStatus::NeedsApproval => "kql_debugger.status.needs_approval",
        RowStatus::Refused => "kql_debugger.status.refused",
        RowStatus::Failed => "kql_debugger.status.failed",
        RowStatus::Canceled => "kql_debugger.status.canceled",
    })
}

/// Stage numbers are shown one-based.
pub fn notice(n: Notice) -> Msg {
    match n {
        Notice::RunAllCapped { first, last, total } => {
            Msg::key("kql_debugger.notice.run_all_capped")
                .with("first", first + 1)
                .with("last", last + 1)
                .with("total", total)
        }
        Notice::StoppedAtApproval { stage } => {
            Msg::key("kql_debugger.notice.stopped_at_approval").with("stage", stage + 1)
        }
        Notice::StoppedAtRefusal { stage } => {
            Msg::key("kql_debugger.notice.stopped_at_refusal").with("stage", stage + 1)
        }
        Notice::StoppedAfterFailure { stage } => {
            Msg::key("kql_debugger.notice.stopped_after_failure").with("stage", stage + 1)
        }
        Notice::StoppedAfterEmpty { stage } => {
            Msg::key("kql_debugger.notice.stopped_after_empty").with("stage", stage + 1)
        }
        Notice::StoppedByUser => Msg::key("kql_debugger.notice.stopped_by_user"),
    }
}

// ---- Lost Row Detective ---------------------------------------------------

pub fn presence_word(k: PresenceKind) -> Msg {
    Msg::key(match k {
        PresenceKind::Present => "kql_debugger.lost_row.presence_present",
        PresenceKind::Gone => "kql_debugger.lost_row.presence_gone",
        PresenceKind::Ambiguous => "kql_debugger.lost_row.presence_ambiguous",
        PresenceKind::NotChecked => "kql_debugger.lost_row.presence_not_checked",
    })
}

pub fn ambiguity(r: &AmbiguityReason) -> Msg {
    match r {
        AmbiguityReason::ProjectedOut => Msg::key("kql_debugger.lost_row.ambiguous_projected_out"),
        AmbiguityReason::ProjectedAway => {
            Msg::key("kql_debugger.lost_row.ambiguous_projected_away")
        }
        AmbiguityReason::Overwritten => Msg::key("kql_debugger.lost_row.ambiguous_overwritten"),
        AmbiguityReason::Aggregated => Msg::key("kql_debugger.lost_row.ambiguous_aggregated"),
        AmbiguityReason::Transformed => Msg::key("kql_debugger.lost_row.ambiguous_transformed"),
        AmbiguityReason::AfterEarlierAmbiguity { stage } => {
            Msg::key("kql_debugger.lost_row.ambiguous_after_earlier").with("stage", stage + 1)
        }
    }
}

/// The one-line reason under a stage's presence.
pub fn presence_detail(p: &Presence) -> Msg {
    match p {
        Presence::Present => Msg::key("kql_debugger.lost_row.detail_present"),
        Presence::Gone => Msg::key("kql_debugger.lost_row.detail_gone"),
        Presence::Ambiguous(r) => ambiguity(r),
        Presence::NotChecked(n) => match n {
            NotChecked::NotRun => Msg::key("kql_debugger.lost_row.not_checked_not_run"),
            NotChecked::AfterGone => Msg::key("kql_debugger.lost_row.not_checked_after_gone"),
            NotChecked::Refused(r) => request_refusal(r),
            NotChecked::NeedsApproval(a) => approval_reason(a),
            NotChecked::Presentation => Msg::key("kql_debugger.lost_row.not_checked_presentation"),
            NotChecked::NoOutput => Msg::key("kql_debugger.lost_row.not_checked_no_output"),
            NotChecked::Failed(f) => failure(f),
            NotChecked::Canceled => Msg::key("kql_debugger.lost_row.not_checked_canceled"),
        },
    }
}

/// Why the row fails the filter, in plain language. Values are KQL literal
/// text and go in as placeholders.
pub fn failure_reason(r: &FailureReason) -> Msg {
    match r {
        FailureReason::CaseMismatch {
            column,
            expected,
            actual,
        } => Msg::key("kql_debugger.evidence.case_mismatch")
            .with("column", column)
            .with("expected", expected)
            .with("actual", actual),
        FailureReason::NullFailsComparison { column } => {
            Msg::key("kql_debugger.evidence.null_fails").with("column", column)
        }
        FailureReason::TypeMismatch {
            column,
            expected,
            actual,
        } => Msg::key("kql_debugger.evidence.type_mismatch")
            .with("column", column)
            .with("expected", value_kind(*expected).render())
            .with("actual", value_kind(*actual).render()),
        FailureReason::ValueDiffers {
            column,
            expected,
            actual,
            ..
        } => Msg::key("kql_debugger.evidence.value_differs")
            .with("column", column)
            .with("expected", expected)
            .with("actual", actual),
        FailureReason::NotAWholeTerm {
            column,
            term,
            actual,
        } => Msg::key("kql_debugger.evidence.not_whole_term")
            .with("column", column)
            .with("term", term)
            .with("actual", actual),
        FailureReason::ExcludedValue { column, actual, .. } => {
            Msg::key("kql_debugger.evidence.excluded_value")
                .with("column", column)
                .with("actual", actual)
        }
        FailureReason::ExpectedNullOrEmpty { column, actual } => {
            Msg::key("kql_debugger.evidence.expected_null_or_empty")
                .with("column", column)
                .with("actual", actual)
        }
        FailureReason::EmptyValue { column } => {
            Msg::key("kql_debugger.evidence.empty_value").with("column", column)
        }
    }
}

pub fn value_kind(k: ValueKind) -> Msg {
    Msg::key(match k {
        ValueKind::String => "kql_debugger.evidence.kind_string",
        ValueKind::Number => "kql_debugger.evidence.kind_number",
        ValueKind::Bool => "kql_debugger.evidence.kind_bool",
        ValueKind::DateTime => "kql_debugger.evidence.kind_datetime",
    })
}

/// The evidence sentence (the predicate and stage text render separately,
/// in mono).
pub fn evidence(e: &Evidence) -> Msg {
    match e {
        Evidence::NotInSource => Msg::key("kql_debugger.evidence.not_in_source"),
        Evidence::Filter {
            verdict,
            last_present,
            ..
        } => match verdict {
            FilterVerdict::Fails { reason, .. } => failure_reason(reason),
            FilterVerdict::Passes => {
                Msg::key("kql_debugger.evidence.filter_passes").with("stage", last_present + 1)
            }
            FilterVerdict::Unknown => Msg::key("kql_debugger.evidence.filter_unknown"),
        },
        Evidence::FilterWithoutRow { .. } => Msg::key("kql_debugger.evidence.filter_without_row"),
        Evidence::Join { .. } => Msg::key("kql_debugger.evidence.join"),
        Evidence::Operator { .. } => Msg::key("kql_debugger.evidence.operator"),
    }
}

// ---- Join Detective ---------------------------------------------------------

pub fn probe_kind(k: JoinProbeKind) -> Msg {
    use JoinSide::{Left, Right};
    Msg::key(match k {
        JoinProbeKind::RowCount(Left) => "kql_debugger.join.probe_left_rows",
        JoinProbeKind::RowCount(Right) => "kql_debugger.join.probe_right_rows",
        JoinProbeKind::JoinedRowCount => "kql_debugger.join.probe_joined_rows",
        JoinProbeKind::KeyFrequency(Left) => "kql_debugger.join.probe_left_frequency",
        JoinProbeKind::KeyFrequency(Right) => "kql_debugger.join.probe_right_frequency",
        JoinProbeKind::UnmatchedSample(Left) => "kql_debugger.join.probe_left_unmatched",
        JoinProbeKind::UnmatchedSample(Right) => "kql_debugger.join.probe_right_unmatched",
        JoinProbeKind::NullOrEmptyKeys(Left) => "kql_debugger.join.probe_left_null_empty",
        JoinProbeKind::NullOrEmptyKeys(Right) => "kql_debugger.join.probe_right_null_empty",
        JoinProbeKind::CaseVariants(Left) => "kql_debugger.join.probe_left_case",
        JoinProbeKind::CaseVariants(Right) => "kql_debugger.join.probe_right_case",
    })
}

pub fn join_parse_error(e: &JoinParseError) -> Msg {
    match e {
        JoinParseError::StageOutOfRange | JoinParseError::NotAJoin => {
            Msg::key("kql_debugger.join.not_a_join")
        }
        JoinParseError::UnknownKind(kind) => {
            Msg::key("kql_debugger.join.unknown_kind").with("kind", kind)
        }
        JoinParseError::MissingRightSide => Msg::key("kql_debugger.join.missing_right"),
        JoinParseError::MissingOn => Msg::key("kql_debugger.join.missing_on"),
        JoinParseError::UnsupportedKeys => Msg::key("kql_debugger.join.unsupported_keys"),
    }
}

/// One line on what the applied kind does, for the two defaults.
pub fn kind_explanation(op: JoinOperator, kind: JoinKind) -> Option<Msg> {
    match (op, kind) {
        (JoinOperator::Join, JoinKind::InnerUnique) => {
            Some(Msg::key("kql_debugger.join.innerunique_explained"))
        }
        (JoinOperator::Lookup, JoinKind::LeftOuter) => {
            Some(Msg::key("kql_debugger.join.lookup_explained"))
        }
        _ => None,
    }
}

pub fn fix_title(f: &JoinFix) -> Msg {
    match f {
        JoinFix::ExplicitKind(kind) => {
            Msg::key("kql_debugger.join.fix_explicit_kind").with("kind", kind.keyword())
        }
        JoinFix::DedupRight { .. } => Msg::key("kql_debugger.join.fix_dedup_right"),
        JoinFix::LowercaseKeys => Msg::key("kql_debugger.join.fix_lowercase_keys"),
    }
}

// ---- What-if ---------------------------------------------------------------

pub fn fork_error(e: &ForkError) -> Msg {
    match e {
        ForkError::Plan(p) => plan_refusal_title(*p),
        ForkError::StageOutOfRange => Msg::key("kql_debugger.refusal.stage_out_of_range"),
        ForkError::Empty => Msg::key("kql_debugger.what_if.error_empty"),
        ForkError::MultipleStages => Msg::key("kql_debugger.what_if.error_multiple_stages"),
        ForkError::Semicolon => Msg::key("kql_debugger.what_if.error_semicolon"),
        ForkError::ManagementCommand => Msg::key("kql_debugger.what_if.error_management"),
        ForkError::Unlexable => Msg::key("kql_debugger.what_if.error_unlexable"),
        ForkError::Unbalanced => Msg::key("kql_debugger.what_if.error_unbalanced"),
    }
}

pub fn what_if_error(e: &WhatIfError) -> Msg {
    match e {
        WhatIfError::Fork(f) => fork_error(f),
        WhatIfError::Compare(CompareError::Original(r) | CompareError::Candidate(r)) => {
            request_refusal(r)
        }
        WhatIfError::Compare(CompareError::CandidateShape) => {
            Msg::key("kql_debugger.what_if.error_multiple_stages")
        }
        WhatIfError::NeedsApproval(reason) => approval_reason(reason),
    }
}

pub fn apply_error(e: &ApplyError) -> Msg {
    match e {
        ApplyError::StageChanged => Msg::key("kql_debugger.what_if.apply_stage_changed"),
        ApplyError::Fork(f) => fork_error(f),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_known(msg: &Msg) {
        assert!(
            sqlly_i18n::contains_key(msg.key),
            "missing catalog key {}",
            msg.key
        );
        let text = msg.render();
        assert!(
            !text.is_empty() && text != msg.key,
            "{} renders {text:?}",
            msg.key
        );
        assert!(
            !text.contains('{'),
            "{} left a placeholder: {text:?}",
            msg.key
        );
    }

    #[test]
    fn every_reason_and_state_has_words() {
        let mut all = Vec::new();
        for p in [
            PlanRefusal::ManagementCommand,
            PlanRefusal::NoTabularStatement,
        ] {
            all.push(plan_refusal_title(p));
            all.push(plan_refusal_body(p));
        }
        let refusals = [
            RefusalReason::MultipleOutputs,
            RefusalReason::SideEffectPlugin("python".into()),
            RefusalReason::AfterRender,
        ];
        let approvals = [
            ApprovalReason::ExternalData,
            ApprovalReason::ExternalTable,
            ApprovalReason::CrossCluster,
            ApprovalReason::UnknownPlugin("mystery".into()),
        ];
        all.extend(refusals.iter().map(refusal_reason));
        all.extend(approvals.iter().map(approval_reason));
        for w in [
            StageWarning::Nondeterministic(NondeterminismSource::Sample),
            StageWarning::Nondeterministic(NondeterminismSource::UnorderedTake),
            StageWarning::Nondeterministic(NondeterminismSource::RandomFunction),
            StageWarning::Nondeterministic(NondeterminismSource::ArbitraryAggregate),
            StageWarning::NoOutput,
            StageWarning::Presentation,
        ] {
            all.push(warning(&w));
        }
        for r in [
            Refusal::Plan(PlanRefusal::ManagementCommand),
            Refusal::StageOutOfRange,
            Refusal::Stage(RefusalReason::AfterRender),
            Refusal::NeedsApproval(ApprovalReason::CrossCluster),
            Refusal::InvalidQueryNow,
        ] {
            all.push(request_refusal(&r));
        }
        for f in [
            Failure::Server("boom".into()),
            Failure::Unreachable("timed out".into()),
            Failure::ClientTimeout { secs: 45 },
            Failure::NotConnected,
            Failure::Refused(Refusal::InvalidQueryNow),
            Failure::CountUnreadable,
        ] {
            all.push(failure(&f));
        }
        for p in [
            Provenance::Exact,
            Provenance::PreviewLowerBound,
            Provenance::Metadata,
            Provenance::Unavailable,
        ] {
            all.push(provenance_word(p));
            all.push(provenance_detail(p, 1234, 200));
        }
        all.extend(RowStatus::ALL.into_iter().map(row_status));
        for n in [
            Notice::RunAllCapped {
                first: 0,
                last: 4,
                total: 9,
            },
            Notice::StoppedAtApproval { stage: 1 },
            Notice::StoppedAtRefusal { stage: 1 },
            Notice::StoppedAfterFailure { stage: 1 },
            Notice::StoppedAfterEmpty { stage: 1 },
            Notice::StoppedByUser,
        ] {
            all.push(notice(n));
        }
        all.extend(detective_messages());
        for msg in &all {
            assert_known(msg);
        }
        // Distinct situations never share one sentence.
        let refusal_keys: std::collections::HashSet<_> =
            refusals.iter().map(|r| refusal_reason(r).key).collect();
        assert_eq!(refusal_keys.len(), refusals.len());
    }

    #[test]
    fn preview_counts_say_preview_and_their_limit() {
        let text = provenance_detail(Provenance::PreviewLowerBound, 200, 200).render();
        assert!(text.contains("200"));
        assert_eq!(
            provenance_detail(Provenance::PreviewLowerBound, 12, 200).args,
            vec![("count", "12".to_string()), ("limit", "200".to_string())]
        );
        assert_eq!(
            notice(Notice::StoppedByUser).key,
            "kql_debugger.notice.stopped_by_user"
        );
    }

    fn detective_messages() -> Vec<Msg> {
        use sqlly_lang::kql::lost_row::PredicateOp;
        let mut all = Vec::new();
        for k in [
            PresenceKind::Present,
            PresenceKind::Gone,
            PresenceKind::Ambiguous,
            PresenceKind::NotChecked,
        ] {
            all.push(presence_word(k));
        }
        let presences = [
            Presence::Present,
            Presence::Gone,
            Presence::Ambiguous(AmbiguityReason::ProjectedOut),
            Presence::Ambiguous(AmbiguityReason::ProjectedAway),
            Presence::Ambiguous(AmbiguityReason::Overwritten),
            Presence::Ambiguous(AmbiguityReason::Aggregated),
            Presence::Ambiguous(AmbiguityReason::Transformed),
            Presence::Ambiguous(AmbiguityReason::AfterEarlierAmbiguity { stage: 2 }),
            Presence::NotChecked(NotChecked::NotRun),
            Presence::NotChecked(NotChecked::AfterGone),
            Presence::NotChecked(NotChecked::Refused(Refusal::InvalidQueryNow)),
            Presence::NotChecked(NotChecked::NeedsApproval(ApprovalReason::CrossCluster)),
            Presence::NotChecked(NotChecked::Presentation),
            Presence::NotChecked(NotChecked::NoOutput),
            Presence::NotChecked(NotChecked::Failed(Failure::NotConnected)),
            Presence::NotChecked(NotChecked::Canceled),
        ];
        all.extend(presences.iter().map(presence_detail));
        let c = || "Severity".to_string();
        let reasons = [
            FailureReason::CaseMismatch {
                column: c(),
                expected: "\"Error\"".into(),
                actual: "\"error\"".into(),
            },
            FailureReason::NullFailsComparison { column: c() },
            FailureReason::TypeMismatch {
                column: c(),
                expected: ValueKind::Number,
                actual: ValueKind::String,
            },
            FailureReason::ValueDiffers {
                column: c(),
                op: PredicateOp::Greater,
                expected: "3".into(),
                actual: "1".into(),
            },
            FailureReason::NotAWholeTerm {
                column: c(),
                term: "err".into(),
                actual: "\"error\"".into(),
            },
            FailureReason::ExcludedValue {
                column: c(),
                op: PredicateOp::NotEqual,
                actual: "1".into(),
            },
            FailureReason::ExpectedNullOrEmpty {
                column: c(),
                actual: "1".into(),
            },
            FailureReason::EmptyValue { column: c() },
        ];
        all.extend(reasons.iter().map(failure_reason));
        for k in [
            ValueKind::String,
            ValueKind::Number,
            ValueKind::Bool,
            ValueKind::DateTime,
        ] {
            all.push(value_kind(k));
        }
        for e in [
            Evidence::NotInSource,
            Evidence::Filter {
                predicate: "a > 1".into(),
                last_present: 1,
                verdict: FilterVerdict::Passes,
            },
            Evidence::Filter {
                predicate: "a > 1".into(),
                last_present: 1,
                verdict: FilterVerdict::Unknown,
            },
            Evidence::FilterWithoutRow {
                predicate: "a > 1".into(),
            },
            Evidence::Join {
                stage_text: "join (U) on Id".into(),
            },
            Evidence::Operator {
                stage_text: "take 5".into(),
            },
        ] {
            all.push(evidence(&e));
        }
        use JoinSide::{Left, Right};
        for k in [
            JoinProbeKind::RowCount(Left),
            JoinProbeKind::RowCount(Right),
            JoinProbeKind::JoinedRowCount,
            JoinProbeKind::KeyFrequency(Left),
            JoinProbeKind::KeyFrequency(Right),
            JoinProbeKind::UnmatchedSample(Left),
            JoinProbeKind::UnmatchedSample(Right),
            JoinProbeKind::NullOrEmptyKeys(Left),
            JoinProbeKind::NullOrEmptyKeys(Right),
            JoinProbeKind::CaseVariants(Left),
            JoinProbeKind::CaseVariants(Right),
        ] {
            all.push(probe_kind(k));
        }
        for e in [
            JoinParseError::NotAJoin,
            JoinParseError::UnknownKind("weird".into()),
            JoinParseError::MissingRightSide,
            JoinParseError::MissingOn,
            JoinParseError::UnsupportedKeys,
        ] {
            all.push(join_parse_error(&e));
        }
        all.extend(kind_explanation(JoinOperator::Join, JoinKind::InnerUnique));
        all.extend(kind_explanation(JoinOperator::Lookup, JoinKind::LeftOuter));
        for f in [
            JoinFix::ExplicitKind(JoinKind::Inner),
            JoinFix::DedupRight { order_column: None },
            JoinFix::LowercaseKeys,
        ] {
            all.push(fix_title(&f));
        }
        for e in [
            ForkError::Empty,
            ForkError::MultipleStages,
            ForkError::Semicolon,
            ForkError::ManagementCommand,
            ForkError::Unlexable,
            ForkError::Unbalanced,
            ForkError::StageOutOfRange,
        ] {
            all.push(fork_error(&e));
        }
        all.push(what_if_error(&WhatIfError::Compare(
            CompareError::CandidateShape,
        )));
        all.push(apply_error(&ApplyError::StageChanged));
        all.push(failure(&Failure::Lost));
        all.push(duration(340.4));
        all.push(duration(1234.0));
        all.push(null_cell());
        all.push(what_if_error(&WhatIfError::NeedsApproval(
            ApprovalReason::CrossCluster,
        )));
        all
    }
}
