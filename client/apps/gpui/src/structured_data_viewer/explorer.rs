//! Dynamic JSON Explorer chrome for the structured-data viewer: the focused
//! node's path breadcrumb, the Census view (beside Tree and Raw) and the
//! collapsible Generate KQL footer. The pure work (paths, census,
//! generation) is in `json_explorer`.

use std::sync::Arc;

use gpui::{
    ClipboardItem, Context, Entity, IntoElement, SharedString, Subscription, Window, div,
    prelude::*, px,
};
use gpui_component::Disableable as _;
use gpui_component::IconName;
use gpui_component::Sizable as _;
use gpui_component::breadcrumb::{Breadcrumb, BreadcrumbItem};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::select::{Select, SelectEvent, SelectState};
use serde_json::Value;
use sqlly_lang::kql::json_path::{Cast, PathError, Segment, alias_for, parse_viewer_path};

use super::StructuredDataViewer;
use crate::json_explorer::{
    self as je, CASTS, Census, KqlMode, KqlRequest, all_elements_variant, breadcrumb, default_cast,
    tree_path_for, value_at, where_prefill,
};
use crate::structured_data::JsonType;
use crate::theme::Theme;
use crate::tooltip::AppTooltip as _;

// The Generate KQL footer's fold, chosen with its chevron. One choice for
// the whole session: every explorer opens the way the last one was left.
// Until the user picks, the footer folds to its heading when the viewer is
// short, so the tree or census keeps the room. Per thread: every viewer
// renders on the UI thread, and tests running in parallel stay apart.
thread_local! {
    /// The fold the user chose with the chevron ([`FOOTER_AUTO`] until then).
    static KQL_FOOTER_CHOICE: std::cell::Cell<u8> = const { std::cell::Cell::new(FOOTER_AUTO) };
}
const FOOTER_AUTO: u8 = 0;
const FOOTER_COLLAPSED: u8 = 1;
const FOOTER_EXPANDED: u8 = 2;

/// Whether the footer is folded, for a viewer that is (or is not) short.
pub(super) fn kql_footer_collapsed(short: bool) -> bool {
    match KQL_FOOTER_CHOICE.with(std::cell::Cell::get) {
        FOOTER_COLLAPSED => true,
        FOOTER_EXPANDED => false,
        _ => short,
    }
}

fn set_kql_footer_collapsed(collapsed: bool) {
    KQL_FOOTER_CHOICE.with(|choice| {
        choice.set(if collapsed {
            FOOTER_COLLAPSED
        } else {
            FOOTER_EXPANDED
        })
    });
}

/// Whether a viewer this tall (laid-out px, 0 before the first frame) is too
/// short for the unfolded footer beside a useful tree: the toolbar, path bar
/// and full footer take about 300 px, and the tree or census should keep six
/// rows on top of that.
fn viewer_is_short(height: f32) -> bool {
    height < Theme::scaled(300.0) + Theme::row_height() * 6.0
}

/// Events the viewer raises for its host (the Cell Details panel).
pub enum StructuredDataViewerEvent {
    /// Insert generated KQL at the cursor of the owning tab's editor.
    InsertText(String),
    /// Run the schema census over the column's loaded rows (the Census
    /// view was opened).
    CensusRequested,
}

/// Where the census stands.
pub(crate) enum CensusState {
    Hidden,
    Running,
    Ready(Arc<Census>),
}

/// Explorer state, present when the host enabled it for a JSON cell.
pub(crate) struct ExplorerState {
    /// Result column the value came from (the KQL base column).
    column: String,
    /// Whether the Generate KQL footer is offered.
    kql: bool,
    value: Arc<Value>,
    /// Focused viewer path; may hold `[*]` (a census path) or name a path
    /// missing from this value.
    pub(super) focused: Option<String>,
    /// A focus change waiting to scroll its tree row into view.
    pub(super) scroll_to_focus: bool,
    mode: KqlMode,
    all_elements: bool,
    alias: String,
    where_value: String,
    /// The prefill when it is only the start of a long string: while the
    /// value box still holds it, the stage matches by prefix.
    where_prefix: Option<String>,
    cast: Option<Cast>,
    alias_input: Entity<InputState>,
    value_input: Entity<InputState>,
    cast_select: Entity<SelectState<Vec<String>>>,
    census: CensusState,
    /// The sensitive-looking key behind the last copied value.
    copy_warning: Option<String>,
    _subscriptions: Vec<Subscription>,
}

/// Most characters of the generated stage the preview box shows.
const PREVIEW_MAX_CHARS: usize = 600;

/// The key that inserts the generated stage while the tree has focus.
const INSERT_SHORTCUT: &str = "Enter";
/// The chord that copies the generated stage while the tree has focus.
const COPY_KQL_SHORTCUT: &str = if cfg!(target_os = "macos") {
    "\u{2318}\u{21e7}C"
} else {
    "Ctrl+Shift+C"
};

/// One line on what a Generate KQL mode writes (the mode segment's tooltip).
fn mode_tooltip(mode: KqlMode) -> String {
    crate::localization::text(match mode {
        KqlMode::Extend => "results.structured_data.explorer.mode_extend_tooltip",
        KqlMode::Where => "results.structured_data.explorer.mode_where_tooltip",
        KqlMode::MvExpand => "results.structured_data.explorer.mode_mv_expand_tooltip",
        KqlMode::BagUnpack => "results.structured_data.explorer.mode_bag_unpack_tooltip",
        KqlMode::BagKeys => "results.structured_data.explorer.mode_bag_keys_tooltip",
    })
}

impl ExplorerState {
    /// Whether this is a Kusto column (the Generate KQL footer is offered).
    pub(super) fn is_kql(&self) -> bool {
        self.kql
    }
}

fn cast_labels() -> Vec<String> {
    std::iter::once(crate::localization::text(
        "results.structured_data.explorer.cast_none",
    ))
    .chain(CASTS.iter().map(|c| c.function().to_string()))
    .collect()
}

impl StructuredDataViewer {
    /// Turn on the explorer for this JSON value: breadcrumb, census and,
    /// when `kql` is set, the Generate KQL footer for `column`. Does nothing
    /// unless the value parses as JSON.
    pub fn enable_explorer(
        &mut self,
        raw_text: &str,
        column: &str,
        kql: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.kind != crate::structured_data::StructuredDataKind::Json || self.tree.is_none() {
            return;
        }
        // The viewer parsed this text to build its tree: share that value
        // instead of parsing a multi-megabyte document a second time.
        let value = match self.parsed_json.take() {
            Some(value) => value,
            None => match serde_json::from_str::<Value>(raw_text.trim()) {
                Ok(value) => Arc::new(value),
                Err(_) => return,
            },
        };
        let alias_input = cx.new(|cx| InputState::new(window, cx));
        let value_input = cx.new(|cx| InputState::new(window, cx));
        let cast_select = cx.new(|cx| {
            let labels = crate::localization::select_labels(window, cx, cast_labels);
            SelectState::new(labels, Some(gpui_component::IndexPath::new(0)), window, cx)
        });
        let subscriptions = vec![
            cx.subscribe_in(
                &alias_input,
                window,
                |this: &mut Self, state, event: &InputEvent, _window, cx| {
                    if let (InputEvent::Change, Some(ex)) = (event, this.explorer.as_mut()) {
                        ex.alias = state.read(cx).value().to_string();
                        cx.notify();
                    }
                },
            ),
            cx.subscribe_in(
                &value_input,
                window,
                |this: &mut Self, state, event: &InputEvent, _window, cx| {
                    if let (InputEvent::Change, Some(ex)) = (event, this.explorer.as_mut()) {
                        ex.where_value = state.read(cx).value().to_string();
                        cx.notify();
                    }
                },
            ),
            cx.subscribe_in(
                &cast_select,
                window,
                |this: &mut Self, select, _event: &SelectEvent<Vec<String>>, _window, cx| {
                    let row = select.read(cx).selected_index(cx).map(|i| i.row);
                    if let Some(ex) = this.explorer.as_mut() {
                        ex.cast = row
                            .and_then(|r| r.checked_sub(1))
                            .and_then(|i| CASTS.get(i).copied());
                        cx.notify();
                    }
                },
            ),
        ];
        self.explorer = Some(ExplorerState {
            column: column.to_string(),
            kql,
            value,
            focused: None,
            scroll_to_focus: false,
            mode: KqlMode::Extend,
            all_elements: false,
            alias: String::new(),
            where_value: String::new(),
            where_prefix: None,
            cast: None,
            alias_input,
            value_input,
            cast_select,
            census: CensusState::Hidden,
            copy_warning: None,
            _subscriptions: subscriptions,
        });
        cx.notify();
    }

