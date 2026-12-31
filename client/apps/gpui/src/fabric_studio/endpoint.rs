//! Opening an item's data in SQLLY: a SQL tab connected to a warehouse,
//! lakehouse or SQL analytics endpoint, and a KQL tab connected to the
//! Kusto query URI of an eventhouse or KQL database (or that URI copied).
//!
//! The endpoint is read from Fabric (one GET, see
//! [`sqlly_fabric::endpoint`]) only when the user asks for it. The SQL tab
//! connects with the Entra account picked in the Fabric Studio toolbar,
//! through a saved SQL Server connection that is reused when one already
//! points at the same host, database and account. Nothing runs until the
//! user presses Run.
//!
//! # For other sections
//!
//! [`FabricStudioView::resolve_endpoint_connection`] turns an item into an
//! [`EndpointConnection`] (asynchronously, cached per load), and the app's
//! `AppView::fabric_endpoint_profile` (in `app/fabric_studio.rs`) turns that
//! into a saved [`sqlly_core::ConnectionProfile`], reusing a matching one
//! (its `id` is the connection id). A section that wants to run a read on
//! the endpoint, such as live schema drift reading
//! `INFORMATION_SCHEMA.COLUMNS`, calls the first from the view, emits the
//! result to the app, and the app calls the second and runs the query on
//! that profile.

use std::collections::HashMap;

use gpui::{
    AnyElement, Context, IntoElement, ParentElement, SharedString, Styled, div, prelude::*,
};
use gpui_component::button::Button;
use gpui_component::{Disableable as _, Sizable as _};
use sqlly_core::{
    AuthenticationType, ConnectionEnvironment, ConnectionProfile, ConnectionProvenance,
    EntraAccountBinding,
};
use sqlly_fabric::endpoint::{EndpointConnectionSpec, EndpointKind, EndpointLookup, endpoint_kind};
use sqlly_fabric::rest::ApiError;
use sqlly_fabric::{Environment, Item, ResourceKey};

use super::state::{Failure, Load, Mode};
use super::{FabricStudioEvent, FabricStudioView, mono, s};
use crate::localization::{format as tf, text as t};
use crate::theme::Theme;

/// An item's SQL endpoint plus the Entra account to sign in with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EndpointConnection {
    pub spec: EndpointConnectionSpec,
    pub account: EntraAccountBinding,
}

/// What a click on an endpoint action does once the endpoint is known.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum EndpointAction {
    /// "New SQL query": an empty connected SQL tab.
    NewQuery,
    /// A connected SQL tab prefilled with `sql` (Query Insights, the drift
    /// column check).
    OpenSql(String),
    /// Copy the Kusto query URI.
    CopyQueryUri,
    /// "New KQL query": an empty KQL tab connected to the Kusto query URI.
    NewKqlQuery,
    /// A connected KQL tab prefilled with `kql` (Eventhouse/KQL diagnostics).
    OpenKql(String),
}

/// Endpoint lookups of the current load. Keyed by the view generation, so a
/// mode or account switch forgets them without a reset hook.
#[derive(Default)]
pub(super) struct Endpoints {
    generation: u64,
    entries: HashMap<ResourceKey, Load<EndpointLookup>>,
}

impl Endpoints {
    fn get(&self, generation: u64, key: &ResourceKey) -> Option<&Load<EndpointLookup>> {
        (self.generation == generation)
            .then(|| self.entries.get(key))
            .flatten()
    }

    fn set(&mut self, generation: u64, key: ResourceKey, load: Load<EndpointLookup>) {
        if self.generation != generation {
            self.generation = generation;
            self.entries.clear();
        }
        self.entries.insert(key, load);
    }
}

/// The saved-connection environment for a workspace label: Prod becomes
/// Production; no label stays unset rather than guessing.
pub fn connection_environment(env: Option<Environment>) -> ConnectionEnvironment {
    match env {
        Some(Environment::Dev) => ConnectionEnvironment::Dev,
        Some(Environment::Test) => ConnectionEnvironment::Test,
        Some(Environment::Prod) => ConnectionEnvironment::Production,
        None => ConnectionEnvironment::Unset,
    }
}

