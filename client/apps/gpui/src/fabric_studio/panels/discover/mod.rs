//! Finding Fabric items and the right way to connect to them: a search over
//! the whole tenant, workspaces by domain, warehouse snapshots, and a check
//! of a connection string or error. Everything here reads; a connection is
//! only opened by its Connect button, and nothing runs until the user
//! presses Run.

mod details;
mod tenant;

use std::collections::HashMap;

use gpui_component::input::{Textarea, TextareaState};
use sqlly_fabric::discover::access::{WriteSupport, write_support};
use sqlly_fabric::discover::catalog::{CONNECTABLE_TYPES, CatalogHit, CatalogQuery, CatalogResult};
use sqlly_fabric::discover::diagnose::{Cause, diagnose};
use sqlly_fabric::discover::host::{
    HostKind, StringNote, ado_net_string, check_string, looks_like_connection_string,
    private_warehouse_host,
};
use sqlly_fabric::discover::onelake_endpoints::ItemEndpoints;
use sqlly_fabric::discover::snapshots::WarehouseSnapshot;
use sqlly_fabric::discover::workspaces::{
    Domain, DomainName, WorkspaceDetail, WorkspaceIdentity, group_by_domain, regions,
};
use sqlly_fabric::discover::{sample, sqlly_item_link, sqlly_link};
use sqlly_fabric::endpoint::{EndpointKind, EndpointLookup, endpoint_kind};
use sqlly_fabric::environment_from_name;

use super::super::endpoint::EndpointConnection;
use super::super::*;
use super::PanelQueryResult;
use crate::theme::themed_row;

pub(super) const ICON: AppIcon = AppIcon::Search;

/// Search results read for one search.
const MAX_HITS: usize = 200;
/// Workspaces whose snapshots are read at once.
#[cfg(not(target_arch = "wasm32"))]
const SNAPSHOT_CONCURRENCY: usize = 4;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum View {
    Search,
    Domains,
    Snapshots,
    Check,
}

/// The item whose details are shown.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Picked {
    item: Item,
    workspace: String,
    /// Extra label and value rows.
    facts: Vec<(&'static str, String)>,
}

/// Domains and workspace details of one load.
struct TenantMap {
    workspaces: Vec<WorkspaceDetail>,
    /// Failed when the account may list workspaces but not domains.
    domains: Result<Vec<Domain>, Failure>,
    complete: bool,
    read_at: DateTime<Utc>,
}

struct SnapshotList {
    snapshots: Vec<WarehouseSnapshot>,
    /// Workspaces that could not be read.
    unread: Vec<String>,
    read_at: DateTime<Utc>,
}

/// A workspace, and maybe an item in it, that a `sqlly://fabric` link named.
#[derive(Clone, Debug, PartialEq, Eq)]
struct LinkTarget {
    workspace: String,
    item: Option<String>,
}

pub(in crate::fabric_studio) struct PanelState {
    view: View,
    search_input: Entity<InputState>,
    check_input: Entity<TextareaState>,
    /// Only item types a query tab can open.
    connectable_only: bool,
    search: Load<CatalogResult>,
    /// What `search` was asked for, and when it was answered.
    searched: String,
    search_at: Option<DateTime<Utc>>,
    tenant: Load<TenantMap>,
    snapshots: Load<SnapshotList>,
    picked: Option<Picked>,
    picked_workspace: Option<String>,
    identities: HashMap<String, Load<Option<WorkspaceIdentity>>>,
    endpoints: HashMap<ResourceKey, Load<ItemEndpoints>>,
    connecting: Option<ResourceKey>,
    connect_problem: Option<(ResourceKey, String)>,
    link: Option<LinkTarget>,
    _subscriptions: Vec<Subscription>,
}

