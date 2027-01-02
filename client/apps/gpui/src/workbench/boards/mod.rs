//! Boards: pinned results as charts, figures and tables that read again with
//! shared filters.
//!
//! - [`tile`] draws one tile from the data it holds.
//! - [`panels`] holds the forms around a board: name, digest, share, export.
//!
//! [`crate::board_pin`] is the dialog that pins a result or changes a tile.
//!
//! Each tile is read on its own and shown as soon as it is there. The reads
//! themselves, and how far a tile can be trusted, are in
//! `sqlly_services::boards`.

mod panels;
mod tile;

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use chrono::Utc;
use gpui::prelude::*;
use gpui::{
    AnyElement, AnyView, App, Context, Entity, Hsla, Render, Subscription, Window, div, px,
    relative,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::{Disableable as _, Selectable as _, Sizable as _};
use sqlly_core::ConnectionProfile;
use sqlly_services::boards::present::{Snapshot, label, notes, span};
use sqlly_services::boards::run::{
    Masking, Production, ROW_CAP, Reader, Reading, Standing, TileData, TileError, TileState,
    tile_key,
};
use sqlly_services::boards::{
    Board, BoardError, BoardStore, Tile, TileView, params, reads_on_open,
};
use sqlly_services::notebook::params::{ParamType, ParameterDef, ResolvedParams, SystemClock};
use sqlly_services::tool_read::{ReadError, ToolTable};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::WorkbenchContext;
use super::kit::{self, CancelOnDrop};
use crate::board_pin::{PinDialog, PinEvent};
use crate::connection::ConnectionStore;
use crate::localization::{format, input_placeholder, message, text};
use crate::masking_rules::MaskingRules;
use crate::preferences::MaskingRulesFile as _;
use crate::saved_charts::{REFRESH_CHOICES, chart_sql, grid_spec, refresh_label};
use crate::theme::Theme;
use crate::tool_dialog::{SavedMasks, masked_formats, masked_in_results_of, saved_masks};
use panels::Panels;
use tile::{Picture, columns_of, dim};

/// How often an open board looks whether a tile is due or its file changed.
const TICK: Duration = Duration::from_secs(5);

pub fn build(ctx: WorkbenchContext, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| Boards::new(ctx, BoardStore::default_location(), window, cx))
        .into()
}

/// The filter fields of the board on screen.
struct Fields {
    board: Uuid,
    /// The filters the fields were made for, with their defaults.
    filters: Vec<ParameterDef>,
    inputs: Vec<(String, Entity<InputState>)>,
    _subscriptions: Vec<Subscription>,
}

/// A read under way, and the question it answers.
struct Running {
    key: Option<String>,
    _guard: CancelOnDrop,
}

struct Boards {
    ctx: WorkbenchContext,
    store: BoardStore,
    boards: Vec<Arc<Board>>,
    /// Why the boards cannot be read, or the old charts not moved.
    problem: Option<String>,
    /// When the file changed last, as far as this view knows.
    file_time: Option<SystemTime>,
    selected: Option<Uuid>,
    states: HashMap<Uuid, TileState>,
    pictures: HashMap<Uuid, Picture>,
    /// The masks the tiles of a board were last hidden by.
    masks: HashMap<Uuid, SavedMasks>,
    running: HashMap<Uuid, Running>,
    /// What was typed into the filters and applied, by board.
    typed: HashMap<Uuid, BTreeMap<String, String>>,
    values: ResolvedParams,
    keys: HashMap<Uuid, String>,
    fields: Option<Fields>,
    arranging: bool,
    panels: Panels,
    dialog: Option<Entity<PinDialog>>,
    /// How the last change, export or share ended.
    notice: Option<Result<String, String>>,
    working: Option<CancelOnDrop>,
    /// Drawn since the last tick. A tab nobody looks at reads nothing.
    on_screen: bool,
    _ticker: gpui::Task<()>,
}

/// The connection of a board as it is saved now.
pub(crate) fn profile_of(board: &Board) -> Option<ConnectionProfile> {
    let connections = ConnectionStore::global();
    let profile = connections.get(board.connection_id?)?;
    Some(connections.with_its_tunnel(connections.with_current_masking(profile)))
}

