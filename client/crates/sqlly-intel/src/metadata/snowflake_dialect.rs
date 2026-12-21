//! Catalog requests for Snowflake.
//!
//! The only Snowflake catalog that answers without a running, billed
//! warehouse is the `SHOW` family, and the output of `SHOW` cannot be
//! filtered, joined or renamed without one. So this dialect does not return
//! SQL for the server. It returns a marker, `SHOW SQLLY CATALOG <what> …`,
//! which every read-only gate lets through as a `SHOW`; the Snowflake driver
//! recognises it ([`CatalogRequest::parse`]), runs the paged `SHOW` commands
//! it stands for and returns rows in the column order the shared metadata
//! parser reads by position ([`CatalogRequest::columns`]).
//!
//! Names travel exactly as the catalog gave them. Snowflake compares them
//! case-sensitively once quoted.

use crate::metadata::MetadataQuery;

const MARKER: &str = "SHOW SQLLY CATALOG ";

/// One catalog question the driver answers with `SHOW` commands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogRequest {
    Capability,
    Configuration,
    Databases,
    DatabaseGeneral {
        database: String,
    },
    Schemas,
    SchemaObjectCounts,
    Tables {
        schema: Option<String>,
    },
    Views {
        schema: Option<String>,
    },
    MaterializedViews {
        schema: Option<String>,
    },
    ExternalTables {
        schema: Option<String>,
    },
    DynamicTables {
        schema: Option<String>,
    },
    IcebergTables {
        schema: Option<String>,
    },
    Stages {
        schema: Option<String>,
    },
    Streams {
        schema: Option<String>,
    },
    Pipes {
        schema: Option<String>,
    },
    Routines {
        schema: Option<String>,
    },
    Inventory {
        schema: Option<String>,
    },
    Comments {
        schema: Option<String>,
        table: Option<String>,
        search: Option<String>,
    },
    Columns {
        schema: String,
        object: String,
    },
    AllColumns,
    ColumnGeneral {
        schema: String,
        table: String,
        column: String,
    },
    ColumnDefaults {
        schema: String,
        table: String,
    },
    ForeignKeys,
    PrimaryKeys,
    RoutineParameters {
        schema: String,
        object: String,
    },
    Constraints {
        schema: String,
        table: String,
    },
    Sequences {
        schema: Option<String>,
    },
    /// Tasks, the closest Snowflake has to scheduled events.
    Tasks {
        schema: Option<String>,
    },
    TableGeneral {
        schema: String,
        table: String,
    },
    ObjectGeneral {
        schema: String,
        object: String,
    },
    ObjectDefinition {
        schema: String,
        object: String,
    },
    /// Something Snowflake does not have, or does not report without a
    /// warehouse: no rows, in the shape the caller expects.
    Nothing {
        columns: String,
    },
}

fn optional(value: &Option<String>) -> Option<&str> {
    value.as_deref()
}

