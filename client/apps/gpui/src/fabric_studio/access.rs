//! Access and connections section: who holds which workspace role, the
//! OneLake data access roles on lakehouses, item shares behind the Admin
//! APIs switch, and the connections and gateways the identity can see with
//! the items whose definitions name them. Read-only and loaded on request.

use std::collections::HashMap;

use chrono::Utc;
use gpui::{
    AnyElement, Context, Div, Entity, Focusable, FontWeight, IntoElement, ParentElement, Styled,
    Subscription, Window, div, prelude::*, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::{Disableable as _, Icon, IconName, Sizable as _};
use sqlly_core::{CellValue, ResultColumn};
use sqlly_datatable::SqllyDataTable;
use sqlly_fabric::FactSource;
use sqlly_fabric::access::{
    AccessFailure, AccessReport, AdminShares, Fetched, MatrixCell, PrincipalType, WorkspaceRole,
};
use sqlly_fabric::access_export::{export_access, export_connections};
use sqlly_fabric::connections::{
    Connection, ConnectionUse, ConnectionsReport, ConnectivityGroup, UsageCoverage,
};
use sqlly_fabric::export::ExportFormat;
use sqlly_fabric::{ListingFailure, ResourceKey};

use super::access_state::{AccessView, AdminToggle, connection_uses};
use super::state::{Load, Section};
use super::{FabricStudioView, RetryTarget, icon, mono, s, utc};
use crate::icon_catalog::AppIcon;
use crate::localization::{format as tf, text as t};
use crate::segmented::segmented_control;
use crate::theme::Theme;

/// Tallest a grid in this section grows before it scrolls, in rows.
const GRID_MAX_ROWS: usize = 12;

/// Widgets of the section, made on first render (they need the window).
#[derive(Default)]
pub struct AccessUi {
    filter: Option<Entity<InputState>>,
    /// Grid per slot, kept with the headers and rows it was built from: a
    /// grid whose text did not change keeps its scroll position and sort
    /// when another input of the section did.
    grids: HashMap<&'static str, GridSlot>,
    /// What the grids and `uses` were last worked out from. They are
    /// worked out again only when this changes, never per frame.
    sig: Option<AccessSig>,
    /// Which loaded definitions name each connection, with how many
    /// definitions were checked: found once per `sig`, since it searches
    /// the text of every loaded definition.
    uses: Option<(Vec<ConnectionUse>, UsageCoverage)>,
    subscriptions: Vec<Subscription>,
}

impl AccessUi {
    pub(super) fn is_filter_focused(&self, window: &Window, cx: &gpui::App) -> bool {
        self.filter
            .as_ref()
            .is_some_and(|f| f.read(cx).focus_handle(cx).is_focused(window))
    }

    pub(super) fn focus_filter(&self, window: &mut Window, cx: &mut gpui::App) -> bool {
        let Some(f) = &self.filter else {
            return false;
        };
        f.update(cx, |input, cx| input.focus(window, cx));
        true
    }
}

/// Everything the section's grids are built from: the view's load
/// generation, the access reports and filter, the inventory (item and
/// workspace names), the loaded definitions ("Used by"), which half is on
/// show and the language.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct AccessSig {
    generation: u64,
    access_rev: u64,
    inv_rev: u64,
    defs_rev: u64,
    view: AccessView,
    language: u64,
}

/// A grid and the `(headers, rows)` it shows.
type GridSlot =
    super::grid_cache::GridCache<(Vec<String>, Vec<Vec<String>>), Entity<SqllyDataTable>>;

/// Plain rows of one grid; every cell is display text.
struct Table {
    headers: Vec<String>,
    rows: Vec<Vec<String>>,
}

impl Table {
    fn new(header_keys: &[&str]) -> Self {
        Self {
            headers: header_keys.iter().map(|k| t(k)).collect(),
            rows: Vec::new(),
        }
    }
}

fn role_word(role: &WorkspaceRole) -> String {
    match role {
        WorkspaceRole::Admin => t("fabric_studio.access.role_admin"),
        WorkspaceRole::Member => t("fabric_studio.access.role_member"),
        WorkspaceRole::Contributor => t("fabric_studio.access.role_contributor"),
        WorkspaceRole::Viewer => t("fabric_studio.access.role_viewer"),
        WorkspaceRole::Other(raw) => raw.clone(),
    }
}

fn principal_type_word(p: &PrincipalType) -> String {
    match p {
        PrincipalType::User => t("fabric_studio.access.principal_user"),
        PrincipalType::Group => t("fabric_studio.access.principal_group"),
        PrincipalType::ServicePrincipal => t("fabric_studio.access.principal_service_principal"),
        PrincipalType::ServicePrincipalProfile => {
            t("fabric_studio.access.principal_service_principal_profile")
        }
        PrincipalType::EntireTenant => t("fabric_studio.access.principal_entire_tenant"),
        PrincipalType::Other(raw) => raw.clone(),
    }
}

