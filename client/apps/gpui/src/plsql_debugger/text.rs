//! The panel's words for engine values.

use sqlly_engines::oracle::debug::{BreakpointStatus, DebugValue, StopReason};

use super::model::{Outcome, Phase, VariableRow};
use crate::localization::{format, text};

pub fn value(value: &DebugValue) -> String {
    match value {
        DebugValue::Text { text: t, truncated } if *truncated => {
            format("plsql_debugger.variable_value.truncated", &[("text", t)])
        }
        DebugValue::Text { text, .. } => text.clone(),
        DebugValue::Null => "NULL".to_string(),
        DebugValue::Collection { count, indexes } => {
            if indexes.is_empty() {
                return format(
                    "plsql_debugger.variable_value.collection_count",
                    &[("count", count.to_string())],
                );
            }
            let mut listed: Vec<String> = indexes.iter().take(8).map(i64::to_string).collect();
            if indexes.len() > listed.len() {
                listed.push("…".to_string());
            }
            format(
                "plsql_debugger.variable_value.collection",
                &[("count", count.to_string()), ("indexes", listed.join(", "))],
            )
        }
        DebugValue::Unavailable => text("plsql_debugger.variable_value.unavailable"),
        DebugValue::Unreadable(_) => text("plsql_debugger.variable_value.unreadable"),
    }
}

/// A row's value. A watch that finds nothing says what a package variable
/// needs, because Oracle gives the same answer for that as for a typo.
pub fn row_value(row: &VariableRow) -> String {
    if row.watched && row.value == DebugValue::Unavailable {
        return text("plsql_debugger.variable_value.watch_unavailable");
    }
    value(&row.value)
}

/// Whether the value is Oracle's own text rather than our words about it.
pub fn is_plain(value: &DebugValue) -> bool {
    matches!(value, DebugValue::Text { .. })
}

pub fn breakpoint(status: Option<BreakpointStatus>) -> String {
    match status {
        None => text("plsql_debugger.breakpoint.waiting"),
        Some(BreakpointStatus::Set) => text("plsql_debugger.breakpoint.set"),
        Some(BreakpointStatus::NoCodeOnLine) => text("plsql_debugger.breakpoint.no_code"),
        Some(BreakpointStatus::NotCompiledForDebug) => {
            text("plsql_debugger.breakpoint.no_debug_info")
        }
        Some(BreakpointStatus::Rejected(code)) => format(
            "plsql_debugger.breakpoint.rejected",
            &[("code", code.to_string())],
        ),
    }
}

pub fn stop(reason: StopReason) -> String {
    match reason {
        StopReason::Breakpoint => text("plsql_debugger.status.breakpoint"),
        StopReason::Step => text("plsql_debugger.status.paused"),
        StopReason::Exception(code) => format(
            "plsql_debugger.status.exception",
            &[("code", format!("ORA-{code:05}"))],
        ),
    }
}

pub fn phase(phase: Phase) -> String {
    text(match phase {
        Phase::Idle => "plsql_debugger.status.idle",
        Phase::Starting => "plsql_debugger.status.starting",
        Phase::Running => "plsql_debugger.status.running",
        Phase::Paused => "plsql_debugger.status.paused",
        Phase::Deciding => "plsql_debugger.status.deciding",
    })
}

/// How the run ended. After a rollback it also says what a rollback cannot
/// reach: work the program committed itself.
pub fn outcome(outcome: &Outcome, transaction_ended: bool) -> String {
    let ended = match outcome {
        Outcome::Committed => return text("plsql_debugger.outcome.committed"),
        Outcome::RolledBack => text("plsql_debugger.outcome.rolled_back"),
        Outcome::Stopped => text("plsql_debugger.outcome.stopped"),
        Outcome::Failed(error) => format("plsql_debugger.outcome.failed", &[("error", error)]),
    };
    let beyond = text(if transaction_ended {
        "plsql_debugger.outcome.transaction_ended"
    } else {
        "plsql_debugger.outcome.own_commits"
    });
    format!("{ended}\n{beyond}")
}
