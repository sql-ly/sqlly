//! Delta Schema Evolution & Breaking-Change Timeline.
//!
//! Diffs consecutive Delta schema snapshots, detects `columnMapping` renames
//! by matching stable `physical_name` metadata, classifies widening versus
//! narrowing type changes, and cross-references downstream Semantic Models
//! and SQL Views to flag assets likely to break on their next refresh.

use std::collections::{HashMap, HashSet};
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::export::{csv_field, md_cell};

/// One column in a Delta schema snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnDef {
    pub name: String,
    pub physical_name: Option<String>,
    pub data_type: String,
    pub nullable: bool,
}

/// Delta table schema at a specific commit version.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeltaSchemaSnapshot {
    pub version: u64,
    pub timestamp: Option<String>,
    pub operation: Option<String>,
    pub column_mapping_mode: Option<String>,
    pub columns: Vec<ColumnDef>,
}

/// Kind of schema change observed between two consecutive versions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SchemaChangeKind {
    ColumnAdded,
    ColumnDropped,
    ColumnRenamed {
        from: String,
        to: String,
        physical_name: String,
    },
    TypeChanged {
        from: String,
        to: String,
        widening: bool,
    },
    NullabilityChanged {
        from_nullable: bool,
        to_nullable: bool,
    },
}

impl SchemaChangeKind {
    /// Short label for reports and CSV exports.
    pub fn label(&self) -> &'static str {
        match self {
            Self::ColumnAdded => "Column Added",
            Self::ColumnDropped => "Column Dropped",
            Self::ColumnRenamed { .. } => "Column Renamed",
            Self::TypeChanged { widening: true, .. } => "Type Widened",
            Self::TypeChanged {
                widening: false, ..
            } => "Type Narrowed / Incompatible",
            Self::NullabilityChanged { .. } => "Nullability Changed",
        }
    }
}

/// Impact classification of a schema change.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum BreakingSeverity {
    Breaking,
    Warning,
    NonBreaking,
}

impl BreakingSeverity {
    pub fn label(self) -> &'static str {
        match self {
            Self::Breaking => "Breaking",
            Self::Warning => "Warning",
            Self::NonBreaking => "Non-Breaking",
        }
    }
}

impl fmt::Display for BreakingSeverity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Single classified column change within a version transition.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaChange {
    pub column: String,
    pub kind: SchemaChangeKind,
    pub severity: BreakingSeverity,
    pub summary: String,
}

/// Diff between two consecutive [`DeltaSchemaSnapshot`] versions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionSchemaDiff {
    pub from_version: u64,
    pub to_version: u64,
    pub timestamp: Option<String>,
    pub operation: Option<String>,
    pub changes: Vec<SchemaChange>,
    pub highest_severity: BreakingSeverity,
}

/// Downstream Fabric asset that references columns of a Delta table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DownstreamConsumer {
    SemanticModel {
        workspace: String,
        name: String,
        referenced_columns: Vec<String>,
    },
    SqlView {
        workspace: String,
        name: String,
        referenced_columns: Vec<String>,
    },
}

impl DownstreamConsumer {
    fn kind_label(&self) -> &'static str {
        match self {
            Self::SemanticModel { .. } => "SemanticModel",
            Self::SqlView { .. } => "SqlView",
        }
    }

    fn workspace(&self) -> &str {
        match self {
            Self::SemanticModel { workspace, .. } | Self::SqlView { workspace, .. } => workspace,
        }
    }

    fn name(&self) -> &str {
        match self {
            Self::SemanticModel { name, .. } | Self::SqlView { name, .. } => name,
        }
    }

    fn referenced_columns(&self) -> &[String] {
        match self {
            Self::SemanticModel {
                referenced_columns, ..
            }
            | Self::SqlView {
                referenced_columns, ..
            } => referenced_columns,
        }
    }
}

/// Predicted breakage of a downstream Semantic Model or SQL View caused by a schema change.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownstreamBreakage {
    pub consumer_kind: String,
    pub workspace: String,
    pub consumer_name: String,
    pub column: String,
    pub version: u64,
    pub severity: BreakingSeverity,
    pub reason: String,
}

