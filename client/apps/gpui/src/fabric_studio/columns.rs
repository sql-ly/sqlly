//! Lineage ▸ Columns: what the section holds. Which definitions, SQL and
//! OpenLineage events the graph is built from, the question on show, its
//! answer, and the rows that show it. [`super::columns_ui`] draws them.
//!
//! The graph is built on a background thread from what is already loaded.
//! A change to that (another definition, a store's SQL, an event file)
//! stops a build that is running and starts again.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use gpui::{AppContext as _, Context, Entity, Task, Window};
use gpui_component::select::{SearchableVec, SelectState};
use sqlly_fabric::ResourceKey;
use sqlly_fabric::column_lineage::build::{Input, build};
use sqlly_fabric::column_lineage::graph::{
    ColumnGraph, DatasetId, DatasetKind, Limits, ProcessId, UnknownReason,
};
use sqlly_fabric::column_lineage::hide::{Excerpt, HideValues};
use sqlly_fabric::column_lineage::impact::{self, Effect, Impact, Sources, Target};
use sqlly_fabric::column_lineage::load::{self, StoreSql};
use sqlly_fabric::column_lineage::sample;
use sqlly_fabric::definition::DecodedDefinition;

use super::pickers::PickerOption;
use super::state::Load;
use super::{FabricStudioView, Section, entry_list, failure_text, t};
use crate::connection::ConnectionStore;
use crate::masking_rules::{CodeMasks, MaskRule, MaskingRules};
use crate::preferences::{masking_rules_revision, read_masking_rules};
use crate::tool_dialog::QueryCancel;

pub(super) type TablePicker = SelectState<SearchableVec<PickerOption<DatasetId>>>;
pub(super) type ColumnPicker = SelectState<SearchableVec<PickerOption<String>>>;

/// The largest OpenLineage file read.
pub(super) const MAX_EVENT_BYTES: u64 = 64 * 1024 * 1024;

/// What the graph was built from: load generation, inventory revision,
/// definitions revision, revision of the SQL and events, and the masking
/// rules.
type Inputs = (u64, u64, u64, u64, RulesMark);

/// Revision of the global masking rules, and a mark of the connections' own.
type RulesMark = (usize, u64);

fn rules_mark() -> RulesMark {
    let own = ConnectionStore::global().masking_mark();
    (masking_rules_revision(), own)
}

/// The masking rules, for code quoted in answers and exports.
struct Masks {
    code: CodeMasks,
    /// Why the rules could not be read; every column is masked then.
    unread: Option<String>,
}

impl Masks {
    /// The global rules and those of every connection.
    fn load() -> Self {
        let store = ConnectionStore::global();
        // A connection that was skipped may have had rules.
        let lost = store.load_error().map(str::to_string);
        let lost = lost.or_else(|| store.provisioning_not_loaded());
        let own = store.list().into_iter().flat_map(|p| p.masking.include);
        Self::new(read_masking_rules(), lost, own.collect())
    }

    /// `lost` says why some connections are missing. Without their rules, or
    /// the global ones, nobody knows what is private.
    fn new(rules: Result<MaskingRules, String>, lost: Option<String>, own: Vec<MaskRule>) -> Self {
        let read = rules.and_then(|rules| match lost {
            // Masking that is off is off for every connection.
            Some(why) if rules.enabled => Err(why),
            _ => Ok(CodeMasks::new(rules, own)),
        });
        match read {
            Ok(code) => Self { code, unread: None },
            Err(why) => Self {
                code: CodeMasks::everything(),
                unread: Some(why),
            },
        }
    }
}

impl HideValues for Masks {
    fn covers(&self, schema: &str, table: &str, column: &str) -> bool {
        self.code.covers(schema, table, column)
    }

    fn touches(&self, text: &str) -> bool {
        self.code.touches(text)
    }

    fn excerpt(&self, e: &Excerpt<'_>) -> String {
        if e.comment {
            self.code.comment(e.text, e.covered)
        } else {
            self.code.code(e.text, e.covered, e.words, e.is_name)
        }
    }

    fn secrets(&self, text: &str) -> String {
        self.code.secrets(text)
    }

    fn unreadable(&self) -> Option<&str> {
        self.unread.as_deref()
    }
}

/// The question on show: graph serial, table, column, upstream.
pub(super) type Asked = (u64, DatasetId, String, bool);

/// Reading one store's SQL, while it runs or after it failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SqlRead {
    /// Running, under this request number.
    Reading(u64),
    Failed(String),
}

/// A graph build on its thread. Dropping it stops the build.
struct Building {
    cancel: Arc<AtomicBool>,
    progress: Arc<(AtomicUsize, AtomicUsize)>,
    _task: Task<()>,
    _ticker: Task<()>,
}

impl Drop for Building {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// Closing the studio stops what it was reading.
impl Drop for ColumnsUi {
    fn drop(&mut self) {
        self.halt_sql();
    }
}

pub(super) enum Reply {
    Impact(Box<Impact>),
    Sources(Box<Sources>),
}

/// An item whose code is missing from the graph.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Missing {
    pub label: String,
    /// Why, in the service's words; empty when it was never asked for.
    pub reason: String,
    pub key: Option<ResourceKey>,
}

