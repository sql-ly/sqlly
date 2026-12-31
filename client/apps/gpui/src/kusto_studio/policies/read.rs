//! Reads for the governance sections. An ordinary read cuts a long cell at
//! 8 KiB, and a policy cut short must never be shown, compared or scripted
//! as if it were whole. These ask for full values, and anything that still
//! arrives incomplete marks the whole table truncated, which every parser
//! in `sqlly_kusto` answers with "could not be read".

use std::sync::Arc;

use gpui::{Context, Entity};
use sqlly_core::ConnectionProfile;
use sqlly_datatable::SqllyDataTable;
use sqlly_kusto::RawTable;
use sqlly_kusto::policies::{State, Unreadable};
use sqlly_services::{QueryEvent, QueryExecutor};
use tokio_util::sync::CancellationToken;

use super::super::StudioContext;
use super::super::kit::{self, Load};
use crate::extent_xray::model::{FetchError, classify_error};
use crate::localization;

const ROW_BUFFER: usize = 64;

/// Stops its read when dropped.
pub struct Guard(CancellationToken);

impl Drop for Guard {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Run a read with whole cell values and hand the first result set to
/// `done`. A command that changes anything is refused without being sent.
#[must_use]
pub fn run_full<V: 'static>(
    ctx: &StudioContext,
    command: impl Into<String>,
    cx: &mut Context<V>,
    done: impl FnOnce(&mut V, Result<RawTable, FetchError>, &mut Context<V>) + 'static,
) -> Guard {
    let command = command.into();
    let cancel = CancellationToken::new();
    let refused = sqlly_intel::query::safety::kusto::first_non_read(&command).is_some();
    let task = (!refused).then(|| {
        crate::tokio_handle().spawn(fetch(
            ctx.executor.clone(),
            ctx.profile.clone(),
            command,
            cancel.clone(),
        ))
    });
    let guard = Guard(cancel.clone());
    cx.spawn(async move |this, cx| {
        let result = match task {
            Some(task) => task
                .await
                .unwrap_or_else(|e| Err(FetchError::Failed(e.to_string()))),
            None => Err(FetchError::Failed(String::new())),
        };
        if cancel.is_cancelled() {
            return;
        }
        let _ = this.update(cx, |this, cx| {
            done(this, result, cx);
            cx.notify();
        });
    })
    .detach();
    guard
}

async fn fetch(
    executor: Arc<dyn QueryExecutor>,
    profile: ConnectionProfile,
    command: String,
    cancel: CancellationToken,
) -> Result<RawTable, FetchError> {
    let stopped = || Err(FetchError::Failed(String::new()));
    let mut handle = tokio::select! {
        biased;
        _ = cancel.cancelled() => return stopped(),
        handle = executor.execute_full_values(&profile, None, &command, ROW_BUFFER) => {
            handle.map_err(|e| classify_error(&e.to_string()))?
        }
    };
    let mut table = RawTable::default();
    loop {
        let event = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                let _ = executor.cancel(&handle.task_id).await;
                return stopped();
            }
            event = handle.events.recv() => event,
        };
        match event {
            Some(QueryEvent::ResultSet { index: 0, columns }) => table.columns = columns,
            Some(QueryEvent::Rows { index: 0, rows }) => {
                let room = kit::ROW_CAP.saturating_sub(table.rows.len());
                table.truncated |= rows.len() > room;
                table.rows.extend(rows.into_iter().take(room));
            }
            // An executor that cannot send whole values cuts cells or keeps
            // rows back in a file. Either way this is not the full answer.
            Some(QueryEvent::TruncatedCells { index: 0, cells }) if !cells.is_empty() => {
                table.truncated = true;
            }
            Some(QueryEvent::SpillWindow { index: 0, .. }) => table.truncated = true,
            Some(QueryEvent::Error { message }) => return Err(classify_error(&message)),
            Some(QueryEvent::Cancelled) => return stopped(),
            Some(QueryEvent::Completed { .. }) => return Ok(table),
            Some(_) => {}
            None => {
                return Err(FetchError::Failed(localization::text(
                    "kusto_studio.shared.ended_early",
                )));
            }
        }
    }
}

/// A read as one policy's state.
pub fn policy_state(result: Result<RawTable, FetchError>) -> State {
    match result {
        Ok(table) => State::from_table(&table),
        Err(error) => State::Unreadable(match error {
            FetchError::Denied(m) => Unreadable::Denied(m),
            FetchError::Unsupported(m) => Unreadable::Unsupported(m),
            FetchError::Failed(m) => Unreadable::Failed(m),
        }),
    }
}

/// One read and the grid that shows it.
#[derive(Default)]
pub struct Table {
    pub load: Load<RawTable>,
    pub grid: Option<Entity<SqllyDataTable>>,
    guard: Option<Guard>,
}

impl Table {
    /// Start the read; `at` finds this table again in the view.
    pub fn start<V: 'static>(
        ctx: &StudioContext,
        command: impl Into<String>,
        cx: &mut Context<V>,
        at: impl FnOnce(&mut V) -> Option<&mut Self> + 'static,
    ) -> Self {
        let guard = run_full(ctx, command, cx, |this, result, cx| {
            let grid = result.as_ref().ok().and_then(|t| kit::grid(t, cx));
            if let Some(table) = at(this) {
                table.guard = None;
                table.grid = grid;
                table.load = match result {
                    Ok(table) => Load::Ready(table),
                    Err(error) => Load::Error(error),
                };
            }
        });
        Self {
            load: Load::Loading,
            grid: None,
            guard: Some(guard),
        }
    }
}
