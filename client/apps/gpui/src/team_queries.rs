//! Team queries: the sidebar's Library when the workbench is served by a
//! SQLly Embedded team server.
//!
//! The server keeps the queries and decides who may read or change them; the
//! page only asks. Opening one puts its text in a tab and never runs it.
//!
//! Compiled natively for its tests only: the desktop app's Library is a
//! folder on disk ([`crate::sql_library`]).
#![cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]

use gpui::{
    App, ClipboardItem, Context, DismissEvent, Entity, EventEmitter, FocusHandle, MouseDownEvent,
    Render, Styled, Subscription, Window, anchored, deferred, div, point, prelude::*, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::menu::{PopupMenu, PopupMenuItem};
use gpui_component::{Disableable as _, Sizable as _};
use serde::{Deserialize, Serialize};
use sqlly_core::credential_proxy::LaunchOpen;

use crate::localization::{format, text};
use crate::theme::Theme;

/// What the server's page says about its shared queries.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct TeamSettings {
    /// Address of the shared queries.
    pub queries: String,
    /// What a link to one starts with.
    pub link: String,
    pub profile: String,
    /// The query this page was opened for.
    #[serde(default)]
    pub open: Option<String>,
}

/// The server's settings, or `None` when this is not a team server's page.
#[cfg(target_arch = "wasm32")]
pub fn settings() -> Option<TeamSettings> {
    let value = js_sys::Reflect::get(&js_sys::global(), &"SQLLY_TEAM".into()).ok()?;
    // Pages without a team don't set it, and `undefined` has no JSON text.
    settings_from(js_sys::JSON::stringify(&value).ok()?.as_string())
}

/// The settings in the page's JSON text, if it has any.
#[cfg(any(test, target_arch = "wasm32"))]
fn settings_from(text: Option<String>) -> Option<TeamSettings> {
    serde_json::from_str(&text?).ok()
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedQuery {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub folder: String,
    pub sql: String,
    #[serde(default)]
    pub connection: Option<String>,
    #[serde(default)]
    pub database: Option<String>,
    pub author: String,
    pub updated_by: String,
    pub revision: u64,
    #[serde(default)]
    pub editable: bool,
    /// May delete it and say who can see it.
    #[serde(default)]
    pub managed: bool,
}

/// The query in the active tab, as it would be shared.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Draft {
    pub name: String,
    pub sql: String,
    pub connection: Option<String>,
    pub database: Option<String>,
    pub revision: u64,
}

#[derive(Debug, Clone)]
pub enum TeamQueriesEvent {
    Open(Box<SharedQuery>),
    /// A link is on the clipboard.
    LinkCopied,
    /// Send the active tab's query to [`TeamQueriesPanel::name_new`].
    ShareRequested,
    /// Send the active tab's query to [`TeamQueriesPanel::replace`].
    ReplaceRequested(Box<SharedQuery>),
}

impl EventEmitter<TeamQueriesEvent> for TeamQueriesPanel {}

/// Why the server did not do what was asked.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Failure {
    /// The server's answer, by its code.
    Refused(String),
    Unreachable,
}

impl Failure {
    fn message(&self) -> String {
        let key = match self {
            Self::Unreachable => "team_queries.error.unreachable",
            Self::Refused(code) => match code.as_str() {
                "signed_out" => "team_queries.error.signed_out",
                "not_found" => "team_queries.error.not_found",
                "not_yours" => "team.problem.not_yours",
                "changed" => "team_queries.error.changed",
                "invalid" => "team_queries.error.invalid",
                "full" => "team_queries.error.full",
                _ => "team_queries.error.server",
            },
        };
        text(key)
    }
}

/// Read a reply: the value, or the server's error code.
fn read_reply(ok: bool, body: &str) -> Result<serde_json::Value, Failure> {
    let value: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
    if ok {
        return Ok(value);
    }
    let code = value["error"].as_str().unwrap_or_default();
    Err(Failure::Refused(code.to_string()))
}

