//! Loads the dataset's rows, schema, indexes and versions and runs vector
//! searches, each under its own operation state.

use super::*;

impl LanceTableView {
    pub(super) fn refresh_active(&mut self, cx: &mut Context<Self>) {
        match self.section {
            LanceSection::Data => self.load_data(cx),
            LanceSection::Overview => self.load_overview(cx),
            LanceSection::Schema | LanceSection::Search => self.load_schema(cx),
            LanceSection::Indexes if self.indexes_maintenance => {
                if let Some(view) = &self.maintenance_view {
                    view.update(cx, |view, cx| view.refresh(cx));
                }
            }
            LanceSection::Indexes => self.load_indexes(cx),
            LanceSection::Versions => self.load_versions(cx),
            LanceSection::Detective => self.prepare_retrieval_backend(cx),
            LanceSection::SearchLab => {
                self.prepare_retrieval_backend(cx);
                // Lanes can search other retained versions; the lab's
                // version picker lists them.
                if self.versions.is_none() {
                    self.load_versions(cx);
                }
            }
            LanceSection::IndexLab => {
                if let Some(view) = &self.index_lab_view {
                    view.update(cx, |view, cx| view.refresh(cx));
                }
            }
            LanceSection::Observatory => {
                if let Some(view) = &self.observatory_view {
                    view.update(cx, |view, cx| view.refresh(cx));
                }
            }
            LanceSection::Media => {
                if let Some(view) = &self.media_view {
                    view.update(cx, |view, cx| view.refresh(cx));
                }
            }
            LanceSection::Management | LanceSection::Export => self.load_versions(cx),
            LanceSection::TimeMachine => {
                if let Some(view) = &self.time_machine_view {
                    view.update(cx, |view, cx| view.refresh_versions(cx));
                }
            }
            LanceSection::Ingestion | LanceSection::Traces | LanceSection::Projects => {
                self.refresh_workspace_section(cx);
            }
        }
    }

    pub(super) fn retry_operation(&mut self, section: LanceSection, cx: &mut Context<Self>) {
        match section {
            LanceSection::Data => self.load_data(cx),
            LanceSection::Overview => self.load_overview(cx),
            LanceSection::Schema => self.load_schema(cx),
            LanceSection::Indexes => self.load_indexes(cx),
            LanceSection::Versions => self.load_versions(cx),
            LanceSection::Search => self.run_search(cx),
            LanceSection::Detective | LanceSection::SearchLab => {
                if self.last_search_request.is_some() {
                    self.run_search(cx);
                } else {
                    self.retrieval_error = None;
                    self.prepare_retrieval_backend(cx);
                }
            }
            LanceSection::IndexLab => {
                if let Some(view) = &self.index_lab_view {
                    view.update(cx, |view, cx| view.refresh(cx));
                }
            }
            LanceSection::Observatory => {
                if let Some(view) = &self.observatory_view {
                    view.update(cx, |view, cx| view.refresh(cx));
                }
            }
            LanceSection::Media => {
                if let Some(view) = &self.media_view {
                    view.update(cx, |view, cx| view.refresh(cx));
                }
            }
            LanceSection::Management | LanceSection::Export => self.load_versions(cx),
            LanceSection::TimeMachine => {
                if let Some(view) = &self.time_machine_view {
                    view.update(cx, |view, cx| view.refresh_versions(cx));
                }
            }
            LanceSection::Ingestion | LanceSection::Traces | LanceSection::Projects => {
                self.refresh_workspace_section(cx);
            }
        }
    }

    pub(super) fn load_schema(&mut self, cx: &mut Context<Self>) {
        let Some((generation, cancellation)) = self.schema_operation.begin() else {
            return;
        };
        self.schema_error = None;
        let table = self.table.clone();
        let version = self.version;
        self.spawn_request(
            generation,
            cancellation,
            move |backend, cancellation| async move {
                backend.schema(&table, version, cancellation).await
            },
            |this, cx, generation, result| this.apply_schema(generation, result, cx),
            cx,
        );
        cx.notify();
    }

    pub(super) fn load_indexes(&mut self, cx: &mut Context<Self>) {
        let Some((generation, cancellation)) = self.indexes_operation.begin() else {
            return;
        };
        self.indexes_error = None;
        let table = self.table.clone();
        let version = self.version;
        self.spawn_request(
            generation,
            cancellation,
            move |backend, cancellation| async move {
                backend.indexes(&table, version, cancellation).await
            },
            |this, cx, generation, result| this.apply_indexes(generation, result, cx),
            cx,
        );
        cx.notify();
    }

