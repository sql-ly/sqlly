//! TMDL Visual Model Explorer & Measure Dependency Graph for Microsoft Fabric.
//!
//! Parses decoded Semantic Model definitions (`.tmdl` files under
//! `definition/` as well as legacy `model.bim` JSON) into a structured
//! [`SemanticModelGraph`] preserving each object's `source_path` and 1-based
//! `line` number for jump-to-line navigation, builds a [`MeasureDependencyGraph`]
//! with transitive dependencies, cycle detection, and unused-column detection,
//! and exports Mermaid, Markdown, and JSON views.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::definition::DecodedDefinition;
use crate::export::md_cell;

/// Storage mode of a tabular table or partition.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TableMode {
    DirectLake,
    Import,
    DirectQuery,
    Dual,
    #[default]
    Unknown,
}

impl TableMode {
    /// Parses a TMDL/TMSL storage mode token (case-insensitive).
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "directlake" => Self::DirectLake,
            "import" => Self::Import,
            "directquery" => Self::DirectQuery,
            "dual" => Self::Dual,
            _ => Self::Unknown,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::DirectLake => "DirectLake",
            Self::Import => "Import",
            Self::DirectQuery => "DirectQuery",
            Self::Dual => "Dual",
            Self::Unknown => "Unknown",
        }
    }
}

/// Cross-filtering direction on a semantic model relationship.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CrossFilterDirection {
    #[default]
    Single,
    Both,
    Automatic,
}

impl CrossFilterDirection {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "bothdirections" | "both" => Self::Both,
            "automatic" => Self::Automatic,
            _ => Self::Single,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Single => "Single",
            Self::Both => "Both",
            Self::Automatic => "Automatic",
        }
    }
}

/// Cardinality of a semantic model relationship.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RelationshipCardinality {
    #[default]
    ManyToOne,
    OneToMany,
    OneToOne,
    ManyToMany,
    Unknown,
}

impl RelationshipCardinality {
    pub fn from_sides(from: Option<&str>, to: Option<&str>) -> Self {
        let f = from.unwrap_or("many").trim().to_ascii_lowercase();
        let t = to.unwrap_or("one").trim().to_ascii_lowercase();
        match (f.as_str(), t.as_str()) {
            ("many", "one") => Self::ManyToOne,
            ("one", "many") => Self::OneToMany,
            ("one", "one") => Self::OneToOne,
            ("many", "many") => Self::ManyToMany,
            _ => Self::Unknown,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::ManyToOne => "Many-to-One",
            Self::OneToMany => "One-to-Many",
            Self::OneToOne => "One-to-One",
            Self::ManyToMany => "Many-to-Many",
            Self::Unknown => "Unknown",
        }
    }

    fn mermaid_connector(self) -> &'static str {
        match self {
            Self::ManyToOne => "}o--||",
            Self::OneToMany => "||--o{",
            Self::OneToOne => "||--||",
            Self::ManyToMany => "}o--o{",
            Self::Unknown => "}o--||",
        }
    }
}

/// One column in a semantic model table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TmdlColumn {
    pub name: String,
    pub data_type: String,
    pub is_hidden: bool,
    pub format_string: Option<String>,
    pub sort_by: Option<String>,
    pub source_column: Option<String>,
    /// 1-based line number in the owning table's `source_path`.
    pub line: usize,
}

/// One DAX measure in a semantic model table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TmdlMeasure {
    pub name: String,
    pub expression: String,
    pub format_string: Option<String>,
    pub is_hidden: bool,
    /// 1-based line number in the owning table's `source_path`.
    pub line: usize,
}

/// One partition in a semantic model table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TmdlPartition {
    pub name: String,
    pub mode: TableMode,
    pub entity_name: Option<String>,
    pub schema_name: Option<String>,
    pub source_type: Option<String>,
    /// 1-based line number in the owning table's `source_path`.
    pub line: usize,
}

/// One table in a semantic model.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TmdlTable {
    pub name: String,
    pub source_path: String,
    /// 1-based line number where the table is declared.
    pub line: usize,
    pub mode: TableMode,
    pub is_hidden: bool,
    pub columns: Vec<TmdlColumn>,
    pub measures: Vec<TmdlMeasure>,
    pub partitions: Vec<TmdlPartition>,
}

/// One relationship between two semantic model tables.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TmdlRelationship {
    pub name: String,
    pub from_table: String,
    pub from_column: String,
    pub to_table: String,
    pub to_column: String,
    pub cross_filter_direction: CrossFilterDirection,
    pub cardinality: RelationshipCardinality,
    pub is_active: bool,
    pub source_path: String,
    /// 1-based line number where the relationship is declared.
    pub line: usize,
}

/// One row-level security table permission inside a role.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TmdlTablePermission {
    pub table: String,
    pub filter_expression: Option<String>,
    /// 1-based line number in the owning role's `source_path`.
    pub line: usize,
}

/// One object-level security (OLS) rule inside a role.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TmdlOlsRule {
    pub table: String,
    pub column: Option<String>,
    pub permission: String,
    /// 1-based line number in the owning role's `source_path`.
    pub line: usize,
}

/// One security role in a semantic model.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TmdlRole {
    pub name: String,
    pub model_permission: String,
    pub table_permissions: Vec<TmdlTablePermission>,
    pub object_level_security: Vec<TmdlOlsRule>,
    pub source_path: String,
    /// 1-based line number where the role is declared.
    pub line: usize,
}

/// Full parsed representation of a Semantic Model (`.tmdl` or `model.bim`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticModelGraph {
    pub model_name: String,
    /// Whether Power BI Auto Date/Time (`__PBI_TimeIntelligenceEnabled`) is enabled.
    pub auto_date_time: Option<bool>,
    /// Source path of `model.tmdl` or `model.bim` for model-level findings.
    pub model_source_path: String,
    /// 1-based line number of the model declaration or auto-date-time annotation.
    pub model_line: usize,
    pub tables: Vec<TmdlTable>,
    pub relationships: Vec<TmdlRelationship>,
    pub roles: Vec<TmdlRole>,
}

/// Qualified reference to a column in a semantic model table.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ColumnRef {
    pub table: String,
    pub column: String,
}

/// Dependency summary for one DAX measure.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeasureNode {
    pub table: String,
    pub measure: String,
    pub direct_measures: Vec<String>,
    pub transitive_measures: Vec<String>,
    pub direct_columns: Vec<ColumnRef>,
    pub transitive_columns: Vec<ColumnRef>,
}

/// Full DAX measure dependency graph, cycle report, and unused columns list.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeasureDependencyGraph {
    pub nodes: Vec<MeasureNode>,
    pub adjacency: BTreeMap<String, Vec<String>>,
    pub cycles: Vec<Vec<String>>,
    pub unused_columns: Vec<ColumnRef>,
}