/// A saved connection already pointing at `spec`'s host and database that
/// signs in with Entra as `account_id`.
pub fn matching_profile(
    profiles: &[ConnectionProfile],
    spec: &EndpointConnectionSpec,
    account_id: &str,
) -> Option<ConnectionProfile> {
    profiles
        .iter()
        .find(|p| {
            matches!(
                p.database_type,
                sqlly_core::DatabaseType::AzureSqlDatabase | sqlly_core::DatabaseType::SqlServer
            ) && p.server.trim().eq_ignore_ascii_case(&spec.host)
                && p.port == spec.port
                && p.database.as_deref().map(str::trim) == Some(spec.database.as_str())
                && matches!(
                    p.authentication,
                    AuthenticationType::EntraBrowser | AuthenticationType::EntraDeviceCode
                )
                && p.entra_account
                    .as_ref()
                    .is_some_and(|b| b.account_id == account_id)
        })
        .cloned()
}

/// A saved Kusto connection already pointing at `spec`'s query URI (and
/// database, when the item names one) that signs in with Entra as
/// `account_id`.
pub fn matching_kusto_profile(
    profiles: &[ConnectionProfile],
    spec: &EndpointConnectionSpec,
    account_id: &str,
) -> Option<ConnectionProfile> {
    let same_host = |server: &str| {
        server
            .trim()
            .trim_end_matches('/')
            .eq_ignore_ascii_case(&spec.host)
    };
    let database = |p: &ConnectionProfile| {
        p.database
            .as_deref()
            .map(str::trim)
            .unwrap_or_default()
            .to_string()
    };
    profiles
        .iter()
        .find(|p| {
            p.database_type.is_kql()
                && same_host(&p.server)
                && database(p) == spec.database
                && matches!(
                    p.authentication,
                    AuthenticationType::EntraBrowser | AuthenticationType::EntraDeviceCode
                )
                && p.entra_account
                    .as_ref()
                    .is_some_and(|b| b.account_id == account_id)
        })
        .cloned()
}

/// A new Kusto connection for `spec` (an eventhouse or KQL database's query
/// URI): Microsoft Entra sign-in as `account`, which mints a token for that
/// cluster. A Prod workspace's connection is Production.
pub fn new_kusto_endpoint_profile(
    spec: &EndpointConnectionSpec,
    account: &EntraAccountBinding,
) -> ConnectionProfile {
    let mut p = ConnectionProfile::azure_sql_entra_browser(&spec.name, &spec.host, &spec.database);
    p.database_type = sqlly_core::DatabaseType::Kusto;
    p.port = spec.port;
    p.database = (!spec.database.is_empty()).then(|| spec.database.clone());
    p.encrypt = true;
    p.trust_server_certificate = false;
    p.environment = connection_environment(spec.environment);
    p.entra_account = Some(account.clone());
    p.provenance = ConnectionProvenance::Manual;
    p
}

/// A new SQL Server connection for `spec`: Microsoft Entra sign-in as
/// `account` and encrypted with the certificate checked. Writes are allowed
/// (warehouses and SQL databases take them; a lakehouse endpoint refuses
/// them itself); a Prod workspace's connection is Production, so writes
/// stay locked until unlocked and each one is confirmed.
pub fn new_endpoint_profile(
    spec: &EndpointConnectionSpec,
    account: &EntraAccountBinding,
) -> ConnectionProfile {
    let mut p = ConnectionProfile::azure_sql_entra_browser(&spec.name, &spec.host, &spec.database);
    p.port = spec.port;
    p.encrypt = true;
    p.trust_server_certificate = false;
    // Per item, not per host: a snapshot shares its warehouse's host.
    p.block_all_but_select = spec.read_only;
    p.environment = connection_environment(spec.environment);
    p.entra_account = Some(account.clone());
    p.provenance = ConnectionProvenance::Manual;
    p
}

