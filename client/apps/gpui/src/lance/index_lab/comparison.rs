//! Candidate-index comparison on disposable copies (cost preview first,
//! then build and benchmark), fragment statistics, the sampled distribution
//! estimate and execution-plan parsing.

use sqlly_services::index_lab::{
    CandidateBuildRequest, MAX_ESTIMATE_PARTITIONS, VectorDistributionRequest,
    discard_candidate_workspace, parse_execution_plan,
};

use super::candidates_model::{
    CandidateValidation, applicable_candidate, candidate_request, comparison_chart,
    comparison_rows, default_workspace, outcome_rows,
};
use super::*;

/// Removes a candidate workspace on the blocking pool; the panel does not
/// wait for it.
pub(super) fn discard_in_background(workspace: std::path::PathBuf) {
    crate::tokio_handle().spawn_blocking(move || {
        if let Err(error) = discard_candidate_workspace(&workspace) {
            tracing::warn!(
                "could not remove candidate workspace {}: {error}",
                workspace.display()
            );
        }
    });
}

impl IndexLabView {
    pub(super) fn add_candidate(&mut self, cx: &mut Context<Self>) {
        let Some(vector_column) = self.form.vector_column.clone() else {
            self.validation = Some(IndexLabValidation::VectorColumnRequired);
            cx.notify();
            return;
        };
        match self.rehearsal_form.candidate(&vector_column) {
            Ok(candidate) => {
                self.rehearsal_validation = None;
                if self.candidate_list.add(candidate) {
                    self.candidate_validation = None;
                    self.cost_preview = None;
                } else {
                    self.status = Some("lance.index_lab.candidate_not_added");
                }
                self.candidate_grid = candidate_grid(&self.candidate_list.candidates, cx);
            }
            Err(error) => self.rehearsal_validation = Some(error),
        }
        cx.notify();
    }

    pub(super) fn remove_candidate(&mut self, cx: &mut Context<Self>) {
        let Some(index) = self
            .candidate_grid
            .as_ref()
            .and_then(|grid| selected_source_row(grid, cx))
        else {
            self.status = Some("lance.index_lab.select_candidate_first");
            cx.notify();
            return;
        };
        if self.candidate_list.remove(index) {
            self.cost_preview = None;
            self.candidate_grid = candidate_grid(&self.candidate_list.candidates, cx);
        }
        cx.notify();
    }

    fn build_candidate_request(&mut self) -> Option<CandidateBuildRequest> {
        let prepared = self.prepared.as_ref()?;
        let capacity = match self.rehearsal_form.max_copy_bytes() {
            Ok(limit) => limit,
            Err(error) => {
                self.rehearsal_validation = Some(error);
                return None;
            }
        };
        match candidate_request(
            &self.table,
            &self.workspace,
            capacity,
            &self.candidate_list,
            &prepared.request,
        ) {
            Ok(request) => {
                self.candidate_validation = None;
                Some(request)
            }
            Err(error) => {
                self.candidate_validation = Some(error);
                None
            }
        }
    }

