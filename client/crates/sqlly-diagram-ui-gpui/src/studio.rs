//! The composed studio root: canvas + panels + optional split DBML editor in a
//! resizable split, the session wiring and the keyboard shortcuts (Spec §9).

use std::collections::BTreeMap;
use std::sync::Arc;

use gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, InteractiveElement as _, IntoElement as _,
    ParentElement as _, Render, Styled as _, Window, actions, div, px,
};
use gpui_component::resizable::h_resizable;
use gpui_component::{ActiveTheme, resizable_panel};

use crate::canvas::{CanvasEvent, DiagramCanvas};
use crate::panels::dbml_editor::DbmlEditorPanel;
use crate::panels::entity_list::EntityListPanel;
use crate::panels::inspector::InspectorPanel;
use crate::panels::status_bar::StatusBar;
use crate::panels::toolbar::{Clock, DiagramToolbar};
use crate::panels::{ExportFormat, ImportFormat, ImportPayload, InspectorTarget, fmt, text};
use crate::panels::{PanelEvent, UndoHistory, commands, io};
use sqlly_diagram_client::{ClientEvent, DiagramSession};
use sqlly_diagram_geometry::Rect as GeoRect;
use sqlly_diagram_geometry::UNITS_PER_PIXEL;
use sqlly_diagram_geometry::layout::LayoutMode;
use sqlly_diagram_model::{
    Diagram, LogicalPx, Point as ModelPoint, Rect as ModelRect, Size as ModelSize,
};

actions!(diagram_studio, [Undo, Redo, SaveDiagram, NewEntity]);

/// Default world offset for studio-level entity duplication (32 logical px).
const DUPLICATE_OFFSET: ModelPoint = ModelPoint {
    x: LogicalPx(32 * UNITS_PER_PIXEL),
    y: LogicalPx(32 * UNITS_PER_PIXEL),
};
/// Default size for newly created notes (180x100 logical px).
const DEFAULT_NOTE_SIZE: ModelSize = ModelSize {
    w: LogicalPx(180 * UNITS_PER_PIXEL),
    h: LogicalPx(100 * UNITS_PER_PIXEL),
};
/// Default size for newly created empty areas (260x180 logical px).
const DEFAULT_AREA_SIZE: ModelSize = ModelSize {
    w: LogicalPx(260 * UNITS_PER_PIXEL),
    h: LogicalPx(180 * UNITS_PER_PIXEL),
};
/// Padding around selected entities when creating an enclosing area (24 logical px).
const AREA_PADDING_RAW: i64 = 24 * UNITS_PER_PIXEL;

/// What the studio hands its host (the app window that owns the transport
/// and the canvas): finished exports, parsed imports, canvas requests.
#[derive(Clone, Debug)]
pub enum StudioEvent {
    /// The toolbar's fit button asked the canvas to fit the view; the host
    /// forwards this to the canvas view it injected.
    FitRequested,
    /// The relationship draw-mode toggled; the canvas host enables the
    /// relationship drag flow while this is on.
    RelationshipModeChanged(bool),
    /// An export codec produced an artifact; the host shows the save dialog
    /// and writes the bytes.
    ExportProduced(Box<crate::panels::ExportArtifact>),
    /// An import decoded into a fresh diagram; the host decides whether to
    /// swap it in (a new session/room) or show it read-only.
    ImportOpened(Box<Diagram>),
    /// The user asked to refresh live schema metadata from the database source.
    RefreshRequested,
    /// The user asked to open the diagram library / switcher.
    LibraryRequested,
    /// The user asked to copy the read-only smart-query SQL for the current
    /// diagram's dialect (payload is the SQL text to place on the clipboard).
    CopySmartQuery(String),
    /// The user asked to launch AI dialect / schema conversion.
    AiConvertRequested,
}

/// The host's save hook: persists the handed-in document.
pub type SaveHook = Arc<dyn Fn(&Diagram)>;

/// The host hooks the studio needs: file dialogs live at the app level
/// (Spec §10 wiring is the io call; the dialog is the host's).
#[derive(Clone, Default)]
pub struct DiagramIoHooks {
    /// Asks the host for an import file's bytes; `Ok(None)` = cancelled.
    pub import_source: Option<crate::panels::ImportSource>,
    /// Hands a finished export to the host.
    pub export_sink: Option<crate::panels::ExportSink>,
    /// The save action (Cmd+S / the save button): the host persists the
    /// current document (the storage crate owns how; the UI never writes
    /// storage directly, Spec §1).
    pub save_diagram: Option<SaveHook>,
}