/// Hide in `data` what the results grid would mask for `sql` on `profile` as
/// saved now, column formats and the statement's own `mask=` included. `None`
/// when that is hidden already.
fn masked_again(data: &TileData, sql: &str, profile: &ConnectionProfile) -> Option<TileData> {
    let columns = columns_of(&data.table);
    let mut masked = masked_in_results_of(&columns, sql, profile);
    masked.retain(|at| {
        columns
            .get(*at)
            .is_some_and(|column| !data.hidden.contains(&column.name))
    });
    if masked.is_empty() {
        return None;
    }
    let mut data = data.clone();
    data.hide(&masked);
    Some(data)
}

fn said(error: &BoardError) -> String {
    message(error.message())
}

impl Boards {
    fn new(
        ctx: WorkbenchContext,
        store: BoardStore,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let ticker = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(TICK).await;
                if this
                    .update(cx, |this: &mut Self, cx| this.tick(cx))
                    .is_err()
                {
                    break;
                }
            }
        });
        let mut this = Self {
            ctx,
            store,
            boards: Vec::new(),
            problem: None,
            file_time: None,
            selected: None,
            states: HashMap::new(),
            pictures: HashMap::new(),
            masks: HashMap::new(),
            running: HashMap::new(),
            typed: HashMap::new(),
            values: ResolvedParams::default(),
            keys: HashMap::new(),
            fields: None,
            arranging: false,
            panels: Panels::new(window, cx),
            dialog: None,
            notice: None,
            working: None,
            on_screen: false,
            _ticker: ticker,
        };
        let moved = crate::saved_charts::move_old_charts().err();
        this.reload(cx);
        if this.problem.is_none() {
            this.problem = moved;
        }
        let here = this.ctx.profile.as_ref().map(|p| p.id.0);
        let first = this
            .boards
            .iter()
            .find(|b| b.connection_id == here)
            .or_else(|| this.boards.first())
            .map(|b| b.id);
        if let Some(first) = first {
            this.select(first, cx);
        }
        this
    }

    fn board(&self) -> Option<Arc<Board>> {
        let id = self.selected?;
        self.boards.iter().find(|b| b.id == id).cloned()
    }

    fn file_changed_at(&self) -> Option<SystemTime> {
        std::fs::metadata(self.store.path())
            .and_then(|meta| meta.modified())
            .ok()
    }

    /// Read the boards file again.
    fn reload(&mut self, cx: &mut Context<Self>) {
        self.file_time = self.file_changed_at();
        match self.store.list() {
            Ok(boards) => {
                self.boards = boards.into_iter().map(Arc::new).collect();
                self.problem = None;
            }
            // Boards already on screen stay; the message says they may be old.
            Err(why) => self.problem = Some(said(&why)),
        }
        if self.board().is_none() {
            self.selected = self.boards.first().map(|b| b.id);
        }
        self.settle();
        cx.notify();
    }

    /// Work out the filter values and what each tile asks with them.
    fn settle(&mut self) {
        self.keys.clear();
        self.values = ResolvedParams::default();
        let Some(board) = self.board() else { return };
        let none = BTreeMap::new();
        let typed = self.typed.get(&board.id).unwrap_or(&none);
        self.values = params::resolve(&board.parameters, typed, &SystemClock);
        let Some(profile) = profile_of(&board) else {
            return;
        };
        for tile in &board.tiles {
            if let Ok(key) = tile_key(tile, &profile, &board, &self.values) {
                self.keys.insert(tile.id, key);
            }
        }
    }

    fn select(&mut self, id: Uuid, cx: &mut Context<Self>) {
        if self.selected != Some(id) {
            self.stop();
            self.panels.close();
            self.arranging = false;
            self.notice = None;
        }
        self.selected = Some(id);
        self.settle();
        let Some(board) = self.board() else { return };
        // A warehouse bills for each read, so there a click or a set interval
        // starts one, never opening the board.
        if profile_of(&board).is_some_and(|p| reads_on_open(p.database_type)) {
            let unread: Vec<Uuid> = board
                .tiles
                .iter()
                .map(|t| t.id)
                .filter(|id| {
                    let held = self.states.get(id).and_then(|s| s.data.as_ref());
                    held.map(|d| &d.key) != self.keys.get(id) || held.is_none()
                })
                .collect();
            self.read(&unread, false, cx);
        }
        cx.notify();
    }

    /// Stop every read. What tiles show stays.
    fn stop(&mut self) {
        for (tile, _) in self.running.drain() {
            if let Some(state) = self.states.get_mut(&tile) {
                state.stop(Utc::now());
            }
        }
    }

    fn read_all(&mut self, cx: &mut Context<Self>) {
        if let Some(board) = self.board() {
            let all: Vec<Uuid> = board.tiles.iter().map(|t| t.id).collect();
            self.read(&all, false, cx);
        }
    }

    /// Read these tiles of the board on screen. How many run at once is
    /// limited where they run. `by_itself` when only their time has come.
    fn read(&mut self, tiles: &[Uuid], by_itself: bool, cx: &mut Context<Self>) {
        if tiles.is_empty() {
            return;
        }
        // Filters may follow the date.
        self.settle();
        let Some(board) = self.board() else { return };
        let now = Utc::now();
        let Some(profile) = profile_of(&board) else {
            for tile in tiles {
                let state = self.states.entry(*tile).or_default();
                state.take(Err(TileError::NoConnection), now);
            }
            cx.notify();
            return;
        };
        let production = Production::of(crate::app::production_rules::is_production(&profile));
        let reading = Reading {
            executor: self.ctx.services(&profile).queries.clone(),
            profile,
            board: Arc::clone(&board),
            values: self.values.clone(),
            masking: Masking {
                rules: MaskingRules::load(),
                reader: Reader::Here,
                also: None,
                formats: masked_formats(),
            },
            row_cap: ROW_CAP,
            production: Some(production),
            cancel: CancellationToken::new(),
        };
        for tile in board.tiles.iter().filter(|t| tiles.contains(&t.id)) {
            let key = self.keys.get(&tile.id).cloned();
            if self.running.get(&tile.id).is_some_and(|r| r.key == key) {
                continue;
            }
            self.states.entry(tile.id).or_default().loading = true;
            let (board, id) = (board.id, tile.id);
            let (reading, tile) = (reading.clone(), tile.clone());
            let how = kit::How {
                by_itself,
                stop: None,
            };
            let guard = kit::run_signed_with(
                &self.ctx,
                [reading.profile.clone()],
                how,
                cx,
                move |[profile], cancel| async move {
                    let reading = Reading {
                        profile,
                        cancel,
                        ..reading
                    };
                    Ok(reading.tile(&tile).await)
                },
                move |this: &mut Self, result, _| this.arrived(board, id, result),
            );
            // An earlier read with other filters ends here.
            self.running.insert(id, Running { key, _guard: guard });
        }
        cx.notify();
    }

    /// Hide what a mask covers that was saved after the tiles were read. No
    /// read starts for it: some connections bill for each.
    fn sync_masks(&mut self, board: &Board, profile: &ConnectionProfile) {
        let now = saved_masks([profile]);
        if self.masks.get(&board.id) == Some(&now) {
            return;
        }
        self.masks.insert(board.id, now);
        for tile in &board.tiles {
            let Some(state) = self.states.get_mut(&tile.id) else {
                continue;
            };
            let again = state
                .data
                .as_ref()
                .and_then(|data| masked_again(data, &tile.sql, profile));
            if let Some(data) = again {
                state.data = Some(Arc::new(data));
            }
        }
    }

    fn arrived(
        &mut self,
        board: Uuid,
        tile: Uuid,
        result: Result<Result<TileData, TileError>, ReadError>,
    ) {
        self.running.remove(&tile);
        let mut result = result.unwrap_or_else(|why| Err(TileError::Read(why)));
        // The masks may have changed while it read.
        let of = self.boards.iter().find(|b| b.id == board);
        if let (Ok(data), Some(of)) = (&mut result, of)
            && let (Some(tile), Some(profile)) = (of.tile(tile), profile_of(of))
            && let Some(again) = masked_again(data, &tile.sql, &profile)
        {
            *data = again;
        }
        if let Ok(data) = &result {
            let (store, at) = (self.store.clone(), data.read_at);
            // Only a note for the next start; the tile shows its time anyway.
            crate::tokio_handle()
                .spawn_blocking(move || store.note_reads(board, &[(tile, at)]).ok());
        }
        self.states
            .entry(tile)
            .or_default()
            .take(result, Utc::now());
    }

    fn tick(&mut self, cx: &mut Context<Self>) {
        if !std::mem::take(&mut self.on_screen) {
            return;
        }
        if self.file_changed_at() != self.file_time {
            self.reload(cx);
        }
        if let Some(board) = self.board() {
            let now = Utc::now();
            let due: Vec<Uuid> = board
                .tiles
                .iter()
                .filter(|t| t.refresh_secs.is_some())
                .filter(|t| match self.states.get(&t.id) {
                    Some(state) => state.is_due(t.refresh_secs, now),
                    None => true,
                })
                .map(|t| t.id)
                .collect();
            self.read(&due, true, cx);
        }
        // The age of what is on screen moves on.
        cx.notify();
    }

    /// Change the board on screen, and say so when that fails.
    fn change(
        &mut self,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Board) -> Result<(), BoardError>,
    ) -> bool {
        let Some(id) = self.selected else {
            return false;
        };
        let changed = self.store.change(id, change);
        let done = changed.is_ok();
        self.notice = changed.err().map(|why| Err(said(&why)));
        self.reload(cx);
        done
    }

    /// Take the filter fields over and read with them.
    fn apply_filters(&mut self, cx: &mut Context<Self>) {
        let Some(fields) = &self.fields else { return };
        let typed = fields
            .inputs
            .iter()
            .map(|(name, input)| (name.clone(), input.read(cx).value().to_string()))
            .collect();
        self.typed.insert(fields.board, typed);
        self.read_all(cx);
    }

    /// Keep the applied values as what the board starts with.
    fn keep_as_defaults(&mut self, cx: &mut Context<Self>) {
        self.apply_filters(cx);
        let values = self.values.clone();
        self.change(cx, |board| {
            for def in &mut board.parameters {
                if let Some(value) = values.get(&def.name) {
                    def.default = Some(value.to_json());
                }
            }
            Ok(())
        });
    }

    fn next_type(&mut self, name: &str, cx: &mut Context<Self>) {
        let name = name.to_string();
        self.change(cx, |board| {
            if let Some(def) = board.parameters.iter_mut().find(|d| d.name == name)
                && let Some(next) = type_after(&def.ty)
            {
                def.ty = next;
                // A default of the old type means nothing to the new one.
                def.default = None;
            }
            Ok(())
        });
        // The placeholder says how the new type is written.
        self.fields = None;
    }

    fn ensure_fields(&mut self, board: &Board, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .fields
            .as_ref()
            .is_some_and(|f| f.board == board.id && f.filters == board.parameters)
        {
            return;
        }
        let typed = self.typed.get(&board.id);
        let mut subscriptions = Vec::new();
        let inputs = board
            .parameters
            .iter()
            .map(|def| {
                let value = typed
                    .and_then(|t| t.get(&def.name).cloned())
                    .or_else(|| self.values.get(&def.name).map(params::shown))
                    .unwrap_or_default();
                let hint = type_hint(&def.ty);
                let input = cx.new(|cx| {
                    InputState::new(window, cx).placeholder(input_placeholder(window, cx, hint))
                });
                input.update(cx, |input, cx| input.set_value(value, window, cx));
                subscriptions.push(cx.subscribe(&input, |this, _, event: &InputEvent, cx| {
                    if let InputEvent::PressEnter { .. } = event {
                        this.apply_filters(cx);
                    }
                }));
                (def.name.clone(), input)
            })
            .collect();
        self.fields = Some(Fields {
            board: board.id,
            filters: board.parameters.clone(),
            inputs,
            _subscriptions: subscriptions,
        });
    }

    /// The tile's query in a tab of its own, with the filter values in place.
    fn open_tile(&mut self, tile: Uuid, cx: &mut Context<Self>) {
        let Some(board) = self.board() else { return };
        let Some(tile) = board.tile(tile) else { return };
        let Some(mut profile) = profile_of(&board) else {
            self.notice = Some(Err(message(TileError::NoConnection.message())));
            cx.notify();
            return;
        };
        let engine = profile.database_type;
        let sql = params::bind(engine, &tile.sql, &board.parameters, &self.values)
            .unwrap_or_else(|_| tile.sql.clone());
        let sql = match &tile.view {
            TileView::Chart {
                chart,
                grid_directive,
            } => match grid_spec(chart, grid_directive.as_deref()) {
                Some(spec) => chart_sql(&sql, &spec),
                None => sql,
            },
            TileView::Figure { .. } | TileView::Table { .. } => sql,
        };
        if let Some(database) = &tile.database {
            profile.database = Some(database.clone());
        }
        self.ctx.open_query(&profile, tile.title.clone(), sql, cx);
    }

    fn edit_tile(&mut self, tile: Uuid, cx: &mut Context<Self>) {
        let Some(board) = self.board() else { return };
        let (Some(tile), Some(profile)) = (board.tile(tile), profile_of(&board)) else {
            self.notice = Some(Err(message(TileError::NoConnection.message())));
            cx.notify();
            return;
        };
        let table = self
            .states
            .get(&tile.id)
            .and_then(|s| s.data.as_ref())
            .map(|data| ToolTable {
                columns: tile::columns_of(&data.table),
                rows: data.table.rows.clone(),
                truncated: false,
            })
            .unwrap_or_default();
        let (store, tile, board) = (self.store.clone(), tile.clone(), board.id);
        let dialog = cx.new(|_| PinDialog::edit(store, profile, board, tile, &table));
        cx.subscribe(&dialog, |this, _, event: &PinEvent, cx| match event {
            PinEvent::Pinned { .. } => {
                this.reload(cx);
                if let Some(board) = this.selected {
                    this.select(board, cx);
                }
            }
            PinEvent::Closed => {
                this.dialog = None;
                cx.notify();
            }
        })
        .detach();
        self.dialog = Some(dialog);
        cx.notify();
    }

    fn standing(&self, tile: &Tile) -> Standing {
        self.states
            .get(&tile.id)
            .map_or_else(Standing::default, |s| {
                s.standing(
                    self.keys.get(&tile.id).map(String::as_str),
                    tile.refresh_secs,
                    Utc::now(),
                )
            })
    }

    fn snapshot<'a>(&'a self, board: &'a Board) -> Snapshot<'a> {
        Snapshot {
            board,
            states: &self.states,
            keys: &self.keys,
            values: &self.values,
            now: Utc::now(),
        }
    }

    // ── Drawing ─────────────────────────────────────────────────────────────

    fn board_list(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        div()
            .id("boards-list")
            .w(px(s(200.0)))
            .flex_shrink_0()
            .h_full()
            .overflow_y_scroll()
            .border_r_1()
            .border_color(Theme::border())
            .p(px(s(10.0)))
            .flex()
            .flex_col()
            .gap(px(s(2.0)))
            .child(
                Button::new("boards-new")
                    .small()
                    .label(text("workbench.boards.new_board"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.panels.open_new(window, cx);
                        cx.notify();
                    })),
            )
            .children(self.boards.iter().map(|board| {
                let id = board.id;
                div()
                    .flex()
                    .flex_col()
                    .pt(px(s(6.0)))
                    // As wide as its name, which stands above the connection's.
                    .items_start()
                    .child(
                        Button::new(gpui::SharedString::from(format!("board-{id}")))
                            .ghost()
                            .small()
                            .selected(self.selected == Some(id))
                            .label(board.name.clone())
                            .on_click(cx.listener(move |this, _, _, cx| this.select(id, cx))),
                    )
                    .child(
                        div()
                            .px(px(s(8.0)))
                            .child(dim(board.connection_name.clone())),
                    )
            }))
            .into_any_element()
    }

    fn toolbar(&self, board: &Board, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let reading = !self.running.is_empty();
        let refresh = match board.common_refresh() {
            Some(secs) => refresh_label(secs),
            None if board.tiles.is_empty() => refresh_label(None),
            None => text("workbench.boards.refresh_mixed"),
        };
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(s(6.0)))
            .child(if reading {
                Button::new("board-stop")
                    .small()
                    .label(text("workbench.boards.stop"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.stop();
                        cx.notify();
                    }))
            } else {
                Button::new("board-refresh")
                    .small()
                    .primary()
                    .label(text("workbench.boards.refresh"))
                    .disabled(board.tiles.is_empty())
                    .on_click(cx.listener(|this, _, _, cx| this.read_all(cx)))
            })
            .child(
                Button::new("board-interval")
                    .small()
                    .ghost()
                    .label(refresh)
                    .tooltip(text("workbench.boards.refresh_tooltip"))
                    .disabled(board.tiles.is_empty())
                    .on_click(cx.listener(|this, _, _, cx| {
                        let now = this.board().and_then(|b| b.common_refresh()).flatten();
                        let at = REFRESH_CHOICES.iter().position(|c| *c == now);
                        let next =
                            REFRESH_CHOICES[at.map_or(0, |at| at + 1) % REFRESH_CHOICES.len()];
                        this.change(cx, |board| {
                            board.set_refresh(next);
                            Ok(())
                        });
                    })),
            )
            .child(
                Button::new("board-arrange")
                    .small()
                    .ghost()
                    .selected(self.arranging)
                    .label(text("workbench.boards.arrange"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.arranging = !this.arranging;
                        cx.notify();
                    })),
            )
            .children(self.panel_buttons(cx))
            .into_any_element()
    }

    fn filters(&self, board: &Board, cx: &mut Context<Self>) -> Option<AnyElement> {
        let s = Theme::scaled;
        let fields = self.fields.as_ref().filter(|f| !f.inputs.is_empty())?;
        let mut row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_end()
            .gap(px(s(8.0)));
        for (def, (name, input)) in board.parameters.iter().zip(&fields.inputs) {
            let wrong = self.values.error(name).map(|why| message(why.message()));
            row = row.child(
                div()
                    .w(px(s(190.0)))
                    .flex()
                    .flex_col()
                    .gap(px(s(3.0)))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(dim(label(def).to_string()))
                            .when(self.arranging, |d| d.child(self.type_button(def, cx))),
                    )
                    .child(Input::new(input).small())
                    .children(wrong.map(|why| small_note(why, Theme::error()))),
            );
        }
        Some(
            row.child(
                Button::new("filters-apply")
                    .small()
                    .label(text("workbench.boards.apply_filters"))
                    .on_click(cx.listener(|this, _, _, cx| this.apply_filters(cx))),
            )
            .when(self.arranging, |d| {
                d.child(
                    Button::new("filters-default")
                        .small()
                        .ghost()
                        .label(text("workbench.boards.keep_as_defaults"))
                        .on_click(cx.listener(|this, _, _, cx| this.keep_as_defaults(cx))),
                )
            })
            .into_any_element(),
        )
    }

    fn type_button(&self, def: &ParameterDef, cx: &mut Context<Self>) -> Button {
        let name = def.name.clone();
        Button::new(gpui::SharedString::from(format!("filter-type-{name}")))
            .xsmall()
            .ghost()
            .label(type_label(&def.ty))
            .tooltip(text("workbench.boards.filter_type_tooltip"))
            .disabled(type_after(&def.ty).is_none())
            .on_click(cx.listener(move |this, _, _, cx| this.next_type(&name, cx)))
    }

    fn tile_card(
        &mut self,
        tile: &Tile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let s = Theme::scaled;
        let id = tile.id;
        let standing = self.standing(tile);
        let state = self.states.get(&id);
        let data = state.and_then(|s| s.data.clone());
        let failure = state.and_then(|s| s.failure.clone());
        let body = match &data {
            Some(data) => {
                let picture = self.pictures.entry(id).or_default();
                picture.body(tile, data, window, cx)
            }
            None if standing.loading => kit::loading(),
            // The notes below say whether it failed or was never read.
            None => div().h(px(s(24.0))).into_any_element(),
        };
        let tint = if standing.failed {
            Theme::error()
        } else if standing.stale.is_some() || standing.truncated_at.is_some() {
            Theme::warning()
        } else {
            Theme::text_dim()
        };
        let mut notes: Vec<AnyElement> = notes(standing, data.as_deref())
            .into_iter()
            .map(|note| {
                // Only the age is a plain fact; the rest is a warning.
                let plain = note.key() == Some("workbench.boards.note_read_at");
                let tint = if plain { Theme::text_dim() } else { tint };
                small_note(message(note), tint)
            })
            .collect();
        if let Some((why, _)) = failure {
            notes.push(small_note(message(why.message()), Theme::text_dim()));
        }
        // A share of the row, less the gap; the smallest width wraps early.
        let share = f32::from(span(tile)) / 12.0 - 0.02;
        div()
            .flex_basis(relative(share))
            .flex_grow_1()
            .min_w(px(s(260.0)))
            .p(px(s(10.0)))
            .rounded(px(s(6.0)))
            .border_1()
            .border_color(if standing.failed {
                Theme::error()
            } else {
                Theme::border()
            })
            .flex()
            .flex_col()
            .gap(px(s(6.0)))
            .child(self.tile_head(tile, standing.loading && data.is_some(), cx))
            .child(body)
            .children(notes)
            .into_any_element()
    }

    fn tile_head(&self, tile: &Tile, loading: bool, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let id = tile.id;
        let button = |what: &str, label: String| {
            Button::new(gpui::SharedString::from(format!("{what}-{id}")))
                .xsmall()
                .ghost()
                .label(label)
        };
        let mut row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(s(4.0)))
            .child(
                div()
                    .flex_1()
                    .min_w(px(s(100.0)))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(tile.title.clone()),
            )
            .when(loading, |d| d.child(kit::loading()))
            .child(
                button("tile-read", text("workbench.boards.refresh"))
                    .on_click(cx.listener(move |this, _, _, cx| this.read(&[id], false, cx))),
            )
            .child(
                button("tile-open", text("workbench.boards.open_query"))
                    .on_click(cx.listener(move |this, _, _, cx| this.open_tile(id, cx))),
            );
        if self.arranging {
            row = row
                .child(
                    button("tile-edit", text("workbench.boards.edit_tile"))
                        .on_click(cx.listener(move |this, _, _, cx| this.edit_tile(id, cx))),
                )
                .child(
                    button("tile-earlier", text("workbench.boards.move_earlier")).on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.change(cx, |board| board.move_tile(id, -1));
                        }),
                    ),
                )
                .child(
                    button("tile-later", text("workbench.boards.move_later")).on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.change(cx, |board| board.move_tile(id, 1));
                        }),
                    ),
                )
                .child(
                    button("tile-wide", text("workbench.boards.full_width"))
                        .selected(tile.wide)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.change(cx, |board| {
                                let tile = board.tiles.iter_mut().find(|t| t.id == id);
                                let tile = tile.ok_or(BoardError::NoTile)?;
                                tile.wide = !tile.wide;
                                Ok(())
                            });
                        })),
                )
                .child(
                    button("tile-remove", text("workbench.boards.remove_tile")).on_click(
                        cx.listener(move |this, _, _, cx| {
                            let engine = this
                                .board()
                                .and_then(|b| profile_of(&b))
                                .map(|p| p.database_type);
                            this.change(cx, |board| {
                                board.tiles.retain(|t| t.id != id);
                                if let Some(engine) = engine {
                                    board.forget_unused_parameters(engine);
                                }
                                Ok(())
                            });
                        }),
                    ),
                );
        }
        row.into_any_element()
    }
}

