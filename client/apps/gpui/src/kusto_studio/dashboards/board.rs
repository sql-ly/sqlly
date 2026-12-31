//! One open dashboard: its filters, its tiles' runs, and when they run
//! again. Drawing is in `view.rs`, the editor in `edit.rs`.

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use gpui::prelude::*;
use gpui::{AnyWindowHandle, App, Context, Entity, Subscription, Task, Window};
use gpui_component::WindowExt as _;
use gpui_component::input::{InputEvent, InputState, TextareaState};
use gpui_component::notification::Notification;
use sqlly_core::kusto_endpoint::KustoEndpoint;
use sqlly_kusto::RawTable;
use sqlly_kusto::dashboard::adx::Issue;
use sqlly_kusto::dashboard::schedule::Every;
use sqlly_kusto::dashboard::{
    Alert, AlertState, BindError, Binding, Choices, Clock, Dashboard, DataSource, Notice,
    OptionList, ParamKind, ParamValue, Place, Reading, Selection, SourceRef, Standing, Tile,
    choices_from, standing,
};

use sqlly_lang::kql::outside::{OutsideContact, outside_contacts};

use super::store::{Mark, SaveError, Store};
use super::tile::Drawing;
use crate::extent_xray::model::FetchError;
use crate::kusto_studio::StudioContext;
use crate::kusto_studio::kit::{self, AnswerMasks, CancelOnDrop};
use crate::localization;

/// Tiles of one dashboard on the cluster at once. The rest wait their turn.
const AT_ONCE: usize = 6;
/// How often the refresh clock looks.
const TICK: Duration = Duration::from_secs(5);
const SAVE_AFTER: Duration = Duration::from_millis(600);

/// Why a query was not sent, or gave nothing.
#[derive(Clone, Debug)]
pub(super) enum Failure {
    Fetch(FetchError),
    Bind(BindError),
    /// The tile's data source is another cluster than the connection's.
    OtherCluster(String),
    /// Dashboards only read.
    NotRead,
    Empty,
}

/// A query with its filters filled in and the place it runs.
pub(super) struct Plan {
    pub ctx: StudioContext,
    pub text: String,
    /// The database and the query with a moving range left moving: what a
    /// shown result is compared with.
    pub key: String,
    /// The same query without the database, for a schedule.
    pub moving: String,
}

impl Plan {
    /// Whether the query, shared base queries included, calls an AI model
    /// billed per call.
    pub fn calls_paid_model(&self) -> bool {
        sqlly_lang::kql::paid_models::paid_model_call(&self.text).is_some()
    }
}

/// Why a query is not sent until someone asks for it.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Hold {
    /// It calls an AI model billed per call.
    pub paid: bool,
    /// What it reaches outside the cluster, in a dashboard from a file.
    pub contacts: Vec<String>,
}

/// Which value lists to load.
#[derive(Clone, Copy)]
pub(super) enum Lists<'a> {
    /// Those whose query changed, except the ones that wait for a click.
    Needed,
    /// All of them, by a click on the board. One that waits runs only where
    /// its filter is in view, as that is where it says what it contacts.
    Asked,
    /// This filter's, by a click.
    One(&'a str),
}

/// What a board starts with besides the dashboard.
#[derive(Default)]
pub(super) struct Opening {
    /// `None` in the full window, which never saves.
    pub store: Option<Store>,
    pub mark: Mark,
    pub values: BTreeMap<String, ParamValue>,
    /// The first page when absent.
    pub page: Option<String>,
    pub allowed: HashSet<String>,
}

pub(super) struct Shown {
    /// Without the values of masked columns.
    pub table: Rc<RawTable>,
    pub masks: AnswerMasks,
    pub key: String,
    pub at: DateTime<Utc>,
    pub drawing: Drawing,
}

impl Shown {
    pub fn hides(&self, column: &str) -> bool {
        let at = self.table.column(&[column]);
        at.is_some_and(|at| self.masks.hides(at))
    }
}

#[derive(Default)]
pub(super) struct TileRun {
    pub running: Option<CancelOnDrop>,
    pub queued: bool,
    /// The [`Plan::key`] sent last, whatever came of it.
    tried: Option<String>,
    pub ended: Option<DateTime<Utc>>,
    pub failed: Option<Failure>,
    pub shown: Option<Shown>,
    pub alert: AlertState,
    pub reading: Option<Reading>,
}

impl TileRun {
    pub fn busy(&self) -> bool {
        self.queued || self.running.is_some()
    }

    /// Whether `key` was sent last, or is what the shown result answers.
    fn answers(&self, key: &str) -> bool {
        self.tried.as_deref() == Some(key) || self.shown.as_ref().is_some_and(|s| s.key == key)
    }
}

