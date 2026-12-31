//! Catalog requests for semantic models, and their answers.
//!
//! A model has no SQL catalog, and what may be asked depends on the account,
//! so explorer and IntelliSense requests are not queries: each becomes a
//! [`CatalogRequest`] carried as tagged text the driver recognises and
//! answers from its [`ModelCatalog`]. The tag is a comment followed by a
//! `SELECT` of a string, which the read-only gate lets through and which
//! would do nothing if it ever reached a server.

use serde::{Deserialize, Serialize};
use sqlly_core::{CellValue, MaterializedResultSet, ResultColumn};

use super::{ColumnStorage, MODEL_SCHEMA, ModelCatalog};
use crate::metadata::MetadataQuery;

/// Marks catalog text the semantic model driver answers itself.
pub const CATALOG_TAG: &str = "/* sqlly:semantic-model */ SELECT '";

/// A page of the Model Explorer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelSection {
    Tables,
    Columns,
    Measures,
    Relationships,
    Hierarchies,
    Partitions,
    Roles,
    /// Memory per column, which is measured when it is asked for.
    Storage,
}

impl ModelSection {
    pub const ALL: [ModelSection; 8] = [
        ModelSection::Tables,
        ModelSection::Columns,
        ModelSection::Measures,
        ModelSection::Relationships,
        ModelSection::Hierarchies,
        ModelSection::Partitions,
        ModelSection::Roles,
        ModelSection::Storage,
    ];
}

/// What the driver is asked for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CatalogRequest {
    ServerCapability,
    Databases,
    DatabaseGeneral {
        database: String,
    },
    Schemas,
    SchemaCounts,
    Tables,
    Inventory,
    Comments {
        table: Option<String>,
        search: Option<String>,
    },
    Columns {
        table: String,
    },
    AllColumns,
    ForeignKeys,
    PrimaryKeys,
    TableGeneral {
        table: String,
    },
    ColumnGeneral {
        table: String,
        column: String,
    },
    ObjectGeneral {
        object: String,
    },
    Definition {
        object: String,
    },
    /// A Model Explorer page. `refresh` reads the model again.
    Section {
        section: ModelSection,
        #[serde(default)]
        refresh: bool,
    },
    /// Something a model does not have: no rows, with the expected columns.
    Empty {
        columns: Vec<String>,
    },
}

/// The request for `query`. The column list of anything a model has no
/// counterpart for is taken from the shared shape every engine answers with.
pub fn model_request(query: &MetadataQuery) -> CatalogRequest {
    match query {
        MetadataQuery::ServerCapability => CatalogRequest::ServerCapability,
        MetadataQuery::Databases => CatalogRequest::Databases,
        MetadataQuery::DatabaseGeneral { database } => CatalogRequest::DatabaseGeneral {
            database: database.clone(),
        },
        MetadataQuery::Schemas => CatalogRequest::Schemas,
        MetadataQuery::SchemaObjectCounts => CatalogRequest::SchemaCounts,
        MetadataQuery::Tables { .. } => CatalogRequest::Tables,
        MetadataQuery::ObjectInventory { .. } => CatalogRequest::Inventory,
        MetadataQuery::ObjectComments { table, search, .. } => CatalogRequest::Comments {
            table: table.clone(),
            search: search.clone(),
        },
        MetadataQuery::Columns { object, .. } => CatalogRequest::Columns {
            table: object.clone(),
        },
        MetadataQuery::AllColumns => CatalogRequest::AllColumns,
        MetadataQuery::AllForeignKeys => CatalogRequest::ForeignKeys,
        MetadataQuery::AllPrimaryKeys => CatalogRequest::PrimaryKeys,
        MetadataQuery::TableGeneral { table, .. } => CatalogRequest::TableGeneral {
            table: table.clone(),
        },
        MetadataQuery::ColumnGeneral { table, column, .. } => CatalogRequest::ColumnGeneral {
            table: table.clone(),
            column: column.clone(),
        },
        MetadataQuery::ObjectGeneral { object, .. } => CatalogRequest::ObjectGeneral {
            object: object.clone(),
        },
        MetadataQuery::ObjectDefinition { object, .. } => CatalogRequest::Definition {
            object: object.clone(),
        },
        other => CatalogRequest::Empty {
            columns: shape(other),
        },
    }
}