    /// Measures the copy cost. Nothing is copied except a sample file that
    /// times the disk, which the backend removes again.
    pub(super) fn preview_candidates(&mut self, cx: &mut Context<Self>) {
        if self.closed || self.historical() {
            return;
        }
        if self.prepared.is_none() {
            self.status = Some("lance.index_lab.prepare_first");
            cx.notify();
            return;
        }
        let Some(request) = self.build_candidate_request() else {
            cx.notify();
            return;
        };
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let stale = self.take_comparison_workspace();
        self.errors.rehearsal = None;
        self.cost_preview = None;
        self.workspace_in_use = Some(request.workspace.clone());
        self.spawn_operation(
            |this| &mut this.rehearsal_operation,
            move |cancellation| async move {
                if let Some(stale) = stale {
                    discard_candidate_workspace(&stale)
                        .map_err(|error| ManagementError::failed(error.to_string()))?;
                }
                let preview = backend
                    .preview_candidates(request.clone(), cancellation)
                    .await?;
                Ok((request, preview))
            },
            |this, generation, result, cx| {
                match result {
                    Ok(preview) => {
                        if !this.rehearsal_operation.succeed(generation) {
                            return;
                        }
                        this.cost_preview = Some(preview);
                    }
                    Err(error) => {
                        if !Self::fail(
                            &mut this.errors.rehearsal,
                            &mut this.rehearsal_operation,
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

    /// Builds and benchmarks every candidate on its own copy. Runs only for
    /// the exact request whose cost was previewed and fits the limit.
    pub(super) fn compare_candidates(&mut self, cx: &mut Context<Self>) {
        if self.closed || self.historical() {
            return;
        }
        let Some((request, preview)) = self.cost_preview.clone() else {
            self.status = Some("lance.index_lab.preview_cost_first");
            cx.notify();
            return;
        };
        if self.build_candidate_request().as_ref() != Some(&request) {
            self.cost_preview = None;
            self.status = Some("lance.index_lab.preview_cost_first");
            cx.notify();
            return;
        }
        if !preview.within_capacity {
            return;
        }
        let Some(backend) = self.backend.clone() else {
            return;
        };
        self.errors.rehearsal = None;
        self.apply_review = None;
        self.workspace_in_use = Some(request.workspace.clone());
        self.spawn_operation(
            |this| &mut this.rehearsal_operation,
            move |cancellation| async move { backend.compare_candidates(request, cancellation).await },
            |this, generation, result, cx| {
                match result {
                    Ok(comparison) => {
                        if !this.rehearsal_operation.succeed(generation) {
                            return;
                        }
                        this.outcome_rows = outcome_rows(&comparison);
                        this.outcome_grid = outcome_grid(&this.outcome_rows, cx);
                        this.rehearsal_rows = comparison_rows(&comparison);
                        this.rehearsal_chart = Arc::from(comparison_chart(&this.rehearsal_rows));
                        this.rehearsal_grid = configuration_grid(&this.rehearsal_rows, cx);
                        this.comparison = Some(Arc::new(comparison));
                        // A second comparison needs an empty workspace again.
                        this.cost_preview = None;
                        this.section = LabSection::Rehearsal;
                    }
                    Err(error) => {
                        if !Self::fail(
                            &mut this.errors.rehearsal,
                            &mut this.rehearsal_operation,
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

    /// Clears the comparison and hands back the workspace it used.
    fn take_comparison_workspace(&mut self) -> Option<std::path::PathBuf> {
        self.comparison = None;
        self.outcome_rows.clear();
        self.outcome_grid = None;
        self.rehearsal_rows.clear();
        self.rehearsal_chart = Arc::from([]);
        self.rehearsal_grid = None;
        self.apply_review = None;
        self.workspace_in_use.take()
    }

    pub(super) fn discard_copies(&mut self, cx: &mut Context<Self>) {
        let Some(workspace) = self.take_comparison_workspace() else {
            return;
        };
        self.cost_preview = None;
        self.spawn_operation(
            |this| &mut this.rehearsal_operation,
            move |_cancellation| async move {
                discard_candidate_workspace(&workspace)
                    .map_err(|error| ManagementError::failed(error.to_string()))
            },
            |this, generation, result, cx| {
                match result {
                    Ok(()) => {
                        if !this.rehearsal_operation.succeed(generation) {
                            return;
                        }
                        this.status = Some("lance.index_lab.copy_discarded");
                        this.workspace = default_workspace();
                        this.controls_dirty = true;
                    }
                    Err(error) => {
                        if !Self::fail(
                            &mut this.errors.rehearsal,
                            &mut this.rehearsal_operation,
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

    /// The candidate selected in the outcome grid, if it succeeded.
    pub(super) fn selected_candidate(&self, cx: &App) -> Option<IndexCandidate> {
        let comparison = self.comparison.as_ref()?;
        let index = self
            .outcome_grid
            .as_ref()
            .and_then(|grid| selected_source_row(grid, cx))?;
        comparison
            .outcomes
            .get(index)
            .and_then(applicable_candidate)
    }

    pub(super) fn load_fragments(&mut self, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let table = self.table.clone();
        let version = self.version;
        self.errors.storage = None;
        self.spawn_operation(
            |this| &mut this.storage_operation,
            move |cancellation| async move { backend.fragments(&table, version, cancellation).await },
            |this, generation, result, cx| {
                match result {
                    Ok(statistics) => {
                        if !this.storage_operation.succeed(generation) {
                            return;
                        }
                        this.fragment_grid = fragment_grid(&statistics, cx);
                        this.fragments = Some(statistics);
                    }
                    Err(error) => {
                        if !Self::fail(
                            &mut this.errors.storage,
                            &mut this.storage_operation,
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

    pub(super) fn estimate_distribution(&mut self, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let Some(vector_column) = self.form.vector_column.clone() else {
            self.validation = Some(IndexLabValidation::VectorColumnRequired);
            cx.notify();
            return;
        };
        let mut request = VectorDistributionRequest::new(&self.table, vector_column);
        request.version = self.version;
        request.metric = self.form.metric;
        if let Ok(partitions) = self.rehearsal_form.num_partitions.trim().parse::<usize>() {
            request.partitions = partitions.clamp(1, MAX_ESTIMATE_PARTITIONS);
        }
        if let Ok(seed) = self.form.seed.trim().parse::<u64>() {
            request.seed = seed;
        }
        self.errors.estimate = None;
        self.spawn_operation(
            |this| &mut this.estimate_operation,
            move |cancellation| async move {
                backend.estimate_distribution(request, cancellation).await
            },
            |this, generation, result, cx| {
                match result {
                    Ok(estimate) => {
                        if !this.estimate_operation.succeed(generation) {
                            return;
                        }
                        this.distribution = Some(estimate);
                    }
                    Err(error) => {
                        if !Self::fail(
                            &mut this.errors.estimate,
                            &mut this.estimate_operation,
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

    /// Parses the plan of the selected attempt, or the first attempt that
    /// recorded one. The raw text is kept alongside the tree.
    pub(super) fn parse_plan(&mut self, cx: &mut Context<Self>) {
        let selected = self
            .attempt_grid
            .as_ref()
            .and_then(|grid| selected_source_row(grid, cx))
            .and_then(|index| self.attempt_rows.get(index))
            .and_then(|row| row.raw_plan.clone());
        let raw = selected.or_else(|| {
            self.attempt_rows
                .iter()
                .find_map(|row| row.raw_plan.clone())
        });
        self.parsed_plan = raw.as_deref().map(parse_execution_plan);
        self.plan_grid = self
            .parsed_plan
            .as_ref()
            .and_then(|plan| plan_grid(plan, cx));
    }
}

pub(super) fn candidate_validation_text(error: CandidateValidation) -> String {
    let key = match error {
        CandidateValidation::NoCandidates => "lance.index_lab.validation_no_candidates",
        CandidateValidation::Workspace => "lance.index_lab.validation_workspace",
    };
    crate::localization::text(key).to_string()
}
