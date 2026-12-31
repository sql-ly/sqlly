//! Which cluster a Kusto connection reaches and who it is signed in as. The
//! account is the cluster's own answer, not what the profile says.

use std::sync::Arc;

use gpui::{
    AnyElement, Context, EventEmitter, FocusHandle, Focusable, IntoElement, Render, Window, div,
    prelude::*, px,
};
use gpui_component::button::Button;
use sqlly_core::kusto_endpoint::{ClusterIdentity, FREE_CLUSTER_LIMITS, KustoClusterKind};
use sqlly_core::{AuthenticationType, CellValue, ConnectionProfile, KustoEndpoint, WarehouseAuth};
use sqlly_services::QueryExecutor;
use tokio_util::sync::CancellationToken;

use crate::connection_editor_kusto::{cloud_label, kind_label};
use crate::dialog::{Dialog, DialogFrame};
use crate::extent_xray::model::{FetchError, RawTable};
use crate::extent_xray::run;
use crate::localization::{count, format, text};
use crate::theme::Theme;

const WHO_AM_I: &str = "print details=current_principal_details()";
const DATABASES: &str = ".show databases";
const TABLES: &str = ".show tables | count";
/// Followers listed by name before the rest are only counted.
const FOLLOWERS_SHOWN: usize = 10;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum KustoDetailsEvent {
    Close,
    CopyLink,
    OpenInDataExplorer,
}

enum Answer<T> {
    Waiting,
    Ready(T),
    Failed(FetchError),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Databases {
    total: usize,
    followers: Vec<String>,
}

impl Databases {
    /// `None` when the answer has no database names in it.
    fn read(table: &RawTable) -> Option<Self> {
        let at = |name: &str| {
            table
                .columns
                .iter()
                .position(|column| column.name.eq_ignore_ascii_case(name))
        };
        let name_at = at("DatabaseName")?;
        let mode_at = at("DatabaseAccessMode");
        let word = |row: &[CellValue], at: Option<usize>| match at.and_then(|at| row.get(at)) {
            Some(CellValue::String(word)) => word.clone(),
            _ => String::new(),
        };
        Some(Self {
            total: table.rows.len(),
            followers: table
                .rows
                .iter()
                .filter(|row| word(row, mode_at).eq_ignore_ascii_case("ReadOnlyFollowing"))
                .map(|row| word(row, Some(name_at)))
                .collect(),
        })
    }
}

fn first_text(table: &RawTable) -> Option<&str> {
    match table.rows.first()?.first()? {
        CellValue::String(text) => Some(text),
        _ => None,
    }
}

fn first_count(table: &RawTable) -> Option<i64> {
    match table.rows.first()?.first()? {
        CellValue::I64(count) => Some(*count),
        CellValue::String(count) => count.trim().parse().ok(),
        _ => None,
    }
}

/// How the connection signs in, with the tenant or application it names.
/// Never a secret.
fn sign_in_label(profile: &ConnectionProfile) -> String {
    if let Some(variable) = sqlly_engines::kusto::token_env_fallback(profile) {
        return format(
            "connections.kusto.details_sign_in_environment",
            &[("variable", &variable)],
        );
    }
    let app = |key: &str, client_id: &str, tenant: &str| {
        format(key, &[("client_id", client_id), ("tenant", tenant)])
    };
    match &profile.authentication {
        AuthenticationType::EntraBrowser => text("connections.kusto.details_sign_in_browser"),
        AuthenticationType::EntraDeviceCode => text("connections.kusto.details_sign_in_device"),
        AuthenticationType::AuthToken { .. } => text("connections.kusto.details_sign_in_token"),
        AuthenticationType::Warehouse(auth) => match auth {
            WarehouseAuth::AzureCli { tenant } if tenant.trim().is_empty() => {
                text("connections.kusto.details_sign_in_cli")
            }
            WarehouseAuth::AzureCli { tenant } => format(
                "connections.kusto.details_sign_in_cli_tenant",
                &[("tenant", tenant)],
            ),
            WarehouseAuth::AzureManagedIdentity { client_id } if client_id.trim().is_empty() => {
                text("connections.kusto.details_sign_in_managed_system")
            }
            WarehouseAuth::AzureManagedIdentity { client_id } => format(
                "connections.kusto.details_sign_in_managed_user",
                &[("client_id", client_id)],
            ),
            WarehouseAuth::AzureServicePrincipal {
                tenant, client_id, ..
            } => app(
                "connections.kusto.details_sign_in_secret",
                client_id,
                tenant,
            ),
            WarehouseAuth::AzureServicePrincipalCertificate {
                tenant, client_id, ..
            } => app(
                "connections.kusto.details_sign_in_certificate",
                client_id,
                tenant,
            ),
            _ => text("connections.kusto.details_not_reported"),
        },
        _ => text("connections.kusto.details_not_reported"),
    }
}

pub(crate) struct KustoConnectionDetails {
    profile: ConnectionProfile,
    identity: Answer<Option<ClusterIdentity>>,
    databases: Answer<Option<Databases>>,
    tables: Answer<Option<i64>>,
    cancel: CancellationToken,
    focus_handle: FocusHandle,
    focus_requested: bool,
    frame: DialogFrame,
}

impl EventEmitter<KustoDetailsEvent> for KustoConnectionDetails {}

impl Focusable for KustoConnectionDetails {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Drop for KustoConnectionDetails {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl KustoConnectionDetails {
    pub(crate) fn new(
        executor: Arc<dyn QueryExecutor>,
        profile: ConnectionProfile,
        cx: &mut Context<Self>,
    ) -> Self {
        let this = Self {
            profile,
            identity: Answer::Waiting,
            databases: Answer::Waiting,
            tables: Answer::Waiting,
            cancel: CancellationToken::new(),
            focus_handle: cx.focus_handle(),
            focus_requested: false,
            frame: DialogFrame::new_auto(Theme::scaled(560.0)),
        };
        this.ask(&executor, WHO_AM_I, cx, |this, answer| {
            this.identity = answer.map_or_else(Answer::Failed, |table| {
                Answer::Ready(first_text(&table).and_then(ClusterIdentity::from_json))
            });
        });
        this.ask(&executor, DATABASES, cx, |this, answer| {
            this.databases = answer.map_or_else(Answer::Failed, |table| {
                Answer::Ready(Databases::read(&table))
            });
        });
        this.ask(&executor, TABLES, cx, |this, answer| {
            this.tables =
                answer.map_or_else(Answer::Failed, |table| Answer::Ready(first_count(&table)));
        });
        this
    }