/// The columns the shared metadata reader expects for `query`.
fn shape(query: &MetadataQuery) -> Vec<String> {
    crate::metadata::bigquery_dialect::bigquery_request(query).columns()
}

/// The text sent through the query path for `query`.
pub fn model_sql(query: &MetadataQuery) -> String {
    model_request(query).to_text()
}

impl CatalogRequest {
    /// The text sent through the query path.
    pub fn to_text(&self) -> String {
        let json = serde_json::to_string(self).unwrap_or_default();
        let mut text = String::from(CATALOG_TAG);
        // Percent-encoding keeps the request one literal under any reading.
        for c in json.chars() {
            match c {
                '%' => text.push_str("%25"),
                '\'' => text.push_str("%27"),
                '\\' => text.push_str("%5C"),
                _ => text.push(c),
            }
        }
        text.push('\'');
        text
    }

    /// The request in `text`, or `None` when it is an ordinary query.
    pub fn parse(text: &str) -> Option<Self> {
        let body = text.trim().strip_prefix(CATALOG_TAG)?.strip_suffix('\'')?;
        if body.contains('\'') {
            return None;
        }
        let json = body
            .replace("%27", "'")
            .replace("%5C", "\\")
            .replace("%25", "%");
        serde_json::from_str(&json).ok()
    }

    /// Whether answering needs the model's definition (the other requests
    /// only need the connection).
    pub fn needs_catalog(&self) -> bool {
        !matches!(
            self,
            CatalogRequest::ServerCapability
                | CatalogRequest::Databases
                | CatalogRequest::DatabaseGeneral { .. }
                | CatalogRequest::Schemas
                | CatalogRequest::Empty { .. }
                | CatalogRequest::Section {
                    section: ModelSection::Storage,
                    ..
                }
        )
    }
}

fn text(value: &str) -> CellValue {
    CellValue::String(value.to_string())
}

/// Text, or null when there is none.
fn optional(value: &str) -> CellValue {
    if value.is_empty() {
        CellValue::Null
    } else {
        text(value)
    }
}

fn number(value: u64) -> CellValue {
    CellValue::I64(i64::try_from(value).unwrap_or(i64::MAX))
}

fn bit(value: bool) -> CellValue {
    CellValue::I64(i64::from(value))
}

/// A result set from `(name, type)` headings and rows.
pub fn table(columns: &[(&str, &str)], rows: Vec<Vec<CellValue>>) -> MaterializedResultSet {
    MaterializedResultSet {
        columns: columns
            .iter()
            .map(|(name, data_type)| ResultColumn {
                name: (*name).to_string(),
                data_type: (*data_type).to_string(),
                nullable: true,
            })
            .collect(),
        rows,
    }
}

/// `rows` under the columns every engine answers `query` with.
fn shaped(query: &MetadataQuery, rows: Vec<Vec<CellValue>>) -> MaterializedResultSet {
    named(shape(query), rows)
}

fn named(columns: Vec<String>, rows: Vec<Vec<CellValue>>) -> MaterializedResultSet {
    MaterializedResultSet {
        columns: columns
            .into_iter()
            .map(|name| ResultColumn {
                name,
                data_type: "string".to_string(),
                nullable: true,
            })
            .collect(),
        rows,
    }
}

/// The type name of a measure in a column listing. Measures are listed with
/// the columns of their home table, as Power BI does.
pub const MEASURE_TYPE: &str = "measure";

/// The databases of the server, for [`CatalogRequest::Databases`].
pub fn databases(names: &[String]) -> MaterializedResultSet {
    shaped(
        &MetadataQuery::Databases,
        names
            .iter()
            .map(|name| vec![text(name), text("ONLINE"), CellValue::Null])
            .collect(),
    )
}

pub fn server_capability(product: &str, version: &str) -> MaterializedResultSet {
    shaped(
        &MetadataQuery::ServerCapability,
        vec![vec![
            text(version),
            text(product),
            CellValue::Null,
            CellValue::Null,
            CellValue::Null,
            CellValue::Null,
            bit(false),
        ]],
    )
}

