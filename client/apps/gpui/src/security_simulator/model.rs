use sqlly_core::{CellValue, DatabaseType, DisplayMessage, ResultColumn};
use sqlly_services::security_simulator::{
    AccessRequest, CapabilitySet, ComparisonReport, DataOutcome, Decision, DecisionCache, Evidence,
    ExecutionContextTransition, ExportOptions, ExportedSecurityReport, FindingSuppression, Grant,
    GrantPath, HypotheticalChange, MembershipOptions, NativeAction, NativeId, PolicyLabResult,
    PolicyLabScenario, PrerequisiteStatus, Principal, PrincipalKind, ProbeExecutionResult,
    QueryAuthorizationReport, ReportFormat, RequiredPrivilege, Resource, RiskFinding,
    SecuritySnapshot, SessionContext, adapter_for, apply_hypothetical_overlay,
    build_standard_tenant_scenarios, compare_principals, compare_snapshots, demo_snapshot_for,
    evaluate_risk_findings, export_results_csv, export_security_review, import_scenarios_csv,
    import_scenarios_json, inspect_query_authorization, is_snapshot_stale, run_policy_lab_scenario,
};

use super::labels::{
    data_outcome_label, effect_label, evidence_category_label, outcome_label, principal_kind_label,
    resource_kind_label, sim_text,
};
use crate::localization;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SimSection {
    #[default]
    Dashboard,
    Identities,
    Matrix,
    Explain,
    WhatIf,
    PolicyLab,
    QueryInspector,
}

impl SimSection {
    pub const ALL: [SimSection; 7] = [
        Self::Dashboard,
        Self::Identities,
        Self::Matrix,
        Self::Explain,
        Self::WhatIf,
        Self::PolicyLab,
        Self::QueryInspector,
    ];

    pub fn next(self) -> Self {
        let idx = Self::ALL.iter().position(|s| *s == self).unwrap_or(0);
        Self::ALL[(idx + 1) % Self::ALL.len()]
    }

    pub fn prev(self) -> Self {
        let idx = Self::ALL.iter().position(|s| *s == self).unwrap_or(0);
        Self::ALL[(idx + Self::ALL.len() - 1) % Self::ALL.len()]
    }

