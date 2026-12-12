//! SQL to KQL translator tab (KST-007): T-SQL on the left in the app's SQL
//! editor, the KQL it becomes on the right (read-only), and under a divider
//! the verdict plus every clause mapping and caveat. Clicking a row selects
//! its SQL range in the editor and marks the KQL stage it produced.
//!
//! Everything is local: `sqlly_lang::kql::sql_to_kql::translate_tsql` runs
//! on each (debounced) edit, nothing connects or executes.

pub mod model;

use std::ops::Range;
use std::time::Duration;

use gpui::prelude::*;
use std::cell::Cell;
use std::rc::Rc;

use gpui::{
    AnyElement, ClipboardItem, Context, Div, Entity, EventEmitter, FocusHandle, Focusable as _,
    HighlightStyle, Hsla, KeyDownEvent, MouseButton, MouseMoveEvent, MouseUpEvent, Render,
    ScrollHandle, StyledText, Subscription, UnderlineStyle, Window, canvas, div, px, relative,
};
use gpui_component::Disableable as _;
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{Icon, IconName};
use sqlly_lang::kql::sql_to_kql::{Severity, Verdict};

use crate::editor::{SqlEditor, SqlEditorEvent};
use crate::localization;
use crate::pane_divider::{CollapseDirection, PaneDivider};
use crate::sql_syntax::SyntaxTokenKind;
use crate::theme::{Theme, themed_row};

use model::{KqlPane, ListTab, Row, RowKind, TranslatorModel};

pub enum SqlToKqlEvent {
    /// Open a new query tab holding this KQL.
    OpenInNewTab(String),
}

impl EventEmitter<SqlToKqlEvent> for SqlToKqlView {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Split {
    Panes,
    Bottom,
}

#[derive(Clone, Copy, Debug)]
struct SplitDrag {
    split: Split,
    start: f32,
    size0: f32,
}

/// Keyboard focus targets, in Tab / F6 order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Zone {
    Sql,
    Kql,
    List,
}

pub struct SqlToKqlView {
    model: TranslatorModel,
    sql_editor: Entity<SqlEditor>,
    kql_focus: FocusHandle,
    list_focus: FocusHandle,
    kql_scroll: ScrollHandle,
    list_scroll: ScrollHandle,
    /// Share of the panes row the SQL pane takes (half by default).
    sql_fraction: f32,
    /// Width of the panes row at the last paint, for turning a drag into a
    /// share.
    panes_width: Rc<Cell<f32>>,
    bottom_height: f32,
    bottom_collapsed: bool,
    /// Until the user toggles the bottom panel, it follows the translation:
    /// collapsed while there is nothing to list, open once there is.
    bottom_follows_translation: bool,
    drag: Option<SplitDrag>,
    /// Counts copies; the Copy KQL button reads "Copied" until about 1.5 s
    /// after the latest one (a newer copy restarts the wait).
    copied_generation: u64,
    copied: bool,
    /// The KQL pane's syntax tokens for the model revision they were built
    /// from. Classifying the KQL is the costly part of painting the pane;
    /// selection, focus and divider drags repaint without redoing it.
    kql_tokens: std::cell::RefCell<Option<(u64, Rc<KqlLineTokens>)>>,
    _subscriptions: Vec<Subscription>,
}

/// One token list per KQL line, offsets relative to the line.
pub(crate) type KqlLineTokens = Vec<Vec<(Range<usize>, SyntaxTokenKind)>>;

const MIN_PANE: f32 = 220.0;
/// The translator's docs page: what translates, what doesn't, and why.
const SQL_TO_KQL_DOCS_URL: &str = "https://sqlly.app/docs/features/kusto/sql-to-kql";
const MIN_BOTTOM: f32 = 96.0;

impl SqlToKqlView {
    /// `sql_editor` is a workbench-configured editor (fonts, preferences);
    /// the view switches it to T-SQL and owns its text from here on.
    pub fn new(
        sql_editor: Entity<SqlEditor>,
        initial_sql: Option<String>,
        cx: &mut Context<Self>,
    ) -> Self {
        let sql = initial_sql.unwrap_or_default();
        sql_editor.update(cx, |e, cx| {
            e.set_database_type(sqlly_lang::sqlmodel::DatabaseType::SqlServer, cx);
            // Pasted SQL comes from elsewhere and is never run here: no
            // completion popup or signature help over it.
            e.suppress_completions(cx);
            e.set_text(sql.clone(), cx);
        });
        let sub = cx.subscribe(&sql_editor, |this, _editor, event: &SqlEditorEvent, cx| {
            if matches!(event, SqlEditorEvent::Change) {
                this.schedule_translate(cx);
            }
        });
        let mut model = TranslatorModel::new();
        model.set_sql(&sql);
        Self {
            model,
            sql_editor,
            kql_focus: cx.focus_handle(),
            list_focus: cx.focus_handle(),
            kql_scroll: ScrollHandle::new(),
            list_scroll: ScrollHandle::new(),
            sql_fraction: 0.5,
            panes_width: Rc::new(Cell::new(0.0)),
            bottom_height: 240.0,
            bottom_collapsed: false,
            bottom_follows_translation: true,
            drag: None,
            copied_generation: 0,
            copied: false,
            kql_tokens: std::cell::RefCell::new(None),
            _subscriptions: vec![sub],
        }
    }

    pub fn sql_editor(&self) -> &Entity<SqlEditor> {
        &self.sql_editor
    }

