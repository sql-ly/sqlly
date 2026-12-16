//! Retrieval Detective runs: the original query, the diagnosis, the
//! counterfactual, and replay/code export.

use super::*;

impl RetrievalDetectiveView {
    pub(super) fn invalidate_query_without_notify(&mut self) {
        self.search_operation.invalidate();
        self.original_run = None;
        self.original_grid = None;
        self.search_error = None;
        self.validation = None;
        self.diagnosis_operation.invalidate();
        self.clear_diagnosis();
        self.diagnosis_error = None;
        self.counterfactual_operation.invalidate();
        self.counterfactual_run = None;
        self.counterfactual_grid = None;
        self.counterfactual_error = None;
        self.counterfactual_filter = None;
    }

    pub(super) fn invalidate_query(&mut self, cx: &mut Context<Self>) {
        self.invalidate_query_without_notify();
        cx.notify();
    }

    pub(super) fn invalidate_diagnosis(&mut self, cx: &mut Context<Self>) {
        self.diagnosis_operation.invalidate();
        self.clear_diagnosis();
        self.diagnosis_error = None;
        self.validation = None;
        cx.notify();
    }

    pub(super) fn clear_diagnosis(&mut self) {
        self.diagnosis = None;
        self.diagnosis_revision = self.diagnosis_revision.wrapping_add(1);
        self.expected_grid = None;
        self.selected_check = None;
        self.selected_counterfactual = None;
        self.evidence_cache = None;
        self.evidence_notice = None;
        self.tree = None;
        self.expansion = TreeExpansion::default();
    }

    /// Select a check (from the tree or the blocker list) and open its stage.
    pub(super) fn select_check(&mut self, check_id: String, cx: &mut Context<Self>) {
        if let Some(tree) = &self.tree {
            self.expansion.reveal(tree, &check_id);
        }
        self.selected_check = Some(check_id);
        self.raw_open = false;
        self.selected_counterfactual = None;
        self.evidence_cache = None;
        self.evidence_notice = None;
        cx.notify();
    }

    pub(super) fn invalidate_counterfactual(&mut self, cx: &mut Context<Self>) {
        self.counterfactual_operation.invalidate();
        self.counterfactual_run = None;
        self.counterfactual_grid = None;
        self.counterfactual_error = None;
        self.counterfactual_filter = None;
        cx.notify();
    }

    pub(super) fn run_search(&mut self, cx: &mut Context<Self>) {
        if self.closed {
            return;
        }
        let source = match self.form.query_source() {
            Ok(source) => source,
            Err(error) => {
                self.validation = Some(error);
                cx.notify();
                return;
            }
        };
        let Some(source) = source else {
            self.query_evidence = None;
            let request = match self.form.search_request() {
                Ok(request) => request,
                Err(error) => {
                    self.validation = Some(error);
                    cx.notify();
                    return;
                }
            };
            let Some((generation, cancellation)) = self.begin_search() else {
                return;
            };
            self.start_search(generation, cancellation, request, cx);
            cx.notify();
            return;
        };
        let Some((generation, cancellation)) = self.begin_search() else {
            return;
        };
        self.query_evidence = None;
        let template = self.form.template.clone();
        let token = cancellation.clone();
        self.spawn_request(
            generation,
            cancellation,
            move |backend, cancellation| async move {
                backend.resolve_query(source, template, cancellation).await
            },
            move |this, cx, generation, result| {
                this.apply_resolved_query(generation, token, result, cx)
            },
            cx,
        );
        cx.notify();
    }

    fn begin_search(&mut self) -> Option<(u64, CancellationToken)> {
        self.diagnosis_operation.invalidate();
        self.counterfactual_operation.invalidate();
        let started = self.search_operation.begin()?;
        self.validation = None;
        self.search_error = None;
        self.original_run = None;
        self.original_grid = None;
        self.clear_diagnosis();
        self.counterfactual_run = None;
        self.counterfactual_grid = None;
        Some(started)
    }

