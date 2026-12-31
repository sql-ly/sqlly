//! Building a [`ModelCatalog`] from the rowsets a server returns.
//!
//! Columns are looked up by name, never by position: servers of different
//! ages return different sets, and the REST API writes `[Name]` where XMLA
//! writes `Name`. A column that is missing reads as empty.

use std::collections::HashMap;

use sqlly_core::{CellValue, MaterializedResultSet};
use sqlly_lang::dax::unquote;

use super::*;

/// The metadata rowsets of [`from_metadata`], by the name both spellings
/// share: `TMSCHEMA_<NAME>` over XMLA, `INFO.<NAME>()` in DAX.
pub const METADATA_ROWSETS: &[&str] = &[
    "TABLES",
    "COLUMNS",
    "MEASURES",
    "RELATIONSHIPS",
    "HIERARCHIES",
    "LEVELS",
    "PARTITIONS",
    "ROLES",
];

/// Rows addressed by column name.
pub struct Rows<'a> {
    set: &'a MaterializedResultSet,
    index: HashMap<String, usize>,
}

impl<'a> Rows<'a> {
    pub fn new(set: &'a MaterializedResultSet) -> Rows<'a> {
        let index = set
            .columns
            .iter()
            .enumerate()
            .map(|(i, column)| (key(&column.name), i))
            .collect();
        Rows { set, index }
    }

    pub fn len(&self) -> usize {
        self.set.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.set.rows.is_empty()
    }

    fn cell(&self, row: usize, column: &str) -> Option<&'a CellValue> {
        let at = *self.index.get(&key(column))?;
        self.set.rows.get(row)?.get(at)
    }

    /// The cell as text; empty when missing or null.
    pub fn text(&self, row: usize, column: &str) -> String {
        match self.cell(row, column) {
            Some(CellValue::String(s)) => s.clone(),
            Some(CellValue::I64(n)) => n.to_string(),
            Some(CellValue::F64(n)) => n.to_string(),
            Some(CellValue::Bool(b)) => b.to_string(),
            _ => String::new(),
        }
    }

    pub fn number(&self, row: usize, column: &str) -> Option<i64> {
        match self.cell(row, column)? {
            CellValue::I64(n) => Some(*n),
            CellValue::F64(n) => Some(*n as i64),
            CellValue::String(s) => {
                let s = s.trim();
                s.parse()
                    .ok()
                    .or_else(|| s.parse::<f64>().ok().map(|n| n as i64))
            }
            CellValue::Bool(b) => Some(i64::from(*b)),
            _ => None,
        }
    }

    pub fn flag(&self, row: usize, column: &str) -> bool {
        match self.cell(row, column) {
            Some(CellValue::Bool(b)) => *b,
            Some(CellValue::I64(n)) => *n != 0,
            Some(CellValue::String(s)) => {
                let s = s.trim();
                s.eq_ignore_ascii_case("true") || s == "1" || s == "-1"
            }
            _ => false,
        }
    }
}

/// `[Name]`, `Table[Name]` and `Name` are the same column; case and
/// separators vary between the DAX functions and the rowsets.
fn key(name: &str) -> String {
    let name = match name.find('[') {
        Some(at) => unquote(&name[at..]),
        None => name.to_string(),
    };
    name.chars()
        .filter(|c| !matches!(c, '_' | ' '))
        .flat_map(char::to_uppercase)
        .collect()
}

/// The `DataType` enumeration of the tabular metadata.
fn data_type(code: Option<i64>) -> &'static str {
    match code {
        Some(2) => "string",
        Some(6) => "int64",
        Some(8) => "double",
        Some(9) => "dateTime",
        Some(10) => "decimal",
        Some(11) => "boolean",
        Some(17) => "binary",
        Some(20) => "variant",
        _ => "",
    }
}

/// OLE DB type numbers, as `MDSCHEMA_MEASURES` and `MDSCHEMA_LEVELS` use.
fn oledb_type(code: Option<i64>) -> &'static str {
    match code {
        Some(2 | 3 | 16..=21) => "int64",
        Some(4 | 5) => "double",
        Some(6 | 14 | 131) => "decimal",
        Some(7 | 133..=135) => "dateTime",
        Some(8 | 129 | 130) => "string",
        Some(11) => "boolean",
        Some(12) => "variant",
        Some(128) => "binary",
        _ => "",
    }
}