/// Full schema evolution timeline and downstream breakage analysis for a Delta table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaEvolutionTimeline {
    pub table_name: String,
    pub version_count: usize,
    pub diffs: Vec<VersionSchemaDiff>,
    pub breakages: Vec<DownstreamBreakage>,
    pub breaking_change_count: usize,
    pub warning_change_count: usize,
    pub non_breaking_change_count: usize,
}

fn normalize_type(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    match lower.as_str() {
        "tinyint" | "byte" => "byte".to_string(),
        "smallint" | "short" => "short".to_string(),
        "int" | "integer" => "int".to_string(),
        "bigint" | "long" => "bigint".to_string(),
        "float" | "real" => "float".to_string(),
        "double" | "double precision" => "double".to_string(),
        "string" | "varchar" | "nvarchar" | "text" => "string".to_string(),
        "boolean" | "bool" => "boolean".to_string(),
        _ => lower,
    }
}

fn parse_decimal(t: &str) -> Option<(u32, u32)> {
    let inner = t
        .strip_prefix("decimal(")
        .or_else(|| t.strip_prefix("numeric("))?
        .strip_suffix(')')?;
    let mut parts = inner.split(',');
    let p: u32 = parts.next()?.trim().parse().ok()?;
    let s: u32 = parts.next().map_or(Ok(0), |x| x.trim().parse()).ok()?;
    Some((p, s))
}

/// Returns `true` when changing a column's type from `from` to `to` is a safe
/// widening conversion (for example `int -> bigint`, `float -> double`,
/// `date -> timestamp`, or `decimal(10,2) -> decimal(18,2)`).
pub fn is_widening_type_change(from: &str, to: &str) -> bool {
    let f = normalize_type(from);
    let t = normalize_type(to);
    if f == t {
        return true;
    }

    // Decimal-to-decimal widening: integer digits and scale must both be non-decreasing.
    if let (Some((p1, s1)), Some((p2, s2))) = (parse_decimal(&f), parse_decimal(&t)) {
        return s2 >= s1 && p2.saturating_sub(s2) >= p1.saturating_sub(s1);
    }

    // Integer-to-decimal widening.
    if let Some((p2, s2)) = parse_decimal(&t) {
        let int_digits = p2.saturating_sub(s2);
        return match f.as_str() {
            "byte" => int_digits >= 3,
            "short" => int_digits >= 5,
            "int" => int_digits >= 10,
            "bigint" => int_digits >= 19,
            _ => false,
        };
    }

    matches!(
        (f.as_str(), t.as_str()),
        ("byte", "short" | "int" | "bigint" | "float" | "double")
            | ("short", "int" | "bigint" | "float" | "double")
            | ("int", "bigint" | "double")
            | ("float", "double")
            | ("date", "timestamp")
    )
}