/// The answer to `request` from `catalog`. Requests that need the server
/// ([`CatalogRequest::needs_catalog`] is false) get their fixed part only.
pub fn answer(request: &CatalogRequest, catalog: &ModelCatalog) -> MaterializedResultSet {
    let same = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
    let schema = || text(MODEL_SCHEMA);
    let any = String::new;
    match request {
        CatalogRequest::ServerCapability => server_capability("", ""),
        CatalogRequest::Databases => databases(&[]),
        CatalogRequest::DatabaseGeneral { database } => shaped(
            &MetadataQuery::DatabaseGeneral {
                database: database.clone(),
            },
            vec![vec![
                text(database),
                text("ONLINE"),
                CellValue::Null,
                CellValue::Null,
                CellValue::Null,
                CellValue::Null,
                CellValue::Null,
                CellValue::Null,
            ]],
        ),
        CatalogRequest::Schemas => shaped(&MetadataQuery::Schemas, vec![vec![schema()]]),
        CatalogRequest::SchemaCounts => shaped(
            &MetadataQuery::SchemaObjectCounts,
            vec![vec![schema(), number(catalog.tables.len() as u64)]],
        ),
        CatalogRequest::Tables => shaped(
            &MetadataQuery::Tables { schema: None },
            catalog
                .tables
                .iter()
                .map(|t| vec![schema(), text(&t.name), CellValue::Null, CellValue::Null])
                .collect(),
        ),
        CatalogRequest::Inventory => shaped(
            &MetadataQuery::ObjectInventory { schema: None },
            catalog
                .tables
                .iter()
                .map(|t| {
                    vec![
                        text("TABLE"),
                        schema(),
                        text(&t.name),
                        CellValue::Null,
                        CellValue::Null,
                        CellValue::Null,
                        CellValue::Null,
                        optional(&t.description),
                    ]
                })
                .collect(),
        ),
        CatalogRequest::Comments { table, search } => {
            let wanted = |t: &str| table.as_deref().is_none_or(|w| same(w, t));
            let found = |c: &str| {
                !c.is_empty()
                    && search
                        .as_deref()
                        .is_none_or(|s| c.to_lowercase().contains(&s.to_lowercase()))
            };
            let tables = catalog
                .tables
                .iter()
                .map(|t| (t.name.as_str(), "", t.description.clone()));
            let columns = catalog.columns.iter().map(|c| {
                (
                    c.table.as_str(),
                    c.name.as_str(),
                    describe(&c.description, &c.expression),
                )
            });
            let measures = catalog.measures.iter().map(|m| {
                (
                    m.table.as_str(),
                    m.name.as_str(),
                    describe(&m.description, &m.expression),
                )
            });
            shaped(
                &MetadataQuery::ObjectComments {
                    schema: None,
                    table: None,
                    search: None,
                },
                tables
                    .chain(columns)
                    .chain(measures)
                    .filter(|(t, _, comment)| wanted(t) && found(comment))
                    .map(|(t, c, comment)| vec![schema(), text(t), text(c), text(&comment)])
                    .collect(),
            )
        }
        CatalogRequest::Columns { table } => shaped(
            &MetadataQuery::Columns {
                schema: any(),
                object: any(),
            },
            catalog
                .columns
                .iter()
                .filter(|c| same(&c.table, table))
                .map(|c| {
                    vec![
                        text(&c.name),
                        text(&c.data_type),
                        CellValue::I64(-1),
                        CellValue::I64(0),
                        CellValue::I64(0),
                        bit(c.nullable),
                        bit(false),
                        bit(c.calculated),
                    ]
                })
                .chain(
                    catalog
                        .measures
                        .iter()
                        .filter(|m| same(&m.table, table))
                        .map(|m| {
                            vec![
                                text(&m.name),
                                text(MEASURE_TYPE),
                                CellValue::I64(-1),
                                CellValue::I64(0),
                                CellValue::I64(0),
                                bit(true),
                                bit(false),
                                bit(true),
                            ]
                        }),
                )
                .collect(),
        ),
        CatalogRequest::AllColumns => shaped(
            &MetadataQuery::AllColumns,
            catalog
                .columns
                .iter()
                .map(|c| (&c.table, &c.name, c.data_type.as_str(), c.nullable))
                .chain(
                    catalog
                        .measures
                        .iter()
                        .map(|m| (&m.table, &m.name, MEASURE_TYPE, true)),
                )
                .map(|(t, c, ty, nullable)| {
                    vec![
                        schema(),
                        text(t),
                        text(c),
                        text(ty),
                        bit(nullable),
                        bit(false),
                    ]
                })
                .collect(),
        ),
        CatalogRequest::ForeignKeys => shaped(
            &MetadataQuery::AllForeignKeys,
            catalog
                .relationships
                .iter()
                .map(|r| {
                    vec![
                        text(&r.name),
                        schema(),
                        text(&r.from_table),
                        text(&r.from_column),
                        schema(),
                        text(&r.to_table),
                        text(&r.to_column),
                    ]
                })
                .collect(),
        ),
        CatalogRequest::PrimaryKeys => shaped(
            &MetadataQuery::AllPrimaryKeys,
            catalog
                .columns
                .iter()
                .filter(|c| c.key)
                .map(|c| vec![schema(), text(&c.table), text(&c.name), CellValue::I64(1)])
                .collect(),
        ),
        CatalogRequest::TableGeneral { table } => {
            let query = MetadataQuery::TableGeneral {
                schema: any(),
                table: any(),
            };
            let width = shape(&query).len();
            shaped(
                &query,
                catalog
                    .tables
                    .iter()
                    .filter(|t| same(&t.name, table))
                    .map(|t| {
                        let mut row = vec![schema(), text(&t.name)];
                        row.resize(width, CellValue::Null);
                        row
                    })
                    .collect(),
            )
        }
        CatalogRequest::ColumnGeneral { table, column } => shaped(
            &MetadataQuery::ColumnGeneral {
                schema: any(),
                table: any(),
                column: any(),
            },
            catalog
                .columns
                .iter()
                .filter(|c| same(&c.table, table))
                .enumerate()
                .filter(|(_, c)| same(&c.name, column))
                .map(|(at, c)| {
                    vec![
                        schema(),
                        text(&c.table),
                        text(&c.name),
                        number(at as u64 + 1),
                        text(&c.data_type),
                        CellValue::I64(-1),
                        CellValue::I64(0),
                        CellValue::I64(0),
                        bit(c.nullable),
                        optional(&c.expression),
                        bit(false),
                        bit(c.calculated),
                        CellValue::Null,
                    ]
                })
                .collect(),
        ),
        CatalogRequest::ObjectGeneral { object } => shaped(
            &MetadataQuery::ObjectGeneral {
                schema: any(),
                object: any(),
            },
            catalog
                .tables
                .iter()
                .filter(|t| same(&t.name, object))
                .map(|t| {
                    vec![
                        schema(),
                        text(&t.name),
                        text("USER_TABLE"),
                        CellValue::Null,
                        CellValue::Null,
                    ]
                })
                .collect(),
        ),
        CatalogRequest::Definition { object } => shaped(
            &MetadataQuery::ObjectDefinition {
                schema: any(),
                object: any(),
            },
            catalog
                .tables
                .iter()
                .filter(|t| same(&t.name, object))
                .map(|t| vec![text(&definition_draft(catalog, &t.name))])
                .collect(),
        ),
        CatalogRequest::Section { section, .. } => section_table(*section, catalog),
        CatalogRequest::Empty { columns } => named(columns.clone(), Vec::new()),
    }
}