/// The composed Diagram Studio root view.
pub struct DiagramStudioView {
    session: Entity<DiagramSession>,
    history: Entity<UndoHistory>,
    clock: Clock,
    canvas: Option<gpui::AnyView>,
    bound_canvas: Option<Entity<DiagramCanvas>>,
    canvas_subscription: Option<gpui::Subscription>,
    toolbar: Entity<DiagramToolbar>,
    entity_list: Entity<EntityListPanel>,
    inspector: Entity<InspectorPanel>,
    dbml_editor: Entity<DbmlEditorPanel>,
    dbml_open: bool,
    dbml_needs_sync: bool,
    status: Entity<StatusBar>,
    io_hooks: DiagramIoHooks,
}

impl EventEmitter<StudioEvent> for DiagramStudioView {}

impl DiagramStudioView {
    /// A studio over `session` with the canvas injected (or `None` for the
    /// placeholder center pane). `clock` is the host's `now_ms` source — the
    /// session is runtime-neutral and takes time from the host, never from
    /// a system call.
    #[must_use]
    pub fn new(
        session: Entity<DiagramSession>,
        canvas: Option<gpui::AnyView>,
        clock: Clock,
        io_hooks: DiagramIoHooks,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let history = cx.new(|_| UndoHistory::new());
        let toolbar =
            cx.new(|_| DiagramToolbar::new(session.clone(), history.clone(), clock.clone()));
        let entity_list =
            cx.new(|cx| EntityListPanel::new(session.clone(), clock.clone(), window, cx));
        let inspector =
            cx.new(|cx| InspectorPanel::new(session.clone(), clock.clone(), window, cx));
        let dbml_editor =
            cx.new(|cx| DbmlEditorPanel::new(session.clone(), clock.clone(), window, cx));
        let status = cx.new(|_| StatusBar::new(session.clone()));

        cx.subscribe(&toolbar, |this, _toolbar, event: &PanelEvent, cx| {
            this.handle_panel_event(event, cx);
        })
        .detach();
        cx.subscribe(&entity_list, |this, _panel, event: &PanelEvent, cx| {
            this.handle_panel_event(event, cx);
        })
        .detach();
        cx.subscribe(&inspector, |this, _panel, event: &PanelEvent, cx| {
            this.handle_panel_event(event, cx);
        })
        .detach();
        cx.subscribe(&dbml_editor, |this, _panel, event: &PanelEvent, cx| {
            this.handle_panel_event(event, cx);
        })
        .detach();

        let mut studio = Self {
            session,
            history,
            clock,
            canvas: None,
            bound_canvas: None,
            canvas_subscription: None,
            toolbar,
            entity_list,
            inspector,
            dbml_editor,
            dbml_open: false,
            dbml_needs_sync: true,
            status,
            io_hooks,
        };
        if let Some(view) = canvas {
            studio.set_canvas(view, cx);
        }
        studio
    }

    /// The session the studio owns (the host and the injected canvas read
    /// the same entity).
    #[must_use]
    pub fn session(&self) -> Entity<DiagramSession> {
        self.session.clone()
    }

    /// The shared undo history (tests and the toolbar read the stacks).
    #[must_use]
    pub fn history(&self) -> Entity<UndoHistory> {
        self.history.clone()
    }

    /// The toolbar (the canvas host reads the relationship-mode state).
    #[must_use]
    pub fn toolbar(&self) -> Entity<DiagramToolbar> {
        self.toolbar.clone()
    }

    /// The entity list panel (the host may focus its search field).
    #[must_use]
    pub fn entity_list(&self) -> Entity<EntityListPanel> {
        self.entity_list.clone()
    }

    /// The inspector panel.
    #[must_use]
    pub fn inspector(&self) -> Entity<InspectorPanel> {
        self.inspector.clone()
    }

    /// The split DBML editor panel.
    #[must_use]
    pub fn dbml_editor(&self) -> Entity<DbmlEditorPanel> {
        self.dbml_editor.clone()
    }

    /// Whether the split DBML editor pane is currently visible.
    #[must_use]
    pub fn dbml_open(&self) -> bool {
        self.dbml_open
    }

    /// The status bar.
    #[must_use]
    pub fn status_bar(&self) -> Entity<StatusBar> {
        self.status.clone()
    }

