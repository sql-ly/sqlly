//! Search impact panel: run one exact search on the base and target versions, compare the hit
//! lists, and re-run it after a restore to verify the new head.

use sqlly_lance::history::{RestoreSearchVerification, VersionSearchRequest, VersionSearchRun};

use super::impact_model::{
    RestoreVerificationPlan, SearchImpact, SearchImpactDraft, SearchImpactError, build_impact,
    id_columns, vector_columns,
};
use super::render_impact::movement_grid;
use super::*;

pub(super) struct ImpactPanel {
    pub(super) draft: SearchImpactDraft,
    pub(super) vector_select: Entity<SelectState<Vec<String>>>,
    pub(super) id_select: Entity<SelectState<Vec<String>>>,
    pub(super) query_input: Entity<InputState>,
    pub(super) k_input: Entity<InputState>,
    vector_columns: Vec<String>,
    id_columns: Vec<String>,
    syncing: bool,
    /// Set when the comparison changed without a context to rebuild grids; render rebuilds.
    pub(super) needs_refresh: bool,
    pub(super) operation: OperationState,
    pub(super) verify_operation: OperationState,
    pub(super) last_request: Option<VersionSearchRequest>,
    last_run: Option<VersionSearchRun>,
    pub(super) impact: Option<SearchImpact>,
    pub(super) movement_grid: Option<Entity<SqllyDataTable>>,
    pub(super) error: Option<ManagementError>,
    pub(super) validation: Option<SearchImpactError>,
    pub(super) verification_plan: Option<RestoreVerificationPlan>,
    pub(super) verification: Option<RestoreSearchVerification>,
    pub(super) verification_grid: Option<Entity<SqllyDataTable>>,
    pub(super) verify_error: Option<ManagementError>,
}

impl ImpactPanel {
    pub(super) fn new(
        window: &mut Window,
        cx: &mut Context<LanceTimeMachineView>,
    ) -> (Self, Vec<Subscription>) {
        let draft = SearchImpactDraft::default();
        let vector_select = cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let id_select = cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let query_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.time_machine.impact_query_record_placeholder",
            ))
        });
        let k = draft.k.clone();
        let k_input = cx.new(|cx| {
            let mut state =
                InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                    window,
                    cx,
                    "lance.time_machine.impact_k_placeholder",
                ));
            state.set_value(k, window, cx);
            state
        });
        let subscriptions = vec![
            cx.subscribe_in(
                &vector_select,
                window,
                |this, select, event: &SelectEvent<Vec<String>>, _window, cx| {
                    let SelectEvent::Confirm(Some(_)) = event else {
                        return;
                    };
                    if this.impact.syncing {
                        return;
                    }
                    let column = select
                        .read(cx)
                        .selected_index(cx)
                        .and_then(|index| this.impact.vector_columns.get(index.row).cloned());
                    this.impact.draft.vector_column = column;
                    this.impact.validation = None;
                    cx.notify();
                },
            ),
            cx.subscribe_in(
                &id_select,
                window,
                |this, select, event: &SelectEvent<Vec<String>>, _window, cx| {
                    let SelectEvent::Confirm(Some(_)) = event else {
                        return;
                    };
                    if this.impact.syncing {
                        return;
                    }
                    let column = select
                        .read(cx)
                        .selected_index(cx)
                        .and_then(|index| this.impact.id_columns.get(index.row).cloned());
                    this.impact.draft.id_column = column;
                    this.impact.validation = None;
                    cx.notify();
                },
            ),
            cx.subscribe_in(
                &query_input,
                window,
                |this, input, event: &InputEvent, _window, cx| {
                    if matches!(event, InputEvent::Change) {
                        this.impact.draft.query_record = input.read(cx).value().to_string();
                        this.impact.validation = None;
                        cx.notify();
                    }
                },
            ),
            cx.subscribe_in(
                &k_input,
                window,
                |this, input, event: &InputEvent, _window, cx| {
                    if matches!(event, InputEvent::Change) {
                        this.impact.draft.k = input.read(cx).value().to_string();
                        this.impact.validation = None;
                        cx.notify();
                    }
                },
            ),
        ];
        let panel = Self {
            draft,
            vector_select,
            id_select,
            query_input,
            k_input,
            vector_columns: Vec::new(),
            id_columns: Vec::new(),
            syncing: false,
            needs_refresh: false,
            operation: OperationState::default(),
            verify_operation: OperationState::default(),
            last_request: None,
            last_run: None,
            impact: None,
            movement_grid: None,
            error: None,
            validation: None,
            verification_plan: None,
            verification: None,
            verification_grid: None,
            verify_error: None,
        };
        (panel, subscriptions)
    }

    pub(super) fn operations_mut(&mut self) -> [&mut OperationState; 2] {
        [&mut self.operation, &mut self.verify_operation]
    }
}