impl CatalogRequest {
    fn parts(&self) -> (&'static str, Vec<Option<&str>>) {
        match self {
            Self::Capability => ("capability", vec![]),
            Self::Configuration => ("configuration", vec![]),
            Self::Databases => ("databases", vec![]),
            Self::DatabaseGeneral { database } => ("database_general", vec![Some(database)]),
            Self::Schemas => ("schemas", vec![]),
            Self::SchemaObjectCounts => ("schema_object_counts", vec![]),
            Self::Tables { schema } => ("tables", vec![optional(schema)]),
            Self::Views { schema } => ("views", vec![optional(schema)]),
            Self::MaterializedViews { schema } => ("materialized_views", vec![optional(schema)]),
            Self::ExternalTables { schema } => ("external_tables", vec![optional(schema)]),
            Self::DynamicTables { schema } => ("dynamic_tables", vec![optional(schema)]),
            Self::IcebergTables { schema } => ("iceberg_tables", vec![optional(schema)]),
            Self::Stages { schema } => ("stages", vec![optional(schema)]),
            Self::Streams { schema } => ("streams", vec![optional(schema)]),
            Self::Pipes { schema } => ("pipes", vec![optional(schema)]),
            Self::Routines { schema } => ("routines", vec![optional(schema)]),
            Self::Inventory { schema } => ("inventory", vec![optional(schema)]),
            Self::Comments {
                schema,
                table,
                search,
            } => (
                "comments",
                vec![optional(schema), optional(table), optional(search)],
            ),
            Self::Columns { schema, object } => ("columns", vec![Some(schema), Some(object)]),
            Self::AllColumns => ("all_columns", vec![]),
            Self::ColumnGeneral {
                schema,
                table,
                column,
            } => (
                "column_general",
                vec![Some(schema), Some(table), Some(column)],
            ),
            Self::ColumnDefaults { schema, table } => {
                ("column_defaults", vec![Some(schema), Some(table)])
            }
            Self::ForeignKeys => ("foreign_keys", vec![]),
            Self::PrimaryKeys => ("primary_keys", vec![]),
            Self::RoutineParameters { schema, object } => {
                ("routine_parameters", vec![Some(schema), Some(object)])
            }
            Self::Constraints { schema, table } => ("constraints", vec![Some(schema), Some(table)]),
            Self::Sequences { schema } => ("sequences", vec![optional(schema)]),
            Self::Tasks { schema } => ("tasks", vec![optional(schema)]),
            Self::TableGeneral { schema, table } => {
                ("table_general", vec![Some(schema), Some(table)])
            }
            Self::ObjectGeneral { schema, object } => {
                ("object_general", vec![Some(schema), Some(object)])
            }
            Self::ObjectDefinition { schema, object } => {
                ("object_definition", vec![Some(schema), Some(object)])
            }
            Self::Nothing { columns } => ("nothing", vec![Some(columns)]),
        }
    }

    /// The marker text that stands for this request.
    pub fn to_text(&self) -> String {
        let (name, args) = self.parts();
        let mut out = format!("{MARKER}{name}");
        for arg in args {
            out.push(' ');
            match arg {
                Some(value) => out.push_str(&snowflake_string(value)),
                None => out.push_str("NULL"),
            }
        }
        out
    }

    /// The request a marker stands for; `None` for any other text, which is
    /// the user's own SQL.
    pub fn parse(text: &str) -> Option<Self> {
        let rest = text.trim().strip_prefix(MARKER)?;
        let (name, rest) = rest.split_once(' ').unwrap_or((rest, ""));
        let mut args = parse_args(rest)?.into_iter();
        let mut next = || args.next();
        let request = match name {
            "capability" => Self::Capability,
            "configuration" => Self::Configuration,
            "databases" => Self::Databases,
            "database_general" => Self::DatabaseGeneral { database: next()?? },
            "schemas" => Self::Schemas,
            "schema_object_counts" => Self::SchemaObjectCounts,
            "tables" => Self::Tables { schema: next()? },
            "views" => Self::Views { schema: next()? },
            "materialized_views" => Self::MaterializedViews { schema: next()? },
            "external_tables" => Self::ExternalTables { schema: next()? },
            "dynamic_tables" => Self::DynamicTables { schema: next()? },
            "iceberg_tables" => Self::IcebergTables { schema: next()? },
            "stages" => Self::Stages { schema: next()? },
            "streams" => Self::Streams { schema: next()? },
            "pipes" => Self::Pipes { schema: next()? },
            "routines" => Self::Routines { schema: next()? },
            "inventory" => Self::Inventory { schema: next()? },
            "comments" => Self::Comments {
                schema: next()?,
                table: next()?,
                search: next()?,
            },
            "columns" => Self::Columns {
                schema: next()??,
                object: next()??,
            },
            "all_columns" => Self::AllColumns,
            "column_general" => Self::ColumnGeneral {
                schema: next()??,
                table: next()??,
                column: next()??,
            },
            "column_defaults" => Self::ColumnDefaults {
                schema: next()??,
                table: next()??,
            },
            "foreign_keys" => Self::ForeignKeys,
            "primary_keys" => Self::PrimaryKeys,
            "routine_parameters" => Self::RoutineParameters {
                schema: next()??,
                object: next()??,
            },
            "constraints" => Self::Constraints {
                schema: next()??,
                table: next()??,
            },
            "sequences" => Self::Sequences { schema: next()? },
            "tasks" => Self::Tasks { schema: next()? },
            "table_general" => Self::TableGeneral {
                schema: next()??,
                table: next()??,
            },
            "object_general" => Self::ObjectGeneral {
                schema: next()??,
                object: next()??,
            },
            "object_definition" => Self::ObjectDefinition {
                schema: next()??,
                object: next()??,
            },
            "nothing" => Self::Nothing { columns: next()?? },
            _ => return None,
        };
        next().is_none().then_some(request)
    }

