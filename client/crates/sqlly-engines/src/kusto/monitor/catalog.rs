//! The explorer's and IntelliSense's catalog questions, answered from a
//! schema document.
//!
//! Azure Data Explorer answers them with `.show` commands. A virtual cluster
//! knows only `.show functions` and `.show database … schema as json`, and
//! the query APIs know no command at all, so SQLLY reads the one schema
//! document each has and answers here. A question is recognized by
//! generating the text SQLLY would ask for each object and comparing, never
//! by parsing the command, so a change to the generator cannot make an
//! answer wrong: it can only stop being recognized, which the tests catch.

use serde_json::Value;
use sqlly_core::CellValue;
use sqlly_intel::metadata::kusto_dialect::{kql_name, kql_string};
use sqlly_intel::metadata::{MetadataDialect, MetadataQuery, sql_for_dialect};

use super::super::format::{KustoColumn, normalize_type};
use super::super::wire_text;

/// One result table.
pub(super) type Rows = (Vec<KustoColumn>, Vec<Vec<CellValue>>);

#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Table {
    pub name: String,
    pub description: String,
    /// Name and KQL type, in the service's order.
    pub columns: Vec<(String, String)>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Function {
    pub name: String,
    pub description: String,
    /// `a:string, b:long = 5`, without the outer parentheses.
    pub parameters: String,
    pub body: String,
}

/// The schema of one workspace, app or virtual database.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Catalog {
    pub database: String,
    /// The workspaces or apps the document says it describes.
    pub sources: Vec<String>,
    pub tables: Vec<Table>,
    pub functions: Vec<Function>,
}

fn s(text: impl Into<String>) -> CellValue {
    CellValue::String(text.into())
}

fn columns(spec: &[(&str, &str)]) -> Vec<KustoColumn> {
    spec.iter()
        .map(|(name, kind)| KustoColumn {
            name: (*name).to_string(),
            kind: (*kind).to_string(),
        })
        .collect()
}

/// The text the driver receives for `query`, or an empty one that matches
/// nothing.
fn asked(query: &MetadataQuery, database: &str) -> String {
    sql_for_dialect(query, MetadataDialect::Kusto)
        .map(|text| wire_text(&text, database))
        .unwrap_or_default()
}

fn text_at(value: &Value, name: &str) -> String {
    value
        .get(name)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn list<'a>(value: &'a Value, name: &str) -> impl Iterator<Item = &'a Value> {
    value
        .get(name)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

fn without_parentheses(parameters: &str) -> String {
    let text = parameters.trim();
    text.strip_prefix('(')
        .and_then(|t| t.strip_suffix(')'))
        .unwrap_or(text)
        .trim()
        .to_string()
}

impl Catalog {
    /// The `/metadata` document of the Log Analytics and Application
    /// Insights query APIs.
    pub fn from_metadata(value: &Value, database: &str) -> Self {
        Self {
            database: database.to_string(),
            sources: list(value, "workspaces")
                .chain(list(value, "applications"))
                .map(|source| text_at(source, "name"))
                .filter(|name| !name.is_empty())
                .collect(),
            tables: list(value, "tables")
                .map(|table| Table {
                    name: text_at(table, "name"),
                    description: text_at(table, "description"),
                    columns: list(table, "columns")
                        .map(|column| {
                            let kind = column.get("type").and_then(Value::as_str);
                            (text_at(column, "name"), normalize_type(kind, None))
                        })
                        .collect(),
                })
                .filter(|table| !table.name.is_empty())
                .collect(),
            functions: list(value, "functions")
                .map(|function| Function {
                    name: text_at(function, "name"),
                    description: text_at(function, "description"),
                    parameters: without_parentheses(&text_at(function, "parameters")),
                    body: text_at(function, "body"),
                })
                .filter(|function| !function.name.is_empty())
                .collect(),
        }
    }

