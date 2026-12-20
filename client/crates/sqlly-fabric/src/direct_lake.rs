//! Direct Lake Guardrail & Fallback Risk Advisor for Microsoft Fabric.
//!
//! Direct Lake semantic models silently fall back to DirectQuery when backing
//! Delta tables exceed F-SKU guardrails (Parquet file count, row groups, model
//! memory), carry heavy deletion vectors, lack V-Order, or drift out of sync
//! with the SQL analytics endpoint. This module parses Direct Lake tables from
//! decoded Semantic Model definitions (`.tmdl` and `model.bim`), joins them
//! against Delta log `TableHealth` and the workspace's capacity F-SKU, and
//! emits per-table risk scores plus ready-to-run Spark maintenance SQL.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::definition::DecodedDefinition;
use crate::export::{csv_field, md_cell};
use crate::model::{Inventory, ItemType, ResourceKey};
use crate::table_health::{Flag, TableHealth};
use crate::workspace_meta::Capacity;

/// Official Microsoft Fabric Direct Lake guardrails for a capacity SKU.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkuGuardrails {
    pub sku: &'static str,
    pub max_parquet_files_per_table: u64,
    pub max_row_groups_per_table: u64,
    pub max_rows_per_table_millions: u64,
    pub max_model_memory_gb: u64,
}

