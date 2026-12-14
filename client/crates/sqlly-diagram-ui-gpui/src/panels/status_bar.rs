//! The bottom status bar: session/room state, collaborator count, the
//! diagram's entity count, the selection, the dialect, the dirty/saved
//! indicator and the last action error (Spec §9's editor layout). Read-only:
//! the status bar never stages anything.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, Context, Entity, InteractiveElement as _, IntoElement as _, ParentElement as _, Render,
    SharedString, Styled as _, Window, div, px,
};
use gpui_component::ActiveTheme;
use sqlly_diagram_client::{DiagramSession, SessionState};

use super::{fmt, text};

/// The bottom status bar.
pub struct StatusBar {
    session: Entity<DiagramSession>,
    /// The last failed action's localized message (cleared by the studio on
    /// the next successful action or pump).
    last_error: Option<String>,
}

impl StatusBar {
    /// A status bar over a session.
    #[must_use]
    pub fn new(session: Entity<DiagramSession>) -> Self {
        Self {
            session,
            last_error: None,
        }
    }

    /// The error line's text, when one is showing.
    #[must_use]
    pub fn error_text(&self) -> Option<String> {
        self.last_error.clone()
    }

    /// Show a failed action (the studio forwards panel failures here).
    pub fn set_error(&mut self, message: String, cx: &mut Context<Self>) {
        self.last_error = Some(message);
        cx.notify();
    }

    /// Clear the error slot (the studio calls this after a successful
    /// action or a session event that changed the state).
    pub fn clear_error(&mut self, cx: &mut Context<Self>) {
        if self.last_error.is_some() {
            self.last_error = None;
            cx.notify();
        }
    }

    /// The room/connection state's catalog key.
    #[must_use]
    pub fn state_key(&self, cx: &App) -> &'static str {
        match self.session.read(cx).state() {
            SessionState::Handshaking => "diagram_studio.panels.status.state_handshaking",
            SessionState::Open => "diagram_studio.panels.status.state_open",
            SessionState::Resyncing => "diagram_studio.panels.status.state_resyncing",
            SessionState::Disconnected => "diagram_studio.panels.status.state_disconnected",
        }
    }

    /// Save-state indicator key from the session's snapshot state: dirty
    /// while intents are unconfirmed, syncing while a resync suspends
    /// prediction, saved otherwise.
    #[must_use]
    pub fn save_state_key(&self, cx: &App) -> &'static str {
        let session = self.session.read(cx);
        match session.state() {
            SessionState::Resyncing => "diagram_studio.panels.status.syncing",
            _ if session.pending().is_empty() => "diagram_studio.panels.status.saved",
            _ => "diagram_studio.panels.status.dirty",
        }
    }

    /// The number of remote collaborators currently present.
    #[must_use]
    pub fn remote_count(&self, cx: &App) -> usize {
        self.session.read(cx).remote_presence().len()
    }

    /// The selection size (entities).
    #[must_use]
    pub fn selection_count(&self, cx: &App) -> usize {
        self.session.read(cx).view().selection.len()
    }

    /// The diagram's entity count.
    #[must_use]
    pub fn entity_count(&self, cx: &App) -> usize {
        self.session.read(cx).optimistic().entities.len()
    }

    /// The dialect's display name (a product name — never translated).
    #[must_use]
    pub fn dialect_name(&self, cx: &App) -> &'static str {
        self.session.read(cx).optimistic().dialect.display_name()
    }
}

impl Render for StatusBar {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl gpui::IntoElement {
        let error = self.last_error.clone();
        let counts = fmt(
            "diagram_studio.panels.status.entity_count",
            &[("count", &self.entity_count(cx).to_string())],
        );
        let selected = fmt(
            "diagram_studio.panels.status.selection_count",
            &[("count", &self.selection_count(cx).to_string())],
        );
        let presence = fmt(
            "diagram_studio.panels.status.presence_count",
            &[("count", &self.remote_count(cx).to_string())],
        );
        let state = text(self.state_key(cx));
        let save_state = text(self.save_state_key(cx));
        let dialect = self.dialect_name(cx);

        div()
            .id("status-bar")
            .flex()
            .flex_row()
            .items_center()
            .gap(px(12.0))
            .px(px(8.0))
            .h(px(24.0))
            .border_t_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().background)
            .text_size(px(11.0))
            .text_color(cx.theme().muted_foreground)
            .when_some(error, |bar, error| {
                bar.child(
                    div()
                        .id("status-error")
                        .text_color(cx.theme().danger)
                        .child(SharedString::from(error)),
                )
            })
            .child(div().id("status-room").child(state))
            .child(div().id("status-save").child(save_state))
            .child(div().id("status-count").child(counts))
            .child(div().id("status-selection").child(selected))
            .child(div().id("status-presence").child(presence))
            .child(
                div()
                    .id("status-dialect")
                    .child(SharedString::from(dialect)),
            )
            .into_any_element()
    }
}
