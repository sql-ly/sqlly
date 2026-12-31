//! Governance reads as plain sheets for the command line and MCP: JSON,
//! CSV or Markdown. Every sheet carries notes that say what it does not
//! know, and every format prints them.

use serde_json::{Value, json};

use super::audit::{AuditRecord, action_name};
use super::error_map::{Cause, Confidence, Diagnosis, ServiceError};
use super::labels::LabelReport;
use super::restrictions::{CheckKind, CheckState, EvidenceKind, RestrictionReport, Verdict};
use super::security::{Capability, Gap, ItemSecurity, Layer, LayerKind, Reach};
use super::tenant::{SwitchState, TenantSwitch};
use crate::access::AccessFailure;
use crate::export::{ExportFormat, csv_field, csv_notice, md_cell, single_line, source_word};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sheet {
    pub title: String,
    pub columns: Vec<&'static str>,
    pub rows: Vec<Vec<String>>,
    pub notes: Vec<String>,
}

pub fn render(sheets: &[Sheet], format: ExportFormat) -> String {
    match format {
        ExportFormat::Json => {
            let all: Vec<Value> = sheets
                .iter()
                .map(|s| {
                    let rows: Vec<Value> = s
                        .rows
                        .iter()
                        .map(|r| {
                            Value::Object(
                                s.columns
                                    .iter()
                                    .zip(r)
                                    .map(|(c, v)| (c.to_string(), Value::String(v.clone())))
                                    .collect(),
                            )
                        })
                        .collect();
                    json!({"title": s.title, "notes": s.notes, "rows": rows})
                })
                .collect();
            format!("{:#}", Value::Array(all))
        }
        ExportFormat::Csv => {
            let mut out = String::new();
            for s in sheets {
                out.push_str(&csv_notice(&s.title));
                for note in &s.notes {
                    out.push_str(&csv_notice(note));
                }
                let header: Vec<String> = s.columns.iter().map(|c| csv_field(c)).collect();
                out.push_str(&format!("{}\r\n", header.join(",")));
                for row in &s.rows {
                    let cells: Vec<String> = row.iter().map(|c| csv_field(c)).collect();
                    out.push_str(&format!("{}\r\n", cells.join(",")));
                }
            }
            out
        }
        ExportFormat::Markdown => {
            let mut out = String::new();
            for s in sheets {
                out.push_str(&format!("## {}\n\n", single_line(&s.title)));
                for note in &s.notes {
                    out.push_str(&format!("- {}\n", single_line(note)));
                }
                if !s.notes.is_empty() {
                    out.push('\n');
                }
                if s.rows.is_empty() {
                    out.push_str("No rows.\n\n");
                    continue;
                }
                out.push_str(&format!("| {} |\n", s.columns.join(" | ")));
                out.push_str(&format!("|{}\n", " --- |".repeat(s.columns.len())));
                for row in &s.rows {
                    let cells: Vec<String> = row.iter().map(|c| md_cell(c)).collect();
                    out.push_str(&format!("| {} |\n", cells.join(" | ")));
                }
                out.push('\n');
            }
            out
        }
    }
}

fn failure(f: &AccessFailure) -> String {
    let mut text = f.code.clone().unwrap_or_else(|| single_line(&f.message));
    if let Some(id) = &f.request_id {
        text.push_str(&format!(", request ID {id}"));
    }
    text
}

fn layer_word(kind: LayerKind) -> &'static str {
    match kind {
        LayerKind::WorkspaceRoles => "Workspace roles",
        LayerKind::ItemPermissions => "Item permissions",
        LayerKind::SqlGrants => "SQL grants",
        LayerKind::OneLakeRoles => "OneLake roles",
    }
}

pub fn gap_text(gap: &Gap) -> String {
    match gap {
        Gap::NotRead(LayerKind::ItemPermissions) => {
            "Item permissions were not read: they need the admin API and a Fabric administrator."
                .to_string()
        }
        Gap::NotRead(kind) => format!("{} were not read.", layer_word(*kind)),
        Gap::Failed(kind, f) => {
            format!("{} could not be read ({}).", layer_word(*kind), failure(f))
        }
        Gap::CutShort(kind) => format!("{} were read only in part.", layer_word(*kind)),
        Gap::GroupMembers(n) => {
            format!("{n} groups are listed as groups. Fabric does not return their members.")
        }
        Gap::SqlVisibility => {
            "SQL lists only the permissions the signed-in identity may see.".to_string()
        }
        Gap::SqlMatchedByName(n) => {
            format!("{n} SQL principals were matched to people or groups by name.")
        }
        Gap::AccessModeUnknown => "Fabric does not report whether this SQL endpoint follows OneLake roles or SQL grants. Only one of the two applies.".to_string(),
        Gap::OneLakeMembersElsewhere(n) => {
            format!("{n} OneLake role member rules depend on item permissions that were not read.")
        }
    }
}

