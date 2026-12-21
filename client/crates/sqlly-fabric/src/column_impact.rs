//! Column-Level Report-to-Lakehouse Impact Analysis for Microsoft Fabric.
//!
//! Answers "What breaks if I drop or rename `table.column`?" by chaining:
//! Delta table column -> SQL views -> Semantic Model columns & DAX measures
//! (direct and transitive) -> Relationships & RLS/OLS rules -> Power BI report
//! visuals (both legacy `report.json` and PBIR `definition/pages/*/visuals/*/visual.json`).

use std::collections::{BTreeMap, BTreeSet};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::definition::DecodedDefinition;
use crate::export::{csv_field, md_cell};
use crate::tmdl_explorer::{
    SemanticModelGraph, build_measure_dependency_graph, extract_dax_references,
    sample_semantic_model_graph,
};

/// Reference to a semantic model column bound in a Power BI visual.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ColumnBinding {
    pub table: String,
    pub column: String,
}

/// Reference to a semantic model measure bound in a Power BI visual.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct MeasureBinding {
    pub table: String,
    pub measure: String,
}

/// One Power BI report visual and the semantic model columns/measures it binds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportVisualRef {
    pub report_name: String,
    pub page_name: String,
    pub visual_id: String,
    pub visual_type: String,
    pub columns: Vec<ColumnBinding>,
    pub measures: Vec<MeasureBinding>,
}

/// SQL view definition (from a Fabric Warehouse or Lakehouse SQL endpoint).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SqlViewDef {
    pub workspace: String,
    pub view_name: String,
    pub sql: String,
}

/// Extracted table and column lineage references from one SQL view.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SqlViewLineage {
    pub view_name: String,
    pub referenced_tables: Vec<String>,
    pub qualified_columns: Vec<(String, String)>,
    pub unqualified_identifiers: Vec<String>,
    pub uses_select_star: bool,
}

/// One SQL view impacted by a column drop or rename.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImpactedView {
    pub workspace: String,
    pub view_name: String,
    pub match_reason: String,
}

/// One semantic model column impacted by a column drop or rename.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImpactedModelColumn {
    pub table: String,
    pub column: String,
    pub source_path: String,
    pub line: usize,
    pub match_reason: String,
}

/// One DAX measure impacted directly or transitively by a column drop or rename.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImpactedMeasure {
    pub table: String,
    pub measure: String,
    pub is_direct: bool,
    pub via_measures: Vec<String>,
    pub source_path: String,
    pub line: usize,
}

/// One semantic model relationship impacted by a column drop or rename.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImpactedRelationship {
    pub name: String,
    pub from_table: String,
    pub from_column: String,
    pub to_table: String,
    pub to_column: String,
    pub source_path: String,
    pub line: usize,
}

/// One RLS/OLS rule impacted by a column drop or rename.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImpactedRlsRule {
    pub role_name: String,
    pub table: String,
    pub filter_expression: String,
    pub source_path: String,
    pub line: usize,
}

/// One Power BI report visual impacted by a column drop or rename.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImpactedVisual {
    pub report_name: String,
    pub page_name: String,
    pub visual_id: String,
    pub visual_type: String,
    pub matched_bindings: Vec<String>,
}

/// End-to-end column impact analysis report from Delta/SQL through Semantic
/// Model to Power BI report visuals.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnImpactReport {
    pub target_table: String,
    pub target_column: String,
    pub affected_views: Vec<ImpactedView>,
    pub affected_model_columns: Vec<ImpactedModelColumn>,
    pub affected_measures: Vec<ImpactedMeasure>,
    pub affected_relationships: Vec<ImpactedRelationship>,
    pub affected_rls_rules: Vec<ImpactedRlsRule>,
    pub affected_visuals: Vec<ImpactedVisual>,
    pub total_impacted: usize,
    pub summary: String,
}

/// Extract Power BI report visuals and their bound `Table.Column` / `Table.Measure`
/// references from either legacy `report.json` or PBIR `definition/pages/*/visuals/*/visual.json`.
pub fn extract_report_visuals(report_name: &str, def: &DecodedDefinition) -> Vec<ReportVisualRef> {
    let mut visuals = Vec::new();
    let mut pbir_page_names: BTreeMap<String, String> = BTreeMap::new();

    // First pass: collect PBIR page display names from definition/pages/<pageId>/page.json.
    for part in &def.parts {
        let lower = part.path.to_ascii_lowercase();
        if lower.ends_with("/page.json")
            && lower.contains("/pages/")
            && let Some(text) = part.text.as_deref()
            && let Ok(v) = serde_json::from_str::<Value>(text)
            && let Some(page_id) = extract_pbir_page_id(&part.path)
        {
            let display = v
                .get("displayName")
                .or_else(|| v.get("name"))
                .and_then(Value::as_str)
                .unwrap_or(&page_id)
                .to_string();
            pbir_page_names.insert(page_id, display);
        }
    }

    // Second pass: parse legacy report.json and PBIR visual.json files.
    for part in &def.parts {
        let Some(text) = part.text.as_deref() else {
            continue;
        };
        let lower = part.path.to_ascii_lowercase();
        if lower == "report.json" || lower.ends_with("/report.json") {
            visuals.extend(parse_legacy_report_json(report_name, text));
        } else if lower.ends_with("/visual.json")
            && lower.contains("/visuals/")
            && let Some(vis) =
                parse_pbir_visual_json(report_name, &part.path, text, &pbir_page_names)
        {
            visuals.push(vis);
        }
    }

    visuals
}

