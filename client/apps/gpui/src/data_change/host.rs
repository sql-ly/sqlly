//! The workbench's side of the Data Change window: where it opens, and the
//! gates a run passes. Mounted from `app/mod.rs`, because the gates and the
//! production unlock are private to the workbench.
//!
//! An approved request satisfies the "approved changes only" setting and
//! nothing else. Every other control is asked here in the same way as for a
//! statement run from the editor, when the run starts.

use std::sync::Arc;

use sqlly_intel::query::safety::Instant;
use sqlly_services::data_change::{ChangeStore, check_write_policy};

use super::execute::{ExecuteOrigin, RunGateDecision, run_gate_decision};
use super::*;
use crate::data_change::{Ask, DataChangeEvent, DataChangeView, Task};
use crate::localization::{deferred, deferred_text};
use crate::mutation_review::{apply_inherited_execution_policy, apply_read_only_unlock};

/// What the gates say about a run right now.
enum Gate {
    Open,
    Ask(Ask),
    Refuse(sqlly_core::DisplayMessage),
}

impl AppView {
    pub(super) fn handle_data_change(
        &mut self,
        _action: &DataChange,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_data_change(None, window, cx);
    }

    /// Opens the window on the active tab's connection, with the statement to
    /// change if there is one.
    pub(super) fn open_data_change(
        &mut self,
        sql: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let store = Arc::new(ChangeStore::open_default());
        self.open_data_change_with(store, sql, window, cx);
    }

    pub(super) fn open_data_change_with(
        &mut self,
        store: Arc<ChangeStore>,
        sql: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let profile = self.data_change_profile();
        let view = match &self.overlays.data_change_window {
            Some(view) => view.clone(),
            None => {
                let view = cx.new(|cx| DataChangeView::new(store, profile.clone(), window, cx));
                cx.subscribe(&view, Self::handle_data_change_event).detach();
                self.overlays.data_change_window = Some(view.clone());
                view
            }
        };
        if let Some(sql) = sql {
            view.update(cx, |view, cx| view.use_statement(&sql, profile, window, cx));
        }
        // The palette hands focus back to the editor on its next draw, which
        // would put typing into the script behind this window.
        for tab in &self.tabs {
            tab.editor
                .update(cx, |editor, _| editor.abandon_focus_request());
        }
        let focus = view.focus_handle(cx);
        window.focus(&focus, cx);
        self.sync_data_change_policy(cx);
        cx.notify();
    }

    /// The connection and database the active tab runs on. A tab pinned to a
    /// connection that is gone has none.
    fn data_change_profile(&self) -> Option<ConnectionProfile> {
        let Some(target) = self
            .tabs
            .get(self.active_tab)
            .and_then(|tab| tab.connection_target.as_ref())
        else {
            return self.active_profile.clone();
        };
        let mut profile = ConnectionStore::global().get(target.profile_id)?;
        if target.database.is_some() {
            profile.database = target.database.clone();
        }
        Some(profile)
    }