    /// Swap the injected canvas (the host does this once the canvas view is
    /// built, or after an import opened a new document). When `canvas` is a
    /// [`DiagramCanvas`], the studio automatically binds undo history,
    /// selection sync, Fit and Relationship Mode to it.
    pub fn set_canvas(&mut self, canvas: gpui::AnyView, cx: &mut Context<Self>) {
        if let Ok(typed) = canvas.clone().downcast::<DiagramCanvas>() {
            self.bind_canvas(&typed, cx);
        } else {
            self.bound_canvas = None;
            self.canvas_subscription = None;
        }
        self.canvas = Some(canvas);
        cx.notify();
    }

    /// Installs a [`DiagramCanvas`] as the center pane and wires it to the
    /// studio's undo history, Fit button, Relationship Mode toggle and panel
    /// refresh cycle.
    pub fn set_diagram_canvas(&mut self, canvas: Entity<DiagramCanvas>, cx: &mut Context<Self>) {
        self.set_canvas(canvas.into(), cx);
    }

    /// Subscribes the studio to `canvas`'s [`CanvasEvent`]s and forwards
    /// toolbar Fit / Relationship Mode requests to it.
    pub fn bind_canvas(&mut self, canvas: &Entity<DiagramCanvas>, cx: &mut Context<Self>) {
        let subscription = cx.subscribe(canvas, |this, _canvas, event: &CanvasEvent, cx| {
            this.handle_canvas_event(event, cx);
        });
        self.bound_canvas = Some(canvas.clone());
        self.canvas_subscription = Some(subscription);
    }

    /// The injected canvas, if any.
    #[must_use]
    pub fn canvas(&self) -> Option<&gpui::AnyView> {
        self.canvas.as_ref()
    }

    /// Install the io hooks after construction.
    pub fn set_io_hooks(&mut self, hooks: DiagramIoHooks) {
        self.io_hooks = hooks;
    }

    /// Whether the root shows the empty state (no diagram bound to the
    /// session — the open/import surface, Spec §10).
    #[must_use]
    pub fn shows_empty_state(&self, cx: &App) -> bool {
        self.session.read(cx).diagram_id().is_none()
    }

    /// The status bar's error line, if any (the host reads it for its own
    /// toasts; tests assert on it).
    #[must_use]
    pub fn last_error(&self, cx: &App) -> Option<String> {
        self.status.read(cx).error_text()
    }

    /// Toggles the split DBML editor pane visibility.
    pub fn toggle_dbml(&mut self, cx: &mut Context<Self>) {
        self.dbml_open = !self.dbml_open;
        if self.dbml_open {
            self.dbml_needs_sync = true;
        }
        let open = self.dbml_open;
        self.toolbar
            .update(cx, |toolbar, cx| toolbar.set_dbml_open(open, cx));
        cx.notify();
    }

    /// Explicitly directs the inspector to `target` (or `None` to follow
    /// automatic selection).
    pub fn set_inspector_target(
        &mut self,
        target: Option<InspectorTarget>,
        cx: &mut Context<Self>,
    ) {
        self.inspector
            .update(cx, |inspector, cx| inspector.set_target(target, cx));
        cx.notify();
    }

    /// The keyboard bindings for the studio's actions. The host calls this
    /// once at startup; the bindings are scoped to the `DiagramStudio` key
    /// context (the studio root sets it), so they fire only while the
    /// studio has focus.
    pub fn register_keybindings(cx: &mut App) {
        use gpui::KeyBinding;
        #[cfg(target_os = "macos")]
        let bindings = [
            KeyBinding::new("cmd-z", Undo, Some("DiagramStudio")),
            KeyBinding::new("cmd-shift-z", Redo, Some("DiagramStudio")),
            KeyBinding::new("cmd-s", SaveDiagram, Some("DiagramStudio")),
            KeyBinding::new("cmd-n", NewEntity, Some("DiagramStudio")),
        ];
        #[cfg(not(target_os = "macos"))]
        let bindings = [
            KeyBinding::new("ctrl-z", Undo, Some("DiagramStudio")),
            KeyBinding::new("ctrl-shift-z", Redo, Some("DiagramStudio")),
            KeyBinding::new("ctrl-s", SaveDiagram, Some("DiagramStudio")),
            KeyBinding::new("ctrl-n", NewEntity, Some("DiagramStudio")),
        ];
        cx.bind_keys(bindings);
    }