fn diff_two_snapshots(prev: &DeltaSchemaSnapshot, next: &DeltaSchemaSnapshot) -> VersionSchemaDiff {
    let mut changes = Vec::new();
    let mut matched_prev: HashSet<usize> = HashSet::new();
    let mut matched_next: HashSet<usize> = HashSet::new();

    // 1. Match by stable `physical_name` first to detect Delta columnMapping renames.
    let mut next_by_phys: HashMap<&str, usize> = HashMap::new();
    for (j, col) in next.columns.iter().enumerate() {
        if let Some(phys) = col.physical_name.as_deref() {
            next_by_phys.insert(phys, j);
        }
    }

    let mut pairs: Vec<(usize, usize, Option<String>)> = Vec::new();
    for (i, pcol) in prev.columns.iter().enumerate() {
        if let Some(phys) = pcol.physical_name.as_deref()
            && let Some(&j) = next_by_phys.get(phys)
        {
            matched_prev.insert(i);
            matched_next.insert(j);
            pairs.push((i, j, Some(phys.to_string())));
        }
    }

    // 2. Match remaining columns by logical name.
    let mut next_by_name: HashMap<&str, usize> = HashMap::new();
    for (j, col) in next.columns.iter().enumerate() {
        if !matched_next.contains(&j) {
            next_by_name.insert(col.name.as_str(), j);
        }
    }
    for (i, pcol) in prev.columns.iter().enumerate() {
        if !matched_prev.contains(&i)
            && let Some(&j) = next_by_name.get(pcol.name.as_str())
        {
            matched_prev.insert(i);
            matched_next.insert(j);
            pairs.push((i, j, None));
        }
    }

    // 3. Emit rename, type, and nullability changes for matched pairs.
    for (i, j, phys) in pairs {
        let p = &prev.columns[i];
        let n = &next.columns[j];

        if p.name != n.name {
            let physical_name = phys.unwrap_or_default();
            changes.push(SchemaChange {
                column: p.name.clone(),
                kind: SchemaChangeKind::ColumnRenamed {
                    from: p.name.clone(),
                    to: n.name.clone(),
                    physical_name: physical_name.clone(),
                },
                severity: BreakingSeverity::Breaking,
                summary: format!(
                    "Column `{}` renamed to `{}` (physical `{}`)",
                    p.name, n.name, physical_name
                ),
            });
        }

        if normalize_type(&p.data_type) != normalize_type(&n.data_type) {
            let widening = is_widening_type_change(&p.data_type, &n.data_type);
            let severity = if widening {
                BreakingSeverity::NonBreaking
            } else {
                BreakingSeverity::Breaking
            };
            changes.push(SchemaChange {
                column: n.name.clone(),
                kind: SchemaChangeKind::TypeChanged {
                    from: p.data_type.clone(),
                    to: n.data_type.clone(),
                    widening,
                },
                severity,
                summary: format!(
                    "Column `{}` type changed from `{}` to `{}` ({})",
                    n.name,
                    p.data_type,
                    n.data_type,
                    if widening { "widening" } else { "breaking" }
                ),
            });
        }

        if p.nullable != n.nullable {
            let severity = if p.nullable && !n.nullable {
                BreakingSeverity::Warning
            } else {
                BreakingSeverity::NonBreaking
            };
            changes.push(SchemaChange {
                column: n.name.clone(),
                kind: SchemaChangeKind::NullabilityChanged {
                    from_nullable: p.nullable,
                    to_nullable: n.nullable,
                },
                severity,
                summary: format!(
                    "Column `{}` nullability changed from {} to {}",
                    n.name,
                    if p.nullable { "NULL" } else { "NOT NULL" },
                    if n.nullable { "NULL" } else { "NOT NULL" }
                ),
            });
        }
    }

    // 4. Dropped columns (unmatched in prev).
    for (i, p) in prev.columns.iter().enumerate() {
        if !matched_prev.contains(&i) {
            changes.push(SchemaChange {
                column: p.name.clone(),
                kind: SchemaChangeKind::ColumnDropped,
                severity: BreakingSeverity::Breaking,
                summary: format!("Column `{}` ({}) was dropped", p.name, p.data_type),
            });
        }
    }

    // 5. Added columns (unmatched in next).
    for (j, n) in next.columns.iter().enumerate() {
        if !matched_next.contains(&j) {
            let severity = if n.nullable {
                BreakingSeverity::NonBreaking
            } else {
                BreakingSeverity::Warning
            };
            changes.push(SchemaChange {
                column: n.name.clone(),
                kind: SchemaChangeKind::ColumnAdded,
                severity,
                summary: format!(
                    "Column `{}` ({}, {}) was added",
                    n.name,
                    n.data_type,
                    if n.nullable { "NULL" } else { "NOT NULL" }
                ),
            });
        }
    }

    let highest_severity = changes
        .iter()
        .map(|c| c.severity)
        .min()
        .unwrap_or(BreakingSeverity::NonBreaking);

    VersionSchemaDiff {
        from_version: prev.version,
        to_version: next.version,
        timestamp: next.timestamp.clone(),
        operation: next.operation.clone(),
        changes,
        highest_severity,
    }
}