    /// Replace the SQL (an "open with this query" entry point) and translate now.
    pub fn set_sql(&mut self, sql: String, cx: &mut Context<Self>) {
        self.sql_editor
            .update(cx, |e, cx| e.set_text(sql.clone(), cx));
        self.model.debounce.bump();
        self.model.set_sql(&sql);
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn model(&self) -> &TranslatorModel {
        &self.model
    }

    /// Whether the mappings and caveats panel is collapsed: the user's
    /// choice once they toggled it, else collapsed only while nothing has
    /// been translated (an empty panel would hold one idle line).
    fn bottom_is_collapsed(&self) -> bool {
        if self.bottom_follows_translation {
            self.model.verdict().is_none()
        } else {
            self.bottom_collapsed
        }
    }

    /// Put the example query in the SQL pane, as if typed.
    fn use_example(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_sql(model::EXAMPLE_SQL.to_string(), cx);
        self.focus_zone(Zone::Sql, window, cx);
    }

    fn schedule_translate(&mut self, cx: &mut Context<Self>) {
        let token = self.model.debounce.bump();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(model::DEBOUNCE_MS))
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.model.debounce.is_current(token) {
                    this.translate_now(cx);
                }
            });
        })
        .detach();
    }

    fn translate_now(&mut self, cx: &mut Context<Self>) {
        let sql = self.sql_editor.read(cx).text().to_string();
        if sql != self.model.sql() {
            self.model.set_sql(&sql);
            cx.notify();
        }
    }

    /// The syntax tokens of the current translation's KQL, classified once
    /// per translation.
    fn kql_tokens_for(&self, kql: &str) -> Rc<KqlLineTokens> {
        let revision = self.model.revision();
        let mut cache = self.kql_tokens.borrow_mut();
        match cache.as_ref() {
            Some((cached, tokens)) if *cached == revision => tokens.clone(),
            _ => {
                let tokens = Rc::new(kql_syntax_tokens(kql));
                *cache = Some((revision, tokens.clone()));
                tokens
            }
        }
    }

    fn copy_kql(&mut self, cx: &mut Context<Self>) {
        let Some(kql) = self.model.kql() else {
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(kql.to_string()));
        self.copied = true;
        self.copied_generation = self.copied_generation.wrapping_add(1);
        let generation = self.copied_generation;
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(1500))
                .await;
            this.update(cx, |view, cx| {
                if view.copied_generation == generation {
                    view.copied = false;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn open_in_new_tab(&self, cx: &mut Context<Self>) {
        if let Some(kql) = self.model.kql() {
            cx.emit(SqlToKqlEvent::OpenInNewTab(kql.to_string()));
        }
    }

    /// Select row `index` and show its ranges: the SQL range gets the
    /// editor's source mark (display only, not a selection, so typing never
    /// replaces it) and the KQL pane scrolls to the stage it produced.
    fn select_row(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(row) = self.model.select(index) else {
            return;
        };
        self.reveal(row, cx);
        self.list_scroll.scroll_to_item(index);
        cx.notify();
    }

    fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        if let Some(row) = self.model.move_selection(delta) {
            self.reveal(row, cx);
            if let Some(ix) = self.model.selected() {
                self.list_scroll.scroll_to_item(ix);
            }
            cx.notify();
        }
    }

    fn set_list_tab(&mut self, tab: ListTab, cx: &mut Context<Self>) {
        self.model.set_tab(tab);
        self.list_scroll.scroll_to_item(0);
        cx.notify();
    }

    fn reveal(&mut self, row: Row, cx: &mut Context<Self>) {
        let range = row.sql_range();
        self.sql_editor.update(cx, |e, cx| {
            e.set_source_mark(Some(range.start..range.end), cx)
        });
        if let (Some(range), Some(kql)) = (row.kql_range, self.model.kql()) {
            self.kql_scroll
                .scroll_to_item(model::line_of(kql, range.start) - 1);
        }
    }

    fn zone(&self, window: &Window, cx: &gpui::App) -> Option<Zone> {
        if self.kql_focus.is_focused(window) {
            Some(Zone::Kql)
        } else if self.list_focus.is_focused(window) {
            Some(Zone::List)
        } else if self
            .sql_editor
            .read(cx)
            .focus_handle(cx)
            .contains_focused(window, cx)
        {
            Some(Zone::Sql)
        } else {
            None
        }
    }

    fn focus_zone(&mut self, zone: Zone, window: &mut Window, cx: &mut Context<Self>) {
        match zone {
            Zone::Sql => {
                let handle = self.sql_editor.read(cx).focus_handle(cx);
                window.focus(&handle, cx);
            }
            Zone::Kql => window.focus(&self.kql_focus, cx),
            Zone::List => {
                window.focus(&self.list_focus, cx);
                if self.model.selected().is_none() && !self.model.rows().is_empty() {
                    self.select_row(0, cx);
                }
            }
        }
        cx.notify();
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let shift = event.keystroke.modifiers.shift;
        let zone = self.zone(window, cx);
        // Escape never closes the tab or leaves the tool; in the SQL pane it
        // still dismisses anything the editor has open.
        if key == "escape" {
            if zone == Some(Zone::Sql) {
                self.sql_editor.update(cx, |e, cx| e.close_completions(cx));
            }
            cx.stop_propagation();
            return;
        }
        // F6 cycles the three areas from anywhere (Tab indents in the SQL
        // editor); Tab does the same from the KQL pane and the list.
        let cycle = key == "f6" || (key == "tab" && matches!(zone, Some(Zone::Kql | Zone::List)));
        if cycle {
            let order = [Zone::Sql, Zone::Kql, Zone::List];
            let at = zone
                .and_then(|z| order.iter().position(|o| *o == z))
                .unwrap_or(0);
            let next = if shift { (at + 2) % 3 } else { (at + 1) % 3 };
            self.focus_zone(order[next], window, cx);
            cx.stop_propagation();
            return;
        }
        match (zone, key) {
            (Some(Zone::List), "down") => self.move_selection(1, cx),
            (Some(Zone::List), "up") => self.move_selection(-1, cx),
            (Some(Zone::List), "home") => self.move_selection(isize::MIN / 2, cx),
            (Some(Zone::List), "end") => self.move_selection(isize::MAX / 2, cx),
            (Some(Zone::List), "enter" | "space") => {
                if let Some(ix) = self.model.selected() {
                    self.select_row(ix, cx);
                }
            }
            (Some(Zone::Kql), "c")
                if event.keystroke.modifiers.secondary(cx) && self.model.kql().is_some() =>
            {
                self.copy_kql(cx);
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    fn start_drag(&mut self, split: Split, at: f32) {
        let size0 = match split {
            Split::Panes => self.sql_fraction,
            Split::Bottom => self.bottom_height,
        };
        self.drag = Some(SplitDrag {
            split,
            start: at,
            size0,
        });
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(drag) = self.drag else {
            return;
        };
        if event.pressed_button != Some(MouseButton::Left) {
            self.drag = None;
            return;
        }
        match drag.split {
            Split::Panes => {
                let total = self.panes_width.get();
                if total <= 0.0 {
                    return;
                }
                let x = f32::from(event.position.x);
                self.sql_fraction = split_fraction(drag.size0, x - drag.start, total);
            }
            Split::Bottom => {
                let y = f32::from(event.position.y);
                self.bottom_height = (drag.size0 - (y - drag.start)).max(MIN_BOTTOM);
            }
        }
        cx.notify();
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        self.drag = None;
    }

    // ---- render ------------------------------------------------------------

    fn render_toolbar(&self, cx: &mut Context<Self>) -> Div {
        let s = Theme::scaled;
        let has_kql = self.model.kql().is_some();
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .flex_none()
            .h(px(Theme::chrome_bar_height()))
            .px(px(s(12.0)))
            .gap(px(s(12.0)))
            .border_b_1()
            .border_color(Theme::border())
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(Theme::text_dim())
                    .child(localization::text("sql_to_kql.toolbar.note")),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_none()
                    .items_center()
                    .gap(px(s(4.0)))
                    // The docs page covers what translates, what doesn't and
                    // the KQL a SQL habit maps to.
                    .child(
                        Button::new("sql-to-kql-guide")
                            .small()
                            .ghost()
                            .icon(IconName::ExternalLink)
                            .tooltip(localization::text("sql_to_kql.toolbar.guide_tooltip"))
                            .label(localization::text("sql_to_kql.toolbar.guide_button"))
                            .on_click(|_, _, _| {
                                let _ = crate::browser_open::open_in_browser(SQL_TO_KQL_DOCS_URL);
                            }),
                    )
                    .child(
                        Button::new("sql-to-kql-copy")
                            .small()
                            .ghost()
                            .disabled(!has_kql)
                            .tooltip(localization::format(
                                "sql_to_kql.toolbar.copy_tooltip",
                                &[("shortcut", copy_shortcut())],
                            ))
                            .label(localization::text(if self.copied {
                                "sql_to_kql.toolbar.copied_button"
                            } else {
                                "sql_to_kql.toolbar.copy_button"
                            }))
                            .on_click(cx.listener(|this, _, _, cx| this.copy_kql(cx))),
                    )
                    .child(
                        Button::new("sql-to-kql-open")
                            .small()
                            .ghost()
                            .disabled(!has_kql)
                            .tooltip(localization::text("sql_to_kql.toolbar.open_tooltip"))
                            .label(localization::text("sql_to_kql.toolbar.open_button"))
                            .on_click(cx.listener(|this, _, _, cx| this.open_in_new_tab(cx))),
                    ),
            )
    }

    fn pane_caption(label: String, focused: bool) -> Div {
        let s = Theme::scaled;
        div()
            .flex()
            .flex_row()
            .items_center()
            .flex_none()
            .h(px(Theme::row_height()))
            .px(px(s(12.0)))
            .border_b_1()
            .border_color(Theme::border())
            .text_size(px(Theme::font_size_ratio(0.9)))
            .text_color(if focused {
                Theme::text()
            } else {
                Theme::text_dim()
            })
            .child(label)
    }

    fn render_sql_pane(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        let s = Theme::scaled;
        let focused = self.zone(window, cx) == Some(Zone::Sql);
        let editor = self.sql_editor.read(cx);
        let empty = editor.text().is_empty();
        let (inset, line_height) = editor.text_metrics();
        let mut body = div()
            .relative()
            .flex_1()
            .min_h_0()
            .child(self.sql_editor.clone());
        if empty {
            // Placeholder: an example query where typed text would start,
            // the instruction under it and a link that loads the example.
            // Only the link takes clicks; the rest reach the editor beneath.
            // The example is content to read, so it uses the muted ink (AA),
            // in italics to mark it as a placeholder, not disabled ink.
            let lines = model::EXAMPLE_SQL.lines().map(|line| {
                div()
                    .h(line_height)
                    .whitespace_nowrap()
                    .child(line.to_string())
            });
            body = body.child(
                div()
                    .absolute()
                    .top_0()
                    .left(inset)
                    .flex()
                    .flex_col()
                    .items_start()
                    .text_color(Theme::text_dim())
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .italic()
                            .font_family(Theme::editor_font_family())
                            .text_size(px(Theme::editor_font_size()))
                            .children(lines),
                    )
                    .child(
                        div()
                            .pt(line_height)
                            .child(localization::text("sql_to_kql.sql_pane.placeholder_hint")),
                    )
                    .child(
                        div().pt(px(s(4.0))).child(
                            Button::new("sql-to-kql-try-example")
                                .small()
                                .ghost()
                                .label(localization::text("sql_to_kql.sql_pane.try_example"))
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.use_example(window, cx)),
                                ),
                        ),
                    ),
            );
        }
        div()
            .flex()
            .flex_col()
            .size_full()
            .child(Self::pane_caption(sql_pane_caption(), focused))
            .child(body)
    }

    fn render_kql_pane(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        let s = Theme::scaled;
        let focused = self.kql_focus.is_focused(window);
        let body: AnyElement = match self.model.pane() {
            KqlPane::Empty => div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_color(Theme::text_dim())
                .child(localization::text("sql_to_kql.kql_pane.empty"))
                .into_any_element(),
            KqlPane::Unsupported => self.render_unsupported(cx).into_any_element(),
            KqlPane::Kql(kql) => {
                let mark = self
                    .model
                    .selected_row()
                    .and_then(|r| r.kql_range)
                    .map(|r| r.start..r.end);
                // The SQL editor's gutter width and line height, so the two
                // panes share a baseline and line numbers line up across.
                let metrics = self.sql_editor.read(cx).text_metrics();
                let tokens = self.kql_tokens_for(kql);
                div()
                    .id("sql-to-kql-kql-lines")
                    .debug_selector(|| "sql-to-kql-kql-lines".to_string())
                    .size_full()
                    .track_scroll(&self.kql_scroll)
                    // Long lines wrap (KQL has no horizontal layout to keep),
                    // so only the vertical axis scrolls.
                    .overflow_y_scroll()
                    .pb(px(s(4.0)))
                    .flex()
                    .flex_col()
                    .children(kql_lines(kql, &tokens, mark, metrics))
                    .into_any_element()
            }
        };
        div()
            .flex()
            .flex_col()
            .size_full()
            .child(Self::pane_caption(
                localization::text("sql_to_kql.kql_pane.caption"),
                focused,
            ))
            .child(
                div()
                    .id("sql-to-kql-kql")
                    .track_focus(&self.kql_focus)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, window, cx| {
                            window.focus(&this.kql_focus, cx);
                            cx.notify();
                        }),
                    )
                    .flex_1()
                    .min_h_0()
                    .border_1()
                    .border_color(if focused {
                        Theme::accent()
                    } else {
                        gpui::transparent_black()
                    })
                    .child(body),
            )
    }

    /// The KQL pane for untranslatable SQL: no partial output, only why.
    /// Each reason is a link to its SQL, like its row in the list below.
    fn render_unsupported(&self, cx: &mut Context<Self>) -> Div {
        let s = Theme::scaled;
        let reasons = self.model.caveats().iter().enumerate().map(|(ix, r)| {
            div()
                .id(("sql-to-kql-reason", ix))
                .flex()
                .flex_row()
                .gap(px(s(8.0)))
                .px(px(s(4.0)))
                .rounded(px(s(3.0)))
                .cursor_pointer()
                .hover(|st| st.bg(Theme::row_hover()))
                .child(
                    div()
                        .flex_none()
                        .text_color(Theme::underline_accent())
                        .child(localization::format(
                            "sql_to_kql.kql_pane.reason_line",
                            &[("line", r.line())],
                        )),
                )
                .child(
                    div()
                        .min_w_0()
                        .whitespace_normal()
                        .child(localization::text(r.text_key())),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.set_list_tab(ListTab::Caveats, cx);
                    this.select_row(ix, cx);
                }))
        });
        div()
            .flex()
            .flex_col()
            .gap(px(s(8.0)))
            .p(px(s(12.0)))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(s(6.0)))
                    .child(severity_icon(Severity::Error))
                    .child(
                        div()
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .child(localization::text("sql_to_kql.kql_pane.unsupported_title")),
                    ),
            )
            .child(
                div()
                    .whitespace_normal()
                    .text_color(Theme::text_dim())
                    .child(localization::text("sql_to_kql.kql_pane.unsupported_body")),
            )
            .children(reasons)
    }

    /// The verdict ("Translated with caveats · 6 caveats · 7 mappings") and,
    /// at the right, the Caveats | Mappings switch for the list below.
    fn render_verdict(&self, cx: &mut Context<Self>) -> Div {
        let s = Theme::scaled;
        let verdict = self.model.verdict();
        let icon = match verdict {
            None => None,
            Some(Verdict::Verified) => Some(
                Icon::new(IconName::CircleCheck)
                    .size(px(Theme::inline_icon_size()))
                    .text_color(Theme::success()),
            ),
            Some(Verdict::TranslatedWithCaveats) => Some(severity_icon(Severity::Warning)),
            Some(Verdict::Unsupported) => Some(severity_icon(Severity::Error)),
        };
        let caveats = self.model.caveat_count();
        let mappings = self.model.mapping_count();
        let detail = self.model.verdict_detail();
        let mut line = div()
            .flex()
            .flex_row()
            .items_center()
            .flex_none()
            .gap(px(s(6.0)))
            .h(px(Theme::row_height() + s(8.0)))
            .px(px(s(12.0)))
            .border_b_1()
            .border_color(Theme::border())
            .children(icon)
            .child(
                div()
                    .flex_none()
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(if verdict.is_some() {
                        Theme::text()
                    } else {
                        Theme::text_dim()
                    })
                    .child(localization::text(model::verdict_label_key(verdict))),
            );
        // One deciding fact, not the counts again: the segments on the
        // right already carry them.
        if let Some((key, count)) = detail {
            line = line.child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(Theme::text_dim())
                    .child(format!(
                        "\u{00b7} {}",
                        localization::format(key, &[("count", count)])
                    )),
            );
        }
        line = line.child(div().flex_1());
        if verdict.is_some() {
            let this = cx.entity();
            let selected = match self.model.tab() {
                ListTab::Caveats => 0,
                ListTab::Mappings => 1,
            };
            line = line.child(crate::segmented::segmented_tabs(
                "sql-to-kql-list-tabs",
                [
                    crate::segmented::SegmentItem::new(localization::format(
                        "sql_to_kql.list.caveats_tab",
                        &[("count", caveats)],
                    )),
                    crate::segmented::SegmentItem::new(localization::format(
                        "sql_to_kql.list.mappings_tab",
                        &[("count", mappings)],
                    )),
                ],
                selected,
                move |index, _window, app| {
                    let tab = if index == 0 {
                        ListTab::Caveats
                    } else {
                        ListTab::Mappings
                    };
                    this.update(app, |v, cx| v.set_list_tab(tab, cx));
                },
            ));
        }
        line
    }

    fn render_list(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let s = Theme::scaled;
        let focused = self.list_focus.is_focused(window);
        let selected = self.model.selected();
        let rows = self.model.rows();
        let mut children: Vec<AnyElement> = rows
            .iter()
            .enumerate()
            .map(|(ix, row)| {
                let is_selected = selected == Some(ix);
                self.render_row(ix, row, is_selected, focused && is_selected, cx)
            })
            .collect();
        if rows.is_empty() && self.model.verdict().is_some() {
            let key = match self.model.tab() {
                ListTab::Caveats => "sql_to_kql.list.no_caveats",
                ListTab::Mappings => "sql_to_kql.list.no_mappings",
            };
            children.push(
                div()
                    .px(px(s(12.0)))
                    .py(px(s(8.0)))
                    .text_color(Theme::text_dim())
                    .child(localization::text(key))
                    .into_any_element(),
            );
        }
        div()
            .id("sql-to-kql-list")
            .track_focus(&self.list_focus)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    window.focus(&this.list_focus, cx);
                    cx.notify();
                }),
            )
            .flex_1()
            .min_h_0()
            .child(
                div()
                    .id("sql-to-kql-list-scroll")
                    .size_full()
                    .track_scroll(&self.list_scroll)
                    .overflow_y_scroll()
                    .py(px(s(4.0)))
                    .flex()
                    .flex_col()
                    .children(children),
            )
    }

    fn render_row(
        &self,
        ix: usize,
        row: &Row,
        selected: bool,
        focused: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let s = Theme::scaled;
        let ink = Theme::selection_fg(selected, Theme::text());
        let dim = Theme::selection_fg(selected, Theme::text_dim());
        let lead: AnyElement = match row.kind {
            RowKind::Caveat { severity, .. } => div()
                .flex()
                .flex_row()
                .items_center()
                .flex_none()
                .w(px(s(112.0)))
                .gap(px(s(6.0)))
                .child(severity_icon(severity))
                .child(
                    div()
                        .text_color(dim)
                        .child(localization::text(model::severity_label_key(severity))),
                )
                .into_any_element(),
            // Mappings list in KQL pipeline order; the lead column says which
            // stage (KQL line) each produced, in the same width as the
            // caveats' severity column so switching lists keeps the text put.
            RowKind::Mapping(_) => div()
                .flex_none()
                .w(px(s(112.0)))
                .text_color(dim)
                .children(row.kql_range.zip(self.model.kql()).map(|(r, kql)| {
                    localization::format(
                        "sql_to_kql.list.stage",
                        &[("stage", model::line_of(kql, r.start))],
                    )
                }))
                .into_any_element(),
        };
        let text = localization::text(row.text_key());
        let main = match row.kind {
            RowKind::Mapping(_) => div()
                .min_w_0()
                .flex_1()
                .truncate()
                .font_family(Theme::editor_font_family())
                .text_size(px(Theme::font_size_ratio(0.95)))
                .text_color(ink)
                .child(text),
            RowKind::Caveat { .. } => div()
                .min_w_0()
                .flex_1()
                .whitespace_normal()
                .text_color(ink)
                .child(text),
        };
        // The SQL the row points at, as a short mono excerpt; a grouped
        // caveat lists each affected column or clause.
        let excerpts = &row.excerpts;
        // A mapping row shows this query's own pair: the SQL clause and the
        // KQL it became (`TOP 10 → take 10`), and gets the free width.
        let kql_excerpt = match row.kind {
            RowKind::Mapping(_) => row
                .kql_range
                .zip(self.model.kql())
                .and_then(|(r, kql)| kql.get(r.start..r.end))
                .map(|k| k.split_whitespace().collect::<Vec<_>>().join(" "))
                .filter(|k| !k.is_empty()),
            RowKind::Caveat { .. } => None,
        };
        let is_mapping = matches!(row.kind, RowKind::Mapping(_));
        let excerpt = (!excerpts.is_empty()).then(|| {
            let joined = excerpts.join(", ");
            let shown = match &kql_excerpt {
                Some(kql) => format!("{joined} \u{2192} {kql}"),
                None => joined,
            };
            div()
                .when(is_mapping, |d| d.flex_1().min_w_0())
                .when(!is_mapping, |d| d.flex_none().max_w(px(s(280.0))))
                .truncate()
                .font_family(Theme::editor_font_family())
                .text_size(px(Theme::font_size_ratio(0.9)))
                .text_color(dim)
                .child(shown)
        });
        let (lines_key, lines) = model::lines_label(&row.lines);
        let row_el = div()
            .id(("sql-to-kql-row", ix))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(s(10.0)))
            .min_h(px(Theme::row_height()))
            .px(px(s(12.0)))
            .py(px(s(2.0)))
            // Keyboard focus rings the focused row, not the whole list.
            .border_1()
            .border_color(if focused {
                Theme::accent()
            } else {
                gpui::transparent_black()
            })
            .cursor_pointer()
            .child(lead)
            .child(main)
            .children(excerpt)
            // A fixed, right-aligned cell so the line refs form a column.
            .child(
                div()
                    .flex()
                    .flex_none()
                    .justify_end()
                    .min_w(px(s(64.0)))
                    .text_color(dim)
                    .text_size(px(Theme::font_size_ratio(0.9)))
                    .child(localization::format(lines_key, &[("line", lines)])),
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                window.focus(&this.list_focus, cx);
                this.select_row(ix, cx);
            }));
        themed_row(row_el, selected).into_any_element()
    }
}