fn extract_pbir_page_id(path: &str) -> Option<String> {
    let segs: Vec<&str> = path.split('/').collect();
    for (i, seg) in segs.iter().enumerate() {
        if seg.eq_ignore_ascii_case("pages")
            && let Some(next) = segs.get(i + 1)
        {
            return Some((*next).to_string());
        }
    }
    None
}

fn parse_legacy_report_json(report_name: &str, text: &str) -> Vec<ReportVisualRef> {
    let mut out = Vec::new();
    let Ok(root) = serde_json::from_str::<Value>(text) else {
        return out;
    };
    let Some(sections) = root.get("sections").and_then(Value::as_array) else {
        return out;
    };

    for section in sections {
        let page_name = section
            .get("displayName")
            .or_else(|| section.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("Page")
            .to_string();
        let Some(containers) = section.get("visualContainers").and_then(Value::as_array) else {
            continue;
        };
        for (idx, vc) in containers.iter().enumerate() {
            let cfg_val: Option<Value> = match vc.get("config") {
                Some(Value::String(s)) => serde_json::from_str(s).ok(),
                Some(v @ Value::Object(_)) => Some(v.clone()),
                _ => None,
            };
            let visual_id = cfg_val
                .as_ref()
                .and_then(|c| c.get("name"))
                .and_then(Value::as_str)
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("visual_{idx}"));
            let visual_type = cfg_val
                .as_ref()
                .and_then(|c| c.pointer("/singleVisual/visualType"))
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();

            let mut cols = BTreeSet::new();
            let mut meas = BTreeSet::new();
            let mut alias_map = BTreeMap::new();

            if let Some(cfg) = &cfg_val {
                collect_from_aliases(cfg, &mut alias_map);
                walk_pbi_bindings(cfg, &alias_map, &mut cols, &mut meas);
            }
            if let Some(q) = vc.get("query") {
                let q_val = match q {
                    Value::String(s) => serde_json::from_str::<Value>(s).ok(),
                    other => Some(other.clone()),
                };
                if let Some(qv) = q_val {
                    collect_from_aliases(&qv, &mut alias_map);
                    walk_pbi_bindings(&qv, &alias_map, &mut cols, &mut meas);
                }
            }
            if let Some(f) = vc.get("filters") {
                let f_val = match f {
                    Value::String(s) => serde_json::from_str::<Value>(s).ok(),
                    other => Some(other.clone()),
                };
                if let Some(fv) = f_val {
                    walk_pbi_bindings(&fv, &alias_map, &mut cols, &mut meas);
                }
            }

            if !cols.is_empty() || !meas.is_empty() {
                out.push(ReportVisualRef {
                    report_name: report_name.to_string(),
                    page_name: page_name.clone(),
                    visual_id,
                    visual_type,
                    columns: cols.into_iter().collect(),
                    measures: meas.into_iter().collect(),
                });
            }
        }
    }

    out
}

fn parse_pbir_visual_json(
    report_name: &str,
    path: &str,
    text: &str,
    page_names: &BTreeMap<String, String>,
) -> Option<ReportVisualRef> {
    let root: Value = serde_json::from_str(text).ok()?;
    let page_id = extract_pbir_page_id(path).unwrap_or_else(|| "Page".into());
    let page_name = page_names
        .get(&page_id)
        .cloned()
        .unwrap_or_else(|| page_id.clone());
    let visual_id = root
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("visual")
        .to_string();
    let visual_type = root
        .pointer("/visual/visualType")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();

    let mut alias_map = BTreeMap::new();
    let mut cols = BTreeSet::new();
    let mut meas = BTreeSet::new();
    collect_from_aliases(&root, &mut alias_map);
    walk_pbi_bindings(&root, &alias_map, &mut cols, &mut meas);

    Some(ReportVisualRef {
        report_name: report_name.to_string(),
        page_name,
        visual_id,
        visual_type,
        columns: cols.into_iter().collect(),
        measures: meas.into_iter().collect(),
    })
}

