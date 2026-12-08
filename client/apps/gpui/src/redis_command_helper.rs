//! The Command Helper: every command the connected server knows, searchable,
//! with the syntax to type and an Insert button that puts the command and
//! its required arguments in the open editor.
//!
//! The list comes from the connection's own command vocabulary, so it
//! shows the module commands that server has (JSON, Search, time series) and
//! only those. It reads nothing from the server while open; the search and
//! ranking are pure logic in `sqlly_intel::redis_complete::helper`.
//!
//! The keyboard works while the caret is in the search box: the list's keys
//! are taken as actions in the capture phase, before the search box's own
//! bindings (which would otherwise swallow Up, Down, Page Up/Down, Home and
//! End) see them.

use std::sync::Arc;

use gpui::{
    Entity, EventEmitter, FocusHandle, IntoElement, KeyDownEvent, MouseButton, ParentElement,
    Render, ScrollHandle, Styled, Subscription, Window, div, prelude::*, px,
};
use gpui_component::input::{
    Enter, Input, InputEvent, InputState, MoveDown, MoveEnd, MoveHome, MovePageDown, MovePageUp,
    MoveUp,
};
use gpui_component::{Disableable as _, button::Button};
use sqlly_intel::redis_complete::{
    AclRules, CommandBadge, CommandEntry, CommandVocabulary, MAX_HELP_ROWS, ValueCatalog,
    command_entries, insertion_text, is_denied, rank_entries,
};

use crate::dialog::{Dialog, DialogFrame};
use crate::theme::Theme;
use crate::tool_dialog::{ToolDialogContext, ToolDialogEvent};

/// Height of one list row, which lets the scroll handle land on a row.
const ROW_HEIGHT: f32 = 30.0;

/// Rows Page Up / Page Down move before the list has been laid out.
const FALLBACK_PAGE_ROWS: usize = 10;

pub struct RedisCommandHelperPane {
    connection_name: String,
    vocabulary: Arc<CommandVocabulary>,
    /// The connection's catalog, read at render time so ACL rules that
    /// arrive after the pane opened restyle the refused commands.
    values: Arc<ValueCatalog>,
    entries: Vec<CommandEntry>,
    /// Indexes into `entries`, best match first.
    matches: Vec<usize>,
    selected: usize,
    search: Entity<InputState>,
    scroll: ScrollHandle,
    focus_handle: FocusHandle,
    frame: DialogFrame,
    /// The search box takes the caret on first paint: focusing it in `new`
    /// loses to the editor focus the command palette restores as it closes.
    focus_requested: bool,
    _subscription: Subscription,
}

impl EventEmitter<ToolDialogEvent> for RedisCommandHelperPane {}

impl RedisCommandHelperPane {
    pub fn new(
        context: ToolDialogContext,
        vocabulary: Arc<CommandVocabulary>,
        values: Arc<ValueCatalog>,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) -> Self {
        let search = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "explorer.redis_command_helper.search_placeholder",
            ))
        });
        let subscription = cx.subscribe_in(
            &search,
            window,
            |this: &mut Self, state, event: &InputEvent, _window, cx| {
                if let InputEvent::Change = event {
                    this.rerank(&state.read(cx).value(), cx);
                }
            },
        );
        let entries = command_entries(&vocabulary);
        let matches = (0..entries.len()).collect();
        let this = Self {
            connection_name: context.profile.name.clone(),
            vocabulary,
            values,
            entries,
            matches,
            selected: 0,
            search: search.clone(),
            scroll: ScrollHandle::new(),
            focus_handle: cx.focus_handle(),
            frame: DialogFrame::new(Theme::scaled(920.0), Theme::scaled(600.0)),
            focus_requested: false,
            _subscription: subscription,
        };
        search.update(cx, |state, cx| state.focus(window, cx));
        this
    }

    fn rerank(&mut self, query: &str, cx: &mut gpui::Context<Self>) {
        self.matches = rank_entries(&self.entries, query);
        self.selected = 0;
        cx.notify();
    }

    fn selected_entry(&self) -> Option<&CommandEntry> {
        self.matches
            .get(self.selected)
            .map(|index| &self.entries[*index])
    }

    /// Whether the connection's ACL user (`acl`, as last loaded) may run
    /// `entry`.
    fn denied(&self, entry: &CommandEntry, acl: Option<&AclRules>) -> bool {
        self.vocabulary
            .get(&entry.name)
            .is_some_and(|spec| is_denied(spec, acl))
    }

    fn insert_selected(&mut self, cx: &mut gpui::Context<Self>) {
        if let Some(entry) = self.selected_entry() {
            let text = self
                .vocabulary
                .get(&entry.name)
                .map(insertion_text)
                .unwrap_or_else(|| entry.name.clone());
            cx.emit(ToolDialogEvent::InsertInEditor { text });
        }
    }

    /// Rows the list shows (the rest wait for a narrower search).
    fn shown(&self) -> usize {
        self.matches.len().min(MAX_HELP_ROWS)
    }

    /// Select row `row`, clamped to the shown rows, and scroll it into view.
    fn select_row(&mut self, row: usize, cx: &mut gpui::Context<Self>) {
        let row = row.min(self.shown().saturating_sub(1));
        if row != self.selected {
            self.selected = row;
            self.scroll.scroll_to_item(row);
            cx.notify();
        }
    }

    /// Move the selection by `delta` rows (negative is up).
    fn move_by(&mut self, delta: isize, cx: &mut gpui::Context<Self>) {
        let row = self.selected.saturating_add_signed(delta);
        self.select_row(row, cx);
    }

    /// How many rows fit in the list as last laid out.
    fn page_rows(&self) -> usize {
        let height = f32::from(self.scroll.bounds().size.height);
        let rows = (height / Theme::scaled(ROW_HEIGHT)).floor() as usize;
        if rows == 0 {
            FALLBACK_PAGE_ROWS
        } else {
            rows.saturating_sub(1).max(1)
        }
    }

    fn page_up(&mut self, cx: &mut gpui::Context<Self>) {
        self.move_by(-(self.page_rows() as isize), cx);
    }

    fn page_down(&mut self, cx: &mut gpui::Context<Self>) {
        self.move_by(self.page_rows() as isize, cx);
    }

    /// Keys while the pane itself (not the search box) has focus.
    fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) {
        match event.keystroke.key.as_str() {
            "up" => self.move_by(-1, cx),
            "down" => self.move_by(1, cx),
            "pageup" => self.page_up(cx),
            "pagedown" => self.page_down(cx),
            "home" => self.select_row(0, cx),
            "end" => self.select_row(usize::MAX, cx),
            "enter" => self.insert_selected(cx),
            _ => {}
        }
    }
}

