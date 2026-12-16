//! The AI-workspace sections hosted by the table view: Ingestion & Chunking
//! Lab, RAG Trace Inspector and Projects. Each is created on first visit and
//! owns its operations; the trace inspector's Retrieval Detective hand-off
//! is resolved here because it needs this tab's dataset template.

use sqlly_retrieval::{SearchIntent, TraceDetectiveSeed, VectorMetric};

use super::super::ingestion::{IngestionEvent, IngestionLabView};
use super::super::model::parse_query_vector;
use super::super::projects::ProjectsView;
use super::super::traces::{TraceInspectorEvent, TraceInspectorView};
use super::*;

#[derive(Default)]
pub(super) struct WorkspaceViews {
    ingestion: Option<Entity<IngestionLabView>>,
    traces: Option<Entity<TraceInspectorView>>,
    projects: Option<Entity<ProjectsView>>,
}

impl LanceTableView {
    pub(super) fn ensure_workspace_views(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.section {
            LanceSection::Ingestion if self.workspace.ingestion.is_none() => {
                let profile = self.profile.clone();
                let view = cx.new(|cx| IngestionLabView::new(&profile, window, cx));
                let subscription = cx.subscribe_in(
                    &view,
                    window,
                    |_this, _view, event: &IngestionEvent, _window, cx| match event {
                        IngestionEvent::Written { .. } => cx.notify(),
                    },
                );
                self._subscriptions.push(subscription);
                self.workspace.ingestion = Some(view);
            }
            LanceSection::Traces if self.workspace.traces.is_none() => {
                let view = cx.new(|cx| TraceInspectorView::new(window, cx));
                let subscription = cx.subscribe_in(
                    &view,
                    window,
                    |this, view, event: &TraceInspectorEvent, _window, cx| match event {
                        TraceInspectorEvent::OpenInDetective {
                            seed,
                            vector_json,
                            query_text,
                            trace_finding,
                        } => {
                            if let Err(detail) = this.open_trace_in_detective(
                                seed,
                                vector_json,
                                query_text.clone(),
                                trace_finding.clone(),
                                cx,
                            ) {
                                view.update(cx, |view, cx| {
                                    view.detective_handoff_failed(detail, cx)
                                });
                            }
                        }
                    },
                );
                self._subscriptions.push(subscription);
                self.workspace.traces = Some(view);
            }
            LanceSection::Projects if self.workspace.projects.is_none() => {
                self.workspace.projects = Some(cx.new(|cx| ProjectsView::new(window, cx)));
            }
            _ => {}
        }
    }

    pub(super) fn render_workspace_section(&self) -> AnyElement {
        let view = match self.section {
            LanceSection::Ingestion => self
                .workspace
                .ingestion
                .as_ref()
                .map(|view| view.clone().into_any_element()),
            LanceSection::Traces => self
                .workspace
                .traces
                .as_ref()
                .map(|view| view.clone().into_any_element()),
            LanceSection::Projects => self
                .workspace
                .projects
                .as_ref()
                .map(|view| view.clone().into_any_element()),
            _ => None,
        };
        view.unwrap_or_else(|| div().flex_1().into_any_element())
    }

    pub(super) fn refresh_workspace_section(&mut self, cx: &mut Context<Self>) {
        match self.section {
            LanceSection::Ingestion => {
                if let Some(view) = &self.workspace.ingestion {
                    view.update(cx, |view, cx| view.refresh(cx));
                }
            }
            LanceSection::Traces => {
                if let Some(view) = &self.workspace.traces {
                    view.update(cx, |view, cx| view.refresh(cx));
                }
            }
            LanceSection::Projects => {
                if let Some(view) = &self.workspace.projects {
                    view.update(cx, |view, cx| view.refresh(cx));
                }
            }
            _ => {}
        }
    }

