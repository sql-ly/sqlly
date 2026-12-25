//! Index and table maintenance for the Indexes section: build, drop, refresh
//! or retrain an index, compact a table, and clean up retained versions.
//! Every catalog action is previewed by the engine first and committed only
//! after the operation hash is typed and a one-time approval is given;
//! cleanup shows a dry-run plan and runs only after the table name is typed.
//! Commits run as maintenance jobs listed with their real status.

#[path = "maintenance_model.rs"]
mod maintenance_model;

mod backend;
mod capability_model;
mod cleanup;
mod cleanup_model;
mod controls;
mod estimate_model;
mod jobs;
mod jobs_model;
mod operations;
mod render;

use std::sync::Arc;

use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable, IntoElement, Render,
    Subscription, Task, Window, div, prelude::*, px,
};
use gpui_component::Disableable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputState};
use gpui_component::scroll::ScrollableElement as _;
use gpui_component::select::{Select, SelectState};
use sqlly_core::{ConnectionProfile, DatabaseType};
use sqlly_lance::IndexMetadata;
use sqlly_lance::ddl::CatalogReceipt;
use sqlly_lance::history::CleanupReceipt;
use sqlly_lance::index_estimate::IndexBuildEstimate;
use sqlly_lance::jobs::{MaintenanceJob, RemoteMaintenanceStatus};

use crate::lance::theme::Theme;

use super::index_lab::index_lab_model::ApplyReview;
use super::lab_backend::LabSchema;
use super::management::management_error_message;
use super::management_backend::ManagementError;
use super::management_model::WritePermission;
use super::op_host::{self, LanceOpHost};
use super::view_model::{OperationPhase, OperationState};
use super::view_support::{
    danger_style, error_text, field, note, note_text, status_line, warning_text,
};
use backend::{NativeMaintenanceBackend, SharedMaintenanceBackend};
use capability_model::MaintenanceSupport;
use cleanup_model::{CleanupForm, CleanupReview, CleanupValidation};
pub use maintenance_model::MaintenanceAction;
use maintenance_model::{IntentContext, MaintenanceForm, MaintenanceValidation};

/// Emitted after a change landed in the dataset.
#[derive(Debug, Clone)]
pub enum MaintenanceEvent {
    Committed(CatalogReceipt),
    /// Retained versions were removed; the head did not move.
    VersionsCleaned(CleanupReceipt),
}

#[derive(Debug, Default)]
struct Errors {
    load: Option<ManagementError>,
    preview: Option<ManagementError>,
    commit: Option<ManagementError>,
    estimate: Option<ManagementError>,
    cleanup_plan: Option<ManagementError>,
    cleanup_run: Option<ManagementError>,
    job_cancel: Option<ManagementError>,
}

#[derive(Default)]
struct Operations {
    load: OperationState,
    preview: OperationState,
    commit: OperationState,
    estimate: OperationState,
    cleanup_plan: OperationState,
    cleanup_run: OperationState,
}

impl Operations {
    fn all(&mut self) -> [&mut OperationState; 6] {
        [
            &mut self.load,
            &mut self.preview,
            &mut self.commit,
            &mut self.estimate,
            &mut self.cleanup_plan,
            &mut self.cleanup_run,
        ]
    }

    fn writing(&self) -> bool {
        self.commit.is_active() || self.cleanup_run.is_active()
    }
}

struct Controls {
    action_select: Entity<SelectState<Vec<String>>>,
    index_type_select: Entity<SelectState<Vec<String>>>,
    column_select: Entity<SelectState<Vec<String>>>,
    metric_select: Entity<SelectState<Vec<String>>>,
    fts_language_select: Entity<SelectState<Vec<String>>>,
    fts_tokenizer_select: Entity<SelectState<Vec<String>>>,
    existing_index_select: Entity<SelectState<Vec<String>>>,
    optimize_scope_select: Entity<SelectState<Vec<String>>>,
    cleanup_mode_select: Entity<SelectState<Vec<String>>>,
    partitions_input: Entity<InputState>,
    index_name_input: Entity<InputState>,
    hash_input: Entity<InputState>,
    cleanup_value_input: Entity<InputState>,
    cleanup_name_input: Entity<InputState>,
}

