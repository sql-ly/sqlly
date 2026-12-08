use std::collections::BTreeMap;
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::notebook_security::find_secrets;

use super::core::{
    Decision, Effect, EvidenceCategory, EvidenceCompleteness, MaskKind, NativeId, PolicyCommand,
    PolicyModality, SecuritySnapshot,
};
use super::scenarios::{ComparisonReport, RiskFinding};

pub const REDACTED_MARKER: &str = "<redacted>";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportFormat {
    Markdown,
    Json,
    Csv,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportOptions {
    pub format: ReportFormat,
    pub redact_secrets: bool,
    pub redact_policy_literals: bool,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            format: ReportFormat::Markdown,
            redact_secrets: true,
            redact_policy_literals: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportedSecurityReport {
    pub format: ReportFormat,
    pub body: String,
    pub redacted_items_count: usize,
    pub scope_summary: String,
    pub limitations: Vec<String>,
}

static REDIS_HASH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(^|\s)#[0-9a-fA-F]{64}\b").expect("redis hash regex"));

static POLICY_STRING_LITERAL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"N?'(?:[^']|'')+'").expect("sql literal regex"));

/// Replaces each `(start, end)` span of `text` with [`REDACTED_MARKER`]. Spans may arrive
/// unsorted and may overlap or touch; overlapping ones merge into one redaction, so the tail of a
/// longer secret can never leak past a shorter finding that starts at the same place.
fn splice_redactions(text: &str, spans: &[(usize, usize)]) -> (String, usize) {
    let mut sorted: Vec<(usize, usize)> = spans
        .iter()
        .map(|&(s, e)| (s.min(text.len()), e.min(text.len())))
        .filter(|(s, e)| s < e)
        .collect();
    sorted.sort_by_key(|&(s, e)| (s, std::cmp::Reverse(e)));
    let mut out = String::with_capacity(text.len());
    let mut count = 0;
    // End of the redaction span currently open, if any.
    let mut span_end: Option<usize> = None;
    for (start, end) in sorted {
        match span_end {
            Some(prev) if start <= prev => span_end = Some(prev.max(end)),
            _ => {
                out.push_str(&text[span_end.unwrap_or(0)..start]);
                out.push_str(REDACTED_MARKER);
                count += 1;
                span_end = Some(end);
            }
        }
    }
    out.push_str(&text[span_end.unwrap_or(0)..]);
    (out, count)
}

/// Scrubs credentials, tokens, private keys, password hashes, and optionally sensitive policy literals.
pub fn redact_sensitive_text(
    input: &str,
    redact_secrets_flag: bool,
    redact_literals: bool,
) -> (String, usize) {
    let mut text = input.to_string();
    let mut count = 0usize;

    if redact_secrets_flag {
        let spans: Vec<(usize, usize)> = find_secrets(&text)
            .into_iter()
            .map(|f| (f.start, f.end))
            .collect();
        if !spans.is_empty() {
            let (rebuilt, n) = splice_redactions(&text, &spans);
            text = rebuilt;
            count += n;
        }

        // `key=value` / JSON `"password": "..."` pairs the token detectors do not cover.
        let fields = sqlly_core::redact_secrets(&text);
        if fields != text {
            count += 1;
            text = fields;
        }

        let after_hash = REDIS_HASH_RE.replace_all(&text, |caps: &regex::Captures<'_>| {
            count += 1;
            format!("{}{}", &caps[1], REDACTED_MARKER)
        });
        text = after_hash.into_owned();
    }

    if redact_literals {
        let after_lit =
            POLICY_STRING_LITERAL_RE.replace_all(&text, |caps: &regex::Captures<'_>| {
                let matched = &caps[0];
                // Keep well-known session key names readable while scrubbing literal comparison secrets/IDs.
                let inner = matched.trim_start_matches(['N', 'n']).trim_matches('\'');
                if inner.starts_with("app.")
                    || inner.eq_ignore_ascii_case("TenantId")
                    || inner.eq_ignore_ascii_case("USERENV")
                    || inner.eq_ignore_ascii_case("SESSION_USER")
                {
                    matched.to_string()
                } else {
                    count += 1;
                    format!("'{REDACTED_MARKER}'")
                }
            });
        text = after_lit.into_owned();
    }

    (text, count)
}

