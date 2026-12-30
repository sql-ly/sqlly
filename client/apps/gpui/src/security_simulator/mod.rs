pub mod labels;
pub mod model;

use gpui::{
    AnyElement, ClipboardItem, Context, Div, Entity, EventEmitter, FocusHandle, Focusable, Hsla,
    IntoElement, KeyDownEvent, ParentElement, Render, StatefulInteractiveElement, Styled,
    Subscription, Window, div, prelude::*, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_component::{Disableable as _, Sizable as _};
use sqlly_core::{ConnectionProfile, DatabaseType, DisplayMessage};
use sqlly_datatable::{Selection, SqllyDataTable};
use sqlly_services::Services;
use sqlly_services::security_simulator::{
    BridgeProbePolicy, CancelToken, CapabilityStatus, Decision, DiffTransition, DiscoveryScope,
    Effect, EvidenceCompleteness, FindingSeverity, HypotheticalChange, NativeAction, NativeId,
    Outcome, PredicateEval, ProbeApproval, ProbeKind, ReportFormat, SessionContext, adapter_for,
    execute_authorized_probe, preserve_known_facts_on_partial_failure,
};

use crate::localization;
use crate::theme::Theme;
use crate::tool_dialog::{ToolDialogContext, ToolQuerySet, build_result_grid};

use labels::{
    badge_label, capability_label, capability_status_label, column_outcome_label,
    data_outcome_label, diff_transition_label, evidence_category_label, outcome_label,
    principal_kind_label, probe_error_message, severity_label, sim_text, verification_label,
};
pub use model::{
    DashboardCounts, MATRIX_WINDOW_LIMIT, MatrixPivot, SecuritySimulatorModel, SimBadgeKind,
    SimLoadState, SimSection, WhatIfMode, format_context_transition_line, format_evidence_line,
    format_grant_line, format_grant_path_line, format_mask_line, format_matrix_cell,
    format_policy_line, format_prerequisite_line, format_required_privilege_line,
};

/// Most changed decisions the What-If panel lists before summarizing the rest.
const DIFF_LINE_LIMIT: usize = 200;
/// Most saved snapshots the Open Saved Snapshot picker lists.
#[cfg(not(target_arch = "wasm32"))]
const SAVED_SNAPSHOT_LIMIT: usize = 10;

#[derive(Clone, Debug)]
pub enum SecuritySimulatorEvent {
    OpenSqlInNewTab(String),
}

impl EventEmitter<SecuritySimulatorEvent> for SecuritySimulatorView {}

pub struct SecuritySimulatorView {
    pub model: SecuritySimulatorModel,
    tool_ctx: Option<ToolDialogContext>,
    production_locked: bool,
    /// Cancels the running capture; fired on Cancel, Escape, a new capture,
    /// and when the view is dropped (tab closed).
    cancel_token: Option<CancelToken>,
    /// Bumped by every capture start and cancel; a finished capture whose
    /// generation is no longer current is discarded, never applied.
    capture_generation: u64,
    probe_in_flight: bool,
    probe_cancel: Option<CancelToken>,
    /// Same discard rule for background What-If computations.
    what_if_generation: u64,
    /// A snapshot save or key reset is running on a background thread.
    snapshot_io_in_flight: bool,
    /// The stored snapshot key is unreadable; offer an explicit reset.
    offer_key_reset: bool,
    /// Saved snapshots of this connection, newest first, while the picker is open.
    saved_snapshots: Option<Vec<sqlly_services::security_simulator::SignedSnapshotManifest>>,
    /// `localization::chrome_revision` the matrix grid was built with.
    matrix_language_revision: u64,

    identity_filter_input: Entity<InputState>,
    matrix_filter_input: Entity<InputState>,
    principal_input: Entity<InputState>,
    resource_input: Entity<InputState>,
    action_input: Entity<InputState>,
    column_input: Entity<InputState>,
    tenant_input: Entity<InputState>,
    compare_principal_b_input: Entity<InputState>,
    scenario_import_input: Entity<TextareaState>,
    query_sql_input: Entity<TextareaState>,
    search_path_input: Entity<InputState>,

    syncing_inputs: bool,
    pending_sync_inputs: bool,
    matrix_grid: Option<Entity<SqllyDataTable>>,
    matrix_dirty: bool,
    last_observed_matrix_sel: Option<(usize, usize)>,

    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for SecuritySimulatorView {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl SecuritySimulatorView {
    /// The connection this simulator reads. It stays the same for as long as the tab is open.
    pub fn profile(&self) -> Option<&ConnectionProfile> {
        self.tool_ctx.as_ref().map(|ctx| &ctx.profile)
    }

    pub fn new(
        tool_ctx: Option<ToolDialogContext>,
        production_locked: bool,
        initial_sql: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let db_type = tool_ctx
            .as_ref()
            .map(|c| c.profile.database_type)
            .unwrap_or(DatabaseType::Postgres);
        let mut model = SecuritySimulatorModel::new(db_type);
        if let Some(sql) = initial_sql.filter(|s| !s.trim().is_empty()) {
            model.query_sql = sql;
            model.section = SimSection::QueryInspector;
        }

        let identity_filter_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "security_simulator.identities.filter_placeholder",
            ))
        });
        let matrix_filter_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "security_simulator.matrix.filter_placeholder",
            ))
        });
        let principal_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "security_simulator.explain.principal_placeholder",
            ))
        });
        let resource_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "security_simulator.explain.resource_placeholder",
            ))
        });
        let action_input = cx.new(|cx| {
            let mut s =
                InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                    window,
                    cx,
                    "security_simulator.explain.action_placeholder",
                ));
            s.set_value(model.explain_action.clone(), window, cx);
            s
        });
        let column_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "security_simulator.explain.column_placeholder",
            ))
        });
        let tenant_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "security_simulator.explain.tenant_placeholder",
            ))
        });
        let compare_principal_b_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "security_simulator.what_if.compare_principal_b_placeholder",
            ))
        });
        let scenario_import_input = cx.new(|cx| {
            TextareaState::new(window, cx).rows(4).placeholder(
                crate::localization::input_placeholder(
                    window,
                    cx,
                    "security_simulator.policy_lab.scenario_input_placeholder",
                ),
            )
        });
        let initial_query_text = model.query_sql.clone();
        let query_sql_input = cx.new(|cx| {
            let mut s = TextareaState::new(window, cx).rows(5).placeholder(
                crate::localization::input_placeholder(
                    window,
                    cx,
                    "security_simulator.query_inspector.sql_placeholder",
                ),
            );
            if !initial_query_text.is_empty() {
                s.set_value(initial_query_text, window, cx);
            }
            s
        });
        let search_path_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "security_simulator.query_inspector.search_path_placeholder",
            ))
        });

        let mut subscriptions = Vec::new();
        subscriptions.push(cx.subscribe_in(
            &identity_filter_input,
            window,
            |this, state, ev: &InputEvent, _window, cx| {
                if !this.syncing_inputs && matches!(ev, InputEvent::Change) {
                    this.model.identity_filter = state.read(cx).value().to_string();
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &matrix_filter_input,
            window,
            |this, state, ev: &InputEvent, _window, cx| {
                if !this.syncing_inputs && matches!(ev, InputEvent::Change) {
                    this.model.matrix_filter = state.read(cx).value().to_string();
                    this.matrix_dirty = true;
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &principal_input,
            window,
            |this, state, ev: &InputEvent, _window, cx| {
                if this.syncing_inputs {
                    return;
                }
                match ev {
                    InputEvent::Change => {
                        this.model.explain_principal = state.read(cx).value().to_string();
                        this.matrix_dirty = true;
                        cx.notify();
                    }
                    InputEvent::PressEnter { .. } => {
                        this.model.evaluate_current_explain();
                        cx.notify();
                    }
                    _ => {}
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &resource_input,
            window,
            |this, state, ev: &InputEvent, _window, cx| {
                if this.syncing_inputs {
                    return;
                }
                match ev {
                    InputEvent::Change => {
                        this.model.explain_resource = state.read(cx).value().to_string();
                        this.matrix_dirty = true;
                        cx.notify();
                    }
                    InputEvent::PressEnter { .. } => {
                        this.model.evaluate_current_explain();
                        cx.notify();
                    }
                    _ => {}
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &action_input,
            window,
            |this, state, ev: &InputEvent, _window, cx| {
                if this.syncing_inputs {
                    return;
                }
                match ev {
                    InputEvent::Change => {
                        this.model.explain_action = state.read(cx).value().to_string();
                        cx.notify();
                    }
                    InputEvent::PressEnter { .. } => {
                        this.model.evaluate_current_explain();
                        cx.notify();
                    }
                    _ => {}
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &column_input,
            window,
            |this, state, ev: &InputEvent, _window, cx| {
                if !this.syncing_inputs && matches!(ev, InputEvent::Change) {
                    this.model.explain_column = state.read(cx).value().to_string();
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &tenant_input,
            window,
            |this, state, ev: &InputEvent, _window, cx| {
                if !this.syncing_inputs && matches!(ev, InputEvent::Change) {
                    this.model.explain_tenant = state.read(cx).value().to_string();
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &compare_principal_b_input,
            window,
            |this, state, ev: &InputEvent, _window, cx| {
                if !this.syncing_inputs && matches!(ev, InputEvent::Change) {
                    this.model.compare_principal_b = state.read(cx).value().to_string();
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &scenario_import_input,
            window,
            |this, state, ev: &InputEvent, _window, cx| {
                if !this.syncing_inputs && matches!(ev, InputEvent::Change) {
                    this.model.scenario_import_text = state.read(cx).value().to_string();
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &query_sql_input,
            window,
            |this, state, ev: &InputEvent, _window, cx| {
                if !this.syncing_inputs && matches!(ev, InputEvent::Change) {
                    this.model.query_sql = state.read(cx).value().to_string();
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &search_path_input,
            window,
            |this, state, ev: &InputEvent, _window, cx| {
                if !this.syncing_inputs && matches!(ev, InputEvent::Change) {
                    this.model.search_path_text = state.read(cx).value().to_string();
                    cx.notify();
                }
            },
        ));

        let mut view = Self {
            model,
            tool_ctx,
            production_locked,
            cancel_token: None,
            capture_generation: 0,
            probe_in_flight: false,
            probe_cancel: None,
            what_if_generation: 0,
            snapshot_io_in_flight: false,
            offer_key_reset: false,
            saved_snapshots: None,
            matrix_language_revision: localization::chrome_revision(),
            identity_filter_input,
            matrix_filter_input,
            principal_input,
            resource_input,
            action_input,
            column_input,
            tenant_input,
            compare_principal_b_input,
            scenario_import_input,
            query_sql_input,
            search_path_input,
            syncing_inputs: false,
            pending_sync_inputs: false,
            matrix_grid: None,
            matrix_dirty: false,
            last_observed_matrix_sel: None,
            focus_handle: cx.focus_handle(),
            _subscriptions: subscriptions,
        };

        if view.tool_ctx.is_some() {
            view.capture_snapshot(cx);
        }
        view
    }

    pub fn open_query_in_inspector(
        &mut self,
        sql: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.model.query_sql = sql.clone();
        self.model.section = SimSection::QueryInspector;
        self.syncing_inputs = true;
        self.query_sql_input
            .update(cx, |s, cx| s.set_value(sql, window, cx));
        self.syncing_inputs = false;
        if self.model.snapshot.is_some() {
            self.model.run_query_inspection();
        }
        cx.notify();
    }

    pub fn capture_snapshot(&mut self, cx: &mut Context<Self>) {
        let Some(ctx_data) = self.tool_ctx.clone() else {
            // Never stand in synthetic data for a capture: the empty state
            // offers the demo fixture as its own, labelled action.
            self.model.status_feedback = Some(localization::deferred_text(
                "security_simulator.feedback.capture_requires_connection",
            ));
            cx.notify();
            return;
        };
        if let Some(prev_cancel) = self.cancel_token.take() {
            prev_cancel.cancel();
        }
        self.capture_generation += 1;
        let generation = self.capture_generation;
        let cancel = CancelToken::new();
        self.cancel_token = Some(cancel.clone());
        self.model.load_state = SimLoadState::Loading;
        self.model.status_feedback = None;
        // Partial-failure carry-over only makes sense between real captures.
        let previous_snapshot = self.model.snapshot.clone().filter(|_| !self.model.is_demo);
        cx.notify();

        let profile = ctx_data.profile;
        let services = ctx_data.services;
        // Run discovery synchronously to completion on the GPUI background thread
        // via `tokio_handle().block_on` so wakeups stay on GPUI's scheduler.
        let task = cx.background_spawn(discover_on_background(services, profile, cancel));
        cx.spawn(async move |this, cx| {
            let outcome = task.await;
            this.update(cx, |this, cx| {
                this.finish_capture(generation, previous_snapshot, outcome, cx);
            })
            .ok();
        })
        .detach();
    }

    fn finish_capture(
        &mut self,
        generation: u64,
        previous_snapshot: Option<sqlly_services::security_simulator::SecuritySnapshot>,
        outcome: Result<sqlly_services::security_simulator::SecuritySnapshot, DisplayMessage>,
        cx: &mut Context<Self>,
    ) {
        if self.capture_generation != generation {
            // Cancelled or superseded: whatever discovery read before it
            // stopped is incomplete and must not replace the view.
            return;
        }
        self.cancel_token = None;
        match outcome {
            Ok(discovered) => {
                let merged = if let Some(prev) = &previous_snapshot {
                    preserve_known_facts_on_partial_failure(prev, discovered)
                } else {
                    discovered
                };
                self.model.apply_snapshot(merged);
                self.after_snapshot_replaced(cx);
            }
            Err(message) => {
                if self.model.snapshot.is_some() {
                    self.model.load_state = SimLoadState::Ready;
                    self.model.status_feedback = Some(message);
                } else {
                    self.model.load_state = SimLoadState::Error(message);
                }
            }
        }
        cx.notify();
    }

    pub fn cancel_capture(&mut self, cx: &mut Context<Self>) {
        let Some(token) = self.cancel_token.take() else {
            return;
        };
        token.cancel();
        self.capture_generation += 1;
        self.model.load_state = if self.model.snapshot.is_some() {
            SimLoadState::Ready
        } else {
            SimLoadState::Empty
        };
        self.model.status_feedback = Some(localization::deferred_text(
            "security_simulator.feedback.capture_cancelled",
        ));
        cx.notify();
    }

    /// Stops every background operation that talks to the database. Called
    /// when the tab closes and from `Drop`; results arriving later are
    /// discarded by the generation checks.
    pub fn cancel_background_work(&mut self) {
        if let Some(token) = self.cancel_token.take() {
            token.cancel();
        }
        if let Some(token) = self.probe_cancel.take() {
            token.cancel();
        }
        self.capture_generation += 1;
        self.what_if_generation += 1;
    }

    pub fn load_demo(&mut self, cx: &mut Context<Self>) {
        if self.cancel_token.is_some() {
            return;
        }
        self.model.load_demo_fixture();
        self.model.status_feedback = None;
        self.after_snapshot_replaced(cx);
        cx.notify();
    }

    /// Re-derives everything computed from the previous snapshot.
    fn after_snapshot_replaced(&mut self, cx: &mut Context<Self>) {
        if !self.model.query_sql.trim().is_empty() {
            self.model.run_query_inspection();
        }
        self.pending_sync_inputs = true;
        self.matrix_dirty = true;
        self.schedule_what_if(cx);
    }

    /// Runs the What-If / Compare computation off the UI thread. It walks
    /// every principal x resource x action, which can take seconds on a
    /// large estate.
    fn schedule_what_if(&mut self, cx: &mut Context<Self>) {
        self.what_if_generation += 1;
        let generation = self.what_if_generation;
        let Some(job) = self.model.what_if_job() else {
            self.model.what_if_computing = false;
            cx.notify();
            return;
        };
        self.model.what_if_computing = true;
        cx.notify();
        let task = cx.background_spawn(async move { job.run() });
        cx.spawn(async move |this, cx| {
            let report = task.await;
            this.update(cx, |this, cx| {
                if this.what_if_generation != generation {
                    return;
                }
                this.model.comparison_report = Some(report);
                this.model.what_if_computing = false;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn stage_and_schedule(&mut self, change: HypotheticalChange, cx: &mut Context<Self>) {
        self.model.stage_change(change);
        self.schedule_what_if(cx);
    }

    fn save_encrypted_snapshot(&mut self, cx: &mut Context<Self>) {
        if self.snapshot_io_in_flight || self.model.is_demo {
            return;
        }
        let Some(snap) = self.model.snapshot.clone() else {
            return;
        };
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.snapshot_io_in_flight = true;
            self.model.status_feedback = None;
            cx.notify();
            // Keyring access, serialization, encryption and disk writes all
            // block; keep them off the UI thread.
            let task = cx.background_spawn(async move { save_snapshot_blocking(&snap) });
            cx.spawn(async move |this, cx| {
                let outcome = task.await;
                this.update(cx, |this, cx| {
                    this.snapshot_io_in_flight = false;
                    this.offer_key_reset = outcome.key_corrupted;
                    this.model.status_feedback = Some(outcome.message);
                    cx.notify();
                })
                .ok();
            })
            .detach();
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = snap;
            self.model.status_feedback = Some(localization::deferred_text(
                "security_simulator.feedback.desktop_required",
            ));
            cx.notify();
        }
    }

    /// Lists the snapshots saved for this connection (newest first) and opens
    /// the picker; a second click closes it.
    fn toggle_saved_snapshots(&mut self, cx: &mut Context<Self>) {
        if self.saved_snapshots.take().is_some() {
            cx.notify();
            return;
        }
        if self.snapshot_io_in_flight {
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let connection_id = self.tool_ctx.as_ref().map(|c| c.profile.id.0.to_string());
            self.snapshot_io_in_flight = true;
            self.model.status_feedback = None;
            cx.notify();
            let task = cx.background_spawn(async move {
                let store =
                    sqlly_services::security_simulator::EncryptedSnapshotStore::default_user_store(
                    )
                    .ok_or_else(|| {
                        localization::deferred_text(
                            "security_simulator.feedback.local_dir_unavailable",
                        )
                    })?;
                let manifests = store
                    .list_manifests()
                    .map_err(|e| labels::store_error_message(&e))?;
                Ok::<_, DisplayMessage>(
                    manifests
                        .into_iter()
                        .filter(|m| {
                            connection_id
                                .as_ref()
                                .is_none_or(|id| &m.connection_id == id)
                        })
                        .collect::<Vec<_>>(),
                )
            });
            cx.spawn(async move |this, cx| {
                let outcome = task.await;
                this.update(cx, |this, cx| {
                    this.snapshot_io_in_flight = false;
                    match outcome {
                        Ok(list) if list.is_empty() => {
                            this.model.status_feedback = Some(localization::deferred_text(
                                "security_simulator.feedback.no_saved_snapshots",
                            ));
                        }
                        Ok(list) => this.saved_snapshots = Some(list),
                        Err(message) => this.model.status_feedback = Some(message),
                    }
                    cx.notify();
                })
                .ok();
            })
            .detach();
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.model.status_feedback = Some(localization::deferred_text(
                "security_simulator.feedback.desktop_required",
            ));
            cx.notify();
        }
    }

    /// Opens a saved snapshot in place of the current one, checking its
    /// signed manifest on the way.
    #[cfg(not(target_arch = "wasm32"))]
    fn open_saved_snapshot(&mut self, snapshot_id: String, cx: &mut Context<Self>) {
        if self.snapshot_io_in_flight || self.cancel_token.is_some() {
            return;
        }
        self.snapshot_io_in_flight = true;
        cx.notify();
        let task = cx.background_spawn(async move {
            let store =
                sqlly_services::security_simulator::EncryptedSnapshotStore::default_user_store()
                    .ok_or_else(|| {
                        localization::deferred_text(
                            "security_simulator.feedback.local_dir_unavailable",
                        )
                    })?;
            store
                .load_verified(&snapshot_id)
                .map_err(|e| labels::store_error_message(&e))
        });
        cx.spawn(async move |this, cx| {
            let outcome = task.await;
            this.update(cx, |this, cx| {
                this.snapshot_io_in_flight = false;
                match outcome {
                    Ok((snapshot, verified)) => {
                        let captured = snapshot.captured_at_utc.clone();
                        this.saved_snapshots = None;
                        // A newer capture would merge over this one's facts.
                        this.capture_generation += 1;
                        this.model.apply_snapshot(snapshot);
                        this.after_snapshot_replaced(cx);
                        this.model.status_feedback = Some(localization::deferred(
                            if verified {
                                "security_simulator.feedback.saved_snapshot_opened"
                            } else {
                                "security_simulator.feedback.saved_snapshot_unverified"
                            },
                            &[("timestamp", captured)],
                        ));
                    }
                    Err(message) => this.model.status_feedback = Some(message),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Replaces an unreadable snapshot key after the user asked for it.
    /// Snapshots sealed with the old key stay on disk but no longer open.
    #[cfg(not(target_arch = "wasm32"))]
    fn reset_snapshot_key(&mut self, cx: &mut Context<Self>) {
        if self.snapshot_io_in_flight {
            return;
        }
        self.snapshot_io_in_flight = true;
        cx.notify();
        let task = cx.background_spawn(async move {
            let Some(store) =
                sqlly_services::security_simulator::EncryptedSnapshotStore::default_user_store()
            else {
                return Err(localization::deferred_text(
                    "security_simulator.store_errors.no_data_directory",
                ));
            };
            store
                .reset_key()
                .map(|()| {
                    localization::deferred_text("security_simulator.feedback.snapshot_key_reset")
                })
                .map_err(|e| labels::store_error_message(&e))
        });
        cx.spawn(async move |this, cx| {
            let outcome = task.await;
            this.update(cx, |this, cx| {
                this.snapshot_io_in_flight = false;
                match outcome {
                    Ok(message) => {
                        this.offer_key_reset = false;
                        this.model.status_feedback = Some(message);
                    }
                    Err(message) => this.model.status_feedback = Some(message),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn copy_report(&mut self, format: ReportFormat, cx: &mut Context<Self>) {
        if let Some(report) = self.model.build_report(format) {
            cx.write_to_clipboard(ClipboardItem::new_string(report.body));
            let fmt_name = match format {
                ReportFormat::Markdown => "Markdown",
                ReportFormat::Json => "JSON",
                ReportFormat::Csv => "CSV",
            }
            .to_string();
            let count_str = report.redacted_items_count.to_string();
            self.model.status_feedback = Some(if self.model.is_demo {
                localization::deferred(
                    "security_simulator.feedback.demo_report_copied",
                    &[("format", &fmt_name), ("count", &count_str)],
                )
            } else {
                localization::deferred(
                    "security_simulator.feedback.report_copied",
                    &[("format", &fmt_name), ("count", &count_str)],
                )
            });
            cx.notify();
        }
    }

    fn run_live_probe(&mut self, kind: ProbeKind, cx: &mut Context<Self>) {
        if self.probe_in_flight {
            return;
        }
        let Some(ctx_data) = self.tool_ctx.clone() else {
            self.model.status_feedback = Some(localization::deferred_text(
                "security_simulator.feedback.probe_requires_connection",
            ));
            cx.notify();
            return;
        };
        if self.model.is_demo {
            // A probe checks the live server; a demo identity is not on it.
            self.model.status_feedback = Some(localization::deferred_text(
                "security_simulator.feedback.probe_demo_blocked",
            ));
            cx.notify();
            return;
        }
        let Some(snapshot) = self.model.snapshot.clone() else {
            return;
        };
        let request = self.model.build_explain_request();
        let probed = (
            request.principal.clone(),
            request.resource.clone(),
            request.action.clone(),
        );
        let approval = ProbeApproval {
            approved_by_user: self.model.approve_probe,
            allow_impersonation: self.model.approve_impersonation,
            isolated_sandbox_confirmed_for_writes: false,
            is_production_connection: self.production_locked,
        };
        let bridge_policy = matches!(
            ctx_data.profile.route,
            sqlly_core::connection::ConnectionRoute::ViaRelay { .. }
        )
        .then(BridgeProbePolicy::default);
        if let Some(previous) = self.probe_cancel.take() {
            previous.cancel();
        }
        let cancel = CancelToken::new();
        self.probe_cancel = Some(cancel.clone());
        self.probe_in_flight = true;
        self.model.status_feedback = None;
        cx.notify();

        let task = cx.background_spawn(probe_on_background(
            ctx_data.services,
            ctx_data.profile,
            snapshot,
            request,
            kind,
            approval,
            bridge_policy,
            cancel,
        ));
        cx.spawn(async move |this, cx| {
            let outcome = task.await;
            this.update(cx, |this, cx| {
                this.probe_in_flight = false;
                this.probe_cancel = None;
                match outcome {
                    Ok(Ok(res)) => {
                        // Upgrade the verification level only when the
                        // decision on screen is the one that was probed.
                        if let Some(dec) = &mut this.model.current_decision
                            && (&dec.principal, &dec.resource, &dec.action)
                                == (&probed.0, &probed.1, &probed.2)
                        {
                            dec.verification = res.verification_level;
                        }
                        this.model.status_feedback = Some(localization::deferred(
                            "security_simulator.feedback.probe_completed",
                            &[("detail", sim_text(&res.explanation).as_str())],
                        ));
                        this.model.latest_probe_result = Some(res);
                    }
                    Ok(Err(err)) => {
                        this.model.status_feedback = Some(probe_error_message(&err));
                    }
                    Err(message) => {
                        this.model.status_feedback = Some(message);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn sync_inputs_from_model(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.syncing_inputs = true;
        let p = self.model.explain_principal.clone();
        let r = self.model.explain_resource.clone();
        let a = self.model.explain_action.clone();
        self.principal_input
            .update(cx, |s, cx| s.set_value(p, window, cx));
        self.resource_input
            .update(cx, |s, cx| s.set_value(r, window, cx));
        self.action_input
            .update(cx, |s, cx| s.set_value(a, window, cx));
        self.syncing_inputs = false;
    }

    fn rebuild_matrix_grid_if_needed(&mut self, cx: &mut Context<Self>) {
        if !self.matrix_dirty && self.matrix_grid.is_some() {
            return;
        }
        self.matrix_dirty = false;
        self.matrix_language_revision = localization::chrome_revision();
        self.last_observed_matrix_sel = None;
        let Some((columns, rows)) = self.model.refresh_matrix_window() else {
            self.matrix_grid = None;
            return;
        };
        if rows.is_empty() {
            self.matrix_grid = None;
            return;
        }
        let set = ToolQuerySet { columns, rows };
        self.matrix_grid = build_result_grid(&set, cx);
    }

    fn sync_matrix_selection(&mut self, cx: &gpui::App) {
        let Some(grid) = &self.matrix_grid else {
            return;
        };
        let state = grid.read(cx).state.read(cx);
        let picked = match &state.selection {
            Selection::Cell(display_row, col_idx) => state
                .resident_row_for_display(*display_row)
                .map(|src| (src, *col_idx)),
            Selection::Row(display_row) => state
                .resident_row_for_display(*display_row)
                .map(|src| (src, 1)),
            Selection::CellRange(r1, c1, _, _) => {
                state.resident_row_for_display(*r1).map(|src| (src, *c1))
            }
            _ => None,
        };
        if let Some((src_row, col_idx)) = picked
            && self.last_observed_matrix_sel != Some((src_row, col_idx))
        {
            self.last_observed_matrix_sel = Some((src_row, col_idx));
            self.model.select_matrix_cell(src_row, col_idx);
        }
    }

    fn on_key_down(&mut self, ev: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let key = ev.keystroke.key.as_str();
        let mods = &ev.keystroke.modifiers;
        if key == "escape" && self.cancel_token.is_some() {
            self.cancel_capture(cx);
            return;
        }
        if key == "escape"
            && let Some(token) = self.probe_cancel.take()
        {
            token.cancel();
            return;
        }
        if mods.alt {
            let picked = match key {
                "1" => Some(SimSection::Dashboard),
                "2" => Some(SimSection::Identities),
                "3" => Some(SimSection::Matrix),
                "4" => Some(SimSection::Explain),
                "5" => Some(SimSection::WhatIf),
                "6" => Some(SimSection::PolicyLab),
                "7" => Some(SimSection::QueryInspector),
                "]" => Some(self.model.section.next()),
                "[" => Some(self.model.section.prev()),
                _ => None,
            };
            if let Some(sec) = picked {
                self.select_section(sec, cx);
            }
        }
    }

    fn select_section(&mut self, section: SimSection, cx: &mut Context<Self>) {
        if self.model.section != section && section == SimSection::Matrix {
            self.matrix_dirty = true;
        }
        self.model.section = section;
        cx.notify();
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> Div {
        let is_loading = matches!(self.model.load_state, SimLoadState::Loading);
        let has_snapshot = self.model.snapshot.is_some();
        let has_connection = self.tool_ctx.is_some();

        let mut bar = div()
            .flex()
            .flex_col()
            .flex_none()
            .border_b_1()
            .border_color(Theme::border())
            .bg(Theme::panel_bg());

        let actions_row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(Theme::scaled(6.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)))
            .child(
                Button::new("sim-btn-capture")
                    .small()
                    .primary()
                    .disabled(is_loading || !has_connection)
                    .label(crate::localization::text(
                        "security_simulator.toolbar.capture_snapshot",
                    ))
                    .when(!has_connection, |b| {
                        b.tooltip(crate::localization::text(
                            "security_simulator.toolbar.capture_requires_connection_tooltip",
                        ))
                    })
                    .on_click(cx.listener(|this, _, _, cx| this.capture_snapshot(cx))),
            )
            .when(is_loading, |d| {
                d.child(
                    Button::new("sim-btn-cancel-capture")
                        .small()
                        .outline()
                        .label(crate::localization::text(
                            "security_simulator.toolbar.cancel_capture",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.cancel_capture(cx))),
                )
            })
            .child(
                Button::new("sim-btn-load-demo")
                    .small()
                    .outline()
                    .disabled(is_loading)
                    .label(crate::localization::text(
                        "security_simulator.toolbar.load_demo_fixture",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| this.load_demo(cx))),
            )
            .child(
                Button::new("sim-btn-save-snap")
                    .small()
                    .outline()
                    .disabled(!has_snapshot || self.model.is_demo || self.snapshot_io_in_flight)
                    .label(if self.snapshot_io_in_flight {
                        crate::localization::text("security_simulator.toolbar.saving_snapshot")
                    } else {
                        crate::localization::text("security_simulator.toolbar.save_snapshot")
                    })
                    .when(self.model.is_demo, |b| {
                        b.tooltip(crate::localization::text(
                            "security_simulator.toolbar.save_disabled_for_demo_tooltip",
                        ))
                    })
                    .on_click(cx.listener(|this, _, _, cx| this.save_encrypted_snapshot(cx))),
            )
            .child(
                Button::new("sim-btn-open-saved")
                    .small()
                    .outline()
                    .disabled(is_loading || self.snapshot_io_in_flight)
                    .label(crate::localization::text(
                        "security_simulator.toolbar.open_saved_snapshot",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_saved_snapshots(cx))),
            )
            .when(self.offer_key_reset, |d| {
                #[cfg(not(target_arch = "wasm32"))]
                let d = d.child(
                    Button::new("sim-btn-reset-key")
                        .small()
                        .danger()
                        .disabled(self.snapshot_io_in_flight)
                        .label(crate::localization::text(
                            "security_simulator.toolbar.reset_snapshot_key",
                        ))
                        .tooltip(crate::localization::text(
                            "security_simulator.toolbar.reset_snapshot_key_tooltip",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.reset_snapshot_key(cx))),
                );
                d
            })
            .child(div().flex_1())
            .child(
                Button::new("sim-btn-export-md")
                    .small()
                    .outline()
                    .disabled(!has_snapshot)
                    .label(crate::localization::text(
                        "security_simulator.toolbar.export_markdown",
                    ))
                    .on_click(
                        cx.listener(|this, _, _, cx| this.copy_report(ReportFormat::Markdown, cx)),
                    ),
            )
            .child(
                Button::new("sim-btn-export-json")
                    .small()
                    .outline()
                    .disabled(!has_snapshot)
                    .label(crate::localization::text(
                        "security_simulator.toolbar.export_json",
                    ))
                    .on_click(
                        cx.listener(|this, _, _, cx| this.copy_report(ReportFormat::Json, cx)),
                    ),
            )
            .child(
                Button::new("sim-btn-export-csv")
                    .small()
                    .outline()
                    .disabled(!has_snapshot)
                    .label(crate::localization::text(
                        "security_simulator.toolbar.export_csv",
                    ))
                    .on_click(
                        cx.listener(|this, _, _, cx| this.copy_report(ReportFormat::Csv, cx)),
                    ),
            );
        bar = bar.child(actions_row);

        #[cfg(not(target_arch = "wasm32"))]
        if let Some(saved) = &self.saved_snapshots {
            let mut picker = div()
                .flex()
                .flex_col()
                .gap(px(Theme::scaled(4.0)))
                .px(px(Theme::scaled(12.0)))
                .py(px(Theme::scaled(8.0)))
                .border_t_1()
                .border_color(Theme::border())
                .bg(Theme::bg())
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(sim_block_title(crate::localization::text(
                            "security_simulator.toolbar.saved_snapshots_header",
                        )))
                        .child(
                            Button::new("sim-btn-close-saved")
                                .small()
                                .ghost()
                                .label(crate::localization::text(
                                    "security_simulator.toolbar.close_saved_snapshots",
                                ))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.saved_snapshots = None;
                                    cx.notify();
                                })),
                        ),
                );
            for (idx, m) in saved.iter().take(SAVED_SNAPSHOT_LIMIT).enumerate() {
                let id = m.snapshot_id.clone();
                picker = picker.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(Theme::scaled(10.0)))
                        .child(
                            Button::new(("sim-btn-open-saved-row", idx))
                                .small()
                                .outline()
                                .disabled(self.snapshot_io_in_flight)
                                .label(crate::localization::text(
                                    "security_simulator.toolbar.open_saved_snapshot_row",
                                ))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.open_saved_snapshot(id.clone(), cx)
                                })),
                        )
                        .child(sim_mono_line(
                            crate::localization::format(
                                "security_simulator.toolbar.saved_snapshot_row",
                                &[
                                    ("timestamp", m.captured_at_utc.as_str()),
                                    ("version", m.engine_version.as_str()),
                                ],
                            ),
                            Theme::text(),
                        )),
                );
            }
            bar = bar.child(picker);
        }

        if let Some(snap) = &self.model.snapshot {
            let scope_text = snap.scope.display_path();
            let version_text = if snap.engine_version.raw.trim().is_empty() {
                snap.database_type.display_name().to_string()
            } else {
                snap.engine_version.raw.clone()
            };
            let meta_row = div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(Theme::scaled(10.0)))
                .px(px(Theme::scaled(12.0)))
                .py(px(Theme::scaled(5.0)))
                .border_t_1()
                .border_color(Theme::border())
                .text_size(px(Theme::font_size() * 0.9))
                .text_color(Theme::text_dim())
                .child(crate::localization::format(
                    "security_simulator.toolbar.scope_badge",
                    &[
                        ("scope", &scope_text),
                        ("collector", &snap.collector_identity),
                    ],
                ))
                .child(crate::localization::format(
                    "security_simulator.toolbar.captured_at",
                    &[
                        ("timestamp", &snap.captured_at_utc),
                        ("version", &version_text),
                    ],
                ));
            bar = bar.child(meta_row);

            if self.model.is_demo {
                bar = bar.child(sim_banner_strip(
                    SimBadgeKind::Demo,
                    crate::localization::text("security_simulator.toolbar.demo_banner"),
                    Theme::warning(),
                ));
            }
            if snap.has_incomplete_discovery() {
                bar = bar.child(sim_banner_strip(
                    SimBadgeKind::Partial,
                    crate::localization::text("security_simulator.toolbar.incomplete_banner"),
                    Theme::warning(),
                ));
            }
            if self.model.is_stale {
                bar = bar.child(sim_banner_strip(
                    SimBadgeKind::Stale,
                    crate::localization::text("security_simulator.toolbar.stale_banner"),
                    Theme::warning(),
                ));
            }
        }

        if let Some(msg) = &self.model.status_feedback {
            let resolved = localization::message(msg);
            bar = bar.child(sim_banner_strip(
                SimBadgeKind::Info,
                crate::localization::format(
                    "security_simulator.toolbar.status_feedback",
                    &[("message", resolved.as_str())],
                ),
                Theme::info(),
            ));
        }

        bar
    }

    fn render_nav_rail(&self, cx: &mut Context<Self>) -> Div {
        let mut rail = div()
            .w(px(Theme::scaled(192.0)))
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(2.0)))
            .p(px(Theme::scaled(8.0)))
            .border_r_1()
            .border_color(Theme::border())
            .bg(Theme::panel_bg());

        for (idx, sec) in SimSection::ALL.into_iter().enumerate() {
            let active = self.model.section == sec;
            let nav_label = crate::localization::text(sec.label_key());
            rail = rail.child(
                div()
                    .id(("sim-nav-item", idx))
                    .flex()
                    .flex_row()
                    .items_center()
                    .h(px(Theme::row_height() + Theme::scaled(4.0)))
                    .px(px(Theme::scaled(10.0)))
                    .rounded(px(Theme::scaled(4.0)))
                    .border_1()
                    .border_color(if active {
                        Theme::accent()
                    } else {
                        gpui::transparent_black()
                    })
                    .bg(if active {
                        Theme::row_hover()
                    } else {
                        gpui::transparent_black()
                    })
                    .text_color(if active {
                        Theme::text()
                    } else {
                        Theme::text_dim()
                    })
                    .cursor_pointer()
                    .hover(|s| s.bg(Theme::row_hover()))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        // Keep focus inside the workbench so Alt+1..7 and
                        // Escape keep working after a mouse click.
                        window.focus(&this.focus_handle, cx);
                        this.select_section(sec, cx);
                    }))
                    .child(nav_label),
            );
        }
        rail
    }

    fn render_empty_state(&self, cx: &mut Context<Self>) -> Div {
        let connected = self.tool_ctx.is_some();
        let (title, body) = if connected {
            (
                crate::localization::text("security_simulator.states.empty_title"),
                crate::localization::text("security_simulator.states.empty_body"),
            )
        } else {
            (
                crate::localization::text("security_simulator.states.no_connection_title"),
                crate::localization::text("security_simulator.states.no_connection_body"),
            )
        };
        let actions = div()
            .flex()
            .flex_row()
            .gap(px(Theme::scaled(8.0)))
            .when(connected, |d| {
                d.child(
                    Button::new("sim-empty-capture")
                        .small()
                        .primary()
                        .label(crate::localization::text(
                            "security_simulator.states.capture_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.capture_snapshot(cx))),
                )
            })
            .child(
                Button::new("sim-empty-demo")
                    .small()
                    .outline()
                    .label(crate::localization::text(
                        "security_simulator.states.explore_demo_button",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| this.load_demo(cx))),
            );
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(Theme::scaled(10.0)))
            .p(px(Theme::scaled(24.0)))
            .child(
                div()
                    .text_size(px(Theme::font_size() * 1.15))
                    .text_color(Theme::text())
                    .child(title),
            )
            .child(
                div()
                    .max_w(px(Theme::scaled(520.0)))
                    .whitespace_normal()
                    .text_color(Theme::text_dim())
                    .child(body),
            )
            .child(actions)
    }

    fn render_loading_state(&self) -> Div {
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(Theme::scaled(8.0)))
            .p(px(Theme::scaled(24.0)))
            .child(
                div()
                    .text_size(px(Theme::font_size() * 1.1))
                    .text_color(Theme::text())
                    .child(crate::localization::text(
                        "security_simulator.states.loading_title",
                    )),
            )
            .child(
                div()
                    .max_w(px(Theme::scaled(520.0)))
                    .whitespace_normal()
                    .text_color(Theme::text_dim())
                    .child(crate::localization::text(
                        "security_simulator.states.loading_body",
                    )),
            )
    }

    fn render_error_state(&self, error: &DisplayMessage, cx: &mut Context<Self>) -> Div {
        let error = localization::message(error);
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(Theme::scaled(12.0)))
            .p(px(Theme::scaled(24.0)))
            .child(
                div()
                    .max_w(px(Theme::scaled(560.0)))
                    .whitespace_normal()
                    .text_color(Theme::error())
                    .child(crate::localization::format(
                        "security_simulator.states.error_title",
                        &[("error", error.as_str())],
                    )),
            )
            .child(
                Button::new("sim-btn-retry")
                    .disabled(self.tool_ctx.is_none())
                    .small()
                    .primary()
                    .label(crate::localization::text(
                        "security_simulator.states.retry_button",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| this.capture_snapshot(cx))),
            )
    }

    fn render_dashboard(&self, cx: &mut Context<Self>) -> AnyElement {
        let counts = self.model.dashboard_counts();
        let c_principals = counts.principals.to_string();
        let c_privileged = counts.privileged.to_string();
        let c_public = counts.public_grants.to_string();
        let c_orphaned = counts.orphaned.map_or_else(
            || outcome_label(sqlly_services::security_simulator::Outcome::Unknown),
            |n| n.to_string(),
        );
        let c_policy = counts.policy_objects.to_string();
        let c_findings = counts.active_findings.to_string();

        let metrics = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap(px(Theme::scaled(8.0)))
            .child(sim_metric_chip(crate::localization::format(
                "security_simulator.dashboard.metric_principals",
                &[("count", &c_principals)],
            )))
            .child(sim_metric_chip(crate::localization::format(
                "security_simulator.dashboard.metric_privileged",
                &[("count", &c_privileged)],
            )))
            .child(sim_metric_chip(crate::localization::format(
                "security_simulator.dashboard.metric_public_grants",
                &[("count", &c_public)],
            )))
            .child(sim_metric_chip(crate::localization::format(
                "security_simulator.dashboard.metric_orphaned",
                &[("count", &c_orphaned)],
            )))
            .child(sim_metric_chip(crate::localization::format(
                "security_simulator.dashboard.metric_policy_objects",
                &[("count", &c_policy)],
            )))
            .child(sim_metric_chip(crate::localization::format(
                "security_simulator.dashboard.metric_findings",
                &[("count", &c_findings)],
            )));

        let mut cap_rows = div().flex().flex_col().gap(px(Theme::scaled(4.0)));
        for warning_msg in &self.model.capabilities.warnings {
            cap_rows = cap_rows.child(sim_badge_row(
                SimBadgeKind::Warn,
                sim_text(warning_msg),
                Theme::warning(),
            ));
        }
        for (cap_id, entry) in &self.model.capabilities.entries {
            let capability = capability_label(*cap_id);
            let status = capability_status_label(entry.status);
            let method = verification_label(entry.verification_method);
            let reason = sim_text(&entry.reason);
            let line = crate::localization::format(
                "security_simulator.dashboard.capability_line",
                &[
                    ("capability", capability.as_str()),
                    ("status", status.as_str()),
                    ("reason", reason.as_str()),
                    ("method", method.as_str()),
                ],
            );
            let tone = match entry.status {
                CapabilityStatus::Supported => Theme::success(),
                CapabilityStatus::Partial => Theme::warning(),
                _ => Theme::text_dim(),
            };
            cap_rows = cap_rows.child(sim_mono_line(line, tone));
        }

        let mut comp_rows = div().flex().flex_col().gap(px(Theme::scaled(4.0)));
        if let Some(snap) = &self.model.snapshot {
            if snap.completeness.is_empty() {
                comp_rows = comp_rows.child(div().text_color(Theme::text_dim()).child(
                    crate::localization::text("security_simulator.dashboard.no_completeness"),
                ));
            }
            for (cat, status) in &snap.completeness {
                let category = evidence_category_label(*cat);
                let (text, tone) = match status {
                    EvidenceCompleteness::Complete => (
                        crate::localization::format(
                            "security_simulator.dashboard.completeness_complete",
                            &[("category", category.as_str())],
                        ),
                        Theme::success(),
                    ),
                    EvidenceCompleteness::Partial { reason } => (
                        crate::localization::format(
                            "security_simulator.dashboard.completeness_partial",
                            &[("category", category.as_str()), ("reason", reason.as_str())],
                        ),
                        Theme::warning(),
                    ),
                    EvidenceCompleteness::Unavailable { reason } => (
                        crate::localization::format(
                            "security_simulator.dashboard.completeness_unavailable",
                            &[("category", category.as_str()), ("reason", reason.as_str())],
                        ),
                        Theme::error(),
                    ),
                };
                comp_rows = comp_rows.child(sim_mono_line(text, tone));
            }
        }

        let mut findings_list = div().flex().flex_col().gap(px(Theme::scaled(8.0)));
        if self.model.findings.is_empty() {
            findings_list = findings_list.child(div().text_color(Theme::text_dim()).child(
                crate::localization::text("security_simulator.dashboard.no_findings"),
            ));
        } else {
            for (idx, f) in self.model.findings.iter().enumerate() {
                let rule_id = f.rule_id.clone();
                let res_id = f.affected_resources.first().cloned();
                let sev_tone = match f.severity {
                    FindingSeverity::High => Theme::error(),
                    FindingSeverity::Medium => Theme::warning(),
                    FindingSeverity::Low | FindingSeverity::Advisory => Theme::info(),
                };
                let severity = severity_label(f.severity);
                let title = sim_text(&f.title);
                let header_line = crate::localization::format(
                    "security_simulator.dashboard.finding_header",
                    &[
                        ("severity", severity.as_str()),
                        ("title", title.as_str()),
                        ("rule_id", f.rule_id.as_str()),
                    ],
                );
                let toggle_btn = if f.suppressed {
                    Button::new(("sim-unsuppress-finding", idx))
                        .small()
                        .outline()
                        .label(crate::localization::text(
                            "security_simulator.dashboard.unsuppress_button",
                        ))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.model.toggle_suppression(&rule_id, res_id.clone());
                            cx.notify();
                        }))
                } else {
                    Button::new(("sim-suppress-finding", idx))
                        .small()
                        .outline()
                        .label(crate::localization::text(
                            "security_simulator.dashboard.suppress_button",
                        ))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.model.toggle_suppression(&rule_id, res_id.clone());
                            cx.notify();
                        }))
                };
                findings_list = findings_list.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(Theme::scaled(4.0)))
                        .p(px(Theme::scaled(10.0)))
                        .border_1()
                        .border_color(Theme::border())
                        .rounded(px(Theme::scaled(4.0)))
                        .bg(Theme::panel_bg())
                        .opacity(if f.suppressed { 0.58 } else { 1.0 })
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(Theme::scaled(8.0)))
                                .child(div().text_color(sev_tone).child(header_line))
                                .child(toggle_btn),
                        )
                        .child(
                            div()
                                .whitespace_normal()
                                .text_color(Theme::text())
                                .child(sim_text(&f.rationale)),
                        )
                        .child(
                            div()
                                .whitespace_normal()
                                .text_color(Theme::text_dim())
                                .child(crate::localization::format(
                                    "security_simulator.dashboard.remediation_label",
                                    &[("text", &sim_text(&f.suggested_remediation))],
                                )),
                        ),
                );
            }
        }

        div()
            .id("sim-dashboard-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(16.0)))
            .p(px(Theme::scaled(14.0)))
            .when(self.model.is_demo, |d| {
                d.child(sim_badge_row(
                    SimBadgeKind::Demo,
                    crate::localization::text("security_simulator.dashboard.demo_notice"),
                    Theme::warning(),
                ))
            })
            .child(
                sim_card_section(crate::localization::text(
                    "security_simulator.dashboard.section_summary",
                ))
                .child(metrics),
            )
            .child(
                sim_card_section(crate::localization::format(
                    "security_simulator.dashboard.section_capabilities",
                    &[("adapter", &self.model.capabilities.adapter_name)],
                ))
                .child(cap_rows),
            )
            .child(
                sim_card_section(crate::localization::text(
                    "security_simulator.dashboard.section_completeness",
                ))
                .child(comp_rows),
            )
            .child(
                sim_card_section(crate::localization::text(
                    "security_simulator.dashboard.section_findings",
                ))
                .child(findings_list),
            )
            .into_any_element()
    }

    fn render_identities(&self, cx: &mut Context<Self>) -> Div {
        let principals = self.model.filtered_principals();
        let count_str = principals.len().to_string();

        let mut list = div()
            .id("sim-identities-list")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(2.0)));

        for (idx, p) in principals.iter().enumerate() {
            let pid = p.id.clone();
            let selected = self.model.selected_principal.as_ref() == Some(&pid);
            let kind = principal_kind_label(p.kind);
            let row_text = crate::localization::format(
                "security_simulator.identities.row_label",
                &[("name", p.display_name.as_str()), ("kind", kind.as_str())],
            );
            list = list.child(
                div()
                    .id(("sim-principal-row", idx))
                    .flex()
                    .flex_row()
                    .items_center()
                    .px(px(Theme::scaled(8.0)))
                    .py(px(Theme::scaled(5.0)))
                    .rounded(px(Theme::scaled(4.0)))
                    .bg(if selected {
                        Theme::row_hover()
                    } else {
                        gpui::transparent_black()
                    })
                    .border_1()
                    .border_color(if selected {
                        Theme::accent()
                    } else {
                        gpui::transparent_black()
                    })
                    .cursor_pointer()
                    .hover(|s| s.bg(Theme::row_hover()))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.model.selected_principal = Some(pid.clone());
                        this.model.explain_principal = pid.as_str().to_string();
                        this.sync_inputs_from_model(window, cx);
                        cx.notify();
                    }))
                    .child(row_text),
            );
        }

        if principals.is_empty() {
            list = list.child(
                div()
                    .px(px(Theme::scaled(8.0)))
                    .whitespace_normal()
                    .text_color(Theme::text_dim())
                    .child(crate::localization::text(
                        "security_simulator.identities.no_matches",
                    )),
            );
        }

        let left_col = div()
            .w(px(Theme::scaled(280.0)))
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(8.0)))
            .p(px(Theme::scaled(12.0)))
            .border_r_1()
            .border_color(Theme::border())
            .child(sim_block_title(crate::localization::format(
                "security_simulator.identities.list_header",
                &[("count", &count_str)],
            )))
            .child(Input::new(&self.identity_filter_input))
            .child(list);

        let mut detail_col = div()
            .id("sim-identity-detail")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(12.0)))
            .p(px(Theme::scaled(14.0)));

        if let (Some(snap), Some(sel_id)) = (&self.model.snapshot, &self.model.selected_principal) {
            let closure = snap.membership_closure(sel_id, &SessionContext::default());
            let selected_principal = snap.principal(sel_id);
            let name_label = selected_principal
                .map(|p| {
                    crate::localization::format(
                        "security_simulator.identities.name_with_id",
                        &[("name", p.display_name.as_str()), ("id", p.id.as_str())],
                    )
                })
                .unwrap_or_else(|| sel_id.to_string());

            detail_col = detail_col.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(Theme::scaled(8.0)))
                    .child(sim_block_title(crate::localization::format(
                        "security_simulator.identities.detail_header",
                        &[("name", &name_label)],
                    )))
                    .child(
                        Button::new("sim-btn-inspect-principal")
                            .small()
                            .primary()
                            .label(crate::localization::text(
                                "security_simulator.identities.explain_selected_button",
                            ))
                            .on_click(cx.listener(|this, _, window, cx| {
                                if let Some(pid) = &this.model.selected_principal {
                                    this.model.explain_principal = pid.as_str().to_string();
                                    this.sync_inputs_from_model(window, cx);
                                    this.model.evaluate_current_explain();
                                    this.model.section = SimSection::Explain;
                                    cx.notify();
                                }
                            })),
                    ),
            );

            if !closure.cycles.is_empty() {
                let cyc = closure
                    .cycles
                    .iter()
                    .map(|c| {
                        c.iter()
                            .map(NativeId::as_str)
                            .collect::<Vec<_>>()
                            .join(" → ")
                    })
                    .collect::<Vec<_>>()
                    .join("; ");
                detail_col = detail_col.child(sim_badge_row(
                    SimBadgeKind::Cycle,
                    crate::localization::format(
                        "security_simulator.identities.cycle_warning",
                        &[("cycles", &cyc)],
                    ),
                    Theme::warning(),
                ));
            }

            if selected_principal.is_some_and(|p| p.attributes.external_membership_uncertain) {
                detail_col = detail_col.child(sim_badge_row(
                    SimBadgeKind::Iam,
                    crate::localization::text("security_simulator.identities.external_uncertain"),
                    Theme::warning(),
                ));
            }

            let active_count = closure.active_roles.len().to_string();
            let mut active_box = sim_card_section(crate::localization::format(
                "security_simulator.identities.active_roles_header",
                &[("count", &active_count)],
            ));
            for role in &closure.active_roles {
                let path_str = closure
                    .active_paths
                    .get(role)
                    .and_then(|paths| paths.first())
                    .map(|chain| {
                        chain
                            .iter()
                            .map(NativeId::as_str)
                            .collect::<Vec<_>>()
                            .join(" → ")
                    })
                    .unwrap_or_else(|| role.to_string());
                active_box = active_box.child(sim_mono_line(path_str, Theme::text()));
            }
            detail_col = detail_col.child(active_box);

            let act_count = closure.activatable_roles.len().to_string();
            let mut act_box = sim_card_section(crate::localization::format(
                "security_simulator.identities.activatable_roles_header",
                &[("count", &act_count)],
            ));
            for role in &closure.activatable_roles {
                act_box = act_box.child(sim_mono_line(role.to_string(), Theme::info()));
            }
            detail_col = detail_col.child(act_box);

            let direct_grants: Vec<_> = snap
                .grants
                .iter()
                .filter(|g| &g.subject == sel_id)
                .collect();
            let g_count = direct_grants.len().to_string();
            let mut grants_box = sim_card_section(crate::localization::format(
                "security_simulator.identities.direct_grants_header",
                &[("count", &g_count)],
            ));
            for g in direct_grants {
                let tone = match g.effect {
                    Effect::Allow => Theme::success(),
                    Effect::Deny => Theme::error(),
                    Effect::Revoke => Theme::warning(),
                };
                let line = format_grant_line(g);
                grants_box = grants_box.child(sim_mono_line(line, tone));
            }
            detail_col = detail_col.child(grants_box);
        } else {
            detail_col = detail_col.child(
                div()
                    .whitespace_normal()
                    .text_color(Theme::text_dim())
                    .child(crate::localization::text(
                        "security_simulator.identities.no_selection",
                    )),
            );
        }

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_row()
            .child(left_col)
            .child(detail_col)
    }

    fn render_matrix(&self, cx: &mut Context<Self>) -> Div {
        // Counts come from the window the grid was built from; evaluating
        // the matrix again on every frame was the panel's main cost.
        let meta = self.model.matrix_meta.as_ref();
        let total_rows = meta.map(|m| m.total_matching_rows).unwrap_or(0);
        let shown_rows = meta.map(|m| m.row_ids.len()).unwrap_or(0);
        let rows_count = total_rows.to_string();
        let cols_count = meta.map(|m| m.actions.len()).unwrap_or(0).to_string();
        // Every cell is one principal x one resource: name the fixed side.
        let anchor_caption = meta.map(|m| match m.pivot {
            MatrixPivot::PrincipalsAsRows => crate::localization::format(
                "security_simulator.matrix.anchor_resource",
                &[("resource", m.anchor.as_str())],
            ),
            MatrixPivot::ResourcesAsRows => crate::localization::format(
                "security_simulator.matrix.anchor_principal",
                &[("principal", m.anchor.as_str())],
            ),
        });

        let controls = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(Theme::scaled(8.0)))
            .p(px(Theme::scaled(10.0)))
            .border_b_1()
            .border_color(Theme::border())
            .child(
                Button::new("sim-pivot-principals")
                    .small()
                    .when(
                        self.model.matrix_pivot == MatrixPivot::PrincipalsAsRows,
                        |b| b.primary(),
                    )
                    .when(
                        self.model.matrix_pivot != MatrixPivot::PrincipalsAsRows,
                        |b| b.outline(),
                    )
                    .label(crate::localization::text(
                        "security_simulator.matrix.pivot_identity_rows",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.model.matrix_pivot = MatrixPivot::PrincipalsAsRows;
                        this.matrix_dirty = true;
                        cx.notify();
                    })),
            )
            .child(
                Button::new("sim-pivot-resources")
                    .small()
                    .when(
                        self.model.matrix_pivot == MatrixPivot::ResourcesAsRows,
                        |b| b.primary(),
                    )
                    .when(
                        self.model.matrix_pivot != MatrixPivot::ResourcesAsRows,
                        |b| b.outline(),
                    )
                    .label(crate::localization::text(
                        "security_simulator.matrix.pivot_resource_rows",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.model.matrix_pivot = MatrixPivot::ResourcesAsRows;
                        this.matrix_dirty = true;
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .w(px(Theme::scaled(280.0)))
                    .child(Input::new(&self.matrix_filter_input)),
            )
            .when_some(anchor_caption, |d, caption| {
                d.child(div().text_color(Theme::text()).child(caption))
            })
            .child(
                div()
                    .text_size(px(Theme::font_size() * 0.9))
                    .text_color(Theme::text_dim())
                    .child(crate::localization::format(
                        "security_simulator.matrix.summary_counts",
                        &[("rows", &rows_count), ("cols", &cols_count)],
                    )),
            );

        let grid_pane: AnyElement = if let Some(grid) = &self.matrix_grid {
            div()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .flex()
                .flex_col()
                .when(shown_rows < total_rows, |d| {
                    let shown = shown_rows.to_string();
                    d.child(
                        div()
                            .px(px(Theme::scaled(10.0)))
                            .py(px(Theme::scaled(4.0)))
                            .text_size(px(Theme::font_size() * 0.9))
                            .text_color(Theme::warning())
                            .child(crate::localization::format(
                                "security_simulator.matrix.truncated_notice",
                                &[("shown", shown.as_str()), ("total", rows_count.as_str())],
                            )),
                    )
                })
                .child(div().flex_1().min_h_0().child(grid.clone()))
                .into_any_element()
        } else {
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .items_center()
                .justify_center()
                .p(px(Theme::scaled(24.0)))
                .child(
                    div()
                        .max_w(px(Theme::scaled(420.0)))
                        .whitespace_normal()
                        .text_color(Theme::text_dim())
                        .child(crate::localization::text(
                            "security_simulator.matrix.empty_state",
                        )),
                )
                .into_any_element()
        };

        let trace_pane = div()
            .id("sim-matrix-trace")
            .w(px(Theme::scaled(360.0)))
            .flex_none()
            .min_h_0()
            .overflow_y_scroll()
            .border_l_1()
            .border_color(Theme::border())
            .p(px(Theme::scaled(12.0)))
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(10.0)))
            .child(sim_block_title(crate::localization::text(
                "security_simulator.matrix.trace_header",
            )))
            .child(match &self.model.selected_matrix_decision {
                Some(dec) => render_decision_trace(dec).into_any_element(),
                None => div()
                    .whitespace_normal()
                    .text_color(Theme::text_dim())
                    .child(crate::localization::text(
                        "security_simulator.matrix.no_cell_selected",
                    ))
                    .into_any_element(),
            });

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(controls)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_row()
                    .child(grid_pane)
                    .child(trace_pane),
            )
    }

    fn render_target_inputs(
        &self,
        include_resource_and_action: bool,
        include_column_and_tenant: bool,
    ) -> Div {
        let mut row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_end()
            .gap(px(Theme::scaled(8.0)))
            .child(sim_kv_field(
                crate::localization::text("security_simulator.explain.principal_label"),
                Input::new(&self.principal_input),
                180.0,
            ));

        if include_resource_and_action {
            row = row
                .child(sim_kv_field(
                    crate::localization::text("security_simulator.explain.resource_label"),
                    Input::new(&self.resource_input),
                    190.0,
                ))
                .child(sim_kv_field(
                    crate::localization::text("security_simulator.explain.action_label"),
                    Input::new(&self.action_input),
                    130.0,
                ));
        }
        if include_column_and_tenant {
            row = row
                .child(sim_kv_field(
                    crate::localization::text("security_simulator.explain.column_label"),
                    Input::new(&self.column_input),
                    140.0,
                ))
                .child(sim_kv_field(
                    crate::localization::text("security_simulator.explain.tenant_label"),
                    Input::new(&self.tenant_input),
                    170.0,
                ));
        }
        row
    }

    fn render_explain(&self, cx: &mut Context<Self>) -> Div {
        let can_probe = self.tool_ctx.is_some() && !self.probe_in_flight && !self.model.is_demo;
        let controls = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(10.0)))
            .p(px(Theme::scaled(12.0)))
            .border_b_1()
            .border_color(Theme::border())
            .bg(Theme::panel_bg())
            .child(self.render_target_inputs(true, true))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(Theme::scaled(10.0)))
                    .child(
                        Button::new("sim-btn-evaluate")
                            .small()
                            .primary()
                            .label(crate::localization::text(
                                "security_simulator.explain.evaluate_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.model.evaluate_current_explain();
                                cx.notify();
                            })),
                    )
                    .child(
                        Checkbox::new("sim-chk-approve-probe")
                            .checked(self.model.approve_probe)
                            .label(crate::localization::text(
                                "security_simulator.explain.approve_probe_checkbox",
                            ))
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.model.approve_probe = *checked;
                                cx.notify();
                            })),
                    )
                    .child(
                        Checkbox::new("sim-chk-approve-impersonation")
                            .checked(self.model.approve_impersonation)
                            .label(crate::localization::text(
                                "security_simulator.explain.approve_impersonation_checkbox",
                            ))
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.model.approve_impersonation = *checked;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("sim-btn-probe-native")
                            .small()
                            .outline()
                            .disabled(!can_probe || !self.model.approve_probe)
                            .label(crate::localization::text(
                                "security_simulator.explain.probe_native_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.run_live_probe(ProbeKind::NativePermissionCheck, cx);
                            })),
                    )
                    .child(
                        Button::new("sim-btn-probe-read")
                            .small()
                            .outline()
                            .disabled(!can_probe || !self.model.approve_probe)
                            .label(crate::localization::text(
                                "security_simulator.explain.probe_read_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.run_live_probe(ProbeKind::BoundedRead, cx);
                            })),
                    ),
            );

        let mut body = div()
            .id("sim-explain-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p(px(Theme::scaled(14.0)))
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(12.0)));

        if self.probe_in_flight {
            body = body.child(sim_mono_line(
                crate::localization::text("security_simulator.explain.probe_running"),
                Theme::info(),
            ));
        }
        match &self.model.current_decision {
            Some(dec) => body = body.child(render_decision_trace(dec)),
            None => {
                body = body.child(
                    div()
                        .whitespace_normal()
                        .text_color(Theme::text_dim())
                        .child(crate::localization::text(
                            "security_simulator.explain.empty_hint",
                        )),
                );
            }
        }
        if let Some(probe) = &self.model.latest_probe_result {
            let verification = verification_label(probe.verification_level);
            let outcome = outcome_label(probe.authorization_outcome);
            let rows = probe.observed_row_count.to_string();
            let probe_explanation = sim_text(&probe.explanation);
            let args = [
                ("verification", verification.as_str()),
                ("outcome", outcome.as_str()),
                ("rows", rows.as_str()),
                ("lane", probe.audit.ephemeral_lane.as_str()),
                ("detail", probe_explanation.as_str()),
            ];
            let probe_summary = if probe.session_disposed {
                crate::localization::format("security_simulator.explain.probe_summary", &args)
            } else {
                crate::localization::format(
                    "security_simulator.explain.probe_summary_session_kept",
                    &args,
                )
            };
            body = body.child(sim_mono_line(probe_summary, Theme::info()));
        }

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(controls)
            .child(body)
    }

    fn render_what_if(&self, cx: &mut Context<Self>) -> Div {
        let mode = self.model.what_if_mode;
        let staged_count = self.model.staged_changes.len().to_string();

        let mode_strip = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(Theme::scaled(8.0)))
            .child(
                Button::new("sim-whatif-overlay")
                    .small()
                    .when(mode == WhatIfMode::Overlay, |b| b.primary())
                    .when(mode != WhatIfMode::Overlay, |b| b.outline())
                    .label(crate::localization::text(
                        "security_simulator.what_if.mode_overlay",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.model.what_if_mode = WhatIfMode::Overlay;
                        this.model.comparison_report = None;
                        this.schedule_what_if(cx);
                    })),
            )
            .child(
                Button::new("sim-whatif-compare")
                    .small()
                    .when(mode == WhatIfMode::ComparePrincipals, |b| b.primary())
                    .when(mode != WhatIfMode::ComparePrincipals, |b| b.outline())
                    .label(crate::localization::text(
                        "security_simulator.what_if.mode_compare_principals",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.model.what_if_mode = WhatIfMode::ComparePrincipals;
                        this.model.comparison_report = None;
                        this.schedule_what_if(cx);
                    })),
            );

        let mut controls = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(10.0)))
            .p(px(Theme::scaled(12.0)))
            .border_b_1()
            .border_color(Theme::border())
            .bg(Theme::panel_bg())
            .child(mode_strip)
            .child(self.render_target_inputs(mode == WhatIfMode::Overlay, false));

        if mode == WhatIfMode::Overlay {
            controls = controls.child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(Theme::scaled(6.0)))
                    .child(
                        Button::new("sim-stage-grant")
                            .small()
                            .outline()
                            .label(crate::localization::text(
                                "security_simulator.what_if.stage_grant",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                let cols = if this.model.explain_column.trim().is_empty() {
                                    Vec::new()
                                } else {
                                    vec![this.model.explain_column.trim().to_string()]
                                };
                                let change = HypotheticalChange::GrantPrivilege {
                                    subject: NativeId::new(this.model.explain_principal.trim()),
                                    resource: NativeId::new(this.model.explain_resource.trim()),
                                    action: NativeAction::new(this.model.explain_action.trim()),
                                    columns: cols,
                                    with_grant_option: this.model.with_grant_option,
                                };
                                this.stage_and_schedule(change, cx);
                            })),
                    )
                    .child(
                        Button::new("sim-stage-deny")
                            .small()
                            .outline()
                            .label(crate::localization::text(
                                "security_simulator.what_if.stage_deny",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                let cols = if this.model.explain_column.trim().is_empty() {
                                    Vec::new()
                                } else {
                                    vec![this.model.explain_column.trim().to_string()]
                                };
                                let change = HypotheticalChange::DenyPrivilege {
                                    subject: NativeId::new(this.model.explain_principal.trim()),
                                    resource: NativeId::new(this.model.explain_resource.trim()),
                                    action: NativeAction::new(this.model.explain_action.trim()),
                                    columns: cols,
                                };
                                this.stage_and_schedule(change, cx);
                            })),
                    )
                    .child(
                        Button::new("sim-stage-revoke")
                            .small()
                            .outline()
                            .label(crate::localization::text(
                                "security_simulator.what_if.stage_revoke",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                let cols = if this.model.explain_column.trim().is_empty() {
                                    Vec::new()
                                } else {
                                    vec![this.model.explain_column.trim().to_string()]
                                };
                                let change = HypotheticalChange::RevokePrivilege {
                                    subject: NativeId::new(this.model.explain_principal.trim()),
                                    resource: NativeId::new(this.model.explain_resource.trim()),
                                    action: NativeAction::new(this.model.explain_action.trim()),
                                    columns: cols,
                                };
                                this.stage_and_schedule(change, cx);
                            })),
                    )
                    .child(
                        div()
                            .w(px(Theme::scaled(180.0)))
                            .child(Input::new(&self.compare_principal_b_input)),
                    )
                    .child(
                        Button::new("sim-stage-role-add")
                            .small()
                            .outline()
                            .label(crate::localization::text(
                                "security_simulator.what_if.stage_add_member",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                let member = NativeId::new(this.model.explain_principal.trim());
                                let role = NativeId::new(this.model.compare_principal_b.trim());
                                if !member.as_str().is_empty() && !role.as_str().is_empty() {
                                    this.model.stage_role_add(member, role);
                                    this.schedule_what_if(cx);
                                }
                            })),
                    )
                    .child(
                        Button::new("sim-stage-role-rem")
                            .small()
                            .outline()
                            .label(crate::localization::text(
                                "security_simulator.what_if.stage_remove_member",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                let member = NativeId::new(this.model.explain_principal.trim());
                                let role = NativeId::new(this.model.compare_principal_b.trim());
                                if !member.as_str().is_empty() && !role.as_str().is_empty() {
                                    this.stage_and_schedule(
                                        HypotheticalChange::RemoveRoleMember { member, role },
                                        cx,
                                    );
                                }
                            })),
                    )
                    .child(
                        Button::new("sim-stage-drop-principal")
                            .small()
                            .outline()
                            .label(crate::localization::text(
                                "security_simulator.what_if.stage_drop_principal",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                let p = NativeId::new(this.model.explain_principal.trim());
                                if !p.as_str().is_empty() {
                                    this.stage_and_schedule(
                                        HypotheticalChange::DropPrincipal { principal: p },
                                        cx,
                                    );
                                }
                            })),
                    )
                    .child(
                        Checkbox::new("sim-chk-grant-option")
                            .checked(self.model.with_grant_option)
                            .label(crate::localization::text(
                                "security_simulator.what_if.with_grant_option",
                            ))
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.model.with_grant_option = *checked;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("sim-btn-clear-staged")
                            .small()
                            .outline()
                            .disabled(self.model.staged_changes.is_empty())
                            .label(crate::localization::text(
                                "security_simulator.what_if.clear_changes_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.what_if_generation += 1;
                                this.model.clear_staged_changes();
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("sim-btn-script-staged")
                            .small()
                            .primary()
                            .disabled(self.model.staged_changes.is_empty())
                            .label(crate::localization::text(
                                "security_simulator.what_if.script_to_tab_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                let sql = this.model.render_staged_change_script();
                                cx.emit(SecuritySimulatorEvent::OpenSqlInNewTab(sql));
                            })),
                    ),
            );
        } else {
            controls = controls.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(Theme::scaled(8.0)))
                    .child(
                        div()
                            .w(px(Theme::scaled(220.0)))
                            .child(Input::new(&self.compare_principal_b_input)),
                    )
                    .child(
                        Button::new("sim-btn-run-compare")
                            .small()
                            .primary()
                            .disabled(self.model.what_if_computing)
                            .label(crate::localization::text(
                                "security_simulator.what_if.run_compare_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.schedule_what_if(cx);
                            })),
                    ),
            );
        }

        let mut body = div()
            .id("sim-whatif-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p(px(Theme::scaled(14.0)))
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(12.0)));

        if mode == WhatIfMode::Overlay {
            let mut staged_box = sim_card_section(crate::localization::format(
                "security_simulator.what_if.staged_header",
                &[("count", &staged_count)],
            ));
            if self.model.staged_changes.is_empty() {
                staged_box = staged_box.child(
                    div()
                        .whitespace_normal()
                        .text_color(Theme::text_dim())
                        .child(crate::localization::text(
                            "security_simulator.what_if.empty_overlay_hint",
                        )),
                );
            }
            for (idx, ch) in self.model.staged_changes.iter().enumerate() {
                staged_box = staged_box.child(sim_mono_line(
                    format!("{}. {}", idx + 1, sim_text(&ch.summary())),
                    Theme::text(),
                ));
            }
            body = body.child(staged_box);
        } else if self.model.comparison_report.is_none() && !self.model.what_if_computing {
            body = body.child(
                div()
                    .whitespace_normal()
                    .text_color(Theme::text_dim())
                    .child(crate::localization::text(
                        "security_simulator.what_if.empty_compare_hint",
                    )),
            );
        }

        if self.model.what_if_computing {
            body = body.child(sim_mono_line(
                crate::localization::text("security_simulator.what_if.computing"),
                Theme::info(),
            ));
        }

        if let Some(rep) = &self.model.comparison_report {
            let changed: Vec<_> = rep
                .entries
                .iter()
                .filter(|e| e.transition != DiffTransition::Unchanged)
                .collect();
            let p_cnt = rep.affected_principals.len().to_string();
            let r_cnt = rep.affected_resources.len().to_string();
            let c_cnt = changed.len().to_string();
            let mut diff_box = sim_card_section(crate::localization::format(
                "security_simulator.what_if.diff_summary",
                &[
                    ("principals", &p_cnt),
                    ("resources", &r_cnt),
                    ("changed", &c_cnt),
                ],
            ));
            for warn in &rep.warnings {
                diff_box = diff_box.child(sim_badge_row(
                    SimBadgeKind::Warn,
                    sim_text(warn),
                    Theme::warning(),
                ));
            }
            let changed_total = changed.len();
            if changed_total == 0 {
                diff_box = diff_box.child(div().text_color(Theme::text_dim()).child(
                    crate::localization::text("security_simulator.what_if.no_changes"),
                ));
            }
            for e in changed.into_iter().take(DIFF_LINE_LIMIT) {
                let tone = match e.transition {
                    DiffTransition::NewlyAllowed => Theme::success(),
                    DiffTransition::NewlyDenied => Theme::error(),
                    DiffTransition::ScopeHidden => Theme::warning(),
                    _ => Theme::info(),
                };
                let transition = diff_transition_label(e.transition);
                let before = outcome_label(e.before);
                let after = outcome_label(e.after);
                let mut notes: Vec<String> = vec![sim_text(&e.explanation)];
                // A flip between Denied and Allowed already says the rows went
                // from none to all; name rows only when they changed on their own.
                if e.before == e.after && e.before_row != e.after_row {
                    let before_rows = data_outcome_label(e.before_row);
                    let after_rows = data_outcome_label(e.after_row);
                    notes.push(crate::localization::format(
                        "security_simulator.what_if.rows_change",
                        &[
                            ("before", before_rows.as_str()),
                            ("after", after_rows.as_str()),
                        ],
                    ));
                }
                notes.retain(|n| !n.trim().is_empty());
                let explanation = notes.join(" · ");
                let line = if explanation.is_empty() {
                    crate::localization::format(
                        "security_simulator.what_if.diff_line_plain",
                        &[
                            ("transition", transition.as_str()),
                            ("principal", e.principal.as_str()),
                            ("action", e.action.as_str()),
                            ("resource", e.resource.as_str()),
                            ("before", before.as_str()),
                            ("after", after.as_str()),
                        ],
                    )
                } else {
                    crate::localization::format(
                        "security_simulator.what_if.diff_line",
                        &[
                            ("transition", transition.as_str()),
                            ("principal", e.principal.as_str()),
                            ("action", e.action.as_str()),
                            ("resource", e.resource.as_str()),
                            ("before", before.as_str()),
                            ("after", after.as_str()),
                            ("explanation", explanation.as_str()),
                        ],
                    )
                };
                diff_box = diff_box.child(sim_mono_line(line, tone));
            }
            if changed_total > DIFF_LINE_LIMIT {
                let shown = DIFF_LINE_LIMIT.to_string();
                let total = changed_total.to_string();
                diff_box = diff_box.child(div().text_color(Theme::warning()).child(
                    crate::localization::format(
                        "security_simulator.what_if.diff_truncated",
                        &[("shown", shown.as_str()), ("total", total.as_str())],
                    ),
                ));
            }
            body = body.child(diff_box);
        }

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(controls)
            .child(body)
    }

    fn render_policy_lab(&self, cx: &mut Context<Self>) -> Div {
        let passed = self
            .model
            .scenario_results
            .iter()
            .filter(|r| r.matched_expectations)
            .count()
            .to_string();
        let total = self.model.scenario_results.len().to_string();

        let controls = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(8.0)))
            .p(px(Theme::scaled(12.0)))
            .border_b_1()
            .border_color(Theme::border())
            .bg(Theme::panel_bg())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(Theme::scaled(8.0)))
                    .child(
                        Button::new("sim-btn-gen-suite")
                            .small()
                            .outline()
                            .label(crate::localization::text(
                                "security_simulator.policy_lab.generate_suite_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.model.generate_default_tenant_suite();
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("sim-btn-run-suite")
                            .small()
                            .primary()
                            .disabled(self.model.scenarios.is_empty())
                            .label(crate::localization::text(
                                "security_simulator.policy_lab.run_suite_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.model.evaluate_scenarios();
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("sim-btn-import-suite")
                            .small()
                            .outline()
                            .label(crate::localization::text(
                                "security_simulator.policy_lab.import_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                match this.model.import_scenarios_from_text() {
                                    Ok(n) => {
                                        let count_str = n.to_string();
                                        this.model.status_feedback =
                                            Some(crate::localization::deferred(
                                                "security_simulator.feedback.scenarios_imported",
                                                &[("count", &count_str)],
                                            ));
                                    }
                                    Err(e) => {
                                        this.model.status_feedback = Some(e.message());
                                    }
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("sim-btn-export-suite-csv")
                            .small()
                            .outline()
                            .disabled(self.model.scenario_results.is_empty())
                            .label(crate::localization::text(
                                "security_simulator.policy_lab.export_csv_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                let csv = this.model.export_scenario_results_csv();
                                cx.write_to_clipboard(ClipboardItem::new_string(csv));
                                this.model.status_feedback =
                                    Some(crate::localization::deferred_text(
                                        "security_simulator.feedback.scenarios_csv_copied",
                                    ));
                                cx.notify();
                            })),
                    ),
            )
            .child(Textarea::new(&self.scenario_import_input));

        let mut results_box = sim_card_section(crate::localization::format(
            "security_simulator.policy_lab.results_header",
            &[("passed", &passed), ("total", &total)],
        ));
        if self.model.scenario_results.is_empty() {
            results_box = results_box.child(
                div()
                    .whitespace_normal()
                    .text_color(Theme::text_dim())
                    .child(crate::localization::text(
                        "security_simulator.policy_lab.empty_hint",
                    )),
            );
        }
        for res in &self.model.scenario_results {
            let outcome = outcome_label(res.authorization);
            let tone = if res.matched_expectations {
                Theme::success()
            } else {
                Theme::error()
            };
            let vis_str = format_pred_eval(&res.row_visibility);
            let write_str = res
                .write_acceptance
                .as_ref()
                .map(format_pred_eval)
                .unwrap_or_else(|| {
                    crate::localization::text("security_simulator.policy_lab.write_not_applicable")
                });
            let row_eff = data_outcome_label(res.effective_row_outcome);

            let mut card = div()
                .flex()
                .flex_col()
                .gap(px(Theme::scaled(4.0)))
                .p(px(Theme::scaled(8.0)))
                .border_1()
                .border_color(Theme::border())
                .rounded(px(Theme::scaled(4.0)))
                .child(sim_mono_line(
                    if res.matched_expectations {
                        crate::localization::format(
                            "security_simulator.policy_lab.result_passed",
                            &[
                                ("scenario", res.scenario_name.as_str()),
                                ("outcome", outcome.as_str()),
                            ],
                        )
                    } else {
                        crate::localization::format(
                            "security_simulator.policy_lab.result_mismatch",
                            &[
                                ("scenario", res.scenario_name.as_str()),
                                ("outcome", outcome.as_str()),
                            ],
                        )
                    },
                    tone,
                ))
                .child(
                    div()
                        .text_color(Theme::text_dim())
                        .child(crate::localization::format(
                            "security_simulator.policy_lab.row_outcome_line",
                            &[("vis", &vis_str), ("write", &write_str), ("rows", &row_eff)],
                        )),
                );
            for w in &res.cross_tenant_bypass_warnings {
                card = card.child(sim_badge_row(
                    SimBadgeKind::BypassWarn,
                    sim_text(w),
                    Theme::warning(),
                ));
            }
            for tr in &res.policy_traces {
                card = card.child(sim_mono_line(sim_text(tr), Theme::text_dim()));
            }
            results_box = results_box.child(card);
        }

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(controls)
            .child(
                div()
                    .id("sim-policylab-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p(px(Theme::scaled(14.0)))
                    .child(results_box),
            )
    }

    fn render_query_inspector(&self, cx: &mut Context<Self>) -> Div {
        let controls = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(8.0)))
            .p(px(Theme::scaled(12.0)))
            .border_b_1()
            .border_color(Theme::border())
            .bg(Theme::panel_bg())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_end()
                    .gap(px(Theme::scaled(8.0)))
                    .child(self.render_target_inputs(false, false))
                    .child(
                        div()
                            .w(px(Theme::scaled(320.0)))
                            .child(Input::new(&self.search_path_input)),
                    )
                    .child(
                        Button::new("sim-btn-inspect-sql")
                            .small()
                            .primary()
                            .label(crate::localization::text(
                                "security_simulator.query_inspector.inspect_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.model.run_query_inspection();
                                cx.notify();
                            })),
                    ),
            )
            .child(Textarea::new(&self.query_sql_input));

        let mut body = div()
            .id("sim-query-inspector-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p(px(Theme::scaled(14.0)))
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(12.0)));

        if self.model.query_report.is_none() {
            body = body.child(
                div()
                    .whitespace_normal()
                    .text_color(Theme::text_dim())
                    .child(crate::localization::text(
                        "security_simulator.query_inspector.empty_hint",
                    )),
            );
        }
        if let Some(rep) = &self.model.query_report {
            let overall = outcome_label(rep.overall_outcome);
            let cnt = rep.required_privileges.len().to_string();
            body = body.child(sim_block_title(crate::localization::format(
                "security_simulator.query_inspector.overall_header",
                &[("outcome", &overall), ("count", &cnt)],
            )));
            body = body.child(
                div()
                    .whitespace_normal()
                    .text_color(Theme::text_dim())
                    .child(sim_text(&rep.advisory_notice)),
            );

            let mut req_box = sim_card_section(crate::localization::text(
                "security_simulator.query_inspector.requirements_header",
            ));
            for note in &rep.search_path_notes {
                req_box = req_box.child(sim_mono_line(sim_text(note), Theme::info()));
            }
            for req in &rep.required_privileges {
                let tone = req
                    .decision
                    .as_ref()
                    .map(|d| outcome_color(d.authorization))
                    .unwrap_or_else(Theme::warning);
                let line = format_required_privilege_line(req);
                req_box = req_box.child(sim_mono_line(line, tone));
            }
            body = body.child(req_box);

            let mut trans_box = sim_card_section(crate::localization::text(
                "security_simulator.query_inspector.transitions_header",
            ));
            for tr in &rep.context_transitions {
                let line = format_context_transition_line(tr);
                trans_box = trans_box.child(sim_mono_line(line, Theme::info()));
            }
            for dw in &rep.dynamic_sql_warnings {
                trans_box = trans_box.child(sim_badge_row(
                    SimBadgeKind::DynamicSql,
                    sim_text(dw),
                    Theme::warning(),
                ));
            }
            body = body.child(trans_box);
        }

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(controls)
            .child(body)
    }
}