/// Diffs consecutive Delta schema snapshots, classifies breaking changes, and
/// cross-references downstream Semantic Models and SQL Views.
pub fn analyze_schema_evolution(
    table_name: &str,
    snapshots: &[DeltaSchemaSnapshot],
    consumers: &[DownstreamConsumer],
) -> SchemaEvolutionTimeline {
    let mut ordered: Vec<&DeltaSchemaSnapshot> = snapshots.iter().collect();
    ordered.sort_by_key(|s| s.version);

    let mut diffs = Vec::new();
    let mut breakages = Vec::new();
    let mut breaking_change_count = 0usize;
    let mut warning_change_count = 0usize;
    let mut non_breaking_change_count = 0usize;

    for pair in ordered.windows(2) {
        let diff = diff_two_snapshots(pair[0], pair[1]);
        if diff.changes.is_empty() {
            continue;
        }

        for change in &diff.changes {
            match change.severity {
                BreakingSeverity::Breaking => breaking_change_count += 1,
                BreakingSeverity::Warning => warning_change_count += 1,
                BreakingSeverity::NonBreaking => non_breaking_change_count += 1,
            }

            // Cross-reference consumers for changes that can break downstream refreshes/queries.
            let affected_col_and_reason: Option<(&str, BreakingSeverity, String)> = match &change
                .kind
            {
                SchemaChangeKind::ColumnDropped => Some((
                    change.column.as_str(),
                    BreakingSeverity::Breaking,
                    format!(
                        "Referenced column `{}` was dropped in v{}.",
                        change.column, diff.to_version
                    ),
                )),
                SchemaChangeKind::ColumnRenamed { from, to, .. } => Some((
                    from.as_str(),
                    BreakingSeverity::Breaking,
                    format!(
                        "Referenced column `{from}` was renamed to `{to}` in v{}.",
                        diff.to_version
                    ),
                )),
                SchemaChangeKind::TypeChanged {
                    from,
                    to,
                    widening: false,
                } => Some((
                    change.column.as_str(),
                    BreakingSeverity::Breaking,
                    format!(
                        "Referenced column `{}` had a breaking type change (`{from}` -> `{to}`) in v{}.",
                        change.column, diff.to_version
                    ),
                )),
                SchemaChangeKind::NullabilityChanged {
                    from_nullable: true,
                    to_nullable: false,
                } => Some((
                    change.column.as_str(),
                    BreakingSeverity::Warning,
                    format!(
                        "Referenced column `{}` changed from NULL to NOT NULL in v{}.",
                        change.column, diff.to_version
                    ),
                )),
                _ => None,
            };

            if let Some((affected_col, severity, reason)) = affected_col_and_reason {
                for consumer in consumers {
                    let references_col = consumer
                        .referenced_columns()
                        .iter()
                        .any(|c| c.eq_ignore_ascii_case(affected_col));
                    if references_col {
                        breakages.push(DownstreamBreakage {
                            consumer_kind: consumer.kind_label().to_string(),
                            workspace: consumer.workspace().to_string(),
                            consumer_name: consumer.name().to_string(),
                            column: affected_col.to_string(),
                            version: diff.to_version,
                            severity,
                            reason: reason.clone(),
                        });
                    }
                }
            }
        }

        diffs.push(diff);
    }

    SchemaEvolutionTimeline {
        table_name: table_name.to_string(),
        version_count: ordered.len(),
        diffs,
        breakages,
        breaking_change_count,
        warning_change_count,
        non_breaking_change_count,
    }
}

/// Serializes a [`SchemaEvolutionTimeline`] to pretty-printed JSON.
pub fn schema_evolution_to_json(
    timeline: &SchemaEvolutionTimeline,
) -> Result<String, serde_json::Error> {
    serde_json::to_string_pretty(timeline)
}