/// A column or measure's hover text: what it is for, then its formula.
fn describe(description: &str, expression: &str) -> String {
    match (description.trim(), expression.trim()) {
        (d, "") => d.to_string(),
        ("", e) => format!("= {e}"),
        (d, e) => format!("{d}\n= {e}"),
    }
}

/// A query that shows a table's rows with its measures defined in the query,
/// where they can be changed and tried without touching the model.
pub fn definition_draft(catalog: &ModelCatalog, table: &str) -> String {
    let measures: Vec<_> = catalog
        .measures
        .iter()
        .filter(|m| m.table.eq_ignore_ascii_case(table) && !m.expression.trim().is_empty())
        .collect();
    let table = sqlly_lang::dax::quote_table(table);
    let mut out = String::new();
    if !measures.is_empty() {
        out.push_str("DEFINE\n");
        for m in &measures {
            out.push_str(&measure_definition(&m.table, &m.name, &m.expression));
        }
        out.push('\n');
    }
    out.push_str(&format!("EVALUATE\nTOPN(100, {table})\n"));
    out
}

/// The first rows of a table.
pub fn preview_query(table: &str, rows: usize) -> String {
    format!(
        "EVALUATE\nTOPN({rows}, {})\n",
        sqlly_lang::dax::quote_table(table)
    )
}