impl PanelState {
    pub(super) fn new(window: &mut Window, cx: &mut Context<FabricStudioView>) -> Self {
        let search_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "fabric_studio.discover.search_placeholder",
            ))
        });
        let check_input = cx.new(|cx| TextareaState::new(window, cx).auto_grow(3, 8));
        let subscriptions = vec![
            cx.subscribe(
                &search_input,
                |this: &mut FabricStudioView, _, ev: &InputEvent, cx| {
                    if matches!(ev, InputEvent::PressEnter { .. }) {
                        this.run_catalog_search(cx);
                    }
                },
            ),
            // The answer below the box follows what is typed.
            cx.observe(&check_input, |_: &mut FabricStudioView, _, cx| cx.notify()),
        ];
        Self {
            view: View::Search,
            search_input,
            check_input,
            connectable_only: false,
            search: Load::NotLoaded,
            searched: String::new(),
            search_at: None,
            tenant: Load::NotLoaded,
            snapshots: Load::NotLoaded,
            picked: None,
            picked_workspace: None,
            identities: HashMap::new(),
            endpoints: HashMap::new(),
            connecting: None,
            connect_problem: None,
            link: None,
            _subscriptions: subscriptions,
        }
    }

    /// Drops everything loaded for the previous account or sample. A linked
    /// workspace stays: it holds IDs only, and opening a link is what makes
    /// someone load their workspaces.
    pub(super) fn reset(&mut self) {
        self.search = Load::NotLoaded;
        self.searched.clear();
        self.search_at = None;
        self.tenant = Load::NotLoaded;
        self.snapshots = Load::NotLoaded;
        self.picked = None;
        self.picked_workspace = None;
        self.identities.clear();
        self.endpoints.clear();
        self.connecting = None;
        self.connect_problem = None;
    }
}

fn write_support_text(support: WriteSupport) -> String {
    t(match support {
        WriteSupport::ReadWrite => "fabric_studio.discover.access_read_write",
        WriteSupport::TablesReadOnly => "fabric_studio.discover.access_tables_read_only",
        WriteSupport::ReadOnly => "fabric_studio.discover.access_read_only",
        WriteSupport::Kql => "fabric_studio.discover.access_kql",
    })
}

fn cause_text(cause: &Cause) -> String {
    let key = match cause {
        Cause::DatabaseMissingOrDenied => "fabric_studio.discover.cause_database_missing",
        Cause::TokenRefused => "fabric_studio.discover.cause_token_refused",
        Cause::Firewall(Some(address)) => {
            return tf(
                "fabric_studio.discover.cause_firewall_address",
                &[("address", address.as_str())],
            );
        }
        Cause::Firewall(None) => "fabric_studio.discover.cause_firewall",
        Cause::DatabaseUnavailable => "fabric_studio.discover.cause_database_unavailable",
        Cause::Dropped(code) => {
            return tf(
                "fabric_studio.discover.cause_dropped",
                &[("code", code.to_string())],
            );
        }
        Cause::MarsUnsupported => "fabric_studio.discover.cause_mars",
        Cause::HostNotFound => "fabric_studio.discover.cause_host_not_found",
        Cause::TimedOut => "fabric_studio.discover.cause_timed_out",
        Cause::CertificateRefused => "fabric_studio.discover.cause_certificate",
        Cause::PreLogin => "fabric_studio.discover.cause_pre_login",
        Cause::MfaRequired => "fabric_studio.discover.cause_mfa",
        Cause::ConditionalAccess => "fabric_studio.discover.cause_conditional_access",
        Cause::ConsentRequired => "fabric_studio.discover.cause_consent",
        Cause::SecretWrong => "fabric_studio.discover.cause_secret_wrong",
        Cause::SecretExpired => "fabric_studio.discover.cause_secret_expired",
        Cause::AppNotInTenant => "fabric_studio.discover.cause_app_not_in_tenant",
        Cause::TenantNotFound => "fabric_studio.discover.cause_tenant_not_found",
        Cause::UserNotInTenant => "fabric_studio.discover.cause_user_not_in_tenant",
    };
    t(key)
}

