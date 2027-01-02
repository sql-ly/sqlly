//! Panels, toolbars and status surfaces for SQLLY Diagram Studio.
//!
//! Module ownership is split by file: `canvas.rs` in this crate belongs to
//! the canvas agent wave. Panels hold an [`Entity<DiagramSession>`] handle,
//! stage every mutation as commands through [`commands`], and report
//! host-level intents (import/export/fit/save) through [`PanelEvent`] — the
//! studio root subscribes and wires them to the io crate and the injected
//! canvas.
//!
//! Every user-visible string renders through `sqlly_i18n` with keys under
//! `diagram_studio.panels.*`; the studio-level keys live under
//! `diagram_studio.studio.*` (see [`text`]/[`fmt`]).

pub mod commands;
pub mod dbml_editor;
pub mod entity_list;
pub mod history;
pub mod inspector;
pub mod io;
pub mod status_bar;
pub mod toolbar;

pub use commands::{StageError, StagedSubmission};
pub use dbml_editor::DbmlEditorPanel;
pub use entity_list::EntityListPanel;
pub use history::{HistoryEffect, HistoryEntry, UndoHistory};
pub use inspector::InspectorPanel;
pub use status_bar::StatusBar;
pub use toolbar::{Clock, DiagramToolbar};

use std::sync::Arc;

use sqlly_diagram_geometry::layout::LayoutMode;
use sqlly_diagram_model::{AreaId, EntityId, NoteId, RelationshipId, TypeId};

/// Which object the inspector currently displays and edits.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum InspectorTarget {
    /// An entity (table, view, materialized view, external placeholder).
    Entity(EntityId),
    /// A relationship edge between two entities.
    Relationship(RelationshipId),
    /// A named area grouping entities.
    Area(AreaId),
    /// A free-standing or anchored note.
    Note(NoteId),
    /// A user-defined custom type.
    CustomType(TypeId),
}

/// What a panel wants the host level to do — everything the panel cannot do
/// by itself with the session.
#[derive(Clone, Debug, PartialEq)]
pub enum PanelEvent {
    /// A panel (or the toolbar) staged a command: the payload is the
    /// submission (command id + the undo pair); the studio records it in
    /// the shared undo history and refreshes the panels.
    Staged(StagedSubmission),
    /// A panel mutated the session without staging a command (a selection
    /// or a personal-view change). The studio refreshes the panels.
    SessionMutated,
    /// A panel action could not be staged; the payload is a localized
    /// message ready for the status bar's error slot.
    ActionFailed(String),
    /// The toolbar's fit button was pressed; the canvas host fits the view.
    FitRequested,
    /// The toolbar's undo / redo buttons were pressed.
    UndoRequested,
    RedoRequested,
    /// The user picked an import format from the toolbar's import menu.
    ImportRequested(ImportFormat),
    /// The user picked an export format from the toolbar's export menu.
    ExportRequested(ExportFormat),
    /// The save button (or the save shortcut) was pressed.
    SaveRequested,
    /// The toolbar's relationship-mode toggle changed.
    RelationshipModeToggled(bool),
    /// The user requested an auto-layout run in `LayoutMode`.
    AutoLayoutRequested(LayoutMode),
    /// The user asked to add a new note.
    AddNoteRequested,
    /// The user asked to add a new area (optionally wrapping current selection).
    AddAreaRequested,
    /// The user asked to refresh live schema metadata from the database source.
    RefreshRequested,
    /// The user asked to open the diagram library / switcher.
    LibraryRequested,
    /// The user toggled the split DBML editor pane.
    DbmlToggled,
    /// The user asked to copy the read-only smart-query catalog SQL.
    CopySmartQueryRequested,
    /// The user asked to open AI dialect/schema conversion.
    AiConvertRequested,
    /// A panel asked the canvas to pan/center onto an entity.
    FocusEntity(EntityId),
    /// A panel explicitly selected an object for the inspector.
    InspectTargetChanged(InspectorTarget),
}