fn small_note(words: String, tint: Hsla) -> AnyElement {
    div()
        .text_size(px(Theme::font_size_ratio(0.82)))
        .text_color(tint)
        .child(words)
        .into_any_element()
}

/// The types a filter can be switched through; others came from elsewhere
/// and stay.
fn type_after(ty: &ParamType) -> Option<ParamType> {
    Some(match ty {
        ParamType::String => ParamType::Integer,
        ParamType::Integer => ParamType::Decimal,
        ParamType::Decimal => ParamType::Boolean,
        ParamType::Boolean => ParamType::Date,
        ParamType::Date => ParamType::String,
        _ => return None,
    })
}

fn type_label(ty: &ParamType) -> String {
    text(match ty {
        ParamType::String | ParamType::Search => "workbench.boards.type_text",
        ParamType::Integer => "workbench.boards.type_integer",
        ParamType::Decimal | ParamType::Slider { .. } => "workbench.boards.type_decimal",
        ParamType::Boolean => "workbench.boards.type_boolean",
        ParamType::Date | ParamType::Datetime { .. } => "workbench.boards.type_date",
        ParamType::DateRange => "workbench.boards.type_date_range",
        _ => "workbench.boards.type_other",
    })
}

fn type_hint(ty: &ParamType) -> &'static str {
    match ty {
        ParamType::Integer | ParamType::Decimal | ParamType::Slider { .. } => {
            "workbench.boards.hint_number"
        }
        ParamType::Boolean => "workbench.boards.hint_boolean",
        ParamType::Date | ParamType::Datetime { .. } => "workbench.boards.hint_date",
        ParamType::DateRange => "workbench.boards.hint_date_range",
        _ => "workbench.boards.hint_text",
    }
}

