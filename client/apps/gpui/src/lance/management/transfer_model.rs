//! Pure choices behind the Import and Export tabs: which rows an export
//! reads and where an import's rows come from.

use std::path::{Path, PathBuf};

use sqlly_core::ConnectionProfile;
use sqlly_lance::transfer::{ExportKey, ExportScope};

/// The row scopes the Export tab offers, in picker order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportScopeKind {
    Table,
    Filter,
    Query,
    /// Rows handed over from the data view; not offered without a selection.
    Selected,
}

impl ExportScopeKind {
    pub const ALL: [Self; 4] = [Self::Table, Self::Filter, Self::Query, Self::Selected];

    pub fn index(self) -> usize {
        Self::ALL
            .iter()
            .position(|kind| *kind == self)
            .expect("every kind is listed")
    }

    pub fn at(index: usize) -> Option<Self> {
        Self::ALL.get(index).copied()
    }

    pub fn of(scope: &ExportScope) -> Self {
        match scope {
            ExportScope::Table => Self::Table,
            ExportScope::Filter { .. } => Self::Filter,
            ExportScope::Query { .. } => Self::Query,
            ExportScope::Keys { .. } => Self::Selected,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExportScopeError {
    FilterRequired,
    QueryRequired,
    SelectionRequired,
}

/// Selected rows, kept as handed over by the data view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedRows {
    pub key_column: String,
    pub keys: Vec<ExportKey>,
}

/// The scope the Export tab will run for `kind` and the text typed for it.
pub fn export_scope(
    kind: ExportScopeKind,
    text: &str,
    selected: Option<&SelectedRows>,
) -> Result<ExportScope, ExportScopeError> {
    let text = text.trim();
    match kind {
        ExportScopeKind::Table => Ok(ExportScope::Table),
        ExportScopeKind::Filter if text.is_empty() => Err(ExportScopeError::FilterRequired),
        ExportScopeKind::Filter => Ok(ExportScope::Filter {
            predicate: text.to_owned(),
        }),
        ExportScopeKind::Query if text.is_empty() => Err(ExportScopeError::QueryRequired),
        ExportScopeKind::Query => Ok(ExportScope::Query {
            sql: text.to_owned(),
        }),
        ExportScopeKind::Selected => match selected {
            Some(rows) if !rows.keys.is_empty() => Ok(ExportScope::Keys {
                key_column: rows.key_column.clone(),
                keys: rows.keys.clone(),
            }),
            _ => Err(ExportScopeError::SelectionRequired),
        },
    }
}

/// The scope for a data-view hand-off: selected rows win over the view's
/// filter; neither exports the whole table.
pub fn export_scope_for(
    filter: Option<&str>,
    key_column: Option<&str>,
    selected: &[ExportKey],
) -> ExportScope {
    if let Some(key_column) = key_column.filter(|column| !column.trim().is_empty())
        && !selected.is_empty()
    {
        return ExportScope::Keys {
            key_column: key_column.trim().to_owned(),
            keys: selected.to_vec(),
        };
    }
    match filter.map(str::trim).filter(|filter| !filter.is_empty()) {
        Some(predicate) => ExportScope::Filter {
            predicate: predicate.to_owned(),
        },
        None => ExportScope::Table,
    }
}

/// Where the Import tab reads from, in picker order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportSourceKind {
    File,
    Query,
}

impl ImportSourceKind {
    pub fn at(index: usize) -> Option<Self> {
        [Self::File, Self::Query].get(index).copied()
    }
}

/// Saved connections a query import can read: relational engines only.
pub fn query_source_profiles(profiles: Vec<ConnectionProfile>) -> Vec<ConnectionProfile> {
    profiles
        .into_iter()
        .filter(|profile| {
            !profile.database_type.is_lance()
                && !profile.database_type.is_command_engine()
                && !profile.database_type.is_document_store()
        })
        .collect()
}

/// Whether the file an export reports writing is the one the user asked
/// for. The writer reports its resolved path, so `/tmp/x.parquet` comes back
/// as `/private/tmp/x.parquet` on macOS; both sides are canonicalised before
/// comparing, and a side that can't be resolved is compared as given.
pub fn same_export_destination(requested: &Path, reported: &Path) -> bool {
    if requested == reported {
        return true;
    }
    match (resolved_path(requested), resolved_path(reported)) {
        (Some(requested), Some(reported)) => requested == reported,
        _ => false,
    }
}

fn resolved_path(path: &Path) -> Option<PathBuf> {
    if let Ok(path) = std::fs::canonicalize(path) {
        return Some(path);
    }
    // The file may be gone already; its folder still identifies it.
    let parent = std::fs::canonicalize(path.parent()?).ok()?;
    Some(parent.join(path.file_name()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_scopes_follow_the_picker_and_need_their_input() {
        assert_eq!(
            export_scope(ExportScopeKind::Table, "ignored", None),
            Ok(ExportScope::Table)
        );
        assert_eq!(
            export_scope(ExportScopeKind::Filter, "  ", None),
            Err(ExportScopeError::FilterRequired)
        );
        assert_eq!(
            export_scope(ExportScopeKind::Filter, " score > 1 ", None),
            Ok(ExportScope::Filter {
                predicate: "score > 1".into()
            })
        );
        assert_eq!(
            export_scope(ExportScopeKind::Query, "", None),
            Err(ExportScopeError::QueryRequired)
        );
        assert_eq!(
            export_scope(ExportScopeKind::Selected, "", None),
            Err(ExportScopeError::SelectionRequired)
        );
        let rows = SelectedRows {
            key_column: "id".into(),
            keys: vec![ExportKey::Int(4)],
        };
        assert_eq!(
            export_scope(ExportScopeKind::Selected, "", Some(&rows)),
            Ok(ExportScope::Keys {
                key_column: "id".into(),
                keys: vec![ExportKey::Int(4)]
            })
        );
        for kind in ExportScopeKind::ALL {
            assert_eq!(ExportScopeKind::at(kind.index()), Some(kind));
        }
    }

    #[test]
    fn data_view_hand_off_prefers_selection_then_filter() {
        let keys = [ExportKey::Text("a".into())];
        assert!(matches!(
            export_scope_for(Some("x > 1"), Some("id"), &keys),
            ExportScope::Keys { .. }
        ));
        assert_eq!(
            export_scope_for(Some(" x > 1 "), Some("id"), &[]),
            ExportScope::Filter {
                predicate: "x > 1".into()
            }
        );
        assert_eq!(
            export_scope_for(Some("x > 1"), None, &keys),
            ExportScope::Filter {
                predicate: "x > 1".into()
            }
        );
        assert_eq!(export_scope_for(None, None, &[]), ExportScope::Table);
    }

    #[test]
    fn export_destinations_match_through_symlinked_folders() {
        let temp = tempfile::tempdir().unwrap();
        let real = temp.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let written = real.join("x.parquet");
        std::fs::write(&written, b"PAR1").unwrap();
        assert!(same_export_destination(&written, &written));
        assert!(!same_export_destination(&written, &real.join("y.parquet")));
        #[cfg(unix)]
        {
            let link = temp.path().join("link");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            let requested = link.join("x.parquet");
            let reported = std::fs::canonicalize(&written).unwrap();
            assert!(same_export_destination(&requested, &reported));
            assert!(!same_export_destination(&link.join("y.parquet"), &reported));
        }
    }
}
