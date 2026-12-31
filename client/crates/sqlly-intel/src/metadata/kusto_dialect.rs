//! Catalog queries for Azure Data Explorer / Fabric KQL databases.
//!
//! Kusto has no SQL catalog: every answer comes from a `.show` management
//! command (`.show databases`, `.show tables`, `.show functions`,
//! `.show materialized-views`, `.show external tables`, `.show database …
//! schema`) or a schema-only query (`T | getschema`), piped through KQL
//! operators so each row has the column shape the shared metadata parser
//! expects. Nothing here reads table data: catalog loads are lazy, per
//! database, and never scan rows.
//!
//! The database is the namespace level (as on ClickHouse): the explorer's
//! single "schema" under a database is the database itself. Management
//! commands that must name the request's database use
//! [`KUSTO_CURRENT_DATABASE_PLACEHOLDER`], which the Kusto driver replaces
//! with the bracket-quoted database name before sending.
//!
//! Concepts Kusto does not have (foreign and primary keys, indexes,
//! triggers, sequences, user types, permissions per object, …) answer with
//! an empty `datatable` of the expected shape.

use crate::metadata::MetadataQuery;

/// Stands for the request's database in a management command
/// (`.show database ['__sqlly_current_database__'] schema`); the Kusto driver
/// substitutes it before the text is sent.
pub const KUSTO_CURRENT_DATABASE_PLACEHOLDER: &str = "['__sqlly_current_database__']";

/// A KQL string literal: single quotes with `\` and `'` escaped.
pub fn kql_string(value: &str) -> String {
    format!(
        "'{}'",
        value
            .replace('\\', "\\\\")
            .replace('\'', "\\'")
            .replace('\n', "\\n")
            .replace('\r', "\\r")
    )
}

/// A KQL entity name in the bracketed string form (`['my table']`).
pub fn kql_name(value: &str) -> String {
    format!("[{}]", kql_string(value))
}

fn empty(columns: &str) -> String {
    format!("datatable({columns})[]")
}

/// A database's state for the explorer: `ONLINE`, or the access mode when it
/// is not plain read and write (`ReadOnlyFollowing` for a follower). A
/// cluster that does not report the mode says nothing against the database.
const DATABASE_STATE: &str = "case(tostring(column_ifexists('DatabaseAccessMode', '')) in ('', 'ReadWrite'), 'ONLINE', tostring(column_ifexists('DatabaseAccessMode', '')))";

/// `.show database … schema` reports .NET type names; the explorer and
/// IntelliSense want the KQL ones.
const CLR_TO_KQL: &str = "case(ColumnType == 'System.String', 'string', ColumnType == 'System.Int64', 'long', ColumnType == 'System.Int32', 'int', ColumnType == 'System.Double', 'real', ColumnType == 'System.DateTime', 'datetime', ColumnType == 'System.TimeSpan', 'timespan', ColumnType == 'System.Guid', 'guid', ColumnType == 'System.Object', 'dynamic', ColumnType in ('System.Boolean', 'System.SByte'), 'bool', ColumnType == 'System.Data.SqlTypes.SqlDecimal', 'decimal', ColumnType)";