impl Render for RedisCommandHelperPane {
    fn render(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
        if !self.focus_requested {
            self.focus_requested = true;
            self.search.update(cx, |state, cx| state.focus(window, cx));
        }
        let s = Theme::scaled;
        let focus_handle = self.focus_handle.clone();
        let shown = self.shown();
        let hidden = self.matches.len() - shown;
        let acl = self.values.acl_rules();
        let list = if self.matches.is_empty() {
            div()
                .id("redis-command-list")
                .flex_1()
                .min_h(px(0.0))
                .p(px(s(12.0)))
                .text_size(px(Theme::font_size_ratio(0.9)))
                .text_color(Theme::text_dim())
                .child(crate::localization::text(
                    "explorer.redis_command_helper.no_matches",
                ))
        } else {
            div()
                .id("redis-command-list")
                .flex_1()
                .min_h(px(0.0))
                .overflow_scroll()
                .track_scroll(&self.scroll)
                .py(px(s(4.0)))
                .children((0..shown).map(|row| {
                    let index = self.matches[row];
                    let entry = &self.entries[index];
                    let is_selected = row == self.selected;
                    let denied = self.denied(entry, acl.as_deref());
                    let text_color = if denied {
                        Theme::text_dim()
                    } else {
                        Theme::text()
                    };
                    div()
                        .id(("redis-command-row", row))
                        .h(px(s(ROW_HEIGHT)))
                        .px(px(s(10.0)))
                        .flex()
                        .flex_col()
                        .justify_center()
                        .when(is_selected, |el| el.bg(Theme::selection_fill()))
                        .hover(|style| style.bg(Theme::selection_hover_fill()))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, event: &gpui::MouseDownEvent, _window, cx| {
                                this.selected = row;
                                this.scroll.scroll_to_item(row);
                                if event.click_count >= 2 {
                                    this.insert_selected(cx);
                                } else {
                                    cx.notify();
                                }
                            }),
                        )
                        .child(
                            div()
                                .flex()
                                .items_baseline()
                                .gap(px(s(8.0)))
                                .child(
                                    div()
                                        .text_size(px(Theme::font_size_ratio(0.9)))
                                        .text_color(text_color)
                                        .child(entry.name.clone()),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .truncate()
                                        .text_size(px(Theme::font_size_ratio(0.8)))
                                        .text_color(Theme::text_dim())
                                        .child(entry.summary.clone()),
                                ),
                        )
                }))
                .children((hidden > 0).then(|| {
                    div()
                        .id("redis-command-more")
                        .px(px(s(10.0)))
                        .py(px(s(6.0)))
                        .text_size(px(Theme::font_size_ratio(0.8)))
                        .text_color(Theme::text_dim())
                        .child(crate::localization::format(
                            "explorer.redis_command_helper.more_matches",
                            &[("count", &hidden.to_string())],
                        ))
                }))
        };

        let preview = match self.selected_entry() {
            Some(entry) => {
                let spec = self.vocabulary.get(&entry.name);
                let syntax = spec.map(|spec| spec.syntax()).unwrap_or_default();
                let badges = entry
                    .badges
                    .iter()
                    .map(CommandBadge::label)
                    .collect::<Vec<_>>()
                    .join(" · ");
                let since = entry.since.as_ref().map(|version| {
                    crate::localization::format(
                        "explorer.redis_command_helper.since",
                        &[("version", version)],
                    )
                });
                let deprecated = entry.deprecated_since.as_ref().map(|version| {
                    // The wording names the replacement when the
                    // documentation gives one.
                    match spec.and_then(|spec| spec.replaced_by.as_deref()) {
                        Some(instead) => crate::localization::format(
                            "explorer.redis_command_helper.deprecated_use",
                            &[("version", version.as_str()), ("replacement", instead)],
                        ),
                        None => crate::localization::format(
                            "explorer.redis_command_helper.deprecated",
                            &[("version", version.as_str())],
                        ),
                    }
                });
                let denied = self.denied(entry, acl.as_deref()).then(|| {
                    crate::localization::text("explorer.redis_command_helper.not_allowed")
                });
                let group = entry.group.clone();
                let summary = entry.summary.clone();
                let name = entry.name.clone();
                div()
                    .id("redis-command-preview")
                    .flex_1()
                    .min_w(px(0.0))
                    .overflow_scroll()
                    .p(px(s(12.0)))
                    .border_1()
                    .border_color(Theme::border())
                    .rounded(px(s(6.0)))
                    .flex()
                    .flex_col()
                    .gap(px(s(8.0)))
                    .child(
                        div()
                            .flex()
                            .items_baseline()
                            .gap(px(s(8.0)))
                            .child(
                                div()
                                    .text_size(px(Theme::font_size_ratio(1.05)))
                                    .text_color(Theme::text())
                                    .child(name),
                            )
                            .children((!badges.is_empty()).then(|| {
                                div()
                                    .text_size(px(Theme::font_size_ratio(0.8)))
                                    .text_color(Theme::text_dim())
                                    .child(badges)
                            })),
                    )
                    .children(denied.map(|note| {
                        div()
                            .text_size(px(Theme::font_size_ratio(0.85)))
                            .text_color(Theme::warning())
                            .child(note)
                    }))
                    .child(
                        div()
                            .text_size(px(Theme::font_size_ratio(0.9)))
                            .text_color(Theme::accent())
                            .child(syntax),
                    )
                    .child(
                        div()
                            .text_size(px(Theme::font_size_ratio(0.9)))
                            .text_color(Theme::text_dim())
                            .child(summary),
                    )
                    .child(
                        div()
                            .text_size(px(Theme::font_size_ratio(0.8)))
                            .text_color(Theme::text_dim())
                            .child(group),
                    )
                    .children(since.map(|text| {
                        div()
                            .text_size(px(Theme::font_size_ratio(0.8)))
                            .text_color(Theme::text_dim())
                            .child(text)
                    }))
                    .children(deprecated.map(|text| {
                        div()
                            .text_size(px(Theme::font_size_ratio(0.8)))
                            .text_color(Theme::warning())
                            .child(text)
                    }))
            }
            None => div()
                .id("redis-command-helper-empty")
                .flex_1()
                .min_w(px(0.0)),
        };

        let hint = crate::localization::text("explorer.redis_command_helper.keyboard_hint");
        let search = Input::new(&self.search).cleanable(true);

        Dialog::new("redis-command-helper-pane", |this: &mut Self| {
            &mut this.frame
        })
        .title(crate::localization::format(
            "explorer.redis_command_helper.title",
            &[("connection", &self.connection_name)],
        ))
        .easy_close(true)
        .key_context("RedisCommandHelperPane")
        .track_focus(&focus_handle)
        .on_close(|_this, _window, cx| cx.emit(ToolDialogEvent::Close))
        .bare_body()
        .child(
            div()
                .flex_1()
                .min_h(px(0.0))
                .flex()
                .flex_col()
                .gap(px(s(10.0)))
                .p(px(s(14.0)))
                .on_key_down(cx.listener(Self::handle_key_down))
                // The search box binds these keys itself; taking them in
                // the capture phase (and stopping them there) lets the list
                // answer while typing.
                .capture_action(cx.listener(|this, _: &MoveUp, _, cx| {
                    cx.stop_propagation();
                    this.move_by(-1, cx);
                }))
                .capture_action(cx.listener(|this, _: &MoveDown, _, cx| {
                    cx.stop_propagation();
                    this.move_by(1, cx);
                }))
                .capture_action(cx.listener(|this, _: &MovePageUp, _, cx| {
                    cx.stop_propagation();
                    this.page_up(cx);
                }))
                .capture_action(cx.listener(|this, _: &MovePageDown, _, cx| {
                    cx.stop_propagation();
                    this.page_down(cx);
                }))
                .capture_action(cx.listener(|this, _: &MoveHome, _, cx| {
                    cx.stop_propagation();
                    this.select_row(0, cx);
                }))
                .capture_action(cx.listener(|this, _: &MoveEnd, _, cx| {
                    cx.stop_propagation();
                    this.select_row(usize::MAX, cx);
                }))
                .capture_action(cx.listener(|this, _: &Enter, _, cx| {
                    cx.stop_propagation();
                    this.insert_selected(cx);
                }))
                .child(search)
                .child(
                    div()
                        .flex_1()
                        .min_h(px(0.0))
                        .flex()
                        .gap(px(s(12.0)))
                        .items_start()
                        .child(
                            div()
                                .w(px(s(380.0)))
                                .h_full()
                                .flex_shrink_0()
                                .flex()
                                .flex_col()
                                .child(list),
                        )
                        .child(preview),
                )
                .child(
                    div()
                        .text_size(px(Theme::font_size_ratio(0.78)))
                        .text_color(Theme::text_dim())
                        .child(hint),
                ),
        )
        .leading_button(
            Button::new("redis-command-helper-insert")
                .label(crate::localization::text(
                    "explorer.redis_command_helper.insert_button",
                ))
                .disabled(self.selected_entry().is_none())
                .on_click(cx.listener(|this, _, _window, cx| this.insert_selected(cx))),
        )
        .build(self, window, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_helper_starts_with_every_command_in_name_order() {
        let vocabulary = Arc::new(sqlly_intel::redis_complete::bundled().clone());
        let entries = command_entries(&vocabulary);
        let matches = rank_entries(&entries, "");
        assert_eq!(matches.len(), entries.len());
        assert_eq!(entries[matches[0]].name, entries[0].name);
    }

    /// The caret stays in the search box: typing narrows the list, and the
    /// list keys still move the selection and insert.
    #[gpui::test]
    fn the_list_answers_its_keys_while_typing_in_the_search_box(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        let catalog = Arc::new(ValueCatalog::new());
        let mut pane = None;
        let (_root, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| {
                RedisCommandHelperPane::new(
                    crate::tool_dialog::unreachable_tool_context(sqlly_core::DatabaseType::Redis),
                    Arc::new(sqlly_intel::redis_complete::bundled().clone()),
                    catalog.clone(),
                    window,
                    cx,
                )
            });
            pane = Some(view.clone());
            gpui_component::Root::new(view, window, cx)
        });
        let pane = pane.expect("pane");
        let inserted = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
        cx.update(|_window, app| {
            let inserted = inserted.clone();
            app.subscribe(&pane, move |_, event: &ToolDialogEvent, _| {
                if let ToolDialogEvent::InsertInEditor { text } = event {
                    inserted.borrow_mut().push(text.clone());
                }
            })
            .detach();
        });
        cx.run_until_parked();
        let selected = |cx: &mut gpui::VisualTestContext| pane.read_with(cx, |p, _| p.selected);

        // Nothing typed: more commands match than the list shows.
        assert!(pane.read_with(cx, |p, _| p.matches.len() > MAX_HELP_ROWS));
        cx.simulate_keystrokes("down down");
        assert_eq!(selected(cx), 2);
        cx.simulate_keystrokes("up");
        assert_eq!(selected(cx), 1);
        cx.simulate_keystrokes("end");
        assert_eq!(
            selected(cx),
            MAX_HELP_ROWS - 1,
            "End stops at the last shown row"
        );
        cx.simulate_keystrokes("home");
        assert_eq!(selected(cx), 0);
        cx.simulate_keystrokes("pagedown");
        let page = selected(cx);
        assert!(page > 1, "Page Down moves by more than a row");
        cx.simulate_keystrokes("pageup");
        assert_eq!(selected(cx), 0);

        cx.simulate_input("ttl");
        cx.run_until_parked();
        let first = pane.read_with(cx, |p, _| p.selected_entry().map(|e| e.name.clone()));
        assert_eq!(first.as_deref(), Some("TTL"));
        assert_eq!(selected(cx), 0, "typing resets the selection");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(inserted.borrow().len(), 1);
        assert!(
            inserted.borrow()[0].starts_with("TTL"),
            "{:?}",
            inserted.borrow()
        );
    }

    #[test]
    fn a_search_that_matches_nothing_leaves_nothing_to_insert() {
        let entries = command_entries(sqlly_intel::redis_complete::bundled());
        let matches = rank_entries(&entries, "no such command anywhere");
        assert!(matches.is_empty());
    }
}