impl Render for SecuritySimulatorView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.pending_sync_inputs {
            self.pending_sync_inputs = false;
            self.sync_inputs_from_model(window, cx);
        }
        if self.model.section == SimSection::Matrix {
            if self.matrix_language_revision != localization::chrome_revision() {
                // Cell text is translated when the grid is built.
                self.matrix_dirty = true;
            }
            self.rebuild_matrix_grid_if_needed(cx);
            self.sync_matrix_selection(cx);
        }

        let main_pane: AnyElement = match &self.model.load_state {
            SimLoadState::Empty => self.render_empty_state(cx).into_any_element(),
            SimLoadState::Loading => self.render_loading_state().into_any_element(),
            SimLoadState::Error(err) => {
                let err_copy = err.clone();
                self.render_error_state(&err_copy, cx).into_any_element()
            }
            SimLoadState::Ready => match self.model.section {
                SimSection::Dashboard => self.render_dashboard(cx),
                SimSection::Identities => self.render_identities(cx).into_any_element(),
                SimSection::Matrix => self.render_matrix(cx).into_any_element(),
                SimSection::Explain => self.render_explain(cx).into_any_element(),
                SimSection::WhatIf => self.render_what_if(cx).into_any_element(),
                SimSection::PolicyLab => self.render_policy_lab(cx).into_any_element(),
                SimSection::QueryInspector => self.render_query_inspector(cx).into_any_element(),
            },
        };

        div()
            .id("security-simulator-workbench")
            .key_context("SecuritySimulator")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .size_full()
            .flex()
            .flex_col()
            .bg(Theme::bg())
            .text_color(Theme::text())
            .font_family(Theme::font_family())
            .text_size(px(Theme::font_size()))
            .line_height(px(Theme::line_height()))
            .child(self.render_toolbar(cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_row()
                    .child(self.render_nav_rail(cx))
                    // min_w_0: without it the pane grows to its widest
                    // unwrapped line and pushes cards past the window edge.
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .flex()
                            .flex_col()
                            .child(main_pane),
                    ),
            )
    }
}