/// `INFO.VIEW` writes types as words (`Text`, `Whole Number`, `Integer`…);
/// known ones are folded onto the names used everywhere else.
fn data_type_word(word: &str) -> String {
    let folded = match word.trim().to_ascii_lowercase().as_str() {
        "string" | "text" => "string",
        "integer" | "int64" | "whole number" => "int64",
        "double" | "real" | "decimal number" => "double",
        "decimal" | "currency" | "fixed decimal number" => "decimal",
        "datetime" | "date" | "time" => "dateTime",
        "boolean" | "true/false" => "boolean",
        "binary" => "binary",
        "variant" => "variant",
        "unknown" | "automatic" => "",
        _ => return word.trim().to_string(),
    };
    folded.to_string()
}

fn partition_mode(code: Option<i64>) -> &'static str {
    match code {
        Some(0) => "Import",
        Some(1) => "DirectQuery",
        Some(2) => "Default",
        Some(3) => "Push",
        Some(4) => "Dual",
        Some(5) => "DirectLake",
        _ => "",
    }
}

fn partition_kind(code: Option<i64>) -> &'static str {
    match code {
        Some(1) => "Query",
        Some(2) => "Calculated",
        Some(3) => "None",
        Some(4) => "M",
        Some(5) => "Entity",
        Some(6) => "Policy range",
        Some(7) => "Calculation group",
        _ => "",
    }
}

fn partition_state(code: Option<i64>) -> &'static str {
    match code {
        Some(1) => "Ready",
        Some(3) => "No data",
        Some(4) => "Calculation needed",
        Some(5) => "Semantic error",
        Some(6) => "Evaluation error",
        Some(7) => "Dependency error",
        Some(8) => "Incomplete",
        Some(9) => "Syntax error",
        _ => "",
    }
}

fn role_permission(code: Option<i64>) -> &'static str {
    match code {
        Some(1) => "None",
        Some(2) => "Read",
        Some(3) => "Read and refresh",
        Some(4) => "Refresh",
        Some(5) => "Administrator",
        _ => "",
    }
}

