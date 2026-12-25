//! Jumps and hand-offs inside the table tab: the palette's per-tab jumps
//! and ⌘⌥1–⌘⌥6, a result or data row handed to the Detective or Time
//! Machine with its record ID, and the Detective's query handed back to
//! Search. Child views are created on first render, so a jump that lands
//! before its view exists waits here until it does.

use super::*;
use crate::lance::detective::{DetectiveEvent, SearchHandoff};
use crate::lance::inner_tabs;

/// Which grid a row action came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecordSource {
    /// Browse → Data.
    Data,
    /// Retrieve → Search results.
    Search,
}

/// A record headed for the Detective before its view exists.
#[derive(Debug, Clone)]
struct PendingInvestigation {
    run: Option<SearchRun>,
    expected_id: String,
    id_column: String,
}

#[derive(Default)]
pub(super) struct Handoffs {
    /// An inner tab to select once its section's view exists.
    pending_inner_tab: Option<(LanceSection, usize)>,
    pending_investigation: Option<PendingInvestigation>,
    /// A record-scoped comparison waiting for Time Machine.
    pending_history_filter: Option<String>,
    /// Top-k text for the Search form's input (it needs a window).
    pending_top_k: Option<String>,
}

impl LanceTableView {
    /// Shows `section` with its inner tab `index` selected (palette).
    pub fn show_inner_tab(&mut self, section: LanceSection, index: usize, cx: &mut Context<Self>) {
        self.show_section(section, cx);
        if !self.apply_inner_tab(section, index, cx) {
            self.handoffs.pending_inner_tab = Some((section, index));
        }
    }

    /// ⌘⌥1–⌘⌥6: tab `index` of the current section's inner tab row. A
    /// section without one, or with fewer tabs, ignores it.
    pub fn show_numbered_tab(&mut self, index: usize, cx: &mut Context<Self>) {
        let section = self.section;
        if index >= inner_tabs::inner_tab_count(section) {
            return;
        }
        if !self.apply_inner_tab(section, index, cx) {
            self.handoffs.pending_inner_tab = Some((section, index));
        }
    }

    /// Selects the tab in the section's view; `false` while that view does
    /// not exist yet.
    fn apply_inner_tab(
        &mut self,
        section: LanceSection,
        index: usize,
        cx: &mut Context<Self>,
    ) -> bool {
        match section {
            LanceSection::Indexes => {
                self.indexes_maintenance = index == 1;
                cx.notify();
                true
            }
            LanceSection::Detective => self
                .detective_view
                .clone()
                .is_some_and(|view| view.update(cx, |view, cx| view.show_tab(index, cx))),
            LanceSection::SearchLab => self
                .search_lab_view
                .clone()
                .is_some_and(|view| view.update(cx, |view, cx| view.show_tab(index, cx))),
            LanceSection::IndexLab => self
                .index_lab_view
                .clone()
                .is_some_and(|view| view.update(cx, |view, cx| view.show_tab(index, cx))),
            LanceSection::Observatory => self
                .observatory_view
                .clone()
                .is_some_and(|view| view.update(cx, |view, cx| view.show_tab(index, cx))),
            LanceSection::Media => self
                .media_view
                .clone()
                .is_some_and(|view| view.update(cx, |view, cx| view.show_tab(index, cx))),
            LanceSection::Management => self
                .management_view
                .clone()
                .is_some_and(|view| view.update(cx, |view, cx| view.show_tab(index, cx))),
            LanceSection::TimeMachine => self
                .time_machine_view
                .clone()
                .is_some_and(|view| view.update(cx, |view, cx| view.show_tab(index, cx))),
            // No inner tab row: nothing to wait for.
            _ => true,
        }
    }

