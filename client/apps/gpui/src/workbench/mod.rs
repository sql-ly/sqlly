//! Workbench tools: one tab per surface, each surface in its own file.
//!
//! [`Surface`] is the only registry. The palette, the tab strip and the app
//! wiring read it, so a surface is added here and nowhere else.

mod agent_hub;
mod audit_trail;
pub(crate) mod boards;
mod dictionary;
mod documents;
mod drift;
mod jobs;
pub mod kit;
mod lakehouse;
mod pg_cockpit;
mod privacy;
mod publish;
pub(crate) mod queues;
mod refactor;
pub mod sign_in;
mod spend;
mod staged_import;
mod style_rules;
mod sync;
mod team;
mod team_servers;
mod vault;
mod workload;

use std::rc::Rc;

use gpui::prelude::*;
use gpui::{
    AnyView, App, Context, EventEmitter, FocusHandle, MouseButton, MouseDownEvent, Render, Window,
    div, px,
};
use sqlly_core::ConnectionProfile;
use sqlly_services::Services;

use crate::localization;
use crate::service_router::ServiceRouter;
use crate::theme::Theme;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Surface {
    AgentHub,
    Privacy,
    PgCockpit,
    AuditTrail,
    Vault,
    Team,
    TeamServers,
    Sync,
    StagedImport,
    Drift,
    Dictionary,
    Spend,
    Lakehouse,
    Publish,
    Boards,
    StyleRules,
    Refactor,
    Workload,
    Documents,
    Queues,
    Jobs,
}

/// The submenus of the Tools menu: the catalog key of each name, then its
/// pages. Boards has an item of its own in that menu.
const MENU_GROUPS: [(&str, &[Surface]); 5] = [
    (
        "menu.tools.pages.data",
        &[
            Surface::Sync,
            Surface::StagedImport,
            Surface::Lakehouse,
            Surface::Documents,
        ],
    ),
    (
        "menu.tools.pages.schema",
        &[
            Surface::Drift,
            Surface::Dictionary,
            Surface::Refactor,
            Surface::StyleRules,
        ],
    ),
    (
        "menu.tools.pages.operations",
        &[
            Surface::Workload,
            Surface::PgCockpit,
            Surface::Queues,
            Surface::Jobs,
            Surface::Spend,
        ],
    ),
    (
        "menu.tools.pages.governance",
        &[
            Surface::AuditTrail,
            Surface::Vault,
            Surface::Privacy,
            Surface::AgentHub,
        ],
    ),
    (
        "menu.tools.pages.sharing",
        &[Surface::Team, Surface::TeamServers, Surface::Publish],
    ),
];

/// [`MENU_GROUPS`] without what this release holds back.
pub fn menu_groups() -> impl Iterator<Item = (&'static str, Vec<Surface>)> {
    MENU_GROUPS.into_iter().filter_map(|(name, surfaces)| {
        let released: Vec<_> = surfaces
            .iter()
            .copied()
            .filter(|surface| surface.is_released())
            .collect();
        (!released.is_empty()).then_some((name, released))
    })
}

impl Surface {
    pub const ALL: [Self; 21] = [
        Self::AgentHub,
        Self::Privacy,
        Self::PgCockpit,
        Self::AuditTrail,
        Self::Vault,
        Self::Team,
        Self::TeamServers,
        Self::Sync,
        Self::StagedImport,
        Self::Drift,
        Self::Dictionary,
        Self::Spend,
        Self::Lakehouse,
        Self::Publish,
        Self::Boards,
        Self::StyleRules,
        Self::Refactor,
        Self::Workload,
        Self::Documents,
        Self::Queues,
        Self::Jobs,
    ];

