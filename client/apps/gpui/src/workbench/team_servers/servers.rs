//! The team servers this app is signed in to. They belong to the app and not
//! to the tab: closing the tab must not close the connections under a query.

use std::collections::BTreeMap;

use gpui::prelude::*;
use gpui::{App, Context, Entity, Global};
use sqlly_core::{ConnectionId, ConnectionProfile};
use sqlly_services::security::loopback_redirect::LoopbackPages;
use sqlly_services::team_server::{
    PendingSignIn, SharedProfile, TeamServer, TeamServerError, TeamSession,
};
use sqlly_services::tool_read::ReadError;

use crate::connection::ConnectionStore;
use crate::localization;
use crate::service_router::ServiceRouter;
use crate::workbench::kit::{self, CancelOnDrop, Load};

struct Handle(Entity<Servers>);

impl Global for Handle {}

/// Why something did not work.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Problem {
    Server(TeamServerError),
    /// A connection of the same id is listed already.
    Listed(String),
    /// The session is over; with the server's reason when it gave one.
    Closed(Option<String>),
    App(String),
}

impl Problem {
    pub fn text(&self) -> String {
        let with = |key: &str, error: &str| localization::format(key, &[("error", error)]);
        match self {
            Self::Listed(name) => localization::format(
                "workbench.team_servers.problem_listed",
                &[("name", name.as_str())],
            ),
            Self::Closed(None) => localization::text("workbench.team_servers.problem_closed"),
            Self::Closed(Some(reason)) => with("workbench.team_servers.problem_closed_why", reason),
            Self::App(error) => with("workbench.team_servers.problem_app", error),
            Self::Server(error) => match error {
                TeamServerError::Address => {
                    localization::text("workbench.team_servers.problem_address")
                }
                TeamServerError::Browser(error) => {
                    with("workbench.team_servers.problem_browser", error)
                }
                TeamServerError::TimedOut => {
                    localization::text("workbench.team_servers.problem_timed_out")
                }
                TeamServerError::NotAccepted => {
                    localization::text("workbench.team_servers.problem_not_accepted")
                }
                TeamServerError::SignedOut => {
                    localization::text("workbench.team_servers.problem_signed_out")
                }
                TeamServerError::Refused(words) => words.clone(),
                TeamServerError::Unreachable(error) => {
                    with("workbench.team_servers.problem_unreachable", error)
                }
                TeamServerError::NotATeamServer => {
                    localization::text("workbench.team_servers.problem_not_a_server")
                }
                TeamServerError::Version(version) => localization::format(
                    "workbench.team_servers.problem_version",
                    &[("version", version)],
                ),
            },
        }
    }
}

/// Both ways a task can fail, as one.
fn joined<T>(result: Result<Result<T, TeamServerError>, ReadError>) -> Result<T, Problem> {
    match result {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(Problem::Server(error)),
        Err(error) => Err(Problem::App(error.to_string())),
    }
}

/// An open profile and the connections it put in the explorer.
pub struct OpenProfile {
    pub connections: Vec<ConnectionProfile>,
    /// Tells this session from an earlier one of the same profile.
    serial: u64,
    router: ServiceRouter,
    session: TeamSession,
}