    /// The document of `.show database D schema as json`.
    pub fn from_schema_json(value: &Value, database: &str) -> Option<Self> {
        let databases = value.get("Databases")?.as_object()?;
        let found = databases
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(database))
            .or_else(|| databases.iter().next())?
            .1;
        let entries = |name: &str| {
            found
                .get(name)
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
        };
        let mut tables: Vec<Table> = entries("Tables")
            .map(|(name, table)| Table {
                name: name.clone(),
                description: text_at(table, "DocString"),
                columns: list(table, "OrderedColumns")
                    .map(|column| {
                        let kind = normalize_type(
                            column.get("CslType").and_then(Value::as_str),
                            column.get("Type").and_then(Value::as_str),
                        );
                        (text_at(column, "Name"), kind)
                    })
                    .collect(),
            })
            .collect();
        tables.sort_by(|a, b| a.name.cmp(&b.name));
        let functions = entries("Functions")
            .map(|(name, function)| Function {
                name: name.clone(),
                description: text_at(function, "DocString"),
                parameters: list(function, "InputParameters")
                    .map(|p| {
                        let kind = normalize_type(
                            p.get("CslType").and_then(Value::as_str),
                            p.get("Type").and_then(Value::as_str),
                        );
                        format!("{}:{kind}", text_at(p, "Name"))
                    })
                    .collect::<Vec<_>>()
                    .join(", "),
                body: text_at(function, "Body"),
            })
            .collect();
        Some(Self {
            database: database.to_string(),
            sources: Vec::new(),
            tables,
            functions,
        })
    }
}

/// Answers that need no schema: concepts these services do not have, and
/// questions about the connection itself.
pub(super) fn fixed(text: &str, database: &str, service: &str, host: &str) -> Option<Rows> {
    if let Some(inner) = text
        .strip_prefix("datatable(")
        .and_then(|rest| rest.strip_suffix(")[]"))
    {
        let mut found = Vec::new();
        for column in inner.split(',') {
            let (name, kind) = column.split_once(':')?;
            let word = |t: &str| t.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            if !word(name.trim()) || !word(kind.trim()) {
                return None;
            }
            found.push((name.trim(), kind.trim()));
        }
        return Some((columns(&found), Vec::new()));
    }
    let is = |query: &MetadataQuery| text == asked(query, database);
    let permissions = [
        ("permission_name", "string"),
        ("state_desc", "string"),
        ("class_desc", "string"),
    ];
    if is(&MetadataQuery::ServerCapability) {
        return Some((
            columns(&[
                ("product_version", "string"),
                ("edition", "string"),
                ("engine_edition", "long"),
                ("product_level", "string"),
                ("product_update_level", "string"),
                ("machine_name", "string"),
                ("integrated_security_only", "long"),
            ]),
            vec![vec![
                s(""),
                s(service),
                CellValue::Null,
                s(""),
                s(""),
                s(host),
                CellValue::Null,
            ]],
        ));
    }
    if is(&MetadataQuery::Schemas) {
        return Some((columns(&[("name", "string")]), vec![vec![s(database)]]));
    }
    if is(&MetadataQuery::ServerPermissions)
        || is(&MetadataQuery::DatabasePermissions {
            database: database.to_string(),
        })
    {
        return Some((columns(&permissions), Vec::new()));
    }
    if is(&MetadataQuery::MaterializedViews { schema: None }) {
        return Some((
            columns(&[
                ("schema_name", "string"),
                ("name", "string"),
                ("is_populated", "long"),
            ]),
            Vec::new(),
        ));
    }
    if text.starts_with(".show materialized-views | where SourceTable == ") {
        return Some((
            columns(&[
                ("schema_name", "string"),
                ("name", "string"),
                ("is_materialized", "long"),
                ("definition", "string"),
            ]),
            Vec::new(),
        ));
    }
    if is(&MetadataQuery::ExternalTables { schema: None }) {
        return Some((
            columns(&[
                ("schema_name", "string"),
                ("name", "string"),
                ("create_date", "datetime"),
                ("modify_date", "datetime"),
            ]),
            Vec::new(),
        ));
    }
    None
}

