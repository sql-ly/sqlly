//! Query plan A/B comparison and index health advisor for MCP tools.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use sqlly_intel::plans::{ExecutionPlan, findings_for_plan, operator_rows};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanVerdict {
    Improved,
    Regressed,
    Equivalent,
    Inconclusive,
}

impl PlanVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Improved => "improved",
            Self::Regressed => "regressed",
            Self::Equivalent => "equivalent",
            Self::Inconclusive => "inconclusive",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlanMetrics {
    pub total_cost: Option<f64>,
    pub estimated_rows: Option<f64>,
    pub operator_count: usize,
    pub full_scan_count: usize,
    pub index_scan_count: usize,
    pub findings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlanComparison {
    pub baseline: PlanMetrics,
    pub candidate: PlanMetrics,
    pub cost_delta_pct: Option<f64>,
    pub rows_delta_pct: Option<f64>,
    pub resolved_findings: Vec<String>,
    pub new_findings: Vec<String>,
    pub verdict: PlanVerdict,
}

pub fn summarize_plans(plans: &[ExecutionPlan]) -> PlanMetrics {
    let mut total_cost: Option<f64> = None;
    let mut estimated_rows: Option<f64> = None;
    let mut operator_count = 0usize;
    let mut full_scan_count = 0usize;
    let mut index_scan_count = 0usize;
    let mut findings = Vec::new();

    for plan in plans {
        if plan.total_subtree_cost > 0.0 {
            total_cost = Some(total_cost.unwrap_or(0.0) + plan.total_subtree_cost);
        }
        if let Some(n) = plan.nodes.first()
            && n.estimated_rows > 0.0
        {
            estimated_rows = Some(estimated_rows.unwrap_or(0.0) + n.estimated_rows);
        }
        for row in operator_rows(plan) {
            operator_count += 1;
            let op_lower = row.title.to_ascii_lowercase();
            if op_lower.contains("seq scan")
                || op_lower.contains("table scan")
                || op_lower.contains("full scan")
                || op_lower.starts_with("scan ")
            {
                full_scan_count += 1;
            } else if op_lower.contains("index") || op_lower.contains("search ") {
                index_scan_count += 1;
            }
        }
        for f in findings_for_plan(plan) {
            let label = format!("{:?}: {}", f.severity, f.summary);
            if !findings.contains(&label) {
                findings.push(label);
            }
        }
    }

    PlanMetrics {
        total_cost,
        estimated_rows,
        operator_count,
        full_scan_count,
        index_scan_count,
        findings,
    }
}

fn pct_delta(base: Option<f64>, cand: Option<f64>) -> Option<f64> {
    let (b, c) = (base?, cand?);
    if b.abs() < f64::EPSILON {
        return None;
    }
    Some(((c - b) / b) * 100.0)
}

pub fn compare_parsed_plans(
    baseline_plans: &[ExecutionPlan],
    candidate_plans: &[ExecutionPlan],
) -> PlanComparison {
    let baseline = summarize_plans(baseline_plans);
    let candidate = summarize_plans(candidate_plans);
    let cost_delta_pct = pct_delta(baseline.total_cost, candidate.total_cost);
    let rows_delta_pct = pct_delta(baseline.estimated_rows, candidate.estimated_rows);

    let base_set: BTreeSet<&str> = baseline.findings.iter().map(String::as_str).collect();
    let cand_set: BTreeSet<&str> = candidate.findings.iter().map(String::as_str).collect();
    let resolved_findings: Vec<String> = base_set
        .difference(&cand_set)
        .map(|s| (*s).to_string())
        .collect();
    let new_findings: Vec<String> = cand_set
        .difference(&base_set)
        .map(|s| (*s).to_string())
        .collect();

    let verdict = if let Some(delta) = cost_delta_pct {
        if delta <= -5.0 {
            PlanVerdict::Improved
        } else if delta >= 5.0 {
            PlanVerdict::Regressed
        } else if !resolved_findings.is_empty() && new_findings.is_empty() {
            PlanVerdict::Improved
        } else if !new_findings.is_empty() && resolved_findings.is_empty() {
            PlanVerdict::Regressed
        } else {
            PlanVerdict::Equivalent
        }
    } else if candidate.full_scan_count < baseline.full_scan_count
        && candidate.index_scan_count >= baseline.index_scan_count
    {
        PlanVerdict::Improved
    } else if candidate.full_scan_count > baseline.full_scan_count {
        PlanVerdict::Regressed
    } else if !resolved_findings.is_empty() && new_findings.is_empty() {
        PlanVerdict::Improved
    } else if !new_findings.is_empty() && resolved_findings.is_empty() {
        PlanVerdict::Regressed
    } else if baseline.operator_count == candidate.operator_count
        && baseline.full_scan_count == candidate.full_scan_count
        && baseline.index_scan_count == candidate.index_scan_count
    {
        PlanVerdict::Equivalent
    } else {
        PlanVerdict::Inconclusive
    };

    PlanComparison {
        baseline,
        candidate,
        cost_delta_pct,
        rows_delta_pct,
        resolved_findings,
        new_findings,
        verdict,
    }
}

pub fn format_plan_comparison(cmp: &PlanComparison) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# Query Plan A/B Comparison");
    let _ = writeln!(out, "- Verdict: **{}**\n", cmp.verdict.as_str());
    out.push_str("metric | baseline | candidate | delta\n");
    let fmt_opt = |v: Option<f64>| v.map(|x| format!("{x:.2}")).unwrap_or_else(|| "n/a".into());
    let fmt_pct = |v: Option<f64>| {
        v.map(|x| format!("{x:+.1}%"))
            .unwrap_or_else(|| "n/a".into())
    };
    let _ = writeln!(
        out,
        "estimated_cost | {} | {} | {}",
        fmt_opt(cmp.baseline.total_cost),
        fmt_opt(cmp.candidate.total_cost),
        fmt_pct(cmp.cost_delta_pct)
    );
    let _ = writeln!(
        out,
        "estimated_rows | {} | {} | {}",
        fmt_opt(cmp.baseline.estimated_rows),
        fmt_opt(cmp.candidate.estimated_rows),
        fmt_pct(cmp.rows_delta_pct)
    );
    let _ = writeln!(
        out,
        "operators | {} | {} | {:+}",
        cmp.baseline.operator_count,
        cmp.candidate.operator_count,
        cmp.candidate.operator_count as isize - cmp.baseline.operator_count as isize
    );
    let _ = writeln!(
        out,
        "full_scans | {} | {} | {:+}",
        cmp.baseline.full_scan_count,
        cmp.candidate.full_scan_count,
        cmp.candidate.full_scan_count as isize - cmp.baseline.full_scan_count as isize
    );
    let _ = writeln!(
        out,
        "index_scans | {} | {} | {:+}",
        cmp.baseline.index_scan_count,
        cmp.candidate.index_scan_count,
        cmp.candidate.index_scan_count as isize - cmp.baseline.index_scan_count as isize
    );

    if !cmp.resolved_findings.is_empty() {
        out.push_str("\n## Resolved Findings\n");
        for f in &cmp.resolved_findings {
            let _ = writeln!(out, "- {f}");
        }
    }
    if !cmp.new_findings.is_empty() {
        out.push_str("\n## New Findings\n");
        for f in &cmp.new_findings {
            let _ = writeln!(out, "- {f}");
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexSpec {
    pub table: String,
    pub name: String,
    pub columns: Vec<String>,
    pub is_unique: bool,
    pub is_primary: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FkSpec {
    pub table: String,
    pub name: String,
    pub columns: Vec<String>,
    pub ref_table: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedundantIndexFinding {
    pub table: String,
    pub redundant: String,
    pub covered_by: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexHealthReport {
    pub tables_inspected: usize,
    pub total_indexes: usize,
    pub unindexed_foreign_keys: Vec<FkSpec>,
    pub redundant_indexes: Vec<RedundantIndexFinding>,
    pub tables_without_primary_key: Vec<String>,
    pub indexes: Vec<IndexSpec>,
}

fn norm_cols(cols: &[String]) -> Vec<String> {
    cols.iter().map(|c| c.to_ascii_lowercase()).collect()
}

pub fn analyze_index_health(
    tables: &[String],
    primary_keys: &BTreeMap<String, Vec<String>>,
    indexes: Vec<IndexSpec>,
    foreign_keys: &[FkSpec],
) -> IndexHealthReport {
    let mut by_table: BTreeMap<String, Vec<&IndexSpec>> = BTreeMap::new();
    for idx in &indexes {
        by_table
            .entry(idx.table.to_ascii_lowercase())
            .or_default()
            .push(idx);
    }

    let mut tables_without_primary_key = Vec::new();
    for t in tables {
        let key = t.to_ascii_lowercase();
        let has_pk_map = primary_keys.get(&key).is_some_and(|c| !c.is_empty());
        let has_pk_idx = by_table
            .get(&key)
            .is_some_and(|v| v.iter().any(|i| i.is_primary));
        if !has_pk_map && !has_pk_idx {
            tables_without_primary_key.push(t.clone());
        }
    }

    let mut unindexed_foreign_keys = Vec::new();
    for fk in foreign_keys {
        let fk_cols = norm_cols(&fk.columns);
        if fk_cols.is_empty() {
            continue;
        }
        let key = fk.table.to_ascii_lowercase();
        let covered_by_index = by_table.get(&key).is_some_and(|idxs| {
            idxs.iter().any(|i| {
                let ic = norm_cols(&i.columns);
                ic.len() >= fk_cols.len() && ic[..fk_cols.len()] == fk_cols[..]
            })
        });
        let covered_by_pk = primary_keys.get(&key).is_some_and(|pk| {
            let pc = norm_cols(pk);
            pc.len() >= fk_cols.len() && pc[..fk_cols.len()] == fk_cols[..]
        });
        if !covered_by_index && !covered_by_pk {
            unindexed_foreign_keys.push(fk.clone());
        }
    }

    let mut redundant_indexes = Vec::new();
    for idxs in by_table.values() {
        for (i, a) in idxs.iter().enumerate() {
            if a.is_primary || a.columns.is_empty() {
                continue;
            }
            let ac = norm_cols(&a.columns);
            for (j, b) in idxs.iter().enumerate() {
                if i == j || b.columns.is_empty() {
                    continue;
                }
                let bc = norm_cols(&b.columns);
                if bc.len() < ac.len() || bc[..ac.len()] != ac[..] {
                    continue;
                }
                // A unique index on (a) is NOT made redundant by a non-unique index on (a, b).
                if a.is_unique && !(b.is_unique && bc.len() == ac.len()) {
                    continue;
                }
                // Avoid reporting both directions of an exact duplicate.
                if bc.len() == ac.len() && a.name > b.name && !b.is_primary {
                    continue;
                }
                let reason = if bc.len() == ac.len() {
                    format!(
                        "exact duplicate of `{}` on ({})",
                        b.name,
                        b.columns.join(", ")
                    )
                } else {
                    format!(
                        "leading prefix ({}) already covered by `{}` on ({})",
                        a.columns.join(", "),
                        b.name,
                        b.columns.join(", ")
                    )
                };
                redundant_indexes.push(RedundantIndexFinding {
                    table: a.table.clone(),
                    redundant: a.name.clone(),
                    covered_by: b.name.clone(),
                    reason,
                });
                break;
            }
        }
    }

    IndexHealthReport {
        tables_inspected: tables.len(),
        total_indexes: indexes.len(),
        unindexed_foreign_keys,
        redundant_indexes,
        tables_without_primary_key,
        indexes,
    }
}

pub fn format_index_health(report: &IndexHealthReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# Index Health Report");
    let _ = writeln!(out, "- Tables inspected: {}", report.tables_inspected);
    let _ = writeln!(out, "- Total indexes: {}", report.total_indexes);
    let _ = writeln!(
        out,
        "- Unindexed foreign keys: {}",
        report.unindexed_foreign_keys.len()
    );
    let _ = writeln!(
        out,
        "- Redundant / duplicate indexes: {}",
        report.redundant_indexes.len()
    );
    let _ = writeln!(
        out,
        "- Tables without primary key: {}\n",
        report.tables_without_primary_key.len()
    );

    if !report.unindexed_foreign_keys.is_empty() {
        out.push_str("## Unindexed Foreign Keys\n");
        for fk in &report.unindexed_foreign_keys {
            let _ = writeln!(
                out,
                "- `{}` (`{}`): `({})` -> `{}` (add an index on `({})` to speed joins and parent deletes)",
                fk.table,
                fk.name,
                fk.columns.join(", "),
                fk.ref_table,
                fk.columns.join(", ")
            );
        }
        out.push('\n');
    }

    if !report.redundant_indexes.is_empty() {
        out.push_str("## Redundant or Duplicate Indexes\n");
        for r in &report.redundant_indexes {
            let _ = writeln!(out, "- `{}`.`{}`: {}", r.table, r.redundant, r.reason);
        }
        out.push('\n');
    }

    if !report.tables_without_primary_key.is_empty() {
        out.push_str("## Tables Without Primary Key\n");
        for t in &report.tables_without_primary_key {
            let _ = writeln!(out, "- `{t}`");
        }
        out.push('\n');
    }

    if !report.indexes.is_empty() {
        out.push_str("## Index Inventory\ntable | index | columns | flags\n");
        for idx in &report.indexes {
            let mut flags = Vec::new();
            if idx.is_primary {
                flags.push("PK");
            }
            if idx.is_unique {
                flags.push("UNIQUE");
            }
            let _ = writeln!(
                out,
                "{} | {} | {} | {}",
                idx.table,
                idx.name,
                idx.columns.join(", "),
                if flags.is_empty() {
                    "—".into()
                } else {
                    flags.join(",")
                }
            );
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_unindexed_fk_redundant_prefix_and_missing_pk() {
        let tables = vec!["orders".into(), "scratch".into()];
        let pks = BTreeMap::from([("orders".into(), vec!["id".into()])]);
        let indexes = vec![
            IndexSpec {
                table: "orders".into(),
                name: "idx_cust".into(),
                columns: vec!["customer_id".into()],
                is_unique: false,
                is_primary: false,
            },
            IndexSpec {
                table: "orders".into(),
                name: "idx_cust_created".into(),
                columns: vec!["customer_id".into(), "created_at".into()],
                is_unique: false,
                is_primary: false,
            },
        ];
        let fks = vec![
            FkSpec {
                table: "orders".into(),
                name: "fk_customer".into(),
                columns: vec!["customer_id".into()],
                ref_table: "customers".into(),
            },
            FkSpec {
                table: "orders".into(),
                name: "fk_region".into(),
                columns: vec!["region_id".into()],
                ref_table: "regions".into(),
            },
        ];

        let report = analyze_index_health(&tables, &pks, indexes, &fks);
        assert_eq!(report.unindexed_foreign_keys.len(), 1);
        assert_eq!(report.unindexed_foreign_keys[0].name, "fk_region");
        assert_eq!(report.redundant_indexes.len(), 1);
        assert_eq!(report.redundant_indexes[0].redundant, "idx_cust");
        assert_eq!(report.tables_without_primary_key, vec!["scratch"]);
    }

    #[test]
    fn unique_index_is_not_flagged_redundant_by_wider_non_unique_index() {
        let tables = vec!["users".into()];
        let pks = BTreeMap::from([("users".into(), vec!["id".into()])]);
        let indexes = vec![
            IndexSpec {
                table: "users".into(),
                name: "uq_email".into(),
                columns: vec!["email".into()],
                is_unique: true,
                is_primary: false,
            },
            IndexSpec {
                table: "users".into(),
                name: "idx_email_active".into(),
                columns: vec!["email".into(), "active".into()],
                is_unique: false,
                is_primary: false,
            },
        ];
        let report = analyze_index_health(&tables, &pks, indexes, &[]);
        assert!(report.redundant_indexes.is_empty());
    }
}