    fn ask(
        &self,
        executor: &Arc<dyn QueryExecutor>,
        command: &'static str,
        cx: &mut Context<Self>,
        done: impl FnOnce(&mut Self, Result<RawTable, FetchError>) + 'static,
    ) {
        let task = crate::tokio_handle().spawn(run::fetch(
            executor.clone(),
            self.profile.clone(),
            command.to_string(),
            self.cancel.clone(),
        ));
        cx.spawn(async move |this, cx| {
            let answer = task
                .await
                .unwrap_or_else(|error| Err(FetchError::Failed(error.to_string())))
                .map(|fetched| fetched.table);
            let _ = this.update(cx, |this, cx| {
                done(this, answer);
                cx.notify();
            });
        })
        .detach();
    }

    fn account_lines(&self) -> Vec<String> {
        match &self.identity {
            Answer::Waiting => vec![text("connections.kusto.details_loading")],
            Answer::Ready(None) => vec![text("connections.kusto.details_not_reported")],
            Answer::Failed(error) => vec![failure(error)],
            Answer::Ready(Some(identity)) => {
                let mut lines = vec![
                    identity
                        .account
                        .clone()
                        .unwrap_or_else(|| text("connections.kusto.details_not_reported")),
                ];
                if let Some(kind) = &identity.kind {
                    lines.push(format(
                        "connections.kusto.details_account_kind",
                        &[("kind", kind)],
                    ));
                }
                if let Some(tenant) = &identity.tenant {
                    lines.push(format(
                        "connections.kusto.details_account_tenant",
                        &[("tenant", tenant)],
                    ));
                }
                if let Some(object_id) = &identity.object_id {
                    lines.push(format(
                        "connections.kusto.details_account_object",
                        &[("object_id", object_id)],
                    ));
                }
                lines
            }
        }
    }

    fn database_lines(&self) -> Vec<String> {
        match &self.databases {
            Answer::Waiting => vec![text("connections.kusto.details_loading")],
            Answer::Ready(None) => vec![text("connections.kusto.details_not_reported")],
            Answer::Failed(error) => vec![failure(error)],
            Answer::Ready(Some(databases)) => {
                let mut lines = vec![format(
                    "connections.kusto.details_database_count",
                    &[("count", &count(databases.total))],
                )];
                if !databases.followers.is_empty() {
                    let names = databases
                        .followers
                        .iter()
                        .take(FOLLOWERS_SHOWN)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ");
                    lines.push(format(
                        "connections.kusto.details_followers",
                        &[
                            ("count", &count(databases.followers.len())),
                            ("names", &names),
                        ],
                    ));
                }
                lines
            }
        }
    }

