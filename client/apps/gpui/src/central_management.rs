//! Central Management Servers: list the servers registered on one, and save
//! the ones you pick as connections.
//!
//! The pane only reads. Saving goes through the same bundle import as every
//! other tool, so a server that is already a connection is not added twice
//! and no password is ever copied.

use gpui::{
    Entity, EventEmitter, FocusHandle, IntoElement, ParentElement, Render, Styled, Subscription,
    Window, div, prelude::*, px,
};
use gpui_component::Disableable as _;
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState};
use sqlly_core::{
    AuthenticationType, CellValue, ConnectionProfile, DatabaseType, ImportedConnection,
    ProfileExportBundle, ResultColumn, ToolImportPreview,
};
use sqlly_datatable::SqllyDataTable;
use sqlly_services::admin::central_management::{
    self as central, CentralServer, GroupRow, ServerRow,
};

use crate::dialog::{Dialog, DialogFrame};
use crate::localization::{format, text};
use crate::theme::Theme;
use crate::tool_dialog::{ToolDialogContext, ToolQueryOutcome, ToolQuerySet};

/// Servers and groups read from one management server.
const ROW_CAP: usize = 20_000;

/// How the saved connections sign in. A management server stores no sign-in:
/// SSMS always uses Windows, which is not a given on a Mac.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SignIn {
    Windows,
    Entra,
    SqlLogin,
}

impl SignIn {
    const ALL: [Self; 3] = [Self::Windows, Self::Entra, Self::SqlLogin];

    /// The way the management server itself was reached.
    fn of(profile: &ConnectionProfile) -> (Self, String) {
        match &profile.authentication {
            AuthenticationType::Integrated => (Self::Windows, String::new()),
            AuthenticationType::EntraBrowser | AuthenticationType::EntraDeviceCode => {
                (Self::Entra, String::new())
            }
            AuthenticationType::SqlLogin { username, .. } => (Self::SqlLogin, username.clone()),
            _ => (Self::SqlLogin, String::new()),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Windows => "explorer.central_management.sign_in_windows",
            Self::Entra => "explorer.central_management.sign_in_entra",
            Self::SqlLogin => "explorer.central_management.sign_in_sql",
        }
    }
}

pub enum CentralManagementEvent {
    Close,
    /// Add these connections to the store.
    Save(Box<ProfileExportBundle>),
}

impl EventEmitter<CentralManagementEvent> for CentralManagementPane {}

pub struct CentralManagementPane {
    context: ToolDialogContext,
    servers: Vec<CentralServer>,
    /// Indices into `servers` behind the grid's rows.
    shown: Vec<usize>,
    grid: Option<Entity<SqllyDataTable>>,
    grid_observer: Option<Subscription>,
    loading: bool,
    truncated: bool,
    error: Option<String>,
    notice: Option<String>,
    generation: u64,
    sign_in: SignIn,
    username: Entity<InputState>,
    /// Sign-in and login as opened or last saved.
    saved_sign_in: (SignIn, String),
    filter: Entity<InputState>,
    focus_handle: FocusHandle,
    frame: DialogFrame,
    _subscriptions: Vec<Subscription>,
}

