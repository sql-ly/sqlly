//! Creates the per-section child panels on first use and routes their events
//! (commits, restores, repair requests) back into the table view.

use super::*;

impl LanceTableView {
    /// The ID column retrieval panels key results by: the user's ID role
    /// first, then the inferred one.
    pub(super) fn retrieval_id_column(&self) -> String {
        self.resolved_roles()
            .and_then(|roles| roles.id.column().map(str::to_owned))
            .or_else(|| self.schema_metadata.as_ref().and_then(default_id_column))
            .unwrap_or_else(|| "id".into())
    }

    pub(super) fn build_query_template(&self, vector_column: &str) -> Option<VectorQueryTemplate> {
        let version = self.schema_metadata.as_ref()?.resolved_version;
        self.build_query_template_at(vector_column, version)
    }

    /// [`Self::build_query_template`] pinned to `version` of the table
    /// instead of the version the tab shows (a RAG trace that ran on an
    /// earlier release opens the Detective there).
    pub(super) fn build_query_template_at(
        &self,
        vector_column: &str,
        version: u64,
    ) -> Option<VectorQueryTemplate> {
        let schema = self.schema_metadata.as_ref()?;
        let model = retrieval_model(schema, vector_column).ok()?;
        Some(VectorQueryTemplate {
            dataset: dataset_ref(&self.profile, &self.table, version),
            model: model.clone(),
            resolved_dataset: resolved_dataset_for_schema(
                &self.profile,
                &self.table,
                version,
                schema,
                &model,
                vector_column,
            ),
            vector_column: vector_column.to_owned(),
        })
    }

    pub(super) fn prepare_retrieval_backend(&mut self, cx: &mut Context<Self>) {
        if self.closed
            || self.retrieval_backend.is_some()
            || self.retrieval_backend_task.is_some()
            || self.query_template.is_none()
        {
            return;
        }
        if !self.profile.database_type.is_lance() {
            self.retrieval_error = Some(BackendError::deferred(
                LanceErrorKind::Unsupported,
                crate::localization::deferred_text(
                    crate::lance::retrieval_backend::NOT_LANCE_PROFILE_KEY,
                ),
            ));
            return;
        }
        let profile = self.profile.clone();
        let id_column = self.retrieval_id_column();
        self.retrieval_backend_task = Some(op_host::spawn_tracked(
            cx,
            async move { native_backend(&profile, &id_column).await },
            |this, result, cx| {
                this.retrieval_backend_task = None;
                match result {
                    Ok(backend) => {
                        this.retrieval_backend = Some(backend);
                        this.retrieval_error = None;
                    }
                    Err(error) => this.retrieval_error = Some(error),
                }
                cx.notify();
            },
        ));
    }

    pub(super) fn ensure_retrieval_views(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(backend) = self.retrieval_backend.clone() else {
            return;
        };
        if self.detective_view.is_none()
            && let Some(template) = self.query_template.clone()
        {
            let latest_search = self.retrieval_run.clone();
            let detective = cx.new(|cx| {
                let mut view = RetrievalDetectiveView::new(backend.clone(), template, window, cx);
                // Opened after a search: start from it, as later ones do.
                if let Some(run) = latest_search {
                    view.follow_search(run, cx);
                }
                view
            });
            self.detective_subscription = Some(cx.subscribe(
                &detective,
                |this, _, event: &crate::lance::detective::DetectiveEvent, cx| {
                    this.handle_detective_event(event, cx);
                },
            ));
            self.detective_view = Some(detective);
        }
        // A newer (unpinned) search rebuilds the lab on its baseline.
        if self.search_lab_view.is_some()
            && self.search_lab_revision != self.lab_baseline.revision()
        {
            self.search_lab_view = None;
            self.search_lab_subscription = None;
        }
        if self.search_lab_view.is_none()
            && let Some(template) = self.lab_baseline.template().cloned()
        {
            self.search_lab_revision = self.lab_baseline.revision();
            match SearchLabDraft::new(template) {
                Ok(draft) => {
                    let view = cx.new(|cx| SearchLabView::new(backend, draft, window, cx));
                    self.search_lab_subscription = Some(cx.subscribe(
                        &view,
                        |this, _, event: &super::super::search_lab::SearchLabEvent, cx| {
                            use super::super::search_lab::SearchLabEvent;
                            match event {
                                // Regression drill-down: open Retrieval Detective
                                // on the query.
                                SearchLabEvent::InvestigateQuery { run, expected_id } => {
                                    if let Some(detective) = &this.detective_view {
                                        detective.update(cx, |detective, cx| {
                                            detective.investigate_regression(
                                                (**run).clone(),
                                                expected_id.clone(),
                                                cx,
                                            );
                                        });
                                        this.show_section(LanceSection::Detective, cx);
                                    }
                                }
                                SearchLabEvent::PinBaseline(pinned) => {
                                    this.lab_baseline.set_pinned(*pinned);
                                    this.search_lab_dirty = true;
                                    cx.notify();
                                }
                            }
                        },
                    ));
                    self.search_lab_view = Some(view);
                    self.search_lab_dirty = true;
                    self.retrieval_error = None;
                }
                Err(error) => {
                    self.retrieval_error = Some(BackendError::new(
                        LanceErrorKind::Failed,
                        super::super::search_lab::lab_validation_message(&error),
                    ));
                }
            }
        }
        if self.search_lab_dirty
            && let Some(view) = &self.search_lab_view
        {
            self.search_lab_dirty = false;
            let pinned = self.lab_baseline.is_pinned();
            let waiting = self.lab_baseline.has_waiting_search();
            let tab_version = self.resolved_version();
            let versions: Option<Vec<u64>> = self.versions.as_ref().map(|list| {
                list.versions
                    .iter()
                    .map(|version| version.version)
                    .collect()
            });
            let tags = self.version_tags.clone();
            view.update(cx, |view, cx| {
                view.set_baseline_state(pinned, waiting, cx);
                view.set_tab_version(tab_version, cx);
                if let Some(versions) = versions {
                    view.set_dataset_versions(versions, cx);
                }
                view.set_version_tags(tags, cx);
            });
        }
    }