    /// Delivers jumps and hand-offs whose target view now exists. Runs
    /// each frame after the child views are created.
    pub(super) fn deliver_handoffs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((section, index)) = self.handoffs.pending_inner_tab
            && (section != self.section || self.apply_inner_tab(section, index, cx))
        {
            self.handoffs.pending_inner_tab = None;
        }
        if self.handoffs.pending_investigation.is_some()
            && let Some(detective) = self.detective_view.clone()
            && let Some(pending) = self.handoffs.pending_investigation.take()
        {
            detective.update(cx, |view, cx| {
                view.investigate_record(pending.run, pending.expected_id, pending.id_column, cx)
            });
        }
        if self.handoffs.pending_history_filter.is_some()
            && let Some(time_machine) = self.time_machine_view.clone()
            && let Some(filter) = self.handoffs.pending_history_filter.take()
        {
            time_machine.update(cx, |view, cx| view.filter_to_record(filter, cx));
        }
        if let Some(top_k) = self.handoffs.pending_top_k.take() {
            self.top_k_input
                .update(cx, |input, cx| input.set_value(top_k, window, cx));
        }
    }

    /// The record ID of `row` in `source`'s grid, with the ID column.
    fn record_at(&self, source: RecordSource, row: usize) -> Option<(String, CellValue)> {
        let rows = match source {
            RecordSource::Data => self.data.as_ref()?,
            RecordSource::Search => &self.search_result.as_ref()?.table,
        };
        let column = self.retrieval_id_column();
        let index = rows.columns.iter().position(|got| got.name == column)?;
        let value = rows.rows.get(row)?.get(index)?.clone();
        Some((column, value))
    }

    /// Whether `source`'s grid shows the ID column, so its rows can be
    /// handed over by record ID.
    pub(super) fn grid_has_record_ids(&self, columns: &[ResultColumn]) -> bool {
        let column = self.retrieval_id_column();
        columns.iter().any(|got| got.name == column)
    }

    /// "Investigate in Detective": the row's record becomes the expected
    /// record, with the search it came from (or the latest search, for a
    /// data row) as the original results.
    pub(super) fn investigate_record(
        &mut self,
        source: RecordSource,
        row: usize,
        cx: &mut Context<Self>,
    ) {
        let Some((id_column, value)) = self.record_at(source, row) else {
            return;
        };
        let Some(expected_id) = record_id_text(&value) else {
            return;
        };
        let pending = PendingInvestigation {
            run: self.retrieval_run.clone(),
            expected_id,
            id_column,
        };
        match self.detective_view.clone() {
            Some(detective) => detective.update(cx, |view, cx| {
                view.investigate_record(pending.run, pending.expected_id, pending.id_column, cx)
            }),
            None => {
                self.handoffs.pending_investigation = Some(pending);
                self.prepare_retrieval_backend(cx);
            }
        }
        self.show_section(LanceSection::Detective, cx);
    }

    /// "Show history in Time Machine": a comparison scoped to this record.
    pub(super) fn show_record_history(
        &mut self,
        source: RecordSource,
        row: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(filter) = self
            .record_at(source, row)
            .and_then(|(column, value)| record_filter(&column, &value))
        else {
            return;
        };
        match self.time_machine_view.clone() {
            Some(view) => view.update(cx, |view, cx| view.filter_to_record(filter, cx)),
            None => self.handoffs.pending_history_filter = Some(filter),
        }
        self.show_section(LanceSection::TimeMachine, cx);
    }

    /// "Inspect in Data" from the Observatory scatter canvas: filter the Data
    /// tab to `row_id` on `id_column` and jump straight there.
    pub(super) fn inspect_record_in_data(
        &mut self,
        row_id: &str,
        id_column: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_numeric = self.schema_metadata.as_ref().is_some_and(|meta| {
            meta.arrow_schema
                .field_with_name(id_column)
                .is_ok_and(|field| field.data_type().is_integer())
        });
        let value = if is_numeric && let Ok(parsed) = row_id.parse::<i64>() {
            CellValue::I64(parsed)
        } else {
            CellValue::String(row_id.to_owned())
        };
        let Some(filter) = record_filter(id_column, &value) else {
            return;
        };
        self.filter_input
            .update(cx, |input, cx| input.set_value(filter.clone(), window, cx));
        if self.page.set_filter(&filter) {
            self.navigate_data(cx);
        }
        self.show_section(LanceSection::Data, cx);
    }

    /// "Open in Media" from the Observatory scatter canvas: switch to the Media
    /// Explorer tab (creating it on demand).
    pub(super) fn open_record_in_media(
        &mut self,
        _row_id: &str,
        _id_column: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_section(LanceSection::Media, cx);
        self.ensure_analysis_views(window, cx);
    }

    /// "Send to Detective" from the Observatory scatter canvas: open Retrieval
    /// Detective with `row_id` as the expected target and, when an active query
    /// overlay vector was present, a synthetic query run carrying that vector.
    pub(super) fn send_point_to_detective(
        &mut self,
        row_id: String,
        id_column: String,
        vector_column: Option<String>,
        query_vector: Option<Vec<f32>>,
        cx: &mut Context<Self>,
    ) {
        let run = query_vector
            .as_deref()
            .and_then(|vector| self.observatory_query_run(vector_column.as_deref(), vector))
            .or_else(|| self.retrieval_run.clone());
        let pending = PendingInvestigation {
            run,
            expected_id: row_id,
            id_column,
        };
        match self.detective_view.clone() {
            Some(detective) => detective.update(cx, |view, cx| {
                view.investigate_record(pending.run, pending.expected_id, pending.id_column, cx)
            }),
            None => {
                self.handoffs.pending_investigation = Some(pending);
                self.prepare_retrieval_backend(cx);
            }
        }
        self.show_section(LanceSection::Detective, cx);
    }

    fn observatory_query_run(
        &self,
        vector_column: Option<&str>,
        query_vector: &[f32],
    ) -> Option<SearchRun> {
        let vector_col = vector_column.map(str::to_owned).or_else(|| {
            self.query_template
                .as_ref()
                .map(|t| t.vector_column.clone())
        })?;
        let template = self.build_query_template(&vector_col)?;
        let mut config = SearchIntent::raw_vector(
            template.dataset,
            template.model,
            template.vector_column,
            VectorMetric::Euclidean,
            query_vector.iter().map(|v| f64::from(*v)).collect(),
            10,
        );
        config.execution = ExecutionMode::Approximate;
        let mut provenance = sqlly_retrieval::EngineProvenance::new(
            "lancedb",
            "observatory",
            "sqlly-lance",
            "observatory-scatter",
            ExecutionMode::Approximate,
        );
        provenance.sample_count = Some(1);
        SearchRun::new(
            sqlly_retrieval::RunId::from("observatory-query-overlay"),
            sqlly_retrieval::QueryId::from("observatory-query-overlay"),
            config,
            template.resolved_dataset,
            sqlly_retrieval::RunProvenance::Engine(provenance),
            None,
            sqlly_retrieval::SearchOutcome::succeeded(Vec::new()),
            Vec::new(),
        )
        .ok()
    }

    pub(super) fn handle_detective_event(
        &mut self,
        event: &DetectiveEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            DetectiveEvent::GoToSearch => self.show_section(LanceSection::Search, cx),
            DetectiveEvent::OpenInSearch(handoff) => self.open_in_search(handoff, cx),
        }
    }

    /// The Detective's query on the Search tab, run there.
    fn open_in_search(&mut self, handoff: &SearchHandoff, cx: &mut Context<Self>) {
        if !self
            .form
            .vectors
            .iter()
            .any(|vector| vector.path == handoff.vector_column)
        {
            return;
        }
        let top_k = handoff.top_k.to_string();
        self.form.top_k = top_k.clone();
        self.handoffs.pending_top_k = Some(top_k);
        self.form.metric = match handoff.metric {
            VectorMetric::Euclidean => DistanceMetric::L2,
            VectorMetric::Cosine => DistanceMetric::Cosine,
            VectorMetric::DotProduct => DistanceMetric::Dot,
            VectorMetric::Hamming => DistanceMetric::Hamming,
        };
        self.form.mode = match handoff.execution {
            ExecutionMode::Exact => SearchMode::Exact,
            ExecutionMode::Approximate => SearchMode::Approximate,
        };
        self.focus_pending = true;
        self.use_query_vector(handoff.vector_column.clone(), &handoff.vector, cx);
    }
}

