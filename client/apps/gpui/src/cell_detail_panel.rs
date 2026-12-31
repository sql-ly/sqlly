//! Docked Cell Details panel: the focused cell value (editable on an editable
//! result, staged like any grid edit) plus a row form.

use std::rc::Rc;

use gpui::{
    App, Context, Entity, EventEmitter, FocusHandle, Focusable, IntoElement, Render, ScrollHandle,
    SharedString, Subscription, Window, div, prelude::*, px,
};
use gpui_component::Disableable as _;
use gpui_component::Selectable as _;
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Textarea, TextareaState};
use sqlly_core::CellValue;

use crate::cell_detail_model::{
    CellDetail, CellEditGate, DockSide, FocusedCell, PanelEdit, display_text,
};
use crate::icon_catalog::AppIcon;
use crate::results::staging::HeldCell;
use crate::structured_data::{self, ContentPreview};
use crate::structured_data_viewer::{StructuredDataViewer, StructuredDataViewerEvent};
use crate::theme::Theme;
use crate::tooltip::AppTooltip as _;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DetailView {
    Value,
    Row,
}

pub enum CellDetailEvent {
    OpenAsDialog,
    Close,
    ToggleSide,
    FocusColumn(usize),
    /// Stage an edit of the panel's cell (the pinned cell when pinned)
    /// through the grid's staged-edit path.
    StageEdit {
        /// The cell as it was when editing began.
        cell: Rc<HeldCell>,
        edit: PanelEdit,
    },
    /// The JSON explorer's Insert at cursor: put generated KQL into the
    /// editor of the tab that owns the result.
    InsertText(String),
    /// The JSON explorer asked for a schema census of result column
    /// `column` of `slot`, over the rows already loaded.
    CensusRequested {
        slot: usize,
        column: usize,
        /// Set when the panel no longer wants this census (it moved to
        /// another column or closed): the background pass stops reading.
        cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    },
}

/// An edit in progress: the multi-line editor and the cell it edits.
struct CellEdit {
    editor: Entity<TextareaState>,
    slot: usize,
    focus: FocusedCell,
    /// The value when editing began; applying unchanged text stages nothing.
    original: CellValue,
    /// The editor's starting text (a JSON value may open pretty-printed).
    seed: String,
    /// How an edited JSON value is written back, fixed when editing began.
    json_storage: crate::json_edit_format::JsonEditStorage,
    /// Cmd/Ctrl+Enter applies and Escape reverts while the editor has focus.
    _keys: Subscription,
    cell: Rc<HeldCell>,
}

pub struct CellDetailPanel {
    /// The shown cell, for an edit of it.
    cell: Option<Rc<HeldCell>>,
    /// The run whose rows are shown.
    run: Option<u64>,
    detail: Option<CellDetail>,
    slot: usize,
    focus: Option<FocusedCell>,
    pinned: Option<(usize, FocusedCell)>,
    view_mode: DetailView,
    value_viewer: Option<Entity<StructuredDataViewer>>,
    value_key: Option<(usize, usize, usize)>,
    viewer_stale: bool,
    plain_scroll: ScrollHandle,
    focus_handle: FocusHandle,
    /// Whether the shown cell may be edited; `None` until the results view
    /// has decided (or when there is no cell).
    edit_gate: Option<CellEditGate>,
    edit: Option<CellEdit>,
    /// A non-blocking note about the last applied edit (invalid JSON), for
    /// the cell it was applied to.
    edit_notice: Option<((usize, usize, usize), String)>,
    /// Engine of the result shown, for the JSON explorer's KQL gate.
    engine: Option<sqlly_lang::sqlmodel::DatabaseType>,
    /// Fabric item the result came from, for the cut-off string note.
    fabric_surface: Option<sqlly_intel::fabric_tsql::FabricSurface>,
    /// What to say under the value: a vector's size, or that text may be cut.
    value_note: Option<crate::vector_columns::ValueNote>,
    /// The value viewer's explorer events (insert, census).
    _viewer_events: Option<Subscription>,
    /// The census in flight: its `(slot, column)` and the flag that stops
    /// it.
    census_cancel: Option<(usize, usize, std::sync::Arc<std::sync::atomic::AtomicBool>)>,
}

impl Drop for CellDetailPanel {
    fn drop(&mut self) {
        self.cancel_census();
    }
}

impl EventEmitter<CellDetailEvent> for CellDetailPanel {}

