//! Blast-radius impact analysis for tables and columns across FKs, indexes,
//! views, routines and triggers.

use std::fmt::Write as _;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImpactRisk {
    Low,
    Medium,
    High,
}

impl ImpactRisk {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeObjectRef {
    pub kind: String,
    pub name: String,
    pub matched_on: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImpactReport {
    pub table: String,
    pub column: Option<String>,
    pub inbound_foreign_keys: Vec<String>,
    pub outbound_foreign_keys: Vec<String>,
    pub affected_indexes: Vec<String>,
    pub referencing_code_objects: Vec<CodeObjectRef>,
    pub risk: ImpactRisk,
    pub risk_reasons: Vec<String>,
}

/// Case-insensitive word-boundary identifier match so `id` does not match
/// `order_id` or `valid`.
pub fn identifier_mentioned(haystack: &str, needle: &str) -> bool {
    let needle_trimmed = needle.trim();
    if needle_trimmed.is_empty() {
        return false;
    }
    let h = haystack.to_ascii_lowercase();
    let n = needle_trimmed.to_ascii_lowercase();
    let bytes = h.as_bytes();
    let nlen = n.len();
    let mut start = 0usize;
    while let Some(pos) = h[start..].find(&n) {
        let abs = start + pos;
        let before_ok = abs == 0 || !is_ident_byte(bytes[abs - 1]);
        let after_idx = abs + nlen;
        let after_ok = after_idx >= bytes.len() || !is_ident_byte(bytes[after_idx]);
        if before_ok && after_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

pub fn build_impact_report(
    table: String,
    column: Option<String>,
    inbound_foreign_keys: Vec<String>,
    outbound_foreign_keys: Vec<String>,
    affected_indexes: Vec<String>,
    referencing_code_objects: Vec<CodeObjectRef>,
) -> ImpactReport {
    let mut risk = ImpactRisk::Low;
    let mut risk_reasons = Vec::new();

    if !inbound_foreign_keys.is_empty() {
        risk = ImpactRisk::High;
        risk_reasons.push(format!(
            "{} inbound foreign key(s) reference this target",
            inbound_foreign_keys.len()
        ));
    }
    if !referencing_code_objects.is_empty() {
        if risk != ImpactRisk::High {
            risk = if referencing_code_objects.len() >= 3 {
                ImpactRisk::High
            } else {
                ImpactRisk::Medium
            };
        }
        risk_reasons.push(format!(
            "{} view(s)/routine(s)/trigger(s) reference this target in their definition",
            referencing_code_objects.len()
        ));
    }
    if !affected_indexes.is_empty() {
        if risk == ImpactRisk::Low {
            risk = ImpactRisk::Medium;
        }
        risk_reasons.push(format!(
            "{} index(es) include this target",
            affected_indexes.len()
        ));
    }
    if risk_reasons.is_empty() {
        risk_reasons.push(
            "No inbound foreign keys, indexes, or inspected code-object references found.".into(),
        );
    }

    ImpactReport {
        table,
        column,
        inbound_foreign_keys,
        outbound_foreign_keys,
        affected_indexes,
        referencing_code_objects,
        risk,
        risk_reasons,
    }
}

pub fn format_impact_report(report: &ImpactReport) -> String {
    let mut out = String::new();
    match &report.column {
        Some(col) => {
            let _ = writeln!(out, "# Impact Analysis: `{}`.`{col}`", report.table);
        }
        None => {
            let _ = writeln!(out, "# Impact Analysis: `{}`", report.table);
        }
    }
    let _ = writeln!(out, "- Estimated risk: **{}**", report.risk.as_str());
    for reason in &report.risk_reasons {
        let _ = writeln!(out, "- {reason}");
    }
    out.push('\n');

    if !report.inbound_foreign_keys.is_empty() {
        out.push_str("## Inbound Foreign Keys (depend on this target)\n");
        for fk in &report.inbound_foreign_keys {
            let _ = writeln!(out, "- {fk}");
        }
        out.push('\n');
    }
    if !report.outbound_foreign_keys.is_empty() {
        out.push_str("## Outbound Foreign Keys\n");
        for fk in &report.outbound_foreign_keys {
            let _ = writeln!(out, "- {fk}");
        }
        out.push('\n');
    }
    if !report.affected_indexes.is_empty() {
        out.push_str("## Affected Indexes\n");
        for idx in &report.affected_indexes {
            let _ = writeln!(out, "- {idx}");
        }
        out.push('\n');
    }
    if !report.referencing_code_objects.is_empty() {
        out.push_str("## Referencing Views, Routines & Triggers\n");
        for obj in &report.referencing_code_objects {
            let _ = writeln!(
                out,
                "- {} `{}` (matched `{}`)",
                obj.kind, obj.name, obj.matched_on
            );
        }
        out.push('\n');
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifier_match_respects_word_boundaries() {
        let sql = "CREATE VIEW active_orders AS SELECT o.order_id, o.customer_id FROM orders o";
        assert!(identifier_mentioned(sql, "orders"));
        assert!(identifier_mentioned(sql, "customer_id"));
        assert!(!identifier_mentioned(sql, "id"));
        assert!(!identifier_mentioned(sql, "order"));
    }

    #[test]
    fn inbound_fk_raises_risk_to_high() {
        let report = build_impact_report(
            "customers".into(),
            Some("id".into()),
            vec!["orders.customer_id -> customers.id".into()],
            vec![],
            vec!["PRIMARY (id)".into()],
            vec![CodeObjectRef {
                kind: "view".into(),
                name: "v_customer_totals".into(),
                matched_on: "customers + id".into(),
            }],
        );
        assert_eq!(report.risk, ImpactRisk::High);
        let md = format_impact_report(&report);
        assert!(md.contains("Estimated risk: **high**"));
        assert!(md.contains("v_customer_totals"));
    }
}
