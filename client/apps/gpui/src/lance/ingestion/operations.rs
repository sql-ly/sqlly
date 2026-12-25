//! Background work for the lab. Every backend call runs on the tokio
//! runtime under its own operation state; results from a cancelled or
//! superseded call are dropped. Writes happen only through `run_write`,
//! which requires a dry run of the same draft and the explicit approval.

use std::sync::Arc;

use sqlly_services::ingestion::{
    IngestionError, IngestionPipeline, PipelineConfig, SourceEnvironment, compare_strategies,
    export_pipeline, read_source,
};

use super::super::op_host;
use super::super::view_model::LanceErrorKind;
use super::evaluate::{SuiteEvaluation, SuiteLoadError, load_suite};
use super::model::{CANCELLED_KEY, ResumeState, lab_error, resume_state};
use super::*;

impl IngestionLabView {
    /// Inputs a relational source needs from the host: a query executor and
    /// the saved profile (credentials stay in the OS store).
    fn source_environment(&self) -> SourceEnvironment {
        let saved_profile = self.draft.connection_id.as_ref().and_then(|id| {
            self.relational_profiles
                .iter()
                .find(|profile| profile.id.0.to_string() == *id)
                .cloned()
        });
        SourceEnvironment {
            queries: Some(Arc::new(sqlly_services::DefaultQueryExecutor::new())),
            saved_profile,
        }
    }

    fn config_or_report(
        &mut self,
        build: fn(&IngestionDraft) -> Result<PipelineConfig, DraftError>,
    ) -> Option<PipelineConfig> {
        match build(&self.draft) {
            Ok(config) => {
                self.draft_error = None;
                Some(config)
            }
            Err(error) => {
                self.report_draft_error(error);
                None
            }
        }
    }

    /// Applies an ingestion failure, or a cancellation, to `operation`.
    fn fail(
        &mut self,
        operation: fn(&mut Self) -> &mut OperationState,
        generation: u64,
        error: LabError,
    ) {
        if error.is_cancelled() {
            operation(self).fail(generation, LanceErrorKind::Cancelled);
            return;
        }
        if operation(self).fail(generation, LanceErrorKind::Failed) {
            self.set_error(error);
        }
    }

    /// Reads a bounded preview of the source, read-only, with the column
    /// classifications (secret-looking columns are refused until approved).
    pub(super) fn preview_source(&mut self, cx: &mut Context<Self>) {
        let Some(config) = self.config_or_report(IngestionDraft::preview_config) else {
            cx.notify();
            return;
        };
        let env = self.source_environment();
        self.error = None;
        self.status = None;
        op_host::spawn_operation(
            self,
            cx,
            |this| &mut this.ops.preview,
            move |cancel| async move {
                let base = config.target.path.clone();
                read_source(&config, &base, &env, &cancel)
                    .await
                    .map_err(|error| lab_error(&error))
            },
            |this, generation, result, cx| {
                match result {
                    Ok(snapshot) => {
                        if !this.ops.preview.succeed(generation) {
                            return;
                        }
                        this.failed_at = None;
                        // The verdict line already says how many records
                        // were previewed; a second receipt would repeat it.
                        this.status = None;
                        this.source_columns = snapshot
                            .columns
                            .iter()
                            .map(|column| column.name.clone())
                            .collect();
                        this.snapshot = Some(snapshot);
                        this.rebuild_grids(cx);
                    }
                    Err(error) => this.fail(|this| &mut this.ops.preview, generation, error),
                }
                cx.notify();
            },
        );
    }

