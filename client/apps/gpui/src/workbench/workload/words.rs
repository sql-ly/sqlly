//! Values of the workload service in the interface language.

use chrono::{DateTime, Local, Utc};
use sqlly_services::tool_read::ReadError;
use sqlly_services::workload::capture::{CaptureError, Origin};
use sqlly_services::workload::locks::Outcome;
use sqlly_services::workload::period::Span;
use sqlly_services::workload::regression::PlanKnowledge;
use sqlly_services::workload::snapshot::{RankBy, Window};

use crate::localization::{format, text};

pub fn span(span: Span) -> String {
    text(match span {
        Span::Hour => "workbench.workload.span_hour",
        Span::Day => "workbench.workload.span_day",
        Span::Week => "workbench.workload.span_week",
        Span::All => "workbench.workload.span_all",
    })
}

pub fn rank_by(by: RankBy) -> String {
    text(match by {
        RankBy::Time => "workbench.workload.by_time",
        RankBy::Calls => "workbench.workload.by_calls",
        RankBy::Rows => "workbench.workload.by_rows",
        RankBy::CacheHit => "workbench.workload.by_cache_hit",
    })
}

pub fn time(time: DateTime<Utc>) -> String {
    time.with_timezone(&Local)
        .format("%Y-%m-%d %H:%M")
        .to_string()
}

pub fn window(window: &Window) -> String {
    match window {
        Window::Between(from, to) => format(
            "workbench.workload.window_between",
            &[("from", time(*from)), ("to", time(*to))],
        ),
        Window::SinceReset(from) => format(
            "workbench.workload.window_since_reset",
            &[("from", time(*from))],
        ),
        Window::SinceUnknown => text("workbench.workload.window_unknown"),
    }
}

pub fn origin(origin: Origin) -> String {
    text(match origin {
        Origin::Stored => "workbench.workload.origin_stored",
        Origin::Generic => "workbench.workload.origin_generic",
        Origin::Sample => "workbench.workload.origin_sample",
        Origin::Estimated => "workbench.workload.origin_estimated",
        Origin::Measured => "workbench.workload.origin_measured",
    })
}

pub fn capture_error(error: &CaptureError) -> String {
    match error {
        CaptureError::TextHidden => text("workbench.workload.plan_text_hidden"),
        CaptureError::NeedsValues => text("workbench.workload.plan_needs_values"),
        CaptureError::SampleCutOff => text("workbench.workload.plan_sample_cut"),
        CaptureError::NotPlannable => text("workbench.workload.plan_not_plannable"),
        CaptureError::Gone => text("workbench.workload.plan_gone"),
        CaptureError::NotARead => text("workbench.workload.measure_not_a_read"),
        CaptureError::CannotMeasure => text("workbench.workload.measure_unsupported"),
        CaptureError::Unreadable(why) => {
            format("workbench.workload.plan_unreadable", &[("reason", why)])
        }
        CaptureError::Read(error) => super::failure(error),
    }
}

pub fn plan_knowledge(plan: PlanKnowledge) -> String {
    text(match plan {
        PlanKnowledge::Changed => "workbench.workload.plan_changed",
        PlanKnowledge::Same => "workbench.workload.plan_same",
        PlanKnowledge::Unknown => "workbench.workload.plan_not_known",
    })
}

pub fn outcome(outcome: Outcome, session: i64) -> String {
    let key = match outcome {
        Outcome::Ended => "workbench.workload.end_done",
        Outcome::Ending => "workbench.workload.end_rolling_back",
        Outcome::AlreadyGone => "workbench.workload.end_already_gone",
        Outcome::Replaced => "workbench.workload.end_replaced",
        Outcome::NoLongerBlocking => "workbench.workload.end_not_blocking",
        Outcome::Refused => "workbench.workload.end_refused",
    };
    format(key, &[("session", session)])
}

/// What came of ending a session, and whether the audit trail knows of it.
pub fn ended(
    result: &Result<Outcome, ReadError>,
    unrecorded: Option<String>,
    unsure: bool,
    session: i64,
) -> String {
    let mut lines = match result {
        Ok(done) => outcome(*done, session),
        Err(error) => super::failure(error),
    };
    if unsure {
        lines.push('\n');
        lines.push_str(&text("workbench.workload.end_unsure"));
    }
    if let Some(reason) = unrecorded {
        lines.push('\n');
        lines.push_str(&format(
            "workbench.workload.end_not_recorded",
            &[("reason", reason)],
        ));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lost_answer_asks_to_check() {
        let lost = Err(ReadError::EndedEarly);
        let unsure = text("workbench.workload.end_unsure");
        assert!(ended(&lost, None, true, 7).ends_with(&unsure));
        assert!(!ended(&lost, None, false, 7).contains(&unsure));
    }

    #[test]
    fn a_session_ended_without_a_record_says_both() {
        let reason = Some("disk full".to_string());
        let said = ended(&Ok(Outcome::Ended), reason, false, 7);
        assert!(said.starts_with(&outcome(Outcome::Ended, 7)));
        assert_eq!(said.lines().count(), 2);
        assert_eq!(
            ended(&Ok(Outcome::Ended), None, false, 7).lines().count(),
            1
        );
    }
}