    /// The text or row query became a vector: freeze it in the form, keep the
    /// evidence, and run the search under the same generation.
    fn apply_resolved_query(
        &mut self,
        generation: u64,
        cancellation: CancellationToken,
        result: BackendResult<ResolvedDetectiveQuery>,
        cx: &mut Context<Self>,
    ) {
        if !self.search_operation.accepts(generation) {
            return;
        }
        let request = result.and_then(|resolved| {
            self.form.use_resolved_vector(&resolved.vector);
            self.controls_dirty = true;
            self.query_evidence = Some(resolved.evidence);
            self.form
                .search_request()
                .map_err(|error| BackendError::new(LanceErrorKind::Failed, format!("{error:?}")))
        });
        match request {
            Ok(request) => self.start_search(generation, cancellation, request, cx),
            Err(error) => {
                let kind = error.kind;
                if self.search_operation.fail(generation, kind) {
                    self.search_error = (kind != LanceErrorKind::Cancelled).then_some(error);
                }
            }
        }
        cx.notify();
    }

    fn start_search(
        &mut self,
        generation: u64,
        cancellation: CancellationToken,
        request: DetectiveSearchRequest,
        cx: &mut Context<Self>,
    ) {
        let expected = request.clone();
        self.spawn_request(
            generation,
            cancellation,
            move |backend, cancellation| async move { backend.search(request, cancellation).await },
            move |this, cx, generation, result| this.apply_search(generation, expected, result, cx),
            cx,
        );
    }

    pub(super) fn apply_search(
        &mut self,
        generation: u64,
        request: DetectiveSearchRequest,
        result: BackendResult<SearchRun>,
        cx: &mut Context<Self>,
    ) {
        let result = result.and_then(|run| validate_returned_run(&request, run));
        match result {
            Ok(run) => {
                if !self.search_operation.succeed(generation) {
                    return;
                }
                self.original_grid = search_hits_grid(&run, cx);
                self.original_run = Some(run);
            }
            Err(error) => {
                let kind = error.kind;
                if !self.search_operation.fail(generation, kind) {
                    return;
                }
                self.search_error = (kind != LanceErrorKind::Cancelled).then_some(error);
            }
        }
        cx.notify();
    }

    pub(super) fn run_diagnosis(&mut self, cx: &mut Context<Self>) {
        if self.closed {
            return;
        }
        let Some(run) = &self.original_run else {
            self.validation = Some(DetectiveValidation::MissingOriginalRun);
            cx.notify();
            return;
        };
        let case = match self.form.case(run) {
            Ok(case) => case,
            Err(error) => {
                self.validation = Some(error);
                cx.notify();
                return;
            }
        };
        let Some((generation, cancellation)) = self.diagnosis_operation.begin() else {
            return;
        };
        self.validation = None;
        self.diagnosis_error = None;
        self.clear_diagnosis();
        let expected_case = case.clone();
        self.spawn_request(
            generation,
            cancellation,
            move |backend, cancellation| async move { backend.diagnose(case, cancellation).await },
            move |this, cx, generation, result| {
                this.apply_diagnosis(generation, expected_case, result, cx)
            },
            cx,
        );
        cx.notify();
    }