impl FabricStudioView {
    /// The endpoint state shown for `key`: the sample tenant's synthetic one,
    /// or the last live lookup of this load.
    pub(super) fn endpoint_state(&self, key: &ResourceKey) -> Option<Load<EndpointLookup>> {
        match self.state.mode {
            Mode::Sample => sqlly_fabric::sample::sample_endpoint(key).map(|r| match r {
                Ok(lookup) => Load::Ready(lookup),
                Err(e) => Load::Failed(Failure::Api(e)),
            }),
            _ => self.endpoints.get(self.generation, key).cloned(),
        }
    }

    /// Runs `action` for the selected (or given) item: reads its endpoint
    /// when needed, then opens the SQL tab or copies the URI.
    pub(super) fn endpoint_action(
        &mut self,
        key: ResourceKey,
        action: EndpointAction,
        cx: &mut Context<Self>,
    ) {
        self.notice = None;
        let sql = match action {
            EndpointAction::CopyQueryUri => {
                self.resolve_endpoint(key.clone(), cx, move |this, cx| {
                    if let Some(Load::Ready(EndpointLookup::Kusto(ep))) = this.endpoint_state(&key)
                    {
                        this.copy(ep.query_uri, "fabric_studio.endpoint.uri_copied", cx);
                    }
                });
                return;
            }
            EndpointAction::NewKqlQuery => {
                self.resolve_endpoint(key.clone(), cx, move |this, cx| {
                    if let Some(conn) = this.kusto_endpoint_connection(&key) {
                        cx.emit(FabricStudioEvent::OpenEndpointKql { conn, kql: None });
                    }
                });
                return;
            }
            EndpointAction::OpenKql(kql) => {
                self.resolve_endpoint(key.clone(), cx, move |this, cx| {
                    if let Some(conn) = this.kusto_endpoint_connection(&key) {
                        cx.emit(FabricStudioEvent::OpenEndpointKql {
                            conn,
                            kql: Some(kql),
                        });
                    }
                });
                return;
            }
            EndpointAction::NewQuery => None,
            EndpointAction::OpenSql(sql) => Some(sql),
        };
        // Anything but a connection is already on the inspector's status
        // line, so only success needs handling here.
        self.resolve_endpoint_connection(key, cx, move |_this, result, cx| {
            if let Ok(conn) = result {
                cx.emit(FabricStudioEvent::OpenEndpointSql { conn, sql });
            }
        });
    }

    /// The connection for `key` once its SQL endpoint is known (live mode
    /// only: the sample tenant has nothing to connect to).
    fn endpoint_connection(&self, key: &ResourceKey) -> Option<EndpointConnection> {
        if !matches!(self.state.mode, Mode::Live { .. }) {
            return None;
        }
        let Some(Load::Ready(EndpointLookup::Sql(ep))) = self.endpoint_state(key) else {
            return None;
        };
        let inv = self.state.inventory.ready()?;
        let item = self.state.item(key)?;
        let spec =
            sqlly_fabric::endpoint::connection_spec(item, inv.workspace(&key.workspace_id), &ep);
        // The account the workspaces were loaded with, whatever the
        // dropdown shows by now.
        let account = self.live_account.clone()?;
        Some(EndpointConnection { spec, account })
    }

    /// The Kusto connection for `key` once its query URI is known (live mode
    /// only, like [`Self::endpoint_connection`]).
    pub(super) fn kusto_endpoint_connection(
        &self,
        key: &ResourceKey,
    ) -> Option<EndpointConnection> {
        if !matches!(self.state.mode, Mode::Live { .. }) {
            return None;
        }
        let Some(Load::Ready(EndpointLookup::Kusto(ep))) = self.endpoint_state(key) else {
            return None;
        };
        let inv = self.state.inventory.ready()?;
        let item = self.state.item(key)?;
        let spec = sqlly_fabric::endpoint::kusto_connection_spec(
            item,
            inv.workspace(&key.workspace_id),
            &ep,
        );
        let account = self.live_account.clone()?;
        Some(EndpointConnection { spec, account })
    }