fn capability_word(c: Capability) -> &'static str {
    match c {
        Capability::Open => "open",
        Capability::ReadWithSql => "read with SQL",
        Capability::ReadFiles => "read OneLake files",
        Capability::Write => "write",
        Capability::Share => "share",
    }
}

pub fn security_sheet(s: &ItemSecurity) -> Sheet {
    let mut notes = vec![format!(
        "Source: {}, read {}",
        source_word(s.source),
        s.observed_at
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    )];
    if !s.gaps.is_empty() {
        notes.push("Access may be wider than shown.".to_string());
        notes.extend(s.gaps.iter().map(gap_text));
    }
    Sheet {
        title: format!("Access to {} in {}", s.item.display_name, s.workspace_name),
        columns: vec![
            "principal",
            "type",
            "detail",
            "workspace_role",
            "item_permissions",
            "sql",
            "onelake_roles",
            "can",
            "item_only",
        ],
        rows: s
            .principals
            .iter()
            .map(|p| {
                let sql: Vec<String> = p
                    .sql_roles
                    .iter()
                    .cloned()
                    .chain(p.sql_grants.iter().map(|g| {
                        format!(
                            "{} {} on {}",
                            if g.denied { "DENY" } else { "GRANT" },
                            g.permission,
                            g.scope.label()
                        )
                    }))
                    .collect();
                let can: Vec<String> = p
                    .can
                    .iter()
                    .map(|(c, reach)| match reach {
                        Reach::Whole => capability_word(*c).to_string(),
                        Reach::Part => format!("{} (part)", capability_word(*c)),
                    })
                    .collect();
                vec![
                    if p.name.is_empty() {
                        p.id.clone().unwrap_or_default()
                    } else {
                        p.name.clone()
                    },
                    p.principal_type.api_name().to_string(),
                    p.detail.clone().unwrap_or_default(),
                    p.role
                        .as_ref()
                        .map(|r| r.api_name().to_string())
                        .unwrap_or_default(),
                    p.item_permissions.join(", "),
                    sql.join("; "),
                    p.onelake_roles.join(", "),
                    can.join(", "),
                    if p.item_only { "yes" } else { "" }.to_string(),
                ]
            })
            .collect(),
        notes,
    }
}

pub fn restriction_sheet(r: &RestrictionReport) -> Sheet {
    let mut notes = vec![
        match r.verdict() {
            Verdict::MayBeRestricted => "Results may be restricted.",
            Verdict::NothingFound { .. } => "No restriction was found in what could be read. That is not proof that results are complete.",
            Verdict::NotChecked if r.checks.iter().any(|(_, s)| *s == CheckState::Read) => "Not everything that can hide rows could be checked, so results may be restricted without a sign of it.",
            Verdict::NotChecked => "Nothing could be checked, so results may be restricted without a sign of it.",
        }
        .to_string(),
    ];
    notes.extend(r.checks.iter().filter_map(|(kind, state)| {
        let what = match kind {
            CheckKind::OneLakeRoles => "OneLake roles",
            CheckKind::Sql(p) => match p {
                super::restrictions::SqlProbe::RowPolicies => "SQL row filters",
                super::restrictions::SqlProbe::Masks => "SQL masks",
                super::restrictions::SqlProbe::ColumnPermissions => "SQL column permissions",
                super::restrictions::SqlProbe::OneLakeRoles => "OneLake roles in SQL",
            },
        };
        match state {
            CheckState::Read => None,
            CheckState::NotRead => Some(format!("{what}: not checked.")),
            CheckState::Failed(e) => {
                Some(format!("{what}: could not be read ({}).", single_line(e)))
            }
        }
    }));
    Sheet {
        title: "Restrictions".to_string(),
        columns: vec!["kind", "table", "rule", "read_from"],
        rows: r
            .evidence
            .iter()
            .map(|e| {
                vec![
                    match e.kind {
                        EvidenceKind::RowFilter => "row filter",
                        EvidenceKind::ColumnRule => "column permission",
                        EvidenceKind::MaskedColumn => "masked column",
                        EvidenceKind::OneLakeRoleInSql => "OneLake role in SQL",
                    }
                    .to_string(),
                    e.table.clone().unwrap_or_default(),
                    e.detail.clone(),
                    match e.basis {
                        super::restrictions::Basis::OneLakeRoles => "OneLake roles",
                        super::restrictions::Basis::SqlCatalog => "SQL catalog",
                    }
                    .to_string(),
                ]
            })
            .collect(),
        notes,
    }
}