/// Build from the tabular metadata rowsets, keyed as in
/// [`METADATA_ROWSETS`]. `TABLES` and `COLUMNS` are needed for a useful
/// answer; anything else that is missing leaves its part empty.
pub fn from_metadata(sets: &HashMap<&str, MaterializedResultSet>) -> ModelCatalog {
    let empty = MaterializedResultSet::default();
    let rows = |name: &str| Rows::new(sets.get(name).unwrap_or(&empty));
    let mut out = ModelCatalog::default();

    let tables = rows("TABLES");
    let mut table_names: HashMap<i64, String> = HashMap::new();
    for i in 0..tables.len() {
        // Bit 0 marks tables the engine keeps for itself.
        if tables.number(i, "SystemFlags").unwrap_or(0) & 1 == 1 {
            continue;
        }
        let name = tables.text(i, "Name");
        if let Some(id) = tables.number(i, "ID") {
            table_names.insert(id, name.clone());
        }
        out.tables.push(ModelTable {
            name,
            description: tables.text(i, "Description"),
            hidden: tables.flag(i, "IsHidden"),
            expression: String::new(),
        });
    }

    let columns = rows("COLUMNS");
    let mut column_names: HashMap<i64, String> = HashMap::new();
    for i in 0..columns.len() {
        const ROW_NUMBER: i64 = 3;
        let kind = columns.number(i, "Type").unwrap_or(1);
        let Some(table) = columns
            .number(i, "TableID")
            .and_then(|id| table_names.get(&id))
        else {
            continue;
        };
        let name = Some(columns.text(i, "ExplicitName"))
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| columns.text(i, "InferredName"));
        if kind == ROW_NUMBER || name.is_empty() {
            continue;
        }
        if let Some(id) = columns.number(i, "ID") {
            column_names.insert(id, name.clone());
        }
        // Automatic (1) and Unknown (19) defer to what the engine inferred.
        let explicit = columns
            .number(i, "ExplicitDataType")
            .filter(|t| !matches!(t, 1 | 19));
        out.columns.push(ModelColumn {
            table: table.clone(),
            name,
            data_type: data_type(explicit.or_else(|| columns.number(i, "InferredDataType")))
                .to_string(),
            description: columns.text(i, "Description"),
            hidden: columns.flag(i, "IsHidden"),
            key: columns.flag(i, "IsKey"),
            nullable: columns.flag(i, "IsNullable"),
            calculated: kind == 2,
            expression: columns.text(i, "Expression"),
            format: columns.text(i, "FormatString"),
            folder: columns.text(i, "DisplayFolder"),
        });
    }

    let measures = rows("MEASURES");
    for i in 0..measures.len() {
        let Some(table) = measures
            .number(i, "TableID")
            .and_then(|id| table_names.get(&id))
        else {
            continue;
        };
        out.measures.push(ModelMeasure {
            table: table.clone(),
            name: measures.text(i, "Name"),
            data_type: data_type(measures.number(i, "DataType")).to_string(),
            expression: measures.text(i, "Expression"),
            description: measures.text(i, "Description"),
            format: measures.text(i, "FormatString"),
            folder: measures.text(i, "DisplayFolder"),
            hidden: measures.flag(i, "IsHidden"),
        });
    }

    let relationships = rows("RELATIONSHIPS");
    for i in 0..relationships.len() {
        let end = |table: &str, column: &str| {
            Some((
                table_names.get(&relationships.number(i, table)?)?.clone(),
                column_names.get(&relationships.number(i, column)?)?.clone(),
            ))
        };
        let (Some((from_table, from_column)), Some((to_table, to_column))) = (
            end("FromTableID", "FromColumnID"),
            end("ToTableID", "ToColumnID"),
        ) else {
            continue;
        };
        const MANY: i64 = 2;
        out.relationships.push(ModelRelationship {
            name: relationships.text(i, "Name"),
            from_table,
            from_column,
            from_many: relationships.number(i, "FromCardinality") == Some(MANY),
            to_table,
            to_column,
            to_many: relationships.number(i, "ToCardinality") == Some(MANY),
            active: relationships.flag(i, "IsActive"),
            both_directions: relationships.number(i, "CrossFilteringBehavior") == Some(2),
        });
    }

    let levels = rows("LEVELS");
    let mut by_hierarchy: HashMap<i64, Vec<(i64, String)>> = HashMap::new();
    for i in 0..levels.len() {
        if let Some(id) = levels.number(i, "HierarchyID") {
            by_hierarchy.entry(id).or_default().push((
                levels.number(i, "Ordinal").unwrap_or(0),
                levels.text(i, "Name"),
            ));
        }
    }
    let hierarchies = rows("HIERARCHIES");
    for i in 0..hierarchies.len() {
        let Some(table) = hierarchies
            .number(i, "TableID")
            .and_then(|id| table_names.get(&id))
        else {
            continue;
        };
        let mut steps = hierarchies
            .number(i, "ID")
            .and_then(|id| by_hierarchy.remove(&id))
            .unwrap_or_default();
        steps.sort();
        out.hierarchies.push(ModelHierarchy {
            table: table.clone(),
            name: hierarchies.text(i, "Name"),
            levels: steps.into_iter().map(|(_, name)| name).collect(),
            hidden: hierarchies.flag(i, "IsHidden"),
        });
    }

    let partitions = rows("PARTITIONS");
    for i in 0..partitions.len() {
        let Some(table) = partitions
            .number(i, "TableID")
            .and_then(|id| table_names.get(&id))
        else {
            continue;
        };
        let kind = partitions.number(i, "Type");
        let source = partitions.text(i, "QueryDefinition");
        if kind == Some(2)
            && let Some(table) = out.tables.iter_mut().find(|t| t.name == *table)
        {
            table.expression = source.clone();
        }
        out.partitions.push(ModelPartition {
            table: table.clone(),
            name: partitions.text(i, "Name"),
            mode: partition_mode(partitions.number(i, "Mode")).to_string(),
            kind: partition_kind(kind).to_string(),
            state: partition_state(partitions.number(i, "State")).to_string(),
            refreshed: partitions.text(i, "RefreshedTime"),
            source,
        });
    }

    let roles = rows("ROLES");
    for i in 0..roles.len() {
        out.roles.push(ModelRole {
            name: roles.text(i, "Name"),
            permission: role_permission(roles.number(i, "ModelPermission")).to_string(),
            description: roles.text(i, "Description"),
        });
    }
    sort(&mut out);
    out
}

