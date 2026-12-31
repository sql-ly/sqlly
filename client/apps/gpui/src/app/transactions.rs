use super::*;
use sqlly_core::connection::{ConnectionProvenance, ConnectionRoute};
#[cfg(not(target_arch = "wasm32"))]
use sqlly_services::query::{ManualTxState, TransactionEnd, TransactionEnded, transaction_session};

/// How long closing a window waits for the answer to a COMMIT before it asks.
#[cfg(not(target_arch = "wasm32"))]
const COMMIT_PATIENCE: Duration = Duration::from_secs(3);

/// The browser build runs each statement on its own, and so does the host of a
/// proxied connection: nothing there keeps a tab's transaction open.
fn keeps_transactions(profile: &ConnectionProfile) -> crate::capabilities::Capability {
    if cfg!(target_arch = "wasm32") || profile.provenance == ConnectionProvenance::Proxied {
        return crate::capabilities::Capability::Unavailable(
            "shell.transactions.manual_browser_unavailable",
        );
    }
    crate::capabilities::Capability::Available
}

/// Pure decision fold for manual-mode availability (unit-tested). Reasons
/// are catalog keys, rendered by [`crate::capabilities::Capability::reason`].
pub(crate) fn manual_mode_decision(
    cap: crate::capabilities::Capability,
    effective_select_only: bool,
    forced_wrap: bool,
    via_relay: bool,
) -> crate::capabilities::Capability {
    if via_relay {
        return crate::capabilities::Capability::Unavailable(
            "shell.transactions.manual_relay_unavailable",
        );
    }
    if !cap.is_available() {
        return cap;
    }
    if forced_wrap {
        return crate::capabilities::Capability::Unavailable("shell.transactions.forced_rollback");
    }
    if effective_select_only {
        return crate::capabilities::Capability::Unavailable("shell.transactions.select_only");
    }
    crate::capabilities::Capability::Available
}

/// What a statement in manual mode has to do about the tab's transaction.
#[cfg(not(target_arch = "wasm32"))]
enum ManualTxForRun {
    Open,
    Begin,
    Refuse(String),
}

/// The transaction of the tab has its own message, about its changes; here it
/// is only about the statement.
#[cfg(not(target_arch = "wasm32"))]
fn unstopped(run: &sqlly_services::query::Unstopped) -> String {
    let connection = [("connection", &run.connection)];
    if run.in_transaction {
        crate::localization::format("shell.transactions.unstopped_in_transaction", &connection)
    } else {
        crate::localization::format("shell.transactions.unstopped", &connection)
    }
}

/// A transaction the tab still knows about, but the server does not.
#[cfg(not(target_arch = "wasm32"))]
fn is_gone(state: Option<ManualTxState>) -> bool {
    matches!(state, None | Some(ManualTxState::Lost))
}

/// Whether the user ended the transaction with a statement of their own.
pub(super) fn is_transaction_control(sql: &str) -> bool {
    use sqlly_lang::seclex::{LexEngine, strip_leading_trivia};
    let mut parts = sql
        .split(';')
        .map(|part| strip_leading_trivia(part, LexEngine::MySql).trim())
        .filter(|part| !part.is_empty())
        .peekable();
    parts.peek().is_some()
        && parts.all(|part| {
            let first = part.split(|c: char| !c.is_ascii_alphabetic()).next();
            ["commit", "rollback", "end", "abort", "begin", "start"]
                .iter()
                .any(|word| first.is_some_and(|first| first.eq_ignore_ascii_case(word)))
        })
}

impl AppView {
    /// The state of the tab's transaction on the connection it was begun on.
    #[cfg(not(target_arch = "wasm32"))]
    fn manual_tx_state(&self, tab_idx: usize) -> Option<ManualTxState> {
        let tab = self.tabs.get(tab_idx)?;
        let tx = tab.manual_tx.as_ref()?;
        self.services_for_profile(&tx.profile)
            .queries
            .manual_transaction_state(&tx.profile, &tx.session)
    }

    /// The session a statement of this tab runs in. In manual mode without a
    /// transaction it is one that does not exist: the services refuse it, and
    /// nothing is committed by accident.
    pub(super) fn tab_session(tab: &crate::tabs::QueryTab) -> String {
        #[cfg(not(target_arch = "wasm32"))]
        if tab.transaction_mode == crate::tabs::TransactionMode::Manual {
            return tab
                .manual_tx
                .as_ref()
                .map_or_else(|| transaction_session(&tab.id), |tx| tx.session.clone());
        }
        tab.id.clone()
    }

