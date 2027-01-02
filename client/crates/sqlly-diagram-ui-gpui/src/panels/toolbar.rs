//! The studio's top toolbar: diagram title, save state, undo/redo, add
//! entity, relationship mode, fit, zoom and the import/export dropdowns
//! (Spec §9's editor layout). All stock controls come from `gpui-component`
//! (buttons, dropdown menus); every string is a catalog lookup under
//! `diagram_studio.panels.toolbar.*`.

use gpui::{
    App, ClickEvent, Context, Entity, EventEmitter, InteractiveElement as _, IntoElement as _,
    ParentElement as _, Render, SharedString, Styled as _, Window, div, px,
};
use gpui_component::button::Button;
use gpui_component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_component::{ActiveTheme, Disableable, Selectable as _, Sizable as _};
use std::sync::Arc;

use super::{ExportFormat, ImportFormat, PanelEvent, fmt, text};
use crate::panels::history::UndoHistory;
use sqlly_diagram_client::{DiagramSession, SessionState};
use sqlly_diagram_geometry::layout::LayoutMode;

/// The host-provided clock (runtime neutrality: the session takes `now_ms`
/// from the host, never from a system call). The studio builds it from the
/// clock hook its own constructor takes.
pub type Clock = Arc<dyn Fn() -> u64>;

/// The editor's top toolbar.
pub struct DiagramToolbar {
    session: Entity<DiagramSession>,
    history: Entity<UndoHistory>,
    clock: Clock,
    relationship_mode: bool,
    dbml_open: bool,
}

impl EventEmitter<PanelEvent> for DiagramToolbar {}

impl DiagramToolbar {
    /// A toolbar over a session, the shared undo history and the host clock.
    #[must_use]
    pub fn new(
        session: Entity<DiagramSession>,
        history: Entity<UndoHistory>,
        clock: Clock,
    ) -> Self {
        Self {
            session,
            history,
            clock,
            relationship_mode: false,
            dbml_open: false,
        }
    }

    /// Whether relationship draw-mode is on (the canvas host mirrors this
    /// through the studio's event; the toolbar keeps its own checked state).
    #[must_use]
    pub fn relationship_mode(&self) -> bool {
        self.relationship_mode
    }

    /// Reflect a canvas-initiated relationship-mode change so the toggle's
    /// checked state stays honest.
    pub fn set_relationship_mode(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.relationship_mode != on {
            self.relationship_mode = on;
            cx.notify();
        }
    }

    /// Whether the DBML split pane is currently shown.
    #[must_use]
    pub fn dbml_open(&self) -> bool {
        self.dbml_open
    }

    /// Mirrors studio-level DBML pane visibility into the toolbar toggle state.
    pub fn set_dbml_open(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.dbml_open != on {
            self.dbml_open = on;
            cx.notify();
        }
    }

    fn now(&self) -> u64 {
        (self.clock)()
    }

    fn new_entity(&mut self, _ev: &ClickEvent, cx: &mut Context<Self>) {
        let now = self.now();
        let session = self.session.clone();
        let result = session.update(cx, |session, _| {
            super::commands::stage_new_entity_or_default_schema(session, now)
        });
        self.report_staged(result, cx);
    }

    fn add_column(&mut self, _ev: &ClickEvent, cx: &mut Context<Self>) {
        let Some(entity) = self.session.read(cx).view().selection.last().copied() else {
            return;
        };
        let now = self.now();
        let session = self.session.clone();
        let result = session.update(cx, |session, _| {
            super::commands::stage_add_column(session, entity, now)
        });
        self.report_staged(result, cx);
    }

    fn toggle_relationship_mode(&mut self, _ev: &ClickEvent, cx: &mut Context<Self>) {
        self.relationship_mode = !self.relationship_mode;
        cx.emit(PanelEvent::RelationshipModeToggled(self.relationship_mode));
        cx.emit(PanelEvent::SessionMutated);
    }

    fn undo(&mut self, _ev: &ClickEvent, cx: &mut Context<Self>) {
        cx.emit(PanelEvent::UndoRequested);
    }

    fn redo(&mut self, _ev: &ClickEvent, cx: &mut Context<Self>) {
        cx.emit(PanelEvent::RedoRequested);
    }

    fn fit(&mut self, _ev: &ClickEvent, cx: &mut Context<Self>) {
        cx.emit(PanelEvent::FitRequested);
    }