fn principal_name(p: &sqlly_fabric::access::Principal) -> String {
    match (&p.display_name, &p.principal_type) {
        (Some(n), _) => n.clone(),
        (None, PrincipalType::EntireTenant) => t("fabric_studio.access.entire_tenant_name"),
        (None, _) => t("fabric_studio.access.name_not_reported"),
    }
}

fn cell_word(c: &MatrixCell) -> String {
    match c {
        MatrixCell::Role(r) => role_word(r),
        MatrixCell::NoRole => String::new(),
        MatrixCell::Incomplete => t("fabric_studio.access.cell_incomplete"),
        MatrixCell::NoPermission => t("fabric_studio.access.cell_no_permission"),
        MatrixCell::NotChecked => t("fabric_studio.access.cell_not_checked"),
    }
}

/// Short code and request ID of a failure, for a muted line.
fn failure_codes(f: &AccessFailure) -> String {
    match (&f.code, &f.request_id) {
        (Some(code), Some(id)) => tf(
            "fabric_studio.access.failure_code_request",
            &[("code", code.as_str()), ("request_id", id.as_str())],
        ),
        (Some(code), None) => code.clone(),
        (None, Some(id)) => tf(
            "fabric_studio.access.failure_request_only",
            &[("request_id", id.as_str())],
        ),
        (None, None) => String::new(),
    }
}

fn failure_sentence(f: &AccessFailure) -> String {
    t(match f.kind {
        ListingFailure::NoAccess => "fabric_studio.access.failure_no_access",
        ListingFailure::SignInExpired => "fabric_studio.access.failure_sign_in",
        ListingFailure::NotFound => "fabric_studio.access.failure_not_found",
        ListingFailure::Throttled => "fabric_studio.access.failure_throttled",
        ListingFailure::Other => "fabric_studio.access.failure_other",
    })
}

fn connectivity_word(c: &Connection) -> String {
    match c.connectivity_group() {
        ConnectivityGroup::Cloud => t("fabric_studio.access.connectivity_cloud"),
        ConnectivityGroup::OnPremisesGateway => t("fabric_studio.access.connectivity_on_premises"),
        ConnectivityGroup::VirtualNetwork => t("fabric_studio.access.connectivity_vnet"),
        ConnectivityGroup::Other if c.connectivity.is_empty() => {
            t("fabric_studio.access.value_not_reported")
        }
        ConnectivityGroup::Other => c.connectivity.clone(),
    }
}

fn or_not_reported(v: Option<&str>) -> String {
    v.map_or_else(
        || t("fabric_studio.access.value_not_reported"),
        str::to_string,
    )
}

fn source_word(source: FactSource) -> String {
    t(match source {
        FactSource::SampleData => "fabric_studio.access.source_sample",
        _ => "fabric_studio.access.source_rest",
    })
}

impl FabricStudioView {
    // ---- state sync (needs the window) -------------------------------------