fn count(n: usize) -> Rows {
    (
        columns(&[("Count", "long")]),
        vec![vec![CellValue::I64(i64::try_from(n).unwrap_or(i64::MAX))]],
    )
}

/// Whether `text` is a question about the list of databases.
pub(super) fn asks_databases(text: &str) -> bool {
    text.starts_with(".show databases")
}

/// Answer a question about the list of databases.
pub(super) fn databases(text: &str, names: &[String]) -> Option<Rows> {
    let rows = |spec: &[(&str, &str)], row: &dyn Fn(&String) -> Vec<CellValue>| {
        (columns(spec), names.iter().map(row).collect::<Vec<_>>())
    };
    if text == ".show databases" {
        return Some(rows(&[("DatabaseName", "string")], &|name| vec![s(name)]));
    }
    if text == ".show databases | count" {
        return Some(count(names.len()));
    }
    if text == asked(&MetadataQuery::Databases, "") {
        return Some(rows(
            &[
                ("name", "string"),
                ("state_desc", "string"),
                ("compatibility_level", "long"),
            ],
            &|name| vec![s(name), s("ONLINE"), CellValue::Null],
        ));
    }
    let name = names.iter().find(|name| {
        text == asked(
            &MetadataQuery::DatabaseGeneral {
                database: (*name).clone(),
            },
            "",
        )
    })?;
    Some((
        columns(&[
            ("name", "string"),
            ("state_desc", "string"),
            ("collation_name", "string"),
            ("recovery_model", "string"),
            ("compatibility_level", "long"),
            ("create_date", "datetime"),
            ("size_mb", "real"),
            ("owner", "string"),
        ]),
        vec![vec![
            s(name),
            s("ONLINE"),
            s(""),
            s(""),
            CellValue::Null,
            CellValue::Null,
            CellValue::Null,
            s(""),
        ]],
    ))
}

/// Whether `text` may be a question [`answer`] knows. Cheap, so an ordinary
/// query never waits for the schema.
pub(super) fn asks_schema(text: &str) -> bool {
    text.starts_with(".show ") || text.starts_with("['") && text.contains("'] | getschema | ")
}

