//! A run that still waits for its sign-in (an expired Entra, OAuth or cloud
//! token) or for the answer whether to start its warehouse. It counts as on
//! its way, so it can be stopped, and it is not sent once it was.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

use super::*;
use crate::agent_grant::{GrantError, WriteGrant};
use crate::tabs::WaitingRun;

/// Goes with the statement: dropped without [`AppView::go_on`] when the
/// sign-in fails or the question is declined.
pub(super) struct HeldRun {
    tab_id: String,
    results: Entity<ResultsView>,
    /// The approved change of an agent that this run sends.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) proposal: Option<uuid::Uuid>,
    /// What an agent's change was approved for.
    pub(super) approved_for: Option<WriteGrant>,
    /// The text, and the connection that it is handed to.
    pub(super) sends: Option<(String, ConnectionProfile)>,
    stop: Arc<AtomicBool>,
    /// Set once the caller was told that the run waits.
    later: Arc<AtomicBool>,
    went_on: tokio::sync::oneshot::Sender<()>,
    _held: Arc<()>,
}

impl HeldRun {
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn is_stopped(&self) -> bool {
        self.stop.load(SeqCst)
    }
}

pub(super) fn why_not_started(refused: Option<String>) -> sqlly_core::DisplayMessage {
    match refused {
        Some(reason) => sqlly_core::DisplayMessage::raw(reason),
        None => crate::localization::deferred_text("notebook.shell.run.not_started"),
    }
}

impl AppView {
    /// Every run into `results` until now gives way to this one. A query tab
    /// has one run at a time, a notebook one for each of its cells.
    pub(super) fn hold_run(
        &mut self,
        tab_idx: usize,
        results: &Entity<ResultsView>,
        profile_id: uuid::Uuid,
        cx: &mut Context<Self>,
    ) -> HeldRun {
        let (went_on, ended) = tokio::sync::oneshot::channel();
        let held = Arc::new(());
        let run = WaitingRun {
            results: results.clone(),
            profile_id,
            stop: Default::default(),
            later: Default::default(),
            held: Arc::downgrade(&held),
        };
        let tab = &mut self.tabs[tab_idx];
        let tab_id = tab.id.clone();
        let one_at_a_time = tab.notebook.is_none();
        let replaces =
            tab.stop_waiting_runs(|earlier| one_at_a_time || earlier.results == *results);
        let held = HeldRun {
            tab_id: tab_id.clone(),
            results: results.clone(),
            #[cfg(not(target_arch = "wasm32"))]
            proposal: None,
            approved_for: None,
            sends: None,
            stop: run.stop.clone(),
            later: run.later.clone(),
            went_on,
            _held: held,
        };
        let (stop, later) = (run.stop.clone(), run.later.clone());
        tab.waiting_runs.push(run);
        #[cfg(not(target_arch = "wasm32"))]
        if replaces {
            self.mcp_write_not_sent(&tab_id, "replaced by another run in its tab");
        }
        #[cfg(target_arch = "wasm32")]
        let _ = replaces;
        let results = results.clone();
        cx.spawn(async move |this, cx| {
            if ended.await.is_ok() {
                return;
            }
            let _ = this.update(cx, |app, cx| {
                app.forget_waiting_run(&tab_id, &stop);
                // A failure right away was told to the caller.
                if later.load(SeqCst) && !stop.load(SeqCst) {
                    let refused = (app.status_level == StatusLevel::Error)
                        .then(|| app.status_message.clone());
                    app.held_cell_did_not_start(&tab_id, &results, refused, cx);
                    cx.notify();
                }
                #[cfg(not(target_arch = "wasm32"))]
                if !stop.load(SeqCst) && app.agent_write_waits(&tab_id) {
                    let why = crate::localization::message(why_not_started(None));
                    app.mcp_write_not_sent(&tab_id, &why);
                    cx.notify();
                }
            });
        })
        .detach();
        held
    }

    /// After the sign-in was asked for: a run that waits for it has passed
    /// its review, which could not stop it any more.
    pub(super) fn note_waiting_run(
        &mut self,
        tab_idx: usize,
        results: &Entity<ResultsView>,
        confirmed: bool,
    ) {
        let Some(tab) = self.tabs.get_mut(tab_idx) else {
            return;
        };
        tab.waiting_runs.retain(WaitingRun::waits);
        let Some(run) = tab.waiting_runs.iter().find(|run| run.results == *results) else {
            return;
        };
        run.later.store(true, SeqCst);
        let review = self.pending.mutation_review.as_ref();
        if confirmed && review.is_some_and(|review| review.tab_id == tab.id) {
            self.pending.mutation_review = None;
        }
    }