    pub(super) fn ensure_management_views(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.section == LanceSection::Management && self.management_view.is_none() {
            let profile = self.profile.clone();
            let transfer_backend = Arc::new(NativeTransferBackend::new(profile.clone()));
            let mode = if self.new_table_mode {
                ManagementMode::CreateOnly
            } else {
                ManagementMode::Full
            };
            let view = cx.new(|cx| {
                LanceManagementView::new_with_mode(
                    profile,
                    self.table.clone(),
                    self.version,
                    transfer_backend,
                    mode,
                    window,
                    cx,
                )
            });
            let subscription = cx.subscribe_in(
                &view,
                window,
                |this, _view, event: &LanceManagementEvent, _window, cx| {
                    this.handle_management_event(event, cx);
                },
            );
            self._subscriptions.push(subscription);
            self.management_view = Some(view);
        }
        if self.section == LanceSection::TimeMachine && self.time_machine_view.is_none() {
            let profile = self.profile.clone();
            let history_backend = Arc::new(NativeHistoryBackend::new(profile.clone()));
            let view = cx.new(|cx| {
                LanceTimeMachineView::new(
                    profile,
                    self.table.clone(),
                    self.version,
                    history_backend,
                    window,
                    cx,
                )
            });
            let subscription = cx.subscribe_in(
                &view,
                window,
                |this, _view, event: &LanceTimeMachineEvent, _window, cx| {
                    this.handle_time_machine_event(event, cx);
                },
            );
            self._subscriptions.push(subscription);
            if let Some((from, to)) = self.pending_compare.take() {
                view.update(cx, |view, cx| view.preselect_versions(from, to, cx));
            }
            self.time_machine_view = Some(view);
        }
    }

