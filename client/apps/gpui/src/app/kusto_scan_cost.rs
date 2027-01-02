//! The question before a Log Analytics query that is billed by the gigabytes
//! it scans, or reads a very long time range. What to say is decided in
//! `sqlly_kusto::cost_warnings`, from the table plans Azure reports. They are
//! read before the first query on a workspace, which waits for them. When
//! they cannot be read, the question says that the cost is unknown.

use std::cell::RefCell;
use std::time::Duration;

use sqlly_kusto::cost::Decimal;
use sqlly_kusto::cost_warnings::{
    self, Ask, BilledWorkspace, PlanRead, Plans, ScanRange, ScanWarning, TablePlan,
    WorkspaceTables, assess,
};
use sqlly_kusto::metrics::Cloud;
use uuid::Uuid;

use super::*;
use crate::kusto_studio::metrics::azure;
use crate::localization;

/// How long a query waits for the table plans before they count as unread.
const PLANS_TIMEOUT: Duration = Duration::from_secs(20);

thread_local! {
    /// Queries the user chose to run anyway, by connection and workspace, for
    /// this session. Another workspace has other tables and other costs.
    static ACCEPTED: RefCell<Vec<(Uuid, BilledWorkspace, String)>> =
        const { RefCell::new(Vec::new()) };
    /// Workspaces whose unknown cost the user accepted, for this session.
    static ACCEPTED_UNKNOWN: RefCell<Vec<(Uuid, BilledWorkspace)>> =
        const { RefCell::new(Vec::new()) };
    /// Runs waiting for table plans, at most one for each window.
    static WAITING: RefCell<Vec<Waiting>> = const { RefCell::new(Vec::new()) };
}

/// A run that was held up, with the text it started with.
#[derive(Clone)]
struct HeldRun {
    connection: Uuid,
    tab_id: String,
    /// The choice of a connection that the tab was on.
    chosen: Option<(u64, u64)>,
    kql: String,
    start: usize,
}

struct Waiting {
    view: gpui::WeakEntity<AppView>,
    workspace: BilledWorkspace,
    run: HeldRun,
    /// Cancel, a newer run in the tab and a disconnect reach the run by this.
    held: super::held_run::HeldRun,
}

/// What "Run anyway" agrees to.
enum Accept {
    Query(BilledWorkspace),
    UnknownPlans(BilledWorkspace),
}

impl AppView {
    /// True when the run waits, for the table plans or for an answer. It then
    /// starts again with exactly this text.
    pub(super) fn hold_for_scan_cost(
        &mut self,
        tab_idx: usize,
        profile: &ConnectionProfile,
        kql: &str,
        start: usize,
        cx: &mut Context<Self>,
    ) -> bool {
        if !profile.database_type.is_kql() {
            return false;
        }
        let connection = profile.id.0;
        let Some(workspace) =
            cost_warnings::billed_workspace(&profile.server, profile.database.as_deref())
        else {
            return false;
        };
        let ask = cost_warnings::ask_without_plans(kql);
        if ask == Ask::Never
            || ACCEPTED.with_borrow(|list| {
                list.iter()
                    .any(|(id, on, text)| *id == connection && *on == workspace && text == kql)
            })
        {
            return false;
        }
        let Some(tab_id) = self.tabs.get(tab_idx).map(|tab| tab.id.clone()) else {
            return false;
        };
        let run = HeldRun {
            connection,
            tab_id,
            chosen: self.connection_choice(tab_idx),
            kql: kql.to_string(),
            start,
        };
        let tables = match cost_warnings::known(connection, &workspace) {
            Some(Plans::Known(tables)) => tables,
            Some(Plans::Unreadable) => {
                let accepted = ask == Ask::OncePerConnection
                    && ACCEPTED_UNKNOWN.with_borrow(|list| {
                        list.iter()
                            .any(|(id, accepted)| *id == connection && *accepted == workspace)
                    });
                if accepted {
                    return false;
                }
                let accept = match ask {
                    Ask::OncePerConnection => Accept::UnknownPlans(workspace),
                    _ => Accept::Query(workspace),
                };
                ask_before_run(unknown_wording(&accept), accept, run, cx);
                return true;
            }
            reading => {
                let first = reading.is_none();
                self.wait_for_plans(profile, workspace, (tab_idx, run), first, cx);
                return true;
            }
        };
        let Some(warning) = assess(kql, &tables) else {
            return false;
        };
        let question = wording(&warning, tables.scan_price.as_ref());
        ask_before_run(question, Accept::Query(workspace), run, cx);
        true
    }

