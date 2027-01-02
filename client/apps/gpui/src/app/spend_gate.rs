//! The question before a warehouse run that would pass a spend cap. The rules
//! are in [`sqlly_services::spend::gate`]; this holds the run, words the
//! question and starts exactly the text that was held.

use std::cell::RefCell;
use std::collections::HashSet;

use sqlly_services::audit_trail::AuditAction;
use sqlly_services::spend::gate::{self, Checked, Estimate, Reason, Unknown, Verdict};
use sqlly_services::spend::{
    self, Decimal, Money, Price, PriceOrigin, SpendBook, SpendRules, Warehouse, sample,
};
use uuid::Uuid;

use super::execute::ExecuteOrigin;
use super::*;
use crate::localization;
use crate::notebook::view::{CellStatus, DispatchOutcome};
use crate::warehouse_start::StartChecks;

/// A check that takes longer than this counts as failed.
const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// The connection and database a run goes to.
type Place = (Uuid, Option<String>, String);
type Key = (Place, String);

fn place(profile: &ConnectionProfile) -> Place {
    // The key too: the same saved connection can point elsewhere by now.
    let key = sqlly_services::datacompare::proof::doubt::connection_key(profile);
    (profile.id.0, profile.database.clone(), key)
}

/// What a newer check replaces: one per tab, and one per notebook cell, since
/// cells of one notebook are checked side by side.
fn slot(tab_id: &str, origin: &ExecuteOrigin) -> String {
    match origin {
        ExecuteOrigin::NotebookCell { cell_id, .. } => format!("{tab_id}/{cell_id}"),
        _ => tab_id.to_string(),
    }
}

#[derive(Default)]
struct Held {
    checks: StartChecks,
    /// The run about to start again after its check.
    accepted: Option<Key>,
    /// The run whose change review is open, so confirming it does not ask a
    /// second time.
    passed: Option<Key>,
    /// Notebook cells waiting for an answer.
    cells: HashSet<String>,
}

thread_local! {
    static HELD: RefCell<Held> = RefCell::default();
}

/// Whether this notebook cell waits for a spend answer.
pub(super) fn holds_cell(cell_id: &str) -> bool {
    HELD.with_borrow(|held| held.cells.contains(cell_id))
}

/// Whether runs on this connection have to be checked. Rules that cannot be
/// read count as a guard.
pub(super) fn is_guarded(profile: &ConnectionProfile) -> bool {
    Warehouse::of(profile.database_type).is_some()
        && match SpendBook::load() {
            Ok(book) => spend::rules_for(&book, profile).guards(),
            Err(_) => true,
        }
}

pub(super) struct HeldRun {
    tab_id: String,
    key: Key,
    start: usize,
    origin: ExecuteOrigin,
    rules: SpendRules,
    /// "Execute without rollback" was asked for this run. Kept here so it
    /// cannot reach another one.
    bypass_rollback: bool,
    /// Lets Stop reach a query tab's run while it is checked. A notebook cell
    /// waits as one that needs approval, which Stop knows already.
    waiting: Option<super::held_run::HeldRun>,
}

impl AppView {
    /// True when the run waits for its cost check: it starts again by itself
    /// when no cap is in the way, or after the user's answer.
    pub(super) fn hold_for_spend(
        &mut self,
        tab_idx: usize,
        profile: &ConnectionProfile,
        sql: &str,
        start: usize,
        origin: &ExecuteOrigin,
        cx: &mut Context<Self>,
    ) -> bool {
        if Warehouse::of(profile.database_type).is_none() {
            return false;
        }
        let key: Key = (place(profile), sql.to_string());
        let confirms = matches!(origin, ExecuteOrigin::MutationConfirm { .. });
        let answered = HELD.with_borrow_mut(|held| {
            if confirms && held.passed.as_ref() == Some(&key) {
                held.passed = None;
                return true;
            }
            if held.accepted.as_ref() == Some(&key) {
                held.accepted = None;
                return true;
            }
            false
        });
        if answered {
            return false;
        }
        let Some(tab_id) = self.tabs.get(tab_idx).map(|tab| tab.id.clone()) else {
            return true;
        };
        let rules = match SpendBook::load() {
            Ok(book) => spend::rules_for(&book, profile),
            Err(error) => {
                self.execute_rollback_bypass_once = false;
                self.drop_agent_write(&tab_id, origin, "not run: spend caps could not be read");
                self.set_status(
                    StatusLevel::Error,
                    localization::format(
                        "workbench.spend.gate.settings_unreadable",
                        &[("error", &error.to_string())],
                    ),
                );
                cx.notify();
                return true;
            }
        };
        if !rules.guards() {
            return false;
        }
        let (run, token) = self.hold_for_check(tab_idx, profile, sql, start, origin, rules, cx);
        if matches!(
            origin,
            ExecuteOrigin::NotebookCell { .. } | ExecuteOrigin::AgentGrant { .. }
        ) {
            // The cell or the agent already waits for an answer; a sign-in
            // that fails would leave it waiting. The check reports that
            // itself.
            self.check_held_run(profile.clone(), run, token, cx);
        } else {
            self.with_entra_sql_token(profile.clone(), cx, move |app, profile, cx| {
                app.check_held_run(profile, run, token, cx);
            });
        }
        true
    }