impl Focusable for CellDetailPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl CellDetailPanel {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            detail: None,
            slot: 0,
            focus: None,
            pinned: None,
            cell: None,
            run: None,
            view_mode: DetailView::Value,
            value_viewer: None,
            value_key: None,
            viewer_stale: false,
            plain_scroll: ScrollHandle::new(),
            focus_handle: cx.focus_handle(),
            edit_gate: None,
            edit: None,
            edit_notice: None,
            engine: None,
            fabric_surface: None,
            value_note: None,
            _viewer_events: None,
            census_cancel: None,
        }
    }

    /// Stop the census in flight, if any.
    fn cancel_census(&mut self) {
        if let Some((_, _, cancel)) = self.census_cancel.take() {
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// What an edit of the shown cell `(slot, focus)` would change. A draft
    /// keeps the cell it was begun on.
    pub fn set_cell(&mut self, slot: usize, focus: FocusedCell, cell: Option<HeldCell>) {
        if self.slot == slot && self.focus == Some(focus) {
            self.cell = cell.map(Rc::new);
        }
    }

    /// The run whose rows are shown from now on.
    pub fn set_run(&mut self, run: u64) {
        self.run = Some(run);
    }

    /// The cell the panel is pinned to, with its row.
    pub fn pinned_cell(&self) -> Option<&HeldCell> {
        self.pinned?;
        self.cell.as_deref()
    }

    /// The engine behind the result the panel shows (the JSON explorer
    /// offers KQL generation by engine and column type).
    pub fn set_engine(&mut self, engine: Option<sqlly_lang::sqlmodel::DatabaseType>) {
        self.engine = engine;
    }

    pub(crate) fn set_fabric_surface(
        &mut self,
        surface: Option<sqlly_intel::fabric_tsql::FabricSurface>,
    ) {
        self.fabric_surface = surface;
    }

    fn refresh_value_note(&mut self) {
        self.value_note = self.detail.as_ref().and_then(|detail| {
            crate::vector_columns::value_note(&detail.data_type, &detail.value, self.fabric_surface)
        });
    }

    /// Hand a finished census to the value viewer, if it still shows the
    /// column it was taken for.
    pub fn set_census(
        &mut self,
        slot: usize,
        column: usize,
        census: crate::json_explorer::Census,
        cx: &mut Context<Self>,
    ) {
        if self.slot != slot || self.focus.map(|f| f.column) != Some(column) {
            return;
        }
        if let Some(viewer) = &self.value_viewer {
            viewer.update(cx, |v, cx| v.set_census(census, cx));
        }
    }

    pub fn set_detail(
        &mut self,
        slot: usize,
        detail: Option<CellDetail>,
        focus: Option<FocusedCell>,
        cx: &mut Context<Self>,
    ) {
        if let Some(pinned) = self.pinned
            && Some(pinned) != focus.map(|f| (slot, f))
        {
            return;
        }
        let key = focus.map(|f| (slot, f.source_row, f.column));
        let value_changed = match (&self.detail, &detail) {
            (Some(old), Some(new)) => old.value != new.value,
            (None, Some(_)) | (Some(_), None) => true,
            (None, None) => false,
        };
        if self.value_key != key || value_changed {
            self.viewer_stale = true;
            // The draft was for the old cell (or for a value since replaced,
            // e.g. by the edit it just staged). After another run it stays
            // until another cell is chosen, and the panel says why it can't be
            // applied.
            let another_cell = key.is_some() && self.value_key != key;
            if another_cell || !self.draft_is_of_earlier_run() {
                self.edit = None;
            }
        }
        if self.value_key != key {
            self.edit_gate = None;
            self.cell = None;
        }
        self.slot = slot;
        self.focus = focus;
        self.detail = detail;
        self.value_key = key;
        self.refresh_value_note();
        cx.notify();
    }

    pub fn apply_hydrated_value(&mut self, value: CellValue, cx: &mut Context<Self>) {
        if self.edit_gate == Some(CellEditGate::AwaitingFullValue) {
            self.edit_gate = Some(CellEditGate::Editable);
        }
        if let Some(detail) = self.detail.as_mut() {
            detail.value = value.clone();
            if let Some(field) = detail.fields.iter_mut().find(|f| f.is_focused) {
                field.value = display_text(&value);
                field.is_null = matches!(value, CellValue::Null);
            }
            self.viewer_stale = true;
            self.refresh_value_note();
            cx.notify();
        }
    }

    /// The full value of a truncated cell could not be loaded: show the
    /// explanation, and never let the preview be edited and staged.
    pub fn apply_hydration_unavailable(&mut self, banner: String, cx: &mut Context<Self>) {
        if self.edit_gate == Some(CellEditGate::AwaitingFullValue) {
            self.edit_gate = Some(CellEditGate::ReadOnly(crate::localization::text(
                "results.cell_details.full_value_unavailable",
            )));
        }
        self.apply_hydrated_value(CellValue::String(banner), cx);
    }

    /// The cell the panel is pinned to, if any.
    pub fn pinned(&self) -> Option<(usize, FocusedCell)> {
        self.pinned
    }

    /// Whether the shown cell `(slot, focus)` may be edited. Ignored for any
    /// other cell (a pinned panel keeps its own).
    pub fn set_edit_gate(
        &mut self,
        slot: usize,
        focus: FocusedCell,
        gate: CellEditGate,
        cx: &mut Context<Self>,
    ) {
        if self.slot != slot || self.focus != Some(focus) {
            return;
        }
        // A draft of an earlier run can't be staged anyway. It stays until the
        // person has copied it or cancels.
        if gate != CellEditGate::Editable && !self.draft_is_of_earlier_run() {
            self.edit = None;
        }
        if self.edit_gate.as_ref() != Some(&gate) {
            self.edit_gate = Some(gate);
            cx.notify();
        }
    }

    #[cfg(test)]
    pub fn toggle_pin_for_test(&mut self, cx: &mut Context<Self>) {
        self.toggle_pin(cx);
    }

    #[cfg(test)]
    pub fn edit_gate(&self) -> Option<&CellEditGate> {
        self.edit_gate.as_ref()
    }

    pub fn is_editing(&self) -> bool {
        self.edit.is_some()
    }

    #[cfg(test)]
    pub fn draft(&self, cx: &gpui::App) -> Option<String> {
        let edit = self.edit.as_ref()?;
        Some(edit.editor.read(cx).value().to_string())
    }

    #[cfg(test)]
    pub fn set_draft(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(edit) = &self.edit {
            let text = text.to_string();
            edit.editor
                .update(cx, |state, cx| state.set_value(text, window, cx));
        }
    }

    /// Open the multi-line editor on the shown cell, seeded with its text.
    pub fn begin_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.edit.is_some() || self.edit_gate != Some(CellEditGate::Editable) {
            return;
        }
        let (Some(detail), Some(focus), Some(cell)) =
            (self.detail.as_ref(), self.focus, self.cell.clone())
        else {
            return;
        };
        let json_storage = crate::json_edit_format::JsonEditStorage::current();
        let Some(seed) =
            crate::cell_detail_model::edit_seed_for(&detail.value, &detail.data_type, json_storage)
        else {
            return;
        };
        let original = detail.value.clone();
        let editor = cx.new(|cx| {
            TextareaState::new(window, cx)
                .soft_wrap(true)
                .placeholder(crate::localization::input_placeholder(
                    window,
                    cx,
                    "results.cell_details.empty_string_placeholder",
                ))
                .default_value(seed.clone())
        });
        editor.update(cx, |state, cx| state.focus(window, cx));
        // The editor's own Enter bindings insert a newline for
        // Cmd/Ctrl+Enter, and the app binds both chords globally, so the
        // panel claims them first — only while its editor has focus.
        let weak = cx.entity().downgrade();
        let keys = cx.intercept_keystrokes(move |event, window, cx| {
            let Some(panel) = weak.upgrade() else {
                return;
            };
            let keystroke = &event.keystroke;
            let modifiers = &keystroke.modifiers;
            let apply = keystroke.key == "enter"
                && crate::keybindings::primary_modifier(modifiers)
                && !modifiers.shift
                && !modifiers.alt;
            let revert = keystroke.key == "escape" && !modifiers.modified();
            if !apply && !revert {
                return;
            }
            let focused = panel
                .read(cx)
                .edit
                .as_ref()
                .is_some_and(|edit| edit.editor.read(cx).focus_handle(cx).is_focused(window));
            if !focused {
                return;
            }
            cx.stop_propagation();
            panel.update(cx, |panel, cx| {
                if apply {
                    panel.apply_edit(cx);
                } else {
                    panel.cancel_edit(cx);
                }
            });
        });
        self.edit = Some(CellEdit {
            editor,
            slot: self.slot,
            focus,
            original,
            seed,
            json_storage,
            _keys: keys,
            cell,
        });
        self.edit_notice = None;
        self.view_mode = DetailView::Value;
        cx.notify();
    }

    /// Whether the query has run again since editing began: the draft is of
    /// rows that are gone, and only a new one can be staged.
    pub fn draft_is_of_earlier_run(&self) -> bool {
        let edit = self.edit.as_ref();
        edit.zip(self.run)
            .is_some_and(|(edit, run)| !edit.cell.is_of_run(run))
    }

    /// Stage the editor's text for the edited cell. Unchanged text closes
    /// the editor without staging; a staged value closes it when the panel
    /// re-reads the cell, and a refused one leaves the draft in place.
    pub fn apply_edit(&mut self, cx: &mut Context<Self>) {
        let Some(edit) = self
            .edit
            .as_ref()
            .filter(|_| !self.draft_is_of_earlier_run())
        else {
            return;
        };
        let draft = edit.editor.read(cx).value().to_string();
        let data_type = self.detail.as_ref().map_or("", |d| d.data_type.as_str());
        let Some(panel_edit) = crate::cell_detail_model::edit_for_apply_as(
            &edit.original,
            &edit.seed,
            &draft,
            data_type,
            edit.json_storage,
        ) else {
            self.cancel_edit(cx);
            return;
        };
        let (cell, slot, focus) = (edit.cell.clone(), edit.slot, edit.focus);
        self.edit_notice = self
            .detail
            .as_ref()
            .and_then(|detail| crate::cell_detail_model::json_warning(&detail.data_type, &draft))
            .map(|notice| ((slot, focus.source_row, focus.column), notice));
        cx.emit(CellDetailEvent::StageEdit {
            cell,
            edit: panel_edit,
        });
        cx.notify();
    }

    /// Stage NULL for the edited cell (an empty draft stages '' instead).
    pub fn set_null_edit(&mut self, cx: &mut Context<Self>) {
        let Some(edit) = self
            .edit
            .as_ref()
            .filter(|_| !self.draft_is_of_earlier_run())
        else {
            return;
        };
        let cell = edit.cell.clone();
        self.edit_notice = None;
        cx.emit(CellDetailEvent::StageEdit {
            cell,
            edit: PanelEdit::Null,
        });
    }

    /// Discard the draft and close the editor (Escape / Cancel).
    pub fn cancel_edit(&mut self, cx: &mut Context<Self>) {
        if self.edit.take().is_some() {
            cx.notify();
        }
    }

    #[cfg(test)]
    pub fn field_values_for_test(&self) -> Vec<String> {
        let fields = self.detail.iter().flat_map(|detail| &detail.fields);
        fields.map(|field| field.value.clone()).collect()
    }

    #[cfg(test)]
    pub fn row_label_for_test(&self) -> Option<String> {
        self.detail.as_ref().map(|detail| detail.row_label.clone())
    }

    /// The focused cell's raw value, for the byte-exact format picker.
    pub fn value_for_open(&self) -> Option<CellValue> {
        self.detail.as_ref().map(|detail| detail.value.clone())
    }

    pub fn preview_for_open(&self) -> Option<(String, ContentPreview, String)> {
        let detail = self.detail.as_ref()?;
        let preview = structured_data::classify_cell(&detail.value);
        let raw = raw_text_for_value(&detail.value);
        Some((detail.column_name.clone(), preview, raw))
    }

    fn toggle_pin(&mut self, cx: &mut Context<Self>) {
        if self.pinned.is_some() {
            self.pinned = None;
        } else if let Some(focus) = self.focus {
            self.pinned = Some((self.slot, focus));
        }
        cx.notify();
    }

    fn ensure_value_viewer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.viewer_stale {
            return;
        }
        self.viewer_stale = false;
        // A census is per column: one still running for a column the panel
        // has left is wasted work.
        let shown = self.focus.map(|f| (self.slot, f.column));
        if self
            .census_cancel
            .as_ref()
            .is_some_and(|(slot, column, _)| Some((*slot, *column)) != shown)
        {
            self.cancel_census();
        }
        let Some(detail) = self.detail.as_ref() else {
            self.value_viewer = None;
            return;
        };
        let preview = structured_data::classify_cell(&detail.value);
        let column = detail.column_name.clone();
        let raw = raw_text_for_value(&detail.value);
        let kql = crate::json_explorer::kql_tools_enabled(&detail.data_type, self.engine);
        self._viewer_events = None;
        self.value_viewer = match preview {
            ContentPreview::Text => None,
            ContentPreview::Json => {
                let viewer = cx.new(|cx| {
                    let mut viewer =
                        StructuredDataViewer::new(&column, &raw, window, cx).embedded();
                    viewer.enable_explorer(&raw, &column, kql, window, cx);
                    viewer
                });
                self._viewer_events = Some(cx.subscribe(&viewer, Self::handle_viewer_event));
                Some(viewer)
            }
            ContentPreview::Xml | ContentPreview::Yaml | ContentPreview::Markdown => {
                Some(cx.new(|cx| StructuredDataViewer::new(&column, &raw, window, cx).embedded()))
            }
            ContentPreview::Hex => {
                // Hand the embedded hex view the bytes too, so its format
                // picker can re-read a binary value (e.g. as MessagePack).
                let payload = structured_data::picker_payload(&detail.value, &preview);
                Some(cx.new(|cx| {
                    let mut viewer =
                        StructuredDataViewer::new_hex(&column, raw, window, cx).embedded();
                    if let Some(payload) = payload {
                        viewer.set_payload(payload, None, cx);
                    }
                    viewer
                }))
            }
            ContentPreview::Image(fmt, bytes) => Some(cx.new(|cx| {
                StructuredDataViewer::new_image(&column, fmt, bytes, window, cx).embedded()
            })),
            ContentPreview::Spatial(geom) => Some(cx.new(|cx| {
                StructuredDataViewer::new_spatial(&column, raw, geom, window, cx).embedded()
            })),
        };
    }

    fn handle_viewer_event(
        &mut self,
        _viewer: Entity<StructuredDataViewer>,
        event: &StructuredDataViewerEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            StructuredDataViewerEvent::InsertText(text) => {
                cx.emit(CellDetailEvent::InsertText(text.clone()));
            }
            StructuredDataViewerEvent::CensusRequested => {
                if let Some(focus) = self.focus {
                    self.cancel_census();
                    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                    self.census_cancel = Some((self.slot, focus.column, cancel.clone()));
                    cx.emit(CellDetailEvent::CensusRequested {
                        slot: self.slot,
                        column: focus.column,
                        cancel,
                    });
                }
            }
        }
    }

    /// Value | Row as a segmented control: the active view raised, never
    /// accent.
    fn view_tabs(&self, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let this = cx.entity();
        crate::segmented::segmented_tabs(
            "cell-detail-mode",
            [
                crate::segmented::SegmentItem::new(crate::localization::text(
                    "results.cell_details.value_tab",
                )),
                crate::segmented::SegmentItem::new(crate::localization::text(
                    "results.cell_details.row_tab",
                )),
            ],
            match self.view_mode {
                DetailView::Value => 0,
                DetailView::Row => 1,
            },
            move |index, _window, app| {
                let mode = if index == 0 {
                    DetailView::Value
                } else {
                    DetailView::Row
                };
                this.update(app, |panel, cx| {
                    if panel.view_mode != mode {
                        panel.view_mode = mode;
                        cx.notify();
                    }
                });
            },
        )
    }

    /// Edit sits with the other header actions while the Value view shows
    /// an editable cell and no edit is open.
    fn header_edit_button(&self, cx: &mut Context<Self>) -> Option<Button> {
        let editable = self.view_mode == DetailView::Value
            && self.detail.is_some()
            && self.edit.is_none()
            && matches!(self.edit_gate, Some(CellEditGate::Editable));
        editable.then(|| {
            Button::new("cell-detail-edit")
                .small()
                .ghost()
                .label(crate::localization::text(
                    "results.cell_details.edit_button",
                ))
                .on_click(cx.listener(|this, _, window, cx| this.begin_edit(window, cx)))
        })
    }

    fn render_header(&self, cx: &mut Context<Self>) -> gpui::Div {
        let s = Theme::scaled;
        let pinned = self.pinned.is_some();
        let (title, subtitle) = match &self.detail {
            Some(d) => header_lines(d),
            None => (
                crate::localization::text("results.cell_details.empty_title"),
                String::new(),
            ),
        };
        // The actions wrap under the title rather than run past the panel's
        // edge: at the default docked width "Side", Open and Close were cut
        // off and the column name shrank to "StormSummary · dy…".
        div()
            .debug_selector(|| "cell-detail-header".to_string())
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_between()
            .min_h(px(Theme::chrome_bar_height()))
            .px(px(s(8.0)))
            .py(px(s(2.0)))
            .gap_x(px(s(8.0)))
            .border_b_1()
            .border_color(Theme::border())
            .child(
                div()
                    .flex()
                    .flex_col()
                    // The title names the column and row the panel shows,
                    // which matters most when pinned: it keeps room before
                    // the actions take the rest. The type moved to the
                    // second line so the column name reads whole.
                    .min_w(px(s(150.0)))
                    .flex_1()
                    .child(
                        div()
                            .text_size(px(Theme::font_size()))
                            .text_color(Theme::text())
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .text_ellipsis()
                            .child(title),
                    )
                    .when(!subtitle.is_empty(), |d| {
                        // One line, cut with an ellipsis: in a narrow docked
                        // panel this label otherwise wraps word by word under
                        // the toolbar buttons and spills into the body.
                        d.child(
                            div()
                                .text_size(px(Theme::font_size_ratio(0.85)))
                                .text_color(Theme::text_dim())
                                .whitespace_nowrap()
                                .overflow_hidden()
                                .text_ellipsis()
                                .child(subtitle),
                        )
                    }),
            )
            .child(
                div()
                    .debug_selector(|| "cell-detail-actions".to_string())
                    .flex()
                    .flex_row()
                    .flex_shrink_0()
                    .ml_auto()
                    .items_center()
                    .gap(px(s(4.0)))
                    .child(self.view_tabs(cx))
                    .children(self.header_edit_button(cx))
                    .child(
                        // The lock glyph stands for "keep this cell": the
                        // icon set has no pin. Selected while pinned.
                        header_icon_button(
                            "cell-detail-pin",
                            AppIcon::Lock,
                            if pinned {
                                "results.cell_details.unpin_button"
                            } else {
                                "results.cell_details.pin_button"
                            },
                        )
                        .selected(pinned)
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_pin(cx))),
                    )
                    // Dock side, open as a window and close are icon
                    // buttons (named by tooltip and accessible label), so the
                    // header reads as panel chrome rather than a text row.
                    .child(
                        header_icon_button(
                            "cell-detail-side",
                            AppIcon::SidebarRight,
                            "results.cell_details.switch_dock_side_button",
                        )
                        .on_click(cx.listener(|_, _, _, cx| {
                            cx.emit(CellDetailEvent::ToggleSide);
                        })),
                    )
                    .child(
                        header_icon_button(
                            "cell-detail-open",
                            AppIcon::Frame,
                            "results.cell_details.open_window_button",
                        )
                        .on_click(cx.listener(|_, _, _, cx| {
                            cx.emit(CellDetailEvent::OpenAsDialog);
                        })),
                    )
                    .child(
                        header_icon_button(
                            "cell-detail-close",
                            AppIcon::Close,
                            "results.cell_details.close_button",
                        )
                        .on_click(cx.listener(|_, _, _, cx| {
                            cx.emit(CellDetailEvent::Close);
                        })),
                    ),
            )
    }

    fn render_plain_value(&self, detail: &CellDetail) -> gpui::Stateful<gpui::Div> {
        let text = display_text(&detail.value);
        let is_null = matches!(detail.value, CellValue::Null);
        div()
            .id("cell-detail-plain")
            .flex_1()
            .min_h_0()
            .overflow_scroll()
            .track_scroll(&self.plain_scroll)
            .p(px(Theme::scaled(8.0)))
            .font_family(Theme::editor_font_family())
            .text_size(px(Theme::editor_font_size()))
            .when(is_null, |d| d.text_color(Theme::text_dim()))
            .child(text)
    }

    fn render_row_form(
        &self,
        detail: &CellDetail,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let s = Theme::scaled;
        let row_h = Theme::row_height();
        let mut body = div()
            .id("cell-detail-row")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll();
        for (i, field) in detail.fields.iter().enumerate() {
            let is_null = field.is_null;
            let name = field.name.clone();
            let value = field.value.clone();
            let focused = field.is_focused;
            body = body.child(
                div()
                    .id(SharedString::from(format!("cell-detail-field-{i}")))
                    .flex()
                    .flex_row()
                    .items_center()
                    .h(px(row_h))
                    .px(px(s(8.0)))
                    .gap(px(s(8.0)))
                    .cursor_pointer()
                    .when(focused, |d| d.bg(Theme::selection_fill()))
                    .hover(|st| st.bg(Theme::row_hover()))
                    .child(
                        div()
                            .w(px(s(140.0)))
                            .text_color(Theme::text_dim())
                            .text_size(px(Theme::font_size_ratio(0.92)))
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .child(name),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .text_size(px(Theme::font_size()))
                            .when(is_null, |d| d.text_color(Theme::text_dim()))
                            .child(value),
                    )
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(CellDetailEvent::FocusColumn(i));
                    })),
            );
        }
        body
    }
}