    /// Brings the tab's view of its transaction up to date with the services,
    /// and tells the user when a run has ended it.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn refresh_manual_tx(
        &mut self,
        tab_idx: usize,
        just_ran: bool,
        cx: &mut Context<Self>,
    ) {
        if self
            .tabs
            .get(tab_idx)
            .is_some_and(|tab| tab.manual_tx_ending.is_some())
        {
            return;
        }
        let Some(state) = self.manual_tx_state(tab_idx) else {
            if let Some(tx) = self
                .tabs
                .get_mut(tab_idx)
                .and_then(|t| t.manual_tx.as_mut())
            {
                tx.lost = true;
                tx.quit_guard = None;
            }
            return;
        };
        let notes = self.tabs[tab_idx].manual_tx.as_ref().map(|tx| {
            self.services_for_profile(&tx.profile)
                .queries
                .manual_transaction_notes(&tx.profile, &tx.session)
        });
        let starting = !self.tabs[tab_idx].starting_runs.is_empty();
        let (Some(notes), Some(tx)) = (notes, self.tabs[tab_idx].manual_tx.as_mut()) else {
            return;
        };
        match state {
            ManualTxState::Open { statements } => tx.statements = statements,
            // The run is over, its session is just not back yet.
            ManualTxState::Busy { statements } => {
                tx.statements = statements.saturating_add(u32::from(just_ran));
            }
            ManualTxState::Lost => {}
        }
        tx.lost = state == ManualTxState::Lost;
        tx.maybe_saved = notes.maybe_saved;
        tx.uncounted = notes.uncounted;
        let renewed = notes.renewals > tx.renewals && !tx.ended_by_user;
        tx.renewals = notes.renewals;
        let doubtful = notes.doubts > tx.doubts;
        tx.doubts = notes.doubts;
        // The first statement counts once it is over.
        let busy = matches!(state, ManualTxState::Busy { .. });
        if !tx.dirty() && !starting && !(busy && !just_ran) {
            tx.quit_guard = None;
        } else if tx.quit_guard.is_none() {
            let work = crate::quit_question::Work::OpenTransaction;
            tx.quit_guard = Some(crate::quit_question::begin(work, cx));
        }
        let engine = tx.profile.database_type;
        let told = [
            renewed.then(|| ended_by_run(engine)),
            doubtful.then(|| crate::localization::text("shell.transactions.maybe_ended")),
        ];
        for text in told.into_iter().flatten() {
            Self::warn_beside_buttons(text, cx);
        }
    }

    /// Tells of a cancelled statement that may still be running on the server.
    /// "Cancelled" has long been shown by then.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn warn_of_unstopped_statements(cx: &mut gpui::App) {
        let mut runs = sqlly_services::query::unstopped_statements();
        cx.spawn(async move |cx| {
            use tokio::sync::broadcast::error::RecvError;
            loop {
                let run = match runs.recv().await {
                    Ok(run) => run,
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => return,
                };
                let note = gpui_component::notification::Notification::warning(unstopped(&run))
                    .placement(gpui::Anchor::BottomRight);
                cx.update(|cx| {
                    Self::update_active_app_view(cx, |_view, window, cx| {
                        use gpui_component::WindowExt as _;
                        window.push_notification(note, cx);
                    });
                });
            }
        })
        .detach();
    }

    /// A warning about a tab's transaction. In the corner where the others
    /// appear it would cover Commit and Rollback, just when they are needed.
    #[cfg(not(target_arch = "wasm32"))]
    fn warn_beside_buttons(text: String, cx: &mut Context<Self>) {
        let note = gpui_component::notification::Notification::warning(text)
            .placement(gpui::Anchor::BottomRight);
        Self::toast_update_outcome(note, cx);
    }

    /// Whether changes in a manual transaction of this window are pending. A
    /// ROLLBACK on its way discards them, answered or not.
    pub(super) fn has_pending_transactions(&self) -> bool {
        self.tabs.iter().enumerate().any(|(tab_idx, tab)| {
            tab.manual_tx_ending.is_none()
                && tab
                    .manual_tx
                    .as_ref()
                    .is_some_and(|tx| tx.dirty() || (!tx.lost && self.statement_runs(tab_idx)))
        })
    }

    /// Whether a statement of the tab is on its way or running, in a cell of
    /// its notebook as well if that is in the tab's transaction.
    fn statement_runs(&self, tab_idx: usize) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        let in_transaction = matches!(
            self.manual_tx_state(tab_idx),
            Some(ManualTxState::Busy { .. })
        );
        #[cfg(target_arch = "wasm32")]
        let in_transaction = false;
        in_transaction
            || self
                .tabs
                .get(tab_idx)
                .is_some_and(|tab| tab.query_running() || !tab.starting_runs.is_empty())
    }

    /// How long the server has not answered a COMMIT of this window, the
    /// latest one if there are more.
    #[cfg(not(target_arch = "wasm32"))]
    fn commit_unanswered_for(&self) -> Option<Duration> {
        self.tabs
            .iter()
            .filter_map(|tab| tab.manual_tx_ending)
            .filter(|(end, _)| *end == TransactionEnd::Commit)
            .map(|(_, since)| since.elapsed())
            .min()
    }

    pub(super) fn silent_rollback_all_tabs(&mut self, cx: &mut Context<Self>) {
        for tab_idx in 0..self.tabs.len() {
            self.silent_rollback_tab(tab_idx, cx);
        }
    }

    /// Whether the window can close now. With changes pending it asks first;
    /// otherwise its transactions end here, as no tab is left to end them.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn window_may_close(window: &mut Window, cx: &mut gpui::App) -> bool {
        Self::window_may_close_when(Self::QUITS_WITHOUT_WINDOWS, window, cx)
    }

    /// `quits` is whether the app ends with its last window. Closing that one
    /// then asks what Quit asks.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn window_may_close_when(
        quits: bool,
        window: &mut Window,
        cx: &mut gpui::App,
    ) -> bool {
        use gpui_component::WindowExt as _;
        let Some(view) = window
            .root::<gpui_component::Root>()
            .flatten()
            .and_then(|root| root.read(cx).view().clone().downcast::<Self>().ok())
        else {
            return true;
        };
        let unanswered = view.read(cx).commit_unanswered_for();
        if unanswered.is_some_and(|since| since < COMMIT_PATIENCE) {
            // Mostly over in a moment, and then there is nothing to ask.
            view.update(cx, |this, cx| {
                this.set_status(StatusLevel::Error, wait_for_statement());
                cx.notify();
            });
            return false;
        }
        let own = window.window_handle().window_id();
        let last = !cx.windows().iter().any(|other| other.window_id() != own);
        if quits && last && !view.read(cx).nothing_to_ask_before_quitting(cx) {
            window.defer(cx, move |window, cx| {
                view.update(cx, |this, cx| this.handle_quit(&Quit, window, cx));
            });
            return false;
        }
        let pending = view.read(cx).has_pending_transactions();
        if !pending && unanswered.is_none() {
            view.update(cx, |this, cx| this.silent_rollback_all_tabs(cx));
            return true;
        }
        if crate::quit_question::already_asked(cx) == Some(window.window_handle()) {
            window.activate_window();
            return false;
        }
        let open = crate::quit_question::asking(window.window_handle(), cx);
        window.defer(cx, move |window, cx| {
            window.open_alert_dialog(cx, move |dialog, _window, _cx| {
                let _open = &open;
                let view = view.downgrade();
                use crate::{
                    localization::text,
                    quit_question::{Question, Work},
                };
                let commit = Question::Work(Work::UnansweredCommit);
                let transaction = Question::Work(Work::OpenTransaction);
                let mut told = Vec::new();
                if unanswered.is_some() {
                    told.push(commit.description(""));
                }
                if pending {
                    told.push(text("shell.commands.transaction_close_description"));
                }
                let (title, confirm) = if unanswered.is_some() {
                    (commit.title(), text("shell.commands.commit_close_confirm"))
                } else {
                    (
                        transaction.title(),
                        text("shell.commands.transaction_close_confirm"),
                    )
                };
                dialog
                    .title(title)
                    .description(told.join("\n\n"))
                    .confirm()
                    .ok_text(confirm)
                    .cancel_text(transaction.wait())
                    .on_ok(move |_ev, window, cx| {
                        let _ = view.update(cx, |this, cx| this.silent_rollback_all_tabs(cx));
                        Self::window_is_closing(window, cx);
                        window.remove_window();
                        true
                    })
            });
        });
        false
    }

    /// Without this check, a statement for which the services know no
    /// transaction would run on another connection and be committed at once.
    #[cfg(not(target_arch = "wasm32"))]
    fn manual_tx_for_run(
        &mut self,
        tab_idx: usize,
        profile: &ConnectionProfile,
        cx: &mut Context<Self>,
    ) -> ManualTxForRun {
        // A second run would cancel the first, and with it the transaction.
        if self
            .tabs
            .get(tab_idx)
            .is_some_and(|tab| tab.manual_tx_changing || tab.query_running())
        {
            return ManualTxForRun::Refuse(wait_for_statement());
        }
        self.refresh_manual_tx(tab_idx, false, cx);
        let state = self.manual_tx_state(tab_idx);
        let here = self.tabs.get(tab_idx).and_then(|tab| {
            self.services_for_profile(profile)
                .queries
                .manual_transaction_state(profile, &tab.manual_tx.as_ref()?.session)
        });
        let Some(tx) = self
            .tabs
            .get_mut(tab_idx)
            .and_then(|tab| tab.manual_tx.as_mut())
        else {
            return ManualTxForRun::Begin;
        };
        if is_gone(state) {
            tx.lost = true;
            // Not silently in a new transaction, without the earlier changes.
            if tx.statements > 0 && !std::mem::replace(&mut tx.loss_told, true) {
                return ManualTxForRun::Refuse(if tx.maybe_saved {
                    lost_unsure()
                } else {
                    crate::localization::text("shell.transactions.lost_before_run")
                });
            }
            self.silent_rollback_tab(tab_idx, cx);
            return ManualTxForRun::Begin;
        }
        if is_gone(here) {
            return ManualTxForRun::Refuse(crate::localization::format(
                "shell.transactions.open_elsewhere",
                &[("place", &tx.place())],
            ));
        }
        ManualTxForRun::Open
    }

    pub(super) fn read_only_unlock_active(
        &self,
        profile_id: &uuid::Uuid,
        now: sqlly_intel::query::safety::Instant,
    ) -> bool {
        self.read_only_unlocks
            .get(&profile_id.to_string())
            .is_some_and(|u| u.is_active(now))
    }

    pub(super) fn manual_mode_availability(
        &self,
        _tab_idx: usize,
    ) -> crate::capabilities::Capability {
        let Some(profile) = self.active_profile.as_ref() else {
            return crate::capabilities::Capability::Unavailable(
                "shell.transactions.connect_manual",
            );
        };
        let kept = keeps_transactions(profile);
        if !kept.is_available() {
            return kept;
        }
        let db = profile.database_type;
        let cap = crate::capabilities::manual_transactions(db);
        let store = ConnectionStore::global();
        let now = sqlly_intel::query::safety::Instant::now();
        let safety = crate::mutation_review::SafetyFeatures::effective_for_profile(profile, store);
        let mut effective_select_only = profile.block_all_but_select;
        if !self.read_only_unlock_active(&profile.id.0, now) {
            effective_select_only |= safety.only_allow_select;
        }
        effective_select_only |= safety
            .production_guard()
            .forces_select_only(self.production_unlock(profile), now);
        let forced_wrap = safety.use_outer_transaction_rollback_scope;
        let via_relay = matches!(profile.route, ConnectionRoute::ViaRelay { .. });
        let decision = manual_mode_decision(cap, effective_select_only, forced_wrap, via_relay);
        // No unlock lifts this one, so it is checked apart from SELECT-only.
        if decision.is_available() && safety.require_approved_changes {
            return crate::capabilities::Capability::Unavailable("shell.approved_changes.refusal");
        }
        decision
    }

    pub(super) fn toggle_transaction_mode(&mut self, tab_idx: usize, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(tab_idx) else {
            return;
        };
        // Of a run that is not sent yet, the mode decides later whether it is
        // committed at once.
        let waits = tab.waiting_runs.iter().any(crate::tabs::WaitingRun::waits);
        if waits
            || tab.manual_tx_changing
            || (tab.manual_tx.is_some() && self.statement_runs(tab_idx))
        {
            self.set_status(StatusLevel::Error, wait_for_statement());
            cx.notify();
            return;
        }
        if tab.transaction_mode == crate::tabs::TransactionMode::Manual
            && tab.manual_tx.as_ref().is_some_and(|tx| tx.dirty())
        {
            self.pending.transaction_close = Some(PendingTransactionClose {
                tab_id: tab.id.clone(),
                tab_name: tab.name.clone(),
                statements: tab.manual_tx.as_ref().map(|tx| tx.statements).unwrap_or(0),
                reason: TransactionCloseReason::SwitchToAuto,
            });
            cx.notify();
            return;
        }
        match tab.transaction_mode {
            crate::tabs::TransactionMode::Auto => {
                if let Some(reason) = self.manual_mode_availability(tab_idx).reason() {
                    self.set_status(StatusLevel::Info, reason);
                    cx.notify();
                    return;
                }
                if let Some(tab) = self.tabs.get_mut(tab_idx) {
                    tab.set_transaction_mode(crate::tabs::TransactionMode::Manual, cx);
                }
                self.set_status(
                    StatusLevel::Info,
                    crate::localization::text("shell.transactions.manual_enabled"),
                );
            }
            crate::tabs::TransactionMode::Manual => {
                self.silent_rollback_tab(tab_idx, cx);
                if let Some(tab) = self.tabs.get_mut(tab_idx) {
                    tab.set_transaction_mode(crate::tabs::TransactionMode::Auto, cx);
                    tab.manual_tx = None;
                }
                self.set_status(
                    StatusLevel::Info,
                    crate::localization::text("shell.transactions.auto_enabled"),
                );
            }
        }
        cx.notify();
    }

    #[cfg_attr(target_arch = "wasm32", allow(unused_variables))]
    pub(super) fn run_with_manual_transaction_if_needed(
        &mut self,
        tab_idx: usize,
        profile: ConnectionProfile,
        results: &Entity<ResultsView>,
        by_person: bool,
        cx: &mut Context<Self>,
        on_ready: impl FnOnce(&mut Self, ConnectionProfile, &mut Context<Self>) + Send + 'static,
    ) {
        if let Some(reason) = keeps_transactions(&profile).reason() {
            self.set_status(StatusLevel::Error, reason);
            cx.notify();
            return;
        }
        #[cfg(target_arch = "wasm32")]
        let _ = (tab_idx, by_person, on_ready);
        #[cfg(not(target_arch = "wasm32"))]
        {
            match self.manual_tx_for_run(tab_idx, &profile, cx) {
                ManualTxForRun::Open => {
                    on_ready(self, profile, cx);
                    return;
                }
                ManualTxForRun::Begin => {}
                ManualTxForRun::Refuse(message) => {
                    if by_person {
                        self.say_in_corner(message.clone(), cx);
                    }
                    self.set_status(StatusLevel::Error, message);
                    cx.notify();
                    return;
                }
            }
            let tab_id = self.tabs[tab_idx].id.clone();
            let profile_for_begin = profile.clone();
            let services = self.services_for_profile(&profile);
            let queries = services.queries.clone();
            let session = transaction_session(&tab_id);
            let begun = crate::tabs::ManualTxTabState::new(profile.clone(), session.clone());
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            // Its review was answered by this run. Left open, Cancel in it
            // would not reach the statement; Stop does.
            let reviewed = self.pending.mutation_review.as_ref();
            if reviewed.is_some_and(|review| review.tab_id == tab_id) {
                self.pending.mutation_review = None;
            }
            self.tabs[tab_idx].manual_tx_changing = true;
            self.tabs[tab_idx].beginning_run = Some(crate::tabs::BeginningRun {
                results: results.clone(),
                profile_id: profile.id.0,
                stop: stop.clone(),
            });
            let results = results.clone();
            let weak = cx.weak_entity();
            cx.spawn(async move |_this, cx| {
                let result = crate::tokio_handle()
                    .spawn(async move {
                        services
                            .queries
                            .begin_manual_transaction(&profile_for_begin, &session)
                            .await
                    })
                    .await;
                if weak.upgrade().is_none() {
                    // The window was closed while it was beginning.
                    queries.abandon_manual_transaction(&profile, &begun.session);
                    return;
                }
                let _ = weak.update(cx, |app, cx| {
                    if let Some(idx) = app.tab_index_by_id(&tab_id) {
                        app.tabs[idx].manual_tx_changing = false;
                        app.tabs[idx].beginning_run = None;
                    }
                    if stop.load(std::sync::atomic::Ordering::SeqCst) {
                        // Whoever stopped it was told so then.
                        if matches!(result, Ok(Ok(_))) {
                            queries.abandon_manual_transaction(&profile, &begun.session);
                        }
                        cx.notify();
                        return;
                    }
                    let failed = match result {
                        Ok(Ok(_state)) => {
                            // The tab was closed or moved while it was beginning.
                            if app.tab_index_by_id(&tab_id) != Some(tab_idx) {
                                queries.abandon_manual_transaction(&profile, &begun.session);
                                crate::localization::deferred_text(
                                    "shell.transactions.begin_failed",
                                )
                            } else {
                                app.tabs[tab_idx].manual_tx = Some(begun);
                                app.schedule_manual_tx_tick(cx);
                                on_ready(app, profile, cx);
                                return;
                            }
                        }
                        Ok(Err(e)) => e.message(),
                        Err(_) => {
                            crate::localization::deferred_text("shell.transactions.begin_failed")
                        }
                    };
                    app.set_status(StatusLevel::Error, crate::localization::message(&failed));
                    app.cell_did_not_begin(&tab_id, &results, failed, cx);
                    cx.notify();
                });
            })
            .detach();
        }
    }

    /// A notebook counts its cell as started when the transaction began to
    /// begin; now it hears that nothing was sent.
    pub(super) fn cell_did_not_begin(
        &mut self,
        tab_id: &str,
        results: &Entity<ResultsView>,
        reason: sqlly_core::DisplayMessage,
        cx: &mut Context<Self>,
    ) {
        #[cfg(not(target_arch = "wasm32"))]
        self.mcp_write_not_sent(tab_id, &crate::localization::message(&reason));
        let notebook = self
            .tab_index_by_id(tab_id)
            .and_then(|idx| self.tabs[idx].notebook.clone());
        let Some(notebook) = notebook else {
            return;
        };
        notebook.update(cx, |nb, cx| {
            if let Some(cell) = nb.cell_for_results(results) {
                let outcome = crate::notebook::view::DispatchOutcome::NotStarted(reason);
                nb.dispatch_result(&cell, outcome, cx);
            }
        });
    }

    /// A cell that was deleted while its sign-in is renewed or its
    /// transaction begins is not sent.
    pub(super) fn cell_removed(
        &mut self,
        tab_idx: usize,
        results: &Entity<ResultsView>,
        cx: &mut Context<Self>,
    ) {
        let stopped = self.tabs[tab_idx].stop_waiting_runs(|run| run.results == *results);
        #[cfg(not(target_arch = "wasm32"))]
        let stopped = {
            let run = self.tabs[tab_idx].beginning_run.as_ref();
            let begins = run.is_some_and(|run| run.results == *results);
            (begins && self.stop_beginning_run(tab_idx)) || stopped
        };
        if stopped {
            self.query_cancelled_status(cx);
        }
    }

    /// Whether the run into `results` goes on: on the server, or while its
    /// transaction is still beginning there.
    pub(super) fn is_under_way(
        &self,
        tab_idx: usize,
        results: &Entity<ResultsView>,
        cx: &gpui::App,
    ) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        let beginning = self
            .tabs
            .get(tab_idx)
            .and_then(|tab| tab.beginning_run.as_ref())
            .is_some_and(|run| run.results == *results);
        #[cfg(target_arch = "wasm32")]
        let beginning = false;
        let waiting = self.tabs.get(tab_idx).is_some_and(|tab| {
            let mut runs = tab.waiting_runs.iter();
            runs.any(|run| run.results == *results && run.waits())
        });
        waiting || beginning || results.read(cx).is_running()
    }

    /// Nothing is sent once the transaction has begun, which then ends.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn stop_beginning_run(&mut self, tab_idx: usize) -> bool {
        let run = self
            .tabs
            .get_mut(tab_idx)
            .and_then(|tab| tab.beginning_run.take());
        run.is_some_and(|run| !run.stop.swap(true, std::sync::atomic::Ordering::SeqCst))
    }

    pub(super) fn commit_transaction(&mut self, tab_idx: usize, cx: &mut Context<Self>) {
        #[cfg(not(target_arch = "wasm32"))]
        self.end_manual_transaction(tab_idx, TransactionEnd::Commit, None, cx);
        #[cfg(target_arch = "wasm32")]
        let _ = (tab_idx, cx);
    }

    pub(super) fn rollback_transaction(&mut self, tab_idx: usize, cx: &mut Context<Self>) {
        #[cfg(not(target_arch = "wasm32"))]
        self.end_manual_transaction(tab_idx, TransactionEnd::Rollback, None, cx);
        #[cfg(target_arch = "wasm32")]
        let _ = (tab_idx, cx);
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn end_manual_transaction(
        &mut self,
        tab_idx: usize,
        end: TransactionEnd,
        followup: Option<PendingTransactionClose>,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.get(tab_idx) else {
            return;
        };
        if tab.manual_tx_changing || tab.query_running() {
            self.set_status(StatusLevel::Error, wait_for_statement());
            cx.notify();
            return;
        }
        if end == TransactionEnd::Commit {
            let store = ConnectionStore::global();
            let now = sqlly_intel::query::safety::Instant::now();
            if let Some(profile) = tab.manual_tx.as_ref().map(|tx| &*tx.profile) {
                let safety =
                    crate::mutation_review::SafetyFeatures::effective_for_profile(profile, store);
                if safety.require_approved_changes {
                    self.set_status(
                        StatusLevel::Error,
                        crate::mutation_review::approved_changes_refusal(),
                    );
                    cx.notify();
                    return;
                }
                if safety
                    .production_guard()
                    .forces_select_only(self.production_unlock(profile), now)
                {
                    let says = if super::own_connection::is_saved_for_elsewhere(profile) {
                        crate::localization::format(
                            "shell.transactions.production_commit_edited",
                            &[("name", &profile.name)],
                        )
                    } else {
                        crate::localization::text("shell.transactions.production_commit_locked")
                    };
                    self.set_status(StatusLevel::Error, says);
                    cx.notify();
                    return;
                }
            }
        }
        let Some(tx) = tab.manual_tx.as_ref() else {
            return;
        };
        let profile = (*tx.profile).clone();
        let statements = (!tx.uncounted).then_some(tx.statements);
        let renewed = tx.renewals > 0;
        let tab_id = tab.id.clone();
        let session = tx.session.clone();
        let ended = session.clone();
        let ended_on = profile.clone();
        let tab = &mut self.tabs[tab_idx];
        tab.manual_tx_changing = true;
        tab.manual_tx_ending = Some((end, Instant::now()));
        if let Some(tx) = tab.manual_tx.as_mut() {
            // Quit must not promise a rollback while a COMMIT is on its way.
            tx.quit_guard = (end == TransactionEnd::Commit).then(|| {
                crate::quit_question::begin(crate::quit_question::Work::UnansweredCommit, cx)
            });
        }
        let queries = self.services_for_profile(&profile).queries;
        let services = self.services_for_profile(&profile);
        let weak = cx.weak_entity();
        cx.spawn(async move |_this, cx| {
            let result = crate::tokio_handle()
                .spawn(async move {
                    services
                        .queries
                        .end_manual_transaction(&profile, &session, end)
                        .await
                })
                .await;
            let _ = weak.update(cx, |app, cx| {
                // Whatever the answer: a transaction the server no longer has
                // is not pending in the tab either.
                let open = matches!(
                    queries.manual_transaction_state(&ended_on, &ended),
                    Some(ManualTxState::Open { .. } | ManualTxState::Busy { .. })
                );
                if let Some(tab_idx) = app.tab_index_by_id(&tab_id) {
                    let tab = &mut app.tabs[tab_idx];
                    tab.manual_tx_changing = false;
                    tab.manual_tx_ending = None;
                    if let Some(tx) = tab.manual_tx.as_mut() {
                        tx.quit_guard = None;
                    }
                    if !open && tab.manual_tx.as_ref().is_some_and(|tx| tx.session == ended) {
                        tab.manual_tx = None;
                    }
                    app.refresh_manual_tx(tab_idx, false, cx);
                }
                match result {
                    Ok(Ok(outcome)) => {
                        let closes = followup.is_some();
                        if let Some(pending) = followup {
                            app.finish_transaction_close(pending, cx);
                        }
                        if !closes || outcome != TransactionEnded::Whole {
                            let (level, message) = end_message(end, outcome, statements, renewed);
                            app.set_status(level, message);
                            cx.notify();
                        }
                    }
                    Ok(Err(e)) => {
                        app.set_status(
                            StatusLevel::Error,
                            crate::localization::message(e.message()),
                        );
                        cx.notify();
                    }
                    Err(_) => {
                        app.set_status(
                            StatusLevel::Error,
                            crate::localization::text("shell.transactions.end_failed"),
                        );
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// The reason why something that works on a connection of its own, and so
    /// commits at once, is refused for a tab in manual mode.
    pub(crate) fn outside_transaction_reason(
        &self,
        results: Option<&Entity<ResultsView>>,
        reason: &'static str,
    ) -> Option<String> {
        let tab = results
            .and_then(|results| self.tabs.iter().find(|tab| tab.results == *results))
            .or_else(|| self.tabs.get(self.active_tab))?;
        (tab.transaction_mode == crate::tabs::TransactionMode::Manual)
            .then(|| crate::localization::text(reason))
    }

    /// Before `sql` runs in the tab: whether it may end the transaction
    /// without a notice, because the user typed that.
    pub(super) fn note_manual_tx_run(&mut self, tab_idx: usize, sql: &str) {
        if let Some(tx) = self
            .tabs
            .get_mut(tab_idx)
            .and_then(|tab| tab.manual_tx.as_mut())
        {
            tx.ended_by_user = is_transaction_control(sql);
        }
    }

    /// After a run in the tab.
    pub(super) fn touch_manual_tx(&mut self, tab_idx: usize, cx: &mut Context<Self>) {
        #[cfg(target_arch = "wasm32")]
        let _ = (tab_idx, cx);
        #[cfg(not(target_arch = "wasm32"))]
        {
            if let Some(tx) = self
                .tabs
                .get_mut(tab_idx)
                .and_then(|t| t.manual_tx.as_mut())
            {
                tx.last_activity = Instant::now();
            }
            self.refresh_manual_tx(tab_idx, true, cx);
        }
    }

    pub(super) fn schedule_manual_tx_tick(&mut self, cx: &mut Context<Self>) {
        if !self.tabs.iter().any(|t| t.manual_tx.is_some()) {
            self.manual_tx_tick = None;
            return;
        }
        if self.manual_tx_tick.is_some() {
            return;
        }
        let this = cx.entity();
        self.manual_tx_tick = Some(cx.spawn(async move |_this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_secs(1))
                .await;
            this.update(cx, |this, cx| {
                this.manual_tx_tick = None;
                #[cfg(not(target_arch = "wasm32"))]
                this.poll_manual_transactions(cx);
                if this.tabs.iter().any(|t| t.manual_tx.is_some()) {
                    this.schedule_manual_tx_tick(cx);
                }
                cx.notify();
            });
        }));
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn poll_manual_transactions(&mut self, cx: &mut Context<Self>) {
        let idle_secs = self.manual_idle_rollback_secs();
        let idle_limit = std::time::Duration::from_secs(idle_secs);
        let mut told = None;
        for tab_idx in 0..self.tabs.len() {
            // Runs of notebook cells are noticed only here while they go on.
            if self.tabs[tab_idx].manual_tx.is_some() {
                self.refresh_manual_tx(tab_idx, false, cx);
            }
        }
        let mut idle_rollbacks: Vec<(usize, String, u64)> = Vec::new();
        let mut lost_indices = Vec::new();

        for (idx, tab) in self.tabs.iter().enumerate() {
            if tab.manual_tx.is_none() {
                continue;
            }
            if is_gone(self.manual_tx_state(idx)) {
                lost_indices.push(idx);
                continue;
            }
            if let Some(tx) = tab.manual_tx.as_ref()
                && !self.statement_runs(idx)
                && !tab.manual_tx_changing
                && matches!(self.manual_tx_state(idx), Some(ManualTxState::Open { .. }))
                && tx.dirty()
                && tx.last_activity.elapsed() >= idle_limit
            {
                let mins = idle_secs / 60;
                idle_rollbacks.push((idx, tab.name.clone(), mins.max(1)));
            }
        }

        for idx in lost_indices {
            if let Some(tx) = self.tabs[idx].manual_tx.as_mut() {
                tx.lost = true;
                if !std::mem::replace(&mut tx.loss_shown, true) && tx.statements > 0 {
                    told = Some(tx.maybe_saved);
                }
            }
        }
        for tx in self.tabs.iter_mut().filter_map(|t| t.manual_tx.as_mut()) {
            tx.on_earlier_server = tx.profile.session_identity() != tx.begun_on;
        }
        let elsewhere = self.active_profile.as_ref().is_some_and(|profile| {
            self.tabs.get(self.active_tab).is_some_and(|tab| {
                is_gone(
                    self.services_for_profile(profile)
                        .queries
                        .manual_transaction_state(
                            profile,
                            tab.manual_tx.as_ref().map_or("", |tx| &tx.session),
                        ),
                )
            })
        });
        if let Some(tx) = self
            .tabs
            .get_mut(self.active_tab)
            .and_then(|tab| tab.manual_tx.as_mut())
        {
            tx.elsewhere = elsewhere;
        }

        for (idx, name, mins) in &idle_rollbacks {
            self.rollback_transaction(*idx, cx);
            let text = crate::localization::format(
                "shell.transactions.idle_rollback_notification",
                &[("tab", name), ("minutes", &mins.to_string())],
            );
            Self::warn_beside_buttons(text, cx);
        }

        if let Some(maybe_saved) = told {
            self.set_status(
                StatusLevel::Error,
                if maybe_saved {
                    lost_unsure()
                } else {
                    crate::localization::text("shell.transactions.lost")
                },
            );
        }
    }

    pub(super) fn rollback_all_for_profile(
        &mut self,
        profile_id: uuid::Uuid,
        cx: &mut Context<Self>,
    ) {
        let indices: Vec<usize> = self
            .tabs
            .iter()
            .enumerate()
            .filter(|(_, tab)| {
                tab.manual_tx
                    .as_ref()
                    .is_some_and(|tx| tx.profile.id.0 == profile_id)
            })
            .map(|(i, _)| i)
            .collect();
        for idx in indices {
            self.silent_rollback_tab(idx, cx);
        }
        for idx in 0..self.tabs.len() {
            let tab = &self.tabs[idx];
            let waits = tab
                .waiting_runs
                .iter()
                .any(|run| run.profile_id == profile_id);
            #[cfg(not(target_arch = "wasm32"))]
            let beginning = tab.beginning_run.as_ref();
            #[cfg(not(target_arch = "wasm32"))]
            let waits = waits || beginning.is_some_and(|run| run.profile_id == profile_id);
            if waits {
                self.cancel_tab_query(idx, cx);
            }
        }
    }

    pub(super) fn silent_rollback_tab(&mut self, tab_idx: usize, cx: &mut Context<Self>) {
        #[cfg(target_arch = "wasm32")]
        let _ = (tab_idx, cx);
        #[cfg(not(target_arch = "wasm32"))]
        {
            let Some(tab) = self.tabs.get(tab_idx) else {
                return;
            };
            let Some(tx) = tab.manual_tx.as_ref() else {
                return;
            };
            let profile = (*tx.profile).clone();
            // Nothing to ask the server: closing the connection rolls back.
            let abandon = tab.query_running() || tx.lost;
            let session = tx.session.clone();
            let services = self.services_for_profile(&profile);
            if let Some(tab) = self.tabs.get_mut(tab_idx) {
                tab.manual_tx = None;
            }
            if abandon {
                services
                    .queries
                    .abandon_manual_transaction(&profile, &session);
                return;
            }
            cx.background_spawn(async move {
                let _ = crate::tokio_handle()
                    .spawn(async move {
                        // Refused while a statement is still running on it.
                        if services
                            .queries
                            .end_manual_transaction(&profile, &session, TransactionEnd::Rollback)
                            .await
                            .is_err()
                        {
                            services
                                .queries
                                .abandon_manual_transaction(&profile, &session);
                        }
                    })
                    .await;
            })
            .detach();
        }
    }

    pub(super) fn first_dirty_manual_tab_for_profile(
        &self,
        profile_id: &uuid::Uuid,
    ) -> Option<usize> {
        self.tabs.iter().enumerate().position(|(tab_idx, tab)| {
            tab.manual_tx.as_ref().is_some_and(|tx| {
                tx.profile.id.0 == *profile_id
                    && (tx.dirty() || (!tx.lost && self.statement_runs(tab_idx)))
            })
        })
    }

    /// The connection editor wants to save settings that need a new
    /// connection. Transactions open on the old one are ended first, each as
    /// the user says; until then nothing is saved and the editor stays open.
    pub(super) fn save_edited_connection(
        &mut self,
        profile_id: uuid::Uuid,
        cx: &mut Context<Self>,
    ) {
        let Some(editor) = self.overlays.connection_editor.clone() else {
            return;
        };
        // Other connections keep their sessions when their settings change.
        if self
            .active_profile
            .as_ref()
            .is_some_and(|active| active.id.0 == profile_id)
        {
            let busy = self.tabs.iter().enumerate().any(|(tab_idx, tab)| {
                tab.manual_tx
                    .as_ref()
                    .is_some_and(|tx| tx.profile.id.0 == profile_id && !tx.lost)
                    && (tab.manual_tx_changing || self.statement_runs(tab_idx))
            });
            if busy {
                editor.update(cx, |editor, cx| {
                    editor.show_error(wait_for_statement(), cx);
                });
                return;
            }
            if let Some(tab_idx) = self.first_dirty_manual_tab_for_profile(&profile_id) {
                let reason = TransactionCloseReason::SaveConnection(profile_id);
                self.arm_transaction_close_if_dirty(tab_idx, reason, cx);
                return;
            }
            self.rollback_all_for_profile(profile_id, cx);
        }
        editor.update(cx, |editor, cx| editor.save_and_reconnect(cx));
    }

    pub(super) fn arm_transaction_close_if_dirty(
        &mut self,
        tab_idx: usize,
        reason: TransactionCloseReason,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(tab) = self.tabs.get(tab_idx) else {
            return false;
        };
        let Some(tx) = tab.manual_tx.as_ref().filter(|tx| !tx.lost) else {
            return false;
        };
        // Its changes are not counted yet.
        if self.statement_runs(tab_idx) {
            self.set_status(StatusLevel::Error, wait_for_statement());
            cx.notify();
            return true;
        }
        if !tx.dirty() {
            return false;
        }
        self.pending.transaction_close = Some(PendingTransactionClose {
            tab_id: tab.id.clone(),
            tab_name: tab.name.clone(),
            statements: tab.manual_tx.as_ref().map(|tx| tx.statements).unwrap_or(0),
            reason,
        });
        cx.notify();
        true
    }

    pub(super) fn cancel_transaction_close(&mut self, cx: &mut Context<Self>) {
        self.pending.transaction_close = None;
        cx.notify();
    }

    pub(super) fn confirm_transaction_close_commit(&mut self, cx: &mut Context<Self>) {
        #[cfg(target_arch = "wasm32")]
        let _ = cx;
        #[cfg(not(target_arch = "wasm32"))]
        {
            let Some(pending) = self.pending.transaction_close.take() else {
                return;
            };
            let Some(tab_idx) = self.tab_index_by_id(&pending.tab_id) else {
                return;
            };
            self.end_manual_transaction(tab_idx, TransactionEnd::Commit, Some(pending), cx);
        }
    }

    pub(super) fn confirm_transaction_close_rollback(&mut self, cx: &mut Context<Self>) {
        #[cfg(target_arch = "wasm32")]
        let _ = cx;
        #[cfg(not(target_arch = "wasm32"))]
        {
            let Some(pending) = self.pending.transaction_close.take() else {
                return;
            };
            let Some(tab_idx) = self.tab_index_by_id(&pending.tab_id) else {
                return;
            };
            self.end_manual_transaction(tab_idx, TransactionEnd::Rollback, Some(pending), cx);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn finish_transaction_close(
        &mut self,
        pending: PendingTransactionClose,
        cx: &mut Context<Self>,
    ) {
        match pending.reason {
            TransactionCloseReason::CloseTab => {
                if let Some(tab_idx) = self.tab_index_by_id(&pending.tab_id) {
                    self.close_tab_impl(tab_idx, cx);
                }
            }
            TransactionCloseReason::Disconnect(profile_id) => {
                // Resume the disconnect for the profile it was invoked on —
                // the focused connection may have changed while the dialog
                // was up.
                cx.defer(move |app| {
                    Self::update_active_app_view(app, move |view, _window, cx| {
                        view.disconnect_profile(profile_id, cx);
                    });
                });
            }
            TransactionCloseReason::SaveConnection(profile_id) => {
                self.save_edited_connection(profile_id, cx);
            }
            TransactionCloseReason::SwitchToAuto => {
                if let Some(tab_idx) = self.tab_index_by_id(&pending.tab_id) {
                    if let Some(tab) = self.tabs.get_mut(tab_idx) {
                        tab.set_transaction_mode(crate::tabs::TransactionMode::Auto, cx);
                        tab.manual_tx = None;
                    }
                    self.set_status(
                        StatusLevel::Info,
                        crate::localization::text("shell.transactions.switch_to_auto_enabled"),
                    );
                    cx.notify();
                }
            }
        }
    }

    pub(super) fn unlock_read_only(
        &mut self,
        window: sqlly_intel::query::safety::UnlockWindow,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.active_profile.as_ref() else {
            self.set_status(
                StatusLevel::Info,
                crate::localization::text("shell.transactions.no_active_connection"),
            );
            cx.notify();
            return;
        };
        if crate::mutation_review::requires_approved_changes(profile) {
            self.set_status(
                StatusLevel::Info,
                crate::mutation_review::approved_changes_refusal(),
            );
            cx.notify();
            return;
        }
        if !profile.block_all_but_select {
            self.set_status(
                StatusLevel::Info,
                crate::localization::text("shell.transactions.not_read_only"),
            );
            cx.notify();
            return;
        }
        let now = sqlly_intel::query::safety::Instant::now();
        let unlock = sqlly_intel::query::safety::WriteUnlock::start(window, now);
        self.read_only_unlocks
            .insert(profile.id.0.to_string(), unlock);
        self.set_status(
            StatusLevel::Info,
            crate::localization::format(
                "shell.transactions.read_only_unlocked",
                &[("duration", window.label())],
            ),
        );
        self.schedule_read_only_unlock_tick(cx);
        cx.notify();
    }

    pub(super) fn lock_read_only(&mut self, cx: &mut Context<Self>) {
        if let Some(profile) = self.active_profile.as_ref() {
            self.read_only_unlocks.remove(&profile.id.0.to_string());
        }
        self.read_only_unlock_tick = None;
        self.set_status(
            StatusLevel::Info,
            crate::localization::text("shell.transactions.read_only_locked"),
        );
        cx.notify();
    }

    pub(super) fn schedule_read_only_unlock_tick(&mut self, cx: &mut Context<Self>) {
        if self.read_only_unlocks.is_empty() {
            self.read_only_unlock_tick = None;
            return;
        }
        if self.read_only_unlock_tick.is_some() {
            return;
        }
        let this = cx.entity();
        self.read_only_unlock_tick = Some(cx.spawn(async move |_this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_secs(1))
                .await;
            this.update(cx, |this, cx| {
                this.read_only_unlock_tick = None;
                let now = sqlly_intel::query::safety::Instant::now();
                this.read_only_unlocks
                    .retain(|_, unlock| unlock.is_active(now));
                if this.read_only_unlocks.is_empty() {
                    this.set_status(
                        StatusLevel::Info,
                        crate::localization::text("shell.transactions.read_only_unlock_expired"),
                    );
                } else {
                    this.schedule_read_only_unlock_tick(cx);
                }
                cx.notify();
            });
        }));
    }

    pub(super) fn note_manual_tx_cancel(&mut self, index: usize, cx: &mut Context<Self>) {
        #[cfg(target_arch = "wasm32")]
        let _ = (index, cx);
        #[cfg(not(target_arch = "wasm32"))]
        {
            let Some(tab) = self.tabs.get(index) else {
                return;
            };
            if tab.manual_tx.is_none() {
                return;
            }
            let tab_id = tab.id.clone();
            let weak = cx.weak_entity();
            cx.spawn(async move |_this, cx| {
                // The server is asked to stop the statement; how that ended
                // for the transaction is known when nothing runs in it.
                for _ in 0..100 {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(200))
                        .await;
                    let settled = weak.update(cx, |app, cx| {
                        let Some(tab_idx) = app.tab_index_by_id(&tab_id) else {
                            return true;
                        };
                        let state = app.manual_tx_state(tab_idx);
                        if matches!(state, Some(ManualTxState::Busy { .. })) {
                            return false;
                        }
                        app.refresh_manual_tx(tab_idx, false, cx);
                        let Some(tx) = app.tabs[tab_idx].manual_tx.as_mut() else {
                            return true;
                        };
                        let maybe_saved = tx.maybe_saved;
                        tx.loss_shown |= tx.lost;
                        let (level, message) = if tx.lost && maybe_saved {
                            (StatusLevel::Error, lost_unsure())
                        } else if tx.lost {
                            (
                                StatusLevel::Error,
                                crate::localization::text(
                                    "shell.transactions.cancel_lost_transaction",
                                ),
                            )
                        } else {
                            (
                                StatusLevel::Info,
                                crate::localization::text(
                                    "shell.transactions.cancel_kept_transaction",
                                ),
                            )
                        };
                        app.set_status(level, message);
                        cx.notify();
                        true
                    });
                    if settled.unwrap_or(true) {
                        break;
                    }
                }
            })
            .detach();
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn lost_unsure() -> String {
    crate::localization::text("shell.transactions.lost_unsure")
}

fn wait_for_statement() -> String {
    crate::localization::text("shell.transactions.wait_for_statement")
}

/// Why a read-only run is refused in manual commit mode.
pub(super) fn read_only_run(cell: bool) -> String {
    if cell {
        crate::localization::text("shell.transactions.cell_read_only")
    } else {
        crate::localization::text("shell.transactions.select_only")
    }
}

/// The notice after a run that ended the transaction. Only MySQL and MariaDB
/// do that for a schema change.
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn ended_by_run(engine: sqlly_core::DatabaseType) -> String {
    if engine.connection_kind() == sqlly_core::ConnectionKind::MySqlWire {
        crate::localization::text("shell.transactions.ended_by_statement")
    } else {
        crate::localization::text("shell.transactions.ended_by_run")
    }
}

/// What the status bar says after a COMMIT or ROLLBACK: only what the server
/// had open is counted as committed.
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn end_message(
    end: TransactionEnd,
    outcome: TransactionEnded,
    statements: Option<u32>,
    renewed: bool,
) -> (StatusLevel, String) {
    use crate::localization::{format, text};
    // SQL Server and PostgreSQL: a new one was begun after the user's own
    // COMMIT or ROLLBACK, and holds nothing yet.
    let outcome = match outcome {
        TransactionEnded::Whole if statements == Some(0) && renewed => {
            TransactionEnded::NothingOpen
        }
        outcome => outcome,
    };
    match (outcome, end) {
        (TransactionEnded::Whole, TransactionEnd::Commit) => (
            StatusLevel::Success,
            // How much a failed or cancelled run changed is not known.
            statements.map_or_else(
                || text("shell.transactions.committed_uncounted"),
                |count| {
                    format(
                        "shell.transactions.committed",
                        &[("count", &count.to_string())],
                    )
                },
            ),
        ),
        (TransactionEnded::Whole, TransactionEnd::Rollback) => {
            (StatusLevel::Success, text("shell.transactions.rolled_back"))
        }
        (TransactionEnded::InDoubt, TransactionEnd::Commit) => (
            StatusLevel::Info,
            text("shell.transactions.committed_in_doubt"),
        ),
        (TransactionEnded::InDoubt, TransactionEnd::Rollback) => (
            StatusLevel::Info,
            text("shell.transactions.rolled_back_in_doubt"),
        ),
        (TransactionEnded::NothingOpen, _) => {
            (StatusLevel::Info, text("shell.transactions.nothing_open"))
        }
        (TransactionEnded::Unknown, _) => (StatusLevel::Error, lost_unsure()),
    }
}

#[cfg(test)]
mod tests {
    use super::manual_mode_decision;
    use crate::capabilities::Capability;

    #[test]
    fn manual_mode_available_when_all_gates_pass() {
        assert!(manual_mode_decision(Capability::Available, false, false, false).is_available());
    }

    #[test]
    fn manual_mode_refuses_relay() {
        assert_eq!(
            manual_mode_decision(Capability::Available, false, false, true).reason_key(),
            Some("shell.transactions.manual_relay_unavailable")
        );
    }

    #[test]
    fn manual_mode_refuses_forced_wrap() {
        assert_eq!(
            manual_mode_decision(Capability::Available, false, true, false).reason_key(),
            Some("shell.transactions.forced_rollback")
        );
    }

    #[test]
    fn manual_mode_refuses_select_only() {
        assert_eq!(
            manual_mode_decision(Capability::Available, true, false, false).reason_key(),
            Some("shell.transactions.select_only")
        );
    }

    #[test]
    fn manual_mode_refuses_unsupported_engine() {
        assert_eq!(
            manual_mode_decision(
                Capability::Unavailable("explorer.capabilities.reason_manual_transactions"),
                false,
                false,
                false
            )
            .reason_key(),
            Some("explorer.capabilities.reason_manual_transactions")
        );
    }
}