impl Render for SqlToKqlView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        let panes_width = self.panes_width.clone();
        let panes = div()
            .relative()
            .flex()
            .flex_row()
            .flex_1()
            .min_h_0()
            .child(
                canvas(
                    move |bounds, _, _| panes_width.set(f32::from(bounds.size.width)),
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .child(
                div()
                    .w(relative(self.sql_fraction))
                    .min_w(px(MIN_PANE))
                    .flex_none()
                    .h_full()
                    .child(self.render_sql_pane(window, cx)),
            )
            .child(
                PaneDivider::vertical("sql-to-kql-pane-divider", CollapseDirection::Left)
                    .label(sql_pane_caption())
                    .on_drag_start({
                        let this = this.clone();
                        move |at, _, app| this.update(app, |v, _| v.start_drag(Split::Panes, at))
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(MIN_PANE))
                    .h_full()
                    .child(self.render_kql_pane(window, cx)),
            );
        let mut root = div()
            .id("sql-to-kql")
            .key_context("SqlToKql")
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                // F6 must work while the editor has focus, before it sees it.
                if event.keystroke.key == "f6" {
                    this.on_key_down(event, window, cx);
                }
            }))
            .on_key_down(cx.listener(Self::on_key_down))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .size_full()
            .flex()
            .flex_col()
            .bg(Theme::bg())
            .font(Theme::ui_font())
            .text_size(px(Theme::font_size()))
            .text_color(Theme::text())
            .child(self.render_toolbar(cx))
            .child(panes)
            .child(
                PaneDivider::horizontal("sql-to-kql-bottom-divider", CollapseDirection::Down)
                    .label(localization::text("sql_to_kql.list.divider_label"))
                    .collapsed(self.bottom_is_collapsed())
                    .on_toggle({
                        let this = this.clone();
                        move |collapsed, _, app| {
                            this.update(app, |v, cx| {
                                v.bottom_follows_translation = false;
                                v.bottom_collapsed = collapsed;
                                cx.notify();
                            })
                        }
                    })
                    .on_drag_start({
                        let this = this.clone();
                        move |at, _, app| this.update(app, |v, _| v.start_drag(Split::Bottom, at))
                    }),
            );
        if !self.bottom_is_collapsed() {
            root = root.child(
                div()
                    .h(px(self.bottom_height))
                    .flex_none()
                    .flex()
                    .flex_col()
                    .child(self.render_verdict(cx))
                    .child(self.render_list(window, cx)),
            );
        }
        root
    }
}