fn render_decision_trace(dec: &Decision) -> Div {
    let auth_str = outcome_label(dec.authorization);
    let rows_str = data_outcome_label(dec.row_access);
    let cols_str = column_outcome_label(dec.column_access);
    let verif_str = verification_label(dec.verification);
    let tone = outcome_color(dec.authorization);

    let mut winning_box = sim_card_section(crate::localization::text(
        "security_simulator.explain.winning_paths_header",
    ));
    for p in dec.winning_paths.iter().chain(dec.alternate_paths.iter()) {
        let line = format_grant_path_line(p);
        winning_box = winning_box.child(sim_mono_line(line, Theme::text()));
    }

    let mut rejected_box = sim_card_section(crate::localization::text(
        "security_simulator.explain.rejected_paths_header",
    ));
    for rp in &dec.rejected_paths {
        let chain_str = rp
            .chain
            .iter()
            .map(NativeId::as_str)
            .collect::<Vec<_>>()
            .join(" → ");
        let line = format!("{chain_str}: {}", sim_text(&rp.reason));
        rejected_box = rejected_box.child(sim_mono_line(line, Theme::warning()));
    }

    let mut prereq_box = sim_card_section(crate::localization::text(
        "security_simulator.explain.prerequisites_header",
    ));
    for pr in &dec.prerequisites {
        let line = format_prerequisite_line(pr);
        prereq_box = prereq_box.child(sim_mono_line(line, outcome_color(pr.outcome)));
    }
    for pol in &dec.applied_policies {
        let line = format_policy_line(pol);
        prereq_box = prereq_box.child(sim_mono_line(line, Theme::info()));
    }
    for m in &dec.applied_masks {
        let line = format_mask_line(m);
        prereq_box = prereq_box.child(sim_mono_line(line, Theme::warning()));
    }

    let mut ev_box = sim_card_section(crate::localization::text(
        "security_simulator.explain.evidence_header",
    ));
    for ev in &dec.evidence {
        let line = format_evidence_line(ev);
        ev_box = ev_box.child(sim_mono_line(line, Theme::text_dim()));
    }
    for lim in &dec.limitations {
        ev_box = ev_box.child(sim_badge_row(
            SimBadgeKind::Limitation,
            sim_text(lim),
            Theme::warning(),
        ));
    }

    div()
        .flex()
        .flex_col()
        .gap(px(Theme::scaled(10.0)))
        .child(
            div()
                .p(px(Theme::scaled(10.0)))
                .border_1()
                .border_color(tone)
                .rounded(px(Theme::scaled(4.0)))
                .bg(Theme::panel_bg())
                .text_color(tone)
                .child(crate::localization::format(
                    "security_simulator.explain.outcome_header",
                    &[
                        ("auth", auth_str.as_str()),
                        ("rows", rows_str.as_str()),
                        ("cols", cols_str.as_str()),
                        ("verif", verif_str.as_str()),
                    ],
                )),
        )
        .child(winning_box)
        .child(rejected_box)
        .child(prereq_box)
        .child(ev_box)
}