/// The run of a filter's value list.
#[derive(Default)]
pub(super) struct ListRun {
    pub running: Option<CancelOnDrop>,
    tried: Option<String>,
    pub failed: Option<Failure>,
    /// The value column named in the filter is not in the result.
    pub no_column: Option<String>,
    /// The value column is masked, so there is no list.
    pub masked: bool,
    masks: Option<AnswerMasks>,
    /// Set while the list is not loaded because it waits for a click.
    pub waits: Option<Hold>,
}

/// What the editor shows.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Target {
    Board,
    Tile(String),
    Filter(String),
    Source(String),
    Base(String),
}

pub(super) enum Field {
    // The subscriptions are held so edits keep arriving, never read.
    Line(Entity<InputState>, #[allow(dead_code)] Subscription),
    Code(Entity<TextareaState>, #[allow(dead_code)] Subscription),
}

/// The parts an import or export could not carry over.
pub(super) struct Report {
    pub exported: bool,
    pub issues: Vec<Issue>,
}

pub(super) struct Drag {
    pub tile: String,
    pub from: gpui::Point<gpui::Pixels>,
    pub place: Place,
    pub resize: bool,
    /// Where every tile was, so dragging back undoes the pushing.
    pub before: Vec<(String, Place)>,
}

pub(super) struct Board {
    pub ctx: StudioContext,
    /// `None` in the full window, which never saves.
    store: Option<Store>,
    pub mark: Mark,
    /// The [`OutsideContact::id`]s someone started a query with, until the
    /// dashboard is closed.
    pub allowed: HashSet<String>,
    window: AnyWindowHandle,
    pub doc: Dashboard,
    pub page: String,
    pub values: BTreeMap<String, ParamValue>,
    pub options: BTreeMap<String, OptionList>,
    pub lists: HashMap<String, ListRun>,
    pub runs: HashMap<String, TileRun>,
    queue: VecDeque<String>,
    /// Set by each draw and cleared by each tick: a tab nobody looks at
    /// sends no queries.
    pub drawn: bool,
    pub width: Rc<Cell<f32>>,
    pub editing: bool,
    pub target: Target,
    pub fields: HashMap<String, Field>,
    /// The filter whose values are listed under the filter bar.
    pub open_filter: Option<String>,
    pub search: String,
    pub custom_range: (String, String),
    pub report: Option<Report>,
    pub notice: Option<String>,
    pub drag: Option<Drag>,
    pub every: Every,
    /// The command that schedules the notebook just saved.
    pub command: Option<String>,
    dirty: bool,
    /// Why the last changes are not saved.
    pub unsaved: Option<SaveError>,
    saving: Option<Task<()>>,
    _ticker: Task<()>,
}

impl Board {
    pub fn new(
        ctx: StudioContext,
        doc: Dashboard,
        opening: Opening,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let ticker = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(TICK).await;
                if this.update(cx, |this, cx| this.tick(cx)).is_err() {
                    return;
                }
            }
        });
        cx.on_release(|this, _| {
            let (true, Some(store)) = (this.dirty, &this.store) else {
                return;
            };
            // Nobody is left to ask, so changes that clash go into a copy.
            let kept = match store.save(&this.doc, &this.mark) {
                Ok(_) => Ok(()),
                Err(SaveError::Changed | SaveError::Gone) => store
                    .add(&super::copy_of(&this.doc), this.mark.imported)
                    .map(|_| ()),
                Err(SaveError::Failed(problem)) => Err(problem),
            };
            if let Err(problem) = kept {
                tracing::warn!("changes to a dashboard were lost: {problem}");
            }
        })
        .detach();
        let Opening {
            store,
            mark,
            values,
            page,
            allowed,
        } = opening;
        let page = page
            .filter(|id| doc.pages.iter().any(|p| p.id == *id))
            .or_else(|| doc.pages.first().map(|p| p.id.clone()))
            .unwrap_or_default();
        let mut board = Self {
            ctx,
            store,
            mark,
            allowed,
            window: window.window_handle(),
            doc,
            page,
            values,
            options: BTreeMap::new(),
            lists: HashMap::new(),
            runs: HashMap::new(),
            queue: VecDeque::new(),
            drawn: true,
            width: Rc::new(Cell::new(900.0)),
            editing: false,
            target: Target::Board,
            fields: HashMap::new(),
            open_filter: None,
            search: String::new(),
            custom_range: Default::default(),
            report: None,
            notice: None,
            drag: None,
            every: Every::default(),
            command: None,
            dirty: false,
            unsaved: None,
            saving: None,
            _ticker: ticker,
        };
        board.load_lists(Lists::Needed, cx);
        board.run_needed(cx);
        board
    }

    // ---- What to send -------------------------------------------------

    fn binding(&self) -> Binding<'_> {
        Binding {
            dashboard: &self.doc,
            values: &self.values,
            options: &self.options,
            now: Utc::now(),
        }
    }

    pub fn value(&self, parameter: &str) -> Option<ParamValue> {
        let parameter = self.doc.parameter(parameter)?;
        Some(
            self.values
                .get(&parameter.id)
                .cloned()
                .unwrap_or_else(|| parameter.default_value()),
        )
    }

    pub fn plan(&self, query: &str, source: &SourceRef) -> Result<Plan, Failure> {
        if query.trim().is_empty() {
            return Err(Failure::Empty);
        }
        let binding = self.binding();
        let mut ctx = self.ctx.clone();
        if let Some(source) = binding.source(source).map_err(Failure::Bind)? {
            self.aim(&mut ctx, source)?;
        }
        let bound = binding.bind(query).map_err(Failure::Bind)?;
        if sqlly_intel::query::safety::kusto::first_non_read(&bound.text).is_some() {
            return Err(Failure::NotRead);
        }
        Ok(Plan {
            key: format!("{}\n{}", ctx.database(), bound.key),
            ctx,
            text: bound.text,
            moving: bound.key,
        })
    }

    /// Point `ctx` at `source`'s database. Another cluster is refused: its
    /// sign-in and safety settings belong to a connection of its own.
    fn aim(&self, ctx: &mut StudioContext, source: &DataSource) -> Result<(), Failure> {
        if let Some(cluster) = &source.cluster
            && !self.is_own_cluster(cluster)
        {
            let name = if cluster.trim().is_empty() {
                source.name.clone()
            } else {
                cluster.clone()
            };
            return Err(Failure::OtherCluster(name));
        }
        if let Some(database) = &source.database {
            ctx.profile.database = Some(database.clone());
        }
        Ok(())
    }

    fn is_own_cluster(&self, cluster: &str) -> bool {
        match (
            KustoEndpoint::parse(cluster),
            KustoEndpoint::parse(&self.ctx.profile.server),
        ) {
            (Ok(theirs), Ok(ours)) => theirs.base_url.eq_ignore_ascii_case(&ours.base_url),
            _ => false,
        }
    }

    /// What `plan` contacts that nobody on this computer chose. Dashboards made
    /// here have nothing of the kind.
    fn contacts(&self, plan: &Plan) -> Vec<OutsideContact> {
        if !self.mark.imported {
            return Vec::new();
        }
        // The moving text, so the same query is not a new one every minute.
        let mut contacts = outside_contacts(&plan.moving);
        contacts.retain(|c| {
            let own = c.cluster.as_deref().is_some_and(|c| self.is_own_cluster(c));
            !own
        });
        contacts
    }

    /// Why `plan` must not be sent before someone asks for it.
    pub(super) fn hold(&self, plan: &Plan) -> Option<Hold> {
        let hold = Hold {
            paid: plan.calls_paid_model(),
            contacts: self
                .contacts(plan)
                .into_iter()
                .filter(|c| !self.allowed.contains(&c.id))
                .map(|c| c.name)
                .collect(),
        };
        (hold.paid || !hold.contacts.is_empty()).then_some(hold)
    }

    /// Someone started `plan`, with its contacts in view.
    fn allow(&mut self, plan: &Plan) {
        let contacts = self.contacts(plan);
        self.allowed.extend(contacts.into_iter().map(|c| c.id));
    }

    // ---- Tiles --------------------------------------------------------

    fn tile_plan(&self, id: &str) -> Option<Plan> {
        let tile = self.doc.tile(id).filter(|t| t.visual.has_query())?;
        self.plan(&tile.text, &tile.source).ok()
    }

    /// Whether nothing but a click may run the tile as it is now.
    fn is_held(&self, id: &str) -> bool {
        self.tile_plan(id)
            .is_some_and(|plan| self.hold(&plan).is_some())
    }

    /// Queue a tile because someone asked for it.
    fn enqueue_asked(&mut self, id: &str) {
        if let Some(plan) = self.tile_plan(id) {
            self.allow(&plan);
        }
        self.enqueue(id);
    }

    fn page_queries(&self) -> Vec<String> {
        self.doc
            .tiles
            .iter()
            .filter(|t| t.page == self.page && t.visual.has_query())
            .map(|t| t.id.clone())
            .collect()
    }

    /// Run every tile of the page and every value list again.
    pub fn refresh_all(&mut self, cx: &mut Context<Self>) {
        self.notice = None;
        self.load_lists(Lists::Asked, cx);
        for id in self.page_queries() {
            self.enqueue_asked(&id);
        }
        self.pump(cx);
        cx.notify();
    }

    pub fn refresh_tile(&mut self, id: &str, cx: &mut Context<Self>) {
        self.enqueue_asked(id);
        self.pump(cx);
        cx.notify();
    }

    /// Run the tiles of the page whose query is not the one last sent, except
    /// those with a [`Hold`].
    pub fn run_needed(&mut self, cx: &mut Context<Self>) {
        for id in self.page_queries() {
            let Some(tile) = self.doc.tile(&id) else {
                continue;
            };
            let plan = self.plan(&tile.text, &tile.source);
            let held = plan.as_ref().is_ok_and(|p| self.hold(p).is_some());
            let run = self.runs.entry(id.clone()).or_default();
            match plan {
                Err(failure) => {
                    // Whatever is still running answers other filters.
                    run.running = None;
                    run.tried = None;
                    run.failed = Some(failure);
                }
                Ok(plan) if run.tried.as_ref() == Some(&plan.key) => {}
                // Whatever failed was another query.
                Ok(_) if held => run.failed = None,
                Ok(_) => self.enqueue(&id),
            }
        }
        self.pump(cx);
        cx.notify();
    }

    fn enqueue(&mut self, id: &str) {
        let run = self.runs.entry(id.to_string()).or_default();
        if !run.queued {
            run.queued = true;
            self.queue.push_back(id.to_string());
        }
    }

    fn pump(&mut self, cx: &mut Context<Self>) {
        while self.runs.values().filter(|r| r.running.is_some()).count() < AT_ONCE {
            let Some(id) = self.queue.pop_front() else {
                return;
            };
            self.start(&id, cx);
        }
    }

    fn start(&mut self, id: &str, cx: &mut Context<Self>) {
        let plan = self
            .doc
            .tile(id)
            .map(|tile| self.plan(&tile.text, &tile.source));
        // It may have changed since it was queued, and then nobody has seen
        // what it contacts now.
        let unseen = matches!(&plan, Some(Ok(plan))
            if self.hold(plan).is_some_and(|hold| !hold.contacts.is_empty()));
        let run = self.runs.entry(id.to_string()).or_default();
        run.queued = false;
        if unseen {
            run.failed = None;
            return;
        }
        let plan = match plan {
            None => {
                self.runs.remove(id);
                return;
            }
            Some(Err(failure)) => {
                run.running = None;
                run.tried = None;
                run.failed = Some(failure);
                run.ended = Some(Utc::now());
                return;
            }
            Some(Ok(plan)) => plan,
        };
        run.tried = Some(plan.key.clone());
        if !matches!(run.failed, Some(Failure::Fetch(_))) {
            run.failed = None;
        }
        let (id, key) = (id.to_string(), plan.key);
        let tile = id.clone();
        let sql = plan.text.clone();
        // Replacing the guard stops a run that is still going.
        let guard = kit::run_read(
            &plan.ctx,
            plan.text,
            cx,
            move |this: &mut Self, result, cx| {
                this.finished(&tile, key, sql, result, cx);
            },
        );
        if let Some(run) = self.runs.get_mut(&id) {
            run.running = Some(guard);
        }
    }

    fn finished(
        &mut self,
        id: &str,
        key: String,
        sql: String,
        result: Result<RawTable, FetchError>,
        cx: &mut Context<Self>,
    ) {
        let now = Utc::now();
        let alert = self.doc.tile(id).and_then(|t| t.alert.clone());
        // An answer for filters nobody has set any more raises no alert.
        let current = self.tile_plan(id).is_some_and(|plan| plan.key == key);
        let run = self.runs.entry(id.to_string()).or_default();
        run.running = None;
        run.ended = Some(now);
        let mut spoken = None;
        match result {
            Ok(mut table) => {
                let masks = AnswerMasks::hide(&mut table, sql, &self.ctx.profile);
                run.reading = alert.as_ref().map(|a| a.read(&table));
                spoken = run
                    .reading
                    .filter(|_| current)
                    .and_then(|r| run.alert.step(r));
                run.failed = None;
                run.shown = Some(Shown {
                    table: Rc::new(table),
                    masks,
                    key,
                    at: now,
                    drawing: Drawing::default(),
                });
            }
            Err(error) => {
                // The figures of an earlier run are not today's.
                run.shown = None;
                run.reading = None;
                run.failed = Some(Failure::Fetch(error));
            }
        }
        if let Some(notice) = spoken {
            self.speak(id, notice, cx);
        }
        self.pump(cx);
    }

    /// Hide what was masked since the tiles and value lists were read, and read
    /// again what no longer is.
    pub(super) fn sync_masks(&mut self, cx: &mut Context<Self>) {
        let profile = &self.ctx.profile;
        let mut unmasked = Vec::new();
        for (id, run) in &mut self.runs {
            let Some(shown) = run.shown.as_mut().filter(|s| s.masks.stale(profile)) else {
                continue;
            };
            if shown.masks.refresh(Rc::make_mut(&mut shown.table), profile) {
                unmasked.push(id.clone());
            }
            shown.drawing = Drawing::default();
            let alert = self.doc.tile(id).and_then(|t| t.alert.as_ref());
            run.reading = alert.map(|a| a.read(&shown.table));
        }
        let mut reread = false;
        for (id, list) in &mut self.lists {
            if list.masks.as_ref().is_some_and(|m| m.stale(profile)) {
                list.masks = None;
                list.tried = None;
                self.options.remove(id);
                reread = true;
            }
        }
        unmasked.retain(|id| self.doc.tile(id).is_some() && !self.is_held(id));
        for id in &unmasked {
            self.enqueue(id);
        }
        if reread {
            self.load_lists(Lists::Needed, cx);
        }
        self.pump(cx);
    }

    fn speak(&self, id: &str, notice: Notice, cx: &mut Context<Self>) {
        let title = self.doc.tile(id).map(tile_name).unwrap_or_default();
        let say = |key: &str, value: f64| {
            localization::format(
                key,
                &[
                    ("tile", title.clone()),
                    ("value", localization::decimal(value, decimals(value))),
                ],
            )
        };
        let note = match notice {
            Notice::Fired(value) => {
                Notification::warning(say("kusto_studio.dashboards.alert.fired_notice", value))
            }
            Notice::Recovered(value) => {
                Notification::success(say("kusto_studio.dashboards.alert.recovered_notice", value))
            }
        };
        let window = self.window;
        cx.defer(move |cx| {
            let _ = window.update(cx, |_, window, cx| window.push_notification(note, cx));
        });
    }

    /// What the figures on a tile are worth now.
    pub fn standing(&self, tile: &Tile) -> Standing {
        let Some(run) = self.runs.get(&tile.id) else {
            return Standing::NotRun;
        };
        let wanted = self
            .plan(&tile.text, &tile.source)
            .map(|p| p.key)
            .unwrap_or_default();
        standing(
            run.failed.is_some(),
            run.shown.as_ref().map(|s| (s.key.as_str(), s.at)),
            &wanted,
            // A tile the timer leaves alone is never late.
            self.doc
                .refresh
                .interval()
                .filter(|_| !self.is_held(&tile.id)),
            Utc::now(),
        )
    }

    /// Whether the tile's query calls an AI model billed per call. Those run
    /// only when someone asks: never by the timer, on opening or for a filter.
    pub(super) fn calls_paid_model(&self, tile: &Tile) -> bool {
        tile.visual.has_query()
            && self
                .plan(&tile.text, &tile.source)
                .is_ok_and(|plan| plan.calls_paid_model())
    }

    /// Why the tile has not run for the filters as they are now, when it waits
    /// for a click.
    pub(super) fn waits_for_click(&self, tile: &Tile) -> Option<Hold> {
        let plan = self.tile_plan(&tile.id)?;
        let run = self.runs.get(&tile.id);
        if run.is_some_and(|run| run.busy() || run.answers(&plan.key)) {
            return None;
        }
        self.hold(&plan)
    }

    pub(super) fn tick(&mut self, cx: &mut Context<Self>) {
        let visible = std::mem::take(&mut self.drawn);
        let Some(interval) = self.doc.refresh.interval() else {
            // Nothing asks for a draw while refresh is off, so this one
            // cannot tell a hidden tab; the next draw sets it again.
            self.drawn = visible;
            return;
        };
        let now = Utc::now();
        let by_hand: Vec<String> = self
            .doc
            .tiles
            .iter()
            .filter(|tile| self.is_held(&tile.id))
            .map(|tile| tile.id.clone())
            .collect();
        for id in self.page_queries() {
            if by_hand.contains(&id) {
                continue;
            }
            let run = self.runs.entry(id.clone()).or_default();
            let clock = Clock {
                interval: Some(interval),
                visible,
                running: run.busy(),
                since_last: run
                    .ended
                    .map(|at| u64::try_from((now - at).num_seconds()).unwrap_or(0)),
            };
            if clock.due() {
                self.enqueue(&id);
            }
        }
        self.pump(cx);
        // Redraws the ages, and tells this clock whether anyone is looking.
        cx.notify();
    }

    // ---- Filters ------------------------------------------------------

    pub fn load_lists(&mut self, which: Lists<'_>, cx: &mut Context<Self>) {
        let wanted: Vec<(String, Result<Plan, Failure>)> = self
            .doc
            .parameters
            .iter()
            .filter(|p| !matches!(which, Lists::One(id) if id != p.id))
            .filter_map(|p| match &p.kind {
                ParamKind::Select {
                    choices: Choices::Query { query, source, .. },
                    ..
                } => Some((p.id.clone(), self.plan(query, source))),
                _ => None,
            })
            .collect();
        for (id, plan) in wanted {
            let again = !matches!(which, Lists::Needed);
            let asked = match which {
                Lists::Needed => false,
                Lists::Asked => {
                    let parameter = self.doc.parameter(&id);
                    parameter.is_some_and(|p| p.shown_on(&self.page))
                }
                Lists::One(_) => true,
            };
            if let (true, Ok(plan)) = (asked, &plan) {
                self.allow(plan);
            }
            let hold = plan
                .as_ref()
                .ok()
                .filter(|_| !asked)
                .and_then(|p| self.hold(p));
            let list = self.lists.entry(id.clone()).or_default();
            list.waits = None;
            let plan = match plan {
                Ok(plan) => plan,
                Err(failure) => {
                    list.running = None;
                    list.tried = None;
                    list.failed = Some(failure);
                    self.options.remove(&id);
                    continue;
                }
            };
            if list.tried.as_ref() == Some(&plan.key) && (!again || hold.is_some()) {
                continue;
            }
            if hold.is_some() {
                // Values for other filters are not this list's.
                list.running = None;
                list.tried = None;
                list.failed = None;
                list.waits = hold;
                self.options.remove(&id);
                continue;
            }
            if list.tried.as_ref() != Some(&plan.key) {
                self.options.remove(&id);
            }
            list.tried = Some(plan.key);
            list.failed = None;
            let filter = id.clone();
            let sql = plan.text.clone();
            let guard = kit::run_read(
                &plan.ctx,
                plan.text,
                cx,
                move |this: &mut Self, result, cx| {
                    this.list_loaded(&filter, sql, result, cx);
                },
            );
            if let Some(list) = self.lists.get_mut(&id) {
                list.running = Some(guard);
            }
        }
    }

    fn list_loaded(
        &mut self,
        id: &str,
        sql: String,
        result: Result<RawTable, FetchError>,
        cx: &mut Context<Self>,
    ) {
        let names = match self.doc.parameter(id).map(|p| &p.kind) {
            Some(ParamKind::Select {
                choices:
                    Choices::Query {
                        value_column,
                        label_column,
                        ..
                    },
                ..
            }) => (value_column.clone(), label_column.clone()),
            _ => return,
        };
        let list = self.lists.entry(id.to_string()).or_default();
        list.running = None;
        list.no_column = None;
        list.masked = false;
        match result {
            Ok(mut table) => {
                let masks = AnswerMasks::hide(&mut table, sql, &self.ctx.profile);
                let hides = |name: &str| table.column(&[name]).is_some_and(|at| masks.hides(at));
                let (value, label) = (
                    names.0.as_deref().filter(|name| !name.is_empty()),
                    names.1.as_deref().filter(|name| !hides(name)),
                );
                list.masked = value.map_or(masks.hides(0), hides);
                list.masks = Some(masks);
                if list.masked {
                    self.options.remove(id);
                    // One picked before is a value of the column too.
                    self.values.remove(id);
                } else {
                    match choices_from(&table, value, label) {
                        Ok(options) => {
                            self.options.insert(id.to_string(), options);
                        }
                        Err(column) => {
                            list.no_column = Some(column);
                            self.options.remove(id);
                        }
                    }
                }
            }
            Err(error) => {
                list.failed = Some(Failure::Fetch(error));
                self.options.remove(id);
            }
        }
        // Another list, or a tile, may have been waiting for this one.
        self.load_lists(Lists::Needed, cx);
        self.run_needed(cx);
    }

    pub fn set_value(&mut self, id: &str, value: ParamValue, cx: &mut Context<Self>) {
        if self.value(id).as_ref() == Some(&value) {
            return;
        }
        self.values.insert(id.to_string(), value);
        self.load_lists(Lists::Needed, cx);
        self.run_needed(cx);
    }

    pub fn reset_filters(&mut self, cx: &mut Context<Self>) {
        self.values.clear();
        self.fields.retain(|key, _| !key.starts_with("filter/"));
        self.load_lists(Lists::Needed, cx);
        self.run_needed(cx);
    }

    /// A click on `value` in `column`: set the filters the tile ties to it,
    /// or put them back when they already hold it.
    /// The mask of a masked column is no value to filter by.
    pub fn click_value(&mut self, tile: &str, column: &str, value: &str, cx: &mut Context<Self>) {
        let shown = self.runs.get(tile).and_then(|run| run.shown.as_ref());
        if shown.is_some_and(|shown| shown.hides(column)) {
            return;
        }
        let filters: Vec<String> = self
            .doc
            .tile(tile)
            .into_iter()
            .flat_map(|t| &t.cross_filters)
            .filter(|c| c.column.eq_ignore_ascii_case(column))
            .map(|c| c.parameter.clone())
            .collect();
        for id in filters {
            let Some(parameter) = self.doc.parameter(&id) else {
                continue;
            };
            let chosen = match &parameter.kind {
                ParamKind::Select { .. } => {
                    ParamValue::Selection(Selection::Values(vec![value.to_string()]))
                }
                ParamKind::FreeText { .. } => ParamValue::Text(value.to_string()),
                ParamKind::TimeRange { .. } | ParamKind::DataSource { .. } => continue,
            };
            if self.value(&id).as_ref() == Some(&chosen) {
                self.values.remove(&id);
            } else {
                self.values.insert(id.clone(), chosen);
            }
            self.fields.remove(&format!("filter/{id}"));
        }
        self.load_lists(Lists::Needed, cx);
        self.run_needed(cx);
    }

    pub fn chart_clicked(
        &mut self,
        tile: &str,
        position: gpui::Point<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) {
        let Some(document) = self.doc.tile(tile).filter(|t| !t.cross_filters.is_empty()) else {
            return;
        };
        let Some(shown) = self.runs.get(tile).and_then(|r| r.shown.as_ref()) else {
            return;
        };
        let Some(column) = super::tile::chart_spec(document, &shown.table)
            .x
            .map(|x| x.column)
        else {
            return;
        };
        let value = shown
            .drawing
            .label_at(position)
            .and_then(|label| super::tile::value_of_label(&shown.table, &column, &label));
        if let Some(value) = value {
            self.click_value(tile, &column, &value, cx);
        }
    }

    // ---- The document -------------------------------------------------

    pub fn show_page(&mut self, id: String, cx: &mut Context<Self>) {
        self.page = id;
        // What waited for the page left behind is not needed now.
        for id in std::mem::take(&mut self.queue) {
            if let Some(run) = self.runs.get_mut(&id) {
                run.queued = false;
                run.tried = None;
            }
        }
        self.run_needed(cx);
    }

    /// Change the dashboard and save it shortly after.
    pub fn edit(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut Dashboard)) {
        let alerts = |doc: &Dashboard| -> HashMap<String, Option<Alert>> {
            let tiles = doc.tiles.iter();
            tiles.map(|t| (t.id.clone(), t.alert.clone())).collect()
        };
        let before = alerts(&self.doc);
        change(&mut self.doc);
        for (id, alert) in alerts(&self.doc) {
            if before.get(&id) == Some(&alert) {
                continue;
            }
            // Another alert starts afresh, on the figures that are there.
            if let Some(run) = self.runs.get_mut(&id) {
                run.alert = AlertState::default();
                run.reading = match (&alert, &run.shown) {
                    (Some(alert), Some(shown)) => Some(alert.read(&shown.table)),
                    _ => None,
                };
            }
        }
        if !self.doc.pages.iter().any(|p| p.id == self.page) {
            self.page = self.doc.pages[0].id.clone();
        }
        if self.store.is_some() {
            self.dirty = true;
            self.saving = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(SAVE_AFTER).await;
                let _ = this.update(cx, |this, cx| this.save_now(cx));
            }));
        }
        cx.notify();
    }

    /// Save what changed. `false` when it could not be, which
    /// [`Self::unsaved`] then tells.
    pub fn save_now(&mut self, cx: &mut Context<Self>) -> bool {
        let (true, Some(store)) = (self.dirty, &self.store) else {
            return true;
        };
        let saved = store.save(&self.doc, &self.mark);
        cx.notify();
        match saved {
            Ok(mark) => {
                self.mark = mark;
                self.dirty = false;
                self.unsaved = None;
                true
            }
            Err(problem) => {
                self.unsaved = Some(problem);
                false
            }
        }
    }

    /// Keep the changes as a dashboard of its own, which is open from now on.
    pub fn save_as_copy(&mut self, cx: &mut Context<Self>) {
        let Some(store) = &self.store else {
            return;
        };
        let copy = super::copy_of(&self.doc);
        match store.add(&copy, self.mark.imported) {
            Ok(mark) => {
                self.doc = copy;
                self.mark = mark;
                self.dirty = false;
                self.unsaved = None;
                self.fields.retain(|key, _| key.starts_with("filter/"));
            }
            Err(problem) => self.unsaved = Some(SaveError::Failed(problem)),
        }
        cx.notify();
    }

    /// Give up the changes that could not be saved.
    pub fn discard_changes(&mut self) {
        self.dirty = false;
        self.saving = None;
        self.unsaved = None;
    }

    /// Open the editor on `target`, with fresh fields.
    pub fn select(&mut self, target: Target, cx: &mut Context<Self>) {
        if self.target != target {
            self.target = target;
            self.notice = None;
            self.command = None;
            self.fields.retain(|key, _| key.starts_with("filter/"));
        }
        cx.notify();
    }

    // ---- Text fields --------------------------------------------------

    /// The one-line field `key`, made on first use with `value` in it. `on`
    /// gets the text on every change, and again with `true` on Enter or when
    /// the field is left.
    pub fn line(
        &mut self,
        key: &str,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
        on: impl Fn(&mut Self, String, bool, &mut Context<Self>) + 'static,
    ) -> Entity<InputState> {
        if let Some(Field::Line(state, _)) = self.fields.get(key) {
            return state.clone();
        }
        let state = cx.new(|cx| InputState::new(window, cx).default_value(value.to_string()));
        let changes = cx.subscribe(
            &state,
            move |this: &mut Self, state, event: &InputEvent, cx| {
                let text = state.read(cx).value().to_string();
                match event {
                    InputEvent::Change => on(this, text, false, cx),
                    InputEvent::PressEnter { .. } | InputEvent::Blur => on(this, text, true, cx),
                    _ => {}
                }
            },
        );
        self.fields
            .insert(key.to_string(), Field::Line(state.clone(), changes));
        state
    }

    /// The many-line field `key`, as [`Self::line`].
    pub fn code(
        &mut self,
        key: &str,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
        on: impl Fn(&mut Self, String, &mut Context<Self>) + 'static,
    ) -> Entity<TextareaState> {
        if let Some(Field::Code(state, _)) = self.fields.get(key) {
            return state.clone();
        }
        let state = cx.new(|cx| {
            TextareaState::new(window, cx)
                .soft_wrap(true)
                .default_value(value.to_string())
        });
        let changes = cx.subscribe(
            &state,
            move |this: &mut Self, state, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let text = state.read(cx).value().to_string();
                    on(this, text, cx);
                }
            },
        );
        self.fields
            .insert(key.to_string(), Field::Code(state.clone(), changes));
        state
    }
}

