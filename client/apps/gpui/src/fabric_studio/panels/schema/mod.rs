//! Warehouse schema: scripts, compare, dependencies, diagrams, descriptions,
//! data checks, load statements, SQL projects and migration checks. Everything
//! here reads or writes text; statements open in a query tab and nothing runs
//! until the user presses Run.

mod load;
#[cfg(not(target_arch = "wasm32"))]
mod note_store;
mod render;
mod view;

use std::collections::VecDeque;

use gpui_component::input::TextareaState;
use sqlly_fabric::schema::catalog::{Catalog, CatalogPart};
use sqlly_fabric::schema::checks::{CheckPlan, Outcome};
use sqlly_fabric::schema::migrate::{Migration, Origin};
use sqlly_fabric::schema::movement::FileType;
use sqlly_fabric::schema::notes::{NotePath, Notes};
use sqlly_fabric::schema::script::TableRows;

use super::super::*;
use super::PanelQueryResult;
use view::View;

pub(super) const ICON: AppIcon = AppIcon::Table;

/// Rows of each table a data script may hold.
const DATA_ROWS: usize = 1_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side {
    Source,
    Target,
}

/// One query of the running read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Part(Side, CatalogPart),
    /// Rows of the table at this place in the source catalog.
    Rows(usize),
    /// The check at this place in the plan.
    Check(usize),
}

