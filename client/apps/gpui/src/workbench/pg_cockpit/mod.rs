//! PostgreSQL cockpit: extensions, pgvector, pg_cron, row-level security and
//! query statistics of one connection. The logic is in
//! [`sqlly_services::pg_cockpit`]; every change opens as a script.

mod extensions;
mod indexes;
mod jobs;
mod map;
mod policies;
mod policy_views;
mod search;
mod statements;
#[cfg(test)]
mod test_support;
mod ui;
mod vectors;

use std::sync::Arc;

use gpui::prelude::*;
use gpui::{AnyView, App, Context, Render, Window};
use gpui_component::Disableable as _;
use gpui_component::button::Button;
use sqlly_core::ConnectionProfile;
use sqlly_services::pg_cockpit::extensions::{EXTENSIONS_SQL, Extension, read_extensions};
use sqlly_services::pg_cockpit::{ENV_SQL, ServerEnv, read_env, supports};
use sqlly_services::tool_read::ReadError;

use super::WorkbenchContext;
use super::kit::{self, CancelOnDrop, Load};
use crate::connection::ConnectionStore;
use crate::localization;
use crate::mutation_review::SafetyFeatures;
use ui::Choice;

pub fn build(ctx: WorkbenchContext, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| Cockpit::new(ctx, window, cx)).into()
}

/// What every section works on.
#[derive(Clone)]
struct Target {
    ctx: WorkbenchContext,
    profile: ConnectionProfile,
    env: ServerEnv,
    extensions: Arc<Vec<Extension>>,
}

/// The connection as it is saved now, with the tunnel it goes through.
fn saved(profile: &ConnectionProfile) -> ConnectionProfile {
    ConnectionStore::global().picked(profile)
}

/// What the safety settings of a connection keep the page from doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Limits {
    production: bool,
    reads_only: bool,
}

impl Target {
    /// Use the connection as it is saved now: the tab can be open for long.
    /// For the start of every action, and before its buttons are drawn.
    /// The server and the database stay the ones the page shows: if the
    /// connection leads elsewhere by now, its new settings are not taken over,
    /// and a script made here is refused.
    fn refresh(&mut self) {
        if ConnectionStore::global().current(&self.profile).is_none() {
            return;
        }
        let database = self.profile.database.take();
        self.profile = ConnectionProfile {
            database,
            ..saved(&self.profile)
        };
    }

    fn limits(&self) -> Limits {
        let store = ConnectionStore::global();
        let safety = SafetyFeatures::effective_for_profile(&self.profile, store);
        Limits {
            production: safety.is_production,
            reads_only: safety.selects_only() || self.profile.enforces_read_only(),
        }
    }

    fn installed(&self, name: &str) -> Option<&Extension> {
        self.extensions
            .iter()
            .find(|e| e.name == name && e.installed.is_some())
    }