/// The SQL pane's share of the panes row after dragging the divider `delta`
/// pixels from `start` (a share), keeping both panes at least `MIN_PANE`
/// wide when the row allows it.
fn split_fraction(start: f32, delta: f32, total: f32) -> f32 {
    if total <= 0.0 {
        return start;
    }
    let min = (MIN_PANE / total).min(0.5);
    (start + delta / total).clamp(min, 1.0 - min)
}

/// The platform's copy chord, for the Copy KQL tooltip.
fn copy_shortcut() -> &'static str {
    if cfg!(target_os = "macos") {
        "\u{2318}C"
    } else {
        "Ctrl+C"
    }
}

/// The SQL pane's name: its caption, and the label of the divider that
/// collapses it.
fn sql_pane_caption() -> String {
    localization::text("sql_to_kql.sql_pane.caption")
}

fn severity_color(severity: Severity) -> Hsla {
    match severity {
        Severity::Info => Theme::info(),
        Severity::Warning => Theme::warning(),
        Severity::Error => Theme::error(),
    }
}

fn severity_icon(severity: Severity) -> Icon {
    let name = match severity {
        Severity::Info => IconName::Info,
        Severity::Warning => IconName::TriangleAlert,
        Severity::Error => IconName::CircleX,
    };
    Icon::new(name)
        .size(px(Theme::inline_icon_size()))
        .text_color(severity_color(severity))
}