    /// The run as it waits for its check, and the number of that check.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn hold_for_check(
        &mut self,
        tab_idx: usize,
        profile: &ConnectionProfile,
        sql: &str,
        start: usize,
        origin: &ExecuteOrigin,
        rules: SpendRules,
        cx: &mut Context<Self>,
    ) -> (HeldRun, u64) {
        let tab_id = self.tabs[tab_idx].id.clone();
        let token = HELD.with_borrow_mut(|held| {
            if let ExecuteOrigin::NotebookCell { cell_id, .. } = origin {
                held.cells.insert(cell_id.clone());
            }
            held.checks.begin(&slot(&tab_id, origin))
        });
        let query_tab = self.tabs[tab_idx].notebook.is_none();
        let waiting = query_tab.then(|| {
            let results = self.tabs[tab_idx].results.clone();
            self.hold_run(tab_idx, &results, profile.id.0, cx)
        });
        let run = HeldRun {
            tab_id,
            key: (place(profile), sql.to_string()),
            start,
            origin: origin.clone(),
            rules,
            bypass_rollback: std::mem::take(&mut self.execute_rollback_bypass_once),
            waiting,
        };
        self.set_status(
            StatusLevel::Busy,
            localization::text("workbench.spend.gate.checking"),
        );
        cx.notify();
        (run, token)
    }

    fn check_held_run(
        &mut self,
        profile: ConnectionProfile,
        run: HeldRun,
        token: u64,
        cx: &mut Context<Self>,
    ) {
        let (sql, rules, asked) = (run.key.1.clone(), run.rules.clone(), profile.clone());
        let answer = crate::tokio_handle().spawn(async move {
            let dir = spend::data_dir();
            let check = gate::check(&asked, &sql, &rules, &dir, chrono::Utc::now());
            tokio::time::timeout(TIMEOUT, check).await
        });
        cx.spawn(async move |this, cx| {
            let checked = match answer.await {
                Ok(Ok(checked)) => checked,
                Ok(Err(_)) => None,
                Err(error) => {
                    tracing::warn!(%error, "the spend check stopped");
                    None
                }
            };
            let _ = this.update(cx, |app, cx| {
                let slot = slot(&run.tab_id, &run.origin);
                if !HELD.with_borrow_mut(|held| held.checks.finish(&slot, token)) {
                    // A newer check of the same tab or cell answers for it.
                    app.drop_agent_write(&run.tab_id, &run.origin, "not run: replaced");
                    return;
                }
                if !app.still_waits(&run, cx) {
                    app.forget_stopped_run(&run, cx);
                    return;
                }
                let checked = checked.unwrap_or_else(|| {
                    let estimate = Estimate::None(Unknown::CheckFailed(String::new()));
                    let today = Default::default();
                    let verdict = gate::judge(&run.rules, &estimate, &today);
                    Checked {
                        estimate,
                        today,
                        verdict,
                    }
                });
                if checked.verdict == Verdict::Allow {
                    app.start_held_run(run, cx);
                } else {
                    app.ask_about_spend(profile, run, checked, cx);
                }
            });
        })
        .detach();
    }

    pub(super) fn start_held_run(&mut self, mut run: HeldRun, cx: &mut Context<Self>) {
        if !self.still_waits(&run, cx) {
            self.forget_stopped_run(&run, cx);
            return;
        }
        let Some(tab) = self.tab_index_by_id(&run.tab_id) else {
            self.drop_held_run(&run, cx);
            return;
        };
        if !self.same_place(tab, &run, cx) {
            self.drop_held_run(&run, cx);
            self.set_status(
                StatusLevel::Info,
                localization::text("workbench.spend.gate.connection_changed"),
            );
            return;
        }
        if !matches!(
            run.origin,
            ExecuteOrigin::NotebookCell { .. }
                | ExecuteOrigin::MutationConfirm { .. }
                | ExecuteOrigin::AutoRefresh { .. }
        ) {
            self.pending.run_statement_selection = Some((run.key.1.clone(), run.start));
        }
        HELD.with_borrow_mut(|held| held.accepted = Some(run.key.clone()));
        self.execute_rollback_bypass_once |= run.bypass_rollback;
        if let Some(waiting) = run.waiting.take() {
            self.release_held_run(waiting);
        }
        let refused = self.execute_or_refusal(tab, run.origin.clone(), cx);
        let reviewed = self.pending.mutation_review.as_ref().map(|r| &r.sql);
        let review_open = reviewed.is_some();
        let own_review = reviewed == Some(&run.key.1);
        // Refused before it got this far: neither the answer, the text nor
        // the bypass may serve a later run.
        HELD.with_borrow_mut(|held| {
            held.accepted = None;
            if own_review {
                held.passed = Some(run.key.clone());
            }
        });
        self.pending.run_statement_selection = None;
        if !review_open {
            self.execute_rollback_bypass_once = false;
        }
        self.finish_held_cell(&run, refused, cx);
    }

    /// Whether the run would still go where it was checked for. A confirmed
    /// change also needs its review, which the user may have closed.
    fn same_place(&self, tab: usize, run: &HeldRun, cx: &App) -> bool {
        let target = match &run.origin {
            ExecuteOrigin::NotebookCell { target, .. } => Some(target.clone()),
            ExecuteOrigin::MutationConfirm { sql } => match self.pending.mutation_review.as_ref() {
                Some(review) if review.sql == *sql && review.tab_id == run.tab_id => {
                    review.notebook_target.clone()
                }
                _ => return false,
            },
            _ => None,
        };
        let now = match target {
            Some(target) => self.notebook_cell_profile(tab, &target, cx).ok(),
            None => self.active_profile.clone(),
        };
        now.is_some_and(|profile| place(&profile) == run.key.0)
    }

    /// False for a run that was stopped while it waited.
    fn still_waits(&self, run: &HeldRun, cx: &App) -> bool {
        if run.waiting.as_ref().is_some_and(|w| w.is_stopped()) {
            return false;
        }
        let ExecuteOrigin::NotebookCell { cell_id, .. } = &run.origin else {
            return true;
        };
        self.tab_index_by_id(&run.tab_id)
            .and_then(|i| self.tabs.get(i))
            .and_then(|tab| tab.notebook.as_ref())
            .is_some_and(|nb| nb.read(cx).cell_state(cell_id) == CellStatus::AwaitingApproval)
    }

    /// Whoever stopped it was told so then.
    fn forget_stopped_run(&mut self, run: &HeldRun, cx: &mut Context<Self>) {
        // Its approval ends with it. The agent was answered by Stop.
        if matches!(run.origin, ExecuteOrigin::AgentGrant { .. }) {
            self.agent_write_grant
                .take_if(|(tab, _)| *tab == run.tab_id);
        }
        if let ExecuteOrigin::NotebookCell { cell_id, .. } = &run.origin {
            HELD.with_borrow_mut(|held| held.cells.remove(cell_id));
        }
        cx.notify();
    }

    /// An approval for one agent write must not outlive that write.
    fn drop_agent_write(&mut self, tab_id: &str, origin: &ExecuteOrigin, why: &str) {
        if matches!(origin, ExecuteOrigin::AgentGrant { .. }) {
            self.agent_write_grant.take_if(|(tab, _)| tab == tab_id);
            self.mcp_write_not_sent(tab_id, why);
        }
    }

    fn drop_held_run(&mut self, run: &HeldRun, cx: &mut Context<Self>) {
        if matches!(run.origin, ExecuteOrigin::AgentGrant { .. }) {
            self.agent_write_grant
                .take_if(|(tab, _)| *tab == run.tab_id);
        }
        // The review of a confirmed change stays open and may be confirmed
        // again.
        if run.bypass_rollback
            && matches!(run.origin, ExecuteOrigin::MutationConfirm { .. })
            && self
                .pending
                .mutation_review
                .as_ref()
                .is_some_and(|r| r.sql == run.key.1)
        {
            self.execute_rollback_bypass_once = true;
        }
        self.mcp_write_not_sent(&run.tab_id, "not run: over the spend cap");
        self.set_status(
            StatusLevel::Info,
            localization::text("workbench.spend.gate.not_run"),
        );
        self.finish_held_cell(run, None, cx);
        cx.notify();
    }

    /// Tell a notebook what became of the cell that waited here.
    fn finish_held_cell(&mut self, run: &HeldRun, refused: Option<String>, cx: &mut Context<Self>) {
        let ExecuteOrigin::NotebookCell { cell_id, .. } = &run.origin else {
            return;
        };
        HELD.with_borrow_mut(|held| held.cells.remove(cell_id));
        // A change review took over: it reports to the notebook itself.
        if self
            .pending
            .mutation_review
            .as_ref()
            .is_some_and(|r| r.notebook_cell.as_deref() == Some(cell_id.as_str()))
        {
            return;
        }
        let Some(tab_idx) = self.tab_index_by_id(&run.tab_id) else {
            return;
        };
        let tab = &self.tabs[tab_idx];
        let (Some(nb), editor) = (tab.notebook.clone(), tab.editor.clone()) else {
            return;
        };
        // Also one that waits for its sign-in or for its transaction to begin.
        let under_way = nb
            .read(cx)
            .cell_run_targets(cell_id, &editor)
            .is_some_and(|(_, results)| self.is_under_way(tab_idx, &results, cx));
        let outcome = if under_way {
            DispatchOutcome::Started
        } else {
            DispatchOutcome::NotStarted(super::held_run::why_not_started(refused))
        };
        nb.update(cx, |nb, cx| nb.dispatch_result(cell_id, outcome, cx));
    }

    fn ask_about_spend(
        &mut self,
        profile: ConnectionProfile,
        run: HeldRun,
        checked: Checked,
        cx: &mut Context<Self>,
    ) {
        let blocked = matches!(checked.verdict, Verdict::Block(_));
        let warehouse = Warehouse::of(profile.database_type);
        let sample = warehouse
            .and_then(|w| sample::rewrite(w, &run.key.1, run.rules.sample_percent).ok())
            .filter(|_| !matches!(run.origin, ExecuteOrigin::NotebookCell { .. }));
        let (title, detail) = question(&checked, &run.rules, sample.is_some(), warehouse);
        let me = cx.entity();
        // The question needs this view's own window, which is free again on
        // the next turn.
        cx.defer(move |cx| {
            let own = cx.windows().into_iter().find(|handle| {
                handle
                    .update(cx, |root, _, cx| {
                        root.downcast::<gpui_component::Root>()
                            .ok()
                            .and_then(|root| root.read(cx).view().clone().downcast::<Self>().ok())
                            .is_some_and(|view| view == me)
                    })
                    .unwrap_or(false)
            });
            let Some(own) = own else {
                me.update(cx, |app, cx| app.drop_held_run(&run, cx));
                return;
            };
            let _ = own.update(cx, |_, window, cx| {
                let mut labels = Vec::new();
                let mut answers = Vec::new();
                if !blocked {
                    labels.push(localization::text("workbench.spend.gate.run_button"));
                    answers.push(Answer::Run);
                }
                if sample.is_some() {
                    labels.push(localization::format(
                        "workbench.spend.gate.sample_button",
                        &[("percent", &run.rules.sample_percent.to_string())],
                    ));
                    answers.push(Answer::Sample);
                }
                let mut buttons: Vec<gpui::PromptButton> =
                    labels.into_iter().map(gpui::PromptButton::new).collect();
                buttons.push(gpui::PromptButton::cancel(localization::text(
                    "workbench.spend.gate.cancel_button",
                )));
                let picked = window.prompt(
                    gpui::PromptLevel::Warning,
                    &title,
                    Some(&detail),
                    &buttons,
                    cx,
                );
                me.update(cx, |_, cx| {
                    cx.spawn(async move |this, cx| {
                        let answer = picked
                            .await
                            .ok()
                            .and_then(|index| answers.get(index).copied());
                        let _ = this.update(cx, |app, cx| {
                            app.answer_spend(answer, &profile, run, sample, cx);
                        });
                    })
                    .detach();
                });
            });
        });
    }

    fn answer_spend(
        &mut self,
        answer: Option<Answer>,
        profile: &ConnectionProfile,
        run: HeldRun,
        sample: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let sql = run.key.1.as_str();
        match (answer, sample) {
            (Some(Answer::Run), _) => {
                audit(profile, AuditAction::Approval, sql, "run past a spend cap");
                self.start_held_run(run, cx);
            }
            (Some(Answer::Sample), Some(text)) => {
                audit(profile, AuditAction::Refusal, sql, "spend cap");
                let here = self
                    .tab_index_by_id(&run.tab_id)
                    .is_some_and(|tab| self.same_place(tab, &run, cx));
                self.drop_held_run(&run, cx);
                // A new tab belongs to the active connection.
                if !here {
                    self.set_status(
                        StatusLevel::Info,
                        localization::text("workbench.spend.gate.sample_not_opened"),
                    );
                    return;
                }
                self.new_tab(cx, Some(text));
                if let Some(tab) = self.tabs.get_mut(self.active_tab) {
                    tab.name = localization::format(
                        "workbench.spend.gate.sample_tab",
                        &[("percent", &run.rules.sample_percent.to_string())],
                    );
                    tab.auto_named = false;
                    tab.auto_number = None;
                }
                self.set_status(
                    StatusLevel::Info,
                    localization::text("workbench.spend.gate.sample_opened"),
                );
                cx.notify();
            }
            _ => {
                audit(profile, AuditAction::Refusal, sql, "spend cap");
                self.drop_held_run(&run, cx);
            }
        }
    }
}