pub(crate) fn kusto_sql(query: &MetadataQuery) -> String {
    let db = KUSTO_CURRENT_DATABASE_PLACEHOLDER;
    match query {
        MetadataQuery::ServerCapability => "print product_version = '', edition = 'Azure Data Explorer', engine_edition = long(null), product_level = '', product_update_level = '', machine_name = current_cluster_endpoint(), integrated_security_only = long(null)".to_string(),
        MetadataQuery::ServerPermissions => ".show principal roles | project permission_name = Role, state_desc = 'GRANT', class_desc = Scope".to_string(),
        MetadataQuery::ServerConfiguration => empty("name:string, value:string, source:string, is_dynamic:long"),
        MetadataQuery::ServerStatus => empty("name:string, value:string, source:string"),
        MetadataQuery::Databases => format!(".show databases | project name = DatabaseName, state_desc = {DATABASE_STATE}, compatibility_level = long(null) | order by name asc"),
        MetadataQuery::Schemas => "print name = current_database()".to_string(),
        MetadataQuery::SchemaObjectCounts => ".show tables | summarize object_count = count() | project name = current_database(), object_count".to_string(),
        MetadataQuery::Tables { .. } => ".show tables | project schema_name = DatabaseName, name = TableName, create_date = datetime(null), modify_date = datetime(null) | order by name asc".to_string(),
        // Kusto has no views; stored functions are the closest thing and are
        // listed with the programmable objects.
        MetadataQuery::Views { .. } => empty("schema_name:string, name:string, create_date:datetime, modify_date:datetime"),
        MetadataQuery::ProgrammableObjects { .. } => ".show functions | project schema_name = current_database(), name = Name, type = 'FN', create_date = datetime(null), modify_date = datetime(null) | order by name asc".to_string(),
        // The service refuses `kind` as a name unless it is in brackets.
        MetadataQuery::ObjectInventory { .. } => ".show tables details | project ['kind'] = 'TABLE', schema_name = DatabaseName, name = TableName, row_estimate = TotalRowCount, size_kb = tolong(TotalExtentSize / 1024), create_date = MinExtentsCreationTime, modify_date = iff(TotalExtents == 0, datetime(null), MaxExtentsCreationTime), comment = DocString | order by name asc".to_string(),
        MetadataQuery::ObjectComments { table, search, .. } => {
            let mut filter = String::from(" | where isnotempty(DocString)");
            if let Some(table) = table {
                filter.push_str(&format!(" and TableName =~ {}", kql_string(table)));
            }
            if let Some(search) = search {
                filter.push_str(&format!(" and DocString contains {}", kql_string(search)));
            }
            format!(".show tables{filter} | project schema_name = DatabaseName, table_name = TableName, column_name = '', comment = DocString")
        }
        MetadataQuery::Columns { object, .. } => format!(
            "{} | getschema | project name = ColumnName, type_name = ColumnType, max_length = -1, num_precision = 0, num_scale = 0, is_nullable = 1, is_identity = 0, is_computed = 0",
            kql_name(object)
        ),
        MetadataQuery::AllColumns => format!(
            ".show database {db} schema | where isnotempty(TableName) and isnotempty(ColumnName) | project schema_name = DatabaseName, object_name = TableName, column_name = ColumnName, type_name = {CLR_TO_KQL}, is_nullable = 1, is_identity = 0"
        ),
        MetadataQuery::AllForeignKeys => empty("constraint_name:string, from_schema:string, from_table:string, from_column:string, to_schema:string, to_table:string, to_column:string"),
        MetadataQuery::AllPrimaryKeys => empty("schema_name:string, table_name:string, column_name:string, key_ordinal:long"),
        // The parameters as JSON: in the plain listing a default value or a
        // tabular parameter holds commas and colons of its own.
        MetadataQuery::ProcedureParameters { object, .. } => format!(
            ".show function {} schema as json | mv-expand p = todynamic(Schema).InputParameters | where isnotnull(p) | project name = tostring(p.Name), type_name = iff(isnull(p.Columns), tostring(p.CslType), 'table'), max_length = -1, num_precision = 0, num_scale = 0, is_output = 0, has_default_value = iff(isnotempty(tostring(p.CslDefaultValue)), 1, 0)",
            kql_name(object)
        ),
        MetadataQuery::Indexes { .. } => empty("name:string, type_desc:string, is_unique:long, is_primary_key:long, filter_definition:string, fill_factor:long"),
        MetadataQuery::DependentViews { table, .. } => format!(
            ".show materialized-views | where SourceTable == {} | project schema_name = current_database(), name = Name, is_materialized = 1, definition = Query",
            kql_string(table)
        ),
        MetadataQuery::Triggers { .. } => empty("name:string, create_date:datetime, modify_date:datetime, is_disabled:long"),
        MetadataQuery::Constraints { .. } => empty("name:string, type_desc:string"),
        MetadataQuery::Types { .. } | MetadataQuery::TypeDetail { .. } => empty("schema_name:string, name:string, base_type:string, max_length:long, num_precision:long, num_scale:long, is_nullable:long"),
        MetadataQuery::DatabaseTriggers { .. } => empty("schema_name:string, name:string, parent_name:string, is_disabled:long"),
        MetadataQuery::Sequences { .. } => empty("schema_name:string, name:string, data_type:string, start_value:long, increment:long, current_value:long"),
        MetadataQuery::Synonyms { .. } => empty("schema_name:string, name:string, base_object_name:string"),
        MetadataQuery::Extensions => empty("name:string, version:string, schema_name:string, description:string"),
        MetadataQuery::AvailableExtensions => empty("name:string, version:string, description:string, installed:long"),
        // Continuous exports: queries the service runs on a schedule.
        MetadataQuery::Events { .. } => ".show continuous-exports | project schema_name = current_database(), name = Name, status = iff(tobool(IsDisabled), 'DISABLED', 'ENABLED'), event_type = ExternalTableName, interval_or_at = tostring(IntervalBetweenRuns), definition = Query | order by name asc".to_string(),
        MetadataQuery::MaterializedViews { .. } => ".show materialized-views | project schema_name = current_database(), name = Name, is_populated = iff(IsHealthy, 1, 0) | order by name asc".to_string(),
        MetadataQuery::Packages { .. } => empty("schema_name:string, name:string, create_date:datetime, modify_date:datetime"),
        MetadataQuery::PackageDefinition { .. } => empty("definition:string"),
        MetadataQuery::ExternalTables { .. } => ".show external tables | project schema_name = current_database(), name = TableName, create_date = datetime(null), modify_date = datetime(null) | order by name asc".to_string(),
        MetadataQuery::ExternalTableDefinition { table, .. } => format!(
            ".show external table {} | project location = tostring(ConnectionStrings), data_source = TableType, file_format = tostring(Properties), reject_type = '', reject_value = '', reject_sample_value = '', rejected_row_location = '', distribution = tostring(Partitions), sharding_column = '', remote_schema_name = '', remote_object_name = ''",
            kql_name(table)
        ),
        MetadataQuery::TriggerDefinition { .. } => empty("definition:string"),
        MetadataQuery::ConstraintDefinition { .. } => empty("definition:string"),
        MetadataQuery::TableGeneral { table, .. } => format!(
            ".show table {} details | project schema_name = DatabaseName, name = TableName, create_date = MinExtentsCreationTime, modify_date = iff(TotalExtents == 0, datetime(null), MaxExtentsCreationTime), row_count = TotalRowCount",
            kql_name(table)
        ),
        MetadataQuery::DatabaseGeneral { database } => format!(
            ".show databases | where DatabaseName == {} | project name = DatabaseName, state_desc = {DATABASE_STATE}, collation_name = '', recovery_model = '', compatibility_level = long(null), create_date = datetime(null), size_mb = real(null), owner = ''",
            kql_string(database)
        ),
        MetadataQuery::DatabaseFiles { .. } => empty("logical_name:string, type_desc:string, physical_name:string, size_mb:real, max_size_mb:real, growth:string"),
        MetadataQuery::DatabasePermissions { database } => format!(
            ".show database {} principals | project permission_name = Role, state_desc = 'GRANT', class_desc = 'DATABASE'",
            kql_name(database)
        ),
        MetadataQuery::ColumnGeneral { table, column, .. } => format!(
            "{} | getschema | where ColumnName == {} | project schema_name = current_database(), table_name = {}, name = ColumnName, ordinal = ColumnOrdinal, data_type = ColumnType, max_length = -1, precision = 0, scale = 0, is_nullable = 1, default_definition = '', is_identity = 0, is_computed = 0, collation_name = ''",
            kql_name(table),
            kql_string(column),
            kql_string(table)
        ),
        MetadataQuery::ObjectGeneral { object, .. } => format!(
            ".show database {db} schema | where TableName == {o} and isempty(ColumnName) | take 1 | project schema_name = DatabaseName, name = TableName, type_desc = 'USER_TABLE', create_date = datetime(null), modify_date = datetime(null)",
            o = kql_string(object)
        ),
        MetadataQuery::IndexGeneral { .. } => empty("name:string, type_desc:string, is_unique:long, is_primary_key:long, is_disabled:long, filter_definition:string, fill_factor:long"),
        MetadataQuery::IndexColumns { .. } => empty("name:string, key_ordinal:long, is_descending_key:long, is_included_column:long"),
        MetadataQuery::ColumnDefaults { .. } => empty("column_name:string, default_expr:string, constraint_name:string"),
        MetadataQuery::TableIndexColumns { .. } => empty("index_name:string, column_name:string, ordinal:long, is_included:long, is_descending:long"),
        MetadataQuery::Statistics { .. } | MetadataQuery::StatisticGeneral { .. } => empty("name:string, auto_created:long, user_created:long, no_recompute:long, updated_at:datetime"),
        MetadataQuery::StatisticColumns { .. } => empty("name:string"),
        // The object's own line of the database script. The match is tied to
        // the start of the line, since a view's line also names its table.
        MetadataQuery::ObjectDefinition { object, .. } => format!(
            r#".show database {db} schema as csl script | where DatabaseSchemaScript has {o} and DatabaseSchemaScript matches regex strcat(@'^\.create(-or-alter|-merge)? (function|table|materialized-view)( with *\(("([^"\\]|\\.)*"|[^)"])*\))? +(', {re}, @'|\[\x27', {re}, @'\x27\])[ (]') | take 1 | project definition = DatabaseSchemaScript"#,
            o = kql_string(object),
            re = kql_string(&regex_escape(object))
        ),
        MetadataQuery::ObjectPermissions { .. } => empty("permission_name:string, state_desc:string, class_desc:string"),
    }
}