    /// The result columns, in the order the metadata parser reads them.
    pub fn columns(&self) -> Vec<&str> {
        let list = match self {
            Self::Capability => {
                "product_version,edition,engine_edition,product_level,product_update_level,machine_name,integrated_security_only"
            }
            Self::Configuration => "name,value,source,is_dynamic",
            Self::Databases => "name,state_desc,compatibility_level",
            Self::DatabaseGeneral { .. } => {
                "name,state_desc,collation_name,recovery_model,compatibility_level,create_date,size_mb,owner"
            }
            Self::Schemas => "name",
            Self::SchemaObjectCounts => "name,object_count",
            Self::Tables { .. } | Self::Views { .. } | Self::ExternalTables { .. } => {
                "schema_name,name,create_date,modify_date"
            }
            Self::DynamicTables { .. } => {
                "schema_name,name,create_date,target_lag,warehouse,scheduling_state,comment"
            }
            Self::IcebergTables { .. } => {
                "schema_name,name,create_date,catalog_name,external_volume_name,comment"
            }
            Self::Stages { .. } => "schema_name,name,create_date,type,url,comment",
            Self::Streams { .. } => {
                "schema_name,name,create_date,table_name,source_type,mode,stale,comment"
            }
            Self::Pipes { .. } => {
                "schema_name,name,create_date,definition,notification_channel,comment"
            }
            Self::MaterializedViews { .. } => "schema_name,name,is_populated",
            Self::Routines { .. } => "schema_name,name,type,create_date,modify_date",
            Self::Inventory { .. } => {
                "kind,schema_name,name,row_estimate,size_kb,create_date,modify_date,comment"
            }
            Self::Comments { .. } => "schema_name,table_name,column_name,comment",
            Self::Columns { .. } => {
                "name,type_name,max_length,num_precision,num_scale,is_nullable,is_identity,is_computed"
            }
            Self::AllColumns => {
                "schema_name,object_name,column_name,type_name,is_nullable,is_identity"
            }
            Self::ColumnGeneral { .. } => {
                "schema_name,table_name,name,ordinal,data_type,max_length,precision,scale,is_nullable,default_definition,is_identity,is_computed,collation_name"
            }
            Self::ColumnDefaults { .. } => "column_name,default_expr,constraint_name",
            Self::ForeignKeys => {
                "constraint_name,from_schema,from_table,from_column,to_schema,to_table,to_column"
            }
            Self::PrimaryKeys => "schema_name,table_name,column_name,key_ordinal",
            Self::RoutineParameters { .. } => {
                "name,type_name,max_length,num_precision,num_scale,is_output,has_default_value"
            }
            Self::Constraints { .. } => "name,type_desc",
            Self::Sequences { .. } => {
                "schema_name,name,data_type,start_value,increment,current_value"
            }
            Self::Tasks { .. } => "schema_name,name,status,event_type,interval_or_at,definition",
            Self::TableGeneral { .. } => "schema_name,name,create_date,modify_date,row_count",
            Self::ObjectGeneral { .. } => "schema_name,name,type_desc,create_date,modify_date",
            Self::ObjectDefinition { .. } => "definition",
            Self::Nothing { columns } => columns,
        };
        list.split(',').collect()
    }
}

