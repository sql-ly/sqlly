//! Catalog requests for Databricks SQL.
//!
//! `INFORMATION_SCHEMA`, `SHOW` and `DESCRIBE` all need a running warehouse,
//! so browsing with them would start, and bill, a stopped one. The Unity
//! Catalog REST API answers the same questions without any compute. So no
//! catalog query here is real catalog SQL: each [`MetadataQuery`] becomes a
//! [`CatalogRequest`], carried as a tagged constant `SELECT`
//! (`/* sqlly:databricks-catalog */ SELECT '…'`) that passes every read-only
//! gate unchanged. The driver recognises the tag, answers from REST and never
//! submits a statement for it.
//!
//! The catalog is the database level and the schema is the schema level.
//! [`CatalogRequest::columns`] is the one statement of each answer's shape:
//! the metadata service reads rows by position.

use serde::{Deserialize, Serialize};

use crate::metadata::MetadataQuery;

/// Marks catalog text the Databricks driver answers itself.
pub const CATALOG_TAG: &str = "/* sqlly:databricks-catalog */ SELECT '";

/// What the driver is asked to look up in the connection's catalog.
/// `schema: None` means every schema.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CatalogRequest {
    ServerCapability,
    /// The connection's SQL warehouse: state, size, scaling.
    WarehouseStatus,
    Catalogs,
    Schemas,
    SchemaCounts,
    Tables {
        schema: Option<String>,
    },
    Views {
        schema: Option<String>,
    },
    MaterializedViews {
        schema: Option<String>,
    },
    Functions {
        schema: Option<String>,
    },
    Volumes {
        schema: Option<String>,
    },
    Models {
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
        table: String,
    },
    AllColumns,
    AllForeignKeys,
    AllPrimaryKeys,
    FunctionParameters {
        schema: String,
        function: String,
    },
    DependentViews {
        schema: String,
        table: String,
    },
    Constraints {
        schema: String,
        table: String,
    },
    ConstraintDefinition {
        schema: String,
        table: String,
        name: String,
    },
    TableGeneral {
        schema: String,
        table: String,
    },
    CatalogGeneral {
        catalog: String,
    },
    ColumnGeneral {
        schema: String,
        table: String,
        column: String,
    },
    ObjectGeneral {
        schema: String,
        object: String,
    },
    ColumnDefaults {
        schema: String,
        table: String,
    },
    Definition {
        schema: String,
        object: String,
    },
    /// A concept Databricks does not have, or that REST does not report: no
    /// rows, with the expected columns.
    Empty {
        columns: Vec<String>,
    },
}

const DATED: &[&str] = &["schema_name", "name", "create_date", "modify_date"];
const SETTINGS: &[&str] = &["name", "value", "source"];
const PERMISSIONS: &[&str] = &["permission_name", "state_desc", "class_desc"];
const TYPES: &[&str] = &[
    "schema_name",
    "name",
    "base_type",
    "max_length",
    "num_precision",
    "num_scale",
    "is_nullable",
];
const STATISTICS: &[&str] = &[
    "name",
    "auto_created",
    "user_created",
    "no_recompute",
    "updated_at",
];

