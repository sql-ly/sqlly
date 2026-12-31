//! Governance: who reaches an item, what may hold its data back, labels and
//! domains, tenant settings, and SQL audit logs.
//!
//! Each view reads on request and keeps what it could not read next to what
//! it found. Nothing here writes to Fabric.

// The browser build has no live mode, so live reads go unused there.
#![cfg_attr(target_arch = "wasm32", allow(dead_code, unused_imports))]

mod access_view;
mod audit_view;
mod labels_view;
mod settings_view;

use std::collections::{BTreeMap, HashMap};

use gpui_component::checkbox::Checkbox;
use sqlly_core::{CellValue, ResultColumn};
use sqlly_datatable::SqllyDataTable;
use sqlly_fabric::access::AccessFailure;
use sqlly_fabric::endpoint::EndpointLookup;
use sqlly_fabric::governance::audit::{AuditRecord, AuditSettings};
use sqlly_fabric::governance::error_map::ServiceError;
use sqlly_fabric::governance::labels::LabelReport;
use sqlly_fabric::governance::restrictions::{RestrictionReport, SqlProbe};
use sqlly_fabric::governance::security::{ItemReads, ItemSecurity, Layer, item_security};
use sqlly_fabric::governance::sql_grants::SqlAccess;
use sqlly_fabric::governance::tenant::TenantSwitch;
use sqlly_fabric::governance::{Pages, RowSet, sample as demo};

use super::super::*;
use super::PanelQueryResult;

pub(super) const ICON: AppIcon = AppIcon::Security;

/// Tallest a grid here grows before it scrolls, in rows.
const GRID_MAX_ROWS: usize = 14;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum View {
    Access,
    Labels,
    Settings,
    Audit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AuditRange {
    Hour,
    Day,
    Week,
    Month,
}

/// What a query sent to the app is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Asked {
    Grants,
    Members,
    Probe(SqlProbe),
    Audit { limit: usize },
}

/// One item's access, filled in as answers arrive.
struct AccessData {
    reads: ItemReads,
    /// Worked out from `reads` whenever they change.
    security: ItemSecurity,
    restrictions: RestrictionReport,
    /// SQL reads still running.
    waiting: usize,
    /// The grants while the role members are still being read.
    grants: Option<Result<(SqlAccess, bool), String>>,
    members: Option<Result<(SqlAccess, bool), String>>,
    /// Why the SQL endpoint could not be asked at all.
    sql_unavailable: Option<String>,
}

impl AccessData {
    fn new(reads: ItemReads, restrictions: RestrictionReport) -> Self {
        Self {
            security: item_security(&reads),
            reads,
            restrictions,
            waiting: 0,
            grants: None,
            members: None,
            sql_unavailable: None,
        }
    }
}

struct AuditData {
    settings: Load<AuditSettings>,
    records: Load<(Vec<AuditRecord>, bool)>,
    /// The server's own words, or why the query could not be written.
    problem: Option<String>,
    sql: Option<String>,
}

impl Default for AuditData {
    fn default() -> Self {
        Self {
            settings: Load::NotLoaded,
            records: Load::NotLoaded,
            problem: None,
            sql: None,
        }
    }
}

type Grid =
    super::super::grid_cache::GridCache<(u64, u64, String), (Entity<SqllyDataTable>, usize)>;

pub(in crate::fabric_studio) struct PanelState {
    view: View,
    admin: bool,
    filter: Entity<InputState>,
    filter_text: String,
    error_input: Entity<InputState>,
    label_input: Entity<InputState>,
    audit_principal: Entity<InputState>,
    audit_object: Entity<InputState>,
    audit_statement: Entity<InputState>,
    audit_range: AuditRange,
    audit_denied: bool,

    access: Load<AccessData>,
    access_item: Option<ResourceKey>,
    labels: Load<LabelReport>,
    /// Names the user gave to label IDs (lower case), for this account.
    label_names: BTreeMap<String, String>,
    naming: Option<String>,
    switches: Load<Pages<TenantSwitch>>,
    switch_error: Option<ServiceError>,
    explained: Option<Option<ServiceError>>,
    audit: AuditData,
    audit_item: Option<ResourceKey>,

