//! Change requests: a safe way to change production data by hand.
//!
//! One UPDATE or DELETE on one keyed table is previewed row by row without
//! writing, signed by its author, optionally approved by a second person from
//! a file, and then run in a single transaction that commits only when the
//! rows, the row count and the result are the ones that were reviewed. The
//! previous values are stored before the commit, so the change can be undone.
//!
//! - [`statement`]: which statements are accepted, and their parts.
//! - [`dialect`] / [`catalog`]: how each engine's values and tables are read.
//! - [`session`]: one private connection and its transaction.
//! - [`preview`]: the read-only preview.
//! - [`request`]: the signed request file, approvals and receipts.
//! - [`identity`]: the signing key and the people whose approval counts.
//! - [`store`]: the append-only history and the encrypted previous values.
//! - [`run`]: the guarded transaction.
//! - [`undo`]: restoring recorded values, as a new request.
//!
//! What this protects against: mistakes, drift between review and run, and
//! edits to an approved request. What it cannot protect against: someone with
//! database credentials who uses another tool, or who changes SQLLY's own
//! settings on their machine.

mod catalog;
mod dialect;
pub mod identity;
mod marker;
mod masks;
mod preview;
pub mod request;
mod row_function;
mod run;
mod server_hidden;
pub mod session;
pub mod statement;
pub mod store;
mod undo;

pub use catalog::{Cascade, TableShape};
pub use dialect::{ColumnShape, ValueClass, display_cell};
pub use identity::{ChangeSecrets, Identity, KeyringSecrets, MemorySecrets, People, Person};
pub use masks::{Masks, connections_damaged, saved_rules};
pub use preview::{Preview, PreviewOptions, preview, preview_on};
pub use request::{
    ApprovalState, Cell, Change, ChangeRequest, Decision, Effect, EffectKind, EffectRow, Receipt,
    RequestBody, RequestDraft, Source, Target, Warning,
};
pub use run::{
    RunContext, RunOutcome, RunReport, UndoCopy, run, settle, trigger_may_write, undo_limits,
};
pub use statement::{ChangeStatement, StatementKind, parse_change};
pub use store::{ChangeStore, HistoryEntry, HistoryEvent, RunImages, RunRecord};
pub use undo::{undo_preview, undo_script};

use sqlly_core::{ConnectionProfile, DatabaseType, DisplayMessage, StudioError};

/// The most rows one request may change.
pub const MAX_ROWS: usize = 10_000;
/// Rows written into a request file; the digests always cover every row.
pub const FILE_ROWS: usize = 200;

/// Why a change was refused or failed, in the user's language at the edge.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("{}", .0.fallback())]
pub struct ChangeError(pub DisplayMessage);

pub type ChangeResult<T> = Result<T, ChangeError>;

impl ChangeError {
    pub fn key(&self) -> Option<&'static str> {
        self.0.key()
    }
}

impl From<StudioError> for ChangeError {
    fn from(error: StudioError) -> Self {
        database_error(error.to_string())
    }
}

fn database_error(detail: String) -> ChangeError {
    refuse(
        "services.data_change.errors.database",
        format!("The database reported an error: {detail}"),
    )
    .with_arg("detail", detail)
}

impl From<ChangeError> for StudioError {
    fn from(error: ChangeError) -> Self {
        StudioError::Message(error.0)
    }
}

impl ChangeError {
    pub(crate) fn with_arg(self, name: &str, value: impl Into<String>) -> Self {
        ChangeError(self.0.with_arg(name, value))
    }
}

pub(crate) fn refuse(key: &'static str, english: impl Into<String>) -> ChangeError {
    ChangeError(DisplayMessage::new(key, english))
}

/// A file or credential-store failure.
pub(crate) fn storage(detail: impl std::fmt::Display) -> ChangeError {
    let detail = detail.to_string();
    refuse(
        "services.data_change.errors.storage",
        format!("SQLLY could not read or write its change records: {detail}"),
    )
    .with_arg("detail", detail)
}

/// Engines where a change can be locked, re-read and rolled back exactly.
pub fn engine_supported(db: DatabaseType) -> bool {
    use DatabaseType::*;
    matches!(
        db,
        SqlServer
            | AzureSqlDatabase
            | Postgres
            | CockroachDb
            | YugabyteDb
            | AmazonAuroraPostgres
            | AmazonRdsPostgres
            | AzurePostgresFlexible
            | CloudSqlPostgres
            | Neon
            | Supabase
            | MySql
            | MariaDb
            | AmazonAurora
            | AmazonRds
            | AzureMySqlFlexible
            | CloudSqlMySql
            | Sqlite
            | DuckDb
    )
}

/// Whether a connection can be used for change requests at all.
pub fn check_connection(profile: &ConnectionProfile) -> ChangeResult<()> {
    let engine = profile.database_type.display_name();
    if !engine_supported(profile.database_type) {
        return Err(refuse(
            "services.data_change.errors.engine_unsupported",
            format!(
                "Change requests are not available on {engine}: SQLLY cannot guarantee there that a mismatch is rolled back"
            ),
        )
        .with_arg("engine_name", engine));
    }
    if profile.route != sqlly_core::ConnectionRoute::Direct {
        return Err(refuse(
            "services.data_change.errors.relayed",
            "Change requests need a direct connection; this one goes through a relay",
        ));
    }
    if profile.tunnel_profile.is_some() {
        // The app fills the tunnel in first. Dialled without it, the same name
        // could be another server.
        return Err(refuse(
            "services.data_change.errors.tunnel_missing",
            "This connection uses a saved tunnel that is not available here, so SQLLY could end up on another server",
        ));
    }
    Ok(())
}

/// Whether the connection's own policy lets a change through. The approval
/// requirement is checked separately; every other control stays in force.
pub fn check_write_policy(profile: &ConnectionProfile) -> ChangeResult<()> {
    if profile.block_all_but_select || profile.enforce_read_only {
        return Err(refuse(
            "services.data_change.errors.read_only",
            "This connection is read-only right now. An approval does not lift that: unlock writes or change the connection's safety settings first",
        ));
    }
    if profile.auto_wrap_rollback {
        return Err(refuse(
            "services.data_change.errors.rollback_wrap",
            "This connection rolls back every change, so an approved change would not be kept",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
