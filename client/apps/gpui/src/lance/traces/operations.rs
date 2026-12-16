//! Import, exports and the Retrieval Detective hand-off. File reads and
//! serialization run off the UI thread under their own operation state.

use std::path::PathBuf;

use sqlly_lance::CancellationToken;
use sqlly_retrieval::{
    ChunkFate, EvaluationSuite, SuiteId, TraceImportLimits, trace_detective_seeds,
    trace_judged_query, trace_repro,
};

use super::super::op_host;
use super::super::view_model::LanceErrorKind;
use super::super::view_support::sanitize_filename;
use super::*;

#[derive(Debug)]
enum TraceExportError {
    Cancelled,
    Failed(String),
}

impl TraceInspectorView {
    pub(super) fn choose_file(&mut self, cx: &mut Context<Self>) {
        self.path_prompt = Some(op_host::pick_file(
            cx,
            "lance.traces.import_prompt",
            |this, path, cx| {
                this.path_prompt = None;
                this.read_traces(path, cx);
            },
        ));
    }

    /// Reads and validates the whole file off the UI thread. The import is
    /// atomic: a bad line keeps the previous library.
    pub(super) fn read_traces(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if self.closed {
            return;
        }
        self.error = None;
        self.import_detail_open = false;
        self.status = None;
        let shown_path = path.display().to_string();
        op_host::spawn_operation(
            self,
            cx,
            |this| &mut this.import_operation,
            move |cancellation| async move {
                let limits = TraceImportLimits::default();
                let text =
                    match op_host::read_bounded_text(&path, limits.max_bytes as u64, &cancellation)
                    {
                        Ok(text) => text,
                        Err(op_host::BoundedReadError::Cancelled) => return Ok(None),
                        Err(op_host::BoundedReadError::TooLarge { max_bytes }) => {
                            return Err(TraceError {
                                key: "lance.traces.too_large",
                                detail: max_bytes.to_string(),
                            });
                        }
                        Err(op_host::BoundedReadError::Io(error)) => {
                            return Err(TraceError {
                                key: "lance.traces.read_failed",
                                detail: format!("{}: {error}", path.display()),
                            });
                        }
                        Err(op_host::BoundedReadError::InvalidUtf8(error)) => {
                            return Err(TraceError {
                                key: "lance.traces.read_failed",
                                detail: format!("{}: {error}", path.display()),
                            });
                        }
                    };
                if cancellation.is_cancelled() {
                    return Ok(None);
                }
                TraceLibrary::import(&text, &limits)
                    .map(Some)
                    .map_err(|error| TraceError {
                        key: "lance.traces.import_failed",
                        detail: error.to_string(),
                    })
            },
            move |this, generation, result, cx| {
                match result {
                    Ok(None) => {
                        this.import_operation
                            .fail(generation, LanceErrorKind::Cancelled);
                    }
                    Ok(Some(library)) => {
                        if !this.import_operation.succeed(generation) {
                            return;
                        }
                        let redacted = this
                            .library
                            .as_ref()
                            .map_or(library.redacted, |old| old.redacted);
                        let mut library = library;
                        library.redacted = redacted;
                        this.status = Some(TraceStatus::Imported(library.entries.len()));
                        this.library = Some(library);
                        this.source_path = Some(shown_path);
                        this.rebuild_grids(cx);
                    }
                    Err(error) => {
                        op_host::record_failure(
                            &mut this.error,
                            &mut this.import_operation,
                            generation,
                            LanceErrorKind::Failed,
                            error,
                        );
                    }
                }
                cx.notify();
            },
        );
    }

    /// Minimal reproduction: query (fingerprint when redacted), pinned
    /// dataset, expectation and what each stage did. No content or scores.
    pub(super) fn export_repro(&mut self, cx: &mut Context<Self>) {
        let Some((trace, analysis)) = self.selected_for_export() else {
            return;
        };
        let name = format!("{}.repro.json", sanitize_filename(trace.trace_id.as_str()));
        self.save_export(cx, &name, TraceStatus::ReproSaved, move |cancellation| {
            if cancellation.is_cancelled() {
                return Err(TraceExportError::Cancelled);
            }
            let repro = trace_repro(&trace, &analysis);
            if cancellation.is_cancelled() {
                return Err(TraceExportError::Cancelled);
            }
            repro
                .to_json_pretty()
                .map_err(|error| TraceExportError::Failed(error.to_string()))
        });
    }