/// Answer a question about tables, columns and functions.
pub(super) fn answer(text: &str, catalog: &Catalog) -> Option<Rows> {
    let db = catalog.database.as_str();
    let is = |query: &MetadataQuery| text == asked(query, db);
    let null = || CellValue::Null;
    let dated = [
        ("schema_name", "string"),
        ("name", "string"),
        ("create_date", "datetime"),
        ("modify_date", "datetime"),
    ];

    match text {
        ".show tables" => {
            return Some((
                columns(&[
                    ("TableName", "string"),
                    ("DatabaseName", "string"),
                    ("Folder", "string"),
                    ("DocString", "string"),
                ]),
                catalog
                    .tables
                    .iter()
                    .map(|t| vec![s(&t.name), s(db), s(""), s(&t.description)])
                    .collect(),
            ));
        }
        ".show tables | count" => return Some(count(catalog.tables.len())),
        ".show functions" => {
            return Some((
                columns(&[
                    ("Name", "string"),
                    ("Parameters", "string"),
                    ("Body", "string"),
                    ("Folder", "string"),
                    ("DocString", "string"),
                ]),
                catalog
                    .functions
                    .iter()
                    .map(|f| {
                        vec![
                            s(&f.name),
                            s(format!("({})", f.parameters)),
                            s(&f.body),
                            s(""),
                            s(&f.description),
                        ]
                    })
                    .collect(),
            ));
        }
        _ => {}
    }
    if is(&MetadataQuery::SchemaObjectCounts) {
        let (_, rows) = count(catalog.tables.len());
        return Some((
            columns(&[("name", "string"), ("object_count", "long")]),
            rows.into_iter()
                .map(|row| std::iter::once(s(db)).chain(row).collect())
                .collect(),
        ));
    }
    if is(&MetadataQuery::Tables { schema: None }) {
        return Some((
            columns(&dated),
            catalog
                .tables
                .iter()
                .map(|t| vec![s(db), s(&t.name), null(), null()])
                .collect(),
        ));
    }
    if is(&MetadataQuery::ProgrammableObjects { schema: None }) {
        return Some((
            columns(&[
                ("schema_name", "string"),
                ("name", "string"),
                ("type", "string"),
                ("create_date", "datetime"),
                ("modify_date", "datetime"),
            ]),
            catalog
                .functions
                .iter()
                .map(|f| vec![s(db), s(&f.name), s("FN"), null(), null()])
                .collect(),
        ));
    }
    if is(&MetadataQuery::ObjectInventory { schema: None }) {
        return Some((
            columns(&[
                ("kind", "string"),
                ("schema_name", "string"),
                ("name", "string"),
                ("row_estimate", "long"),
                ("size_kb", "long"),
                ("create_date", "datetime"),
                ("modify_date", "datetime"),
                ("comment", "string"),
            ]),
            catalog
                .tables
                .iter()
                .map(|t| {
                    vec![
                        s("TABLE"),
                        s(db),
                        s(&t.name),
                        null(),
                        null(),
                        null(),
                        null(),
                        s(&t.description),
                    ]
                })
                .collect(),
        ));
    }
    if is(&MetadataQuery::AllColumns) {
        return Some((
            columns(&[
                ("schema_name", "string"),
                ("object_name", "string"),
                ("column_name", "string"),
                ("type_name", "string"),
                ("is_nullable", "long"),
                ("is_identity", "long"),
            ]),
            catalog
                .tables
                .iter()
                .flat_map(|t| {
                    t.columns.iter().map(|(name, kind)| {
                        vec![
                            s(db),
                            s(&t.name),
                            s(name),
                            s(kind),
                            CellValue::I64(1),
                            CellValue::I64(0),
                        ]
                    })
                })
                .collect(),
        ));
    }
    if let Some(rows) = comments(text, catalog) {
        return Some(rows);
    }
    let named = |name: &str| text.contains(&kql_name(name)) || text.contains(&kql_string(name));
    catalog
        .tables
        .iter()
        .filter(|t| named(&t.name))
        .find_map(|t| about_table(text, t, db))
        .or_else(|| {
            catalog
                .functions
                .iter()
                .filter(|f| named(&f.name))
                .find_map(|f| about_function(text, f, db))
        })
}

/// Table descriptions, optionally of one table or containing some text.
fn comments(text: &str, catalog: &Catalog) -> Option<Rows> {
    const SEARCH: &str = " and DocString contains '";
    if !text.starts_with(".show tables | where isnotempty(DocString)") {
        return None;
    }
    let search = match text.split_once(SEARCH) {
        Some((_, rest)) => Some(unescape(rest)?),
        None => None,
    };
    let table = std::iter::once(None)
        .chain(catalog.tables.iter().map(|t| Some(t.name.clone())))
        .find(|table| {
            text == asked(
                &MetadataQuery::ObjectComments {
                    schema: None,
                    table: table.clone(),
                    search: search.clone(),
                },
                &catalog.database,
            )
        })?;
    let wanted = search.unwrap_or_default().to_lowercase();
    Some((
        columns(&[
            ("schema_name", "string"),
            ("table_name", "string"),
            ("column_name", "string"),
            ("comment", "string"),
        ]),
        catalog
            .tables
            .iter()
            .filter(|t| table.as_ref().is_none_or(|name| *name == t.name))
            .filter(|t| !t.description.is_empty() && t.description.to_lowercase().contains(&wanted))
            .map(|t| vec![s(&catalog.database), s(&t.name), s(""), s(&t.description)])
            .collect(),
    ))
}

/// The value of a KQL literal whose opening quote was already read.
fn unescape(rest: &str) -> Option<String> {
    let mut out = String::new();
    let mut chars = rest.chars();
    loop {
        match chars.next()? {
            '\'' => return Some(out),
            '\\' => out.push(match chars.next()? {
                'n' => '\n',
                'r' => '\r',
                other => other,
            }),
            other => out.push(other),
        }
    }
}