/// Renders a [`SchemaEvolutionTimeline`] as a Markdown report.
pub fn schema_evolution_to_markdown(timeline: &SchemaEvolutionTimeline) -> String {
    let mut out = format!(
        "# Delta Schema Evolution: `{}`\n\n\
         **Snapshots analyzed:** {} | **Breaking:** {} | **Warnings:** {} | **Non-Breaking:** {} | **Downstream breakages:** {}\n\n\
         ## Schema Changes\n\n\
         | Version | Timestamp | Operation | Severity | Change | Column | Summary |\n\
         |---|---|---|---:|---|---|---|\n",
        timeline.table_name.replace('`', "'"),
        timeline.version_count,
        timeline.breaking_change_count,
        timeline.warning_change_count,
        timeline.non_breaking_change_count,
        timeline.breakages.len(),
    );

    for diff in &timeline.diffs {
        let ver = format!("v{} -> v{}", diff.from_version, diff.to_version);
        let ts = diff.timestamp.as_deref().unwrap_or("—");
        let op = diff.operation.as_deref().unwrap_or("—");
        for c in &diff.changes {
            out.push_str(&format!(
                "| {} | {} | {} | {} | {} | {} | {} |\n",
                md_cell(&ver),
                md_cell(ts),
                md_cell(op),
                md_cell(c.severity.label()),
                md_cell(c.kind.label()),
                md_cell(&c.column),
                md_cell(&c.summary),
            ));
        }
    }

    if !timeline.breakages.is_empty() {
        out.push_str(
            "\n## Downstream Breakages\n\n\
             | Consumer Kind | Workspace | Consumer | Version | Severity | Column | Reason |\n\
             |---|---|---|---:|---|---|---|\n",
        );
        for b in &timeline.breakages {
            out.push_str(&format!(
                "| {} | {} | {} | v{} | {} | {} | {} |\n",
                md_cell(&b.consumer_kind),
                md_cell(&b.workspace),
                md_cell(&b.consumer_name),
                b.version,
                md_cell(b.severity.label()),
                md_cell(&b.column),
                md_cell(&b.reason),
            ));
        }
    }

    out
}

/// Renders a [`SchemaEvolutionTimeline`]'s schema changes as RFC 4180 CSV
/// with formula-injection protection.
pub fn schema_evolution_to_csv(timeline: &SchemaEvolutionTimeline) -> String {
    let mut out = String::from(
        "table_name,from_version,to_version,timestamp,operation,severity,change_kind,column,summary\n",
    );
    for diff in &timeline.diffs {
        for c in &diff.changes {
            let cells = [
                csv_field(&timeline.table_name),
                diff.from_version.to_string(),
                diff.to_version.to_string(),
                csv_field(diff.timestamp.as_deref().unwrap_or("")),
                csv_field(diff.operation.as_deref().unwrap_or("")),
                csv_field(c.severity.label()),
                csv_field(c.kind.label()),
                csv_field(&c.column),
                csv_field(&c.summary),
            ];
            out.push_str(&cells.join(","));
            out.push('\n');
        }
    }
    out
}