/// Exports a review in the requested format. JSON uses [`JsonExportDetail::Curated`]; see
/// [`export_security_review_with_detail`] to opt into more free text.
pub fn export_security_review(
    snapshot: &SecuritySnapshot,
    decisions: &[Decision],
    findings: &[RiskFinding],
    comparison: Option<&ComparisonReport>,
    options: &ExportOptions,
) -> ExportedSecurityReport {
    build_report(
        snapshot,
        decisions,
        findings,
        comparison,
        options,
        JsonExportDetail::Curated,
    )
}

fn build_report(
    snapshot: &SecuritySnapshot,
    decisions: &[Decision],
    findings: &[RiskFinding],
    comparison: Option<&ComparisonReport>,
    options: &ExportOptions,
    detail: JsonExportDetail,
) -> ExportedSecurityReport {
    let mut redactions = 0usize;
    let mut scrub = |raw: &str, scrub_lit: bool| -> String {
        let (out, n) = redact_sensitive_text(raw, options.redact_secrets, scrub_lit);
        redactions += n;
        out
    };

    let scope_summary = format!(
        "connection={} ({:?}), scope={}, collector={}, incomplete={}",
        snapshot.connection_name,
        snapshot.database_type,
        snapshot.scope.display_path(),
        snapshot.collector_identity,
        snapshot.has_incomplete_discovery()
    );

    let mut limitations = Vec::new();
    if snapshot.has_incomplete_discovery() {
        limitations.push(
            "Snapshot discovery is incomplete; missing catalog visibility is never reported as clean."
                .to_string(),
        );
    }
    for err in &snapshot.partial_errors {
        limitations.push(scrub(err, false));
    }
    limitations.push(
        "Passwords, password hashes, private keys, tokens, connection strings, and production row values are excluded by default."
            .to_string(),
    );

    let body = match options.format {
        ReportFormat::Markdown => render_markdown(
            snapshot,
            decisions,
            findings,
            comparison,
            &scope_summary,
            &limitations,
            options.redact_policy_literals,
            &mut scrub,
        ),
        ReportFormat::Json => render_json(
            snapshot,
            decisions,
            findings,
            comparison,
            &scope_summary,
            &limitations,
            options,
            detail,
            &mut scrub,
        ),
        ReportFormat::Csv => render_csv(
            snapshot,
            decisions,
            findings,
            options.redact_policy_literals,
            &mut scrub,
        ),
    };

    ExportedSecurityReport {
        format: options.format,
        body,
        redacted_items_count: redactions,
        scope_summary,
        limitations,
    }
}