/// The ID as the Detective's "Expected record" field takes it.
pub(super) fn record_id_text(value: &CellValue) -> Option<String> {
    match value {
        CellValue::I64(id) => Some(id.to_string()),
        CellValue::String(id) if !id.is_empty() => Some(id.clone()),
        _ => None,
    }
}

/// The Time Machine filter that keeps just this record's row.
pub(super) fn record_filter(column: &str, value: &CellValue) -> Option<String> {
    let literal = match value {
        CellValue::I64(id) => id.to_string(),
        CellValue::String(id) if !id.is_empty() => format!("'{}'", id.replace('\'', "''")),
        _ => return None,
    };
    Some(format!(
        "{} = {literal}",
        crate::lance::backend::quote_identifier(column)
    ))
}

#[cfg(test)]
#[path = "handoff_tests.rs"]
mod view_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_hand_offs_quote_the_id_column_and_value() {
        assert_eq!(
            record_filter("id", &CellValue::I64(42)).as_deref(),
            Some("\"id\" = 42")
        );
        assert_eq!(
            record_filter("doc id", &CellValue::String("o'brien".into())).as_deref(),
            Some("\"doc id\" = 'o''brien'")
        );
        assert_eq!(record_filter("id", &CellValue::Null), None);
        assert_eq!(record_filter("id", &CellValue::F64(1.5)), None);
        assert_eq!(record_id_text(&CellValue::I64(7)).as_deref(), Some("7"));
        assert_eq!(
            record_id_text(&CellValue::String("doc-9".into())).as_deref(),
            Some("doc-9")
        );
        assert_eq!(record_id_text(&CellValue::String(String::new())), None);
    }
}
