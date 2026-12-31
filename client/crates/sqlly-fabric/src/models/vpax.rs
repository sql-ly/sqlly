//! The content of a VPAX file, the model statistics format DAX Studio, Bravo
//! and Tabular Editor write.
//!
//! A VPAX file is an Open Packaging zip with `DaxModel.json` (statistics),
//! `DaxVpaView.json` (the same, flat, for Excel), and optionally `Model.bim`
//! (the model definition). This module reads and builds those parts; the zip
//! itself is `sqlly_services::vpax_package`. The shapes follow
//! <https://github.com/sql-bi/VertiPaq-Analyzer/tree/master/src/Dax.Vpax>
//! (read 2026-12-27).
//!
//! `DaxModel.json` keeps object references: an object carries `$id`, and
//! `{"$ref": id}` points back at one that came before it.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::definition::{DecodedDefinition, DecodedPart, PartKind};
use crate::rest::{json_str, non_empty};
use crate::vertipaq::VertiPaqColumnInput;

pub const DAX_MODEL_PART: &str = "DaxModel.json";
pub const MODEL_BIM_PART: &str = "Model.bim";
const VPA_VIEW_PART: &str = "DaxVpaView.json";
const CONTENT_TYPES_PART: &str = "[Content_Types].xml";
const CONTENT_TYPES: &str = r#"<?xml version="1.0" encoding="utf-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="json" ContentType="application/json" /></Types>"#;
/// The metadata version the reference library writes.
const DAX_MODEL_VERSION: &str = "1.10.0";
const BOM: &str = "\u{feff}";
/// Columns a file may hold; a model cannot have more than 16,000 per table,
/// so this is far above any real one.
const MAX_COLUMNS: usize = 500_000;
/// Values one part may hold. Each takes far more memory than the two bytes
/// a hostile file needs to write it.
const MAX_VALUES: usize = 30_000_000;
/// Largest `.bim` text checked, and the values it may hold. A definition has
/// no statistics, so it is far smaller than the file it came in.
pub const MAX_BIM_BYTES: u64 = 64 << 20;
const MAX_BIM_VALUES: usize = 5_000_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VpaxError {
    /// The part is not JSON, or is nested too deeply.
    NotJson(String),
    /// JSON, but not a model with tables.
    NotAModel,
    TooManyColumns,
    TooManyValues,
    /// The named definition file is too large.
    DefinitionTooLarge(String),
}

impl std::fmt::Display for VpaxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotJson(e) => write!(f, "{DAX_MODEL_PART} could not be read: {e}"),
            Self::NotAModel => write!(f, "{DAX_MODEL_PART} does not describe a model"),
            Self::TooManyValues => {
                write!(f, "{DAX_MODEL_PART} is too large to open safely")
            }
            Self::DefinitionTooLarge(path) => write!(f, "{path} is too large to open safely"),
            Self::TooManyColumns => {
                write!(f, "{DAX_MODEL_PART} has more than {MAX_COLUMNS} columns")
            }
        }
    }
}