    /// The last look before an agent's change is sent: this text to where this
    /// connection leads now. A sign-in can take long.
    fn still_approved(&self, held: &HeldRun) -> Result<(), GrantError> {
        #[cfg(not(target_arch = "wasm32"))]
        let written = held.proposal.map(|id| self.agent_write_approval(id));
        #[cfg(target_arch = "wasm32")]
        let written: Option<Option<&WriteGrant>> = None;
        for approval in [held.approved_for.as_ref().map(Some), written] {
            let Some(approval) = approval else {
                continue;
            };
            let (approval, (sql, profile)) = approval
                .zip(held.sends.as_ref())
                .ok_or(GrantError::NoApproval)?;
            approval.check(sql, profile)?;
        }
        Ok(())
    }

    /// The sign-in is done: `then` sends the statement, unless it was stopped.
    /// Whoever stopped it was told so then.
    pub(super) fn go_on(
        &mut self,
        held: HeldRun,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, &mut Context<Self>),
    ) {
        self.forget_waiting_run(&held.tab_id, &held.stop);
        let approved = self.still_approved(&held);
        let _ = held.went_on.send(());
        if held.stop.load(SeqCst) {
            return;
        }
        if let Err(why) = approved {
            self.refuse_agent_write(&held.tab_id, &why);
            cx.notify();
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(id) = held.proposal {
            self.send_agent_write(id, &held.tab_id, &held.results, cx, then);
            return;
        }
        if !held.later.load(SeqCst) {
            then(self, cx);
            return;
        }
        let refused = self.refusal_of(|app| then(app, cx));
        let under_way = self
            .tab_index_by_id(&held.tab_id)
            .is_some_and(|idx| self.is_under_way(idx, &held.results, cx));
        if !under_way {
            self.held_cell_did_not_start(&held.tab_id, &held.results, refused, cx);
        }
    }

    /// A run held for another reason than its sign-in goes on to its own
    /// checks, which hold it again if they have to.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn release_held_run(&mut self, held: HeldRun) {
        self.forget_waiting_run(&held.tab_id, &held.stop);
        let _ = held.went_on.send(());
    }

    /// Every question is answered and the connection is there: from here on the
    /// change counts as sent. Without the claim nothing is.
    #[cfg(not(target_arch = "wasm32"))]
    fn send_agent_write(
        &mut self,
        id: uuid::Uuid,
        tab_id: &str,
        results: &Entity<ResultsView>,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, &mut Context<Self>),
    ) {
        if self.agent_was_withdrawn(id, cx) {
            return;
        }
        if let Err(why) = self.claim_agent_write(id) {
            self.set_status(StatusLevel::Error, why);
            cx.notify();
            return;
        }
        let refused = self.refusal_of(|app| then(app, cx));
        let under_way = self
            .tab_index_by_id(tab_id)
            .is_some_and(|idx| self.is_under_way(idx, results, cx));
        if !under_way {
            let why = crate::localization::message(why_not_started(refused));
            self.mcp_write_not_sent(tab_id, &why);
        }
    }

    fn forget_waiting_run(&mut self, tab_id: &str, stop: &Arc<AtomicBool>) {
        if let Some(idx) = self.tab_index_by_id(tab_id) {
            let runs = &mut self.tabs[idx].waiting_runs;
            runs.retain(|run| !Arc::ptr_eq(&run.stop, stop));
        }
    }

    fn held_cell_did_not_start(
        &mut self,
        tab_id: &str,
        results: &Entity<ResultsView>,
        refused: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.cell_did_not_begin(tab_id, results, why_not_started(refused), cx);
    }

    /// The error `run` put in the status line, never one that was there before.
    pub(super) fn refusal_of(&mut self, run: impl FnOnce(&mut Self)) -> Option<String> {
        let before = std::mem::take(&mut self.status_message);
        run(self);
        if self.status_message.is_empty() {
            self.status_message = before;
            return None;
        }
        (self.status_level == StatusLevel::Error).then(|| self.status_message.clone())
    }
}