    /// Resolves `key` to the SQL endpoint connection the selected account
    /// would use, reading the item's properties from Fabric if this load
    /// has not yet. `then` gets the connection, or the [`Load`] state that
    /// explains why there is none (provisioning, no access, sample data, …).
    /// A ready endpoint is cached for the load; anything else is read again
    /// on the next call. Never polls.
    pub fn resolve_endpoint_connection(
        &mut self,
        key: ResourceKey,
        cx: &mut Context<Self>,
        then: impl FnOnce(
            &mut Self,
            Result<EndpointConnection, Load<EndpointLookup>>,
            &mut Context<Self>,
        ) + 'static,
    ) {
        self.resolve_endpoint(key.clone(), cx, move |this, cx| {
            let result = this.endpoint_connection(&key).ok_or_else(|| {
                this.endpoint_state(&key)
                    .unwrap_or(Load::Ready(EndpointLookup::Unsupported))
            });
            then(this, result, cx);
        });
    }

    /// Makes `key`'s endpoint known, then runs `then`. Sample data and a
    /// cached ready lookup answer at once; otherwise one GET runs.
    pub(super) fn resolve_endpoint(
        &mut self,
        key: ResourceKey,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, &mut Context<Self>) + 'static,
    ) {
        let cached = matches!(
            self.endpoint_state(&key),
            Some(Load::Ready(
                EndpointLookup::Sql(_) | EndpointLookup::Kusto(_)
            ))
        );
        if cached || !matches!(self.state.mode, Mode::Live { .. }) {
            then(self, cx);
            cx.notify();
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let Some(item) = self
                .state
                .inventory
                .ready()
                .and_then(|inv| inv.item(&key))
                .cloned()
            else {
                return;
            };
            let generation = self.generation;
            self.endpoints.set(generation, key.clone(), Load::Loading);
            cx.notify();
            self.with_token(
                super::Op::Plain,
                cx,
                async move |live, _progress| {
                    let client = live.client();
                    client.get_endpoint(&item).await
                },
                move |this, result, cx| {
                    let load = match result {
                        Ok(Ok(lookup)) => Load::Ready(lookup),
                        Ok(Err(e)) => Load::Failed(Failure::Api(e)),
                        Err(f) => Load::Failed(f),
                    };
                    this.endpoints.set(generation, key, load);
                    then(this, cx);
                },
            );
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = (key, then);
        }
    }

    /// The inspector's endpoint buttons for `item`: New SQL query and Open
    /// Query Insights for SQL items, New KQL query and Copy query URI for
    /// Kusto items.
    pub(super) fn endpoint_buttons(&self, item: &Item, cx: &mut Context<Self>) -> Vec<Button> {
        let live = matches!(self.state.mode, Mode::Live { .. });
        let loading = matches!(self.endpoint_state(&item.key), Some(Load::Loading));
        let enabled = live && !loading;
        let mut out = Vec::new();
        match endpoint_kind(&item.item_type) {
            Some(EndpointKind::Sql) => {
                let key = item.key.clone();
                out.push(
                    Button::new("fabric-insp-new-sql")
                        .small()
                        .outline()
                        .disabled(!enabled)
                        .label(t("fabric_studio.endpoint.new_query"))
                        .tooltip(t("fabric_studio.endpoint.new_query_tooltip"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.endpoint_action(key.clone(), EndpointAction::NewQuery, cx)
                        })),
                );
                if item.item_type.has_sql_endpoint() {
                    let key = item.key.clone();
                    out.push(
                        Button::new("fabric-insp-insights")
                            .small()
                            .outline()
                            .disabled(!enabled)
                            .label(t("fabric_studio.inspector.query_insights"))
                            .tooltip(t("fabric_studio.inspector.query_insights_tooltip"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.endpoint_action(
                                    key.clone(),
                                    EndpointAction::OpenSql(
                                        sqlly_fabric::insights::exec_requests_history_sql(200, 24),
                                    ),
                                    cx,
                                )
                            })),
                    );
                }
            }
            Some(EndpointKind::Kusto) => {
                let key = item.key.clone();
                out.push(
                    Button::new("fabric-insp-new-kql")
                        .small()
                        .outline()
                        .disabled(!enabled)
                        .label(t("fabric_studio.endpoint.new_kql_query"))
                        .tooltip(t("fabric_studio.endpoint.new_kql_query_tooltip"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.endpoint_action(key.clone(), EndpointAction::NewKqlQuery, cx)
                        })),
                );
                let key = item.key.clone();
                out.push(
                    Button::new("fabric-insp-copy-kusto")
                        .small()
                        .outline()
                        .disabled(!enabled)
                        .label(t("fabric_studio.endpoint.copy_query_uri"))
                        .tooltip(t("fabric_studio.endpoint.copy_query_uri_tooltip"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.endpoint_action(key.clone(), EndpointAction::CopyQueryUri, cx)
                        })),
                );
                if live
                    && let Some(Load::Ready(EndpointLookup::Kusto(ep))) =
                        self.endpoint_state(&item.key)
                {
                    let db_name = ep
                        .database
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&item.display_name);
                    let diag_tabs = sqlly_fabric::kql_ops::diagnostic_tabs(db_name);
                    const DIAG_SPECS: &[(&str, &str, &str)] = &[
                        (
                            "materialized-views-health",
                            "fabric_studio.endpoint.kql_diag_materialized_views",
                            "fabric_studio.endpoint.kql_diag_materialized_views_tooltip",
                        ),
                        (
                            "update-policies",
                            "fabric_studio.endpoint.kql_diag_update_policies",
                            "fabric_studio.endpoint.kql_diag_update_policies_tooltip",
                        ),
                        (
                            "ingestion-failures",
                            "fabric_studio.endpoint.kql_diag_ingestion_failures",
                            "fabric_studio.endpoint.kql_diag_ingestion_failures_tooltip",
                        ),
                        (
                            "streaming-ingestion-latency",
                            "fabric_studio.endpoint.kql_diag_streaming_latency",
                            "fabric_studio.endpoint.kql_diag_streaming_latency_tooltip",
                        ),
                    ];
                    for (ix, (tab_id, label_key, tooltip_key)) in DIAG_SPECS.iter().enumerate() {
                        if let Some(tab) = diag_tabs.iter().find(|t| t.id == *tab_id) {
                            let key = item.key.clone();
                            let kql = tab.kql.clone();
                            out.push(
                                Button::new(("fabric-insp-kql-diag", ix))
                                    .small()
                                    .outline()
                                    .disabled(!enabled)
                                    .label(t(label_key))
                                    .tooltip(t(tooltip_key))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.endpoint_action(
                                            key.clone(),
                                            EndpointAction::OpenKql(kql.clone()),
                                            cx,
                                        )
                                    })),
                            );
                        }
                    }
                }
            }
            None => {
                if item.item_type == sqlly_fabric::ItemType::SemanticModel {
                    if let Some(workspace_name) = self
                        .state
                        .inventory
                        .ready()
                        .and_then(|inv| inv.workspace(&item.key.workspace_id))
                        .map(|ws| ws.display_name.clone())
                    {
                        let xmla_uri = sqlly_fabric::vertipaq::xmla_endpoint_uri(&workspace_name);
                        out.push(
                            Button::new("fabric-insp-copy-xmla")
                                .small()
                                .outline()
                                .label(t("fabric_studio.endpoint.copy_xmla_uri"))
                                .tooltip(t("fabric_studio.endpoint.copy_xmla_uri_tooltip"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.copy(
                                        xmla_uri.clone(),
                                        "fabric_studio.endpoint.xmla_uri_copied",
                                        cx,
                                    );
                                })),
                        );
                    }
                    if matches!(self.state.definitions.get(&item.key), Some(Load::Ready(_))) {
                        let key = item.key.clone();
                        out.push(
                            Button::new("fabric-insp-copy-bpa")
                                .small()
                                .outline()
                                .label(t("fabric_studio.endpoint.copy_bpa_report"))
                                .tooltip(t("fabric_studio.endpoint.copy_bpa_report_tooltip"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(Load::Ready(def)) = this.state.definitions.get(&key)
                                    {
                                        let model =
                                            sqlly_fabric::tmdl_explorer::parse_semantic_model(def);
                                        let report = sqlly_fabric::bpa::run_bpa(&model);
                                        let md = sqlly_fabric::bpa::bpa_to_markdown(&report);
                                        this.copy(
                                            md,
                                            "fabric_studio.endpoint.bpa_report_copied",
                                            cx,
                                        );
                                    }
                                })),
                        );
                    }
                }
            }
        }
        out
    }

    /// The lines under the inspector actions: why the endpoint actions are
    /// off (sample data), then what the last lookup found. `None` when there
    /// is nothing to say.
    pub(super) fn endpoint_status_line(&self, item: &Item) -> Option<AnyElement> {
        let kind = endpoint_kind(&item.item_type)?;
        let sample = self.state.is_sample();
        let found: Option<(String, Option<String>)> = match self.endpoint_state(&item.key)? {
            Load::NotLoaded | Load::Ready(EndpointLookup::Unsupported) => None,
            Load::Loading => Some((t("fabric_studio.endpoint.reading"), None)),
            Load::Ready(EndpointLookup::Sql(ep)) => Some((
                tf(
                    "fabric_studio.endpoint.sql_ready",
                    &[("database", ep.database.as_str())],
                ),
                Some(endpoint_host_label(&ep.host, ep.port)),
            )),
            Load::Ready(EndpointLookup::Kusto(ep)) => Some((
                match &ep.database {
                    Some(db) => tf(
                        "fabric_studio.endpoint.kusto_ready_database",
                        &[("database", db.as_str())],
                    ),
                    None => t("fabric_studio.endpoint.kusto_ready"),
                },
                Some(ep.query_uri),
            )),
            Load::Ready(EndpointLookup::Provisioning) => {
                Some((t("fabric_studio.endpoint.provisioning"), None))
            }
            Load::Ready(EndpointLookup::ProvisioningFailed) => {
                Some((t("fabric_studio.endpoint.provisioning_failed"), None))
            }
            Load::Ready(EndpointLookup::Missing) => {
                Some((t("fabric_studio.endpoint.missing"), None))
            }
            Load::Ready(EndpointLookup::UntrustedHost(host)) => {
                Some((t("fabric_studio.endpoint.untrusted_host"), Some(host)))
            }
            Load::Failed(f) => Some((failure_text(&f, kind), None)),
        };
        if found.is_none() && !sample {
            return None;
        }
        let line = |text: String, code: Option<String>| {
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_baseline()
                .gap(s(6.0))
                .min_w_0()
                .child(div().min_w_0().whitespace_normal().child(text))
                .when_some(code, |d, code| {
                    d.child(
                        div()
                            .min_w_0()
                            .font_family(mono())
                            .text_color(Theme::text())
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(SharedString::from(code)),
                    )
                })
        };
        Some(
            div()
                .flex()
                .flex_col()
                .gap(s(2.0))
                .min_w_0()
                .text_color(Theme::text_dim())
                // In the sample tenant the actions are off whatever the
                // state; the reason comes first, beside the buttons.
                .when(sample, |d| {
                    d.child(line(t("fabric_studio.endpoint.sample_disabled"), None))
                })
                .when_some(found, |d, (text, code)| d.child(line(text, code)))
                .into_any_element(),
        )
    }

    /// Why the drift "Query in SQL tab" button is off, shown beside it.
    pub(super) fn drift_sql_disabled_reason(&self) -> Option<String> {
        (!matches!(self.state.mode, Mode::Live { .. }))
            .then(|| t("fabric_studio.endpoint.drift_sample_disabled"))
    }

    /// The drift column check for `lakehouse`, run on its SQL endpoint.
    pub(super) fn open_drift_sql_for(
        &mut self,
        lakehouse: ResourceKey,
        sql: String,
        cx: &mut Context<Self>,
    ) {
        self.endpoint_action(lakehouse, EndpointAction::OpenSql(sql), cx);
    }
}