    /// Stable id, never translated.
    pub fn id(self) -> &'static str {
        match self {
            Self::AgentHub => "agent_hub",
            Self::Privacy => "privacy",
            Self::PgCockpit => "pg_cockpit",
            Self::AuditTrail => "audit_trail",
            Self::Vault => "vault",
            Self::Team => "team",
            Self::TeamServers => "team_servers",
            Self::Sync => "sync",
            Self::StagedImport => "staged_import",
            Self::Drift => "drift",
            Self::Dictionary => "dictionary",
            Self::Spend => "spend",
            Self::Lakehouse => "lakehouse",
            Self::Publish => "publish",
            Self::Boards => "boards",
            Self::StyleRules => "style_rules",
            Self::Refactor => "refactor",
            Self::Workload => "workload",
            Self::Documents => "documents",
            Self::Queues => "queues",
            Self::Jobs => "jobs",
        }
    }

    /// Whether this release has it. A surface that is held back is in no menu
    /// and does not open.
    pub fn is_released(self) -> bool {
        use sqlly_core::release::{Feature, is_released};
        is_released(match self {
            // People would lose their saved charts.
            Self::Boards => return true,
            Self::AuditTrail => Feature::AuditTrail,
            Self::Privacy => Feature::Privacy,
            Self::AgentHub => Feature::AgentHub,
            Self::PgCockpit => Feature::PgCockpit,
            Self::Vault => Feature::Vault,
            Self::Team => Feature::TeamLibrary,
            Self::TeamServers => Feature::TeamServers,
            Self::Sync => Feature::Sync,
            Self::StagedImport => Feature::StagedImport,
            Self::Drift => Feature::Drift,
            Self::Dictionary => Feature::Dictionary,
            Self::Spend => Feature::Spend,
            Self::Lakehouse => Feature::Lakehouse,
            Self::Publish => Feature::Publish,
            Self::StyleRules => Feature::StyleRules,
            Self::Refactor => Feature::Refactor,
            Self::Workload => Feature::Workload,
            Self::Documents => Feature::Documents,
            Self::Queues => Feature::Queues,
            Self::Jobs => Feature::Jobs,
        })
    }

    /// The palette command that opens it.
    pub fn command_id(self) -> String {
        format!("workbench.{}", self.id())
    }

    pub fn from_command(id: &str) -> Option<Self> {
        let id = id.strip_prefix("workbench.")?;
        Self::ALL
            .into_iter()
            .find(|s| s.id() == id && s.is_released())
    }

    pub fn title(self) -> String {
        localization::text(match self {
            Self::AgentHub => "workbench.agent_hub.tab_title",
            Self::Privacy => "workbench.privacy.tab_title",
            Self::PgCockpit => "workbench.pg_cockpit.tab_title",
            Self::AuditTrail => "workbench.audit_trail.tab_title",
            Self::Vault => "workbench.vault.tab_title",
            Self::Team => "workbench.team.tab_title",
            Self::TeamServers => "workbench.team_servers.tab_title",
            Self::Sync => "workbench.sync.tab_title",
            Self::StagedImport => "workbench.staged_import.tab_title",
            Self::Drift => "workbench.drift.tab_title",
            Self::Dictionary => "workbench.dictionary.tab_title",
            Self::Spend => "workbench.spend.tab_title",
            Self::Lakehouse => "workbench.lakehouse.tab_title",
            Self::Publish => "workbench.publish.tab_title",
            Self::Boards => "workbench.boards.tab_title",
            Self::StyleRules => "workbench.style_rules.tab_title",
            Self::Refactor => "workbench.refactor.tab_title",
            Self::Workload => "workbench.workload.tab_title",
            Self::Documents => "workbench.documents.tab_title",
            Self::Queues => "workbench.queues.tab_title",
            Self::Jobs => "workbench.jobs.tab_title",
        })
    }

    pub fn keywords(self) -> Vec<&'static str> {
        match self {
            Self::AgentHub => "agent mcp gateway key scope approval audit",
            Self::Privacy => "privacy ai local offline telemetry schema sharing",
            Self::PgCockpit => "postgres pgvector pg_cron rls policy extension",
            Self::AuditTrail => "audit unmask siem production export log",
            Self::Vault => "vault secret 1password hashicorp aws azure cyberark",
            Self::Team => "team library share role sso connection",
            Self::TeamServers => "team server shared connection sign in password role",
            Self::Sync => "sync copy transfer verify receipt compare",
            Self::StagedImport => "import csv excel json parquet staging quarantine",
            Self::Drift => "drift migration preflight baseline schema ci",
            Self::Dictionary => "dictionary documentation impact usage erd",
            Self::Spend => "cost spend budget bigquery snowflake databricks ledger",
            Self::Lakehouse => "parquet iceberg delta s3 duckdb local join",
            Self::Publish => "report publish share notebook embed",
            // Whole phrases too: they were commands of their own before.
            Self::Boards => {
                return vec![
                    "board",
                    "saved charts",
                    "chart dashboard",
                    "chart library",
                    "graph",
                    "plot",
                    "tiles",
                    "refresh",
                    "pin",
                    "share",
                    "digest",
                ];
            }
            Self::StyleRules => "lint format style rules team ci",
            Self::Refactor => "refactor rename column table references",
            Self::Workload => "top sql slow plan history index advisor locks",
            Self::Documents => "mongodb document aggregation dynamodb firestore cosmos vector",
            Self::Queues => "redis queue bullmq celery stream jobs",
            Self::Jobs => "job schedule alert slack teams email webhook",
        }
        .split(' ')
        .collect()
    }

    fn build(self, ctx: WorkbenchContext, window: &mut Window, cx: &mut App) -> AnyView {
        match self {
            Self::AgentHub => agent_hub::build(ctx, window, cx),
            Self::Privacy => privacy::build(ctx, window, cx),
            Self::PgCockpit => pg_cockpit::build(ctx, window, cx),
            Self::AuditTrail => audit_trail::build(ctx, window, cx),
            Self::Vault => vault::build(ctx, window, cx),
            Self::Team => team::build(ctx, window, cx),
            Self::TeamServers => team_servers::build(ctx, window, cx),
            Self::Sync => sync::build(ctx, window, cx),
            Self::StagedImport => staged_import::build(ctx, window, cx),
            Self::Drift => drift::build(ctx, window, cx),
            Self::Dictionary => dictionary::build(ctx, window, cx),
            Self::Spend => spend::build(ctx, window, cx),
            Self::Lakehouse => lakehouse::build(ctx, window, cx),
            Self::Publish => publish::build(ctx, window, cx),
            Self::Boards => boards::build(ctx, window, cx),
            Self::StyleRules => style_rules::build(ctx, window, cx),
            Self::Refactor => refactor::build(ctx, window, cx),
            Self::Workload => workload::build(ctx, window, cx),
            Self::Documents => documents::build(ctx, window, cx),
            Self::Queues => queues::build(ctx, window, cx),
            Self::Jobs => jobs::build(ctx, window, cx),
        }
    }
}

