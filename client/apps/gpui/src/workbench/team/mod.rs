//! Team library: the shared queries of a SQLly team server, in the desktop
//! app. The same library its browser workbench and `sqlly-cli team` use.
//!
//! The server decides who may do what. Opening a query puts its text in a tab
//! and never runs it.

mod forms;
mod view;

use std::collections::BTreeMap;

use gpui::prelude::*;
use gpui::{AnyView, App, ClipboardItem, Context, Div, Entity, Subscription, Window, div, px};
use gpui_component::input::{InputEvent, InputState, TextareaState};
use sqlly_core::ConnectionProfile;
use sqlly_services::team_client::{
    TeamClient, TeamConnection, TeamError, TeamLibrary, TeamLink, TeamQuery,
};
use sqlly_services::tool_read::ReadError;

use self::forms::{Editor, LinkForm};
use super::{WorkbenchContext, kit};
use crate::localization::{format as tf, input_placeholder, text as t};
use crate::theme::Theme;

pub fn build(ctx: WorkbenchContext, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| TeamView::new(ctx, window, cx)).into()
}

type Reply<T> = Result<T, TeamError>;

/// Ask the server off the UI thread.
#[must_use]
fn ask<T, F>(
    cx: &mut Context<TeamView>,
    work: F,
    done: impl FnOnce(&mut TeamView, Reply<T>, &mut Context<TeamView>) + 'static,
) -> kit::CancelOnDrop
where
    T: Send + 'static,
    F: Future<Output = Reply<T>> + Send + 'static,
{
    kit::run_task(
        cx,
        move |_| async move { Ok(work.await) },
        move |this, result: Result<Reply<T>, ReadError>, cx| {
            let reply = result.unwrap_or_else(|error| {
                Err(TeamError::Unreachable(match error {
                    ReadError::Failed(why) => why,
                    _ => String::new(),
                }))
            });
            done(this, reply, cx);
        },
    )
}

/// The credential store can wait on the person: never on the UI thread.
async fn stored<T: Send + 'static>(
    work: impl FnOnce(TeamConnection) -> Reply<T> + Send + 'static,
) -> Reply<T> {
    tokio::task::spawn_blocking(move || work(TeamConnection::default()))
        .await
        .unwrap_or_else(|e| Err(TeamError::Store(e.to_string())))
}

enum Server {
    Opening,
    Out,
    In(TeamClient),
}

enum Links {
    Loading,
    Ready(Vec<TeamLink>),
    Failed(TeamError),
}

enum Form {
    None,
    Edit(Box<Editor>),
    Link(Box<LinkForm>),
}

/// Asked once more before it is done.
#[derive(Clone, PartialEq, Eq)]
enum Confirm {
    Disconnect,
    Delete,
    Restore(u64),
    Revoke(String),
}

struct TeamView {
    ctx: WorkbenchContext,
    server: Server,
    library: Option<TeamLibrary>,
    loading: bool,
    /// A change is on its way to the server.
    busy: bool,
    problem: Option<TeamError>,
    note: Option<String>,
    url: Entity<InputState>,
    key: Entity<InputState>,
    search: Entity<InputState>,
    selected: Option<String>,
    preview: Entity<TextareaState>,
    /// Text for the preview; set on the next frame, which has the window.
    preview_text: Option<String>,
    /// The earlier version in the preview.
    older: Option<u64>,
    links: Links,
    form: Form,
    /// A query and its parameters, to open a link form for on the next frame.
    starting: Option<(Box<TeamQuery>, Vec<String>)>,
    confirming: Option<Confirm>,
    list_task: Option<kit::CancelOnDrop>,
    detail_task: Option<kit::CancelOnDrop>,
    version_task: Option<kit::CancelOnDrop>,
    change_task: Option<kit::CancelOnDrop>,
    _subscriptions: Vec<Subscription>,
}