    /// Absorb the session's client events: the host pumps the transport and
    /// hands the events over (tests drive this directly). Updates the undo
    /// history, surfaces rejections and refreshes the panels.
    pub fn pump(&mut self, events: Vec<ClientEvent>, cx: &mut Context<Self>) {
        if events.is_empty() {
            return;
        }
        let mut needs_panel_refresh = false;
        for event in events {
            match event {
                ClientEvent::BatchCommitted {
                    command_id, own, ..
                } => {
                    let effect = self
                        .history
                        .update(cx, |history, _| history.on_committed(command_id, own));
                    match effect {
                        crate::panels::HistoryEffect::Action(_)
                        | crate::panels::HistoryEffect::Undo(_)
                        | crate::panels::HistoryEffect::Redo(_) => {
                            self.status.update(cx, |status, cx| status.clear_error(cx));
                            needs_panel_refresh = true;
                        }
                        crate::panels::HistoryEffect::RemoteCommit => {
                            self.dbml_needs_sync = true;
                            needs_panel_refresh = true;
                        }
                        crate::panels::HistoryEffect::Untracked => {
                            if !own {
                                self.dbml_needs_sync = true;
                            }
                            needs_panel_refresh = true;
                        }
                    }
                }
                ClientEvent::BatchRejected {
                    command_id,
                    rejection,
                } => {
                    let restored = self
                        .history
                        .update(cx, |history, _| history.on_rejected(command_id));
                    if !restored {
                        let detail = if rejection.message.is_empty() {
                            format!("code {}", rejection.code)
                        } else {
                            rejection.message.clone()
                        };
                        self.report_rejection(&detail, cx);
                    }
                    self.dbml_needs_sync = true;
                    needs_panel_refresh = true;
                }
                ClientEvent::SessionOpen { .. } | ClientEvent::SnapshotApplied { .. } => {
                    self.history
                        .update(cx, |history, _| *history = UndoHistory::new());
                    self.dbml_needs_sync = true;
                    needs_panel_refresh = true;
                }
                ClientEvent::ResyncRequired { .. } => {
                    needs_panel_refresh = true;
                }
                _ => {}
            }
        }
        if needs_panel_refresh {
            self.refresh_panels(cx);
        }
    }

    fn report_rejection(&mut self, detail: &str, cx: &mut Context<Self>) {
        self.status.update(cx, |status, cx| {
            status.set_error(
                fmt(
                    "diagram_studio.panels.io.action_failed",
                    &[("error", detail)],
                ),
                cx,
            );
        });
    }

    fn refresh_panels(&mut self, cx: &mut Context<Self>) {
        self.entity_list
            .update(cx, |panel, cx| panel.cancel_rename(cx));
        self.inspector.update(cx, |panel, cx| panel.sync_target(cx));
        cx.notify();
    }

    fn record_submission(
        &mut self,
        submission: &commands::StagedSubmission,
        cx: &mut Context<Self>,
    ) {
        self.history.update(cx, |history, _| {
            history.record_submitted(
                submission.command_id,
                submission.subject,
                submission.operations.clone(),
                submission.inverse_ops.clone(),
            );
        });
        self.status.update(cx, |status, cx| status.clear_error(cx));
        if operations_affect_dbml(&submission.operations) {
            self.dbml_needs_sync = true;
        }
    }

    // -- canvas + panel event handling ------------------------------------------

    fn handle_canvas_event(&mut self, event: &CanvasEvent, cx: &mut Context<Self>) {
        match event {
            CanvasEvent::Staged(submission) => {
                let layout_only = !operations_affect_dbml(&submission.operations);
                self.record_submission(submission, cx);
                if layout_only {
                    // Pure coordinate/presentation moves don't change inspector
                    // or entity-list fields — notify studio/toolbar only.
                    cx.notify();
                } else {
                    self.refresh_panels(cx);
                }
            }
            CanvasEvent::ActionFailed(message) => {
                self.status
                    .update(cx, |status, cx| status.set_error(message.clone(), cx));
            }
            CanvasEvent::SelectionChanged => {
                self.entity_list
                    .update(cx, |panel, cx| panel.cancel_rename(cx));
                self.inspector.update(cx, |inspector, cx| {
                    inspector.set_target(None, cx);
                    inspector.sync_target(cx);
                });
                cx.notify();
            }
            CanvasEvent::AnnotationSelected(target) => {
                self.set_inspector_target(*target, cx);
            }
            CanvasEvent::RelationshipModeChanged(on) => {
                self.toolbar
                    .update(cx, |toolbar, cx| toolbar.set_relationship_mode(*on, cx));
                cx.emit(StudioEvent::RelationshipModeChanged(*on));
            }
        }
    }