    /// Hold `run` until the table plans are there; `read` starts reading them.
    fn wait_for_plans(
        &mut self,
        profile: &ConnectionProfile,
        workspace: BilledWorkspace,
        (tab_idx, run): (usize, HeldRun),
        read: bool,
        cx: &mut Context<Self>,
    ) {
        let connection = run.connection;
        let results = self.tabs[tab_idx].results.clone();
        let held = self.hold_run(tab_idx, &results, connection, cx);
        let view = cx.weak_entity();
        WAITING.with_borrow_mut(|waiting| {
            // The latest run of a window replaces the one before it.
            waiting.retain(|other| other.view != view);
            waiting.push(Waiting {
                view,
                workspace: workspace.clone(),
                run,
                held,
            });
        });
        self.set_status(
            StatusLevel::Busy,
            localization::text("kusto_studio.cost.warning.reading_plans"),
        );
        cx.notify();
        if !read {
            return;
        }
        let ticket = cost_warnings::begin(connection, workspace.clone());
        let profile = profile.clone();
        let target = workspace.clone();
        let task = crate::tokio_handle().spawn(async move {
            tokio::time::timeout(PLANS_TIMEOUT, read_plans(&profile, &target))
                .await
                .ok()
                .flatten()
        });
        cx.spawn(async move |_, cx| {
            let tables = task.await.ok().flatten();
            cx.update(|cx| plans_are_read(ticket, connection, &workspace, tables, cx));
        })
        .detach();
    }

    /// Run the held text, if its tab is still there and on the connection
    /// that it was meant for.
    fn start_held_kql(&mut self, run: HeldRun, cx: &mut Context<Self>) {
        let same_connection = self
            .active_profile
            .as_ref()
            .is_some_and(|p| p.id.0 == run.connection);
        match self.tab_index_by_id(&run.tab_id) {
            Some(tab) if self.connection_choice(tab) != run.chosen => {
                self.say_connection_changed(cx);
                cx.notify();
            }
            Some(tab) if same_connection => {
                let ready = localization::text("shell.status.ready");
                self.set_status(StatusLevel::Info, ready);
                self.pending.run_statement_selection = Some((run.kql, run.start));
                self.execute_query(tab, cx);
            }
            _ => self.report_held_run_dropped(cx),
        }
    }

    fn report_held_run_dropped(&mut self, cx: &mut Context<Self>) {
        self.set_status(
            StatusLevel::Info,
            localization::text("kusto_studio.cost.warning.not_run"),
        );
        cx.notify();
    }

    /// Turn a KQL tab's auto refresh off when its query calls a paid AI
    /// model, so a timer never repeats the charge.
    pub(super) fn refuse_paid_model_refresh(
        &mut self,
        tab_idx: usize,
        profile: &ConnectionProfile,
        kql: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        if !profile.database_type.is_kql() {
            return false;
        }
        let Some(plugin) = sqlly_lang::kql::paid_models::paid_model_call(kql) else {
            return false;
        };
        if let Some(tab) = self.tabs.get_mut(tab_idx) {
            tab.auto_refresh_secs = None;
            let results = tab.results.clone();
            results.update(cx, |view, cx| view.set_auto_refresh_secs(None, cx));
        }
        self.set_status(
            StatusLevel::Info,
            localization::format(
                "kusto_studio.cost.warning.auto_refresh_paid_model",
                &[("plugin", plugin)],
            ),
        );
        cx.notify();
        true
    }
}