    fn save(&mut self, _ev: &ClickEvent, cx: &mut Context<Self>) {
        cx.emit(PanelEvent::SaveRequested);
    }

    fn open_library(&mut self, _ev: &ClickEvent, cx: &mut Context<Self>) {
        cx.emit(PanelEvent::LibraryRequested);
    }

    fn add_note(&mut self, _ev: &ClickEvent, cx: &mut Context<Self>) {
        cx.emit(PanelEvent::AddNoteRequested);
    }

    fn add_area(&mut self, _ev: &ClickEvent, cx: &mut Context<Self>) {
        cx.emit(PanelEvent::AddAreaRequested);
    }

    fn toggle_dbml(&mut self, _ev: &ClickEvent, cx: &mut Context<Self>) {
        cx.emit(PanelEvent::DbmlToggled);
    }

    fn refresh(&mut self, _ev: &ClickEvent, cx: &mut Context<Self>) {
        cx.emit(PanelEvent::RefreshRequested);
    }

    fn ai_convert(&mut self, _ev: &ClickEvent, cx: &mut Context<Self>) {
        cx.emit(PanelEvent::AiConvertRequested);
    }

    /// Surface a staging result: a failure lands on the session's error line
    /// (the status bar shows it), success notifies the studio.
    fn report_staged(
        &mut self,
        result: Result<super::commands::StagedSubmission, super::commands::StageError>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(submission) => cx.emit(PanelEvent::Staged(submission)),
            Err(error) => {
                let detail = error
                    .code()
                    .map(str::to_owned)
                    .unwrap_or_else(|| "stale-selection".to_owned());
                cx.emit(PanelEvent::ActionFailed(super::fmt(
                    "diagram_studio.panels.io.action_failed",
                    &[("error", detail.as_str())],
                )));
            }
        }
    }

    /// The diagram title: name plus dialect (renaming the diagram is a
    /// library action, F01 — the toolbar displays the current name).
    fn title(&self, cx: &App) -> SharedString {
        let diagram = self.session.read(cx).optimistic();
        SharedString::from(fmt(
            "diagram_studio.panels.toolbar.diagram_title",
            &[
                ("name", diagram.name.as_str()),
                ("dialect", diagram.dialect.display_name()),
            ],
        ))
    }

    /// Save state: dirty while intents are in flight or unconfirmed,
    /// syncing while a resync suspends prediction.
    fn save_state_key(&self, cx: &App) -> &'static str {
        let session = self.session.read(cx);
        match session.state() {
            SessionState::Resyncing => "diagram_studio.panels.status.syncing",
            _ if session.pending().is_empty() => "diagram_studio.panels.status.saved",
            _ => "diagram_studio.panels.status.dirty",
        }
    }

    /// Zoom percentage from the personal view's camera (the canvas writes it
    /// through `view_mut()`; the toolbar only displays).
    fn zoom_percent(&self, cx: &App) -> SharedString {
        let zoom = self.session.read(cx).view().camera.zoom;
        SharedString::from(fmt(
            "diagram_studio.panels.toolbar.zoom_percent",
            &[("percent", &format!("{:.0}", zoom * 100.0))],
        ))
    }

    fn tool_button(
        &self,
        id: &'static str,
        label_key: &'static str,
        disabled: bool,
        selected: bool,
        cx: &mut Context<Self>,
        on_click: impl Fn(&mut Self, &ClickEvent, &mut Context<Self>) + 'static,
    ) -> Button {
        let this = cx.entity();
        Button::new(id)
            .label(text(label_key))
            .small()
            .disabled(disabled)
            .selected(selected)
            .on_click(move |event, _window, app| {
                this.update(app, |toolbar, cx| on_click(toolbar, event, cx))
            })
            .tooltip(text(label_key))
    }

    /// An import/export dropdown: a `gpui-component` dropdown-menu button
    /// whose items report the picked format through [`PanelEvent`]; the io
    /// codecs run at the studio level where the hooks live.
    fn menu_button(
        &self,
        id: &'static str,
        label_key: &'static str,
        import: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let this = cx.entity();
        Button::new(id)
            .label(text(label_key))
            .small()
            .tooltip(text(label_key))
            .dropdown_menu(move |menu, _window, _cx| {
                if import {
                    fill_import_menu(menu, this.clone())
                } else {
                    fill_export_menu(menu, this.clone())
                }
            })
            .into_any_element()
    }

    fn layout_menu_button(&self, disabled: bool, cx: &mut Context<Self>) -> gpui::AnyElement {
        let this = cx.entity();
        let label = text("diagram_studio.panels.toolbar.auto_layout_menu");
        Button::new("toolbar-auto-layout")
            .label(label.clone())
            .small()
            .disabled(disabled)
            .tooltip(label)
            .dropdown_menu(move |menu, _window, _cx| fill_layout_menu(menu, this.clone()))
            .into_any_element()
    }

    fn render_buttons(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let can_undo = self.history.read(cx).can_undo();
        let can_redo = self.history.read(cx).can_redo();
        let session_open = self.session.read(cx).state() == SessionState::Open;
        let selection_len = self.session.read(cx).view().selection.len();
        div()
            .id("diagram-toolbar-actions")
            .flex()
            .flex_row()
            .flex_1()
            .min_w_0()
            .flex_wrap()
            .items_center()
            .gap(px(4.0))
            .child(self.tool_button(
                "toolbar-library",
                "diagram_studio.panels.toolbar.library",
                false,
                false,
                cx,
                Self::open_library,
            ))
            .child(self.tool_button(
                "toolbar-undo",
                "diagram_studio.panels.toolbar.undo",
                !can_undo,
                false,
                cx,
                Self::undo,
            ))
            .child(self.tool_button(
                "toolbar-redo",
                "diagram_studio.panels.toolbar.redo",
                !can_redo,
                false,
                cx,
                Self::redo,
            ))
            .child(self.tool_button(
                "toolbar-new-entity",
                "diagram_studio.panels.toolbar.new_entity",
                !session_open,
                false,
                cx,
                Self::new_entity,
            ))
            .child(self.tool_button(
                "toolbar-add-column",
                "diagram_studio.panels.toolbar.add_column",
                !session_open || selection_len == 0,
                false,
                cx,
                Self::add_column,
            ))
            .child(self.tool_button(
                "toolbar-add-note",
                "diagram_studio.panels.toolbar.add_note",
                !session_open,
                false,
                cx,
                Self::add_note,
            ))
            .child(self.tool_button(
                "toolbar-add-area",
                "diagram_studio.panels.toolbar.add_area",
                !session_open,
                false,
                cx,
                Self::add_area,
            ))
            .child(self.tool_button(
                "toolbar-relationship-mode",
                "diagram_studio.panels.toolbar.relationship_mode",
                !session_open,
                self.relationship_mode,
                cx,
                Self::toggle_relationship_mode,
            ))
            .child(self.layout_menu_button(!session_open, cx))
            .child(self.tool_button(
                "toolbar-fit",
                "diagram_studio.panels.toolbar.fit",
                false,
                false,
                cx,
                Self::fit,
            ))
            .child(self.tool_button(
                "toolbar-dbml",
                "diagram_studio.panels.toolbar.dbml",
                !session_open,
                self.dbml_open,
                cx,
                Self::toggle_dbml,
            ))
            .child(self.tool_button(
                "toolbar-refresh",
                "workbench.schema_design.toolbar.compare",
                !session_open,
                false,
                cx,
                Self::refresh,
            ))
            .child(self.tool_button(
                "toolbar-ai-convert",
                "diagram_studio.panels.toolbar.ai_convert",
                !session_open,
                false,
                cx,
                Self::ai_convert,
            ))
            .child(self.tool_button(
                "toolbar-save",
                "diagram_studio.panels.toolbar.save",
                !session_open,
                false,
                cx,
                Self::save,
            ))
            .child(self.menu_button(
                "toolbar-import",
                "diagram_studio.panels.toolbar.import_menu",
                true,
                cx,
            ))
            .child(self.menu_button(
                "toolbar-export",
                "diagram_studio.panels.toolbar.export_menu",
                false,
                cx,
            ))
            .child(
                div()
                    .id("toolbar-zoom")
                    .px(px(6.0))
                    .text_size(px(11.0))
                    .child(self.zoom_percent(cx)),
            )
            .into_any_element()
    }
}