impl std::error::Error for VpaxError {}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct VpaxColumn {
    pub name: String,
    pub data_type: String,
    pub cardinality: u64,
    pub data_bytes: u64,
    pub dictionary_bytes: u64,
    pub hierarchy_bytes: u64,
    pub encoding: Option<String>,
    pub is_hidden: bool,
    /// The engine's own row number column.
    pub is_row_number: bool,
    /// Whether something in the model uses it; reports are not looked at.
    /// `None` when the file does not say.
    pub is_referenced: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct VpaxTable {
    pub name: String,
    /// `None` when the source has no row counts.
    pub rows: Option<u64>,
    pub measures: usize,
    pub columns: Vec<VpaxColumn>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct VpaxRelationship {
    pub from_table: String,
    pub from_column: String,
    pub to_table: String,
    pub to_column: String,
    pub is_active: bool,
    pub used_bytes: u64,
    /// Values on the "from" side that the other side does not have.
    pub missing_keys: u64,
    pub invalid_rows: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct VpaxModel {
    pub name: String,
    pub extractor: Option<String>,
    pub extracted_at: Option<String>,
    pub last_refresh: Option<String>,
    pub tables: Vec<VpaxTable>,
    pub relationships: Vec<VpaxRelationship>,
}

fn text(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    text.strip_prefix(BOM).unwrap_or(&text).to_string()
}

/// A name: a string, or `{"Name": …}` in older files.
fn name(v: &Value, key: &str) -> Option<String> {
    let v = v.get(key)?;
    non_empty(
        v.as_str()
            .map(str::to_string)
            .or_else(|| json_str(v, "Name")),
    )
}

/// A count or size. The format allows signed numbers and writes -1 for
/// "not known" in places; those read as zero.
fn number(v: &Value, key: &str) -> u64 {
    let Some(v) = v.get(key) else { return 0 };
    v.as_u64()
        .or_else(|| v.as_f64().map(|f| f.max(0.0) as u64))
        .unwrap_or(0)
}

fn flag(v: &Value, key: &str) -> Option<bool> {
    v.get(key)?.as_bool()
}

/// A list: a JSON array, or the `{"$id", "$values": […]}` wrapper.
fn list<'a>(v: &'a Value, key: &str) -> impl Iterator<Item = &'a Value> + use<'a> {
    let v = v.get(key);
    v.and_then(Value::as_array)
        .or_else(|| v.and_then(|v| v.get("$values")).and_then(Value::as_array))
        .into_iter()
        .flatten()
}

/// The sum of the parts' sizes, or the total older files carry.
fn size_of_parts(column: &Value, parts: &str, total: &str) -> u64 {
    let mut parts = list(column, parts).peekable();
    if parts.peek().is_none() {
        return number(column, total);
    }
    parts.fold(0u64, |sum, p| sum.saturating_add(number(p, "UsedSize")))
}

fn parse_column(v: &Value) -> VpaxColumn {
    let is_row_number = flag(v, "IsRowNumber")
        .unwrap_or_else(|| name(v, "ColumnType").is_some_and(|t| t == "RowNumber"));
    VpaxColumn {
        name: name(v, "ColumnName").unwrap_or_default(),
        data_type: name(v, "DataType").unwrap_or_default(),
        cardinality: number(v, "ColumnCardinality"),
        data_bytes: size_of_parts(v, "ColumnSegments", "DataSize"),
        dictionary_bytes: number(v, "DictionarySize"),
        hierarchy_bytes: size_of_parts(v, "ColumnHierarchies", "HierarchiesSize"),
        encoding: name(v, "Encoding"),
        is_hidden: flag(v, "IsHidden").unwrap_or(false),
        is_row_number,
        is_referenced: flag(v, "IsReferenced"),
    }
}

/// Whether the JSON can hold more than `max` values. Every value but the
/// first follows one of these characters; those inside a text count too,
/// which only errs to the safe side.
fn has_more_values_than(bytes: &[u8], max: usize) -> bool {
    bytes
        .iter()
        .filter(|b| matches!(b, b',' | b'[' | b'{'))
        .nth(max)
        .is_some()
}

/// Reads `DaxModel.json`. The JSON depth is bounded by the parser, which
/// refuses more than 128 levels.
pub fn parse_dax_model(bytes: &[u8]) -> Result<VpaxModel, VpaxError> {
    if has_more_values_than(bytes, MAX_VALUES) {
        return Err(VpaxError::TooManyValues);
    }
    let root: Value =
        serde_json::from_str(&text(bytes)).map_err(|e| VpaxError::NotJson(e.to_string()))?;
    if root.get("Tables").is_none() {
        return Err(VpaxError::NotAModel);
    }
    let mut columns_by_id: HashMap<&str, (String, String)> = HashMap::new();
    let mut tables = Vec::new();
    let mut total = 0usize;
    for t in list(&root, "Tables") {
        let table = name(t, "TableName").unwrap_or_default();
        let mut columns = Vec::new();
        for c in list(t, "Columns") {
            total += 1;
            if total > MAX_COLUMNS {
                return Err(VpaxError::TooManyColumns);
            }
            let column = parse_column(c);
            if let Some(id) = c.get("$id").and_then(Value::as_str) {
                columns_by_id.insert(id, (table.clone(), column.name.clone()));
            }
            columns.push(column);
        }
        tables.push(VpaxTable {
            name: table,
            // Below zero is "not known", which is not an empty table.
            rows: t
                .get("RowsCount")
                .and_then(Value::as_f64)
                .filter(|rows| *rows >= 0.0)
                .map(|_| number(t, "RowsCount")),
            measures: list(t, "Measures").count(),
            columns,
        });
    }
    let end = |r: &Value, key: &str| -> Option<(String, String)> {
        let id = r.get(key)?.get("$ref")?.as_str()?;
        columns_by_id.get(id).cloned()
    };
    // A relationship whose ends cannot be resolved is left out.
    let relationships = list(&root, "Relationships")
        .filter_map(|r| {
            let (from_table, from_column) = end(r, "FromColumn")?;
            let (to_table, to_column) = end(r, "ToColumn")?;
            Some(VpaxRelationship {
                from_table,
                from_column,
                to_table,
                to_column,
                is_active: flag(r, "IsActive").unwrap_or(false),
                used_bytes: number(r, "UsedSizeFrom").saturating_add(number(r, "UsedSizeTo")),
                missing_keys: number(r, "MissingKeys"),
                invalid_rows: number(r, "InvalidRows"),
            })
        })
        .collect();
    let extractor =
        name(&root, "ExtractorApp").map(|app| match name(&root, "ExtractorAppVersion") {
            Some(version) => format!("{app} {version}"),
            None => app,
        });
    Ok(VpaxModel {
        name: name(&root, "ModelName").unwrap_or_default(),
        extractor,
        extracted_at: name(&root, "ExtractionDate"),
        last_refresh: name(&root, "LastDataRefresh"),
        tables,
        relationships,
    })
}

/// A definition made of files, for the best-practice check: a `.bim` file
/// or the [`MODEL_BIM_PART`] of a VPAX file, or `.tmdl` files. The check reads
/// a `.bim` into a tree of values, so its size is bounded here.
pub fn definition_from_files(files: &[(String, Vec<u8>)]) -> Result<DecodedDefinition, VpaxError> {
    let is_tmdl = |path: &str| path.to_ascii_lowercase().ends_with(".tmdl");
    if let Some((path, _)) = files.iter().find(|(path, bytes)| {
        !is_tmdl(path)
            && (bytes.len() as u64 > MAX_BIM_BYTES || has_more_values_than(bytes, MAX_BIM_VALUES))
    }) {
        return Err(VpaxError::DefinitionTooLarge(path.clone()));
    }
    let parts = files
        .iter()
        .map(|(path, bytes)| {
            let text = text(bytes);
            let mut hash = Sha256::new();
            hash.update(text.as_bytes());
            DecodedPart {
                path: path.clone(),
                kind: if is_tmdl(path) {
                    PartKind::Tmdl
                } else {
                    PartKind::Json
                },
                bytes: text.as_bytes().to_vec(),
                sha256: hash.finalize().iter().map(|b| format!("{b:02x}")).collect(),
                text: Some(text),
            }
        })
        .collect();
    Ok(DecodedDefinition {
        format: None,
        parts,
        rejected: Vec::new(),
    })
}

impl VpaxModel {
    /// Statistics from storage rows. They carry no row counts and no
    /// relationships, so both stay unknown.
    pub fn from_columns(name: &str, columns: &[VertiPaqColumnInput]) -> Self {
        let mut tables: Vec<VpaxTable> = Vec::new();
        let mut index: HashMap<&str, usize> = HashMap::new();
        for c in columns {
            let at = *index.entry(c.table_name.as_str()).or_insert_with(|| {
                tables.push(VpaxTable {
                    name: c.table_name.clone(),
                    rows: None,
                    measures: 0,
                    columns: Vec::new(),
                });
                tables.len() - 1
            });
            tables[at].columns.push(VpaxColumn {
                name: c.column_name.clone(),
                data_type: c.data_type.clone(),
                cardinality: c.cardinality,
                data_bytes: c.data_bytes,
                dictionary_bytes: c.dictionary_bytes,
                hierarchy_bytes: c.hierarchy_bytes,
                encoding: c.encoding.clone(),
                is_hidden: false,
                is_row_number: c.column_name.starts_with("RowNumber-"),
                is_referenced: Some(c.is_referenced),
            });
        }
        Self {
            name: name.to_string(),
            tables,
            ..Self::default()
        }
    }

    /// Rows for [`crate::vertipaq::analyze_vertipaq`]. A column the file says
    /// nothing about counts as used, and so does the row number column, so
    /// neither is reported as removable.
    pub fn storage_rows(&self) -> Vec<VertiPaqColumnInput> {
        self.tables
            .iter()
            .flat_map(|t| {
                t.columns.iter().map(|c| VertiPaqColumnInput {
                    table_name: t.name.clone(),
                    column_name: c.name.clone(),
                    data_type: c.data_type.clone(),
                    cardinality: c.cardinality,
                    data_bytes: c.data_bytes,
                    dictionary_bytes: c.dictionary_bytes,
                    hierarchy_bytes: c.hierarchy_bytes,
                    is_referenced: c.is_row_number || c.is_referenced.unwrap_or(true),
                    encoding: c.encoding.clone(),
                })
            })
            .collect()
    }

    /// The parts of a VPAX file with these statistics, in the order the
    /// reference library writes them. Each column is written as one segment,
    /// because that is all the source knows.
    pub fn to_parts(
        &self,
        app_version: &str,
        now: DateTime<Utc>,
    ) -> Result<Vec<(String, Vec<u8>)>, serde_json::Error> {
        let json = |body: String| format!("{BOM}{body}").into_bytes();
        Ok(vec![
            (
                DAX_MODEL_PART.into(),
                json(serde_json::to_string(&export_model(
                    self,
                    app_version,
                    now,
                ))?),
            ),
            (
                VPA_VIEW_PART.into(),
                json(serde_json::to_string(&export_view(self))?),
            ),
            (CONTENT_TYPES_PART.into(), json(CONTENT_TYPES.into())),
        ])
    }
}

// The exported shapes. Structs, not `json!`: `$id` has to come first in its
// object and before every `$ref` to it, so field order matters.

#[derive(Serialize)]
struct Ref {
    #[serde(rename = "$ref")]
    id: String,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct ModelOut {
    #[serde(rename = "$id")]
    id: String,
    dax_model_version: &'static str,
    extractor_app: &'static str,
    extractor_app_version: String,
    model_name: String,
    extraction_date: String,
    tables: Vec<TableOut>,
    relationships: Vec<RelationshipOut>,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct TableOut {
    #[serde(rename = "$id")]
    id: String,
    model: Ref,
    table_name: String,
    /// Left out when not known, so a reader does not take it for zero rows.
    #[serde(skip_serializing_if = "Option::is_none")]
    rows_count: Option<u64>,
    is_referenced: bool,
    // Before the columns, whose segments refer to it.
    partitions: Vec<PartitionOut>,
    columns: Vec<ColumnOut>,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct PartitionOut {
    #[serde(rename = "$id")]
    id: String,
    table: Ref,
    partition_name: String,
    partition_number: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct ColumnOut {
    #[serde(rename = "$id")]
    id: String,
    table: Ref,
    column_name: String,
    column_cardinality: u64,
    data_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    column_type: Option<&'static str>,
    is_hidden: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    encoding: Option<String>,
    is_row_number: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    is_referenced: Option<bool>,
    dictionary_size: u64,
    data_size: u64,
    hierarchies_size: u64,
    total_size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    selectivity: Option<f64>,
    column_hierarchies: Vec<HierarchyOut>,
    column_segments: Vec<SegmentOut>,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct HierarchyOut {
    #[serde(rename = "$id")]
    id: String,
    column: Ref,
    structure_name: &'static str,
    segment_number: u64,
    table_partition_number: u64,
    used_size: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct SegmentOut {
    #[serde(rename = "$id")]
    id: String,
    column: Ref,
    partition: Ref,
    segment_number: u64,
    segment_rows: u64,
    used_size: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct RelationshipOut {
    #[serde(rename = "$id")]
    id: String,
    from_column: Ref,
    to_column: Ref,
    is_active: bool,
    used_size_from: u64,
    missing_keys: u64,
    invalid_rows: u64,
}

/// The hierarchy structure name written for a column whose source only knows
/// the total size of its hierarchies.
const HIERARCHY_STRUCTURE: &str = "POS_TO_ID";

fn total(c: &VpaxColumn) -> u64 {
    c.data_bytes
        .saturating_add(c.dictionary_bytes)
        .saturating_add(c.hierarchy_bytes)
}

fn selectivity(table: &VpaxTable, column: &VpaxColumn) -> Option<f64> {
    let rows = table.rows.filter(|rows| *rows > 0)?;
    Some(column.cardinality as f64 / rows as f64)
}

fn export_model(model: &VpaxModel, app_version: &str, now: DateTime<Utc>) -> ModelOut {
    let mut last = 0u64;
    let mut next = || {
        last += 1;
        last.to_string()
    };
    let to = |id: &str| Ref { id: id.to_string() };
    let model_id = next();
    let mut column_ids: HashMap<(&str, &str), String> = HashMap::new();
    let mut tables = Vec::with_capacity(model.tables.len());
    for t in &model.tables {
        let table_id = next();
        let partition_id = next();
        let mut columns = Vec::with_capacity(t.columns.len());
        for c in &t.columns {
            let id = next();
            column_ids.insert((t.name.as_str(), c.name.as_str()), id.clone());
            let column_hierarchies = (c.hierarchy_bytes > 0)
                .then(|| HierarchyOut {
                    id: next(),
                    column: to(&id),
                    structure_name: HIERARCHY_STRUCTURE,
                    segment_number: 0,
                    table_partition_number: 0,
                    used_size: c.hierarchy_bytes,
                })
                .into_iter()
                .collect();
            let column_segments = vec![SegmentOut {
                id: next(),
                column: to(&id),
                partition: to(&partition_id),
                segment_number: 0,
                segment_rows: t.rows.unwrap_or(0),
                used_size: c.data_bytes,
            }];
            columns.push(ColumnOut {
                table: to(&table_id),
                column_name: c.name.clone(),
                column_cardinality: c.cardinality,
                data_type: c.data_type.clone(),
                column_type: c.is_row_number.then_some("RowNumber"),
                is_hidden: c.is_hidden,
                encoding: c.encoding.clone(),
                is_row_number: c.is_row_number,
                is_referenced: c.is_referenced,
                dictionary_size: c.dictionary_bytes,
                data_size: c.data_bytes,
                hierarchies_size: c.hierarchy_bytes,
                total_size: total(c),
                selectivity: selectivity(t, c),
                column_hierarchies,
                column_segments,
                id,
            });
        }
        tables.push(TableOut {
            model: to(&model_id),
            table_name: t.name.clone(),
            rows_count: t.rows,
            is_referenced: t.columns.iter().any(|c| c.is_referenced != Some(false)),
            partitions: vec![PartitionOut {
                id: partition_id,
                table: to(&table_id),
                partition_name: t.name.clone(),
                partition_number: 0,
            }],
            columns,
            id: table_id,
        });
    }
    let relationships = model
        .relationships
        .iter()
        .filter_map(|r| {
            Some(RelationshipOut {
                from_column: to(column_ids.get(&(r.from_table.as_str(), r.from_column.as_str()))?),
                to_column: to(column_ids.get(&(r.to_table.as_str(), r.to_column.as_str()))?),
                id: next(),
                is_active: r.is_active,
                used_size_from: r.used_bytes,
                missing_keys: r.missing_keys,
                invalid_rows: r.invalid_rows,
            })
        })
        .collect();
    ModelOut {
        id: model_id,
        dax_model_version: DAX_MODEL_VERSION,
        extractor_app: "SQLly",
        extractor_app_version: app_version.to_string(),
        model_name: model.name.clone(),
        extraction_date: now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        tables,
        relationships,
    }
}

/// The flat view Excel reads. Every list of the reference file is present,
/// empty where the source has nothing.
#[derive(Default, Serialize)]
#[serde(rename_all = "PascalCase")]
struct ViewOut {
    tables: Vec<ViewTable>,
    columns: Vec<ViewColumn>,
    measures: Vec<Value>,
    columns_segments: Vec<ViewSegment>,
    columns_hierarchies: Vec<ViewHierarchy>,
    user_hierarchies: Vec<Value>,
    relationships: Vec<Value>,
    table_permissions: Vec<Value>,
    calculation_items: Vec<Value>,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct ViewTable {
    table_name: String,
    rows_count: u64,
    columns_size: u64,
    table_size: u64,
    relationships_size: u64,
    user_hierarchies_size: u64,
    is_referenced: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct ViewColumn {
    column_name: String,
    table_name: String,
    full_column_name: String,
    column_cardinality: u64,
    data_type: String,
    is_hidden: bool,
    encoding: Option<String>,
    is_row_number: bool,
    is_referenced: bool,
    dictionary_size: u64,
    data_size: u64,
    hierarchies_size: u64,
    total_size: u64,
    selectivity: Option<f64>,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct ViewSegment {
    column_name: String,
    table_name: String,
    full_column_name: String,
    partition_name: String,
    segment_number: u64,
    table_partition_number: u64,
    segment_rows: u64,
    used_size: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct ViewHierarchy {
    column_name: String,
    table_name: String,
    full_column_name: String,
    structure_name: &'static str,
    segment_number: u64,
    table_partition_number: u64,
    used_size: u64,
}

fn export_view(model: &VpaxModel) -> ViewOut {
    let mut out = ViewOut::default();
    for t in &model.tables {
        let rows = t.rows.unwrap_or(0);
        let size = t
            .columns
            .iter()
            .fold(0u64, |sum, c| sum.saturating_add(total(c)));
        out.tables.push(ViewTable {
            table_name: t.name.clone(),
            rows_count: rows,
            columns_size: size,
            table_size: size,
            relationships_size: 0,
            user_hierarchies_size: 0,
            is_referenced: t.columns.iter().any(|c| c.is_referenced != Some(false)),
        });
        for c in &t.columns {
            let full = format!("'{}'[{}]", t.name.replace('\'', "''"), c.name);
            out.columns.push(ViewColumn {
                column_name: c.name.clone(),
                table_name: t.name.clone(),
                full_column_name: full.clone(),
                column_cardinality: c.cardinality,
                data_type: c.data_type.clone(),
                is_hidden: c.is_hidden,
                encoding: c.encoding.clone(),
                is_row_number: c.is_row_number,
                is_referenced: c.is_row_number || c.is_referenced.unwrap_or(true),
                dictionary_size: c.dictionary_bytes,
                data_size: c.data_bytes,
                hierarchies_size: c.hierarchy_bytes,
                total_size: total(c),
                selectivity: selectivity(t, c),
            });
            out.columns_segments.push(ViewSegment {
                column_name: c.name.clone(),
                table_name: t.name.clone(),
                full_column_name: full.clone(),
                partition_name: t.name.clone(),
                segment_number: 0,
                table_partition_number: 0,
                segment_rows: rows,
                used_size: c.data_bytes,
            });
            if c.hierarchy_bytes > 0 {
                out.columns_hierarchies.push(ViewHierarchy {
                    column_name: c.name.clone(),
                    table_name: t.name.clone(),
                    full_column_name: full,
                    structure_name: HIERARCHY_STRUCTURE,
                    segment_number: 0,
                    table_partition_number: 0,
                    used_size: c.hierarchy_bytes,
                });
            }
        }
    }
    out
}

#[cfg(test)]
#[path = "vpax_tests.rs"]
mod tests;
