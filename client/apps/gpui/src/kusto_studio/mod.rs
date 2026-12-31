//! Kusto Studio: one workbench tab per Azure Data Explorer connection. The
//! rail lists the sections; each section is its own view in its own file,
//! built the first time it is opened and kept until the tab closes.
//!
//! Reads go through [`kit::run_read`], which refuses anything that is not a
//! read. A change to the cluster is written as a script and opened in a
//! query tab ([`StudioContext::open_kql`]), where the connection's own
//! safety rules apply; [`kit::run_change`] is for the few one-click actions
//! that already asked for confirmation.

pub mod kit;

mod access;
mod activity;
mod cost;
mod dashboards;
mod health;
mod history;
mod ingest;
mod ingest_failures;
pub(crate) mod metrics;
mod monitor;
mod operations;
mod policies;
mod posture;
mod recipes;
mod saved_queries;
mod schema;
mod table_profile;
mod transforms;
mod workload_groups;

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    AnyElement, AnyView, App, Context, EventEmitter, FocusHandle, MouseButton, MouseDownEvent,
    Render, Window, div, px,
};
use sqlly_core::ConnectionProfile;
use sqlly_services::QueryExecutor;

use crate::localization;
use crate::theme::Theme;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Group {
    Operate,
    Govern,
    Data,
    Query,
    Cost,
}

impl Group {
    const ALL: [Self; 5] = [
        Self::Operate,
        Self::Govern,
        Self::Data,
        Self::Query,
        Self::Cost,
    ];