pub enum Opened {
    Opening(#[allow(dead_code)] CancelOnDrop),
    Open(Box<OpenProfile>),
    Failed(Problem),
}

pub struct SignedIn {
    pub key: u64,
    pub server: TeamServer,
    pub profiles: Load<Vec<SharedProfile>>,
    /// Why the list could not be read.
    pub problem: Option<Problem>,
    /// By profile id.
    pub open: BTreeMap<String, Opened>,
    task: Option<CancelOnDrop>,
}

pub enum SigningIn {
    /// Getting ready to hear from the browser.
    Starting(#[allow(dead_code)] CancelOnDrop),
    Waiting {
        url: String,
        _task: CancelOnDrop,
    },
}

#[derive(Default)]
pub struct Servers {
    pub signed_in: Vec<SignedIn>,
    pub signing_in: Option<SigningIn>,
    /// The last thing that failed and belongs to no server in the list.
    pub problem: Option<Problem>,
    sign_out_task: Option<CancelOnDrop>,
    last: u64,
}

/// The page the browser ends on. The usual one speaks of Microsoft.
fn pages() -> LoopbackPages {
    LoopbackPages::localized(|message| match message.key() {
        Some("services.security.loopback.pages.success.body") => {
            localization::text("workbench.team_servers.page_done")
        }
        Some("services.security.loopback.pages.failure.body") => {
            localization::text("workbench.team_servers.page_failed")
        }
        Some(
            "services.security.loopback.pages.success.footer"
            | "services.security.loopback.pages.failure.footer",
        ) => localization::text("workbench.team_servers.tab_title"),
        _ => localization::message(message),
    })
}

impl Servers {
    pub fn global(cx: &mut App) -> Entity<Self> {
        if let Some(handle) = cx.try_global::<Handle>() {
            return handle.0.clone();
        }
        let servers = cx.new(|_| Self::default());
        cx.set_global(Handle(servers.clone()));
        servers
    }

    fn next(&mut self) -> u64 {
        self.last += 1;
        self.last
    }

    fn server(&mut self, key: u64) -> Option<&mut SignedIn> {
        self.signed_in.iter_mut().find(|s| s.key == key)
    }

    pub fn sign_in(&mut self, address: String, cx: &mut Context<Self>) {
        self.problem = None;
        let pages = pages();
        let task = kit::run_task(
            cx,
            move |_| async move { Ok(PendingSignIn::start(&address, pages).await) },
            |this: &mut Self, result, cx| match joined(result) {
                Ok(pending) => this.wait_for_browser(pending, cx),
                Err(problem) => {
                    this.signing_in = None;
                    this.problem = Some(problem);
                }
            },
        );
        self.signing_in = Some(SigningIn::Starting(task));
        cx.notify();
    }

    fn wait_for_browser(&mut self, pending: PendingSignIn, cx: &mut Context<Self>) {
        let url = pending.url();
        cx.open_url(&url);
        let device = crate::store::hostname();
        let task = kit::run_task(
            cx,
            move |_| async move { Ok(pending.finish(&device).await) },
            |this: &mut Self, result, cx| {
                this.signing_in = None;
                match joined(result) {
                    Ok(server) => {
                        let key = this.next();
                        this.signed_in.push(SignedIn {
                            key,
                            server,
                            profiles: Load::Idle,
                            problem: None,
                            open: BTreeMap::new(),
                            task: None,
                        });
                        this.refresh(key, cx);
                    }
                    Err(problem) => this.problem = Some(problem),
                }
            },
        );
        self.signing_in = Some(SigningIn::Waiting { url, _task: task });
    }

    pub fn cancel_sign_in(&mut self, cx: &mut Context<Self>) {
        self.signing_in = None;
        cx.notify();
    }

    /// Read again what the person may open.
    pub fn refresh(&mut self, key: u64, cx: &mut Context<Self>) {
        let Some(server) = self.server(key).map(|s| s.server.clone()) else {
            return;
        };
        let task = kit::run_task(
            cx,
            move |_| async move { Ok(server.profiles().await) },
            move |this: &mut Self, result, _| {
                let Some(entry) = this.server(key) else {
                    return;
                };
                (entry.profiles, entry.problem) = match joined(result) {
                    Ok(profiles) => (Load::Ready(profiles), None),
                    Err(problem) => (Load::Idle, Some(problem)),
                };
            },
        );
        if let Some(entry) = self.server(key) {
            entry.profiles = Load::Loading;
            entry.problem = None;
            entry.task = Some(task);
        }
        cx.notify();
    }