    pub(super) fn apply_diagnosis(
        &mut self,
        generation: u64,
        case: DetectiveCase,
        result: BackendResult<DetectiveDiagnosis>,
        cx: &mut Context<Self>,
    ) {
        let result = result.and_then(|diagnosis| {
            if diagnosis.report.case() != &case {
                return Err(BackendError::new(
                    LanceErrorKind::Failed,
                    "diagnosis returned a different replay case",
                ));
            }
            if diagnosis.expected_record.as_ref().is_some_and(|table| {
                table.resolved_version != case.original_run().resolved_dataset().version
            }) {
                return Err(BackendError::new(
                    LanceErrorKind::Failed,
                    "expected record came from a different dataset version",
                ));
            }
            Ok(diagnosis)
        });
        match result {
            Ok(diagnosis) => {
                if !self.diagnosis_operation.succeed(generation) {
                    return;
                }
                self.expected_grid = diagnosis
                    .expected_record
                    .as_ref()
                    .and_then(|table| table_grid(table, cx));
                let tree = diagnosis.report.tree();
                self.expansion = TreeExpansion::for_tree(&tree);
                // Start on the check the verdict sentence cites.
                let placement = expected_placement(&diagnosis.report);
                let reconciled = lost_after_retrieval(
                    placement,
                    diagnosis.report.case().target().record_id.as_str(),
                    self.trace_finding.as_ref(),
                );
                self.selected_check = cited_check(&tree, placement, reconciled.as_ref());
                if let Some(check) = &self.selected_check {
                    self.expansion.reveal(&tree, check);
                }
                self.tree = Some(tree);
                self.diagnosis = Some(diagnosis);
                self.diagnosis_revision = self.diagnosis_revision.wrapping_add(1);
                self.evidence_cache = None;
                self.evidence_notice = None;
            }
            Err(error) => {
                let kind = error.kind;
                if !self.diagnosis_operation.fail(generation, kind) {
                    return;
                }
                self.diagnosis_error = (kind != LanceErrorKind::Cancelled).then_some(error);
            }
        }
        cx.notify();
    }

    pub(super) fn run_counterfactual(&mut self, cx: &mut Context<Self>) {
        if self.closed {
            return;
        }
        let Some(original) = &self.original_run else {
            self.validation = Some(DetectiveValidation::MissingOriginalRun);
            cx.notify();
            return;
        };
        let top_k = self.counterfactual_top_k_input.read(cx).value().to_string();
        let filter_values = self
            .counterfactual_filter_value_input
            .read(cx)
            .value()
            .to_string();
        let request = match isolate_counterfactual(
            original,
            self.counterfactual_parameter,
            &top_k,
            self.counterfactual_execution,
            self.counterfactual_filter_stage,
            &filter_values,
        ) {
            Ok(request) => request,
            Err(error) => {
                self.validation = Some(error);
                cx.notify();
                return;
            }
        };
        let Some((generation, cancellation)) = self.counterfactual_operation.begin() else {
            return;
        };
        // A filter-value edit also checks the expected record against both
        // filters; without an expected record that check does not run.
        let acceptance_case = request
            .filter_edit
            .as_ref()
            .and_then(|edit| Some((edit.clone(), self.form.case(original).ok()?)));
        self.validation = None;
        self.counterfactual_error = None;
        self.counterfactual_run = None;
        self.counterfactual_grid = None;
        self.counterfactual_filter = None;
        let expected = request.clone();
        self.spawn_request(
            generation,
            cancellation,
            move |backend, cancellation| async move {
                let run = backend
                    .counterfactual(request, cancellation.clone())
                    .await?;
                let acceptance = match acceptance_case {
                    Some((edit, case)) => Some(
                        backend
                            .filter_acceptance(case, vec![edit.original, edit.edited], cancellation)
                            .await,
                    ),
                    None => None,
                };
                Ok((run, acceptance))
            },
            move |this, cx, generation, result| {
                this.apply_counterfactual(generation, expected, result, cx)
            },
            cx,
        );
        cx.notify();
    }

