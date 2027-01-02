//! Agent Hub: a key per AI agent, what each may reach, and what each did.

mod form;

use std::process::{Child, Command, Stdio};
use std::time::Duration;

use chrono::{DateTime, Local, Utc};
use gpui::prelude::*;
use gpui::{
    AnyElement, AnyView, App, ClipboardItem, Context, Div, Entity, Render, Window, div, px,
};
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use sqlly_core::{CellValue, ResultColumn};
use sqlly_datatable::SqllyDataTable;
use sqlly_services::agent_hub::activity::{self, LOOK_BACK};
use sqlly_services::agent_hub::clients::Client;
use sqlly_services::agent_hub::store::{HubFile, withdraw_changes};
use sqlly_services::agent_hub::{AgentKey, HubStore, KEY_ENV, KeyStatus, endpoint};
use sqlly_services::mcp::audit::{AuditOutcome, AuditRecord, read_recent};
use sqlly_services::tool_read::{ReadError, ToolTable};
use uuid::Uuid;

use self::form::Form;
use super::{WorkbenchContext, kit};
use crate::localization::{format as message, text};
use crate::theme::Theme;

const REFRESH: Duration = Duration::from_secs(5);

pub fn build(ctx: WorkbenchContext, _: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| HubView::new(ctx, cx)).into()
}

/// The endpoint this app started. It ends with the app, because it stops when
/// its stdin closes, and outlives the tab.
fn child() -> &'static parking_lot::Mutex<Option<Child>> {
    static CHILD: parking_lot::Mutex<Option<Child>> = parking_lot::Mutex::new(None);
    &CHILD
}

fn start_endpoint() -> Result<(), String> {
    let program = std::env::current_exe().map_err(|error| error.to_string())?;
    let started = Command::new(program)
        .args(["mcp", "--agent-hub-port"])
        .arg(endpoint::DEFAULT_PORT.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| error.to_string())?;
    if let Some(before) = child().lock().replace(started) {
        end(before);
    }
    Ok(())
}

fn end(mut child: Child) {
    drop(child.stdin.take());
    // Waited for elsewhere, so that the window does not stand still.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Ask {
    Renew,
    Revoke,
    Delete,
}

struct HubView {
    ctx: WorkbenchContext,
    store: HubStore,
    hub: Result<HubFile, String>,
    endpoint: Option<String>,
    records: kit::Load<Vec<AuditRecord>>,
    reading: Option<kit::CancelOnDrop>,
    /// The key whose activity is open.
    selected: Option<Uuid>,
    grid: Option<Entity<SqllyDataTable>>,
    form: Option<Form>,
    /// A new key, until the user puts it away. Never stored.
    secret: Option<(String, String)>,
    asking: Option<(Uuid, Ask)>,
    notice: Option<String>,
    client: Client,
}