/// `'…' NULL '…'` as values; `None` when the text is anything else.
fn parse_args(text: &str) -> Option<Vec<Option<String>>> {
    let mut out = Vec::new();
    let mut rest = text.trim_start();
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("NULL") {
            out.push(None);
            rest = after;
        } else {
            let body = rest.strip_prefix('\'')?;
            let mut value = String::new();
            let mut chars = body.char_indices();
            let end = loop {
                match chars.next()? {
                    (_, '\\') => value.push(chars.next()?.1),
                    (at, '\'') => {
                        if body[at + 1..].starts_with('\'') {
                            chars.next();
                            value.push('\'');
                        } else {
                            break at + 1;
                        }
                    }
                    (_, c) => value.push(c),
                }
            };
            out.push(Some(value));
            rest = &body[end..];
        }
        if !rest.is_empty() && !rest.starts_with(' ') {
            return None;
        }
        rest = rest.trim_start();
    }
    Some(out)
}

/// A Snowflake string literal. Both escape forms are live inside `'…'`.
pub fn snowflake_string(value: &str) -> String {
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "''"))
}

/// A quoted identifier, matched case-sensitively by the server.
pub fn snowflake_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// `SELECT GET_DDL(…)` for a script the user asked for. Not part of the
/// catalog: it is a `SELECT`, and whether one of those needs a warehouse is
/// not documented. `kind` is GET_DDL's own type name (`TABLE`, `VIEW`, …);
/// `signature` is a routine's argument type list, without parentheses.
pub fn get_ddl_sql(
    kind: &str,
    database: &str,
    schema: &str,
    name: &str,
    signature: Option<&str>,
) -> String {
    let mut target = format!(
        "{}.{}.{}",
        snowflake_ident(database),
        snowflake_ident(schema),
        snowflake_ident(name)
    );
    if let Some(signature) = signature {
        target.push_str(&format!("({signature})"));
    }
    format!(
        "SELECT GET_DDL({}, {}, TRUE)",
        snowflake_string(kind),
        snowflake_string(&target)
    )
}

fn nothing(columns: &str) -> CatalogRequest {
    CatalogRequest::Nothing {
        columns: columns.to_string(),
    }
}