    pub(super) fn load_versions(&mut self, cx: &mut Context<Self>) {
        let Some((generation, cancellation)) = self.versions_operation.begin() else {
            return;
        };
        self.versions_error = None;
        let table = self.table.clone();
        self.spawn_request(
            generation,
            cancellation,
            move |backend, cancellation| async move {
                let versions = backend.versions(&table, cancellation.clone()).await?;
                // Tags only label version pickers: a backend without refs
                // still lists its versions.
                let tags = backend
                    .refs(&table, cancellation)
                    .await
                    .map(|refs| main_tags_by_version(&refs))
                    .unwrap_or_default();
                Ok((versions, tags))
            },
            |this, cx, generation, result| this.apply_versions(generation, result, cx),
            cx,
        );
        cx.notify();
    }

    pub(super) fn run_search(&mut self, cx: &mut Context<Self>) {
        if self.closed {
            return;
        }
        let request = match self.form.validate(&self.table, self.version) {
            Ok(request) => request,
            Err(error) => {
                self.search_validation = Some(error);
                cx.notify();
                return;
            }
        };
        let Some((generation, cancellation)) = self.search_operation.begin() else {
            return;
        };
        self.last_search_request = Some(request.clone());
        self.search_validation = None;
        self.search_error = None;
        self.search_result = None;
        self.search_grid = None;
        self.reset_inspector_focus();
        self.spawn_request(
            generation,
            cancellation,
            move |backend, cancellation| async move { backend.search(request, cancellation).await },
            |this, cx, generation, result| this.apply_search(generation, result, cx),
            cx,
        );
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
        F: FnOnce(Arc<dyn LanceBackend>, CancellationToken) -> Fut + Send + 'static,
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

    pub(super) fn apply_schema(
        &mut self,
        generation: u64,
        result: BackendResult<sqlly_lance::SchemaMetadata>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(metadata) => {
                if !self.schema_operation.succeed(generation) {
                    return;
                }
                let schema = SchemaViewModel::from_metadata(&metadata);
                self.schema_grid = schema_grid(&schema, cx);
                let previous_column = self.form.vector_column.clone();
                let previous_vectors = self.form.vectors.clone();
                self.form.set_vectors(schema.search_vectors.clone());
                // A user-chosen vector role is the search default.
                if let Some(column) = self.role_overrides.vector.clone()
                    && self.form.vectors.iter().any(|vector| vector.path == column)
                {
                    self.form.vector_column = Some(column);
                }
                let vectors_changed = previous_column != self.form.vector_column
                    || previous_vectors != self.form.vectors;
                if vectors_changed {
                    self.invalidate_search(cx);
                }
                self.selects_dirty = true;
                self.schema_metadata = Some(metadata.clone());
                self.query_template = self
                    .form
                    .vector_column
                    .as_deref()
                    .and_then(|column| self.build_query_template(column));
                self.schema = Some(schema);
                self.schema_error = None;
                self.retrieval_error = None;
                self.search_lab_dirty = true;
                self.configure_page(&metadata);
                self.roles_dirty = true;
                self.load_data(cx);
                if !self.is_branch_checkout() {
                    self.prepare_retrieval_backend(cx);
                }
            }
            Err(error) => {
                let kind = error.kind;
                if !self.schema_operation.fail(generation, kind) {
                    return;
                }
                self.schema_error = (kind != LanceErrorKind::Cancelled).then_some(error);
                // Without a schema the page cannot defer vector columns, but
                // rows are still worth showing; it reads every column.
                if kind != LanceErrorKind::Cancelled && self.data.is_none() {
                    self.load_data(cx);
                }
            }
        }
        cx.notify();
    }

