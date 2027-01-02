//! The database as a diagram last saw it, one JSON file per diagram.
//!
//! Kept apart from the diagram itself: it is about this machine's connection
//! and has no place in a file that is shared. It holds names and types, never
//! rows, and the connection reference is removed before writing.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sqlly_diagram_model::{Diagram, DiagramId};

/// Files with another number are ignored; the next comparison asks again.
const VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(in crate::app::diagram_host) struct Baseline {
    version: u32,
    /// The schema the import was limited to.
    pub schema_filter: Option<String>,
    /// The table the import was limited to.
    pub table_filter: Option<(String, String)>,
    /// The database, under the diagram's own ids. `None` when only the scope
    /// is still known.
    pub diagram: Option<Diagram>,
}

impl Baseline {
    pub fn new(
        diagram: &Diagram,
        schema_filter: Option<String>,
        table_filter: Option<(String, String)>,
    ) -> Self {
        Self {
            version: VERSION,
            schema_filter,
            table_filter,
            diagram: Some(sqlly_diagram_io::sanitize_portable_diagram(diagram)),
        }
    }
}

/// Tests stay out of the real home directory.
#[cfg(test)]
fn folder() -> Option<PathBuf> {
    TEST_FOLDER.with_borrow(Clone::clone)
}

#[cfg(test)]
thread_local! {
    pub(in crate::app::diagram_host) static TEST_FOLDER: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(not(test))]
fn folder() -> Option<PathBuf> {
    dirs::data_dir().map(|dir| dir.join("SQLLY").join("diagram-baselines"))
}

fn file(folder: &Path, id: DiagramId) -> PathBuf {
    folder.join(format!("{}.json", id.as_uuid()))
}

pub(in crate::app::diagram_host) fn load(id: DiagramId) -> Option<Baseline> {
    load_in(&folder()?, id)
}

pub(in crate::app::diagram_host) fn save(id: DiagramId, baseline: &Baseline) {
    let Some(folder) = folder() else { return };
    if let Err(error) = save_in(&folder, id, baseline) {
        // The next comparison then asks about differences it cannot place.
        tracing::warn!(%error, "failed to store what the diagram last saw of its database");
    }
}

/// For a diagram whose content no longer goes with the stored database: a
/// file from somewhere else, or an old backup. What part of the database the
/// diagram is about stays, or the next comparison would list all the rest.
pub(in crate::app::diagram_host) fn forget_database(id: DiagramId) {
    match load(id) {
        Some(mut saved) if saved.schema_filter.is_some() || saved.table_filter.is_some() => {
            saved.diagram = None;
            save(id, &saved);
        }
        _ => forget(id),
    }
}

/// For a diagram that was deleted.
pub(in crate::app::diagram_host) fn forget(id: DiagramId) {
    if let Some(folder) = folder() {
        let _ = std::fs::remove_file(file(&folder, id));
    }
}

fn load_in(folder: &Path, id: DiagramId) -> Option<Baseline> {
    let bytes = std::fs::read(file(folder, id)).ok()?;
    match serde_json::from_slice::<Baseline>(&bytes) {
        Ok(found)
            if found.version == VERSION && found.diagram.as_ref().is_none_or(|d| d.id == id) =>
        {
            Some(found)
        }
        Ok(_) => None,
        Err(error) => {
            tracing::warn!(%error, "ignoring an unreadable diagram baseline");
            None
        }
    }
}

fn save_in(folder: &Path, id: DiagramId, baseline: &Baseline) -> Result<(), String> {
    std::fs::create_dir_all(folder).map_err(|e| e.to_string())?;
    let bytes = serde_json::to_vec(baseline).map_err(|e| e.to_string())?;
    sqlly_diagram_storage::atomic_write_file(&file(folder, id), &bytes).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_diagram_model::{Dialect, SourceCapabilities, SourceDescriptor, SourceId};
    use uuid::Uuid;

    #[test]
    fn it_comes_back_with_its_scope_and_without_the_connection() {
        let dir = tempfile::tempdir().expect("temp dir");
        let folder = dir.path().join("not yet there");
        let id = DiagramId::new(Uuid::from_u128(5));
        let mut diagram = Diagram::new(id, "shop", Dialect::Postgres);
        diagram.sources.insert(
            SourceId::new(Uuid::from_u128(6)),
            SourceDescriptor {
                engine: "postgres".into(),
                catalog: "shop".into(),
                connection_ref: Some("private-profile".into()),
                snapshot_fingerprint: [0; 32],
                capabilities: SourceCapabilities::default(),
            },
        );
        let saved = Baseline::new(&diagram, Some("sales".into()), None);
        save_in(&folder, id, &saved).expect("saved");
        assert_eq!(load_in(&folder, id), Some(saved));
        let text = std::fs::read_to_string(file(&folder, id)).expect("file");
        assert!(!text.contains("private-profile"));
        assert!(load_in(&folder, DiagramId::new(Uuid::from_u128(7))).is_none());

        std::fs::write(file(&folder, id), "{half a file").expect("write");
        assert!(load_in(&folder, id).is_none());
    }

    #[test]
    fn a_restored_diagram_keeps_the_scope_of_its_import() {
        let dir = tempfile::tempdir().expect("temp dir");
        TEST_FOLDER.set(Some(dir.path().to_path_buf()));
        let id = DiagramId::new(Uuid::from_u128(8));
        let diagram = Diagram::new(id, "shop", Dialect::Postgres);
        save(id, &Baseline::new(&diagram, Some("sales".into()), None));
        forget_database(id);
        let left = load(id).expect("the scope");
        assert_eq!(left.schema_filter.as_deref(), Some("sales"));
        assert_eq!(left.diagram, None);

        save(id, &Baseline::new(&diagram, None, None));
        forget_database(id);
        assert_eq!(load(id), None);
        TEST_FOLDER.set(None);
    }
}