fn outcome_color(outcome: Outcome) -> Hsla {
    match outcome {
        Outcome::Allowed => Theme::success(),
        Outcome::Denied | Outcome::Error => Theme::error(),
        Outcome::Conditional | Outcome::Unknown => Theme::warning(),
        Outcome::NotApplicable => Theme::text_dim(),
    }
}

fn format_pred_eval(ev: &PredicateEval) -> String {
    match ev {
        PredicateEval::True => "TRUE".to_string(),
        PredicateEval::False => "FALSE".to_string(),
        PredicateEval::Null => "NULL".to_string(),
        PredicateEval::Unknown { reason } => crate::localization::format(
            "security_simulator.policy_lab.predicate_unknown",
            &[("reason", reason.as_str())],
        ),
    }
}

fn sim_block_title(label: String) -> Div {
    div()
        .text_size(px(Theme::font_size() * 1.02))
        .text_color(Theme::text())
        .child(label)
}

fn sim_card_section(label: String) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(Theme::scaled(6.0)))
        .p(px(Theme::scaled(10.0)))
        .border_1()
        .border_color(Theme::border())
        .rounded(px(Theme::scaled(4.0)))
        .bg(Theme::panel_bg())
        .child(sim_block_title(label))
}

fn sim_metric_chip(label: String) -> Div {
    div()
        .px(px(Theme::scaled(10.0)))
        .py(px(Theme::scaled(6.0)))
        .border_1()
        .border_color(Theme::border())
        .rounded(px(Theme::scaled(4.0)))
        .bg(Theme::bg())
        .font_family(Theme::editor_font_family())
        .text_color(Theme::text())
        .child(label)
}