/// Parse a decoded Semantic Model definition (`.tmdl` parts and/or `model.bim`)
/// into a [`SemanticModelGraph`].
pub fn parse_semantic_model(def: &DecodedDefinition) -> SemanticModelGraph {
    let mut graph = SemanticModelGraph {
        model_name: "SemanticModel".into(),
        auto_date_time: None,
        model_source_path: String::new(),
        model_line: 1,
        tables: Vec::new(),
        relationships: Vec::new(),
        roles: Vec::new(),
    };

    for part in &def.parts {
        let Some(text) = part.text.as_deref() else {
            continue;
        };
        let lower = part.path.to_ascii_lowercase();
        if lower.ends_with(".bim") || lower.ends_with("model.bim") {
            parse_model_bim(&part.path, text, &mut graph);
        } else if lower.ends_with(".tmdl") {
            if lower.ends_with("/model.tmdl") || lower == "model.tmdl" {
                parse_model_tmdl(&part.path, text, &mut graph);
            } else if lower.ends_with("/relationships.tmdl") || lower == "relationships.tmdl" {
                graph
                    .relationships
                    .extend(parse_relationships_tmdl(&part.path, text));
            } else if lower.contains("/roles/") || lower.starts_with("roles/") {
                graph.roles.extend(parse_roles_tmdl(&part.path, text));
            } else if lower.contains("/tables/") || lower.starts_with("tables/") {
                if let Some(table) = parse_table_tmdl(&part.path, text) {
                    graph.tables.push(table);
                }
            } else {
                // Fallback: sniff top-level keyword for non-standard TMDL paths.
                let first_kw = text
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty() && !l.starts_with("///") && !l.starts_with("//"));
                if let Some(line) = first_kw {
                    if line.starts_with("table ") {
                        if let Some(table) = parse_table_tmdl(&part.path, text) {
                            graph.tables.push(table);
                        }
                    } else if line.starts_with("relationship ") {
                        graph
                            .relationships
                            .extend(parse_relationships_tmdl(&part.path, text));
                    } else if line.starts_with("role ") {
                        graph.roles.extend(parse_roles_tmdl(&part.path, text));
                    } else if line.starts_with("model ") {
                        parse_model_tmdl(&part.path, text, &mut graph);
                    }
                }
            }
        }
    }

    graph
}

fn unquote_tmdl_ident(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('\'') && trimmed.ends_with('\'') {
        trimmed[1..trimmed.len() - 1].replace("''", "'")
    } else if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        trimmed[1..trimmed.len() - 1].to_string()
    } else {
        trimmed.to_string()
    }
}

fn indent_level(raw: &str) -> usize {
    let mut n = 0usize;
    for ch in raw.chars() {
        match ch {
            '\t' => n += 4,
            ' ' => n += 1,
            _ => break,
        }
    }
    n
}

fn parse_model_tmdl(path: &str, text: &str, graph: &mut SemanticModelGraph) {
    if graph.model_source_path.is_empty() {
        graph.model_source_path = path.to_string();
    }
    for (idx, raw) in text.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix("model ") {
            let name = unquote_tmdl_ident(rest);
            if !name.is_empty() {
                graph.model_name = name;
                graph.model_source_path = path.to_string();
                graph.model_line = line_no;
            }
        } else if let Some(rest) = line.strip_prefix("annotation ")
            && let Some((k, v)) = rest.split_once('=')
        {
            let key = unquote_tmdl_ident(k);
            let val = unquote_tmdl_ident(v);
            if key.eq_ignore_ascii_case("__PBI_TimeIntelligenceEnabled") {
                let enabled = matches!(val.to_ascii_lowercase().as_str(), "1" | "true");
                graph.auto_date_time = Some(enabled);
                if enabled {
                    graph.model_source_path = path.to_string();
                    graph.model_line = line_no;
                }
            }
        }
    }
}

enum TableItemCtx {
    Table,
    Column(usize),
    Measure(usize, usize, bool), // (index, base_indent, collecting_expr)
    Partition(usize),
}

fn parse_table_tmdl(path: &str, text: &str) -> Option<TmdlTable> {
    let mut table: Option<TmdlTable> = None;
    let mut ctx = TableItemCtx::Table;
    let mut in_fence = false;

    for (idx, raw) in text.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw.trim();
        let ind = indent_level(raw);

        if in_fence {
            if trimmed.starts_with("```") {
                in_fence = false;
                if let TableItemCtx::Measure(mi, bi, _) = ctx {
                    ctx = TableItemCtx::Measure(mi, bi, false);
                }
            } else if let (Some(tbl), TableItemCtx::Measure(mi, _, _)) = (&mut table, &ctx) {
                if !tbl.measures[*mi].expression.is_empty() {
                    tbl.measures[*mi].expression.push('\n');
                }
                tbl.measures[*mi].expression.push_str(trimmed);
            }
            continue;
        }

        if trimmed.is_empty() || trimmed.starts_with("///") {
            continue;
        }

        // Check if we're collecting a multi-line DAX expression on a measure.
        if let TableItemCtx::Measure(mi, base_ind, true) = ctx {
            let is_prop = is_tmdl_member_property(trimmed);
            if ind > base_ind && !is_prop {
                if trimmed.starts_with("```") {
                    in_fence = true;
                    continue;
                }
                if let Some(tbl) = &mut table {
                    if !tbl.measures[mi].expression.is_empty() {
                        tbl.measures[mi].expression.push('\n');
                    }
                    tbl.measures[mi].expression.push_str(trimmed);
                }
                continue;
            } else {
                ctx = TableItemCtx::Measure(mi, base_ind, false);
            }
        }

        if ind == 0
            && let Some(rest) = trimmed.strip_prefix("table ")
        {
            let name = unquote_tmdl_ident(rest);
            table = Some(TmdlTable {
                name,
                source_path: path.to_string(),
                line: line_no,
                mode: TableMode::Unknown,
                is_hidden: false,
                columns: Vec::new(),
                measures: Vec::new(),
                partitions: Vec::new(),
            });
            ctx = TableItemCtx::Table;
            continue;
        }

        let Some(tbl) = &mut table else {
            continue;
        };

        if let Some(rest) = trimmed.strip_prefix("column ") {
            let col_name = unquote_tmdl_ident(rest.split('=').next().unwrap_or(rest));
            tbl.columns.push(TmdlColumn {
                name: col_name,
                data_type: "string".into(),
                is_hidden: false,
                format_string: None,
                sort_by: None,
                source_column: None,
                line: line_no,
            });
            ctx = TableItemCtx::Column(tbl.columns.len() - 1);
            continue;
        }

        if let Some(rest) = trimmed.strip_prefix("measure ") {
            let (raw_name, raw_expr) = match rest.split_once('=') {
                Some((n, e)) => (n, e.trim()),
                None => (rest, ""),
            };
            let mname = unquote_tmdl_ident(raw_name);
            let (expr, collecting) = if raw_expr == "```" {
                in_fence = true;
                (String::new(), true)
            } else if raw_expr.is_empty() {
                (String::new(), true)
            } else {
                (raw_expr.to_string(), true)
            };
            tbl.measures.push(TmdlMeasure {
                name: mname,
                expression: expr,
                format_string: None,
                is_hidden: false,
                line: line_no,
            });
            ctx = TableItemCtx::Measure(tbl.measures.len() - 1, ind, collecting);
            continue;
        }

        if let Some(rest) = trimmed.strip_prefix("partition ") {
            let (raw_name, src_type) = match rest.split_once('=') {
                Some((n, s)) => (n, Some(s.trim().to_string())),
                None => (rest, None),
            };
            tbl.partitions.push(TmdlPartition {
                name: unquote_tmdl_ident(raw_name),
                mode: TableMode::Unknown,
                entity_name: None,
                schema_name: None,
                source_type: src_type,
                line: line_no,
            });
            ctx = TableItemCtx::Partition(tbl.partitions.len() - 1);
            continue;
        }

        // Apply properties to current context.
        match ctx {
            TableItemCtx::Table => {
                if trimmed == "isHidden" || trimmed.eq_ignore_ascii_case("isHidden: true") {
                    tbl.is_hidden = true;
                } else if let Some(v) = strip_kv(trimmed, "mode") {
                    tbl.mode = TableMode::parse(v);
                }
            }
            TableItemCtx::Column(ci) => {
                let col = &mut tbl.columns[ci];
                if trimmed == "isHidden" || trimmed.eq_ignore_ascii_case("isHidden: true") {
                    col.is_hidden = true;
                } else if let Some(v) = strip_kv(trimmed, "dataType") {
                    col.data_type = unquote_tmdl_ident(v);
                } else if let Some(v) = strip_kv(trimmed, "formatString") {
                    col.format_string = Some(unquote_tmdl_ident(v));
                } else if let Some(v) = strip_kv(trimmed, "sortByColumn") {
                    col.sort_by = Some(unquote_tmdl_ident(v));
                } else if let Some(v) = strip_kv(trimmed, "sourceColumn") {
                    col.source_column = Some(unquote_tmdl_ident(v));
                }
            }
            TableItemCtx::Measure(mi, _, _) => {
                let meas = &mut tbl.measures[mi];
                if trimmed == "isHidden" || trimmed.eq_ignore_ascii_case("isHidden: true") {
                    meas.is_hidden = true;
                } else if let Some(v) = strip_kv(trimmed, "formatString") {
                    meas.format_string = Some(unquote_tmdl_ident(v));
                }
            }
            TableItemCtx::Partition(pi) => {
                let part = &mut tbl.partitions[pi];
                if let Some(v) = strip_kv(trimmed, "mode") {
                    part.mode = TableMode::parse(v);
                    if tbl.mode == TableMode::Unknown {
                        tbl.mode = part.mode;
                    }
                } else if let Some(v) = strip_kv(trimmed, "entityName") {
                    part.entity_name = Some(unquote_tmdl_ident(v));
                } else if let Some(v) = strip_kv(trimmed, "schemaName") {
                    part.schema_name = Some(unquote_tmdl_ident(v));
                }
            }
        }
    }

    // Derive table mode from first partition with a known mode if table mode is still Unknown.
    if let Some(ref mut tbl) = table
        && tbl.mode == TableMode::Unknown
        && let Some(p) = tbl.partitions.iter().find(|p| p.mode != TableMode::Unknown)
    {
        tbl.mode = p.mode;
    }

    table
}

