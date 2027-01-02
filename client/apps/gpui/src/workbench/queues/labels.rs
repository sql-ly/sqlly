//! The words for what `redis_queues` finds. Every key is a literal, so the
//! catalog coverage test sees it.

use chrono::{Local, SecondsFormat};
use sqlly_services::redis_queues::vector::VectorError;
use sqlly_services::redis_queues::{Action, Fact, Outcome, Payload, Refusal, State, Value};
use sqlly_services::tool_read::ReadError;

use crate::localization::{count, format, text};

pub fn state(state: State) -> String {
    text(match state {
        State::Waiting => "workbench.queues.state_waiting",
        State::Paused => "workbench.queues.state_paused",
        State::Prioritized => "workbench.queues.state_prioritized",
        State::Active => "workbench.queues.state_active",
        State::Stalled => "workbench.queues.state_stalled",
        State::Delayed => "workbench.queues.state_delayed",
        State::WaitingChildren => "workbench.queues.state_waiting_children",
        State::Retrying => "workbench.queues.state_retrying",
        State::Failed => "workbench.queues.state_failed",
        State::Dead => "workbench.queues.state_dead",
        State::Completed => "workbench.queues.state_completed",
        State::Deferred => "workbench.queues.state_deferred",
        State::Canceled => "workbench.queues.state_canceled",
    })
}

pub fn action(action: Action) -> String {
    text(match action {
        Action::Retry => "workbench.queues.action_retry",
        Action::Promote => "workbench.queues.action_promote",
        Action::Remove => "workbench.queues.action_remove",
        Action::Drain => "workbench.queues.action_drain",
    })
}

pub fn refusal(refusal: Refusal) -> String {
    text(match refusal {
        Refusal::NotHere => "workbench.queues.refused_not_here",
        Refusal::NotTried => "workbench.queues.refused_not_tried",
        Refusal::UnknownVersion => "workbench.queues.refused_unknown_version",
        Refusal::NotAtomic => "workbench.queues.refused_not_atomic",
        Refusal::NoMessage => "workbench.queues.refused_no_message",
        Refusal::HeldByWorker => "workbench.queues.refused_held_by_worker",
        Refusal::UniqueLock => "workbench.queues.refused_unique_lock",
        Refusal::Unreadable => "workbench.queues.refused_unreadable",
    })
}

pub fn outcome(outcome: Outcome, jobs: usize) -> String {
    let jobs = [("count", count(jobs))];
    match outcome {
        Outcome::Done => format("workbench.queues.outcome_done", &jobs),
        Outcome::NotFound => format("workbench.queues.outcome_not_found", &jobs),
        Outcome::Locked => format("workbench.queues.outcome_locked", &jobs),
        Outcome::Scheduled => format("workbench.queues.outcome_scheduled", &jobs),
        Outcome::LayoutChanged => format("workbench.queues.outcome_layout_changed", &jobs),
        Outcome::Linked => format("workbench.queues.outcome_linked", &jobs),
        Outcome::Unclear => format("workbench.queues.outcome_unclear", &jobs),
    }
}

pub fn fact(fact: Fact) -> String {
    text(match fact {
        Fact::Created => "workbench.queues.fact_created",
        Fact::Enqueued => "workbench.queues.fact_enqueued",
        Fact::Started => "workbench.queues.fact_started",
        Fact::Finished => "workbench.queues.fact_finished",
        Fact::Due => "workbench.queues.fact_due",
        Fact::Attempts => "workbench.queues.fact_attempts",
        Fact::Priority => "workbench.queues.fact_priority",
        Fact::Worker => "workbench.queues.fact_worker",
        Fact::Parent => "workbench.queues.fact_parent",
        Fact::Status => "workbench.queues.fact_status",
        Fact::Origin => "workbench.queues.fact_origin",
        Fact::Protocol => "workbench.queues.fact_protocol",
    })
}

pub fn value(value: &Value) -> String {
    match value {
        Value::Text(text) => text.clone(),
        Value::Time(ms) => chrono::DateTime::from_timestamp_millis(*ms)
            .map(|at| {
                at.with_timezone(&Local)
                    .to_rfc3339_opts(SecondsFormat::Millis, false)
            })
            .unwrap_or_else(|| ms.to_string()),
    }
}

/// Why a payload has no text to show.
pub fn no_text(payload: &Payload) -> String {
    match payload {
        Payload::Pickle(bytes) => format(
            "workbench.queues.payload_pickle",
            &[("bytes", count(*bytes))],
        ),
        Payload::Binary(bytes) => format(
            "workbench.queues.payload_binary",
            &[("bytes", count(*bytes))],
        ),
        Payload::TooLarge(bytes) => format(
            "workbench.queues.payload_too_large",
            &[("bytes", count(*bytes))],
        ),
        Payload::None | Payload::Json(_) | Payload::Text(_) => {
            text("workbench.queues.payload_none")
        }
    }
}

/// What is wrong with a vector, or the read error behind it.
pub fn vector_error(error: &VectorError) -> Result<String, &ReadError> {
    Ok(match error {
        VectorError::NotNumbers => text("workbench.queues.vector_not_numbers"),
        VectorError::Dimensions { want, got } => format(
            "workbench.queues.vector_dimensions",
            &[("want", count(*want)), ("got", count(*got))],
        ),
        VectorError::DataType(name) => {
            format("workbench.queues.vector_data_type", &[("type", name)])
        }
        VectorError::NoVector => text("workbench.queues.vector_none"),
        VectorError::Read(error) => return Err(error),
    })
}