/// Import formats the toolbar offers, one io codec each.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ImportFormat {
    /// Native `.sqllydiagram` binary package.
    NativeContainer,
    /// Canonical `.sqllydiagram.json`.
    Json,
    /// SQL DDL for the diagram's dialect.
    SqlDdl,
    /// DBML.
    Dbml,
    /// Disconnected metadata catalog ("smart-query") JSON.
    SmartQueryJson,
    /// `.sqllydesign` text, one line per object.
    DesignText,
}

impl ImportFormat {
    /// File-extension hint for the host's file dialog.
    #[must_use]
    pub fn extension(self) -> &'static str {
        match self {
            ImportFormat::NativeContainer => "sqllydiagram",
            ImportFormat::Json | ImportFormat::SmartQueryJson => "json",
            ImportFormat::SqlDdl => "sql",
            ImportFormat::Dbml => "dbml",
            ImportFormat::DesignText => sqlly_diagram_io::design_text::EXTENSION,
        }
    }
}

/// Export formats the toolbar offers, one io codec each.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ExportFormat {
    /// Native `.sqllydiagram` binary package.
    NativeContainer,
    /// Canonical `.sqllydiagram.json`.
    Json,
    /// SVG from the model layout.
    Svg,
    /// Rasterized PNG image from the SVG layout.
    Png,
    /// Same-dialect DDL.
    SqlDdl,
    /// DBML.
    Dbml,
    /// `.sqllydesign` text, one line per object.
    DesignText,
}

impl ExportFormat {
    /// File-extension hint for the host's save dialog.
    #[must_use]
    pub fn extension(self) -> &'static str {
        match self {
            ExportFormat::NativeContainer => "sqllydiagram",
            ExportFormat::Json => "json",
            ExportFormat::Svg => "svg",
            ExportFormat::Png => "png",
            ExportFormat::SqlDdl => "sql",
            ExportFormat::Dbml => "dbml",
            ExportFormat::DesignText => sqlly_diagram_io::design_text::EXTENSION,
        }
    }
}

/// Bytes (or text) the studio hands the host after an export.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportArtifact {
    /// The format the artifact was produced for (drives the file dialog).
    pub format: ExportFormat,
    /// Suggested file name stem (the diagram's name, file-safe).
    pub suggested_stem: String,
    /// The payload; text artifacts are UTF-8 encoded here.
    pub bytes: Vec<u8>,
    /// Whether `bytes` is plain text (UTF-8).
    pub is_text: bool,
}

/// Raw bytes handed to the studio for an import; the host reads the file
/// and the studio decodes it with the matching io codec.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportPayload {
    /// The file's bytes.
    pub bytes: Vec<u8>,
    /// The file name the user picked (the imported diagram's default name).
    pub suggested_name: String,
}

/// The hook the host installs so imports can ask for a file. The answer comes
/// later: a dialog must not hold the app. `Ok(None)` when the user cancels.
pub type ImportSource =
    Arc<dyn Fn(ImportFormat, &mut gpui::App) -> gpui::Task<Result<Option<ImportPayload>, String>>>;

/// The hook the host installs so exports reach a file. The studio calls it
/// with the finished artifact; the host shows the save dialog and writes. The
/// task ends when the file is written or the user cancels.
pub type ExportSink = Arc<dyn Fn(ExportArtifact, &mut gpui::App) -> gpui::Task<()>>;

/// A localized catalog string; falls back to the key when a host override or
/// a newer catalog dropped it (mirrors the app's never-empty policy).
#[must_use]
pub fn text(key: &str) -> String {
    sqlly_i18n::text(key)
}

/// A localized catalog message with named `{placeholder}` arguments; falls
/// back to the English message and finally to the key.
#[must_use]
pub fn fmt(key: &str, arguments: &[(&str, &str)]) -> String {
    sqlly_i18n::format(key, arguments).unwrap_or_else(|_| key.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn localized_lookup_returns_the_english_value() {
        assert_eq!(
            text("diagram_studio.panels.toolbar.new_entity"),
            "New entity"
        );
    }

    #[test]
    fn format_resolves_placeholders() {
        let rendered = fmt(
            "diagram_studio.panels.status.presence_count",
            &[("count", "3")],
        );
        assert!(rendered.contains('3'), "{rendered}");
        assert!(!rendered.contains('{'), "{rendered}");
    }
}