type Emit = Rc<dyn Fn(WorkbenchEvent, &mut App)>;

/// What a surface asks of the app.
#[derive(Clone, Debug)]
#[allow(clippy::enum_variant_names)]
pub enum WorkbenchEvent {
    /// Open `text` in a new query tab on `profile`, not run.
    OpenQuery {
        profile: Box<ConnectionProfile>,
        title: String,
        text: String,
    },
    /// Open another surface.
    OpenSurface(Surface),
    OpenUrl(String),
    /// Renew a sign-in and answer the page that asks.
    SignIn(sign_in::SignIn),
}

/// Everything a surface needs from the app. Cheap to clone.
#[derive(Clone)]
pub struct WorkbenchContext {
    /// The connection active when the tab was opened. A surface that works on
    /// other connections picks from [`Self::connections`].
    pub profile: Option<ConnectionProfile>,
    router: ServiceRouter,
    emit: Emit,
}

impl WorkbenchContext {
    /// Saved connections, as they are now.
    pub fn connections(&self) -> Vec<ConnectionProfile> {
        crate::connection::ConnectionStore::global().list_to_pick()
    }

    /// The services for `profile`: in this process, or over its relay.
    pub fn services(&self, profile: &ConnectionProfile) -> Services {
        self.router.services_for(profile)
    }

    /// Open `text` in a new query tab for the user to review and run. Changes
    /// go this way: the connection's own safety rules apply on Run.
    pub fn open_query(
        &self,
        profile: &ConnectionProfile,
        title: impl Into<String>,
        text: impl Into<String>,
        cx: &mut App,
    ) {
        (self.emit)(
            WorkbenchEvent::OpenQuery {
                profile: Box::new(profile.clone()),
                title: title.into(),
                text: text.into(),
            },
            cx,
        );
    }

    pub fn open_surface(&self, surface: Surface, cx: &mut App) {
        (self.emit)(WorkbenchEvent::OpenSurface(surface), cx);
    }

    pub fn open_url(&self, url: impl Into<String>, cx: &mut App) {
        (self.emit)(WorkbenchEvent::OpenUrl(url.into()), cx);
    }
}

pub struct WorkbenchView {
    surface: Surface,
    ctx: WorkbenchContext,
    body: Option<AnyView>,
    focus: FocusHandle,
}

impl EventEmitter<WorkbenchEvent> for WorkbenchView {}

impl WorkbenchView {
    pub fn new(
        surface: Surface,
        profile: Option<ConnectionProfile>,
        router: ServiceRouter,
        cx: &mut Context<Self>,
    ) -> Self {
        let this = cx.entity().downgrade();
        // Deferred: a surface may call this while the tab is updating.
        let emit = Rc::new(move |event: WorkbenchEvent, cx: &mut App| {
            let this = this.clone();
            cx.defer(move |cx| {
                let _ = this.update(cx, |_, cx| cx.emit(event));
            });
        });
        Self {
            surface,
            ctx: WorkbenchContext {
                profile,
                router,
                emit,
            },
            body: None,
            focus: cx.focus_handle(),
        }
    }

    pub fn surface(&self) -> Surface {
        self.surface
    }

    #[cfg(test)]
    pub(crate) fn context(&self) -> WorkbenchContext {
        self.ctx.clone()
    }
}

impl Render for WorkbenchView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.body.is_none() {
            self.body = Some(self.surface.build(self.ctx.clone(), window, cx));
        }
        div()
            .id("workbench-tool")
            .key_context("WorkbenchTool")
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
            .bg(Theme::bg())
            .font(Theme::ui_font())
            .text_size(px(Theme::font_size()))
            .text_color(Theme::text())
            .children(self.body.clone())
    }
}