fn layer_note<T>(what: &str, layer: &Layer<T>) -> Option<String> {
    match layer {
        Layer::NotApplicable | Layer::Ready { complete: true, .. } => None,
        Layer::NotRead => Some(format!("{what}: not read.")),
        Layer::Ready { .. } => Some(format!("{what}: read only in part.")),
        Layer::Failed(f) => Some(format!("{what}: could not be read ({}).", failure(f))),
    }
}

pub fn label_sheets(r: &LabelReport) -> Vec<Sheet> {
    let mut notes = vec![
        "Fabric returns label IDs, not names. An empty label means Fabric sent none for the item."
            .to_string(),
    ];
    let cut = (!r.workspaces_whole).then(|| {
        "The workspace list was read only in part, so workspaces are missing.".to_string()
    });
    notes.extend(cut.clone());
    for w in &r.workspaces {
        notes.extend(layer_note(&format!("Items of {}", w.name), &w.items));
    }
    let items = Sheet {
        title: "Sensitivity labels".to_string(),
        columns: vec!["workspace", "item", "type", "label_id"],
        rows: r
            .items()
            .map(|(w, i)| {
                vec![
                    w.name.clone(),
                    i.name.clone(),
                    i.item_type.api_name().to_string(),
                    i.label_id.clone().unwrap_or_default(),
                ]
            })
            .collect(),
        notes,
    };
    let mut notes: Vec<String> = layer_note("Domain list (administrators only)", &r.domains)
        .into_iter()
        .chain(cut)
        .collect();
    for w in &r.workspaces {
        notes.extend(layer_note(&format!("Domain of {}", w.name), &w.domain));
    }
    let domains = Sheet {
        title: "Domains".to_string(),
        columns: vec![
            "domain",
            "id",
            "parent",
            "default_label_id",
            "workspaces",
            "workspace_list",
            "items_read",
            "items_labelled",
        ],
        rows: r
            .domain_rows()
            .into_iter()
            .map(|d| {
                vec![
                    d.name.unwrap_or_default(),
                    d.id,
                    d.parent.unwrap_or_default(),
                    d.default_label_id.unwrap_or_default(),
                    d.workspaces.join(", "),
                    if d.workspaces_whole {
                        "complete"
                    } else {
                        "partial"
                    }
                    .to_string(),
                    d.items.to_string(),
                    d.labelled.to_string(),
                ]
            })
            .collect(),
        notes,
    };
    vec![items, domains]
}

pub fn switch_state_text(state: &SwitchState) -> String {
    match state {
        SwitchState::Off => "off".to_string(),
        SwitchState::Everyone => "on for everyone".to_string(),
        SwitchState::Groups { only, except } => {
            let mut parts = Vec::new();
            if !only.is_empty() {
                parts.push(format!("on for {}", only.join(", ")));
            }
            if !except.is_empty() {
                parts.push(format!("not for {}", except.join(", ")));
            }
            parts.join("; ")
        }
    }
}

pub fn switch_sheet(switches: &[TenantSwitch], complete: bool) -> Sheet {
    Sheet {
        title: "Tenant settings".to_string(),
        columns: vec!["group", "setting", "state", "can_be_overridden", "name"],
        rows: switches
            .iter()
            .map(|s| {
                vec![
                    s.group.clone().unwrap_or_default(),
                    s.title.clone(),
                    switch_state_text(&s.state),
                    if s.overridable { "yes" } else { "" }.to_string(),
                    s.name.clone(),
                ]
            })
            .collect(),
        notes: (!complete)
            .then(|| "The list was read only in part.".to_string())
            .into_iter()
            .collect(),
    }
}

pub fn cause_text(cause: Cause) -> &'static str {
    match cause {
        Cause::TenantSwitchOff => "A Fabric administrator turned this feature off for the tenant.",
        Cause::ServicePrincipalsBlocked => {
            "A tenant setting does not let service principals make this call."
        }
        Cause::FeatureUnavailable => {
            "The feature is not available here. Region, capacity, licence or a tenant setting can be the reason."
        }
        Cause::MissingPermission => {
            "The caller lacks a role or permission on this workspace or item."
        }
        Cause::NotAnAdministrator => {
            "This is an admin API. It answers Fabric administrators, and service principals an administrator allowed."
        }
        Cause::MissingScope => "The sign-in was not granted the scope this call needs.",
        Cause::SignInExpired => "The sign-in expired. Sign in again.",
        Cause::IdentityNotSupported => {
            "This kind of identity cannot make the call. A user or a service principal may be needed instead."
        }
        Cause::NotFoundOrHidden => "It does not exist, or the caller may not see it.",
        Cause::TooManyRequests => "Too many requests. Wait and try again.",
        Cause::CapacityExhausted => "The capacity is over its limit. Wait, or scale it up.",
        Cause::Unknown => "The error does not name its cause.",
    }
}