impl LanceTimeMachineView {
    /// Keeps the vector and ID column pickers in step with the base version's schema.
    pub(super) fn sync_impact_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.impact.needs_refresh {
            self.impact.needs_refresh = false;
            self.refresh_impact(cx);
        }
        let vectors = vector_columns(&self.columns);
        let ids = id_columns(&self.columns);
        if vectors == self.impact.vector_columns && ids == self.impact.id_columns {
            return;
        }
        let draft = &mut self.impact.draft;
        if draft
            .vector_column
            .as_ref()
            .is_none_or(|column| !vectors.contains(column))
        {
            draft.vector_column = vectors.first().cloned();
        }
        if draft
            .id_column
            .as_ref()
            .is_none_or(|column| !ids.contains(column))
        {
            draft.id_column = self
                .model
                .key_column
                .clone()
                .filter(|key| ids.contains(key))
                .or_else(|| ids.first().cloned());
        }
        let position = |items: &[String], value: &Option<String>| {
            value
                .as_ref()
                .and_then(|value| items.iter().position(|item| item == value))
                .map(IndexPath::new)
        };
        let vector_index = position(&vectors, &draft.vector_column);
        let id_index = position(&ids, &draft.id_column);
        self.impact.syncing = true;
        self.impact.vector_select.update(cx, |select, cx| {
            select.set_items(vectors.clone(), window, cx);
            select.set_selected_index(vector_index, window, cx);
        });
        self.impact.id_select.update(cx, |select, cx| {
            select.set_items(ids.clone(), window, cx);
            select.set_selected_index(id_index, window, cx);
        });
        self.impact.syncing = false;
        self.impact.vector_columns = vectors;
        self.impact.id_columns = ids;
    }

    pub(super) fn run_impact_search(&mut self, cx: &mut Context<Self>) {
        if self.closed
            || self.impact.operation.is_active()
            || self.restore_commit_operation.is_active()
        {
            return;
        }
        let request = match self.impact.draft.request(
            &self.table,
            self.model.base_version,
            self.model.target_version,
        ) {
            Ok(request) => request,
            Err(error) => {
                self.impact.validation = Some(error);
                cx.notify();
                return;
            }
        };
        let Some((generation, cancellation)) = self.impact.operation.begin() else {
            return;
        };
        self.impact.validation = None;
        self.impact.error = None;
        let backend = self.compare_backend.clone();
        let sent = request.clone();
        Self::spawn_backend(
            backend,
            generation,
            cancellation,
            move |backend, cancellation| async move {
                backend.search_versions(sent, cancellation).await
            },
            move |this, cx, generation, result| {
                this.apply_impact_search(generation, request, result, cx)
            },
            cx,
        );
        cx.notify();
    }

    fn apply_impact_search(
        &mut self,
        generation: u64,
        request: VersionSearchRequest,
        result: ManagementResult<VersionSearchRun>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(run) => {
                if !self.impact.operation.succeed(generation) {
                    return;
                }
                self.impact.last_request = Some(request);
                self.impact.last_run = Some(run);
                self.refresh_impact(cx);
            }
            Err(error) => {
                let kind = lance_error_kind(&error);
                if !self.impact.operation.fail(generation, kind) {
                    return;
                }
                self.impact.error = Some(error);
            }
        }
        cx.notify();
    }

    /// Rebuilds the rank-movement view and its overlap with the current record diff. Called
    /// after a search and whenever the comparison changes, so the correlation never pairs a
    /// search with a diff of other versions.
    pub(super) fn refresh_impact(&mut self, cx: &mut Context<Self>) {
        let (Some(request), Some(run)) = (&self.impact.last_request, &self.impact.last_run) else {
            return;
        };
        self.impact.impact = build_impact(request, run.clone(), self.comparison.as_ref());
        self.impact.movement_grid = self
            .impact
            .impact
            .as_ref()
            .and_then(|impact| movement_grid(&impact.diff, Some(&impact.correlation), cx));
    }

    /// Arms the after-restore verification for the receipt of a finished restore.
    pub(super) fn arm_restore_verification(&mut self, receipt: &CommitReceipt) {
        self.impact.verify_operation.invalidate();
        self.impact.verification_plan = RestoreVerificationPlan::from_receipt(receipt);
        self.impact.verification = None;
        self.impact.verification_grid = None;
        self.impact.verify_error = None;
    }

    pub(super) fn run_restore_verification(&mut self, cx: &mut Context<Self>) {
        if self.closed || self.impact.verify_operation.is_active() {
            return;
        }
        let Some(plan) = self.impact.verification_plan else {
            return;
        };
        let search = match &self.impact.last_request {
            Some(request) => request.clone(),
            None => match self.impact.draft.request(
                &self.table,
                Some(plan.restored_version),
                Some(plan.new_head),
            ) {
                Ok(request) => request,
                Err(error) => {
                    self.impact.validation = Some(error);
                    cx.notify();
                    return;
                }
            },
        };
        let request = plan.request(&search);
        let Some((generation, cancellation)) = self.impact.verify_operation.begin() else {
            return;
        };
        self.impact.verify_error = None;
        let backend = self.compare_backend.clone();
        Self::spawn_backend(
            backend,
            generation,
            cancellation,
            move |backend, cancellation| async move {
                backend.search_versions(request, cancellation).await
            },
            move |this, cx, generation, result| {
                this.apply_restore_verification(generation, plan, result, cx)
            },
            cx,
        );
        cx.notify();
    }

    fn apply_restore_verification(
        &mut self,
        generation: u64,
        plan: RestoreVerificationPlan,
        result: ManagementResult<VersionSearchRun>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(run) => {
                if !self.impact.verify_operation.succeed(generation)
                    || self.impact.verification_plan != Some(plan)
                {
                    return;
                }
                let verification = plan.verify(&run);
                self.impact.verification_grid = verification
                    .as_ref()
                    .and_then(|verification| movement_grid(&verification.before_after, None, cx));
                if verification.is_none() {
                    self.impact.verify_error = Some(ManagementError::detected(
                        DetectedClass::InvalidInput,
                        "lance.time_machine.error_verification_versions_missing",
                    ));
                }
                self.impact.verification = verification;
            }
            Err(error) => {
                let kind = lance_error_kind(&error);
                if !self.impact.verify_operation.fail(generation, kind) {
                    return;
                }
                self.impact.verify_error = Some(error);
            }
        }
        cx.notify();
    }
}