fn fill_layout_menu(
    menu: gpui_component::menu::PopupMenu,
    host: Entity<DiagramToolbar>,
) -> gpui_component::menu::PopupMenu {
    let mut menu = menu.label(text("diagram_studio.panels.toolbar.auto_layout_menu"));
    for (mode, key) in [
        (
            LayoutMode::DependencyLayered,
            "diagram_studio.panels.toolbar.layout_layered",
        ),
        (
            LayoutMode::CompactGrid,
            "diagram_studio.panels.toolbar.layout_grid",
        ),
    ] {
        let host = host.clone();
        menu = menu.item(
            PopupMenuItem::new(text(key)).on_click(move |_ev, _window, app| {
                host.update(app, |_toolbar, cx| {
                    cx.emit(PanelEvent::AutoLayoutRequested(mode))
                });
            }),
        );
    }
    menu
}

fn fill_import_menu(
    menu: gpui_component::menu::PopupMenu,
    host: Entity<DiagramToolbar>,
) -> gpui_component::menu::PopupMenu {
    let mut menu = menu.label(text("diagram_studio.panels.toolbar.import_menu"));
    for (format, key) in [
        (
            ImportFormat::NativeContainer,
            "diagram_studio.panels.toolbar.import_native",
        ),
        (
            ImportFormat::Json,
            "diagram_studio.panels.toolbar.import_json",
        ),
        (
            ImportFormat::SqlDdl,
            "diagram_studio.panels.toolbar.import_sql",
        ),
        (
            ImportFormat::Dbml,
            "diagram_studio.panels.toolbar.import_dbml",
        ),
        (
            ImportFormat::SmartQueryJson,
            "diagram_studio.panels.toolbar.import_smart_query",
        ),
        (
            ImportFormat::DesignText,
            "workbench.schema_design.toolbar.import_design_file",
        ),
    ] {
        let host = host.clone();
        menu = menu.item(
            PopupMenuItem::new(text(key)).on_click(move |_ev, _window, app| {
                host.update(app, |_toolbar, cx| {
                    cx.emit(PanelEvent::ImportRequested(format))
                });
            }),
        );
    }
    let copy_host = host;
    menu.separator().item(
        PopupMenuItem::new(text("diagram_studio.panels.toolbar.copy_smart_query")).on_click(
            move |_ev, _window, app| {
                copy_host.update(app, |_toolbar, cx| {
                    cx.emit(PanelEvent::CopySmartQueryRequested)
                });
            },
        ),
    )
}