/// One row of the answer. Indexes point into the [`Reply`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Entry {
    /// The question, and what is wrong with it if anything.
    Head,
    Effect(Effect, usize),
    Possible(usize),
    Sources(usize),
    Open(usize),
    /// Unfollowed code that names nothing asked about.
    Elsewhere(usize),
    Comments(usize),
    NotRead(usize),
    /// Nothing was found.
    Nothing,
    /// A row, and whether its path is open.
    Hit(Row, bool),
    Step(Row, usize),
    /// The end of an opened path: the line that uses the column.
    Use(Row),
    Gap(usize),
    Item(usize),
    Foot,
}

/// Something the answer lists that can be opened to show its path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Row {
    Hit(usize),
    PossibleHit(usize),
    Source(usize),
    PossibleSource(usize),
}

pub(super) struct ColumnsUi {
    /// Lineage shows columns instead of items.
    pub on: bool,
    pub upstream: bool,
    pub graph: Option<Arc<ColumnGraph>>,
    pub tables: Arc<Vec<(DatasetId, String, DatasetKind)>>,
    pub missing: Vec<Missing>,
    serial: u64,
    /// The masking rules `graph` was cleaned with.
    rules: RulesMark,
    built: Option<Inputs>,
    building: Option<Building>,
    /// Inputs whose build the user stopped; not started again by itself.
    stopped: Option<Inputs>,
    /// The chosen table and its label, which outlives a rebuild.
    pub table: Option<(DatasetId, String)>,
    pub column: Option<String>,
    pub reply: Option<(Asked, Reply)>,
    asking: Option<(Asked, Task<()>)>,
    pub opened: BTreeSet<Row>,
    pub cursor: Option<Row>,
    pub sql: HashMap<ResourceKey, SqlRead>,
    /// Number of the last SQL read asked for.
    sql_request: u64,
    /// Stops the SQL reads that are running.
    sql_cancel: HashMap<u64, QueryCancel>,
    stores: Vec<(ResourceKey, StoreSql)>,
    pub events: Vec<(String, String)>,
    extras_rev: u64,
    /// The last import or save that failed.
    pub error: Option<String>,
    pub list: entry_list::EntryList<Entry, Asked>,
    pub table_picker: Entity<TablePicker>,
    pub column_picker: Entity<ColumnPicker>,
    table_sig: Option<(u64, u64)>,
    column_sig: Option<(u64, u64, Option<DatasetId>)>,
}

impl ColumnsUi {
    pub fn new(window: &mut Window, cx: &mut Context<FabricStudioView>) -> Self {
        Self {
            on: false,
            upstream: false,
            graph: None,
            tables: Arc::default(),
            missing: Vec::new(),
            serial: 0,
            rules: (0, 0),
            built: None,
            building: None,
            stopped: None,
            table: None,
            column: None,
            reply: None,
            asking: None,
            opened: BTreeSet::new(),
            cursor: None,
            sql: HashMap::new(),
            sql_request: 0,
            sql_cancel: HashMap::new(),
            stores: Vec::new(),
            events: Vec::new(),
            extras_rev: 0,
            error: None,
            list: entry_list::EntryList::new(),
            table_picker: cx.new(|cx| {
                SelectState::new(SearchableVec::new(Vec::new()), None, window, cx).searchable(true)
            }),
            column_picker: cx.new(|cx| {
                SelectState::new(SearchableVec::new(Vec::new()), None, window, cx).searchable(true)
            }),
            table_sig: None,
            column_sig: None,
        }
    }

    /// Another load, account or sample: nothing read before applies.
    pub fn reset(&mut self) {
        self.graph = None;
        self.tables = Arc::default();
        self.missing.clear();
        self.serial += 1;
        self.built = None;
        self.building = None;
        self.stopped = None;
        self.table = None;
        self.clear_question();
        self.column = None;
        self.sql.clear();
        self.halt_sql();
        self.stores.clear();
        self.events.clear();
        self.extras_rev += 1;
        self.error = None;
    }

    fn halt_sql(&mut self) {
        for (_, cancel) in self.sql_cancel.drain() {
            cancel.halt();
        }
    }

    fn clear_question(&mut self) {
        self.reply = None;
        self.asking = None;
        self.opened.clear();
        self.cursor = None;
    }

    /// Drops a graph and an answer that were cleaned with other masking rules
    /// than `now`: they may show what is private by now. The question stays.
    pub fn drop_if_rules_changed(&mut self, now: RulesMark) {
        if self.graph.is_some() && self.rules != now {
            self.graph = None;
            self.missing.clear();
            self.serial += 1;
            self.clear_question();
        }
    }

    /// The graph, unless the masking rules changed since it was built.
    pub fn graph_to_write(&mut self) -> Option<Arc<ColumnGraph>> {
        self.drop_if_rules_changed(rules_mark());
        self.graph.clone()
    }

    /// `(done, total)` while a build runs.
    pub fn progress(&self) -> Option<(usize, usize)> {
        self.building.as_ref().map(|b| {
            (
                b.progress.0.load(Ordering::Relaxed),
                b.progress.1.load(Ordering::Relaxed),
            )
        })
    }

    pub fn was_stopped(&self) -> bool {
        self.stopped.is_some()
    }