/// Off the UI thread: the audit trail waits for the disk.
fn audit(profile: &ConnectionProfile, action: AuditAction, sql: &str, subject: &'static str) {
    let (profile, sql) = (profile.clone(), sql.to_string());
    crate::tokio_handle().spawn_blocking(move || {
        spend::audit(&profile, action, Some(&sql), subject);
    });
}

#[derive(Clone, Copy)]
enum Answer {
    Run,
    Sample,
}

/// Adds the statements of one run to this computer's spend log.
pub(super) struct RunRecorder(Option<(ConnectionProfile, String, String)>);

impl RunRecorder {
    pub(super) fn new(profile: &ConnectionProfile, tab: Option<&str>, sql: &str) -> Self {
        Self(Warehouse::of(profile.database_type).map(|_| {
            (
                profile.clone(),
                tab.unwrap_or_default().to_string(),
                sql.to_string(),
            )
        }))
    }

    pub(super) fn note(&self, statistics: &sqlly_core::ServerStatistics) {
        if let Some((profile, tab, sql)) = self.0.clone() {
            let statistics = statistics.clone();
            crate::tokio_handle().spawn_blocking(move || {
                spend::record_run(&profile, &tab, &sql, &statistics);
            });
        }
    }
}

/// An amount with its currency: two places, more for a tiny one, so a cost
/// is never shown as zero.
pub(crate) fn money_text(money: &Money) -> String {
    let amount = money.amount.to_display();
    let places = if money.amount.is_zero() || amount >= 0.01 {
        2
    } else {
        money.amount.places()
    };
    format!(
        "{} {}",
        localization::decimal(amount, places),
        money.currency
    )
}