/// The catalog request behind a metadata query.
pub fn catalog_request(query: &MetadataQuery) -> CatalogRequest {
    use CatalogRequest as R;
    const PERMISSIONS: &str = "permission_name,state_desc,class_desc";
    match query {
        MetadataQuery::ServerCapability => R::Capability,
        MetadataQuery::ServerPermissions => nothing(PERMISSIONS),
        MetadataQuery::ServerConfiguration => R::Configuration,
        MetadataQuery::ServerStatus => nothing("name,value,source"),
        MetadataQuery::Databases => R::Databases,
        MetadataQuery::Schemas => R::Schemas,
        MetadataQuery::SchemaObjectCounts => R::SchemaObjectCounts,
        MetadataQuery::Tables { schema } => R::Tables {
            schema: schema.clone(),
        },
        MetadataQuery::Views { schema } => R::Views {
            schema: schema.clone(),
        },
        MetadataQuery::ProgrammableObjects { schema } => R::Routines {
            schema: schema.clone(),
        },
        MetadataQuery::ObjectInventory { schema } => R::Inventory {
            schema: schema.clone(),
        },
        MetadataQuery::ObjectComments {
            schema,
            table,
            search,
        } => R::Comments {
            schema: schema.clone(),
            table: table.clone(),
            search: search.clone(),
        },
        MetadataQuery::Columns { schema, object } => R::Columns {
            schema: schema.clone(),
            object: object.clone(),
        },
        MetadataQuery::AllColumns => R::AllColumns,
        MetadataQuery::AllForeignKeys => R::ForeignKeys,
        MetadataQuery::AllPrimaryKeys => R::PrimaryKeys,
        MetadataQuery::ProcedureParameters { schema, object } => R::RoutineParameters {
            schema: schema.clone(),
            object: object.clone(),
        },
        // Only hybrid tables have indexes, and this listing has no place to
        // say that it covers those alone.
        MetadataQuery::Indexes { .. } => {
            nothing("name,type_desc,is_unique,is_primary_key,filter_definition,fill_factor")
        }
        MetadataQuery::Triggers { .. } => nothing("name,create_date,modify_date,is_disabled"),
        MetadataQuery::Statistics { .. } | MetadataQuery::StatisticGeneral { .. } => {
            nothing("name,auto_created,user_created,no_recompute,updated_at")
        }
        MetadataQuery::Constraints { schema, table } => R::Constraints {
            schema: schema.clone(),
            table: table.clone(),
        },
        MetadataQuery::Types { .. } | MetadataQuery::TypeDetail { .. } => {
            nothing("schema_name,name,base_type,max_length,num_precision,num_scale,is_nullable")
        }
        MetadataQuery::DatabaseTriggers { .. } => {
            nothing("schema_name,name,parent_name,is_disabled")
        }
        MetadataQuery::Sequences { schema } => R::Sequences {
            schema: schema.clone(),
        },
        MetadataQuery::Synonyms { .. } => nothing("schema_name,name,base_object_name"),
        MetadataQuery::Extensions => nothing("name,version,schema_name,description"),
        MetadataQuery::AvailableExtensions => nothing("name,version,description,installed"),
        MetadataQuery::Events { schema } => R::Tasks {
            schema: schema.clone(),
        },
        MetadataQuery::MaterializedViews { schema } => R::MaterializedViews {
            schema: schema.clone(),
        },
        MetadataQuery::Packages { .. } => nothing("schema_name,name,create_date,modify_date"),
        MetadataQuery::ExternalTables { schema } => R::ExternalTables {
            schema: schema.clone(),
        },
        MetadataQuery::ExternalTableDefinition { .. } => nothing(
            "location,data_source,file_format,reject_type,reject_value,reject_sample_value,rejected_row_location,distribution,sharding_column,remote_schema_name,remote_object_name",
        ),
        MetadataQuery::PackageDefinition { .. }
        | MetadataQuery::TriggerDefinition { .. }
        | MetadataQuery::ConstraintDefinition { .. } => nothing("definition"),
        MetadataQuery::TableGeneral { schema, table } => R::TableGeneral {
            schema: schema.clone(),
            table: table.clone(),
        },
        MetadataQuery::DatabaseGeneral { database } => R::DatabaseGeneral {
            database: database.clone(),
        },
        MetadataQuery::DatabaseFiles { .. } => {
            nothing("logical_name,type_desc,physical_name,size_mb,max_size_mb,growth")
        }
        MetadataQuery::DatabasePermissions { .. } | MetadataQuery::ObjectPermissions { .. } => {
            nothing(PERMISSIONS)
        }
        MetadataQuery::ColumnGeneral {
            schema,
            table,
            column,
        } => R::ColumnGeneral {
            schema: schema.clone(),
            table: table.clone(),
            column: column.clone(),
        },
        MetadataQuery::ObjectGeneral { schema, object } => R::ObjectGeneral {
            schema: schema.clone(),
            object: object.clone(),
        },
        MetadataQuery::IndexGeneral { .. } => nothing(
            "name,type_desc,is_unique,is_primary_key,is_disabled,filter_definition,fill_factor",
        ),
        MetadataQuery::IndexColumns { .. } => {
            nothing("name,key_ordinal,is_descending_key,is_included_column")
        }
        MetadataQuery::ColumnDefaults { schema, table } => R::ColumnDefaults {
            schema: schema.clone(),
            table: table.clone(),
        },
        MetadataQuery::TableIndexColumns { .. } => {
            nothing("index_name,column_name,ordinal,is_included,is_descending")
        }
        // Dependencies are only in views that need a warehouse.
        MetadataQuery::DependentViews { .. } => {
            nothing("schema_name,name,is_materialized,definition")
        }
        MetadataQuery::StatisticColumns { .. } => nothing("name"),
        MetadataQuery::ObjectDefinition { schema, object } => R::ObjectDefinition {
            schema: schema.clone(),
            object: object.clone(),
        },
    }
}