    /// Creates the Index Autopsy, Embedding Observatory, Media Similarity
    /// Explorer, and Maintenance child views the first time their section is
    /// shown. Index maintenance needs a writable catalog backend, which only
    /// an embedded LanceDB profile can provide.
    pub(super) fn ensure_analysis_views(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.section == LanceSection::IndexLab && self.index_lab_view.is_none() {
            let profile = self.profile.clone();
            let catalog: Option<SharedCatalogBackend> =
                (profile.database_type == DatabaseType::LanceDb).then(|| {
                    Arc::new(NativeCatalogBackend::new(profile.clone())) as SharedCatalogBackend
                });
            let view = cx.new(|cx| {
                IndexLabView::new(
                    profile,
                    self.table.clone(),
                    self.version,
                    None,
                    catalog,
                    window,
                    cx,
                )
            });
            let subscription = cx.subscribe_in(
                &view,
                window,
                |this, _view, event: &IndexLabEvent, _window, cx| {
                    this.handle_index_lab_event(event, cx);
                },
            );
            self._subscriptions.push(subscription);
            self.index_lab_view = Some(view);
        }
        if self.section == LanceSection::Observatory && self.observatory_view.is_none() {
            let profile = self.profile.clone();
            let view = cx.new(|cx| {
                ObservatoryView::new(profile, self.table.clone(), self.version, None, window, cx)
            });
            let subscription = cx.subscribe_in(
                &view,
                window,
                |this, _view, event: &ObservatoryEvent, window, cx| {
                    this.handle_observatory_event(event, window, cx);
                },
            );
            self._subscriptions.push(subscription);
            self.observatory_view = Some(view);
        }
        if self.section == LanceSection::Media && self.media_view.is_none() {
            let profile = self.profile.clone();
            let view = cx.new(|cx| {
                let mut view = MediaExplorerView::new(
                    profile,
                    self.table.clone(),
                    self.version,
                    None,
                    window,
                    cx,
                );
                // Text and image search use the encoder from Settings ▸ AI ▸
                // On device; with none set, the Search tab says so.
                view.reload_encoder_settings(cx);
                view
            });
            let subscription =
                cx.subscribe(&view, |this, _view, event: &MediaExplorerEvent, cx| {
                    let MediaExplorerEvent::Committed(receipt) = event;
                    this.refresh_after_verified_change(receipt.new_version, cx);
                    cx.emit(LanceTableEvent::Committed(receipt.clone()));
                });
            self._subscriptions.push(subscription);
            self.media_view = Some(view);
        }
        if self.section == LanceSection::Indexes
            && self.indexes_maintenance
            && self.maintenance_view.is_none()
        {
            let profile = self.profile.clone();
            let view = cx.new(|cx| {
                LanceMaintenanceView::new(
                    profile,
                    self.table.clone(),
                    self.version,
                    None,
                    window,
                    cx,
                )
            });
            let subscription = cx.subscribe_in(
                &view,
                window,
                |this, _view, event: &MaintenanceEvent, _window, cx| {
                    this.handle_maintenance_event(event, cx);
                },
            );
            self._subscriptions.push(subscription);
            self.maintenance_view = Some(view);
        }
    }

    /// Jumps from a Table Overview health recommendation directly into the
    /// Maintenance tab, creating the maintenance view on demand and
    /// pre-selecting the matching maintenance action.
    pub(super) fn open_maintenance_for_health(
        &mut self,
        action: super::overview::HealthAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_maintenance(cx);
        self.ensure_analysis_views(window, cx);
        if let Some(view) = &self.maintenance_view {
            view.update(cx, |maintenance, cx| match action {
                super::overview::HealthAction::CompactTable => {
                    maintenance.preselect_action(
                        crate::lance::maintenance::MaintenanceAction::CompactTable,
                        None,
                        cx,
                    );
                }
                super::overview::HealthAction::OptimizeIndex { index_name } => {
                    maintenance.preselect_action(
                        crate::lance::maintenance::MaintenanceAction::OptimizeIndices,
                        Some(index_name),
                        cx,
                    );
                }
            });
        }
    }

    pub(super) fn handle_index_lab_event(&mut self, event: &IndexLabEvent, cx: &mut Context<Self>) {
        match event {
            IndexLabEvent::Committed(receipt) => {
                self.apply_catalog_commit(receipt, Some(LanceSection::IndexLab), cx);
            }
        }
    }