pub(crate) fn quantity_text(quantity: Decimal) -> String {
    let value = quantity.to_display();
    let most = if quantity.is_zero() || value >= 1.0 {
        2
    } else {
        6
    };
    localization::decimal(value, quantity.places().min(most))
}

/// The price, what it is per, where it applies and where it came from.
pub(crate) fn price_text(price: &Price) -> String {
    let origin = match &price.origin {
        PriceOrigin::Entered { on } => {
            localization::format("workbench.spend.price.entered", &[("date", on)])
        }
        PriceOrigin::ConnectionSettings => {
            localization::text("workbench.spend.price.connection_settings")
        }
        PriceOrigin::Account { source, read_at } => localization::format(
            "workbench.spend.price.account",
            &[
                ("source", source.as_str()),
                ("date", read_at.date_naive().to_string().as_str()),
            ],
        ),
        PriceOrigin::ListPrice { url, on } => localization::format(
            "workbench.spend.price.list_price",
            &[("url", url.as_str()), ("date", on.to_string().as_str())],
        ),
    };
    let amount = Money {
        amount: price.amount,
        currency: price.currency.clone(),
    };
    let region = price
        .region
        .clone()
        .unwrap_or_else(|| localization::text("workbench.spend.price.region_unknown"));
    localization::format(
        "workbench.spend.price.line",
        &[
            ("price", money_text(&amount)),
            ("unit", price.per.name().to_string()),
            ("region", region),
            ("origin", origin),
        ],
    )
}