impl CellDetailPanel {
    /// The editor filling the Value view while an edit is open.
    fn render_edit_body(&self) -> Option<gpui::AnyElement> {
        let edit = self.edit.as_ref()?;
        if self.view_mode != DetailView::Value {
            return None;
        }
        Some(
            div()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .p(px(Theme::scaled(8.0)))
                .child(
                    Textarea::new(&edit.editor)
                        .h(gpui::relative(1.0))
                        .font_family(Theme::editor_font_family())
                        .text_size(px(Theme::editor_font_size())),
                )
                .into_any_element(),
        )
    }

    /// The strip under the Value view: why editing is not possible (or the
    /// last edit's notice), and while editing Set NULL / Cancel / Apply.
    fn render_edit_footer(&self, cx: &mut Context<Self>) -> Option<gpui::Div> {
        if self.view_mode != DetailView::Value || (self.detail.is_none() && self.edit.is_none()) {
            return None;
        }
        let s = Theme::scaled;
        let note = |text: String| {
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(Theme::font_size_ratio(0.85)))
                .text_color(Theme::text_dim())
                .child(text)
        };
        let notice = self.value_key.and_then(|key| {
            self.edit_notice
                .as_ref()
                .filter(|(at, _)| *at == key)
                .map(|(_, notice)| notice.clone())
        });
        let mut bar = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(s(6.0)))
            .px(px(s(8.0)))
            .py(px(s(4.0)))
            .border_t_1()
            .border_color(Theme::border());
        if self.edit.is_some() {
            let gone = self.draft_is_of_earlier_run();
            let hint = if gone {
                // Too long for the space between the buttons.
                bar = bar.child(
                    note(earlier_run_note())
                        .debug_selector(|| "cell-detail-earlier-run".to_string())
                        .flex_none()
                        .w_full()
                        .text_color(Theme::warning()),
                );
                div().flex_1()
            } else {
                note(crate::localization::format(
                    "results.cell_details.edit_hint",
                    &[(
                        "apply_shortcut",
                        &format!("{}+Enter", crate::keybindings::PRIMARY_LABEL),
                    )],
                ))
            };
            bar = bar
                .child(
                    Button::new("cell-detail-set-null")
                        .small()
                        .ghost()
                        .disabled(gone)
                        .label(crate::localization::text(
                            "results.cell_details.set_null_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.set_null_edit(cx))),
                )
                .child(hint)
                .child(
                    Button::new("cell-detail-cancel-edit")
                        .small()
                        .ghost()
                        .label(crate::localization::text(
                            "results.cell_details.cancel_edit_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.cancel_edit(cx))),
                )
                .child(
                    Button::new("cell-detail-apply-edit")
                        .small()
                        .primary()
                        .disabled(gone)
                        .label(crate::localization::text(
                            "results.cell_details.apply_edit_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.apply_edit(cx))),
                );
            return Some(bar);
        }
        match self.edit_gate.as_ref()? {
            // Edit itself is in the header; the strip only carries the
            // notice of the last edit, when there is one.
            CellEditGate::Editable => {
                bar = bar.child(note(notice?));
            }
            CellEditGate::AwaitingFullValue => {
                bar = bar.child(note(crate::localization::text(
                    "results.cell_details.loading_full_value",
                )));
            }
            // One line, ellipsized, the full sentence in its tooltip: the
            // note explains, it must not take height from the value above
            // (at the default results height it used to match the tree's).
            CellEditGate::ReadOnly(reason) => {
                let text = crate::localization::format(
                    "results.cell_details.read_only_reason",
                    &[("reason", reason)],
                );
                let line = crate::cell_detail_model::read_only_note_short(reason)
                    .unwrap_or_else(|| text.clone());
                bar = bar.flex_nowrap().py(px(s(2.0))).child(
                    div()
                        .id("cell-detail-read-only-note")
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(Theme::font_size_ratio(0.85)))
                        .text_color(Theme::text_dim())
                        .app_tooltip_wrapping(text)
                        .child(line),
                );
            }
        }
        Some(bar)
    }
}

impl CellDetailPanel {
    fn render_value_note(&self) -> Option<gpui::Div> {
        if self.view_mode != DetailView::Value || self.edit.is_some() {
            return None;
        }
        let note = self.value_note.as_ref()?;
        Some(
            div()
                .px(px(Theme::scaled(8.0)))
                .py(px(Theme::scaled(4.0)))
                .border_t_1()
                .border_color(Theme::border())
                .text_size(px(Theme::font_size_ratio(0.85)))
                .text_color(Theme::text_dim())
                .child(note.text()),
        )
    }
}

/// Why a draft cannot be staged any more, and what to do about it.
pub(crate) fn earlier_run_note() -> String {
    let button = |key: &str| crate::localization::text(key);
    crate::localization::format(
        "results.cell_details.edit_of_earlier_run",
        &[
            ("cancel", &button("results.cell_details.cancel_edit_button")),
            ("edit", &button("results.cell_details.edit_button")),
        ],
    )
}

impl Render for CellDetailPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_value_viewer(window, cx);
        let header = self.render_header(cx);
        let edit_footer = self.render_edit_footer(cx);
        let body = if let Some(edit_body) = self.render_edit_body() {
            edit_body
        } else {
            self.render_view_body(cx)
        };
        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(Theme::panel_bg())
            .track_focus(&self.focus_handle)
            .child(header)
            .child(body)
            .children(self.render_value_note())
            .children(edit_footer)
    }
}

impl CellDetailPanel {
    fn render_view_body(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        match (self.view_mode, self.detail.as_ref()) {
            (_, None) => div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_color(Theme::text_dim())
                .text_size(px(Theme::font_size()))
                .child(crate::localization::text(
                    "results.cell_details.select_cell_empty_state",
                ))
                .into_any_element(),
            (DetailView::Row, Some(detail)) => self.render_row_form(detail, cx).into_any_element(),
            (DetailView::Value, Some(detail)) => {
                if let Some(viewer) = &self.value_viewer {
                    div()
                        .flex_1()
                        .min_h_0()
                        .min_w_0()
                        .child(viewer.clone())
                        .into_any_element()
                } else {
                    self.render_plain_value(detail).into_any_element()
                }
            }
        }
    }
}

/// The header's two lines: the column name, then its type and the row
/// (`dynamic · Row 3 of 50`).
fn header_lines(detail: &CellDetail) -> (String, String) {
    let subtitle = [detail.data_type.as_str(), detail.row_label.as_str()]
        .into_iter()
        .filter(|part| !part.trim().is_empty())
        .collect::<Vec<_>>()
        .join(" \u{00b7} ");
    (detail.column_name.clone(), subtitle)
}

pub fn raw_text_for_value(value: &CellValue) -> String {
    match value {
        CellValue::String(s) => s.clone(),
        CellValue::Bytes(b) => structured_data::hex_dump(b),
        other => display_text(other),
    }
}

/// A ghost icon button for the panel header, named by `label_key` as its
/// tooltip and accessible label.
fn header_icon_button(id: &'static str, icon: AppIcon, label_key: &'static str) -> Button {
    let label = crate::localization::text(label_key);
    Button::new(id)
        .ghost()
        .small()
        .icon(gpui_component::Icon::empty().path(icon.path()))
        .accessibility_label(label.clone())
        .tooltip(label)
}

#[allow(dead_code)]
pub fn dock_size(side: DockSide, width: f32, height: f32) -> f32 {
    match side {
        DockSide::Right => width,
        DockSide::Bottom => height,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cell_detail_model::RowField;

    struct Host {
        panel: Entity<CellDetailPanel>,
        width: f32,
    }

    impl Render for Host {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .flex()
                .flex_col()
                .w(px(self.width))
                .h(px(420.0))
                .child(self.panel.clone())
        }
    }

    fn detail() -> CellDetail {
        CellDetail {
            column_name: "StormSummary".to_string(),
            data_type: "dynamic".to_string(),
            value: CellValue::String(r#"{"TotalDamages":6200000}"#.to_string()),
            fields: vec![RowField {
                name: "StormSummary".to_string(),
                data_type: "dynamic".to_string(),
                value: r#"{"TotalDamages":6200000}"#.to_string(),
                is_null: false,
                is_focused: true,
            }],
            row_label: "Row 3 of 50".to_string(),
        }
    }

    /// The column name gets a line of its own and the type moves to the
    /// second line (`dynamic · Row 3 of 50`).
    #[test]
    fn header_lines_put_the_type_beside_the_row() {
        assert_eq!(
            header_lines(&detail()),
            (
                "StormSummary".to_string(),
                "dynamic \u{00b7} Row 3 of 50".to_string()
            )
        );
        let mut bare = detail();
        bare.row_label.clear();
        assert_eq!(header_lines(&bare).1, "dynamic");
    }

    /// At the default docked width every header action stays inside the
    /// panel ("Side" was cut to "Sid" and Open / Close were off the edge).
    #[gpui::test]
    fn header_actions_fit_the_default_panel_width(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        let (host, cx) = cx.add_window_view(|_window, cx| {
            let panel = cx.new(CellDetailPanel::new);
            panel.update(cx, |p, cx| {
                p.set_detail(
                    0,
                    Some(detail()),
                    Some(FocusedCell {
                        display_row: 2,
                        source_row: 2,
                        column: 0,
                    }),
                    cx,
                );
            });
            Host {
                panel,
                width: crate::workspace_session::DEFAULT_CELL_DETAIL_WIDTH,
            }
        });
        cx.run_until_parked();
        let _ = host;
        let header = cx.debug_bounds("cell-detail-header").expect("header");
        let actions = cx.debug_bounds("cell-detail-actions").expect("actions");
        assert!(
            actions.right() <= header.right() + gpui::px(0.5),
            "{actions:?} vs {header:?}"
        );
        assert!(actions.left() >= header.left(), "{actions:?} vs {header:?}");
    }
}