pub struct LanceMaintenanceView {
    backend: SharedMaintenanceBackend,
    table: String,
    version: Option<u64>,
    /// The profile itself allows writes (write opt-in, no runtime
    /// read-only). Combined with the checkout to give `can_write`, so
    /// returning to HEAD unlocks the panel again.
    profile_writable: bool,
    /// A cloud connection: read-only for good, so no setting is suggested.
    cloud: bool,
    can_write: bool,
    /// The newest head this panel has seen, for cleanup's stale-plan check.
    head: Option<u64>,
    support: MaintenanceSupport,
    remote_status: Option<RemoteMaintenanceStatus>,
    form: MaintenanceForm,
    schema: Option<LabSchema>,
    indexes: Vec<IndexMetadata>,
    review: Option<ApplyReview>,
    receipt: Option<CatalogReceipt>,
    estimate: Option<IndexBuildEstimate>,
    cleanup_form: CleanupForm,
    cleanup_review: Option<CleanupReview>,
    cleanup_validation: Option<CleanupValidation>,
    jobs: Vec<MaintenanceJob>,
    job_poll: Option<Task<()>>,
    status: Option<&'static str>,
    validation: Option<MaintenanceValidation>,
    errors: Errors,
    operations: Operations,
    controls: Controls,
    controls_dirty: bool,
    syncing_controls: bool,
    focus_handle: FocusHandle,
    focus_pending: bool,
    closed: bool,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for LanceMaintenanceView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<MaintenanceEvent> for LanceMaintenanceView {}

impl LanceMaintenanceView {
    /// `backend` is opened natively when `None`. Index maintenance, compaction,
    /// and version cleanup work on both embedded LanceDB tables and standalone
    /// raw `.lance` datasets.
    pub fn new(
        profile: ConnectionProfile,
        table: impl Into<String>,
        version: Option<u64>,
        backend: Option<SharedMaintenanceBackend>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let form = MaintenanceForm::default();
        let cleanup_form = CleanupForm::default();
        let backend =
            backend.unwrap_or_else(|| Arc::new(NativeMaintenanceBackend::new(profile.clone())));
        let catalog_actions = matches!(
            profile.database_type,
            DatabaseType::LanceDb | DatabaseType::Lance
        );
        let profile_writable =
            WritePermission::from_profile(&profile, None).context_allows_writes();
        let (controls, mut subscriptions) = controls::build(&form, &cleanup_form, window, cx);
        subscriptions.push(op_host::observe_localization_changed(
            window,
            cx,
            |this, _window, cx| {
                this.controls_dirty = true;
                cx.notify();
            },
        ));
        let mut this = Self {
            backend,
            table: table.into(),
            version,
            profile_writable,
            cloud: profile.is_lance_remote(),
            can_write: profile_writable && version.is_none(),
            head: None,
            support: MaintenanceSupport::assumed(catalog_actions),
            remote_status: None,
            form,
            schema: None,
            indexes: Vec::new(),
            review: None,
            receipt: None,
            estimate: None,
            cleanup_form,
            cleanup_review: None,
            cleanup_validation: None,
            jobs: Vec::new(),
            job_poll: None,
            status: None,
            validation: None,
            errors: Errors::default(),
            operations: Operations::default(),
            controls,
            controls_dirty: true,
            syncing_controls: false,
            focus_handle: cx.focus_handle(),
            focus_pending: false,
            closed: false,
            _subscriptions: subscriptions,
        };
        this.load(cx);
        this
    }

    /// Reloads the schema and whatever the panel had cached against it.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.load(cx);
    }

    /// Pre-selects a maintenance action (for example from Table Overview's
    /// Health Advisor card) and syncs the form controls.
    pub fn preselect_action(
        &mut self,
        action: MaintenanceAction,
        optimize_index: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self
            .form
            .preselect_action(action, optimize_index, &self.support)
        {
            self.drop_review();
            self.controls_dirty = true;
            cx.notify();
        }
    }

    pub fn request_focus(&mut self, cx: &mut Context<Self>) {
        self.focus_pending = true;
        cx.notify();
    }

    /// Cancels running work. A running job is asked to stop; its status in
    /// the list says whether the engine had already committed.
    pub fn cancel_active_operation(&mut self, cx: &mut Context<Self>) -> bool {
        let cancelled = op_host::cancel_all(&mut self.operations.all());
        if cancelled {
            cx.notify();
        }
        cancelled
    }

    pub fn shutdown(&mut self) {
        self.closed = true;
        self.job_poll = None;
        op_host::close_all(&mut self.operations.all());
    }