    /// The KQL accessor for a tree row's viewer path when the explorer is on
    /// a Kusto column; `None` elsewhere, where the JSONPath is copied.
    pub(super) fn kql_copy_path(&self, viewer_path: &str) -> Option<String> {
        let ex = self.explorer.as_ref().filter(|ex| ex.kql)?;
        let segments = parse_viewer_path(viewer_path)?;
        sqlly_lang::kql::json_path::to_kql_access(&ex.column, &segments).ok()
    }

    /// Whether the explorer applies to this value: the auto-detected JSON
    /// tree, whatever view is showing.
    pub(super) fn explorer_available(&self) -> bool {
        self.explorer.is_some()
            && self.kind == crate::structured_data::StructuredDataKind::Json
            && self.format == crate::structured_data::ValueFormat::Auto
            && self.tree.is_some()
    }

    /// Whether the explorer chrome (path bar, Generate KQL footer) applies
    /// to what is shown now: the JSON tree or its census.
    pub(super) fn explorer_active(&self) -> bool {
        self.explorer_available()
            && matches!(
                self.mode,
                super::ViewerMode::Tree | super::ViewerMode::Census
            )
    }

    /// Ask the host for a census of the loaded rows, unless one is already
    /// running or done.
    pub(super) fn request_census(&mut self, cx: &mut Context<Self>) {
        if let Some(ex) = self.explorer.as_mut()
            && matches!(ex.census, CensusState::Hidden)
        {
            ex.census = CensusState::Running;
            cx.emit(StructuredDataViewerEvent::CensusRequested);
            cx.notify();
        }
    }

    /// Hand the viewer a finished census.
    pub fn set_census(&mut self, census: Census, cx: &mut Context<Self>) {
        if let Some(ex) = self.explorer.as_mut() {
            ex.census = CensusState::Ready(Arc::new(census));
            cx.notify();
        }
    }

    /// The tree path the focused node shows at (`[*]` → `[0]`).
    pub(super) fn focused_tree_path(&self) -> Option<String> {
        let ex = self.explorer.as_ref()?;
        let focused = ex.focused.as_ref()?;
        Some(
            parse_viewer_path(focused)
                .map(|s| tree_path_for(&s))
                .unwrap_or_else(|| focused.clone()),
        )
    }

