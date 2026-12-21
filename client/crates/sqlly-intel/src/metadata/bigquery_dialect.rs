//! Catalog requests for BigQuery.
//!
//! BigQuery bills every `INFORMATION_SCHEMA` query at least 10 MB on demand
//! and never caches it, while its list and get REST calls are free. So no
//! catalog query here is real catalog SQL. Each [`MetadataQuery`] becomes a
//! [`CatalogRequest`], carried as a tagged constant `SELECT`
//! (`/* sqlly:bigquery-catalog */ SELECT '…'`) that passes every read-only
//! gate unchanged; the driver recognises the tag, answers from REST and never
//! submits a job for it. If the text ever reached the server by mistake it
//! would return its own request and scan nothing.
//!
//! The project is the database level and the dataset the schema level.
//! [`CatalogRequest::columns`] is the one statement of each answer's shape:
//! the metadata service reads rows by position.

use serde::{Deserialize, Serialize};

use crate::metadata::MetadataQuery;

/// Marks catalog text the BigQuery driver answers itself.
pub const CATALOG_TAG: &str = "/* sqlly:bigquery-catalog */ SELECT '";

/// What the driver is asked to look up. `dataset: None` means every dataset
/// of the connection's project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CatalogRequest {
    ServerCapability,
    Projects,
    Datasets,
    DatasetLocations,
    DatasetGeneral {
        dataset: String,
    },
    DatasetCounts,
    Tables {
        dataset: Option<String>,
    },
    Views {
        dataset: Option<String>,
    },
    MaterializedViews {
        dataset: Option<String>,
    },
    ExternalTables {
        dataset: Option<String>,
    },
    Routines {
        dataset: Option<String>,
    },
    Models {
        dataset: Option<String>,
    },
    Inventory {
        dataset: Option<String>,
    },
    Comments {
        dataset: Option<String>,
        table: Option<String>,
        search: Option<String>,
    },
    Columns {
        dataset: String,
        table: String,
    },
    AllColumns,
    AllForeignKeys,
    AllPrimaryKeys,
    RoutineParameters {
        dataset: String,
        routine: String,
    },
    DependentViews {
        dataset: String,
        table: String,
    },
    Constraints {
        dataset: String,
        table: String,
    },
    ConstraintDefinition {
        dataset: String,
        table: String,
        name: String,
    },
    ExternalTableDefinition {
        dataset: String,
        table: String,
    },
    TableGeneral {
        dataset: String,
        table: String,
    },
    ProjectGeneral {
        project: String,
    },
    ColumnGeneral {
        dataset: String,
        table: String,
        column: String,
    },
    ObjectGeneral {
        dataset: String,
        object: String,
    },
    ColumnDefaults {
        dataset: String,
        table: String,
    },
    Definition {
        dataset: String,
        object: String,
    },
    /// A concept BigQuery does not have, or that no free API reports: no
    /// rows, with the expected columns.
    Empty {
        columns: Vec<String>,
    },
}

