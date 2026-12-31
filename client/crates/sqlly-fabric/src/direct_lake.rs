//! Direct Lake limits of a capacity size, and which tables of a semantic model
//! are over or near them.
//!
//! What happens over a limit depends on the kind of model. Direct Lake on
//! OneLake never falls back: its refresh fails and it cannot be queried.
//! Direct Lake on SQL may fall back to DirectQuery, unless the model turns
//! that off. Nothing here observes a fallback; [`crate::models::traits`]
//! asks the model itself.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::definition::DecodedDefinition;
use crate::export::{csv_field, md_cell};
use crate::model::{Inventory, ItemType, ResourceKey};
use crate::table_health::{Flag, TableHealth};
use crate::workspace_meta::Capacity;

/// Where [`guardrails_for_sku`] takes its numbers from.
pub const GUARDRAILS_SOURCE_URL: &str = "https://learn.microsoft.com/en-us/fabric/fundamentals/direct-lake-overview#fabric-capacity-requirements";
/// The day the numbers were last compared with that page.
pub const GUARDRAILS_CHECKED_ON: &str = "2026-12-27";

/// What a check on file counts cannot see.
pub const NOT_CHECKED_NOTE: &str = "Not checked: row groups, row counts, and views, row-level security or data masking on the SQL analytics endpoint.";

/// The documented Direct Lake limits of a capacity size.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct SkuGuardrails {
    pub sku: &'static str,
    pub max_parquet_files_per_table: u64,
    pub max_row_groups_per_table: u64,
    pub max_rows_per_table_millions: u64,
    /// `None` is documented as unlimited.
    pub max_model_size_on_disk_gb: Option<u64>,
    /// Not a limit: above it, columns are paged in and out more often.
    pub max_model_memory_gb: u64,
}

/// The limits of a Fabric F SKU, the matching Power BI Premium P SKU, or the
/// FT1 trial. `None` for any other SKU: its limits are not documented, so
/// nothing is assumed.
pub fn guardrails_for_sku(sku: &str) -> Option<SkuGuardrails> {
    let row = |sku, files, row_groups, rows, disk, memory| {
        Some(SkuGuardrails {
            sku,
            max_parquet_files_per_table: files,
            max_row_groups_per_table: row_groups,
            max_rows_per_table_millions: rows,
            max_model_size_on_disk_gb: disk,
            max_model_memory_gb: memory,
        })
    };
    match sku.trim().to_ascii_uppercase().as_str() {
        "F2" => row("F2", 1_000, 1_000, 300, Some(10), 3),
        "F4" => row("F4", 1_000, 1_000, 300, Some(10), 3),
        "F8" => row("F8", 1_000, 1_000, 300, Some(10), 3),
        "F16" => row("F16", 1_000, 1_000, 300, Some(20), 5),
        "F32" => row("F32", 1_000, 1_000, 300, Some(40), 10),
        "F64" | "FT1" | "P1" => row("F64", 5_000, 5_000, 1_500, None, 25),
        "F128" | "P2" => row("F128", 5_000, 5_000, 3_000, None, 50),
        "F256" | "P3" => row("F256", 5_000, 5_000, 6_000, None, 100),
        "F512" | "P4" => row("F512", 10_000, 10_000, 12_000, None, 200),
        "F1024" | "P5" => row("F1024", 10_000, 10_000, 24_000, None, 400),
        "F2048" => row("F2048", 10_000, 10_000, 24_000, None, 400),
        "F4096" => row("F4096", 10_000, 10_000, 24_000, None, 400),
        "F8192" => row("F8192", 10_000, 10_000, 24_000, None, 400),
        _ => None,
    }
}

/// How a Direct Lake model reaches its tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum DirectLakeMode {
    /// Reads Delta tables from OneLake and never falls back.
    OneLake,
    /// Goes through a SQL analytics endpoint and can fall back.
    Sql,
    /// The definition names neither source, or both.
    Unknown,
}

/// The model's `directLakeBehavior` property.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum DirectLakeBehavior {
    /// The default: Direct Lake with fallback to DirectQuery.
    Automatic,
    DirectLakeOnly,
    DirectQueryOnly,
}

/// Which source the model's expressions read: OneLake paths go through
/// `AzureStorage.DataLake`, SQL analytics endpoints through `Sql.Database`.
pub fn direct_lake_mode(def: &DecodedDefinition) -> DirectLakeMode {
    let has = |needle: &str| {
        def.parts
            .iter()
            .filter_map(|p| p.text.as_deref())
            .any(|text| text.contains(needle))
    };
    match (has("AzureStorage.DataLake("), has("Sql.Database(")) {
        (true, false) => DirectLakeMode::OneLake,
        (false, true) => DirectLakeMode::Sql,
        _ => DirectLakeMode::Unknown,
    }
}