impl CatalogRequest {
    /// The answer's column names, in order.
    pub fn columns(&self) -> Vec<String> {
        let names: &[&str] = match self {
            Self::ServerCapability => &[
                "product_version",
                "edition",
                "engine_edition",
                "product_level",
                "product_update_level",
                "machine_name",
                "integrated_security_only",
            ],
            Self::WarehouseStatus => SETTINGS,
            Self::Catalogs => &["name", "state_desc", "compatibility_level"],
            Self::Schemas => &["name"],
            Self::SchemaCounts => &["name", "object_count"],
            Self::Tables { .. } | Self::Views { .. } => DATED,
            Self::MaterializedViews { .. } => &["schema_name", "name", "is_populated"],
            Self::Functions { .. } => {
                &["schema_name", "name", "type", "create_date", "modify_date"]
            }
            Self::Volumes { .. } => &[
                "schema_name",
                "name",
                "volume_type",
                "storage_location",
                "create_date",
                "modify_date",
                "comment",
            ],
            Self::Models { .. } => &[
                "schema_name",
                "name",
                "create_date",
                "modify_date",
                "comment",
            ],
            Self::Inventory { .. } => &[
                "kind",
                "schema_name",
                "name",
                "row_estimate",
                "size_kb",
                "create_date",
                "modify_date",
                "comment",
            ],
            Self::Comments { .. } => &["schema_name", "table_name", "column_name", "comment"],
            Self::Columns { .. } => &[
                "name",
                "type_name",
                "max_length",
                "num_precision",
                "num_scale",
                "is_nullable",
                "is_identity",
                "is_computed",
                "is_identity_always",
            ],
            Self::AllColumns => &[
                "schema_name",
                "object_name",
                "column_name",
                "type_name",
                "is_nullable",
                "is_identity",
            ],
            Self::AllForeignKeys => &[
                "constraint_name",
                "from_schema",
                "from_table",
                "from_column",
                "to_schema",
                "to_table",
                "to_column",
            ],
            Self::AllPrimaryKeys => &["schema_name", "table_name", "column_name", "key_ordinal"],
            Self::FunctionParameters { .. } => &[
                "name",
                "type_name",
                "max_length",
                "num_precision",
                "num_scale",
                "is_output",
                "has_default_value",
            ],
            Self::DependentViews { .. } => {
                &["schema_name", "name", "is_materialized", "definition"]
            }
            Self::Constraints { .. } => &["name", "type_desc"],
            Self::ConstraintDefinition { .. } | Self::Definition { .. } => &["definition"],
            Self::TableGeneral { .. } => &[
                "schema_name",
                "name",
                "create_date",
                "modify_date",
                "row_count",
            ],
            Self::CatalogGeneral { .. } => &[
                "name",
                "state_desc",
                "collation_name",
                "recovery_model",
                "compatibility_level",
                "create_date",
                "size_mb",
                "owner",
            ],
            Self::ColumnGeneral { .. } => &[
                "schema_name",
                "table_name",
                "name",
                "ordinal",
                "data_type",
                "max_length",
                "precision",
                "scale",
                "is_nullable",
                "default_definition",
                "is_identity",
                "is_computed",
                "collation_name",
            ],
            Self::ObjectGeneral { .. } => &[
                "schema_name",
                "name",
                "type_desc",
                "create_date",
                "modify_date",
            ],
            Self::ColumnDefaults { .. } => &["column_name", "default_expr", "constraint_name"],
            Self::Empty { columns } => return columns.clone(),
        };
        names.iter().map(|name| name.to_string()).collect()
    }

    /// The text sent through the query path.
    pub fn to_text(&self) -> String {
        let json = serde_json::to_string(self).unwrap_or_default();
        let mut text = String::from(CATALOG_TAG);
        // A quote, a backslash or a dollar sign could move the literal's end
        // under some reading, so none reaches the text.
        for c in json.chars() {
            match c {
                '%' => text.push_str("%25"),
                '\'' => text.push_str("%27"),
                '\\' => text.push_str("%5C"),
                '`' => text.push_str("%60"),
                '$' => text.push_str("%24"),
                _ => text.push(c),
            }
        }
        text.push('\'');
        text
    }

    /// The request in `text`, or `None` when the text is ordinary SQL.
    pub fn parse(text: &str) -> Option<Self> {
        let body = text.trim().strip_prefix(CATALOG_TAG)?.strip_suffix('\'')?;
        if body.contains('\'') {
            return None;
        }
        let json = body
            .replace("%27", "'")
            .replace("%5C", "\\")
            .replace("%60", "`")
            .replace("%24", "$")
            .replace("%25", "%");
        serde_json::from_str(&json).ok()
    }
}

fn empty(columns: &[&str]) -> CatalogRequest {
    CatalogRequest::Empty {
        columns: columns.iter().map(|c| c.to_string()).collect(),
    }
}

/// The catalog text for `query`.
pub(crate) fn databricks_sql(query: &MetadataQuery) -> String {
    databricks_request(query).to_text()
}

