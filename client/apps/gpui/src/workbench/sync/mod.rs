//! Verified Sync: pick two databases, compare, try it out, run it, and get a
//! receipt of what both sides hold afterwards. The work is
//! `sqlly_services::sync_job`; this edits its plan and shows its answers.

mod grids;
mod view;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use gpui::prelude::*;
use gpui::{AnyView, App, Context, Entity, Subscription, Window};
use gpui_component::IndexPath;
use gpui_component::input::{InputEvent, InputState, TextareaState};
use gpui_component::select::{SearchableVec, SelectEvent, SelectState};
use sqlly_core::{CellValue, ConnectionProfile};
use sqlly_datatable::SqllyDataTable;
use sqlly_lang::sqlmodel::ConnectionKind;
use sqlly_services::datacompare::proof::doubt::connection_key;
use sqlly_services::datacompare::proof::plan::Endpoint;
use sqlly_services::datacompare::proof::reader::Side;
use sqlly_services::datacompare::proof::rules::Tolerances;
use sqlly_services::sync_job::go::{Consent, Went, go};
use sqlly_services::sync_job::guard::{Guard, Safety, guard};
use sqlly_services::sync_job::plan::{Casing, Commit, SYNC_PLAN_VERSION, SyncPlan, SyncTable};
use sqlly_services::sync_job::profiles;
use sqlly_services::sync_job::prove::check_again;
use sqlly_services::sync_job::receipt::Receipt;
use sqlly_services::sync_job::resolve::{End, Resolution, candidates};
use sqlly_services::sync_job::run::{Ends, Found, OnStep, Preview, Step, SyncError, look, preview};
use tokio_util::sync::CancellationToken;

use self::grids::{preview_grids, receipt_table};
use super::WorkbenchContext;
use super::kit::{self, CancelOnDrop};
use crate::connection::ConnectionStore;
use crate::localization::{self, message, text};
use crate::migration_check::{database_list_sql, profile_label};
use crate::mutation_review::SafetyFeatures;

type Choice = SelectState<SearchableVec<String>>;
type Chosen = SelectEvent<SearchableVec<String>>;
type Grid = Entity<SqllyDataTable>;

pub fn build(ctx: WorkbenchContext, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| SyncView::new(ctx, window, cx)).into()
}