/// What a refusal means, and what the server or the system added to it.
fn explain(error: &TeamError) -> (String, String) {
    let key = match error {
        TeamError::NotConnected => "workbench.team.error.not_connected",
        TeamError::Address => "workbench.team.error.address",
        TeamError::Unreachable(why) => {
            return (t("workbench.team.error.unreachable"), why.clone());
        }
        TeamError::NotTeamServer(_) => "workbench.team.error.not_team_server",
        TeamError::Store(why) => return (t("workbench.team.error.store"), why.clone()),
        TeamError::Changed(_) => "workbench.team.error.changed",
        TeamError::Refused(code) => match code.as_str() {
            "signed_out" => "workbench.team.error.key_ended",
            "not_found" | "link_unknown" => "workbench.team.error.not_found",
            "not_yours" => "team.problem.not_yours",
            "changed" => "workbench.team.error.changed",
            "full" => "team.problem.full",
            "link_refused" => "team.problem.link_refused",
            "link_unnamed" => "team.problem.link_unnamed",
            "link_unsupported" => "team.problem.link_unsupported",
            "link_no_connection" => "team.problem.link_no_connection",
            "link_not_allowed" => "team.problem.link_not_allowed",
            "link_needs_names" => "team.problem.link_needs_names",
            "wrong_origin" => "workbench.team.error.wrong_address",
            "invalid_people" => "team.problem.invalid_people",
            "invalid_parameters" => "team.problem.invalid_parameters",
            "invalid_limits" => "team.problem.invalid_limits",
            "invalid_expires" => "team.problem.invalid_expires",
            code if code.starts_with("invalid") => "team.problem.invalid",
            _ => "team_queries.error.server",
        },
    };
    (t(key), String::new())
}

/// Every word is somewhere in what a person knows of the query.
fn matches(query: &TeamQuery, words: &str) -> bool {
    let fields = [
        &query.name,
        &query.description,
        &query.folder,
        &query.author,
        &query.sql,
    ]
    .map(|field| field.to_lowercase());
    words
        .to_lowercase()
        .split_whitespace()
        .all(|word| fields.iter().any(|field| field.contains(word)))
}

/// The matching queries by folder, both in order.
fn by_folder<'a>(queries: &'a [TeamQuery], words: &str) -> BTreeMap<&'a str, Vec<&'a TeamQuery>> {
    let mut folders: BTreeMap<&str, Vec<&TeamQuery>> = BTreeMap::new();
    for query in queries.iter().filter(|q| matches(q, words)) {
        folders.entry(&query.folder).or_default().push(query);
    }
    for list in folders.values_mut() {
        list.sort_by_cached_key(|q| q.name.to_lowercase());
    }
    folders
}

/// The connection a query opens on: the one of its name, on the database it
/// was written for, or else the one the tool was opened with. The button says
/// which.
fn target(
    query: &TeamQuery,
    saved: &[ConnectionProfile],
    active: Option<&ConnectionProfile>,
) -> Option<ConnectionProfile> {
    let named = query
        .connection
        .as_ref()
        .and_then(|name| saved.iter().find(|p| &p.name == name));
    let Some(named) = named else {
        return active.cloned();
    };
    let mut profile = named.clone();
    if query.database.is_some() {
        profile.database.clone_from(&query.database);
    }
    Some(profile)
}

fn row() -> Div {
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(Theme::scaled(8.0)))
}

fn column() -> Div {
    div().flex().flex_col().gap(px(Theme::scaled(8.0)))
}

fn dim(message: String) -> Div {
    div().text_color(Theme::text_dim()).child(message)
}

fn heading(message: String) -> Div {
    div()
        .pt(px(Theme::scaled(8.0)))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .child(message)
}

fn when(at: chrono::DateTime<chrono::Utc>) -> String {
    at.with_timezone(&chrono::Local)
        .format("%Y-%m-%d %H:%M")
        .to_string()
}