impl HubView {
    fn new(ctx: WorkbenchContext, cx: &mut Context<Self>) -> Self {
        let store = HubStore::default();
        let mut this = Self {
            ctx,
            hub: store.load(),
            store,
            endpoint: None,
            records: kit::Load::Loading,
            reading: None,
            selected: None,
            grid: None,
            form: None,
            secret: None,
            asking: None,
            notice: None,
            client: Client::ClaudeCode,
        };
        this.refresh(cx);
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(REFRESH).await;
                if this.update(cx, |this, cx| this.refresh(cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        this
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.hub = self.store.load();
        self.endpoint = endpoint::running(self.store.dir(), Utc::now()).map(|status| status.url);
        cx.notify();
        if self.reading.is_some() {
            return;
        }
        self.reading = Some(kit::run_task(
            cx,
            |_| async {
                tokio::task::spawn_blocking(|| read_recent(LOOK_BACK))
                    .await
                    .map_err(|error| ReadError::Failed(error.to_string()))?
                    .map_err(ReadError::Failed)
            },
            |this: &mut Self, result, cx| {
                this.reading = None;
                match result {
                    Ok(mut records) => {
                        records.sort_by_key(|record| std::cmp::Reverse(record.ts));
                        let changed = this.records.ready() != Some(&records);
                        this.records = kit::Load::Ready(records);
                        if changed {
                            this.fill_grid(cx);
                        }
                    }
                    Err(error) => this.records = kit::Load::Error(error),
                }
            },
        ));
    }

    fn fill_grid(&mut self, cx: &mut Context<Self>) {
        self.grid = match (self.selected, self.records.ready()) {
            (Some(key), Some(records)) => {
                let table = activity_table(&activity::of_key(records, key));
                if table.rows.is_empty() {
                    None
                } else {
                    kit::grid(&table, cx)
                }
            }
            _ => None,
        };
    }

    fn report<T>(&mut self, result: Result<T, String>, cx: &mut Context<Self>) -> Option<T> {
        self.asking = None;
        let value = match result {
            Ok(value) => {
                self.notice = None;
                Some(value)
            }
            Err(error) => {
                self.notice = Some(error);
                None
            }
        };
        self.refresh(cx);
        value
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let Some(form) = &self.form else { return };
        let now = Utc::now();
        let name = form.name.read(cx).value().to_string();
        let result = form
            .scope(cx)
            .and_then(|scope| form.ends(now, cx).map(|end| (scope, end)))
            .and_then(|(scope, end)| match &form.key {
                Some(key) => self
                    .store
                    .edit(key.id, &name, scope, end)
                    .map(|key| (key, None)),
                None => self
                    .store
                    .create(&name, scope, end, now)
                    .map(|(key, secret)| (key, Some(secret))),
            });
        if let Some((key, secret)) = self.report(result, cx) {
            self.form = None;
            if let Some(secret) = secret {
                self.secret = Some((key.name, secret));
            }
        }
    }

    fn act(&mut self, id: Uuid, ask: Ask, cx: &mut Context<Self>) {
        let now = Utc::now();
        match ask {
            Ask::Renew => {
                let result = self.store.renew(id);
                if let Some((key, secret)) = self.report(result, cx) {
                    self.secret = Some((key.name, secret));
                }
            }
            Ask::Revoke => {
                let result = self.store.revoke(id, now);
                if self.report(result, cx).is_some() {
                    let count = withdraw_changes(id);
                    if count > 0 {
                        self.notice = Some(message(
                            "workbench.agent_hub.withdrawn",
                            &[("count", count)],
                        ));
                    }
                }
            }
            Ask::Delete => {
                let result = self.store.delete(id, now);
                if self.report(result, cx).is_some() && self.selected == Some(id) {
                    self.selected = None;
                    self.grid = None;
                }
            }
        }
    }

    fn switch_endpoint(&mut self, cx: &mut Context<Self>) {
        let own = child().lock().take();
        match own {
            Some(own) => {
                end(own);
                self.endpoint = None;
                self.notice = None;
            }
            None => {
                self.notice = start_endpoint().err().map(|error| {
                    message("workbench.agent_hub.endpoint_failed", &[("error", error)])
                });
            }
        }
        cx.notify();
    }

    fn endpoint_section(&self, cx: &mut Context<Self>) -> AnyElement {
        if !crate::distribution::can_launch_user_programs() {
            return dim(text("workbench.agent_hub.endpoint_app_store")).into_any_element();
        }
        // One that ended by itself, for instance because the port is taken.
        let mut own = child().lock();
        let ended = own
            .as_mut()
            .is_some_and(|child| !matches!(child.try_wait(), Ok(None)));
        if ended {
            *own = None;
        }
        let ours = own.is_some();
        drop(own);
        let state = match &self.endpoint {
            Some(url) => message("workbench.agent_hub.endpoint_running", &[("url", url)]),
            None if ours => text("workbench.agent_hub.endpoint_starting"),
            None => text("workbench.agent_hub.endpoint_stopped"),
        };
        row()
            .child(div().child(state))
            // Another program's endpoint is not ours to stop.
            .when(ours || self.endpoint.is_none(), |d| {
                d.child(
                    Button::new("agent-hub-endpoint")
                        .small()
                        .label(if ours {
                            text("workbench.agent_hub.stop")
                        } else {
                            text("workbench.agent_hub.start")
                        })
                        .on_click(cx.listener(|this, _, _, cx| this.switch_endpoint(cx))),
                )
            })
            .into_any_element()
    }

    fn require_section(&self, require: bool, cx: &mut Context<Self>) -> Div {
        column()
            .child(
                Checkbox::new("agent-hub-require")
                    .checked(require)
                    .label(text("workbench.agent_hub.require_key"))
                    .tab_stop(true)
                    .on_click(cx.listener(|this, on: &bool, _, cx| {
                        let result = this.store.set_require_key(*on);
                        this.report(result, cx);
                    })),
            )
            .child(dim(text("workbench.agent_hub.require_key_note")))
            .child(dim(text("workbench.agent_hub.require_key_local_api")))
    }

    fn secret_section(&self, name: &str, secret: &str, cx: &mut Context<Self>) -> Div {
        let copy = secret.to_string();
        panel()
            .child(heading(message(
                "workbench.agent_hub.secret_title",
                &[("name", name)],
            )))
            .child(code(secret.to_string()))
            .child(dim(message(
                "workbench.agent_hub.secret_note",
                &[("variable", KEY_ENV)],
            )))
            .child(
                row()
                    .child(
                        Button::new("agent-hub-copy-key")
                            .small()
                            .primary()
                            .label(text("workbench.agent_hub.copy_key"))
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()));
                            }),
                    )
                    .child(
                        Button::new("agent-hub-secret-done")
                            .small()
                            .label(text("workbench.agent_hub.done"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.secret = None;
                                cx.notify();
                            })),
                    ),
            )
    }

    fn key_row(&self, index: usize, key: &AgentKey, cx: &mut Context<Self>) -> Div {
        let id = key.id;
        let status = key.status(Utc::now());
        let (state, tint) = match status {
            KeyStatus::Active => ("workbench.agent_hub.status_active", Theme::success()),
            KeyStatus::Expired => ("workbench.agent_hub.status_expired", Theme::warning()),
            KeyStatus::Revoked => ("workbench.agent_hub.status_revoked", Theme::text_dim()),
        };
        let end = match key.expires_at {
            Some(at) => message(
                "workbench.agent_hub.ends",
                &[("date", local(at, "%Y-%m-%d"))],
            ),
            None => text("workbench.agent_hub.never_ends"),
        };
        let used = self.records.ready().map(|records| {
            let used = activity::summarize(records, id);
            match used.last_used {
                Some(at) => message(
                    "workbench.agent_hub.used",
                    &[
                        ("calls", used.calls.to_string()),
                        ("refused", used.refused.to_string()),
                        ("date", local(at, "%Y-%m-%d %H:%M")),
                    ],
                ),
                None => text("workbench.agent_hub.never_used"),
            }
        });
        let button =
            |name: &'static str, label: &str| Button::new((name, index)).small().label(text(label));
        let mut actions = row();
        if let Some((_, ask)) = self.asking.filter(|(asked, _)| *asked == id) {
            let (question, label) = match ask {
                Ask::Renew => ("workbench.agent_hub.ask_renew", "workbench.agent_hub.renew"),
                Ask::Revoke => (
                    "workbench.agent_hub.ask_revoke",
                    "workbench.agent_hub.revoke",
                ),
                Ask::Delete => (
                    "workbench.agent_hub.ask_delete",
                    "workbench.agent_hub.delete",
                ),
            };
            actions = actions
                .child(div().child(text(question)))
                .child(
                    button("agent-hub-yes", label)
                        .danger()
                        .on_click(cx.listener(move |this, _, _, cx| this.act(id, ask, cx))),
                )
                .child(
                    button("agent-hub-no", "workbench.agent_hub.cancel").on_click(cx.listener(
                        |this, _, _, cx| {
                            this.asking = None;
                            cx.notify();
                        },
                    )),
                );
        } else {
            let ask = |name, label, what| {
                button(name, label).on_click(cx.listener(move |this, _, _, cx| {
                    this.asking = Some((id, what));
                    cx.notify();
                }))
            };
            if status != KeyStatus::Revoked {
                actions = actions
                    .child(ask(
                        "agent-hub-renew",
                        "workbench.agent_hub.renew",
                        Ask::Renew,
                    ))
                    .child(ask(
                        "agent-hub-revoke",
                        "workbench.agent_hub.revoke",
                        Ask::Revoke,
                    ));
            }
            if status != KeyStatus::Active {
                actions = actions.child(ask(
                    "agent-hub-delete",
                    "workbench.agent_hub.delete",
                    Ask::Delete,
                ));
            }
            if status != KeyStatus::Revoked {
                let key = key.clone();
                actions = actions.child(
                    button("agent-hub-edit", "workbench.agent_hub.edit").on_click(cx.listener(
                        move |this, _, window, cx| {
                            this.form = Some(Form::new(Some(key.clone()), window, cx));
                            cx.notify();
                        },
                    )),
                );
            }
            actions = actions.child(
                button("agent-hub-activity", "workbench.agent_hub.activity").on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.selected = (this.selected != Some(id)).then_some(id);
                        this.fill_grid(cx);
                        cx.notify();
                    },
                )),
            );
        }
        panel()
            .child(
                row()
                    .child(heading(key.label()))
                    .child(div().text_color(tint).child(text(state)))
                    .child(dim(end))
                    .children(used.map(dim)),
            )
            .child(actions)
            .when(self.selected == Some(id), |d| {
                d.child(self.activity_section())
            })
    }

    fn activity_section(&self) -> AnyElement {
        match (&self.records, &self.grid) {
            (kit::Load::Error(error), _) => kit::error_block(error),
            (kit::Load::Ready(_), Some(grid)) => div()
                .h(px(Theme::scaled(280.0)))
                .child(grid.clone())
                .into_any_element(),
            (kit::Load::Ready(_), None) => {
                dim(text("workbench.agent_hub.no_activity")).into_any_element()
            }
            _ => kit::loading(),
        }
    }

    fn setup_section(&self, cx: &mut Context<Self>) -> Div {
        let mut clients = row();
        for (index, client) in Client::ALL.into_iter().enumerate() {
            let label = if client == Client::Other {
                text("workbench.agent_hub.other_client")
            } else {
                client.name().to_string()
            };
            let button = Button::new(("agent-hub-client", index))
                .small()
                .label(label);
            clients = clients.child(
                if client == self.client {
                    button.primary()
                } else {
                    button
                }
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.client = client;
                    cx.notify();
                })),
            );
        }
        let url = self
            .endpoint
            .clone()
            .unwrap_or_else(|| endpoint::url(endpoint::DEFAULT_PORT));
        let setup = self.client.setup(&url);
        let copy = setup.clone();
        let place = match self.client.file() {
            Some(file) => message(
                "workbench.agent_hub.setup_file",
                &[("file", file), ("variable", KEY_ENV)],
            ),
            None => message("workbench.agent_hub.setup_run", &[("variable", KEY_ENV)]),
        };
        panel()
            .child(heading(text("workbench.agent_hub.setup")))
            .child(clients)
            .child(dim(place))
            .when(self.client == Client::ChatGpt, |d| {
                d.child(dim(text("workbench.agent_hub.setup_chatgpt")))
            })
            .child(code(setup))
            .child(
                row().child(
                    Button::new("agent-hub-copy-setup")
                        .small()
                        .label(text("workbench.agent_hub.copy"))
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()));
                        }),
                ),
            )
    }
}