/// Build from `INFO.VIEW.TABLES()`, `.COLUMNS()`, `.MEASURES()` and
/// `.RELATIONSHIPS()`, which name objects instead of numbering them.
pub fn from_views(
    tables: &MaterializedResultSet,
    columns: &MaterializedResultSet,
    measures: &MaterializedResultSet,
    relationships: &MaterializedResultSet,
) -> ModelCatalog {
    let mut out = ModelCatalog {
        source: CatalogSource::Views,
        ..Default::default()
    };
    let rows = Rows::new(tables);
    for i in 0..rows.len() {
        out.tables.push(ModelTable {
            name: rows.text(i, "Name"),
            description: rows.text(i, "Description"),
            hidden: rows.flag(i, "IsHidden"),
            expression: rows.text(i, "Expression"),
        });
    }
    let rows = Rows::new(columns);
    for i in 0..rows.len() {
        let kind = rows.text(i, "Type").replace(' ', "");
        if kind.eq_ignore_ascii_case("RowNumber") {
            continue;
        }
        out.columns.push(ModelColumn {
            table: rows.text(i, "Table"),
            name: rows.text(i, "Name"),
            data_type: data_type_word(&rows.text(i, "DataType")),
            description: rows.text(i, "Description"),
            hidden: rows.flag(i, "IsHidden"),
            key: rows.flag(i, "IsKey"),
            nullable: rows.flag(i, "IsNullable"),
            calculated: kind.eq_ignore_ascii_case("Calculated"),
            expression: rows.text(i, "Expression"),
            format: rows.text(i, "FormatString"),
            folder: rows.text(i, "DisplayFolder"),
        });
    }
    let rows = Rows::new(measures);
    for i in 0..rows.len() {
        out.measures.push(ModelMeasure {
            table: rows.text(i, "Table"),
            name: rows.text(i, "Name"),
            data_type: data_type_word(&rows.text(i, "DataType")),
            expression: rows.text(i, "Expression"),
            description: rows.text(i, "Description"),
            format: rows.text(i, "FormatString"),
            folder: rows.text(i, "DisplayFolder"),
            hidden: rows.flag(i, "IsHidden"),
        });
    }
    let rows = Rows::new(relationships);
    let many = |text: String| text.to_ascii_lowercase().contains("many");
    for i in 0..rows.len() {
        out.relationships.push(ModelRelationship {
            name: rows.text(i, "Name"),
            from_table: rows.text(i, "FromTable"),
            from_column: rows.text(i, "FromColumn"),
            from_many: many(rows.text(i, "FromCardinality")),
            to_table: rows.text(i, "ToTable"),
            to_column: rows.text(i, "ToColumn"),
            to_many: many(rows.text(i, "ToCardinality")),
            active: rows.flag(i, "IsActive"),
            both_directions: rows
                .text(i, "CrossFilteringBehavior")
                .to_ascii_lowercase()
                .contains("both"),
        });
    }
    out.notes.push(
        "Hierarchies, partitions and roles are not listed: reading them needs write permission on the model."
            .to_string(),
    );
    sort(&mut out);
    out
}

