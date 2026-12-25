//! Search Lab runs: candidate lanes, experiments, judgments, preset
//! promotion and replay/code export.

use super::*;

impl SearchLabView {
    pub(super) fn add_candidate(&mut self, cx: &mut Context<Self>) {
        match self.draft.add_candidate() {
            Ok(index) => {
                self.selected_lane = index;
                self.validation = None;
                self.controls_dirty = true;
            }
            Err(error) => self.validation = Some(error),
        }
        cx.notify();
    }

    pub(super) fn remove_candidate(&mut self, cx: &mut Context<Self>) {
        match self.draft.remove_candidate(self.selected_lane) {
            Ok(()) => {
                self.selected_lane = self.selected_lane.saturating_sub(1).max(1);
                self.validation = None;
                self.controls_dirty = true;
            }
            Err(error) => self.validation = Some(error),
        }
        cx.notify();
    }

    pub(super) fn run_experiment(&mut self, cx: &mut Context<Self>) {
        if self.closed {
            return;
        }
        let top_k = self.lane_top_k_input.read(cx).value().to_string();
        if let Err(error) = self.draft.set_top_k(self.selected_lane, &top_k) {
            self.validation = Some(error);
            cx.notify();
            return;
        }
        let prepared = self.budget_draft.parse().and_then(|budgets| {
            self.draft.budgets = budgets;
            let embedder = self.run_embedder()?;
            let id = sqlly_retrieval::ExperimentId::from(format!(
                "exp-{}",
                uuid::Uuid::new_v4().simple()
            ));
            Ok((self.draft.freeze(id, chrono::Utc::now())?, embedder))
        });
        let (spec, embedder) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                self.validation = Some(error);
                cx.notify();
                return;
            }
        };
        let Some((generation, cancellation)) = self.run_operation.begin() else {
            return;
        };
        self.validation = None;
        self.run_error = None;
        self.run_summary = None;
        self.lane_failures.clear();
        self.export_success = None;
        self.promotion_success = None;
        let expected = spec.clone();
        let backend = self.backend.clone();
        op_host::spawn_blocking(
            cx,
            async move { backend.execute(spec, embedder, cancellation).await },
            move |this, result, cx| this.apply_experiment(generation, expected, result, cx),
        );
        cx.notify();
    }

    pub(super) fn apply_experiment(
        &mut self,
        generation: u64,
        spec: ExperimentSpec,
        result: BackendResult<ExperimentResult>,
        cx: &mut Context<Self>,
    ) {
        let result = result.and_then(|result| {
            if result.spec() != &spec {
                return Err(BackendError::new(
                    LanceErrorKind::Failed,
                    "experiment result does not match the frozen specification",
                ));
            }
            Ok(result)
        });
        match result {
            Ok(result) => {
                if !self.run_operation.succeed(generation) {
                    return;
                }
                // The run switches to Queries, so the outcome is said in the
                // tab bar's status slot, which every lab tab shows.
                self.run_summary = Some(search_lab_model::run_summary(&result));
                self.lane_failures = search_lab_model::lane_failures(&result);
                self.history.push(result);
                self.reset_comparison_selection();
                self.section = LabSection::Results;
                self.controls_dirty = true;
                self.rebuild_comparison_grids(cx);
            }
            Err(error) => {
                let kind = error.kind;
                if !self.run_operation.fail(generation, kind) {
                    return;
                }
                self.run_error = (kind != LanceErrorKind::Cancelled).then_some(error);
            }
        }
        cx.notify();
    }

    pub(super) fn reset_comparison_selection(&mut self) {
        self.selected_candidate = self.candidate_ids().into_iter().next();
        self.selected_query = self.result_query_ids().into_iter().next();
    }

    pub(super) fn candidate_ids(&self) -> Vec<String> {
        self.history.selected().map_or_else(Vec::new, |result| {
            result
                .spec()
                .lanes()
                .keys()
                .filter(|lane| *lane != result.spec().baseline_lane_id())
                .cloned()
                .collect()
        })
    }

    pub(super) fn result_query_ids(&self) -> Vec<String> {
        self.history.selected().map_or_else(Vec::new, |result| {
            result
                .spec()
                .suite()
                .queries
                .iter()
                .map(|query| query.id.as_str().to_owned())
                .collect()
        })
    }

    pub(super) fn rebuild_comparison_grids(&mut self, cx: &mut Context<Self>) {
        self.rebuild_comparison_grids_without_notify(cx);
        cx.notify();
    }

    pub(super) fn rebuild_comparison_grids_without_notify(&mut self, cx: &mut Context<Self>) {
        self.rebuild_tradeoffs_without_notify(cx);
        let Some(result) = self.history.selected() else {
            self.query_rows.clear();
            self.rank_rows.clear();
            self.metric_rows.clear();
            self.query_grid = None;
            self.rank_grid = None;
            self.metric_grid = None;
            return;
        };
        let Some(candidate) = self.selected_candidate.as_deref() else {
            return;
        };
        match search_lab_model::query_rows(result, candidate) {
            Ok(rows) => {
                self.query_rows = rows;
                self.query_grid = query_grid(&self.query_rows, cx);
            }
            Err(error) => self.validation = Some(error),
        }
        match search_lab_model::metric_rows(result, candidate) {
            Ok(rows) => {
                self.metric_rows = rows;
                self.metric_grid = metric_grid(&self.metric_rows, cx);
            }
            Err(error) => self.validation = Some(error),
        }
        self.rebuild_rank_grid_without_notify(cx);
    }

    pub(super) fn rebuild_rank_grid_without_notify(&mut self, cx: &mut Context<Self>) {
        let Some(result) = self.history.selected() else {
            return;
        };
        let (Some(candidate), Some(query)) = (
            self.selected_candidate.as_deref(),
            self.selected_query.as_deref(),
        ) else {
            self.rank_rows.clear();
            self.rank_grid = None;
            return;
        };
        match search_lab_model::rank_movement_rows(result, candidate, query) {
            Ok(rows) => {
                self.rank_rows = rows;
                self.rank_grid = rank_grid(&self.rank_rows, cx);
            }
            Err(error) => self.validation = Some(error),
        }
    }

    pub(super) fn rebuild_judgment_grid(&mut self, cx: &mut Context<Self>) {
        self.judgment_grid = judgment_grid(&self.draft, cx);
        cx.notify();
    }

    pub(super) fn show_selected_query_ranking(&mut self, cx: &mut Context<Self>) {
        let selected = self
            .query_grid
            .as_ref()
            .and_then(|grid| selected_source_row(grid, cx))
            .and_then(|row| self.query_rows.get(row))
            .map(|row| row.query_id.clone());
        let Some(query) = selected else {
            self.judgment_status = Some("lance.search_lab.select_query_first");
            cx.notify();
            return;
        };
        self.selected_query = Some(query);
        self.section = LabSection::Results;
        self.controls_dirty = true;
        self.rebuild_rank_grid_without_notify(cx);
        cx.notify();
    }

    pub(super) fn use_selected_hit_for_judgment(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let selected = self
            .rank_grid
            .as_ref()
            .and_then(|grid| selected_source_row(grid, cx))
            .and_then(|row| self.rank_rows.get(row))
            .map(|row| row.record_id.clone());
        let Some(record_id) = selected else {
            self.judgment_status = Some("lance.search_lab.select_hit_first");
            cx.notify();
            return;
        };
        if let Some(query) = self.selected_query.clone() {
            self.judgment_query = query;
        }
        self.judgment_record_input.update(cx, |input, cx| {
            input.set_value(record_id, window, cx);
        });
        self.section = LabSection::Judgments;
        self.controls_dirty = true;
        cx.notify();
    }

    pub(super) fn save_judgment(&mut self, cx: &mut Context<Self>) {
        let record_id = self.judgment_record_input.read(cx).value().to_string();
        let grade = self
            .judgment_grade_select
            .read(cx)
            .selected_index(cx)
            .map(|index| index.row as u32)
            .unwrap_or(0);
        match self
            .draft
            .set_human_judgment(&self.judgment_query, &record_id, grade)
        {
            Ok(()) => {
                self.validation = None;
                self.judgment_status = Some("lance.search_lab.judgment_saved");
                self.rebuild_judgment_grid(cx);
            }
            Err(error) => {
                self.validation = Some(error);
                self.judgment_status = None;
                cx.notify();
            }
        }
    }

    /// What Promote preset would save right now.
    pub(super) fn promotion_target(&self, cx: &App) -> PromotionTarget {
        PromotionTarget {
            result: self.history.selected_index(),
            winner: self.winner_lane.clone(),
            name: self.preset_name_input.read(cx).value().to_string(),
        }
    }

    /// The Promote preset question, while it still matches the run,
    /// winner and name it was asked about.
    pub(super) fn pending_promotion(&self, cx: &App) -> Option<&PromotionTarget> {
        self.promote_pending
            .as_ref()
            .filter(|pending| **pending == self.promotion_target(cx))
    }

    /// Promote preset: checks the preset can be built, then asks before
    /// writing it. Save preset in the question runs [`Self::promote_preset`].
    pub(super) fn request_promotion(&mut self, cx: &mut Context<Self>) {
        if self.promotion_preset(cx).is_none() {
            self.promote_pending = None;
            cx.notify();
            return;
        }
        self.validation = None;
        self.promote_error = None;
        self.promotion_success = None;
        self.promote_pending = Some(self.promotion_target(cx));
        self.promote_scroll_pending = true;
        cx.notify();
    }

    pub(super) fn cancel_promotion(&mut self, cx: &mut Context<Self>) {
        self.promote_pending = None;
        cx.notify();
    }

    /// The preset Promote preset would write, or `None` with the reason
    /// set as the validation message.
    fn promotion_preset(&mut self, cx: &App) -> Option<ExperimentPreset> {
        let Some(result) = self.history.selected() else {
            self.validation = Some(LabValidation::ResultRequired);
            return None;
        };
        let name = self.preset_name_input.read(cx).value().to_string();
        // The winner is frozen against the original baseline; with no winner
        // chosen the whole experiment is promoted.
        let spec = match &self.winner_lane {
            Some(winner) => lab_cost_model::winner_spec(
                result,
                winner,
                sqlly_retrieval::ExperimentId::from(format!(
                    "exp-{}",
                    uuid::Uuid::new_v4().simple()
                )),
                chrono::Utc::now(),
            ),
            None => Ok(result.spec().clone()),
        };
        match spec.and_then(|spec| {
            spec.preset(name)
                .map_err(|error| LabValidation::Spec(error.to_string()))
        }) {
            Ok(preset) => Some(preset),
            Err(error) => {
                self.validation = Some(error);
                None
            }
        }
    }

    /// Save preset in the Promote preset question: writes the preset the
    /// question described and brings its receipt into view.
    pub(super) fn promote_preset(&mut self, cx: &mut Context<Self>) {
        if self.pending_promotion(cx).is_none() {
            self.promote_pending = None;
            cx.notify();
            return;
        }
        self.promote_pending = None;
        let Some(preset) = self.promotion_preset(cx) else {
            cx.notify();
            return;
        };
        let Some((generation, cancellation)) = self.promote_operation.begin() else {
            return;
        };
        self.validation = None;
        self.promote_error = None;
        self.promotion_success = None;
        let backend = self.backend.clone();
        op_host::spawn_blocking(
            cx,
            async move { backend.promote(preset, cancellation).await },
            move |this, result, cx| {
                match result {
                    Ok(receipt) => {
                        if this.promote_operation.succeed(generation) {
                            this.promotion_success = Some(receipt);
                            this.promote_scroll_pending = true;
                        }
                    }
                    Err(error) => {
                        let kind = error.kind;
                        op_host::record_failure(
                            &mut this.promote_error,
                            &mut this.promote_operation,
                            generation,
                            kind,
                            error,
                        );
                    }
                }
                cx.notify();
            },
        );
        cx.notify();
    }

    pub(super) fn export_replay(&mut self, cx: &mut Context<Self>) {
        let (Some(result), Some(candidate)) =
            (self.history.selected_arc(), self.selected_candidate.clone())
        else {
            self.judgment_status = Some("lance.search_lab.result_required");
            cx.notify();
            return;
        };
        self.start_export(
            LabExportRequest::Replay {
                result,
                candidate_lane_id: candidate,
            },
            cx,
        );
    }

    pub(super) fn export_code(&mut self, cx: &mut Context<Self>) {
        let (Some(result), Some(candidate), Some(query)) = (
            self.history.selected_arc(),
            self.selected_candidate.clone(),
            self.selected_query.clone(),
        ) else {
            self.judgment_status = Some("lance.search_lab.result_required");
            cx.notify();
            return;
        };
        self.start_export(
            LabExportRequest::Code {
                result,
                lane_id: candidate,
                query_id: query,
                language: self.export_language,
            },
            cx,
        );
    }

    pub(super) fn copy_code(&mut self, cx: &mut Context<Self>) {
        let (Some(result), Some(candidate), Some(query)) = (
            self.history.selected_arc(),
            self.selected_candidate.clone(),
            self.selected_query.clone(),
        ) else {
            self.judgment_status = Some("lance.search_lab.result_required");
            cx.notify();
            return;
        };
        let request = LabExportRequest::Code {
            result,
            lane_id: candidate,
            query_id: query,
            language: self.export_language,
        };
        match lab_export_body(request) {
            Ok(code) => {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(code));
                self.export_error = None;
                self.judgment_status = Some("lance.search_lab.code_copied");
            }
            Err(error) => {
                self.export_error = Some(error);
            }
        }
        cx.notify();
    }

    pub(super) fn start_export(&mut self, request: LabExportRequest, cx: &mut Context<Self>) {
        let (filename, replay) = match &request {
            LabExportRequest::Replay { .. } => ("sqlly-search-lab-replay.json", true),
            LabExportRequest::Code { language, .. } => (lab_code_filename(*language), false),
        };
        op_host::start_file_export(self, cx, filename, replay, move || lab_export_body(request));
    }
}