impl Render for HubView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut page = kit::page(
            "agent-hub",
            text("workbench.agent_hub.tab_title"),
            text("workbench.agent_hub.summary"),
        );
        if let Some(notice) = &self.notice {
            page = page.child(div().text_color(Theme::warning()).child(notice.clone()));
        }
        let hub = match &self.hub {
            Ok(hub) => hub,
            Err(error) => {
                return page
                    .child(text("workbench.agent_hub.unreadable"))
                    .child(kit::error_block(&ReadError::Failed(error.clone())));
            }
        };
        page = page
            .child(self.endpoint_section(cx))
            .child(self.require_section(hub.require_key, cx));
        if let Some((name, secret)) = &self.secret {
            page = page.child(self.secret_section(name, secret, cx));
        }
        if let kit::Load::Error(error) = &self.records {
            page = page.child(kit::error_block(error));
        }
        page = match &self.form {
            Some(form) => page.child(self.form_section(form, cx)),
            None => page.child(
                row().child(
                    Button::new("agent-hub-new")
                        .small()
                        .primary()
                        .label(text("workbench.agent_hub.new_key"))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.form = Some(Form::new(None, window, cx));
                            cx.notify();
                        })),
                ),
            ),
        };
        if hub.keys.is_empty() {
            page = page.child(dim(text("workbench.agent_hub.no_keys")));
        }
        for (index, key) in hub.keys.iter().enumerate() {
            page = page.child(self.key_row(index, key, cx));
        }
        page.child(self.setup_section(cx))
    }
}