fn collect_from_aliases(val: &Value, alias_map: &mut BTreeMap<String, String>) {
    match val {
        Value::Object(map) => {
            if let Some(Value::Array(from_arr)) = map.get("From") {
                for entry in from_arr {
                    if let (Some(name), Some(entity)) = (
                        entry.get("Name").and_then(Value::as_str),
                        entry.get("Entity").and_then(Value::as_str),
                    ) {
                        alias_map.insert(name.to_string(), entity.to_string());
                    }
                }
            }
            for v in map.values() {
                collect_from_aliases(v, alias_map);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                collect_from_aliases(item, alias_map);
            }
        }
        _ => {}
    }
}

fn resolve_entity(node: &Value, alias_map: &BTreeMap<String, String>) -> Option<String> {
    let sr = node.pointer("/Expression/SourceRef")?;
    if let Some(entity) = sr.get("Entity").and_then(Value::as_str) {
        return Some(entity.to_string());
    }
    if let Some(src) = sr.get("Source").and_then(Value::as_str) {
        return Some(
            alias_map
                .get(src)
                .cloned()
                .unwrap_or_else(|| src.to_string()),
        );
    }
    None
}

fn walk_pbi_bindings(
    val: &Value,
    alias_map: &BTreeMap<String, String>,
    cols: &mut BTreeSet<ColumnBinding>,
    meas: &mut BTreeSet<MeasureBinding>,
) {
    match val {
        Value::Object(map) => {
            if let Some(col_obj) = map.get("Column")
                && let (Some(table), Some(column)) = (
                    resolve_entity(col_obj, alias_map),
                    col_obj.get("Property").and_then(Value::as_str),
                )
            {
                cols.insert(ColumnBinding {
                    table,
                    column: column.to_string(),
                });
            }
            if let Some(meas_obj) = map.get("Measure")
                && let (Some(table), Some(measure)) = (
                    resolve_entity(meas_obj, alias_map),
                    meas_obj.get("Property").and_then(Value::as_str),
                )
            {
                meas.insert(MeasureBinding {
                    table,
                    measure: measure.to_string(),
                });
            }
            for v in map.values() {
                walk_pbi_bindings(v, alias_map, cols, meas);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                walk_pbi_bindings(item, alias_map, cols, meas);
            }
        }
        _ => {}
    }
}

fn clean_sql_ident(raw: &str) -> String {
    raw.trim()
        .trim_matches(|c| matches!(c, '[' | ']' | '"' | '`'))
        .to_string()
}

fn base_table_name(raw: &str) -> String {
    let cleaned = raw
        .split('.')
        .map(clean_sql_ident)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>();
    cleaned
        .last()
        .cloned()
        .unwrap_or_else(|| clean_sql_ident(raw))
}

fn strip_sql_comments(sql: &str) -> String {
    let bytes = sql.as_bytes();
    let mut out = String::with_capacity(sql.len());
    let mut i = 0;
    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b'-' && bytes[i + 1] == b'-' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            out.push(' ');
            continue;
        }
        if let Some(ch) = sql[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

/// Extract referenced tables, aliases, and column references from a SQL view.
pub fn extract_sql_view_references(view: &SqlViewDef) -> SqlViewLineage {
    let sql = strip_sql_comments(&view.sql);

    // Match FROM / JOIN <table> [AS] [<alias>]
    let from_re = Regex::new(
        r"(?i)\b(?:FROM|JOIN)\s+((?:\[[^\]]+\]|`[^`]+`|[A-Za-z_][A-Za-z0-9_]*)(?:\s*\.\s*(?:\[[^\]]+\]|`[^`]+`|[A-Za-z_][A-Za-z0-9_]*))*)(?:\s+(?:AS\s+)?([A-Za-z_][A-Za-z0-9_]*))?",
    )
    .expect("valid FROM/JOIN regex");

    let sql_keywords: BTreeSet<&'static str> = [
        "where",
        "join",
        "inner",
        "left",
        "right",
        "full",
        "cross",
        "on",
        "group",
        "order",
        "having",
        "union",
        "except",
        "intersect",
        "as",
        "select",
        "from",
        "and",
        "or",
        "set",
        "values",
        "into",
        "outer",
        "with",
    ]
    .into_iter()
    .collect();

    let mut alias_to_table: BTreeMap<String, String> = BTreeMap::new();
    let mut tables = BTreeSet::new();

    for cap in from_re.captures_iter(&sql) {
        let raw_table = cap[1].replace(' ', "");
        let base = base_table_name(&raw_table);
        tables.insert(raw_table.clone());
        alias_to_table.insert(base.to_ascii_lowercase(), raw_table.clone());
        if let Some(alias_m) = cap.get(2) {
            let alias = alias_m.as_str();
            if !sql_keywords.contains(alias.to_ascii_lowercase().as_str()) {
                alias_to_table.insert(alias.to_ascii_lowercase(), raw_table.clone());
            }
        }
    }

    // Match qualified column references: <alias_or_table>.<column>
    let qual_re = Regex::new(
        r"(?:\[([^\]]+)\]|`([^`]+)`|\b([A-Za-z_][A-Za-z0-9_]*))\s*\.\s*(?:\[([^\]]+)\]|`([^`]+)`|([A-Za-z_][A-Za-z0-9_]*))",
    )
    .expect("valid qualified column regex");

    let mut qualified_columns = BTreeSet::new();
    for cap in qual_re.captures_iter(&sql) {
        let lhs = cap
            .get(1)
            .or_else(|| cap.get(2))
            .or_else(|| cap.get(3))
            .map(|m| m.as_str())
            .unwrap_or("");
        let rhs = cap
            .get(4)
            .or_else(|| cap.get(5))
            .or_else(|| cap.get(6))
            .map(|m| m.as_str())
            .unwrap_or("");
        if let Some(resolved_table) = alias_to_table.get(&lhs.to_ascii_lowercase()) {
            qualified_columns.insert((resolved_table.clone(), rhs.to_string()));
        }
    }

    let select_star_re = Regex::new(
        r"(?i)\bSELECT\s+(?:TOP\s*\([^)]+\)\s+)?(?:DISTINCT\s+)?(?:\*|[A-Za-z_][A-Za-z0-9_]*\.\*)",
    )
    .expect("valid SELECT * regex");
    let uses_select_star = select_star_re.is_match(&sql);

    let ident_re = Regex::new(r"\b([A-Za-z_][A-Za-z0-9_]*)\b").expect("valid ident regex");
    let unqualified_identifiers: BTreeSet<String> = ident_re
        .captures_iter(&sql)
        .map(|c| c[1].to_string())
        .collect();

    SqlViewLineage {
        view_name: view.view_name.clone(),
        referenced_tables: tables.into_iter().collect(),
        qualified_columns: qualified_columns.into_iter().collect(),
        unqualified_identifiers: unqualified_identifiers.into_iter().collect(),
        uses_select_star,
    }
}