    /// The text the strategies are compared on: the sample box, else the
    /// first previewed record.
    fn sample_text(&self, cx: &App) -> Option<String> {
        let typed = self.sample_input.read(cx).value().to_string();
        if !typed.trim().is_empty() {
            return Some(typed);
        }
        self.snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.records.first())
            .map(|record| record.text.clone())
    }

    pub(super) fn compare_chunks(&mut self, cx: &mut Context<Self>) {
        let strategies = match self.draft.comparison_strategies() {
            Ok(strategies) => strategies,
            Err(error) => {
                self.report_draft_error(error);
                cx.notify();
                return;
            }
        };
        let tokenizer = match self.draft.tokenizer() {
            Ok(tokenizer) => tokenizer,
            Err(error) => {
                self.report_draft_error(error);
                cx.notify();
                return;
            }
        };
        let max_input = self
            .draft
            .embedding()
            .ok()
            .and_then(|embedding| embedding.max_input_tokens);
        let Some(text) = self.sample_text(cx) else {
            self.draft_error = None;
            self.status = Some(("lance.ingestion.sample_missing", String::new()));
            cx.notify();
            return;
        };
        self.draft_error = None;
        op_host::spawn_operation(
            self,
            cx,
            |this| &mut this.ops.chunks,
            move |_cancel| async move {
                let configs: Vec<_> = strategies
                    .iter()
                    .map(|(_, config)| config.clone())
                    .collect();
                let previews = compare_strategies(&text, &configs, &tokenizer, max_input);
                strategies
                    .into_iter()
                    .map(|(kind, _)| kind)
                    .zip(previews)
                    .collect::<Vec<_>>()
            },
            |this, generation, previews, cx| {
                if !this.ops.chunks.succeed(generation) {
                    return;
                }
                let selected = StrategyKind::ALL
                    .iter()
                    .position(|kind| *kind == this.draft.strategy)
                    .unwrap_or(0);
                this.previews = previews;
                this.preview_index = selected.min(this.previews.len().saturating_sub(1));
                this.rebuild_grids(cx);
                cx.notify();
            },
        );
    }

    fn pipeline(&self, config: PipelineConfig) -> Result<IngestionPipeline, IngestionError> {
        crate::lance::management_backend::install_default_write_audit();
        let base = config.target.path.clone();
        Ok(
            IngestionPipeline::new(config, base)?
                .with_source_environment(self.source_environment()),
        )
    }

    /// Dry run: reads the source and diffs it against the destination; no
    /// provider call and no write.
    pub(super) fn plan(&mut self, cx: &mut Context<Self>) {
        let Some(config) = self.config_or_report(IngestionDraft::to_config) else {
            cx.notify();
            return;
        };
        let pipeline = match self.pipeline(config) {
            Ok(pipeline) => pipeline,
            Err(error) => {
                self.set_error(lab_error(&error));
                cx.notify();
                return;
            }
        };
        self.error = None;
        self.status = None;
        self.failed_at = None;
        op_host::spawn_operation(
            self,
            cx,
            |this| &mut this.ops.pipeline,
            move |cancel| async move {
                pipeline
                    .plan(&cancel)
                    .await
                    .map_err(|error| lab_error(&error))
            },
            |this, generation, result, cx| {
                match result {
                    Ok(plan) => {
                        if !this.ops.pipeline.succeed(generation) {
                            return;
                        }
                        this.status =
                            Some(("lance.ingestion.plan_ready", plan.target.table.clone()));
                        this.plan = Some(plan);
                        this.rebuild_grids(cx);
                    }
                    Err(error) => this.fail(|this| &mut this.ops.pipeline, generation, error),
                }
                cx.notify();
            },
        );
    }

    /// Writes the target after the dry run of this same draft. `resume`
    /// only differs in what it requires: a failed run of the same pipeline,
    /// which the backend picks up by its run key.
    pub(super) fn run_write(&mut self, resume: bool, cx: &mut Context<Self>) {
        let production =
            self.draft.isolation == sqlly_services::ingestion::TargetIsolation::Production;
        if !self.profile_writable
            || self.plan.is_none()
            || !self.draft.approvals.target_write
            || (production && !self.draft.approvals.production_write)
        {
            return;
        }
        let Some(config) = self.config_or_report(IngestionDraft::to_config) else {
            cx.notify();
            return;
        };
        if resume {
            let hash = config.config_hash();
            let resumable = self
                .selected_history_run(cx)
                .is_some_and(|run| resume_state(run, Some(&hash)) == ResumeState::Resumable);
            if !resumable {
                return;
            }
        }
        let mut options = self.draft.run_options(true);
        if resume {
            options.resume = true;
        }
        let suite_path = self.draft.suite_path();
        let evaluation = (
            config.embedding.clone(),
            if self.draft.judge_chunks {
                "chunk_id"
            } else {
                "source_id"
            },
            self.draft.approvals.network,
        );
        let pipeline = match self.pipeline(config) {
            Ok(pipeline) => pipeline,
            Err(error) => {
                self.set_error(lab_error(&error));
                cx.notify();
                return;
            }
        };
        let target = pipeline.target_path();
        self.error = None;
        self.status = None;
        self.failed_at = None;
        op_host::spawn_operation(
            self,
            cx,
            |this| &mut this.ops.pipeline,
            move |cancel| async move {
                // The suite is read before the run starts, so a bad file
                // stops it before anything is written.
                let pipeline = match suite_path {
                    Some(path) => {
                        let suite = load_suite(&path, &cancel).map_err(|error| match error {
                            SuiteLoadError::Cancelled => LabError::new(CANCELLED_KEY, ""),
                            SuiteLoadError::Failed(detail) => {
                                LabError::new("lance.ingestion.suite_failed", detail)
                            }
                        })?;
                        let (embedding, id_column, approve_network) = evaluation;
                        pipeline.with_evaluation(Arc::new(SuiteEvaluation {
                            suite,
                            id_column,
                            embedding,
                            approve_network,
                        }))
                    }
                    None => pipeline,
                };
                pipeline
                    .run(options, &cancel)
                    .await
                    .map_err(|error| lab_error(&error))
            },
            move |this, generation, result, cx| {
                match result {
                    Ok(run) => {
                        if !this.ops.pipeline.succeed(generation) {
                            return;
                        }
                        let table = run.target.table.clone();
                        this.status = Some(("lance.ingestion.run_finished", table.clone()));
                        if !run.destination_commits.is_empty() {
                            cx.emit(IngestionEvent::Written {
                                path: target.clone(),
                                table,
                            });
                        }
                        this.run = Some(run);
                        this.rebuild_grids(cx);
                        this.load_history(cx);
                    }
                    Err(error) => this.fail(|this| &mut this.ops.pipeline, generation, error),
                }
                cx.notify();
            },
        );
    }

    /// Lists saved run checkpoints for the current destination, newest
    /// first as the store returns them. Silent when the draft is incomplete.
    pub(super) fn load_history(&mut self, cx: &mut Context<Self>) {
        let Ok(config) = self.draft.to_config() else {
            return;
        };
        let base = config.target.path.clone();
        op_host::spawn_operation(
            self,
            cx,
            |this| &mut this.ops.history,
            move |_cancel| async move {
                IngestionPipeline::new(config, base)
                    .and_then(|pipeline| pipeline.checkpoints().list())
                    .map_err(|error| lab_error(&error))
            },
            |this, generation, result, cx| {
                match result {
                    Ok(history) => {
                        if !this.ops.history.succeed(generation) {
                            return;
                        }
                        this.history = history;
                        this.grids.history = grids::history_grid(&this.history, cx);
                    }
                    Err(error) => this.fail(|this| &mut this.ops.history, generation, error),
                }
                cx.notify();
            },
        );
    }

    pub(super) fn build_export(&mut self, cx: &mut Context<Self>) {
        if let Some(config) = self.config_or_report(IngestionDraft::to_config) {
            self.export = Some(export_pipeline(&config));
        }
        cx.notify();
    }

    pub(super) fn copy_export(&mut self, part: ExportPart, cx: &mut Context<Self>) {
        let Some(export) = &self.export else {
            return;
        };
        op_host::copy_text_with_clipboard(part.body(export), cx);
        self.status = Some(("lance.ingestion.copied", String::new()));
        cx.notify();
    }

    pub(super) fn save_export(&mut self, part: ExportPart, cx: &mut Context<Self>) {
        let Some(export) = &self.export else {
            return;
        };
        let body = part.body(export).to_owned();
        let name = part.file_name(export);
        op_host::save_file_as(
            self,
            cx,
            |this| &mut this.ops.export,
            &name,
            move |cancel| {
                if cancel.is_cancelled() {
                    return Ok(String::new());
                }
                Ok::<_, String>(body)
            },
            |message| message,
            |this, generation, result, cx| {
                match result {
                    Ok(Some(path)) => {
                        if this.ops.export.succeed(generation) {
                            this.status =
                                Some(("lance.ingestion.saved", path.display().to_string()));
                        }
                    }
                    Ok(None) => {
                        this.ops.export.fail(generation, LanceErrorKind::Cancelled);
                    }
                    Err(detail) => this.fail(
                        |this| &mut this.ops.export,
                        generation,
                        LabError::new("lance.ingestion.save_failed", detail),
                    ),
                }
                cx.notify();
            },
        );
    }
}

/// One file of a pipeline export.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ExportPart {
    Config,
    Shell,
    Python,
}

impl ExportPart {
    fn body(self, export: &PipelineExport) -> &str {
        match self {
            Self::Config => &export.config_json,
            Self::Shell => &export.shell_example,
            Self::Python => &export.python_example,
        }
    }

    fn file_name(self, export: &PipelineExport) -> String {
        match self {
            Self::Config => export.config_file_name.clone(),
            Self::Shell => export
                .config_file_name
                .replace(".pipeline.json", ".ingest.sh"),
            Self::Python => export
                .config_file_name
                .replace(".pipeline.json", "_lineage.py"),
        }
    }
}