    fn label(self) -> String {
        localization::text(match self {
            Self::Operate => "kusto_studio.rail.operate_heading",
            Self::Govern => "kusto_studio.rail.govern_heading",
            Self::Data => "kusto_studio.rail.data_heading",
            Self::Query => "kusto_studio.rail.query_heading",
            Self::Cost => "kusto_studio.rail.cost_heading",
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Section {
    Health,
    Activity,
    Operations,
    Metrics,
    Policies,
    WorkloadGroups,
    Access,
    Posture,
    Schema,
    TableProfile,
    Ingest,
    Transforms,
    IngestFailures,
    History,
    SavedQueries,
    Dashboards,
    Recipes,
    Monitor,
    Cost,
}

impl Section {
    pub const ALL: [Self; 19] = [
        Self::Health,
        Self::Activity,
        Self::Operations,
        Self::Metrics,
        Self::Policies,
        Self::WorkloadGroups,
        Self::Access,
        Self::Posture,
        Self::Schema,
        Self::TableProfile,
        Self::Ingest,
        Self::Transforms,
        Self::IngestFailures,
        Self::History,
        Self::SavedQueries,
        Self::Dashboards,
        Self::Recipes,
        Self::Monitor,
        Self::Cost,
    ];

    /// Stable id, never translated.
    pub fn id(self) -> &'static str {
        match self {
            Self::Health => "health",
            Self::Activity => "activity",
            Self::Operations => "operations",
            Self::Metrics => "metrics",
            Self::Policies => "policies",
            Self::WorkloadGroups => "workload_groups",
            Self::Access => "access",
            Self::Posture => "posture",
            Self::Schema => "schema",
            Self::TableProfile => "table_profile",
            Self::Ingest => "ingest",
            Self::Transforms => "transforms",
            Self::IngestFailures => "ingest_failures",
            Self::History => "history",
            Self::SavedQueries => "saved_queries",
            Self::Dashboards => "dashboards",
            Self::Recipes => "recipes",
            Self::Monitor => "monitor",
            Self::Cost => "cost",
        }
    }

    fn group(self) -> Group {
        match self {
            Self::Health => Group::Operate,
            Self::Activity => Group::Operate,
            Self::Operations => Group::Operate,
            Self::Metrics => Group::Operate,
            Self::Policies => Group::Govern,
            Self::WorkloadGroups => Group::Govern,
            Self::Access => Group::Govern,
            Self::Posture => Group::Govern,
            Self::Schema => Group::Data,
            Self::TableProfile => Group::Data,
            Self::Ingest => Group::Data,
            Self::Transforms => Group::Data,
            Self::IngestFailures => Group::Data,
            Self::History => Group::Query,
            Self::SavedQueries => Group::Query,
            Self::Dashboards => Group::Query,
            Self::Recipes => Group::Query,
            Self::Monitor => Group::Query,
            Self::Cost => Group::Cost,
        }
    }

    pub fn label(self) -> String {
        localization::text(match self {
            Self::Health => "kusto_studio.rail.health_item",
            Self::Activity => "kusto_studio.rail.activity_item",
            Self::Operations => "kusto_studio.rail.operations_item",
            Self::Metrics => "kusto_studio.rail.metrics_item",
            Self::Policies => "kusto_studio.rail.policies_item",
            Self::WorkloadGroups => "kusto_studio.rail.workload_groups_item",
            Self::Access => "kusto_studio.rail.access_item",
            Self::Posture => "kusto_studio.rail.posture_item",
            Self::Schema => "kusto_studio.rail.schema_item",
            Self::TableProfile => "kusto_studio.rail.table_profile_item",
            Self::Ingest => "kusto_studio.rail.ingest_item",
            Self::Transforms => "kusto_studio.rail.transforms_item",
            Self::IngestFailures => "kusto_studio.rail.ingest_failures_item",
            Self::History => "kusto_studio.rail.history_item",
            Self::SavedQueries => "kusto_studio.rail.saved_queries_item",
            Self::Dashboards => "kusto_studio.rail.dashboards_item",
            Self::Recipes => "kusto_studio.rail.recipes_item",
            Self::Monitor => "kusto_studio.rail.monitor_item",
            Self::Cost => "kusto_studio.rail.cost_item",
        })
    }

    fn build(self, ctx: StudioContext, window: &mut Window, cx: &mut App) -> AnyView {
        match self {
            Self::Health => health::build(ctx, window, cx),
            Self::Activity => activity::build(ctx, window, cx),
            Self::Operations => operations::build(ctx, window, cx),
            Self::Metrics => metrics::build(ctx, window, cx),
            Self::Policies => policies::build(ctx, window, cx),
            Self::WorkloadGroups => workload_groups::build(ctx, window, cx),
            Self::Access => access::build(ctx, window, cx),
            Self::Posture => posture::build(ctx, window, cx),
            Self::Schema => schema::build(ctx, window, cx),
            Self::TableProfile => table_profile::build(ctx, window, cx),
            Self::Ingest => ingest::build(ctx, window, cx),
            Self::Transforms => transforms::build(ctx, window, cx),
            Self::IngestFailures => ingest_failures::build(ctx, window, cx),
            Self::History => history::build(ctx, window, cx),
            Self::SavedQueries => saved_queries::build(ctx, window, cx),
            Self::Dashboards => dashboards::build(ctx, window, cx),
            Self::Recipes => recipes::build(ctx, window, cx),
            Self::Monitor => monitor::build(ctx, window, cx),
            Self::Cost => cost::build(ctx, window, cx),
        }
    }
}

/// What a section asks of the app.
#[derive(Clone, Debug)]
pub enum KustoStudioEvent {
    /// Open KQL in a new query tab on the studio's connection, not run.
    OpenKql { title: String, text: String },
    /// Open a URL in the browser (Azure portal, Azure Data Explorer web UI).
    OpenUrl(String),
}

type Emit = Rc<dyn Fn(KustoStudioEvent, &mut App)>;

/// Everything a section needs from the studio. Cheap to clone.
#[derive(Clone)]
pub struct StudioContext {
    pub executor: Arc<dyn QueryExecutor>,
    /// The connection, with `database` set to the studio's database.
    pub profile: ConnectionProfile,
    emit: Emit,
}

impl StudioContext {
    pub fn database(&self) -> String {
        self.profile.database.clone().unwrap_or_default()
    }

    /// The connection for a change, with the write rules that hold now.
    pub fn profile_for_change(&self) -> ConnectionProfile {
        crate::mutation_review::with_current_write_rules(
            self.profile.clone(),
            crate::connection::ConnectionStore::global(),
        )
    }

    /// Open `text` in a new query tab for the user to review and run.
    pub fn open_kql(&self, title: impl Into<String>, text: impl Into<String>, cx: &mut App) {
        (self.emit)(
            KustoStudioEvent::OpenKql {
                title: title.into(),
                text: text.into(),
            },
            cx,
        );
    }

    pub fn open_url(&self, url: impl Into<String>, cx: &mut App) {
        (self.emit)(KustoStudioEvent::OpenUrl(url.into()), cx);
    }
}

pub struct KustoStudioView {
    ctx: StudioContext,
    active: Section,
    built: HashMap<Section, AnyView>,
    focus: FocusHandle,
}

impl EventEmitter<KustoStudioEvent> for KustoStudioView {}

impl KustoStudioView {
    pub fn new(
        executor: Arc<dyn QueryExecutor>,
        profile: ConnectionProfile,
        section: Section,
        cx: &mut Context<Self>,
    ) -> Self {
        let this = cx.entity().downgrade();
        // Deferred: a section may call this while the studio is updating.
        let emit = Rc::new(move |event: KustoStudioEvent, cx: &mut App| {
            let this = this.clone();
            cx.defer(move |cx| {
                let _ = this.update(cx, |_, cx| cx.emit(event));
            });
        });
        Self {
            ctx: StudioContext {
                executor,
                profile,
                emit,
            },
            active: section,
            built: HashMap::new(),
            focus: cx.focus_handle(),
        }
    }

    pub fn available_for(profile: Option<&ConnectionProfile>) -> bool {
        profile.is_some_and(|p| p.database_type.is_kql())
    }

    pub fn profile(&self) -> &ConnectionProfile {
        &self.ctx.profile
    }

    pub fn targets(&self, profile: &ConnectionProfile) -> bool {
        self.ctx.profile.id == profile.id && self.ctx.profile.database == profile.database
    }

    pub fn show(&mut self, section: Section, cx: &mut Context<Self>) {
        self.active = section;
        cx.notify();
    }

    fn rail(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let mut rail = div()
            .id("kusto-studio-rail")
            .w(px(s(190.0)))
            .flex_none()
            .h_full()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(s(1.0)))
            .p(px(s(8.0)))
            .border_r_1()
            .border_color(Theme::border());
        for group in Group::ALL {
            rail = rail.child(
                div()
                    .pt(px(s(8.0)))
                    .pb(px(s(2.0)))
                    .px(px(s(8.0)))
                    .text_size(px(Theme::font_size_ratio(0.85)))
                    .text_color(Theme::text_dim())
                    .child(group.label()),
            );
            for section in Section::ALL.into_iter().filter(|s| s.group() == group) {
                let active = section == self.active;
                rail = rail.child(
                    div()
                        .id(section.id())
                        .debug_selector(move || format!("kusto-studio-{}", section.id()))
                        .px(px(s(8.0)))
                        .py(px(s(4.0)))
                        .rounded(px(s(5.0)))
                        .cursor_pointer()
                        .when(active, |d| {
                            d.bg(Theme::text_dim().opacity(0.16))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                        })
                        .hover(|d| d.bg(Theme::text_dim().opacity(0.1)))
                        .child(section.label())
                        .on_click(cx.listener(move |this, _, _, cx| this.show(section, cx))),
                );
            }
        }
        rail.into_any_element()
    }
}

impl Render for KustoStudioView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let s = Theme::scaled;
        let active = self.active;
        if !self.built.contains_key(&active) {
            let view = active.build(self.ctx.clone(), window, cx);
            self.built.insert(active, view);
        }
        let section = self.built.get(&active).cloned();
        let database = self.ctx.database();
        div()
            .id("kusto-studio")
            .key_context("KustoStudio")
            .track_focus(&self.focus)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, window, cx| {
                    if !this.focus.contains_focused(window, cx) {
                        window.focus(&this.focus, cx);
                    }
                }),
            )
            .size_full()
            .flex()
            .flex_col()
            .bg(Theme::bg())
            .font(Theme::ui_font())
            .text_size(px(Theme::font_size()))
            .text_color(Theme::text())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(s(8.0)))
                    .px(px(s(14.0)))
                    .py(px(s(8.0)))
                    .border_b_1()
                    .border_color(Theme::border())
                    .child(
                        div()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(self.ctx.profile.name.clone()),
                    )
                    .child(div().text_color(Theme::text_dim()).child(database)),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h_0()
                    .child(self.rail(cx))
                    .child(div().flex_1().min_w_0().min_h_0().children(section)),
            )
    }
}