    fn handle_data_change_event(
        &mut self,
        view: Entity<DataChangeView>,
        event: &DataChangeEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            DataChangeEvent::Wanted {
                task: Task::Run,
                ticket,
            } => self.check_data_change_run(view, *ticket, cx),
            DataChangeEvent::Wanted { ticket, .. } => {
                self.sign_in_for_data_change(view, *ticket, cx, |_, view, ticket, profile, cx| {
                    view.update(cx, |view, cx| view.begin(ticket, profile, cx));
                });
            }
            // Everything is asked again: the unlock may have run out while
            // the confirmation was on screen.
            DataChangeEvent::Confirmed { ticket } => {
                self.check_data_change_run(view, *ticket, cx);
            }
            DataChangeEvent::PolicyNeeded => self.sync_data_change_policy(cx),
            DataChangeEvent::Close => {
                self.overlays.data_change_window = None;
                self.restore_editor_focus(cx);
                cx.notify();
            }
        }
    }

    /// The chosen connection signed in, or a refusal in the window. `then`
    /// never runs when signing in fails.
    fn sign_in_for_data_change(
        &mut self,
        view: Entity<DataChangeView>,
        ticket: u64,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, Entity<DataChangeView>, u64, ConnectionProfile, &mut Context<Self>)
        + 'static,
    ) {
        let Some(profile) = view.read(cx).current_profile() else {
            Self::refuse_data_change(
                &view,
                ticket,
                deferred_text("data_change.errors.connection_gone"),
                cx,
            );
            return;
        };
        // Dropped unsent when signing in fails or is given up.
        let (signed_in, answer) = tokio::sync::oneshot::channel::<()>();
        let waiting = view.downgrade();
        cx.spawn(async move |_this, cx| {
            if answer.await.is_err() {
                waiting
                    .update(cx, |view, cx| {
                        view.refuse(ticket, deferred_text("data_change.errors.sign_in"), cx)
                    })
                    .ok();
            }
        })
        .detach();
        self.with_entra_sql_token(profile, cx, move |app, profile, cx| {
            let _ = signed_in.send(());
            then(app, view, ticket, profile, cx);
        });
    }

    fn refuse_data_change(
        view: &Entity<DataChangeView>,
        ticket: u64,
        message: sqlly_core::DisplayMessage,
        cx: &mut Context<Self>,
    ) {
        view.update(cx, |view, cx| view.refuse(ticket, message, cx));
    }

    /// `profile` with the policy an editor run would have at this moment.
    fn data_change_policy(&self, mut profile: ConnectionProfile) -> ConnectionProfile {
        let now = Instant::now();
        let id = profile.id.0.to_string();
        apply_read_only_unlock(&mut profile, self.read_only_unlocks.get(&id), now);
        let unlock = self.production_unlock(&profile);
        apply_inherited_execution_policy(&mut profile, ConnectionStore::global(), unlock, now);
        profile
    }

    /// Tells the window whether its connection accepts writes, so it can say
    /// why not before the Run button is pressed. The run checks again.
    pub(super) fn sync_data_change_policy(&mut self, cx: &mut Context<Self>) {
        let Some(view) = self.overlays.data_change_window.clone() else {
            return;
        };
        let block = view.read(cx).current_profile().and_then(|profile| {
            check_write_policy(&self.data_change_policy(profile))
                .err()
                .map(|error| error.0)
        });
        view.update(cx, |view, cx| {
            view.set_policy_block(block, cx);
            view.sync_masks(cx);
        });
    }

    fn data_change_gate(
        &self,
        view: &Entity<DataChangeView>,
        tenant_block: Option<&str>,
        cx: &App,
    ) -> Gate {
        let view = view.read(cx);
        let (Some(sql), Some(profile)) = (view.run_sql(), view.current_profile()) else {
            return Gate::Refuse(deferred_text("data_change.errors.connection_gone"));
        };
        let decision = run_gate_decision(
            &sql,
            &ExecuteOrigin::UserRun,
            "",
            None,
            Some(&profile),
            tenant_block,
            ConnectionStore::global(),
            self.production_unlock(&profile),
            Instant::now(),
        );
        match decision {
            RunGateDecision::Proceed => {}
            RunGateDecision::ConfirmMutation {
                bottom_line,
                has_unbounded,
                ai_review_required,
                production,
                redis_wholesale: _,
            } => {
                let place = own_connection::place_on(&profile);
                if let Err(error) = check_write_policy(&self.data_change_policy(profile)) {
                    return Gate::Refuse(error.0);
                }
                return Gate::Ask(Ask {
                    bottom_line,
                    unbounded: has_unbounded,
                    production,
                    place,
                    ai_required: ai_review_required,
                });
            }
            RunGateDecision::BlockProductionReadOnly { message }
            | RunGateDecision::BlockTenant { message } => {
                return Gate::Refuse(sqlly_core::DisplayMessage::raw(message));
            }
            RunGateDecision::BlockedPendingReview | RunGateDecision::BlockAutoRefresh => {
                return Gate::Refuse(deferred_text("data_change.errors.blocked"));
            }
        }
        match check_write_policy(&self.data_change_policy(profile)) {
            Ok(()) => Gate::Open,
            Err(error) => Gate::Refuse(error.0),
        }
    }

    /// First gate: required tenant scoping. The editor reads it from its own
    /// validation; a request has no editor, so the statement is validated
    /// here by the same service.
    fn check_data_change_run(
        &mut self,
        view: Entity<DataChangeView>,
        ticket: u64,
        cx: &mut Context<Self>,
    ) {
        let subject = {
            let view = view.read(cx);
            view.current_profile().zip(view.run_sql())
        };
        let Some((profile, sql)) = subject else {
            Self::refuse_data_change(
                &view,
                ticket,
                deferred_text("data_change.errors.connection_gone"),
                cx,
            );
            return;
        };
        if !crate::tenant_scoping::policy_for(&profile).fail_closed {
            self.gate_data_change(view, ticket, None, cx);
            return;
        }
        let services = self.services_for_profile(&profile);
        let dialect = profile.database_type.family();
        crate::tool_dialog::run_async_service(
            cx,
            async move {
                let checked = services.catalog.validate_sql(&profile, &sql, dialect).await;
                (checked.map_err(|error| error.to_string()), profile, sql)
            },
            move |app: &mut Self, (checked, profile, sql), cx| match checked {
                Ok(result) => {
                    let block = crate::tenant_scoping::execute_block_for_fail_closed(
                        &profile,
                        &super::validation::map_validation_result(&result, &sql),
                    );
                    app.gate_data_change(view, ticket, block, cx);
                }
                Err(error) => Self::refuse_data_change(
                    &view,
                    ticket,
                    deferred("data_change.errors.tenant_check", &[("error", &error)]),
                    cx,
                ),
            },
        );
    }

    /// The gates of an editor run, then signing in, then the gates once more:
    /// signing in can take minutes.
    fn gate_data_change(
        &mut self,
        view: Entity<DataChangeView>,
        ticket: u64,
        tenant_block: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if view.read(cx).waiting(ticket) != Some(Task::Run)
            || !self.pass_data_change_gate(&view, ticket, tenant_block.as_deref(), cx)
        {
            return;
        }
        self.sign_in_for_data_change(view, ticket, cx, move |app, view, ticket, profile, cx| {
            if view.read(cx).waiting(ticket) != Some(Task::Run)
                || !app.pass_data_change_gate(&view, ticket, tenant_block.as_deref(), cx)
            {
                return;
            }
            let Some(now) = view.read(cx).current_profile() else {
                return;
            };
            let policy = app.data_change_policy(now);
            let mut profile = profile;
            profile.block_all_but_select = policy.block_all_but_select;
            profile.require_approved_changes = policy.require_approved_changes;
            profile.auto_wrap_rollback = policy.auto_wrap_rollback;
            view.update(cx, |view, cx| view.begin(ticket, profile, cx));
        });
    }

    /// Whether the run may go on. Otherwise the window shows the refusal or
    /// the question.
    fn pass_data_change_gate(
        &mut self,
        view: &Entity<DataChangeView>,
        ticket: u64,
        tenant_block: Option<&str>,
        cx: &mut Context<Self>,
    ) -> bool {
        match self.data_change_gate(view, tenant_block, cx) {
            Gate::Open => true,
            Gate::Refuse(message) => {
                Self::refuse_data_change(view, ticket, message, cx);
                false
            }
            Gate::Ask(ask) => {
                if view.read(cx).confirmation_covers(ticket, &ask) {
                    return true;
                }
                let ai_required = ask.ai_required;
                view.update(cx, |view, cx| view.ask(ticket, ask, cx));
                if ai_required {
                    self.review_data_change(view.clone(), ticket, cx);
                }
                false
            }
        }
    }

    fn review_data_change(
        &mut self,
        view: Entity<DataChangeView>,
        ticket: u64,
        cx: &mut Context<Self>,
    ) {
        let Some(sql) = view.read(cx).run_sql() else {
            return;
        };
        let model = self.ai_summary_model.clone();
        crate::tool_dialog::run_async_service(
            cx,
            async move {
                crate::ai_review::generate_review(
                    &crate::query_ai_summary::local_runtime_base_url(),
                    &model,
                    &sql,
                )
                .await
            },
            move |_app: &mut Self, result, cx| {
                view.update(cx, |view, cx| view.ai_answered(ticket, result, cx));
            },
        );
    }
}

#[cfg(test)]
mod host_tests;