    fn handle_panel_event(&mut self, event: &PanelEvent, cx: &mut Context<Self>) {
        match event {
            PanelEvent::Staged(submission) => {
                self.record_submission(submission, cx);
                self.refresh_panels(cx);
            }
            PanelEvent::SessionMutated => {
                self.status.update(cx, |status, cx| status.clear_error(cx));
                if let Some(canvas) = self.bound_canvas.clone() {
                    canvas.update(cx, |canvas, cx| canvas.sync_selection_from_session(cx));
                }
                self.refresh_panels(cx);
            }
            PanelEvent::ActionFailed(message) => {
                self.status
                    .update(cx, |status, cx| status.set_error(message.clone(), cx));
            }
            PanelEvent::FitRequested => {
                if let Some(canvas) = self.bound_canvas.clone() {
                    canvas.update(cx, |canvas, cx| {
                        canvas.fit_to_content(cx);
                        cx.notify();
                    });
                }
                cx.emit(StudioEvent::FitRequested);
            }
            PanelEvent::UndoRequested => self.undo(cx),
            PanelEvent::RedoRequested => self.redo(cx),
            PanelEvent::ImportRequested(format) => self.request_import(*format, cx),
            PanelEvent::ExportRequested(format) => self.request_export(*format, cx),
            PanelEvent::SaveRequested => self.save(cx),
            PanelEvent::RelationshipModeToggled(on) => {
                if let Some(canvas) = self.bound_canvas.clone() {
                    canvas.update(cx, |canvas, cx| canvas.set_relationship_mode(*on, cx));
                }
                cx.emit(StudioEvent::RelationshipModeChanged(*on));
            }
            PanelEvent::AutoLayoutRequested(mode) => self.auto_layout(*mode, cx),
            PanelEvent::AddNoteRequested => self.add_note(cx),
            PanelEvent::AddAreaRequested => self.add_area(cx),
            PanelEvent::RefreshRequested => cx.emit(StudioEvent::RefreshRequested),
            PanelEvent::LibraryRequested => cx.emit(StudioEvent::LibraryRequested),
            PanelEvent::DbmlToggled => self.toggle_dbml(cx),
            PanelEvent::CopySmartQueryRequested => {
                let dialect = self.session.read(cx).optimistic().dialect;
                if let Some(sql) = sqlly_diagram_io::smart_query::smart_query_sql(dialect) {
                    cx.emit(StudioEvent::CopySmartQuery(sql.to_owned()));
                }
            }
            PanelEvent::AiConvertRequested => cx.emit(StudioEvent::AiConvertRequested),
            PanelEvent::FocusEntity(entity_id) => {
                if let Some(canvas) = self.bound_canvas.clone() {
                    canvas.update(cx, |canvas, cx| canvas.focus_entity(*entity_id, cx));
                }
            }
            PanelEvent::InspectTargetChanged(target) => {
                if let InspectorTarget::Entity(entity_id) = *target {
                    self.session.update(cx, |session, _| {
                        session.view_mut().selection = vec![entity_id];
                    });
                    if let Some(canvas) = self.bound_canvas.clone() {
                        canvas.update(cx, |canvas, cx| canvas.sync_selection_from_session(cx));
                    }
                }
                self.set_inspector_target(Some(*target), cx);
            }
        }
    }

    // -- the actions the shortcuts and panels share --------------------------------

    /// Undo: pops the last committed action and submits its inverse
    /// operations as a new batch. The commit moves the entry to the redo
    /// stack; a rejection restores it.
    pub fn undo(&mut self, cx: &mut Context<Self>) {
        let Some(entry) = self.history.update(cx, |history, _| history.pop_undo()) else {
            return;
        };
        let now = (self.clock)();
        let undo_ops = entry.undo_ops.clone();
        let session = self.session.clone();
        let staged = session.update(cx, |session, _| {
            commands::submit_staged(session, entry.subject, undo_ops, now)
        });
        match staged {
            Ok(submission) => {
                let affects_dbml = operations_affect_dbml(&submission.operations);
                self.history.update(cx, |history, _| {
                    history.record_undo_submitted(submission.command_id, entry);
                });
                if affects_dbml {
                    self.dbml_needs_sync = true;
                }
            }
            Err(error) => {
                self.history
                    .update(cx, |history, _| history.push_undo_entry(entry));
                self.status.update(cx, |status, cx| {
                    status.set_error(stage_failed_message(&error), cx)
                });
            }
        }
        self.refresh_panels(cx);
    }

