//! What a notebook asks of a cell's result: which columns its grid masks,
//! and whether that changed.

use std::hash::{Hash, Hasher};

use super::*;

impl ResultsView {
    /// The names of the first result's columns and which of them its grid
    /// masks. A column revealed in the grid is still masked: the reveal is
    /// for that grid.
    pub(crate) fn notebook_masks(&self) -> Option<(Vec<String>, Vec<bool>)> {
        let set = self.result_set_at(0)?;
        let accepted = self.accepted_masks(0);
        let flags = self.mask_flags(&self.run_source(), &set.columns, &accepted);
        Some((set.columns.iter().map(|c| c.name.clone()).collect(), flags))
    }

    /// Changes with [`Self::notebook_masks`]. Asked for on every frame, so it
    /// works nothing out.
    pub(crate) fn notebook_mask_state(&self) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.run_generation.hash(&mut h);
        self.mask_revision.hash(&mut h);
        self.accepted_masks(0).hash(&mut h);
        let sql = self.query_sql();
        sql.map(|sql| (sql.as_ptr() as usize, sql.len()))
            .hash(&mut h);
        for column in self
            .result_set_at(0)
            .into_iter()
            .flat_map(|set| &set.columns)
        {
            column.name.hash(&mut h);
        }
        format!("{:?}{:?}", self.masking_overrides(), self.computed_specs).hash(&mut h);
        for (column, format) in &self.formatting_ref().column_overrides {
            if format.kind == crate::preferences::ResultKind::Mask {
                column.hash(&mut h);
            }
        }
        h.finish()
    }
}
