//! The tab: an address to sign in to, and each server with what it offers.

use gpui::prelude::*;
use gpui::{
    AnyElement, AnyView, App, Context, Div, Entity, Render, SharedString, Subscription, Window,
    div, px,
};
use gpui_component::Disableable as _;
use gpui_component::button::Button;
use gpui_component::input::{Input, InputEvent, InputState};
use sqlly_services::team_server::SharedProfile;

use super::servers::{Opened, Problem, Servers, SignedIn, SigningIn};
use crate::localization;
use crate::theme::Theme;
use crate::workbench::WorkbenchContext;
use crate::workbench::kit::{self, Load};

pub fn build(ctx: WorkbenchContext, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| TeamServersView::new(ctx, window, cx)).into()
}

struct TeamServersView {
    ctx: WorkbenchContext,
    servers: Entity<Servers>,
    address: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
}

/// A right in the reader's language. One this app does not know yet is shown
/// as the server spells it.
fn right(name: &str) -> String {
    match name {
        "copy" => localization::text("workbench.team_servers.right_copy"),
        "export" => localization::text("workbench.team_servers.right_export"),
        "edit" => localization::text("workbench.team_servers.right_edit"),
        "import" => localization::text("workbench.team_servers.right_import"),
        "write" => localization::text("workbench.team_servers.right_write"),
        other => other.to_string(),
    }
}

/// What a person may do with a profile, in one line.
fn rights(profile: &SharedProfile) -> String {
    let mut all = vec![localization::text("workbench.team_servers.right_read")];
    // Whoever reads this has the right to use the app.
    all.extend(
        profile
            .can
            .iter()
            .filter(|name| *name != "desktop")
            .map(|name| right(name)),
    );
    all.join(", ")
}

fn row() -> Div {
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(Theme::scaled(8.0)))
}

fn dim(text: String) -> Div {
    div()
        .text_size(px(Theme::font_size_ratio(0.9)))
        .text_color(Theme::text_dim())
        .whitespace_normal()
        .child(text)
}

fn failed(problem: &Problem) -> Div {
    div()
        .text_color(Theme::error())
        .whitespace_normal()
        .child(problem.text())
}

impl TeamServersView {
    fn new(ctx: WorkbenchContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let servers = Servers::global(cx);
        let address =
            cx.new(|cx| InputState::new(window, cx).placeholder("https://sql.example.com"));
        let subscriptions = vec![
            cx.observe(&servers, |_, _, cx| cx.notify()),
            cx.subscribe_in(
                &address,
                window,
                |this: &mut Self, _, event: &InputEvent, _, cx| {
                    if let InputEvent::PressEnter { .. } = event {
                        this.sign_in(cx);
                    }
                },
            ),
        ];
        Self {
            ctx,
            servers,
            address,
            _subscriptions: subscriptions,
        }
    }

    fn sign_in(&mut self, cx: &mut Context<Self>) {
        let address = self.address.read(cx).value().trim().to_string();
        if address.is_empty() || self.servers.read(cx).signing_in.is_some() {
            return;
        }
        self.servers
            .update(cx, |servers, cx| servers.sign_in(address, cx));
    }