fn is_tmdl_member_property(trimmed: &str) -> bool {
    const PROPS: &[&str] = &[
        "formatString:",
        "displayFolder:",
        "lineageTag:",
        "isHidden",
        "description:",
        "annotation ",
        "changedProperty ",
        "kpi",
        "column ",
        "measure ",
        "partition ",
        "hierarchy ",
    ];
    PROPS.iter().any(|p| trimmed.starts_with(p))
}

fn strip_kv<'a>(trimmed: &'a str, key: &str) -> Option<&'a str> {
    let rest = trimmed.strip_prefix(key)?;
    let rest = rest.strip_prefix(':')?;
    Some(rest.trim())
}

fn parse_table_col_pair(raw: &str) -> (String, String) {
    let trimmed = raw.trim();
    // Handle `'Table Name'.'Column Name'`, `'Table Name'.Column`, or `Table.Column`.
    if let Some(after_quote) = trimmed.strip_prefix('\'')
        && let Some(end_q) = after_quote.find('\'')
    {
        let table = after_quote[..end_q].replace("''", "'");
        let rest = after_quote[end_q + 1..].trim();
        let col = rest
            .strip_prefix('.')
            .map(unquote_tmdl_ident)
            .unwrap_or_default();
        return (table, col);
    }
    if let Some((t, c)) = trimmed.split_once('.') {
        (unquote_tmdl_ident(t), unquote_tmdl_ident(c))
    } else {
        (unquote_tmdl_ident(trimmed), String::new())
    }
}

fn parse_relationships_tmdl(path: &str, text: &str) -> Vec<TmdlRelationship> {
    let mut out = Vec::new();
    let mut current: Option<(TmdlRelationship, Option<String>, Option<String>)> = None;

    let flush = |cur: &mut Option<(TmdlRelationship, Option<String>, Option<String>)>,
                 out: &mut Vec<TmdlRelationship>| {
        if let Some((mut rel, fc, tc)) = cur.take() {
            rel.cardinality = RelationshipCardinality::from_sides(fc.as_deref(), tc.as_deref());
            if !rel.from_table.is_empty() && !rel.to_table.is_empty() {
                out.push(rel);
            }
        }
    };

    for (idx, raw) in text.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with("///") {
            continue;
        }
        if indent_level(raw) == 0
            && let Some(rest) = trimmed.strip_prefix("relationship ")
        {
            flush(&mut current, &mut out);
            current = Some((
                TmdlRelationship {
                    name: unquote_tmdl_ident(rest),
                    from_table: String::new(),
                    from_column: String::new(),
                    to_table: String::new(),
                    to_column: String::new(),
                    cross_filter_direction: CrossFilterDirection::Single,
                    cardinality: RelationshipCardinality::ManyToOne,
                    is_active: true,
                    source_path: path.to_string(),
                    line: line_no,
                },
                None,
                None,
            ));
            continue;
        }
        let Some((rel, fc, tc)) = &mut current else {
            continue;
        };
        if let Some(v) = strip_kv(trimmed, "fromColumn") {
            let (t, c) = parse_table_col_pair(v);
            rel.from_table = t;
            rel.from_column = c;
        } else if let Some(v) = strip_kv(trimmed, "toColumn") {
            let (t, c) = parse_table_col_pair(v);
            rel.to_table = t;
            rel.to_column = c;
        } else if let Some(v) = strip_kv(trimmed, "crossFilteringBehavior") {
            rel.cross_filter_direction = CrossFilterDirection::parse(v);
        } else if let Some(v) = strip_kv(trimmed, "fromCardinality") {
            *fc = Some(v.to_string());
        } else if let Some(v) = strip_kv(trimmed, "toCardinality") {
            *tc = Some(v.to_string());
        } else if let Some(v) = strip_kv(trimmed, "isActive") {
            rel.is_active = !v.eq_ignore_ascii_case("false");
        }
    }

    flush(&mut current, &mut out);
    out
}

/// Every role of a file. A filter may follow its `=` on the same line, on
/// deeper lines below it, or between triple backticks.
fn parse_roles_tmdl(path: &str, text: &str) -> Vec<TmdlRole> {
    let mut roles: Vec<TmdlRole> = Vec::new();
    let mut current_table: Option<String> = None;
    let lines: Vec<&str> = text.lines().collect();
    let mut next = 0;

    while let Some(raw) = lines.get(next).copied() {
        next += 1;
        let line_no = next;
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with("///") {
            continue;
        }
        if indent_level(raw) == 0
            && let Some(rest) = trimmed.strip_prefix("role ")
        {
            current_table = None;
            roles.push(TmdlRole {
                name: unquote_tmdl_ident(rest),
                model_permission: "read".into(),
                table_permissions: Vec::new(),
                object_level_security: Vec::new(),
                source_path: path.to_string(),
                line: line_no,
            });
            continue;
        }
        let Some(r) = roles.last_mut() else {
            continue;
        };
        if let Some(v) = strip_kv(trimmed, "modelPermission") {
            r.model_permission = unquote_tmdl_ident(v);
        } else if let Some(rest) = trimmed.strip_prefix("tablePermission ") {
            let (raw_tbl, expr) = match rest.split_once('=') {
                Some((t, e)) => {
                    let mut e = e.trim().to_string();
                    if e == "```" {
                        e.clear();
                        while let Some(l) = lines.get(next).filter(|l| l.trim() != "```") {
                            e.push_str(l.trim());
                            e.push('\n');
                            next += 1;
                        }
                        next += 1;
                    } else if e.is_empty() {
                        // The value sits two levels in; properties sit one in.
                        let deep = indent_level(raw) + 8;
                        while let Some(l) = lines
                            .get(next)
                            .filter(|l| l.trim().is_empty() || indent_level(l) >= deep)
                        {
                            e.push_str(l.trim());
                            e.push('\n');
                            next += 1;
                        }
                    }
                    let e = e.trim();
                    (t, (!e.is_empty()).then(|| e.to_string()))
                }
                None => (rest, None),
            };
            let tbl = unquote_tmdl_ident(raw_tbl);
            current_table = Some(tbl.clone());
            r.table_permissions.push(TmdlTablePermission {
                table: tbl,
                filter_expression: expr,
                line: line_no,
            });
        } else if let Some(v) = strip_kv(trimmed, "metadataPermission") {
            if let Some(tbl) = &current_table {
                r.object_level_security.push(TmdlOlsRule {
                    table: tbl.clone(),
                    column: None,
                    permission: unquote_tmdl_ident(v),
                    line: line_no,
                });
            }
        } else if let Some(rest) = trimmed.strip_prefix("columnPermission ")
            && let Some(tbl) = &current_table
        {
            let (col, perm) = match rest.split_once('=') {
                Some((c, p)) => (unquote_tmdl_ident(c), unquote_tmdl_ident(p)),
                None => (unquote_tmdl_ident(rest), "none".into()),
            };
            r.object_level_security.push(TmdlOlsRule {
                table: tbl.clone(),
                column: Some(col),
                permission: perm,
                line: line_no,
            });
        }
    }

    roles
}

