//! Observatory backend work: loading the schema, profiling a vector column,
//! and looking up the records behind anomalies, points and drift.

use super::*;

impl ObservatoryView {
    pub(super) fn load(&mut self, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let table = self.table.clone();
        let version = self.version;
        self.spawn_operation(
            |this| &mut this.load_operation,
            move |cancellation| async move {
                let schema = backend
                    .schema(&table, version, cancellation.clone())
                    .await?;
                let versions = backend.versions(&table, cancellation).await?;
                Ok((schema, versions))
            },
            |this, generation, result, cx| {
                match result {
                    Ok((schema, versions)) => {
                        if !this.load_operation.succeed(generation) {
                            return;
                        }
                        this.errors.load = None;
                        this.form.set_schema(&schema, None);
                        // Comparing a version with itself is not a drift
                        // check, so the resolved head is left out of the list.
                        let mut versions: Vec<u64> = versions
                            .into_iter()
                            .filter(|version| *version != schema.resolved_version)
                            .collect();
                        versions.sort_unstable_by(|a, b| b.cmp(a));
                        if let Some(selected) = this.form.compare_version
                            && !versions.contains(&selected)
                        {
                            this.form.compare_version = None;
                        }
                        this.schema = Some(schema);
                        this.versions = versions;
                        this.controls_dirty = true;
                    }
                    Err(error) => {
                        if !Self::fail(
                            &mut this.errors.load,
                            &mut this.load_operation,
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

    pub(super) fn label_candidates(&self) -> Vec<String> {
        self.schema
            .as_ref()
            .map(|schema| {
                self.form
                    .label_candidates(schema)
                    .into_iter()
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(super) fn invalidate_report(&mut self) {
        self.run = None;
        if self.report.take().is_some() {
            self.clear_result_grids();
        }
    }

    pub(super) fn clear_result_grids(&mut self) {
        self.points.clear();
        self.selected_ids.clear();
        self.selected_point = None;
        self.query_overlay = None;
        self.query_overlay_vector = None;
        self.lasso.clear();
        self.color_indices.clear();
        self.scatter_points_cache = None;
        self.evaluation = None;
        self.repair.clear();
        self.anomaly_grid = None;
        self.label_grid = None;
        self.histogram_grid = None;
        self.stats_grid = None;
        self.points_grid = None;
        self.drift_grid = None;
        self.rules_grid = None;
        self.drift_flag_grid = None;
        self.fixed_layout_grid = None;
        self.variable_layout_grid = None;
        self.component_grid = None;
        self.density_grid = None;
        self.review_grid = None;
    }

    /// What the run computes besides the profile. Rules ride along so the
    /// run's own evaluation names the exact revision it checked.
    pub(super) fn observatory_options(&self) -> ObservatoryOptions {
        ObservatoryOptions {
            projection: self.projection,
            component_distributions: true,
            density: Some(DensityOptions::default()),
            rules: self
                .rule_editor
                .set
                .clone()
                .filter(|set| !set.rules.is_empty() && set.validate().is_ok()),
        }
    }

    pub(super) fn profile(&mut self, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let Some(schema) = self.schema.as_ref() else {
            return;
        };
        let request = match self.form.request(&self.table, self.version, schema) {
            Ok(request) => request,
            Err(error) => {
                self.validation = Some(error);
                cx.notify();
                return;
            }
        };
        self.validation = None;
        let options = self.observatory_options();
        self.spawn_operation(
            |this| &mut this.profile_operation,
            move |cancellation| async move { backend.observe(request, options, cancellation).await },
            |this, generation, result, cx| {
                match result {
                    Ok(run) => {
                        if !this.profile_operation.succeed(generation) {
                            return;
                        }
                        this.errors.profile = None;
                        this.apply_run(run, cx);
                    }
                    Err(error) => {
                        if !Self::fail(
                            &mut this.errors.profile,
                            &mut this.profile_operation,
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

    pub(super) fn apply_run(&mut self, run: EmbeddingObservatoryRun, cx: &mut Context<Self>) {
        let report = Arc::new(run.profile.clone());
        self.selected_ids.clear();
        self.selected_point = None;
        self.query_overlay = None;
        self.query_overlay_vector = None;
        self.show_version_overlay = run.version_overlay.is_some();
        self.lasso.clear();
        self.scatter_points_cache = None;
        self.repair.clear();
        self.review_grid = None;
        if let Some(pca) = &report.pca {
            self.points = pca.points.clone();
            self.scatter_scale =
                ScatterScale::fit_with_overlay(&pca.points, run.version_overlay.as_ref());
            self.color_indices = label_color_indices(&pca.points);
        } else {
            self.points.clear();
            self.scatter_scale = ScatterScale::default();
            self.color_indices.clear();
        }
        // The selection was cleared above, so the table lists every point.
        self.rebuild_points_grid(cx);
        let labels = label_rows(&report.label_counts);
        self.label_grid = label_grid(&labels, cx);
        self.histogram_grid = histogram_grid(&report.norm_distribution.histogram, cx);
        self.stats_grid = stats_grid(&norm_stats(&report.norm_distribution), cx);
        self.drift_grid = report
            .drift
            .as_ref()
            .and_then(|drift| drift_grid(drift, cx));
        self.component_grid = run
            .components
            .as_ref()
            .and_then(|components| component_grid(components, cx));
        self.density_grid = run
            .density
            .as_ref()
            .and_then(|density| density_grid(density, cx));
        self.report = Some(report);
        self.rebuild_anomaly_grid(cx);
        self.rebuild_layout_grids(cx);
        // The run's own evaluation stands unless the rules changed since it
        // started; then the current revision is re-checked without a rescan.
        self.evaluation = match (&run.rule_evaluation, &self.rule_editor.set) {
            (Some(evaluation), Some(set))
                if evaluation.rule_set_id == set.id
                    && evaluation.rule_set_revision == set.revision
                    && !self.rule_editor.dirty =>
            {
                Some(evaluation.clone())
            }
            _ => None,
        };
        self.run = Some(Arc::new(run));
        if self.evaluation.is_none() {
            self.evaluate(cx);
        } else {
            self.rebuild_rule_grids(cx);
        }
    }

    pub(super) fn rebuild_points_grid(&mut self, cx: &mut Context<Self>) {
        let visible = self
            .visible_points()
            .into_iter()
            .cloned()
            .collect::<Vec<_>>();
        self.points_grid = points_grid(&visible, cx);
    }

    pub(super) fn visible_points(&self) -> Vec<&PcaPoint2d> {
        if self.selected_ids.is_empty() {
            self.points.iter().collect()
        } else {
            self.points
                .iter()
                .filter(|point| self.selected_ids.contains(&point.id))
                .collect()
        }
    }

    pub(super) fn look_up(
        &mut self,
        ids: Vec<String>,
        version: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let Some(id_column) = self.form.id_column.clone() else {
            return;
        };
        let request = RecordLookup::new(&self.table, version, id_column).with_ids(ids);
        self.spawn_operation(
            |this| &mut this.records_operation,
            move |cancellation| async move { backend.records(request, cancellation).await },
            |this, generation, result, cx| {
                match result {
                    Ok(rows) => {
                        if !this.records_operation.succeed(generation) {
                            return;
                        }
                        this.errors.records = None;
                        this.record_grid = metadata_grid(rows.columns, rows.rows, cx);
                        this.status = Some("lance.observatory.records_loaded");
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
                cx.notify();
            },
            cx,
        );
    }

    /// The anomaly table: only the checks that found something unless
    /// "Show all checks" is on.
    pub(super) fn rebuild_anomaly_grid(&mut self, cx: &mut Context<Self>) {
        let Some(report) = self.report.as_ref() else {
            self.anomaly_grid = None;
            self.anomaly_shown.clear();
            return;
        };
        let rows = anomaly_rows(report);
        self.anomaly_shown = visible_anomaly_rows(&rows, self.show_all_checks);
        let shown: Vec<AnomalyRow> = self
            .anomaly_shown
            .iter()
            .map(|index| rows[*index].clone())
            .collect();
        self.anomaly_grid = if shown.is_empty() {
            None
        } else {
            anomaly_grid(&shown, report.scanned_rows, cx)
        };
    }

    pub(super) fn look_up_examples(&mut self, cx: &mut Context<Self>) {
        let Some(index) = self
            .anomaly_grid
            .as_ref()
            .and_then(|grid| selected_source_row(grid, cx))
        else {
            self.status = Some("lance.observatory.select_anomaly_first");
            cx.notify();
            return;
        };
        let Some(report) = self.report.as_ref() else {
            return;
        };
        let rows = anomaly_rows(report);
        // The table may list only the checks that found something.
        let Some(row) = self
            .anomaly_shown
            .get(index)
            .and_then(|shown| rows.get(*shown))
        else {
            return;
        };
        if row.example_ids.is_empty() {
            self.status = Some("lance.observatory.no_example_records");
            cx.notify();
            return;
        }
        self.look_up(row.example_ids.clone(), report.resolved_version.into(), cx);
    }

    pub(super) fn look_up_point(&mut self, cx: &mut Context<Self>) {
        let Some(index) = self
            .points_grid
            .as_ref()
            .and_then(|grid| selected_source_row(grid, cx))
        else {
            self.status = Some("lance.observatory.select_point_first");
            cx.notify();
            return;
        };
        let visible = self.visible_points();
        let Some(point) = visible.get(index) else {
            return;
        };
        let Some(report) = self.report.as_ref() else {
            return;
        };
        self.look_up(vec![point.id.clone()], Some(report.resolved_version), cx);
    }

    pub(super) fn look_up_changed(&mut self, cx: &mut Context<Self>) {
        let Some(drift) = self
            .report
            .as_ref()
            .and_then(|report| report.drift.as_ref())
        else {
            self.status = Some("lance.observatory.no_drift");
            cx.notify();
            return;
        };
        if drift.changed_example_ids.is_empty() {
            self.status = Some("lance.observatory.no_example_records");
            cx.notify();
            return;
        }
        self.look_up(
            drift.changed_example_ids.clone(),
            Some(drift.compare_version),
            cx,
        );
    }

    /// Brings the lassoed points' source rows into the records grid. The
    /// lookup is bounded by the backend's record limit.
    pub(super) fn look_up_selection(&mut self, cx: &mut Context<Self>) {
        if self.selected_ids.is_empty() {
            return;
        }
        let Some(version) = self.report.as_ref().map(|report| report.resolved_version) else {
            return;
        };
        self.look_up(self.selected_ids.clone(), Some(version), cx);
    }

    pub(super) fn clear_selection(&mut self, cx: &mut Context<Self>) {
        self.selected_ids.clear();
        self.selected_point = None;
        self.lasso.clear();
        self.scatter_points_cache = None;
        self.rebuild_points_grid(cx);
        cx.notify();
    }
}