fn table_matches(candidate: &str, target: &str) -> bool {
    candidate.eq_ignore_ascii_case(target)
        || base_table_name(candidate).eq_ignore_ascii_case(&base_table_name(target))
}

/// Analyze full downstream impact of dropping or renaming `target_table.target_column`
/// across SQL views, Semantic Model columns, DAX measures, relationships, RLS rules,
/// and Power BI report visuals.
pub fn analyze_column_impact(
    target_table: &str,
    target_column: &str,
    model: &SemanticModelGraph,
    views: &[SqlViewDef],
    visuals: &[ReportVisualRef],
) -> ColumnImpactReport {
    let target_col_lower = target_column.to_ascii_lowercase();

    // 1. SQL Views
    let mut affected_views = Vec::new();
    let mut affected_view_names: BTreeSet<String> = BTreeSet::new();
    for v in views {
        let lineage = extract_sql_view_references(v);
        let touches_table = lineage
            .referenced_tables
            .iter()
            .any(|t| table_matches(t, target_table));
        if !touches_table {
            continue;
        }
        let has_qualified = lineage
            .qualified_columns
            .iter()
            .any(|(t, c)| table_matches(t, target_table) && c.eq_ignore_ascii_case(target_column));
        let has_unqualified = lineage
            .unqualified_identifiers
            .iter()
            .any(|id| id.eq_ignore_ascii_case(target_column));

        let reason = if has_qualified {
            Some(format!(
                "References {target_table}.{target_column} directly"
            ))
        } else if lineage.uses_select_star {
            Some(format!("Uses SELECT * over {target_table}"))
        } else if has_unqualified {
            Some(format!(
                "References column `{target_column}` from {target_table}"
            ))
        } else {
            None
        };

        if let Some(match_reason) = reason {
            affected_view_names.insert(base_table_name(&v.view_name).to_ascii_lowercase());
            affected_views.push(ImpactedView {
                workspace: v.workspace.clone(),
                view_name: v.view_name.clone(),
                match_reason,
            });
        }
    }

    // 2. Semantic Model Columns
    let mut affected_model_columns = Vec::new();
    let mut impacted_col_keys: BTreeSet<(String, String)> = BTreeSet::new();

    for t in &model.tables {
        let matches_direct_table = table_matches(&t.name, target_table)
            || t.partitions.iter().any(|p| {
                p.entity_name
                    .as_deref()
                    .is_some_and(|e| table_matches(e, target_table))
            });
        let matches_view = affected_view_names
            .contains(&base_table_name(&t.name).to_ascii_lowercase())
            || t.partitions.iter().any(|p| {
                p.entity_name.as_deref().is_some_and(|e| {
                    affected_view_names.contains(&base_table_name(e).to_ascii_lowercase())
                })
            });

        if !matches_direct_table && !matches_view {
            continue;
        }

        for c in &t.columns {
            let col_match = c.name.eq_ignore_ascii_case(target_column)
                || c.source_column
                    .as_deref()
                    .is_some_and(|sc| sc.eq_ignore_ascii_case(target_column));
            if col_match {
                let reason = if matches_direct_table {
                    if c.source_column
                        .as_deref()
                        .is_some_and(|sc| sc.eq_ignore_ascii_case(target_column))
                    {
                        format!("Bound via sourceColumn `{target_column}`")
                    } else {
                        format!("Matches column `{target_column}` on table `{}`", t.name)
                    }
                } else {
                    format!("Backed by impacted SQL view feeding `{}`", t.name)
                };
                impacted_col_keys
                    .insert((t.name.to_ascii_lowercase(), c.name.to_ascii_lowercase()));
                affected_model_columns.push(ImpactedModelColumn {
                    table: t.name.clone(),
                    column: c.name.clone(),
                    source_path: t.source_path.clone(),
                    line: c.line,
                    match_reason: reason,
                });
            }
        }
    }

    // 3. DAX Measures (direct + transitive via MeasureDependencyGraph)
    let deps = build_measure_dependency_graph(model);
    let mut measure_meta: BTreeMap<String, (String, usize)> = BTreeMap::new();
    for t in &model.tables {
        for m in &t.measures {
            measure_meta.insert(m.name.clone(), (t.source_path.clone(), m.line));
        }
    }

    let mut affected_measures = Vec::new();
    let mut impacted_measure_names: BTreeSet<String> = BTreeSet::new();

    for node in &deps.nodes {
        let is_direct = node.direct_columns.iter().any(|cr| {
            impacted_col_keys.contains(&(
                cr.table.to_ascii_lowercase(),
                cr.column.to_ascii_lowercase(),
            )) || (table_matches(&cr.table, target_table)
                && cr.column.to_ascii_lowercase() == target_col_lower)
        });
        let is_transitive = !is_direct
            && node.transitive_columns.iter().any(|cr| {
                impacted_col_keys.contains(&(
                    cr.table.to_ascii_lowercase(),
                    cr.column.to_ascii_lowercase(),
                )) || (table_matches(&cr.table, target_table)
                    && cr.column.to_ascii_lowercase() == target_col_lower)
            });

        if is_direct || is_transitive {
            let (source_path, line) = measure_meta
                .get(&node.measure)
                .cloned()
                .unwrap_or_else(|| (model.model_source_path.clone(), 1));
            let via_measures = if is_direct {
                Vec::new()
            } else {
                node.direct_measures.clone()
            };
            impacted_measure_names.insert(node.measure.to_ascii_lowercase());
            affected_measures.push(ImpactedMeasure {
                table: node.table.clone(),
                measure: node.measure.clone(),
                is_direct,
                via_measures,
                source_path,
                line,
            });
        }
    }

    // 4. Relationships
    let mut affected_relationships = Vec::new();
    for rel in &model.relationships {
        let from_hit = impacted_col_keys.contains(&(
            rel.from_table.to_ascii_lowercase(),
            rel.from_column.to_ascii_lowercase(),
        ));
        let to_hit = impacted_col_keys.contains(&(
            rel.to_table.to_ascii_lowercase(),
            rel.to_column.to_ascii_lowercase(),
        ));
        if from_hit || to_hit {
            affected_relationships.push(ImpactedRelationship {
                name: rel.name.clone(),
                from_table: rel.from_table.clone(),
                from_column: rel.from_column.clone(),
                to_table: rel.to_table.clone(),
                to_column: rel.to_column.clone(),
                source_path: rel.source_path.clone(),
                line: rel.line,
            });
        }
    }

    // 5. RLS & OLS rules
    let mut known_measures: BTreeMap<String, String> = BTreeMap::new();
    let mut table_columns: BTreeMap<String, (String, BTreeMap<String, String>)> = BTreeMap::new();
    for t in &model.tables {
        let mut cm = BTreeMap::new();
        for c in &t.columns {
            cm.insert(c.name.to_ascii_lowercase(), c.name.clone());
        }
        table_columns.insert(t.name.to_ascii_lowercase(), (t.name.clone(), cm));
        for m in &t.measures {
            known_measures.insert(m.name.to_ascii_lowercase(), m.name.clone());
        }
    }

    let mut affected_rls_rules = Vec::new();
    for role in &model.roles {
        for tp in &role.table_permissions {
            if let Some(expr) = &tp.filter_expression {
                let (_, cols) =
                    extract_dax_references(expr, &tp.table, &known_measures, &table_columns);
                let hits = cols.iter().any(|cr| {
                    impacted_col_keys.contains(&(
                        cr.table.to_ascii_lowercase(),
                        cr.column.to_ascii_lowercase(),
                    ))
                });
                if hits {
                    affected_rls_rules.push(ImpactedRlsRule {
                        role_name: role.name.clone(),
                        table: tp.table.clone(),
                        filter_expression: expr.clone(),
                        source_path: role.source_path.clone(),
                        line: tp.line,
                    });
                }
            }
        }
        for ols in &role.object_level_security {
            if let Some(col) = &ols.column
                && impacted_col_keys
                    .contains(&(ols.table.to_ascii_lowercase(), col.to_ascii_lowercase()))
            {
                affected_rls_rules.push(ImpactedRlsRule {
                    role_name: role.name.clone(),
                    table: ols.table.clone(),
                    filter_expression: format!("OLS {col} = {}", ols.permission),
                    source_path: role.source_path.clone(),
                    line: ols.line,
                });
            }
        }
    }

    // 6. Power BI Report Visuals
    let mut affected_visuals = Vec::new();
    for vis in visuals {
        let mut matched = Vec::new();
        for c in &vis.columns {
            if impacted_col_keys
                .contains(&(c.table.to_ascii_lowercase(), c.column.to_ascii_lowercase()))
            {
                matched.push(format!("Column {}.{}", c.table, c.column));
            }
        }
        for m in &vis.measures {
            if impacted_measure_names.contains(&m.measure.to_ascii_lowercase()) {
                matched.push(format!("Measure {}.[{}]", m.table, m.measure));
            }
        }
        if !matched.is_empty() {
            affected_visuals.push(ImpactedVisual {
                report_name: vis.report_name.clone(),
                page_name: vis.page_name.clone(),
                visual_id: vis.visual_id.clone(),
                visual_type: vis.visual_type.clone(),
                matched_bindings: matched,
            });
        }
    }

    let total_impacted = affected_views.len()
        + affected_model_columns.len()
        + affected_measures.len()
        + affected_relationships.len()
        + affected_rls_rules.len()
        + affected_visuals.len();

    let summary = format!(
        "Dropping or renaming {target_table}.{target_column} impacts {} SQL view(s), {} semantic model column(s), {} measure(s), {} relationship(s), {} RLS/OLS rule(s), and {} report visual(s).",
        affected_views.len(),
        affected_model_columns.len(),
        affected_measures.len(),
        affected_relationships.len(),
        affected_rls_rules.len(),
        affected_visuals.len(),
    );

    ColumnImpactReport {
        target_table: target_table.to_string(),
        target_column: target_column.to_string(),
        affected_views,
        affected_model_columns,
        affected_measures,
        affected_relationships,
        affected_rls_rules,
        affected_visuals,
        total_impacted,
        summary,
    }
}