    fn asked(&self) -> Option<Asked> {
        let (table, _) = self.table.as_ref()?;
        self.graph.as_ref()?;
        Some((self.serial, *table, self.column.clone()?, self.upstream))
    }

    /// The question and its answer once it is worked out.
    pub fn answer(&self) -> Option<(&Asked, &Reply)> {
        let asked = self.asked()?;
        self.reply
            .as_ref()
            .filter(|(a, _)| *a == asked)
            .map(|(a, r)| (a, r))
    }

    /// The module text a SQL view, procedure or function was read from.
    pub fn module_text(&self, sample: bool, process: ProcessId) -> Option<String> {
        let g = self.graph.as_ref()?;
        let p = g.processes.get(process as usize)?;
        let home = g.item(p.item.as_ref()?)?;
        let own = |item: &ResourceKey| {
            g.item(item)
                .is_some_and(|i| i.key.workspace_id == home.key.workspace_id && i.name == home.name)
        };
        let samples = if sample {
            sample::sample_modules()
        } else {
            Vec::new()
        };
        self.stores
            .iter()
            .flat_map(|(_, s)| &s.modules)
            .chain(&samples)
            .find(|m| own(&m.item) && format!("{}.{}", m.schema, m.name) == p.name)
            .and_then(|m| m.sql.clone())
    }
}

/// The rows of an answer, in reading order: certain first, then what is
/// only possible, then what could not be read.
pub(super) fn entries(reply: &Reply, missing: usize, opened: &BTreeSet<Row>) -> Vec<Entry> {
    let mut out = vec![Entry::Head];
    let push = |out: &mut Vec<Entry>, row: Row, steps: usize| {
        let open = opened.contains(&row);
        out.push(Entry::Hit(row, open));
        if open {
            out.extend((0..steps).map(|i| Entry::Step(row, i)));
        }
    };
    let (open, elsewhere) = match reply {
        Reply::Impact(i) => {
            let mut last = None;
            for (ix, h) in i.hits.iter().enumerate() {
                if last != Some(h.effect) {
                    last = Some(h.effect);
                    out.push(Entry::Effect(h.effect, i.count(h.effect)));
                }
                push(&mut out, Row::Hit(ix), h.steps.len());
                if opened.contains(&Row::Hit(ix)) {
                    out.push(Entry::Use(Row::Hit(ix)));
                }
            }
            if i.hits.is_empty() {
                out.push(Entry::Nothing);
            }
            if !i.possible.is_empty() {
                out.push(Entry::Possible(i.possible.len()));
            }
            for (ix, h) in i.possible.iter().enumerate() {
                push(&mut out, Row::PossibleHit(ix), h.steps.len());
                if opened.contains(&Row::PossibleHit(ix)) {
                    out.push(Entry::Use(Row::PossibleHit(ix)));
                }
            }
            (i.open.as_slice(), i.elsewhere.len())
        }
        Reply::Sources(s) => {
            if s.columns.is_empty() {
                out.push(Entry::Nothing);
            } else {
                out.push(Entry::Sources(s.columns.len()));
            }
            for (ix, r) in s.columns.iter().enumerate() {
                push(&mut out, Row::Source(ix), r.steps.len());
            }
            if !s.possible.is_empty() {
                out.push(Entry::Possible(s.possible.len()));
            }
            for (ix, r) in s.possible.iter().enumerate() {
                push(&mut out, Row::PossibleSource(ix), r.steps.len());
            }
            (s.open.as_slice(), s.elsewhere.len())
        }
    };
    // Places where only comments say the name come after everything else.
    let all = open.len();
    let code = open.partition_point(|o| o.reason != UnknownReason::OnlyInComments);
    if code > 0 {
        out.push(Entry::Open(code));
        out.extend((0..code).map(Entry::Gap));
    }
    if elsewhere > 0 {
        out.push(Entry::Elsewhere(elsewhere));
        out.extend((all..all + elsewhere).map(Entry::Gap));
    }
    if all > code {
        out.push(Entry::Comments(all - code));
        out.extend((code..all).map(Entry::Gap));
    }
    if missing > 0 {
        out.push(Entry::NotRead(missing));
        out.extend((0..missing).map(Entry::Item));
    }
    out.push(Entry::Foot);
    out
}

/// The rows that open, in order: what Up and Down move over.
pub(super) fn rows(entries: &[Entry]) -> Vec<Row> {
    entries
        .iter()
        .filter_map(|e| match e {
            Entry::Hit(row, _) => Some(*row),
            _ => None,
        })
        .collect()
}

/// Line `line` (from 1) of `text`, without its indent. A definition can be one
/// line of megabytes, so only its start is taken, far more than a row shows.
fn source_line(text: &str, line: u32) -> String {
    const MOST: usize = 4_000;
    let Some(all) = text.lines().nth((line as usize).saturating_sub(1)) else {
        return String::new();
    };
    let all = all.trim_start();
    let end = all.char_indices().nth(MOST).map_or(all.len(), |(i, _)| i);
    let start = all[..end].trim_end();
    // A lone bracket says nothing.
    if !start.contains(char::is_alphanumeric) {
        return String::new();
    }
    let more = if end < all.len() { "\u{2026}" } else { "" };
    format!("{start}{more}")
}

