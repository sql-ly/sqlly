//! Split DBML editor panel: live DBML view of the diagram with sync-from-canvas
//! and atomic, undoable apply-to-canvas actions. All controls come from
//! `gpui-component`; every string renders through `sqlly_i18n` under
//! `diagram_studio.panels.dbml.*`.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AppContext as _, Context, Entity, EventEmitter, InteractiveElement as _, IntoElement as _,
    ParentElement as _, Render, SharedString, Styled as _, Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{InputEvent, Textarea, TextareaState};
use gpui_component::{ActiveTheme, Disableable as _, Sizable as _};
use sqlly_diagram_client::{DiagramSession, SessionState};
use sqlly_diagram_io::dbml::{emit_dbml, import_dbml};
use sqlly_diagram_io::sql::{DiagnosticSeverity, RandomIds};

use super::{PanelEvent, commands, fmt, text};
use crate::panels::toolbar::Clock;

/// Split DBML editor pane toggled from the studio toolbar.
pub struct DbmlEditorPanel {
    session: Entity<DiagramSession>,
    clock: Clock,
    input: Entity<TextareaState>,
    last_synced_dbml: String,
    last_synced_generation: Option<u64>,
    current_text: String,
    syncing: bool,
    diagnostic_count: usize,
    first_error: Option<(u32, u32, String)>,
}

impl EventEmitter<PanelEvent> for DbmlEditorPanel {}

impl DbmlEditorPanel {
    /// Creates a DBML editor. Initial DBML emission is deferred until the
    /// pane is opened and `sync_if_clean` / `sync_from_canvas` runs.
    #[must_use]
    pub fn new(
        session: Entity<DiagramSession>,
        clock: Clock,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder(text("diagram_studio.panels.dbml.placeholder"))
        });
        let watch = input.clone();
        cx.subscribe_in(
            &input,
            window,
            move |this, _state, event: &InputEvent, _window, cx| {
                if let InputEvent::Change = event {
                    if this.syncing {
                        return;
                    }
                    this.current_text = watch.read(cx).value().to_string();
                    this.refresh_diagnostics(cx);
                    cx.notify();
                }
            },
        )
        .detach();
        Self {
            session,
            clock,
            input,
            last_synced_dbml: String::new(),
            last_synced_generation: None,
            current_text: String::new(),
            syncing: false,
            diagnostic_count: 0,
            first_error: None,
        }
    }

    /// Whether the editor text differs from the last canvas sync/apply.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.current_text != self.last_synced_dbml
    }

    /// The current DBML text in the editor.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.current_text
    }

    /// Number of diagnostics reported by the latest parse.
    #[must_use]
    pub fn diagnostic_count(&self) -> usize {
        self.diagnostic_count
    }

    /// First error-severity diagnostic `(line, column, message)` if any.
    #[must_use]
    pub fn first_error(&self) -> Option<&(u32, u32, String)> {
        self.first_error.as_ref()
    }

    /// Programmatically replaces the DBML buffer (used by tests and host actions).
    pub fn set_text(&mut self, value: String, window: &mut Window, cx: &mut Context<Self>) {
        self.current_text = value.clone();
        self.syncing = true;
        self.input.update(cx, |state, cx| {
            state.set_value(value, window, cx);
        });
        self.syncing = false;
        self.refresh_diagnostics(cx);
        cx.notify();
    }

    /// Resets the editor text to the current optimistic diagram emitted as DBML.
    pub fn sync_from_canvas(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (opt_gen, emitted) = {
            let session = self.session.read(cx);
            (
                session.optimistic_generation(),
                emit_dbml(session.optimistic()).dbml,
            )
        };
        self.last_synced_generation = Some(opt_gen);
        if self.last_synced_dbml == emitted
            && self.current_text == emitted
            && self.diagnostic_count == 0
            && self.first_error.is_none()
        {
            return;
        }
        self.last_synced_dbml = emitted.clone();
        self.current_text = emitted.clone();
        self.syncing = true;
        self.input.update(cx, |state, cx| {
            state.set_value(emitted, window, cx);
        });
        self.syncing = false;
        self.diagnostic_count = 0;
        self.first_error = None;
        cx.notify();
    }

    /// Re-emits DBML into the clean buffer if the user has no unsaved edits in
    /// the DBML pane (called when canvas edits occur while the pane is clean).
    pub fn sync_if_clean(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_dirty() {
            return;
        }
        let opt_gen = self.session.read(cx).optimistic_generation();
        if self.last_synced_generation == Some(opt_gen) {
            return;
        }
        self.sync_from_canvas(window, cx);
    }

    /// Parses and stages the DBML buffer onto the canvas as one atomic undoable batch.
    pub fn apply_to_canvas(&mut self, cx: &mut Context<Self>) {
        let now = (self.clock)();
        let dbml = self.current_text.clone();
        let session = self.session.clone();
        let result = session.update(cx, |session, _| {
            commands::stage_apply_dbml(session, &dbml, now)
        });
        match result {
            Ok((submission, diagnostics)) => {
                self.last_synced_dbml = self.current_text.clone();
                self.last_synced_generation = Some(self.session.read(cx).optimistic_generation());
                self.diagnostic_count = diagnostics;
                self.first_error = None;
                cx.emit(PanelEvent::Staged(submission));
                cx.notify();
            }
            Err(error) => {
                self.refresh_diagnostics(cx);
                let detail = error
                    .code()
                    .map(str::to_owned)
                    .unwrap_or_else(|| "dbml-apply-failed".to_owned());
                cx.emit(PanelEvent::ActionFailed(fmt(
                    "diagram_studio.panels.io.action_failed",
                    &[("error", detail.as_str())],
                )));
                cx.notify();
            }
        }
    }

    fn refresh_diagnostics(&mut self, cx: &Context<Self>) {
        let diagram = self.session.read(cx).optimistic();
        let parsed = import_dbml(
            &self.current_text,
            diagram.dialect,
            diagram.id,
            &diagram.name,
            &mut RandomIds,
            None,
        );
        self.diagnostic_count = parsed.diagnostics.len();
        self.first_error = parsed
            .diagnostics
            .iter()
            .find(|d| d.severity == DiagnosticSeverity::Error)
            .map(|d| (d.line, d.column, d.message.clone()));
    }
}