/// Export a [`ColumnImpactReport`] as pretty JSON.
pub fn column_impact_to_json(report: &ColumnImpactReport) -> Result<String, serde_json::Error> {
    serde_json::to_string_pretty(report)
}

/// Export a [`ColumnImpactReport`] as a Markdown report.
pub fn column_impact_to_markdown(report: &ColumnImpactReport) -> String {
    let mut out = format!(
        "# Column Impact Analysis: `{}.{}`\n\n{}\n\n",
        report.target_table.replace('`', "'"),
        report.target_column.replace('`', "'"),
        report.summary
    );

    if !report.affected_views.is_empty() {
        out.push_str("## SQL Views\n\n| Workspace | View | Reason |\n|---|---|---|\n");
        for v in &report.affected_views {
            out.push_str(&format!(
                "| {} | {} | {} |\n",
                md_cell(&v.workspace),
                md_cell(&v.view_name),
                md_cell(&v.match_reason)
            ));
        }
        out.push('\n');
    }

    if !report.affected_model_columns.is_empty() {
        out.push_str("## Semantic Model Columns\n\n| Table | Column | Location | Reason |\n|---|---|---|---|\n");
        for c in &report.affected_model_columns {
            out.push_str(&format!(
                "| {} | {} | {}:{} | {} |\n",
                md_cell(&c.table),
                md_cell(&c.column),
                md_cell(&c.source_path),
                c.line,
                md_cell(&c.match_reason)
            ));
        }
        out.push('\n');
    }

    if !report.affected_measures.is_empty() {
        out.push_str(
            "## DAX Measures\n\n| Table | Measure | Impact | Location |\n|---|---|---|---|\n",
        );
        for m in &report.affected_measures {
            let kind = if m.is_direct {
                "Direct".into()
            } else {
                format!("Transitive (via {})", m.via_measures.join(", "))
            };
            out.push_str(&format!(
                "| {} | {} | {} | {}:{} |\n",
                md_cell(&m.table),
                md_cell(&m.measure),
                md_cell(&kind),
                md_cell(&m.source_path),
                m.line
            ));
        }
        out.push('\n');
    }

    if !report.affected_relationships.is_empty() {
        out.push_str("## Relationships\n\n| Name | From | To | Location |\n|---|---|---|---|\n");
        for r in &report.affected_relationships {
            out.push_str(&format!(
                "| {} | {}.{} | {}.{} | {}:{} |\n",
                md_cell(&r.name),
                md_cell(&r.from_table),
                md_cell(&r.from_column),
                md_cell(&r.to_table),
                md_cell(&r.to_column),
                md_cell(&r.source_path),
                r.line
            ));
        }
        out.push('\n');
    }

    if !report.affected_rls_rules.is_empty() {
        out.push_str(
            "## RLS / OLS Rules\n\n| Role | Table | Expression | Location |\n|---|---|---|---|\n",
        );
        for r in &report.affected_rls_rules {
            out.push_str(&format!(
                "| {} | {} | {} | {}:{} |\n",
                md_cell(&r.role_name),
                md_cell(&r.table),
                md_cell(&r.filter_expression),
                md_cell(&r.source_path),
                r.line
            ));
        }
        out.push('\n');
    }

    if !report.affected_visuals.is_empty() {
        out.push_str("## Power BI Report Visuals\n\n| Report | Page | Visual | Type | Bindings |\n|---|---|---|---|---|\n");
        for v in &report.affected_visuals {
            out.push_str(&format!(
                "| {} | {} | {} | {} | {} |\n",
                md_cell(&v.report_name),
                md_cell(&v.page_name),
                md_cell(&v.visual_id),
                md_cell(&v.visual_type),
                md_cell(&v.matched_bindings.join("; "))
            ));
        }
        out.push('\n');
    }

    out
}