    /// Redo: pops the last undone action and resubmits its original
    /// operations (the engine revalidates and re-expands them).
    pub fn redo(&mut self, cx: &mut Context<Self>) {
        let Some(entry) = self.history.update(cx, |history, _| history.pop_redo()) else {
            return;
        };
        let now = (self.clock)();
        let redo_ops = entry.redo_ops.clone();
        let session = self.session.clone();
        let staged = session.update(cx, |session, _| {
            commands::submit_staged(session, entry.subject, redo_ops, now)
        });
        match staged {
            Ok(submission) => {
                let affects_dbml = operations_affect_dbml(&submission.operations);
                self.history.update(cx, |history, _| {
                    history.record_redo_submitted(submission.command_id, entry);
                });
                if affects_dbml {
                    self.dbml_needs_sync = true;
                }
            }
            Err(error) => {
                self.history
                    .update(cx, |history, _| history.push_redo_entry(entry));
                self.status.update(cx, |status, cx| {
                    status.set_error(stage_failed_message(&error), cx)
                });
            }
        }
        self.refresh_panels(cx);
    }

    /// Save: hands the current optimistic document to the host's save hook
    /// (the storage layer owns persistence, Spec §1).
    pub fn save(&mut self, cx: &mut Context<Self>) {
        let Some(save) = self.io_hooks.save_diagram.clone() else {
            return;
        };
        let diagram = self.session.read(cx).optimistic().clone();
        save(&diagram);
        self.status.update(cx, |status, cx| status.clear_error(cx));
        cx.notify();
    }

    /// New entity via the toolbar or the shortcut: stage a table in the
    /// first schema, or create the dialect's default schema + first table
    /// atomically on a blank diagram.
    pub fn new_entity(&mut self, cx: &mut Context<Self>) {
        let now = (self.clock)();
        let session = self.session.clone();
        let staged = session.update(cx, |session, _| {
            commands::stage_new_entity_or_default_schema(session, now)
        });
        match staged {
            Ok(submission) => {
                self.record_submission(&submission, cx);
                self.refresh_panels(cx)
            }
            Err(error) => self.status.update(cx, |status, cx| {
                status.set_error(stage_failed_message(&error), cx)
            }),
        }
    }

    /// Adds a free-standing note near the current camera origin and inspects it.
    pub fn add_note(&mut self, cx: &mut Context<Self>) {
        let pan = self.session.read(cx).view().camera.pan;
        let rect = ModelRect {
            origin: ModelPoint {
                x: LogicalPx(pan.x.0.saturating_add(48 * UNITS_PER_PIXEL)),
                y: LogicalPx(pan.y.0.saturating_add(48 * UNITS_PER_PIXEL)),
            },
            size: DEFAULT_NOTE_SIZE,
        };
        let now = (self.clock)();
        let session = self.session.clone();
        let staged = session.update(cx, |session, _| {
            commands::stage_add_note(session, rect, now)
        });
        match staged {
            Ok(submission) => {
                if let Some(sqlly_diagram_client::engine_api::Operation::SetNote(
                    sqlly_diagram_client::engine_api::NoteChange::Set(note),
                )) = submission.operations.first()
                {
                    self.set_inspector_target(Some(InspectorTarget::Note(note.id)), cx);
                }
                self.record_submission(&submission, cx);
                self.refresh_panels(cx);
            }
            Err(error) => self.status.update(cx, |status, cx| {
                status.set_error(stage_failed_message(&error), cx)
            }),
        }
    }

