//! Select syncing and the record inspector beside the grids.

use super::*;

impl LanceTableView {
    pub(super) fn sync_selects(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.selects_dirty {
            return;
        }
        self.syncing_selects = true;
        let vector_items = self
            .form
            .vectors
            .iter()
            .map(|column| column.path.clone())
            .collect::<Vec<_>>();
        let vector_index = self
            .form
            .vector_column
            .as_ref()
            .and_then(|selected| {
                self.form
                    .vectors
                    .iter()
                    .position(|column| &column.path == selected)
            })
            .map(IndexPath::new);
        self.vector_select.update(cx, |select, cx| {
            select.set_items(vector_items, window, cx);
            select.set_selected_index(vector_index, window, cx);
        });
        let metric_index = super::super::view_support::metric_index(self.form.metric);
        self.metric_select.update(cx, |select, cx| {
            select.set_selected_index(Some(IndexPath::new(metric_index)), window, cx);
        });
        let mode_index = match self.form.mode {
            SearchMode::Exact => 0,
            SearchMode::Approximate => 1,
        };
        self.mode_select.update(cx, |select, cx| {
            select.set_selected_index(Some(IndexPath::new(mode_index)), window, cx);
        });
        self.syncing_selects = false;
        self.selects_dirty = false;
    }

    pub(super) fn active_table(&self) -> Option<(&TableRows, &Entity<SqllyDataTable>)> {
        match self.section {
            LanceSection::Data => self.data.as_deref().zip(self.data_grid.as_ref()),
            LanceSection::Search => self
                .search_result
                .as_ref()
                .map(|result| &result.table)
                .zip(self.search_grid.as_ref()),
            _ => None,
        }
    }

    pub(super) fn sync_inspector(&mut self, cx: &mut Context<Self>) {
        let focus = self.active_table().and_then(|(_, grid)| {
            let state = grid.read(cx).state.read(cx);
            let mut focus = crate::cell_detail_model::focused_cell(&state.selection, &[])?;
            focus.source_row = state.resident_row_for_display(focus.display_row)?;
            Some(focus)
        });
        // Keyed by section as well as cell: the Data and Search grids share
        // one inspector, and the same cell coordinates in the other grid are
        // a different row.
        let shown = Some((self.section, focus));
        if shown == self.inspector_shown {
            return;
        }
        self.inspector_shown = shown;
        self.last_focus = focus;
        let Some(focus) = focus else {
            self.inspector.update(cx, |panel, cx| {
                panel.set_detail(0, None, None, cx);
            });
            return;
        };
        self.inspector_visible = true;
        self.push_inspector(focus, cx);
    }

    /// Forgets the inspected cell after its grid was replaced or the section
    /// changed; the next sync repaints (or clears) the inspector.
    pub(super) fn reset_inspector_focus(&mut self) {
        self.last_focus = None;
        self.inspector_shown = None;
    }

    pub(super) fn push_inspector(&mut self, focus: FocusedCell, cx: &mut Context<Self>) {
        let detail = self.active_table().and_then(|(table, _)| {
            let row = table.rows.get(focus.source_row)?;
            crate::cell_detail_model::build_detail(&table.columns, row, focus, table.rows.len())
        });
        self.inspector.update(cx, |panel, cx| {
            panel.set_detail(0, detail, Some(focus), cx);
            panel.set_edit_gate(
                0,
                focus,
                // A reason sentence: the panel already prefixes "Read-only:".
                CellEditGate::ReadOnly(crate::localization::text(
                    "lance.table.cell_details_read_only_reason",
                )),
                cx,
            );
        });
    }

    pub(super) fn focus_inspector_column(&mut self, column: usize, cx: &mut Context<Self>) {
        let Some(focus) = self.last_focus else {
            return;
        };
        let Some((table, grid)) = self.active_table() else {
            return;
        };
        if column >= table.columns.len() {
            return;
        }
        let state = grid.read(cx).state.clone();
        state.update(cx, |state, cx| {
            state.selection = Selection::Cell(focus.display_row, column);
            cx.notify();
        });
    }

    pub(super) fn resolved_version(&self) -> Option<u64> {
        match self.section {
            LanceSection::Data => self.data.as_ref().map(|data| data.resolved_version),
            LanceSection::Overview => self
                .overview
                .as_ref()
                .map(|data| data.overview.resolved_version),
            LanceSection::Schema => self.schema.as_ref().map(|schema| schema.resolved_version),
            LanceSection::Indexes => self
                .indexes
                .as_ref()
                .map(|indexes| indexes.resolved_version),
            LanceSection::Versions => self
                .versions
                .as_ref()
                .map(|versions| versions.resolved_version),
            LanceSection::Search => self
                .search_result
                .as_ref()
                .map(|result| result.table.resolved_version)
                .or_else(|| self.schema.as_ref().map(|schema| schema.resolved_version)),
            LanceSection::Detective | LanceSection::SearchLab => self
                .retrieval_run
                .as_ref()
                .map(|run| run.resolved_dataset().version)
                .or_else(|| self.schema.as_ref().map(|schema| schema.resolved_version)),
            LanceSection::IndexLab
            | LanceSection::Observatory
            | LanceSection::Media
            | LanceSection::Management
            | LanceSection::Export
            | LanceSection::TimeMachine
            | LanceSection::Ingestion
            | LanceSection::Traces
            | LanceSection::Projects => self
                .versions
                .as_ref()
                .map(|versions| versions.resolved_version)
                .or_else(|| self.schema.as_ref().map(|schema| schema.resolved_version)),
        }
        .or(self.version)
    }
}
