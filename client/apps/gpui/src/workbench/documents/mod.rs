//! Documents: browse, change, aggregate and inspect the collections of any
//! document store.
//!
//! Every read goes to the store's own client with writes off. The only
//! changes made from here are to one document at a time, after a question
//! that names it, and only where the connection's policy allows changes.
//! Everything larger opens as a script in a query tab.

mod backend;
mod browse;
mod inspect;
mod local_sql;
mod model;
mod pipeline;
mod record;
mod search;

use gpui::prelude::*;
use gpui::{AnyElement, AnyView, App, Context, Div, Entity, Render, Subscription, Window, div, px};
use gpui_component::Disableable as _;
use gpui_component::Selectable as _;
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::select::{Select, SelectEvent, SelectState};
use gpui_component::tab::{Tab, TabBar};
use sqlly_core::{ConnectionProfile, ConnectionRoute, DatabaseType};
use sqlly_docstore::Container;
use sqlly_services::query::docstore::holds_containers;
use sqlly_services::tool_read::{ReadError, ToolTable};
use tokio_util::sync::CancellationToken;

use super::WorkbenchContext;
use super::kit::{self, CancelOnDrop, Load};
use crate::connection::ConnectionStore;
use crate::localization;
use crate::theme::Theme;
use backend::Store;
use model::{Failure, Mask};
use record::Request;

pub fn build(ctx: WorkbenchContext, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| DocumentsView::new(ctx, window, cx)).into()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Documents,
    Pipeline,
    Fields,
    Indexes,
    Explain,
    Sql,
}

impl Section {
    /// Aggregation, indexes and explain are MongoDB's own.
    fn offered(mongo: bool) -> &'static [Section] {
        if mongo {
            &[
                Self::Documents,
                Self::Pipeline,
                Self::Fields,
                Self::Indexes,
                Self::Explain,
                Self::Sql,
            ]
        } else {
            &[Self::Documents, Self::Fields, Self::Sql]
        }
    }

    fn label(self) -> String {
        match self {
            Self::Documents => localization::text("workbench.documents.section_documents"),
            Self::Pipeline => localization::text("workbench.documents.section_pipeline"),
            Self::Fields => localization::text("workbench.documents.section_fields"),
            Self::Indexes => localization::text("workbench.documents.section_indexes"),
            Self::Explain => localization::text("workbench.documents.section_explain"),
            Self::Sql => localization::text("workbench.documents.section_sql"),
        }
    }
}

struct DocumentsView {
    ctx: WorkbenchContext,
    profiles: Vec<ConnectionProfile>,
    picker: Entity<SelectState<Vec<String>>>,
    profile: Option<ConnectionProfile>,
    store: Option<Store>,
    mask: Option<Mask>,
    /// The Production row limit of the connection.
    row_limit: Option<usize>,
    top: Load<Vec<Container>>,
    top_job: Option<CancelOnDrop>,
    database: Option<String>,
    inside: Load<Vec<Container>>,
    inside_job: Option<CancelOnDrop>,
    collection: Option<Container>,
    section: Section,
    browse: browse::Browse,
    pipeline: pipeline::Pipeline,
    inspect: inspect::Inspect,
    sql: local_sql::LocalSql,
    _subscriptions: Vec<Subscription>,
}

