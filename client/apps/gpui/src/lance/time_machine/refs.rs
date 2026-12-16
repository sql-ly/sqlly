//! Tags, branches, read-only checkouts and safe experiments: panel state and
//! the backend calls behind it.

use std::path::{Path, PathBuf};

use gpui::Task;
use sqlly_lance::history::DatasetRefs;
use sqlly_lance::{DisposableCopy, ExperimentTarget, RefSelector};

use super::super::op_host::LanceOpHost;
use super::refs_backend::CheckoutSummary;
use super::refs_model::{
    CheckoutRoute, RefKind, RefsGate, RefsModel, RefsNotice, copy_destination, copy_suggested_name,
    ref_write_gate,
};
use super::*;

/// Everything the references section owns inside the Time Machine view.
pub(super) struct RefsPanel {
    pub(super) model: RefsModel,
    pub(super) load_operation: OperationState,
    pub(super) write_operation: OperationState,
    pub(super) checkout_operation: OperationState,
    pub(super) copy_operation: OperationState,
    pub(super) load_error: Option<ManagementError>,
    pub(super) write_error: Option<ManagementError>,
    pub(super) checkout_error: Option<ManagementError>,
    pub(super) copy_error: Option<ManagementError>,
    pub(super) validation: Option<RefsGate>,
    pub(super) notice: Option<RefsNotice>,
    pub(super) copy_receipt: Option<DisposableCopy>,
    copy_prompt: Option<Task<()>>,
    pub(super) selected_version: Option<u64>,
    pub(super) version_select: Entity<SelectState<Vec<String>>>,
    pub(super) tag_name_input: Entity<InputState>,
    pub(super) branch_name_input: Entity<InputState>,
    pub(super) delete_input: Entity<InputState>,
    /// Tag the current head before restoring; on by default.
    pub(super) pre_restore_tag_enabled: bool,
    /// The tag the current restore rehearsal will create, and the one the
    /// last finished restore created.
    pub(super) rehearsal_tag: Option<String>,
    pub(super) restored_tag: Option<String>,
    /// The name field to clear after a finished change.
    reset_name_pending: Option<RefKind>,
    reset_delete_pending: bool,
    syncing_delete_input: bool,
}

impl RefsPanel {
    pub(super) fn new(
        window: &mut Window,
        cx: &mut Context<LanceTimeMachineView>,
    ) -> (Self, Vec<Subscription>) {
        let input = |key: &'static str, window: &mut Window, cx: &mut Context<_>| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(crate::localization::input_placeholder(window, cx, key))
            })
        };
        let version_select = cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let tag_name_input = input("lance.time_machine.refs.tag_name_placeholder", window, cx);
        let branch_name_input = input(
            "lance.time_machine.refs.branch_name_placeholder",
            window,
            cx,
        );
        let delete_input = input("lance.time_machine.refs.delete_placeholder", window, cx);
        let subscriptions = vec![
            cx.subscribe_in(
                &version_select,
                window,
                |this, select, event: &SelectEvent<Vec<String>>, _window, cx| {
                    if this.syncing_selects {
                        return;
                    }
                    let SelectEvent::Confirm(Some(_)) = event else {
                        return;
                    };
                    let Some(index) = select.read(cx).selected_index(cx).map(|index| index.row)
                    else {
                        return;
                    };
                    if let Some(version) = this.model.versions().get(index).copied() {
                        this.refs.selected_version = Some(version);
                        this.refs.validation = None;
                        cx.notify();
                    }
                },
            ),
            cx.subscribe_in(
                &delete_input,
                window,
                |this, input, event: &InputEvent, _window, cx| {
                    if this.refs.syncing_delete_input {
                        return;
                    }
                    if matches!(event, InputEvent::Change) {
                        let value = input.read(cx).value().to_string();
                        this.refs.model.set_delete_confirmation(value);
                        this.refs.validation = None;
                        cx.notify();
                    }
                },
            ),
        ];
        let panel = Self {
            model: RefsModel::default(),
            load_operation: OperationState::default(),
            write_operation: OperationState::default(),
            checkout_operation: OperationState::default(),
            copy_operation: OperationState::default(),
            load_error: None,
            write_error: None,
            checkout_error: None,
            copy_error: None,
            validation: None,
            notice: None,
            copy_receipt: None,
            copy_prompt: None,
            selected_version: None,
            version_select,
            tag_name_input,
            branch_name_input,
            delete_input,
            pre_restore_tag_enabled: true,
            rehearsal_tag: None,
            restored_tag: None,
            reset_name_pending: None,
            reset_delete_pending: false,
            syncing_delete_input: false,
        };
        (panel, subscriptions)
    }

    pub(super) fn operations_mut(&mut self) -> [&mut OperationState; 4] {
        [
            &mut self.load_operation,
            &mut self.write_operation,
            &mut self.checkout_operation,
            &mut self.copy_operation,
        ]
    }

    pub(super) fn shutdown(&mut self) {
        self.copy_prompt = None;
        op_host::close_all(&mut self.operations_mut());
    }

    pub(super) fn busy(&self) -> bool {
        self.write_operation.is_active() || self.copy_operation.is_active()
    }
}