/// Builds a replay bundle or generated code for an export; runs off the UI
/// thread.
pub(super) fn lab_export_body(request: LabExportRequest) -> Result<String, BackendError> {
    match request {
        LabExportRequest::Replay {
            result,
            candidate_lane_id,
        } => result
            .replay_bundle(&candidate_lane_id)
            .and_then(|bundle| bundle.to_json_pretty())
            .map_err(|error| BackendError::new(LanceErrorKind::Failed, error.to_string())),
        LabExportRequest::Code {
            result,
            lane_id,
            query_id,
            language,
        } => {
            let spec = result.spec();
            let query_id = sqlly_retrieval::QueryId::from(query_id);
            let Some(config) = spec
                .lanes()
                .get(&lane_id)
                .and_then(|lane| lane.configs().get(&query_id))
            else {
                return Err(BackendError::deferred(
                    LanceErrorKind::Failed,
                    crate::localization::deferred_text("lance.search_lab.unknown_lane"),
                ));
            };
            match generate_retrieval_code(language, config, spec.resolved_dataset()) {
                Ok(CodegenOutcome::Generated(code)) => Ok(code.code),
                Ok(CodegenOutcome::Unsupported(unsupported)) => Err(BackendError::new(
                    LanceErrorKind::Unsupported,
                    unsupported.reason,
                )),
                Err(error) => Err(BackendError::new(LanceErrorKind::Failed, error.to_string())),
            }
        }
    }
}
