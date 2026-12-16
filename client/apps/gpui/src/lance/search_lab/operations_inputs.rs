//! Query modes, embedder selection, budgets, cost rates and the trade-off
//! rows derived from the selected frozen result.

use super::*;

impl SearchLabView {
    /// List the FTS-indexed columns at the frozen dataset version so
    /// full-text and hybrid queries offer only fields the engine can search.
    pub(super) fn load_full_text_fields(&mut self, cx: &mut Context<Self>) {
        let Some(table) = self
            .draft
            .lanes
            .first()
            .and_then(|lane| lane.configs().values().next())
            .map(|config| config.dataset.table.clone())
        else {
            self.full_text_status = FullTextFieldStatus::Loaded;
            return;
        };
        let version = self.draft.resolved_dataset.version;
        let cancellation = self.full_text_cancellation.clone();
        let backend = self.backend.clone();
        self.full_text_status = FullTextFieldStatus::Loading;
        {
            let (table, cancellation, backend) =
                (table.clone(), cancellation.clone(), backend.clone());
            op_host::spawn_blocking(
                cx,
                async move {
                    backend
                        .vector_index_metrics(table, version, cancellation)
                        .await
                },
                |this, result, cx| {
                    if this.closed {
                        return;
                    }
                    // Unknown metrics never warn; the run still explains a
                    // mismatch per lane if one happens.
                    this.vector_index_metrics = result.unwrap_or_default();
                    cx.notify();
                },
            );
        }
        op_host::spawn_blocking(
            cx,
            async move { backend.full_text_fields(table, version, cancellation).await },
            |this, result, cx| {
                if this.closed {
                    return;
                }
                match result {
                    Ok(fields) => {
                        if this
                            .query_draft
                            .fts_field
                            .as_ref()
                            .is_none_or(|field| !fields.contains(field))
                        {
                            this.query_draft.fts_field = fields.first().cloned();
                        }
                        this.draft.full_text_fields = fields;
                        this.full_text_status = FullTextFieldStatus::Loaded;
                    }
                    Err(error) => this.full_text_status = FullTextFieldStatus::Failed(error),
                }
                this.controls_dirty = true;
                cx.notify();
            },
        );
    }

    pub(super) fn add_query(&mut self, cx: &mut Context<Self>) {
        match self.draft.add_query(&self.query_draft) {
            Ok(id) => {
                self.validation = None;
                self.setup_query = Some(id.as_str().to_owned());
                self.judgment_status = None;
                self.controls_dirty = true;
                self.rebuild_judgment_grid(cx);
            }
            Err(error) => {
                self.validation = Some(error);
                cx.notify();
            }
        }
    }

    pub(super) fn remove_setup_query(&mut self, cx: &mut Context<Self>) {
        let Some(query) = self.setup_query.clone() else {
            self.validation = Some(LabValidation::UnknownQuery);
            cx.notify();
            return;
        };
        match self.draft.remove_query(&query) {
            Ok(()) => {
                self.validation = None;
                self.setup_query = None;
                if self.judgment_query == query {
                    self.judgment_query = self
                        .draft
                        .suite
                        .queries
                        .first()
                        .map(|query| query.id.as_str().to_owned())
                        .unwrap_or_default();
                }
                self.controls_dirty = true;
                self.rebuild_judgment_grid(cx);
            }
            Err(error) => {
                self.validation = Some(error);
                cx.notify();
            }
        }
    }

    /// Choosing a provider pre-fills the frozen model's name, so the common
    /// case matches and a mismatch is something the user typed on purpose.
    pub(super) fn set_embedder_kind(&mut self, kind: EmbedderKind) {
        self.embedder_draft.kind = kind;
        if kind != EmbedderKind::None
            && self.embedder_draft.model_name.trim().is_empty()
            && let Some(model) = self.draft.frozen_query_model()
        {
            self.embedder_draft.model_name = model.provider_model_id.clone();
            self.controls_dirty = true;
        }
        self.validation = None;
    }

    pub(super) fn apply_budget_draft(&mut self, cx: &mut Context<Self>) {
        match self.budget_draft.parse() {
            Ok(budgets) => {
                self.draft.budgets = budgets;
                if matches!(
                    self.validation,
                    Some(LabValidation::LatencyBudget | LabValidation::CostBudget)
                ) {
                    self.validation = None;
                }
            }
            Err(error) => self.validation = Some(error),
        }
        cx.notify();
    }

    /// Loads saved cost rates for this connection profile off the UI thread.
    pub(super) fn load_cost_rates(&mut self, cx: &mut Context<Self>) {
        if self.closed {
            return;
        }
        let profile = self.rate_profile.clone();
        op_host::spawn_operation(
            self,
            cx,
            |this| &mut this.rate_store_operation,
            move |cancellation| async move {
                if cancellation.is_cancelled() {
                    return None;
                }
                Some(cost_rate_store::load_rates(&profile))
            },
            |this, generation, result, cx| {
                if this.closed {
                    return;
                }
                match result {
                    Some(rates) => {
                        if !this.rate_store_operation.succeed(generation) {
                            return;
                        }
                        this.cost_rates = rates;
                        this.rebuild_tradeoffs_without_notify(cx);
                    }
                    None => {
                        this.rate_store_operation
                            .fail(generation, LanceErrorKind::Cancelled);
                    }
                }
                cx.notify();
            },
        );
    }

    pub(super) fn add_cost_rate(&mut self, cx: &mut Context<Self>) {
        let result = self
            .inputs
            .rate_draft(cx)
            .parse()
            .and_then(|rate| lab_cost_model::upsert_rate(&mut self.cost_rates, rate));
        match result {
            Ok(()) => {
                self.validation = None;
                self.persist_cost_rates(cx);
                self.rebuild_tradeoffs_without_notify(cx);
            }
            Err(error) => self.validation = Some(error),
        }
        cx.notify();
    }