impl LanceOpHost for LanceTimeMachineView {
    fn is_closed(&self) -> bool {
        self.closed
    }
}

impl LanceTimeMachineView {
    /// Ref changes check the connection, not the restore opt-in.
    fn write_gate(&self) -> Result<(), PreviewGate> {
        ref_write_gate(self.model.restore.permission())
    }

    fn input_value(input: &Entity<InputState>, cx: &App) -> String {
        input.read(cx).value().to_string()
    }

    /// Keeps the version picker in step with the loaded history and clears
    /// inputs after a finished change.
    pub(super) fn sync_refs_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(kind) = self.refs.reset_name_pending.take() {
            let input = match kind {
                RefKind::Tag => &self.refs.tag_name_input,
                RefKind::Branch => &self.refs.branch_name_input,
            };
            input.update(cx, |input, cx| input.set_value("", window, cx));
        }
        if std::mem::take(&mut self.refs.reset_delete_pending) {
            self.refs.syncing_delete_input = true;
            self.refs
                .delete_input
                .update(cx, |input, cx| input.set_value("", window, cx));
            self.refs.syncing_delete_input = false;
        }
        if !self.selects_dirty {
            return;
        }
        let versions = self.model.versions();
        if self
            .refs
            .selected_version
            .is_none_or(|selected| !versions.contains(&selected))
        {
            self.refs.selected_version = versions.last().copied();
        }
        let labels = versions.iter().map(u64::to_string).collect::<Vec<_>>();
        let index = self
            .refs
            .selected_version
            .and_then(|selected| versions.iter().position(|version| *version == selected))
            .map(IndexPath::new);
        self.syncing_selects = true;
        self.refs.version_select.update(cx, |select, cx| {
            select.set_items(labels, window, cx);
            select.set_selected_index(index, window, cx);
        });
        self.syncing_selects = false;
    }

    pub(super) fn load_refs(&mut self, cx: &mut Context<Self>) {
        self.refs.load_error = None;
        let table = self.table.clone();
        let backend = self.refs_backend.clone();
        self.spawn_operation(
            |this| &mut this.refs.load_operation,
            move |cancellation| async move { backend.list_refs(&table, cancellation).await },
            |this, generation, result: ManagementResult<DatasetRefs>, cx| {
                match result {
                    Ok(refs) => {
                        if this.refs.load_operation.succeed(generation) {
                            this.refs.model.set_refs(refs);
                        }
                    }
                    Err(error) => {
                        let refs = &mut this.refs;
                        if Self::fail(
                            &mut refs.load_error,
                            &mut refs.load_operation,
                            generation,
                            error,
                        ) {
                            refs.model.clear();
                        }
                    }
                }
                cx.notify();
            },
            cx,
        );
    }

    /// Runs one ref change; on success shows `notice` and reloads the refs.
    fn run_ref_write<T, Fut>(
        &mut self,
        run: impl FnOnce(SharedRefsBackend, String, CancellationToken) -> Fut + Send + 'static,
        notice: impl FnOnce(T) -> RefsNotice + 'static,
        cx: &mut Context<Self>,
    ) where
        T: Send + 'static,
        Fut: Future<Output = ManagementResult<T>> + Send + 'static,
    {
        if self.refs.write_operation.is_active() {
            return;
        }
        self.refs.validation = None;
        self.refs.write_error = None;
        self.refs.notice = None;
        let table = self.table.clone();
        let backend = self.refs_backend.clone();
        self.spawn_operation(
            |this| &mut this.refs.write_operation,
            move |cancellation| run(backend, table, cancellation),
            move |this, generation, result, cx| {
                match result {
                    Ok(value) => {
                        if this.refs.write_operation.succeed(generation) {
                            let notice = notice(value);
                            this.refs.reset_name_pending = notice.used_input();
                            this.refs.notice = Some(notice);
                            this.refs.model.cancel_delete();
                            this.refs.reset_delete_pending = true;
                            this.load_refs(cx);
                        }
                    }
                    Err(error) => {
                        let refs = &mut this.refs;
                        Self::fail(
                            &mut refs.write_error,
                            &mut refs.write_operation,
                            generation,
                            error,
                        );
                    }
                }
                cx.notify();
            },
            cx,
        );
    }

    fn reject(&mut self, gate: RefsGate, cx: &mut Context<Self>) {
        self.refs.validation = Some(gate);
        cx.notify();
    }

    pub(super) fn create_tag(&mut self, cx: &mut Context<Self>) {
        let name = Self::input_value(&self.refs.tag_name_input, cx);
        let (name, target) =
            match self
                .refs
                .model
                .new_tag(self.write_gate(), &name, self.refs.selected_version)
            {
                Ok(valid) => valid,
                Err(gate) => return self.reject(gate, cx),
            };
        self.run_ref_write(
            move |backend, table, cancellation| async move {
                backend
                    .create_tag(&table, &name, target, cancellation)
                    .await
            },
            |tag| RefsNotice::TagCreated {
                name: tag.name,
                version: tag.version,
            },
            cx,
        );
    }

    /// Branches from the selected version (`from_tag` is `None`) or a tag.
    pub(super) fn create_branch(&mut self, from_tag: Option<String>, cx: &mut Context<Self>) {
        let name = Self::input_value(&self.refs.branch_name_input, cx);
        let from = match from_tag {
            Some(tag) => Some(RefSelector::Tag(tag)),
            None => self.refs.selected_version.map(RefSelector::Version),
        };
        let (name, from) = match self.refs.model.new_branch(self.write_gate(), &name, from) {
            Ok(valid) => valid,
            Err(gate) => return self.reject(gate, cx),
        };
        match from {
            RefSelector::Version(version) => self.run_ref_write(
                move |backend, table, cancellation| async move {
                    backend
                        .create_experiment_branch(&table, &name, version, cancellation)
                        .await
                },
                |target| match target {
                    ExperimentTarget::Branch(branch) => RefsNotice::BranchCreated {
                        name: branch.name,
                        version: branch.parent_version,
                    },
                    ExperimentTarget::Copy(copy) => RefsNotice::BranchCreated {
                        name: copy.copy_table,
                        version: copy.source_version,
                    },
                },
                cx,
            ),
            from => self.run_ref_write(
                move |backend, table, cancellation| async move {
                    backend
                        .create_branch(&table, &name, from, cancellation)
                        .await
                },
                |branch| RefsNotice::BranchCreated {
                    name: branch.name,
                    version: branch.parent_version,
                },
                cx,
            ),
        }
    }

    pub(super) fn request_delete(&mut self, kind: RefKind, name: &str, cx: &mut Context<Self>) {
        let gate = self.write_gate();
        match self.refs.model.request_delete(gate, kind, name) {
            Ok(()) => {
                self.refs.validation = None;
                self.refs.reset_delete_pending = true;
                cx.notify();
            }
            Err(gate) => self.reject(gate, cx),
        }
    }

    pub(super) fn cancel_delete(&mut self, cx: &mut Context<Self>) {
        self.refs.model.cancel_delete();
        self.refs.reset_delete_pending = true;
        self.refs.validation = None;
        cx.notify();
    }

    pub(super) fn confirm_delete(&mut self, cx: &mut Context<Self>) {
        let pending = match self.refs.model.confirm_delete(self.write_gate()) {
            Ok(pending) => pending,
            Err(gate) => return self.reject(gate, cx),
        };
        let name = pending.name.clone();
        match (pending.kind, pending.expected_version) {
            (RefKind::Tag, Some(expected)) => self.run_ref_write(
                move |backend, table, cancellation| async move {
                    backend
                        .delete_tag(&table, &name, expected, cancellation)
                        .await
                },
                move |()| RefsNotice::TagDeleted(pending.name),
                cx,
            ),
            (RefKind::Tag, None) => self.reject(RefsGate::UnknownRef(RefKind::Tag), cx),
            (RefKind::Branch, _) => self.run_ref_write(
                move |backend, table, cancellation| async move {
                    backend.delete_branch(&table, &name, cancellation).await
                },
                move |()| RefsNotice::BranchDeleted(pending.name),
                cx,
            ),
        }
    }

    /// Opens `reference` read-only. Main-branch versions open as a pinned
    /// historical tab; branch versions are described in the panel.
    pub(super) fn checkout(&mut self, reference: RefSelector, cx: &mut Context<Self>) {
        self.refs.checkout_error = None;
        let table = self.table.clone();
        let backend = self.refs_backend.clone();
        let requested = reference.clone();
        self.spawn_operation(
            |this| &mut this.refs.checkout_operation,
            move |cancellation| async move { backend.checkout(&table, reference, cancellation).await },
            move |this, generation, result: ManagementResult<CheckoutSummary>, cx| {
                match result {
                    Ok(summary) => {
                        if this.refs.checkout_operation.succeed(generation) {
                            match CheckoutRoute::for_checkout(
                                &requested,
                                summary.branch.as_deref(),
                                summary.version,
                            ) {
                                CheckoutRoute::OpenTab(version) => {
                                    cx.emit(LanceTimeMachineEvent::OpenVersion(version));
                                }
                                CheckoutRoute::OpenCheckout(checkout) => {
                                    cx.emit(LanceTimeMachineEvent::OpenCheckout(checkout));
                                }
                            }
                        }
                    }
                    Err(error) => {
                        let refs = &mut this.refs;
                        Self::fail(
                            &mut refs.checkout_error,
                            &mut refs.checkout_operation,
                            generation,
                            error,
                        );
                    }
                }
                cx.notify();
            },
            cx,
        );
    }

    pub(super) fn checkout_selected_version(&mut self, cx: &mut Context<Self>) {
        match self.refs.selected_version {
            Some(version) => self.checkout(RefSelector::Version(version), cx),
            None => self.reject(RefsGate::VersionRequired, cx),
        }
    }

    /// Asks where to put a disposable copy of the selected version, then
    /// copies it. The source is only read.
    pub(super) fn choose_copy_destination(&mut self, cx: &mut Context<Self>) {
        if self.refs.copy_operation.is_active() {
            return;
        }
        if let Err(gate) = self.write_gate() {
            return self.reject(RefsGate::Permission(gate), cx);
        }
        let Some(version) = self.refs.selected_version else {
            return self.reject(RefsGate::VersionRequired, cx);
        };
        self.refs.validation = None;
        let suggested = copy_suggested_name(&self.table, version);
        let default_dir = op_host::default_export_directory();
        let prompt = cx.prompt_for_new_path(&default_dir, Some(suggested.as_str()));
        self.refs.copy_prompt = Some(op_host::await_path(cx, prompt, move |this, path, cx| {
            this.refs.copy_prompt = None;
            this.start_copy(version, &path, cx);
        }));
    }

    fn start_copy(&mut self, version: u64, chosen: &Path, cx: &mut Context<Self>) {
        let destination: PathBuf = match copy_destination(chosen) {
            Ok(destination) => destination,
            Err(gate) => return self.reject(gate, cx),
        };
        if let Err(gate) = self.write_gate() {
            return self.reject(RefsGate::Permission(gate), cx);
        }
        self.refs.copy_error = None;
        self.refs.copy_receipt = None;
        let table = self.table.clone();
        let backend = self.refs_backend.clone();
        self.spawn_operation(
            |this| &mut this.refs.copy_operation,
            move |cancellation| async move {
                backend
                    .create_disposable_copy(
                        &table,
                        RefSelector::Version(version),
                        destination,
                        cancellation,
                    )
                    .await
            },
            |this, generation, result: ManagementResult<DisposableCopy>, cx| {
                match result {
                    Ok(copy) => {
                        if this.refs.copy_operation.succeed(generation) {
                            this.refs.copy_receipt = Some(copy);
                        }
                    }
                    Err(error) => {
                        let refs = &mut this.refs;
                        Self::fail(
                            &mut refs.copy_error,
                            &mut refs.copy_operation,
                            generation,
                            error,
                        );
                    }
                }
                cx.notify();
            },
            cx,
        );
    }

    /// The pre-restore tag a new rehearsal will create, named for today.
    pub(super) fn pre_restore_tag(&self) -> Result<Option<String>, RefsGate> {
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        self.refs
            .model
            .pre_restore_tag(self.refs.pre_restore_tag_enabled, &today)
    }
}