    fn sign_in_panel(&self, cx: &Context<Self>) -> Div {
        let servers = self.servers.read(cx);
        let busy = servers.signing_in.is_some();
        let waiting = match &servers.signing_in {
            Some(SigningIn::Waiting { url, .. }) => Some(url.clone()),
            Some(SigningIn::Starting(_)) | None => None,
        };
        let problem = servers.problem.as_ref().map(failed);
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(8.0)))
            .child(dim(localization::text("workbench.team_servers.address")))
            .child(
                row()
                    .child(
                        div()
                            .w(px(Theme::scaled(360.0)))
                            .child(Input::new(&self.address)),
                    )
                    .child(
                        Button::new("team-servers-sign-in")
                            .label(localization::text("workbench.team_servers.sign_in"))
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| this.sign_in(cx))),
                    ),
            )
            .children(waiting.map(|url| {
                row()
                    .child(dim(localization::text("workbench.team_servers.waiting")))
                    .child(
                        Button::new("team-servers-again")
                            .label(localization::text("workbench.team_servers.open_again"))
                            .on_click(move |_, _, cx| cx.open_url(&url)),
                    )
            }))
            .when(busy, |panel| {
                panel.child(
                    row().child(
                        Button::new("team-servers-cancel")
                            .label(localization::text("workbench.team_servers.cancel"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.servers
                                    .update(cx, |servers, cx| servers.cancel_sign_in(cx));
                            })),
                    ),
                )
            })
            .children(problem)
    }

    fn profile_row(
        &self,
        key: u64,
        profile: &SharedProfile,
        state: Option<&Opened>,
        cx: &Context<Self>,
    ) -> Div {
        let id = profile.id.clone();
        let button = |action: &str, label: String| {
            Button::new(SharedString::from(format!(
                "team-server-{action}-{key}-{id}"
            )))
            .label(label)
        };
        let target = profile.id.clone();
        let button = match state {
            Some(Opened::Open(_)) => {
                button("close", localization::text("workbench.team_servers.close")).on_click(
                    cx.listener(move |this, _, _, cx| {
                        this.servers
                            .update(cx, |servers, cx| servers.close(key, &target, cx));
                    }),
                )
            }
            _ => button("open", localization::text("workbench.team_servers.open"))
                .disabled(matches!(state, Some(Opened::Opening(_))))
                .on_click(cx.listener(move |this, _, _, cx| {
                    let router = this.ctx.router.clone();
                    this.servers.update(cx, |servers, cx| {
                        servers.open(key, target.clone(), router, cx);
                    });
                })),
        };
        let below = match state {
            None => None,
            Some(Opened::Opening(_)) => Some(kit::loading()),
            Some(Opened::Failed(problem)) => Some(failed(problem).into_any_element()),
            Some(Opened::Open(open)) => {
                let names: Vec<&str> = open.connections.iter().map(|c| c.name.as_str()).collect();
                Some(
                    dim(localization::format(
                        "workbench.team_servers.in_explorer",
                        &[("names", names.join(", "))],
                    ))
                    .into_any_element(),
                )
            }
        };
        div()
            .flex()
            .flex_row()
            .items_start()
            .gap(px(Theme::scaled(8.0)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(Theme::scaled(2.0)))
                    .child(profile.name.clone())
                    .child(dim(rights(profile)))
                    .children(profile.max_rows.map(|rows| {
                        dim(localization::format(
                            "workbench.team_servers.max_rows",
                            &[("rows", rows)],
                        ))
                    }))
                    .when(profile.locked, |column| {
                        column.child(dim(localization::text("workbench.team_servers.locked")))
                    })
                    .children(below),
            )
            .child(button)
    }

    fn server_panel(&self, entry: &SignedIn, cx: &Context<Self>) -> AnyElement {
        let key = entry.key;
        let s = Theme::scaled;
        let panel = div()
            .p(px(s(10.0)))
            .rounded(px(s(6.0)))
            .border_1()
            .border_color(Theme::border())
            .flex()
            .flex_col()
            .gap(px(s(10.0)))
            .child(
                row()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child(entry.server.address().to_string()),
                            )
                            .child(dim(localization::format(
                                "workbench.team_servers.signed_in_as",
                                &[("user", entry.server.user())],
                            ))),
                    )
                    .child(
                        Button::new(SharedString::from(format!("team-server-refresh-{key}")))
                            .label(localization::text("workbench.team_servers.refresh"))
                            .disabled(entry.profiles.is_loading())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.servers
                                    .update(cx, |servers, cx| servers.refresh(key, cx));
                            })),
                    )
                    .child(
                        Button::new(SharedString::from(format!("team-server-out-{key}")))
                            .label(localization::text("workbench.team_servers.sign_out"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.servers
                                    .update(cx, |servers, cx| servers.sign_out(key, cx));
                            })),
                    ),
            )
            .children(entry.problem.as_ref().map(failed));
        match &entry.profiles {
            Load::Idle => panel,
            Load::Loading => panel.child(kit::loading()),
            Load::Error(error) => panel.child(kit::error_block(error)),
            Load::Ready(profiles) if profiles.is_empty() => {
                panel.child(dim(localization::text("workbench.team_servers.none")))
            }
            Load::Ready(profiles) => panel.children(
                profiles
                    .iter()
                    .map(|p| self.profile_row(key, p, entry.open.get(&p.id), cx))
                    .collect::<Vec<_>>(),
            ),
        }
        .into_any_element()
    }
}

impl Render for TeamServersView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let cx = &*cx;
        let sign_in = self.sign_in_panel(cx);
        let panels: Vec<AnyElement> = self
            .servers
            .read(cx)
            .signed_in
            .iter()
            .map(|entry| self.server_panel(entry, cx))
            .collect();
        kit::page(
            "workbench-team-servers",
            localization::text("workbench.team_servers.tab_title"),
            localization::text("workbench.team_servers.summary"),
        )
        .child(sign_in)
        .children(panels)
    }
}
