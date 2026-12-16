//! The search section and the hosted child panels.

use super::*;
use crate::lance::view_support::{DisabledWhy as _, reason};
use crate::lance::view_support::{filling_grid, primary_row_button};

use crate::lance::search_playground::{
    LoadedSearch, PlaygroundContext, PlaygroundEvent, PlaygroundMode, SearchPlaygroundPanel,
    VectorSnapshot, filter_semantics_key,
};

/// The search playground panel hosted by the Search section, with the
/// subscription that routes its events back here.
pub(super) struct PlaygroundSlot {
    pub(super) panel: Entity<SearchPlaygroundPanel>,
    _subscription: Subscription,
    /// The table view draws the panel's parts itself (so Run can sit after
    /// the filter fields), so it re-renders whenever the panel changes.
    _observation: Subscription,
}

impl LanceTableView {
    fn ensure_search_playground(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<SearchPlaygroundPanel> {
        if let Some(slot) = &self.search_playground {
            return slot.panel.clone();
        }
        let profile = self.profile.clone();
        let panel = cx.new(|cx| SearchPlaygroundPanel::new(profile, window, cx));
        let subscription = cx.subscribe_in(
            &panel,
            window,
            |this, _panel, event: &PlaygroundEvent, window, cx| {
                this.handle_playground_event(event, window, cx);
            },
        );
        let observation = cx.observe(&panel, |_, _, cx| cx.notify());
        self.search_playground = Some(PlaygroundSlot {
            panel: panel.clone(),
            _subscription: subscription,
            _observation: observation,
        });
        panel
    }

    fn playground_context(&self) -> PlaygroundContext {
        PlaygroundContext {
            connection_id: self.profile.id.0.to_string(),
            table: self.table.clone(),
            tab_version: self.version,
            resolved_version: self
                .schema_metadata
                .as_ref()
                .map(|schema| schema.resolved_version),
            vector: VectorSnapshot {
                vector_column: self.form.vector_column.clone(),
                vector_json: self.form.vector_json.clone(),
                top_k: self
                    .form
                    .top_k_value()
                    .unwrap_or(sqlly_lance::DEFAULT_SEARCH_K),
                metric: self.form.metric,
                execution: self.form.mode,
            },
            indexes: self.indexes.clone(),
            branch_checkout: self.is_branch_checkout(),
            id_column: self.retrieval_id_column(),
        }
    }

    fn handle_playground_event(
        &mut self,
        event: &PlaygroundEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(panel) = self
            .search_playground
            .as_ref()
            .map(|slot| slot.panel.clone())
        else {
            return;
        };
        match event {
            PlaygroundEvent::DraftChanged => {
                let panel = panel.read(cx);
                self.form.filter = panel.vector_filter();
                self.form.pinned_version = panel.pinned_version();
                self.invalidate_search(cx);
            }
            PlaygroundEvent::MetricChanged(metric) => {
                if self.form.metric != *metric {
                    self.form.metric = *metric;
                    self.selects_dirty = true;
                    self.invalidate_search(cx);
                }
            }
            PlaygroundEvent::RunRequested => self.run_search_section(cx),
            PlaygroundEvent::Load(loaded) => self.apply_loaded_search(loaded, window, cx),
            PlaygroundEvent::AboutToggled => cx.notify(),
        }
    }

    /// Puts a saved search's vector half into the form and reruns it when
    /// its inputs were stored.
    fn apply_loaded_search(
        &mut self,
        loaded: &LoadedSearch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(column) = &loaded.vector_column
            && self
                .form
                .vectors
                .iter()
                .any(|vector| &vector.path == column)
        {
            self.form.vector_column = Some(column.clone());
        }
        if let Some(json) = &loaded.vector_json {
            // Set the form first so the input's change event is a no-op.
            self.form.vector_json = json.clone();
            self.vector_input
                .update(cx, |input, cx| input.set_value(json.clone(), window, cx));
        }
        let top_k = loaded.top_k.to_string();
        self.form.top_k = top_k.clone();
        self.top_k_input
            .update(cx, |input, cx| input.set_value(top_k, window, cx));
        if let Some(metric) = loaded.metric {
            self.form.metric = metric;
        }
        if let Some(mode) = loaded.execution {
            self.form.mode = mode;
        }
        self.form.pinned_version = loaded.version;
        self.selects_dirty = true;
        self.invalidate_search(cx);
        if !loaded.inputs_missing {
            self.run_search_section(cx);
        }
    }

    /// Runs the search the playground mode asks for: vector and filtered
    /// vector through the table backend, full-text and hybrid in the panel.
    pub(super) fn run_search_section(&mut self, cx: &mut Context<Self>) {
        let Some(panel) = self
            .search_playground
            .as_ref()
            .map(|slot| slot.panel.clone())
        else {
            self.run_search(cx);
            return;
        };
        let mode = panel.read(cx).mode();
        if mode != PlaygroundMode::FullText
            && panel
                .update(cx, |panel, cx| panel.check_vector_run(cx))
                .is_err()
        {
            return;
        }
        self.form.filter = panel.read(cx).vector_filter();
        match mode {
            PlaygroundMode::Vector | PlaygroundMode::FilteredVector => self.run_search(cx),
            PlaygroundMode::FullText => match self.form.top_k_value() {
                Ok(k) => {
                    self.search_validation = None;
                    panel.update(cx, |panel, cx| panel.run_full_text(k, cx));
                }
                Err(error) => self.search_validation = Some(error),
            },
            PlaygroundMode::Hybrid => match self.form.validate(&self.table, self.version) {
                Ok(request) => {
                    self.search_validation = None;
                    panel.update(cx, |panel, cx| panel.run_hybrid(request, cx));
                }
                Err(error) => self.search_validation = Some(error),
            },
        }
        cx.notify();
    }

    fn playground_running(&self, cx: &App) -> bool {
        self.search_playground
            .as_ref()
            .is_some_and(|slot| slot.panel.read(cx).is_running())
    }

    /// Cancels a running full-text or hybrid search; `true` when one was.
    pub(super) fn cancel_search_playground(&mut self, cx: &mut Context<Self>) -> bool {
        match &self.search_playground {
            Some(slot) => slot.panel.update(cx, |panel, cx| panel.cancel(cx)),
            None => false,
        }
    }

    pub(super) fn render_search(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if self.schema.is_none() {
            if let Some(error) = &self.schema_error {
                return self.render_error_for(LanceSection::Schema, error, cx);
            }
            return self.render_operation(LanceSection::Schema, cx);
        }
        let has_full_text =
            !crate::lance::search_playground::full_text_columns(self.indexes.as_ref()).is_empty();
        if self.form.vectors.is_empty() && !has_full_text {
            return self.render_empty("lance.search.no_vector_columns");
        }
        let panel = self.ensure_search_playground(window, cx);
        let context = self.playground_context();
        panel.update(cx, |panel, cx| panel.set_context(context, window, cx));
        let (mode, owns_results, about_open) = {
            let panel = panel.read(cx);
            (panel.mode(), panel.owns_results(), panel.about_open())
        };
        let running = self.search_operation.is_active() || self.playground_running(cx);
        let cancel_requested = self.search_operation.phase() == OperationPhase::CancelRequested
            || panel.read(cx).cancel_requested();
        let run_button = if running {
            Button::new("lance-cancel-search")
                .disabled_why(reason(cancel_requested, "lance.disabled_reason.cancelling"))
                .label(crate::localization::text("lance.table.cancel_button"))
                .on_click(cx.listener(|this, _, _, cx| {
                    if !this.cancel_search_playground(cx) {
                        this.cancel_active_operation(cx);
                    }
                }))
                .into_any_element()
        } else {
            primary_row_button(
                "lance-run-search",
                "lance.search.run_search_button",
                false,
                cx.listener(|this, _, _, cx| this.run_search_section(cx)),
            )
        };
        let uses_vector = mode != PlaygroundMode::FullText;
        let parts = panel.update(cx, |panel, cx| panel.render_parts(window, cx));
        // Up front: the query (question, vector or text), the mode and Top
        // K. Column, execution, metric, filter and RRF k sit behind
        // Options, which summarises what differs from a fresh search.
        let essentials = div()
            .flex()
            .flex_row()
            .flex_shrink_0()
            .items_end()
            .gap(px(Theme::scaled(8.0)))
            .children(parts.essentials)
            .child(field(
                "lance.search.top_k_label",
                Input::new(&self.top_k_input)
                    .w(px(Theme::scaled(90.0)))
                    .into_any_element(),
            ));
        let options =
            self.render_search_options(uses_vector, parts.options, parts.filter_options, cx);
        // Run comes after every field it depends on (mode, filter, stage),
        // with Explain beside it; a hybrid search has no single plan, and
        // the disabled Explain says so.
        let explain_unavailable = (mode == PlaygroundMode::Hybrid)
            .then(|| crate::localization::text("lance.explain.hybrid_unavailable"));
        let run_row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(Theme::scaled(8.0)))
            .child(run_button)
            .children(uses_vector.then(|| {
                self.render_explain_buttons(LanceSection::Search, explain_unavailable, cx)
            }));
        let question = if uses_vector {
            self.render_question(window, cx)
        } else {
            None
        };
        let explain_panel = self.render_explain_panel(LanceSection::Search, cx);
        let controls = div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .gap(px(Theme::scaled(6.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)))
            .border_b_1()
            .border_color(Theme::border())
            .children(question)
            .children(uses_vector.then(|| {
                field(
                    "lance.search.raw_vector_label",
                    // Height comes from the state's auto-grow (3 to 6 rows,
                    // then it scrolls): a fixed height here let a long
                    // vector's rows paint over the controls below.
                    Textarea::new(&self.vector_input).into_any_element(),
                )
            }))
            .child(essentials)
            .child(options)
            .children(parts.notes)
            .child(run_row)
            .children(explain_panel)
            .child(parts.lower)
            .into_any_element();
        let validation = self.search_validation.as_ref().map(|error| {
            div()
                .px(px(Theme::scaled(12.0)))
                .py(px(Theme::scaled(4.0)))
                .text_color(Theme::error())
                .text_size(px(Theme::font_size_ratio(0.85)))
                .child(search_validation_text(error))
                .into_any_element()
        });
        if owns_results {
            let results = panel.read(cx).results_element();
            return div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .child(controls)
                .children(validation)
                .child(results)
                .into_any_element();
        }
        let summary = self.search_result.as_ref().map(|result| {
            let execution = match result.provenance.execution {
                SearchExecution::Exact => "lance.search.execution_exact",
                SearchExecution::Ann => "lance.search.execution_ann",
                SearchExecution::FullText => "lance.search.execution_full_text",
                SearchExecution::HybridRrf => "lance.search.execution_hybrid_rrf",
                SearchExecution::Unknown => "lance.search.execution_unknown",
            };
            let best = crate::lance::search_playground::best_match(
                &result.table.columns,
                &result.table.rows,
                &self.retrieval_id_column(),
            );
            let verdict = crate::lance::view_support::verdict_line(
                crate::lance::search_playground::search_verdict_text(
                    result.table.rows.len(),
                    result.elapsed_ms,
                    result.table.resolved_version,
                    self.schema_metadata
                        .as_ref()
                        .map(|schema| schema.resolved_version),
                    best.as_ref(),
                ),
                crate::lance::view_support::VerdictTone::Neutral,
            );
            div()
                .flex()
                .flex_col()
                .child(crate::lance::view_support::verdict_inset(verdict))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(Theme::scaled(2.0)))
                        .px(px(Theme::scaled(12.0)))
                        .text_size(px(Theme::font_size_ratio(0.85)))
                        .text_color(Theme::text_dim())
                        // How it ran and how to read the score sit behind the
                        // panel's "About this search" disclosure; the score header
                        // already says which way is better.
                        .when(about_open, |summary| {
                            summary
                                .child(crate::localization::text(execution))
                                .child(score_semantics_text(
                                    &result.provenance.score.column,
                                    result.provenance.score.smaller_is_better,
                                ))
                                .children(
                                    filter_semantics_key(result.provenance.filter)
                                        .map(crate::localization::text),
                                )
                        }),
                )
                .into_any_element()
        });
        let body = if let Some(error) = &self.search_error {
            self.render_error(error, cx)
        } else if self.search_result.is_some() {
            self.render_grid_with_inspector(cx)
        } else {
            self.render_operation(LanceSection::Search, cx)
        };
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(controls)
            .children(validation)
            .children(summary)
            .child(body)
            .into_any_element()
    }

    /// The Options disclosure: closed, one line naming the settings that
    /// differ from a fresh search ("approximate · filter set"); open, the
    /// vector column, execution, metric, text field and RRF k, then the
    /// filter and its stage. Each tab remembers whether it is open.
    fn render_search_options(
        &self,
        uses_vector: bool,
        panel_options: Vec<AnyElement>,
        filter_options: Vec<AnyElement>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let open = self.search_options_open;
        let toggle = crate::lance::view_support::disclosure_toggle(
            "lance-search-options",
            "lance.search.options.toggle",
            open,
            cx.listener(|this, _, _, cx| {
                this.search_options_open = !this.search_options_open;
                cx.notify();
            }),
        );
        if !open {
            let summary = self.search_option_overrides(cx).summary();
            return div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(Theme::scaled(6.0)))
                .child(toggle)
                .children(
                    (!summary.is_empty())
                        .then(|| crate::lance::view_support::note(summary.join(" · "))),
                )
                .into_any_element();
        }
        let mut first = div()
            .flex()
            .flex_row()
            .flex_shrink_0()
            .items_end()
            .gap(px(Theme::scaled(8.0)));
        if uses_vector {
            first = first
                .child(field(
                    "lance.search.vector_column_label",
                    Select::new(&self.vector_select)
                        .w(px(Theme::scaled(220.0)))
                        .into_any_element(),
                ))
                .child(field(
                    "lance.search.execution_label",
                    Select::new(&self.mode_select)
                        .w(px(Theme::scaled(160.0)))
                        .into_any_element(),
                ));
        }
        let first = first.children(panel_options);
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(6.0)))
            .child(toggle)
            .child(first)
            .when(!filter_options.is_empty(), |column| {
                column.child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_shrink_0()
                        .items_end()
                        .gap(px(Theme::scaled(8.0)))
                        .children(filter_options),
                )
            })
            .into_any_element()
    }

    /// The Options settings that differ from a fresh search's.
    fn search_option_overrides(
        &self,
        cx: &App,
    ) -> crate::lance::search_playground::OptionOverrides {
        let first_column = self.form.vectors.first().map(|vector| vector.path.as_str());
        let vector_column = self
            .form
            .vector_column
            .clone()
            .filter(|column| first_column.is_some_and(|first| first != column));
        let approximate = self.form.mode == SearchMode::Approximate;
        match &self.search_playground {
            Some(slot) => slot
                .panel
                .read(cx)
                .option_overrides(vector_column, approximate),
            None => crate::lance::search_playground::OptionOverrides::default(),
        }
    }

    pub(super) fn render_detective(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if let Some(view) = &self.detective_view {
            return view.clone().into_any_element();
        }
        if let Some(error) = &self.retrieval_error {
            return self.render_error(error, cx);
        }
        self.render_empty("lance.detective.query_empty")
    }

    pub(super) fn render_search_lab(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if let Some(view) = &self.search_lab_view {
            return view.clone().into_any_element();
        }
        if let Some(error) = &self.retrieval_error {
            return self.render_error(error, cx);
        }
        if self.lab_baseline.template().is_some() {
            return self.render_empty("lance.search_lab.results_empty");
        }
        // The lab's baseline and query suite come from a Search-tab run.
        div()
            .flex_1()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(Theme::scaled(8.0)))
            .text_color(Theme::text_dim())
            .child(crate::localization::text("lance.search_lab.needs_search"))
            .child(
                Button::new("lance-search-lab-go-to-search")
                    .label(crate::localization::text(
                        "lance.search_lab.go_to_search_button",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_section(LanceSection::Search, cx);
                    })),
            )
            .into_any_element()
    }

    pub(super) fn render_management(&mut self) -> AnyElement {
        self.management_view.as_ref().map_or_else(
            || div().flex_1().into_any_element(),
            |view| view.clone().into_any_element(),
        )
    }

    pub(super) fn render_time_machine(&mut self) -> AnyElement {
        self.time_machine_view.as_ref().map_or_else(
            || div().flex_1().into_any_element(),
            |view| view.clone().into_any_element(),
        )
    }

    pub(super) fn render_index_lab(&mut self) -> AnyElement {
        self.index_lab_view.as_ref().map_or_else(
            || div().flex_1().into_any_element(),
            |view| view.clone().into_any_element(),
        )
    }

    pub(super) fn render_observatory(&mut self) -> AnyElement {
        self.observatory_view.as_ref().map_or_else(
            || div().flex_1().into_any_element(),
            |view| view.clone().into_any_element(),
        )
    }

    pub(super) fn render_media(&mut self) -> AnyElement {
        self.media_view.as_ref().map_or_else(
            || div().flex_1().into_any_element(),
            |view| view.clone().into_any_element(),
        )
    }

    pub(super) fn render_grid_with_inspector(&self, _cx: &mut Context<Self>) -> AnyElement {
        let Some((_, grid)) = self.active_table() else {
            return div().flex_1().into_any_element();
        };
        if !self.inspector_visible {
            return div()
                .flex_1()
                .min_h_0()
                .child(filling_grid(grid))
                .into_any_element();
        }
        if self.inspector_expanded {
            return div()
                .flex_1()
                .min_h_0()
                .child(self.inspector.clone())
                .into_any_element();
        }
        match self.inspector_side {
            DockSide::Right => div()
                .flex()
                .flex_row()
                .flex_1()
                .min_h_0()
                .child(div().flex_1().min_w_0().min_h_0().child(filling_grid(grid)))
                .child(
                    div()
                        .w(px(Theme::scaled(360.0)))
                        .h_full()
                        .border_l_1()
                        .border_color(Theme::border())
                        .child(self.inspector.clone()),
                )
                .into_any_element(),
            DockSide::Bottom => div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .child(div().flex_1().min_h_0().child(filling_grid(grid)))
                .child(
                    div()
                        .h(px(Theme::scaled(260.0)))
                        .border_t_1()
                        .border_color(Theme::border())
                        .child(self.inspector.clone()),
                )
                .into_any_element(),
        }
    }
}

/// One sentence naming the score column ("_distance: lower values are
/// better."), not the column followed by a second "Distance:" label.
pub(super) fn score_semantics_text(column: &str, smaller_is_better: bool) -> String {
    let key = if smaller_is_better {
        "lance.search.distance_semantics"
    } else {
        "lance.search.similarity_semantics"
    };
    crate::localization::format(key, &[("column", column)])
}