fn endpoint_host_label(host: &str, port: u16) -> String {
    if port == sqlly_fabric::endpoint::FABRIC_SQL_PORT {
        host.to_string()
    } else {
        format!("{host},{port}")
    }
}

/// Why `load` gives no SQL endpoint connection, in one sentence, for a
/// section that is not the inspector (live Schema drift).
pub(super) fn unavailable_text(load: &Load<EndpointLookup>) -> String {
    match load {
        Load::Loading => t("fabric_studio.endpoint.reading"),
        Load::Ready(EndpointLookup::Provisioning) => t("fabric_studio.endpoint.provisioning"),
        Load::Ready(EndpointLookup::ProvisioningFailed) => {
            t("fabric_studio.endpoint.provisioning_failed")
        }
        Load::Ready(EndpointLookup::UntrustedHost(_)) => t("fabric_studio.endpoint.untrusted_host"),
        // The endpoint is known but no account is picked in the toolbar.
        Load::Ready(EndpointLookup::Sql(_)) => t("fabric_studio.endpoint.no_account"),
        Load::Failed(f) => failure_text(f, EndpointKind::Sql),
        Load::NotLoaded
        | Load::Ready(
            EndpointLookup::Missing | EndpointLookup::Unsupported | EndpointLookup::Kusto(_),
        ) => t("fabric_studio.endpoint.missing"),
    }
}