impl Render for DbmlEditorPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl gpui::IntoElement {
        let session_open = self.session.read(cx).state() == SessionState::Open;
        let dirty = self.is_dirty();
        let diag_count = self.diagnostic_count;
        let first_err = self.first_error.clone();
        let host = cx.entity();
        let sync_host = host.clone();
        let apply_host = host;

        div()
            .id("dbml-editor-panel")
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .bg(cx.theme().background)
            .child(
                div()
                    .id("dbml-editor-header")
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .px(px(8.0))
                    .py(px(6.0))
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(cx.theme().muted_foreground)
                                    .child(text("diagram_studio.panels.dbml.title")),
                            )
                            .when(dirty, |row| {
                                row.child(
                                    div()
                                        .id("dbml-dirty-badge")
                                        .text_size(px(10.0))
                                        .text_color(cx.theme().accent)
                                        .child(text("diagram_studio.panels.dbml.dirty_badge")),
                                )
                            })
                            .when(diag_count > 0, |row| {
                                row.child(
                                    div()
                                        .id("dbml-diagnostics-badge")
                                        .text_size(px(10.0))
                                        .text_color(if first_err.is_some() {
                                            cx.theme().danger
                                        } else {
                                            cx.theme().muted_foreground
                                        })
                                        .child(fmt(
                                            "diagram_studio.panels.dbml.diagnostics_count",
                                            &[("count", &diag_count.to_string())],
                                        )),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.0))
                            .child(
                                Button::new("dbml-sync-from-canvas")
                                    .label(text("diagram_studio.panels.dbml.sync_from_canvas"))
                                    .xsmall()
                                    .outline()
                                    .on_click(move |_ev, window, app| {
                                        sync_host.update(app, |this, cx| {
                                            this.sync_from_canvas(window, cx);
                                        });
                                    }),
                            )
                            .child(
                                Button::new("dbml-apply-to-canvas")
                                    .label(text("diagram_studio.panels.dbml.apply_to_canvas"))
                                    .xsmall()
                                    .primary()
                                    .disabled(!session_open || first_err.is_some())
                                    .on_click(move |_ev, _window, app| {
                                        apply_host.update(app, |this, cx| {
                                            this.apply_to_canvas(cx);
                                        });
                                    }),
                            ),
                    ),
            )
            .when_some(first_err, |panel, (line, col, message)| {
                panel.child(
                    div()
                        .id("dbml-first-error")
                        .px(px(8.0))
                        .py(px(4.0))
                        .border_b_1()
                        .border_color(cx.theme().border)
                        .text_size(px(11.0))
                        .text_color(cx.theme().danger)
                        .child(SharedString::from(fmt(
                            "diagram_studio.panels.dbml.first_error",
                            &[
                                ("line", &line.to_string()),
                                ("col", &col.to_string()),
                                ("message", message.as_str()),
                            ],
                        ))),
                )
            })
            .child(
                div()
                    .id("dbml-editor-input")
                    .flex()
                    .flex_col()
                    .flex_1()
                    .p(px(6.0))
                    .child(Textarea::new(&self.input).h_full()),
            )
            .into_any_element()
    }
}