    pub(super) fn handle_maintenance_event(
        &mut self,
        event: &MaintenanceEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            MaintenanceEvent::Committed(receipt) => {
                self.apply_catalog_commit(receipt, Some(LanceSection::Indexes), cx);
            }
            // The head did not move; only the retained-version list changed.
            MaintenanceEvent::VersionsCleaned(_) => self.load_versions(cx),
        }
    }

    /// A catalog change landed in a child panel: reload the table metadata
    /// and tell the workbench, which shows the commit status.
    pub(super) fn apply_catalog_commit(
        &mut self,
        receipt: &CatalogReceipt,
        source: Option<LanceSection>,
        cx: &mut Context<Self>,
    ) {
        match receipt.new_version {
            Some(new_version) => {
                self.refresh_after_verified_change_from(new_version, source, cx);
            }
            None => {
                self.load_data(cx);
                self.load_schema(cx);
                self.load_indexes(cx);
                self.load_versions(cx);
            }
        }
        cx.emit(LanceTableEvent::CatalogCommitted(receipt.clone()));
    }

    pub(super) fn handle_observatory_event(
        &mut self,
        event: &ObservatoryEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            ObservatoryEvent::RepairRequested(predicate) => {
                self.set_section(LanceSection::Management, cx);
                self.ensure_management_views(window, cx);
                if let Some(view) = &self.management_view {
                    view.update(cx, |view, cx| {
                        view.suggest_delete_predicate(predicate, window, cx)
                    });
                }
            }
            ObservatoryEvent::InspectInData { row_id, id_column } => {
                self.inspect_record_in_data(row_id, id_column, window, cx);
            }
            ObservatoryEvent::OpenInMedia { row_id, id_column } => {
                self.open_record_in_media(row_id, id_column, window, cx);
            }
            ObservatoryEvent::SendToDetective {
                row_id,
                id_column,
                vector_column,
                query_vector,
            } => {
                self.send_point_to_detective(
                    row_id.clone(),
                    id_column.clone(),
                    vector_column.clone(),
                    query_vector.clone(),
                    cx,
                );
            }
        }
    }

    pub(super) fn handle_management_event(
        &mut self,
        event: &LanceManagementEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            LanceManagementEvent::WriteOptInRequested => {
                cx.emit(LanceTableEvent::WriteOptInRequested);
            }
            LanceManagementEvent::TimeMachineRequested => {
                self.set_section(LanceSection::TimeMachine, cx);
            }
            LanceManagementEvent::Committed(receipt) => {
                self.refresh_after_verified_change(receipt.new_version, cx);
                cx.emit(LanceTableEvent::Committed(receipt.clone()));
            }
            LanceManagementEvent::Exported(receipt) => {
                cx.emit(LanceTableEvent::Exported(receipt.clone()));
            }
            LanceManagementEvent::TablesChanged => cx.emit(LanceTableEvent::TablesChanged),
        }
    }

    pub(super) fn handle_time_machine_event(
        &mut self,
        event: &LanceTimeMachineEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            LanceTimeMachineEvent::WriteOptInRequested => {
                cx.emit(LanceTableEvent::WriteOptInRequested);
            }
            LanceTimeMachineEvent::ManagementRequested => {
                self.set_section(LanceSection::Management, cx);
            }
            LanceTimeMachineEvent::Restored(receipt) => {
                self.refresh_after_verified_change(receipt.new_version, cx);
                cx.emit(LanceTableEvent::Restored(receipt.clone()));
            }
            LanceTimeMachineEvent::OpenVersion(version) => {
                cx.emit(LanceTableEvent::OpenVersion(*version));
            }
            LanceTimeMachineEvent::OpenCheckout(checkout) => {
                cx.emit(LanceTableEvent::OpenCheckout(checkout.clone()));
            }
        }
    }

    pub(super) fn refresh_after_verified_change(
        &mut self,
        new_version: u64,
        cx: &mut Context<Self>,
    ) {
        self.refresh_after_verified_change_from(new_version, None, cx);
    }

    /// `source` is the section whose child panel already reloaded itself
    /// after committing; every other panel is told the head moved.
    pub(super) fn refresh_after_verified_change_from(
        &mut self,
        new_version: u64,
        source: Option<LanceSection>,
        cx: &mut Context<Self>,
    ) {
        self.invalidate_search(cx);
        self.retrieval_backend = None;
        self.retrieval_run = None;
        self.query_template = None;
        self.lab_baseline.clear();
        self.detective_view = None;
        self.detective_subscription = None;
        self.search_lab_view = None;
        self.search_lab_subscription = None;
        self.search_lab_dirty = true;
        self.retrieval_error = None;
        self.last_search_request = None;
        if let Some(view) = &self.management_view {
            view.update(cx, |view, cx| view.observe_head(new_version, cx));
        }
        if let Some(view) = &self.time_machine_view {
            view.update(cx, |view, cx| view.observe_head(new_version, cx));
        }
        if source != Some(LanceSection::IndexLab)
            && let Some(view) = &self.index_lab_view
        {
            view.update(cx, |view, cx| view.observe_head(new_version, cx));
        }
        if let Some(view) = &self.observatory_view {
            view.update(cx, |view, cx| view.observe_head(new_version, cx));
        }
        if let Some(view) = &self.media_view {
            view.update(cx, |view, cx| view.observe_head(new_version, cx));
        }
        if source != Some(LanceSection::Indexes)
            && let Some(view) = &self.maintenance_view
        {
            view.update(cx, |view, cx| view.observe_head(new_version, cx));
        }
        self.load_overview(cx);
        self.load_schema(cx);
        self.load_indexes(cx);
        self.load_versions(cx);
    }
}
