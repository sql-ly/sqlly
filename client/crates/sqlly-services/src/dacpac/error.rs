//! Every way a DACPAC operation can end badly, worded for the user.

use serde::Deserialize;
use sqlly_core::{DisplayMessage, StudioError};

#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DacpacErrorKind {
    InvalidRequest,
    FileNotFound,
    InvalidPackage,
    OutputExists,
    Io,
    Connection,
    Login,
    Permission,
    DatabaseNotFound,
    DatabaseExists,
    /// A table named for its rows is not in the database.
    TableNotFound,
    IncompatibleObjects,
    IncompatiblePlatform,
    DataLossBlocked,
    PlanChanged,
    DestructiveNotConfirmed,
    Cancelled,
    Failed,
    /// The helper is not installed with this copy of SQLLY.
    #[serde(skip)]
    ComponentMissing,
    /// The helper ships, but Microsoft's DacFx or the .NET runtime it needs
    /// has not been downloaded yet (or the user has not agreed to it).
    #[serde(skip)]
    ComponentsNotInstalled,
    /// Fetching Microsoft's components failed or a file did not match its hash.
    #[serde(skip)]
    DownloadFailed,
    /// The helper could not start, stopped early or spoke nonsense.
    #[serde(skip)]
    ComponentFailed,
    /// The saved connection cannot be used for DACPACs.
    #[serde(skip)]
    UnsupportedConnection,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DacpacError {
    pub kind: DacpacErrorKind,
    pub message: DisplayMessage,
    /// The server's and DacFx's own lines, secrets removed.
    pub details: Vec<String>,
    /// The target had already started to change.
    pub changes_started: bool,
}

impl DacpacError {
    pub(super) fn new(kind: DacpacErrorKind, message: DisplayMessage) -> Self {
        Self {
            kind,
            message,
            details: Vec::new(),
            changes_started: false,
        }
    }

    pub(super) fn cancelled() -> Self {
        Self::new(
            DacpacErrorKind::Cancelled,
            DisplayMessage::new("services.dacpac.cancelled", "Cancelled"),
        )
    }

    pub(super) fn component_failed(detail: impl Into<String>) -> Self {
        let detail = detail.into();
        Self::new(
            DacpacErrorKind::ComponentFailed,
            DisplayMessage::new(
                "services.dacpac.component_failed",
                format!("The DACPAC component stopped working: {detail}"),
            )
            .with_arg("detail", detail),
        )
    }

    pub fn is_cancelled(&self) -> bool {
        self.kind == DacpacErrorKind::Cancelled
    }
}

impl std::fmt::Display for DacpacError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.message.fmt(f)
    }
}

impl std::error::Error for DacpacError {}

impl From<StudioError> for DacpacError {
    /// Tunnel, keyring and sign-in failures from the shared connection code.
    fn from(error: StudioError) -> Self {
        let kind = match &error {
            StudioError::Authentication(_) | StudioError::AuthenticationMessage(_) => {
                DacpacErrorKind::Login
            }
            _ => DacpacErrorKind::Connection,
        };
        let detail = error.to_string();
        let message = match error {
            StudioError::AuthenticationMessage(message)
            | StudioError::ConnectionMessage(message)
            | StudioError::InvalidProfileMessage(message) => message,
            _ => DisplayMessage::raw(detail),
        };
        Self::new(kind, message)
    }
}

/// The app's sentence for a kind the helper reported. `detail` is the server's
/// or DacFx's own text and stays in its language.
pub(super) fn describe(kind: DacpacErrorKind, detail: &str) -> DisplayMessage {
    use DacpacErrorKind as K;
    let with_detail = |key, lead: &str| {
        DisplayMessage::new(key, format!("{lead} {detail}")).with_arg("detail", detail)
    };
    match kind {
        K::Cancelled => DisplayMessage::new("services.dacpac.cancelled", "Cancelled"),
        K::InvalidPackage => with_detail(
            "services.dacpac.invalid_package",
            "This file cannot be used as a DACPAC.",
        ),
        K::FileNotFound => with_detail("services.dacpac.file_not_found", "The file was not found:"),
        K::OutputExists => with_detail(
            "services.dacpac.output_exists",
            "The file already exists and was left as it was:",
        ),
        K::Io => with_detail(
            "services.dacpac.io",
            "The file could not be read or written.",
        ),
        K::Connection => with_detail(
            "services.dacpac.connection",
            "The connection to the server failed.",
        ),
        K::Login => with_detail("services.dacpac.login", "The server refused the sign-in."),
        K::Permission => with_detail(
            "services.dacpac.permission",
            "This login does not have the permissions needed.",
        ),
        K::DatabaseNotFound => with_detail(
            "services.dacpac.database_not_found",
            "The database was not found.",
        ),
        K::DatabaseExists => DisplayMessage::new(
            "services.dacpac.database_exists",
            "A database with this name already exists on the server. Choose another name, or update that database instead.",
        ),
        K::TableNotFound => DisplayMessage::new(
            "services.dacpac.table_not_found",
            format!("These tables are not in the database: {detail}. Nothing was written."),
        )
        .with_arg("tables", detail),
        K::IncompatibleObjects => with_detail(
            "services.dacpac.incompatible_objects",
            "The database has objects that a DACPAC cannot hold.",
        ),
        K::IncompatiblePlatform => with_detail(
            "services.dacpac.incompatible_platform",
            "The DACPAC was made for another version of SQL Server.",
        ),
        K::DataLossBlocked => with_detail(
            "services.dacpac.data_loss_blocked",
            "Stopped because the change would lose existing rows.",
        ),
        K::PlanChanged => DisplayMessage::new(
            "services.dacpac.plan_changed",
            "The database or the DACPAC changed after you reviewed the plan. Nothing was changed; review the changes again.",
        ),
        K::DestructiveNotConfirmed => DisplayMessage::new(
            "services.dacpac.destructive_not_confirmed",
            "The plan has changes that can lose data and they were not confirmed. Nothing was changed.",
        ),
        K::InvalidRequest
        | K::Failed
        | K::ComponentMissing
        | K::ComponentsNotInstalled
        | K::DownloadFailed
        | K::ComponentFailed
        | K::UnsupportedConnection => DisplayMessage::raw(detail),
    }
}