fn about_table(text: &str, table: &Table, db: &str) -> Option<Rows> {
    let schema = db.to_string();
    let object = table.name.clone();
    let is = |query: &MetadataQuery| text == asked(query, db);
    let null = || CellValue::Null;
    if let Some(columns) = columns_of(text, table, db) {
        return Some(columns);
    }
    if is(&MetadataQuery::TableGeneral {
        schema: schema.clone(),
        table: object.clone(),
    }) {
        return Some((
            columns(&[
                ("schema_name", "string"),
                ("name", "string"),
                ("create_date", "datetime"),
                ("modify_date", "datetime"),
                ("row_count", "long"),
            ]),
            vec![vec![s(db), s(&object), null(), null(), null()]],
        ));
    }
    if is(&MetadataQuery::ObjectGeneral {
        schema: schema.clone(),
        object: object.clone(),
    }) {
        return Some((
            columns(&[
                ("schema_name", "string"),
                ("name", "string"),
                ("type_desc", "string"),
                ("create_date", "datetime"),
                ("modify_date", "datetime"),
            ]),
            vec![vec![s(db), s(&object), s("USER_TABLE"), null(), null()]],
        ));
    }
    if is(&MetadataQuery::ObjectDefinition {
        schema: schema.clone(),
        object: object.clone(),
    }) {
        let mut definition = format!("// Table {object}\n");
        for line in table.description.lines() {
            definition.push_str(&format!("// {line}\n"));
        }
        for (name, kind) in &table.columns {
            definition.push_str(&format!("//   {name}: {kind}\n"));
        }
        definition.push_str(&format!("{}\n| take 100", kql_name(&object)));
        return Some((
            columns(&[("definition", "string")]),
            vec![vec![s(definition)]],
        ));
    }
    table
        .columns
        .iter()
        .enumerate()
        .filter(|(_, (name, _))| text.contains(&kql_string(name)))
        .find(|(_, (name, _))| {
            is(&MetadataQuery::ColumnGeneral {
                schema: schema.clone(),
                table: object.clone(),
                column: name.clone(),
            })
        })
        .map(|(ordinal, (name, kind))| {
            (
                columns(&[
                    ("schema_name", "string"),
                    ("table_name", "string"),
                    ("name", "string"),
                    ("ordinal", "long"),
                    ("data_type", "string"),
                    ("max_length", "long"),
                    ("precision", "long"),
                    ("scale", "long"),
                    ("is_nullable", "long"),
                    ("default_definition", "string"),
                    ("is_identity", "long"),
                    ("is_computed", "long"),
                    ("collation_name", "string"),
                ]),
                vec![vec![
                    s(db),
                    s(&object),
                    s(name),
                    CellValue::I64(i64::try_from(ordinal).unwrap_or(i64::MAX)),
                    s(kind),
                    CellValue::I64(-1),
                    CellValue::I64(0),
                    CellValue::I64(0),
                    CellValue::I64(1),
                    s(""),
                    CellValue::I64(0),
                    CellValue::I64(0),
                    s(""),
                ]],
            )
        })
}

/// Whether `text` asks for the columns of `table`.
pub(super) fn asks_columns(text: &str, table: &str, db: &str) -> bool {
    text == asked(
        &MetadataQuery::Columns {
            schema: db.to_string(),
            object: table.to_string(),
        },
        db,
    )
}

/// The columns of `table`, when `text` asks for them. A table whose columns
/// the document does not give is not answered: the service is asked.
pub(super) fn columns_of(text: &str, table: &Table, db: &str) -> Option<Rows> {
    if table.columns.is_empty() || !asks_columns(text, &table.name, db) {
        return None;
    }
    Some((
        columns(&[
            ("name", "string"),
            ("type_name", "string"),
            ("max_length", "long"),
            ("num_precision", "long"),
            ("num_scale", "long"),
            ("is_nullable", "long"),
            ("is_identity", "long"),
            ("is_computed", "long"),
        ]),
        table
            .columns
            .iter()
            .map(|(name, kind)| {
                vec![
                    s(name),
                    s(kind),
                    CellValue::I64(-1),
                    CellValue::I64(0),
                    CellValue::I64(0),
                    CellValue::I64(1),
                    CellValue::I64(0),
                    CellValue::I64(0),
                ]
            })
            .collect(),
    ))
}