fn note_text(note: &StringNote) -> String {
    let key = match note {
        StringNote::OtherPort(port) => {
            return tf(
                "fabric_studio.discover.check_other_port",
                &[("port", port.to_string())],
            );
        }
        StringNote::MarsRemoved => "fabric_studio.discover.check_mars_removed",
        StringNote::SecretRemoved => "fabric_studio.discover.check_secret_removed",
        StringNote::NoCatalog => "fabric_studio.discover.check_no_catalog",
        StringNote::SqlLogin => "fabric_studio.discover.check_sql_login",
        StringNote::NotEncrypted => "fabric_studio.discover.check_not_encrypted",
        StringNote::TrustsAnyCertificate => "fabric_studio.discover.check_trusts_certificate",
        StringNote::NoHost => "fabric_studio.discover.check_no_host",
        StringNote::NotFabric => "fabric_studio.discover.check_not_fabric",
    };
    t(key)
}

fn host_kind_text(kind: HostKind) -> String {
    t(match kind {
        HostKind::Warehouse => "fabric_studio.discover.host_warehouse",
        HostKind::SqlDatabase => "fabric_studio.discover.host_sql_database",
        HostKind::AzureSql => "fabric_studio.discover.host_azure_sql",
        HostKind::Kusto => "fabric_studio.discover.host_kusto",
        HostKind::OneLake => "fabric_studio.discover.host_onelake",
        HostKind::FabricApi => "fabric_studio.discover.host_fabric_api",
        HostKind::Other => "fabric_studio.discover.host_other",
    })
}

fn domain_title(domain: &DomainName) -> String {
    match domain {
        DomainName::Named(name) => name.clone(),
        DomainName::Unlisted(id) => tf(
            "fabric_studio.discover.domain_unlisted",
            &[("id", id.as_str())],
        ),
        DomainName::None => t("fabric_studio.discover.domain_none"),
    }
}

/// One line of muted text.
fn line(text: String, color: Hsla) -> Div {
    div().py(s(2.0)).text_color(color).child(text)
}

fn heading(text: String) -> Div {
    div()
        .pt(s(10.0))
        .pb(s(2.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(Theme::text())
        .child(text)
}

/// A selectable row. The name is a button, so Tab and Enter reach it.
#[allow(clippy::too_many_arguments)]
fn row(
    id: &'static str,
    index: usize,
    glyph: AppIcon,
    name: String,
    detail: String,
    selected: bool,
    on_pick: impl Fn(&mut FabricStudioView, &mut Context<FabricStudioView>) + Clone + 'static,
    cx: &mut Context<FabricStudioView>,
) -> AnyElement {
    let on_row = on_pick.clone();
    themed_row(
        div()
            .id((id, index))
            .flex()
            .flex_row()
            .items_center()
            .gap(s(8.0))
            .px(s(16.0))
            .min_h(px(Theme::row_height()))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| on_row(this, cx))),
        selected,
    )
    .child(icon(glyph, Theme::text_dim()))
    .child(
        Button::new(SharedString::from(format!("{id}-name-{index}")))
            .small()
            .ghost()
            .label(name)
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                on_pick(this, cx);
            })),
    )
    .child(
        div()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .text_ellipsis()
            .whitespace_nowrap()
            .text_color(if selected {
                Theme::text()
            } else {
                Theme::text_dim()
            })
            .child(detail),
    )
    .into_any_element()
}

fn hit_glyph(hit: &CatalogHit) -> AppIcon {
    match hit.entry_type.as_str() {
        "FabricItem" => item_icon(&ItemType::from_api(&hit.item_type)),
        _ => hit
            .item()
            .map_or(AppIcon::Search, |item| item_icon(&item.item_type)),
    }
}

impl FabricStudioView {
    /// Shows a workspace or item a `sqlly://fabric` link named. Only the IDs
    /// are taken over: nothing is loaded, signed in or connected.
    pub fn show_fabric_link(
        &mut self,
        workspace: String,
        item: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.select_section(Section::Discover, cx);
        let panel = &mut self.panels.discover;
        panel.link = Some(LinkTarget { workspace, item });
        panel.view = View::Domains;
        cx.notify();
    }

