//! Runs one msdb read for the pane. Unlike the shared tool query it asks for
//! whole values (a step's command and a job message must not be cut), and it
//! can answer from msdb's `sp_help_` procedures when the login may not read
//! the tables, which is how the SQLAgent roles are set up.

use std::collections::HashSet;

use sqlly_core::ConnectionProfile;
use sqlly_services::{QueryEvent, Services};

use crate::tool_dialog::{ToolDialogContext, ToolQuerySet, run_async_service};

#[derive(Clone, Debug, Default)]
pub(super) struct AgentOutcome {
    pub sets: Vec<ToolQuerySet>,
    pub error: Option<String>,
    /// Rows of the first set that hold a shortened value.
    pub cut_rows: HashSet<usize>,
    /// The rows came from the `sp_help_` procedures.
    pub through_procedures: bool,
}

pub(super) struct AgentRead {
    pub sql: String,
    /// The same view through msdb's procedures, tried when `sql` fails.
    pub procedure: Option<String>,
    /// Rows kept per result set.
    pub row_cap: usize,
}

async fn collect(
    services: &Services,
    profile: &ConnectionProfile,
    sql: &str,
    row_cap: usize,
) -> AgentOutcome {
    let mut outcome = AgentOutcome::default();
    let mut handle = match services
        .queries
        .execute_full_values(profile, None, sql, 256)
        .await
    {
        Ok(handle) => handle,
        Err(error) => {
            outcome.error = Some(error.to_string());
            return outcome;
        }
    };
    loop {
        match handle.events.recv().await.unwrap_or(QueryEvent::Cancelled) {
            QueryEvent::ResultSet { index, columns } => {
                if outcome.sets.len() <= index {
                    outcome.sets.resize_with(index + 1, ToolQuerySet::default);
                }
                outcome.sets[index].columns = columns;
            }
            QueryEvent::Rows { index, rows } => {
                if outcome.sets.len() <= index {
                    outcome.sets.resize_with(index + 1, ToolQuerySet::default);
                }
                let set = &mut outcome.sets[index];
                let room = row_cap.saturating_sub(set.rows.len());
                set.rows.extend(rows.into_iter().take(room));
            }
            QueryEvent::TruncatedCells { index: 0, cells } => {
                outcome.cut_rows.extend(cells.iter().map(|cell| cell.row));
            }
            QueryEvent::Error { message } => outcome.error = Some(message),
            QueryEvent::Completed { .. } => break,
            QueryEvent::Cancelled => {
                outcome
                    .error
                    .get_or_insert_with(|| sqlly_services::query::STOPPED_EARLY.to_string());
                break;
            }
            _ => {}
        }
    }
    outcome
}

async fn read(services: Services, profile: ConnectionProfile, read: AgentRead) -> AgentOutcome {
    let direct = collect(&services, &profile, &read.sql, read.row_cap).await;
    if direct.error.is_none() {
        return direct;
    }
    let Some(procedure) = read.procedure else {
        return direct;
    };
    let mut second = collect(&services, &profile, &procedure, read.row_cap).await;
    if second.error.is_none() && second.sets.iter().any(|set| !set.columns.is_empty()) {
        second.through_procedures = true;
        second
    } else {
        // The first error names what the login is missing.
        direct
    }
}

pub(super) fn run<V: 'static>(
    context: &ToolDialogContext,
    request: AgentRead,
    cx: &mut gpui::Context<V>,
    on_done: impl FnOnce(&mut V, AgentOutcome, &mut gpui::Context<V>) + 'static,
) {
    let services = context.services.clone();
    let profile = context.profile.clone();
    run_async_service(
        cx,
        async move { read(services, profile, request).await },
        on_done,
    );
}