fn sim_kv_field(label: String, control: impl IntoElement, width: f32) -> Div {
    div()
        .w(px(Theme::scaled(width)))
        .flex()
        .flex_col()
        .gap(px(Theme::scaled(4.0)))
        .child(
            div()
                .text_size(px(Theme::font_size() * 0.88))
                .text_color(Theme::text_dim())
                .child(label),
        )
        .child(control)
}

fn sim_mono_line(line: String, tone: Hsla) -> Div {
    div()
        .whitespace_normal()
        .font_family(Theme::editor_font_family())
        .text_size(px(Theme::font_size() * 0.92))
        .text_color(tone)
        .child(line)
}

fn sim_badge_row(kind: SimBadgeKind, body: String, tone: Hsla) -> Div {
    let prefix = badge_label(kind);
    div()
        .flex()
        .flex_row()
        .gap(px(Theme::scaled(6.0)))
        .child(
            div()
                .font_family(Theme::editor_font_family())
                .text_color(tone)
                .child(prefix),
        )
        .child(
            div()
                .whitespace_normal()
                .text_color(Theme::text())
                .child(body),
        )
}

fn sim_banner_strip(kind: SimBadgeKind, body: String, tone: Hsla) -> Div {
    let prefix = badge_label(kind);
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(Theme::scaled(8.0)))
        .px(px(Theme::scaled(12.0)))
        .py(px(Theme::scaled(6.0)))
        .border_t_1()
        .border_color(Theme::border())
        .bg(Theme::bg())
        .child(
            div()
                .font_family(Theme::editor_font_family())
                .text_color(tone)
                .child(prefix),
        )
        .child(
            div()
                .whitespace_normal()
                .text_color(Theme::text())
                .child(body),
        )
}