impl Step {
    fn side(self) -> Side {
        match self {
            Self::Part(side, _) => side,
            Self::Rows(_) | Self::Check(_) => Side::Source,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Status {
    /// Asking Fabric for the item's endpoint.
    Connecting,
    Reading,
    Ready(DateTime<Utc>),
    Failed(String),
}

/// The catalog of one item.
struct Reading {
    key: ResourceKey,
    /// `None` for sample data.
    conn: Option<endpoint::EndpointConnection>,
    catalog: Catalog,
    status: Status,
}

impl Reading {
    fn ready(&self) -> bool {
        matches!(self.status, Status::Ready(_))
    }
}

pub(in crate::fabric_studio) struct PanelState {
    view: View,
    source: Option<Reading>,
    target: Option<Reading>,
    queue: VecDeque<Step>,
    current: Option<(u64, Step)>,
    next_request: u64,
    /// How many steps the running read started with.
    steps: usize,
    rows: Vec<TableRows>,
    checks: CheckPlan,
    outcomes: Vec<Outcome>,
    /// Write the drops of a deploy script as statements, not comments.
    drops: bool,
    file: FileType,
    origin: Origin,
    migration: Option<Migration>,
    analyzing: bool,
    notes: Notes,
    /// The account whose descriptions `notes` holds; `None` for sample data.
    notes_account: Option<String>,
    /// Why descriptions cannot be kept on this computer.
    notes_error: Option<String>,
    /// The object chosen in the Descriptions and Load views.
    object: Option<NotePath>,
    /// The last thing that went wrong or was done, already in words.
    message: Option<(bool, String)>,

    item_select: Entity<SelectState<Vec<String>>>,
    target_select: Entity<SelectState<Vec<String>>>,
    object_select: Entity<SelectState<Vec<String>>>,
    items: Vec<ResourceKey>,
    items_sig: Option<(u64, u64)>,
    objects: Vec<NotePath>,
    objects_dirty: bool,
    note_input: Entity<TextareaState>,
    address_input: Entity<InputState>,
    /// What is typed there.
    address: String,
    script_input: Entity<TextareaState>,

    /// Raised by every change to what a view shows.
    rev: u64,
    output: Option<((u64, u64), Rc<view::Output>)>,
    grid: grid_cache::GridCache<(u64, u64), Entity<sqlly_datatable::SqllyDataTable>>,
    _subscriptions: Vec<Subscription>,
}

impl PanelState {
    pub(super) fn new(window: &mut Window, cx: &mut Context<FabricStudioView>) -> Self {
        let mut select = || cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let (item_select, target_select, object_select) = (select(), select(), select());
        let note_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .soft_wrap(true)
                .auto_grow(3, 8)
                .placeholder(crate::localization::input_placeholder(
                    window,
                    cx,
                    "fabric_studio.schema.note_placeholder",
                ))
        });
        let script_input = cx.new(|cx| {
            TextareaState::new(window, cx).auto_grow(6, 14).placeholder(
                crate::localization::input_placeholder(
                    window,
                    cx,
                    "fabric_studio.schema.migrate_placeholder",
                ),
            )
        });
        let address_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "fabric_studio.schema.address_placeholder",
            ))
        });
        let subs = vec![
            cx.subscribe_in(
                &item_select,
                window,
                |this: &mut FabricStudioView, select, ev: &SelectEvent<Vec<String>>, window, cx| {
                    let SelectEvent::Confirm(_) = ev;
                    let row = select.read(cx).selected_index(cx).map(|i| i.row);
                    this.pick_schema_item(Side::Source, row, window, cx);
                },
            ),
            cx.subscribe_in(
                &target_select,
                window,
                |this: &mut FabricStudioView, select, ev: &SelectEvent<Vec<String>>, window, cx| {
                    let SelectEvent::Confirm(_) = ev;
                    let row = select.read(cx).selected_index(cx).map(|i| i.row);
                    this.pick_schema_item(Side::Target, row, window, cx);
                },
            ),
            cx.subscribe_in(
                &object_select,
                window,
                |this: &mut FabricStudioView, select, ev: &SelectEvent<Vec<String>>, window, cx| {
                    let SelectEvent::Confirm(_) = ev;
                    let row = select.read(cx).selected_index(cx).map(|i| i.row);
                    this.pick_schema_object(row, window, cx);
                },
            ),
            cx.subscribe_in(
                &address_input,
                window,
                |this: &mut FabricStudioView, input, ev: &InputEvent, _w, cx| {
                    if let InputEvent::Change = ev {
                        let panel = &mut this.panels.schema;
                        panel.address = input.read(cx).value().to_string();
                        let guess = FileType::from_address(&panel.address);
                        panel.file = guess.unwrap_or(panel.file);
                        panel.rev += 1;
                        cx.notify();
                    }
                },
            ),
        ];
        Self {
            view: View::default(),
            source: None,
            target: None,
            queue: VecDeque::new(),
            current: None,
            next_request: 0,
            steps: 0,
            rows: Vec::new(),
            checks: CheckPlan::default(),
            outcomes: Vec::new(),
            drops: false,
            file: FileType::default(),
            origin: Origin::default(),
            migration: None,
            analyzing: false,
            notes: Notes::default(),
            notes_account: None,
            notes_error: None,
            object: None,
            message: None,
            item_select,
            target_select,
            object_select,
            items: Vec::new(),
            items_sig: None,
            objects: Vec::new(),
            objects_dirty: true,
            note_input,
            address_input,
            address: String::new(),
            script_input,
            rev: 0,
            output: None,
            grid: Default::default(),
            _subscriptions: subs,
        }
    }

    /// Drops everything loaded for the previous account or sample. The
    /// pasted script to migrate came from the user and stays.
    pub(super) fn reset(&mut self) {
        self.source = None;
        self.target = None;
        self.queue.clear();
        self.current = None;
        self.rows.clear();
        self.checks = CheckPlan::default();
        self.outcomes.clear();
        self.migration = None;
        self.analyzing = false;
        self.notes = Notes::default();
        self.notes_account = None;
        self.notes_error = None;
        self.object = None;
        self.message = None;
        self.items_sig = None;
        self.objects_dirty = true;
        self.rev += 1;
        self.output = None;
    }

    fn side(&self, side: Side) -> Option<&Reading> {
        match side {
            Side::Source => self.source.as_ref(),
            Side::Target => self.target.as_ref(),
        }
    }

    fn side_mut(&mut self, side: Side) -> &mut Option<Reading> {
        match side {
            Side::Source => &mut self.source,
            Side::Target => &mut self.target,
        }
    }

    fn busy(&self) -> bool {
        self.current.is_some()
    }
}