    /// A one-query regression suite requiring every expected chunk within
    /// the traced top K. Needs the query text, so redaction must be off.
    pub(super) fn export_suite(&mut self, cx: &mut Context<Self>) {
        let Some((trace, _)) = self.selected_for_export() else {
            return;
        };
        let name = format!("{}.suite.json", sanitize_filename(trace.trace_id.as_str()));
        self.save_export(cx, &name, TraceStatus::SuiteSaved, move |cancellation| {
            if cancellation.is_cancelled() {
                return Err(TraceExportError::Cancelled);
            }
            let query = trace_judged_query(&trace)
                .map_err(|error| TraceExportError::Failed(error.to_string()))?;
            let suite = EvaluationSuite::new(
                SuiteId::from(format!("rag-trace-{}", trace.trace_id)),
                format!("RAG trace {}", trace.trace_id),
                vec![query],
            );
            suite
                .validate()
                .map_err(|error| TraceExportError::Failed(error.to_string()))?;
            if cancellation.is_cancelled() {
                return Err(TraceExportError::Cancelled);
            }
            let mut json = serde_json::to_string_pretty(&suite)
                .map_err(|error| TraceExportError::Failed(error.to_string()))?;
            json.push('\n');
            Ok(json)
        });
    }

    pub(super) fn copy_trace_id(&mut self, cx: &mut Context<Self>) {
        if let Some(entry) = self.library.as_ref().and_then(TraceLibrary::selected) {
            let id = entry.trace.trace_id.to_string();
            op_host::copy_text_with_clipboard(id.clone(), cx);
            self.status = Some(TraceStatus::IdCopied(id));
            cx.notify();
        }
    }

    /// The selected trace as exports see it (redacted when the option is on)
    /// plus its analysis.
    fn selected_for_export(
        &self,
    ) -> Option<(sqlly_retrieval::RagTrace, sqlly_retrieval::TraceAnalysis)> {
        let library = self.library.as_ref()?;
        let entry = library.selected()?;
        Some((
            library.display_trace(entry).into_owned(),
            entry.analysis.clone(),
        ))
    }

    fn save_export(
        &mut self,
        cx: &mut Context<Self>,
        suggested: &str,
        make_status: fn(String) -> TraceStatus,
        build: impl FnOnce(&CancellationToken) -> Result<String, TraceExportError> + Send + 'static,
    ) {
        self.error = None;
        self.status = None;
        op_host::save_file_as(
            self,
            cx,
            |this| &mut this.export_operation,
            suggested,
            move |cancellation| {
                if cancellation.is_cancelled() {
                    return Err(TraceExportError::Cancelled);
                }
                let body = build(cancellation)?;
                if cancellation.is_cancelled() {
                    return Err(TraceExportError::Cancelled);
                }
                Ok(body)
            },
            TraceExportError::Failed,
            move |this, generation, result, cx| {
                match result {
                    Ok(Some(path)) => {
                        if this.export_operation.succeed(generation) {
                            this.status = Some(make_status(path.display().to_string()));
                        }
                    }
                    Ok(None) | Err(TraceExportError::Cancelled) => {
                        this.export_operation
                            .fail(generation, LanceErrorKind::Cancelled);
                    }
                    Err(TraceExportError::Failed(detail)) => {
                        op_host::record_failure(
                            &mut this.error,
                            &mut this.export_operation,
                            generation,
                            LanceErrorKind::Failed,
                            TraceError {
                                key: "lance.traces.export_failed",
                                detail,
                            },
                        );
                    }
                }
                cx.notify();
            },
        );
    }

    /// Seeds for expected chunks that never reached the model.
    pub(super) fn detective_seeds(&self) -> Vec<TraceDetectiveSeed> {
        self.library
            .as_ref()
            .and_then(TraceLibrary::selected)
            .map(|entry| trace_detective_seeds(&entry.trace, &entry.analysis))
            .unwrap_or_default()
    }

    pub(super) fn cycle_seed(&mut self, cx: &mut Context<Self>) {
        let count = self.detective_seeds().len();
        if count > 0 {
            self.seed_index = (self.seed_index + 1) % count;
            cx.notify();
        }
    }

    /// The Detective keeps its own expected-ID field; copying the chunk ID
    /// lets the user paste it there.
    pub(super) fn copy_seed_target(&mut self, cx: &mut Context<Self>) {
        let seeds = self.detective_seeds();
        if let Some(seed) = seeds.get(self.seed_index.min(seeds.len().saturating_sub(1))) {
            let target = seed.target.to_string();
            op_host::copy_text_with_clipboard(target.clone(), cx);
            self.status = Some(TraceStatus::ChunkCopied(target));
            cx.notify();
        }
    }