fn about_function(text: &str, function: &Function, db: &str) -> Option<Rows> {
    let schema = db.to_string();
    let object = function.name.clone();
    if text
        == asked(
            &MetadataQuery::ProcedureParameters {
                schema: schema.clone(),
                object: object.clone(),
            },
            db,
        )
    {
        return Some((
            columns(&[
                ("name", "string"),
                ("type_name", "string"),
                ("max_length", "long"),
                ("num_precision", "long"),
                ("num_scale", "long"),
                ("is_output", "long"),
                ("has_default_value", "long"),
            ]),
            function
                .parameters
                .split(',')
                .filter(|p| !p.trim().is_empty())
                .map(|p| {
                    let (name, rest) = p.split_once(':').unwrap_or((p, ""));
                    let (kind, default) = match rest.split_once('=') {
                        Some((kind, _)) => (kind, 1),
                        None => (rest, 0),
                    };
                    vec![
                        s(name.trim()),
                        s(kind.trim()),
                        CellValue::I64(-1),
                        CellValue::I64(0),
                        CellValue::I64(0),
                        CellValue::I64(0),
                        CellValue::I64(default),
                    ]
                })
                .collect(),
        ));
    }
    if text == asked(&MetadataQuery::ObjectDefinition { schema, object }, db) {
        let body = function.body.trim();
        let body = body
            .strip_prefix('{')
            .and_then(|b| b.strip_suffix('}'))
            .unwrap_or(body);
        return Some((
            columns(&[("definition", "string")]),
            vec![vec![s(format!(
                "let {} = ({}) {{\n{}\n}};",
                function.name,
                function.parameters,
                body.trim()
            ))]],
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn catalog() -> Catalog {
        Catalog::from_metadata(
            &json!({
                "workspaces": [{"id": "w", "name": "contoso"}],
                "tables": [
                    {"name": "AppRequests", "description": "It's requests",
                     "columns": [{"name": "TimeGenerated", "type": "datetime"}, {"name": "it's", "type": "string"}]},
                    {"name": "o'dd _CL", "columns": [{"name": "A", "type": "long"}]},
                    {"name": ""}
                ],
                "functions": [{"name": "slow", "parameters": "ms:long=5, app:string", "body": "AppRequests"}]
            }),
            "contoso",
        )
    }

    fn ask(query: MetadataQuery) -> Option<Rows> {
        let text = asked(&query, "contoso");
        fixed(&text, "contoso", "Log Analytics", "h")
            .or_else(|| {
                asks_databases(&text)
                    .then(|| databases(&text, &["contoso".to_string()]))
                    .flatten()
            })
            .or_else(|| answer(&text, &catalog()))
    }

    /// The main promise: every question the explorer asks has an answer, so
    /// none reaches a service that has no `.show` commands.
    #[test]
    fn every_catalog_question_is_answered() {
        let o = || "AppRequests".to_string();
        let d = || "contoso".to_string();
        for query in [
            MetadataQuery::ServerCapability,
            MetadataQuery::ServerPermissions,
            MetadataQuery::ServerConfiguration,
            MetadataQuery::ServerStatus,
            MetadataQuery::Databases,
            MetadataQuery::Schemas,
            MetadataQuery::SchemaObjectCounts,
            MetadataQuery::Tables { schema: None },
            MetadataQuery::Views { schema: None },
            MetadataQuery::ProgrammableObjects { schema: None },
            MetadataQuery::ObjectInventory { schema: None },
            MetadataQuery::ObjectComments {
                schema: None,
                table: None,
                search: None,
            },
            MetadataQuery::ObjectComments {
                schema: None,
                table: Some(o()),
                search: Some("it's".into()),
            },
            MetadataQuery::Columns {
                schema: d(),
                object: o(),
            },
            MetadataQuery::AllColumns,
            MetadataQuery::AllForeignKeys,
            MetadataQuery::AllPrimaryKeys,
            MetadataQuery::ProcedureParameters {
                schema: d(),
                object: "slow".into(),
            },
            MetadataQuery::Indexes {
                schema: d(),
                table: o(),
            },
            MetadataQuery::DependentViews {
                schema: d(),
                table: o(),
            },
            MetadataQuery::MaterializedViews { schema: None },
            MetadataQuery::ExternalTables { schema: None },
            MetadataQuery::TableGeneral {
                schema: d(),
                table: o(),
            },
            MetadataQuery::DatabaseGeneral { database: d() },
            MetadataQuery::DatabasePermissions { database: d() },
            MetadataQuery::ColumnGeneral {
                schema: d(),
                table: o(),
                column: "it's".into(),
            },
            MetadataQuery::ObjectGeneral {
                schema: d(),
                object: o(),
            },
            MetadataQuery::ObjectDefinition {
                schema: d(),
                object: o(),
            },
            MetadataQuery::ObjectDefinition {
                schema: d(),
                object: "slow".into(),
            },
        ] {
            let (columns, rows) = ask(query.clone()).unwrap_or_else(|| panic!("{query:?}"));
            assert!(!columns.is_empty(), "{query:?}");
            assert!(rows.iter().all(|r| r.len() == columns.len()), "{query:?}");
        }
    }

    #[test]
    fn answers_carry_the_schema() {
        let (_, rows) = ask(MetadataQuery::Tables { schema: None }).unwrap();
        assert_eq!(rows.len(), 2, "the nameless table is dropped");
        let (_, rows) = ask(MetadataQuery::Columns {
            schema: "contoso".into(),
            object: "o'dd _CL".into(),
        })
        .unwrap();
        assert_eq!(rows[0][..2], [s("A"), s("long")]);
        let (_, rows) = ask(MetadataQuery::ProcedureParameters {
            schema: "contoso".into(),
            object: "slow".into(),
        })
        .unwrap();
        assert_eq!(rows[0][..2], [s("ms"), s("long")]);
        assert_eq!(rows[0][6], CellValue::I64(1));
        assert_eq!(rows[1][6], CellValue::I64(0));
        let (_, rows) = ask(MetadataQuery::ObjectComments {
            schema: None,
            table: None,
            search: Some("IT'S".into()),
        })
        .unwrap();
        assert_eq!(rows.len(), 1);
    }

    #[test]
    fn a_query_is_never_mistaken_for_a_catalog_question() {
        for text in [
            "AppRequests | getschema",
            "['AppRequests'] | getschema | where ColumnName == 'x'",
            ".show tables | where TableName == 'AppRequests'",
            "datatable(a:string)['x']",
            "datatable(a:string)[] | union AppRequests | extend b = (1)[]",
            ".show capacity",
        ] {
            assert_eq!(fixed(text, "contoso", "", ""), None, "{text}");
            assert_eq!(answer(text, &catalog()), None, "{text}");
        }
    }

    #[test]
    fn reads_the_schema_as_json() {
        let document = json!({"Databases": {"contoso": {"Name": "contoso",
            "Tables": {
                "B": {"Name": "B", "OrderedColumns": [{"Name": "x", "Type": "System.Int64"}]},
                "A": {"Name": "A", "OrderedColumns": [{"Name": "t", "Type": "System.DateTime", "CslType": "datetime"}], "DocString": "doc"}
            },
            "Functions": {"f": {"InputParameters": [{"Name": "a", "CslType": "string"}], "Body": "{ A }"}}
        }}});
        let read = Catalog::from_schema_json(&document, "Contoso").unwrap();
        assert_eq!(read.tables[0].name, "A");
        assert_eq!(
            read.tables[1].columns,
            vec![("x".to_string(), "long".to_string())]
        );
        assert_eq!(read.functions[0].parameters, "a:string");
        assert_eq!(
            Catalog::from_schema_json(&json!({"error": 1}), "contoso"),
            None
        );
    }
}