/// The `directLakeBehavior` a TMDL or `model.bim` definition sets.
pub fn direct_lake_behavior(def: &DecodedDefinition) -> DirectLakeBehavior {
    for text in def.parts.iter().filter_map(|p| p.text.as_deref()) {
        for line in text.lines() {
            let line = line.trim().trim_start_matches('"').to_ascii_lowercase();
            let Some(rest) = line.strip_prefix("directlakebehavior") else {
                continue;
            };
            let value = rest.trim_matches(|c: char| !c.is_ascii_alphanumeric());
            return match value {
                "directlakeonly" => DirectLakeBehavior::DirectLakeOnly,
                "directqueryonly" => DirectLakeBehavior::DirectQueryOnly,
                _ => DirectLakeBehavior::Automatic,
            };
        }
    }
    DirectLakeBehavior::Automatic
}

/// What the documentation says happens once one table is over a limit.
pub fn over_limit_effect(mode: DirectLakeMode, behavior: DirectLakeBehavior) -> &'static str {
    match (mode, behavior) {
        (DirectLakeMode::OneLake, _) => {
            "Refresh fails and the model cannot be queried until the table is back under the limit."
        }
        (DirectLakeMode::Sql, DirectLakeBehavior::Automatic) => {
            "Queries on the whole model may fall back to DirectQuery."
        }
        (DirectLakeMode::Sql, DirectLakeBehavior::DirectLakeOnly) => {
            "Queries fail, because this model does not allow DirectQuery."
        }
        (DirectLakeMode::Sql, DirectLakeBehavior::DirectQueryOnly) => {
            "This model always uses DirectQuery, whatever its tables hold."
        }
        (DirectLakeMode::Unknown, _) => {
            "Queries may fall back to DirectQuery, or refresh may fail, depending on how the model reads its tables."
        }
    }
}

/// A Direct Lake table reference extracted from a Semantic Model's TMDL or
/// `model.bim` definition.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectLakeTableRef {
    pub table_name: String,
    pub entity_name: String,
    pub schema_name: Option<String>,
    pub part_path: String,
}

/// Extract Direct Lake table definitions from a decoded Semantic Model.
pub fn extract_direct_lake_tables(def: &DecodedDefinition) -> Vec<DirectLakeTableRef> {
    let mut out = Vec::new();
    for part in &def.parts {
        let Some(text) = part.text.as_deref() else {
            continue;
        };
        let lower = part.path.to_ascii_lowercase();
        if lower.ends_with(".tmdl") {
            if let Some(t) = parse_tmdl_direct_lake(&part.path, text) {
                out.push(t);
            }
        } else if lower.ends_with("model.bim") || lower.ends_with(".bim") {
            out.extend(parse_bim_direct_lake(&part.path, text));
        }
    }
    out
}

fn parse_tmdl_direct_lake(part_path: &str, text: &str) -> Option<DirectLakeTableRef> {
    let mut is_direct_lake = false;
    let mut table_name: Option<String> = None;
    let mut entity_name: Option<String> = None;
    let mut schema_name: Option<String> = None;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if table_name.is_none() && line.starts_with("table ") {
            let name = line
                .trim_start_matches("table ")
                .trim()
                .trim_matches('\'')
                .to_string();
            if !name.is_empty() {
                table_name = Some(name);
            }
        }
        if line.eq_ignore_ascii_case("mode: directLake") {
            is_direct_lake = true;
        }
        if let Some(rest) = line.strip_prefix("entityName:") {
            let val = rest.trim().trim_matches('\'').trim_matches('"').to_string();
            if !val.is_empty() {
                entity_name = Some(val);
            }
        }
        if let Some(rest) = line.strip_prefix("schemaName:") {
            let val = rest.trim().trim_matches('\'').trim_matches('"').to_string();
            if !val.is_empty() {
                schema_name = Some(val);
            }
        }
    }

    if !is_direct_lake {
        return None;
    }
    let table = table_name.unwrap_or_else(|| {
        part_path
            .rsplit('/')
            .next()
            .unwrap_or(part_path)
            .trim_end_matches(".tmdl")
            .to_string()
    });
    let entity = entity_name.unwrap_or_else(|| table.clone());
    Some(DirectLakeTableRef {
        table_name: table,
        entity_name: entity,
        schema_name,
        part_path: part_path.to_string(),
    })
}