fn regex_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        if r"\.+*?()|[]{}^$".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_literals_are_escaped() {
        assert_eq!(kql_string("o'b\\x"), r"'o\'b\\x'");
        assert_eq!(kql_name("my table"), "['my table']");
        assert_eq!(kql_name("a']b"), r"['a\']b']");
    }

    #[test]
    fn explorer_queries_are_show_commands_or_schema_queries() {
        let tables = kusto_sql(&MetadataQuery::Tables { schema: None });
        assert!(tables.starts_with(".show tables"));
        assert!(kusto_sql(&MetadataQuery::Databases).starts_with(".show databases"));
        assert!(
            kusto_sql(&MetadataQuery::ProgrammableObjects { schema: None })
                .starts_with(".show functions")
        );
        assert!(
            kusto_sql(&MetadataQuery::MaterializedViews { schema: None })
                .starts_with(".show materialized-views")
        );
        assert!(
            kusto_sql(&MetadataQuery::ExternalTables { schema: None })
                .starts_with(".show external tables")
        );
        let columns = kusto_sql(&MetadataQuery::Columns {
            schema: "db".into(),
            object: "Storm Events".into(),
        });
        assert!(
            columns.starts_with("['Storm Events'] | getschema"),
            "{columns}"
        );
        let all = kusto_sql(&MetadataQuery::AllColumns);
        assert!(all.contains(KUSTO_CURRENT_DATABASE_PLACEHOLDER));
    }

    /// A follower is labelled by its access mode; the mode is read so that a
    /// cluster without the column still lists its databases as online.
    #[test]
    fn names_the_service_reserves_stand_in_brackets() {
        let sql = kusto_sql(&MetadataQuery::ObjectInventory { schema: None });
        assert!(sql.contains("| project ['kind'] = 'TABLE', "), "{sql}");
    }

    #[test]
    fn database_state_is_the_access_mode_unless_plain() {
        for query in [
            MetadataQuery::Databases,
            MetadataQuery::DatabaseGeneral {
                database: "d".into(),
            },
        ] {
            let text = kusto_sql(&query);
            assert!(
                text.contains("column_ifexists('DatabaseAccessMode', '')"),
                "{text}"
            );
            assert!(text.contains("in ('', 'ReadWrite'), 'ONLINE'"), "{text}");
        }
    }

    /// The service gives year 1 as the newest extent of an empty table.
    #[test]
    fn an_empty_table_has_no_modified_date() {
        let text = kusto_sql(&MetadataQuery::TableGeneral {
            schema: "d".into(),
            table: "T".into(),
        });
        assert!(
            text.contains("modify_date = iff(TotalExtents == 0, datetime(null)"),
            "{text}"
        );
    }

    /// The service writes a view as `.create-or-alter materialized-view  V on
    /// table T { … }`, and options with brackets inside quoted text.
    #[test]
    fn definitions_are_matched_from_the_start_of_the_line() {
        let text = kusto_sql(&MetadataQuery::ObjectDefinition {
            schema: "d".into(),
            object: "a.b".into(),
        });
        assert!(
            text.contains(r"@'^\.create(-or-alter|-merge)? (function|table|materialized-view)"),
            "{text}"
        );
        assert!(
            text.contains(r"'a\\.b', @'|\[\x27', 'a\\.b', @'\x27\])[ (]'"),
            "{text}"
        );
    }

    /// No catalog query reads table data: each is a `.show` command, a
    /// `getschema`, a `print` or an empty `datatable`.
    #[test]
    fn catalog_queries_never_scan_rows() {
        let queries = [
            MetadataQuery::Databases,
            MetadataQuery::Schemas,
            MetadataQuery::SchemaObjectCounts,
            MetadataQuery::Tables { schema: None },
            MetadataQuery::Views { schema: None },
            MetadataQuery::ProgrammableObjects { schema: None },
            MetadataQuery::ObjectInventory { schema: None },
            MetadataQuery::Events { schema: None },
            MetadataQuery::AllColumns,
            MetadataQuery::AllForeignKeys,
            MetadataQuery::ServerCapability,
            MetadataQuery::Columns {
                schema: "d".into(),
                object: "T".into(),
            },
            MetadataQuery::ProcedureParameters {
                schema: "d".into(),
                object: "F".into(),
            },
            MetadataQuery::ObjectDefinition {
                schema: "d".into(),
                object: "F".into(),
            },
        ];
        for query in queries {
            let text = kusto_sql(&query);
            assert!(
                text.starts_with(".show")
                    || text.starts_with("print")
                    || text.starts_with("datatable(")
                    || text.contains("| getschema"),
                "{query:?}: {text}"
            );
        }
    }
}