    pub(super) fn apply_counterfactual(
        &mut self,
        generation: u64,
        request: CounterfactualRequest,
        result: BackendResult<(SearchRun, FilterAcceptanceOutcome)>,
        cx: &mut Context<Self>,
    ) {
        let filter_edit = request.filter_edit.clone();
        let (result, acceptance) = match result {
            Ok((run, acceptance)) => (Ok(run), acceptance),
            Err(error) => (Err(error), None),
        };
        // A cancelled record check is not evidence either way.
        let acceptance = acceptance.filter(
            |outcome| !matches!(outcome, Err(error) if error.kind == LanceErrorKind::Cancelled),
        );
        let request = DetectiveSearchRequest {
            query_id: request.query_id,
            config: request.config,
            resolved_dataset: request.resolved_dataset,
        };
        let result = result.and_then(|run| validate_returned_run(&request, run));
        match result {
            Ok(run) => {
                if !self.counterfactual_operation.succeed(generation) {
                    return;
                }
                self.counterfactual_grid = search_hits_grid(&run, cx);
                self.counterfactual_run = Some(run);
                self.counterfactual_filter = filter_edit.map(|edit| (edit, acceptance));
            }
            Err(error) => {
                let kind = error.kind;
                if !self.counterfactual_operation.fail(generation, kind) {
                    return;
                }
                self.counterfactual_error = (kind != LanceErrorKind::Cancelled).then_some(error);
            }
        }
        cx.notify();
    }

    pub(super) fn spawn_request<T, F, Fut, A>(
        &mut self,
        generation: u64,
        cancellation: CancellationToken,
        operation: F,
        apply: A,
        cx: &mut Context<Self>,
    ) where
        T: Send + 'static,
        F: FnOnce(Arc<dyn DetectiveBackend>, CancellationToken) -> Fut + Send + 'static,
        Fut: Future<Output = BackendResult<T>> + Send + 'static,
        A: FnOnce(&mut Self, &mut Context<Self>, u64, BackendResult<T>) + 'static,
    {
        let backend = self.backend.clone();
        op_host::spawn_blocking(
            cx,
            async move { operation(backend, cancellation).await },
            move |this, result, cx| apply(this, cx, generation, result),
        );
    }

    /// "Open saved replay": pick a replay case (or diagnosis report) file.
    pub(super) fn choose_replay(&mut self, cx: &mut Context<Self>) {
        if self.closed {
            return;
        }
        // Loading and errors show on the Query tab, where the replay lands.
        self.section = DetectiveSection::Query;
        cx.notify();
        self.replay_prompt = Some(op_host::pick_file(
            cx,
            "lance.detective.open_replay_prompt",
            |this, path, cx| {
                this.replay_prompt = None;
                this.open_replay(path, cx);
            },
        ));
    }