/// Look up Direct Lake guardrails for a Fabric F-SKU (or Power BI Premium P-SKU
/// / trial FT1). Returns F64 defaults when the SKU string is unrecognized.
pub fn guardrails_for_sku(sku: &str) -> SkuGuardrails {
    match sku.trim().to_ascii_uppercase().as_str() {
        "F2" => SkuGuardrails {
            sku: "F2",
            max_parquet_files_per_table: 1_000,
            max_row_groups_per_table: 1_000,
            max_rows_per_table_millions: 300,
            max_model_memory_gb: 3,
        },
        "F4" => SkuGuardrails {
            sku: "F4",
            max_parquet_files_per_table: 1_000,
            max_row_groups_per_table: 1_000,
            max_rows_per_table_millions: 300,
            max_model_memory_gb: 3,
        },
        "F8" => SkuGuardrails {
            sku: "F8",
            max_parquet_files_per_table: 1_000,
            max_row_groups_per_table: 1_000,
            max_rows_per_table_millions: 300,
            max_model_memory_gb: 3,
        },
        "F16" => SkuGuardrails {
            sku: "F16",
            max_parquet_files_per_table: 1_000,
            max_row_groups_per_table: 1_000,
            max_rows_per_table_millions: 300,
            max_model_memory_gb: 5,
        },
        "F32" => SkuGuardrails {
            sku: "F32",
            max_parquet_files_per_table: 1_000,
            max_row_groups_per_table: 1_000,
            max_rows_per_table_millions: 300,
            max_model_memory_gb: 10,
        },
        "F64" | "P1" | "FT1" => SkuGuardrails {
            sku: "F64",
            max_parquet_files_per_table: 1_000,
            max_row_groups_per_table: 1_000,
            max_rows_per_table_millions: 1_500,
            max_model_memory_gb: 25,
        },
        "F128" | "P2" => SkuGuardrails {
            sku: "F128",
            max_parquet_files_per_table: 1_000,
            max_row_groups_per_table: 2_000,
            max_rows_per_table_millions: 3_000,
            max_model_memory_gb: 50,
        },
        "F256" | "P3" => SkuGuardrails {
            sku: "F256",
            max_parquet_files_per_table: 10_000,
            max_row_groups_per_table: 5_000,
            max_rows_per_table_millions: 6_000,
            max_model_memory_gb: 100,
        },
        "F512" | "P4" => SkuGuardrails {
            sku: "F512",
            max_parquet_files_per_table: 10_000,
            max_row_groups_per_table: 10_000,
            max_rows_per_table_millions: 12_000,
            max_model_memory_gb: 200,
        },
        "F1024" | "P5" => SkuGuardrails {
            sku: "F1024",
            max_parquet_files_per_table: 10_000,
            max_row_groups_per_table: 10_000,
            max_rows_per_table_millions: 24_000,
            max_model_memory_gb: 400,
        },
        "F2048" => SkuGuardrails {
            sku: "F2048",
            max_parquet_files_per_table: 10_000,
            max_row_groups_per_table: 10_000,
            max_rows_per_table_millions: 24_000,
            max_model_memory_gb: 400,
        },
        _ => SkuGuardrails {
            sku: "F64 (default)",
            max_parquet_files_per_table: 1_000,
            max_row_groups_per_table: 1_000,
            max_rows_per_table_millions: 1_500,
            max_model_memory_gb: 25,
        },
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum FallbackRisk {
    Low,
    Elevated,
    High,
    FallbackLikely,
}

impl FallbackRisk {
    pub fn label(self) -> &'static str {
        match self {
            Self::Low => "Low",
            Self::Elevated => "Elevated",
            Self::High => "High",
            Self::FallbackLikely => "Fallback likely",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectLakeTableAudit {
    pub model_key: ResourceKey,
    pub model_name: String,
    pub workspace_name: String,
    pub table_name: String,
    pub entity_name: String,
    pub sku: String,
    pub file_count: Option<u64>,
    pub file_limit: u64,
    pub file_pct: Option<u64>,
    pub total_bytes: Option<u64>,
    pub memory_limit_gb: u64,
    pub deletion_vectors: bool,
    pub v_order_missing: bool,
    pub small_file_pct: Option<u64>,
    pub risk: FallbackRisk,
    pub triggers: Vec<String>,
    pub remediation_spark_sql: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectLakeReport {
    pub models_inspected: usize,
    pub direct_lake_models: usize,
    pub tables_audited: usize,
    pub fallback_likely: usize,
    pub high_risk: usize,
    pub elevated_risk: usize,
    pub low_risk: usize,
    pub audits: Vec<DirectLakeTableAudit>,
}

/// Audit Direct Lake Semantic Models against Delta log `TableHealth` and
/// workspace F-SKU capacities.
pub fn audit_direct_lake(
    inv: &Inventory,
    definitions: &[(ResourceKey, DecodedDefinition)],
    capacities: &[Capacity],
    table_health: &[TableHealth],
) -> DirectLakeReport {
    let ws_map: HashMap<&str, &crate::model::Workspace> =
        inv.workspaces.iter().map(|w| (w.id.as_str(), w)).collect();
    let item_map: HashMap<ResourceKey, &crate::model::Item> =
        inv.items.iter().map(|i| (i.key.clone(), i)).collect();
    let cap_map: HashMap<&str, &Capacity> = capacities.iter().map(|c| (c.id.as_str(), c)).collect();

    // Index TableHealth by lowercase table name for fast lookup.
    let health_by_name: HashMap<String, &TableHealth> = table_health
        .iter()
        .map(|th| (th.table.name.to_ascii_lowercase(), th))
        .collect();

    let mut models_inspected = 0usize;
    let mut direct_lake_models = 0usize;
    let mut audits = Vec::new();

    for (key, def) in definitions {
        let Some(item) = item_map.get(key).copied() else {
            continue;
        };
        if item.item_type != ItemType::SemanticModel {
            continue;
        }
        models_inspected += 1;

        let dl_tables = extract_direct_lake_tables(def);
        if dl_tables.is_empty() {
            continue;
        }
        direct_lake_models += 1;

        let ws = ws_map.get(item.key.workspace_id.as_str()).copied();
        let ws_name = ws
            .map(|w| w.display_name.clone())
            .unwrap_or_else(|| item.key.workspace_id.clone());
        let sku_str = ws
            .and_then(|w| w.capacity_id.as_deref())
            .and_then(|cid| cap_map.get(cid))
            .map(|c| c.sku.as_str())
            .unwrap_or("F64");
        let limits = guardrails_for_sku(sku_str);

        for dl in dl_tables {
            let th = health_by_name
                .get(&dl.entity_name.to_ascii_lowercase())
                .copied();
            let mut triggers = Vec::new();
            let mut risk = FallbackRisk::Low;
            let mut needs_optimize = false;

            let (
                file_count,
                file_pct,
                total_bytes,
                small_file_pct,
                deletion_vectors,
                v_order_missing,
            ) = if let Some(th) = th {
                let fs = th.files();
                let fc = fs.map(|f| f.count);
                let tb = fs.map(|f| f.total_bytes);
                let fp = fc.map(|c| (c * 100) / limits.max_parquet_files_per_table.max(1));
                let sp = th.small_file_share().map(|s| (s * 100.0).round() as u64);
                let dvs = matches!(th.deletion_vectors, Flag::On);
                let no_vorder = matches!(th.v_order, Flag::Off);

                if let (Some(c), Some(pct)) = (fc, fp) {
                    if c > limits.max_parquet_files_per_table {
                        risk = risk.max(FallbackRisk::FallbackLikely);
                        triggers.push(format!(
                                "Parquet file count ({c}) exceeds {} limit ({}) — DirectQuery fallback likely.",
                                limits.sku, limits.max_parquet_files_per_table
                            ));
                        needs_optimize = true;
                    } else if pct >= 80 {
                        risk = risk.max(FallbackRisk::High);
                        triggers.push(format!(
                            "Parquet file count ({c}) is at {pct}% of {} limit ({}).",
                            limits.sku, limits.max_parquet_files_per_table
                        ));
                        needs_optimize = true;
                    } else if pct >= 50 {
                        risk = risk.max(FallbackRisk::Elevated);
                        triggers.push(format!(
                            "Parquet file count ({c}) is at {pct}% of {} limit ({}).",
                            limits.sku, limits.max_parquet_files_per_table
                        ));
                    }
                }

                if dvs {
                    risk = risk.max(FallbackRisk::High);
                    triggers.push(
                            "Deletion vectors are active; un-compacted DVs can degrade Direct Lake framing or trigger fallback.".into(),
                        );
                    needs_optimize = true;
                }
                if no_vorder {
                    risk = risk.max(FallbackRisk::Elevated);
                    triggers.push(
                            "V-Order is disabled; cold-cache Direct Lake reads will be slower and use more memory.".into(),
                        );
                    needs_optimize = true;
                }
                if let Some(s) = sp
                    && s >= 50
                    && fc.unwrap_or(0) >= 50
                {
                    risk = risk.max(FallbackRisk::Elevated);
                    triggers.push(format!(
                        "{s}% of active files are small (<32 MB), inflating row-group count."
                    ));
                    needs_optimize = true;
                }

                (fc, fp, tb, sp, dvs, no_vorder)
            } else {
                triggers.push(
                        "Backing Delta table health not yet loaded — read Table health on the lakehouse to verify file count and V-Order.".into(),
                    );
                (None, None, None, None, false, false)
            };

            let remediation_spark_sql = if needs_optimize {
                let ename = dl.entity_name.replace('`', "``");
                Some(format!(
                    "OPTIMIZE `{ename}` VORDER;\nVACUUM `{ename}` RETAIN 168 HOURS;"
                ))
            } else {
                None
            };

            audits.push(DirectLakeTableAudit {
                model_key: key.clone(),
                model_name: item.display_name.clone(),
                workspace_name: ws_name.clone(),
                table_name: dl.table_name,
                entity_name: dl.entity_name,
                sku: limits.sku.to_string(),
                file_count,
                file_limit: limits.max_parquet_files_per_table,
                file_pct,
                total_bytes,
                memory_limit_gb: limits.max_model_memory_gb,
                deletion_vectors,
                v_order_missing,
                small_file_pct,
                risk,
                triggers,
                remediation_spark_sql,
            });
        }
    }

    audits.sort_by(|a, b| {
        b.risk
            .cmp(&a.risk)
            .then_with(|| a.model_name.cmp(&b.model_name))
            .then_with(|| a.table_name.cmp(&b.table_name))
    });

    let fallback_likely = audits
        .iter()
        .filter(|a| a.risk == FallbackRisk::FallbackLikely)
        .count();
    let high_risk = audits
        .iter()
        .filter(|a| a.risk == FallbackRisk::High)
        .count();
    let elevated_risk = audits
        .iter()
        .filter(|a| a.risk == FallbackRisk::Elevated)
        .count();
    let low_risk = audits
        .iter()
        .filter(|a| a.risk == FallbackRisk::Low)
        .count();

    DirectLakeReport {
        models_inspected,
        direct_lake_models,
        tables_audited: audits.len(),
        fallback_likely,
        high_risk,
        elevated_risk,
        low_risk,
        audits,
    }
}

pub fn direct_lake_to_csv(report: &DirectLakeReport) -> String {
    let mut out = String::from(
        "risk,workspace,model,table,entity,sku,files,file_limit,file_pct,deletion_vectors,v_order_missing,small_file_pct,triggers\n",
    );
    for a in &report.audits {
        let cells = [
            csv_field(a.risk.label()),
            csv_field(&a.workspace_name),
            csv_field(&a.model_name),
            csv_field(&a.table_name),
            csv_field(&a.entity_name),
            csv_field(&a.sku),
            a.file_count.map(|v| v.to_string()).unwrap_or_default(),
            a.file_limit.to_string(),
            a.file_pct.map(|v| format!("{v}%")).unwrap_or_default(),
            a.deletion_vectors.to_string(),
            a.v_order_missing.to_string(),
            a.small_file_pct
                .map(|v| format!("{v}%"))
                .unwrap_or_default(),
            csv_field(&a.triggers.join("; ")),
        ];
        out.push_str(&cells.join(","));
        out.push('\n');
    }
    out
}

pub fn direct_lake_to_markdown(report: &DirectLakeReport) -> String {
    let mut out = format!(
        "# Direct Lake Guardrail & Fallback Risk Audit\n\nInspected **{}** semantic model(s) (**{}** Direct Lake, **{}** table(s)) — **{}** fallback likely, **{}** high, **{}** elevated, **{}** low.\n\n",
        report.models_inspected,
        report.direct_lake_models,
        report.tables_audited,
        report.fallback_likely,
        report.high_risk,
        report.elevated_risk,
        report.low_risk
    );
    if report.audits.is_empty() {
        out.push_str("No Direct Lake tables found in the loaded Semantic Model definitions.\n");
        return out;
    }
    out.push_str(
        "| Risk | Model | Table | SKU | Files / Limit | Triggers |\n|---|---|---|---|---|---|\n",
    );
    for a in &report.audits {
        let files = a
            .file_count
            .map(|c| format!("{c} / {} ({}%)", a.file_limit, a.file_pct.unwrap_or(0)))
            .unwrap_or_else(|| format!("— / {}", a.file_limit));
        out.push_str(&format!(
            "| **{}** | {} | {} | {} | {} | {} |\n",
            a.risk.label(),
            md_cell(&a.model_name),
            md_cell(&a.table_name),
            md_cell(&a.sku),
            md_cell(&files),
            md_cell(&a.triggers.join("; "))
        ));
    }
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

    #[tokio::test]
    async fn flags_direct_lake_fallback_when_files_exceed_sku_guardrail() {
        let now = Utc::now();
        let mut b = LogBuilder::new("Tables/fact_sales", now);
        let files: Vec<(String, u64)> = (0..1_050)
            .map(|i| (format!("part-{i:04}.parquet"), 1024 * 1024))
            .collect();
        let refs: Vec<(&str, u64)> = files.iter().map(|(n, s)| (n.as_str(), *s)).collect();
        b.create(&[("id", "long")], &[], &[], (2, 5, &[], &[]));
        b.write("WRITE", &refs, &[]);
        let store = b.store();
        let tp = crate::delta_log::TablePath {
            schema: None,
            name: "fact_sales".into(),
        };
        let log =
            crate::delta_log::read_table_log(&store, &tp, &crate::delta_log::LogLimits::default())
                .await;
        let th = crate::table_health::assess(tp, log);

        let ws = Workspace {
            id: "ws-1".into(),
            display_name: "Sales Prod".into(),
            description: None,
            capacity_id: Some("cap-1".into()),
            environment: None,
        };
        let model = Item {
            key: ResourceKey {
                workspace_id: "ws-1".into(),
                item_id: "sm-1".into(),
            },
            display_name: "Sales Direct Lake".into(),
            item_type: ItemType::SemanticModel,
            description: None,
            folder_id: None,
        };
        let inv = Inventory {
            workspaces: vec![ws],
            items: vec![model.clone()],
            failed_workspaces: Vec::new(),
            source: FactSource::SampleData,
            observed_at: now,
            complete: true,
        };
        let cap = Capacity {
            id: "cap-1".into(),
            display_name: "Sales-F32".into(),
            sku: "F32".into(),
            region: "eastus".into(),
            state: "Active".into(),
        };
        let def = DecodedDefinition {
            format: Some("TMDL".into()),
            parts: vec![text_part(
                "definition/tables/Sales.tmdl",
                "table Sales\n\tpartition Sales = entity\n\t\tmode: directLake\n\t\tsource\n\t\t\tentityName: fact_sales\n",
            )],
            rejected: Vec::new(),
        };

        let report = audit_direct_lake(&inv, &[(model.key.clone(), def)], &[cap], &[th]);
        assert_eq!(report.direct_lake_models, 1);
        assert_eq!(report.fallback_likely, 1);
        assert!(
            report.audits[0]
                .remediation_spark_sql
                .as_ref()
                .unwrap()
                .contains("OPTIMIZE")
        );
        assert!(direct_lake_to_markdown(&report).contains("Fallback likely"));
        assert!(direct_lake_to_csv(&report).contains("fact_sales"));
    }
}