/// Start the runs that waited for these plans, except those that were
/// stopped meanwhile.
pub(super) fn plans_are_read(
    ticket: PlanRead,
    connection: Uuid,
    workspace: &BilledWorkspace,
    tables: Option<WorkspaceTables>,
    cx: &mut App,
) {
    // False when the connection was closed or changed meanwhile.
    let current = cost_warnings::publish(ticket, tables);
    let ready: Vec<Waiting> = WAITING.with_borrow_mut(|waiting| {
        let (ready, rest) = std::mem::take(waiting)
            .into_iter()
            .partition(|own| own.run.connection == connection && own.workspace == *workspace);
        *waiting = rest;
        ready
    });
    for Waiting {
        view, run, held, ..
    } in ready
    {
        let _ = view.update(cx, |this, cx| {
            this.go_on(held, cx, |this, cx| {
                if current {
                    this.start_held_kql(run, cx);
                } else {
                    this.report_held_run_dropped(cx);
                }
            });
        });
    }
}

/// The plans of the workspace's tables, or `None` when Azure did not tell.
async fn read_plans(
    profile: &ConnectionProfile,
    workspace: &BilledWorkspace,
) -> Option<WorkspaceTables> {
    let cloud = Cloud::of(workspace.cloud)?;
    let read = async {
        let token = azure::management_token(profile, cloud, azure::transport()?).await?;
        azure::table_plans(&azure::transport()?, cloud, &workspace.name, &token).await
    };
    match read.await {
        Ok(settings) => WorkspaceTables::from_settings(settings),
        Err(problem) => {
            tracing::debug!(?problem, "Log Analytics table plans were not read");
            None
        }
    }
}

/// Ask, and start `run` again on "Run anyway".
fn ask_before_run(
    (message, detail): (String, String),
    accept: Accept,
    run: HeldRun,
    cx: &mut Context<AppView>,
) {
    // The question needs a window, so it opens on the next frame.
    cx.defer(move |app| {
        AppView::update_active_app_view(app, move |_, window, cx| {
            let run_label = localization::text("kusto_studio.cost.warning.run_button");
            let cancel = localization::text("kusto_studio.cost.warning.cancel_button");
            let answer = window.prompt(
                gpui::PromptLevel::Warning,
                &message,
                Some(&detail),
                &[
                    gpui::PromptButton::new(&run_label),
                    gpui::PromptButton::cancel(&cancel),
                ],
                cx,
            );
            cx.spawn_in(window, async move |this, cx| {
                let agreed = answer.await == Ok(0);
                let _ = this.update_in(cx, |this, _, cx| {
                    if !agreed {
                        this.report_held_run_dropped(cx);
                        return;
                    }
                    match accept {
                        Accept::Query(workspace) => ACCEPTED.with_borrow_mut(|list| {
                            list.push((run.connection, workspace, run.kql.clone()));
                        }),
                        Accept::UnknownPlans(workspace) => ACCEPTED_UNKNOWN
                            .with_borrow_mut(|list| list.push((run.connection, workspace))),
                    }
                    this.start_held_kql(run, cx);
                });
            })
            .detach();
        });
    });
}

fn asked_once() -> String {
    localization::text("kusto_studio.cost.warning.asked_once")
}

/// The question when the table plans could not be read.
fn unknown_wording(accept: &Accept) -> (String, String) {
    let lines = [
        localization::text("kusto_studio.cost.warning.unknown_plans"),
        localization::text("kusto_studio.cost.warning.unknown_plans_access"),
        match accept {
            Accept::Query(_) => asked_once(),
            Accept::UnknownPlans(_) => {
                localization::text("kusto_studio.cost.warning.unknown_plans_once")
            }
        },
    ];
    (
        localization::text("kusto_studio.cost.warning.unknown_question"),
        lines.join("\n\n"),
    )
}

fn number(value: Decimal) -> String {
    localization::decimal(value.to_display(), value.places().min(2))
}