/// What a row can show of `text`.
fn cut(text: &str) -> String {
    text.chars().take(200).collect()
}

impl FabricStudioView {
    /// The line of code at `line` of what `process` was read from, when it
    /// is still loaded, without values the masking rules hide and cut to what
    /// a row can show.
    pub(super) fn column_code(&self, process: ProcessId, line: u32) -> String {
        let Some(g) = self.columns.graph.as_ref() else {
            return String::new();
        };
        // Hidden before it is cut: half a value is not seen as one.
        cut(&g.line_to_show(process, line, &self.raw_column_code(g, process, line)))
    }

    fn raw_column_code(&self, g: &ColumnGraph, process: ProcessId, line: u32) -> String {
        let Some(p) = g.processes.get(process as usize) else {
            return String::new();
        };
        if p.path.is_empty() {
            return self
                .columns
                .module_text(self.state.is_sample(), process)
                .map(|sql| source_line(&sql, line))
                .unwrap_or_default();
        }
        p.item
            .as_ref()
            .and_then(|item| self.state.definitions.get(item))
            .and_then(Load::ready)
            .and_then(|d| d.parts.iter().find(|part| part.path == p.path))
            .and_then(|part| part.text.as_deref())
            .map(|text| source_line(text, line))
            .unwrap_or_default()
    }

    /// Keeps the graph, the pickers and the answer in step with what is
    /// loaded. Runs before each frame that shows Lineage ▸ Columns.
    pub(super) fn sync_columns(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.section != Section::Lineage
            || !self.columns.on
            || self.state.inventory.ready().is_none()
        {
            return;
        }
        let inputs = (
            self.generation,
            self.state.inv_rev,
            self.state.defs_rev,
            self.columns.extras_rev,
            rules_mark(),
        );
        self.columns.drop_if_rules_changed(inputs.4);
        if self.columns.built != Some(inputs) && self.columns.stopped != Some(inputs) {
            self.start_column_build(inputs, cx);
        }
        self.sync_column_pickers(window, cx);
        self.ask_column(cx);
    }