/// Build from `MDSCHEMA_MEASURES`, `MDSCHEMA_HIERARCHIES` and
/// `MDSCHEMA_LEVELS`: dimensions become tables, attribute hierarchies become
/// columns, user hierarchies stay hierarchies.
pub fn from_olap(
    measures: &MaterializedResultSet,
    hierarchies: &MaterializedResultSet,
    levels: &MaterializedResultSet,
) -> ModelCatalog {
    const MEASURE_DIMENSION: i64 = 2;
    const USER_DEFINED: i64 = 1;
    let mut out = ModelCatalog {
        source: CatalogSource::Olap,
        ..Default::default()
    };
    let rows = Rows::new(levels);
    let mut level_names: HashMap<String, Vec<(i64, String)>> = HashMap::new();
    let mut level_types: HashMap<String, &'static str> = HashMap::new();
    for i in 0..rows.len() {
        // Level 0 is the "All" member's when the hierarchy has one.
        const ALL_LEVEL: i64 = 1;
        if rows.number(i, "LEVEL_TYPE") == Some(ALL_LEVEL) {
            continue;
        }
        let hierarchy = rows.text(i, "HIERARCHY_UNIQUE_NAME");
        level_types
            .entry(hierarchy.clone())
            .or_insert(oledb_type(rows.number(i, "LEVEL_DBTYPE")));
        level_names.entry(hierarchy).or_default().push((
            rows.number(i, "LEVEL_NUMBER").unwrap_or(0),
            first_of(&rows, i, &["LEVEL_CAPTION", "LEVEL_NAME"]),
        ));
    }
    let rows = Rows::new(hierarchies);
    for i in 0..rows.len() {
        if rows.number(i, "DIMENSION_TYPE") == Some(MEASURE_DIMENSION) {
            continue;
        }
        let table = unquote(&rows.text(i, "DIMENSION_UNIQUE_NAME"));
        if table.is_empty() {
            continue;
        }
        if !out.tables.iter().any(|t| t.name == table) {
            out.tables.push(ModelTable {
                name: table.clone(),
                ..Default::default()
            });
        }
        let unique = rows.text(i, "HIERARCHY_UNIQUE_NAME");
        let name = Some(first_of(&rows, i, &["HIERARCHY_CAPTION", "HIERARCHY_NAME"]))
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| table.clone());
        let hidden = rows.number(i, "HIERARCHY_IS_VISIBLE") == Some(0)
            || rows
                .text(i, "HIERARCHY_IS_VISIBLE")
                .eq_ignore_ascii_case("false");
        if rows.number(i, "HIERARCHY_ORIGIN").unwrap_or(0) & 0b11 == USER_DEFINED {
            let mut steps = level_names.remove(&unique).unwrap_or_default();
            steps.sort();
            out.hierarchies.push(ModelHierarchy {
                table,
                name,
                levels: steps.into_iter().map(|(_, name)| name).collect(),
                hidden,
            });
        } else {
            out.columns.push(ModelColumn {
                table,
                name,
                data_type: level_types.get(&unique).copied().unwrap_or("").to_string(),
                description: rows.text(i, "DESCRIPTION"),
                hidden,
                nullable: true,
                folder: rows.text(i, "HIERARCHY_DISPLAY_FOLDER"),
                ..Default::default()
            });
        }
    }
    let rows = Rows::new(measures);
    for i in 0..rows.len() {
        let table = rows.text(i, "MEASUREGROUP_NAME");
        out.measures.push(ModelMeasure {
            table,
            name: first_of(&rows, i, &["MEASURE_CAPTION", "MEASURE_NAME"]),
            data_type: oledb_type(rows.number(i, "DATA_TYPE")).to_string(),
            expression: rows.text(i, "EXPRESSION"),
            description: rows.text(i, "DESCRIPTION"),
            format: rows.text(i, "DEFAULT_FORMAT_STRING"),
            folder: rows.text(i, "MEASURE_DISPLAY_FOLDER"),
            hidden: !rows.text(i, "MEASURE_IS_VISIBLE").is_empty()
                && !rows.flag(i, "MEASURE_IS_VISIBLE"),
        });
    }
    // A measure group need not be a dimension; its measures still need a home.
    for measure in &out.measures {
        if !measure.table.is_empty() && !out.tables.iter().any(|t| t.name == measure.table) {
            out.tables.push(ModelTable {
                name: measure.table.clone(),
                ..Default::default()
            });
        }
    }
    out.notes.push(
        "Relationships, partitions and formulas are not listed: your account can read this model's data but not its definition."
            .to_string(),
    );
    sort(&mut out);
    out
}

fn first_of(rows: &Rows<'_>, row: usize, columns: &[&str]) -> String {
    columns
        .iter()
        .map(|c| rows.text(row, c))
        .find(|t| !t.is_empty())
        .unwrap_or_default()
}

/// Build from `COLUMNSTATISTICS()`, the last resort.
pub fn from_statistics(set: &MaterializedResultSet) -> ModelCatalog {
    let mut out = ModelCatalog {
        source: CatalogSource::Statistics,
        notes: vec![
            "Only table and column names are listed: your account can read this model's data but not its definition, so measures and relationships are missing. They can still be used in queries."
                .to_string(),
        ],
        ..Default::default()
    };
    let rows = Rows::new(set);
    for i in 0..rows.len() {
        let (table, name) = (rows.text(i, "Table Name"), rows.text(i, "Column Name"));
        if table.is_empty() || name.is_empty() || name.starts_with("RowNumber-") {
            continue;
        }
        if !out.tables.iter().any(|t| t.name == table) {
            out.tables.push(ModelTable {
                name: table.clone(),
                ..Default::default()
            });
        }
        out.columns.push(ModelColumn {
            table,
            name,
            nullable: true,
            ..Default::default()
        });
    }
    sort(&mut out);
    out
}

