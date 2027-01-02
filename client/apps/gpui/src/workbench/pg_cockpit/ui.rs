//! Controls the sections of the cockpit share.

use gpui::prelude::*;
use gpui::{AnyElement, App, Context, Div, Entity, Hsla, Window, div, px};
use gpui_component::IndexPath;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputState};
use gpui_component::select::{SearchableVec, Select, SelectEvent, SelectState};
use sqlly_core::{CellValue, ConnectionProfile, ResultColumn};
use sqlly_datatable::SqllyDataTable;
use sqlly_services::masking::{MASKED, MaskingRules, table_column_is_masked};
use sqlly_services::pg_cockpit::vectors::{RowKey, TableSize, VectorTarget};
use sqlly_services::tool_read::ToolTable;

use super::super::kit;
use crate::localization;
use crate::preferences::masking_rules_revision;
use crate::theme::Theme;

/// A searchable choice between names the server gave.
pub(super) struct Choice {
    items: Vec<String>,
    state: Entity<SelectState<SearchableVec<String>>>,
}

impl Choice {
    pub fn new(
        items: Vec<String>,
        selected: Option<usize>,
        window: &mut Window,
        cx: &mut App,
    ) -> Self {
        let list = SearchableVec::new(items.clone());
        let state = cx.new(|cx| {
            SelectState::new(list, selected.map(IndexPath::new), window, cx).searchable(true)
        });
        Self { items, state }
    }

    /// Call `done` on the view after every pick.
    pub fn on_pick<V: 'static>(
        self,
        window: &mut Window,
        cx: &mut Context<V>,
        done: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
    ) -> Self {
        cx.subscribe_in(
            &self.state,
            window,
            move |view: &mut V, _, _: &SelectEvent<SearchableVec<String>>, window, cx| {
                done(view, window, cx);
                cx.notify();
            },
        )
        .detach();
        self
    }

    /// By name: a search moves the rows of the list.
    pub fn index(&self, cx: &App) -> Option<usize> {
        let name = self.state.read(cx).selected_value()?;
        self.items.iter().position(|item| item == name)
    }

    pub fn name(&self, cx: &App) -> Option<String> {
        self.state.read(cx).selected_value().cloned()
    }

    pub fn view(&self) -> Div {
        crate::form_controls::field(Select::new(&self.state).w_full())
    }

    /// With a way back to no choice.
    pub fn optional_view(&self, placeholder: String) -> Div {
        crate::form_controls::field(
            Select::new(&self.state)
                .w_full()
                .cleanable(true)
                .placeholder(placeholder),
        )
    }
}

pub(super) fn text_input(value: &str, window: &mut Window, cx: &mut App) -> Entity<InputState> {
    let value = value.to_string();
    cx.new(|cx| InputState::new(window, cx).default_value(value))
}

pub(super) fn input_text(input: &Entity<InputState>, cx: &App) -> String {
    input.read(cx).value().to_string()
}

/// A small label over its control.
pub(super) fn labeled(label: impl Into<String>, control: impl IntoElement) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(Theme::scaled(3.0)))
        .child(
            div()
                .text_size(px(Theme::font_size_ratio(0.85)))
                .text_color(Theme::text_dim())
                .child(label.into()),
        )
        .child(control)
}

pub(super) fn labeled_input(label: impl Into<String>, input: &Entity<InputState>) -> Div {
    labeled(label, crate::form_controls::field(Input::new(input)))
}

pub(super) fn row() -> Div {
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_end()
        .gap(px(Theme::scaled(8.0)))
}

pub(super) fn column() -> Div {
    div().flex().flex_col().gap(px(Theme::scaled(10.0)))
}

pub(super) fn heading(text: String) -> Div {
    div().font_weight(gpui::FontWeight::SEMIBOLD).child(text)
}

pub(super) fn note(text: String) -> Div {
    div().text_color(Theme::text_dim()).child(text)
}

pub(super) fn tinted(text: String, tint: Hsla) -> Div {
    div().text_color(tint).child(text)
}

pub(super) fn warning(text: String) -> Div {
    tinted(text, Theme::warning())
}

pub(super) fn problem(text: String) -> Div {
    tinted(text, Theme::error())
}

pub(super) fn code(text: String) -> Div {
    div()
        .font_family(Theme::editor_font_family())
        .text_size(px(Theme::font_size_ratio(0.9)))
        .child(text)
}

pub(super) type Grid = Option<Entity<SqllyDataTable>>;

/// A grid that repaints its view when the selection moves.
pub(super) fn grid<V: 'static>(table: &ToolTable, cx: &mut Context<V>) -> Grid {
    let grid = kit::grid(table, cx)?;
    let state = grid.read(cx).state.clone();
    cx.observe(&state, |_, _, cx| cx.notify()).detach();
    Some(grid)
}

pub(super) fn grid_view(grid: &Grid, height: f32) -> Option<Div> {
    let grid = grid.clone()?;
    Some(div().w_full().h(px(Theme::scaled(height))).child(grid))
}

pub(super) fn selected(grid: &Grid, cx: &App) -> Option<usize> {
    crate::tool_dialog::selected_source_row(grid.as_ref()?, cx)
}

pub(super) fn table(columns: Vec<String>, rows: Vec<Vec<CellValue>>) -> ToolTable {
    ToolTable {
        columns: columns
            .into_iter()
            .map(|name| ResultColumn {
                name,
                data_type: "text".to_string(),
                nullable: true,
            })
            .collect(),
        rows,
        truncated: false,
    }
}

pub(super) fn string(value: impl Into<String>) -> CellValue {
    CellValue::String(value.into())
}

pub(super) fn optional(value: Option<impl Into<String>>) -> CellValue {
    value.map_or(CellValue::Null, string)
}