fn size(bytes: u64) -> String {
    crate::results::format_compact_bytes(bytes)
}

fn estimate_lines(estimate: &Estimate) -> Vec<String> {
    let line = match estimate {
        Estimate::Bytes {
            bytes,
            money: Some(money),
            at_least,
        } => {
            let args = [("cost", money_text(money)), ("size", size(*bytes))];
            if *at_least {
                localization::format("workbench.spend.estimate.at_least", &args)
            } else {
                localization::format("workbench.spend.estimate.at_most", &args)
            }
        }
        Estimate::Bytes { bytes, .. } => localization::format(
            "workbench.spend.estimate.size_only",
            &[("size", size(*bytes))],
        ),
        Estimate::Slots { .. } => localization::text("workbench.spend.estimate.slots"),
        Estimate::Past {
            runs,
            unit,
            low,
            high,
            money,
            read_at,
            ..
        } => {
            let mut lines = vec![localization::format(
                "workbench.spend.estimate.past",
                &[
                    ("runs", localization::count(*runs)),
                    ("low", quantity_text(*low)),
                    ("high", quantity_text(*high)),
                    ("unit", unit.name().to_string()),
                    ("date", read_at.date_naive().to_string()),
                ],
            )];
            if let Some((low, high)) = money {
                lines.push(localization::format(
                    "workbench.spend.estimate.past_cost",
                    &[("low", money_text(low)), ("high", money_text(high))],
                ));
            }
            return lines;
        }
        Estimate::None(why) => match why {
            Unknown::CheckFailed(error) | Unknown::Rejected(error) => localization::format(
                "workbench.spend.estimate.check_failed",
                &[("error", error.as_str())],
            ),
            Unknown::NoHistory { read_at, days } => localization::format(
                "workbench.spend.estimate.no_history",
                &[
                    ("days", days.to_string()),
                    ("date", read_at.date_naive().to_string()),
                ],
            ),
            Unknown::LedgerNeverRead => localization::text("workbench.spend.estimate.never_read"),
            Unknown::ZeroReported => localization::text("workbench.spend.estimate.zero_reported"),
            Unknown::NoFigure => localization::text("workbench.spend.estimate.no_figure"),
            Unknown::NotCovered(kind) => localization::format(
                "workbench.spend.estimate.not_covered",
                &[("statement_type", kind.as_str())],
            ),
        },
    };
    vec![line.trim().to_string()]
}