impl TeamView {
    fn new(ctx: WorkbenchContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut input = |key: &'static str, cx: &mut Context<Self>| {
            cx.new(|cx| {
                let placeholder = input_placeholder(window, cx, key);
                InputState::new(window, cx).placeholder(placeholder)
            })
        };
        let url = input("workbench.team.connect.url_placeholder", cx);
        let key = input("workbench.team.connect.key_placeholder", cx);
        let search = input("workbench.team.search", cx);
        key.update(cx, |state, cx| state.set_masked(true, window, cx));
        let subscriptions = vec![
            cx.subscribe(&search, |_, _, event: &InputEvent, cx| {
                if let InputEvent::Change = event {
                    cx.notify();
                }
            }),
            cx.subscribe_in(&key, window, |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.connect(window, cx);
                }
            }),
        ];
        let mut view = Self {
            ctx,
            server: Server::Opening,
            library: None,
            loading: false,
            busy: false,
            problem: None,
            note: None,
            url,
            key,
            search,
            selected: None,
            preview: cx.new(|cx| TextareaState::new(window, cx).auto_grow(4, 24)),
            preview_text: None,
            older: None,
            links: Links::Ready(Vec::new()),
            form: Form::None,
            starting: None,
            confirming: None,
            list_task: None,
            detail_task: None,
            version_task: None,
            change_task: None,
            _subscriptions: subscriptions,
        };
        view.list_task = Some(ask(
            cx,
            stored(|kept| kept.open()),
            |this, reply, cx| match reply {
                Ok(client) => {
                    this.server = Server::In(client);
                    this.refresh(cx);
                }
                Err(error) => {
                    this.server = Server::Out;
                    this.problem = Some(error).filter(|e| *e != TeamError::NotConnected);
                }
            },
        ));
        view
    }

    fn client(&self) -> Option<TeamClient> {
        match &self.server {
            Server::In(client) => Some(client.clone()),
            Server::Opening | Server::Out => None,
        }
    }

    fn connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let url = self.url.read(cx).value().to_string();
        let key = self.key.read(cx).value().to_string();
        self.problem = None;
        self.note = None;
        let client = match TeamClient::new(&url, &key) {
            Ok(client) => client,
            Err(error) => {
                self.problem = Some(error);
                cx.notify();
                return;
            }
        };
        // Not kept in the field: it is in the credential store from here on.
        self.key
            .update(cx, |state, cx| state.set_value("", window, cx));
        self.busy = true;
        let work = async move {
            let library = client.library("", "").await?;
            let kept = client.clone();
            stored(move |connection| connection.save(&kept)).await?;
            Ok::<_, TeamError>((client, library))
        };
        self.change_task = Some(ask(cx, work, |this, reply, _| {
            this.busy = false;
            match reply {
                Ok((client, library)) => {
                    this.server = Server::In(client);
                    this.library = Some(library);
                }
                Err(error) => this.problem = Some(error),
            }
        }));
        cx.notify();
    }

    /// Read the library again. What is shown stays until the answer is here.
    fn refresh(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client() else { return };
        self.loading = true;
        let work = async move { client.library("", "").await };
        self.list_task = Some(ask(cx, work, |this, reply, cx| {
            this.loading = false;
            match reply {
                Ok(library) => {
                    this.library = Some(library);
                    match this.current().map(|q| q.id.clone()) {
                        // A form keeps what was typed in it.
                        Some(id) if matches!(this.form, Form::None) => this.select(id, cx),
                        Some(_) => {}
                        None => this.selected = None,
                    }
                }
                Err(error) => this.problem = Some(error),
            }
        }));
        cx.notify();
    }

    fn current(&self) -> Option<&TeamQuery> {
        let id = self.selected.as_ref()?;
        self.library.as_ref()?.queries.iter().find(|q| &q.id == id)
    }

    fn select(&mut self, id: String, cx: &mut Context<Self>) {
        self.selected = Some(id);
        self.older = None;
        self.version_task = None;
        self.confirming = None;
        self.links = Links::Ready(Vec::new());
        self.detail_task = None;
        let Some((id, sql, editable)) = self
            .current()
            .map(|q| (q.id.clone(), q.sql.clone(), q.editable))
        else {
            return;
        };
        self.preview_text = Some(sql);
        if editable && let Some(client) = self.client() {
            self.links = Links::Loading;
            let work = async move { client.links(&id).await };
            self.detail_task = Some(ask(cx, work, |this, reply, _| {
                this.links = match reply {
                    Ok(links) => Links::Ready(links),
                    Err(error) => Links::Failed(error),
                };
            }));
        }
        cx.notify();
    }

    fn show_version(&mut self, version: u64, cx: &mut Context<Self>) {
        let (Some(client), Some(query)) = (self.client(), self.current()) else {
            return;
        };
        let id = query.id.clone();
        self.problem = None;
        self.confirming = None;
        let work = async move { client.version(&id, version).await };
        self.version_task = Some(ask(cx, work, move |this, reply, _| match reply {
            Ok(sql) => {
                this.older = Some(version);
                this.preview_text = Some(sql);
            }
            Err(error) => this.problem = Some(error),
        }));
        cx.notify();
    }

    fn show_current(&mut self, cx: &mut Context<Self>) {
        self.older = None;
        self.version_task = None;
        self.confirming = None;
        self.preview_text = self.current().map(|q| q.sql.clone());
        cx.notify();
    }

    /// Send one change; `done` runs when the server made it.
    fn change<T: Send + 'static>(
        &mut self,
        work: impl Future<Output = Reply<T>> + Send + 'static,
        cx: &mut Context<Self>,
        done: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
    ) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.problem = None;
        self.note = None;
        self.change_task = Some(ask(cx, work, |this, reply, cx| {
            this.busy = false;
            match reply {
                Ok(value) => {
                    this.confirming = None;
                    done(this, value, cx);
                }
                Err(TeamError::Changed(current)) => this.met_a_change(*current, cx),
                Err(error) => this.problem = Some(error),
            }
        }));
        cx.notify();
    }

    /// Someone saved first. An open form keeps its text and shows theirs.
    fn met_a_change(&mut self, current: TeamQuery, cx: &mut Context<Self>) {
        self.keep(current.clone());
        if let Form::Edit(editor) = &mut self.form {
            editor.conflict(current);
        } else {
            self.problem = Some(TeamError::Changed(Box::new(current.clone())));
            self.select(current.id, cx);
        }
    }

    /// Put the server's answer in the list.
    fn keep(&mut self, query: TeamQuery) {
        let Some(library) = &mut self.library else {
            return;
        };
        match library.queries.iter_mut().find(|q| q.id == query.id) {
            Some(old) => *old = query,
            None => library.queries.push(query),
        }
    }

    fn saved(&mut self, query: TeamQuery, cx: &mut Context<Self>) {
        self.form = Form::None;
        let id = query.id.clone();
        self.note = Some(tf(
            "workbench.team.saved",
            &[("number", query.revision.to_string())],
        ));
        self.keep(query);
        self.select(id, cx);
    }

    fn confirm(&mut self, cx: &mut Context<Self>) {
        let Some(confirming) = self.confirming.clone() else {
            return;
        };
        if confirming == Confirm::Disconnect {
            self.change(stored(|kept| kept.forget()), cx, |this, (), _| {
                this.server = Server::Out;
                this.library = None;
                this.selected = None;
                this.form = Form::None;
                this.list_task = None;
                this.loading = false;
                this.note = Some(t("workbench.team.disconnected"));
            });
            return;
        }
        let (Some(client), Some(query)) = (self.client(), self.current()) else {
            return;
        };
        let (id, revision) = (query.id.clone(), query.revision);
        match confirming {
            Confirm::Disconnect => {}
            Confirm::Delete => self.change(
                async move { client.delete(&id, revision).await },
                cx,
                |this, gone, _| {
                    if let Some(library) = &mut this.library {
                        library.queries.retain(|q| q.id != gone.id);
                    }
                    this.selected = None;
                },
            ),
            Confirm::Restore(version) => self.change(
                async move { client.restore(&id, version, revision).await },
                cx,
                Self::saved,
            ),
            Confirm::Revoke(link) => self.change(
                async move { client.revoke_link(&link).await },
                cx,
                |this, ended, _| {
                    if let Links::Ready(links) = &mut this.links
                        && let Some(link) = links.iter_mut().find(|l| l.id == ended.id)
                    {
                        *link = ended;
                    }
                },
            ),
        }
    }

    fn start_link(&mut self, cx: &mut Context<Self>) {
        let (Some(client), Some(query)) = (self.client(), self.current()) else {
            return;
        };
        let query = Box::new(query.clone());
        let id = query.id.clone();
        self.change(
            async move { client.parameters(&id).await },
            cx,
            move |this, names, _| this.starting = Some((query, names)),
        );
    }

    fn copy(&mut self, text: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.note = Some(t("workbench.team.copied"));
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(name: &str, folder: &str) -> TeamQuery {
        serde_json::from_value(serde_json::json!({
            "id": name, "profile": "p", "name": name, "folder": folder, "sql": "select total",
            "description": "For the month end", "connection": "Warehouse", "database": "sales",
            "author": "ana", "updatedBy": "bo", "updatedAt": "2026-12-24T00:00:00Z", "revision": 3,
        }))
        .unwrap()
    }

    #[test]
    fn a_search_finds_every_word_somewhere() {
        let late = query("Late orders", "Sales/Monthly");
        for hit in ["", "late", "MONTH total", "sales ana"] {
            assert!(matches(&late, hit), "{hit}");
        }
        assert!(!matches(&late, "late billing"));
        let all = [query("b", "Z"), query("B2", ""), query("a", "Z")];
        let folders = by_folder(&all, "");
        let names: Vec<Vec<&str>> = folders
            .values()
            .map(|list| list.iter().map(|q| q.name.as_str()).collect())
            .collect();
        assert_eq!(names, [vec!["B2"], vec!["a", "b"]]);
    }

    #[test]
    fn a_query_opens_on_its_own_connection_or_the_active_one() {
        let named = |name: &str| {
            crate::connection::ConnectionStore::create_sql_login(
                name, "db", 5432, None, "reader", "", true, false,
            )
        };
        let (warehouse, other) = (named("Warehouse"), named("Other"));
        let late = query("Late", "");
        let found = target(&late, &[other.clone(), warehouse.clone()], Some(&other)).unwrap();
        assert_eq!(
            (found.id, found.database.as_deref()),
            (warehouse.id, Some("sales"))
        );
        // Its database belongs to its own connection only.
        let fallback = target(&late, &[], Some(&other)).unwrap();
        assert_eq!((fallback.id, fallback.database), (other.id, other.database));
        assert!(target(&late, &[], None).is_none());
    }

    #[test]
    fn refusals_a_person_can_act_on_have_their_own_words() {
        let server = t("team_queries.error.server");
        let mut seen = std::collections::HashSet::new();
        for code in [
            "signed_out",
            "not_found",
            "not_yours",
            "changed",
            "full",
            "link_refused",
            "link_unnamed",
            "link_not_allowed",
            "link_needs_names",
            "wrong_origin",
            "invalid_people",
            "invalid_limits",
        ] {
            let (message, _) = explain(&TeamError::Refused(code.into()));
            assert_ne!(message, server, "{code}");
            assert!(seen.insert(message), "{code}");
        }
        assert_eq!(explain(&TeamError::Refused("new".into())).0, server);
    }
}