pub(super) fn whole(value: Option<u64>) -> CellValue {
    value
        .and_then(|n| i64::try_from(n).ok())
        .map_or(CellValue::Null, CellValue::I64)
}

pub(super) fn cancel_label() -> String {
    localization::text("workbench.pg_cockpit.shared.cancel")
}

pub(super) fn create_script_label() -> String {
    localization::text("workbench.pg_cockpit.shared.create_script")
}

pub(super) fn edit_label() -> String {
    localization::text("workbench.pg_cockpit.shared.edit")
}

pub(super) fn install_label() -> String {
    localization::text("workbench.pg_cockpit.shared.install")
}

pub(super) fn name_label() -> String {
    localization::text("workbench.pg_cockpit.shared.name")
}

pub(super) fn reload_label() -> String {
    localization::text("workbench.pg_cockpit.shared.reload")
}

pub(super) fn truncated_warning() -> String {
    localization::text("workbench.pg_cockpit.shared.truncated")
}

pub(super) fn no_label() -> String {
    localization::text("workbench.pg_cockpit.search.no_label")
}

pub(super) fn yes_no(value: bool) -> String {
    localization::text(if value {
        "workbench.pg_cockpit.shared.yes"
    } else {
        "workbench.pg_cockpit.shared.no"
    })
}

/// What a full read costs, and the two answers to it.
pub(super) fn scan_question<V: 'static>(
    size: TableSize,
    passes: u64,
    cx: &mut Context<V>,
    go: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
    stop: impl Fn(&mut V, &mut Context<V>) + 'static,
) -> AnyElement {
    let unknown = || localization::text("workbench.pg_cockpit.shared.unknown");
    let text = localization::format(
        "workbench.pg_cockpit.shared.scan_question",
        &[
            ("rows", size.rows.map_or_else(unknown, localization::count)),
            (
                "size",
                size.bytes
                    .map_or_else(unknown, crate::number_format::short_bytes),
            ),
            ("passes", localization::count(passes)),
        ],
    );
    question(
        text,
        localization::text("workbench.pg_cockpit.shared.read_table"),
        cx,
        go,
        stop,
    )
}

pub(super) fn question<V: 'static>(
    text: String,
    yes: String,
    cx: &mut Context<V>,
    go: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
    stop: impl Fn(&mut V, &mut Context<V>) + 'static,
) -> AnyElement {
    column()
        .p(px(Theme::scaled(10.0)))
        .rounded(px(Theme::scaled(6.0)))
        .border_1()
        .border_color(Theme::warning())
        .child(text)
        .child(
            row()
                .child(
                    Button::new("pg-cockpit-question-yes")
                        .primary()
                        .label(yes)
                        .on_click(cx.listener(move |view, _, window, cx| {
                            go(view, window, cx);
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("pg-cockpit-question-no")
                        .label(cancel_label())
                        .on_click(cx.listener(move |view, _, _, cx| {
                            stop(view, cx);
                            cx.notify();
                        })),
                ),
        )
        .into_any_element()
}

/// Which columns of one table the masking rules hide.
#[derive(Clone)]
pub(super) struct Hidden {
    rules: MaskingRules,
    /// Of the rules when they were loaded.
    revision: usize,
    profile: ConnectionProfile,
}

impl Hidden {
    pub fn load(profile: &ConnectionProfile) -> Self {
        Self {
            revision: masking_rules_revision(),
            rules: <MaskingRules as crate::preferences::MaskingRulesFile>::load(),
            profile: profile.clone(),
        }
    }

    /// Go by the masks of `profile` and the rules as they are now. Cheap when
    /// nothing was saved. Says whether anything changed.
    pub fn refresh(&mut self, profile: &ConnectionProfile) -> bool {
        if self.revision == masking_rules_revision() && self.profile.masking == profile.masking {
            return false;
        }
        let now = Self::load(profile);
        let changed = now.rules != self.rules || now.profile.masking != self.profile.masking;
        *self = now;
        changed
    }

    pub fn hides(&self, target: &VectorTarget, column: &str) -> bool {
        table_column_is_masked(
            &self.rules,
            &self.profile.masking,
            Some(&target.schema),
            &target.table,
            column,
        )
    }

    pub fn hides_key(&self, target: &VectorTarget) -> bool {
        match &target.key {
            RowKey::Primary(columns) => columns.iter().any(|column| self.hides(target, column)),
            RowKey::Location => false,
        }
    }

    /// A row key as it may be shown.
    pub fn key_cells(&self, target: &VectorTarget, key: &[String]) -> Vec<String> {
        match &target.key {
            RowKey::Primary(columns) => columns
                .iter()
                .zip(key)
                .map(|(column, value)| {
                    if self.hides(target, column) {
                        MASKED.to_string()
                    } else {
                        value.clone()
                    }
                })
                .collect(),
            RowKey::Location => key.to_vec(),
        }
    }
}

pub(super) fn key_names(key: &RowKey) -> Vec<String> {
    key.names()
}

/// Said when a sample by page is empty, which proves nothing about the table.
pub(super) fn empty_sample() -> String {
    localization::text("workbench.pg_cockpit.shared.empty_sample")
}

#[cfg(test)]
mod tests {
    use super::super::test_support;
    use super::*;

    #[test]
    fn a_mask_added_to_the_connection_counts_at_once() {
        let mut profile = test_support::postgres();
        let column = test_support::column();
        let mut hidden = Hidden::load(&profile);
        assert!(!hidden.refresh(&profile), "nothing changed");
        assert!(!hidden.hides_key(&column.target));
        profile.masking.include = vec![test_support::mask("shelf")];
        assert!(hidden.refresh(&profile));
        assert!(hidden.hides_key(&column.target));
        assert!(!hidden.refresh(&profile));
    }
}