    fn start_column_build(&mut self, inputs: Inputs, cx: &mut Context<Self>) {
        let Some(inv) = self.state.inventory.ready() else {
            return;
        };
        let workspaces: Vec<(String, String)> = inv
            .workspaces
            .iter()
            .map(|w| (w.id.clone(), w.display_name.clone()))
            .collect();
        let unlisted = load::unlisted(inv);
        let refused: Vec<(ResourceKey, String)> = self
            .state
            .definitions
            .iter()
            .filter_map(|(k, d)| match d {
                Load::Failed(f) => Some((k.clone(), failure_text(f).0)),
                _ => None,
            })
            .collect();
        let definitions = super::state::loaded_definitions(&self.state.definitions);
        let Some(items) = self.state.share_items() else {
            return;
        };
        let sample = self.state.is_sample();
        let mut tables = Vec::new();
        let mut modules = Vec::new();
        let mut events = self.columns.events.clone();
        if sample {
            tables = sample::sample_known_tables();
            modules = sample::sample_modules();
            events.push((
                "openlineage.json".into(),
                sample::sample_openlineage_event(chrono::Utc::now()),
            ));
        }
        let mut sql_read = Vec::new();
        for (key, store) in &self.columns.stores {
            sql_read.push(key.clone());
            tables.extend(store.tables.iter().cloned());
            modules.extend(store.modules.iter().cloned());
        }

        let cancel = Arc::new(AtomicBool::new(false));
        let progress = Arc::new((AtomicUsize::new(0), AtomicUsize::new(definitions.len())));
        let (stop, seen) = (cancel.clone(), progress.clone());
        let masks = Arc::new(Masks::load());
        let work = cx.background_spawn(async move {
            let definitions: Vec<(ResourceKey, &DecodedDefinition)> = definitions
                .iter()
                .map(|(k, d)| (k.clone(), d.as_ref()))
                .collect();
            let mut graph = build(
                &Input {
                    items: &items,
                    workspaces: &workspaces,
                    definitions: &definitions,
                    tables: &tables,
                    modules: &modules,
                    events: &events,
                    refused: &refused,
                    sql_read: &sql_read,
                    unlisted: &unlisted,
                    ..Input::default()
                },
                Limits::default(),
                &|| stop.load(Ordering::Relaxed),
                &mut |done, total| {
                    seen.0.store(done, Ordering::Relaxed);
                    seen.1.store(total, Ordering::Relaxed);
                },
            )?;
            if !graph.hide_values(masks, &|| stop.load(Ordering::Relaxed)) {
                return None;
            }
            let tables: Vec<(DatasetId, String, DatasetKind)> = impact::tables(&graph)
                .into_iter()
                .map(|(id, label)| (id, label, graph.datasets[id as usize].kind))
                .collect();
            let mut missing: Vec<Missing> = graph
                .not_read
                .iter()
                .map(|n| Missing {
                    label: graph
                        .item(&n.item)
                        .map_or_else(|| n.item.item_id.clone(), |i| i.label()),
                    reason: n.reason.clone(),
                    key: Some(n.item.clone()),
                })
                .chain(graph.unlisted.iter().map(|(name, reason)| Missing {
                    label: name.clone(),
                    reason: reason.clone(),
                    key: None,
                }))
                .collect();
            missing.sort_by_cached_key(|m| m.label.to_lowercase());
            Some((Arc::new(graph), Arc::new(tables), missing))
        });
        let generation = self.generation;
        let task = cx.spawn(async move |this, cx| {
            let built = work.await;
            let _ = this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.columns.building = None;
                match built {
                    Some((graph, tables, missing)) => {
                        this.columns.rules = inputs.4;
                        this.show_column_graph(graph, tables, missing, sample);
                    }
                    // The reading thread could not start.
                    None => this.columns.stopped = Some(inputs),
                }
                cx.notify();
            });
        });
        // Redraws the progress line while the build runs.
        let ticker = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(200))
                    .await;
                let on = this.update(cx, |this, cx| {
                    let on = this.columns.building.is_some();
                    if on {
                        cx.notify();
                    }
                    on
                });
                if !matches!(on, Ok(true)) {
                    break;
                }
            }
        });
        self.columns.built = Some(inputs);
        self.columns.stopped = None;
        self.columns.building = Some(Building {
            cancel,
            progress,
            _task: task,
            _ticker: ticker,
        });
    }

    fn show_column_graph(
        &mut self,
        graph: Arc<ColumnGraph>,
        tables: Arc<Vec<(DatasetId, String, DatasetKind)>>,
        missing: Vec<Missing>,
        sample: bool,
    ) {
        let c = &mut self.columns;
        c.serial += 1;
        let wanted = c.table.take().map(|(_, label)| label);
        // The sample opens with a question that shows every kind of answer.
        let first = wanted.is_none() && sample;
        let label = wanted.or_else(|| first.then(|| sample::TABLE.to_string()));
        c.table = label.and_then(|label| {
            tables
                .iter()
                .find(|(_, l, _)| *l == label)
                .map(|(id, l, _)| (*id, l.clone()))
        });
        if first {
            c.column = Some(sample::COLUMN.into());
        }
        if c.table.is_none() {
            c.column = None;
        }
        c.graph = Some(graph);
        c.tables = tables;
        c.missing = missing;
    }

    fn sync_column_pickers(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let c = &mut self.columns;
        let sig = (self.generation, c.serial);
        if c.table_sig != Some(sig) {
            c.table_sig = Some(sig);
            let options: Vec<PickerOption<DatasetId>> = c
                .tables
                .iter()
                .map(|(id, label, kind)| {
                    let detail = match kind {
                        DatasetKind::View => t("fabric_studio.columns.kind_view"),
                        DatasetKind::ModelTable => t("fabric_studio.columns.kind_model_table"),
                        _ => String::new(),
                    };
                    PickerOption::plain(*id, label.clone(), detail)
                })
                .collect();
            c.table_picker.update(cx, |st, cx| {
                st.set_items(SearchableVec::new(options), window, cx)
            });
        }
        let want = c.table.as_ref().map(|(id, _)| *id);
        if c.table_picker.read(cx).selected_value().copied() != want {
            c.table_picker.update(cx, |st, cx| match want {
                Some(id) => st.set_selected_value(&id, window, cx),
                None => st.set_selected_index(None, window, cx),
            });
        }
        let sig = (self.generation, c.serial, want);
        if c.column_sig != Some(sig) {
            c.column_sig = Some(sig);
            let options: Vec<PickerOption<String>> = match (&c.graph, want) {
                (Some(g), Some(id)) => {
                    let mut seen = BTreeSet::new();
                    g.columns_of(id)
                        .into_iter()
                        .map(|n| g.nodes[n as usize].name.clone())
                        .filter(|n| seen.insert(n.to_lowercase()))
                        .map(|n| {
                            let shown = g.shown(&n).into_owned();
                            PickerOption::plain(n, shown, String::new())
                        })
                        .collect()
                }
                _ => Vec::new(),
            };
            c.column_picker.update(cx, |st, cx| {
                st.set_items(SearchableVec::new(options), window, cx)
            });
        }
        // Without a graph there is nothing to pick from.
        let want = c.graph.as_ref().and(c.column.clone());
        if c.column_picker.read(cx).selected_value() != want.as_ref() {
            c.column_picker.update(cx, |st, cx| match &want {
                Some(name) => st.set_selected_value(name, window, cx),
                None => st.set_selected_index(None, window, cx),
            });
        }
    }

    /// Works out the answer on a background thread when the question or the
    /// graph changed.
    fn ask_column(&mut self, cx: &mut Context<Self>) {
        let c = &mut self.columns;
        let (Some(asked), Some(graph)) = (c.asked(), c.graph.clone()) else {
            return;
        };
        if c.reply.as_ref().is_some_and(|(a, _)| *a == asked)
            || c.asking.as_ref().is_some_and(|(a, _)| *a == asked)
        {
            return;
        }
        let question = asked.clone();
        let work = cx.background_spawn(async move {
            let (_, dataset, column, upstream) = question;
            let target = Target { dataset, column };
            if upstream {
                Reply::Sources(Box::new(impact::sources(&graph, &target)))
            } else {
                Reply::Impact(Box::new(impact::impact(&graph, &target)))
            }
        });
        let of = asked.clone();
        let task = cx.spawn(async move |this, cx| {
            let reply = work.await;
            let _ = this.update(cx, |this, cx| {
                let c = &mut this.columns;
                if c.asked().as_ref() == Some(&of) {
                    c.clear_question();
                    c.reply = Some((of, reply));
                    cx.notify();
                }
            });
        });
        c.asking = Some((asked, task));
    }

    pub(super) fn set_columns_mode(&mut self, on: bool, cx: &mut Context<Self>) {
        self.columns.on = on;
        cx.notify();
    }

    pub(super) fn pick_lineage_table(&mut self, id: DatasetId, cx: &mut Context<Self>) {
        let c = &mut self.columns;
        if c.table.as_ref().is_some_and(|(t, _)| *t == id) {
            return;
        }
        c.table = c
            .tables
            .iter()
            .find(|(t, _, _)| *t == id)
            .map(|(id, label, _)| (*id, label.clone()));
        c.column = None;
        c.clear_question();
        cx.notify();
    }

    pub(super) fn pick_lineage_column(&mut self, name: String, cx: &mut Context<Self>) {
        self.columns.column = Some(name);
        cx.notify();
    }

    pub(super) fn set_columns_upstream(&mut self, upstream: bool, cx: &mut Context<Self>) {
        self.columns.upstream = upstream;
        cx.notify();
    }

    pub(super) fn stop_column_build(&mut self, cx: &mut Context<Self>) {
        self.columns.building = None;
        self.columns.stopped = self.columns.built.take();
        cx.notify();
    }

    pub(super) fn restart_column_build(&mut self, cx: &mut Context<Self>) {
        self.columns.stopped = None;
        self.columns.built = None;
        cx.notify();
    }

    fn column_rows(&self) -> Vec<Row> {
        self.columns.answer().map_or_else(Vec::new, |(_, reply)| {
            rows(&entries(reply, 0, &self.columns.opened))
        })
    }

    pub(super) fn move_column_cursor(&mut self, delta: isize) -> bool {
        let rows = self.column_rows();
        let at = self
            .columns
            .cursor
            .and_then(|c| rows.iter().position(|r| *r == c));
        let next = match at {
            None if rows.is_empty() => return false,
            None => 0,
            Some(at) => at.saturating_add_signed(delta).min(rows.len() - 1),
        };
        let changed = self.columns.cursor != Some(rows[next]);
        self.columns.cursor = Some(rows[next]);
        if let Some((_, reply)) = self.columns.answer()
            && let Some(ix) = entries(reply, 0, &self.columns.opened)
                .iter()
                .position(|e| matches!(e, Entry::Hit(r, _) if *r == rows[next]))
        {
            self.columns.list.reveal(ix);
        }
        changed
    }

    /// Opens or closes the path of the row under the cursor.
    pub(super) fn toggle_column_row(&mut self, row: Option<Row>) -> bool {
        let Some(row) = row.or(self.columns.cursor) else {
            return self.move_column_cursor(1);
        };
        self.columns.cursor = Some(row);
        if !self.columns.opened.remove(&row) {
            self.columns.opened.insert(row);
        }
        true
    }

    /// Asks the app to read `store`'s SQL over its SQL endpoint.
    pub(super) fn read_store_sql(&mut self, store: ResourceKey, cx: &mut Context<Self>) {
        self.columns.sql_request += 1;
        let request = self.columns.sql_request;
        self.columns
            .sql
            .insert(store.clone(), SqlRead::Reading(request));
        cx.notify();
        let key = store.clone();
        self.resolve_endpoint_connection(store, cx, move |this, result, cx| {
            if this.columns.sql.get(&key) != Some(&SqlRead::Reading(request)) {
                return;
            }
            match result {
                Ok(conn) => cx.emit(super::FabricStudioEvent::ReadEndpointSql {
                    store: key,
                    request,
                    conn,
                }),
                Err(load) => {
                    let text = super::endpoint::unavailable_text(&load);
                    this.columns.sql.insert(key, SqlRead::Failed(text));
                    cx.notify();
                }
            }
        });
    }

    /// The handle of the read the app started for `request`.
    pub fn hold_endpoint_sql(&mut self, request: u64, cancel: QueryCancel) {
        let wanted = SqlRead::Reading(request);
        if self.columns.sql.values().any(|r| *r == wanted) {
            self.columns.sql_cancel.insert(request, cancel);
        } else {
            cancel.halt();
        }
    }

    /// Stops a read in progress; an answer that still comes is dropped.
    pub(super) fn stop_store_sql(&mut self, store: &ResourceKey, cx: &mut Context<Self>) {
        if let Some(SqlRead::Reading(request)) = self.columns.sql.remove(store)
            && let Some(cancel) = self.columns.sql_cancel.remove(&request)
        {
            cancel.cancel(cx);
        }
        cx.notify();
    }

    /// The app's answer to [`super::FabricStudioEvent::ReadEndpointSql`]. An
    /// answer for another load, or one the user stopped waiting for, is
    /// dropped.
    pub fn apply_endpoint_sql(
        &mut self,
        store: ResourceKey,
        request: u64,
        result: Result<StoreSql, String>,
        cx: &mut Context<Self>,
    ) {
        self.columns.sql_cancel.remove(&request);
        if self.columns.sql.get(&store) != Some(&SqlRead::Reading(request)) {
            return;
        }
        match result {
            Ok(sql) => {
                self.columns.sql.remove(&store);
                self.columns.stores.retain(|(k, _)| *k != store);
                self.columns.stores.push((store, sql));
                self.columns.extras_rev += 1;
            }
            Err(message) => {
                self.columns.sql.insert(store, SqlRead::Failed(message));
            }
        }
        cx.notify();
    }

    pub(super) fn add_lineage_events(
        &mut self,
        files: Vec<(String, String)>,
        error: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.columns.error = error;
        if !files.is_empty() {
            for (name, text) in files {
                self.columns.events.retain(|(n, _)| *n != name);
                self.columns.events.push((name, text));
            }
            self.columns.extras_rev += 1;
        }
        cx.notify();
    }

    pub(super) fn remove_lineage_events(&mut self, cx: &mut Context<Self>) {
        self.columns.events.clear();
        self.columns.extras_rev += 1;
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_fabric::column_lineage::impact::target;

    fn reply(upstream: bool) -> Reply {
        let g = sample::sample_material(chrono::Utc::now())
            .build(Limits::default(), &|| false, &mut |_, _| {})
            .expect("graph");
        let t = target(&g, sample::TABLE, sample::COLUMN).expect("the opening question");
        if upstream {
            Reply::Sources(Box::new(impact::sources(&g, &t)))
        } else {
            Reply::Impact(Box::new(impact::impact(&g, &t)))
        }
    }

    #[test]
    fn an_answer_lists_certain_then_possible_then_unread() {
        let all = entries(&reply(false), 2, &BTreeSet::new());
        let at = |want: &dyn Fn(&Entry) -> bool| all.iter().position(want).expect("entry");
        let breaks = at(&|e| matches!(e, Entry::Effect(Effect::Breaks, 8)));
        let changes = at(&|e| matches!(e, Entry::Effect(Effect::Changes, 2)));
        let stale = at(&|e| matches!(e, Entry::Effect(Effect::Stale, 1)));
        let open = at(&|e| matches!(e, Entry::Open(2)));
        let elsewhere = at(&|e| matches!(e, Entry::Elsewhere(n) if *n > 0));
        let missing = at(&|e| matches!(e, Entry::NotRead(2)));
        assert!(breaks < changes && changes < stale && stale < open);
        assert!(open < elsewhere && elsewhere < missing);
        assert_eq!(all.first(), Some(&Entry::Head));
        assert_eq!(all.last(), Some(&Entry::Foot));
        assert_eq!(rows(&all).len(), 11);
    }

    #[test]
    fn places_only_comments_name_come_after_the_code() {
        let Reply::Impact(mut i) = reply(false) else {
            panic!("an impact answer")
        };
        let elsewhere = i.elsewhere.len();
        let mut row = i.open[0].clone();
        i.open.truncate(1);
        row.reason = UnknownReason::OnlyInComments;
        i.open.push(row);
        let all = entries(&Reply::Impact(i), 1, &BTreeSet::new());
        let at = |want: Entry| all.iter().position(|e| *e == want).expect("entry");
        let comments = at(Entry::Comments(1));
        assert!(at(Entry::Open(1)) < at(Entry::Elsewhere(elsewhere)));
        assert!(at(Entry::Elsewhere(elsewhere)) < comments);
        assert!(comments < at(Entry::NotRead(1)));
        // The row under each heading is the one the heading counts.
        assert_eq!(all[at(Entry::Open(1)) + 1], Entry::Gap(0));
        assert_eq!(all[comments + 1], Entry::Gap(1));
    }

    #[test]
    fn an_opened_row_shows_its_path_and_no_result_says_so() {
        let row = Row::PossibleSource(0);
        let all = entries(&reply(true), 0, &BTreeSet::from([row]));
        assert!(all.contains(&Entry::Nothing), "{all:?}");
        assert!(all.contains(&Entry::Hit(row, true)));
        assert!(all.contains(&Entry::Step(row, 0)));
        assert_eq!(rows(&all), [row]);

        // A row that reads the column itself has no steps, but still opens
        // to the line that does.
        let row = Row::Hit(0);
        let all = entries(&reply(false), 0, &BTreeSet::from([row]));
        assert!(!all.contains(&Entry::Step(row, 0)));
        assert!(all.contains(&Entry::Use(row)));
    }

    /// The graph of one warehouse with a view and a loose script.
    fn masked(files: &[(&str, &str)], rules: Masks) -> ColumnGraph {
        let dir = tempfile::tempdir().expect("folder");
        for (path, text) in files {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().expect("folder")).expect("made");
            std::fs::write(path, text).expect("written");
        }
        let folder = sqlly_fabric::git_diff::read_local_git_folder(dir.path()).expect("read");
        let mut g = load::Material::from_git(folder, "repo")
            .build(Limits::default(), &|| false, &mut |_, _| {})
            .expect("built");
        assert!(g.hide_values(Arc::new(rules), &|| false));
        g
    }

    fn default_masks() -> Masks {
        Masks::new(Ok(MaskingRules::default()), None, Vec::new())
    }

    const PLATFORM: (&str, &str) = (
        "Wh.Warehouse/.platform",
        r#"{"metadata": {"type": "Warehouse", "displayName": "Wh"}, "config": {"logicalId": "a"}}"#,
    );

    #[test]
    fn the_apps_masking_rules_hide_values_in_the_code() {
        let case =
            "SELECT CASE p.ssn\n WHEN '123-45-6789' THEN p.region\n END AS r FROM dbo.people p";
        let list = "SELECT p.region FROM dbo.people p\nWHERE p.ssn IN ('987-65-4321',\n '123-45-6789') AND p.region > ''";
        let view = format!("CREATE VIEW dbo.v AS {case}");
        let g = masked(
            &[
                PLATFORM,
                (
                    "Wh.Warehouse/t.sql",
                    "CREATE TABLE dbo.people (ssn char(11), region varchar(9))",
                ),
                ("Wh.Warehouse/v.sql", &view),
                (
                    "Wh.Warehouse/w.sql",
                    "CREATE VIEW dbo.w AS SELECT region FROM dbo.people WHERE region = 'West'",
                ),
                ("scripts/case.sql", case),
                ("scripts/list.sql", list),
            ],
            default_masks(),
        );
        let answer = impact::impact(&g, &target(&g, "dbo.people", "region").expect("found"));
        let mut quoted = 0;
        for open in answer.open.iter().chain(&answer.elsewhere) {
            assert!(!open.subject.contains("123-45"), "{}", open.subject);
            quoted += usize::from(open.subject.contains("[masked]"));
        }
        assert!(quoted >= 2, "{:?}", answer.open);
        // The lines that rows show.
        let of = |path: &str| {
            let at = g.processes.iter().position(|p| p.path.ends_with(path));
            at.expect("a view") as ProcessId
        };
        for line in 1..=3 {
            let shown = g.line_to_show(of("v.sql"), line, &source_line(&view, line));
            assert!(!shown.contains("123-45"), "{shown}");
        }
        let west = "WHERE region = 'West'";
        assert_eq!(g.line_to_show(of("w.sql"), 1, west), west);
    }

    #[test]
    fn rules_that_cannot_be_read_hide_every_value() {
        for (rules, lost) in [
            (Err("damaged".to_string()), None),
            (Ok(MaskingRules::default()), Some("damaged".to_string())),
        ] {
            let g = masked(&[PLATFORM], Masks::new(rules, lost, Vec::new()));
            assert_eq!(g.rules_unread(), Some("damaged"));
        }
        let off = MaskingRules {
            enabled: false,
            ..MaskingRules::default()
        };
        assert_eq!(
            Masks::new(Ok(off), Some("x".into()), Vec::new()).unread,
            None
        );
    }

    /// After the masking rules changed, the old answer is gone at once, and
    /// stays gone when the user stops the new reading.
    #[gpui::test]
    fn an_answer_does_not_outlive_its_masking_rules(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        // The view is not drawn: only what it holds matters.
        let window = cx.add_window(|_, _| gpui::Empty);
        let view = window
            .update(cx, |_, window, cx| {
                cx.new(|cx| {
                    let mut view = FabricStudioView::new(None, window, cx);
                    view.load_sample(cx);
                    view.state.section = Section::Lineage;
                    view.columns.on = true;
                    view
                })
            })
            .expect("window");
        let sync = |cx: &mut gpui::TestAppContext| {
            window
                .update(cx, |_, window, cx| {
                    view.update(cx, |view, cx| view.sync_columns(window, cx));
                })
                .expect("window");
        };
        let settle = |cx: &mut gpui::TestAppContext| {
            // Build, then ask.
            for _ in 0..2 {
                sync(cx);
                cx.run_until_parked();
            }
        };
        settle(cx);
        view.update(cx, |view, _| {
            let c = &mut view.columns;
            assert!(c.answer().is_some());
            // As if the rules were saved since.
            c.rules.0 = c.rules.0.wrapping_add(1);
            if let Some(built) = &mut c.built {
                built.4 = c.rules;
            }
        });
        sync(cx);
        view.update(cx, |view, cx| {
            assert!(view.columns.progress().is_some());
            assert!(view.columns.graph.is_none() && view.columns.answer().is_none());
            assert_eq!(view.columns.column.as_deref(), Some(sample::COLUMN));
            view.stop_column_build(cx);
        });
        settle(cx);
        view.update(cx, |view, cx| {
            assert!(view.columns.was_stopped());
            assert!(view.columns.graph.is_none() && view.columns.answer().is_none());
            view.restart_column_build(cx);
        });
        settle(cx);
        view.update(cx, |view, _| assert!(view.columns.answer().is_some()));
    }

    #[test]
    fn a_line_of_code_is_trimmed_and_cut() {
        assert_eq!(source_line("a\r\n   b  \r\nc", 2), "b");
        assert_eq!(source_line("a", 0), "a");
        assert_eq!(source_line("a", 9), "");
        assert_eq!(source_line("  {", 1), "");
        assert_eq!(cut(&source_line(&"é".repeat(300), 1)).chars().count(), 200);
        let long = source_line(&"é".repeat(1_000_000), 1);
        assert_eq!(long.chars().count(), 4_001);
    }
}