    /// Focus `path`: expand its ancestors, reset the footer for the node
    /// and scroll it into view. A click also takes keyboard focus, so the
    /// arrow keys carry on from the clicked node.
    pub(super) fn focus_path(&mut self, path: String, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.tree_focus, cx);
        self.focus_node(path, true, window, cx);
    }

    /// [`Self::focus_path`] without taking keyboard focus; `clear_search`
    /// drops a tree search so the node shows in context (a keyboard move
    /// within the search results keeps it).
    pub(super) fn focus_node(
        &mut self,
        path: String,
        clear_search: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ex) = self.explorer.as_mut() else {
            return;
        };
        let segments = parse_viewer_path(&path).unwrap_or_default();
        let node_value = value_at(&ex.value, &segments);
        let node_type = node_value.map(JsonType::of);
        if !ex.mode.applies_to(node_type) || ex.focused.is_none() {
            ex.mode = KqlMode::default_for(node_type);
        }
        ex.all_elements = false;
        ex.cast = default_cast(node_value);
        let cast_index = ex
            .cast
            .and_then(|cast| CASTS.iter().position(|c| *c == cast))
            .map_or(0, |i| i + 1);
        ex.copy_warning = None;
        ex.alias = alias_for(&segments);
        let (prefill, cut) = where_prefill(node_value).unwrap_or_default();
        ex.where_prefix = cut.then(|| prefill.clone());
        ex.where_value = prefill;
        let (alias, where_value) = (ex.alias.clone(), ex.where_value.clone());
        ex.alias_input
            .update(cx, |s, cx| s.set_value(alias, window, cx));
        ex.value_input
            .update(cx, |s, cx| s.set_value(where_value, window, cx));
        ex.cast_select.update(cx, |s, cx| {
            s.set_selected_index(Some(gpui_component::IndexPath::new(cast_index)), window, cx)
        });
        ex.focused = Some(path);
        ex.scroll_to_focus = true;
        // Open every ancestor so the focused row is on screen.
        let tree_path = tree_path_for(&segments);
        if let Some(tree_segments) = parse_viewer_path(&tree_path) {
            for end in 0..tree_segments.len() {
                let prefix = sqlly_lang::kql::json_path::to_viewer_path(&tree_segments[..end]);
                self.collapsed.remove(&prefix);
            }
        }
        // A search hides the rest of the tree; show the focused node in
        // context instead.
        if clear_search && !self.search.is_empty() {
            self.search.clear();
            self.search_input
                .update(cx, |s, cx| s.set_value(String::new(), window, cx));
        }
        cx.notify();
    }

    /// Tick or clear "All elements". An alias the user has not edited
    /// follows the path it now names (`items_2_name` → `items_name`).
    pub(super) fn set_all_elements(
        &mut self,
        on: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ex) = self.explorer.as_mut() else {
            return;
        };
        let before = Self::footer_target(ex).map(|(segs, _, _)| alias_for(&segs));
        ex.all_elements = on;
        let after = Self::footer_target(ex).map(|(segs, _, _)| alias_for(&segs));
        if let (Some(before), Some(after)) = (before, after)
            && ex.alias == before
        {
            ex.alias = after.clone();
            ex.alias_input
                .update(cx, |s, cx| s.set_value(after, window, cx));
        }
        cx.notify();
    }

    /// The census paths in list order (empty until the census is ready).
    pub(super) fn census_paths(&self) -> Vec<String> {
        match self.explorer.as_ref().map(|ex| &ex.census) {
            Some(CensusState::Ready(census)) => {
                census.paths.iter().map(|p| p.path.clone()).collect()
            }
            _ => Vec::new(),
        }
    }

    /// The stage the footer would generate now, when it can generate one.
    fn footer_kql(&self) -> Option<(String, bool, Option<String>)> {
        let ex = self.explorer.as_ref().filter(|ex| ex.kql)?;
        let kql = Self::generated_kql(ex)?.ok()?;
        Some((kql, ex.mode == KqlMode::Where, ex.focused.clone()))
    }

    /// Insert at cursor (the footer button and Enter). Returns whether a
    /// stage was sent.
    pub(super) fn insert_generated_kql(&mut self, cx: &mut Context<Self>) -> bool {
        let Some((kql, where_mode, focused)) = self.footer_kql() else {
            return false;
        };
        if where_mode && let Some(path) = focused {
            self.note_value_copied(&path, cx);
        }
        cx.emit(StructuredDataViewerEvent::InsertText(kql));
        true
    }

    /// Copy KQL (the footer button and Ctrl+Shift+C / ⌘⇧C). Returns whether
    /// a stage was copied.
    pub(super) fn copy_generated_kql(&mut self, cx: &mut Context<Self>) -> bool {
        let Some((kql, where_mode, focused)) = self.footer_kql() else {
            return false;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(kql));
        if where_mode && let Some(path) = focused {
            self.note_value_copied(&path, cx);
        }
        true
    }

    /// Note a copied value: warn when it sits under a sensitive-looking key.
    pub(super) fn note_value_copied(&mut self, path: &str, cx: &mut Context<Self>) {
        let Some(ex) = self.explorer.as_mut() else {
            return;
        };
        let segments = parse_viewer_path(path).unwrap_or_default();
        ex.copy_warning = je::sensitive_key(&segments, value_at(&ex.value, &segments));
        cx.notify();
    }

    /// The segments the footer generates for (with `[*]` when "All
    /// elements" is ticked), and the focused node's type.
    fn footer_target(ex: &ExplorerState) -> Option<(Vec<Segment>, Option<JsonType>, bool)> {
        let segments = parse_viewer_path(ex.focused.as_ref()?)?;
        let node_type = value_at(&ex.value, &segments).map(JsonType::of);
        let can_expand =
            all_elements_variant(&segments).is_some() && !segments.contains(&Segment::AllElements);
        let segments = if ex.all_elements && can_expand {
            all_elements_variant(&segments).unwrap_or(segments)
        } else {
            segments
        };
        Some((segments, node_type, can_expand))
    }

    /// Whether the value box still holds the cut start of a long string
    /// (an edit makes it the user's own value, compared with `==`).
    fn where_is_prefix(ex: &ExplorerState) -> bool {
        ex.mode == KqlMode::Where && ex.where_prefix.as_deref() == Some(ex.where_value.as_str())
    }

    /// Scroll the census list so row `index` is on screen. The list paints
    /// a window of its rows, so this sets the offset from the row height
    /// rather than asking for a child that may not be built.
    pub(super) fn scroll_census_row_into_view(&self, index: usize) {
        let row_h = Theme::row_height();
        let viewport_h = f32::from(self.census_scroll.bounds().size.height);
        let top = index as f32 * row_h;
        let current = -f32::from(self.census_scroll.offset().y);
        let y = if top < current {
            top
        } else if top + row_h > current + viewport_h {
            (top + row_h - viewport_h).max(0.0)
        } else {
            return;
        };
        self.census_scroll.set_offset(gpui::point(px(0.0), px(-y)));
    }

    fn generated_kql(ex: &ExplorerState) -> Option<Result<String, PathError>> {
        let (segments, node_type, _) = Self::footer_target(ex)?;
        let req = KqlRequest {
            column: &ex.column,
            segments: &segments,
            mode: ex.mode,
            node_type,
            alias: &ex.alias,
            cast: ex.cast,
            value: &ex.where_value,
            value_is_prefix: Self::where_is_prefix(ex),
        };
        Some(je::generate(&req))
    }

    /// The breadcrumb bar under the toolbar: the focused path (each segment
    /// refocuses), its type, and the Schema census action.
    pub(super) fn render_breadcrumb_bar(&self, cx: &mut Context<Self>) -> gpui::Div {
        let s = Theme::scaled;
        let ex = self.explorer.as_ref();
        let mono = Theme::editor_font_family();
        let mut left = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(s(8.0)))
            .flex_1()
            .min_w_0()
            .overflow_hidden();
        match ex.and_then(|ex| ex.focused.clone()) {
            Some(focused) => {
                let this = cx.entity();
                let items: Vec<BreadcrumbItem> = breadcrumb(&focused)
                    .into_iter()
                    .map(|crumb| {
                        let this = this.clone();
                        let path = crumb.path.clone();
                        BreadcrumbItem::new(crumb.label).on_click(move |_, window, app| {
                            let path = path.clone();
                            this.update(app, |viewer, cx| viewer.focus_path(path, window, cx));
                        })
                    })
                    .collect();
                left = left.child(
                    div()
                        .id("sd-explorer-breadcrumb")
                        .min_w_0()
                        .overflow_hidden()
                        .child(
                            Breadcrumb::new()
                                .font_family(mono.clone())
                                .text_size(px(Theme::font_size_ratio(0.92)))
                                .children(items),
                        ),
                );
                let node_type = ex.and_then(|ex| {
                    parse_viewer_path(&focused)
                        .and_then(|segs| value_at(&ex.value, &segs).map(JsonType::of))
                });
                let badge = match node_type {
                    Some(t) => format!("{} {}", t.glyph(), t.badge()),
                    None => {
                        crate::localization::text("results.structured_data.explorer.missing_badge")
                    }
                };
                left = left.child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(Theme::font_size_ratio(0.85)))
                        .text_color(Theme::text_dim())
                        .child(badge),
                );
            }
            None => {
                left = left.child(
                    div()
                        .truncate()
                        .text_size(px(Theme::font_size_ratio(0.92)))
                        .text_color(Theme::text_dim())
                        .child(crate::localization::text(
                            "results.structured_data.explorer.focus_hint",
                        )),
                );
            }
        }
        let mut bar = div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .w_full()
            .px(px(s(16.0)))
            .py(px(s(4.0)))
            .gap(px(s(2.0)))
            .border_b(px(1.0))
            .border_color(Theme::border())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(s(8.0)))
                    .w_full()
                    .child(left),
            );
        // One line at most, cut with an ellipsis (the whole sentence on
        // hover): a wrapping warning grew the bar and squeezed the census
        // and the Generate KQL footer below it.
        if let Some(key) = ex.and_then(|ex| ex.copy_warning.clone()) {
            let warning = crate::localization::format(
                "results.structured_data.explorer.sensitive_warning",
                &[("key_name", &key)],
            );
            bar = bar.child(
                div()
                    .id("sd-explorer-copy-warning")
                    .flex()
                    .flex_row()
                    .gap(px(s(4.0)))
                    .min_w_0()
                    .text_size(px(Theme::font_size_ratio(0.85)))
                    .text_color(Theme::text_dim())
                    .app_tooltip_wrapping(warning.clone())
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(Theme::warning())
                            .child("\u{26a0}"),
                    )
                    .child(div().min_w_0().truncate().child(warning)),
            );
        }
        bar
    }

    /// The Census view: every key path in this column across the loaded
    /// rows (presence, nulls, types, array lengths). Clicking a path focuses
    /// it for the Generate KQL footer.
    pub(super) fn render_census(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let s = Theme::scaled;
        let small = px(Theme::font_size_ratio(0.85));
        let mono = Theme::editor_font_family();
        let mut section = div()
            .id("sd-census")
            .track_focus(&self.tree_focus)
            .on_key_down(cx.listener(Self::on_explorer_key))
            .flex()
            .flex_col()
            .flex_1()
            // The footer is capped at half the viewer and folds to its
            // heading when short, so the census always keeps the rest; its
            // list scrolls inside.
            .min_h_0()
            .overflow_hidden()
            .w_full()
            .bg(Theme::bg())
            .py(px(s(6.0)));
        let Some(ex) = self.explorer.as_ref() else {
            return section.into_any_element();
        };
        let header_text = match &ex.census {
            CensusState::Hidden | CensusState::Running => {
                crate::localization::text("results.structured_data.explorer.census_running")
            }
            CensusState::Ready(c) => crate::localization::format(
                "results.structured_data.explorer.census_sampled",
                &[("row_count", &c.rows_sampled.to_string())],
            ),
        };
        section = section.child(
            div()
                .flex_shrink_0()
                .px(px(s(16.0)))
                .py(px(s(2.0)))
                .truncate()
                .text_size(small)
                .text_color(Theme::text_dim())
                .child(header_text),
        );
        let CensusState::Ready(census) = &ex.census else {
            return section.into_any_element();
        };
        let mut notes = Vec::new();
        if census.rows_invalid > 0 {
            notes.push(crate::localization::format(
                "results.structured_data.explorer.census_invalid",
                &[("row_count", &census.rows_invalid.to_string())],
            ));
        }
        if census.paths_dropped > 0 {
            notes.push(crate::localization::format(
                "results.structured_data.explorer.census_paths_dropped",
                &[("path_count", &census.paths_dropped.to_string())],
            ));
        }
        if census.rows_parsed == 0 {
            notes.push(crate::localization::text(
                "results.structured_data.explorer.census_empty",
            ));
        }
        for note in notes {
            section = section.child(
                div()
                    .flex_shrink_0()
                    .px(px(s(16.0)))
                    .text_size(small)
                    .text_color(Theme::text_dim())
                    .child(note),
            );
        }
        // Path takes the room that is left (never below a readable floor,
        // cut in the middle); the counts are fixed and narrow, Types gives
        // way first, and Array length is only there when some path held an
        // array. Fixed columns used to add up wider than a docked panel and
        // squeezed the Path cell to nothing.
        let col_header = |key: &str| {
            div()
                .truncate()
                .text_size(small)
                .text_color(Theme::text_dim())
                .child(crate::localization::text(key))
        };
        let path_min_w = px(s(96.0));
        let pct_w = px(s(48.0));
        let null_w = px(s(44.0));
        let len_w = px(s(56.0));
        let types_w = px(s(110.0));
        let types_min_w = px(s(48.0));
        let show_len = census.any_arrays();
        section = section.child(
            div()
                .flex()
                .flex_row()
                .flex_shrink_0()
                .gap(px(s(8.0)))
                .px(px(s(16.0)))
                .py(px(s(2.0)))
                .border_b(px(1.0))
                .border_color(Theme::border())
                .child(
                    col_header("results.structured_data.explorer.census_col_path")
                        .flex_1()
                        .min_w(path_min_w),
                )
                .child(
                    col_header("results.structured_data.explorer.census_col_present")
                        .w(pct_w)
                        .flex_shrink_0()
                        .text_right(),
                )
                .child(
                    col_header("results.structured_data.explorer.census_col_null")
                        .w(null_w)
                        .flex_shrink_0()
                        .text_right(),
                )
                .child(
                    col_header("results.structured_data.explorer.census_col_types")
                        .w(types_w)
                        .min_w(types_min_w),
                )
                .when(show_len, |d| {
                    d.child(
                        col_header("results.structured_data.explorer.census_col_array_length")
                            .w(len_w)
                            .flex_shrink_0()
                            .text_right(),
                    )
                }),
        );
        let focused = ex.focused.clone();
        // Only the rows in view are built: a census holds up to
        // `CENSUS_MAX_PATHS` paths, and each row is eight elements that
        // every keystroke in the footer would otherwise lay out again.
        let row_h = Theme::row_height();
        let row_count = census.paths.len();
        let (win_start, win_end) = super::tree_window_bounds(
            f32::from(self.census_scroll.bounds().size.height),
            f32::from(self.census_scroll.offset().y),
            row_h,
            row_count,
        );
        let rows = census.paths[win_start..win_end]
            .iter()
            .enumerate()
            .map(|(j, p)| {
                let i = win_start + j;
                let path = p.path.clone();
                let label = p.label().to_string();
                let selected = focused.as_deref() == Some(p.path.as_str());
                let dim = Theme::selection_fg(selected, Theme::text_dim());
                let mut types = div()
                    .w(types_w)
                    .min_w(types_min_w)
                    .flex()
                    .flex_row()
                    .gap(px(s(6.0)))
                    .overflow_hidden()
                    .text_color(dim);
                if p.is_mixed() {
                    types = types.child(
                        div()
                            .flex_shrink_0()
                            .text_color(Theme::warning())
                            .child("\u{26a0}"),
                    );
                }
                types = types.child(
                    div().min_w_0().truncate().child(
                        p.types
                            .iter()
                            .copied()
                            .collect::<Vec<_>>()
                            .join(" \u{00b7} "),
                    ),
                );
                div()
                    .id(SharedString::from(format!("sd-census-row-{i}")))
                    .flex()
                    .flex_row()
                    .items_center()
                    .flex_shrink_0()
                    .gap(px(s(8.0)))
                    .px(px(s(16.0)))
                    .h(px(row_h))
                    .text_size(small)
                    .cursor_pointer()
                    .when(selected, |d| d.bg(Theme::selection_fill()))
                    .when(!selected, |d| d.hover(|st| st.bg(Theme::row_hover())))
                    .child(
                        div()
                            .id(SharedString::from(format!("sd-census-path-{i}")))
                            .debug_selector(move || format!("sd-census-path-{i}"))
                            .flex_1()
                            .min_w(path_min_w)
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis_middle()
                            .font_family(mono.clone())
                            .text_color(Theme::selection_fg(selected, Theme::text()))
                            .app_tooltip_text(label.clone())
                            .child(label),
                    )
                    .child(
                        div()
                            .w(pct_w)
                            .flex_shrink_0()
                            .text_right()
                            .font_family(mono.clone())
                            .text_color(Theme::selection_fg(selected, Theme::text()))
                            .child(p.present_cell(census.rows_parsed)),
                    )
                    .child(
                        div()
                            .w(null_w)
                            .flex_shrink_0()
                            .text_right()
                            .font_family(mono.clone())
                            .text_color(dim)
                            .child(p.null_cell(census.rows_parsed)),
                    )
                    .child(types)
                    .when(show_len, |d| {
                        d.child(
                            div()
                                .w(len_w)
                                .flex_shrink_0()
                                .text_right()
                                .font_family(mono.clone())
                                .text_color(dim)
                                .child(p.array_len_cell()),
                        )
                    })
                    .on_click(cx.listener(move |this: &mut Self, _event, window, cx| {
                        this.focus_path(path.clone(), window, cx);
                    }))
            });
        // The list scrolls inside whatever height the section gets; the
        // section clips, so rows never paint under the Generate KQL footer.
        section
            .child(
                div()
                    .id("sd-census-list")
                    .debug_selector(|| "sd-census-list".to_string())
                    .track_scroll(&self.census_scroll)
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .pb(px(s(4.0)))
                    .when(win_start > 0, |d| {
                        d.child(div().flex_shrink_0().h(px(row_h * win_start as f32)))
                    })
                    .children(rows)
                    .when(win_end < row_count, |d| {
                        d.child(
                            div()
                                .flex_shrink_0()
                                .h(px(row_h * (row_count - win_end) as f32)),
                        )
                    }),
            )
            .into_any_element()
    }

    /// Whether the footer is folded in this viewer now.
    pub(super) fn kql_footer_folded(&self) -> bool {
        kql_footer_collapsed(viewer_is_short(self.viewer_height.get()))
    }

    fn toggle_kql_footer(&mut self, cx: &mut Context<Self>) {
        set_kql_footer_collapsed(!self.kql_footer_folded());
        cx.notify();
    }

    /// The footer's header: a disclosure button that folds the footer
    /// (remembered for the session), then whatever the caller adds.
    fn kql_footer_header(&self, collapsed: bool, cx: &mut Context<Self>) -> gpui::Div {
        let s = Theme::scaled;
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(s(10.0)))
            .child(
                Button::new("sd-explorer-generate-toggle")
                    .ghost()
                    .small()
                    .icon(if collapsed {
                        IconName::ChevronRight
                    } else {
                        IconName::ChevronDown
                    })
                    .label(crate::localization::text(
                        "results.structured_data.explorer.generate_heading",
                    ))
                    .on_click(cx.listener(|this: &mut Self, _event, _window, cx| {
                        this.toggle_kql_footer(cx);
                    })),
            )
    }

    /// The Generate KQL footer for the focused node.
    pub(super) fn render_kql_footer(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let s = Theme::scaled;
        let ex = self.explorer.as_ref()?;
        if !ex.kql {
            return None;
        }
        let small = px(Theme::font_size_ratio(0.85));
        let dim_label = |key: &str| {
            div()
                .flex_shrink_0()
                .text_size(small)
                .text_color(Theme::text_dim())
                .child(crate::localization::text(key))
        };
        let collapsed = self.kql_footer_folded();
        let header = self.kql_footer_header(collapsed, cx);
        // Never shrunk by the tree or census above (which scroll instead),
        // but capped at half the viewer: when the panel is short the middle
        // (modes, fields, preview) gives way and scrolls, while the heading
        // and Insert / Copy KQL stay pinned and in view. Folded, it is just
        // the heading row.
        let mut footer = div()
            .id("sd-explorer-footer")
            .debug_selector(|| "sd-explorer-footer".to_string())
            .flex()
            .flex_col()
            .flex_shrink_0()
            .max_h(gpui::relative(0.5))
            .overflow_hidden()
            .w_full()
            .gap(px(s(6.0)))
            .px(px(s(12.0)))
            .py(px(s(6.0)))
            .bg(Theme::bg())
            .border_t(px(1.0))
            .border_color(Theme::border());
        let header = header.flex_shrink_0();
        if collapsed {
            return Some(footer.child(header).into_any_element());
        }
        let Some((_, node_type, can_expand)) = Self::footer_target(ex) else {
            return Some(
                footer
                    .child(header)
                    .child(
                        div()
                            .px(px(s(4.0)))
                            .text_size(small)
                            .text_color(Theme::text_dim())
                            .child(crate::localization::text(
                                "results.structured_data.explorer.generate_hint",
                            )),
                    )
                    .into_any_element(),
            );
        };
        let this = cx.entity();
        // Only the modes that apply to the focused node: a disabled segment
        // looked the same as an unselected one, so users clicked dead ones.
        let modes: Vec<KqlMode> = KqlMode::ALL
            .into_iter()
            .filter(|m| m.applies_to(node_type))
            .collect();
        let selected = modes.iter().position(|m| *m == ex.mode).unwrap_or(0);
        let tab_modes = modes.clone();
        let tabs = crate::segmented::segmented_tabs(
            "sd-explorer-modes",
            modes
                .iter()
                .map(|m| crate::segmented::SegmentItem::new(m.label()).tooltip(mode_tooltip(*m))),
            selected,
            move |index, _window, app| {
                let Some(mode) = tab_modes.get(index).copied() else {
                    return;
                };
                this.update(app, |viewer, cx| {
                    if let Some(ex) = viewer.explorer.as_mut() {
                        ex.mode = mode;
                        cx.notify();
                    }
                });
            },
        );
        // The modes get a full-width line of their own: beside the heading,
        // bag_unpack and bag_keys ran past a narrow panel's edge.
        let mut top = header;
        if can_expand {
            top = top.child(
                Checkbox::new("sd-explorer-all-elements")
                    .small()
                    .label(crate::localization::text(
                        "results.structured_data.explorer.all_elements",
                    ))
                    .checked(ex.all_elements)
                    .on_click(cx.listener(|this: &mut Self, checked: &bool, window, cx| {
                        this.set_all_elements(*checked, window, cx);
                    })),
            );
        }
        let where_mode = ex.mode == KqlMode::Where;
        let mut fields = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(s(8.0)))
            .px(px(s(4.0)));
        if ex.mode != KqlMode::BagUnpack {
            if where_mode {
                if node_type != Some(JsonType::Null) {
                    fields = fields
                        .child(dim_label("results.structured_data.explorer.value_label"))
                        .child(
                            div()
                                .w(px(s(160.0)))
                                .child(Input::new(&ex.value_input).small()),
                        );
                }
            } else {
                fields = fields
                    .child(dim_label("results.structured_data.explorer.alias_label"))
                    .child(
                        div()
                            .w(px(s(160.0)))
                            .child(Input::new(&ex.alias_input).small()),
                    );
            }
            if ex.mode != KqlMode::BagKeys && !(where_mode && node_type == Some(JsonType::Null)) {
                fields = fields
                    .child(dim_label("results.structured_data.explorer.cast_label"))
                    .child(
                        div()
                            .w(px(s(130.0)))
                            .child(Select::new(&ex.cast_select).small()),
                    );
            }
        }
        let generated = Self::generated_kql(ex);
        // A failure says why and what works instead.
        let (preview_text, preview_ok) = match &generated {
            Some(Ok(text)) => (text.clone(), true),
            Some(Err(PathError::MissingValue)) => (
                crate::localization::text("results.structured_data.explorer.error_missing_value"),
                false,
            ),
            Some(Err(PathError::EmptyColumn)) => (
                crate::localization::text("results.structured_data.explorer.error_unnamed_column"),
                false,
            ),
            Some(Err(PathError::AllElementsNeedsExpand)) => (
                crate::localization::text("results.structured_data.explorer.error_all_elements"),
                false,
            ),
            None => (
                crate::localization::text("results.structured_data.explorer.error_unavailable"),
                false,
            ),
        };
        // The box shows a readable excerpt; Insert and Copy use the whole
        // stage. A pasted megabyte must not be laid out on every frame.
        let preview_text = je::display_excerpt(&preview_text, PREVIEW_MAX_CHARS).into_owned();
        let prefix_note = (preview_ok && Self::where_is_prefix(ex)).then(|| {
            div()
                .debug_selector(|| "sd-explorer-prefix-note".to_string())
                .px(px(s(4.0)))
                .text_size(px(Theme::font_size_ratio(0.85)))
                .text_color(Theme::text_dim())
                .child(crate::localization::text(
                    "results.structured_data.explorer.value_truncated",
                ))
        });
        let preview = div()
            .id("sd-explorer-preview")
            .mx(px(s(4.0)))
            .px(px(s(8.0)))
            .py(px(s(6.0)))
            .rounded(px(s(4.0)))
            .border_1()
            .border_color(Theme::border())
            .bg(Theme::input_bg())
            .text_size(px(Theme::font_size_ratio(0.92)))
            .when(preview_ok, |d| {
                d.font_family(Theme::editor_font_family())
                    .text_color(Theme::text())
            })
            .when(!preview_ok, |d| d.text_color(Theme::text_dim()))
            .child(preview_text);
        let ready = matches!(generated, Some(Ok(_)));
        // The shortcuts are named in the tooltips: Enter and Ctrl+Shift+C
        // work while the tree or census has keyboard focus.
        let actions = div()
            .debug_selector(|| "sd-explorer-actions".to_string())
            .flex()
            .flex_row()
            .flex_wrap()
            .flex_shrink_0()
            .items_center()
            .gap(px(s(6.0)))
            .px(px(s(4.0)))
            .child(
                Button::new("sd-explorer-insert")
                    .outline()
                    .small()
                    .label(crate::localization::text(
                        "results.structured_data.explorer.insert_button",
                    ))
                    .app_tooltip_text(crate::localization::format(
                        "results.structured_data.explorer.insert_tooltip",
                        &[("shortcut", INSERT_SHORTCUT)],
                    ))
                    .disabled(!ready)
                    .on_click(cx.listener(|this: &mut Self, _event, _window, cx| {
                        this.insert_generated_kql(cx);
                    })),
            )
            .child(
                Button::new("sd-explorer-copy")
                    .outline()
                    .small()
                    .label(crate::localization::text(
                        "results.structured_data.explorer.copy_button",
                    ))
                    .app_tooltip_text(crate::localization::format(
                        "results.structured_data.explorer.copy_tooltip",
                        &[("shortcut", COPY_KQL_SHORTCUT)],
                    ))
                    .disabled(!ready)
                    .on_click(cx.listener(|this: &mut Self, _event, _window, cx| {
                        this.copy_generated_kql(cx);
                    })),
            );
        let mut middle = div()
            .id("sd-explorer-footer-body")
            .flex()
            .flex_col()
            .flex_shrink(1.0)
            .min_h_0()
            .overflow_y_scroll()
            .gap(px(s(6.0)))
            .child(div().px(px(s(4.0))).child(tabs));
        if ex.mode != KqlMode::BagUnpack {
            middle = middle.child(fields);
        }
        middle = middle.child(preview).children(prefix_note);
        footer = footer.child(top).child(middle).child(actions);
        Some(footer.into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::structured_data::StructuredDataKind;
    use crate::structured_data::{
        AUTO_EXPAND_NODE_LIMIT, MAX_TREE_DEPTH, build_tree, default_collapsed, tree_node_count,
    };

    fn init(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
    }

    const PAYLOAD: &str = r#"{"a":{"b":[1,2,{"c d":"x"}]},"n":null,"password":"hunter2"}"#;

    #[gpui::test]
    fn focusing_a_node_fills_the_footer_and_inserts_kql(cx: &mut gpui::TestAppContext) {
        init(cx);
        let (viewer, cx) = cx.add_window_view(|window, cx| {
            let mut viewer = StructuredDataViewer::new("Payload", PAYLOAD, window, cx).embedded();
            viewer.enable_explorer(PAYLOAD, "Payload", true, window, cx);
            viewer
        });
        let inserted: std::rc::Rc<std::cell::RefCell<Vec<String>>> = Default::default();
        let sink = inserted.clone();
        let census_asked = std::rc::Rc::new(std::cell::Cell::new(false));
        let asked = census_asked.clone();
        cx.update(|_, cx| {
            cx.subscribe(
                &viewer,
                move |_, event: &StructuredDataViewerEvent, _| match event {
                    StructuredDataViewerEvent::InsertText(t) => sink.borrow_mut().push(t.clone()),
                    StructuredDataViewerEvent::CensusRequested => asked.set(true),
                },
            )
            .detach();
        });
        viewer.update_in(cx, |v, window, cx| {
            assert!(v.explorer_active());
            v.focus_path(r#"$.a.b[2]["c d"]"#.to_string(), window, cx);
        });
        cx.run_until_parked();
        viewer.update_in(cx, |v, window, cx| {
            let ex = v.explorer.as_ref().unwrap();
            assert_eq!(ex.alias, "a_b_2_c_d", "alias prefilled from the path");
            assert_eq!(ex.where_value, "x", "where value prefilled from the node");
            assert_eq!(
                StructuredDataViewer::generated_kql(ex).unwrap().unwrap(),
                "| extend a_b_2_c_d = tostring(Payload.a.b[2]['c d'])",
                "a string node starts with the tostring cast"
            );
            assert_eq!(v.focused_tree_path().as_deref(), Some(r#"$.a.b[2]["c d"]"#));
            assert_eq!(
                v.kql_copy_path(r#"$.a.b[2]["c d"]"#).as_deref(),
                Some("Payload.a.b[2]['c d']"),
                "Copy Path gives the KQL accessor on a Kusto column"
            );
            // All elements swaps the clicked index for mv-expand.
            v.set_all_elements(true, window, cx);
            let ex = v.explorer.as_ref().unwrap();
            assert_eq!(ex.alias, "a_b_c_d", "an untouched alias follows the path");
            assert_eq!(
                StructuredDataViewer::generated_kql(ex).unwrap().unwrap(),
                "| mv-expand a_b_item = Payload.a.b\n| extend a_b_c_d = tostring(a_b_item['c d'])"
            );
            v.set_all_elements(false, window, cx);
            assert_eq!(v.explorer.as_ref().unwrap().alias, "a_b_2_c_d");
            v.explorer.as_mut().unwrap().mode = KqlMode::Where;
            let ex = v.explorer.as_ref().unwrap();
            let text = StructuredDataViewer::generated_kql(ex).unwrap().unwrap();
            assert_eq!(text, "| where tostring(Payload.a.b[2]['c d']) == 'x'");
            cx.emit(StructuredDataViewerEvent::InsertText(text));
            v.focus_path("$.n".to_string(), window, cx);
            let ex = v.explorer.as_ref().unwrap();
            assert_eq!(ex.mode, KqlMode::Where, "where still applies to null");
            assert_eq!(
                StructuredDataViewer::generated_kql(ex).unwrap().unwrap(),
                "| where isnull(Payload.n)"
            );
            v.focus_path("$.a".to_string(), window, cx);
            assert_eq!(
                v.explorer.as_ref().unwrap().mode,
                KqlMode::Extend,
                "where does not apply to an object, so focus falls back"
            );
            v.note_value_copied("$.password", cx);
            assert_eq!(
                v.explorer.as_ref().unwrap().copy_warning.as_deref(),
                Some("password")
            );
        });
        assert_eq!(inserted.borrow().len(), 1);
        assert!(!census_asked.get());
    }

    /// A long string is not copied whole into the value box or the query:
    /// the box holds its start and the stage matches by prefix until the
    /// user types their own value. The viewer's one parse feeds the
    /// explorer.
    #[gpui::test]
    fn a_long_string_node_filters_by_its_start(cx: &mut gpui::TestAppContext) {
        init(cx);
        let long = "a".repeat(je::WHERE_VALUE_MAX_BYTES * 3);
        let payload = format!(r#"{{"blob":"{long}","n":1}}"#);
        let (viewer, cx) = cx.add_window_view(|window, cx| {
            let mut viewer = StructuredDataViewer::new("Payload", &payload, window, cx).embedded();
            assert!(
                viewer.parsed_json.is_some(),
                "the constructor parsed the JSON"
            );
            viewer.enable_explorer(&payload, "Payload", true, window, cx);
            assert!(viewer.parsed_json.is_none(), "the explorer took that value");
            viewer
        });
        viewer.update_in(cx, |v, window, cx| {
            v.focus_path("$.blob".to_string(), window, cx);
        });
        cx.run_until_parked();
        viewer.update_in(cx, |v, _window, _cx| {
            v.explorer.as_mut().unwrap().mode = KqlMode::Where;
            let ex = v.explorer.as_ref().unwrap();
            assert_eq!(ex.where_value.len(), je::WHERE_VALUE_MAX_BYTES);
            let text = StructuredDataViewer::generated_kql(ex).unwrap().unwrap();
            assert!(
                text.starts_with("| where tostring(Payload.blob) startswith 'aaa"),
                "{}",
                &text[..60]
            );
            assert!(text.len() < je::WHERE_VALUE_MAX_BYTES + 100);
            // Their own value compares whole again.
            let ex = v.explorer.as_mut().unwrap();
            ex.where_value = "abc".to_string();
            assert_eq!(
                StructuredDataViewer::generated_kql(ex).unwrap().unwrap(),
                "| where tostring(Payload.blob) == 'abc'"
            );
        });
    }

    /// The census list builds only the rows in view, with spacers standing
    /// in for the rest, and the keyboard scrolls by row height.
    #[gpui::test]
    fn the_census_list_is_windowed(cx: &mut gpui::TestAppContext) {
        init(cx);
        let mut json = String::from("{");
        for i in 0..500 {
            if i > 0 {
                json.push(',');
            }
            json.push_str(&format!("\"k{i}\":{i}"));
        }
        json.push('}');
        let (viewer, cx) = cx.add_window_view(|window, cx| {
            let mut viewer = StructuredDataViewer::new("Payload", &json, window, cx).embedded();
            viewer.enable_explorer(&json, "Payload", true, window, cx);
            viewer
        });
        viewer.update(cx, |v, cx| {
            v.set_census(je::census([Some(json.as_str())]), cx);
            v.mode = super::super::ViewerMode::Census;
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("sd-census-path-0").is_some());
        assert!(
            cx.debug_bounds("sd-census-path-400").is_none(),
            "a row far below the viewport is not built"
        );
        viewer.update(cx, |v, cx| {
            v.scroll_census_row_into_view(400);
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("sd-census-path-400").is_some());
        assert!(cx.debug_bounds("sd-census-path-0").is_none());
    }

    /// The tree has a keyboard path: arrows move and fold, Enter inserts the
    /// generated stage and Ctrl+Shift+C (⌘⇧C) copies it.
    #[gpui::test]
    fn the_keyboard_walks_the_tree_and_inserts_kql(cx: &mut gpui::TestAppContext) {
        init(cx);
        let (viewer, cx) = cx.add_window_view(|window, cx| {
            let mut viewer = StructuredDataViewer::new("Payload", PAYLOAD, window, cx).embedded();
            viewer.enable_explorer(PAYLOAD, "Payload", true, window, cx);
            viewer
        });
        let inserted: std::rc::Rc<std::cell::RefCell<Vec<String>>> = Default::default();
        let sink = inserted.clone();
        cx.update(|_, cx| {
            cx.subscribe(&viewer, move |_, event: &StructuredDataViewerEvent, _| {
                if let StructuredDataViewerEvent::InsertText(t) = event {
                    sink.borrow_mut().push(t.clone());
                }
            })
            .detach();
        });
        viewer.update(cx, |v, _| {
            assert!(
                !v.format_picker_wanted(),
                "a Kusto dynamic cell has no format picker"
            );
        });
        cx.run_until_parked();
        viewer.update_in(cx, |v, window, cx| {
            v.focus_path("$.a".to_string(), window, cx)
        });
        cx.run_until_parked();
        let focused = |cx: &mut gpui::VisualTestContext| {
            viewer.update(cx, |v, _| v.focused_tree_path().unwrap_or_default())
        };

        cx.simulate_keystrokes("down");
        assert_eq!(focused(cx), "$.a.b");
        cx.simulate_keystrokes("left");
        assert_eq!(focused(cx), "$.a.b", "Left first folds an open branch");
        assert!(viewer.update(cx, |v, _| v.collapsed.contains("$.a.b")));
        cx.simulate_keystrokes("left");
        assert_eq!(focused(cx), "$.a", "then steps to the parent");
        cx.simulate_keystrokes("right");
        assert_eq!(focused(cx), "$.a.b", "Right on an open branch steps in");
        cx.simulate_keystrokes("right");
        assert!(
            viewer.update(cx, |v, _| !v.collapsed.contains("$.a.b")),
            "Right opens a folded branch"
        );

        let stage = viewer.update(cx, |v, _| {
            StructuredDataViewer::generated_kql(v.explorer.as_ref().unwrap())
                .unwrap()
                .unwrap()
        });
        // The mode carries over from $.a (extend still applies to an array).
        assert!(stage.starts_with("| extend "), "{stage}");
        cx.simulate_keystrokes("enter");
        assert_eq!(
            inserted.borrow().as_slice(),
            std::slice::from_ref(&stage),
            "Enter inserts the stage for the focused node"
        );
        let copy = if cfg!(target_os = "macos") {
            "cmd-shift-c"
        } else {
            "ctrl-shift-c"
        };
        cx.simulate_keystrokes(copy);
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some(stage)
        );
    }

    #[gpui::test]
    fn a_census_path_focuses_a_representative_entry(cx: &mut gpui::TestAppContext) {
        init(cx);
        let (viewer, cx) = cx.add_window_view(|window, cx| {
            let mut viewer = StructuredDataViewer::new("Payload", PAYLOAD, window, cx).embedded();
            viewer.enable_explorer(PAYLOAD, "Payload", false, window, cx);
            viewer
        });
        viewer.update_in(cx, |v, window, cx| {
            v.collapsed.insert("$.a".to_string());
            v.focus_path("$.a.b[*]".to_string(), window, cx);
            assert_eq!(v.focused_tree_path().as_deref(), Some("$.a.b[0]"));
            assert!(!v.collapsed.contains("$.a"), "ancestors open");
            let census = crate::json_explorer::census([Some(PAYLOAD), None]);
            v.set_census(census, cx);
            assert!(matches!(
                v.explorer.as_ref().unwrap().census,
                CensusState::Ready(_)
            ));
            v.focus_path("$.missing".to_string(), window, cx);
            let ex = v.explorer.as_ref().unwrap();
            assert_eq!(
                StructuredDataViewer::footer_target(ex).map(|(_, t, _)| t),
                Some(None),
                "a missing path has no type (not null)"
            );
        });
    }

    /// Census is a third view beside Tree and Raw: opening it asks for the
    /// census once, keeps the explorer chrome, and leaves the tree view
    /// alone; the Generate KQL footer folds for the whole session.
    #[gpui::test]
    fn census_is_a_view_and_the_footer_folds_for_the_session(cx: &mut gpui::TestAppContext) {
        init(cx);
        let (viewer, cx) = cx.add_window_view(|window, cx| {
            let mut viewer = StructuredDataViewer::new("Payload", PAYLOAD, window, cx).embedded();
            viewer.enable_explorer(PAYLOAD, "Payload", true, window, cx);
            viewer
        });
        let asked = std::rc::Rc::new(std::cell::Cell::new(0));
        let count = asked.clone();
        cx.update(|_, cx| {
            cx.subscribe(&viewer, move |_, event: &StructuredDataViewerEvent, _| {
                if matches!(event, StructuredDataViewerEvent::CensusRequested) {
                    count.set(count.get() + 1);
                }
            })
            .detach();
        });
        viewer.update_in(cx, |v, _window, cx| {
            assert!(v.explorer_available());
            v.set_mode(super::super::ViewerMode::Census, cx);
            assert!(v.explorer_active(), "path bar and footer stay");
            assert!(matches!(
                v.explorer.as_ref().unwrap().census,
                CensusState::Running
            ));
            v.set_mode(super::super::ViewerMode::Tree, cx);
            v.set_mode(super::super::ViewerMode::Census, cx);
            v.set_mode(super::super::ViewerMode::Raw, cx);
            assert!(!v.explorer_active(), "raw text has no explorer chrome");
        });
        cx.run_until_parked();
        assert_eq!(asked.get(), 1, "the census is asked for once");

        let before = viewer.read_with(cx, |v, _| v.kql_footer_folded());
        viewer.update(cx, |v, cx| v.toggle_kql_footer(cx));
        assert_eq!(viewer.read_with(cx, |v, _| v.kql_footer_folded()), !before);
        viewer.update(cx, |v, cx| v.toggle_kql_footer(cx));
        assert_eq!(viewer.read_with(cx, |v, _| v.kql_footer_folded()), before);
        KQL_FOOTER_CHOICE.with(|choice| choice.set(FOOTER_AUTO));
    }

    /// A viewer at a fixed size, the way the docked Cell Details panel
    /// hosts it.
    struct Host {
        viewer: Entity<StructuredDataViewer>,
        width: f32,
        height: f32,
    }

    impl gpui::Render for Host {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .debug_selector(|| "sd-host".to_string())
                .flex()
                .flex_col()
                .w(px(self.width))
                .h(px(self.height))
                .child(self.viewer.clone())
        }
    }

    fn host<'a>(
        cx: &'a mut gpui::TestAppContext,
        payload: &'static str,
        width: f32,
        height: f32,
    ) -> (
        Entity<StructuredDataViewer>,
        &'a mut gpui::VisualTestContext,
    ) {
        init(cx);
        let (host, cx) = cx.add_window_view(|window, cx| {
            let viewer = cx.new(|cx| {
                let mut viewer =
                    StructuredDataViewer::new("StormSummary", payload, window, cx).embedded();
                viewer.enable_explorer(payload, "StormSummary", true, window, cx);
                viewer
            });
            Host {
                viewer,
                width,
                height,
            }
        });
        cx.run_until_parked();
        let viewer = host.read_with(cx, |h, _| h.viewer.clone());
        (viewer, cx)
    }

    fn bounds(
        cx: &mut gpui::VisualTestContext,
        selector: &'static str,
    ) -> gpui::Bounds<gpui::Pixels> {
        cx.debug_bounds(selector)
            .unwrap_or_else(|| panic!("{selector} is laid out"))
    }

    const STORM: &str = r#"{"TotalDamages":6200000,"StartTime":"2007-09-20T21:57:00.0000000Z","EndTime":"2007-09-20T22:05:00.0000000Z","Details":{"Description":"A tornado touched down near the airport and moved northeast","Location":"FLORIDA"}}"#;

    /// At the default results height (not maximized) in a default-width
    /// panel, every census row names its path (the cell was blank), the
    /// list stops above the Generate KQL footer instead of painting under
    /// it, and the footer stays inside the panel.
    #[gpui::test]
    fn the_census_names_paths_and_never_runs_under_the_footer(cx: &mut gpui::TestAppContext) {
        let (viewer, cx) = host(cx, STORM, 360.0, 330.0);
        viewer.update_in(cx, |v, window, cx| {
            v.set_mode(super::super::ViewerMode::Census, cx);
            let census = crate::json_explorer::census(std::iter::repeat_n(Some(STORM), 50));
            v.set_census(census, cx);
            v.focus_path("$.TotalDamages".to_string(), window, cx);
        });
        cx.run_until_parked();
        let host = bounds(cx, "sd-host");
        let list = bounds(cx, "sd-census-list");
        let footer = bounds(cx, "sd-explorer-footer");
        assert!(
            list.bottom() <= footer.top() + gpui::px(0.5),
            "the census list ends above the footer: {list:?} vs {footer:?}"
        );
        assert!(
            footer.bottom() <= host.bottom() + gpui::px(0.5),
            "the footer stays inside the panel: {footer:?} vs {host:?}"
        );
        if let Some(actions) = cx.debug_bounds("sd-explorer-actions") {
            assert!(
                actions.bottom() <= host.bottom() + gpui::px(0.5),
                "Insert / Copy KQL are not cut off: {actions:?} vs {host:?}"
            );
        }
        let path = bounds(cx, "sd-census-path-1");
        assert!(
            f32::from(path.size.width) >= Theme::scaled(90.0),
            "the Path cell keeps a readable width: {path:?}"
        );
        assert!(path.right() <= host.right(), "{path:?}");
    }

    /// In Tree view the footer's buttons stay inside the panel at the
    /// default height (they were cut to a sliver at the bottom edge).
    #[gpui::test]
    fn the_tree_footer_keeps_its_buttons_in_view(cx: &mut gpui::TestAppContext) {
        let (viewer, cx) = host(cx, STORM, 360.0, 330.0);
        viewer.update_in(cx, |v, window, cx| {
            v.focus_path("$.StartTime".to_string(), window, cx);
        });
        cx.run_until_parked();
        let host = bounds(cx, "sd-host");
        let footer = bounds(cx, "sd-explorer-footer");
        assert!(
            footer.bottom() <= host.bottom() + gpui::px(0.5),
            "{footer:?} vs {host:?}"
        );
        if let Some(actions) = cx.debug_bounds("sd-explorer-actions") {
            assert!(
                actions.bottom() <= footer.bottom() + gpui::px(0.5),
                "{actions:?} vs {footer:?}"
            );
        }
    }

    /// At the default results height the footer folds to its heading row
    /// (still in view), so the tree keeps most of the panel; its chevron
    /// unfolds it with Insert / Copy KQL in view and the tree above it.
    #[gpui::test]
    fn a_short_viewer_folds_the_footer_and_keeps_the_tree(cx: &mut gpui::TestAppContext) {
        let (viewer, cx) = host(cx, STORM, 360.0, 330.0);
        viewer.update_in(cx, |v, window, cx| {
            v.focus_path("$.TotalDamages".to_string(), window, cx);
        });
        cx.run_until_parked();
        assert!(viewer.read_with(cx, |v, _| v.kql_footer_folded()));
        let host_b = bounds(cx, "sd-host");
        let footer = bounds(cx, "sd-explorer-footer");
        let tree = bounds(cx, "sd-tree-body");
        assert!(cx.debug_bounds("sd-explorer-actions").is_none());
        assert!(
            footer.bottom() <= host_b.bottom() + gpui::px(0.5),
            "the heading row stays in view: {footer:?} vs {host_b:?}"
        );
        assert!(tree.bottom() <= footer.top() + gpui::px(0.5));
        assert!(
            f32::from(tree.size.height) >= Theme::row_height() * 4.0,
            "the tree keeps at least four rows: {tree:?}"
        );
        // $, TotalDamages, StartTime, EndTime: all in view above the footer.
        let fourth = bounds(cx, "sd-tree-key-3");
        assert!(
            fourth.bottom() <= footer.top() + gpui::px(0.5),
            "{fourth:?}"
        );

        viewer.update(cx, |v, cx| v.toggle_kql_footer(cx));
        cx.run_until_parked();
        assert!(!viewer.read_with(cx, |v, _| v.kql_footer_folded()));
        let footer = bounds(cx, "sd-explorer-footer");
        let actions = bounds(cx, "sd-explorer-actions");
        let tree = bounds(cx, "sd-tree-body");
        assert!(
            actions.bottom() <= footer.bottom() + gpui::px(0.5)
                && footer.bottom() <= host_b.bottom() + gpui::px(0.5),
            "Insert / Copy KQL are not cut off: {actions:?} {footer:?} {host_b:?}"
        );
        assert!(tree.bottom() <= footer.top() + gpui::px(0.5), "no overlap");
        KQL_FOOTER_CHOICE.with(|choice| choice.set(FOOTER_AUTO));
    }

    /// With room to spare (results maximized) the footer opens by itself.
    #[gpui::test]
    fn a_tall_viewer_shows_the_whole_footer(cx: &mut gpui::TestAppContext) {
        let (viewer, cx) = host(cx, STORM, 360.0, 900.0);
        viewer.update_in(cx, |v, window, cx| {
            v.focus_path("$.TotalDamages".to_string(), window, cx);
        });
        cx.run_until_parked();
        assert!(!viewer.read_with(cx, |v, _| v.kql_footer_folded()));
        let actions = bounds(cx, "sd-explorer-actions");
        assert!(actions.bottom() <= bounds(cx, "sd-host").bottom() + gpui::px(0.5));
    }

    /// The census at the default height keeps several rows and the footer's
    /// heading whole below them.
    #[gpui::test]
    fn a_short_census_keeps_rows_and_the_footer_heading(cx: &mut gpui::TestAppContext) {
        let (viewer, cx) = host(cx, STORM, 360.0, 330.0);
        viewer.update_in(cx, |v, window, cx| {
            v.set_mode(super::super::ViewerMode::Census, cx);
            let census = crate::json_explorer::census(std::iter::repeat_n(Some(STORM), 50));
            v.set_census(census, cx);
            v.focus_path("$.TotalDamages".to_string(), window, cx);
        });
        cx.run_until_parked();
        let host_b = bounds(cx, "sd-host");
        let list = bounds(cx, "sd-census-list");
        let footer = bounds(cx, "sd-explorer-footer");
        assert!(footer.bottom() <= host_b.bottom() + gpui::px(0.5));
        assert!(list.bottom() <= footer.top() + gpui::px(0.5));
        let fourth = bounds(cx, "sd-census-path-3");
        assert!(
            fourth.bottom() <= list.bottom() + gpui::px(0.5),
            "four census rows in view: {fourth:?} vs {list:?}"
        );
    }

    /// Raw view lines wrap inside the panel instead of running off its
    /// right edge.
    #[gpui::test]
    fn raw_lines_wrap_inside_the_panel(cx: &mut gpui::TestAppContext) {
        let (viewer, cx) = host(cx, STORM, 360.0, 600.0);
        viewer.update(cx, |v, cx| v.set_mode(super::super::ViewerMode::Raw, cx));
        cx.run_until_parked();
        let host_b = bounds(cx, "sd-host");
        let mut heights = Vec::new();
        for i in 0.. {
            let selector: &'static str = Box::leak(format!("sd-raw-line-{i}").into_boxed_str());
            let Some(line) = cx.debug_bounds(selector) else {
                break;
            };
            assert!(
                line.right() <= host_b.right() + gpui::px(0.5),
                "{i}: {line:?}"
            );
            heights.push(f32::from(line.size.height));
        }
        assert!(heights.len() > 3, "raw lines are laid out");
        let one = heights.iter().copied().fold(f32::MAX, f32::min);
        assert!(
            heights.iter().any(|h| *h > one * 1.5),
            "the long Description line wraps: {heights:?}"
        );
    }

    /// A key keeps its full width while the value beside it is long: the
    /// value truncates first (keys were cut to "Start…" and "End…").
    #[gpui::test]
    fn tree_keys_keep_their_width_before_values(cx: &mut gpui::TestAppContext) {
        const DOC: &str = r#"{"StartTime":"2007-09-20T21:57:00.0000000Z and a long tail of text that cannot fit","a":{"StartTime":1}}"#;
        let (_viewer, cx) = host(cx, DOC, 360.0, 600.0);
        // Rows: $, StartTime (long value), a, a.StartTime (short value).
        let squeezed = bounds(cx, "sd-tree-key-1");
        let natural = bounds(cx, "sd-tree-key-3");
        assert!(
            f32::from(squeezed.size.width) + 0.5 >= f32::from(natural.size.width),
            "the key is not cut while its value is long: {squeezed:?} vs {natural:?}"
        );
        let value = bounds(cx, "sd-tree-value-1");
        assert!(squeezed.right() <= value.left() + gpui::px(0.5));
        assert!(value.right() <= bounds(cx, "sd-host").right());
    }

    #[gpui::test]
    fn non_json_values_get_no_explorer(cx: &mut gpui::TestAppContext) {
        init(cx);
        let (viewer, cx) = cx.add_window_view(|window, cx| {
            let mut viewer = StructuredDataViewer::new("doc", "<a><b/></a>", window, cx);
            viewer.enable_explorer("<a><b/></a>", "doc", true, window, cx);
            viewer
        });
        viewer.read_with(cx, |v, _| assert!(v.explorer.is_none()));
    }

    #[test]
    fn huge_and_deep_values_stay_bounded() {
        let mut deep = String::new();
        for _ in 0..(MAX_TREE_DEPTH + 10) {
            deep.push_str("{\"k\":");
        }
        deep.push('1');
        for _ in 0..(MAX_TREE_DEPTH + 10) {
            deep.push('}');
        }
        let tree = build_tree(&deep, StructuredDataKind::Json).unwrap();
        let mut node = &tree;
        let mut depth = 0;
        while let Some(child) = node.children.first() {
            node = child;
            depth += 1;
        }
        assert_eq!(depth, MAX_TREE_DEPTH, "deeper levels become a leaf");
        assert!(node.value_preview.is_some());
        assert_eq!(node.json_type, Some(JsonType::Object));

        let mut wide = String::from("[");
        for i in 0..1_500 {
            if i > 0 {
                wide.push(',');
            }
            wide.push_str(&format!(r#"{{"id":{i},"tags":["a","b"]}}"#));
        }
        wide.push(']');
        let tree = build_tree(&wide, StructuredDataKind::Json).unwrap();
        assert_eq!(tree.json_type, Some(JsonType::Array(1_500)));
        assert!(tree_node_count(&tree) > AUTO_EXPAND_NODE_LIMIT);
        let collapsed = default_collapsed(&tree);
        assert!(
            collapsed.contains("$[0].tags"),
            "deeper levels start folded"
        );
        assert!(!collapsed.contains("$[0]"), "the outline stays open");
        let small = build_tree(PAYLOAD, StructuredDataKind::Json).unwrap();
        assert!(default_collapsed(&small).is_empty());
    }
}