    /// Adds an area wrapping the currently selected entities (or an empty area
    /// near the camera origin when nothing is selected) and inspects it.
    pub fn add_area(&mut self, cx: &mut Context<Self>) {
        let (members, rect) = {
            let session = self.session.read(cx);
            let members = session.view().selection.clone();
            let diagram = session.optimistic();
            let empty_drag = BTreeMap::new();
            let bounds = if members.is_empty() {
                None
            } else {
                GeoRect::bounding_rect(
                    members
                        .iter()
                        .filter_map(|&id| sqlly_diagram_scene::card_rect(diagram, id, &empty_drag)),
                )
            };
            let rect = match bounds {
                Some(b) => ModelRect {
                    origin: ModelPoint {
                        x: LogicalPx(b.origin.x.raw().saturating_sub(AREA_PADDING_RAW)),
                        y: LogicalPx(b.origin.y.raw().saturating_sub(AREA_PADDING_RAW)),
                    },
                    size: ModelSize {
                        w: LogicalPx(b.size.w.raw().saturating_add(AREA_PADDING_RAW * 2)),
                        h: LogicalPx(b.size.h.raw().saturating_add(AREA_PADDING_RAW * 2)),
                    },
                },
                None => {
                    let pan = session.view().camera.pan;
                    ModelRect {
                        origin: ModelPoint {
                            x: LogicalPx(pan.x.0.saturating_add(32 * UNITS_PER_PIXEL)),
                            y: LogicalPx(pan.y.0.saturating_add(32 * UNITS_PER_PIXEL)),
                        },
                        size: DEFAULT_AREA_SIZE,
                    }
                }
            };
            (members, rect)
        };
        let now = (self.clock)();
        let session = self.session.clone();
        let staged = session.update(cx, |session, _| {
            commands::stage_add_area(session, members, rect, now)
        });
        match staged {
            Ok(submission) => {
                if let Some(sqlly_diagram_client::engine_api::Operation::SetArea(
                    sqlly_diagram_client::engine_api::AreaChange::Set(area),
                )) = submission.operations.first()
                {
                    self.set_inspector_target(Some(InspectorTarget::Area(area.id)), cx);
                }
                self.record_submission(&submission, cx);
                self.refresh_panels(cx);
            }
            Err(error) => self.status.update(cx, |status, cx| {
                status.set_error(stage_failed_message(&error), cx)
            }),
        }
    }

    /// Duplicates the currently selected entities (+ internal relationships)
    /// as one undoable batch.
    pub fn duplicate_selection(&mut self, cx: &mut Context<Self>) {
        let entities = self.session.read(cx).view().selection.clone();
        if entities.is_empty() {
            return;
        }
        let now = (self.clock)();
        let session = self.session.clone();
        let staged = session.update(cx, |session, _| {
            commands::stage_duplicate_entities(session, &entities, DUPLICATE_OFFSET, now)
        });
        match staged {
            Ok(submission) => {
                self.record_submission(&submission, cx);
                self.refresh_panels(cx);
            }
            Err(error) => self.status.update(cx, |status, cx| {
                status.set_error(stage_failed_message(&error), cx)
            }),
        }
    }

    /// Runs deterministic auto-layout over all visible entities and stages the
    /// resulting positions as a single undoable `MoveEntities` batch.
    pub fn auto_layout(&mut self, mode: LayoutMode, cx: &mut Context<Self>) {
        let now = (self.clock)();
        let session = self.session.clone();
        let staged = session.update(cx, |session, _| {
            commands::stage_auto_layout(session, mode, now)
        });
        match staged {
            Ok(Some(submission)) => {
                self.record_submission(&submission, cx);
                self.refresh_panels(cx);
            }
            Ok(None) => {}
            Err(error) => self.status.update(cx, |status, cx| {
                status.set_error(stage_failed_message(&error), cx)
            }),
        }
    }

    // -- import/export --------------------------------------------------------

    /// Import through the hooks: asks the host for a payload, decodes it
    /// and reports the fresh diagram through [`StudioEvent::ImportOpened`].
    /// The host decides to swap it in as a new document.
    pub fn request_import(&mut self, format: ImportFormat, cx: &mut Context<Self>) {
        let Some(source) = self.io_hooks.import_source.clone() else {
            return;
        };
        let answer = source(format, cx);
        cx.spawn(async move |this, cx| {
            let answer = answer.await;
            this.update(cx, |this, cx| match answer {
                Ok(Some(payload)) => this.import_payload(&payload, format, cx),
                Ok(None) => {}
                Err(message) => this
                    .status
                    .update(cx, |status, cx| status.set_error(message, cx)),
            })
            .ok();
        })
        .detach();
    }

    fn import_payload(
        &mut self,
        payload: &ImportPayload,
        format: ImportFormat,
        cx: &mut Context<Self>,
    ) {
        let fallback_dialect = self.session.read(cx).optimistic().dialect;
        match io::run_import(payload, format, fallback_dialect) {
            Ok(outcome) => {
                if outcome.diagnostics > 0 {
                    self.status.update(cx, |status, cx| {
                        status.set_error(
                            fmt(
                                "diagram_studio.panels.io.import_diagnostics",
                                &[("count", &outcome.diagnostics.to_string())],
                            ),
                            cx,
                        );
                    });
                }
                cx.emit(StudioEvent::ImportOpened(Box::new(outcome.diagram)));
            }
            Err(message) => self
                .status
                .update(cx, |status, cx| status.set_error(message, cx)),
        }
    }