    /// Reads and validates the replay off the UI thread; a bad file keeps
    /// the current query.
    pub(super) fn open_replay(&mut self, path: std::path::PathBuf, cx: &mut Context<Self>) {
        if self.closed {
            return;
        }
        self.replay_error = None;
        self.replay_loaded = None;
        let dataset = self.form.template.dataset.id.clone();
        op_host::spawn_operation(
            self,
            cx,
            |this| &mut this.replay_operation,
            move |cancellation| async move {
                let case = replay_load::read_replay_cancellable(&path, &dataset, &cancellation);
                (case, cancellation.is_cancelled())
            },
            |this, generation, (case, cancelled), cx| {
                if cancelled {
                    this.replay_operation
                        .fail(generation, LanceErrorKind::Cancelled);
                    cx.notify();
                    return;
                }
                match case {
                    Ok(case) => {
                        if !this.replay_operation.succeed(generation) {
                            return;
                        }
                        this.load_replay(case, cx);
                    }
                    Err(error) => {
                        op_host::record_failure(
                            &mut this.replay_error,
                            &mut this.replay_operation,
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

    /// Adopt a replayed case: its frozen run (and pinned version) becomes the
    /// original run, and its target fills the expected-record fields.
    pub(super) fn load_replay(&mut self, case: DetectiveCase, cx: &mut Context<Self>) {
        let target = case.target().clone();
        self.use_original_run(case.original_run().clone(), cx);
        self.form.expected_id = target.record_id.as_str().to_owned();
        self.form.id_column = target.id_column.clone();
        self.form.text_column = target.text_column.clone().unwrap_or_default();
        self.form.query_mode = None;
        self.replay_loaded = Some((
            target.record_id.as_str().to_owned(),
            case.original_run().resolved_dataset().version,
        ));
        self.section = DetectiveSection::Query;
        self.controls_dirty = true;
        cx.notify();
    }

    pub(super) fn export_replay(&mut self, cx: &mut Context<Self>) {
        let case = if let Some(diagnosis) = &self.diagnosis {
            Ok(diagnosis.report.case().clone())
        } else if let Some(run) = &self.original_run {
            self.form.case(run)
        } else {
            Err(DetectiveValidation::MissingOriginalRun)
        };
        match case {
            Ok(case) => self.start_export(ExportRequest::Replay(Box::new(case)), cx),
            Err(error) => {
                self.validation = Some(error);
                cx.notify();
            }
        }
    }

    pub(super) fn export_code(&mut self, cx: &mut Context<Self>) {
        let Some(run) = self.original_run.clone() else {
            self.validation = Some(DetectiveValidation::MissingOriginalRun);
            cx.notify();
            return;
        };
        self.start_export(
            ExportRequest::Code {
                run: Box::new(run),
                language: self.export_language,
            },
            cx,
        );
    }

    pub(super) fn start_export(&mut self, request: ExportRequest, cx: &mut Context<Self>) {
        let (filename, replay) = match &request {
            ExportRequest::Replay(_) => ("sqlly-detective-replay.json", true),
            ExportRequest::Code { language, .. } => (code_filename(*language), false),
        };
        op_host::start_file_export(self, cx, filename, replay, move || export_body(request));
    }

    pub(super) fn retry(&mut self, operation: DetectiveOperation, cx: &mut Context<Self>) {
        match operation {
            DetectiveOperation::Search => self.run_search(cx),
            DetectiveOperation::Diagnosis => self.run_diagnosis(cx),
            DetectiveOperation::Counterfactual => self.run_counterfactual(cx),
        }
    }

    pub(super) fn operation(&self, operation: DetectiveOperation) -> &OperationState {
        match operation {
            DetectiveOperation::Search => &self.search_operation,
            DetectiveOperation::Diagnosis => &self.diagnosis_operation,
            DetectiveOperation::Counterfactual => &self.counterfactual_operation,
        }
    }

    pub(super) fn operation_mut(&mut self, operation: DetectiveOperation) -> &mut OperationState {
        match operation {
            DetectiveOperation::Search => &mut self.search_operation,
            DetectiveOperation::Diagnosis => &mut self.diagnosis_operation,
            DetectiveOperation::Counterfactual => &mut self.counterfactual_operation,
        }
    }
}

/// Builds a replay bundle or generated code for an export; runs off the UI
/// thread.
pub(super) fn export_body(request: ExportRequest) -> Result<String, BackendError> {
    match request {
        ExportRequest::Replay(case) => case
            .to_json_pretty()
            .map_err(|error| BackendError::new(LanceErrorKind::Failed, error.to_string())),
        ExportRequest::Code { run, language } => {
            match generate_retrieval_code(language, run.config(), run.resolved_dataset()) {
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

pub(super) fn validate_returned_run(
    request: &DetectiveSearchRequest,
    run: SearchRun,
) -> BackendResult<SearchRun> {
    run.validate()
        .map_err(|error| BackendError::new(LanceErrorKind::Failed, error.to_string()))?;
    if run.query_id() != &request.query_id
        || run.config() != &request.config
        || run.resolved_dataset() != &request.resolved_dataset
    {
        return Err(BackendError::new(
            LanceErrorKind::Failed,
            "backend returned a run outside the frozen request",
        ));
    }
    if !matches!(run.outcome(), SearchOutcome::Succeeded { .. }) {
        let message = match run.outcome() {
            SearchOutcome::Failed { failure }
            | SearchOutcome::Cancelled { failure }
            | SearchOutcome::Partial { failure, .. } => failure.message.clone(),
            SearchOutcome::Succeeded { .. } => unreachable!(),
        };
        return Err(BackendError::new(LanceErrorKind::Failed, message));
    }
    Ok(run)
}