impl CentralManagementPane {
    pub fn new(
        context: ToolDialogContext,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) -> Self {
        let (sign_in, name) = SignIn::of(&context.profile);
        let username = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(name.clone())
                .placeholder(crate::localization::input_placeholder(
                    window,
                    cx,
                    "explorer.central_management.login_placeholder",
                ))
        });
        let filter = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "explorer.central_management.filter_placeholder",
            ))
        });
        let subscriptions = vec![
            cx.subscribe(&filter, |this: &mut Self, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.rebuild_grid(cx);
                    cx.notify();
                }
            }),
            cx.subscribe(&username, |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }),
        ];
        let mut this = Self {
            context,
            servers: Vec::new(),
            shown: Vec::new(),
            grid: None,
            grid_observer: None,
            loading: false,
            truncated: false,
            error: None,
            notice: None,
            generation: 0,
            sign_in,
            username,
            saved_sign_in: (sign_in, name),
            filter,
            focus_handle: cx.focus_handle(),
            frame: DialogFrame::new(Theme::scaled(960.0), Theme::scaled(600.0)),
            _subscriptions: subscriptions,
        };
        this.load(cx);
        this
    }

    fn load(&mut self, cx: &mut gpui::Context<Self>) {
        self.loading = true;
        self.error = None;
        self.notice = None;
        self.generation += 1;
        let generation = self.generation;
        crate::tool_dialog::run_query_with_cap(
            &self.context,
            std::format!("{}\n{}", central::GROUPS_SQL, central::SERVERS_SQL),
            ROW_CAP,
            cx,
            move |this, outcome, cx| {
                if this.generation == generation {
                    this.loaded(outcome, cx);
                    cx.notify();
                }
            },
        );
        cx.notify();
    }

    fn loaded(&mut self, outcome: ToolQueryOutcome, cx: &mut gpui::Context<Self>) {
        self.loading = false;
        if let Some(error) = outcome.error {
            let mut message = format(
                "explorer.central_management.load_failed",
                &[("error", &error)],
            );
            if error.to_lowercase().contains("permission") {
                message.push_str("\n\n");
                message.push_str(&text("explorer.central_management.permission"));
            }
            self.error = Some(message);
            self.servers.clear();
            self.rebuild_grid(cx);
            return;
        }
        self.truncated = outcome.sets.iter().any(|set| set.rows.len() >= ROW_CAP);
        let mut sets = outcome.sets.into_iter();
        let (groups, servers) = (
            sets.next().unwrap_or_default(),
            sets.next().unwrap_or_default(),
        );
        let groups: Vec<GroupRow> = groups
            .rows
            .iter()
            .filter_map(|row| {
                Some(GroupRow {
                    id: number(row.first())?,
                    parent: number(row.get(1)),
                    name: word(row.get(2)),
                    system: matches!(row.get(3), Some(CellValue::Bool(true)))
                        || number(row.get(3)) == Some(1),
                })
            })
            .collect();
        let servers = servers
            .rows
            .iter()
            .filter_map(|row| {
                Some(ServerRow {
                    group: number(row.first())?,
                    name: word(row.get(1)),
                    address: word(row.get(2)),
                    description: word(row.get(3)),
                })
            })
            .collect();
        self.servers = central::registered_servers(&groups, servers);
        self.rebuild_grid(cx);
    }

    fn rebuild_grid(&mut self, cx: &mut gpui::Context<Self>) {
        let words: Vec<String> = self
            .filter
            .read(cx)
            .value()
            .split_whitespace()
            .map(str::to_lowercase)
            .collect();
        self.shown = (0..self.servers.len())
            .filter(|ix| {
                let server = &self.servers[*ix];
                let all = std::format!(
                    "{} {} {} {}",
                    group_label(server),
                    server.name,
                    server.address,
                    server.description
                )
                .to_lowercase();
                words.iter().all(|word| all.contains(word))
            })
            .collect();
        let column = |key: &'static str| ResultColumn {
            name: text(key),
            data_type: "nvarchar".into(),
            nullable: true,
        };
        let set = ToolQuerySet {
            columns: vec![
                column("explorer.central_management.column_group"),
                column("explorer.central_management.column_name"),
                column("explorer.central_management.column_server"),
                column("explorer.central_management.column_description"),
            ],
            rows: self
                .shown
                .iter()
                .map(|ix| {
                    let server = &self.servers[*ix];
                    [
                        group_label(server),
                        server.name.clone(),
                        server.address.clone(),
                        server.description.clone(),
                    ]
                    .map(CellValue::String)
                    .to_vec()
                })
                .collect(),
        };
        self.grid = (!self.shown.is_empty())
            .then(|| crate::tool_dialog::build_result_grid(&set, cx))
            .flatten();
        self.grid_observer = self.grid.as_ref().map(|grid| {
            let state = grid.read(cx).state.clone();
            cx.observe(&state, |_, _, cx| cx.notify())
        });
    }

    fn selected(&self, cx: &gpui::App) -> Vec<usize> {
        self.grid.as_ref().map_or_else(Vec::new, |grid| {
            crate::tool_dialog::selected_source_rows(grid, cx)
                .into_iter()
                .filter_map(|row| self.shown.get(row).copied())
                .collect()
        })
    }

    fn can_save(&self, cx: &gpui::App) -> bool {
        self.sign_in != SignIn::SqlLogin || !self.username.read(cx).value().trim().is_empty()
    }

    fn save(&mut self, picked: Vec<usize>, cx: &mut gpui::Context<Self>) {
        if picked.is_empty() || !self.can_save(cx) {
            return;
        }
        let username = self.username.read(cx).value().trim().to_string();
        let connections: Vec<ImportedConnection> = picked
            .iter()
            .filter_map(|ix| self.servers.get(*ix))
            .map(|server| imported(server, &self.context.profile, self.sign_in, &username))
            .collect();
        let store = crate::connection::ConnectionStore::global();
        let existing = store
            .list()
            .iter()
            .map(|p| {
                sqlly_core::dedupe_key(p.database_type, &p.server, p.port, p.database.as_deref())
            })
            .collect();
        let preview = ToolImportPreview {
            connections,
            ..Default::default()
        };
        let (mut bundle, skipped) = sqlly_core::preview_to_bundle(&preview, &existing);
        // A project the user already has keeps its color and safety settings.
        let projects = store.projects();
        sqlly_core::tool_import::keep_existing_projects(
            &mut bundle,
            projects.iter().map(|project| project.name.as_str()),
        );
        let added = bundle.profiles.len();
        self.notice = Some(format(
            "explorer.central_management.saved",
            &[
                ("added", &added.to_string()),
                ("skipped", &skipped.len().to_string()),
            ],
        ));
        if added > 0 {
            cx.emit(CentralManagementEvent::Save(Box::new(bundle)));
        }
        self.saved_sign_in = (self.sign_in, username);
        cx.notify();
    }
}