pub fn diagnosis_sheet(error: &ServiceError, d: &Diagnosis) -> Sheet {
    let mut notes = vec![
        cause_text(d.cause).to_string(),
        match d.confidence {
            Confidence::Documented => "Basis: Microsoft documents this error code.",
            Confidence::NamedByCode => {
                "Basis: the error code's name. Microsoft's reference does not list it."
            }
            Confidence::Possible => "Basis: a guess from the status and address. Not confirmed.",
        }
        .to_string(),
    ];
    if let Some(code) = &error.code {
        notes.push(format!("Error code: {code}"));
    }
    if let Some(id) = &error.request_id {
        notes.push(format!("Request ID: {id}"));
    }
    if !d.settings.is_empty() {
        notes.push(
            "The settings below are worth checking. The error does not name a setting.".to_string(),
        );
    }
    Sheet {
        title: "Why was this refused?".to_string(),
        columns: vec!["setting_to_check", "state"],
        rows: d
            .settings
            .iter()
            .map(|s| {
                vec![
                    s.title.to_string(),
                    s.state
                        .as_ref()
                        .map_or_else(|| "not read".to_string(), switch_state_text),
                ]
            })
            .collect(),
        notes,
    }
}

/// What an audit answer cannot tell, for every surface that prints one.
pub const AUDIT_CAVEAT: &str = "Only recorded events appear. Auditing is off by default, records only its configured events, and can drop events under heavy load.";

pub fn audit_sheet(records: &[AuditRecord], complete: bool) -> Sheet {
    let mut notes = vec![AUDIT_CAVEAT.to_string()];
    if !complete {
        notes.push("More records exist than were read. Narrow the time range.".to_string());
    }
    let text = |v: &Option<String>| v.clone().unwrap_or_default();
    Sheet {
        title: "SQL audit log".to_string(),
        columns: vec![
            "time_utc",
            "action",
            "allowed",
            "principal",
            "database",
            "object",
            "statement",
            "sequence",
            "client_ip",
            "application",
            "duration_ms",
            "rows_returned",
            "rows_affected",
        ],
        rows: records
            .iter()
            .map(|r| {
                vec![
                    r.time.clone(),
                    action_name(&r.action).unwrap_or(&r.action).to_string(),
                    r.allowed
                        .map_or("", |a| if a { "yes" } else { "no" })
                        .to_string(),
                    text(&r.principal),
                    text(&r.database),
                    text(&r.object),
                    text(&r.statement),
                    r.sequence.to_string(),
                    text(&r.client_ip),
                    text(&r.application),
                    text(&r.duration_ms),
                    text(&r.rows_returned),
                    text(&r.rows_affected),
                ]
            })
            .collect(),
        notes,
    }
}

#[cfg(test)]
mod tests {
    use super::super::sample;
    use super::super::security::item_security;
    use super::*;
    use chrono::DateTime;

    #[test]
    fn every_format_says_access_may_be_wider() {
        let item = crate::sample::sample_inventory(DateTime::UNIX_EPOCH)
            .items
            .remove(0);
        let reads = sample::sample_item_reads(&item, false, DateTime::UNIX_EPOCH);
        let sheets = [
            security_sheet(&item_security(&reads)),
            restriction_sheet(&sample::sample_restrictions(&reads)),
        ];
        for format in [
            ExportFormat::Csv,
            ExportFormat::Markdown,
            ExportFormat::Json,
        ] {
            let text = render(&sheets, format);
            assert!(text.contains("Access may be wider than shown."));
            assert!(!text.to_lowercase().contains("no access"));
        }
    }

    #[test]
    fn statements_cannot_start_a_formula_in_a_spreadsheet() {
        let mut records = sample::sample_audit(DateTime::UNIX_EPOCH);
        records[0].statement = Some("=1+1".into());
        let csv = render(&[audit_sheet(&records, true)], ExportFormat::Csv);
        assert!(csv.contains("'=1+1"));
        assert!(csv.contains("Only recorded events appear"));
    }

    #[test]
    fn a_guess_is_called_a_guess() {
        let error = ServiceError {
            status: Some(403),
            ..ServiceError::default()
        };
        let sheet = diagnosis_sheet(&error, &super::super::error_map::diagnose(&error, None));
        assert!(sheet.notes.iter().any(|n| n.contains("Not confirmed")));
    }
}