/// Ask the server, with the browser's own `fetch`: it sends the sign-in
/// cookie and the page's origin by itself.
#[cfg(target_arch = "wasm32")]
async fn call(
    method: &'static str,
    url: String,
    body: Option<Draft>,
) -> Result<serde_json::Value, Failure> {
    use wasm_bindgen::JsCast as _;
    use wasm_bindgen_futures::JsFuture;
    let init = web_sys::RequestInit::new();
    init.set_method(method);
    if let Some(body) = body {
        let body = serde_json::to_string(&body).unwrap_or_default();
        init.set_body(&body.into());
    }
    let fetched = async {
        let window = web_sys::window()?;
        let response = JsFuture::from(window.fetch_with_str_and_init(&url, &init))
            .await
            .ok()?;
        let response: web_sys::Response = response.dyn_into().ok()?;
        let text = JsFuture::from(response.text().ok()?).await.ok()?;
        Some((response.ok(), text.as_string()?))
    };
    let (ok, text) = fetched.await.ok_or(Failure::Unreachable)?;
    read_reply(ok, &text)
}

#[cfg(not(target_arch = "wasm32"))]
async fn call(_: &'static str, _: String, _: Option<Draft>) -> Result<serde_json::Value, Failure> {
    Err(Failure::Unreachable)
}

/// The tab that opens a shared query. Its connection is looked up by name
/// among the ones this person has.
pub fn launch(query: &SharedQuery, profiles: &[sqlly_core::ConnectionProfile]) -> LaunchOpen {
    let found = query
        .connection
        .as_ref()
        .and_then(|name| profiles.iter().find(|p| &p.name == name));
    LaunchOpen {
        connection: found.map(|p| p.name.clone()),
        connection_id: found.map(|p| p.id),
        database: found.and(query.database.clone()),
        script: query.sql.clone(),
        title: Some(query.name.clone()),
        ..LaunchOpen::default()
    }
}

fn matches(query: &SharedQuery, filter: &str) -> bool {
    let filter = filter.trim().to_lowercase();
    filter.is_empty()
        || [
            &query.name,
            &query.description,
            &query.folder,
            &query.author,
            &query.sql,
        ]
        .iter()
        .any(|field| field.to_lowercase().contains(&filter))
}

enum Load {
    Loading,
    Ready,
    Failed(Failure),
}

/// The question in the band above the list.
enum Asking {
    Name(Draft),
    Rename(Box<SharedQuery>),
    Delete(Box<SharedQuery>),
}

/// The query's page on the server: versions, people and links.
fn details_url(settings: &TeamSettings, id: &str) -> Option<String> {
    use sqlly_core::release::{Feature, is_released};
    if !is_released(Feature::TeamLibrary) {
        return None;
    }
    let server = settings.queries.strip_suffix("/api/queries")?;
    Some(format!("{server}/library/{id}"))
}

type MenuAction = Box<dyn Fn(&mut TeamQueriesPanel, &mut Window, &mut Context<TeamQueriesPanel>)>;

pub struct TeamQueriesPanel {
    settings: TeamSettings,
    load: Load,
    queries: Vec<SharedQuery>,
    filter: String,
    filter_input: Entity<InputState>,
    name_input: Entity<InputState>,
    asking: Option<Asking>,
    /// The question's own, so Escape reaches it.
    asking_focus: FocusHandle,
    /// A change is on its way to the server.
    busy: bool,
    failure: Option<Failure>,
    menu: Option<(Entity<PopupMenu>, gpui::Point<gpui::Pixels>, Subscription)>,
    _subscriptions: Vec<Subscription>,
}