    pub(super) fn open_in_detective(&mut self, cx: &mut Context<Self>) {
        let seeds = self.detective_seeds();
        let Some(seed) = seeds.get(self.seed_index.min(seeds.len().saturating_sub(1))) else {
            return;
        };
        self.error = None;
        // The trace's own query vector goes across; the box is only there
        // for traces that did not record one.
        let vector_json = self
            .trace_vector_json()
            .unwrap_or_else(|| self.vector_input.read(cx).value().to_string());
        let query_text = self.library.as_ref().and_then(|library| {
            let entry = library.selected()?;
            library.display_trace(entry).query.text.clone()
        });
        cx.emit(TraceInspectorEvent::OpenInDetective {
            seed: seed.clone(),
            vector_json,
            query_text,
            trace_finding: self.seed_finding(&seed.target),
        });
    }

    /// The selected trace's recorded query vector as JSON, when it has one.
    /// Read from the imported trace, not the displayed one: the fingerprint
    /// option (on by default) governs what is shown and exported, and leaves
    /// the vector out of both, but the vector only crosses to the Detective
    /// inside the app.
    pub(super) fn trace_vector_json(&self) -> Option<String> {
        let library = self.library.as_ref()?;
        let vector = library.selected()?.trace.query.vector.clone()?;
        serde_json::to_string(&vector).ok()
    }

    pub(super) fn trace_vector_dimensions(&self) -> Option<usize> {
        let library = self.library.as_ref()?;
        Some(library.selected()?.trace.query.vector.as_ref()?.len())
    }

    /// Where the selected trace lost `target`, for the Detective to show
    /// next to its own verdict.
    pub(super) fn seed_finding(
        &self,
        target: &sqlly_retrieval::RecordId,
    ) -> Option<TraceSeedFinding> {
        let entry = self.library.as_ref()?.selected()?;
        seed_finding(&entry.analysis, target)
    }
}

/// Where `analysis` says `target` was lost first; `None` when it reached the
/// model or the trace stops before its fate is known.
pub(super) fn seed_finding(
    analysis: &sqlly_retrieval::TraceAnalysis,
    target: &sqlly_retrieval::RecordId,
) -> Option<TraceSeedFinding> {
    let lineage = analysis
        .lineage
        .iter()
        .find(|lineage| &lineage.chunk_id == target)?;
    let record = target.to_string();
    match &lineage.fate {
        ChunkFate::LostAt { stage, reason } => Some(TraceSeedFinding::LostAt {
            record,
            rank: lineage.retrieval_rank,
            stage: *stage,
            reason: *reason,
        }),
        ChunkFate::NotRetrieved => Some(TraceSeedFinding::NotRetrieved { record }),
        ChunkFate::SentToModel { .. } | ChunkFate::Undetermined { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use sqlly_retrieval::{
        DropReason, TraceImportLimits, TraceStage, analyze_rag_trace, import_rag_traces_jsonl,
    };

    use super::*;

    /// The budget-drop fixture: chunk-00042 was retrieved second and lost at
    /// context assembly to the token budget, which is what the Detective
    /// shows beside its verdict; the empty-retrieval trace never retrieved it.
    #[test]
    fn the_seed_finding_names_the_first_stage_that_lost_the_chunk() {
        let text =
            include_str!("../../../../../fixtures/lance-studio/traces/context-budget-drop.jsonl");
        let traces = import_rag_traces_jsonl(text, &TraceImportLimits::default()).unwrap();
        let target = sqlly_retrieval::RecordId::from("chunk-00042");
        let finding = |id: &str| {
            let trace = traces
                .iter()
                .find(|trace| trace.trace_id.as_str() == id)
                .unwrap();
            seed_finding(&analyze_rag_trace(trace), &target)
        };
        assert_eq!(
            finding("acme-e417-budget-drop"),
            Some(TraceSeedFinding::LostAt {
                record: "chunk-00042".into(),
                rank: Some(2),
                stage: TraceStage::Context,
                reason: Some(DropReason::TokenBudget),
            })
        );
        assert_eq!(
            finding("acme-e417-empty-retrieval"),
            Some(TraceSeedFinding::NotRetrieved {
                record: "chunk-00042".into()
            })
        );
    }
}