/// The question and what is known behind it. Every missing figure is named
/// as unknown.
fn wording(warning: &ScanWarning, price: Option<&(Decimal, String)>) -> (String, String) {
    let mut lines = Vec::new();
    if warning.billed.is_empty() {
        if let ScanRange::Request(days) | ScanRange::FilterOnly(days) = warning.range {
            lines.push(localization::format(
                "kusto_studio.cost.warning.long_range",
                &[("days", number(days))],
            ));
        }
        lines.push(asked_once());
        return (
            localization::text("kusto_studio.cost.warning.wide_question"),
            lines.join("\n\n"),
        );
    }
    let tables: Vec<String> = warning
        .billed
        .iter()
        .map(|(name, plan)| {
            // Azure's own plan names.
            let plan = match plan {
                TablePlan::Analytics => "Analytics",
                TablePlan::Basic => "Basic",
                TablePlan::Auxiliary => "Auxiliary",
            };
            format!("{name} ({plan})")
        })
        .collect();
    lines.push(localization::format(
        "kusto_studio.cost.warning.billed_tables",
        &[("table_names", tables.join(", "))],
    ));
    lines.push(match warning.range {
        ScanRange::Request(days) => localization::format(
            "kusto_studio.cost.warning.request_range",
            &[("days", number(days))],
        ),
        ScanRange::FilterOnly(days) => localization::format(
            "kusto_studio.cost.warning.filter_range",
            &[("days", number(days))],
        ),
        ScanRange::Unknown => localization::text("kusto_studio.cost.warning.unknown_range"),
    });
    let known_size = match warning.range {
        ScanRange::Request(days) => warning.gb_per_day.zip(warning.gb).map(|s| (days, s)),
        _ => None,
    };
    lines.push(match (known_size, &warning.cost, price) {
        (Some((days, (per_day, gb))), Some((cost, currency)), Some((price, _))) => {
            localization::format(
                "kusto_studio.cost.warning.estimate",
                &[
                    ("per_day", number(per_day)),
                    ("days", number(days)),
                    ("gb", number(gb)),
                    (
                        "price",
                        localization::decimal(price.to_display(), price.places().min(6)),
                    ),
                    (
                        "cost",
                        localization::decimal(cost.to_display(), cost.places().min(4)),
                    ),
                    ("currency", currency.clone()),
                ],
            )
        }
        (Some((days, (per_day, gb))), _, _) => localization::format(
            "kusto_studio.cost.warning.size_only",
            &[
                ("per_day", number(per_day)),
                ("days", number(days)),
                ("gb", number(gb)),
            ],
        ),
        _ => localization::text("kusto_studio.cost.warning.unknown_cost"),
    });
    if warning.wide {
        lines.push(localization::text("kusto_studio.cost.warning.shorter"));
    }
    lines.push(localization::text(
        "kusto_studio.cost.warning.asked_once_billed",
    ));
    (
        localization::text("kusto_studio.cost.warning.billed_question"),
        lines.join("\n\n"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unknown_size_is_never_worded_as_a_cost() {
        let warning = ScanWarning {
            billed: vec![("Quiet_CL".to_string(), TablePlan::Basic)],
            range: ScanRange::Unknown,
            wide: true,
            gb_per_day: None,
            gb: None,
            cost: None,
        };
        let price = (Decimal::whole(1), "USD".to_string());
        let (_, detail) = wording(&warning, Some(&price));
        assert!(detail.contains("Quiet_CL (Basic)"), "{detail}");
        assert!(!detail.contains("USD"), "{detail}");
    }

    #[test]
    fn unread_plans_are_worded_as_an_unknown_cost() {
        let id = "11111111-2222-3333-4444-555555555555";
        let workspace =
            cost_warnings::billed_workspace("https://api.loganalytics.azure.com", Some(id));
        let (question, detail) = unknown_wording(&Accept::Query(workspace.unwrap()));
        assert_eq!(
            question,
            localization::text("kusto_studio.cost.warning.unknown_question")
        );
        assert!(detail.contains(&localization::text(
            "kusto_studio.cost.warning.unknown_plans"
        )));
    }
}