/// Export a [`ColumnImpactReport`] as RFC 4180 CSV with one row per impacted object.
pub fn column_impact_to_csv(report: &ColumnImpactReport) -> String {
    let mut out = String::from("layer,name,detail,location\n");
    for v in &report.affected_views {
        out.push_str(&format!(
            "{},{},{},{}\n",
            csv_field("SqlView"),
            csv_field(&v.view_name),
            csv_field(&v.match_reason),
            csv_field(&v.workspace),
        ));
    }
    for c in &report.affected_model_columns {
        out.push_str(&format!(
            "{},{},{},{}\n",
            csv_field("ModelColumn"),
            csv_field(&format!("{}.{}", c.table, c.column)),
            csv_field(&c.match_reason),
            csv_field(&format!("{}:{}", c.source_path, c.line)),
        ));
    }
    for m in &report.affected_measures {
        let detail = if m.is_direct {
            "Direct".into()
        } else {
            format!("Transitive via {}", m.via_measures.join(", "))
        };
        out.push_str(&format!(
            "{},{},{},{}\n",
            csv_field("Measure"),
            csv_field(&format!("{}.[{}]", m.table, m.measure)),
            csv_field(&detail),
            csv_field(&format!("{}:{}", m.source_path, m.line)),
        ));
    }
    for r in &report.affected_relationships {
        out.push_str(&format!(
            "{},{},{},{}\n",
            csv_field("Relationship"),
            csv_field(&r.name),
            csv_field(&format!(
                "{}.{} -> {}.{}",
                r.from_table, r.from_column, r.to_table, r.to_column
            )),
            csv_field(&format!("{}:{}", r.source_path, r.line)),
        ));
    }
    for r in &report.affected_rls_rules {
        out.push_str(&format!(
            "{},{},{},{}\n",
            csv_field("RlsRule"),
            csv_field(&format!("{} ({})", r.role_name, r.table)),
            csv_field(&r.filter_expression),
            csv_field(&format!("{}:{}", r.source_path, r.line)),
        ));
    }
    for v in &report.affected_visuals {
        out.push_str(&format!(
            "{},{},{},{}\n",
            csv_field("ReportVisual"),
            csv_field(&format!(
                "{} / {} / {}",
                v.report_name, v.page_name, v.visual_id
            )),
            csv_field(&v.matched_bindings.join("; ")),
            csv_field(&v.visual_type),
        ));
    }
    out
}

