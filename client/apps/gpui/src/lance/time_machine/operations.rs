//! Version history, per-version schemas and version comparison.

use super::*;

impl LanceTimeMachineView {
    pub(super) fn spawn_backend<B, T, F, Fut, A>(
        backend: Arc<B>,
        generation: u64,
        cancellation: CancellationToken,
        operation: F,
        apply: A,
        cx: &mut Context<Self>,
    ) where
        B: Send + Sync + 'static + ?Sized,
        T: Send + 'static,
        F: FnOnce(Arc<B>, CancellationToken) -> Fut + Send + 'static,
        Fut: Future<Output = ManagementResult<T>> + Send + 'static,
        A: FnOnce(&mut Self, &mut Context<Self>, u64, ManagementResult<T>) + 'static,
    {
        op_host::spawn_blocking(
            cx,
            async move { operation(backend, cancellation).await },
            move |this, result, cx| apply(this, cx, generation, result),
        );
    }

    pub(super) fn load_versions(&mut self, cx: &mut Context<Self>) {
        if self.closed || self.restore_commit_operation.is_active() {
            return;
        }
        let Some((generation, cancellation)) = self.versions_operation.begin() else {
            return;
        };
        self.versions_error = None;
        let table = self.table.clone();
        let backend = self.history_backend.clone();
        Self::spawn_backend(
            backend,
            generation,
            cancellation,
            move |backend, cancellation| async move { backend.versions(&table, cancellation).await },
            |this, cx, generation, result| this.apply_versions(generation, result, cx),
            cx,
        );
        cx.notify();
    }

    pub(super) fn apply_versions(
        &mut self,
        generation: u64,
        result: ManagementResult<VersionList>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(versions) => {
                if !self.versions_operation.succeed(generation) {
                    return;
                }
                if versions.table != self.table {
                    self.versions_error = Some(ManagementError::detected(
                        DetectedClass::InvalidInput,
                        "lance.time_machine.error_history_table_mismatch",
                    ));
                } else {
                    self.model.set_versions(
                        versions
                            .versions
                            .iter()
                            .map(|version| version.version)
                            .collect(),
                        versions.resolved_version,
                    );
                    self.invalidate_comparison();
                    self.invalidate_restore(cx);
                    self.selects_dirty = true;
                    self.load_schema(cx);
                }
            }
            Err(error) => {
                let kind = lance_error_kind(&error);
                if !self.versions_operation.fail(generation, kind) {
                    return;
                }
                self.versions_error = Some(error);
            }
        }
        cx.notify();
    }

    pub(super) fn load_schema(&mut self, cx: &mut Context<Self>) {
        let Some(version) = self.model.base_version else {
            return;
        };
        let Some((generation, cancellation)) = self.schema_operation.begin() else {
            return;
        };
        self.schema_error = None;
        let table = self.table.clone();
        let backend = self.history_backend.clone();
        Self::spawn_backend(
            backend,
            generation,
            cancellation,
            move |backend, cancellation| async move {
                backend.schema(&table, version, cancellation).await
            },
            move |this, cx, generation, result| this.apply_schema(generation, version, result, cx),
            cx,
        );
        cx.notify();
    }

    pub(super) fn apply_schema(
        &mut self,
        generation: u64,
        version: u64,
        result: ManagementResult<Vec<ResultColumn>>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(columns) => {
                if !self.schema_operation.succeed(generation)
                    || self.model.base_version != Some(version)
                {
                    return;
                }
                let selected = self
                    .model
                    .key_column
                    .as_ref()
                    .filter(|selected| columns.iter().any(|column| &column.name == *selected))
                    .cloned()
                    .or_else(|| columns.first().map(|column| column.name.clone()));
                if let Some(selected) = selected
                    && self.model.select_key_column(selected)
                {
                    self.invalidate_comparison();
                    self.invalidate_restore(cx);
                }
                self.columns = columns;
                self.selects_dirty = true;
            }
            Err(error) => {
                let kind = lance_error_kind(&error);
                if !self.schema_operation.fail(generation, kind) {
                    return;
                }
                self.columns.clear();
                self.schema_error = Some(error);
            }
        }
        cx.notify();
    }

    pub(super) fn compare(&mut self, cx: &mut Context<Self>) {
        if self.closed
            || self.compare_operation.is_active()
            || self.restore_commit_operation.is_active()
        {
            return;
        }
        if self.columns.is_empty() {
            self.validation = Some(TimeValidation::SchemaRequired);
            cx.notify();
            return;
        }
        let ticket = match self.model.begin_comparison() {
            Ok(ticket) => ticket,
            Err(error) => {
                self.validation = Some(TimeValidation::Compare(error));
                cx.notify();
                return;
            }
        };
        let scope = match self.scope.draft.validate() {
            Ok(scope) => scope,
            Err(error) => {
                self.model.fail_comparison(&ticket);
                self.scope.error = Some(error);
                cx.notify();
                return;
            }
        };
        let request = ScopedCompareRequest {
            table: self.table.clone(),
            base_version: ticket.base_version,
            target_version: ticket.target_version,
            key_column: ticket.key_column.clone(),
            scope: scope.clone(),
        };
        let Some((generation, cancellation)) = self.compare_operation.begin() else {
            self.model.fail_comparison(&ticket);
            return;
        };
        self.scope.error = None;
        self.scope.applied = Some(scope);
        self.validation = None;
        self.compare_error = None;
        self.comparison = None;
        self.comparison_predates_restore = false;
        self.schema_grid = None;
        self.row_grid = None;
        self.invalidate_restore(cx);
        let backend = self.compare_backend.clone();
        Self::spawn_backend(
            backend,
            generation,
            cancellation,
            move |backend, cancellation| async move {
                backend.compare_scoped(request, cancellation).await
            },
            move |this, cx, generation, result| {
                this.apply_comparison(generation, ticket, result, cx)
            },
            cx,
        );
        cx.notify();
    }

    pub(super) fn apply_comparison(
        &mut self,
        generation: u64,
        ticket: ComparisonTicket,
        result: ManagementResult<VersionComparison>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(comparison) => {
                if !self.compare_operation.succeed(generation) {
                    return;
                }
                if !comparison_layout_is_valid(&comparison) {
                    self.model.fail_comparison(&ticket);
                    self.compare_error = Some(ManagementError::detected(
                        DetectedClass::InvalidInput,
                        "lance.time_machine.error_comparison_layout_mismatch",
                    ));
                    cx.notify();
                    return;
                }
                if !self.model.complete_comparison(&ticket, comparison.clone()) {
                    return;
                }
                self.schema_grid =
                    comparison_schema_grid(&comparison, self.show_unchanged_schema, cx);
                self.row_grid = comparison_row_grid(&comparison, false, cx);
                self.comparison = Some(comparison);
                self.refresh_impact(cx);
            }
            Err(error) => {
                let kind = lance_error_kind(&error);
                if !self.compare_operation.fail(generation, kind) {
                    return;
                }
                self.model.fail_comparison(&ticket);
                self.compare_error = Some(error);
            }
        }
        cx.notify();
    }

    pub(super) fn invalidate_comparison(&mut self) {
        self.compare_operation.invalidate();
        self.comparison = None;
        self.comparison_predates_restore = false;
        self.schema_grid = None;
        self.row_grid = None;
        self.compare_error = None;
        self.validation = None;
        self.scope.applied = None;
        self.impact.needs_refresh = true;
    }
}