    /// Cancels the shown workspace section's work (`only_active`) or all of
    /// it; `true` when anything was running.
    pub(super) fn cancel_workspace_operations(
        &mut self,
        only_active: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let section = self.section;
        let mut cancelled = false;
        if let Some(view) = &self.workspace.ingestion
            && (!only_active || section == LanceSection::Ingestion)
        {
            cancelled |= view.update(cx, |view, cx| view.cancel_active_operation(cx));
        }
        if let Some(view) = &self.workspace.traces
            && (!only_active || section == LanceSection::Traces)
        {
            cancelled |= view.update(cx, |view, cx| view.cancel_active_operation(cx));
        }
        if let Some(view) = &self.workspace.projects
            && (!only_active || section == LanceSection::Projects)
        {
            cancelled |= view.update(cx, |view, cx| view.cancel_active_operation(cx));
        }
        cancelled
    }

    pub(super) fn shutdown_workspace_views(&mut self) {
        self.workspace = WorkspaceViews::default();
    }

    /// Builds a Retrieval Detective case whose original run is the trace's
    /// recorded retrieval (labeled declared, not measured), pinned to this
    /// tab's dataset version and the trace's query vector (or the one the user
    /// pasted), and
    /// shows it in the Detective. Returns the reason when it cannot.
    fn open_trace_in_detective(
        &mut self,
        seed: &TraceDetectiveSeed,
        vector_json: &str,
        query_text: Option<String>,
        trace_finding: Option<crate::lance::traces::TraceSeedFinding>,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let Some(template) = self.query_template.clone() else {
            self.prepare_retrieval_backend(cx);
            return Err(crate::localization::text(
                "lance.traces.detective_not_ready",
            ));
        };
        // The trace ran on its own dataset version: pin the Detective there
        // rather than at the version this tab shows.
        let template = match seed.dataset.as_ref().and_then(|dataset| dataset.version) {
            Some(version) if version != template.resolved_dataset.version => self
                .build_query_template_at(&template.vector_column, version)
                .unwrap_or(template),
            _ => template,
        };
        let id_column = self.retrieval_id_column();
        // Without a pasted vector the Detective takes a text query instead,
        // resolved by its configured embedding provider.
        if vector_json.trim().is_empty() {
            let Some(detective) = self.detective_view.clone() else {
                self.prepare_retrieval_backend(cx);
                return Err(crate::localization::text(
                    "lance.traces.detective_not_ready",
                ));
            };
            detective.update(cx, |view, cx| {
                view.seed_from_case(
                    None,
                    seed.target.to_string(),
                    id_column,
                    query_text,
                    trace_finding,
                    cx,
                )
            });
            self.set_section(LanceSection::Detective, cx);
            return Ok(());
        }
        let vector = parse_query_vector(vector_json, Some(template.model.dimensions))
            .map_err(|_| {
                crate::localization::format(
                    "lance.traces.detective_bad_vector",
                    &[("dimensions", template.model.dimensions)],
                )
            })?
            .into_iter()
            .map(f64::from)
            .collect();
        let top_k = seed
            .recorded_retrieval
            .as_ref()
            .map_or(1, Vec::len)
            .clamp(1, MAX_SEARCH_RESULTS);
        let config = SearchIntent::raw_vector(
            template.dataset.clone(),
            template.model.clone(),
            template.vector_column.clone(),
            VectorMetric::Euclidean,
            vector,
            top_k,
        );
        let case = seed
            .detective_case(config, template.resolved_dataset.clone(), &id_column)
            .map_err(|error| error.to_string())?;
        let Some(detective) = self.detective_view.clone() else {
            self.prepare_retrieval_backend(cx);
            return Err(crate::localization::text(
                "lance.traces.detective_not_ready",
            ));
        };
        detective.update(cx, |view, cx| {
            view.seed_from_case(
                Some(&case),
                seed.target.to_string(),
                id_column,
                query_text,
                trace_finding,
                cx,
            )
        });
        self.set_section(LanceSection::Detective, cx);
        Ok(())
    }
}