    /// The published limits next to what this connection holds. The address
    /// of a free cluster looks like any other, so the text says "if".
    fn free_cluster_lines(&self) -> Vec<String> {
        let unknown = || text("connections.kusto.details_not_reported");
        let databases = match &self.databases {
            Answer::Ready(Some(databases)) => count(databases.total),
            _ => unknown(),
        };
        let tables = match &self.tables {
            Answer::Ready(Some(tables)) => count(*tables),
            _ => unknown(),
        };
        let limits = FREE_CLUSTER_LIMITS;
        vec![
            text("connections.kusto.details_free_intro"),
            format(
                "connections.kusto.details_free_databases",
                &[("limit", &count(limits.databases)), ("used", &databases)],
            ),
            format(
                "connections.kusto.details_free_tables",
                &[
                    ("limit", &count(limits.tables_per_database)),
                    ("used", &tables),
                ],
            ),
            format(
                "connections.kusto.details_free_other",
                &[
                    ("storage", &count(limits.storage_gb)),
                    ("columns", &count(limits.columns_per_table)),
                    ("views", &count(limits.materialized_views_per_database)),
                ],
            ),
        ]
    }
}

fn failure(error: &FetchError) -> String {
    let message = match error {
        FetchError::Denied(message)
        | FetchError::Unsupported(message)
        | FetchError::Failed(message) => message.trim(),
    };
    if message.is_empty() {
        text("connections.kusto.details_not_reported")
    } else {
        format(
            "connections.kusto.details_failed",
            &[("error", &message.replace('\n', " "))],
        )
    }
}

fn section(title: String, lines: Vec<String>) -> AnyElement {
    let s = Theme::scaled;
    div()
        .flex()
        .flex_col()
        .gap(px(s(2.0)))
        .child(
            div()
                .text_size(px(Theme::font_size_ratio(0.85)))
                .text_color(Theme::text_dim())
                .child(title),
        )
        .children(lines.into_iter().map(|line| {
            div()
                .text_size(px(Theme::font_size()))
                .text_color(Theme::text())
                .whitespace_normal()
                .child(line)
        }))
        .into_any_element()
}

impl Render for KustoConnectionDetails {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.focus_requested {
            self.focus_requested = true;
            window.focus(&self.focus_handle, cx);
        }
        let endpoint = KustoEndpoint::parse(&self.profile.server).ok();
        let cloud = endpoint.as_ref().and_then(|endpoint| endpoint.cloud());
        let kind = endpoint.as_ref().map(|endpoint| endpoint.kind());
        let mut cluster = vec![self.profile.server.clone()];
        if let Some(kind) = kind {
            cluster.push(kind_label(kind));
        }
        let mut sections = Vec::new();
        if let Some(cloud) = cloud {
            // The name also stands inside sentences, so it starts small.
            let label = cloud_label(cloud);
            let mut letters = label.chars();
            if let Some(first) = letters.next() {
                cluster.push(first.to_uppercase().chain(letters).collect());
            }
        }
        sections.push(section(
            text("connections.kusto.details_cluster_label"),
            cluster,
        ));
        let sign_in = match cloud {
            Some(cloud) => vec![
                sign_in_label(&self.profile),
                format(
                    "connections.kusto.details_authority",
                    &[(
                        "authority",
                        cloud.login_authority().trim_start_matches("https://"),
                    )],
                ),
            ],
            None => vec![text("connections.kusto.emulator_note")],
        };
        sections.push(section(
            text("connections.kusto.details_sign_in_label"),
            sign_in,
        ));
        sections.push(section(
            text("connections.kusto.details_account_label"),
            self.account_lines(),
        ));
        sections.push(section(
            text("connections.kusto.details_databases_label"),
            self.database_lines(),
        ));
        if kind == Some(KustoClusterKind::Cluster) {
            sections.push(section(
                text("connections.kusto.details_free_label"),
                self.free_cluster_lines(),
            ));
        }
        let monitor = endpoint.as_ref().is_some_and(|e| e.monitor.is_some());
        if !monitor && kind.is_some_and(|kind| kind != KustoClusterKind::Emulator) {
            sections.push(section(
                text("connections.kusto.details_cross_cluster_label"),
                vec![text("connections.kusto.details_cross_cluster_body")],
            ));
        }
        let focus_handle = self.focus_handle.clone();
        let mut dialog = Dialog::new("kusto-connection-details", |this: &mut Self| {
            &mut this.frame
        })
        .title(format(
            "connections.kusto.details_title",
            &[("connection_name", &self.profile.name)],
        ))
        .track_focus(&focus_handle)
        .easy_close(true)
        .on_close(|_, _window, cx| cx.emit(KustoDetailsEvent::Close))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(Theme::scaled(12.0)))
                .children(sections),
        );
        // The emulator and Azure Monitor have no web page to link to.
        if cloud.is_some() && !monitor {
            dialog = dialog
                .leading_button(
                    Button::new("kusto-details-copy-link")
                        .label(text("connections.kusto.details_copy_link_button"))
                        .on_click(
                            cx.listener(|_, _, _window, cx| cx.emit(KustoDetailsEvent::CopyLink)),
                        ),
                )
                .button(
                    Button::new("kusto-details-open-web")
                        .label(text("connections.kusto.details_open_web_button"))
                        .on_click(cx.listener(|_, _, _window, cx| {
                            cx.emit(KustoDetailsEvent::OpenInDataExplorer)
                        })),
                );
        }
        dialog.build(self, window, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::{ResultColumn, SecretRef};

    fn table(names: &[&str], rows: &[&[&str]]) -> RawTable {
        RawTable {
            columns: names
                .iter()
                .map(|name| ResultColumn {
                    name: (*name).into(),
                    data_type: "string".into(),
                    nullable: true,
                })
                .collect(),
            rows: rows
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|cell| CellValue::String((*cell).into()))
                        .collect()
                })
                .collect(),
        }
    }

    #[test]
    fn followers_are_found_by_column_name_in_any_order() {
        let read = Databases::read(&table(
            &["DatabaseAccessMode", "DatabaseName"],
            &[&["ReadWrite", "Own"], &["ReadOnlyFollowing", "Shared"]],
        ));
        assert_eq!(
            read,
            Some(Databases {
                total: 2,
                followers: vec!["Shared".into()],
            })
        );
        assert_eq!(Databases::read(&table(&["Other"], &[&["x"]])), None);
    }

    #[test]
    fn an_empty_answer_is_not_a_count_of_zero() {
        assert_eq!(first_count(&table(&["Count"], &[])), None);
        assert_eq!(first_count(&table(&["Count"], &[&["12"]])), Some(12));
    }

    #[test]
    fn the_sign_in_line_names_the_application_and_never_the_secret() {
        let mut profile = ConnectionProfile::sql_login(
            "adx",
            "https://details-test.kusto.windows.net",
            "",
            SecretRef::empty_in_memory(),
        );
        profile.database_type = sqlly_core::DatabaseType::Kusto;
        profile.authentication =
            AuthenticationType::Warehouse(WarehouseAuth::AzureServicePrincipal {
                tenant: "contoso.example".into(),
                client_id: "app-id".into(),
                secret_ref: SecretRef {
                    provider: sqlly_core::SecretProvider::InMemory,
                    key: "s3cret".into(),
                },
            });
        assert!(!sign_in_label(&profile).contains("s3cret"));
    }

    struct NoAnswer;

    #[async_trait::async_trait]
    impl QueryExecutor for NoAnswer {
        async fn execute(
            &self,
            _: &ConnectionProfile,
            _: &str,
            _: usize,
        ) -> sqlly_core::StudioResult<sqlly_services::QueryHandle> {
            Err(sqlly_core::StudioError::Connection("no cluster".into()))
        }

        async fn cancel(&self, _: &str) -> sqlly_core::StudioResult<()> {
            Ok(())
        }
    }

    #[gpui::test]
    fn escape_closes_the_details(cx: &mut gpui::TestAppContext) {
        crate::ensure_test_tokio_runtime();
        // The window asks its questions on tokio, and an answer may come after
        // the test is over. Without this it aborts the whole test program.
        cx.dispatcher.allow_parking();
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        let closed = std::rc::Rc::new(std::cell::Cell::new(0));
        let seen = closed.clone();
        let (_root, cx) = cx.add_window_view(|window, cx| {
            let mut profile =
                ConnectionProfile::sql_login("adx", "x", "", SecretRef::empty_in_memory());
            profile.database_type = sqlly_core::DatabaseType::Kusto;
            let view = cx.new(|cx| KustoConnectionDetails::new(Arc::new(NoAnswer), profile, cx));
            cx.subscribe(&view, move |_, _, event: &KustoDetailsEvent, _| {
                if matches!(event, KustoDetailsEvent::Close) {
                    seen.set(seen.get() + 1);
                }
            })
            .detach();
            gpui_component::Root::new(view, window, cx)
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert_eq!(closed.get(), 1);
    }
}