    pub(super) fn render_discover(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let view = self.panels.discover.view;
        let this = cx.entity();
        let views = segmented_control(
            "fabric-discover-view",
            [
                (View::Search, t("fabric_studio.discover.view_search")),
                (View::Domains, t("fabric_studio.discover.view_domains")),
                (View::Snapshots, t("fabric_studio.discover.view_snapshots")),
                (View::Check, t("fabric_studio.discover.view_check")),
            ],
            view,
            move |v, _, app| {
                this.update(app, |this, cx| {
                    let panel = &mut this.panels.discover;
                    panel.view = v;
                    panel.picked = None;
                    panel.connect_problem = None;
                    cx.notify();
                })
            },
        );
        let header = self.section_header(Section::Discover, cx).child(views);
        // A connection can be checked without any account.
        let content = if view == View::Check {
            self.render_check(cx)
        } else if self.state.mode == Mode::Idle {
            div()
                .flex_1()
                .flex()
                .flex_col()
                .when(self.panels.discover.link.is_some(), |d| {
                    d.child(
                        line(t("fabric_studio.discover.link_needs_load"), Theme::text())
                            .px(s(16.0)),
                    )
                })
                .child(self.render_not_loaded(cx))
                .into_any_element()
        } else {
            let list = match view {
                View::Search => self.render_search(cx),
                View::Domains => self.render_domains(cx),
                _ => self.render_snapshot_list(cx),
            };
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_row()
                .child(
                    div()
                        .id("fabric-discover-list")
                        .flex_1()
                        .min_w_0()
                        .overflow_y_scroll()
                        .child(list),
                )
                .children(self.render_details(cx))
                .into_any_element()
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(content)
            .into_any_element()
    }

    pub(super) fn reload_discover(&mut self, cx: &mut Context<Self>) {
        match self.panels.discover.view {
            View::Search => self.run_catalog_search(cx),
            View::Domains => self.load_domains(cx),
            View::Snapshots => self.load_warehouse_snapshots(cx),
            View::Check => {}
        }
    }

    pub(super) fn apply_discover_query(
        &mut self,
        _request: u64,
        _result: PanelQueryResult,
        _cx: &mut Context<Self>,
    ) {
    }

    // Search

    fn run_catalog_search(&mut self, cx: &mut Context<Self>) {
        let panel = &mut self.panels.discover;
        let text = panel.search_input.read(cx).value().trim().to_string();
        if text.is_empty() || panel.search.is_loading() || self.state.mode == Mode::Idle {
            return;
        }
        let query = CatalogQuery {
            text: text.clone(),
            item_types: if panel.connectable_only {
                CONNECTABLE_TYPES.map(str::to_string).to_vec()
            } else {
                Vec::new()
            },
            workspace_ids: Vec::new(),
        };
        panel.searched = text;
        panel.picked = None;
        if self.state.is_sample() {
            if let Some(inventory) = self.state.inventory.ready() {
                panel.search = Load::Ready(sample::sample_search(inventory, &query));
                panel.search_at = Some(Utc::now());
            }
            cx.notify();
            return;
        }
        panel.search = Load::Loading;
        cx.notify();
        #[cfg(not(target_arch = "wasm32"))]
        self.with_token(
            Op::Panel(Section::Discover),
            cx,
            async move |live, _progress| live.client().search_catalog(&query, MAX_HITS).await,
            |this, result, cx| {
                let panel = &mut this.panels.discover;
                panel.search = flatten(result);
                panel.search_at = Some(Utc::now());
                cx.notify();
            },
        );
        #[cfg(target_arch = "wasm32")]
        {
            let _ = (query, MAX_HITS);
            self.panels.discover.search = Load::Failed(Failure::NotAvailableLive);
        }
    }

    fn render_search(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let panel = &self.panels.discover;
        let loading = panel.search.is_loading();
        let only = panel.connectable_only;
        let bar = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(s(8.0))
            .px(s(16.0))
            .py(s(8.0))
            .child(
                div()
                    .w(s(320.0))
                    .child(Input::new(&panel.search_input).small()),
            )
            .child(
                primary_button(Button::new("fabric-discover-search").small(), loading)
                    .label(t("fabric_studio.discover.search_button"))
                    .on_click(cx.listener(|this, _, _, cx| this.run_catalog_search(cx))),
            )
            .child(
                Button::new("fabric-discover-connectable")
                    .small()
                    .map(|button| chosen_button(button, only))
                    .label(t("fabric_studio.discover.connectable_only"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        let panel = &mut this.panels.discover;
                        panel.connectable_only = !panel.connectable_only;
                        if panel.searched.is_empty() {
                            cx.notify();
                        } else {
                            this.run_catalog_search(cx);
                        }
                    })),
            );
        let results = match &panel.search {
            Load::NotLoaded => self.render_pane_empty(
                t("fabric_studio.discover.search_start_title"),
                t("fabric_studio.discover.search_start_body"),
            ),
            Load::Loading => {
                self.render_pane_empty(t("fabric_studio.discover.searching"), String::new())
            }
            Load::Failed(f) => {
                self.render_failure(&f.clone(), RetryTarget::Panel(Section::Discover), cx)
            }
            Load::Ready(result) if result.hits.is_empty() => self.render_pane_empty(
                tf(
                    "fabric_studio.discover.search_none_title",
                    &[("text", panel.searched.as_str())],
                ),
                t("fabric_studio.discover.search_none_body"),
            ),
            Load::Ready(result) => {
                let count = result.hits.len().to_string();
                let read = panel.search_at.map(utc).unwrap_or_default();
                let summary = tf(
                    if result.complete {
                        "fabric_studio.discover.search_summary"
                    } else {
                        "fabric_studio.discover.search_summary_partial"
                    },
                    &[("count", count.as_str()), ("time", read.as_str())],
                );
                let hits = result.hits.clone();
                let picked = panel.picked.clone();
                let rows: Vec<_> = hits
                    .into_iter()
                    .enumerate()
                    .map(|(index, hit)| {
                        let entry = self.picked_from_hit(&hit);
                        let selected = entry.is_some() && entry == picked;
                        let mut detail = vec![item_type_label(&ItemType::from_api(&hit.item_type))];
                        detail.extend(hit.parent.as_ref().map(|p| p.name.clone()));
                        detail.extend(hit.workspace.as_ref().map(|w| w.name.clone()));
                        detail.extend(hit.endorsement.clone());
                        row(
                            "fabric-discover-hit",
                            index,
                            hit_glyph(&hit),
                            hit.name.clone(),
                            detail.join(" · "),
                            selected,
                            move |this, cx| this.pick(entry.clone(), cx),
                            cx,
                        )
                    })
                    .collect();
                div()
                    .flex()
                    .flex_col()
                    .child(line(summary, Theme::text_dim()).px(s(16.0)))
                    .children(rows)
                    .into_any_element()
            }
        };
        div()
            .flex()
            .flex_col()
            .child(bar)
            .child(results)
            .into_any_element()
    }