fn sort(catalog: &mut ModelCatalog) {
    fn fold(text: &str) -> String {
        text.to_lowercase()
    }
    catalog.tables.sort_by_cached_key(|t| fold(&t.name));
    catalog
        .columns
        .sort_by_cached_key(|c| (fold(&c.table), fold(&c.name)));
    catalog
        .measures
        .sort_by_cached_key(|m| (fold(&m.table), fold(&m.name)));
    catalog
        .relationships
        .sort_by_cached_key(|r| (fold(&r.from_table), fold(&r.from_column)));
    catalog
        .hierarchies
        .sort_by_cached_key(|h| (fold(&h.table), fold(&h.name)));
    catalog
        .partitions
        .sort_by_cached_key(|p| (fold(&p.table), fold(&p.name)));
    catalog.roles.sort_by_cached_key(|r| fold(&r.name));
}

/// Column memory from the storage rowsets (`DISCOVER_STORAGE_TABLE_COLUMNS`
/// and `…_SEGMENTS`, or the matching `INFO.STORAGE…()` functions) and
/// `COLUMNSTATISTICS()`, which knows how many distinct values each has.
pub fn storage(
    columns: &MaterializedResultSet,
    segments: &MaterializedResultSet,
    statistics: Option<&MaterializedResultSet>,
) -> Vec<ColumnStorage> {
    #[derive(Default)]
    struct Used {
        bytes: u64,
        records: u64,
    }
    let unsigned = |n: Option<i64>| n.unwrap_or(0).max(0) as u64;
    let segments = Rows::new(segments);
    let mut by_column: HashMap<(String, String), Used> = HashMap::new();
    let mut by_table: HashMap<String, u64> = HashMap::new();
    for i in 0..segments.len() {
        let table = segments.text(i, "TABLE_ID");
        let bytes = unsigned(segments.number(i, "USED_SIZE"));
        let used = by_column
            .entry((table.clone(), segments.text(i, "COLUMN_ID")))
            .or_default();
        used.bytes += bytes;
        used.records += unsigned(segments.number(i, "RECORDS_COUNT"));
        *by_table.entry(table).or_default() += bytes;
    }
    let mut distinct: HashMap<(String, String), u64> = HashMap::new();
    if let Some(set) = statistics {
        let rows = Rows::new(set);
        for i in 0..rows.len() {
            if let Some(count) = rows.number(i, "Cardinality") {
                distinct.insert(
                    (rows.text(i, "Table Name"), rows.text(i, "Column Name")),
                    unsigned(Some(count)),
                );
            }
        }
    }
    let rows = Rows::new(columns);
    let mut out = Vec::new();
    for i in 0..rows.len() {
        let kind = rows.text(i, "COLUMN_TYPE");
        // The other kinds are the engine's own index structures.
        if !matches!(kind.as_str(), "BASIC_DATA" | "CALCULATED_DATA") || rows.flag(i, "ISROWNUMBER")
        {
            continue;
        }
        let table = rows.text(i, "DIMENSION_NAME");
        let column = rows.text(i, "ATTRIBUTE_NAME");
        let (table_id, column_id) = (rows.text(i, "TABLE_ID"), rows.text(i, "COLUMN_ID"));
        // A column's hierarchy is stored as a table of its own, named after
        // both; it is only counted when that exact table is there.
        let hierarchy = by_table
            .get(&format!("H${table_id}${column_id}"))
            .copied()
            .unwrap_or(0);
        let used = by_column.remove(&(table_id, column_id)).unwrap_or_default();
        out.push(ColumnStorage {
            cardinality: distinct.get(&(table.clone(), column.clone())).copied(),
            table,
            column,
            data_type: rows
                .text(i, "DATATYPE")
                .trim_start_matches("DBTYPE_")
                .to_string(),
            encoding: match rows.number(i, "COLUMN_ENCODING") {
                Some(1) => "Hash",
                Some(2) => "Value",
                _ => "",
            }
            .to_string(),
            rows: used.records,
            data_bytes: used.bytes,
            dictionary_bytes: unsigned(rows.number(i, "DICTIONARY_SIZE")),
            hierarchy_bytes: hierarchy,
        });
    }
    out.sort_by_key(|c| std::cmp::Reverse(c.total_bytes()));
    out
}