fn find_json_line(text: &str, needle: &str) -> usize {
    for (idx, line) in text.lines().enumerate() {
        if line.contains(needle) {
            return idx + 1;
        }
    }
    1
}

fn bim_expression(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn parse_model_bim(path: &str, text: &str, graph: &mut SemanticModelGraph) {
    let Ok(root) = serde_json::from_str::<Value>(text) else {
        return;
    };
    let model = root.get("model").unwrap_or(&root);

    if let Some(name) = root
        .get("name")
        .or_else(|| model.get("name"))
        .and_then(Value::as_str)
    {
        graph.model_name = name.to_string();
    }
    graph.model_source_path = path.to_string();
    graph.model_line = 1;

    if let Some(anns) = model.get("annotations").and_then(Value::as_array) {
        for ann in anns {
            let name = ann.get("name").and_then(Value::as_str).unwrap_or("");
            if name.eq_ignore_ascii_case("__PBI_TimeIntelligenceEnabled") {
                let val = ann.get("value").and_then(Value::as_str).unwrap_or("");
                let enabled = matches!(val.to_ascii_lowercase().as_str(), "1" | "true");
                graph.auto_date_time = Some(enabled);
                graph.model_line = find_json_line(text, "__PBI_TimeIntelligenceEnabled");
            }
        }
    }

    if let Some(tables) = model.get("tables").and_then(Value::as_array) {
        for t in tables {
            let Some(tname) = t.get("name").and_then(Value::as_str) else {
                continue;
            };
            let tline = find_json_line(text, &format!("\"name\": \"{tname}\""));
            let is_hidden = t.get("isHidden").and_then(Value::as_bool).unwrap_or(false);

            let mut partitions = Vec::new();
            let mut mode = TableMode::Unknown;
            if let Some(parts) = t.get("partitions").and_then(Value::as_array) {
                for p in parts {
                    let pname = p
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or(tname)
                        .to_string();
                    let pmode = p
                        .get("mode")
                        .and_then(Value::as_str)
                        .map(TableMode::parse)
                        .unwrap_or(TableMode::Import);
                    if mode == TableMode::Unknown {
                        mode = pmode;
                    }
                    let src = p.get("source");
                    partitions.push(TmdlPartition {
                        name: pname.clone(),
                        mode: pmode,
                        entity_name: src
                            .and_then(|s| s.get("entityName"))
                            .and_then(Value::as_str)
                            .map(ToString::to_string),
                        schema_name: src
                            .and_then(|s| s.get("schemaName"))
                            .and_then(Value::as_str)
                            .map(ToString::to_string),
                        source_type: src
                            .and_then(|s| s.get("type"))
                            .and_then(Value::as_str)
                            .map(ToString::to_string),
                        line: find_json_line(text, &format!("\"name\": \"{pname}\"")),
                    });
                }
            }

            let mut columns = Vec::new();
            if let Some(cols) = t.get("columns").and_then(Value::as_array) {
                for c in cols {
                    let Some(cname) = c.get("name").and_then(Value::as_str) else {
                        continue;
                    };
                    columns.push(TmdlColumn {
                        name: cname.to_string(),
                        data_type: c
                            .get("dataType")
                            .and_then(Value::as_str)
                            .unwrap_or("string")
                            .to_string(),
                        is_hidden: c.get("isHidden").and_then(Value::as_bool).unwrap_or(false),
                        format_string: c
                            .get("formatString")
                            .and_then(Value::as_str)
                            .map(ToString::to_string),
                        sort_by: c
                            .get("sortByColumn")
                            .and_then(Value::as_str)
                            .map(ToString::to_string),
                        source_column: c
                            .get("sourceColumn")
                            .and_then(Value::as_str)
                            .map(ToString::to_string),
                        line: find_json_line(text, &format!("\"name\": \"{cname}\"")),
                    });
                }
            }

            let mut measures = Vec::new();
            if let Some(ms) = t.get("measures").and_then(Value::as_array) {
                for m in ms {
                    let Some(mname) = m.get("name").and_then(Value::as_str) else {
                        continue;
                    };
                    measures.push(TmdlMeasure {
                        name: mname.to_string(),
                        expression: bim_expression(m.get("expression")),
                        format_string: m
                            .get("formatString")
                            .and_then(Value::as_str)
                            .map(ToString::to_string),
                        is_hidden: m.get("isHidden").and_then(Value::as_bool).unwrap_or(false),
                        line: find_json_line(text, &format!("\"name\": \"{mname}\"")),
                    });
                }
            }

            graph.tables.push(TmdlTable {
                name: tname.to_string(),
                source_path: path.to_string(),
                line: tline,
                mode,
                is_hidden,
                columns,
                measures,
                partitions,
            });
        }
    }

    if let Some(rels) = model.get("relationships").and_then(Value::as_array) {
        for r in rels {
            let rname = r
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("relationship")
                .to_string();
            let from_table = r
                .get("fromTable")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let from_column = r
                .get("fromColumn")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let to_table = r
                .get("toTable")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let to_column = r
                .get("toColumn")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if from_table.is_empty() || to_table.is_empty() {
                continue;
            }
            let cross = r
                .get("crossFilteringBehavior")
                .and_then(Value::as_str)
                .map(CrossFilterDirection::parse)
                .unwrap_or(CrossFilterDirection::Single);
            let card = RelationshipCardinality::from_sides(
                r.get("fromCardinality").and_then(Value::as_str),
                r.get("toCardinality").and_then(Value::as_str),
            );
            let is_active = r.get("isActive").and_then(Value::as_bool).unwrap_or(true);
            let rline = find_json_line(text, &format!("\"name\": \"{rname}\""));
            graph.relationships.push(TmdlRelationship {
                name: rname,
                from_table,
                from_column,
                to_table,
                to_column,
                cross_filter_direction: cross,
                cardinality: card,
                is_active,
                source_path: path.to_string(),
                line: rline,
            });
        }
    }

    if let Some(roles) = model.get("roles").and_then(Value::as_array) {
        for r in roles {
            let Some(rname) = r.get("name").and_then(Value::as_str) else {
                continue;
            };
            let rline = find_json_line(text, &format!("\"name\": \"{rname}\""));
            let model_permission = r
                .get("modelPermission")
                .and_then(Value::as_str)
                .unwrap_or("read")
                .to_string();
            let mut table_permissions = Vec::new();
            let mut ols = Vec::new();
            if let Some(tps) = r.get("tablePermissions").and_then(Value::as_array) {
                for tp in tps {
                    let Some(tname) = tp.get("name").and_then(Value::as_str) else {
                        continue;
                    };
                    let filter = tp
                        .get("filterExpression")
                        .map(|v| bim_expression(Some(v)))
                        .filter(|s| !s.is_empty());
                    table_permissions.push(TmdlTablePermission {
                        table: tname.to_string(),
                        filter_expression: filter,
                        line: rline,
                    });
                    if let Some(mp) = tp.get("metadataPermission").and_then(Value::as_str) {
                        ols.push(TmdlOlsRule {
                            table: tname.to_string(),
                            column: None,
                            permission: mp.to_string(),
                            line: rline,
                        });
                    }
                    if let Some(cps) = tp.get("columnPermissions").and_then(Value::as_array) {
                        for cp in cps {
                            if let Some(cname) = cp.get("name").and_then(Value::as_str) {
                                ols.push(TmdlOlsRule {
                                    table: tname.to_string(),
                                    column: Some(cname.to_string()),
                                    permission: cp
                                        .get("metadataPermission")
                                        .and_then(Value::as_str)
                                        .unwrap_or("none")
                                        .to_string(),
                                    line: rline,
                                });
                            }
                        }
                    }
                }
            }
            graph.roles.push(TmdlRole {
                name: rname.to_string(),
                model_permission,
                table_permissions,
                object_level_security: ols,
                source_path: path.to_string(),
                line: rline,
            });
        }
    }
}

/// Strip DAX comments (`//`, `--`, `/* ... */`) and double-quoted string
/// literals while keeping brackets and identifiers intact.
pub(crate) fn strip_dax_comments_and_strings(expr: &str) -> String {
    let bytes = expr.as_bytes();
    let mut out = String::with_capacity(expr.len());
    let mut i = 0;
    while i < bytes.len() {
        // Line comments: // or --
        if i + 1 < bytes.len()
            && ((bytes[i] == b'/' && bytes[i + 1] == b'/')
                || (bytes[i] == b'-' && bytes[i + 1] == b'-'))
        {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Block comment: /* ... */
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            out.push(' ');
            continue;
        }
        // Double-quoted string literal (DAX escapes quotes as "")
        if bytes[i] == b'"' {
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'"' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                        i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            out.push(' ');
            continue;
        }
        // Preserve UTF-8 characters safely.
        if let Some(ch) = expr[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

/// Extract referenced measure names and qualified column references from a DAX
/// expression, given the owning table, the set of known measure names, and a
/// map of `lowercase_table -> (canonical_table, lowercase_col -> canonical_col)`.
pub(crate) fn extract_dax_references(
    expr: &str,
    home_table: &str,
    known_measures: &BTreeMap<String, String>,
    table_columns: &BTreeMap<String, (String, BTreeMap<String, String>)>,
) -> (Vec<String>, Vec<ColumnRef>) {
    let clean = strip_dax_comments_and_strings(expr);
    let chars: Vec<char> = clean.chars().collect();
    let len = chars.len();
    let mut measures = BTreeSet::new();
    let mut columns = BTreeSet::new();

    let mut i = 0;
    while i < len {
        // Case 1: 'Table Name'[Item]
        if chars[i] == '\'' {
            let mut j = i + 1;
            let mut table_buf = String::new();
            while j < len {
                if chars[j] == '\'' {
                    if j + 1 < len && chars[j + 1] == '\'' {
                        table_buf.push('\'');
                        j += 2;
                    } else {
                        j += 1;
                        break;
                    }
                } else {
                    table_buf.push(chars[j]);
                    j += 1;
                }
            }
            while j < len && chars[j].is_whitespace() {
                j += 1;
            }
            if j < len
                && chars[j] == '['
                && let Some((item, next_i)) = read_bracketed(&chars, j)
            {
                record_qualified_ref(
                    &table_buf,
                    &item,
                    known_measures,
                    table_columns,
                    &mut measures,
                    &mut columns,
                );
                i = next_i;
                continue;
            }
            i = j.max(i + 1);
            continue;
        }

        // Case 2: Unquoted Table[Item]
        if chars[i].is_alphabetic() || chars[i] == '_' {
            let start = i;
            while i < len && (chars[i].is_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            let ident: String = chars[start..i].iter().collect();
            let mut j = i;
            while j < len && chars[j].is_whitespace() {
                j += 1;
            }
            if j < len
                && chars[j] == '['
                && let Some((item, next_i)) = read_bracketed(&chars, j)
            {
                record_qualified_ref(
                    &ident,
                    &item,
                    known_measures,
                    table_columns,
                    &mut measures,
                    &mut columns,
                );
                i = next_i;
                continue;
            }
            continue;
        }

        // Case 3: Unqualified [MeasureOrColumn]
        if chars[i] == '['
            && let Some((item, next_i)) = read_bracketed(&chars, i)
        {
            let lower_item = item.to_ascii_lowercase();
            if let Some(canon_m) = known_measures.get(&lower_item) {
                measures.insert(canon_m.clone());
            } else if let Some((canon_t, cols)) =
                table_columns.get(&home_table.to_ascii_lowercase())
                && let Some(canon_c) = cols.get(&lower_item)
            {
                columns.insert(ColumnRef {
                    table: canon_t.clone(),
                    column: canon_c.clone(),
                });
            }
            i = next_i;
            continue;
        }

        i += 1;
    }

    (
        measures.into_iter().collect(),
        columns.into_iter().collect(),
    )
}

fn read_bracketed(chars: &[char], open_idx: usize) -> Option<(String, usize)> {
    let mut j = open_idx + 1;
    let mut buf = String::new();
    while j < chars.len() {
        if chars[j] == ']' {
            if j + 1 < chars.len() && chars[j + 1] == ']' {
                buf.push(']');
                j += 2;
            } else {
                return Some((buf.trim().to_string(), j + 1));
            }
        } else {
            buf.push(chars[j]);
            j += 1;
        }
    }
    None
}

fn record_qualified_ref(
    table: &str,
    item: &str,
    known_measures: &BTreeMap<String, String>,
    table_columns: &BTreeMap<String, (String, BTreeMap<String, String>)>,
    measures: &mut BTreeSet<String>,
    columns: &mut BTreeSet<ColumnRef>,
) {
    let lower_t = table.to_ascii_lowercase();
    let lower_i = item.to_ascii_lowercase();
    if let Some((canon_t, cols)) = table_columns.get(&lower_t)
        && let Some(canon_c) = cols.get(&lower_i)
    {
        columns.insert(ColumnRef {
            table: canon_t.clone(),
            column: canon_c.clone(),
        });
        return;
    }
    if let Some(canon_m) = known_measures.get(&lower_i) {
        measures.insert(canon_m.clone());
        return;
    }
    // Keep external/unknown table[column] reference verbatim.
    columns.insert(ColumnRef {
        table: table.to_string(),
        column: item.to_string(),
    });
}

/// Build the full [`MeasureDependencyGraph`] from a [`SemanticModelGraph`]:
/// direct and transitive measure/column dependencies, circular reference
/// detection, and unused-column detection.
pub fn build_measure_dependency_graph(graph: &SemanticModelGraph) -> MeasureDependencyGraph {
    let mut known_measures: BTreeMap<String, String> = BTreeMap::new();
    let mut table_columns: BTreeMap<String, (String, BTreeMap<String, String>)> = BTreeMap::new();

    for t in &graph.tables {
        let mut col_map = BTreeMap::new();
        for c in &t.columns {
            col_map.insert(c.name.to_ascii_lowercase(), c.name.clone());
        }
        table_columns.insert(t.name.to_ascii_lowercase(), (t.name.clone(), col_map));
        for m in &t.measures {
            known_measures.insert(m.name.to_ascii_lowercase(), m.name.clone());
        }
    }

    // 1. Direct dependencies per measure.
    let mut direct_map: BTreeMap<String, (String, Vec<String>, Vec<ColumnRef>)> = BTreeMap::new();
    let mut adjacency: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for t in &graph.tables {
        for m in &t.measures {
            let (mut d_meas, d_cols) =
                extract_dax_references(&m.expression, &t.name, &known_measures, &table_columns);
            // Keep self-references in adjacency so self-cycles are detected!
            d_meas.sort();
            d_meas.dedup();
            adjacency.insert(m.name.clone(), d_meas.clone());
            direct_map.insert(m.name.clone(), (t.name.clone(), d_meas, d_cols));
        }
    }

    // 2. Transitive closure per measure (BFS/DFS, cycle-safe).
    let mut nodes = Vec::with_capacity(direct_map.len());
    for (mname, (tname, d_meas, d_cols)) in &direct_map {
        let mut visited_m = BTreeSet::new();
        let mut stack: Vec<String> = d_meas.clone();
        while let Some(cur) = stack.pop() {
            if visited_m.insert(cur.clone())
                && let Some(neighbors) = adjacency.get(&cur)
            {
                for n in neighbors {
                    if !visited_m.contains(n) {
                        stack.push(n.clone());
                    }
                }
            }
        }
        let mut t_cols: BTreeSet<ColumnRef> = d_cols.iter().cloned().collect();
        for dep_m in &visited_m {
            if let Some((_, _, cols)) = direct_map.get(dep_m) {
                t_cols.extend(cols.iter().cloned());
            }
        }
        nodes.push(MeasureNode {
            table: tname.clone(),
            measure: mname.clone(),
            direct_measures: d_meas.clone(),
            transitive_measures: visited_m.into_iter().collect(),
            direct_columns: d_cols.clone(),
            transitive_columns: t_cols.into_iter().collect(),
        });
    }

    // 3. Cycle detection (deterministic DFS over sorted keys).
    let cycles = detect_cycles(&adjacency);

    // 4. Unused columns: any column not referenced by a measure, relationship,
    //    sort-by target, or RLS filter.
    let mut used: BTreeSet<(String, String)> = BTreeSet::new();
    let mark_used = |used: &mut BTreeSet<(String, String)>, t: &str, c: &str| {
        used.insert((t.to_ascii_lowercase(), c.to_ascii_lowercase()));
    };

    for node in &nodes {
        for cr in &node.direct_columns {
            mark_used(&mut used, &cr.table, &cr.column);
        }
    }
    for rel in &graph.relationships {
        mark_used(&mut used, &rel.from_table, &rel.from_column);
        mark_used(&mut used, &rel.to_table, &rel.to_column);
    }
    for t in &graph.tables {
        for c in &t.columns {
            if let Some(sb) = &c.sort_by {
                mark_used(&mut used, &t.name, sb);
            }
        }
    }
    for role in &graph.roles {
        for tp in &role.table_permissions {
            if let Some(expr) = &tp.filter_expression {
                let (_, cols) =
                    extract_dax_references(expr, &tp.table, &known_measures, &table_columns);
                for cr in cols {
                    mark_used(&mut used, &cr.table, &cr.column);
                }
            }
        }
    }

    let mut unused_columns = Vec::new();
    for t in &graph.tables {
        for c in &t.columns {
            let key = (t.name.to_ascii_lowercase(), c.name.to_ascii_lowercase());
            if !used.contains(&key) {
                unused_columns.push(ColumnRef {
                    table: t.name.clone(),
                    column: c.name.clone(),
                });
            }
        }
    }

    MeasureDependencyGraph {
        nodes,
        adjacency,
        cycles,
        unused_columns,
    }
}

fn detect_cycles(adjacency: &BTreeMap<String, Vec<String>>) -> Vec<Vec<String>> {
    // 0 = unvisited, 1 = on current path, 2 = completely explored
    let mut state: BTreeMap<&str, u8> = BTreeMap::new();
    let mut path: Vec<String> = Vec::new();
    let mut seen_signatures: BTreeSet<String> = BTreeSet::new();
    let mut cycles: Vec<Vec<String>> = Vec::new();

    fn dfs<'a>(
        node: &'a str,
        adjacency: &'a BTreeMap<String, Vec<String>>,
        state: &mut BTreeMap<&'a str, u8>,
        path: &mut Vec<String>,
        seen_signatures: &mut BTreeSet<String>,
        cycles: &mut Vec<Vec<String>>,
    ) {
        state.insert(node, 1);
        path.push(node.to_string());

        if let Some(neighbors) = adjacency.get(node) {
            for next in neighbors {
                match state.get(next.as_str()).copied().unwrap_or(0) {
                    1 => {
                        if let Some(pos) = path.iter().position(|p| p == next) {
                            let mut cycle: Vec<String> = path[pos..].to_vec();
                            // Canonicalize cycle rotation for deduplication.
                            if let Some((min_idx, _)) =
                                cycle.iter().enumerate().min_by(|a, b| a.1.cmp(b.1))
                            {
                                cycle.rotate_left(min_idx);
                            }
                            let sig = cycle.join("->");
                            if seen_signatures.insert(sig) {
                                let first = cycle[0].clone();
                                cycle.push(first);
                                cycles.push(cycle);
                            }
                        }
                    }
                    0 => {
                        if let Some((k, _)) = adjacency.get_key_value(next) {
                            dfs(k.as_str(), adjacency, state, path, seen_signatures, cycles);
                        }
                    }
                    _ => {}
                }
            }
        }

        path.pop();
        state.insert(node, 2);
    }

    for k in adjacency.keys() {
        if state.get(k.as_str()).copied().unwrap_or(0) == 0 {
            dfs(
                k.as_str(),
                adjacency,
                &mut state,
                &mut path,
                &mut seen_signatures,
                &mut cycles,
            );
        }
    }

    cycles
}

fn mermaid_id(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() || out.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        out.insert(0, 'T');
    }
    out
}

/// Export the semantic model schema and measure dependency graph as a Mermaid
/// diagram (ER diagram for tables/relationships plus a comment block if measure
/// dependencies exist).
pub fn tmdl_to_mermaid(graph: &SemanticModelGraph, deps: &MeasureDependencyGraph) -> String {
    let mut out = String::from("erDiagram\n");
    for t in &graph.tables {
        let tid = mermaid_id(&t.name);
        out.push_str(&format!("    {tid} {{\n"));
        for c in &t.columns {
            let dtype = mermaid_id(&c.data_type);
            let cname = mermaid_id(&c.name);
            let hidden = if c.is_hidden { " \"hidden\"" } else { "" };
            out.push_str(&format!("        {dtype} {cname}{hidden}\n"));
        }
        for m in &t.measures {
            let mname = mermaid_id(&m.name);
            out.push_str(&format!("        measure {mname}\n"));
        }
        out.push_str("    }\n");
    }
    for r in &graph.relationships {
        let from_id = mermaid_id(&r.from_table);
        let to_id = mermaid_id(&r.to_table);
        let conn = r.cardinality.mermaid_connector();
        let active = if r.is_active { "" } else { " (inactive)" };
        let label = format!(
            "{} -> {} [{}]{}",
            r.from_column,
            r.to_column,
            r.cross_filter_direction.label(),
            active
        );
        out.push_str(&format!(
            "    {from_id} {conn} {to_id} : \"{}\"\n",
            label.replace('"', "'")
        ));
    }
    if !deps.nodes.is_empty() {
        out.push_str("\n%% Measure Dependencies\n");
        for node in &deps.nodes {
            for dep in &node.direct_measures {
                out.push_str(&format!("%% [{}] --> [{}]\n", node.measure, dep));
            }
        }
    }
    out
}

/// Export the semantic model graph and measure dependency summary as Markdown.
pub fn tmdl_to_markdown(graph: &SemanticModelGraph, deps: &MeasureDependencyGraph) -> String {
    let total_cols: usize = graph.tables.iter().map(|t| t.columns.len()).sum();
    let total_meas: usize = graph.tables.iter().map(|t| t.measures.len()).sum();
    let mut out = format!(
        "# Semantic Model Explorer: `{}`\n\n**{}** table(s), **{}** column(s), **{}** measure(s), **{}** relationship(s), **{}** role(s).\n\n",
        graph.model_name.replace('`', "'"),
        graph.tables.len(),
        total_cols,
        total_meas,
        graph.relationships.len(),
        graph.roles.len(),
    );

    if !graph.tables.is_empty() {
        out.push_str("## Tables\n\n| Table | Mode | Columns | Measures | Source |\n|---|---|---:|---:|---|\n");
        for t in &graph.tables {
            out.push_str(&format!(
                "| {} | {} | {} | {} | {}:{} |\n",
                md_cell(&t.name),
                t.mode.label(),
                t.columns.len(),
                t.measures.len(),
                md_cell(&t.source_path),
                t.line
            ));
        }
        out.push('\n');
    }

    if !graph.relationships.is_empty() {
        out.push_str("## Relationships\n\n| From | To | Cardinality | Cross-Filter | Active |\n|---|---|---|---|---|\n");
        for r in &graph.relationships {
            out.push_str(&format!(
                "| {}.{} | {}.{} | {} | {} | {} |\n",
                md_cell(&r.from_table),
                md_cell(&r.from_column),
                md_cell(&r.to_table),
                md_cell(&r.to_column),
                r.cardinality.label(),
                r.cross_filter_direction.label(),
                if r.is_active { "Yes" } else { "No" }
            ));
        }
        out.push('\n');
    }

    if !deps.nodes.is_empty() {
        out.push_str("## Measure Dependencies\n\n| Table | Measure | Direct Measures | Direct Columns |\n|---|---|---|---|\n");
        for n in &deps.nodes {
            let dm = if n.direct_measures.is_empty() {
                "—".into()
            } else {
                n.direct_measures.join(", ")
            };
            let dc = if n.direct_columns.is_empty() {
                "—".into()
            } else {
                n.direct_columns
                    .iter()
                    .map(|c| format!("{}[{}]", c.table, c.column))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            out.push_str(&format!(
                "| {} | {} | {} | {} |\n",
                md_cell(&n.table),
                md_cell(&n.measure),
                md_cell(&dm),
                md_cell(&dc),
            ));
        }
        out.push('\n');
    }

    if !deps.cycles.is_empty() {
        out.push_str("## Circular Measure References\n\n");
        for c in &deps.cycles {
            out.push_str(&format!("- {}\n", c.join(" -> ")));
        }
        out.push('\n');
    }

    if !deps.unused_columns.is_empty() {
        out.push_str(&format!(
            "## Unused Columns ({})\n\n",
            deps.unused_columns.len()
        ));
        for c in &deps.unused_columns {
            out.push_str(&format!("- `{}[{}]`\n", c.table, c.column));
        }
        out.push('\n');
    }

    out
}

/// Export the semantic model graph and dependency graph as pretty JSON.
pub fn tmdl_to_json(
    graph: &SemanticModelGraph,
    deps: &MeasureDependencyGraph,
) -> Result<String, serde_json::Error> {
    #[derive(Serialize)]
    struct Bundle<'a> {
        model: &'a SemanticModelGraph,
        dependencies: &'a MeasureDependencyGraph,
    }
    serde_json::to_string_pretty(&Bundle {
        model: graph,
        dependencies: deps,
    })
}

/// Build a realistic sample [`SemanticModelGraph`] for UI previews, demos, and tests.
pub fn sample_semantic_model_graph() -> SemanticModelGraph {
    use crate::definition::{DecodedPart, PartKind};
    let part = |path: &str, text: &str| DecodedPart {
        path: path.into(),
        kind: PartKind::Tmdl,
        bytes: text.as_bytes().to_vec(),
        sha256: String::new(),
        text: Some(text.into()),
    };

    let def = DecodedDefinition {
        format: Some("TMDL".into()),
        parts: vec![
            part(
                "definition/model.tmdl",
                "model RetailSales\n\tannotation __PBI_TimeIntelligenceEnabled = 0\n",
            ),
            part(
                "definition/tables/Orders.tmdl",
                "\
table Orders
\tcolumn OrderId
\t\tdataType: int64
\t\tisHidden
\t\tsourceColumn: order_id
\tcolumn CustomerId
\t\tdataType: int64
\t\tsourceColumn: customer_id
\tcolumn OrderDate
\t\tdataType: dateTime
\t\tsourceColumn: order_date
\tcolumn GrossAmount
\t\tdataType: decimal
\t\tsourceColumn: gross_amount
\tcolumn DiscountPct
\t\tdataType: double
\t\tsourceColumn: discount_pct
\tcolumn Region
\t\tdataType: string
\t\tsourceColumn: region
\tcolumn LegacyNotes
\t\tdataType: string
\t\tsourceColumn: legacy_notes
\tmeasure 'Gross Revenue' = SUM(Orders[GrossAmount])
\t\tformatString: $#,0.00
\tmeasure 'Net Revenue' =
\t\tSUMX(Orders, Orders[GrossAmount] * (1 - Orders[DiscountPct]))
\t\tformatString: $#,0.00
\tmeasure 'Discount Impact' = [Gross Revenue] - [Net Revenue]
\t\tformatString: $#,0.00
\tmeasure 'Discount Rate' = [Discount Impact] / [Gross Revenue]
\tpartition Orders = entity
\t\tmode: directLake
\t\tsource
\t\t\tentityName: orders
\t\t\tschemaName: dbo
",
            ),
            part(
                "definition/tables/Customers.tmdl",
                "\
table Customers
\tcolumn CustomerId
\t\tdataType: int64
\t\tsourceColumn: customer_id
\tcolumn CustomerName
\t\tdataType: string
\t\tsourceColumn: customer_name
\tcolumn Segment
\t\tdataType: string
\t\tsourceColumn: segment
\tpartition Customers = entity
\t\tmode: directLake
\t\tsource
\t\t\tentityName: customers
\t\t\tschemaName: dbo
",
            ),
            part(
                "definition/relationships.tmdl",
                "\
relationship Orders_Customers
\tfromColumn: Orders.CustomerId
\ttoColumn: Customers.CustomerId
\tfromCardinality: many
\ttoCardinality: one
\tcrossFilteringBehavior: oneDirection
",
            ),
            part(
                "definition/roles/RegionalManagers.tmdl",
                "\
role 'Regional Managers'
\tmodelPermission: read
\ttablePermission Orders = Orders[Region] = \"West\"
",
            ),
        ],
        rejected: Vec::new(),
    };

    parse_semantic_model(&def)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definition::{DecodedPart, PartKind};

    fn text_part(path: &str, text: &str) -> DecodedPart {
        DecodedPart {
            path: path.into(),
            kind: PartKind::Tmdl,
            bytes: text.as_bytes().to_vec(),
            sha256: String::new(),
            text: Some(text.into()),
        }
    }

    #[test]
    fn a_role_file_may_hold_several_roles_and_long_filters() {
        let text = "role A\n\tmodelPermission: read\n\n\ttablePermission Orders =\n\t\t\tVAR u = USERNAME()\n\n\t\t\tRETURN [Region] = u\n\t\tcolumnPermission Cost = none\n\nrole 'B b'\n\ttablePermission Orders = ```\n\t\t\t[Region] = \"x\"\n\t\t\t```\n\n\ttablePermission Shops = [id] = 1\n";
        for text in [text.to_string(), text.replace('\n', "\r\n")] {
            let roles = parse_roles_tmdl("definition/roles/r.tmdl", &text);
            let names: Vec<&str> = roles.iter().map(|r| r.name.as_str()).collect();
            assert_eq!(names, ["A", "B b"]);
            let filter = |r: usize, t: usize| {
                let p = &roles[r].table_permissions[t];
                (p.line, p.filter_expression.clone().unwrap_or_default())
            };
            assert_eq!(
                filter(0, 0),
                (4, "VAR u = USERNAME()\n\nRETURN [Region] = u".to_string())
            );
            assert_eq!(filter(1, 0), (11, "[Region] = \"x\"".to_string()));
            assert_eq!(filter(1, 1), (15, "[id] = 1".to_string()));
            assert_eq!(
                roles[0].object_level_security[0].column.as_deref(),
                Some("Cost")
            );
        }
    }

    #[test]
    fn parses_sample_tmdl_and_builds_measure_dependency_graph() {
        let model = sample_semantic_model_graph();
        assert_eq!(model.model_name, "RetailSales");
        assert_eq!(model.auto_date_time, Some(false));
        assert_eq!(model.tables.len(), 2);
        assert_eq!(model.relationships.len(), 1);
        assert_eq!(model.roles.len(), 1);

        let orders = model.tables.iter().find(|t| t.name == "Orders").unwrap();
        assert_eq!(orders.mode, TableMode::DirectLake);
        assert_eq!(orders.source_path, "definition/tables/Orders.tmdl");
        assert_eq!(orders.line, 1);
        assert_eq!(orders.measures.len(), 4);

        let deps = build_measure_dependency_graph(&model);
        assert!(deps.cycles.is_empty());

        let discount_rate = deps
            .nodes
            .iter()
            .find(|n| n.measure == "Discount Rate")
            .unwrap();
        assert_eq!(
            discount_rate.direct_measures,
            vec!["Discount Impact", "Gross Revenue"]
        );
        assert!(
            discount_rate
                .transitive_measures
                .contains(&"Net Revenue".to_string())
        );
        assert!(discount_rate.transitive_columns.contains(&ColumnRef {
            table: "Orders".into(),
            column: "DiscountPct".into(),
        }));

        // Region is used in RLS, CustomerId in relationship, GrossAmount/DiscountPct in measures.
        assert!(!deps.unused_columns.contains(&ColumnRef {
            table: "Orders".into(),
            column: "Region".into(),
        }));
        assert!(deps.unused_columns.contains(&ColumnRef {
            table: "Orders".into(),
            column: "LegacyNotes".into(),
        }));

        let mermaid = tmdl_to_mermaid(&model, &deps);
        assert!(mermaid.contains("erDiagram"));
        assert!(mermaid.contains("Orders }o--|| Customers"));

        let md = tmdl_to_markdown(&model, &deps);
        assert!(md.contains("# Semantic Model Explorer: `RetailSales`"));
        assert!(md.contains("Discount Rate"));

        let json = tmdl_to_json(&model, &deps).unwrap();
        assert!(json.contains("\"RetailSales\""));
    }

    #[test]
    fn parses_model_bim_json_completely() {
        let bim = r#"{
  "name": "FinanceBim",
  "model": {
    "annotations": [
      { "name": "__PBI_TimeIntelligenceEnabled", "value": "1" }
    ],
    "tables": [
      {
        "name": "Ledger",
        "partitions": [
          { "name": "LedgerPart", "mode": "import", "source": { "type": "m" } }
        ],
        "columns": [
          { "name": "AccountKey", "dataType": "int64", "isHidden": true },
          { "name": "Amount", "dataType": "decimal", "formatString": "$#,0.00" },
          { "name": "MonthName", "dataType": "string", "sortByColumn": "MonthNum" },
          { "name": "MonthNum", "dataType": "int64", "isHidden": true },
          { "name": "UnusedCol", "dataType": "string" }
        ],
        "measures": [
          {
            "name": "Total Amount",
            "expression": ["SUM(", "  Ledger[Amount]", ")"],
            "formatString": "$#,0.00"
          },
          {
            "name": "Double Amount",
            "expression": "[Total Amount] * 2"
          }
        ]
      },
      {
        "name": "Accounts",
        "partitions": [
          { "name": "AccountsPart", "mode": "import", "source": { "type": "m" } }
        ],
        "columns": [
          { "name": "AccountKey", "dataType": "int64" },
          { "name": "AccountName", "dataType": "string" }
        ]
      }
    ],
    "relationships": [
      {
        "name": "Ledger_Accounts",
        "fromTable": "Ledger",
        "fromColumn": "AccountKey",
        "toTable": "Accounts",
        "toColumn": "AccountKey",
        "crossFilteringBehavior": "bothDirections"
      }
    ],
    "roles": [
      {
        "name": "Auditors",
        "modelPermission": "read",
        "tablePermissions": [
          {
            "name": "Accounts",
            "filterExpression": "Accounts[AccountName] <> \"Internal\""
          }
        ]
      }
    ]
  }
}"#;
        let def = DecodedDefinition {
            format: Some("TMSL".into()),
            parts: vec![text_part("model.bim", bim)],
            rejected: Vec::new(),
        };
        let model = parse_semantic_model(&def);
        assert_eq!(model.model_name, "FinanceBim");
        assert_eq!(model.auto_date_time, Some(true));
        assert_eq!(model.tables.len(), 2);
        assert_eq!(model.relationships.len(), 1);
        assert_eq!(
            model.relationships[0].cross_filter_direction,
            CrossFilterDirection::Both
        );
        assert_eq!(model.roles.len(), 1);

        let deps = build_measure_dependency_graph(&model);
        // MonthNum is used via sortByColumn, AccountName via RLS, Amount via measure.
        assert!(!deps.unused_columns.contains(&ColumnRef {
            table: "Ledger".into(),
            column: "MonthNum".into(),
        }));
        assert!(!deps.unused_columns.contains(&ColumnRef {
            table: "Accounts".into(),
            column: "AccountName".into(),
        }));
        assert!(deps.unused_columns.contains(&ColumnRef {
            table: "Ledger".into(),
            column: "UnusedCol".into(),
        }));
    }

    #[test]
    fn detects_circular_measure_references_and_ignores_comments_and_strings() {
        let tmdl = "\
table Metrics
\tcolumn Value
\t\tdataType: int64
\tmeasure A = [B] + SUM(Metrics[Value]) // [NotAMeasure]
\tmeasure B = [C] /* [AlsoIgnored] */
\tmeasure C = [A] + IF(\"[Fake]\" = \"x\", 1, 0)
";
        let def = DecodedDefinition {
            format: Some("TMDL".into()),
            parts: vec![text_part("definition/tables/Metrics.tmdl", tmdl)],
            rejected: Vec::new(),
        };
        let model = parse_semantic_model(&def);
        let deps = build_measure_dependency_graph(&model);
        assert_eq!(deps.cycles.len(), 1);
        assert_eq!(deps.cycles[0], vec!["A", "B", "C", "A"]);

        let node_a = deps.nodes.iter().find(|n| n.measure == "A").unwrap();
        assert_eq!(node_a.direct_measures, vec!["B"]);
    }
}