impl Drop for SecuritySimulatorView {
    fn drop(&mut self) {
        // Closing the tab must not leave discovery or a probe running
        // against the live database.
        self.cancel_background_work();
    }
}

/// Result of a background snapshot save, ready for the UI thread.
#[cfg(not(target_arch = "wasm32"))]
struct SaveOutcome {
    message: DisplayMessage,
    key_corrupted: bool,
}

#[cfg(not(target_arch = "wasm32"))]
fn save_snapshot_blocking(
    snap: &sqlly_services::security_simulator::SecuritySnapshot,
) -> SaveOutcome {
    use sqlly_services::security_simulator::store::SnapshotStoreError;
    let Some(store) =
        sqlly_services::security_simulator::EncryptedSnapshotStore::default_user_store()
    else {
        return SaveOutcome {
            message: localization::deferred_text(
                "security_simulator.feedback.local_dir_unavailable",
            ),
            key_corrupted: false,
        };
    };
    match store.save(snap) {
        Ok((path, _manifest)) => SaveOutcome {
            message: localization::deferred(
                "security_simulator.feedback.snapshot_saved",
                &[("path", path.display().to_string())],
            ),
            key_corrupted: false,
        },
        Err(e) => SaveOutcome {
            key_corrupted: e == SnapshotStoreError::KeyCorrupted,
            message: labels::store_error_message(&e),
        },
    }
}