// ---- KQL pane --------------------------------------------------------------

/// A piece of one KQL line: its byte range within the line, its syntax role
/// and whether it lies in the marked (selected mapping) range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Segment {
    pub range: Range<usize>,
    pub kind: Option<SyntaxTokenKind>,
    pub marked: bool,
}

/// Highlighting hook for the read-only KQL pane: the KQL classifier from
/// `sqlly_intel::kql` (the same one Kusto query tabs use), mapped onto the
/// editor's syntax roles so colors match the rest of the app. One token list
/// per line, offsets relative to the line.
pub(crate) fn kql_syntax_tokens(kql: &str) -> KqlLineTokens {
    use sqlly_intel::kql::{KqlTokenKind as K, classify_line, line_states};
    let states = line_states(kql);
    kql.split('\n')
        .zip(states)
        .map(|(line, state)| {
            classify_line(line, state)
                .0
                .into_iter()
                .map(|t| {
                    let kind = match t.kind {
                        K::Operator | K::Keyword | K::Command => SyntaxTokenKind::Keyword,
                        K::Function => SyntaxTokenKind::Function,
                        K::Type => SyntaxTokenKind::Type,
                        K::String => SyntaxTokenKind::String,
                        K::Number => SyntaxTokenKind::Number,
                        K::Comment => SyntaxTokenKind::Comment,
                        K::Constant => SyntaxTokenKind::Constant,
                    };
                    (t.start..t.end, kind)
                })
                .collect()
        })
        .collect()
}

