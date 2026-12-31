//! Small pieces the governance sections share.

use std::rc::Rc;

use gpui::prelude::*;
use gpui::{AnyElement, App, Context, Div, ElementId, Entity, Window, div, px};
use gpui_component::button::Button;
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_component::{Icon, IconName, Sizable as _};
use sqlly_core::{CellValue, ResultColumn};
use sqlly_kusto::RawTable;

use super::super::kit::{self, Load};
use super::read::Table;
use crate::localization;
use crate::theme::Theme;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Info,
    Good,
    Warn,
    Bad,
}

/// One statement with an icon, so its weight does not rest on colour alone.
pub fn line(tone: Tone, text: String) -> Div {
    let (icon, color) = match tone {
        Tone::Info => (IconName::Info, Theme::text_dim()),
        Tone::Good => (IconName::CircleCheck, Theme::success()),
        Tone::Warn => (IconName::TriangleAlert, Theme::warning()),
        Tone::Bad => (IconName::CircleX, Theme::error()),
    };
    div()
        .flex()
        .flex_row()
        .items_start()
        .gap(px(Theme::scaled(6.0)))
        .child(
            // Level with the first line of text, not with its top edge.
            Icon::new(icon)
                .mt(px(Theme::scaled(3.0)))
                .flex_none()
                .size(px(Theme::inline_icon_size()))
                .text_color(color),
        )
        .child(div().flex_1().min_w_0().child(text))
}

pub fn dim(text: String) -> Div {
    div().text_color(Theme::text_dim()).child(text)
}

pub fn heading(text: String) -> Div {
    div().font_weight(gpui::FontWeight::SEMIBOLD).child(text)
}

pub fn mono(text: String) -> Div {
    div()
        .font_family(Theme::editor_font_family())
        .text_size(px(Theme::font_size_ratio(0.9)))
        .child(text)
}

pub fn row() -> Div {
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(Theme::scaled(8.0)))
}

pub fn column() -> Div {
    div().flex().flex_col().gap(px(Theme::scaled(6.0)))
}

/// A bordered block.
pub fn panel() -> Div {
    column()
        .p(px(Theme::scaled(10.0)))
        .rounded(px(Theme::scaled(6.0)))
        .border_1()
        .border_color(Theme::border())
}

/// A control under its label.
pub fn labelled(label: String, control: impl IntoElement) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(Theme::scaled(3.0)))
        .child(dim(label))
        .child(control)
}

pub fn button(id: impl Into<ElementId>, label: String) -> Button {
    Button::new(id).small().outline().label(label)
}

/// A button that opens a list to pick from: label, whether it is the
/// current one, and the value.
pub fn picker<V: 'static, T: Clone + 'static>(
    id: impl Into<ElementId>,
    label: String,
    items: Vec<(String, bool, T)>,
    cx: &Context<V>,
    pick: impl Fn(&mut V, T, &mut Window, &mut Context<V>) + 'static,
) -> AnyElement {
    let entity = cx.entity();
    let pick = Rc::new(pick);
    button(id, label)
        .dropdown_caret(true)
        .dropdown_menu(move |mut menu, _, _| {
            for (label, checked, value) in &items {
                let (entity, pick, value) = (entity.clone(), pick.clone(), value.clone());
                menu = menu.item(
                    PopupMenuItem::new(label.clone())
                        .checked(*checked)
                        .on_click(move |_, window, app| {
                            entity.update(app, |this, cx| {
                                pick(this, value.clone(), window, cx);
                                cx.notify();
                            });
                        }),
                );
            }
            menu.max_h(px(Theme::scaled(320.0))).scrollable(true)
        })
        .into_any_element()
}

pub fn toggle<V: 'static>(
    id: impl Into<ElementId>,
    label: String,
    checked: bool,
    cx: &Context<V>,
    set: impl Fn(&mut V, bool, &mut Context<V>) + 'static,
) -> Checkbox {
    let entity = cx.entity();
    Checkbox::new(id)
        .checked(checked)
        .label(label)
        .on_click(move |on: &bool, _, app| {
            let on = *on;
            entity.update(app, |this, cx| {
                set(this, on, cx);
                cx.notify();
            });
        })
}

/// A one-line input that redraws the view as it changes.
pub fn text_input<V: 'static>(
    value: &str,
    window: &mut Window,
    cx: &mut Context<V>,
) -> Entity<InputState> {
    let value = value.to_string();
    let state = cx.new(|cx| InputState::new(window, cx).default_value(value));
    cx.subscribe(&state, |_, _, event: &InputEvent, cx| {
        if matches!(event, InputEvent::Change) {
            cx.notify();
        }
    })
    .detach();
    state
}

/// A multi-line input that redraws the view as it changes.
pub fn text_area<V: 'static>(
    value: &str,
    window: &mut Window,
    cx: &mut Context<V>,
) -> Entity<TextareaState> {
    let value = value.to_string();
    let state = cx.new(|cx| {
        TextareaState::new(window, cx)
            .auto_grow(3, 16)
            .default_value(value)
    });
    cx.subscribe(&state, |_, _, event: &InputEvent, cx| {
        if matches!(event, InputEvent::Change) {
            cx.notify();
        }
    })
    .detach();
    state
}

pub fn input_box(state: &Entity<InputState>, width: f32) -> Div {
    div()
        .w(px(Theme::scaled(width)))
        .child(Input::new(state).small())
}

pub fn area_box(state: &Entity<TextareaState>) -> Div {
    div()
        .w_full()
        .font_family(Theme::editor_font_family())
        .child(Textarea::new(state))
}

pub fn input_text(state: &Entity<InputState>, cx: &App) -> String {
    state.read(cx).value().trim().to_string()
}

pub fn area_text(state: &Entity<TextareaState>, cx: &App) -> String {
    state.read(cx).value().to_string()
}

/// A table SQLLY put together, for [`kit::grid`].
pub fn text_table(columns: Vec<String>, rows: Vec<Vec<String>>) -> RawTable {
    RawTable {
        columns: columns
            .into_iter()
            .map(|name| ResultColumn {
                name,
                data_type: "string".to_string(),
                nullable: true,
            })
            .collect(),
        rows: rows
            .into_iter()
            .map(|row| row.into_iter().map(CellValue::String).collect())
            .collect(),
        truncated: false,
    }
}

/// A read's grid, or why there is none.
pub fn table(table: &Table, height: f32) -> AnyElement {
    match (&table.load, &table.grid) {
        (Load::Error(error), _) => kit::error_block(error),
        (Load::Ready(rows), _) if rows.rows.is_empty() => {
            dim(localization::text("kusto_studio.shared.no_rows")).into_any_element()
        }
        (Load::Ready(rows), Some(grid)) => column()
            .when(rows.truncated, |d| {
                d.child(line(
                    Tone::Warn,
                    localization::text("kusto_studio.policies.partial_answer_note"),
                ))
            })
            .child(div().h(px(Theme::scaled(height))).child(grid.clone()))
            .into_any_element(),
        _ => kit::loading(),
    }
}