impl DocumentsView {
    fn new(ctx: WorkbenchContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let profiles: Vec<ConnectionProfile> = ctx
            .connections()
            .into_iter()
            .filter(|p| p.database_type.is_document_store())
            .collect();
        let names: Vec<String> = profiles.iter().map(|p| p.name.clone()).collect();
        let picker = cx.new(|cx| SelectState::new(names, None, window, cx));
        let subscriptions = vec![cx.subscribe_in(
            &picker,
            window,
            |this: &mut Self, picker, _: &SelectEvent<Vec<String>>, window, cx| {
                // By place: two connections may share a name.
                let chosen = picker
                    .read(cx)
                    .selected_index(cx)
                    .and_then(|index| this.profiles.get(index.row))
                    .cloned();
                if let Some(profile) = chosen {
                    this.connect(profile, window, cx);
                }
            },
        )];
        let mut this = Self {
            profiles,
            picker,
            profile: None,
            store: None,
            mask: None,
            row_limit: None,
            top: Load::Idle,
            top_job: None,
            database: None,
            inside: Load::Idle,
            inside_job: None,
            collection: None,
            section: Section::Documents,
            browse: browse::Browse::new(window, cx),
            pipeline: pipeline::Pipeline::default(),
            inspect: inspect::Inspect::new(window, cx),
            sql: local_sql::LocalSql::new(window, cx),
            ctx,
            _subscriptions: subscriptions,
        };
        let active = this
            .ctx
            .profile
            .clone()
            .filter(|p| p.database_type.is_document_store());
        if let Some(profile) = active {
            if let Some(at) = this.profiles.iter().position(|p| p.id == profile.id) {
                this.picker.update(cx, |picker, cx| {
                    picker.set_selected_index(Some(gpui_component::IndexPath::new(at)), window, cx);
                });
            }
            this.connect(profile, window, cx);
        }
        this
    }

    fn connect(&mut self, profile: ConnectionProfile, window: &mut Window, cx: &mut Context<Self>) {
        use crate::preferences::MaskingRulesFile as _;
        let rules = crate::masking_rules::MaskingRules::load();
        self.mask = Some(Mask::new(rules, &profile));
        self.row_limit = record::row_limit(&profile);
        self.store = None;
        self.database = None;
        self.inside = Load::Idle;
        self.inside_job = None;
        self.leave_collection();
        // Tables copied from one connection never mix with another's.
        self.sql = local_sql::LocalSql::new(window, cx);
        self.profile = Some(profile.clone());
        if profile.route != ConnectionRoute::Direct {
            self.top = Load::Idle;
            self.top_job = None;
            cx.notify();
            return;
        }
        self.top = Load::Loading;
        self.top_job = None;
        cx.notify();
        self.open_store(profile, cx);
    }

    fn open_store(&mut self, profile: ConnectionProfile, cx: &mut Context<Self>) {
        let named = profile.database.clone().filter(|name| !name.is_empty());
        self.top_job = Some(kit::run_signed(
            &self.ctx,
            [profile],
            cx,
            |[profile], cancel| backend::connect(profile, cancel),
            move |this: &mut Self, result, cx| match result {
                Ok((store, found)) => {
                    this.store = Some(store);
                    let own = found
                        .iter()
                        .find(|c| holds_containers(&c.kind) && Some(&c.name) == named.as_ref())
                        .map(|c| c.name.clone());
                    this.top = Load::Ready(found);
                    if let Some(name) = own {
                        this.open_database(name, cx);
                    }
                }
                Err(error) => this.top = Load::Error(error),
            },
        ));
        cx.notify();
    }

    fn open_database(&mut self, name: String, cx: &mut Context<Self>) {
        if self.browse.is_saving() {
            return;
        }
        let Some(store) = self.store.clone() else {
            return;
        };
        self.database = Some(name.clone());
        self.leave_collection();
        self.list_inside(store, name, cx);
    }

    fn list_inside(&mut self, store: Store, name: String, cx: &mut Context<Self>) {
        self.inside = Load::Loading;
        self.inside_job = Some(self.on_store(
            cx,
            move |cancel| async move {
                backend::containers(store, name, cancel)
                    .await
                    .map_err(Failure::from)
            },
            |this: &mut Self, result, _| {
                this.inside = match result {
                    Ok(found) => Load::Ready(found),
                    Err(error) => Load::Error(error),
                };
            },
        ));
        cx.notify();
    }

    /// Nothing read from one collection stays on the page of another.
    fn leave_collection(&mut self) {
        self.collection = None;
        self.browse.clear();
        self.pipeline.clear_previews();
        self.inspect.clear();
    }