    /// Save the rates for this profile off the UI thread; a failed save keeps
    /// them for the session and says so.
    fn persist_cost_rates(&mut self, cx: &mut Context<Self>) {
        if self.closed {
            return;
        }
        self.rate_store_error = None;
        let profile = self.rate_profile.clone();
        let rates = self.cost_rates.clone();
        op_host::spawn_operation(
            self,
            cx,
            |this| &mut this.rate_store_operation,
            move |cancellation| async move {
                if cancellation.is_cancelled() {
                    return Ok(false);
                }
                cost_rate_store::save_rates(&profile, &rates).map(|()| true)
            },
            |this, generation, result, cx| {
                if this.closed {
                    return;
                }
                match result {
                    Ok(true) => {
                        if this.rate_store_operation.succeed(generation) {
                            this.rate_store_error = None;
                        }
                    }
                    Ok(false) => {
                        this.rate_store_operation
                            .fail(generation, LanceErrorKind::Cancelled);
                    }
                    Err(error) => {
                        op_host::record_failure(
                            &mut this.rate_store_error,
                            &mut this.rate_store_operation,
                            generation,
                            LanceErrorKind::Failed,
                            error.into_display_message(),
                        );
                    }
                }
                cx.notify();
            },
        );
    }

    pub(super) fn clear_cost_rates(&mut self, cx: &mut Context<Self>) {
        self.cost_rates = CostRates::default();
        self.persist_cost_rates(cx);
        self.rebuild_tradeoffs_without_notify(cx);
        cx.notify();
    }

    /// Pre-fill the rate form with the configured embedder's identity, which
    /// is what remote query embedding records as external usage.
    pub(super) fn prefill_rate_from_embedder(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(model) = self.draft.frozen_query_model().cloned() else {
            return;
        };
        self.inputs.rate_provider_input.update(cx, |input, cx| {
            input.set_value(model.provider.clone(), window, cx);
        });
        self.inputs.rate_model_input.update(cx, |input, cx| {
            input.set_value(model.provider_model_id.clone(), window, cx);
        });
        cx.notify();
    }

    pub(super) fn rebuild_tradeoffs_without_notify(&mut self, cx: &mut Context<Self>) {
        let (points, excluded) = lab_cost_model::tradeoff_points(self.history.results());
        self.tradeoff_points = Arc::from(points);
        self.tradeoff_excluded = excluded;
        let Some(result) = self.history.selected() else {
            self.lane_rows.clear();
            self.lane_grid = None;
            self.winner_lane = None;
            return;
        };
        match lab_cost_model::lane_summary_rows(result, &self.cost_rates) {
            Ok(rows) => {
                if !self
                    .winner_lane
                    .as_ref()
                    .is_some_and(|lane| rows.iter().any(|row| &row.lane_id == lane))
                {
                    self.winner_lane =
                        lab_cost_model::recommended_winner(&rows).map(|row| row.lane_id.clone());
                }
                self.lane_grid = lane_grid(&rows, cx);
                self.lane_rows = rows;
            }
            Err(error) => {
                self.lane_rows.clear();
                self.lane_grid = None;
                self.validation = Some(error);
            }
        }
        self.controls_dirty = true;
    }

    /// The embedder a run needs, or the reason it cannot run.
    pub(super) fn run_embedder(&self) -> Result<Option<EmbedderSettings>, LabValidation> {
        if !self.draft.requires_embedder() {
            return Ok(None);
        }
        self.embedder_draft
            .resolve(self.draft.frozen_query_model())
            .map(Some)
            .map_err(LabValidation::Embedder)
    }

    pub(super) fn sync_input_controls(
        &mut self,
        queries: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let setup_index = self
            .setup_query
            .as_ref()
            .and_then(|selected| queries.iter().position(|id| id == selected));
        let labels = queries
            .iter()
            .map(|id| crate::lance::retrieval_backend::query_display_name(id))
            .collect();
        self.inputs.setup_query_select.update(cx, |select, cx| {
            select.set_items(labels, window, cx);
            select.set_selected_index(setup_index.map(IndexPath::new), window, cx);
        });
        let fields = self.draft.full_text_fields.clone();
        let field_index = self
            .query_draft
            .fts_field
            .as_ref()
            .and_then(|selected| fields.iter().position(|field| field == selected));
        self.inputs.fts_field_select.update(cx, |select, cx| {
            select.set_items(fields, window, cx);
            select.set_selected_index(field_index.map(IndexPath::new), window, cx);
        });
        let kind = self.embedder_draft.kind.index();
        self.inputs.embedder_select.update(cx, |select, cx| {
            select.set_selected_index(Some(IndexPath::new(kind)), window, cx);
        });
        let model_name = self.embedder_draft.model_name.clone();
        self.inputs.embedder_model_input.update(cx, |input, cx| {
            if input.value() != model_name.as_str() {
                input.set_value(model_name, window, cx);
            }
        });
        let winner = self
            .winner_lane
            .as_ref()
            .and_then(|winner| self.lane_rows.iter().position(|row| &row.lane_id == winner));
        let lane_labels: Vec<String> = self
            .lane_rows
            .iter()
            .map(|row| lane_display_name(&row.lane_id))
            .collect();
        self.inputs.winner_select.update(cx, |select, cx| {
            select.set_items(lane_labels, window, cx);
            select.set_selected_index(winner.map(IndexPath::new), window, cx);
        });
    }
}