/// Split one line (absolute start `line_start`) at token and mark edges.
/// `tokens` are in source order and do not overlap (the classifier's
/// output), so one pass pairs each piece with its token: a line that is a
/// single long `in (…)` list stays linear in its token count.
pub(crate) fn line_segments(
    line: &str,
    line_start: usize,
    tokens: &[(Range<usize>, SyntaxTokenKind)],
    mark: Option<&Range<usize>>,
) -> Vec<Segment> {
    let len = line.len();
    let mut cuts = vec![0, len];
    for (r, _) in tokens {
        cuts.push(r.start.min(len));
        cuts.push(r.end.min(len));
    }
    let local_mark = mark.and_then(|m| {
        let start = m.start.max(line_start) - line_start;
        let end = m.end.min(line_start + len).saturating_sub(line_start);
        (m.end > line_start && m.start <= line_start + len && start < end).then_some(start..end)
    });
    if let Some(m) = &local_mark {
        cuts.push(m.start);
        cuts.push(m.end);
    }
    cuts.sort_unstable();
    cuts.dedup();
    debug_assert!(
        tokens.windows(2).all(|t| t[0].0.end <= t[1].0.start),
        "tokens must be ordered and disjoint"
    );
    let mut token = 0usize;
    let mut out = Vec::with_capacity(cuts.len().saturating_sub(1));
    for w in cuts.windows(2) {
        if !(w[0] < w[1] && line.is_char_boundary(w[0]) && line.is_char_boundary(w[1])) {
            continue;
        }
        while tokens.get(token).is_some_and(|(r, _)| r.end <= w[0]) {
            token += 1;
        }
        out.push(Segment {
            range: w[0]..w[1],
            kind: tokens
                .get(token)
                .filter(|(r, _)| r.start <= w[0])
                .map(|(_, k)| *k),
            marked: local_mark
                .as_ref()
                .is_some_and(|m| m.start <= w[0] && w[0] < m.end),
        });
    }
    out
}