    fn open_collection(
        &mut self,
        container: Container,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.browse.is_saving() {
            return;
        }
        self.leave_collection();
        self.browse.start(self.engine(), &container, window, cx);
        self.collection = Some(container);
        if self.section == Section::Documents {
            self.read_documents(cx);
        }
        cx.notify();
    }

    fn engine(&self) -> Option<DatabaseType> {
        self.profile.as_ref().map(|p| p.database_type)
    }

    fn is_mongo(&self) -> bool {
        self.engine() == Some(DatabaseType::MongoDb)
    }

    /// By the connection's settings as they are now, not as they were when
    /// the page opened it.
    fn can_write(&self) -> bool {
        self.profile.as_ref().is_some_and(may_write)
    }

    /// `cap`, or the Production row limit when that is lower.
    fn within_limit(&self, cap: usize) -> usize {
        record::within(self.row_limit, cap)
    }

    /// `statement` as it goes on record. `None` before a connection.
    fn request(&self, statement: &str, change: bool) -> Option<Request> {
        Some(Request {
            profile: self.profile.clone()?,
            database: self.database.clone(),
            statement: statement.to_string(),
            change,
        })
    }

    /// `error` of `statement`, without the values of hidden fields.
    fn showable(&self, statement: &str, error: ReadError) -> ReadError {
        match &self.mask {
            Some(mask) => mask.error(statement, error).worded(),
            None => error,
        }
    }

    /// `orders`, or `shop.orders`.
    fn target(&self) -> String {
        match &self.collection {
            Some(Container {
                name,
                parent: Some(parent),
                ..
            }) => format!("{parent}.{name}"),
            Some(container) => container.name.clone(),
            None => String::new(),
        }
    }

    /// Open a statement in a query tab, where the connection's own rules
    /// decide about running it.
    fn to_query_tab(&self, statement: &str, cx: &mut App) {
        let Some(profile) = &self.profile else {
            return;
        };
        let text = match &self.database {
            Some(database) if self.is_mongo() => format!("use {database}\n{statement}"),
            _ => statement.to_string(),
        };
        let mut profile = profile.clone();
        // DynamoDB and Pinecone have no databases: their field stays as it is.
        if self.database.is_some() {
            profile.database = self.database.clone();
        }
        self.ctx.open_query(&profile, self.target(), text, cx);
    }