/// A failed lookup in one sentence.
pub(super) fn failure_text(f: &Failure, kind: EndpointKind) -> String {
    match f {
        Failure::Api(ApiError::Forbidden { .. }) => match kind {
            EndpointKind::Sql => t("fabric_studio.endpoint.no_access_sql"),
            EndpointKind::Kusto => t("fabric_studio.endpoint.no_access_kusto"),
        },
        Failure::Api(ApiError::NotFound { .. }) => t("fabric_studio.endpoint.not_found"),
        Failure::Api(ApiError::Throttled {
            retry_after_secs: Some(secs),
            ..
        }) => tf(
            "fabric_studio.endpoint.throttled_seconds",
            &[("seconds", &secs.to_string())],
        ),
        Failure::Api(ApiError::Throttled { .. }) => t("fabric_studio.endpoint.throttled"),
        Failure::SignInRequired => t("fabric_studio.endpoint.sign_in"),
        Failure::AccountNotRegistered => t("fabric_studio.endpoint.no_account"),
        Failure::Token(message) => tf(
            "fabric_studio.endpoint.failed",
            &[("message", message.as_str())],
        ),
        Failure::Api(e) => tf(
            "fabric_studio.endpoint.failed",
            &[("message", &e.to_string())],
        ),
        Failure::NotSupported | Failure::NotAvailableLive => t("fabric_studio.endpoint.missing"),
    }
}

