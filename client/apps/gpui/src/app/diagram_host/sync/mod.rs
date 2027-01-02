//! A diagram against its database: what differs, taking the database's
//! changes into the diagram, and the migration script for the diagram's own.
//!
//! [`panel`] holds the comparison and draws it, [`baseline`] remembers the
//! database as the diagram last saw it, [`script`] writes the script and
//! [`load`] reads the catalog and opens the query tab.

mod baseline;
mod load;
mod panel;
mod script;

#[cfg(test)]
pub(super) use baseline::TEST_FOLDER;
pub(super) use baseline::{
    Baseline, forget, forget_database, load as load_baseline, save as save_baseline,
};
pub(in crate::app) use load::read_catalog;
pub(super) use panel::ComparePanel;

use std::collections::BTreeSet;

use sqlly_diagram_introspection::design_diff::Comparison;
use sqlly_diagram_model::Diagram;

use super::LiveSourceBinding;

/// Everything the shell needs to write a migration script.
#[derive(Clone, Debug)]
pub struct MigrationRequest {
    pub(super) binding: LiveSourceBinding,
    pub(super) design: Diagram,
    pub(super) live: Diagram,
    pub(super) comparison: Comparison,
    /// Conflicts settled in favour of the diagram.
    pub(super) keep_design: BTreeSet<usize>,
    pub(super) include_destructive: bool,
}