    fn render_containers(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let list = |id: &'static str| {
            div()
                .id(id)
                .flex()
                .flex_col()
                .gap(px(s(2.0)))
                .flex_1()
                .min_h(px(0.0))
                .overflow_y_scroll()
        };
        let mut column = div()
            .w(px(s(230.0)))
            .flex_shrink_0()
            .h_full()
            .flex()
            .flex_col()
            .gap(px(s(8.0)));
        column = match &self.top {
            Load::Idle => column,
            Load::Loading => column.child(kit::loading()),
            Load::Error(error) => column.child(kit::error_block(error)),
            Load::Ready(found) if found.is_empty() => {
                column.child(dim(localization::text("workbench.documents.no_databases")))
            }
            Load::Ready(found) => column.child(list("documents-top").children(
                found.iter().enumerate().map(|(at, container)| {
                    let chosen = match holds_containers(&container.kind) {
                        true => self.database.as_ref() == Some(&container.name),
                        false => self.collection.as_ref() == Some(container),
                    };
                    self.container_button(("documents-top-item", at), container, chosen, cx)
                }),
            )),
        };
        column = match &self.inside {
            Load::Idle => column,
            Load::Loading => column.child(kit::loading()),
            Load::Error(error) => column.child(kit::error_block(error)),
            Load::Ready(found) if found.is_empty() => column.child(dim(localization::text(
                "workbench.documents.nothing_inside",
            ))),
            Load::Ready(found) => column.child(list("documents-inside").children(
                found.iter().enumerate().map(|(at, container)| {
                    let chosen = self.collection.as_ref() == Some(container);
                    self.container_button(("documents-inside-item", at), container, chosen, cx)
                }),
            )),
        };
        column.into_any_element()
    }

    fn container_button(
        &self,
        id: (&'static str, usize),
        container: &Container,
        chosen: bool,
        cx: &mut Context<Self>,
    ) -> Button {
        let target = container.clone();
        // The kind is the engine's own word, as in its documentation.
        Button::new(id)
            .label(container.name.clone())
            .tooltip(container.kind.clone())
            .ghost()
            .small()
            .selected(chosen)
            .on_click(cx.listener(move |this, _, window, cx| {
                if holds_containers(&target.kind) {
                    this.open_database(target.name.clone(), cx);
                } else {
                    this.open_collection(target.clone(), window, cx);
                    // A table has indexes and an index has namespaces.
                    if target.parent.is_none()
                        && matches!(
                            this.engine(),
                            Some(DatabaseType::DynamoDb | DatabaseType::Pinecone)
                        )
                        && let Some(store) = this.store.clone()
                    {
                        this.list_inside(store, target.name.clone(), cx);
                    }
                }
            }))
    }

    fn render_section(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let sections = Section::offered(self.is_mongo());
        if !sections.contains(&self.section) {
            self.section = Section::Documents;
        }
        let selected = sections
            .iter()
            .position(|section| *section == self.section)
            .unwrap_or(0);
        let this = cx.entity();
        let tabs = TabBar::new("documents-sections")
            .underline()
            .selected_index(selected)
            .on_click(move |index: &usize, _window, app| {
                let section = sections.get(*index).copied();
                this.update(app, |view, cx| {
                    if let Some(section) = section {
                        view.section = section;
                        if section == Section::Documents && view.browse.is_idle() {
                            view.read_documents(cx);
                        }
                        cx.notify();
                    }
                });
            })
            .children(
                sections
                    .iter()
                    .map(|section| Tab::new().label(section.label())),
            );
        let body = match self.section {
            Section::Documents => self.render_browse(window, cx),
            Section::Pipeline => self.render_pipeline(cx),
            Section::Fields => self.render_fields(cx),
            Section::Indexes => self.render_indexes(cx),
            Section::Explain => self.render_explain(window, cx),
            Section::Sql => self.render_sql(cx),
        };
        div()
            .flex_1()
            .min_w(px(0.0))
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(10.0)))
            .child(
                div()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(self.target()),
            )
            .child(tabs)
            .child(body)
            .into_any_element()
    }
}

impl Render for DocumentsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let s = Theme::scaled;
        let page = kit::page(
            "workbench-documents",
            localization::text("workbench.documents.heading"),
            localization::text("workbench.documents.summary"),
        );
        if self.profiles.is_empty() && self.profile.is_none() {
            return page.child(localization::text("workbench.documents.no_connections"));
        }
        let page = page.child(
            div()
                .flex()
                .items_center()
                .gap(px(s(8.0)))
                .child(localization::text("workbench.documents.connection_label"))
                .child(
                    div()
                        .w(px(s(280.0)))
                        .child(Select::new(&self.picker).w_full()),
                )
                .child(
                    Button::new("documents-reconnect")
                        .label(localization::text("workbench.documents.reload_button"))
                        .small()
                        .disabled(self.profile.is_none() || self.top.is_loading())
                        .on_click(cx.listener(|this, _, window, cx| {
                            if let Some(profile) = this.profile.clone() {
                                this.connect(profile, window, cx);
                            }
                        })),
                ),
        );
        let Some(profile) = &self.profile else {
            return page.child(dim(localization::text(
                "workbench.documents.choose_connection",
            )));
        };
        if profile.route != ConnectionRoute::Direct {
            return page.child(localization::text("workbench.documents.relay_unavailable"));
        }
        let containers = self.render_containers(cx);
        let body = if self.collection.is_some() {
            self.render_section(window, cx)
        } else if self.top.ready().is_some() {
            dim(localization::text("workbench.documents.choose_collection")).into_any_element()
        } else {
            div().into_any_element()
        };
        page.child(
            div()
                .flex()
                .flex_row()
                .items_start()
                .gap(px(s(14.0)))
                .child(div().h(px(s(560.0))).flex_shrink_0().child(containers))
                .child(body),
        )
    }
}

