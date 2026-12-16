//! Index Autopsy actions: preparing a sample, running the benchmark, the
//! reviewed apply of a compared candidate, and report export. Candidate
//! comparison itself lives in `comparison`.

use super::*;

impl IndexLabView {
    pub(super) fn add_lane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.form.add_lane() {
            self.validation = None;
            self.invalidate_prepared();
            self.rebuild_lane_inputs(window, cx);
        } else {
            self.validation = Some(IndexLabValidation::LaneLimit);
        }
        cx.notify();
    }

    pub(super) fn add_sweep(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.form.add_nprobes_sweep() == 0 {
            self.validation = Some(IndexLabValidation::LaneLimit);
        } else {
            self.validation = None;
            self.invalidate_prepared();
            self.rebuild_lane_inputs(window, cx);
        }
        cx.notify();
    }

    pub(super) fn remove_lane(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.form.remove_lane(id);
        self.validation = None;
        self.invalidate_prepared();
        self.rebuild_lane_inputs(window, cx);
        cx.notify();
    }

    pub(super) fn set_consent(&mut self, consent: bool, cx: &mut Context<Self>) {
        self.form.exact_scan_consent = consent;
        self.validation = None;
        cx.notify();
    }

    pub(super) fn prepare(&mut self, cx: &mut Context<Self>) {
        if self.closed || self.historical() {
            self.validation = Some(IndexLabValidation::HistoricalCheckout);
            cx.notify();
            return;
        }
        let Some(schema) = self.schema.clone() else {
            self.status = Some("lance.index_lab.schema_not_loaded");
            cx.notify();
            return;
        };
        let request = match self.form.request(&self.table, self.version, &schema) {
            Ok(request) => request,
            Err(error) => {
                self.validation = Some(error);
                cx.notify();
                return;
            }
        };
        let Some(backend) = self.backend.clone() else {
            self.status = Some("lance.index_lab.schema_not_loaded");
            cx.notify();
            return;
        };
        self.validation = None;
        self.status = None;
        self.errors.prepare = None;
        self.prepared = None;
        self.report = None;
        self.chart = Arc::from([]);
        self.clear_result_grids();
        self.spawn_operation(
            |this| &mut this.prepare_operation,
            move |cancellation| async move { backend.prepare(request, cancellation).await },
            |this, generation, result, cx| {
                match result {
                    Ok(prepared) => {
                        if !this.prepare_operation.succeed(generation) {
                            return;
                        }
                        this.issue_rows = sample_issues(&prepared);
                        this.issue_grid = issue_grid(&this.issue_rows, cx);
                        this.prepared = Some(prepared);
                    }
                    Err(error) => {
                        if !Self::fail(
                            &mut this.errors.prepare,
                            &mut this.prepare_operation,
                            generation,
                            error,
                        ) {
                            return;
                        }
                    }
                }
                cx.notify();
            },
            cx,
        );
    }

    pub(super) fn run(&mut self, cx: &mut Context<Self>) {
        if self.closed {
            return;
        }
        if let Err(error) = self.form.run_gate(self.prepared.is_some()) {
            self.validation = Some(error);
            cx.notify();
            return;
        }
        let Some(request) = self
            .prepared
            .as_ref()
            .map(|prepared| prepared.request.clone())
        else {
            return;
        };
        let Some(backend) = self.backend.clone() else {
            return;
        };
        self.validation = None;
        self.errors.run = None;
        self.spawn_operation(
            |this| &mut this.run_operation,
            move |cancellation| async move { backend.run(request, cancellation).await },
            |this, generation, result, cx| {
                match result {
                    Ok(report) => {
                        if !this.run_operation.succeed(generation) {
                            return;
                        }
                        this.apply_report(report, cx);
                    }
                    Err(error) => {
                        if !Self::fail(
                            &mut this.errors.run,
                            &mut this.run_operation,
                            generation,
                            error,
                        ) {
                            return;
                        }
                    }
                }
                cx.notify();
            },
            cx,
        );
    }

    pub(super) fn apply_report(&mut self, report: IndexLabReport, cx: &mut Context<Self>) {
        self.chart = Arc::from(chart_points(&report));
        self.configuration_rows = configuration_rows(&report);
        self.configuration_grid = configuration_grid(&self.configuration_rows, cx);
        self.selected_configuration = self.configuration_rows.first().map(|row| row.id.clone());
        self.report = Some(Arc::new(report));
        self.rebuild_query_grid(cx);
        self.rebuild_attempt_grid(cx);
        self.refresh_objective(cx);
        self.controls_dirty = true;
        self.section = LabSection::Results;
    }

    pub(super) fn rebuild_query_grid(&mut self, cx: &mut Context<Self>) {
        let Some(report) = &self.report else {
            return;
        };
        let Some(selected) = &self.selected_configuration else {
            return;
        };
        let Some(configuration) = report.configuration(selected) else {
            return;
        };
        self.query_rows = query_rows(configuration);
        // Problem queries lead `query_rows`, so the grid's rows are a
        // prefix of it and a grid row index still finds its query.
        let shown = if self.show_all_queries {
            self.query_rows.len()
        } else {
            problem_query_count(&self.query_rows)
        };
        self.query_grid = query_grid(&self.query_rows[..shown], cx);
        if self
            .selected_query
            .as_ref()
            .is_none_or(|selected| !self.query_rows.iter().any(|row| &row.query_id == selected))
        {
            self.selected_query = self.query_rows.first().map(|row| row.query_id.clone());
        }
        self.rebuild_attempt_grid(cx);
        self.controls_dirty = true;
    }

    pub(super) fn toggle_all_queries(&mut self, cx: &mut Context<Self>) {
        self.show_all_queries = !self.show_all_queries;
        self.rebuild_query_grid(cx);
        cx.notify();
    }

    pub(super) fn rebuild_attempt_grid(&mut self, cx: &mut Context<Self>) {
        let query = self.report.as_ref().and_then(|report| {
            let configuration = self.selected_configuration.as_deref()?;
            let query = self.selected_query.as_deref()?;
            selected_query(report, configuration, query)
        });
        self.attempt_rows = query.map(attempt_rows).unwrap_or_default();
        self.attempt_grid = attempt_grid(&self.attempt_rows, cx);
        self.parse_plan(cx);
        self.controls_dirty = true;
    }

    /// How many of `query_rows` the Queries grid lists: all of them, or
    /// only the problem queries, which lead the list.
    pub(super) fn listed_query_count(&self) -> usize {
        if self.show_all_queries {
            self.query_rows.len()
        } else {
            problem_query_count(&self.query_rows)
        }
    }

    /// The query the Results page's buttons act on: the grid's selected
    /// row, else the selected query while the grid lists it, else the first
    /// listed row. Never a query the problem-only filter hides.
    pub(super) fn listed_query(&self, cx: &App) -> Option<String> {
        let listed = &self.query_rows[..self.listed_query_count()];
        self.query_grid
            .as_ref()
            .and_then(|grid| selected_source_row(grid, cx))
            .and_then(|row| listed.get(row))
            .or_else(|| {
                let selected = self.selected_query.as_ref()?;
                listed.iter().find(|row| &row.query_id == selected)
            })
            .or_else(|| listed.first())
            .map(|row| row.query_id.clone())
    }

    /// Point the Evidence page at the listed query the Results page acts on.
    fn select_listed_query(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(query) = self.listed_query(cx) else {
            return false;
        };
        if self.selected_query.as_ref() != Some(&query) {
            self.selected_query = Some(query);
            self.rebuild_attempt_grid(cx);
        }
        true
    }

    pub(super) fn show_evidence(&mut self, cx: &mut Context<Self>) {
        if !self.select_listed_query(cx) {
            return;
        }
        self.section = LabSection::Evidence;
        cx.notify();
    }

    /// Results page: look up the missed records of the listed query.
    pub(super) fn look_up_listed_missed(&mut self, cx: &mut Context<Self>) {
        if self.select_listed_query(cx) {
            self.look_up_missed(cx);
        }
    }

    pub(super) fn select_configuration_row(&mut self, cx: &mut Context<Self>) {
        let selected = self
            .configuration_grid
            .as_ref()
            .and_then(|grid| selected_source_row(grid, cx))
            .and_then(|row| self.configuration_rows.get(row))
            .map(|row| row.id.clone());
        if let Some(configuration) = selected {
            self.selected_configuration = Some(configuration);
            self.rebuild_query_grid(cx);
        }
        cx.notify();
    }

    pub(super) fn look_up_missed(&mut self, cx: &mut Context<Self>) {
        let Some(query) = self.report.as_ref().and_then(|report| {
            let configuration = self.selected_configuration.as_deref()?;
            let query = self.selected_query.as_deref()?;
            selected_query(report, configuration, query)
        }) else {
            self.status = Some("lance.index_lab.select_query_first");
            cx.notify();
            return;
        };
        if query.missed_ids.is_empty() {
            self.status = Some("lance.index_lab.no_missed_records");
            cx.notify();
            return;
        }
        let Some(id_column) = self.form.id_column.clone() else {
            return;
        };
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let request = RecordLookup::new(&self.table, self.version, id_column)
            .with_ids(query.missed_ids.clone());
        self.status = None;
        self.errors.records = None;
        self.spawn_operation(
            |this| &mut this.records_operation,
            move |cancellation| async move { backend.records(request, cancellation).await },
            |this, generation, result, cx| {
                match result {
                    Ok(rows) => {
                        if !this.records_operation.succeed(generation) {
                            return;
                        }
                        this.record_grid = build_result_grid(
                            &ToolQuerySet {
                                columns: rows.columns,
                                rows: rows.rows,
                            },
                            cx,
                        );
                    }
                    Err(error) => {
                        if !Self::fail(
                            &mut this.errors.records,
                            &mut this.records_operation,
                            generation,
                            error,
                        ) {
                            return;
                        }
                    }
                }
                this.section = LabSection::Evidence;
                cx.notify();
            },
            cx,
        );
    }

    pub(super) fn start_apply(&mut self, cx: &mut Context<Self>) {
        if self.closed {
            return;
        }
        if !self.can_write || self.historical() {
            self.errors.apply = Some(ManagementError::detected(
                crate::lance::management_backend::DetectedClass::InvalidApproval,
                "lance.index_lab.read_only_apply_blocked",
            ));
            cx.notify();
            return;
        }
        let Some(candidate) = self.selected_candidate(cx) else {
            self.status = Some("lance.index_lab.select_outcome_first");
            cx.notify();
            return;
        };
        let Some(catalog) = self.catalog.clone() else {
            self.errors.apply = Some(ManagementError::detected(
                crate::lance::management_backend::DetectedClass::InvalidApproval,
                "lance.index_lab.read_only_apply_blocked",
            ));
            cx.notify();
            return;
        };
        let intent = candidate.intent(&self.table);
        self.errors.apply = None;
        self.apply_receipt = None;
        self.spawn_operation(
            |this| &mut this.apply_operation,
            move |cancellation| async move { catalog.preview(intent, cancellation).await },
            |this, generation, result, cx| {
                match result {
                    Ok(preview) => {
                        if !this.apply_operation.succeed(generation) {
                            return;
                        }
                        this.apply_review = Some(ApplyReview::new(preview));
                        this.controls_dirty = true;
                    }
                    Err(error) => {
                        if !Self::fail(
                            &mut this.errors.apply,
                            &mut this.apply_operation,
                            generation,
                            error,
                        ) {
                            return;
                        }
                    }
                }
                cx.notify();
            },
            cx,
        );
    }

    pub(super) fn set_apply_approval(&mut self, approved: bool, cx: &mut Context<Self>) {
        if let Some(review) = &mut self.apply_review {
            review.one_time_approval = approved;
        }
        cx.notify();
    }

    pub(super) fn cancel_apply(&mut self, cx: &mut Context<Self>) {
        self.apply_review = None;
        self.controls_dirty = true;
        cx.notify();
    }

    pub(super) fn commit_apply(&mut self, cx: &mut Context<Self>) {
        if self.closed {
            return;
        }
        if !self.can_write || self.historical() {
            self.errors.apply = Some(ManagementError::detected(
                crate::lance::management_backend::DetectedClass::InvalidApproval,
                "lance.index_lab.read_only_apply_blocked",
            ));
            cx.notify();
            return;
        }
        let Some(catalog) = self.catalog.clone() else {
            return;
        };
        let Some(review) = self.apply_review.clone() else {
            return;
        };
        if !review.can_commit() {
            return;
        }
        // The approval is consumed here: whatever happens next, the review is
        // gone and a second click cannot repeat the write.
        self.apply_review = None;
        self.errors.apply = None;
        let approval = ApprovedCatalogAction {
            preview_id: review.preview.preview_id,
            operation_hash: review.preview.operation_hash,
        };
        self.spawn_operation(
            |this| &mut this.apply_operation,
            move |cancellation| async move { catalog.commit(approval, cancellation).await },
            |this, generation, result, cx| {
                match result {
                    Ok(receipt) => {
                        if !this.apply_operation.succeed(generation) {
                            return;
                        }
                        let new_version = receipt.new_version;
                        this.apply_receipt = Some(receipt.clone());
                        cx.emit(IndexLabEvent::Committed(receipt));
                        if let Some(version) = new_version {
                            this.observe_head(version, cx);
                        }
                    }
                    Err(error) => {
                        if !Self::fail(
                            &mut this.errors.apply,
                            &mut this.apply_operation,
                            generation,
                            error,
                        ) {
                            return;
                        }
                    }
                }
                cx.notify();
            },
            cx,
        );
    }

    pub(super) fn export_report(&mut self, rehearsal: bool, cx: &mut Context<Self>) {
        let stem = sanitize_filename(&self.table);
        let (filename, build): (
            String,
            Box<dyn FnOnce() -> serde_json::Result<String> + Send>,
        ) = if rehearsal {
            let Some(comparison) = self.comparison.as_ref().map(Arc::clone) else {
                return;
            };
            (
                format!("{stem}-index-candidates.json"),
                Box::new(move || serde_json::to_string_pretty(&*comparison)),
            )
        } else {
            let Some(report) = self.report.as_ref().map(Arc::clone) else {
                return;
            };
            (
                format!("{stem}-index-autopsy.json"),
                Box::new(move || report.to_json_pretty()),
            )
        };
        self.export_path = None;
        self.errors.export = None;
        // Serialization and the write both run off the UI thread: a large
        // report can take noticeable time to pretty-print.
        op_host::save_file_as(
            self,
            cx,
            |this| &mut this.export_operation,
            &filename,
            move |cancellation| {
                if cancellation.is_cancelled() {
                    return Err(ManagementError::Cancelled);
                }
                build().map_err(|error| ManagementError::failed(error.to_string()))
            },
            ManagementError::failed,
            |this, generation, written, cx| {
                match written {
                    Ok(Some(path)) => {
                        if !this.export_operation.succeed(generation) {
                            return;
                        }
                        this.errors.export = None;
                        this.export_path = Some(path.to_string_lossy().into_owned());
                    }
                    Ok(None) => {
                        this.export_operation.fail(
                            generation,
                            crate::lance::view_model::LanceErrorKind::Cancelled,
                        );
                    }
                    Err(error) => {
                        if !Self::fail(
                            &mut this.errors.export,
                            &mut this.export_operation,
                            generation,
                            error,
                        ) {
                            return;
                        }
                    }
                }
                cx.notify();
            },
        );
    }
}