    fn picked_from_hit(&self, hit: &CatalogHit) -> Option<Picked> {
        let item = hit.item()?;
        let mut facts = Vec::new();
        if hit.entry_type == "Object" {
            facts.push(("fabric_studio.discover.fact_found", hit.name.clone()));
        }
        for (key, value) in [
            ("fabric_studio.discover.fact_description", &hit.description),
            ("fabric_studio.discover.fact_endorsement", &hit.endorsement),
            (
                "fabric_studio.discover.fact_sensitivity",
                &hit.sensitivity_label,
            ),
        ] {
            if let Some(value) = value {
                facts.push((key, value.clone()));
            }
        }
        Some(Picked {
            item,
            workspace: hit
                .workspace
                .as_ref()
                .map(|w| w.name.clone())
                .unwrap_or_default(),
            facts,
        })
    }

    fn pick(&mut self, picked: Option<Picked>, cx: &mut Context<Self>) {
        let panel = &mut self.panels.discover;
        panel.picked = picked;
        panel.connect_problem = None;
        cx.notify();
    }
}

/// A token failure and a service failure are shown the same way.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
fn flatten<T>(result: Result<Result<T, ApiError>, Failure>) -> Load<T> {
    match result {
        Ok(Ok(value)) => Load::Ready(value),
        Ok(Err(e)) => Load::Failed(Failure::Api(e)),
        Err(f) => Load::Failed(f),
    }
}