fn may_write(profile: &ConnectionProfile) -> bool {
    let store = ConnectionStore::global();
    record::may_change(profile, store)
        && store
            .get(profile.id.0)
            .is_none_or(|saved| record::may_change(&saved, store))
}

impl DocumentsView {
    /// [`task`] that asks the open store. Its sign-in may have run out since
    /// the page opened it.
    fn on_store<T, F>(
        &self,
        cx: &mut Context<Self>,
        work: impl FnOnce(CancellationToken) -> F + 'static,
        done: impl FnOnce(&mut Self, Result<T, ReadError>, &mut Context<Self>) + 'static,
    ) -> CancelOnDrop
    where
        T: Send + 'static,
        F: Future<Output = Result<T, Failure>> + Send + 'static,
    {
        let (Some(profile), Some(store)) = (self.profile.clone(), self.store.clone()) else {
            return task(cx, work, done);
        };
        kit::run_signed(
            &self.ctx,
            [profile],
            cx,
            move |[profile], cancel| {
                store.keep_signed_in(&profile);
                let work = work(cancel);
                async move { Ok(work.await) }
            },
            |this: &mut Self, result: Result<Result<T, Failure>, ReadError>, cx| {
                let result = result.and_then(|inner| inner.map_err(Failure::worded));
                done(this, result, cx);
            },
        )
    }
}

/// [`kit::run_task`] for work whose failure is worded here, on the thread
/// that knows the app's language.
fn task<T, F>(
    cx: &mut Context<DocumentsView>,
    work: impl FnOnce(CancellationToken) -> F,
    done: impl FnOnce(&mut DocumentsView, Result<T, ReadError>, &mut Context<DocumentsView>) + 'static,
) -> CancelOnDrop
where
    T: Send + 'static,
    F: Future<Output = Result<T, Failure>> + Send + 'static,
{
    kit::run_task(
        cx,
        move |cancel| {
            let work = work(cancel);
            async move { Ok(work.await) }
        },
        move |this: &mut DocumentsView, result: Result<Result<T, Failure>, ReadError>, cx| {
            let result = result.and_then(|inner| inner.map_err(Failure::worded));
            done(this, result, cx);
        },
    )
}

fn no_documents() -> Div {
    dim(localization::text("workbench.documents.no_documents"))
}

fn dim(text: String) -> Div {
    div().text_color(Theme::text_dim()).child(text)
}

fn warning(text: String) -> Div {
    div().text_color(Theme::warning()).child(text)
}

/// A row of controls that wraps on a narrow window.
fn controls() -> Div {
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(Theme::scaled(8.0)))
}

/// A labelled field that shares its row.
fn field(label: String, control: impl IntoElement) -> Div {
    let s = Theme::scaled;
    div()
        .flex_1()
        .min_w(px(s(180.0)))
        .flex()
        .flex_col()
        .gap(px(s(2.0)))
        .child(
            div()
                .text_size(px(Theme::font_size_ratio(0.85)))
                .text_color(Theme::text_dim())
                .child(label),
        )
        .child(control)
}

/// Text the user edits as code, at a fixed height.
fn code(height: f32, control: impl IntoElement) -> Div {
    div()
        .h(px(Theme::scaled(height)))
        .w_full()
        .font_family(Theme::editor_font_family())
        .child(control)
}

fn grid_frame(height: f32, grid: impl IntoElement) -> Div {
    div()
        .h(px(Theme::scaled(height)))
        .w_full()
        .border_1()
        .border_color(Theme::border())
        .child(grid)
}

type Grid = Option<Entity<sqlly_datatable::SqllyDataTable>>;

fn grid_of(table: &ToolTable, cx: &mut App) -> Grid {
    kit::grid(table, cx)
}