fn local(at: DateTime<Utc>, format: &str) -> String {
    at.with_timezone(&Local).format(format).to_string()
}

fn activity_table(records: &[&AuditRecord]) -> ToolTable {
    let column = |key: &str| ResultColumn {
        name: text(key),
        data_type: String::new(),
        nullable: true,
    };
    let string = |value: &str| CellValue::String(value.to_string());
    ToolTable {
        columns: vec![
            column("workbench.agent_hub.col_time"),
            column("workbench.agent_hub.col_tool"),
            column("workbench.agent_hub.col_connection"),
            column("workbench.agent_hub.col_result"),
            column("workbench.agent_hub.col_rows"),
            column("workbench.agent_hub.col_detail"),
        ],
        rows: records
            .iter()
            .map(|record| {
                let (state, why) = match &record.outcome {
                    AuditOutcome::Ok => ("workbench.agent_hub.result_ok", None),
                    AuditOutcome::Refused(why) => ("workbench.agent_hub.status_refused", Some(why)),
                    AuditOutcome::Error(why) => ("workbench.agent_hub.result_failed", Some(why)),
                };
                vec![
                    CellValue::String(local(record.ts, "%Y-%m-%d %H:%M:%S")),
                    string(&record.tool),
                    record
                        .connection_name
                        .as_deref()
                        .map_or(CellValue::Null, string),
                    CellValue::String(text(state)),
                    record
                        .rows
                        .map_or(CellValue::Null, |rows| CellValue::I64(rows as i64)),
                    why.or(record.sql_redacted.as_ref())
                        .map_or(CellValue::Null, |detail| string(detail)),
                ]
            })
            .collect(),
        truncated: false,
    }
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
    div().flex().flex_col().gap(px(Theme::scaled(4.0)))
}

fn panel() -> Div {
    column()
        .gap(px(Theme::scaled(8.0)))
        .p(px(Theme::scaled(10.0)))
        .rounded(px(Theme::scaled(6.0)))
        .border_1()
        .border_color(Theme::border())
}

fn heading(title: String) -> Div {
    div().font_weight(gpui::FontWeight::SEMIBOLD).child(title)
}

fn dim(note: String) -> Div {
    div()
        .text_size(px(Theme::font_size_ratio(0.85)))
        .text_color(Theme::text_dim())
        .whitespace_normal()
        .child(note)
}

fn code(source: String) -> Div {
    div()
        .p(px(Theme::scaled(8.0)))
        .rounded(px(Theme::scaled(4.0)))
        .border_1()
        .border_color(Theme::border())
        .font_family(Theme::editor_font_family())
        .children(source.lines().map(|line| div().child(line.to_string())))
}