    pub(super) fn apply_indexes(
        &mut self,
        generation: u64,
        result: BackendResult<IndexList>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(indexes) => {
                if !self.indexes_operation.succeed(generation) {
                    return;
                }
                self.indexes_grid = indexes_grid(&indexes, cx);
                self.indexes = Some(indexes);
                self.indexes_error = None;
            }
            Err(error) => {
                let kind = error.kind;
                if !self.indexes_operation.fail(generation, kind) {
                    return;
                }
                self.indexes_error = (kind != LanceErrorKind::Cancelled).then_some(error);
            }
        }
        cx.notify();
    }

    pub(super) fn apply_versions(
        &mut self,
        generation: u64,
        result: BackendResult<(VersionList, std::collections::BTreeMap<u64, Vec<String>>)>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok((versions, tags)) => {
                if !self.versions_operation.succeed(generation) {
                    return;
                }
                self.version_tags = tags;
                self.versions_grid = versions_grid(&versions, cx);
                let resolved_version = versions.resolved_version;
                self.versions = Some(versions);
                self.versions_error = None;
                self.selected_version = None;
                self.search_lab_dirty = true;
                // Management and the Browse → Export panel (the same view
                // type) both track the table's latest version.
                for view in [&self.management_view, &self.export_view]
                    .into_iter()
                    .flatten()
                {
                    view.update(cx, |view, cx| view.observe_head(resolved_version, cx));
                }
                if let Some(view) = &self.time_machine_view {
                    view.update(cx, |view, cx| view.observe_head(resolved_version, cx));
                }
            }
            Err(error) => {
                let kind = error.kind;
                if !self.versions_operation.fail(generation, kind) {
                    return;
                }
                self.versions_error = (kind != LanceErrorKind::Cancelled).then_some(error);
            }
        }
        cx.notify();
    }

    pub(super) fn apply_search(
        &mut self,
        generation: u64,
        result: BackendResult<SearchRows>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(mut result) => {
                if !self.search_operation.succeed(generation) {
                    return;
                }
                #[cfg(test)]
                self.successful_search_elapsed_ms.push(result.elapsed_ms);
                self.retrieval_run = self.last_search_request.clone().and_then(|request| {
                    let schema = self.schema_metadata.as_ref()?;
                    let model = retrieval_model(schema, &request.vector_column).ok()?;
                    let resolved = resolved_dataset_for_schema(
                        &self.profile,
                        &self.table,
                        result.table.resolved_version,
                        schema,
                        &model,
                        &request.vector_column,
                    );
                    let config = retrieval_config(
                        &request,
                        model,
                        dataset_ref(&self.profile, &self.table, result.table.resolved_version),
                    );
                    let id_column = self.retrieval_id_column();
                    search_run_from_native(config, resolved, result.clone(), &id_column).ok()
                });
                if let Some(run) = &self.retrieval_run {
                    if let Some(detective) = &self.detective_view {
                        let run = run.clone();
                        detective.update(cx, |detective, cx| detective.follow_search(run, cx));
                    }
                    self.lab_baseline.offer(SearchLabTemplate {
                        name: format!("{} Search Lab", self.table),
                        resolved_dataset: run.resolved_dataset().clone(),
                        suite: suite_for_run(run),
                        baseline_config: run.config().clone(),
                    });
                    self.search_lab_dirty = true;
                }
                self.query_template = self
                    .retrieval_run
                    .as_ref()
                    .and_then(VectorQueryTemplate::from_run);
                prepend_rank(&mut result.table);
                let menu = super::grid_menu::LanceGridMenu {
                    view: cx.weak_entity(),
                    columns: Vec::new(),
                    sensitive: Vec::new(),
                    vectors: Vec::new(),
                    record_ids: self.grid_has_record_ids(&result.table.columns),
                    source: super::handoff::RecordSource::Search,
                };
                self.search_grid = crate::lance::view_support::search_result_grid_with_menu(
                    &result.table.columns,
                    &result.table.rows,
                    menu,
                    cx,
                );
                self.search_result = Some(result);
                self.search_error = None;
                self.reset_inspector_focus();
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

    pub(super) fn invalidate_search(&mut self, cx: &mut Context<Self>) {
        self.search_operation.invalidate();
        self.search_result = None;
        self.search_grid = None;
        self.search_error = None;
        self.search_validation = None;
        self.reset_inspector_focus();
        cx.notify();
    }
}

/// Tag names per version on the main branch (a branch tag names a version of
/// that branch, not of the table's own history), each list sorted by name.
pub(super) fn main_tags_by_version(
    refs: &sqlly_lance::history::DatasetRefs,
) -> std::collections::BTreeMap<u64, Vec<String>> {
    let mut tags = std::collections::BTreeMap::<u64, Vec<String>>::new();
    for tag in refs.tags.iter().filter(|tag| tag.branch.is_none()) {
        tags.entry(tag.version).or_default().push(tag.name.clone());
    }
    for names in tags.values_mut() {
        names.sort();
    }
    tags
}