fn parse_bim_direct_lake(part_path: &str, text: &str) -> Vec<DirectLakeTableRef> {
    let mut out = Vec::new();
    let Ok(v) = serde_json::from_str::<Value>(text) else {
        return out;
    };
    let tables = v
        .pointer("/model/tables")
        .or_else(|| v.get("tables"))
        .and_then(Value::as_array);
    let Some(tables) = tables else { return out };

    for table in tables {
        let Some(tname) = table.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(parts) = table.get("partitions").and_then(Value::as_array) else {
            continue;
        };
        for p in parts {
            let mode = p.get("mode").and_then(Value::as_str).unwrap_or("");
            if !mode.eq_ignore_ascii_case("directLake") {
                continue;
            }
            let src = p.get("source");
            let entity = src
                .and_then(|s| s.get("entityName"))
                .and_then(Value::as_str)
                .unwrap_or(tname)
                .to_string();
            let schema = src
                .and_then(|s| s.get("schemaName"))
                .and_then(Value::as_str)
                .map(ToString::to_string);
            out.push(DirectLakeTableRef {
                table_name: tname.to_string(),
                entity_name: entity,
                schema_name: schema,
                part_path: part_path.to_string(),
            });
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub enum FallbackRisk {
    Low,
    /// The capacity size or the table's files are not known.
    NotChecked,
    Elevated,
    High,
    OverLimit,
}

impl FallbackRisk {
    pub fn label(self) -> &'static str {
        match self {
            Self::Low => "Low",
            Self::NotChecked => "Not checked",
            Self::Elevated => "Elevated",
            Self::High => "High",
            Self::OverLimit => "Over limit",
        }
    }
}

/// One thing the check found on a table.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum DirectLakeFinding {
    /// The capacity's size is unknown or has no documented limits.
    UnknownCapacity,
    /// The table's Delta log was not read.
    HealthNotLoaded,
    /// Tables with this name were read from more than one place.
    SeveralTables,
    OverFileLimit,
    /// At or over half of the file limit.
    NearFileLimit,
    DeletionVectors,
    VOrderOff,
    SmallFiles,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DirectLakeTableAudit {
    pub model_key: ResourceKey,
    pub model_name: String,
    pub workspace_name: String,
    pub table_name: String,
    pub entity_name: String,
    /// The capacity's SKU as Fabric names it; `None` when it is not known.
    pub sku: Option<String>,
    pub mode: DirectLakeMode,
    pub file_count: Option<u64>,
    pub file_limit: Option<u64>,
    pub file_pct: Option<u64>,
    pub total_bytes: Option<u64>,
    pub deletion_vectors: bool,
    pub v_order_missing: bool,
    pub small_file_pct: Option<u64>,
    pub risk: FallbackRisk,
    pub findings: Vec<DirectLakeFinding>,
    /// The findings in words, for exports.
    pub triggers: Vec<String>,
    pub remediation_spark_sql: Option<String>,
}

/// What holds for a whole model.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DirectLakeModelCheck {
    pub model_key: ResourceKey,
    pub model_name: String,
    pub sku: Option<String>,
    pub mode: DirectLakeMode,
    pub behavior: DirectLakeBehavior,
    pub limits: Option<SkuGuardrails>,
    /// Bytes of every file behind the model's tables, when all of them were
    /// read. An upper estimate: columns the model leaves out are counted.
    pub disk_bytes_estimate: Option<u64>,
    pub over_limit_effect: &'static str,
}

impl DirectLakeModelCheck {
    /// Whether the size estimate is over the model size limit.
    pub fn size_over_limit(&self) -> bool {
        let limit = self.limits.and_then(|l| l.max_model_size_on_disk_gb);
        matches!((self.disk_bytes_estimate, limit), (Some(b), Some(gb)) if b > gb << 30)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DirectLakeReport {
    pub limits_source_url: &'static str,
    pub limits_checked_on: &'static str,
    pub not_checked_note: &'static str,
    pub models_inspected: usize,
    pub direct_lake_models: usize,
    pub tables_audited: usize,
    pub over_limit: usize,
    pub high_risk: usize,
    pub elevated_risk: usize,
    pub not_checked: usize,
    pub low_risk: usize,
    pub models: Vec<DirectLakeModelCheck>,
    pub audits: Vec<DirectLakeTableAudit>,
}

/// Whether the model's definition points at `item`, so that a table of
/// another lakehouse with the same name is not taken for the model's own. A
/// lakehouse is also meant by its SQL analytics endpoint, or by its name.
pub fn model_reads(def: &DecodedDefinition, inv: &Inventory, item: &ResourceKey) -> bool {
    let texts: Vec<String> = def
        .parts
        .iter()
        .filter_map(|p| p.text.as_deref())
        .filter(|t| t.contains("AzureStorage.DataLake(") || t.contains("Sql.Database("))
        // A model.bim is JSON, which escapes the quotes around a name.
        .map(|t| t.replace("\\\"", "\"").to_ascii_lowercase())
        .collect();
    let named = |what: &str| {
        let what = what.to_ascii_lowercase();
        !what.is_empty() && texts.iter().any(|t| t.contains(&what))
    };
    if named(&item.item_id) {
        return true;
    }
    let Some(name) = inv
        .items
        .iter()
        .find(|i| i.key == *item)
        .map(|i| i.display_name.as_str())
    else {
        return false;
    };
    named(&format!("\"{name}\""))
        || inv.items.iter().any(|i| {
            i.item_type == ItemType::SqlEndpoint
                && i.key.workspace_id == item.workspace_id
                && i.display_name == name
                && named(&i.key.item_id)
        })
}

/// The read table a model table points at, if exactly one fits.
enum HealthMatch<'a> {
    One(&'a TableHealth),
    Several,
    None,
}

fn find_health<'a>(tables: &'a [TableHealth], wanted: &DirectLakeTableRef) -> HealthMatch<'a> {
    let mut fits = tables.iter().filter(|th| {
        let same_schema = match (&th.table.schema, &wanted.schema_name) {
            (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
            _ => true,
        };
        same_schema && th.table.name.eq_ignore_ascii_case(&wanted.entity_name)
    });
    match (fits.next(), fits.next()) {
        (Some(th), None) => HealthMatch::One(th),
        (Some(_), Some(_)) => HealthMatch::Several,
        _ => HealthMatch::None,
    }
}

fn audit_table(
    item: &crate::model::Item,
    workspace_name: &str,
    sku: Option<&str>,
    mode: DirectLakeMode,
    table: DirectLakeTableRef,
    table_health: &[TableHealth],
) -> DirectLakeTableAudit {
    let limits = sku.and_then(guardrails_for_sku);
    let mut findings = Vec::new();
    let mut triggers = Vec::new();
    let mut risk = FallbackRisk::Low;
    if limits.is_none() {
        risk = FallbackRisk::NotChecked;
        findings.push(DirectLakeFinding::UnknownCapacity);
        triggers.push(match sku {
            Some(sku) => format!("No documented Direct Lake limits for capacity size {sku}."),
            None => "The capacity size is not known, so no limit was compared.".into(),
        });
    }
    let health = match find_health(table_health, &table) {
        HealthMatch::One(th) => Some(th),
        HealthMatch::Several => {
            risk = risk.max(FallbackRisk::NotChecked);
            findings.push(DirectLakeFinding::SeveralTables);
            triggers.push(
                "Tables with this name were read from more than one lakehouse, so none was compared."
                    .into(),
            );
            None
        }
        HealthMatch::None => {
            risk = risk.max(FallbackRisk::NotChecked);
            findings.push(DirectLakeFinding::HealthNotLoaded);
            triggers.push("Read Table health on the lakehouse to include file counts.".into());
            None
        }
    };
    let files = health.and_then(TableHealth::files);
    if health.is_some() && files.is_none() {
        risk = risk.max(FallbackRisk::NotChecked);
        findings.push(DirectLakeFinding::HealthNotLoaded);
        triggers.push("The table's file list could not be read.".into());
    }
    let file_count = files.map(|f| f.count);
    let file_limit = limits.map(|l| l.max_parquet_files_per_table);
    let mut file_pct = None;
    let mut needs_optimize = false;
    if let (Some(count), Some(limit)) = (file_count, file_limit) {
        let pct = count.saturating_mul(100) / limit.max(1);
        file_pct = Some(pct);
        if count > limit {
            risk = risk.max(FallbackRisk::OverLimit);
            findings.push(DirectLakeFinding::OverFileLimit);
            triggers.push(format!("{count} Parquet files, over the limit of {limit}."));
            needs_optimize = true;
        } else if pct >= 50 {
            risk = risk.max(if pct >= 80 {
                FallbackRisk::High
            } else {
                FallbackRisk::Elevated
            });
            findings.push(DirectLakeFinding::NearFileLimit);
            triggers.push(format!(
                "{count} Parquet files, {pct}% of the limit of {limit}."
            ));
            needs_optimize |= pct >= 80;
        }
    }
    let deletion_vectors = health.is_some_and(|th| matches!(th.deletion_vectors, Flag::On));
    let v_order_missing = health.is_some_and(|th| matches!(th.v_order, Flag::Off));
    let small_file_pct = health
        .and_then(TableHealth::small_file_share)
        .map(|share| (share * 100.0).round() as u64);
    if deletion_vectors {
        risk = risk.max(FallbackRisk::Elevated);
        findings.push(DirectLakeFinding::DeletionVectors);
        triggers.push("Deletion vectors are on, which can slow the first reads.".into());
        needs_optimize = true;
    }
    if v_order_missing {
        risk = risk.max(FallbackRisk::Elevated);
        findings.push(DirectLakeFinding::VOrderOff);
        triggers.push("V-Order is off, which makes first reads slower.".into());
        needs_optimize = true;
    }
    if small_file_pct.is_some_and(|p| p >= 50) && file_count.unwrap_or(0) >= 50 {
        risk = risk.max(FallbackRisk::Elevated);
        findings.push(DirectLakeFinding::SmallFiles);
        triggers.push(format!(
            "{}% of the files are small, which adds row groups.",
            small_file_pct.unwrap_or(0)
        ));
        needs_optimize = true;
    }
    let remediation_spark_sql = needs_optimize.then(|| {
        let quoted = |s: &str| format!("`{}`", s.replace('`', "``"));
        // The schema of the folder that was read. The model's own word for it
        // is `dbo` even in a lakehouse without schemas, where Spark has none.
        let name = match health.and_then(|th| th.table.schema.as_deref()) {
            Some(schema) => format!("{}.{}", quoted(schema), quoted(&table.entity_name)),
            None => quoted(&table.entity_name),
        };
        format!("OPTIMIZE {name} VORDER;\nVACUUM {name} RETAIN 168 HOURS;")
    });
    DirectLakeTableAudit {
        model_key: item.key.clone(),
        model_name: item.display_name.clone(),
        workspace_name: workspace_name.to_string(),
        table_name: table.table_name,
        entity_name: table.entity_name,
        sku: sku.map(str::to_string),
        mode,
        file_count,
        file_limit,
        file_pct,
        total_bytes: files.map(|f| f.total_bytes),
        deletion_vectors,
        v_order_missing,
        small_file_pct,
        risk,
        findings,
        triggers,
        remediation_spark_sql,
    }
}

/// Compares the tables behind Direct Lake models with the limits of their
/// capacity. Tables are matched by name, so pass only `table_health` of
/// items the model reads: see [`model_reads`]. A capacity that is not in `capacities`, or a table that is not
/// in `table_health`, is reported as not checked.
pub fn audit_direct_lake(
    inv: &Inventory,
    definitions: &[(ResourceKey, DecodedDefinition)],
    capacities: &[Capacity],
    table_health: &[TableHealth],
) -> DirectLakeReport {
    let item_map: HashMap<&ResourceKey, &crate::model::Item> =
        inv.items.iter().map(|i| (&i.key, i)).collect();
    let mut models_inspected = 0usize;
    let mut models = Vec::new();
    let mut audits: Vec<DirectLakeTableAudit> = Vec::new();

    for (key, def) in definitions {
        let Some(item) = item_map.get(key).copied() else {
            continue;
        };
        if item.item_type != ItemType::SemanticModel {
            continue;
        }
        models_inspected += 1;
        let tables = extract_direct_lake_tables(def);
        if tables.is_empty() {
            continue;
        }
        let ws = inv.workspace(&key.workspace_id);
        let ws_name = ws.map_or(key.workspace_id.as_str(), |w| w.display_name.as_str());
        let sku = ws
            .and_then(|w| w.capacity_id.as_deref())
            .and_then(|id| capacities.iter().find(|c| c.id.eq_ignore_ascii_case(id)))
            .map(|c| c.sku.as_str());
        let mode = direct_lake_mode(def);
        let behavior = direct_lake_behavior(def);
        let first = audits.len();
        audits.extend(
            tables
                .into_iter()
                .map(|table| audit_table(item, ws_name, sku, mode, table, table_health)),
        );
        models.push(DirectLakeModelCheck {
            model_key: key.clone(),
            model_name: item.display_name.clone(),
            sku: sku.map(str::to_string),
            mode,
            behavior,
            limits: sku.and_then(guardrails_for_sku),
            disk_bytes_estimate: audits[first..].iter().map(|a| a.total_bytes).sum(),
            over_limit_effect: over_limit_effect(mode, behavior),
        });
    }

    audits.sort_by(|a, b| {
        b.risk
            .cmp(&a.risk)
            .then_with(|| a.model_name.cmp(&b.model_name))
            .then_with(|| a.table_name.cmp(&b.table_name))
    });
    let count = |risk| audits.iter().filter(|a| a.risk == risk).count();
    DirectLakeReport {
        limits_source_url: GUARDRAILS_SOURCE_URL,
        limits_checked_on: GUARDRAILS_CHECKED_ON,
        not_checked_note: NOT_CHECKED_NOTE,
        models_inspected,
        direct_lake_models: models.len(),
        tables_audited: audits.len(),
        over_limit: count(FallbackRisk::OverLimit),
        high_risk: count(FallbackRisk::High),
        elevated_risk: count(FallbackRisk::Elevated),
        not_checked: count(FallbackRisk::NotChecked),
        low_risk: count(FallbackRisk::Low),
        models,
        audits,
    }
}

pub fn direct_lake_to_csv(report: &DirectLakeReport) -> String {
    let mut out = String::from(
        "risk,workspace,model,table,entity,sku,files,file_limit,file_pct,deletion_vectors,v_order_missing,small_file_pct,triggers\n",
    );
    let number = |v: Option<u64>| v.map(|v| v.to_string()).unwrap_or_default();
    let percent = |v: Option<u64>| v.map(|v| format!("{v}%")).unwrap_or_default();
    for a in &report.audits {
        let cells = [
            csv_field(a.risk.label()),
            csv_field(&a.workspace_name),
            csv_field(&a.model_name),
            csv_field(&a.table_name),
            csv_field(&a.entity_name),
            csv_field(a.sku.as_deref().unwrap_or("")),
            number(a.file_count),
            number(a.file_limit),
            percent(a.file_pct),
            a.deletion_vectors.to_string(),
            a.v_order_missing.to_string(),
            percent(a.small_file_pct),
            csv_field(&a.triggers.join("; ")),
        ];
        out.push_str(&cells.join(","));
        out.push('\n');
    }
    out
}

pub fn direct_lake_to_markdown(report: &DirectLakeReport) -> String {
    let mut out = format!(
        "# Direct Lake limits\n\nInspected **{}** semantic model(s) (**{}** Direct Lake, **{}** table(s)): **{}** over a limit, **{}** high, **{}** elevated, **{}** not checked, **{}** low.\n\n",
        report.models_inspected,
        report.direct_lake_models,
        report.tables_audited,
        report.over_limit,
        report.high_risk,
        report.elevated_risk,
        report.not_checked,
        report.low_risk
    );
    if report.audits.is_empty() {
        out.push_str("No Direct Lake tables found in the loaded semantic model definitions.\n");
        return out;
    }
    for m in &report.models {
        out.push_str(&format!(
            "- {}: capacity size {}. Over a limit: {}\n",
            md_cell(&m.model_name),
            md_cell(m.sku.as_deref().unwrap_or("not known")),
            m.over_limit_effect
        ));
    }
    out.push_str(
        "\n| Risk | Model | Table | SKU | Files / Limit | Triggers |\n|---|---|---|---|---|---|\n",
    );
    let shown = |v: Option<u64>| v.map_or_else(|| "?".to_string(), |v| v.to_string());
    for a in &report.audits {
        out.push_str(&format!(
            "| **{}** | {} | {} | {} | {} / {} | {} |\n",
            a.risk.label(),
            md_cell(&a.model_name),
            md_cell(&a.table_name),
            md_cell(a.sku.as_deref().unwrap_or("not known")),
            shown(a.file_count),
            shown(a.file_limit),
            md_cell(&a.triggers.join("; "))
        ));
    }
    out.push_str(&format!(
        "\n{} Limits from {} (checked {}).\n",
        report.not_checked_note, report.limits_source_url, report.limits_checked_on
    ));
    out
}

pub fn direct_lake_to_json(report: &DirectLakeReport) -> Result<String, serde_json::Error> {
    serde_json::to_string_pretty(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definition::{DecodedDefinition, DecodedPart, PartKind};
    use crate::model::{FactSource, Item, Workspace};
    use crate::sample_delta::LogBuilder;
    use chrono::Utc;

    fn text_part(path: &str, text: &str) -> DecodedPart {
        DecodedPart {
            path: path.into(),
            kind: PartKind::Text,
            bytes: text.as_bytes().to_vec(),
            sha256: String::new(),
            text: Some(text.into()),
        }
    }

    #[test]
    fn parses_tmdl_and_model_bim_direct_lake_tables() {
        let def = DecodedDefinition {
            format: Some("TMDL".into()),
            parts: vec![
                text_part(
                    "definition/tables/Sales.tmdl",
                    "table Sales\n\tpartition Sales = entity\n\t\tmode: directLake\n\t\tsource\n\t\t\tentityName: fact_sales\n\t\t\tschemaName: dbo\n",
                ),
                text_part(
                    "model.bim",
                    r#"{"model":{"tables":[{"name":"Orders","partitions":[{"mode":"directLake","source":{"entityName":"orders","schemaName":"dbo"}}]}]}}"#,
                ),
            ],
            rejected: Vec::new(),
        };
        let tables = extract_direct_lake_tables(&def);
        assert_eq!(tables.len(), 2);
        assert_eq!(tables[0].entity_name, "fact_sales");
        assert_eq!(tables[1].entity_name, "orders");
    }

    fn sales_definition(source: &str, model: &str) -> DecodedDefinition {
        DecodedDefinition {
            format: Some("TMDL".into()),
            parts: vec![
                text_part(
                    "definition/tables/Sales.tmdl",
                    "table Sales\n\tpartition Sales = entity\n\t\tmode: directLake\n\t\tsource\n\t\t\tentityName: fact_sales\n",
                ),
                text_part("definition/expressions.tmdl", source),
                text_part("definition/model.tmdl", model),
            ],
            rejected: Vec::new(),
        }
    }

    async fn health(files: usize) -> TableHealth {
        let now = Utc::now();
        let mut b = LogBuilder::new("Tables/fact_sales", now);
        let names: Vec<String> = (0..files).map(|i| format!("part-{i:05}.parquet")).collect();
        let refs: Vec<(&str, u64)> = names.iter().map(|n| (n.as_str(), 1 << 20)).collect();
        b.create(&[("id", "long")], &[], &[], (2, 5, &[], &[]));
        b.write("WRITE", &refs, &[]);
        let store = b.store();
        let path = crate::delta_log::TablePath {
            schema: None,
            name: "fact_sales".into(),
        };
        let log = crate::delta_log::read_table_log(
            &store,
            &path,
            &crate::delta_log::LogLimits::default(),
        )
        .await;
        crate::table_health::assess(path, log)
    }

    fn audit(
        sku: Option<&str>,
        def: DecodedDefinition,
        health: &[TableHealth],
    ) -> DirectLakeReport {
        let key = ResourceKey {
            workspace_id: "ws-1".into(),
            item_id: "sm-1".into(),
        };
        let inv = Inventory {
            workspaces: vec![Workspace {
                id: "ws-1".into(),
                display_name: "Sales Prod".into(),
                description: None,
                capacity_id: Some("cap-1".into()),
                environment: None,
            }],
            items: vec![Item {
                key: key.clone(),
                display_name: "Sales Direct Lake".into(),
                item_type: ItemType::SemanticModel,
                description: None,
                folder_id: None,
            }],
            failed_workspaces: Vec::new(),
            source: FactSource::SampleData,
            observed_at: Utc::now(),
            complete: true,
        };
        let capacities: Vec<Capacity> = sku
            .map(|sku| Capacity {
                id: "CAP-1".into(),
                display_name: "Sales".into(),
                sku: sku.into(),
                region: "eastus".into(),
                state: "Active".into(),
            })
            .into_iter()
            .collect();
        audit_direct_lake(&inv, &[(key, def)], &capacities, health)
    }

    const SQL_SOURCE: &str = "expression DatabaseQuery = Sql.Database(\"h\", \"id\")";
    const ONELAKE_SOURCE: &str =
        "expression DL = AzureStorage.DataLake(\"https://onelake.dfs.fabric.microsoft.com/w/l\")";

    #[test]
    fn limits_follow_the_documented_table_and_an_unknown_size_has_none() {
        let f64 = guardrails_for_sku("f64").unwrap();
        assert_eq!(f64.max_parquet_files_per_table, 5_000);
        assert_eq!(f64.max_model_size_on_disk_gb, None);
        let f2 = guardrails_for_sku("F2").unwrap();
        assert_eq!(
            (f2.max_parquet_files_per_table, f2.max_model_size_on_disk_gb),
            (1_000, Some(10))
        );
        assert_eq!(guardrails_for_sku("P1"), guardrails_for_sku("FT1"));
        assert_eq!(guardrails_for_sku("PP3"), None);
        assert_eq!(guardrails_for_sku(""), None);
    }

    #[tokio::test]
    async fn the_same_table_is_over_the_limit_on_f32_and_within_it_on_f64() {
        let health = [health(1_050).await];
        let report = audit(Some("F32"), sales_definition(SQL_SOURCE, ""), &health);
        assert_eq!((report.direct_lake_models, report.over_limit), (1, 1));
        let table = &report.audits[0];
        assert!(table.findings.contains(&DirectLakeFinding::OverFileLimit));
        assert!(
            table
                .remediation_spark_sql
                .as_ref()
                .unwrap()
                .contains("OPTIMIZE")
        );
        let markdown = direct_lake_to_markdown(&report);
        assert!(markdown.contains("may fall back"));
        assert!(markdown.contains(GUARDRAILS_SOURCE_URL));
        assert!(direct_lake_to_csv(&report).contains("fact_sales"));

        let report = audit(Some("F64"), sales_definition(SQL_SOURCE, ""), &health);
        assert_eq!(report.over_limit, 0);
    }

    #[tokio::test]
    async fn the_repair_script_names_the_schema_that_was_read() {
        let mut in_schema = health(1_050).await;
        in_schema.table.schema = Some("sales".into());
        let script = |health: TableHealth| {
            audit(Some("F2"), sales_definition(SQL_SOURCE, ""), &[health]).audits[0]
                .remediation_spark_sql
                .clone()
                .unwrap()
        };
        assert!(script(in_schema).starts_with("OPTIMIZE `sales`.`fact_sales` VORDER"));
        assert!(script(health(1_050).await).starts_with("OPTIMIZE `fact_sales` VORDER"));
    }

    #[test]
    fn a_lakehouse_the_model_does_not_name_is_not_its_source() {
        let item = |id: &str, kind: ItemType, name: &str| Item {
            key: ResourceKey {
                workspace_id: "ws".into(),
                item_id: id.into(),
            },
            display_name: name.into(),
            item_type: kind,
            description: None,
            folder_id: None,
        };
        let inv = Inventory {
            workspaces: Vec::new(),
            items: vec![
                item("lake-1", ItemType::Lakehouse, "Gold"),
                item("sql-1", ItemType::SqlEndpoint, "Gold"),
                item("lake-2", ItemType::Lakehouse, "Silver"),
            ],
            failed_workspaces: Vec::new(),
            source: FactSource::SampleData,
            observed_at: Utc::now(),
            complete: true,
        };
        let reads = |source: &str, at: usize| {
            model_reads(&sales_definition(source, ""), &inv, &inv.items[at].key)
        };
        let by_endpoint = "expression D = Sql.Database(\"h\", \"SQL-1\")";
        assert!(reads(by_endpoint, 0) && !reads(by_endpoint, 2));
        let by_path = "expression D = AzureStorage.DataLake(\"https://o/ws/lake-2\")";
        assert!(!reads(by_path, 0) && reads(by_path, 2));
        assert!(reads("expression D = Sql.Database(\"h\", \"Gold\")", 0));
        assert!(reads(
            r#"{"expression":"Sql.Database(\"h\", \"Gold\")"}"#,
            0
        ));
        assert!(!reads("expression D = 1", 0));
    }

    #[tokio::test]
    async fn an_unknown_capacity_is_not_checked_rather_than_assumed() {
        let health = [health(1_050).await];
        for sku in [None, Some("PP3")] {
            let report = audit(sku, sales_definition(SQL_SOURCE, ""), &health);
            assert_eq!((report.over_limit, report.low_risk), (0, 0), "{sku:?}");
            assert_eq!(report.audits[0].file_limit, None);
            assert!(
                report.audits[0]
                    .findings
                    .contains(&DirectLakeFinding::UnknownCapacity)
            );
        }
    }

    #[tokio::test]
    async fn missing_or_ambiguous_table_health_is_not_checked() {
        let report = audit(Some("F64"), sales_definition(SQL_SOURCE, ""), &[]);
        assert_eq!(report.not_checked, 1);
        assert_eq!(report.models[0].disk_bytes_estimate, None);
        let twice = [health(10).await, health(6_000).await];
        let report = audit(Some("F64"), sales_definition(SQL_SOURCE, ""), &twice);
        assert_eq!((report.not_checked, report.over_limit), (1, 0));
        assert_eq!(
            report.audits[0].findings,
            [DirectLakeFinding::SeveralTables]
        );
    }

    #[test]
    fn only_a_sql_model_that_allows_it_may_fall_back() {
        let mode = |source: &str| direct_lake_mode(&sales_definition(source, ""));
        assert_eq!(mode(SQL_SOURCE), DirectLakeMode::Sql);
        assert_eq!(mode(ONELAKE_SOURCE), DirectLakeMode::OneLake);
        assert_eq!(mode("expression X = 1"), DirectLakeMode::Unknown);
        let effect = |source: &str, model: &str| {
            let def = sales_definition(source, model);
            over_limit_effect(direct_lake_mode(&def), direct_lake_behavior(&def))
        };
        assert!(effect(SQL_SOURCE, "model Model").contains("may fall back"));
        assert!(!effect(ONELAKE_SOURCE, "model Model").contains("fall back"));
        for only in [
            "model Model\n\tdirectLakeBehavior: directLakeOnly\n",
            "\t\"directLakeBehavior\": \"directLakeOnly\",\n",
        ] {
            assert!(
                effect(SQL_SOURCE, only).starts_with("Queries fail"),
                "{only}"
            );
        }
    }
}