/// Generates a deterministic sample [`SchemaEvolutionTimeline`] demonstrating
/// `columnMapping` renames, widening vs. narrowing type changes, column drops,
/// and downstream Semantic Model / SQL View breakage detection.
pub fn sample_schema_evolution() -> SchemaEvolutionTimeline {
    let snapshots = vec![
        DeltaSchemaSnapshot {
            version: 0,
            timestamp: Some("2026-11-01T08:00:00Z".into()),
            operation: Some("CREATE TABLE".into()),
            column_mapping_mode: Some("name".into()),
            columns: vec![
                ColumnDef {
                    name: "OrderId".into(),
                    physical_name: Some("col-001".into()),
                    data_type: "int".into(),
                    nullable: false,
                },
                ColumnDef {
                    name: "CustomerEmail".into(),
                    physical_name: Some("col-002".into()),
                    data_type: "string".into(),
                    nullable: true,
                },
                ColumnDef {
                    name: "Amount".into(),
                    physical_name: Some("col-003".into()),
                    data_type: "decimal(18,2)".into(),
                    nullable: true,
                },
                ColumnDef {
                    name: "LegacyCode".into(),
                    physical_name: Some("col-004".into()),
                    data_type: "string".into(),
                    nullable: true,
                },
            ],
        },
        DeltaSchemaSnapshot {
            version: 4,
            timestamp: Some("2026-11-18T14:30:00Z".into()),
            operation: Some("CHANGE COLUMN".into()),
            column_mapping_mode: Some("name".into()),
            columns: vec![
                ColumnDef {
                    name: "OrderId".into(),
                    physical_name: Some("col-001".into()),
                    data_type: "bigint".into(), // widening: non-breaking
                    nullable: false,
                },
                ColumnDef {
                    name: "CustomerEmail".into(),
                    physical_name: Some("col-002".into()),
                    data_type: "string".into(),
                    nullable: true,
                },
                ColumnDef {
                    name: "Amount".into(),
                    physical_name: Some("col-003".into()),
                    data_type: "decimal(18,2)".into(),
                    nullable: true,
                },
                ColumnDef {
                    name: "LegacyCode".into(),
                    physical_name: Some("col-004".into()),
                    data_type: "string".into(),
                    nullable: true,
                },
                ColumnDef {
                    name: "Channel".into(),
                    physical_name: Some("col-005".into()),
                    data_type: "string".into(),
                    nullable: true, // nullable add: non-breaking
                },
            ],
        },
        DeltaSchemaSnapshot {
            version: 9,
            timestamp: Some("2026-12-05T19:15:00Z".into()),
            operation: Some("RENAME COLUMN".into()),
            column_mapping_mode: Some("name".into()),
            columns: vec![
                ColumnDef {
                    name: "OrderId".into(),
                    physical_name: Some("col-001".into()),
                    data_type: "bigint".into(),
                    nullable: false,
                },
                ColumnDef {
                    name: "ContactEmail".into(), // renamed via physical_name col-002
                    physical_name: Some("col-002".into()),
                    data_type: "string".into(),
                    nullable: true,
                },
                ColumnDef {
                    name: "Amount".into(),
                    physical_name: Some("col-003".into()),
                    data_type: "int".into(), // narrowing: breaking
                    nullable: true,
                },
                ColumnDef {
                    name: "Channel".into(),
                    physical_name: Some("col-005".into()),
                    data_type: "string".into(),
                    nullable: true,
                },
                // LegacyCode (col-004) dropped: breaking
            ],
        },
    ];

    let consumers = vec![
        DownstreamConsumer::SemanticModel {
            workspace: "Sales Prod".into(),
            name: "Executive Sales Model".into(),
            referenced_columns: vec!["OrderId".into(), "CustomerEmail".into(), "Amount".into()],
        },
        DownstreamConsumer::SqlView {
            workspace: "Sales Prod".into(),
            name: "dbo.vw_legacy_orders".into(),
            referenced_columns: vec!["OrderId".into(), "LegacyCode".into()],
        },
    ];

    analyze_schema_evolution("dbo.orders", &snapshots, &consumers)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn widening_vs_narrowing_type_classification() {
        assert!(is_widening_type_change("int", "bigint"));
        assert!(is_widening_type_change("integer", "long"));
        assert!(is_widening_type_change("float", "double"));
        assert!(is_widening_type_change("date", "timestamp"));
        assert!(is_widening_type_change("decimal(10,2)", "decimal(18,2)"));
        assert!(is_widening_type_change("decimal(10,2)", "decimal(12,4)"));

        assert!(!is_widening_type_change("bigint", "int"));
        assert!(!is_widening_type_change("string", "int"));
        assert!(!is_widening_type_change("double", "float"));
        assert!(!is_widening_type_change("timestamp", "date"));
        assert!(!is_widening_type_change("decimal(18,2)", "decimal(10,2)"));
        assert!(!is_widening_type_change("decimal(18,2)", "int"));
    }

    #[test]
    fn detects_column_mapping_renames_drops_and_downstream_breakages() {
        let timeline = sample_schema_evolution();
        assert_eq!(timeline.table_name, "dbo.orders");
        assert_eq!(timeline.version_count, 3);
        assert_eq!(timeline.diffs.len(), 2);

        // v0 -> v4: int->bigint (NonBreaking) and nullable Channel added (NonBreaking).
        assert_eq!(
            timeline.diffs[0].highest_severity,
            BreakingSeverity::NonBreaking
        );
        assert_eq!(timeline.non_breaking_change_count, 2);

        // v4 -> v9: CustomerEmail renamed to ContactEmail, Amount narrowed, LegacyCode dropped.
        assert_eq!(
            timeline.diffs[1].highest_severity,
            BreakingSeverity::Breaking
        );
        assert_eq!(timeline.breaking_change_count, 3);

        let has_rename = timeline.diffs[1].changes.iter().any(|c| {
            matches!(
                &c.kind,
                SchemaChangeKind::ColumnRenamed {
                    from,
                    to,
                    physical_name
                } if from == "CustomerEmail" && to == "ContactEmail" && physical_name == "col-002"
            )
        });
        assert!(
            has_rename,
            "expected columnMapping rename via physical_name"
        );

        // Downstream breakages:
        // - Executive Sales Model breaks on CustomerEmail (renamed) and Amount (narrowed)
        // - dbo.vw_legacy_orders breaks on LegacyCode (dropped)
        assert_eq!(timeline.breakages.len(), 3);
        assert!(timeline.breakages.iter().any(|b| {
            b.consumer_name == "Executive Sales Model" && b.column == "CustomerEmail"
        }));
        assert!(
            timeline
                .breakages
                .iter()
                .any(|b| { b.consumer_name == "Executive Sales Model" && b.column == "Amount" })
        );
        assert!(
            timeline
                .breakages
                .iter()
                .any(|b| { b.consumer_name == "dbo.vw_legacy_orders" && b.column == "LegacyCode" })
        );
    }

    #[test]
    fn handles_unsorted_snapshots_and_nullability_tightening() {
        let s1 = DeltaSchemaSnapshot {
            version: 2,
            timestamp: None,
            operation: Some("ALTER TABLE".into()),
            column_mapping_mode: None,
            columns: vec![ColumnDef {
                name: "Status".into(),
                physical_name: None,
                data_type: "string".into(),
                nullable: false,
            }],
        };
        let s0 = DeltaSchemaSnapshot {
            version: 1,
            timestamp: None,
            operation: Some("CREATE TABLE".into()),
            column_mapping_mode: None,
            columns: vec![ColumnDef {
                name: "Status".into(),
                physical_name: None,
                data_type: "string".into(),
                nullable: true,
            }],
        };
        let consumers = vec![DownstreamConsumer::SqlView {
            workspace: "WS".into(),
            name: "vw_status".into(),
            referenced_columns: vec!["status".into()], // case-insensitive match
        }];

        let timeline = analyze_schema_evolution("t", &[s1, s0], &consumers);
        assert_eq!(timeline.warning_change_count, 1);
        assert_eq!(timeline.breakages.len(), 1);
        assert_eq!(timeline.breakages[0].severity, BreakingSeverity::Warning);
    }

    #[test]
    fn exporters_round_trip_and_format_cleanly() {
        let timeline = sample_schema_evolution();

        let json_str = schema_evolution_to_json(&timeline).expect("json");
        let parsed: SchemaEvolutionTimeline = serde_json::from_str(&json_str).expect("parse json");
        assert_eq!(parsed.breaking_change_count, timeline.breaking_change_count);

        let md = schema_evolution_to_markdown(&timeline).replace("\r\n", "\n");
        assert!(md.contains("# Delta Schema Evolution: `dbo.orders`"));
        assert!(md.contains("## Downstream Breakages"));
        assert!(md.contains("Executive Sales Model"));

        let csv = schema_evolution_to_csv(&timeline).replace("\r\n", "\n");
        let lines: Vec<&str> = csv.lines().collect();
        assert_eq!(lines.len(), 6);
        assert!(lines[0].starts_with("table_name,from_version,to_version,"));
    }
}