fn group_label(server: &CentralServer) -> String {
    server.group_path.join(" / ")
}

fn word(cell: Option<&CellValue>) -> String {
    match cell {
        Some(CellValue::String(text)) => text.clone(),
        _ => String::new(),
    }
}

fn number(cell: Option<&CellValue>) -> Option<i64> {
    match cell? {
        CellValue::I64(number) => Some(*number),
        CellValue::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

/// A connection to `server` that encrypts and trusts certificates the way
/// the management server's own connection does.
fn imported(
    server: &CentralServer,
    management: &ConnectionProfile,
    sign_in: SignIn,
    username: &str,
) -> ImportedConnection {
    let (host, port) = central::host_and_port(&server.address);
    ImportedConnection {
        name: server.name.clone(),
        parsed: sqlly_core::ParsedConnectionUrl {
            engine: DatabaseType::SqlServer,
            server: host,
            port,
            username: (sign_in == SignIn::SqlLogin).then(|| username.to_string()),
            encrypt: Some(management.encrypt),
            trust_server_certificate: Some(management.trust_server_certificate),
            integrated_security: sign_in == SignIn::Windows,
            ..Default::default()
        },
        group: (!server.group_path.is_empty()).then(|| group_label(server)),
        environment: Default::default(),
        read_only: false,
        had_password: false,
        has_ssh_handler: false,
        ssh_tunnel: None,
        entra: sign_in == SignIn::Entra,
        group_color: None,
    }
}

impl gpui::Focusable for CentralManagementPane {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for CentralManagementPane {
    fn render(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
        let s = Theme::scaled;
        let note = |body: String| {
            div()
                .text_size(px(Theme::font_size_ratio(0.85)))
                .text_color(Theme::text_dim())
                .whitespace_normal()
                .child(body)
        };
        let body = if let Some(error) = &self.error {
            div()
                .p(px(s(12.0)))
                .text_color(Theme::error())
                .whitespace_normal()
                .child(error.clone())
                .into_any_element()
        } else if self.loading {
            div()
                .p(px(s(12.0)))
                .child(note(text("explorer.central_management.loading")))
                .into_any_element()
        } else if let Some(grid) = &self.grid {
            div().size_full().child(grid.clone()).into_any_element()
        } else {
            div()
                .p(px(s(12.0)))
                .child(note(text(if self.servers.is_empty() {
                    "explorer.central_management.empty"
                } else {
                    "explorer.central_management.empty_filtered"
                })))
                .into_any_element()
        };
        let picked = self.selected(cx);
        let (picked_count, shown_count) = (picked.len(), self.shown.len());
        let can_save = self.can_save(cx) && !self.loading;
        let sign_in = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(s(6.0)))
            .child(text("explorer.central_management.sign_in_heading"))
            .children(SignIn::ALL.map(|choice| {
                Button::new(choice.label())
                    .small()
                    .when(self.sign_in == choice, |b| b.primary())
                    .label(text(choice.label()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.sign_in = choice;
                        cx.notify();
                    }))
            }))
            .children((self.sign_in == SignIn::SqlLogin).then(|| {
                div()
                    .w(px(s(200.0)))
                    .child(Input::new(&self.username).small())
            }));
        let mut status = Vec::new();
        if self.truncated {
            status.push(format(
                "explorer.central_management.truncated",
                &[("count", &ROW_CAP.to_string())],
            ));
        }
        status.extend(self.notice.clone());

        let (saved_choice, saved_login) = &self.saved_sign_in;
        let dirty = self.sign_in != *saved_choice
            || self.username.read(cx).value().trim() != saved_login.trim();
        self.frame.set_dirty(dirty);

        let focus_handle = self.focus_handle.clone();
        Dialog::new("central-management", |this: &mut Self| &mut this.frame)
            .title(format(
                "explorer.central_management.title",
                &[("connection", &self.context.profile.name)],
            ))
            .easy_close(true)
            .key_context("CentralManagement")
            .track_focus(&focus_handle)
            .on_close(|_, _, cx| cx.emit(CentralManagementEvent::Close))
            .bare_body()
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.0))
                    .flex()
                    .flex_col()
                    .gap(px(s(8.0)))
                    .p(px(s(14.0)))
                    .child(
                        div()
                            .w(px(s(320.0)))
                            .child(Input::new(&self.filter).small().cleanable(true)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_h(px(0.0))
                            .border_1()
                            .border_color(Theme::border())
                            .rounded(px(s(6.0)))
                            .child(body),
                    )
                    .child(sign_in)
                    .child(note(text("explorer.central_management.sign_in_note")))
                    .children((!status.is_empty()).then(|| div().child(status.join(" · ")))),
            )
            .leading_button(
                Button::new("cms-refresh")
                    .label(text("explorer.central_management.refresh_button"))
                    .disabled(self.loading)
                    .on_click(cx.listener(|this, _, _, cx| this.load(cx))),
            )
            .button(
                Button::new("cms-save-all")
                    .label(format(
                        "explorer.central_management.save_all_button",
                        &[("count", &shown_count.to_string())],
                    ))
                    .disabled(!can_save || shown_count == 0)
                    .on_click(cx.listener(|this, _, _, cx| {
                        let all = this.shown.clone();
                        this.save(all, cx);
                    })),
            )
            .button(
                Button::new("cms-save-selected")
                    .primary()
                    .label(format(
                        "explorer.central_management.save_selected_button",
                        &[("count", &picked_count.to_string())],
                    ))
                    .disabled(!can_save || picked_count == 0)
                    .on_click(cx.listener(move |this, _, _, cx| this.save(picked.clone(), cx))),
            )
            .build(self, window, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server() -> CentralServer {
        CentralServer {
            group_path: vec!["Client A".into(), "Prod".into()],
            name: "orders".into(),
            address: "a-sql1,1444".into(),
            description: String::new(),
        }
    }

    #[test]
    fn a_registered_server_becomes_a_connection_in_its_group() {
        let context =
            crate::tool_dialog::unreachable_tool_context(sqlly_core::DatabaseType::SqlServer);
        let mut management = context.profile;
        management.encrypt = true;
        management.trust_server_certificate = true;
        let preview = |sign_in| ToolImportPreview {
            connections: vec![imported(&server(), &management, sign_in, "app")],
            ..Default::default()
        };
        let (bundle, _) =
            sqlly_core::preview_to_bundle(&preview(SignIn::SqlLogin), &Default::default());
        let profile = &bundle.profiles[0];
        assert_eq!((profile.server.as_str(), profile.port), ("a-sql1", 1444));
        assert_eq!(profile.project.as_deref(), Some("Client A / Prod"));
        assert!(profile.encrypt && profile.trust_server_certificate);
        assert_eq!(
            profile.authentication,
            sqlly_core::ExportedAuthentication::SqlLogin {
                username: "app".into()
            }
        );
        for (sign_in, expected) in [
            (
                SignIn::Windows,
                sqlly_core::ExportedAuthentication::Integrated,
            ),
            (
                SignIn::Entra,
                sqlly_core::ExportedAuthentication::EntraBrowser,
            ),
        ] {
            let (bundle, _) = sqlly_core::preview_to_bundle(&preview(sign_in), &Default::default());
            assert_eq!(bundle.profiles[0].authentication, expected);
        }
    }

    #[gpui::test]
    fn rows_from_the_server_are_listed_and_filtered(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::init);
        let (pane, cx) = cx.add_window_view(|window, cx| {
            CentralManagementPane::new(
                crate::tool_dialog::unreachable_tool_context(sqlly_core::DatabaseType::SqlServer),
                window,
                cx,
            )
        });
        let text = |value: &str| CellValue::String(value.into());
        let set = |rows| ToolQuerySet {
            columns: Vec::new(),
            rows,
        };
        pane.update_in(cx, |pane, window, cx| {
            pane.generation += 1;
            pane.loaded(
                ToolQueryOutcome {
                    sets: vec![
                        set(vec![
                            vec![
                                CellValue::I64(1),
                                CellValue::Null,
                                text("Root"),
                                CellValue::Bool(true),
                            ],
                            vec![
                                CellValue::I64(6),
                                CellValue::I64(1),
                                text("Prod"),
                                CellValue::Bool(false),
                            ],
                        ]),
                        set(vec![
                            vec![CellValue::I64(6), text("orders"), text("sql1"), text("")],
                            vec![CellValue::I64(1), text("tools"), text("sql2"), text("")],
                        ]),
                    ],
                    ..Default::default()
                },
                cx,
            );
            assert_eq!(pane.shown.len(), 2);
            pane.filter
                .update(cx, |input, cx| input.set_value("prod", window, cx));
            pane.rebuild_grid(cx);
            assert_eq!(pane.shown.len(), 1);
            assert_eq!(pane.servers[pane.shown[0]].name, "orders");
        });
    }
}