/// How many rows a table has.
pub fn count_query(table: &str) -> String {
    format!(
        "EVALUATE\nROW(\"Rows\", COUNTROWS({}))\n",
        sqlly_lang::dax::quote_table(table)
    )
}

/// The column of the second result a Model Explorer page carries when part
/// of the model could not be read.
pub const NOTE_COLUMN: &str = "Note";

/// `notes` as that second result.
pub fn notes_table(notes: Vec<String>) -> MaterializedResultSet {
    named(
        vec![NOTE_COLUMN.to_string()],
        notes
            .into_iter()
            .map(|n| vec![CellValue::String(n)])
            .collect(),
    )
}

/// `MEASURE 'Table'[Name] = …`, indented for a `DEFINE` block.
fn measure_definition(table: &str, name: &str, expression: &str) -> String {
    let mut out = format!(
        "    MEASURE {}{} =\n",
        sqlly_lang::dax::quote_table(table),
        sqlly_lang::dax::quote_column(name)
    );
    // Strings may span lines, so a formula's lines are never re-indented.
    let expression = expression.trim();
    if expression.contains('\n') {
        out.push_str(expression);
    } else {
        out.push_str("        ");
        out.push_str(expression);
    }
    out.push('\n');
    out
}

/// A draft of one measure: its formula defined in the query and evaluated,
/// ready to change. Nothing in it can alter the model.
pub fn measure_draft(table: &str, name: &str, expression: &str) -> String {
    let column = sqlly_lang::dax::quote_column(name);
    let evaluate = format!(
        "EVALUATE\nROW({}, {column})\n",
        sqlly_lang::dax::string_literal(name)
    );
    if expression.trim().is_empty() {
        return evaluate;
    }
    format!(
        "DEFINE\n{}\n{evaluate}",
        measure_definition(table, name, expression)
    )
}

fn cardinality(many: bool) -> &'static str {
    if many { "Many" } else { "One" }
}

fn section_table(section: ModelSection, catalog: &ModelCatalog) -> MaterializedResultSet {
    let flag = CellValue::Bool;
    match section {
        ModelSection::Tables => table(
            &[
                ("Table", "string"),
                ("Columns", "int64"),
                ("Measures", "int64"),
                ("Hidden", "boolean"),
                ("Description", "string"),
                ("Expression", "string"),
            ],
            catalog
                .tables
                .iter()
                .map(|t| {
                    let columns = catalog.columns.iter().filter(|c| c.table == t.name).count();
                    let measures = catalog
                        .measures
                        .iter()
                        .filter(|m| m.table == t.name)
                        .count();
                    vec![
                        text(&t.name),
                        number(columns as u64),
                        number(measures as u64),
                        flag(t.hidden),
                        optional(&t.description),
                        optional(&t.expression),
                    ]
                })
                .collect(),
        ),
        ModelSection::Columns => table(
            &[
                ("Table", "string"),
                ("Column", "string"),
                ("Data type", "string"),
                ("Key", "boolean"),
                ("Calculated", "boolean"),
                ("Hidden", "boolean"),
                ("Format", "string"),
                ("Folder", "string"),
                ("Description", "string"),
                ("Expression", "string"),
            ],
            catalog
                .columns
                .iter()
                .map(|c| {
                    vec![
                        text(&c.table),
                        text(&c.name),
                        optional(&c.data_type),
                        flag(c.key),
                        flag(c.calculated),
                        flag(c.hidden),
                        optional(&c.format),
                        optional(&c.folder),
                        optional(&c.description),
                        optional(&c.expression),
                    ]
                })
                .collect(),
        ),
        ModelSection::Measures => table(
            &[
                ("Table", "string"),
                ("Measure", "string"),
                ("Expression", "string"),
                ("Data type", "string"),
                ("Format", "string"),
                ("Folder", "string"),
                ("Hidden", "boolean"),
                ("Description", "string"),
            ],
            catalog
                .measures
                .iter()
                .map(|m| {
                    vec![
                        text(&m.table),
                        text(&m.name),
                        optional(&m.expression),
                        optional(&m.data_type),
                        optional(&m.format),
                        optional(&m.folder),
                        flag(m.hidden),
                        optional(&m.description),
                    ]
                })
                .collect(),
        ),
        ModelSection::Relationships => table(
            &[
                ("From table", "string"),
                ("From column", "string"),
                ("From", "string"),
                ("To table", "string"),
                ("To column", "string"),
                ("To", "string"),
                ("Active", "boolean"),
                ("Filters", "string"),
            ],
            catalog
                .relationships
                .iter()
                .map(|r| {
                    vec![
                        text(&r.from_table),
                        text(&r.from_column),
                        text(cardinality(r.from_many)),
                        text(&r.to_table),
                        text(&r.to_column),
                        text(cardinality(r.to_many)),
                        flag(r.active),
                        text(if r.both_directions {
                            "Both directions"
                        } else {
                            "One direction"
                        }),
                    ]
                })
                .collect(),
        ),
        ModelSection::Hierarchies => table(
            &[
                ("Table", "string"),
                ("Hierarchy", "string"),
                ("Levels", "string"),
                ("Hidden", "boolean"),
            ],
            catalog
                .hierarchies
                .iter()
                .map(|h| {
                    vec![
                        text(&h.table),
                        text(&h.name),
                        text(&h.levels.join(" > ")),
                        flag(h.hidden),
                    ]
                })
                .collect(),
        ),
        ModelSection::Partitions => table(
            &[
                ("Table", "string"),
                ("Partition", "string"),
                ("Mode", "string"),
                ("Source type", "string"),
                ("State", "string"),
                ("Refreshed", "dateTime"),
                ("Source", "string"),
            ],
            catalog
                .partitions
                .iter()
                .map(|p| {
                    vec![
                        text(&p.table),
                        text(&p.name),
                        optional(&p.mode),
                        optional(&p.kind),
                        optional(&p.state),
                        optional(&p.refreshed),
                        optional(&p.source),
                    ]
                })
                .collect(),
        ),
        ModelSection::Roles => table(
            &[
                ("Role", "string"),
                ("Permission", "string"),
                ("Description", "string"),
            ],
            catalog
                .roles
                .iter()
                .map(|r| {
                    vec![
                        text(&r.name),
                        optional(&r.permission),
                        optional(&r.description),
                    ]
                })
                .collect(),
        ),
        ModelSection::Storage => storage_table(&[]),
    }
}