    /// Queries under way; an answer to any other request is dropped.
    asked: HashMap<u64, Asked>,
    next_request: u64,
    /// Bumped with every change to what the grids show.
    rev: u64,
    principals: Grid,
    evidence: Grid,
    items: Grid,
    domains: Grid,
    settings: Grid,
    records: Grid,
    _subscriptions: Vec<Subscription>,
}

impl PanelState {
    pub(super) fn new(window: &mut Window, cx: &mut Context<FabricStudioView>) -> Self {
        let mut input = |key: &'static str| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(crate::localization::input_placeholder(window, cx, key))
            })
        };
        let filter = input("fabric_studio.governance.filter_placeholder");
        let error_input = input("fabric_studio.governance.error_placeholder");
        let label_input = input("fabric_studio.governance.label_name_placeholder");
        let audit_principal = input("fabric_studio.governance.audit_principal_placeholder");
        let audit_object = input("fabric_studio.governance.audit_object_placeholder");
        let audit_statement = input("fabric_studio.governance.audit_statement_placeholder");
        let changed = cx.subscribe(
            &filter,
            |this: &mut FabricStudioView, input, ev: &InputEvent, cx| {
                if let InputEvent::Change = ev {
                    this.panels.governance.filter_text = input.read(cx).value().to_string();
                    cx.notify();
                }
            },
        );
        Self {
            view: View::Access,
            admin: false,
            filter,
            filter_text: String::new(),
            error_input,
            label_input,
            audit_principal,
            audit_object,
            audit_statement,
            audit_range: AuditRange::Day,
            audit_denied: false,
            access: Load::NotLoaded,
            access_item: None,
            labels: Load::NotLoaded,
            label_names: BTreeMap::new(),
            naming: None,
            switches: Load::NotLoaded,
            switch_error: None,
            explained: None,
            audit: AuditData::default(),
            audit_item: None,
            asked: HashMap::new(),
            next_request: 0,
            rev: 0,
            principals: Grid::default(),
            evidence: Grid::default(),
            items: Grid::default(),
            domains: Grid::default(),
            settings: Grid::default(),
            records: Grid::default(),
            _subscriptions: vec![changed],
        }
    }

    /// Drops everything loaded for the previous account or sample.
    pub(super) fn reset(&mut self) {
        self.access = Load::NotLoaded;
        self.access_item = None;
        self.labels = Load::NotLoaded;
        self.label_names.clear();
        self.naming = None;
        self.switches = Load::NotLoaded;
        self.switch_error = None;
        self.explained = None;
        self.audit = AuditData::default();
        self.audit_item = None;
        self.asked.clear();
        self.rev += 1;
    }

    fn ask(&mut self, what: Asked) -> u64 {
        self.next_request += 1;
        self.asked.insert(self.next_request, what);
        self.next_request
    }

    /// Forgets queries of one kind that are still running.
    fn forget(&mut self, audit: bool) {
        self.asked
            .retain(|_, what| matches!(what, Asked::Audit { .. }) != audit);
    }
}

/// The grid held in `cache`, built from `make` when `sig` changed.
fn grid(
    cache: &Grid,
    sig: (u64, u64, String),
    cx: &mut App,
    make: impl FnOnce() -> (Vec<String>, Vec<Vec<String>>),
) -> AnyElement {
    let built = cache.get_or_build(sig, || {
        let (headers, rows) = make();
        let count = rows.len();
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
        crate::tool_dialog::build_result_grid(&set, cx).map(|g| (g, count))
    });
    let Some((table, count)) = built.filter(|(_, count)| *count > 0) else {
        return note(false, t("fabric_studio.governance.no_rows")).into_any_element();
    };
    let height =
        ((count.min(GRID_MAX_ROWS) + 1) as f32) * Theme::row_height() * 1.35 + Theme::scaled(12.0);
    div()
        .mx(s(16.0))
        .h(px(height))
        .border_1()
        .border_color(Theme::border())
        .rounded(s(4.0))
        .overflow_hidden()
        .child(table)
        .into_any_element()
}