impl TeamQueriesPanel {
    pub fn new(settings: TeamSettings, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut input = |key: &'static str, cx: &mut Context<Self>| {
            cx.new(|cx| {
                let placeholder = crate::localization::input_placeholder(window, cx, key);
                InputState::new(window, cx).placeholder(placeholder)
            })
        };
        let filter_input = input("team_queries.filter_placeholder", cx);
        let name_input = input("team_queries.name_placeholder", cx);
        let subscriptions = vec![
            cx.subscribe(&filter_input, |this, input, event: &InputEvent, cx| {
                if let InputEvent::Change = event {
                    this.filter = input.read(cx).value().to_string();
                    cx.notify();
                }
            }),
            cx.subscribe(&name_input, |this, _, event: &InputEvent, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.confirm(cx);
                }
            }),
        ];
        Self {
            settings,
            load: Load::Loading,
            queries: Vec::new(),
            filter: String::new(),
            filter_input,
            name_input,
            asking: None,
            asking_focus: cx.focus_handle(),
            busy: false,
            failure: None,
            menu: None,
            _subscriptions: subscriptions,
        }
    }

    fn list_url(&self) -> String {
        format!(
            "{}?profile={}",
            self.settings.queries, self.settings.profile
        )
    }

    /// Read the list again. What is shown stays until the answer is here.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.queries.is_empty() {
            self.load = Load::Loading;
        }
        let url = self.list_url();
        cx.spawn(async move |this, cx| {
            let reply = call("GET", url, None).await;
            let _ = this.update(cx, |this, cx| {
                let list = reply.and_then(|mut value| {
                    serde_json::from_value(value["queries"].take())
                        .map_err(|_| Failure::Refused(String::new()))
                });
                match list {
                    Ok(queries) => {
                        this.queries = queries;
                        this.load = Load::Ready;
                    }
                    Err(failure) => this.load = Load::Failed(failure),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Open the query this page's address names, once the connections are in.
    pub fn open_linked(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.settings.open.take() else {
            return;
        };
        let url = format!("{}/{id}", self.settings.queries);
        cx.spawn(async move |this, cx| {
            let reply = call("GET", url, None).await;
            let _ = this.update(cx, |this, cx| {
                let query = reply.and_then(|value| {
                    serde_json::from_value(value).map_err(|_| Failure::Refused(String::new()))
                });
                match query {
                    Ok(query) => cx.emit(TeamQueriesEvent::Open(Box::new(query))),
                    Err(failure) => this.failure = Some(failure),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn request_share(&mut self, cx: &mut Context<Self>) {
        cx.emit(TeamQueriesEvent::ShareRequested);
    }

    /// Ask for a name for a query about to be shared.
    pub fn name_new(&mut self, draft: Draft, window: &mut Window, cx: &mut Context<Self>) {
        if draft.sql.trim().is_empty() {
            self.failure = Some(Failure::Refused("invalid".into()));
            cx.notify();
            return;
        }
        let name = draft.name.clone();
        self.ask(Asking::Name(draft), &name, window, cx);
    }

    fn ask(&mut self, asking: Asking, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.asking = Some(asking);
        self.failure = None;
        let name = name.to_string();
        self.name_input.update(cx, |input, cx| {
            input.set_value(name, window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    /// Put `draft`'s text in place of a shared query's, keeping its name.
    pub fn replace(&mut self, query: &SharedQuery, draft: Draft, cx: &mut Context<Self>) {
        let draft = Draft {
            name: query.name.clone(),
            revision: query.revision,
            ..draft
        };
        self.send("PUT", self.query_url(query), Some(draft), cx);
    }

    fn query_url(&self, query: &SharedQuery) -> String {
        format!("{}/{}", self.settings.queries, query.id)
    }

    fn confirm(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let name = self.name_input.read(cx).value().trim().to_string();
        match &self.asking {
            Some(Asking::Name(draft)) if !name.is_empty() => {
                let draft = Draft {
                    name,
                    ..draft.clone()
                };
                self.send("POST", self.list_url(), Some(draft), cx);
            }
            Some(Asking::Rename(query)) if !name.is_empty() => {
                let draft = Draft {
                    name,
                    sql: query.sql.clone(),
                    connection: query.connection.clone(),
                    database: query.database.clone(),
                    revision: query.revision,
                };
                let url = self.query_url(query);
                self.send("PUT", url, Some(draft), cx);
            }
            Some(Asking::Delete(query)) => {
                let url = format!("{}?revision={}", self.query_url(query), query.revision);
                self.send("DELETE", url, None, cx);
            }
            _ => {}
        }
    }

    /// Send a change and read the list again, whatever came of it: after a
    /// refusal the list is what explains it.
    fn send(
        &mut self,
        method: &'static str,
        url: String,
        draft: Option<Draft>,
        cx: &mut Context<Self>,
    ) {
        self.busy = true;
        self.failure = None;
        cx.spawn(async move |this, cx| {
            let reply = call(method, url, draft).await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match reply {
                    Ok(_) => this.asking = None,
                    Err(failure) => this.failure = Some(failure),
                }
                this.refresh(cx);
            });
        })
        .detach();
        cx.notify();
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        self.asking = None;
        self.failure = None;
        cx.notify();
    }

    fn open_menu(
        &mut self,
        query: SharedQuery,
        position: gpui::Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let this = cx.entity();
        let link = format!("{}{}", self.settings.link, query.id);
        let details = details_url(&self.settings, &query.id);
        let menu = PopupMenu::build(window, cx, move |menu, _, _| {
            let item = |key: &str, run: MenuAction| {
                let this = this.clone();
                PopupMenuItem::new(text(key)).on_click(move |_, window, app| {
                    this.update(app, |panel, cx| run(panel, window, cx));
                })
            };
            let (open, replaced) = (query.clone(), query.clone());
            let (renamed, deleted) = (query.clone(), query.clone());
            let menu = menu
                .item(item(
                    "team_queries.menu.open",
                    Box::new(move |_, _, cx| {
                        cx.emit(TeamQueriesEvent::Open(Box::new(open.clone())));
                    }),
                ))
                .item(item(
                    "team_queries.menu.copy_link",
                    Box::new(move |_, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(link.clone()));
                        cx.emit(TeamQueriesEvent::LinkCopied);
                    }),
                ));
            let menu = match details {
                Some(url) => menu.item(item(
                    "team_queries.menu.details",
                    Box::new(move |_, _, cx| cx.open_url(&url)),
                )),
                None => menu,
            };
            if !query.editable {
                return menu;
            }
            let menu = menu
                .separator()
                .item(item(
                    "team_queries.menu.replace",
                    Box::new(move |_, _, cx| {
                        cx.emit(TeamQueriesEvent::ReplaceRequested(Box::new(
                            replaced.clone(),
                        )));
                    }),
                ))
                .item(item(
                    "team_queries.menu.rename",
                    Box::new(move |panel, window, cx| {
                        let asking = Asking::Rename(Box::new(renamed.clone()));
                        panel.ask(asking, &renamed.name, window, cx);
                    }),
                ));
            if !query.managed {
                return menu;
            }
            menu.item(item(
                "team_queries.menu.delete",
                Box::new(move |panel, window, cx| {
                    panel.asking_focus.focus(window, cx);
                    panel.asking = Some(Asking::Delete(Box::new(deleted.clone())));
                    panel.failure = None;
                    cx.notify();
                }),
            ))
        });
        let dismiss = cx.subscribe(&menu, |this, _, _: &DismissEvent, cx| this.close_menu(cx));
        crate::tooltip::menu_opened(cx);
        self.menu = Some((menu, position, dismiss));
        cx.notify();
    }

    fn close_menu(&mut self, cx: &mut Context<Self>) {
        if self.menu.take().is_some() {
            crate::tooltip::menu_closed(cx);
            cx.notify();
        }
    }

    fn render_asking(&self, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let asking = self.asking.as_ref()?;
        let s = Theme::scaled;
        let (question, action) = match asking {
            Asking::Name(_) => (text("team_queries.share_question"), "team_queries.share"),
            Asking::Rename(_) => (text("team_queries.rename_question"), "team_queries.rename"),
            Asking::Delete(query) => (
                format("team_queries.delete_question", &[("name", &query.name)]),
                "team_queries.delete",
            ),
        };
        let deleting = matches!(asking, Asking::Delete(_));
        let confirm = Button::new("team-queries-confirm")
            .small()
            .label(text(action))
            .loading(self.busy)
            .disabled(self.busy)
            .on_click(cx.listener(|this, _, _, cx| this.confirm(cx)));
        Some(
            div()
                .track_focus(&self.asking_focus)
                // The app's own Escape action takes the key before any listener.
                .on_action(
                    cx.listener(|this, _: &crate::app::CancelTabSwitcher, _, cx| {
                        if !this.busy {
                            this.cancel(cx);
                        }
                    }),
                )
                .flex()
                .flex_col()
                .gap(px(s(8.0)))
                .p(px(s(8.0)))
                .border_b_1()
                .border_color(Theme::border())
                .child(question)
                .when(!deleting, |d| d.child(Input::new(&self.name_input).small()))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(s(8.0)))
                        .child(if deleting {
                            confirm.danger()
                        } else {
                            confirm.primary()
                        })
                        .child(
                            Button::new("team-queries-cancel")
                                .small()
                                .ghost()
                                .label(text("team_queries.cancel"))
                                .disabled(self.busy)
                                .on_click(cx.listener(|this, _, _, cx| this.cancel(cx))),
                        ),
                ),
        )
    }

    fn render_row(&self, query: &SharedQuery, cx: &mut Context<Self>) -> impl IntoElement {
        let s = Theme::scaled;
        let (open, menu, right) = (query.clone(), query.clone(), query.clone());
        div()
            .id(format!("team-query:{}", query.id))
            .flex()
            .flex_row()
            .items_center()
            .w_full()
            .pl(px(s(8.0)))
            .pr(px(s(4.0)))
            .py(px(s(4.0)))
            .cursor_pointer()
            .hover(|d| d.bg(Theme::row_hover()))
            .on_click(cx.listener(move |_, _, _, cx| {
                cx.emit(TeamQueriesEvent::Open(Box::new(open.clone())));
            }))
            .on_mouse_down(
                gpui::MouseButton::Right,
                cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                    this.open_menu(right.clone(), ev.position, window, cx);
                }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .text_size(px(Theme::font_size()))
                            .text_color(Theme::text())
                            .truncate()
                            .child(query.name.clone()),
                    )
                    .child(
                        div()
                            .text_size(px(Theme::font_size_ratio(0.85)))
                            .text_color(Theme::text_dim())
                            .truncate()
                            .child(if query.folder.is_empty() {
                                query.author.clone()
                            } else {
                                format!("{} · {}", query.folder, query.author)
                            }),
                    ),
            )
            .child(
                Button::new(format!("team-query-menu:{}", query.id))
                    .xsmall()
                    .ghost()
                    .icon(
                        gpui_component::Icon::empty()
                            .path(crate::icon_catalog::AppIcon::MoreVertical.path())
                            .size(px(Theme::inline_icon_size())),
                    )
                    .tooltip(format(
                        "team_queries.menu.tooltip",
                        &[("name", &query.name)],
                    ))
                    .on_click(cx.listener(move |this, ev: &gpui::ClickEvent, window, cx| {
                        cx.stop_propagation();
                        this.open_menu(menu.clone(), ev.position(), window, cx);
                    })),
            )
    }
}

impl Render for TeamQueriesPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let s = Theme::scaled;
        let note = |message: String| {
            div()
                .p(px(s(12.0)))
                .text_color(Theme::text_dim())
                .child(message)
        };
        let mut list = div()
            .id("team-queries-list")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll();
        match &self.load {
            Load::Loading => list = list.child(note(text("team_queries.loading"))),
            Load::Failed(failure) => {
                list = list.child(note(failure.message())).child(
                    div().px(px(s(12.0))).child(
                        Button::new("team-queries-retry")
                            .small()
                            .label(text("team_queries.retry"))
                            .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                    ),
                );
            }
            Load::Ready if self.queries.is_empty() => {
                list = list.child(note(text("team_queries.empty")));
            }
            Load::Ready => {
                let shown: Vec<&SharedQuery> = self
                    .queries
                    .iter()
                    .filter(|q| matches(q, &self.filter))
                    .collect();
                if shown.is_empty() {
                    list = list.child(note(text("team_queries.no_match")));
                }
                for query in shown {
                    list = list.child(self.render_row(query, cx));
                }
            }
        }
        let mut panel = div()
            .flex()
            .flex_col()
            .size_full()
            .bg(Theme::sidebar_bg())
            .children(self.render_asking(cx));
        if let Some(failure) = &self.failure {
            panel = panel.child(
                div()
                    .p(px(s(8.0)))
                    .text_color(Theme::error())
                    .child(failure.message()),
            );
        }
        if !self.queries.is_empty() {
            panel = panel.child(
                div()
                    .p(px(s(8.0)))
                    .child(Input::new(&self.filter_input).cleanable(true).small()),
            );
        }
        panel = panel.child(list);
        if let Some((menu, position, _)) = &self.menu {
            let this = cx.entity();
            panel = panel.child(
                deferred(anchored().position(point(position.x, position.y)).child(
                    div().occlude().child(menu.clone()).on_mouse_down_out(
                        move |_: &MouseDownEvent, _: &mut Window, app: &mut App| {
                            this.update(app, |this, cx| this.close_menu(cx));
                        },
                    ),
                ))
                .with_priority(1),
            );
        }
        panel
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(name: &str) -> SharedQuery {
        serde_json::from_value(serde_json::json!({
            "id": "1", "profile": "p", "name": name, "sql": "select total from orders",
            "description": "For the month end", "folder": "Sales/Monthly",
            "connection": "Warehouse", "database": "sales", "author": "ana@example.com",
            "updatedBy": "bo@example.com", "updatedAt": "2026-12-24T00:00:00Z", "revision": 3,
        }))
        .unwrap()
    }

    /// The browser version starts on pages that know nothing of a team.
    #[test]
    fn only_a_team_servers_page_has_settings() {
        let from = |text: &str| settings_from(Some(text.into()));
        assert_eq!(settings_from(None), None);
        for text in ["", "null", "{", "7", "{}"] {
            assert_eq!(from(text), None, "{text}");
        }
        let team = TeamSettings {
            queries: "/team/queries".into(),
            link: "/team/q/".into(),
            profile: "p".into(),
            open: None,
        };
        let page = r#"{"queries":"/team/queries","link":"/team/q/","profile":"p"}"#;
        assert_eq!(from(page), Some(team));
    }

    #[test]
    fn a_reply_is_a_value_or_the_servers_reason() {
        assert_eq!(read_reply(true, r#"{"a":1}"#).unwrap()["a"], 1);
        let refused = |body| read_reply(false, body).unwrap_err().message();
        assert_eq!(
            refused(r#"{"error":"changed","current":{}}"#),
            text("team_queries.error.changed")
        );
        // A proxy's own error page.
        assert_eq!(refused("<html>"), text("team_queries.error.server"));
        for code in ["signed_out", "not_found", "not_yours", "invalid", "full"] {
            assert_ne!(
                Failure::Refused(code.into()).message(),
                refused("{}"),
                "{code}"
            );
        }
    }

    #[test]
    fn a_query_opens_on_its_connection_only_if_the_reader_has_it() {
        let profile = crate::connection::ConnectionStore::create_sql_login(
            "Warehouse",
            "db",
            5432,
            None,
            "reader",
            "",
            true,
            false,
        );
        let open = launch(&query("Totals"), std::slice::from_ref(&profile));
        assert_eq!(open.connection_id, Some(profile.id));
        assert_eq!(open.database.as_deref(), Some("sales"));
        assert_eq!(open.title.as_deref(), Some("Totals"));
        let elsewhere = launch(&query("Totals"), &[]);
        assert_eq!(elsewhere.connection_id, None);
        assert_eq!(elsewhere.database, None);
        assert_eq!(elsewhere.script, "select total from orders");
        let unsaid = query("x");
        assert!(!unsaid.editable && !unsaid.managed, "the server says so");
    }

    #[test]
    fn details_are_on_the_same_server() {
        if !sqlly_core::release::is_released(sqlly_core::release::Feature::TeamLibrary) {
            return;
        }
        let settings: TeamSettings = serde_json::from_value(serde_json::json!({
            "queries": "/team/api/queries", "link": "https://x/team/q/", "profile": "p",
        }))
        .unwrap();
        assert_eq!(
            details_url(&settings, "7").as_deref(),
            Some("/team/library/7")
        );
    }

    #[test]
    fn the_filter_looks_at_every_field_a_person_knows() {
        let q = query("Late orders");
        for hit in ["", " LATE ", "ana@", "total", "month end", "sales/"] {
            assert!(matches(&q, hit), "{hit}");
        }
        assert!(!matches(&q, "billing"));
    }
}