    pub fn label_key(self) -> &'static str {
        match self {
            Self::Dashboard => "security_simulator.nav.dashboard",
            Self::Identities => "security_simulator.nav.identities",
            Self::Matrix => "security_simulator.nav.matrix",
            Self::Explain => "security_simulator.nav.explain",
            Self::WhatIf => "security_simulator.nav.what_if",
            Self::PolicyLab => "security_simulator.nav.policy_lab",
            Self::QueryInspector => "security_simulator.nav.query_inspector",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SimLoadState {
    #[default]
    Empty,
    Loading,
    Ready,
    /// Resolved with `localization::message` at render time.
    Error(DisplayMessage),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MatrixPivot {
    #[default]
    PrincipalsAsRows,
    ResourcesAsRows,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WhatIfMode {
    #[default]
    Overlay,
    ComparePrincipals,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DashboardCounts {
    pub principals: usize,
    pub privileged: usize,
    pub public_grants: usize,
    /// `None` when some login could not be seen, so orphans cannot be ruled out.
    pub orphaned: Option<usize>,
    pub policy_objects: usize,
    pub active_findings: usize,
}

pub const MATRIX_WINDOW_LIMIT: usize = 250;

#[derive(Debug, Clone)]
pub struct MatrixWindowData {
    pub columns: Vec<ResultColumn>,
    pub rows: Vec<Vec<CellValue>>,
    pub meta: MatrixWindowMeta,
}

/// What the grid currently shows, kept so a cell click maps back to its
/// request without rebuilding the window, and so render reads counts
/// without re-evaluating the matrix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatrixWindowMeta {
    pub pivot: MatrixPivot,
    /// The fixed resource (principals as rows) or principal (resources as rows).
    pub anchor: NativeId,
    pub row_ids: Vec<NativeId>,
    pub actions: Vec<NativeAction>,
    pub total_matching_rows: usize,
}

/// Everything a What-If or Compare computation needs, detached from the
/// model so it can run on a background thread.
#[derive(Debug, Clone)]
pub struct WhatIfJob {
    snapshot: SecuritySnapshot,
    kind: WhatIfJobKind,
}

#[derive(Debug, Clone)]
enum WhatIfJobKind {
    Overlay(Vec<HypotheticalChange>),
    Compare { a: NativeId, b: NativeId },
}

impl WhatIfJob {
    /// Runs the comparison; `compare_snapshots` evaluates every principal ×
    /// resource × action, so keep this off the UI thread.
    pub fn run(self) -> ComparisonReport {
        let adapter = adapter_for(self.snapshot.database_type);
        let actions = adapter.default_matrix_actions();
        match self.kind {
            WhatIfJobKind::Overlay(changes) => {
                let overlay = apply_hypothetical_overlay(&self.snapshot, &changes);
                compare_snapshots(&self.snapshot, &overlay, &actions, |s, req| {
                    adapter.evaluate(s, req)
                })
            }
            WhatIfJobKind::Compare { a, b } => compare_principals(
                &self.snapshot,
                &a,
                &b,
                &actions,
                &SessionContext::default(),
                |s, req| adapter.evaluate(s, req),
            ),
        }
    }
}

/// Why a Policy Lab import did not load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScenarioImportError {
    Empty,
    Invalid { detail: String },
}

impl ScenarioImportError {
    pub fn message(&self) -> DisplayMessage {
        match self {
            Self::Empty => localization::deferred_text("security_simulator.errors.import_empty"),
            Self::Invalid { detail } => localization::deferred(
                "security_simulator.errors.import_invalid",
                &[("detail", detail.as_str())],
            ),
        }
    }
}

pub struct SecuritySimulatorModel {
    pub section: SimSection,
    pub load_state: SimLoadState,
    pub database_type: DatabaseType,
    pub snapshot: Option<SecuritySnapshot>,
    pub cache: DecisionCache,
    pub capabilities: CapabilitySet,
    pub findings: Vec<RiskFinding>,
    pub suppressions: Vec<FindingSuppression>,
    pub is_stale: bool,
    /// True while the loaded snapshot is the synthetic demo fixture; every
    /// surface and export labels it so it is never mistaken for captured data.
    pub is_demo: bool,
    pub status_feedback: Option<DisplayMessage>,

    // Identity explorer state
    pub identity_filter: String,
    pub selected_principal: Option<NativeId>,

    // Matrix state
    pub matrix_pivot: MatrixPivot,
    pub matrix_filter: String,
    pub matrix_meta: Option<MatrixWindowMeta>,
    pub selected_matrix_decision: Option<Decision>,

    // Explain Access state
    pub explain_principal: String,
    pub explain_resource: String,
    pub explain_action: String,
    pub explain_column: String,
    pub explain_tenant: String,
    pub approve_probe: bool,
    pub approve_impersonation: bool,
    pub current_decision: Option<Decision>,
    pub latest_probe_result: Option<ProbeExecutionResult>,

    // What-If & Compare state
    pub what_if_mode: WhatIfMode,
    pub with_grant_option: bool,
    pub compare_principal_b: String,
    pub staged_changes: Vec<HypotheticalChange>,
    pub comparison_report: Option<ComparisonReport>,
    /// A background What-If computation is running; the report is stale.
    pub what_if_computing: bool,

    // Policy Lab state
    pub scenarios: Vec<PolicyLabScenario>,
    pub scenario_results: Vec<PolicyLabResult>,
    pub scenario_import_text: String,

    // Query Inspector state
    pub query_sql: String,
    pub search_path_text: String,
    pub query_report: Option<QueryAuthorizationReport>,
}

impl SecuritySimulatorModel {
    pub fn new(database_type: DatabaseType) -> Self {
        let adapter = adapter_for(database_type);
        let capabilities = adapter.capabilities(&Default::default());
        Self {
            section: SimSection::Dashboard,
            load_state: SimLoadState::Empty,
            database_type,
            snapshot: None,
            cache: DecisionCache::new(),
            capabilities,
            findings: Vec::new(),
            suppressions: Vec::new(),
            is_stale: false,
            is_demo: false,
            status_feedback: None,
            identity_filter: String::new(),
            selected_principal: None,
            matrix_pivot: MatrixPivot::PrincipalsAsRows,
            matrix_filter: String::new(),
            matrix_meta: None,
            selected_matrix_decision: None,
            explain_principal: String::new(),
            explain_resource: String::new(),
            explain_action: "SELECT".to_string(),
            explain_column: String::new(),
            explain_tenant: String::new(),
            approve_probe: false,
            approve_impersonation: false,
            current_decision: None,
            latest_probe_result: None,
            what_if_mode: WhatIfMode::Overlay,
            with_grant_option: false,
            compare_principal_b: String::new(),
            staged_changes: Vec::new(),
            comparison_report: None,
            what_if_computing: false,
            scenarios: Vec::new(),
            scenario_results: Vec::new(),
            scenario_import_text: String::new(),
            query_sql: String::new(),
            search_path_text: String::new(),
            query_report: None,
        }
    }

    pub fn load_demo_fixture(&mut self) {
        let snap = demo_snapshot_for(self.database_type);
        self.apply_snapshot(snap);
        self.is_demo = true;
    }

    /// Loads a captured snapshot, replacing the previous one (and its
    /// demo label) and dropping results computed against it.
    pub fn apply_snapshot(&mut self, snapshot: SecuritySnapshot) {
        self.is_demo = false;
        self.matrix_meta = None;
        self.selected_matrix_decision = None;
        self.comparison_report = None;
        self.what_if_computing = false;
        self.scenario_results.clear();
        self.latest_probe_result = None;
        self.current_decision = None;
        self.query_report = None;
        self.database_type = snapshot.database_type;
        let adapter = adapter_for(self.database_type);
        self.capabilities = adapter.capabilities(&snapshot.engine_version);
        self.cache.clear();
        let now = chrono::Utc::now().to_rfc3339();
        self.is_stale = is_snapshot_stale(&snapshot, &now, None);
        self.findings = evaluate_risk_findings(&snapshot, &self.suppressions, &now, self.is_stale);

        let default_principal = snapshot
            .principals
            .iter()
            .find(|p| p.kind != PrincipalKind::PublicPseudoRole && !p.attributes.is_superuser)
            .or_else(|| snapshot.principals.first())
            .map(|p| p.id.clone());
        let default_resource = snapshot
            .resources
            .iter()
            .find(|r| !r.id.as_str().starts_with("schema:"))
            .or_else(|| snapshot.resources.first())
            .map(|r| r.id.clone());
        let default_action = adapter
            .default_matrix_actions()
            .first()
            .map(|a| a.as_str().to_string())
            .unwrap_or_else(|| "SELECT".to_string());

        if self.selected_principal.is_none() {
            self.selected_principal = default_principal.clone();
        }
        if self.explain_principal.trim().is_empty()
            && let Some(ref p) = default_principal
        {
            self.explain_principal = p.as_str().to_string();
        }
        if self.explain_resource.trim().is_empty()
            && let Some(ref r) = default_resource
        {
            self.explain_resource = r.as_str().to_string();
        }
        if self.explain_action.trim().is_empty() {
            self.explain_action = default_action;
        }

        self.snapshot = Some(snapshot);
        self.load_state = SimLoadState::Ready;
        self.evaluate_current_explain();
        if !self.scenarios.is_empty() {
            self.evaluate_scenarios();
        }
    }

    pub fn dashboard_counts(&self) -> DashboardCounts {
        let Some(snap) = &self.snapshot else {
            return DashboardCounts::default();
        };
        let privileged = snap
            .principals
            .iter()
            .filter(|p| p.attributes.is_superuser || p.attributes.bypass_rls)
            .count();
        let public_grants = snap
            .grants
            .iter()
            .filter(|g| g.subject.as_str().eq_ignore_ascii_case("PUBLIC"))
            .count();
        let orphaned = (!snap
            .principals
            .iter()
            .any(|p| p.attributes.mapped_login_unresolved))
        .then(|| {
            snap.principals
                .iter()
                .filter(|p| p.attributes.is_orphaned)
                .count()
        });
        let policy_objects = snap
            .resources
            .iter()
            .filter(|r| {
                r.attributes.rls_enabled
                    || snap
                        .policies
                        .iter()
                        .any(|p| p.resource == r.id && p.enabled)
                    || snap.masks.iter().any(|m| m.resource == r.id)
            })
            .count();
        let active_findings = self.findings.iter().filter(|f| !f.suppressed).count();
        DashboardCounts {
            principals: snap.principals.len(),
            privileged,
            public_grants,
            orphaned,
            policy_objects,
            active_findings,
        }
    }

    pub fn toggle_suppression(&mut self, rule_id: &str, resource_id: Option<NativeId>) {
        if let Some(pos) = self
            .suppressions
            .iter()
            .position(|s| s.rule_id == rule_id && s.resource_id == resource_id)
        {
            self.suppressions.remove(pos);
        } else {
            self.suppressions.push(FindingSuppression {
                rule_id: rule_id.to_string(),
                resource_id,
                owner: "local_session".to_string(),
                reason: "Suppressed in Security Simulator dashboard".to_string(),
                expires_at_utc: None,
            });
        }
        if let Some(snap) = &self.snapshot {
            let now = chrono::Utc::now().to_rfc3339();
            self.findings = evaluate_risk_findings(snap, &self.suppressions, &now, self.is_stale);
        }
    }

    pub fn filtered_principals(&self) -> Vec<&Principal> {
        let Some(snap) = &self.snapshot else {
            return Vec::new();
        };
        let q = self.identity_filter.trim().to_ascii_lowercase();
        snap.principals
            .iter()
            .filter(|p| principal_matches(p, &q))
            .collect()
    }

    pub fn filtered_resources(&self) -> Vec<&Resource> {
        let Some(snap) = &self.snapshot else {
            return Vec::new();
        };
        let q = self.matrix_filter.trim().to_ascii_lowercase();
        snap.resources
            .iter()
            .filter(|r| resource_matches(r, &q))
            .collect()
    }

    /// Computes a bounded virtualized matrix slice on demand using
    /// `DecisionCache` without Cartesian materialization.
    pub fn compute_matrix_window(&self) -> Option<MatrixWindowData> {
        let snap = self.snapshot.as_ref()?;
        let adapter = adapter_for(snap.database_type);
        let actions = adapter.default_matrix_actions();

        let mut columns = vec![ResultColumn {
            name: match self.matrix_pivot {
                MatrixPivot::PrincipalsAsRows => {
                    localization::text("security_simulator.matrix.header_principal")
                }
                MatrixPivot::ResourcesAsRows => {
                    localization::text("security_simulator.matrix.header_resource")
                }
            },
            data_type: "TEXT".to_string(),
            nullable: false,
        }];
        for act in &actions {
            columns.push(ResultColumn {
                name: act.as_str().to_string(),
                data_type: "TEXT".to_string(),
                nullable: false,
            });
        }

        let q = self.matrix_filter.trim().to_ascii_lowercase();
        let mut rows = Vec::new();
        let mut row_ids = Vec::new();
        let total_matching_rows;
        let anchor;

        match self.matrix_pivot {
            MatrixPivot::PrincipalsAsRows => {
                anchor = self.matrix_anchor_resource(snap)?;
                let matching: Vec<&Principal> = snap
                    .principals
                    .iter()
                    .filter(|p| principal_matches(p, &q))
                    .collect();
                total_matching_rows = matching.len();
                for p in matching.into_iter().take(MATRIX_WINDOW_LIMIT) {
                    let mut row = vec![CellValue::String(localization::format(
                        "security_simulator.matrix.principal_row_label",
                        &[
                            ("name", p.display_name.as_str()),
                            ("kind", principal_kind_label(p.kind).as_str()),
                        ],
                    ))];
                    for act in &actions {
                        let req = AccessRequest::new(p.id.clone(), anchor.clone(), act.clone());
                        let dec = self
                            .cache
                            .get_or_compute(snap, &req, || adapter.evaluate(snap, &req));
                        row.push(CellValue::String(format_matrix_cell(&dec)));
                    }
                    row_ids.push(p.id.clone());
                    rows.push(row);
                }
            }
            MatrixPivot::ResourcesAsRows => {
                anchor = self.matrix_anchor_principal(snap)?;
                let matching: Vec<&Resource> = snap
                    .resources
                    .iter()
                    .filter(|r| resource_matches(r, &q))
                    .collect();
                total_matching_rows = matching.len();
                for r in matching.into_iter().take(MATRIX_WINDOW_LIMIT) {
                    let mut row = vec![CellValue::String(localization::format(
                        "security_simulator.matrix.resource_row_label",
                        &[
                            ("name", r.display_name.as_str()),
                            ("kind", resource_kind_label(r.kind).as_str()),
                        ],
                    ))];
                    for act in &actions {
                        let req = AccessRequest::new(anchor.clone(), r.id.clone(), act.clone());
                        let dec = self
                            .cache
                            .get_or_compute(snap, &req, || adapter.evaluate(snap, &req));
                        row.push(CellValue::String(format_matrix_cell(&dec)));
                    }
                    row_ids.push(r.id.clone());
                    rows.push(row);
                }
            }
        }

        Some(MatrixWindowData {
            columns,
            rows,
            meta: MatrixWindowMeta {
                pivot: self.matrix_pivot,
                anchor,
                row_ids,
                actions,
                total_matching_rows,
            },
        })
    }

    fn matrix_anchor_resource(&self, snap: &SecuritySnapshot) -> Option<NativeId> {
        let typed = self.explain_resource.trim();
        if typed.is_empty() {
            snap.resources.first().map(|r| r.id.clone())
        } else {
            Some(NativeId::new(typed))
        }
    }

    fn matrix_anchor_principal(&self, snap: &SecuritySnapshot) -> Option<NativeId> {
        let typed = self.explain_principal.trim();
        if !typed.is_empty() {
            return Some(NativeId::new(typed));
        }
        self.selected_principal
            .clone()
            .or_else(|| snap.principals.first().map(|p| p.id.clone()))
    }

    /// Builds the matrix window and remembers its layout for cell selection.
    /// Returns `None` when the snapshot has nothing to anchor the matrix on.
    pub fn refresh_matrix_window(&mut self) -> Option<(Vec<ResultColumn>, Vec<Vec<CellValue>>)> {
        match self.compute_matrix_window() {
            Some(win) => {
                if self.matrix_meta.as_ref() != Some(&win.meta) {
                    self.selected_matrix_decision = None;
                }
                self.matrix_meta = Some(win.meta);
                Some((win.columns, win.rows))
            }
            None => {
                self.matrix_meta = None;
                self.selected_matrix_decision = None;
                None
            }
        }
    }

    /// Selects the decision behind a grid cell of the last refreshed window.
    /// Column 0 is the row label, so it maps to the first action.
    pub fn select_matrix_cell(&mut self, source_row: usize, col_idx: usize) {
        let (Some(snap), Some(meta)) = (&self.snapshot, &self.matrix_meta) else {
            return;
        };
        let Some(row_id) = meta.row_ids.get(source_row) else {
            return;
        };
        let action_idx = col_idx.saturating_sub(1);
        let Some(action) = meta
            .actions
            .get(action_idx)
            .or_else(|| meta.actions.first())
        else {
            return;
        };
        let (principal, resource) = match meta.pivot {
            MatrixPivot::PrincipalsAsRows => (row_id.clone(), meta.anchor.clone()),
            MatrixPivot::ResourcesAsRows => (meta.anchor.clone(), row_id.clone()),
        };
        let adapter = adapter_for(snap.database_type);
        let req = AccessRequest::new(principal, resource, action.clone());
        let dec = self
            .cache
            .get_or_compute(snap, &req, || adapter.evaluate(snap, &req));
        self.selected_matrix_decision = Some(dec);
    }

    pub fn build_explain_request(&self) -> AccessRequest {
        let mut session = SessionContext::default();
        let t = self.explain_tenant.trim();
        if !t.is_empty() {
            session.tenant_id = Some(t.to_string());
            session
                .attributes
                .insert("TenantId".to_string(), t.to_string());
            session
                .attributes
                .insert("app.tenant_id".to_string(), t.to_string());
            session
                .attributes
                .insert("SYS_CONTEXT".to_string(), t.to_string());
        }
        let mut req = AccessRequest::new(
            self.explain_principal.trim(),
            self.explain_resource.trim(),
            self.explain_action.trim(),
        )
        .with_session(session);
        if !self.explain_column.trim().is_empty() {
            req = req.with_column(self.explain_column.trim());
        }
        req
    }

    pub fn evaluate_current_explain(&mut self) {
        let Some(snap) = &self.snapshot else {
            return;
        };
        if self.explain_principal.trim().is_empty() || self.explain_resource.trim().is_empty() {
            return;
        }
        let adapter = adapter_for(snap.database_type);
        let req = self.build_explain_request();
        self.current_decision = Some(
            self.cache
                .get_or_compute(snap, &req, || adapter.evaluate(snap, &req)),
        );
    }

    /// Stages a virtual change. The caller schedules the impact computation
    /// with [`Self::what_if_job`] (the view runs it in the background).
    pub fn stage_change(&mut self, change: HypotheticalChange) {
        self.staged_changes.push(change);
    }

    pub fn stage_role_add(&mut self, member: NativeId, role: NativeId) {
        self.stage_change(HypotheticalChange::AddRoleMember {
            member,
            role,
            options: MembershipOptions {
                inherit: true,
                can_set_role: true,
                admin_option: self.with_grant_option,
                default_active: true,
            },
        });
    }

    pub fn clear_staged_changes(&mut self) {
        self.staged_changes.clear();
        self.comparison_report = None;
        self.what_if_computing = false;
    }

    /// The computation the current What-If mode needs, or `None` when there
    /// is nothing to compare (no snapshot, no staged change, or a missing
    /// principal). `None` also clears a stale overlay report.
    pub fn what_if_job(&mut self) -> Option<WhatIfJob> {
        let snapshot = self.snapshot.clone()?;
        let kind = match self.what_if_mode {
            WhatIfMode::Overlay => {
                if self.staged_changes.is_empty() {
                    self.comparison_report = None;
                    return None;
                }
                WhatIfJobKind::Overlay(self.staged_changes.clone())
            }
            WhatIfMode::ComparePrincipals => {
                let a = NativeId::new(self.explain_principal.trim());
                let b = NativeId::new(self.compare_principal_b.trim());
                if a.as_str().is_empty() || b.as_str().is_empty() {
                    self.comparison_report = None;
                    return None;
                }
                WhatIfJobKind::Compare { a, b }
            }
        };
        Some(WhatIfJob { snapshot, kind })
    }

    pub fn render_staged_change_script(&self) -> String {
        let adapter = adapter_for(self.database_type);
        let comment = |text: String| format!("-- {text}");
        let mut lines = vec![
            comment(localization::text("security_simulator.script.header")),
            comment(localization::text(
                "security_simulator.script.never_executes",
            )),
            String::new(),
        ];
        for (idx, ch) in self.staged_changes.iter().enumerate() {
            let number = (idx + 1).to_string();
            lines.push(comment(localization::format(
                "security_simulator.script.change",
                &[
                    ("number", number.as_str()),
                    ("summary", sim_text(&ch.summary()).as_str()),
                ],
            )));
            match adapter.render_change(ch) {
                Ok(script) => {
                    for pre in &script.prerequisites {
                        lines.push(comment(localization::format(
                            "security_simulator.script.prerequisite",
                            &[("text", sim_text(pre).as_str())],
                        )));
                    }
                    for warn in &script.warnings {
                        lines.push(comment(localization::format(
                            "security_simulator.script.warning",
                            &[("text", sim_text(warn).as_str())],
                        )));
                    }
                    for sql in &script.forward_sql {
                        lines.push(sql.clone());
                    }
                    for rb in &script.rollback_guidance {
                        lines.push(comment(localization::format(
                            "security_simulator.script.rollback",
                            &[("text", rb.as_str())],
                        )));
                    }
                }
                Err(unsup) => {
                    lines.push(comment(localization::format(
                        "security_simulator.script.unsupported",
                        &[("reason", sim_text(&unsup.reason).as_str())],
                    )));
                }
            }
            lines.push(String::new());
        }
        lines.join("\n")
    }

    pub fn generate_default_tenant_suite(&mut self) {
        let Some(snap) = &self.snapshot else {
            return;
        };
        let resource = if !self.explain_resource.trim().is_empty() {
            NativeId::new(self.explain_resource.trim())
        } else {
            snap.resources
                .iter()
                .find(|r| r.attributes.is_tenant_scoped || r.attributes.rls_enabled)
                .or_else(|| snap.resources.first())
                .map(|r| r.id.clone())
                .unwrap_or_else(|| NativeId::new("HR.Payroll"))
        };
        let res_meta = snap.resource(&resource);
        let tenant_col = res_meta
            .and_then(|r| r.attributes.tenant_column.as_deref())
            .unwrap_or("tenant_id");
        let session_key = match snap.database_type {
            DatabaseType::SqlServer | DatabaseType::AzureSqlDatabase => "TenantId",
            _ => "app.tenant_id",
        };
        let principal = if !self.explain_principal.trim().is_empty() {
            NativeId::new(self.explain_principal.trim())
        } else {
            snap.principals
                .first()
                .map(|p| p.id.clone())
                .unwrap_or_else(|| NativeId::new("alice"))
        };
        let owner = res_meta.and_then(|r| r.attributes.owner.as_ref());
        // SQL Server filters sysadmin and dbo like everyone else, so there is
        // no administrative bypass to check there.
        let admin = (!matches!(
            snap.database_type,
            DatabaseType::SqlServer | DatabaseType::AzureSqlDatabase
        ))
        .then(|| snap.principals.iter().find(|p| p.attributes.is_superuser))
        .flatten()
        .map(|p| &p.id);
        self.scenarios = build_standard_tenant_scenarios(
            &resource,
            tenant_col,
            session_key,
            &principal,
            owner,
            admin,
        );
        self.evaluate_scenarios();
    }

    pub fn import_scenarios_from_text(&mut self) -> Result<usize, ScenarioImportError> {
        let raw = self.scenario_import_text.trim();
        if raw.is_empty() {
            return Err(ScenarioImportError::Empty);
        }
        let parsed = if raw.starts_with('[') || raw.starts_with('{') {
            import_scenarios_json(raw)
        } else {
            import_scenarios_csv(raw)
        }
        .map_err(|detail| ScenarioImportError::Invalid { detail })?;
        let n = parsed.len();
        self.scenarios = parsed;
        self.evaluate_scenarios();
        Ok(n)
    }

    pub fn evaluate_scenarios(&mut self) {
        let Some(snap) = &self.snapshot else {
            return;
        };
        let adapter = adapter_for(snap.database_type);
        self.scenario_results = self
            .scenarios
            .iter()
            .map(|sc| {
                let req = AccessRequest::new(
                    sc.principal.clone(),
                    sc.resource.clone(),
                    sc.action.clone(),
                )
                .with_session(sc.session.clone());
                let base_dec = adapter.evaluate(snap, &req);
                run_policy_lab_scenario(snap, &base_dec, sc)
            })
            .collect();
    }

    pub fn export_scenario_results_csv(&self) -> String {
        export_results_csv(&self.scenario_results)
    }

    pub fn run_query_inspection(&mut self) {
        let Some(snap) = &self.snapshot else {
            return;
        };
        let adapter = adapter_for(snap.database_type);
        let principal = NativeId::new(self.explain_principal.trim());
        let search_path: Vec<String> = self
            .search_path_text
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .collect();
        let mut session = SessionContext::default();
        if search_path.len() == 1 {
            session.current_schema = Some(search_path[0].clone());
        }
        self.query_report = Some(inspect_query_authorization(
            snap,
            &principal,
            &session,
            &search_path,
            &self.query_sql,
            |s, req| adapter.evaluate(s, req),
        ));
    }

    pub fn build_report(&self, format: ReportFormat) -> Option<ExportedSecurityReport> {
        let snap = self.snapshot.as_ref()?;
        let mut decisions = Vec::new();
        if let Some(d) = &self.current_decision {
            decisions.push(d.clone());
        }
        if let Some(md) = &self.selected_matrix_decision
            && !decisions.contains(md)
        {
            decisions.push(md.clone());
        }
        let mut report = export_security_review(
            snap,
            &decisions,
            &self.findings,
            self.comparison_report.as_ref(),
            &ExportOptions {
                format,
                redact_secrets: true,
                redact_policy_literals: true,
            },
        );
        if self.is_demo {
            mark_report_as_demo(&mut report, &snap.id);
        }
        Some(report)
    }
}

/// Stamps an export built from the demo fixture so it cannot pass as a
/// captured review. Markdown (read by people) gets a translated banner; JSON
/// and CSV (read by tools) get stable, untranslated markers.
pub fn mark_report_as_demo(report: &mut ExportedSecurityReport, snapshot_id: &str) {
    match report.format {
        ReportFormat::Markdown => {
            let banner = localization::text("security_simulator.report.demo_marker_markdown");
            report.body = format!("> **{banner}**\n\n{}", report.body);
        }
        ReportFormat::Json => {
            if let Ok(serde_json::Value::Object(mut doc)) =
                serde_json::from_str::<serde_json::Value>(&report.body)
            {
                doc.insert("demo_fixture".to_string(), serde_json::Value::Bool(true));
                doc.insert(
                    "demo_notice".to_string(),
                    serde_json::Value::String(
                        "Synthetic demo fixture; not captured from any database.".to_string(),
                    ),
                );
                if let Ok(body) = serde_json::to_string_pretty(&serde_json::Value::Object(doc)) {
                    report.body = body;
                }
            }
        }
        ReportFormat::Csv => {
            let (header, rest) = report
                .body
                .split_once('\n')
                .unwrap_or((report.body.as_str(), ""));
            let columns = header.split(',').count().max(2);
            let mut marker = vec![String::new(); columns];
            marker[0] = "demo_fixture".to_string();
            marker[1] = snapshot_id.replace([',', '"', '\n', '\r'], "_");
            marker[columns - 1] = "synthetic demo fixture; not captured from any database".into();
            report.body = format!("{header}\n{}\n{rest}", marker.join(","));
        }
    }
    report.limitations.insert(
        0,
        "Synthetic demo fixture; not captured from any database.".to_string(),
    );
}

fn principal_matches(p: &Principal, lowercase_query: &str) -> bool {
    lowercase_query.is_empty()
        || p.id.as_str().to_ascii_lowercase().contains(lowercase_query)
        || p.display_name
            .to_ascii_lowercase()
            .contains(lowercase_query)
        || p.kind.code().contains(lowercase_query)
}

fn resource_matches(r: &Resource, lowercase_query: &str) -> bool {
    lowercase_query.is_empty()
        || r.id.as_str().to_ascii_lowercase().contains(lowercase_query)
        || r.display_name
            .to_ascii_lowercase()
            .contains(lowercase_query)
        || r.kind.code().contains(lowercase_query)
}

/// Matrix cell text: the localized outcome, plus the row restriction and
/// column treatment when access is allowed but limited.
pub fn format_matrix_cell(dec: &Decision) -> String {
    let outcome = outcome_label(dec.authorization);
    if dec.authorization != sqlly_services::security_simulator::Outcome::Allowed {
        return outcome;
    }
    let row_detail = matches!(
        dec.row_access,
        DataOutcome::FilteredRows | DataOutcome::NoRows
    )
    .then(|| data_outcome_label(dec.row_access));
    let column_detail = matches!(
        dec.column_access,
        DataOutcome::Masked | DataOutcome::Encrypted | DataOutcome::Redacted
    )
    .then(|| data_outcome_label(dec.column_access));
    match (row_detail, column_detail) {
        (Some(row), Some(column)) => localization::format(
            "security_simulator.matrix.cell_with_row_and_column",
            &[
                ("outcome", outcome.as_str()),
                ("row_detail", row.as_str()),
                ("column_detail", column.as_str()),
            ],
        ),
        (Some(detail), None) | (None, Some(detail)) => localization::format(
            "security_simulator.matrix.cell_with_detail",
            &[("outcome", outcome.as_str()), ("detail", detail.as_str())],
        ),
        (None, None) => outcome,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SimBadgeKind {
    Partial,
    Stale,
    Info,
    Warn,
    Cycle,
    Iam,
    BypassWarn,
    DynamicSql,
    Limitation,
    Demo,
}

fn join_chain(chain: &[NativeId]) -> String {
    chain
        .iter()
        .map(NativeId::as_str)
        .collect::<Vec<_>>()
        .join(" → ")
}

pub fn format_grant_line(g: &Grant) -> String {
    let effect = effect_label(g.effect);
    if g.columns.is_empty() {
        localization::format(
            "security_simulator.identities.grant_line",
            &[
                ("effect", effect.as_str()),
                ("action", g.action.as_str()),
                ("resource", g.resource.as_str()),
            ],
        )
    } else {
        let columns = g.columns.join(", ");
        localization::format(
            "security_simulator.identities.grant_line_with_columns",
            &[
                ("effect", effect.as_str()),
                ("action", g.action.as_str()),
                ("columns", columns.as_str()),
                ("resource", g.resource.as_str()),
            ],
        )
    }
}

pub fn format_required_privilege_line(req: &RequiredPrivilege) -> String {
    let outcome = req
        .decision
        .as_ref()
        .map(|d| outcome_label(d.authorization))
        .unwrap_or_else(|| localization::text("security_simulator.query_inspector.unresolved"));
    let target = req
        .resource
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_else(|| req.raw_object_ref.clone());
    let resolved_via = sim_text(&req.resolved_via);
    let args = [
        ("outcome", outcome.as_str()),
        ("action", req.action.as_str()),
        ("target", target.as_str()),
        ("resolved_via", resolved_via.as_str()),
    ];
    if req.is_implicit_read {
        localization::format(
            "security_simulator.query_inspector.required_line_implicit_read",
            &args,
        )
    } else {
        localization::format("security_simulator.query_inspector.required_line", &args)
    }
}

pub fn format_context_transition_line(tr: &ExecutionContextTransition) -> String {
    let note = sim_text(&tr.note);
    let args = [
        ("resource", tr.through_resource.as_str()),
        ("from", tr.from_principal.as_str()),
        ("to", tr.to_principal.as_str()),
        ("note", note.as_str()),
    ];
    if tr.roles_disabled {
        localization::format(
            "security_simulator.query_inspector.transition_line_roles_disabled",
            &args,
        )
    } else {
        localization::format("security_simulator.query_inspector.transition_line", &args)
    }
}

pub fn format_grant_path_line(p: &GrantPath) -> String {
    let effect = effect_label(p.effect);
    let chain = join_chain(&p.chain);
    let explanation = sim_text(&p.explanation);
    let args = [
        ("effect", effect.as_str()),
        ("chain", chain.as_str()),
        ("action", p.grant_action.as_str()),
        ("resource", p.grant_resource.as_str()),
        ("explanation", explanation.as_str()),
    ];
    if p.delegable {
        localization::format(
            "security_simulator.explain.grant_path_line_delegable",
            &args,
        )
    } else {
        localization::format("security_simulator.explain.grant_path_line", &args)
    }
}

pub fn format_prerequisite_line(pr: &PrerequisiteStatus) -> String {
    let outcome = outcome_label(pr.outcome);
    let detail = sim_text(&pr.detail);
    localization::format(
        "security_simulator.explain.prerequisite_line",
        &[
            ("outcome", outcome.as_str()),
            ("action", pr.action.as_str()),
            ("resource", pr.resource.as_str()),
            ("detail", detail.as_str()),
        ],
    )
}

pub fn format_policy_line(pol: &str) -> String {
    localization::format("security_simulator.explain.policy_line", &[("policy", pol)])
}

pub fn format_mask_line(mask: &str) -> String {
    localization::format("security_simulator.explain.mask_line", &[("mask", mask)])
}

pub fn format_evidence_line(ev: &Evidence) -> String {
    let category = evidence_category_label(ev.category);
    let summary = sim_text(&ev.summary);
    localization::format(
        "security_simulator.explain.evidence_line",
        &[
            ("category", category.as_str()),
            ("summary", summary.as_str()),
            ("source", ev.source.as_str()),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn demo_model() -> SecuritySimulatorModel {
        let mut m = SecuritySimulatorModel::new(DatabaseType::SqlServer);
        m.load_demo_fixture();
        m
    }

    #[test]
    fn service_generated_decision_text_follows_the_ui_language() {
        use sqlly_services::security_simulator::{AccessRequest, demo_postgres_snapshot};
        let snapshot = demo_postgres_snapshot();
        let decision = adapter_for(DatabaseType::Postgres).evaluate(
            &snapshot,
            &AccessRequest::new("nobody_here", "public.anything", "SELECT"),
        );
        let limitation = decision
            .limitations
            .first()
            .expect("missing-principal note");
        assert!(limitation.message().is_some(), "keyed catalog message");
        let english = {
            let _guard = localization::test_language(localization::Language::English);
            super::super::labels::sim_text(limitation)
        };
        assert_eq!(english, limitation.as_str());
        let _guard = localization::test_language(localization::Language::German);
        let german = super::super::labels::sim_text(limitation);
        assert_ne!(german, english);
        assert!(german.contains("nobody_here"), "{german}");
    }

    #[test]
    fn demo_fixture_is_flagged_and_a_captured_snapshot_clears_the_flag() {
        let mut m = demo_model();
        assert!(m.is_demo);
        let snap = m.snapshot.clone().expect("demo snapshot");
        m.apply_snapshot(snap);
        assert!(
            !m.is_demo,
            "a captured snapshot must never inherit the demo label"
        );
    }

    #[test]
    fn demo_reports_carry_a_marker_in_every_format() {
        let m = demo_model();
        let md = m.build_report(ReportFormat::Markdown).expect("md");
        assert!(
            md.body.starts_with("> **"),
            "markdown banner: {}",
            &md.body[..40]
        );
        let json = m.build_report(ReportFormat::Json).expect("json");
        let doc: serde_json::Value = serde_json::from_str(&json.body).expect("valid json");
        assert_eq!(doc["demo_fixture"], serde_json::Value::Bool(true));
        let csv = m.build_report(ReportFormat::Csv).expect("csv");
        let body = csv.body.replace("\r\n", "\n");
        let mut lines = body.lines();
        let header_cols = lines.next().expect("header").split(',').count();
        let marker = lines.next().expect("marker row");
        assert!(marker.starts_with("demo_fixture,"));
        assert_eq!(marker.split(',').count(), header_cols);

        let mut live = demo_model();
        let snap = live.snapshot.clone().expect("snap");
        live.apply_snapshot(snap);
        let live_json = live.build_report(ReportFormat::Json).expect("json");
        let doc: serde_json::Value = serde_json::from_str(&live_json.body).expect("json");
        assert!(doc.get("demo_fixture").is_none());
    }

    #[test]
    fn matrix_selection_uses_the_window_it_was_built_from() {
        let mut m = demo_model();
        assert!(m.refresh_matrix_window().is_some());
        let meta = m.matrix_meta.clone().expect("meta");
        assert!(!meta.row_ids.is_empty());
        m.select_matrix_cell(0, 1);
        let dec = m.selected_matrix_decision.clone().expect("decision");
        assert_eq!(dec.principal, meta.row_ids[0]);
        assert_eq!(dec.resource, meta.anchor);
        assert_eq!(dec.action, meta.actions[0]);

        // Out-of-range rows are ignored rather than panicking.
        m.select_matrix_cell(usize::MAX, 1);
        assert_eq!(m.selected_matrix_decision.as_ref(), Some(&dec));
    }

    #[test]
    fn what_if_job_runs_detached_from_the_model() {
        let mut m = demo_model();
        assert!(
            m.what_if_job().is_none(),
            "no staged change, nothing to run"
        );
        m.stage_change(HypotheticalChange::DenyPrivilege {
            subject: NativeId::new(&m.explain_principal),
            resource: NativeId::new(&m.explain_resource),
            action: NativeAction::new("SELECT"),
            columns: Vec::new(),
        });
        let job = m.what_if_job().expect("job");
        let report = std::thread::spawn(move || job.run())
            .join()
            .expect("background run");
        assert!(!report.entries.is_empty());

        m.what_if_mode = WhatIfMode::ComparePrincipals;
        m.compare_principal_b.clear();
        assert!(m.what_if_job().is_none());
        assert!(m.comparison_report.is_none());
    }

    #[test]
    fn scenario_import_errors_are_typed() {
        let mut m = demo_model();
        assert_eq!(
            m.import_scenarios_from_text(),
            Err(ScenarioImportError::Empty)
        );
        m.scenario_import_text = "[{not json".to_string();
        assert!(matches!(
            m.import_scenarios_from_text(),
            Err(ScenarioImportError::Invalid { .. })
        ));
        let msg = ScenarioImportError::Empty.message();
        assert_eq!(msg.key(), Some("security_simulator.errors.import_empty"));
    }

    #[test]
    fn matrix_cells_show_restrictions_only_for_allowed_access() {
        let m = demo_model();
        let snap = m.snapshot.as_ref().expect("snap");
        let adapter = adapter_for(snap.database_type);
        for p in &snap.principals {
            for r in &snap.resources {
                let dec = adapter.evaluate(
                    snap,
                    &AccessRequest::new(p.id.clone(), r.id.clone(), "SELECT"),
                );
                let cell = format_matrix_cell(&dec);
                assert!(
                    cell.starts_with(&outcome_label(dec.authorization)),
                    "{cell}"
                );
            }
        }
    }

    #[test]
    fn orphan_count_is_unknown_while_a_login_is_hidden() {
        let mut m = demo_model();
        assert!(m.dashboard_counts().orphaned.is_some());
        let mut snap = m.snapshot.clone().expect("snap");
        snap.principals[0].attributes.mapped_login_unresolved = true;
        m.apply_snapshot(snap);
        // An incomplete login list must never read as "0 orphans".
        assert_eq!(m.dashboard_counts().orphaned, None);
    }
}