impl Render for Boards {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let s = Theme::scaled;
        self.on_screen = true;
        let mut page = kit::page(
            "boards-page",
            text("workbench.boards.tab_title"),
            text("workbench.boards.summary"),
        )
        .children(
            self.problem
                .clone()
                .map(|why| small_note(why, Theme::error())),
        );
        if let Some(notice) = &self.notice {
            page = page.child(match notice {
                Ok(words) => small_note(words.clone(), Theme::success()),
                Err(why) => small_note(why.clone(), Theme::error()),
            });
        }
        page = match self.board() {
            None => page
                .children(self.panel(None, cx))
                .child(dim(text("workbench.boards.no_boards"))),
            Some(board) => {
                self.ensure_fields(&board, window, cx);
                let profile = profile_of(&board);
                if let Some(profile) = &profile {
                    self.sync_masks(&board, profile);
                }
                let billed = profile
                    .as_ref()
                    .is_some_and(|p| !reads_on_open(p.database_type));
                let page = page
                    .child(
                        div()
                            .text_size(px(Theme::font_size_ratio(1.1)))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(board.name.clone()),
                    )
                    .child(self.toolbar(&board, cx))
                    .children(self.panel(Some(board.as_ref()), cx))
                    .when(profile.is_none(), |d| {
                        d.child(small_note(
                            format(
                                "workbench.boards.connection_gone",
                                &[("connection", board.connection_name.clone())],
                            ),
                            Theme::error(),
                        ))
                    })
                    .when(billed, |d| {
                        d.child(dim(text("workbench.boards.warehouse_note")))
                    })
                    .children(self.filters(&board, cx));
                if board.tiles.is_empty() {
                    page.child(dim(text("workbench.boards.no_tiles")))
                } else {
                    let tiles: Vec<AnyElement> = board
                        .tiles
                        .iter()
                        .map(|tile| self.tile_card(tile, window, cx))
                        .collect();
                    page.child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .items_start()
                            .gap(px(s(10.0)))
                            .children(tiles),
                    )
                }
            }
        };
        div()
            .relative()
            .size_full()
            .flex()
            .flex_row()
            .child(self.board_list(cx))
            .child(div().flex_1().min_w_0().h_full().child(page))
            .children(self.dialog.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_filter_type_goes_round_and_leaves_unknown_ones_alone() {
        let mut ty = ParamType::String;
        for _ in 0..5 {
            ty = type_after(&ty).unwrap();
        }
        assert_eq!(ty, ParamType::String);
        // `$range.start` only makes sense as a range.
        assert_eq!(type_after(&ParamType::DateRange), None);
        assert_eq!(type_after(&ParamType::SecretRef), None);
    }

    #[test]
    fn a_mask_saved_later_hides_what_a_tile_shows() {
        use sqlly_core::CellValue;
        use sqlly_services::notebook::cells::chart::table_block;
        use sqlly_services::notebook::output::Completeness;
        let column = |name: &str| sqlly_core::ResultColumn {
            name: name.into(),
            data_type: "text".into(),
            nullable: true,
        };
        let row = vec![CellValue::String("SECRETNAME".into()), CellValue::I64(1)];
        let columns = [column("label"), column("n")];
        let data = TileData {
            table: table_block(&columns, vec![row], Completeness::Complete, 1),
            read_at: Utc::now(),
            key: "k".into(),
            hidden: Vec::new(),
            private: vec!["label".into()],
        };
        let mut profile =
            ConnectionStore::create_sql_login("X", "127.0.0.1", 1, None, "u", "", true, false);
        let sql = "SELECT label, n FROM t";
        assert!(masked_again(&data, sql, &profile).is_none(), "no mask yet");

        let check = |again: Option<TileData>| {
            let again = again.expect("hidden");
            assert_eq!(again.table.rows[0][0], CellValue::String("[masked]".into()));
            assert_eq!(again.table.rows[0][1], CellValue::I64(1));
            assert_eq!(again.hidden, ["label"]);
            assert!(again.private.is_empty());
            again
        };
        // A rule of the connection.
        profile.masking.include.push(sqlly_core::MaskRule {
            pattern: "label".into(),
            scope: sqlly_core::RuleScope::ColumnName,
        });
        let hidden = check(masked_again(&data, sql, &profile));
        assert!(masked_again(&hidden, sql, &profile).is_none(), "only once");
        // A Mask format of the Settings.
        profile.masking.include.clear();
        crate::tool_dialog::mask_by_format_for_test("label");
        check(masked_again(&data, sql, &profile));
    }
}