/// The question and everything known behind it.
fn question(
    checked: &Checked,
    rules: &SpendRules,
    sample: bool,
    warehouse: Option<Warehouse>,
) -> (String, String) {
    let (reasons, blocked) = match &checked.verdict {
        Verdict::Allow => (&[] as &[Reason], false),
        Verdict::Ask(reasons) => (&reasons[..], false),
        Verdict::Block(reasons) => (&reasons[..], true),
    };
    let only_unknown = reasons.iter().all(|r| *r == Reason::NotChecked);
    let title = localization::text(if blocked {
        "workbench.spend.gate.blocked_title"
    } else if only_unknown {
        "workbench.spend.gate.unknown_title"
    } else {
        "workbench.spend.gate.over_title"
    });
    let mut lines = estimate_lines(&checked.estimate);
    for reason in reasons {
        lines.push(match reason {
            Reason::OverQueryCap { cap } => localization::format(
                "workbench.spend.gate.over_query_cap",
                &[("cap", money_text(cap))],
            ),
            Reason::OverDayCap { cap } => localization::format(
                "workbench.spend.gate.over_day_cap",
                &[("cap", money_text(cap))],
            ),
            Reason::NotChecked => localization::text("workbench.spend.gate.not_checked"),
        });
    }
    if rules.day_cap.is_some() {
        lines.push(today_text(&checked.today));
    }
    if let Some(price) = &rules.price {
        lines.push(price_text(price));
    }
    if sample && warehouse == Some(Warehouse::Snowflake) {
        lines.push(localization::text("workbench.spend.gate.sample_snowflake"));
    }
    (title, lines.join("\n\n"))
}