#[allow(clippy::too_many_arguments)]
fn render_markdown(
    snapshot: &SecuritySnapshot,
    decisions: &[Decision],
    findings: &[RiskFinding],
    comparison: Option<&ComparisonReport>,
    scope_summary: &str,
    limitations: &[String],
    redact_literals: bool,
    scrub: &mut impl FnMut(&str, bool) -> String,
) -> String {
    let mut md = String::new();
    md.push_str("# SQLLY Security Simulator Review\n\n");
    md.push_str(&format!(
        "- Snapshot ID: `{}`\n",
        scrub(&snapshot.id, false)
    ));
    md.push_str(&format!(
        "- Engine: `{:?}` (`{}`)\n",
        snapshot.database_type,
        scrub(&snapshot.engine_version.raw, false)
    ));
    md.push_str(&format!(
        "- Captured (UTC): `{}`\n",
        snapshot.captured_at_utc
    ));
    md.push_str(&format!("- Scope: `{}`\n", scrub(scope_summary, false)));
    md.push_str(&format!(
        "- Inventory counts (discovered scope only): {} principals, {} resources, {} grants, {} memberships, {} policies\n\n",
        snapshot.principals.len(),
        snapshot.resources.len(),
        snapshot.grants.len(),
        snapshot.memberships.len(),
        snapshot.policies.len()
    ));

    md.push_str("## Limitations and Evidence Scope\n\n");
    for lim in limitations {
        md.push_str(&format!("- {lim}\n"));
    }
    md.push('\n');

    if !findings.is_empty() {
        md.push_str("## Risk Findings\n\n");
        for f in findings {
            let status = if f.suppressed { " (Suppressed)" } else { "" };
            md.push_str(&format!(
                "### [{}] {}{}\n\n",
                f.severity.code(),
                scrub(&f.title, redact_literals),
                status
            ));
            md.push_str(&format!(
                "- Rule: `{}` | Confidence: `{:?}`\n",
                f.rule_id, f.confidence
            ));
            md.push_str(&format!(
                "- Rationale: {}\n",
                scrub(&f.rationale, redact_literals)
            ));
            md.push_str(&format!(
                "- Suggested remediation: {}\n\n",
                scrub(&f.suggested_remediation, redact_literals)
            ));
        }
    }

    if !decisions.is_empty() {
        md.push_str("## Evaluated Access Decisions\n\n");
        md.push_str("| Principal | Action | Resource | Outcome | Row Access | Column Access | Verification | Trace |\n");
        md.push_str("|---|---|---|---|---|---|---|---|\n");
        for d in decisions {
            md.push_str(&format!(
                "| `{}` | `{}` | `{}` | {} | `{}` | `{}` | `{}` | {} |\n",
                scrub(d.principal.as_str(), false),
                scrub(d.action.as_str(), false),
                scrub(d.resource.as_str(), false),
                d.authorization.code(),
                d.row_access.code(),
                d.column_access.code(),
                d.verification.code(),
                scrub(&d.summary_chain(), redact_literals)
            ));
        }
        md.push('\n');
    }

    if let Some(comp) = comparison {
        md.push_str("## Comparison Summary\n\n");
        md.push_str(&format!(
            "Comparing `{}` -> `{}`: {} affected principals, {} affected resources.\n\n",
            scrub(&comp.label_before, false),
            scrub(&comp.label_after, false),
            comp.affected_principals.len(),
            comp.affected_resources.len()
        ));
        for e in comp
            .entries
            .iter()
            .filter(|e| e.transition != super::scenarios::DiffTransition::Unchanged)
        {
            md.push_str(&format!(
                "- `{}` `{}` on `{}`: `{}` -> `{}` ({})\n",
                scrub(e.principal.as_str(), false),
                scrub(e.action.as_str(), false),
                scrub(e.resource.as_str(), false),
                e.before.code(),
                e.after.code(),
                e.transition.code()
            ));
        }
    }

    md
}

/// How much free text the JSON export carries. Markdown and CSV are always curated.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JsonExportDetail {
    /// Identifiers, outcomes, counts and scrubbed summaries only. Decision evidence, mask
    /// expressions, completeness reasons, catalog provenance, engine configuration and routine
    /// bodies are left out.
    #[default]
    Curated,
    /// Also includes decision evidence, completeness reasons and mask expressions, each still
    /// passed through the secret and literal scrubbers. The raw snapshot is never exported.
    IncludeFreeText,
}

/// [`export_security_review`] with an explicit opt-in for extra JSON detail.
pub fn export_security_review_with_detail(
    snapshot: &SecuritySnapshot,
    decisions: &[Decision],
    findings: &[RiskFinding],
    comparison: Option<&ComparisonReport>,
    options: &ExportOptions,
    detail: JsonExportDetail,
) -> ExportedSecurityReport {
    build_report(snapshot, decisions, findings, comparison, options, detail)
}

#[derive(Serialize)]
struct JsonReport {
    report_version: u32,
    snapshot_id: String,
    database_type: String,
    engine_version: JsonEngineVersion,
    captured_at_utc: String,
    scope_summary: String,
    incomplete_discovery: bool,
    limitations: Vec<String>,
    completeness: BTreeMap<String, JsonCompleteness>,
    inventory: JsonInventory,
    principals: Vec<JsonPrincipal>,
    grants: Vec<JsonGrant>,
    memberships: Vec<JsonMembership>,
    policies: Vec<JsonPolicy>,
    masks: Vec<JsonMask>,
    decisions: Vec<JsonDecision>,
    findings: Vec<JsonFinding>,
    comparison: Option<JsonComparison>,
}

#[derive(Serialize)]
struct JsonEngineVersion {
    raw: String,
    major: Option<u32>,
    minor: Option<u32>,
    is_managed_cloud: bool,
}