fn fill_export_menu(
    menu: gpui_component::menu::PopupMenu,
    host: Entity<DiagramToolbar>,
) -> gpui_component::menu::PopupMenu {
    let mut menu = menu.label(text("diagram_studio.panels.toolbar.export_menu"));
    for (format, key) in [
        (
            ExportFormat::NativeContainer,
            "diagram_studio.panels.toolbar.export_native",
        ),
        (
            ExportFormat::Json,
            "diagram_studio.panels.toolbar.export_json",
        ),
        (
            ExportFormat::Svg,
            "diagram_studio.panels.toolbar.export_svg",
        ),
        (
            ExportFormat::Png,
            "diagram_studio.panels.toolbar.export_png",
        ),
        (
            ExportFormat::SqlDdl,
            "diagram_studio.panels.toolbar.export_sql",
        ),
        (
            ExportFormat::Dbml,
            "diagram_studio.panels.toolbar.export_dbml",
        ),
        (
            ExportFormat::DesignText,
            "workbench.schema_design.toolbar.export_design_file",
        ),
    ] {
        let host = host.clone();
        menu = menu.item(
            PopupMenuItem::new(text(key)).on_click(move |_ev, _window, app| {
                host.update(app, |_toolbar, cx| {
                    cx.emit(PanelEvent::ExportRequested(format))
                });
            }),
        );
    }
    menu
}

impl Render for DiagramToolbar {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl gpui::IntoElement {
        div()
            .id("diagram-toolbar")
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .px(px(8.0))
            .py(px(4.0))
            // The buttons wrap when a panel takes part of the width.
            .min_h(px(36.0))
            .border_b_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().background)
            .child(
                div()
                    .id("toolbar-title")
                    .flex_shrink_0()
                    .text_size(px(13.0))
                    .child(self.title(cx)),
            )
            .child(
                div()
                    .id("toolbar-save-state")
                    .flex_shrink_0()
                    .text_size(px(11.0))
                    .child(text(self.save_state_key(cx))),
            )
            .child(self.render_buttons(cx))
            .into_any_element()
    }
}