    pub(super) fn sync_access(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.access_ui.filter.is_none() {
            let input = cx.new(|cx| {
                InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                    window,
                    cx,
                    "fabric_studio.access.filter_placeholder",
                ))
            });
            let sub = cx.subscribe_in(
                &input,
                window,
                |this: &mut Self, input, ev: &InputEvent, _w, cx| {
                    if let InputEvent::Change = ev {
                        this.state
                            .access
                            .set_filter(input.read(cx).value().to_string());
                        cx.notify();
                    }
                },
            );
            self.access_ui.subscriptions.push(sub);
            self.access_ui.filter = Some(input);
        }
        if self.state.section != Section::Access {
            return;
        }
        let sig = self.access_sig();
        if self.access_ui.sig == Some(sig) {
            return;
        }
        self.access_ui.sig = Some(sig);
        self.access_ui.uses = connection_uses(&self.state);
        let tables: Vec<(&'static str, Option<Table>)> = match self.state.access.view {
            AccessView::Workspaces => vec![
                ("matrix", self.matrix_table()),
                ("onelake", self.onelake_table()),
                ("shares", self.shares_table()),
            ],
            AccessView::Connections => vec![
                ("connections", self.connections_table()),
                ("gateways", self.gateways_table()),
            ],
        };
        for (slot, table) in tables {
            let Some(table) = table else {
                self.access_ui.grids.remove(slot);
                continue;
            };
            let slot = self.access_ui.grids.entry(slot).or_default();
            let signature = (table.headers, table.rows);
            slot.get_or_build(signature.clone(), || {
                let (headers, rows) = signature;
                let set = crate::tool_dialog::ToolQuerySet {
                    columns: headers
                        .into_iter()
                        .map(|name| ResultColumn {
                            name,
                            data_type: "nvarchar".to_string(),
                            nullable: false,
                        })
                        .collect(),
                    rows: rows
                        .into_iter()
                        .map(|r| r.into_iter().map(CellValue::String).collect())
                        .collect(),
                };
                crate::tool_dialog::build_result_grid(&set, cx)
            });
        }
    }

    fn access_sig(&self) -> AccessSig {
        AccessSig {
            generation: self.generation,
            access_rev: self.state.access.rev,
            inv_rev: self.state.inv_rev,
            defs_rev: self.state.defs_rev,
            view: self.state.access.view,
            language: crate::localization::chrome_revision(),
        }
    }

    /// "Used by" as of the last [`Self::sync_access`].
    fn connection_uses(&self) -> Option<&(Vec<ConnectionUse>, UsageCoverage)> {
        self.access_ui.uses.as_ref()
    }

    fn matrix_table(&self) -> Option<Table> {
        let m = self.state.access.matrix()?;
        if m.rows.is_empty() {
            return None;
        }
        let mut table = Table::new(&[
            "fabric_studio.access.col_principal",
            "fabric_studio.access.col_principal_type",
            "fabric_studio.access.col_principal_detail",
        ]);
        table
            .headers
            .extend(m.columns.iter().map(|(_, name)| name.clone()));
        table.rows = m
            .rows
            .iter()
            .map(|row| {
                let p = &row.principal;
                let mut cells = vec![
                    principal_name(p),
                    principal_type_word(&p.principal_type),
                    p.detail().unwrap_or(&p.id).to_string(),
                ];
                cells.extend(row.cells.iter().map(cell_word));
                cells
            })
            .collect();
        Some(table)
    }

    fn onelake_table(&self) -> Option<Table> {
        let report = self.state.access.report.ready()?;
        if report.onelake.is_empty() {
            return None;
        }
        let mut table = Table::new(&[
            "fabric_studio.access.col_lakehouse",
            "fabric_studio.access.col_workspace",
            "fabric_studio.access.col_data_role",
            "fabric_studio.access.col_paths",
            "fabric_studio.access.col_members",
            "fabric_studio.access.col_limits",
        ]);
        for lh in &report.onelake {
            let ws = self.workspace_name(report, &lh.item.workspace_id);
            match &lh.roles {
                Fetched::Ready { value, .. } if value.is_empty() => table.rows.push(vec![
                    lh.item_name.clone(),
                    ws,
                    t("fabric_studio.access.no_data_roles"),
                    String::new(),
                    String::new(),
                    String::new(),
                ]),
                Fetched::Ready { value, .. } => {
                    for role in value {
                        let members: Vec<String> = role
                            .entra_members
                            .iter()
                            .map(|id| report.principal_name(id).unwrap_or(id).to_string())
                            .chain(role.item_members.iter().map(|m| {
                                tf(
                                    "fabric_studio.access.item_permission_member",
                                    &[("permissions", m.item_access.join(", ").as_str())],
                                )
                            }))
                            .collect();
                        let mut grants = role.paths.join(", ");
                        if !role.actions.is_empty() {
                            grants = tf(
                                "fabric_studio.access.paths_with_actions",
                                &[
                                    ("paths", grants.as_str()),
                                    ("actions", role.actions.join(", ").as_str()),
                                ],
                            );
                        }
                        table.rows.push(vec![
                            lh.item_name.clone(),
                            ws.clone(),
                            role.name.clone(),
                            grants,
                            members.join(", "),
                            if role.constrained {
                                t("fabric_studio.access.limits_rows_columns")
                            } else {
                                String::new()
                            },
                        ]);
                    }
                }
                Fetched::Failed(f) => table.rows.push(vec![
                    lh.item_name.clone(),
                    ws,
                    t("fabric_studio.access.not_read"),
                    failure_sentence(f),
                    failure_codes(f),
                    String::new(),
                ]),
                Fetched::NotChecked => table.rows.push(vec![
                    lh.item_name.clone(),
                    ws,
                    t("fabric_studio.access.cell_not_checked"),
                    String::new(),
                    String::new(),
                    String::new(),
                ]),
            }
        }
        Some(table)
    }

    fn shares_table(&self) -> Option<Table> {
        let AdminShares::Read { items, .. } = &self.state.access.report.ready()?.shares else {
            return None;
        };
        let mut table = Table::new(&[
            "fabric_studio.access.col_item",
            "fabric_studio.access.col_item_type",
            "fabric_studio.access.col_principal",
            "fabric_studio.access.col_principal_type",
            "fabric_studio.access.col_permissions",
        ]);
        for item in items {
            let kind = super::item_type_label(&item.item_type);
            match &item.shares {
                Fetched::Ready { value, .. } if value.is_empty() => table.rows.push(vec![
                    item.item_name.clone(),
                    kind,
                    t("fabric_studio.access.no_shares"),
                    String::new(),
                    String::new(),
                ]),
                Fetched::Ready { value, .. } => {
                    for share in value {
                        let mut perms = share.permissions.clone();
                        perms.extend(share.additional_permissions.iter().cloned());
                        table.rows.push(vec![
                            item.item_name.clone(),
                            kind.clone(),
                            principal_name(&share.principal),
                            principal_type_word(&share.principal.principal_type),
                            perms.join(", "),
                        ]);
                    }
                }
                Fetched::Failed(f) => table.rows.push(vec![
                    item.item_name.clone(),
                    kind,
                    t("fabric_studio.access.not_read"),
                    failure_sentence(f),
                    failure_codes(f),
                ]),
                Fetched::NotChecked => table.rows.push(vec![
                    item.item_name.clone(),
                    kind,
                    t("fabric_studio.access.cell_not_checked"),
                    String::new(),
                    String::new(),
                ]),
            }
        }
        Some(table)
    }

    fn connections_table(&self) -> Option<Table> {
        let report = self.state.access.connections.ready()?;
        let connections = report.connections.ready()?;
        if connections.is_empty() {
            return None;
        }
        let no_uses = Vec::new();
        let uses = self.connection_uses().map_or(&no_uses, |(u, _)| u);
        let mut table = Table::new(&[
            "fabric_studio.access.col_connection",
            "fabric_studio.access.col_connection_type",
            "fabric_studio.access.col_connectivity",
            "fabric_studio.access.col_gateway",
            "fabric_studio.access.col_credential_type",
            "fabric_studio.access.col_privacy_level",
            "fabric_studio.access.col_used_by",
            "fabric_studio.access.col_id",
        ]);
        let mut sorted: Vec<&Connection> = connections.iter().collect();
        sorted.sort_by_cached_key(|c| c.display_name.clone().unwrap_or_default().to_lowercase());
        for c in sorted {
            let users: Vec<String> = uses
                .iter()
                .filter(|u| u.connection_id == c.id)
                .map(|u| self.item_name(&u.item))
                .collect();
            table.rows.push(vec![
                or_not_reported(c.display_name.as_deref()),
                or_not_reported(c.connection_type.as_deref()),
                connectivity_word(c),
                self.gateway_word(report, c),
                or_not_reported(c.credential_type.as_deref()),
                or_not_reported(c.privacy_level.as_deref()),
                if users.is_empty() {
                    t("fabric_studio.access.used_by_none_found")
                } else {
                    users.join(", ")
                },
                c.id.clone(),
            ]);
        }
        Some(table)
    }

    fn gateway_word(&self, report: &ConnectionsReport, c: &Connection) -> String {
        if !c.uses_gateway() {
            return t("fabric_studio.access.gateway_none_cloud");
        }
        match c.gateway_id.as_deref() {
            None => t("fabric_studio.access.value_not_reported"),
            Some(id) => report
                .gateway(id)
                .map(|g| g.display_name.clone().unwrap_or_else(|| g.id.clone()))
                .unwrap_or_else(|| id.to_string()),
        }
    }

    fn gateways_table(&self) -> Option<Table> {
        let gateways = self.state.access.connections.ready()?.gateways.ready()?;
        if gateways.is_empty() {
            return None;
        }
        let mut table = Table::new(&[
            "fabric_studio.access.col_gateway_name",
            "fabric_studio.access.col_gateway_type",
            "fabric_studio.access.col_version",
            "fabric_studio.access.col_members_count",
            "fabric_studio.access.col_virtual_network",
            "fabric_studio.access.col_id",
        ]);
        for g in gateways {
            table.rows.push(vec![
                g.display_name
                    .clone()
                    .unwrap_or_else(|| t("fabric_studio.access.gateway_personal_name")),
                g.gateway_type.clone(),
                or_not_reported(g.version.as_deref()),
                g.member_count.map_or_else(
                    || t("fabric_studio.access.value_not_reported"),
                    |n| n.to_string(),
                ),
                g.virtual_network.clone().unwrap_or_default(),
                g.id.clone(),
            ]);
        }
        Some(table)
    }

    fn workspace_name(&self, report: &AccessReport, id: &str) -> String {
        report
            .workspaces
            .iter()
            .find(|w| w.workspace_id == id)
            .map(|w| w.workspace_name.clone())
            .unwrap_or_else(|| id.to_string())
    }

    // ---- actions -----------------------------------------------------------

    fn set_access_view(&mut self, view: AccessView, cx: &mut Context<Self>) {
        self.state.access.view = view;
        self.notice = None;
        cx.notify();
    }

    fn toggle_admin(&mut self, on: bool, cx: &mut Context<Self>) {
        let sample = self.state.is_sample();
        if self.state.access.set_admin(on, sample, Utc::now()) == AdminToggle::ReloadLive {
            self.load_access(cx);
        }
        cx.notify();
    }

    fn copy_access(&mut self, format: ExportFormat, cx: &mut Context<Self>) {
        match self.state.access.view {
            AccessView::Workspaces => {
                if let Some(report) = self.state.access.report.ready() {
                    let text = export_access(report, format);
                    self.copy(text, "fabric_studio.notices.access_copied", cx);
                }
            }
            AccessView::Connections => {
                let Some(report) = self.state.access.connections.ready() else {
                    return;
                };
                // Found afresh: a copy may be asked for before the next
                // render brought the kept list up to date.
                let (uses, coverage) = connection_uses(&self.state).unwrap_or((
                    Vec::new(),
                    UsageCoverage {
                        checked: 0,
                        total: 0,
                    },
                ));
                let name_of = |k: &ResourceKey| self.item_name(k);
                let text = export_connections(report, &uses, coverage, &name_of, format);
                self.copy(text, "fabric_studio.notices.connections_copied", cx);
            }
        }
    }

    /// Opens the item's definition, with a way back.
    fn open_user_definition(&mut self, key: ResourceKey, cx: &mut Context<Self>) {
        self.state.select_item(key);
        self.view_definition(cx);
    }

    /// Reads role assignments, data access roles, item shares (when the
    /// Admin APIs switch is on), connections and gateways for the loaded
    /// workspaces. Only on request: nothing is read when the section opens.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn load_access(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.state.mode, super::state::Mode::Live { .. })
            || self.state.access.is_loading()
        {
            return;
        }
        let Some(inventory) = self.state.inventory.ready().cloned() else {
            return;
        };
        let admin = self.state.access.admin_apis;
        self.state.access.set_reports(Load::Loading, Load::Loading);
        cx.notify();
        self.with_token(
            super::Op::Plain,
            cx,
            async move |live, _progress| {
                let client = live.client();
                let now = Utc::now();
                let access = client.load_access(&inventory, admin, now).await;
                let connections = client.load_connections(now).await;
                Ok((access, connections))
            },
            |this, result, _cx| match result {
                Ok(Ok((access, connections))) => this
                    .state
                    .access
                    .set_reports(Load::Ready(access), Load::Ready(connections)),
                Ok(Err(e)) => {
                    let f = super::state::Failure::Api(e);
                    this.state
                        .access
                        .set_reports(Load::Failed(f.clone()), Load::Failed(f));
                }
                Err(f) => this
                    .state
                    .access
                    .set_reports(Load::Failed(f.clone()), Load::Failed(f)),
            },
        );
    }

    #[cfg(target_arch = "wasm32")]
    pub(super) fn load_access(&mut self, cx: &mut Context<Self>) {
        cx.notify();
    }

    // ---- render --------------------------------------------------------------

    pub(super) fn render_access(&self, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let access = &self.state.access;
        let live = matches!(self.state.mode, super::state::Mode::Live { .. });
        let loaded = match access.view {
            AccessView::Workspaces => access.report.ready().is_some(),
            AccessView::Connections => access.connections.ready().is_some(),
        };
        let view = access.view;
        let mut header = self
            .section_header(Section::Access, cx)
            .child(segmented_control(
                "fabric-access-view",
                [
                    (
                        AccessView::Workspaces,
                        t("fabric_studio.access.view_workspaces"),
                    ),
                    (
                        AccessView::Connections,
                        t("fabric_studio.access.view_connections"),
                    ),
                ],
                view,
                {
                    let this = cx.entity();
                    move |v, _w, app| this.update(app, |this, cx| this.set_access_view(v, cx))
                },
            ))
            .child(div().flex_1());
        if view == AccessView::Workspaces {
            let this = cx.entity();
            header = header.child(
                Checkbox::new("fabric-access-admin")
                    .checked(access.admin_apis)
                    .label(t("fabric_studio.access.admin_toggle"))
                    .tooltip(t("fabric_studio.access.admin_toggle_tooltip"))
                    .disabled(access.is_loading())
                    .on_click(move |checked: &bool, _w, app| {
                        this.update(app, |this, cx| this.toggle_admin(*checked, cx))
                    }),
            );
        }
        if live {
            header = header.child(super::primary_button(
                Button::new("fabric-access-load")
                    .small()
                    .label(t(if access.report.ready().is_some() {
                        "fabric_studio.access.reload"
                    } else {
                        "fabric_studio.access.load"
                    }))
                    .on_click(cx.listener(|this, _, _, cx| this.load_access(cx))),
                access.is_loading(),
            ));
        }
        let copy_reason = (!loaded).then(|| t("fabric_studio.access.copy_disabled_reason"));
        for (id, key, format) in [
            (
                "fabric-access-csv",
                "fabric_studio.access.copy_csv",
                ExportFormat::Csv,
            ),
            (
                "fabric-access-md",
                "fabric_studio.access.copy_markdown",
                ExportFormat::Markdown,
            ),
            (
                "fabric-access-json",
                "fabric_studio.access.copy_json",
                ExportFormat::Json,
            ),
        ] {
            let mut b = Button::new(id)
                .small()
                .outline()
                .label(t(key))
                .disabled(!loaded)
                .on_click(cx.listener(move |this, _, _, cx| this.copy_access(format, cx)));
            if let Some(reason) = &copy_reason {
                b = b.tooltip(reason.clone());
            }
            header = header.child(b);
        }

        let body = match view {
            AccessView::Workspaces => self.render_access_workspaces(live, cx),
            AccessView::Connections => self.render_access_connections(live, cx),
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(
                div()
                    .id("fabric-access-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(body),
            )
            .into_any_element()
    }

    fn access_not_loaded(&self, live: bool, loading: bool) -> AnyElement {
        if loading {
            return self.render_pane_empty(
                t("fabric_studio.access.loading_title"),
                t("fabric_studio.access.loading_body"),
            );
        }
        self.render_pane_empty(
            t("fabric_studio.access.not_loaded_title"),
            t(if live {
                "fabric_studio.access.not_loaded_body"
            } else {
                "fabric_studio.access.not_loaded_body_offline"
            }),
        )
    }

    fn render_grid(&self, slot: &'static str) -> Option<Div> {
        let entry = self.access_ui.grids.get(slot)?;
        let grid = entry.grid()?;
        let rows = entry
            .with_signature(|(_, rows)| rows.len())?
            .min(GRID_MAX_ROWS)
            + 1;
        let height = (rows as f32) * Theme::row_height() * 1.35 + Theme::scaled(12.0);
        Some(
            div()
                .mx(s(16.0))
                .h(px(height))
                .border_1()
                .border_color(Theme::border())
                .rounded(s(4.0))
                .overflow_hidden()
                .child(grid),
        )
    }

    fn note_line(&self, glyph: Icon, text: String) -> Div {
        div()
            .flex()
            .flex_row()
            .items_start()
            .gap(s(6.0))
            .px(s(16.0))
            .py(s(4.0))
            .child(div().flex_none().pt(s(2.0)).child(glyph))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .whitespace_normal()
                    .text_color(Theme::text_dim())
                    .child(text),
            )
    }

    fn subheading(&self, title: String, detail: Option<String>) -> Div {
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_baseline()
            .gap(s(8.0))
            .px(s(16.0))
            .pt(s(16.0))
            .pb(s(6.0))
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(Theme::text())
                    .child(title),
            )
            .when_some(detail, |d, text| {
                d.child(div().text_color(Theme::text_dim()).child(text))
            })
    }

    /// One refused read: a warning glyph, what was refused and why, and the
    /// code and request ID with a copy button.
    fn refusal_row(
        &self,
        id: impl Into<gpui::ElementId>,
        what: String,
        f: &AccessFailure,
        cx: &mut Context<Self>,
    ) -> Div {
        let codes = failure_codes(f);
        let request = f.request_id.clone();
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(s(6.0))
            .px(s(16.0))
            .py(s(3.0))
            .child(Icon::new(IconName::TriangleAlert).text_color(Theme::warning()))
            .child(div().text_color(Theme::text()).child(what))
            .child(
                div()
                    .text_color(Theme::text_dim())
                    .child(failure_sentence(f)),
            )
            .when(!codes.is_empty(), |d| {
                d.child(
                    div()
                        .font_family(mono())
                        .text_size(px(Theme::font_size_ratio(0.88)))
                        .text_color(Theme::text_dim())
                        .child(codes),
                )
            })
            .when_some(request, |d, rid| {
                d.child(
                    Button::new(id)
                        .xsmall()
                        .ghost()
                        .icon(Icon::empty().path(AppIcon::Copy.path()))
                        .tooltip(t("fabric_studio.errors.copy_request_id"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.copy(rid.clone(), "fabric_studio.notices.copied", cx)
                        })),
                )
            })
    }

    fn render_access_workspaces(&self, live: bool, cx: &mut Context<Self>) -> AnyElement {
        let access = &self.state.access;
        let report = match &access.report {
            Load::Ready(r) => r,
            Load::Failed(f) => return self.render_failure(f, RetryTarget::Nothing, cx),
            Load::Loading => return self.access_not_loaded(live, true),
            Load::NotLoaded => return self.access_not_loaded(live, false),
        };
        let mut col = div().flex().flex_col().pb(s(16.0));
        col = col.child(
            div()
                .px(s(16.0))
                .pt(s(10.0))
                .pb(s(4.0))
                .text_size(px(Theme::font_size_ratio(0.88)))
                .text_color(Theme::text_dim())
                .child(tf(
                    "fabric_studio.access.observed_line",
                    &[
                        ("source", source_word(report.source).as_str()),
                        ("observed", utc(report.observed_at).as_str()),
                    ],
                )),
        );
        col = col.child(self.note_line(
            icon(AppIcon::Info, Theme::text_dim()),
            t("fabric_studio.access.bypass_note"),
        ));
        let refused: Vec<_> = report.refused().collect();
        if !refused.is_empty() {
            let read = report.workspaces.len() - refused.len();
            col = col.child(self.subheading(
                t("fabric_studio.access.partial_title"),
                Some(tf(
                    "fabric_studio.access.partial_detail",
                    &[
                        ("read", read.to_string().as_str()),
                        ("total", report.workspaces.len().to_string().as_str()),
                    ],
                )),
            ));
            for (ix, (w, f)) in refused.into_iter().enumerate() {
                col = col.child(self.refusal_row(
                    ("fabric-access-refused", ix),
                    tf(
                        "fabric_studio.access.refused_workspace",
                        &[("workspace", w.workspace_name.as_str())],
                    ),
                    f,
                    cx,
                ));
            }
        }
        let skipped = report
            .workspaces
            .iter()
            .filter(|w| matches!(w.roles, Fetched::NotChecked))
            .count();
        if skipped > 0 {
            col = col.child(self.note_line(
                Icon::new(IconName::TriangleAlert).text_color(Theme::warning()),
                tf(
                    "fabric_studio.access.not_checked_workspaces",
                    &[("count", skipped.to_string().as_str())],
                ),
            ));
        }

        col = col.child(self.subheading(t("fabric_studio.access.matrix_title"), None));
        if let Some(filter) = &self.access_ui.filter {
            col = col.child(
                div()
                    .px(s(16.0))
                    .pb(s(8.0))
                    .w(s(360.0))
                    .child(Input::new(filter).small().cleanable(true)),
            );
        }
        col = match self.render_grid("matrix") {
            Some(grid) => col.child(grid),
            None if !access.principal_filter.trim().is_empty() => {
                col.child(self.render_pane_empty(
                    t("fabric_studio.access.no_principal_match_title"),
                    t("fabric_studio.access.no_principal_match_body"),
                ))
            }
            None => col.child(self.render_pane_empty(
                t("fabric_studio.access.no_assignments_title"),
                t("fabric_studio.access.no_assignments_body"),
            )),
        };

        col = col.child(self.render_effective_access_panel(report));

        col = col.child(self.subheading(
            t("fabric_studio.access.onelake_title"),
            Some(tf(
                "fabric_studio.access.onelake_coverage",
                &[
                    ("checked", report.onelake.len().to_string().as_str()),
                    ("total", report.lakehouses_total.to_string().as_str()),
                ],
            )),
        ));
        col = col.child(self.note_line(
            icon(AppIcon::Info, Theme::text_dim()),
            t("fabric_studio.access.onelake_preview_note"),
        ));
        col =
            match self.render_grid("onelake") {
                Some(grid) => col.child(grid),
                None => col.child(self.render_pane_empty(
                    t("fabric_studio.access.no_lakehouses_title"),
                    String::new(),
                )),
            };

        col = col.child(self.subheading(t("fabric_studio.access.shares_title"), None));
        col = match &report.shares {
            AdminShares::Off => col.child(self.note_line(
                icon(AppIcon::Lock, Theme::text_dim()),
                t("fabric_studio.access.shares_off"),
            )),
            AdminShares::Denied(f) => col
                .child(self.refusal_row(
                    "fabric-access-admin-denied",
                    t("fabric_studio.access.shares_denied"),
                    f,
                    cx,
                ))
                .child(self.note_line(
                    icon(AppIcon::Info, Theme::text_dim()),
                    t("fabric_studio.access.shares_denied_hint"),
                )),
            AdminShares::Read { items, total_items } => {
                let col = col.child(self.note_line(
                    icon(AppIcon::Info, Theme::text_dim()),
                    tf(
                        "fabric_studio.access.shares_coverage",
                        &[
                            ("checked", items.len().to_string().as_str()),
                            ("total", total_items.to_string().as_str()),
                        ],
                    ),
                ));
                match self.render_grid("shares") {
                    Some(grid) => col.child(grid),
                    None => col.child(self.render_pane_empty(
                        t("fabric_studio.access.no_items_title"),
                        String::new(),
                    )),
                }
            }
        };
        col.into_any_element()
    }

    fn render_access_connections(&self, live: bool, cx: &mut Context<Self>) -> AnyElement {
        let report = match &self.state.access.connections {
            Load::Ready(r) => r,
            Load::Failed(f) => return self.render_failure(f, RetryTarget::Nothing, cx),
            Load::Loading => return self.access_not_loaded(live, true),
            Load::NotLoaded => return self.access_not_loaded(live, false),
        };
        let mut col = div().flex().flex_col().pb(s(16.0));
        col = col.child(
            div()
                .px(s(16.0))
                .pt(s(10.0))
                .pb(s(4.0))
                .text_size(px(Theme::font_size_ratio(0.88)))
                .text_color(Theme::text_dim())
                .child(tf(
                    "fabric_studio.access.observed_line",
                    &[
                        ("source", source_word(report.source).as_str()),
                        ("observed", utc(report.observed_at).as_str()),
                    ],
                )),
        );
        col = col.child(self.note_line(
            icon(AppIcon::Lock, Theme::text_dim()),
            t("fabric_studio.access.no_secrets_note"),
        ));

        col = col.child(self.subheading(t("fabric_studio.access.connections_title"), None));
        if let Some(f) = report.connections.failure() {
            col = col.child(self.refusal_row(
                "fabric-access-conn-failed",
                t("fabric_studio.access.connections_not_read"),
                f,
                cx,
            ));
        } else {
            if let Some((_, coverage)) = self.connection_uses() {
                col = col.child(self.note_line(
                    icon(AppIcon::Info, Theme::text_dim()),
                    tf(
                        "fabric_studio.access.used_by_coverage",
                        &[
                            ("checked", coverage.checked.to_string().as_str()),
                            ("total", coverage.total.to_string().as_str()),
                        ],
                    ),
                ));
            }
            if matches!(
                report.connections,
                Fetched::Ready {
                    complete: false,
                    ..
                }
            ) {
                col = col.child(self.note_line(
                    Icon::new(IconName::TriangleAlert).text_color(Theme::warning()),
                    t("fabric_studio.access.connections_partial"),
                ));
            }
            col = match self.render_grid("connections") {
                Some(grid) => col.child(grid),
                None => col.child(self.render_pane_empty(
                    t("fabric_studio.access.no_connections_title"),
                    t("fabric_studio.access.no_connections_body"),
                )),
            };
            col = col.child(self.render_used_by(report, cx));
        }

        col = col.child(self.subheading(t("fabric_studio.access.gateways_title"), None));
        if let Some(f) = report.gateways.failure() {
            col = col.child(self.refusal_row(
                "fabric-access-gw-failed",
                t("fabric_studio.access.gateways_not_read"),
                f,
                cx,
            ));
        } else {
            col =
                match self.render_grid("gateways") {
                    Some(grid) => col.child(grid),
                    None => col.child(self.render_pane_empty(
                        t("fabric_studio.access.no_gateways_title"),
                        String::new(),
                    )),
                };
        }
        col.into_any_element()
    }

    /// "Used by" links: each item whose definition names a connection's ID,
    /// opening that definition.
    fn render_used_by(&self, report: &ConnectionsReport, cx: &mut Context<Self>) -> Div {
        let no_uses = Vec::new();
        let uses = self.connection_uses().map_or(&no_uses, |(u, _)| u);
        let mut col = div().flex().flex_col().px(s(16.0)).pt(s(8.0)).gap(s(2.0));
        if uses.is_empty() {
            return col;
        }
        col = col.child(
            div()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(Theme::text())
                .child(t("fabric_studio.access.used_by_title")),
        );
        let no_connections = Vec::new();
        let connections = report.connections.ready().unwrap_or(&no_connections);
        for (ix, u) in uses.iter().enumerate() {
            let conn_name = connections
                .iter()
                .find(|c| c.id == u.connection_id)
                .and_then(|c| c.display_name.clone())
                .unwrap_or_else(|| u.connection_id.clone());
            let key = u.item.clone();
            col = col.child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(s(6.0))
                    .child(div().text_color(Theme::text()).child(conn_name))
                    .child(div().text_color(Theme::text_dim()).child("\u{2192}"))
                    .child(
                        Button::new(("fabric-access-used-by", ix))
                            .xsmall()
                            .ghost()
                            .label(self.item_name(&u.item))
                            .tooltip(t("fabric_studio.access.used_by_open_tooltip"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.open_user_definition(key.clone(), cx)
                            })),
                    )
                    .child(
                        div()
                            .text_color(Theme::text_dim())
                            .child(t("fabric_studio.access.evidence_id_in_definition")),
                    )
                    .child(
                        div()
                            .font_family(mono())
                            .text_size(px(Theme::font_size_ratio(0.88)))
                            .text_color(Theme::text_dim())
                            .child(u.part_path.clone()),
                    ),
            );
        }
        col
    }
}