async fn discover_on_background(
    services: Services,
    profile: ConnectionProfile,
    cancel: CancelToken,
) -> Result<sqlly_services::security_simulator::SecuritySnapshot, DisplayMessage> {
    let adapter = adapter_for(profile.database_type);
    let scope = DiscoveryScope::for_profile(&profile);
    #[cfg(not(target_arch = "wasm32"))]
    {
        Ok(crate::tokio_handle().block_on(adapter.discover(
            &*services.queries,
            &profile,
            &scope,
            &cancel,
        )))
    }
    #[cfg(target_arch = "wasm32")]
    {
        crate::tokio_handle()
            .spawn(async move {
                adapter
                    .discover(&*services.queries, &profile, &scope, &cancel)
                    .await
            })
            .await
            .map_err(|_| {
                localization::deferred_text("security_simulator.errors.background_task_failed")
            })
    }
}

type ProbeOutcome = Result<
    Result<
        sqlly_services::security_simulator::ProbeExecutionResult,
        sqlly_services::security_simulator::ProbeError,
    >,
    DisplayMessage,
>;

#[allow(clippy::too_many_arguments)]
async fn probe_on_background(
    services: Services,
    profile: ConnectionProfile,
    snapshot: sqlly_services::security_simulator::SecuritySnapshot,
    request: sqlly_services::security_simulator::AccessRequest,
    kind: ProbeKind,
    approval: ProbeApproval,
    bridge_policy: Option<BridgeProbePolicy>,
    cancel: CancelToken,
) -> ProbeOutcome {
    let adapter = adapter_for(profile.database_type);
    #[cfg(not(target_arch = "wasm32"))]
    {
        Ok(crate::tokio_handle().block_on(execute_authorized_probe(
            adapter.as_ref(),
            &*services.queries,
            &profile,
            &snapshot,
            &request,
            kind,
            &approval,
            bridge_policy.as_ref(),
            &cancel,
        )))
    }
    #[cfg(target_arch = "wasm32")]
    {
        crate::tokio_handle()
            .spawn(async move {
                execute_authorized_probe(
                    adapter.as_ref(),
                    &*services.queries,
                    &profile,
                    &snapshot,
                    &request,
                    kind,
                    &approval,
                    bridge_policy.as_ref(),
                    &cancel,
                )
                .await
            })
            .await
            .map_err(|_| {
                localization::deferred_text("security_simulator.errors.background_task_failed")
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn section_cycling_covers_all_seven_workbench_surfaces() {
        let mut cur = SimSection::Dashboard;
        for expected in [
            SimSection::Identities,
            SimSection::Matrix,
            SimSection::Explain,
            SimSection::WhatIf,
            SimSection::PolicyLab,
            SimSection::QueryInspector,
            SimSection::Dashboard,
        ] {
            cur = cur.next();
            assert_eq!(cur, expected);
        }
        assert_eq!(SimSection::Dashboard.prev(), SimSection::QueryInspector);
    }

    #[test]
    fn model_demo_fixture_evaluates_matrix_what_if_policy_lab_and_query_inspector() {
        let mut m = SecuritySimulatorModel::new(DatabaseType::SqlServer);
        assert_eq!(m.load_state, SimLoadState::Empty);
        m.load_demo_fixture();
        assert_eq!(m.load_state, SimLoadState::Ready);
        let counts = m.dashboard_counts();
        assert!(counts.principals >= 3);

        let (_, rows) = m.refresh_matrix_window().expect("matrix window");
        assert!(!rows.is_empty());
        m.select_matrix_cell(0, 1);
        assert!(m.selected_matrix_decision.is_some());

        m.generate_default_tenant_suite();
        assert!(!m.scenario_results.is_empty());

        m.query_sql = "SELECT Salary FROM HR.Payroll WHERE TenantId = 't1'".to_string();
        m.run_query_inspection();
        assert!(m.query_report.is_some());

        m.stage_change(HypotheticalChange::DenyPrivilege {
            subject: NativeId::new(&m.explain_principal),
            resource: NativeId::new(&m.explain_resource),
            action: NativeAction::new("SELECT"),
            columns: Vec::new(),
        });
        let report = m.what_if_job().expect("what-if job").run();
        assert!(!report.entries.is_empty());
        let script = m.render_staged_change_script().replace("\r\n", "\n");
        assert!(script.contains("DENY SELECT"));
    }

    #[gpui::test]
    fn security_simulator_view_mounts_renders_and_switches_sections(cx: &mut gpui::TestAppContext) {
        let window = cx.add_window(|window, cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
            crate::theme::sync_component_theme(cx);
            let sim = cx.new(|cx| {
                let mut v = SecuritySimulatorView::new(
                    None,
                    false,
                    Some("SELECT Salary FROM HR.Payroll".to_string()),
                    window,
                    cx,
                );
                v.load_demo(cx);
                v
            });
            gpui_component::Root::new(sim, window, cx)
        });

        window
            .update(cx, |root, window, cx| {
                let any_view = root.view().clone();
                let view = any_view
                    .downcast::<SecuritySimulatorView>()
                    .expect("SecuritySimulatorView inside Root");
                view.update(cx, |sim, cx| {
                    assert_eq!(sim.model.section, SimSection::QueryInspector);
                    assert!(sim.model.query_report.is_some());
                    sim.model.section = SimSection::Matrix;
                    sim.matrix_dirty = true;
                    cx.notify();
                });
                let _ = root.render(window, cx);
                view.update(cx, |sim, cx| {
                    sim.rebuild_matrix_grid_if_needed(cx);
                    assert!(sim.matrix_grid.is_some());
                });
            })
            .expect("window update");
    }

    fn mount(
        cx: &mut gpui::TestAppContext,
        setup: impl FnOnce(&mut SecuritySimulatorView, &mut Context<SecuritySimulatorView>) + 'static,
    ) -> (
        gpui::WindowHandle<gpui_component::Root>,
        Entity<SecuritySimulatorView>,
    ) {
        let window = cx.add_window(|window, cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
            crate::theme::sync_component_theme(cx);
            let sim = cx.new(|cx| {
                let mut v = SecuritySimulatorView::new(None, false, None, window, cx);
                setup(&mut v, cx);
                v
            });
            gpui_component::Root::new(sim, window, cx)
        });
        let view = window
            .update(cx, |root, _, _| {
                root.view()
                    .clone()
                    .downcast::<SecuritySimulatorView>()
                    .expect("SecuritySimulatorView inside Root")
            })
            .expect("window");
        (window, view)
    }

    #[gpui::test]
    fn capture_without_a_connection_never_substitutes_demo_data(cx: &mut gpui::TestAppContext) {
        let (_window, view) = mount(cx, |v, cx| v.capture_snapshot(cx));
        view.update(cx, |sim, _| {
            assert!(
                sim.model.snapshot.is_none(),
                "no demo data behind the user's back"
            );
            assert!(!sim.model.is_demo);
            assert_eq!(sim.model.load_state, SimLoadState::Empty);
            assert_eq!(
                sim.model.status_feedback.as_ref().and_then(|m| m.key()),
                Some("security_simulator.feedback.capture_requires_connection")
            );
        });
    }

    #[gpui::test]
    fn late_capture_results_after_cancel_are_discarded(cx: &mut gpui::TestAppContext) {
        let (_window, view) = mount(cx, |_, _| {});
        view.update(cx, |sim, cx| {
            // Simulate a capture in flight, then cancel it.
            sim.capture_generation = 1;
            sim.cancel_token = Some(CancelToken::new());
            sim.model.load_state = SimLoadState::Loading;
            let token = sim.cancel_token.clone().expect("token");
            sim.cancel_capture(cx);
            assert!(token.is_cancelled());
            assert_eq!(sim.model.load_state, SimLoadState::Empty);

            // The partial snapshot discovery returned after the cancel.
            let partial =
                sqlly_services::security_simulator::demo_snapshot_for(DatabaseType::Postgres);
            sim.finish_capture(1, None, Ok(partial), cx);
            assert!(
                sim.model.snapshot.is_none(),
                "cancelled capture must not apply"
            );
            assert_eq!(sim.model.load_state, SimLoadState::Empty);
        });
    }

    #[gpui::test]
    fn failed_capture_shows_an_error_instead_of_spinning(cx: &mut gpui::TestAppContext) {
        let (_window, view) = mount(cx, |_, _| {});
        view.update(cx, |sim, cx| {
            sim.capture_generation = 3;
            sim.model.load_state = SimLoadState::Loading;
            let msg = crate::localization::deferred_text(
                "security_simulator.errors.background_task_failed",
            );
            sim.finish_capture(3, None, Err(msg.clone()), cx);
            assert_eq!(sim.model.load_state, SimLoadState::Error(msg));
        });
    }

    #[gpui::test]
    fn dropping_the_view_cancels_running_work(cx: &mut gpui::TestAppContext) {
        let capture = CancelToken::new();
        let probe = CancelToken::new();
        let (capture_c, probe_c) = (capture.clone(), probe.clone());
        // Hold no strong handle: closing the window must release the view.
        let (window, _) = mount(cx, move |v, _| {
            v.cancel_token = Some(capture_c);
            v.probe_cancel = Some(probe_c);
        });
        window
            .update(cx, |_, window, _| window.remove_window())
            .expect("close window");
        cx.run_until_parked();
        assert!(
            capture.is_cancelled(),
            "discovery must stop when the tab closes"
        );
        assert!(
            probe.is_cancelled(),
            "a live probe must stop when the tab closes"
        );
    }

    #[gpui::test]
    fn demo_data_is_labelled_and_cannot_be_saved_or_probed(cx: &mut gpui::TestAppContext) {
        let (window, view) = mount(cx, |v, cx| v.load_demo(cx));
        view.update(cx, |sim, cx| {
            assert!(sim.model.is_demo);
            sim.save_encrypted_snapshot(cx);
            assert!(!sim.snapshot_io_in_flight, "demo fixture is not a baseline");
            sim.run_live_probe(ProbeKind::NativePermissionCheck, cx);
            assert!(!sim.probe_in_flight);
        });
        // Every panel renders with the demo snapshot loaded.
        for section in SimSection::ALL {
            view.update(cx, |sim, cx| sim.select_section(section, cx));
            window
                .update(cx, |root, window, cx| {
                    let _ = root.render(window, cx);
                })
                .expect("render");
        }
    }

    #[gpui::test]
    fn staged_changes_compute_in_the_background(cx: &mut gpui::TestAppContext) {
        let (_window, view) = mount(cx, |v, cx| v.load_demo(cx));
        view.update(cx, |sim, cx| {
            let change = HypotheticalChange::DenyPrivilege {
                subject: NativeId::new(&sim.model.explain_principal),
                resource: NativeId::new(&sim.model.explain_resource),
                action: NativeAction::new("SELECT"),
                columns: Vec::new(),
            };
            sim.stage_and_schedule(change, cx);
            assert!(sim.model.what_if_computing);
        });
        cx.run_until_parked();
        view.update(cx, |sim, _| {
            assert!(!sim.model.what_if_computing);
            assert!(sim.model.comparison_report.is_some());
        });
    }
}