/// How one KQL line is painted: syntax inks, and the mark's fill, ink and
/// accent underline over the marked range. Ranges are relative to the line.
pub(crate) fn kql_line_highlights(
    line: &str,
    line_start: usize,
    tokens: &[(Range<usize>, SyntaxTokenKind)],
    mark: Option<&Range<usize>>,
) -> Vec<(Range<usize>, HighlightStyle)> {
    line_segments(line, line_start, tokens, mark)
        .into_iter()
        .map(|seg| {
            let style = if seg.marked {
                // The same source mark as the SQL side: a fill at 3:1 off the
                // canvas, text in the ink that reads on it, and a 1px accent
                // underline.
                HighlightStyle {
                    color: Some(Theme::source_mark_ink()),
                    background_color: Some(Theme::source_mark_fill()),
                    underline: Some(UnderlineStyle {
                        thickness: px(1.0),
                        color: Some(Theme::accent()),
                        wavy: false,
                    }),
                    ..Default::default()
                }
            } else {
                HighlightStyle {
                    color: Some(seg.kind.map_or_else(Theme::text, Theme::syntax_color)),
                    ..Default::default()
                }
            };
            (seg.range, style)
        })
        .collect()
}

/// The KQL pane's lines. `(gutter, line_height)` are the SQL editor's, so
/// both panes number and space their lines alike. A line longer than the
/// pane soft-wraps under its own text; the number stays on its first row.
fn kql_lines(
    kql: &str,
    tokens: &KqlLineTokens,
    mark: Option<Range<usize>>,
    (gutter, line_height): (gpui::Pixels, gpui::Pixels),
) -> Vec<Div> {
    let s = Theme::scaled;
    let mut start = 0usize;
    kql.split('\n')
        .zip(tokens)
        .enumerate()
        .map(|(ix, (line, toks))| {
            let highlights = kql_line_highlights(line, start, toks, mark.as_ref());
            start += line.len() + 1;
            div()
                .flex()
                .flex_row()
                .items_start()
                .w_full()
                .pr(px(s(12.0)))
                .min_h(line_height)
                .line_height(line_height)
                .font_family(Theme::editor_font_family())
                .text_size(px(Theme::editor_font_size()))
                // Line numbers in a gutter as wide as the SQL editor's, so a
                // mapping's KQL stage can be found by line the way its SQL
                // clause can.
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .justify_end()
                        .w(gutter)
                        .pr(px(s(12.0)))
                        .text_color(Theme::text_dim())
                        .child((ix + 1).to_string()),
                )
                .child(
                    div()
                        .debug_selector(move || format!("sql-to-kql-kql-line-{ix}"))
                        .flex_1()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(Theme::text())
                        .child(StyledText::new(line.to_string()).with_highlights(highlights)),
                )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_split_starts_even_and_drags_by_share_within_bounds() {
        // A 1000px row: dragging 100px right moves the share by a tenth.
        assert!((split_fraction(0.5, 100.0, 1000.0) - 0.6).abs() < 1e-6);
        // Never narrower than MIN_PANE on either side.
        let min = MIN_PANE / 1000.0;
        assert!((split_fraction(0.5, -900.0, 1000.0) - min).abs() < 1e-6);
        assert!((split_fraction(0.5, 900.0, 1000.0) - (1.0 - min)).abs() < 1e-6);
        // A row too narrow for two minimum panes stays split in half.
        assert!((split_fraction(0.3, 0.0, 300.0) - 0.5).abs() < 1e-6);
        // Before the first paint there is no width to drag against.
        assert_eq!(split_fraction(0.5, 40.0, 0.0), 0.5);
    }

    #[test]
    fn segments_split_on_tokens_and_the_mark() {
        let line = "| where Severity == 'Error'";
        let tokens = vec![
            (2..7, SyntaxTokenKind::Keyword),
            (20..27, SyntaxTokenKind::String),
        ];
        // Mark "where Severity" on a line that starts at byte 10.
        let mark = 12..26;
        let segs = line_segments(line, 10, &tokens, Some(&mark));
        let shape: Vec<(Range<usize>, Option<SyntaxTokenKind>, bool)> = segs
            .into_iter()
            .map(|s| (s.range, s.kind, s.marked))
            .collect();
        assert_eq!(
            shape,
            vec![
                (0..2, None, false),
                (2..7, Some(SyntaxTokenKind::Keyword), true),
                (7..16, None, true),
                (16..20, None, false),
                (20..27, Some(SyntaxTokenKind::String), false),
            ]
        );
    }

    /// A generated `in (…)` list is one line with thousands of tokens; every
    /// piece must still find its own token.
    #[test]
    fn segments_of_a_long_token_run_keep_their_kinds() {
        let count = 5000;
        let line = "1, ".repeat(count);
        let tokens: Vec<(Range<usize>, SyntaxTokenKind)> = (0..count)
            .map(|i| (i * 3..i * 3 + 1, SyntaxTokenKind::Number))
            .collect();
        let segs = line_segments(&line, 0, &tokens, None);
        assert_eq!(segs.len(), count * 2);
        for (i, pair) in segs.chunks(2).enumerate() {
            assert_eq!(pair[0].range, i * 3..i * 3 + 1);
            assert_eq!(pair[0].kind, Some(SyntaxTokenKind::Number));
            assert_eq!(pair[1].range, i * 3 + 1..i * 3 + 3);
            assert_eq!(pair[1].kind, None);
        }
    }

    #[test]
    fn a_mark_on_another_line_leaves_the_line_unmarked() {
        let segs = line_segments("T", 0, &[], Some(&(5..9)));
        assert_eq!(segs.len(), 1);
        assert!(!segs[0].marked);
        // Empty lines produce no segments.
        assert!(line_segments("", 0, &[], None).is_empty());
    }

    #[test]
    fn kql_tokens_follow_lines_and_color_operators_as_keywords() {
        let kql = "Events\n| where Severity == \"Error\"\n| take 10";
        let tokens = kql_syntax_tokens(kql);
        assert_eq!(tokens.len(), 3);
        assert!(
            tokens[1]
                .iter()
                .any(|(r, k)| &kql.lines().nth(1).unwrap()[r.clone()] == "where"
                    && *k == SyntaxTokenKind::Keyword)
        );
        assert!(tokens[1].iter().any(|(_, k)| *k == SyntaxTokenKind::String));
    }

    fn ensure_components_initialized(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
    }

    /// Typing translates after the debounce, and only once for a burst.
    #[gpui::test]
    fn edits_translate_after_the_debounce(cx: &mut gpui::TestAppContext) {
        ensure_components_initialized(cx);
        let mut view = None;
        let (_root, cx) = cx.add_window_view(|window, cx| {
            let v = cx.new(|cx| {
                let editor = cx.new(SqlEditor::new);
                SqlToKqlView::new(editor, None, cx)
            });
            view = Some(v.clone());
            gpui_component::Root::new(v, window, cx)
        });
        let view = view.expect("view");
        cx.run_until_parked();
        assert!(view.read_with(cx, |v, _| v.model().pane() == KqlPane::Empty));

        let editor = view.read_with(cx, |v, _| v.sql_editor().clone());
        editor.update(cx, |e, cx| {
            e.insert("SELECT a FROM T WHERE b = 1", cx);
        });
        // Not yet: the debounce holds the translation back.
        assert_eq!(view.read_with(cx, |v, _| v.model().verdict()), None);
        cx.executor()
            .advance_clock(Duration::from_millis(model::DEBOUNCE_MS + 10));
        cx.run_until_parked();
        let kql = view.read_with(cx, |v, _| v.model().kql().map(str::to_string));
        let kql = kql.expect("translated after the debounce");
        assert!(kql.contains("where"), "{kql}");

        // Selecting a mapping marks its SQL in the editor, without selecting
        // it (typing must never replace the marked text).
        view.update(cx, |v, cx| v.set_list_tab(ListTab::Mappings, cx));
        let where_ix = view.read_with(cx, |v, _| {
            v.model()
                .rows()
                .iter()
                .position(|r| {
                    r.kind == RowKind::Mapping(sqlly_lang::kql::sql_to_kql::MappingKind::Filter)
                })
                .expect("WHERE mapping")
        });
        view.update(cx, |v, cx| v.select_row(where_ix, cx));
        let (selected, marked) = editor.read_with(cx, |e, _| {
            let marked = e.source_mark().map(|r| e.content()[r].to_string());
            (e.selected_text(), marked)
        });
        assert_eq!(selected, None);
        assert_eq!(marked.as_deref().map(str::trim), Some("WHERE b = 1"));
    }

    /// The marked range carries the mark fill, its ink and the accent
    /// underline; the rest keeps its syntax ink and no fill.
    #[test]
    fn kql_highlights_paint_the_mark_with_its_fill_and_ink() {
        let line = "| where EventType =~ 'Flood'";
        let tokens = kql_syntax_tokens(line).remove(0);
        let mark = 2..line.len();
        let hl = kql_line_highlights(line, 0, &tokens, Some(&mark));
        // Contiguous over the whole line.
        let mut at = 0;
        for (r, _) in &hl {
            assert_eq!(r.start, at);
            at = r.end;
        }
        assert_eq!(at, line.len());
        for (r, style) in &hl {
            if r.start >= mark.start {
                assert_eq!(style.background_color, Some(Theme::source_mark_fill()));
                assert_eq!(style.color, Some(Theme::source_mark_ink()));
                assert!(style.underline.is_some());
            } else {
                assert_eq!(style.background_color, None);
                assert!(style.underline.is_none());
            }
        }
    }

    /// A KQL line longer than the pane wraps inside it instead of running
    /// past its right edge.
    #[gpui::test]
    fn a_long_kql_line_wraps_inside_the_pane(cx: &mut gpui::TestAppContext) {
        ensure_components_initialized(cx);
        let sql = "SELECT EventType, State FROM StormEvents WHERE State = 'TEXAS' \
                   AND EventType = 'Flood' AND DamageProperty > 1000 AND DamageCrops > 1000 \
                   AND Source = 'Trained Spotter' AND BeginLocation = 'SOMEWHERE FAR AWAY'";
        let mut view = None;
        let (_root, cx) = cx.add_window_view(|window, cx| {
            let v = cx.new(|cx| {
                let editor = cx.new(SqlEditor::new);
                SqlToKqlView::new(editor, Some(sql.to_string()), cx)
            });
            view = Some(v.clone());
            gpui_component::Root::new(v, window, cx)
        });
        let view = view.expect("view");
        cx.simulate_resize(gpui::size(px(900.0), px(700.0)));
        cx.run_until_parked();
        let pane = cx
            .debug_bounds("sql-to-kql-kql-lines")
            .expect("the KQL pane is laid out");
        const LINES: [&str; 4] = [
            "sql-to-kql-kql-line-0",
            "sql-to-kql-kql-line-1",
            "sql-to-kql-kql-line-2",
            "sql-to-kql-kql-line-3",
        ];
        let mut tallest = 0.0f32;
        for selector in LINES {
            let Some(line) = cx.debug_bounds(selector) else {
                continue;
            };
            assert!(
                line.right() <= pane.right(),
                "{selector} {line:?} runs past the pane {pane:?}"
            );
            tallest = tallest.max(f32::from(line.size.height));
        }
        let line_height = view.read_with(cx, |v, cx| {
            f32::from(v.sql_editor().read(cx).text_metrics().1)
        });
        assert!(
            tallest > line_height * 1.5,
            "the long where line wraps onto more than one row ({tallest}px)"
        );
    }
}