    pub fn open(
        &mut self,
        key: u64,
        profile: String,
        router: ServiceRouter,
        cx: &mut Context<Self>,
    ) {
        let Some(server) = self.server(key).map(|s| s.server.clone()) else {
            return;
        };
        let language = sqlly_i18n::current_language().code();
        let wanted = profile.clone();
        let opened = profile.clone();
        let task = kit::run_task(
            cx,
            move |_| async move { Ok(server.open(&wanted, language).await) },
            move |this: &mut Self, result, cx| {
                let state = match joined(result)
                    .and_then(|session| this.adopt(key, opened.clone(), session, router, cx))
                {
                    Ok(open) => Opened::Open(Box::new(open)),
                    Err(problem) => Opened::Failed(problem),
                };
                if let Some(entry) = this.server(key) {
                    entry.open.insert(opened, state);
                }
            },
        );
        if let Some(entry) = self.server(key) {
            entry.open.insert(profile, Opened::Opening(task));
        }
        cx.notify();
    }

    /// List the session's connections, and send their work through it.
    fn adopt(
        &mut self,
        key: u64,
        profile: String,
        session: TeamSession,
        router: ServiceRouter,
        cx: &mut Context<Self>,
    ) -> Result<OpenProfile, Problem> {
        let store = ConnectionStore::global();
        // Marks each one as reachable through the server only, and drops
        // anything a server has no business setting here, such as a tunnel.
        let connections = session.catalog.client_listing().profiles;
        if let Some(taken) = connections.iter().find(|p| store.get(p.id.0).is_some()) {
            return Err(Problem::Listed(taken.name.clone()));
        }
        for connection in &connections {
            router.install(connection, session.services.clone());
            store.add_unsaved(connection.clone());
        }
        crate::sidebar::refresh_active(cx);

        let serial = self.next();
        let mut closed = session.closed.clone();
        cx.spawn(async move |this, cx| {
            let _ = closed.wait_for(|closed| *closed).await;
            let _ = this.update(cx, |this, cx| this.lost(key, &profile, serial, cx));
        })
        .detach();
        Ok(OpenProfile {
            connections,
            serial,
            router,
            session,
        })
    }

    /// A session ended by itself: an administrator, a changed rule, the
    /// network.
    fn lost(&mut self, key: u64, profile: &str, serial: u64, cx: &mut Context<Self>) {
        let Some(entry) = self.server(key) else {
            return;
        };
        let Some(Opened::Open(open)) = entry.open.get(profile) else {
            return;
        };
        if open.serial != serial {
            return;
        }
        let reason = open.session.reason.lock().ok().and_then(|r| r.clone());
        let state = Opened::Failed(Problem::Closed(reason));
        if let Some(Opened::Open(open)) = entry.open.insert(profile.to_string(), state) {
            unlist(&open, cx);
        }
        // What the person may open is likely to have changed as well.
        self.refresh(key, cx);
    }

    pub fn close(&mut self, key: u64, profile: &str, cx: &mut Context<Self>) {
        if let Some(entry) = self.server(key)
            && let Some(Opened::Open(open)) = entry.open.remove(profile)
        {
            unlist(&open, cx);
        }
        cx.notify();
    }

    pub fn sign_out(&mut self, key: u64, cx: &mut Context<Self>) {
        let Some(index) = self.signed_in.iter().position(|s| s.key == key) else {
            return;
        };
        let entry = self.signed_in.remove(index);
        for open in entry.open.values() {
            if let Opened::Open(open) = open {
                unlist(open, cx);
            }
        }
        let server = entry.server;
        self.sign_out_task = Some(kit::run_task(
            cx,
            move |_| async move { Ok(server.sign_out().await) },
            // This side has forgotten the token either way, but the server
            // may still list the app.
            |this: &mut Self, result, _| this.problem = joined(result).err(),
        ));
        cx.notify();
    }
}

fn unlist(open: &OpenProfile, cx: &mut App) {
    let ids: Vec<ConnectionId> = open.connections.iter().map(|c| c.id).collect();
    for id in ids {
        open.router.remove(&id);
        ConnectionStore::global().remove(id.0);
    }
    crate::sidebar::refresh_active(cx);
}