const DATED: &[&str] = &["schema_name", "name", "create_date", "modify_date"];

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
            Self::Projects => &["name", "state_desc", "compatibility_level"],
            Self::Datasets => &["name"],
            Self::DatasetLocations => &["name", "location"],
            Self::DatasetGeneral { .. } => &[
                "name",
                "location",
                "description",
                "create_date",
                "modify_date",
                "default_table_expiration_ms",
                "default_partition_expiration_ms",
            ],
            Self::DatasetCounts => &["name", "object_count"],
            Self::Tables { .. } | Self::Views { .. } | Self::ExternalTables { .. } => DATED,
            Self::MaterializedViews { .. } => &["schema_name", "name", "is_populated"],
            Self::Routines { .. } => &["schema_name", "name", "type", "create_date", "modify_date"],
            Self::Models { .. } => &[
                "schema_name",
                "name",
                "model_type",
                "create_date",
                "modify_date",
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
            Self::RoutineParameters { .. } => &[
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
            Self::ExternalTableDefinition { .. } => &[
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
            ],
            Self::TableGeneral { .. } => &[
                "schema_name",
                "name",
                "create_date",
                "modify_date",
                "row_count",
                "table_type",
                "location",
                "partitioning",
                "clustering",
                "require_partition_filter",
                "num_bytes",
                "num_active_logical_bytes",
                "num_long_term_logical_bytes",
                "num_active_physical_bytes",
                "num_long_term_physical_bytes",
            ],
            Self::ProjectGeneral { .. } => &[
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
        // Quotes and backslashes would move the literal's end under some
        // engine's reading; percent-encoding keeps it one literal under all.
        for c in json.chars() {
            match c {
                '%' => text.push_str("%25"),
                '\'' => text.push_str("%27"),
                '\\' => text.push_str("%5C"),
                '`' => text.push_str("%60"),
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
            .replace("%25", "%");
        serde_json::from_str(&json).ok()
    }
}

fn empty(columns: &[&str]) -> CatalogRequest {
    CatalogRequest::Empty {
        columns: columns.iter().map(|c| c.to_string()).collect(),
    }
}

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

/// The catalog request for `query`. No wildcard arm: a new [`MetadataQuery`]
/// must be answered here on purpose.
pub fn bigquery_request(query: &MetadataQuery) -> CatalogRequest {
    match query {
        MetadataQuery::ServerCapability => CatalogRequest::ServerCapability,
        MetadataQuery::ServerPermissions => empty(PERMISSIONS),
        MetadataQuery::ServerConfiguration => empty(&["name", "value", "source", "is_dynamic"]),
        MetadataQuery::ServerStatus => empty(&["name", "value", "source"]),
        MetadataQuery::Databases => CatalogRequest::Projects,
        MetadataQuery::Schemas => CatalogRequest::Datasets,
        MetadataQuery::SchemaObjectCounts => CatalogRequest::DatasetCounts,
        MetadataQuery::Tables { schema } => CatalogRequest::Tables {
            dataset: schema.clone(),
        },
        MetadataQuery::Views { schema } => CatalogRequest::Views {
            dataset: schema.clone(),
        },
        MetadataQuery::ProgrammableObjects { schema } => CatalogRequest::Routines {
            dataset: schema.clone(),
        },
        MetadataQuery::ObjectInventory { schema } => CatalogRequest::Inventory {
            dataset: schema.clone(),
        },
        MetadataQuery::ObjectComments {
            schema,
            table,
            search,
        } => CatalogRequest::Comments {
            dataset: schema.clone(),
            table: table.clone(),
            search: search.clone(),
        },
        MetadataQuery::Columns { schema, object } => CatalogRequest::Columns {
            dataset: schema.clone(),
            table: object.clone(),
        },
        MetadataQuery::AllColumns => CatalogRequest::AllColumns,
        MetadataQuery::AllForeignKeys => CatalogRequest::AllForeignKeys,
        MetadataQuery::AllPrimaryKeys => CatalogRequest::AllPrimaryKeys,
        MetadataQuery::ProcedureParameters { schema, object } => {
            CatalogRequest::RoutineParameters {
                dataset: schema.clone(),
                routine: object.clone(),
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
        MetadataQuery::Constraints { schema, table } => CatalogRequest::Constraints {
            dataset: schema.clone(),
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
            dataset: schema.clone(),
        },
        MetadataQuery::Packages { .. } => empty(DATED),
        MetadataQuery::PackageDefinition { .. } | MetadataQuery::TriggerDefinition { .. } => {
            empty(&["definition"])
        }
        MetadataQuery::ExternalTables { schema } => CatalogRequest::ExternalTables {
            dataset: schema.clone(),
        },
        MetadataQuery::ExternalTableDefinition { schema, table } => {
            CatalogRequest::ExternalTableDefinition {
                dataset: schema.clone(),
                table: table.clone(),
            }
        }
        MetadataQuery::ConstraintDefinition {
            schema,
            table,
            name,
        } => CatalogRequest::ConstraintDefinition {
            dataset: schema.clone(),
            table: table.clone(),
            name: name.clone(),
        },
        MetadataQuery::TableGeneral { schema, table } => CatalogRequest::TableGeneral {
            dataset: schema.clone(),
            table: table.clone(),
        },
        MetadataQuery::DatabaseGeneral { database } => CatalogRequest::ProjectGeneral {
            project: database.clone(),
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
            dataset: schema.clone(),
            table: table.clone(),
            column: column.clone(),
        },
        MetadataQuery::ObjectGeneral { schema, object } => CatalogRequest::ObjectGeneral {
            dataset: schema.clone(),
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
            dataset: schema.clone(),
            table: table.clone(),
        },
        MetadataQuery::TableIndexColumns { .. } => empty(&[
            "index_name",
            "column_name",
            "ordinal",
            "is_included",
            "is_descending",
        ]),
        MetadataQuery::DependentViews { schema, table } => CatalogRequest::DependentViews {
            dataset: schema.clone(),
            table: table.clone(),
        },
        MetadataQuery::StatisticColumns { .. } => empty(&["name"]),
        MetadataQuery::ObjectDefinition { schema, object } => CatalogRequest::Definition {
            dataset: schema.clone(),
            object: object.clone(),
        },
    }
}

/// The catalog text for `query`.
pub fn bigquery_sql(query: &MetadataQuery) -> String {
    bigquery_request(query).to_text()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hostile_names_survive_the_round_trip_as_one_literal() {
        for name in [
            "o'brien",
            "a\\'; DROP TABLE x; --",
            "100%27",
            "back`tick",
            "line\nbreak",
            "日本",
        ] {
            let request = bigquery_request(&MetadataQuery::Columns {
                schema: "d".into(),
                object: name.into(),
            });
            let text = request.to_text();
            assert_eq!(text.matches('\'').count(), 2, "{text}");
            assert!(!text.contains('\\') && !text.contains('\n'), "{text}");
            assert_eq!(CatalogRequest::parse(&text), Some(request));
        }
    }

    #[test]
    fn ordinary_sql_is_never_taken_for_a_catalog_request() {
        for sql in [
            "SELECT 1",
            "/* sqlly:bigquery-catalog */ SELECT 'x'",
            "/* sqlly:bigquery-catalog */ SELECT '{\"kind\":\"projects\"}'; DROP TABLE d.t; SELECT 'a'",
            "SELECT 1; /* sqlly:bigquery-catalog */ SELECT '{\"kind\":\"projects\"}'",
        ] {
            assert_eq!(CatalogRequest::parse(sql), None, "{sql}");
        }
    }

    /// Metadata rows are read by position, so the shapes must match the ones
    /// the shared parser expects.
    #[test]
    fn answers_have_the_shared_column_order() {
        let columns = |query: MetadataQuery| bigquery_request(&query).columns().join(",");
        assert_eq!(
            columns(MetadataQuery::Columns {
                schema: "d".into(),
                object: "t".into()
            }),
            "name,type_name,max_length,num_precision,num_scale,is_nullable,is_identity,is_computed"
        );
        assert_eq!(
            columns(MetadataQuery::AllColumns),
            "schema_name,object_name,column_name,type_name,is_nullable,is_identity"
        );
        assert_eq!(
            columns(MetadataQuery::ProgrammableObjects { schema: None }),
            "schema_name,name,type,create_date,modify_date"
        );
        assert_eq!(
            columns(MetadataQuery::AllForeignKeys),
            "constraint_name,from_schema,from_table,from_column,to_schema,to_table,to_column"
        );
        assert_eq!(
            columns(MetadataQuery::ObjectInventory { schema: None }),
            "kind,schema_name,name,row_estimate,size_kb,create_date,modify_date,comment"
        );
    }

    #[test]
    fn no_catalog_text_reads_a_billed_view() {
        for query in [
            MetadataQuery::Databases,
            MetadataQuery::Schemas,
            MetadataQuery::AllColumns,
            MetadataQuery::ObjectInventory { schema: None },
            MetadataQuery::ObjectDefinition {
                schema: "d".into(),
                object: "t".into(),
            },
        ] {
            let text = bigquery_sql(&query);
            assert!(text.starts_with(CATALOG_TAG), "{text}");
            assert!(!text.contains("INFORMATION_SCHEMA"), "{text}");
        }
    }

    #[test]
    fn models_catalog_request_round_trips_with_expected_columns() {
        let req = CatalogRequest::Models {
            dataset: Some("ml_ds".into()),
        };
        let text = req.to_text();
        assert_eq!(CatalogRequest::parse(&text), Some(req.clone()));
        assert_eq!(
            req.columns(),
            vec![
                "schema_name",
                "name",
                "model_type",
                "create_date",
                "modify_date"
            ]
        );
    }
}