pub(crate) fn snowflake_sql(query: &MetadataQuery) -> String {
    catalog_request(query).to_text()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_request_survives_the_marker() {
        let awkward = "a 'b' \\ \"c\"\nNULL é".to_string();
        let name = || awkward.clone();
        for request in [
            CatalogRequest::Capability,
            CatalogRequest::Databases,
            CatalogRequest::Tables { schema: None },
            CatalogRequest::Tables {
                schema: Some(name()),
            },
            CatalogRequest::DynamicTables { schema: None },
            CatalogRequest::DynamicTables {
                schema: Some(name()),
            },
            CatalogRequest::IcebergTables {
                schema: Some(name()),
            },
            CatalogRequest::Stages {
                schema: Some(name()),
            },
            CatalogRequest::Streams { schema: None },
            CatalogRequest::Pipes {
                schema: Some(name()),
            },
            CatalogRequest::Comments {
                schema: Some(name()),
                table: None,
                search: Some("\\".into()),
            },
            CatalogRequest::ColumnGeneral {
                schema: name(),
                table: String::new(),
                column: name(),
            },
            nothing("a,b"),
        ] {
            let text = request.to_text();
            assert_eq!(CatalogRequest::parse(&text), Some(request), "{text}");
        }
    }

    #[test]
    fn the_users_own_sql_is_never_taken_for_a_marker() {
        for text in [
            "SHOW TABLES",
            "show sqlly catalog databases",
            "SHOW SQLLY CATALOG",
            "SHOW SQLLY CATALOG unheard_of",
            "SHOW SQLLY CATALOG tables",
            "SHOW SQLLY CATALOG tables 'a' 'b'",
            "SHOW SQLLY CATALOG tables 'a'; DROP TABLE t",
            "SHOW SQLLY CATALOG tables 'a",
            "SHOW SQLLY CATALOG columns NULL 'a'",
            "SHOW SQLLY CATALOG databases ->> SELECT 1",
        ] {
            assert_eq!(CatalogRequest::parse(text), None, "{text}");
        }
    }

    #[test]
    fn rows_keep_the_positions_the_metadata_parser_reads() {
        let columns = |query: &MetadataQuery| {
            catalog_request(query)
                .columns()
                .into_iter()
                .map(str::to_string)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            columns(&MetadataQuery::Columns {
                schema: "S".into(),
                object: "T".into()
            }),
            [
                "name",
                "type_name",
                "max_length",
                "num_precision",
                "num_scale",
                "is_nullable",
                "is_identity",
                "is_computed"
            ]
        );
        assert_eq!(
            columns(&MetadataQuery::AllForeignKeys),
            [
                "constraint_name",
                "from_schema",
                "from_table",
                "from_column",
                "to_schema",
                "to_table",
                "to_column"
            ]
        );
        assert_eq!(
            columns(&MetadataQuery::Indexes {
                schema: "S".into(),
                table: "T".into()
            })
            .len(),
            6
        );
    }

    #[test]
    fn literals_and_names_are_escaped() {
        assert_eq!(snowflake_string(r"a\'b"), r"'a\\''b'");
        assert_eq!(snowflake_ident("a\"b"), "\"a\"\"b\"");
        assert_eq!(
            get_ddl_sql("PROCEDURE", "D", "S", "P", Some("NUMBER, VARCHAR")),
            "SELECT GET_DDL('PROCEDURE', '\"D\".\"S\".\"P\"(NUMBER, VARCHAR)', TRUE)"
        );
        for (kind, expected_kind) in [
            ("TABLE", "TABLE"),
            ("VIEW", "VIEW"),
            ("DYNAMIC_TABLE", "DYNAMIC_TABLE"),
            ("TASK", "TASK"),
            ("STREAM", "STREAM"),
            ("STAGE", "STAGE"),
            ("PIPE", "PIPE"),
        ] {
            assert_eq!(
                get_ddl_sql(kind, "DB", "PUBLIC", "OBJ", None),
                format!("SELECT GET_DDL('{expected_kind}', '\"DB\".\"PUBLIC\".\"OBJ\"', TRUE)")
            );
        }
        assert_eq!(
            get_ddl_sql("FUNCTION", "DB", "S", "FN", Some("")),
            "SELECT GET_DDL('FUNCTION', '\"DB\".\"S\".\"FN\"()', TRUE)"
        );
    }
}
