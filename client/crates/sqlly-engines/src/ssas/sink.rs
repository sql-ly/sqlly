//! Where result rows go: to the grid as they arrive, or into memory for the
//! driver's own metadata reads.

use std::time::Instant;

use sqlly_core::{CellValue, MaterializedResultSet, ResultColumn, StudioError, StudioResult};
use tokio_util::sync::CancellationToken;

use crate::driver::QueryStreamer;

/// The driver's own reads are held in memory. Storage has a row per column,
/// partition and segment, so this is far above any real model.
const MAX_COLLECTED_ROWS: usize = 2_000_000;
/// And the memory those rows may take.
const MAX_COLLECTED_BYTES: usize = 512 * 1024 * 1024;
/// More columns than any result a person reads. A reply can name columns by
/// the million, and every row, even an empty one, takes room for all of them.
pub(super) const MAX_COLUMNS: usize = 4_096;
/// Rows this wide go to the grid one at a time, so a batch stays small.
const WIDE_ROW: usize = 512;
/// The driver's own notes, which are read by a person.
const MAX_NOTES: usize = 1_000;

pub(super) fn too_many_columns() -> StudioError {
    StudioError::QueryExecution(format!(
        "the result has more than {MAX_COLUMNS} columns, the most SQLLY reads. Ask for fewer columns"
    ))
}

/// What a row takes in memory.
fn row_bytes(cells: &[CellValue]) -> usize {
    std::mem::size_of_val(cells)
        + cells
            .iter()
            .map(|cell| match cell {
                CellValue::String(text) => text.len(),
                CellValue::Bytes(bytes) => bytes.len(),
                _ => 0,
            })
            .sum::<usize>()
}

pub(super) enum Sink<'a, 'b> {
    Stream(&'a mut QueryStreamer<'b>),
    Collect {
        sets: &'a mut Vec<MaterializedResultSet>,
        notes: &'a mut Vec<String>,
        /// Memory taken by the rows so far.
        bytes: usize,
    },
}

impl<'a> Sink<'a, '_> {
    pub fn collect(
        sets: &'a mut Vec<MaterializedResultSet>,
        notes: &'a mut Vec<String>,
    ) -> Sink<'a, 'a> {
        Sink::Collect {
            sets,
            notes,
            bytes: 0,
        }
    }
}

impl Sink<'_, '_> {
    pub async fn begin(&mut self, columns: Vec<ResultColumn>) -> StudioResult<()> {
        if columns.len() > MAX_COLUMNS {
            return Err(too_many_columns());
        }
        match self {
            Sink::Stream(streamer) => streamer.begin_result_set(columns).await,
            Sink::Collect { sets, .. } => {
                sets.push(MaterializedResultSet {
                    columns,
                    rows: Vec::new(),
                });
                Ok(())
            }
        }
    }

    /// `false` when nobody is reading any more.
    pub async fn push(&mut self, cells: Vec<CellValue>) -> StudioResult<bool> {
        match self {
            Sink::Stream(streamer) => {
                let wide = cells.len() > WIDE_ROW;
                let reading = streamer.push_row(cells).await?;
                if wide {
                    streamer.flush_now().await;
                }
                Ok(reading)
            }
            Sink::Collect { sets, bytes, .. } => {
                if let Some(set) = sets.last_mut() {
                    if set.rows.len() >= MAX_COLLECTED_ROWS {
                        return Err(StudioError::QueryExecution(format!(
                            "stopped after {MAX_COLLECTED_ROWS} rows, the most SQLLY holds in memory for this"
                        )));
                    }
                    *bytes = bytes.saturating_add(row_bytes(&cells));
                    if *bytes > MAX_COLLECTED_BYTES {
                        return Err(StudioError::QueryExecution(format!(
                            "stopped after {} MB of rows, the most SQLLY holds in memory for this",
                            MAX_COLLECTED_BYTES / (1024 * 1024)
                        )));
                    }
                    set.rows.push(cells);
                }
                Ok(true)
            }
        }
    }

    pub fn message(&mut self, text: String) -> StudioResult<()> {
        match self {
            Sink::Stream(streamer) => streamer.message(text),
            Sink::Collect { notes, .. } => {
                if notes.len() < MAX_NOTES {
                    notes.push(text);
                }
                Ok(())
            }
        }
    }

    /// Wait for `work`, handing buffered rows to the grid when they are due
    /// and giving up as soon as the run is cancelled.
    pub async fn wait<T>(
        &mut self,
        cancel: &CancellationToken,
        work: impl Future<Output = T>,
    ) -> StudioResult<T> {
        tokio::pin!(work);
        loop {
            let due = match self {
                Sink::Stream(streamer) => streamer.pending_flush_deadline(),
                Sink::Collect { .. } => None,
            };
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(StudioError::QueryCancelled),
                done = &mut work => return Ok(done),
                _ = until(due) => {
                    if let Sink::Stream(streamer) = self {
                        streamer.flush_now().await;
                    }
                }
            }
        }
    }
}

async fn until(deadline: Option<Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(tokio::time::Instant::from_std(at)).await,
        None => std::future::pending().await,
    }
}

/// `[Total]` is how both protocols name a column the query made up; the grid
/// shows `Total`. Anything longer (`Sales[Amount]`, `[Measures].[Total]`) is
/// left as it is.
pub(super) fn column_label(name: &str) -> String {
    name.strip_prefix('[')
        .and_then(|n| n.strip_suffix(']'))
        .filter(|n| !n.is_empty() && !n.replace("]]", "").contains(['[', ']']))
        .map_or_else(|| name.to_string(), |n| n.replace("]]", "]"))
}