/// The catalog request for `query`. No wildcard arm: a new [`MetadataQuery`]
/// must be answered here on purpose.
pub fn databricks_request(query: &MetadataQuery) -> CatalogRequest {
    match query {
        MetadataQuery::ServerCapability => CatalogRequest::ServerCapability,
        MetadataQuery::ServerPermissions => empty(PERMISSIONS),
        MetadataQuery::ServerConfiguration => empty(&["name", "value", "source", "is_dynamic"]),
        MetadataQuery::ServerStatus => CatalogRequest::WarehouseStatus,
        MetadataQuery::Databases => CatalogRequest::Catalogs,
        MetadataQuery::Schemas => CatalogRequest::Schemas,
        MetadataQuery::SchemaObjectCounts => CatalogRequest::SchemaCounts,
        MetadataQuery::Tables { schema } => CatalogRequest::Tables {
            schema: schema.clone(),
        },
        MetadataQuery::Views { schema } => CatalogRequest::Views {
            schema: schema.clone(),
        },
        MetadataQuery::ProgrammableObjects { schema } => CatalogRequest::Functions {
            schema: schema.clone(),
        },
        MetadataQuery::ObjectInventory { schema } => CatalogRequest::Inventory {
            schema: schema.clone(),
        },
        MetadataQuery::ObjectComments {
            schema,
            table,
            search,
        } => CatalogRequest::Comments {
            schema: schema.clone(),
            table: table.clone(),
            search: search.clone(),
        },
        MetadataQuery::Columns { schema, object } => CatalogRequest::Columns {
            schema: schema.clone(),
            table: object.clone(),
        },
        MetadataQuery::AllColumns => CatalogRequest::AllColumns,
        MetadataQuery::AllForeignKeys => CatalogRequest::AllForeignKeys,
        MetadataQuery::AllPrimaryKeys => CatalogRequest::AllPrimaryKeys,
        MetadataQuery::ProcedureParameters { schema, object } => {
            CatalogRequest::FunctionParameters {
                schema: schema.clone(),
                function: object.clone(),
            }
        }
        MetadataQuery::Indexes { .. } => empty(&[
            "name",
            "type_desc",
            "is_unique",
            "is_primary_key",
            "filter_definition",
            "fill_factor",
        ]),
        MetadataQuery::Triggers { .. } => {
            empty(&["name", "create_date", "modify_date", "is_disabled"])
        }
        MetadataQuery::Statistics { .. } | MetadataQuery::StatisticGeneral { .. } => {
            empty(STATISTICS)
        }
        MetadataQuery::StatisticColumns { .. } => empty(&["name"]),
        MetadataQuery::Constraints { schema, table } => CatalogRequest::Constraints {
            schema: schema.clone(),
            table: table.clone(),
        },
        MetadataQuery::Types { .. } | MetadataQuery::TypeDetail { .. } => empty(TYPES),
        MetadataQuery::DatabaseTriggers { .. } => {
            empty(&["schema_name", "name", "parent_name", "is_disabled"])
        }
        MetadataQuery::Sequences { .. } => empty(&[
            "schema_name",
            "name",
            "data_type",
            "start_value",
            "increment",
            "current_value",
        ]),
        MetadataQuery::Synonyms { .. } => empty(&["schema_name", "name", "base_object_name"]),
        MetadataQuery::Extensions => empty(&["name", "version", "schema_name", "description"]),
        MetadataQuery::AvailableExtensions => {
            empty(&["name", "version", "description", "installed"])
        }
        MetadataQuery::Events { .. } => empty(&[
            "schema_name",
            "name",
            "status",
            "event_type",
            "interval_or_at",
            "definition",
        ]),
        MetadataQuery::MaterializedViews { schema } => CatalogRequest::MaterializedViews {
            schema: schema.clone(),
        },
        MetadataQuery::Packages { .. } => empty(DATED),
        MetadataQuery::PackageDefinition { .. } | MetadataQuery::TriggerDefinition { .. } => {
            empty(&["definition"])
        }
        // An external Delta table reads and writes like any other, so it is
        // listed with the tables.
        MetadataQuery::ExternalTables { .. } => empty(DATED),
        MetadataQuery::ExternalTableDefinition { .. } => empty(&[
            "location",
            "data_source",
            "file_format",
            "reject_type",
            "reject_value",
            "reject_sample_value",
            "rejected_row_location",
            "distribution",
            "sharding_column",
            "remote_schema_name",
            "remote_object_name",
        ]),
        MetadataQuery::ConstraintDefinition {
            schema,
            table,
            name,
        } => CatalogRequest::ConstraintDefinition {
            schema: schema.clone(),
            table: table.clone(),
            name: name.clone(),
        },
        MetadataQuery::TableGeneral { schema, table } => CatalogRequest::TableGeneral {
            schema: schema.clone(),
            table: table.clone(),
        },
        MetadataQuery::DatabaseGeneral { database } => CatalogRequest::CatalogGeneral {
            catalog: database.clone(),
        },
        MetadataQuery::DatabaseFiles { .. } => empty(&[
            "logical_name",
            "type_desc",
            "physical_name",
            "size_mb",
            "max_size_mb",
            "growth",
        ]),
        MetadataQuery::DatabasePermissions { .. } | MetadataQuery::ObjectPermissions { .. } => {
            empty(PERMISSIONS)
        }
        MetadataQuery::ColumnGeneral {
            schema,
            table,
            column,
        } => CatalogRequest::ColumnGeneral {
            schema: schema.clone(),
            table: table.clone(),
            column: column.clone(),
        },
        MetadataQuery::ObjectGeneral { schema, object } => CatalogRequest::ObjectGeneral {
            schema: schema.clone(),
            object: object.clone(),
        },
        MetadataQuery::IndexGeneral { .. } => empty(&[
            "name",
            "type_desc",
            "is_unique",
            "is_primary_key",
            "is_disabled",
            "filter_definition",
            "fill_factor",
        ]),
        MetadataQuery::IndexColumns { .. } => empty(&[
            "name",
            "key_ordinal",
            "is_descending_key",
            "is_included_column",
        ]),
        MetadataQuery::ColumnDefaults { schema, table } => CatalogRequest::ColumnDefaults {
            schema: schema.clone(),
            table: table.clone(),
        },
        MetadataQuery::TableIndexColumns { .. } => empty(&[
            "index_name",
            "column_name",
            "ordinal",
            "is_included",
            "is_descending",
            "is_expression",
            "has_options",
        ]),
        MetadataQuery::DependentViews { schema, table } => CatalogRequest::DependentViews {
            schema: schema.clone(),
            table: table.clone(),
        },
        MetadataQuery::ObjectDefinition { schema, object } => CatalogRequest::Definition {
            schema: schema.clone(),
            object: object.clone(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_request_survives_the_text_form() {
        let hostile = "o'r\\d`e%27r$$s\n\"é".to_string();
        for request in [
            CatalogRequest::Catalogs,
            CatalogRequest::Tables { schema: None },
            CatalogRequest::Columns {
                schema: hostile.clone(),
                table: hostile.clone(),
            },
            CatalogRequest::Comments {
                schema: Some(hostile.clone()),
                table: None,
                search: Some("%".to_string()),
            },
            CatalogRequest::Volumes {
                schema: Some(hostile.clone()),
            },
            CatalogRequest::Models { schema: None },
            empty(&["a", "b"]),
        ] {
            let text = request.to_text();
            assert_eq!(text.matches('\'').count(), 2, "{text}");
            assert!(!text.contains(['\\', '`', '$', '\n']), "{text}");
            assert_eq!(CatalogRequest::parse(&text), Some(request));
        }
    }

    #[test]
    fn ordinary_sql_is_not_a_catalog_request() {
        for text in [
            "SELECT 1",
            "/* sqlly:databricks-catalog */ SELECT 'x'",
            "/* sqlly:databricks-catalog */ SELECT '{\"kind\":\"catalogs\"}'; DROP TABLE t --'",
        ] {
            assert_eq!(CatalogRequest::parse(text), None, "{text}");
        }
    }

    #[test]
    fn the_catalog_is_the_database_level() {
        assert_eq!(
            databricks_request(&MetadataQuery::Databases),
            CatalogRequest::Catalogs
        );
        // The shared eight-cell row, then whether an identity column rejects
        // values.
        let columns = databricks_request(&MetadataQuery::Columns {
            schema: "s".into(),
            object: "t".into(),
        })
        .columns();
        assert_eq!(columns.len(), 9);
        assert_eq!(
            columns[6..],
            ["is_identity", "is_computed", "is_identity_always"]
        );
    }

    #[test]
    fn volumes_and_models_declare_expected_columns() {
        assert_eq!(
            CatalogRequest::Volumes { schema: None }.columns(),
            vec![
                "schema_name",
                "name",
                "volume_type",
                "storage_location",
                "create_date",
                "modify_date",
                "comment"
            ]
        );
        assert_eq!(
            CatalogRequest::Models { schema: None }.columns(),
            vec![
                "schema_name",
                "name",
                "create_date",
                "modify_date",
                "comment"
            ]
        );
    }
}