/// The connection a section's read uses: the saved one for this endpoint and
/// account, with its tunnel, or a new one that is not saved.
pub fn panel_query_profile(
    saved: &[ConnectionProfile],
    conn: &EndpointConnection,
) -> ConnectionProfile {
    let account = &conn.account.account_id;
    // An eventhouse's spec carries its query URI as the host.
    if conn.spec.host.starts_with("https://") {
        matching_kusto_profile(saved, &conn.spec, account)
            .unwrap_or_else(|| new_kusto_endpoint_profile(&conn.spec, &conn.account))
    } else {
        matching_profile(saved, &conn.spec, account)
            .unwrap_or_else(|| new_endpoint_profile(&conn.spec, &conn.account))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A saved connection with a tunnel that cannot be found is refused, not
    /// opened directly.
    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn a_panel_query_never_goes_around_the_saved_tunnel() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut spec = spec();
        spec.host = "127.0.0.1".into();
        spec.port = listener.local_addr().unwrap().port();
        let conn = EndpointConnection {
            spec,
            account: account("acct-1"),
        };
        let mut saved = new_endpoint_profile(&conn.spec, &conn.account);
        saved.tunnel_profile = Some(uuid::Uuid::new_v4());

        let profile = panel_query_profile(std::slice::from_ref(&saved), &conn);
        assert_eq!(profile.id, saved.id);
        assert_eq!(profile.tunnel_profile, saved.tunnel_profile);

        let services = sqlly_services::Services::new();
        let outcome =
            crate::tool_dialog::execute_collect_with_cap(&services, &profile, "SELECT 1", 10).await;
        let error = outcome.error.expect("the query is refused");
        assert!(error.contains("saved tunnel"), "{error}");
        let dialed =
            tokio::time::timeout(std::time::Duration::from_millis(200), listener.accept()).await;
        assert!(dialed.is_err(), "the server was dialed without the tunnel");
    }

    fn spec() -> EndpointConnectionSpec {
        EndpointConnectionSpec {
            name: "SalesWarehouse · Sales [Prod] (Fabric)".into(),
            host: "abc.datawarehouse.fabric.microsoft.com".into(),
            port: 1433,
            database: "SalesWarehouse".into(),
            environment: Some(Environment::Prod),
            read_only: false,
        }
    }

    fn account(id: &str) -> EntraAccountBinding {
        EntraAccountBinding {
            account_id: id.into(),
            tenant_id: "tenant".into(),
            username: Some("dana@example.com".into()),
        }
    }

    #[test]
    fn new_profile_is_entra_tds_bound_to_the_account() {
        let p = new_endpoint_profile(&spec(), &account("acct-1"));
        assert_eq!(p.name, "SalesWarehouse · Sales [Prod] (Fabric)");
        assert_eq!(p.server, "abc.datawarehouse.fabric.microsoft.com");
        assert_eq!(p.port, 1433);
        assert_eq!(p.database.as_deref(), Some("SalesWarehouse"));
        assert_eq!(p.authentication, AuthenticationType::EntraBrowser);
        assert_eq!(p.entra_account, Some(account("acct-1")));
        assert!(p.encrypt);
        assert!(!p.trust_server_certificate);
        assert!(!p.block_all_but_select);
        assert_eq!(p.environment, ConnectionEnvironment::Production);
        assert_eq!(
            p.database_type,
            ConnectionProfile::azure_sql_entra_browser("a", "b", "c").database_type
        );
    }

    #[test]
    fn environment_follows_the_workspace_label() {
        assert_eq!(
            connection_environment(Some(Environment::Dev)),
            ConnectionEnvironment::Dev
        );
        assert_eq!(
            connection_environment(Some(Environment::Test)),
            ConnectionEnvironment::Test
        );
        assert_eq!(connection_environment(None), ConnectionEnvironment::Unset);
    }

    #[test]
    fn an_existing_connection_is_reused_only_for_the_same_host_database_and_account() {
        let mine = new_endpoint_profile(&spec(), &account("acct-1"));
        let mut renamed = mine.clone();
        renamed.name = "My warehouse".into();
        renamed.server = "ABC.datawarehouse.fabric.microsoft.com".into();
        let profiles = vec![renamed.clone()];
        assert_eq!(
            matching_profile(&profiles, &spec(), "acct-1").map(|p| p.id),
            Some(renamed.id)
        );
        // Another account, database or host is a different connection.
        assert!(matching_profile(&profiles, &spec(), "acct-2").is_none());
        let mut other_db = spec();
        other_db.database = "Other".into();
        assert!(matching_profile(&profiles, &other_db, "acct-1").is_none());
        let mut other_host = spec();
        other_host.host = "xyz.datawarehouse.fabric.microsoft.com".into();
        assert!(matching_profile(&profiles, &other_host, "acct-1").is_none());
        // A SQL-login connection to the same place is not reused.
        let mut sql_login = mine.clone();
        sql_login.authentication = AuthenticationType::SqlLogin {
            username: "u".into(),
            secret_ref: sqlly_core::SecretRef::empty_in_memory(),
        };
        assert!(matching_profile(&[sql_login], &spec(), "acct-1").is_none());
    }

    #[test]
    fn endpoint_cache_forgets_an_older_load() {
        let key = ResourceKey {
            workspace_id: "w".into(),
            item_id: "i".into(),
        };
        let mut e = Endpoints::default();
        e.set(3, key.clone(), Load::Ready(EndpointLookup::Missing));
        assert!(e.get(3, &key).is_some());
        assert!(e.get(4, &key).is_none());
        e.set(4, key.clone(), Load::Loading);
        assert!(e.get(3, &key).is_none());
        assert_eq!(e.get(4, &key), Some(&Load::Loading));
    }
}