/// A muted line with an information or warning glyph.
fn note(warning: bool, text: String) -> Div {
    let glyph = if warning {
        Icon::new(IconName::TriangleAlert).text_color(Theme::warning())
    } else {
        icon(AppIcon::Info, Theme::text_dim())
    };
    div()
        .flex()
        .flex_row()
        .items_start()
        .gap(s(6.0))
        .px(s(16.0))
        .py(s(3.0))
        .child(div().flex_none().pt(s(2.0)).child(glyph))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .whitespace_normal()
                .text_color(if warning {
                    Theme::text()
                } else {
                    Theme::text_dim()
                })
                .child(text),
        )
}

fn heading(text: String) -> Div {
    div()
        .px(s(16.0))
        .pt(s(16.0))
        .pb(s(6.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(Theme::text())
        .child(text)
}

/// The code and request ID of a refused read, or its message without them.
fn failure_words(f: &AccessFailure) -> String {
    match (&f.code, &f.request_id) {
        (Some(code), Some(id)) => tf(
            "fabric_studio.access.failure_code_request",
            &[("code", code.as_str()), ("request_id", id.as_str())],
        ),
        (Some(code), None) => code.clone(),
        (None, _) => f.message.clone(),
    }
}

fn observed(source: FactSource, at: DateTime<Utc>) -> Div {
    let source = t(match source {
        FactSource::SampleData => "fabric_studio.access.source_sample",
        _ => "fabric_studio.access.source_rest",
    });
    div()
        .px(s(16.0))
        .pt(s(10.0))
        .pb(s(4.0))
        .text_size(px(Theme::font_size_ratio(0.88)))
        .text_color(Theme::text_dim())
        .child(tf(
            "fabric_studio.access.observed_line",
            &[("source", source.as_str()), ("observed", utc(at).as_str())],
        ))
}

impl FabricStudioView {
    pub(super) fn render_governance(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let view = self.panels.governance.view;
        let body = match view {
            View::Access => self.render_item_access(cx),
            View::Labels => self.render_labels(cx),
            View::Settings => self.render_settings(cx),
            View::Audit => self.render_audit(cx),
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(self.governance_header(view, cx))
            .child(
                div()
                    .id("fabric-governance-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .pb(s(16.0))
                    .child(body),
            )
            .into_any_element()
    }

    fn governance_header(&self, view: View, cx: &mut Context<Self>) -> Div {
        let panel = &self.panels.governance;
        let this = cx.entity();
        let mut header = self
            .section_header(Section::Governance, cx)
            .child(segmented_control(
                "fabric-governance-view",
                [
                    (View::Access, t("fabric_studio.governance.view_access")),
                    (View::Labels, t("fabric_studio.governance.view_labels")),
                    (View::Settings, t("fabric_studio.governance.view_settings")),
                    (View::Audit, t("fabric_studio.governance.view_audit")),
                ],
                view,
                move |v, window, app| {
                    this.update(app, |this, cx| {
                        let panel = &mut this.panels.governance;
                        panel.view = v;
                        // A filter typed for one list says nothing about
                        // the next.
                        panel.filter_text.clear();
                        let filter = panel.filter.clone();
                        filter.update(cx, |input, cx| input.set_value("", window, cx));
                        cx.notify();
                    })
                },
            ));
        if matches!(view, View::Access | View::Audit) {
            header = header.child(
                div().w(s(260.0)).child(
                    Select::new(&self.item_picker)
                        .small()
                        .menu_width(s(360.0))
                        .search_placeholder(item_search_placeholder()),
                ),
            );
        }
        header = header.child(div().flex_1());
        if matches!(view, View::Access | View::Labels) {
            let this = cx.entity();
            header = header.child(
                Checkbox::new("fabric-governance-admin")
                    .checked(panel.admin)
                    .label(t("fabric_studio.access.admin_toggle"))
                    .tooltip(t("fabric_studio.governance.admin_tooltip"))
                    .on_click(move |checked: &bool, _w, app| {
                        this.update(app, |this, cx| {
                            this.panels.governance.admin = *checked;
                            cx.notify();
                        })
                    }),
            );
        }
        let (label, busy) = match view {
            View::Access => (
                "fabric_studio.governance.check_access",
                panel.access.is_loading(),
            ),
            View::Labels => (
                "fabric_studio.governance.load_button",
                panel.labels.is_loading(),
            ),
            View::Settings => (
                "fabric_studio.governance.load_button",
                panel.switches.is_loading(),
            ),
            View::Audit => (
                "fabric_studio.governance.read_audit",
                panel.audit.records.is_loading(),
            ),
        };
        let needs_item = matches!(view, View::Access | View::Audit);
        header.child(primary_button(
            Button::new("fabric-governance-load")
                .small()
                .label(t(label))
                .on_click(cx.listener(|this, _, _, cx| this.reload_governance(cx))),
            busy || (needs_item && self.state.selected.is_none())
                || matches!(self.state.mode, Mode::Idle),
        ))
    }

    /// The list filter, and how much of the list it shows is up to the view.
    fn governance_filter(&self) -> Div {
        div().px(s(16.0)).py(s(8.0)).w(s(360.0)).child(
            Input::new(&self.panels.governance.filter)
                .small()
                .cleanable(true),
        )
    }

    fn governance_sig(&self) -> (u64, u64, String) {
        let panel = &self.panels.governance;
        (
            panel.rev,
            crate::localization::chrome_revision(),
            panel.filter_text.trim().to_lowercase(),
        )
    }

    fn governance_empty(&self, loading: bool, title: &str, body: &str) -> AnyElement {
        if loading {
            let progress = self.panels.progress(Section::Governance);
            return self.render_pane_empty(
                t("fabric_studio.governance.loading_title"),
                progress.map_or_else(String::new, |(done, total)| {
                    tf(
                        "fabric_studio.governance.progress",
                        &[
                            ("done", done.to_string().as_str()),
                            ("total", total.to_string().as_str()),
                        ],
                    )
                }),
            );
        }
        self.render_pane_empty(t(title), t(body))
    }

    /// Reads whatever the view on show needs.
    pub(super) fn reload_governance(&mut self, cx: &mut Context<Self>) {
        match self.panels.governance.view {
            View::Access => self.check_item_access(cx),
            View::Labels => self.load_label_report(cx),
            View::Settings => self.load_switches(cx),
            View::Audit => self.read_audit(cx),
        }
        cx.notify();
    }

    /// Asks the app to run `sql` on `conn` and to hand the answer back here.
    fn ask_sql(
        &mut self,
        what: Asked,
        conn: &endpoint::EndpointConnection,
        sql: String,
        row_cap: usize,
        cx: &mut Context<Self>,
    ) {
        let request = self.panels.governance.ask(what);
        cx.emit(FabricStudioEvent::RunPanelQuery {
            section: Section::Governance,
            request,
            generation: self.generation,
            conn: conn.clone(),
            sql,
            row_cap,
        });
    }

    pub(super) fn apply_governance_query(
        &mut self,
        request: u64,
        result: PanelQueryResult,
        _cx: &mut Context<Self>,
    ) {
        let Some(what) = self.panels.governance.asked.remove(&request) else {
            return;
        };
        let reply = result.map(crate::app::fabric_restrictions::row_set);
        match what {
            Asked::Audit { limit } => self.apply_audit(limit, reply),
            _ => self.apply_access_reply(what, reply),
        }
        self.panels.governance.rev += 1;
    }

    /// Shows what an error says about its cause, in the settings view.
    fn explain_error(&mut self, error: Option<ServiceError>, cx: &mut Context<Self>) {
        let panel = &mut self.panels.governance;
        panel.explained = Some(error);
        panel.view = View::Settings;
        cx.notify();
    }
}