    /// Export through the hooks: runs the codec over the current optimistic
    /// document and hands the artifact to the host's sink.
    pub fn request_export(&mut self, format: ExportFormat, cx: &mut Context<Self>) {
        let Some(sink) = self.io_hooks.export_sink.clone() else {
            return;
        };
        let session = self.session.read(cx);
        match io::run_export(session, format) {
            Ok(artifact) => {
                let written = sink(artifact, cx);
                cx.spawn(async move |this, cx| {
                    written.await;
                    // The host reads its result when the studio changes.
                    this.update(cx, |_, cx| cx.notify()).ok();
                })
                .detach();
            }
            Err(message) => self
                .status
                .update(cx, |status, cx| status.set_error(message, cx)),
        }
    }
}

/// True when any operation in `ops` can change emitted DBML (skipping pure
/// canvas layout moves and presentation tweaks).
fn operations_affect_dbml(ops: &[sqlly_diagram_client::engine_api::Operation]) -> bool {
    use sqlly_diagram_client::engine_api::Operation;
    ops.iter().any(|op| {
        !matches!(
            op,
            Operation::MoveEntities(_) | Operation::SetPresentation(_)
        )
    })
}

fn stage_failed_message(error: &commands::StageError) -> String {
    let detail = error
        .code()
        .map(str::to_owned)
        .unwrap_or_else(|| "stale-selection".to_owned());
    fmt(
        "diagram_studio.panels.io.action_failed",
        &[("error", detail.as_str())],
    )
}

impl Render for DiagramStudioView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl gpui::IntoElement {
        if self.session.read(cx).diagram_id().is_none() {
            return self.render_empty_state(cx);
        }
        if self.dbml_open && self.dbml_needs_sync {
            self.dbml_needs_sync = false;
            self.dbml_editor
                .update(cx, |editor, cx| editor.sync_if_clean(window, cx));
        }

        let split_id = if self.dbml_open {
            "diagram-studio-split-dbml"
        } else {
            "diagram-studio-split"
        };
        let mut split = h_resizable(split_id).child(
            resizable_panel()
                .size(px(250.0))
                .size_range(px(160.0)..px(480.0))
                .child(self.entity_list.clone()),
        );
        if self.dbml_open {
            split = split.child(
                resizable_panel()
                    .size(px(380.0))
                    .size_range(px(240.0)..px(640.0))
                    .child(self.dbml_editor.clone()),
            );
        }
        split = split.child(self.canvas_view(cx)).child(
            resizable_panel()
                .size(px(300.0))
                .size_range(px(200.0)..px(560.0))
                .child(self.inspector.clone()),
        );

        div()
            .key_context("DiagramStudio")
            .on_action(cx.listener(|this, _: &Undo, _window, cx| this.undo(cx)))
            .on_action(cx.listener(|this, _: &Redo, _window, cx| this.redo(cx)))
            .on_action(cx.listener(|this, _: &SaveDiagram, _window, cx| this.save(cx)))
            .on_action(cx.listener(|this, _: &NewEntity, _window, cx| this.new_entity(cx)))
            .flex()
            .flex_col()
            .size_full()
            .bg(cx.theme().background)
            .child(self.toolbar.clone())
            .child(split)
            .child(self.status.clone())
            .into_any_element()
    }
}

impl DiagramStudioView {
    /// The center pane: the injected canvas, or a placeholder when none is
    /// injected (the canvas wave's view is built by the host).
    fn canvas_view(&self, cx: &Context<Self>) -> gpui::AnyElement {
        match &self.canvas {
            Some(canvas) => canvas.clone().into_any_element(),
            None => div()
                .id("studio-canvas-placeholder")
                .flex()
                .flex_1()
                .items_center()
                .justify_center()
                .text_color(cx.theme().muted_foreground)
                .child(text("diagram_studio.studio.canvas_placeholder"))
                .into_any_element(),
        }
    }

    /// The studio-level empty state (no diagram open): the open/import
    /// actions of Spec §10 run through the registered import hooks.
    fn render_empty_state(&self, cx: &Context<Self>) -> gpui::AnyElement {
        div()
            .id("studio-empty-state")
            .flex()
            .flex_col()
            .size_full()
            .items_center()
            .justify_center()
            .gap(px(12.0))
            .bg(cx.theme().background)
            .child(
                div()
                    .text_size(px(16.0))
                    .child(text("diagram_studio.studio.empty_title")),
            )
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(cx.theme().muted_foreground)
                    .child(text("diagram_studio.studio.empty_hint")),
            )
            .into_any_element()
    }
}