pub(crate) fn today_text(today: &spend::runs::DayTotal) -> String {
    match &today.spent {
        Some(spent) => localization::format(
            "workbench.spend.gate.today",
            &[
                ("spent", money_text(spent)),
                ("unknown", localization::count(today.unknown)),
            ],
        ),
        None => localization::format(
            "workbench.spend.gate.today_unknown",
            &[("runs", localization::count(today.runs))],
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn checked(estimate: Estimate, verdict: Verdict) -> Checked {
        Checked {
            estimate,
            today: Default::default(),
            verdict,
        }
    }

    /// `hold_for_scan_cost` asks for engines queried in KQL.
    #[test]
    fn no_engine_is_asked_about_its_cost_twice() {
        for engine in sqlly_core::DatabaseType::ALL {
            assert!(
                Warehouse::of(engine).is_none() || !engine.is_kql(),
                "{engine:?}"
            );
        }
    }

    #[test]
    fn cells_of_one_notebook_do_not_replace_each_others_check() {
        let cell = |id: &str| ExecuteOrigin::NotebookCell {
            cell_id: id.into(),
            sql: String::new(),
            target: crate::notebook::connection::CellRunTarget {
                profile_id: None,
                read_only: false,
                timeout_seconds: None,
                local: false,
            },
        };
        let mut checks = StartChecks::default();
        let first = checks.begin(&slot("t", &cell("a")));
        let second = checks.begin(&slot("t", &cell("b")));
        assert!(checks.finish(&slot("t", &cell("a")), first));
        assert!(checks.finish(&slot("t", &cell("b")), second));
        assert_eq!(slot("t", &ExecuteOrigin::UserRun), "t");
    }

    #[test]
    fn another_database_is_another_place() {
        let mut profile = ConnectionProfile::sql_login(
            "p",
            "host",
            "",
            sqlly_core::SecretRef {
                provider: sqlly_core::SecretProvider::InMemory,
                key: String::new(),
            },
        );
        profile.database = Some("dev".into());
        let checked = place(&profile);
        profile.database = Some("prod".into());
        assert_ne!(checked, place(&profile));
        profile.database = Some("dev".into());
        assert_eq!(checked, place(&profile));
        profile.server = "other-host".into();
        assert_ne!(checked, place(&profile), "edited meanwhile");
    }

    #[test]
    fn a_run_without_a_price_never_shows_an_amount() {
        let (_, detail) = question(
            &checked(
                Estimate::Bytes {
                    bytes: 1 << 40,
                    money: None,
                    at_least: false,
                },
                Verdict::Ask(vec![Reason::NotChecked]),
            ),
            &SpendRules::default(),
            false,
            Some(Warehouse::BigQuery),
        );
        assert!(detail.contains("TiB"), "{detail}");
        assert!(!detail.contains("USD"), "{detail}");
    }

    #[test]
    fn a_tiny_cost_is_not_shown_as_zero() {
        let money = Money {
            amount: Decimal::parse("0.00006").unwrap(),
            currency: "USD".into(),
        };
        assert!(money_text(&money).contains('6'));
    }
}