/// One of the two databases.
struct Pick {
    profile: Option<ConnectionProfile>,
    databases: Vec<String>,
    database: Option<String>,
    profile_select: Entity<Choice>,
    database_select: Entity<Choice>,
    listing: Option<CancelOnDrop>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Busy {
    Comparing,
    Previewing,
    Syncing,
    Checking,
}

struct SyncView {
    ctx: WorkbenchContext,
    connections: Vec<ConnectionProfile>,
    /// Source, then target.
    picks: [Pick; 2],
    picks_dirty: bool,
    from_query: bool,
    query: Entity<TextareaState>,
    into: Entity<InputState>,
    filter: Entity<InputState>,
    name: Entity<InputState>,
    typed: Entity<InputState>,
    saved: Entity<Choice>,
    /// Written into the inputs at the next render, which has the window.
    fill: Option<SyncPlan>,
    /// The plan as it stands; its tables are the chosen ones.
    plan: Option<SyncPlan>,
    /// Every table that could be chosen, as it would go into the plan.
    offered: Vec<SyncTable>,
    chosen: BTreeSet<usize>,
    /// The table whose columns are shown.
    open: Option<usize>,
    ends: Option<Ends>,
    found: Option<Arc<Found>>,
    resolution: Option<Resolution>,
    preview: Option<Preview>,
    preview_grids: Vec<(String, Grid)>,
    /// The removals of this preview were agreed to.
    agreed: bool,
    receipt: Option<Receipt>,
    receipt_grid: Option<Grid>,
    busy: Option<Busy>,
    step: Option<Step>,
    task: Option<CancelOnDrop>,
    stop: CancellationToken,
    errors: Vec<String>,
    notice: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl SyncView {
    fn new(ctx: WorkbenchContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut connections = ctx.connections();
        connections.sort_by_key(profile_label);
        let mut subscriptions = Vec::new();
        let source = Self::pick(0, ctx.profile.clone(), window, cx, &mut subscriptions);
        let target = Self::pick(1, None, window, cx, &mut subscriptions);
        let input = |key: &'static str, window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| {
                let hint = localization::input_placeholder(window, cx, key);
                InputState::new(window, cx).placeholder(hint)
            })
        };
        let query = cx.new(|cx| TextareaState::new(window, cx).rows(4).placeholder("SELECT"));
        let into = input("workbench.sync.into_hint", window, cx);
        let filter = input("workbench.sync.filter_hint", window, cx);
        let name = input("workbench.sync.name_hint", window, cx);
        let typed = input("workbench.sync.typed_hint", window, cx);
        for input in [&filter, &name, &typed] {
            subscriptions.push(cx.subscribe(input, |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }));
        }
        subscriptions.push(cx.subscribe(&query, |this, _, event: &InputEvent, cx| {
            this.typed_into(event, cx);
        }));
        subscriptions.push(cx.subscribe(&into, |this, _, event: &InputEvent, cx| {
            this.typed_into(event, cx);
        }));
        let saved = Self::choice(window, cx);
        subscriptions.push(
            cx.subscribe_in(&saved, window, |this, _, event: &Chosen, _, cx| {
                let SelectEvent::Confirm(Some(name)) = event else {
                    return;
                };
                let found = profiles::profile_dir().and_then(|dir| profiles::find(&dir, name));
                if let Some(plan) = found {
                    this.adopt(plan, cx);
                }
            }),
        );
        let mut this = Self {
            ctx,
            connections,
            picks: [source, target],
            picks_dirty: true,
            from_query: false,
            query,
            into,
            filter,
            name,
            typed,
            saved,
            fill: None,
            plan: None,
            offered: Vec::new(),
            chosen: BTreeSet::new(),
            open: None,
            ends: None,
            found: None,
            resolution: None,
            preview: None,
            preview_grids: Vec::new(),
            agreed: false,
            receipt: None,
            receipt_grid: None,
            busy: None,
            step: None,
            task: None,
            stop: CancellationToken::new(),
            errors: Vec::new(),
            notice: None,
            _subscriptions: subscriptions,
        };
        this.list_databases(0, None, cx);
        this
    }

    fn choice(window: &mut Window, cx: &mut Context<Self>) -> Entity<Choice> {
        cx.new(|cx| {
            SelectState::new(SearchableVec::new(Vec::<String>::new()), None, window, cx)
                .searchable(true)
        })
    }

    fn pick(
        end: usize,
        profile: Option<ConnectionProfile>,
        window: &mut Window,
        cx: &mut Context<Self>,
        subscriptions: &mut Vec<Subscription>,
    ) -> Pick {
        let profile_select = Self::choice(window, cx);
        let database_select = Self::choice(window, cx);
        subscriptions.push(cx.subscribe_in(
            &profile_select,
            window,
            move |this, _, event: &Chosen, _, cx| {
                let SelectEvent::Confirm(label) = event;
                let profile = label.as_ref().and_then(|label| {
                    let mut all = this.connections.iter();
                    all.find(|p| profile_label(p) == *label).cloned()
                });
                this.picks[end].profile = profile;
                this.forget(cx);
                this.list_databases(end, None, cx);
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &database_select,
            window,
            move |this, _, event: &Chosen, _, cx| {
                let SelectEvent::Confirm(name) = event;
                this.picks[end].database.clone_from(name);
                this.forget(cx);
            },
        ));
        Pick {
            profile,
            databases: Vec::new(),
            database: None,
            profile_select,
            database_select,
            listing: None,
        }
    }

    /// Fill the database list of one side; `wanted` is chosen if it is there.
    fn list_databases(&mut self, end: usize, wanted: Option<String>, cx: &mut Context<Self>) {
        self.picks_dirty = true;
        let pick = &mut self.picks[end];
        pick.listing = None;
        pick.databases.clear();
        pick.database = None;
        let Some(profile) = pick.profile.clone() else {
            return;
        };
        let own = profile.database.clone().filter(|name| !name.is_empty());
        let Some(sql) = database_list_sql(profile.database_type) else {
            // One database per connection: a file, or an Oracle service. The
            // command line names a file's database the same way.
            let file = profile.database_type.connection_kind() == ConnectionKind::SqliteFile;
            let name = own.or_else(|| file.then(|| "main".to_string()));
            let name = name.unwrap_or_else(|| profile.server.clone());
            pick.databases = vec![name.clone()];
            pick.database = Some(name);
            cx.notify();
            return;
        };
        let wanted = wanted.or(own);
        let guard = kit::run_read(&self.ctx, &profile, sql, cx, move |this, result, _| {
            let pick = &mut this.picks[end];
            match result {
                Ok(table) => {
                    pick.databases = table
                        .rows
                        .iter()
                        .filter_map(|row| match row.first() {
                            Some(CellValue::String(name)) => Some(name.clone()),
                            _ => None,
                        })
                        .collect();
                }
                Err(error) => this.errors = vec![error.to_string()],
            }
            // A login that may not list databases still has its own.
            if let Some(name) = wanted {
                if !pick.databases.contains(&name) {
                    pick.databases.insert(0, name.clone());
                }
                pick.database = Some(name);
            }
            pick.listing = None;
            this.picks_dirty = true;
        });
        self.picks[end].listing = Some(guard);
        cx.notify();
    }

    fn side(&self, end: usize) -> Option<Side> {
        let pick = &self.picks[end];
        // As it is saved now, with today's login and safety settings.
        let id = pick.profile.as_ref()?.id;
        let now = self.ctx.connections().into_iter().find(|p| p.id == id);
        let mut profile = now.or_else(|| pick.profile.clone())?;
        let name = pick.database.clone()?;
        let kind = profile.database_type.connection_kind();
        if database_list_sql(profile.database_type).is_some() || kind == ConnectionKind::SqliteFile
        {
            profile.database = Some(name);
        }
        let queries = self.ctx.services(&profile).queries;
        let masking =
            <crate::masking_rules::MaskingRules as crate::preferences::MaskingRulesFile>::load();
        Side::new(profile, queries, masking)
    }

    fn safety(profile: &ConnectionProfile) -> Safety {
        let safety = SafetyFeatures::effective_for_profile(profile, ConnectionStore::global());
        Safety {
            production: safety.is_production
                || safety
                    .production_guard()
                    .forces_select_only(None, Instant::now()),
            select_only: safety.selects_only(),
            rolls_back: safety.use_outer_transaction_rollback_scope,
        }
    }

    /// `used` with the safety settings its connection has now.
    fn as_saved_now(used: &ConnectionProfile) -> ConnectionProfile {
        let Some(mut now) = ConnectionStore::global().get(used.id.0) else {
            return used.clone();
        };
        now.database = used.database.clone();
        now.runtime_entra_access_token = used.runtime_entra_access_token.clone();
        now.runtime_cloud_iam_token = used.runtime_cloud_iam_token.clone();
        now.runtime_database_user = used.runtime_database_user.clone();
        now
    }

    /// What the target is, as its connection says now.
    fn guard(&self) -> Option<Guard> {
        let profile = self.picks[1].profile.as_ref()?;
        Some(guard(profile, Self::safety(profile)))
    }

    fn typed_into(&mut self, event: &InputEvent, cx: &mut Context<Self>) {
        // While a plan is written into the inputs they agree with it.
        if matches!(event, InputEvent::Change) && !self.inputs_match(cx) {
            self.forget(cx);
        }
    }

    fn inputs_match(&self, cx: &App) -> bool {
        let Some(plan) = self.plan.as_ref().or(self.fill.as_ref()) else {
            return true;
        };
        let Some(query) = &plan.query else {
            return true;
        };
        let into = plan.tables.first().map(|t| t.target.to_string());
        *query == *self.query.read(cx).value() && into.unwrap_or_default() == self.target_name(cx)
    }

    fn target_name(&self, cx: &App) -> String {
        self.into.read(cx).value().trim().to_string()
    }

    /// The choices changed, so everything read for them is out of date.
    fn forget(&mut self, cx: &mut Context<Self>) {
        self.task = None;
        self.busy = None;
        self.step = None;
        self.plan = None;
        self.ends = None;
        self.found = None;
        self.resolution = None;
        self.offered.clear();
        self.chosen.clear();
        self.open = None;
        self.receipt = None;
        self.receipt_grid = None;
        self.fill = None;
        self.errors.clear();
        self.forget_preview();
        cx.notify();
    }

    fn forget_preview(&mut self) {
        self.preview = None;
        self.preview_grids.clear();
        self.agreed = false;
        self.notice = None;
    }

    /// Run one piece of work with its progress. Stop asks it to end and still
    /// brings its answer; closing the tab stops it as well.
    fn start<T, F>(
        &mut self,
        busy: Busy,
        ends: Ends,
        cx: &mut Context<Self>,
        work: impl FnOnce(Ends, CancellationToken, OnStep) -> F + 'static,
        done: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
    ) where
        T: Send + 'static,
        F: Future<Output = Result<T, SyncError>> + Send + 'static,
    {
        let (tx, mut rx) = tokio::sync::watch::channel(None::<Step>);
        let on: OnStep = Arc::new(move |step| {
            let _ = tx.send(Some(step));
        });
        let stop = CancellationToken::new();
        let running = matches!(busy, Busy::Syncing)
            .then(|| crate::quit_question::begin_job("workbench.sync.tab_title", cx));
        let profiles = [&ends.source, &ends.target].map(|side| (*side.profile).clone());
        let how = kit::How {
            stop: Some(stop.clone()),
            ..Default::default()
        };
        let task = kit::run_signed_with(
            &self.ctx,
            profiles,
            how,
            cx,
            move |[source, target], stop| {
                let mut ends = ends;
                ends.source.profile = Arc::new(source);
                ends.target.profile = Arc::new(target);
                let work = work(ends, stop, on);
                async move {
                    let _running = running;
                    Ok(work.await)
                }
            },
            move |this: &mut Self, result, cx| {
                this.busy = None;
                this.step = None;
                match result {
                    Ok(Ok(value)) => done(this, value, cx),
                    Ok(Err(error)) => {
                        this.errors = error.messages().iter().map(message).collect();
                    }
                    Err(error) => this.errors = vec![error.to_string()],
                }
            },
        );
        self.errors.clear();
        self.notice = None;
        self.busy = Some(busy);
        self.stop = stop;
        self.task = Some(task);
        cx.spawn(async move |weak, cx| {
            // Ends with the work, which holds the sender.
            while rx.changed().await.is_ok() {
                let step = rx.borrow_and_update().clone();
                let alive = weak.update(cx, |this, cx| {
                    if this.busy.is_some() {
                        this.step = step;
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    return;
                }
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(100))
                    .await;
            }
        })
        .detach();
        cx.notify();
    }

    fn draft(&self, ends: &Ends, cx: &App) -> SyncPlan {
        let endpoint = |side: &Side| Endpoint {
            connection: side.profile.name.clone(),
            database: side.profile.database.clone(),
            schemas: Vec::new(),
        };
        let name = self.name.read(cx).value().trim().to_string();
        SyncPlan {
            version: SYNC_PLAN_VERSION,
            name: if name.is_empty() {
                format!(
                    "{} - {}",
                    ends.source.profile.name, ends.target.profile.name
                )
            } else {
                name
            },
            source: endpoint(&ends.source),
            target: endpoint(&ends.target),
            source_key: connection_key(&ends.source.profile),
            target_key: connection_key(&ends.target.profile),
            query: self
                .from_query
                .then(|| self.query.read(cx).value().to_string()),
            tables: Vec::new(),
            casing: Casing::usual(ends.target.profile.database_type),
            commit: Commit::Whole,
            lock_target: false,
            tolerances: Tolerances::default(),
            different_databases: false,
        }
    }

    /// Read both sides, for a new plan or for the one that was opened.
    fn compare(&mut self, cx: &mut Context<Self>) {
        let (Some(source), Some(target)) = (self.side(0), self.side(1)) else {
            self.errors = vec![text("workbench.sync.choose_both")];
            cx.notify();
            return;
        };
        let ends = Ends { source, target };
        let opened = self.plan.take().or_else(|| self.fill.take());
        let into = self.target_name(cx);
        if opened.is_none()
            && self.from_query
            && (into.is_empty() || self.query.read(cx).value().trim().is_empty())
        {
            self.errors = vec![text("workbench.sync.query_needed")];
            cx.notify();
            return;
        }
        let plan = opened.clone().unwrap_or_else(|| self.draft(&ends, cx));
        // Kept, so that a failed comparison can be tried again.
        self.plan = opened;
        self.forget_preview();
        let asks = plan.clone();
        self.start(
            Busy::Comparing,
            ends.clone(),
            cx,
            move |reads, cancel, _| async move {
                let schemas = (&asks.source.schemas[..], &asks.target.schemas[..]);
                look(&reads, schemas, asks.query.as_deref(), &cancel).await
            },
            move |this, found, cx| this.compared(found, ends, plan, &into, cx),
        );
    }

    fn compared(
        &mut self,
        found: Found,
        ends: Ends,
        plan: SyncPlan,
        into: &str,
        cx: &mut Context<Self>,
    ) {
        let mut offered = if plan.query.is_some() {
            Vec::new()
        } else {
            let source = End {
                side: &ends.source,
                catalog: &found.source,
            };
            let target = End {
                side: &ends.target,
                catalog: &found.target,
            };
            candidates(source, target, &plan)
        };
        let mut chosen = BTreeSet::new();
        // An opened plan's own choices go over what is offered.
        for table in &plan.tables {
            let at = offered.iter().position(|o| o.source == table.source);
            let at = at.unwrap_or_else(|| {
                offered.push(table.clone());
                offered.len() - 1
            });
            offered[at] = table.clone();
            chosen.insert(at);
        }
        if plan.query.is_some() && offered.is_empty() {
            offered.push(found.query_target(ends.target.dialect, into));
            chosen.insert(0);
        }
        self.offered = offered;
        self.chosen = chosen;
        self.plan = Some(plan);
        self.ends = Some(ends);
        self.found = Some(Arc::new(found));
        self.changed(cx);
    }

    /// Put the choices into the plan and work out what they mean.
    fn changed(&mut self, cx: &mut Context<Self>) {
        self.forget_preview();
        self.receipt = None;
        self.receipt_grid = None;
        let (Some(plan), Some(ends), Some(found)) = (&mut self.plan, &self.ends, &self.found)
        else {
            return;
        };
        plan.tables = self
            .chosen
            .iter()
            .map(|at| self.offered[*at].clone())
            .collect();
        self.resolution = (!plan.tables.is_empty()).then(|| found.resolve(plan, ends, &[]));
        cx.notify();
    }

    /// Whether the plan was made for other databases than the chosen ones.
    fn is_moved(&self) -> bool {
        let (Some(plan), Some(ends)) = (&self.plan, &self.ends) else {
            return false;
        };
        self.found.is_some()
            && (plan.source_key != connection_key(&ends.source.profile)
                || plan.target_key != connection_key(&ends.target.profile))
    }

    /// Make the opened plan one for the databases chosen above.
    fn use_these(&mut self, cx: &mut Context<Self>) {
        if let (Some(plan), Some(ends)) = (&mut self.plan, &self.ends) {
            let made = |side: &Side, schemas: &[String]| Endpoint {
                connection: side.profile.name.clone(),
                database: side.profile.database.clone(),
                schemas: schemas.to_vec(),
            };
            plan.source = made(&ends.source, &plan.source.schemas);
            plan.target = made(&ends.target, &plan.target.schemas);
            plan.source_key = connection_key(&ends.source.profile);
            plan.target_key = connection_key(&ends.target.profile);
            // That was confirmed about the others.
            plan.different_databases = false;
        }
        self.changed(cx);
    }

    fn edit(&mut self, at: usize, change: impl FnOnce(&mut SyncTable), cx: &mut Context<Self>) {
        if let Some(table) = self.offered.get_mut(at) {
            change(table);
            self.changed(cx);
        }
    }

    fn try_out(&mut self, cx: &mut Context<Self>) {
        let (Some(plan), Some(ends), Some(found)) =
            (self.plan.clone(), self.ends.clone(), self.found.clone())
        else {
            return;
        };
        self.forget_preview();
        self.start(
            Busy::Previewing,
            ends,
            cx,
            move |ends, cancel, on| async move { preview(&found, &plan, &ends, &cancel, &on).await },
            |this, seen, cx| {
                this.preview_grids = preview_grids(&seen, cx);
                this.preview = Some(seen);
            },
        );
    }

    /// Whether Sync may be pressed: tried out, agreed to, and not production.
    fn is_ready(&self, cx: &App) -> bool {
        let (Some(seen), Some(guard)) = (&self.preview, self.guard()) else {
            return false;
        };
        let Some(target) = &self.picks[1].profile else {
            return false;
        };
        self.busy.is_none()
            && (seen.removals() == 0 || self.agreed)
            && guard.is_open(target, &self.typed.read(cx).value())
    }

    fn sync(&mut self, cx: &mut Context<Self>) {
        if !self.is_ready(cx) {
            return;
        }
        // Opened again: the connection's safety settings may be new.
        let (Some(plan), Some(source), Some(target), Some(seen)) =
            (self.plan.clone(), self.side(0), self.side(1), &self.preview)
        else {
            return;
        };
        let consent = Consent {
            typed_name: self.typed.read(cx).value().to_string(),
            removals: seen.removals(),
        };
        let ends = Ends { source, target };
        self.ends = Some(ends.clone());
        self.start(
            Busy::Syncing,
            ends,
            cx,
            move |mut ends, cancel, on| {
                // Asked for only now: the sign-in may have taken minutes, and
                // the target may be a production one by now.
                let target = Self::as_saved_now(&ends.target.profile);
                let safety = Self::safety(&target);
                ends.target.profile = Arc::new(target);
                async move {
                    let dir = profiles::receipt_dir();
                    let by = format!("SQLly {}", crate::about::APP_VERSION);
                    let keep = (by.as_str(), dir.as_deref());
                    go(&plan, &ends, safety, &consent, keep, &cancel, &on).await
                }
            },
            |this, went: Went, cx| {
                this.forget_preview();
                // The target is not what was read any more. Compare reads it
                // again, for the same plan.
                this.found = None;
                this.resolution = None;
                this.errors = went.warnings.iter().map(message).collect();
                this.show_receipt(went.receipt, cx);
            },
        );
    }

    fn show_receipt(&mut self, receipt: Receipt, cx: &mut Context<Self>) {
        self.receipt_grid = kit::grid(&receipt_table(&receipt), cx);
        self.receipt = Some(receipt);
        cx.notify();
    }

    fn check_again(&mut self, cx: &mut Context<Self>) {
        let (Some(receipt), Some(source), Some(target)) =
            (self.receipt.clone(), self.side(0), self.side(1))
        else {
            return;
        };
        let ends = Ends { source, target };
        self.start(
            Busy::Checking,
            ends,
            cx,
            move |ends, cancel, on| async move { check_again(&receipt, &ends, &cancel, &on).await },
            |this, receipt, cx| this.show_receipt(receipt, cx),
        );
    }

    /// Point both sides at the connections of an opened plan. They are read
    /// only when Compare is pressed.
    fn adopt(&mut self, plan: SyncPlan, cx: &mut Context<Self>) {
        self.forget(cx);
        for (end, endpoint) in [&plan.source, &plan.target].into_iter().enumerate() {
            let named = &endpoint.connection;
            let profile = self
                .connections
                .iter()
                .find(|p| p.name == *named || p.id.0.to_string() == *named)
                .cloned();
            if profile.is_none() {
                self.errors.push(localization::format(
                    "results.migration_check.connection_missing",
                    &[("connection_name", named)],
                ));
            }
            self.picks[end].profile = profile;
            self.list_databases(end, endpoint.database.clone(), cx);
            if let Some(database) = &endpoint.database
                && self.picks[end].databases.is_empty()
            {
                // Usable before the list arrives.
                self.picks[end].databases = vec![database.clone()];
                self.picks[end].database = Some(database.clone());
            }
        }
        self.from_query = plan.query.is_some();
        self.fill = Some(plan);
        cx.notify();
    }

    /// Open a plan or a receipt; a receipt can be checked again.
    fn open_file(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        cx.spawn(async move |weak, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let read = cx
                .background_spawn(async move { std::fs::read_to_string(path) })
                .await;
            weak.update(cx, |this, cx| {
                let text = match read {
                    Ok(text) => text,
                    Err(error) => {
                        this.errors = vec![error.to_string()];
                        cx.notify();
                        return;
                    }
                };
                // Only a receipt has a plan inside.
                let is_receipt = serde_json::from_str::<serde_json::Value>(&text)
                    .is_ok_and(|value| value.get("plan").is_some());
                let opened = if is_receipt {
                    Receipt::from_json(&text).map(|receipt| {
                        this.adopt(receipt.plan.clone(), cx);
                        this.show_receipt(receipt, cx);
                    })
                } else {
                    SyncPlan::from_json(&text).map(|plan| this.adopt(plan, cx))
                };
                if let Err(error) = opened {
                    this.errors = vec![message(error)];
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn save_file(&self, name: &str, text: String, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_new_path(&crate::results::default_export_directory(), Some(name));
        cx.spawn(async move |weak, cx| {
            let Ok(Ok(Some(path))) = rx.await else {
                return;
            };
            let to: PathBuf = path.clone();
            let written = cx
                .background_spawn(async move { profiles::write_whole(&to, &text) })
                .await;
            weak.update(cx, |this, cx| {
                match written {
                    Ok(()) => this.notice = Some(saved(&path.display().to_string())),
                    Err(error) => this.errors = vec![error.to_string()],
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The plan under the name in the input.
    fn named_plan(&self, cx: &App) -> Option<SyncPlan> {
        let mut plan = self.plan.clone().filter(|p| !p.tables.is_empty())?;
        let name = self.name.read(cx).value().trim().to_string();
        if !name.is_empty() {
            plan.name = name;
        }
        Some(plan)
    }

    fn save_profile(&mut self, cx: &mut Context<Self>) {
        let (Some(plan), Some(dir)) = (self.named_plan(cx), profiles::profile_dir()) else {
            return;
        };
        match profiles::save(&dir, &plan) {
            Ok(()) => self.notice = Some(saved(&plan.name)),
            Err(error) => self.errors = vec![error.to_string()],
        }
        self.picks_dirty = true;
        cx.notify();
    }

    fn delete_profile(&mut self, name: &str, cx: &mut Context<Self>) {
        if let Some(dir) = profiles::profile_dir()
            && let Err(error) = profiles::delete(&dir, name)
        {
            self.errors = vec![error.to_string()];
        }
        self.picks_dirty = true;
        cx.notify();
    }

    /// Selects and inputs can only be set with the window at hand.
    fn fill_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(plan) = self.fill.take() {
            let into = plan.tables.first().map(|t| t.target.to_string());
            for (input, value) in [
                (&self.name, Some(plan.name.clone())),
                (&self.into, into.filter(|_| plan.query.is_some())),
            ] {
                let value = value.unwrap_or_default();
                input.update(cx, |input, cx| input.set_value(value, window, cx));
            }
            let query = plan.query.clone().unwrap_or_default();
            self.query
                .update(cx, |input, cx| input.set_value(query, window, cx));
            self.plan = Some(plan);
        }
        if !std::mem::take(&mut self.picks_dirty) {
            return;
        }
        let labels: Vec<String> = self.connections.iter().map(profile_label).collect();
        for pick in &self.picks {
            let chosen = pick.profile.as_ref();
            let at = self
                .connections
                .iter()
                .position(|p| chosen.is_some_and(|c| c.id == p.id));
            pick.profile_select.update(cx, |select, cx| {
                select.set_items(SearchableVec::new(labels.clone()), window, cx);
                select.set_selected_index(at.map(IndexPath::new), window, cx);
            });
            let at = pick
                .databases
                .iter()
                .position(|d| Some(d) == pick.database.as_ref());
            pick.database_select.update(cx, |select, cx| {
                select.set_items(SearchableVec::new(pick.databases.clone()), window, cx);
                select.set_selected_index(at.map(IndexPath::new), window, cx);
            });
        }
        let (plans, unreadable) = profiles::profile_dir()
            .map(|dir| profiles::list(&dir))
            .unwrap_or_default();
        let unreadable = (unreadable > 0).then(|| {
            localization::format(
                "workbench.sync.profiles_unreadable",
                &[("file_count", localization::count(unreadable))],
            )
        });
        if let Some(error) = unreadable
            && !self.errors.contains(&error)
        {
            self.errors.push(error);
        }
        let names: Vec<String> = plans.into_iter().map(|p| p.name).collect();
        self.saved.update(cx, |select, cx| {
            let at = select
                .selected_value()
                .and_then(|chosen| names.iter().position(|name| name == chosen));
            select.set_items(SearchableVec::new(names), window, cx);
            select.set_selected_index(at.map(IndexPath::new), window, cx);
        });
    }
}

fn saved(what: &str) -> String {
    localization::format("workbench.sync.saved", &[("name", what)])
}