/// Build a realistic sample [`ColumnImpactReport`] tracing `dbo.orders.discount_pct`
/// through SQL views, semantic model columns & measures, and Power BI visuals.
pub fn sample_column_impact() -> ColumnImpactReport {
    let model = sample_semantic_model_graph();
    let views = vec![SqlViewDef {
        workspace: "Analytics Prod".into(),
        view_name: "dbo.vw_order_margins".into(),
        sql: "SELECT a.order_id, a.gross_amount, a.discount_pct FROM dbo.orders a WHERE a.discount_pct > 0".into(),
    }];
    let visuals = vec![
        ReportVisualRef {
            report_name: "Executive Sales Dashboard".into(),
            page_name: "Margin Overview".into(),
            visual_id: "card_discount_rate".into(),
            visual_type: "card".into(),
            columns: Vec::new(),
            measures: vec![MeasureBinding {
                table: "Orders".into(),
                measure: "Discount Rate".into(),
            }],
        },
        ReportVisualRef {
            report_name: "Executive Sales Dashboard".into(),
            page_name: "Order Detail".into(),
            visual_id: "tbl_orders".into(),
            visual_type: "tableEx".into(),
            columns: vec![ColumnBinding {
                table: "Orders".into(),
                column: "DiscountPct".into(),
            }],
            measures: vec![MeasureBinding {
                table: "Orders".into(),
                measure: "Net Revenue".into(),
            }],
        },
    ];

    analyze_column_impact("dbo.orders", "discount_pct", &model, &views, &visuals)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definition::{DecodedPart, PartKind};

    fn json_part(path: &str, text: &str) -> DecodedPart {
        DecodedPart {
            path: path.into(),
            kind: PartKind::Json,
            bytes: text.as_bytes().to_vec(),
            sha256: String::new(),
            text: Some(text.into()),
        }
    }

    #[test]
    fn sample_column_impact_chains_all_layers() {
        let report = sample_column_impact();
        assert_eq!(report.affected_views.len(), 1);
        assert_eq!(report.affected_model_columns.len(), 1);
        // Net Revenue (direct), Discount Impact (transitive), Discount Rate (transitive).
        assert_eq!(report.affected_measures.len(), 3);
        assert_eq!(report.affected_visuals.len(), 2);
        assert!(report.summary.contains("dbo.orders.discount_pct"));

        let md = column_impact_to_markdown(&report);
        assert!(md.contains("# Column Impact Analysis"));
        assert!(md.contains("Discount Rate"));

        let csv = column_impact_to_csv(&report);
        assert!(csv.contains("SqlView,dbo.vw_order_margins"));
        assert!(csv.contains("ReportVisual"));

        let json = column_impact_to_json(&report).unwrap();
        assert!(json.contains("\"discount_pct\""));
    }

    #[test]
    fn extracts_visuals_from_legacy_report_json_and_pbir() {
        let legacy = r#"{
  "sections": [
    {
      "displayName": "Overview",
      "visualContainers": [
        {
          "config": "{\"name\":\"vis1\",\"singleVisual\":{\"visualType\":\"clusteredBarChart\",\"prototypeQuery\":{\"From\":[{\"Name\":\"o\",\"Entity\":\"Orders\"}],\"Select\":[{\"Column\":{\"Expression\":{\"SourceRef\":{\"Source\":\"o\"}},\"Property\":\"Region\"}},{\"Measure\":{\"Expression\":{\"SourceRef\":{\"Source\":\"o\"}},\"Property\":\"Net Revenue\"}}]}}}"
        }
      ]
    }
  ]
}"#;
        let pbir_page = r#"{"name":"p1","displayName":"Margins"}"#;
        let pbir_visual = r#"{
  "name": "vis_pbir_1",
  "visual": {
    "visualType": "card",
    "query": {
      "queryState": {
        "Values": {
          "projections": [
            {
              "field": {
                "Measure": {
                  "Expression": { "SourceRef": { "Entity": "Orders" } },
                  "Property": "Discount Rate"
                }
              }
            }
          ]
        }
      }
    }
  }
}"#;
        let def = DecodedDefinition {
            format: Some("PBIR".into()),
            parts: vec![
                json_part("report.json", legacy),
                json_part("definition/pages/p1/page.json", pbir_page),
                json_part(
                    "definition/pages/p1/visuals/vis_pbir_1/visual.json",
                    pbir_visual,
                ),
            ],
            rejected: Vec::new(),
        };
        let visuals = extract_report_visuals("SalesReport", &def);
        assert_eq!(visuals.len(), 2);

        let v1 = visuals.iter().find(|v| v.visual_id == "vis1").unwrap();
        assert_eq!(v1.page_name, "Overview");
        assert!(v1.columns.contains(&ColumnBinding {
            table: "Orders".into(),
            column: "Region".into(),
        }));
        assert!(v1.measures.contains(&MeasureBinding {
            table: "Orders".into(),
            measure: "Net Revenue".into(),
        }));

        let v2 = visuals
            .iter()
            .find(|v| v.visual_id == "vis_pbir_1")
            .unwrap();
        assert_eq!(v2.page_name, "Margins");
        assert!(v2.measures.contains(&MeasureBinding {
            table: "Orders".into(),
            measure: "Discount Rate".into(),
        }));
    }

    #[test]
    fn detects_relationship_and_rls_impact() {
        let model = sample_semantic_model_graph();
        let rel_report = analyze_column_impact("dbo.orders", "customer_id", &model, &[], &[]);
        assert_eq!(rel_report.affected_relationships.len(), 1);
        assert_eq!(
            rel_report.affected_relationships[0].name,
            "Orders_Customers"
        );

        let rls_report = analyze_column_impact("dbo.orders", "region", &model, &[], &[]);
        assert_eq!(rls_report.affected_rls_rules.len(), 1);
        assert_eq!(
            rls_report.affected_rls_rules[0].role_name,
            "Regional Managers"
        );
    }
}