    fn open(&self, title: String, script: String, cx: &mut App) {
        self.ctx.open_query(&self.profile, title, script, cx);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Section {
    Extensions,
    Vectors,
    Jobs,
    Policies,
    Statements,
}

struct Cockpit {
    ctx: WorkbenchContext,
    profiles: Vec<ConnectionProfile>,
    picker: Choice,
    section: Section,
    env: Load<ServerEnv>,
    target: Load<Target>,
    /// Kept while the tab is open, so a switch loses nothing.
    open: Vec<(Section, AnyView)>,
    _work: Vec<CancelOnDrop>,
}

impl Cockpit {
    fn new(ctx: WorkbenchContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let profiles: Vec<ConnectionProfile> = ctx
            .connections()
            .into_iter()
            .filter(|p| supports(p.database_type))
            .collect();
        let selected = ctx
            .profile
            .as_ref()
            .and_then(|current| profiles.iter().position(|p| p.id == current.id));
        let names = profiles
            .iter()
            .enumerate()
            .map(|(i, p)| {
                // The picker finds a connection by its name.
                let taken = profiles[..i].iter().any(|other| other.name == p.name);
                if taken {
                    format!("{} ({})", p.name, i + 1)
                } else {
                    p.name.clone()
                }
            })
            .collect();
        let picker = Choice::new(names, selected, window, cx).on_pick(
            window,
            cx,
            |this: &mut Self, _, cx| this.reload(cx),
        );
        let mut this = Self {
            ctx,
            profiles,
            picker,
            section: Section::Extensions,
            env: Load::Idle,
            target: Load::Idle,
            open: Vec::new(),
            _work: Vec::new(),
        };
        this.reload(cx);
        this
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        self.open.clear();
        self._work.clear();
        self.env = Load::Idle;
        self.target = Load::Idle;
        let Some(profile) = self
            .picker
            .index(cx)
            .and_then(|i| self.profiles.get(i))
            .map(saved)
        else {
            return;
        };
        self.env = Load::Loading;
        self.target = Load::Loading;
        let read = kit::run_read(
            &self.ctx,
            &profile.clone(),
            ENV_SQL,
            cx,
            move |this: &mut Self, result, cx| match result {
                Ok(table) => match read_env(&table) {
                    Some(env) => {
                        this.env = Load::Ready(env.clone());
                        this.read_extensions(profile, env, cx);
                    }
                    None => this.target = Load::Error(ReadError::EndedEarly),
                },
                Err(error) => this.target = Load::Error(error),
            },
        );
        self._work.push(read);
    }

    fn read_extensions(
        &mut self,
        profile: ConnectionProfile,
        env: ServerEnv,
        cx: &mut Context<Self>,
    ) {
        let ctx = self.ctx.clone();
        let read = kit::run_read(
            &self.ctx,
            &profile.clone(),
            EXTENSIONS_SQL,
            cx,
            move |this: &mut Self, result, _| {
                this.target = match result {
                    Ok(table) => Load::Ready(Target {
                        ctx,
                        profile,
                        env,
                        extensions: Arc::new(read_extensions(&table)),
                    }),
                    Err(error) => Load::Error(error),
                };
            },
        );
        self._work.push(read);
    }

    fn section_view(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyView> {
        let section = self.section;
        if let Some((_, view)) = self.open.iter().find(|(open, _)| *open == section) {
            return Some(view.clone());
        }
        let target = self.target.ready()?.clone();
        let view: AnyView = match section {
            Section::Extensions => cx
                .new(|cx| extensions::ExtensionsPane::new(target, cx))
                .into(),
            Section::Vectors => cx.new(|cx| vectors::VectorsPane::new(target, cx)).into(),
            Section::Jobs => cx.new(|cx| jobs::JobsPane::new(target, window, cx)).into(),
            Section::Policies => cx
                .new(|cx| policies::PoliciesPane::new(target, window, cx))
                .into(),
            Section::Statements => cx.new(|_| statements::StatementsPane::new(target)).into(),
        };
        self.open.push((section, view.clone()));
        Some(view)
    }
}

impl Render for Cockpit {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let page = kit::page(
            "pg-cockpit",
            localization::text("workbench.pg_cockpit.tab_title"),
            localization::text("workbench.pg_cockpit.summary"),
        );
        if self.profiles.is_empty() {
            return page.child(ui::note(localization::text(
                "workbench.pg_cockpit.shell.no_connections",
            )));
        }
        let view = self.section_view(window, cx);
        let this = cx.entity().downgrade();
        let sections = crate::segmented::segmented_control(
            "pg-cockpit-sections",
            [
                (
                    Section::Extensions,
                    localization::text("workbench.pg_cockpit.shell.extensions"),
                ),
                (
                    Section::Vectors,
                    localization::text("workbench.pg_cockpit.shell.vectors"),
                ),
                (
                    Section::Jobs,
                    localization::text("workbench.pg_cockpit.shell.jobs"),
                ),
                (
                    Section::Policies,
                    localization::text("workbench.pg_cockpit.shell.policies"),
                ),
                (
                    Section::Statements,
                    localization::text("workbench.pg_cockpit.shell.statements"),
                ),
            ],
            self.section,
            move |section, _, cx| {
                let _ = this.update(cx, |this: &mut Self, cx| {
                    this.section = section;
                    cx.notify();
                });
            },
        );
        let server = self.env.ready().map(|env| {
            ui::note(localization::format(
                "workbench.pg_cockpit.shell.server",
                &[
                    ("version", env.version_text.as_str()),
                    ("database", env.database.as_str()),
                    ("role", env.role.as_str()),
                ],
            ))
        });
        page.child(
            ui::row()
                .child(ui::labeled(
                    localization::text("workbench.pg_cockpit.shell.connection"),
                    self.picker.view(),
                ))
                .child(
                    Button::new("pg-cockpit-reload")
                        .label(ui::reload_label())
                        .disabled(self.target.is_loading() || self.picker.index(cx).is_none())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.reload(cx);
                            cx.notify();
                        })),
                ),
        )
        .children(server)
        .child(sections)
        .child(match (&self.target, view) {
            (_, Some(view)) => view.into_any_element(),
            (Load::Error(error), None) => kit::error_block(error),
            (Load::Loading, None) => kit::loading(),
            _ => ui::note(localization::text("workbench.pg_cockpit.shell.pick")).into_any_element(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_page_stays_on_the_server_and_database_it_shows() {
        let store = ConnectionStore::global();
        let mut target = test_support::silent_target();
        target.profile.database = Some("app".into());
        let first = target.profile.clone();
        let id = first.id.0;
        store.change_in_memory(id, Some(first.clone()));

        let mut now = first.clone();
        now.name = "Renamed".into();
        now.database = Some("other".into());
        now.production_override = Some(true);
        store.change_in_memory(id, Some(now.clone()));
        target.refresh();
        assert_eq!(target.profile.name, "Renamed");
        assert_eq!(target.profile.database.as_deref(), Some("app"));
        assert!(target.limits().production);

        now.server = "new.example".into();
        now.name = "Moved".into();
        store.change_in_memory(id, Some(now));
        target.refresh();
        assert_eq!(target.profile.server, first.server);
        assert_eq!(target.profile.name, "Renamed");

        store.change_in_memory(id, None);
        target.refresh();
        assert_eq!(target.profile.server, first.server);
    }
}