/// The storage page: one row per column, largest first.
pub fn storage_table(columns: &[ColumnStorage]) -> MaterializedResultSet {
    let total: u64 = columns.iter().map(ColumnStorage::total_bytes).sum();
    table(
        &[
            ("Table", "string"),
            ("Column", "string"),
            ("Total bytes", "int64"),
            ("% of model", "decimal(5,2)"),
            ("Data bytes", "int64"),
            ("Dictionary bytes", "int64"),
            ("Hierarchy bytes", "int64"),
            ("Rows", "int64"),
            ("Distinct values", "int64"),
            ("Encoding", "string"),
            ("Data type", "string"),
        ],
        columns
            .iter()
            .map(|c| {
                let share = if total == 0 {
                    0.0
                } else {
                    (c.total_bytes() as f64 / total as f64 * 10_000.0).round() / 100.0
                };
                vec![
                    text(&c.table),
                    text(&c.column),
                    number(c.total_bytes()),
                    CellValue::String(format!("{share:.2}")),
                    number(c.data_bytes),
                    number(c.dictionary_bytes),
                    number(c.hierarchy_bytes),
                    number(c.rows),
                    c.cardinality.map_or(CellValue::Null, number),
                    optional(&c.encoding),
                    optional(&c.data_type),
                ]
            })
            .collect(),
    )
}

/// The storage page read back, for the VertiPaq analyzer.
pub fn storage_from_table(set: &MaterializedResultSet) -> Vec<ColumnStorage> {
    let rows = super::build::Rows::new(set);
    let count = |i, name: &str| rows.number(i, name).unwrap_or(0).max(0) as u64;
    (0..rows.len())
        .map(|i| ColumnStorage {
            table: rows.text(i, "Table"),
            column: rows.text(i, "Column"),
            data_type: rows.text(i, "Data type"),
            encoding: rows.text(i, "Encoding"),
            cardinality: rows.number(i, "Distinct values").map(|n| n.max(0) as u64),
            rows: count(i, "Rows"),
            data_bytes: count(i, "Data bytes"),
            dictionary_bytes: count(i, "Dictionary bytes"),
            hierarchy_bytes: count(i, "Hierarchy bytes"),
        })
        .collect()
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