pub(super) fn tile_name(tile: &Tile) -> String {
    if tile.title.trim().is_empty() {
        localization::text("kusto_studio.dashboards.tile.untitled")
    } else {
        tile.title.trim().to_string()
    }
}

/// Decimals that leave a small value two digits, so it does not read as zero.
pub(super) fn decimals(value: f64) -> usize {
    let size = value.abs();
    if value.fract() == 0.0 || !size.is_finite() {
        0
    } else if size >= 0.1 {
        2
    } else {
        (1.0 - size.log10().floor()).min(12.0) as usize
    }
}

/// Right-click on a table cell to set the filters tied to its column.
pub(super) struct FilterMenu {
    pub board: gpui::WeakEntity<Board>,
    pub tile: String,
    /// Column position in the grid, name, and the filter names it sets.
    pub columns: Vec<(usize, String, String)>,
}

const FILTER_BY: &str = "kusto-dashboard-filter";

impl sqlly_datatable::ContextMenuProvider for FilterMenu {
    fn menu_items(
        &self,
        request: &sqlly_datatable::ContextMenuRequest,
    ) -> Vec<sqlly_datatable::ContextMenuItem> {
        use sqlly_datatable::{ContextMenuItem, ContextMenuTarget};
        match request.target {
            ContextMenuTarget::ColumnHeader { .. } => {
                ContextMenuItem::standard_column_header_items()
            }
            ContextMenuTarget::Cell { .. } => request
                .clicked_cell()
                .and_then(|cell| self.columns.iter().find(|c| c.0 == cell.column_index))
                .map(|(_, _, filters)| {
                    ContextMenuItem::action(
                        FILTER_BY,
                        localization::format(
                            "kusto_studio.dashboards.tile.filter_menu",
                            &[("filter", filters)],
                        ),
                    )
                })
                .into_iter()
                .collect(),
            _ => Vec::new(),
        }
    }

    fn on_action(
        &self,
        action_id: &str,
        request: &sqlly_datatable::ContextMenuRequest,
        _: &mut sqlly_datatable::GridState,
        cx: &mut App,
    ) {
        if action_id != FILTER_BY {
            return;
        }
        let Some(cell) = request.clicked_cell() else {
            return;
        };
        let Some((_, column, _)) = self.columns.iter().find(|c| c.0 == cell.column_index) else {
            return;
        };
        let (row, column, tile) = (cell.source_row_index, column.clone(), self.tile.clone());
        let board = self.board.clone();
        // The grid is being updated; the board may rebuild it.
        cx.defer(move |cx| {
            let _ = board.update(cx, |board, cx| {
                let value = board
                    .runs
                    .get(&tile)
                    .and_then(|r| r.shown.as_ref())
                    .and_then(|s| s.table.cell(row, &[&column]))
                    .and_then(sqlly_kusto::dashboard::cell_text);
                if let Some(value) = value {
                    board.click_value(&tile, &column, &value, cx);
                }
            });
        });
    }
}
