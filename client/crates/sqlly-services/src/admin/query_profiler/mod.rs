//! Live query profiler for SQL Server and Azure SQL, built on Extended Events.
//!
//! A capture runs on an event session SQLly creates for it, with a small ring
//! buffer on the server, and drops when it ends. SQLly reads the ring about
//! once a second. Each read is compared with the one before, so an event is
//! listed exactly once, and the ring's own totals say how many events were
//! overwritten before they could be read. An existing session can be watched
//! too, which only reads.
//!
//! The app and the command line own the clock; `runner` talks to the server.

mod capture;
mod file;
#[cfg(not(target_arch = "wasm32"))]
mod output;
mod parse;
mod runner;
mod session;
mod statement;

pub use capture::{
    CaptureBuffer, CaptureCounts, DEFAULT_EVENT_CAP, EventFilter, MAX_BUFFER_BYTES, MAX_EVENT_CAP,
    StatementGroup, group_events,
};
pub use file::{CaptureFile, CaptureFileError, MAX_CAPTURE_FILE_BYTES, events_to_csv};
#[cfg(not(target_arch = "wasm32"))]
pub use output::CaptureOutput;
pub use parse::{MAX_STATEMENT_BYTES, ProfilerEvent, RingSnapshot, read_ring};
pub use runner::{
    RingRead, RunnerError, RunningSession, leftover_sessions, read, remove, running_sessions, start,
};
pub use session::{
    FilterField, PROFILER_MARKER, PROFILER_SESSION_PREFIX, ProfilerScope, ProfilerTemplate,
    ServerFilter, SessionPlan, SessionPlanError, drop_session_sql, is_missing_permission,
    leftover_sessions_sql, list_sessions_sql, new_session_name, read_ring_sql,
};
pub use statement::{editable_query, is_masked_by_server, normalized_statement};