#[derive(Serialize)]
struct JsonCompleteness {
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

#[derive(Serialize)]
struct JsonInventory {
    principals: usize,
    resources: usize,
    grants: usize,
    memberships: usize,
    policies: usize,
    masks: usize,
}

#[derive(Serialize)]
struct JsonPrincipal {
    id: String,
    kind: &'static str,
    can_login: bool,
    is_disabled: bool,
    is_superuser: bool,
    bypass_rls: bool,
}

#[derive(Serialize)]
struct JsonGrant {
    subject: String,
    resource: String,
    action: String,
    columns: Vec<String>,
    effect: Effect,
    delegable: bool,
    is_default_acl: bool,
    is_future_grant: bool,
}

#[derive(Serialize)]
struct JsonMembership {
    member: String,
    role: String,
    inherit: bool,
    admin_option: bool,
}

#[derive(Serialize)]
struct JsonPolicy {
    id: String,
    name: String,
    resource: String,
    enabled: bool,
    modality: PolicyModality,
    command: PolicyCommand,
    target_roles: Vec<String>,
    using_predicate: Option<String>,
    check_predicate: Option<String>,
}

#[derive(Serialize)]
struct JsonMask {
    resource: String,
    column: String,
    kind: MaskKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    mask_expression: Option<String>,
}

#[derive(Serialize)]
struct JsonDecision {
    principal: String,
    resource: String,
    action: String,
    column: Option<String>,
    authorization: &'static str,
    row_access: &'static str,
    column_access: &'static str,
    write_check_access: &'static str,
    verification: &'static str,
    delegable: bool,
    cycle_detected: bool,
    trace: String,
    winning_chains: Vec<Vec<String>>,
    applied_policies: Vec<String>,
    applied_masks: Vec<String>,
    limitations: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    evidence: Option<Vec<JsonEvidence>>,
}

#[derive(Serialize)]
struct JsonEvidence {
    category: EvidenceCategory,
    summary: String,
    source: String,
    is_runtime_observed: bool,
}

#[derive(Serialize)]
struct JsonFinding {
    rule_id: String,
    severity: &'static str,
    confidence: String,
    title: String,
    rationale: String,
    suggested_remediation: String,
    affected_principals: Vec<String>,
    affected_resources: Vec<String>,
    suppressed: bool,
}

#[derive(Serialize)]
struct JsonComparison {
    label_before: String,
    label_after: String,
    affected_principals: usize,
    affected_resources: usize,
    changes: Vec<JsonComparisonEntry>,
}

#[derive(Serialize)]
struct JsonComparisonEntry {
    principal: String,
    resource: String,
    action: String,
    before: &'static str,
    after: &'static str,
    transition: &'static str,
}

#[allow(clippy::too_many_arguments)]
fn render_json(
    snapshot: &SecuritySnapshot,
    decisions: &[Decision],
    findings: &[RiskFinding],
    comparison: Option<&ComparisonReport>,
    scope_summary: &str,
    limitations: &[String],
    options: &ExportOptions,
    detail: JsonExportDetail,
    scrub: &mut impl FnMut(&str, bool) -> String,
) -> String {
    let lit = options.redact_policy_literals;
    let full = detail == JsonExportDetail::IncludeFreeText;
    let ids = |v: &[NativeId], scrub: &mut dyn FnMut(&str, bool) -> String| -> Vec<String> {
        v.iter().map(|n| scrub(n.as_str(), false)).collect()
    };

    let mut completeness = BTreeMap::new();
    for (cat, c) in &snapshot.completeness {
        let (status, reason) = match c {
            EvidenceCompleteness::Complete => ("complete", None),
            EvidenceCompleteness::Partial { reason } => ("partial", Some(reason)),
            EvidenceCompleteness::Unavailable { reason } => ("unavailable", Some(reason)),
        };
        completeness.insert(
            format!("{cat:?}"),
            JsonCompleteness {
                status,
                reason: reason.filter(|_| full).map(|r| scrub(r, lit)),
            },
        );
    }

    let doc = JsonReport {
        report_version: 2,
        snapshot_id: scrub(&snapshot.id, false),
        database_type: format!("{:?}", snapshot.database_type),
        engine_version: JsonEngineVersion {
            raw: scrub(&snapshot.engine_version.raw, false),
            major: snapshot.engine_version.major,
            minor: snapshot.engine_version.minor,
            is_managed_cloud: snapshot.engine_version.is_managed_cloud,
        },
        captured_at_utc: snapshot.captured_at_utc.clone(),
        scope_summary: scrub(scope_summary, false),
        incomplete_discovery: snapshot.has_incomplete_discovery(),
        limitations: limitations.to_vec(),
        completeness,
        inventory: JsonInventory {
            principals: snapshot.principals.len(),
            resources: snapshot.resources.len(),
            grants: snapshot.grants.len(),
            memberships: snapshot.memberships.len(),
            policies: snapshot.policies.len(),
            masks: snapshot.masks.len(),
        },
        principals: snapshot
            .principals
            .iter()
            .map(|p| JsonPrincipal {
                id: scrub(p.id.as_str(), false),
                kind: p.kind.code(),
                can_login: p.attributes.can_login,
                is_disabled: p.attributes.is_disabled,
                is_superuser: p.attributes.is_superuser,
                bypass_rls: p.attributes.bypass_rls,
            })
            .collect(),
        grants: snapshot
            .grants
            .iter()
            .map(|g| JsonGrant {
                subject: scrub(g.subject.as_str(), false),
                resource: scrub(g.resource.as_str(), false),
                action: scrub(g.action.as_str(), false),
                columns: g.columns.iter().map(|c| scrub(c, false)).collect(),
                effect: g.effect,
                delegable: g.delegable,
                is_default_acl: g.is_default_acl,
                is_future_grant: g.is_future_grant,
            })
            .collect(),
        memberships: snapshot
            .memberships
            .iter()
            .map(|m| JsonMembership {
                member: scrub(m.member.as_str(), false),
                role: scrub(m.role.as_str(), false),
                inherit: m.options.inherit,
                admin_option: m.options.admin_option,
            })
            .collect(),
        policies: snapshot
            .policies
            .iter()
            .map(|p| JsonPolicy {
                id: scrub(p.id.as_str(), false),
                name: scrub(&p.name, false),
                resource: scrub(p.resource.as_str(), false),
                enabled: p.enabled,
                modality: p.modality,
                command: p.command,
                target_roles: ids(&p.target_roles, scrub),
                using_predicate: p.using_predicate.as_deref().map(|u| scrub(u, lit)),
                check_predicate: p.check_predicate.as_deref().map(|c| scrub(c, lit)),
            })
            .collect(),
        masks: snapshot
            .masks
            .iter()
            .map(|m| JsonMask {
                resource: scrub(m.resource.as_str(), false),
                column: scrub(&m.column, false),
                kind: m.kind,
                mask_expression: full.then(|| scrub(&m.mask_expression, lit)),
            })
            .collect(),
        decisions: decisions
            .iter()
            .map(|d| JsonDecision {
                principal: scrub(d.principal.as_str(), false),
                resource: scrub(d.resource.as_str(), false),
                action: scrub(d.action.as_str(), false),
                column: d.column.as_deref().map(|c| scrub(c, false)),
                authorization: d.authorization.code(),
                row_access: d.row_access.code(),
                column_access: d.column_access.code(),
                write_check_access: d.write_check_access.code(),
                verification: d.verification.code(),
                delegable: d.delegable,
                cycle_detected: d.cycle_detected,
                trace: scrub(&d.summary_chain(), lit),
                winning_chains: d
                    .winning_paths
                    .iter()
                    .map(|p| ids(&p.chain, scrub))
                    .collect(),
                applied_policies: d.applied_policies.iter().map(|p| scrub(p, lit)).collect(),
                applied_masks: d.applied_masks.iter().map(|m| scrub(m, false)).collect(),
                limitations: d.limitations.iter().map(|l| scrub(l, lit)).collect(),
                evidence: full.then(|| {
                    d.evidence
                        .iter()
                        .map(|e| JsonEvidence {
                            category: e.category,
                            summary: scrub(&e.summary, lit),
                            source: scrub(&e.source, lit),
                            is_runtime_observed: e.is_runtime_observed,
                        })
                        .collect()
                }),
            })
            .collect(),
        findings: findings
            .iter()
            .map(|f| JsonFinding {
                rule_id: f.rule_id.clone(),
                severity: f.severity.code(),
                confidence: format!("{:?}", f.confidence),
                title: scrub(&f.title, lit),
                rationale: scrub(&f.rationale, lit),
                suggested_remediation: scrub(&f.suggested_remediation, lit),
                affected_principals: ids(&f.affected_principals, scrub),
                affected_resources: ids(&f.affected_resources, scrub),
                suppressed: f.suppressed,
            })
            .collect(),
        comparison: comparison.map(|c| JsonComparison {
            label_before: scrub(&c.label_before, false),
            label_after: scrub(&c.label_after, false),
            affected_principals: c.affected_principals.len(),
            affected_resources: c.affected_resources.len(),
            changes: c
                .entries
                .iter()
                .filter(|e| e.transition != super::scenarios::DiffTransition::Unchanged)
                .map(|e| JsonComparisonEntry {
                    principal: scrub(e.principal.as_str(), false),
                    resource: scrub(e.resource.as_str(), false),
                    action: scrub(e.action.as_str(), false),
                    before: e.before.code(),
                    after: e.after.code(),
                    transition: e.transition.code(),
                })
                .collect(),
        }),
    };
    serde_json::to_string_pretty(&doc).unwrap_or_else(|_| "{}".to_string())
}

fn render_csv(
    snapshot: &SecuritySnapshot,
    decisions: &[Decision],
    findings: &[RiskFinding],
    redact_literals: bool,
    scrub: &mut impl FnMut(&str, bool) -> String,
) -> String {
    let mut csv = String::from(
        "record_type,snapshot_id,engine_version,captured_at_utc,principal,resource,action,outcome,row_access,column_access,verification,detail\n",
    );
    for d in decisions {
        let cols = [
            "decision".to_string(),
            csv_cell(&scrub(&snapshot.id, false)),
            csv_cell(&scrub(&snapshot.engine_version.raw, false)),
            csv_cell(&snapshot.captured_at_utc),
            csv_cell(&scrub(d.principal.as_str(), false)),
            csv_cell(&scrub(d.resource.as_str(), false)),
            csv_cell(&scrub(d.action.as_str(), false)),
            csv_cell(d.authorization.code()),
            csv_cell(d.row_access.code()),
            csv_cell(d.column_access.code()),
            csv_cell(d.verification.code()),
            csv_cell(&scrub(&d.summary_chain(), redact_literals)),
        ];
        csv.push_str(&cols.join(","));
        csv.push('\n');
    }
    for f in findings {
        let cols = [
            "finding".to_string(),
            csv_cell(&scrub(&snapshot.id, false)),
            csv_cell(&scrub(&snapshot.engine_version.raw, false)),
            csv_cell(&snapshot.captured_at_utc),
            csv_cell(
                &f.affected_principals
                    .iter()
                    .map(|p| p.as_str())
                    .collect::<Vec<_>>()
                    .join(";"),
            ),
            csv_cell(
                &f.affected_resources
                    .iter()
                    .map(|r| r.as_str())
                    .collect::<Vec<_>>()
                    .join(";"),
            ),
            csv_cell(&f.rule_id),
            csv_cell(f.severity.code()),
            String::new(),
            String::new(),
            String::new(),
            csv_cell(&scrub(&f.title, redact_literals)),
        ];
        csv.push_str(&cols.join(","));
        csv.push('\n');
    }
    csv
}

fn csv_cell(val: &str) -> String {
    let guarded = if matches!(val.as_bytes().first(), Some(b'=' | b'+' | b'-' | b'@')) {
        format!("'{val}")
    } else {
        val.to_string()
    };
    if guarded.contains(',') || guarded.contains('"') || guarded.contains('\n') {
        format!("\"{}\"", guarded.replace('"', "\"\""))
    } else {
        guarded
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlapping_and_unsorted_spans_never_leak_a_tail() {
        let text = "token=abcdefghij rest";
        // A short finding inside a longer one, listed first and out of order.
        let (out, n) = splice_redactions(text, &[(6, 9), (0, 16), (3, 12)]);
        assert_eq!(out, format!("{REDACTED_MARKER} rest"));
        assert_eq!(n, 1);
    }

    #[test]
    fn touching_spans_merge_and_disjoint_spans_stay_separate() {
        let text = "aaaa bbbb cccc";
        let (out, n) = splice_redactions(text, &[(0, 4), (4, 9), (10, 14)]);
        assert_eq!(out, format!("{REDACTED_MARKER} {REDACTED_MARKER}"));
        assert_eq!(n, 2);
    }

    #[test]
    fn password_pairs_are_scrubbed_with_tokens() {
        let (out, n) =
            redact_sensitive_text("Server=db;User Id=sa;Password=Hunter2!;", true, false);
        assert!(!out.contains("Hunter2"), "{out}");
        assert!(n >= 1);
    }
}