    /// The dataset moved under the panel: any preview or cleanup plan is
    /// stale, so both are dropped and the schema and index list reloaded.
    pub fn observe_head(&mut self, new_version: u64, cx: &mut Context<Self>) {
        self.version = None;
        self.head = Some(new_version);
        self.can_write = self.profile_writable;
        self.review = None;
        self.cleanup_review = None;
        self.estimate = None;
        self.controls_dirty = true;
        self.load(cx);
    }

    fn historical(&self) -> bool {
        self.version.is_some()
    }

    fn intent_context(&self) -> IntentContext<'_> {
        IntentContext {
            writable: self.can_write,
            historical: self.historical(),
            support: &self.support,
            index_count: self.indexes.len(),
        }
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        let backend = self.backend.clone();
        let table = self.table.clone();
        let version = self.version;
        self.spawn_operation(
            |this| &mut this.operations.load,
            move |cancellation| async move {
                let schema = backend
                    .schema(&table, version, cancellation.clone())
                    .await?;
                let indexes = backend.indexes(&table, cancellation.clone()).await?;
                let support = backend.support(cancellation.clone()).await?;
                let remote_status = backend
                    .remote_status(&table, cancellation)
                    .await
                    .ok()
                    .flatten();
                Ok((schema, indexes, support, remote_status))
            },
            |this, generation, result, cx| {
                match result {
                    Ok((schema, indexes, support, remote_status)) => {
                        if !this.operations.load.succeed(generation) {
                            return;
                        }
                        this.errors.load = None;
                        if this.version.is_none() {
                            this.head = Some(schema.resolved_version);
                        }
                        this.form.set_schema(&schema);
                        this.form.set_indexes(&indexes.indices);
                        this.form.set_support(&support);
                        this.schema = Some(schema);
                        this.indexes = indexes.indices;
                        this.support = support;
                        this.remote_status = remote_status;
                        this.controls_dirty = true;
                    }
                    Err(error) => {
                        if !Self::fail(
                            &mut this.errors.load,
                            &mut this.operations.load,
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
}

impl Render for LanceMaintenanceView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.focus_pending {
            self.focus_pending = false;
            window.focus(&self.focus_handle, cx);
        }
        self.sync_controls(window, cx);
        div()
            .flex()
            .flex_col()
            .size_full()
            .min_h_0()
            .bg(Theme::bg())
            .track_focus(&self.focus_handle)
            // Escape is bound app-wide (to the tab switcher's cancel), so
            // it reaches this view as that action, never as a key event.
            .on_action(
                cx.listener(|this, _: &crate::app::CancelTabSwitcher, _, cx| {
                    if !(this.cancel_active_operation(cx) || this.dismiss_review(cx)) {
                        cx.propagate();
                    }
                }),
            )
            .child(self.render_header(cx))
            .children(self.render_status())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .gap(px(Theme::scaled(12.0)))
                    .p(px(Theme::scaled(12.0)))
                    .child(self.render_remote_status(cx))
                    .child(self.render_form(cx))
                    .child(self.render_review(cx))
                    .child(self.render_cleanup(cx))
                    .child(self.render_jobs(cx)),
            )
    }
}

impl LanceOpHost for LanceMaintenanceView {
    fn is_closed(&self) -> bool {
        self.closed
    }
}

impl Drop for LanceMaintenanceView {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use gpui::{TestAppContext, VisualTestContext};
    use sqlly_lance::ddl::{ApprovedCatalogAction, CatalogIntent, CatalogPreview, CatalogReceipt};
    use sqlly_lance::history::{
        CleanupConfirmation, CleanupCounts, CleanupPlan, CleanupRequest, CleanupRetention,
        HistoryLossNotice, ResolvedCleanupPolicy,
    };
    use sqlly_lance::jobs::{
        CancelSemantics, JobStatus, JobTarget, MaintenanceJobs, MaintenanceOperation,
    };
    use sqlly_lance::{BackendKind, CancellationToken, IndexBuildSpec, IndexList};

    use super::super::lab_backend::CatalogBackend;
    use super::super::management_backend::ManagementResult;
    use super::backend::MaintenanceBackend;
    use super::*;

    struct FakeMaintenanceBackend {
        jobs: MaintenanceJobs,
        enqueued: AtomicUsize,
    }

    impl FakeMaintenanceBackend {
        fn new() -> Self {
            Self {
                jobs: MaintenanceJobs::new(),
                enqueued: AtomicUsize::new(0),
            }
        }

        fn enqueue_count(&self) -> usize {
            self.enqueued.load(Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl CatalogBackend for FakeMaintenanceBackend {
        async fn schema(
            &self,
            _table: &str,
            _version: Option<u64>,
            _cancellation: CancellationToken,
        ) -> ManagementResult<LabSchema> {
            Ok(LabSchema {
                resolved_version: 5,
                columns: Vec::new(),
                vector_columns: Vec::new(),
                id_columns: Vec::new(),
                text_columns: Vec::new(),
                binary_columns: Vec::new(),
                scalar_columns: Vec::new(),
            })
        }

        async fn indexes(
            &self,
            table: &str,
            _cancellation: CancellationToken,
        ) -> ManagementResult<IndexList> {
            Ok(IndexList {
                table: table.into(),
                resolved_version: 5,
                indices: Vec::new(),
            })
        }

        async fn preview(
            &self,
            _intent: CatalogIntent,
            _cancellation: CancellationToken,
        ) -> ManagementResult<CatalogPreview> {
            Err(ManagementError::failed("unused"))
        }

        async fn commit(
            &self,
            _approval: ApprovedCatalogAction,
            _cancellation: CancellationToken,
        ) -> ManagementResult<CatalogReceipt> {
            Err(ManagementError::failed("unused"))
        }
    }

    #[async_trait::async_trait]
    impl MaintenanceBackend for FakeMaintenanceBackend {
        async fn support(
            &self,
            _cancellation: CancellationToken,
        ) -> ManagementResult<MaintenanceSupport> {
            Ok(MaintenanceSupport::assumed(true))
        }

        async fn plan_cleanup(
            &self,
            _request: CleanupRequest,
            _cancellation: CancellationToken,
        ) -> ManagementResult<CleanupPlan> {
            Err(ManagementError::failed("unused"))
        }

        fn enqueue(&self, table: &str, operation: MaintenanceOperation) -> MaintenanceJob {
            self.enqueued.fetch_add(1, Ordering::SeqCst);
            self.jobs.enqueue(
                JobTarget {
                    backend: BackendKind::EmbeddedLanceDb,
                    path: std::path::PathBuf::from("/tmp/maintenance-tests.lance"),
                    table: table.into(),
                },
                operation,
                CancelSemantics::LocalBestEffort,
            )
        }

        async fn run_catalog_job(
            &self,
            _job_id: u64,
            _approval: ApprovedCatalogAction,
            _cancellation: CancellationToken,
        ) -> ManagementResult<MaintenanceJob> {
            Err(ManagementError::failed("catalog job failed"))
        }

        async fn run_cleanup_job(
            &self,
            _job_id: u64,
            _confirmation: CleanupConfirmation,
            _cancellation: CancellationToken,
        ) -> ManagementResult<MaintenanceJob> {
            Err(ManagementError::failed("cleanup job failed"))
        }

        fn jobs(&self) -> Vec<MaintenanceJob> {
            self.jobs.list()
        }

        fn request_cancel(&self, job_id: u64) -> ManagementResult<JobStatus> {
            self.jobs
                .request_cancel(job_id)
                .map_err(|e| ManagementError::failed(e.to_string()))
        }

        async fn estimate_index_build(
            &self,
            _table: &str,
            _column: &str,
            _spec: IndexBuildSpec,
            _cancellation: CancellationToken,
        ) -> ManagementResult<IndexBuildEstimate> {
            Err(ManagementError::failed("unused"))
        }
    }

    fn open_view(
        cx: &mut TestAppContext,
        backend: Arc<FakeMaintenanceBackend>,
    ) -> (Entity<LanceMaintenanceView>, &mut VisualTestContext) {
        crate::ensure_test_tokio_runtime();
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
            crate::theme::sync_component_theme(cx);
        });
        let mut profile = ConnectionProfile::sql_login(
            "local-lance",
            "/tmp/maintenance-tests.lance",
            "",
            sqlly_core::SecretRef {
                provider: sqlly_core::SecretProvider::InMemory,
                key: String::new(),
            },
        );
        profile.database_type = DatabaseType::LanceDb;
        profile.block_all_but_select = false;
        profile.enforce_read_only = false;
        let slot = Rc::new(RefCell::new(None));
        let opened = slot.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let view = cx.new(|cx| {
                LanceMaintenanceView::new(profile, "chunks", None, Some(backend), window, cx)
            });
            *opened.borrow_mut() = Some(view.clone());
            gpui_component::Root::new(view, window, cx)
        });
        let view = slot.borrow().clone().expect("maintenance view opened");
        (view, cx)
    }

    fn approved_review() -> ApplyReview {
        let mut review = ApplyReview::new(CatalogPreview {
            preview_id: 1,
            backend: BackendKind::EmbeddedLanceDb,
            table: "chunks".into(),
            observed_version: Some(5),
            operation_hash: "abcd1234".into(),
            summary: "Compact table".into(),
            intent: CatalogIntent::CompactTable {
                table: "chunks".into(),
            },
            created_at: chrono::Utc::now(),
        });
        review.typed_confirmation = "abcd1234".into();
        review.one_time_approval = true;
        review
    }

    fn confirmed_cleanup_review() -> CleanupReview {
        let mut review = CleanupReview::new(CleanupPlan {
            plan_id: 1,
            operation_hash: "cleanup-hash".into(),
            table: "chunks".into(),
            observed_head_version: 5,
            retention: CleanupRetention::KeepLatest(2),
            policy: ResolvedCleanupPolicy {
                before_timestamp: None,
                before_version: Some(4),
            },
            versions_selected_by_policy: vec![1, 2, 3],
            protected_tags: Vec::new(),
            branch_references: Vec::new(),
            dry_run: CleanupCounts::default(),
            candidates: Vec::new(),
            candidates_truncated: false,
            engine_warnings: Vec::new(),
            history_loss: HistoryLossNotice::RemovedVersionsCannotBeCheckedOutOrRestored,
            created_at: chrono::Utc::now(),
        });
        review.typed_table_name = "chunks".into();
        review
    }

    #[gpui::test]
    fn commit_rejects_double_submit_and_post_shutdown_and_clears_review_on_error(
        cx: &mut TestAppContext,
    ) {
        let backend = Arc::new(FakeMaintenanceBackend::new());
        let (view, cx) = open_view(cx, backend.clone());

        // First commit starts, second while writing is ignored without enqueuing.
        view.update(cx, |view, cx| {
            view.can_write = true;
            view.review = Some(approved_review());
            view.commit(cx);
            assert_eq!(backend.enqueue_count(), 1);
            assert!(view.operations.writing());

            view.commit(cx);
            assert_eq!(
                backend.enqueue_count(),
                1,
                "double-commit while writing must not enqueue a second job"
            );
        });

        // Wait for the failing catalog job to settle and verify review is cleared.
        for _ in 0..100 {
            cx.run_until_parked();
            let done = view.read_with(cx, |view, _| !view.operations.commit.is_active());
            if done {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        view.read_with(cx, |view, _| {
            assert!(
                view.review.is_none(),
                "commit error must clear the single-use review"
            );
            assert!(view.errors.commit.is_some());
        });

        // Cleanup error also clears cleanup_review after generation verification.
        view.update(cx, |view, cx| {
            view.head = Some(5);
            view.cleanup_review = Some(confirmed_cleanup_review());
            view.execute_cleanup(cx);
            assert_eq!(backend.enqueue_count(), 2);
            // Double submit while writing is ignored.
            view.execute_cleanup(cx);
            assert_eq!(
                backend.enqueue_count(),
                2,
                "double cleanup while writing must not enqueue a second job"
            );
        });
        for _ in 0..100 {
            cx.run_until_parked();
            let done = view.read_with(cx, |view, _| !view.operations.cleanup_run.is_active());
            if done {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        view.read_with(cx, |view, _| {
            assert!(
                view.cleanup_review.is_none(),
                "cleanup error must clear the single-use cleanup_review"
            );
            assert!(view.errors.cleanup_run.is_some());
        });

        // After shutdown, neither commit nor cleanup enqueues a job.
        view.update(cx, |view, cx| {
            view.head = Some(5);
            view.review = Some(approved_review());
            view.cleanup_review = Some(confirmed_cleanup_review());
            view.shutdown();
            let before = backend.enqueue_count();
            view.commit(cx);
            view.execute_cleanup(cx);
            assert_eq!(
                backend.enqueue_count(),
                before,
                "post-shutdown commit/cleanup must not enqueue jobs"
            );
        });
    }
}
