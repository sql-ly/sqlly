//! Catalog queries for Amazon Redshift, provisioned and Serverless.
//!
//! Redshift speaks the PostgreSQL protocol but kept only the PostgreSQL 8.0
//! catalog, so none of the PostgreSQL queries are reused: `LATERAL`,
//! `WITH ORDINALITY`, `pg_enum`, `prokind` and `to_regclass` do not exist.
//!
//! - `svv_all_*` and `svv_redshift_*` list local, external and datashare
//!   objects and work on both deployments. They are visible to every user,
//!   filtered to what that user may see.
//! - `pg_*` answers what those views leave out (keys, view text, routine
//!   bodies). It runs on the leader node, which refuses to join it with
//!   anything that runs on the compute nodes, so no query mixes the two.
//!
//! An account can have a view revoked, and an administrator can turn on
//! metadata security. A catalog text may therefore hold several statements:
//! the driver runs the first one and moves to the next only when it is
//! marked [`IF_FAILED`] and the one before failed, or [`IF_EMPTY`] and the
//! one before returned no row. Every text starts with [`CATALOG_MARKER`], so
//! the driver neither reports statistics for it nor counts it as a user run.
//!
//! Primary, unique and foreign keys are informational on Redshift: the
//! planner trusts them and the server does not enforce them.

use crate::metadata::MetadataQuery;

/// Tells the Redshift driver the text is SQLly's own catalog read.
pub const CATALOG_MARKER: &str = "/* sqlly:catalog */";
/// Run this statement only when the one before it failed on the server.
pub const IF_FAILED: &str = "/* sqlly:if-failed */";
/// Run this statement only when the one before it returned no row.
pub const IF_EMPTY: &str = "/* sqlly:if-empty */";

/// Key columns read per constraint. Redshift has no `unnest`, so the
/// positions are spelled out.
const MAX_KEY_COLUMNS: usize = 16;

/// Leaves out the hidden tables that back materialized views.
const LIVE_TABLE: &str = "LEFT(t.table_name, 8) <> 'mv_tbl__'";
const IS_VIEW: &str = "UPPER(t.table_type) LIKE '%VIEW%'";
const IS_NULLABLE: &str =
    "CASE WHEN UPPER(c.is_nullable) IN ('NO', 'FALSE') THEN 0 ELSE 1 END AS is_nullable";
/// An identity column's default reads `"identity"(…)`.
const IS_IDENTITY: &str = "CASE WHEN POSITION('identity' IN LOWER(COALESCE(c.column_default, ''))) > 0 THEN 1 ELSE 0 END AS is_identity";
/// The short names the shared type renderer attaches a length to.
const TYPE_NAME: &str = "CASE c.data_type WHEN 'character varying' THEN 'varchar' WHEN 'character' THEN 'char' ELSE c.data_type END";
const NO_DATES: &str =
    "CAST(NULL AS timestamp) AS create_date, CAST(NULL AS timestamp) AS modify_date";
const KEY_TABLES: &str = "pg_catalog.pg_constraint con JOIN pg_catalog.pg_class cl ON cl.oid = con.conrelid JOIN pg_catalog.pg_namespace ns ON ns.oid = cl.relnamespace";

/// A string literal that reads the same whether or not the server treats a
/// backslash as an escape.
pub fn redshift_string(value: &str) -> String {
    let parts: Vec<String> = value
        .split('\\')
        .map(|part| format!("'{}'", part.replace('\'', "''")))
        .collect();
    match parts.as_slice() {
        [only] => only.clone(),
        many => format!("({})", many.join(" || CHR(92) || ")),
    }
}

/// A double-quoted Redshift identifier, escaping embedded double quotes.
pub fn redshift_ident(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

/// Storage and distribution health for one table from `svv_table_info`.
/// Superuser-only on some clusters; callers should handle permission errors.
pub fn table_storage_health_sql(schema: &str, table: &str) -> String {
    catalog(&format!(
        "diststyle, sortkey1, skew_rows, unsorted, stats_off, size, tbl_rows, encoded FROM svv_table_info WHERE \"schema\" = {} AND \"table\" = {}",
        redshift_string(schema),
        redshift_string(table)
    ))
}

/// Spectrum / Glue external schemas from `svv_external_schemas`, with a safe
/// empty fallback when the view is unavailable or restricted.
pub fn external_schemas_sql() -> String {
    or_if_failed(
        catalog(
            "schemaname AS schema_name, databasename AS external_database, eskind, esoptions FROM svv_external_schemas ORDER BY schemaname",
        ),
        "CAST(NULL AS varchar) AS schema_name, CAST(NULL AS varchar) AS external_database, CAST(NULL AS integer) AS eskind, CAST(NULL AS varchar) AS esoptions WHERE 1 = 0",
    )
}

/// Spectrum / Glue external tables from `svv_external_tables`, with a safe
/// empty fallback when the view is unavailable or restricted.
pub fn external_tables_sql(schema: Option<&str>) -> String {
    or_if_failed(
        catalog(&format!(
            "e.schemaname AS schema_name, e.tablename AS name, e.location, e.input_format, e.serde_parameters FROM svv_external_tables e WHERE e.redshift_database_name = current_database() AND {} ORDER BY e.schemaname, e.tablename",
            schema_filter("e.schemaname", schema)
        )),
        "CAST(NULL AS varchar) AS schema_name, CAST(NULL AS varchar) AS name, CAST(NULL AS varchar) AS location, CAST(NULL AS varchar) AS input_format, CAST(NULL AS varchar) AS serde_parameters WHERE 1 = 0",
    )
}

/// Producer and consumer datashares from `svv_datashares`, with a safe empty
/// fallback when the view is unavailable or restricted.
pub fn datashares_sql() -> String {
    or_if_failed(
        catalog(
            "share_name, share_type, share_owner, source_database, consumer_database, is_publicaccessible FROM svv_datashares ORDER BY share_name",
        ),
        "CAST(NULL AS varchar) AS share_name, CAST(NULL AS varchar) AS share_type, CAST(NULL AS varchar) AS share_owner, CAST(NULL AS varchar) AS source_database, CAST(NULL AS varchar) AS consumer_database, CAST(NULL AS boolean) AS is_publicaccessible WHERE 1 = 0",
    )
}

/// `body` (without its leading `SELECT`) as a marked catalog query.
fn catalog(body: &str) -> String {
    format!("SELECT {CATALOG_MARKER} {body}")
}

/// The [`super::insert_columns`] row for each column. `IDENTITY(…)` columns
/// (default `"identity"(…)`) reject values; `GENERATED BY DEFAULT` ones
/// (default `"default_identity"(…)`) take them.
pub(super) fn insert_columns_sql(schema: &str, table: &str) -> String {
    let schema = if schema.is_empty() {
        "current_schema()".to_string()
    } else {
        redshift_string(schema)
    };
    catalog(&format!(
        "c.column_name AS name, CASE WHEN POSITION('default_identity' IN LOWER(COALESCE(c.column_default, ''))) > 0 THEN 'default' WHEN POSITION('identity' IN LOWER(COALESCE(c.column_default, ''))) > 0 THEN 'always' ELSE '' END AS identity_kind, 0 AS is_read_only FROM svv_all_columns c WHERE c.database_name = current_database() AND c.schema_name = {schema} AND c.table_name = {} ORDER BY c.ordinal_position",
        redshift_string(table)
    ))
}

fn or_if_failed(first: String, body: &str) -> String {
    format!("{first};\nSELECT {IF_FAILED} {body}")
}

fn empty(columns: &str) -> String {
    catalog(&format!("{columns} WHERE 1 = 0"))
}

/// `column` limited to one schema, or to the schemas a user made. Names that
/// start with `pg_` are reserved by the server.
fn schema_filter(column: &str, schema: Option<&str>) -> String {
    match schema {
        Some(schema) => format!("{column} = {}", redshift_string(schema)),
        None => format!(
            "LEFT({column}, 3) <> 'pg_' AND {column} NOT IN ('information_schema', 'catalog_history')"
        ),
    }
}

fn tables(schema: Option<&str>, views: bool) -> String {
    let (kind, relkind) = if views {
        (IS_VIEW.to_string(), "'v'")
    } else {
        (format!("NOT ({IS_VIEW})"), "'r'")
    };
    or_if_failed(
        catalog(&format!(
            "t.schema_name, t.table_name AS name, {NO_DATES} FROM svv_all_tables t WHERE t.database_name = current_database() AND {} AND {LIVE_TABLE} AND {kind} ORDER BY t.schema_name, t.table_name",
            schema_filter("t.schema_name", schema)
        )),
        &format!(
            "n.nspname AS schema_name, c.relname AS name, {NO_DATES} FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind = {relkind} AND {} ORDER BY n.nspname, c.relname",
            schema_filter("n.nspname", schema)
        ),
    )
}

/// The 1-based position of `attnum` in a constraint's column list.
fn key_ordinal(attnum: &str) -> String {
    let arms: String = (1..=MAX_KEY_COLUMNS)
        .map(|i| format!(" WHEN con.conkey[{i}] THEN {i}"))
        .collect();
    format!("CASE {attnum}{arms} END")
}

fn constraint_scope(schema: &str, table: &str) -> String {
    format!(
        "ns.nspname = {} AND cl.relname = {}",
        redshift_string(schema),
        redshift_string(table)
    )
}

/// The `svv_all_columns` rows of one object.
fn columns_of(schema: &str, object: &str) -> String {
    format!(
        "FROM svv_all_columns c WHERE c.database_name = current_database() AND c.schema_name = {} AND c.table_name = {}",
        redshift_string(schema),
        redshift_string(object)
    )
}

/// A view's text as a statement that can run. Materialized and late-binding
/// views are stored with their `CREATE`, ordinary ones without.
fn view_text(schema: &str, name: &str, definition: &str) -> String {
    format!(
        "CASE WHEN LOWER(LTRIM({definition}, ' ' || CHR(9) || CHR(10) || CHR(13))) LIKE 'create%' THEN {definition} ELSE 'CREATE OR REPLACE VIEW ' || QUOTE_IDENT({schema}) || '.' || QUOTE_IDENT({name}) || ' AS ' || CHR(10) || {definition} END"
    )
}

fn object_comments(schema: Option<&str>, table: Option<&str>, search: Option<&str>) -> String {
    let filter = |alias: &str| {
        let mut out = format!(
            "{alias}.database_name = current_database() AND {} AND {alias}.remarks <> ''",
            schema_filter(&format!("{alias}.schema_name"), schema)
        );
        if let Some(table) = table {
            out.push_str(&format!(
                " AND {alias}.table_name = {}",
                redshift_string(table)
            ));
        }
        if let Some(search) = search {
            out.push_str(&format!(
                " AND POSITION({} IN LOWER({alias}.remarks)) > 0",
                redshift_string(&search.to_lowercase())
            ));
        }
        out
    };
    catalog(&format!(
        "schema_name, table_name, column_name, comment FROM (SELECT t.schema_name, t.table_name, CAST(NULL AS varchar) AS column_name, t.remarks AS comment, 0 AS ordinal FROM svv_all_tables t WHERE {} UNION ALL SELECT c.schema_name, c.table_name, c.column_name, c.remarks, c.ordinal_position FROM svv_all_columns c WHERE {}) AS comments ORDER BY schema_name, table_name, ordinal",
        filter("t"),
        filter("c")
    ))
}

/// The catalog text for `query`: one statement, or several that the driver
/// picks from (see the module text).
pub fn redshift_sql(query: &MetadataQuery) -> String {
    match query {
        MetadataQuery::ServerCapability => catalog(
            "SUBSTRING(version(), GREATEST(POSITION('Redshift ' IN version()), 1)) AS product_version, 'Amazon Redshift' AS edition, CAST(NULL AS integer) AS engine_edition, CAST(NULL AS varchar) AS product_level, CAST(NULL AS varchar) AS product_update_level, CAST(NULL AS varchar) AS machine_name, CAST(NULL AS integer) AS integrated_security_only",
        ),
        MetadataQuery::ServerPermissions => catalog(
            "'SUPERUSER' AS permission_name, 'GRANT' AS state_desc, 'SERVER' AS class_desc FROM pg_catalog.pg_user WHERE usename = current_user AND usesuper UNION ALL SELECT 'CREATEDB', 'GRANT', 'SERVER' FROM pg_catalog.pg_user WHERE usename = current_user AND usecreatedb",
        ),
        MetadataQuery::ServerConfiguration => catalog(
            "name, setting AS value, source, 0 AS is_dynamic FROM pg_catalog.pg_settings ORDER BY name",
        ),
        MetadataQuery::ServerStatus => empty("'' AS name, '' AS value, '' AS source"),
        // Datashare databases appear beside the local ones.
        MetadataQuery::Databases => or_if_failed(
            catalog(
                "database_name AS name, 'ONLINE' AS state_desc, CAST(NULL AS integer) AS compatibility_level FROM svv_redshift_databases WHERE database_name NOT IN ('padb_harvest', 'template0', 'template1') ORDER BY database_name",
            ),
            "datname AS name, 'ONLINE' AS state_desc, CAST(NULL AS integer) AS compatibility_level FROM pg_catalog.pg_database WHERE datname NOT IN ('padb_harvest', 'template0', 'template1') ORDER BY datname",
        ),
        MetadataQuery::Schemas => or_if_failed(
            catalog(
                "DISTINCT s.schema_name AS name FROM svv_all_schemas s WHERE s.database_name = current_database() AND (LEFT(s.schema_name, 3) <> 'pg_' OR s.schema_name = 'pg_catalog') ORDER BY name",
            ),
            "nspname AS name FROM pg_catalog.pg_namespace WHERE LEFT(nspname, 3) <> 'pg_' OR nspname = 'pg_catalog' ORDER BY nspname",
        ),
        MetadataQuery::SchemaObjectCounts => or_if_failed(
            catalog(&format!(
                "t.schema_name AS name, COUNT(*) AS object_count FROM svv_all_tables t WHERE t.database_name = current_database() AND {} AND {LIVE_TABLE} GROUP BY t.schema_name ORDER BY t.schema_name",
                schema_filter("t.schema_name", None)
            )),
            &format!(
                "n.nspname AS name, COUNT(*) AS object_count FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind IN ('r', 'v') AND {} GROUP BY n.nspname ORDER BY n.nspname",
                schema_filter("n.nspname", None)
            ),
        ),
        // External tables are listed here as well, so an external schema is
        // never shown as empty.
        MetadataQuery::Tables { schema } => tables(schema.as_deref(), false),
        MetadataQuery::Views { schema } => tables(schema.as_deref(), true),
        MetadataQuery::ProgrammableObjects { schema } => or_if_failed(
            catalog(&format!(
                "DISTINCT f.schema_name, f.function_name AS name, CASE WHEN UPPER(f.function_type) LIKE '%PROCEDURE%' THEN 'P' ELSE 'FN' END AS type, {NO_DATES} FROM svv_redshift_functions f WHERE f.database_name = current_database() AND {} ORDER BY schema_name, name",
                schema_filter("f.schema_name", schema.as_deref())
            )),
            &format!(
                "DISTINCT n.nspname AS schema_name, p.proname AS name, CASE WHEN l.lanname = 'plpgsql' THEN 'P' ELSE 'FN' END AS type, {NO_DATES} FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace JOIN pg_catalog.pg_language l ON l.oid = p.prolang WHERE {} ORDER BY schema_name, name",
                schema_filter("n.nspname", schema.as_deref())
            ),
        ),
        // Row and size figures live in views only a superuser may read, so
        // the columns stay NULL instead of costing every other user the list.
        MetadataQuery::ObjectInventory { schema } => {
            let none = "CAST(NULL AS bigint) AS row_estimate, CAST(NULL AS bigint) AS size_kb";
            or_if_failed(
                catalog(&format!(
                    "kind, schema_name, name, row_estimate, size_kb, create_date, modify_date, comment FROM (SELECT CASE WHEN UPPER(t.table_type) LIKE '%MATERIALIZED%' THEN 'MATERIALIZED VIEW' WHEN {IS_VIEW} THEN 'VIEW' ELSE 'TABLE' END AS kind, t.schema_name, t.table_name AS name, {none}, {NO_DATES}, t.remarks AS comment FROM svv_all_tables t WHERE t.database_name = current_database() AND {tables} AND {LIVE_TABLE} UNION ALL SELECT DISTINCT CASE WHEN UPPER(f.function_type) LIKE '%PROCEDURE%' THEN 'PROCEDURE' ELSE 'FUNCTION' END, f.schema_name, f.function_name, CAST(NULL AS bigint), CAST(NULL AS bigint), CAST(NULL AS timestamp), CAST(NULL AS timestamp), CAST(NULL AS varchar) FROM svv_redshift_functions f WHERE f.database_name = current_database() AND {functions}) AS objects ORDER BY schema_name, name",
                    tables = schema_filter("t.schema_name", schema.as_deref()),
                    functions = schema_filter("f.schema_name", schema.as_deref())
                )),
                &format!(
                    "CASE WHEN c.relkind = 'v' THEN 'VIEW' ELSE 'TABLE' END AS kind, n.nspname AS schema_name, c.relname AS name, {none}, {NO_DATES}, CAST(NULL AS varchar) AS comment FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind IN ('r', 'v') AND {} ORDER BY n.nspname, c.relname",
                    schema_filter("n.nspname", schema.as_deref())
                ),
            )
        }
        MetadataQuery::ObjectComments {
            schema,
            table,
            search,
        } => object_comments(schema.as_deref(), table.as_deref(), search.as_deref()),
        MetadataQuery::Columns { schema, object } => {
            let (s, o) = (redshift_string(schema), redshift_string(object));
            let stored = or_if_failed(
                catalog(&format!(
                    "c.column_name AS name, {TYPE_NAME} AS type_name, COALESCE(c.character_maximum_length, -1) AS max_length, COALESCE(c.numeric_precision, 0) AS num_precision, COALESCE(c.numeric_scale, 0) AS num_scale, {IS_NULLABLE}, {IS_IDENTITY}, 0 AS is_computed {} ORDER BY c.ordinal_position",
                    columns_of(schema, object)
                )),
                &format!(
                    "a.attname AS name, FORMAT_TYPE(a.atttypid, a.atttypmod) AS type_name, 0 AS max_length, 0 AS num_precision, 0 AS num_scale, CASE WHEN a.attnotnull THEN 0 ELSE 1 END AS is_nullable, 0 AS is_identity, 0 AS is_computed FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_class c ON c.oid = a.attrelid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = {s} AND c.relname = {o} AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum"
                ),
            );
            // A late-binding view has no stored columns; the server works
            // them out from the sources when this function is called.
            format!(
                "{stored};\nSELECT {IF_EMPTY} col_name AS name, col_type AS type_name, 0 AS max_length, 0 AS num_precision, 0 AS num_scale, 1 AS is_nullable, 0 AS is_identity, 0 AS is_computed FROM pg_get_late_binding_view_cols() AS cols(view_schema name, view_name name, col_name name, col_type varchar, col_num int) WHERE view_schema = {s} AND view_name = {o} ORDER BY col_num"
            )
        }
        MetadataQuery::AllColumns => {
            let pg_cols = format!(
                "n.nspname AS schema_name, c.relname AS object_name, a.attname AS column_name, FORMAT_TYPE(a.atttypid, a.atttypmod) AS type_name, CASE WHEN a.attnotnull THEN 0 ELSE 1 END AS is_nullable, 0 AS is_identity FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_class c ON c.oid = a.attrelid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind IN ('r', 'v') AND a.attnum > 0 AND NOT a.attisdropped AND {} ORDER BY n.nspname, c.relname, a.attnum",
                schema_filter("n.nspname", None)
            );
            let pg_with_lbv = format!(
                "schema_name, object_name, column_name, type_name, is_nullable, is_identity FROM (SELECT n.nspname AS schema_name, c.relname AS object_name, a.attname AS column_name, FORMAT_TYPE(a.atttypid, a.atttypmod) AS type_name, CASE WHEN a.attnotnull THEN 0 ELSE 1 END AS is_nullable, 0 AS is_identity, a.attnum AS ord FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_class c ON c.oid = a.attrelid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind IN ('r', 'v') AND a.attnum > 0 AND NOT a.attisdropped AND {} UNION ALL SELECT view_schema, view_name, col_name, col_type, 1, 0, col_num FROM pg_get_late_binding_view_cols() AS cols(view_schema name, view_name name, col_name name, col_type varchar, col_num int) WHERE {}) AS all_cols ORDER BY schema_name, object_name, ord",
                schema_filter("n.nspname", None),
                schema_filter("view_schema", None)
            );
            or_if_failed(
                or_if_failed(
                    catalog(&format!(
                        "c.schema_name, c.table_name AS object_name, c.column_name, {TYPE_NAME} AS type_name, {IS_NULLABLE}, {IS_IDENTITY} FROM svv_all_columns c WHERE c.database_name = current_database() AND {} ORDER BY c.schema_name, c.table_name, c.ordinal_position",
                        schema_filter("c.schema_name", None)
                    )),
                    &pg_with_lbv,
                ),
                &pg_cols,
            )
        }
        MetadataQuery::AllForeignKeys => {
            let pairs: Vec<String> = (1..=MAX_KEY_COLUMNS)
                .map(|i| {
                    format!("(att.attnum = con.conkey[{i}] AND fatt.attnum = con.confkey[{i}])")
                })
                .collect();
            catalog(&format!(
                "con.conname AS constraint_name, ns.nspname AS from_schema, cl.relname AS from_table, att.attname AS from_column, fns.nspname AS to_schema, fcl.relname AS to_table, fatt.attname AS to_column FROM {KEY_TABLES} JOIN pg_catalog.pg_class fcl ON fcl.oid = con.confrelid JOIN pg_catalog.pg_namespace fns ON fns.oid = fcl.relnamespace JOIN pg_catalog.pg_attribute att ON att.attrelid = con.conrelid JOIN pg_catalog.pg_attribute fatt ON fatt.attrelid = con.confrelid WHERE con.contype = 'f' AND ({}) ORDER BY con.conname, {}",
                pairs.join(" OR "),
                key_ordinal("att.attnum")
            ))
        }
        MetadataQuery::AllPrimaryKeys => catalog(&format!(
            "ns.nspname AS schema_name, cl.relname AS table_name, att.attname AS column_name, {} AS key_ordinal FROM {KEY_TABLES} JOIN pg_catalog.pg_attribute att ON att.attrelid = con.conrelid AND att.attnum = ANY(con.conkey) WHERE con.contype = 'p' ORDER BY schema_name, table_name, key_ordinal",
            key_ordinal("att.attnum")
        )),
        MetadataQuery::ProcedureParameters { schema, object } => {
            let (s, o) = (redshift_string(schema), redshift_string(object));
            let source = |catalog_table: &str| {
                format!(
                    "FROM pg_catalog.{catalog_table} p JOIN pg_catalog.pg_namespace ns ON ns.oid = p.pronamespace CROSS JOIN GENERATE_SERIES(1, 100) AS arg(n) WHERE ns.nspname = {s} AND p.proname = {o}"
                )
            };
            // Only `pg_proc_info` records names and OUT parameters.
            or_if_failed(
                catalog(&format!(
                    "COALESCE(NULLIF(p.proargnames[arg.n], ''), 'arg' || arg.n) AS name, FORMAT_TYPE(COALESCE(p.proallargtypes[arg.n], p.proargtypes[arg.n - 1]), NULL) AS type_name, 0 AS max_length, 0 AS num_precision, 0 AS num_scale, CASE WHEN p.proargmodes[arg.n] IN ('o', 'b') THEN 1 ELSE 0 END AS is_output, 0 AS has_default_value {} AND arg.n <= COALESCE(ARRAY_UPPER(p.proallargtypes, 1), p.pronargs) ORDER BY arg.n",
                    source("pg_proc_info")
                )),
                &format!(
                    "'arg' || arg.n AS name, FORMAT_TYPE(p.proargtypes[arg.n - 1], NULL) AS type_name, 0 AS max_length, 0 AS num_precision, 0 AS num_scale, 0 AS is_output, 0 AS has_default_value {} AND arg.n <= p.pronargs ORDER BY arg.n",
                    source("pg_proc")
                ),
            )
        }
        // Redshift sorts and distributes instead of indexing.
        MetadataQuery::Indexes { .. } => empty(
            "'' AS name, '' AS type_desc, 0 AS is_unique, 0 AS is_primary_key, '' AS filter_definition, 0 AS fill_factor",
        ),
        MetadataQuery::DependentViews { schema, table } => {
            let source_schema = if schema.is_empty() {
                String::new()
            } else {
                format!(" AND sn.nspname = {}", redshift_string(schema))
            };
            catalog(&format!(
                "DISTINCT n.nspname AS schema_name, c.relname AS name, CASE WHEN LOWER(PG_GET_VIEWDEF(c.oid)) LIKE '%create materialized view%' THEN 1 ELSE 0 END AS is_materialized, {} AS definition FROM pg_catalog.pg_depend d JOIN pg_catalog.pg_rewrite rw ON rw.oid = d.objid JOIN pg_catalog.pg_class c ON c.oid = rw.ev_class JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace JOIN pg_catalog.pg_class src ON src.oid = d.refobjid JOIN pg_catalog.pg_namespace sn ON sn.oid = src.relnamespace WHERE c.relkind = 'v' AND c.oid <> src.oid AND src.relname = {}{source_schema} ORDER BY schema_name, name",
                view_text("n.nspname", "c.relname", "PG_GET_VIEWDEF(c.oid)"),
                redshift_string(table)
            ))
        }
        MetadataQuery::Triggers { .. } => {
            empty(&format!("'' AS name, {NO_DATES}, 0 AS is_disabled"))
        }
        MetadataQuery::Constraints { schema, table } => catalog(&format!(
            "con.conname AS name, CASE con.contype WHEN 'p' THEN 'PRIMARY_KEY_CONSTRAINT' WHEN 'u' THEN 'UNIQUE_CONSTRAINT' WHEN 'f' THEN 'FOREIGN_KEY_CONSTRAINT' ELSE 'CHECK_CONSTRAINT' END AS type_desc FROM {KEY_TABLES} WHERE {} ORDER BY con.conname",
            constraint_scope(schema, table)
        )),
        MetadataQuery::Types { .. } | MetadataQuery::TypeDetail { .. } => empty(
            "'' AS schema_name, '' AS name, '' AS base_type, -1 AS max_length, 0 AS num_precision, 0 AS num_scale, 0 AS is_nullable",
        ),
        MetadataQuery::DatabaseTriggers { .. } => {
            empty("'' AS schema_name, '' AS name, '' AS parent_name, 0 AS is_disabled")
        }
        MetadataQuery::Sequences { .. } => empty(
            "'' AS schema_name, '' AS name, '' AS data_type, 0 AS start_value, 0 AS increment, 0 AS current_value",
        ),
        MetadataQuery::Synonyms { .. } => {
            empty("'' AS schema_name, '' AS name, '' AS base_object_name")
        }
        MetadataQuery::Extensions => {
            empty("'' AS name, '' AS version, '' AS schema_name, '' AS description")
        }
        MetadataQuery::AvailableExtensions => {
            empty("'' AS name, '' AS version, '' AS description, 0 AS installed")
        }
        MetadataQuery::Events { .. } => empty(
            "'' AS schema_name, '' AS name, '' AS status, '' AS event_type, '' AS interval_or_at, '' AS definition",
        ),
        // `svv_mv_info` pads its names to 128 characters. A materialized view
        // is filled when it is created, so every one counts as populated.
        MetadataQuery::MaterializedViews { schema } => catalog(&format!(
            "TRIM(m.schema_name) AS schema_name, TRIM(m.name) AS name, 1 AS is_populated FROM svv_mv_info m WHERE TRIM(m.database_name) = current_database() AND {} ORDER BY 1, 2",
            schema_filter("TRIM(m.schema_name)", schema.as_deref())
        )),
        MetadataQuery::Packages { .. } => {
            empty(&format!("'' AS schema_name, '' AS name, {NO_DATES}"))
        }
        MetadataQuery::PackageDefinition { .. } | MetadataQuery::TriggerDefinition { .. } => {
            empty("'' AS definition")
        }
        MetadataQuery::ExternalTables { schema } => or_if_failed(
            catalog(&format!(
                "e.schemaname AS schema_name, e.tablename AS name, {NO_DATES} FROM svv_external_tables e WHERE e.redshift_database_name = current_database() AND {} ORDER BY e.schemaname, e.tablename",
                schema_filter("e.schemaname", schema.as_deref())
            )),
            &format!(
                "CAST(NULL AS varchar) AS schema_name, CAST(NULL AS varchar) AS name, {NO_DATES} WHERE 1 = 0"
            ),
        ),
        MetadataQuery::ExternalTableDefinition { schema, table } => or_if_failed(
            catalog(&format!(
                "e.location, CAST(NULL AS varchar) AS data_source, e.input_format AS file_format, CAST(NULL AS varchar) AS reject_type, CAST(NULL AS varchar) AS reject_value, CAST(NULL AS varchar) AS reject_sample_value, CAST(NULL AS varchar) AS rejected_row_location, CAST(NULL AS varchar) AS distribution, CAST(NULL AS varchar) AS sharding_column, CAST(NULL AS varchar) AS remote_schema_name, CAST(NULL AS varchar) AS remote_object_name FROM svv_external_tables e WHERE e.redshift_database_name = current_database() AND e.schemaname = {} AND e.tablename = {}",
                redshift_string(schema),
                redshift_string(table)
            )),
            "CAST(NULL AS varchar) AS location, CAST(NULL AS varchar) AS data_source, CAST(NULL AS varchar) AS file_format, CAST(NULL AS varchar) AS reject_type, CAST(NULL AS varchar) AS reject_value, CAST(NULL AS varchar) AS reject_sample_value, CAST(NULL AS varchar) AS rejected_row_location, CAST(NULL AS varchar) AS distribution, CAST(NULL AS varchar) AS sharding_column, CAST(NULL AS varchar) AS remote_schema_name, CAST(NULL AS varchar) AS remote_object_name WHERE 1 = 0",
        ),
        MetadataQuery::ConstraintDefinition {
            schema,
            table,
            name,
        } => catalog(&format!(
            "PG_GET_CONSTRAINTDEF(con.oid) AS definition FROM {KEY_TABLES} WHERE {} AND con.conname = {}",
            constraint_scope(schema, table),
            redshift_string(name)
        )),
        // `svv_table_info` leaves empty tables out and is a superuser view,
        // so it only adds the row count when it can be read.
        MetadataQuery::TableGeneral { schema, table } => {
            let scope = format!(
                "t.database_name = current_database() AND t.schema_name = {} AND t.table_name = {}",
                redshift_string(schema),
                redshift_string(table)
            );
            or_if_failed(
                catalog(&format!(
                    "t.schema_name, t.table_name AS name, i.create_time AS create_date, CAST(NULL AS timestamp) AS modify_date, CAST(i.estimated_visible_rows AS bigint) AS row_count FROM svv_all_tables t LEFT JOIN svv_table_info i ON i.\"schema\" = t.schema_name AND i.\"table\" = t.table_name WHERE {scope}"
                )),
                &format!(
                    "t.schema_name, t.table_name AS name, {NO_DATES}, CAST(NULL AS bigint) AS row_count FROM svv_all_tables t WHERE {scope}"
                ),
            )
        }
        MetadataQuery::DatabaseGeneral { database } => catalog(&format!(
            "d.datname AS name, 'ONLINE' AS state_desc, CAST(NULL AS varchar) AS collation_name, CAST(NULL AS varchar) AS recovery_model, CAST(NULL AS integer) AS compatibility_level, CAST(NULL AS timestamp) AS create_date, CAST(NULL AS bigint) AS size_mb, PG_GET_USERBYID(d.datdba) AS owner FROM pg_catalog.pg_database d WHERE d.datname = {}",
            redshift_string(database)
        )),
        MetadataQuery::DatabaseFiles { .. } => empty(
            "'' AS logical_name, '' AS type_desc, '' AS physical_name, 0 AS size_mb, 0 AS max_size_mb, '' AS growth",
        ),
        MetadataQuery::DatabasePermissions { database } => {
            let database = redshift_string(database);
            catalog(&format!(
                "'CREATE' AS permission_name, 'GRANT' AS state_desc, 'DATABASE' AS class_desc WHERE HAS_DATABASE_PRIVILEGE({database}, 'CREATE') UNION ALL SELECT 'TEMPORARY', 'GRANT', 'DATABASE' WHERE HAS_DATABASE_PRIVILEGE({database}, 'TEMPORARY')"
            ))
        }
        MetadataQuery::ColumnGeneral {
            schema,
            table,
            column,
        } => catalog(&format!(
            "c.schema_name, c.table_name, c.column_name AS name, c.ordinal_position AS ordinal, c.data_type, c.character_maximum_length AS max_length, c.numeric_precision AS num_precision, c.numeric_scale AS num_scale, {IS_NULLABLE}, c.column_default AS default_definition, {IS_IDENTITY}, 0 AS is_computed, CAST(NULL AS varchar) AS collation_name {} AND c.column_name = {}",
            columns_of(schema, table),
            redshift_string(column)
        )),
        MetadataQuery::ObjectGeneral { schema, object } => {
            let (s, o) = (redshift_string(schema), redshift_string(object));
            catalog(&format!(
                "schema_name, name, type_desc, create_date, modify_date FROM (SELECT t.schema_name, t.table_name AS name, CASE WHEN UPPER(t.table_type) LIKE '%MATERIALIZED%' THEN 'MATERIALIZED_VIEW' WHEN {IS_VIEW} THEN 'VIEW' ELSE 'USER_TABLE' END AS type_desc, {NO_DATES} FROM svv_all_tables t WHERE t.database_name = current_database() AND t.schema_name = {s} AND t.table_name = {o} UNION ALL SELECT f.schema_name, f.function_name, CASE WHEN UPPER(f.function_type) LIKE '%PROCEDURE%' THEN 'SQL_STORED_PROCEDURE' ELSE 'SQL_SCALAR_FUNCTION' END, CAST(NULL AS timestamp), CAST(NULL AS timestamp) FROM svv_redshift_functions f WHERE f.database_name = current_database() AND f.schema_name = {s} AND f.function_name = {o}) AS objects LIMIT 1"
            ))
        }
        MetadataQuery::IndexGeneral { .. } => empty(
            "'' AS name, '' AS type_desc, 0 AS is_unique, 0 AS is_primary_key, 0 AS is_disabled, '' AS filter_definition, 0 AS fill_factor",
        ),
        MetadataQuery::IndexColumns { .. } => {
            empty("'' AS name, 0 AS key_ordinal, 0 AS is_descending_key, 0 AS is_included_column")
        }
        MetadataQuery::ColumnDefaults { schema, table } => catalog(&format!(
            "c.column_name, c.column_default AS default_expr, CAST(NULL AS varchar) AS constraint_name {} AND c.column_default <> '' ORDER BY c.ordinal_position",
            columns_of(schema, table)
        )),
        MetadataQuery::TableIndexColumns { .. } => empty(
            "'' AS index_name, '' AS column_name, 0 AS ordinal, 0 AS is_included, 0 AS is_descending",
        ),
        MetadataQuery::Statistics { .. } | MetadataQuery::StatisticGeneral { .. } => empty(
            "'' AS name, 0 AS auto_created, 0 AS user_created, 0 AS no_recompute, CAST(NULL AS timestamp) AS updated_at",
        ),
        MetadataQuery::StatisticColumns { .. } => empty("'' AS name"),
        // Try native SHOW TABLE / SHOW VIEW / SHOW PROCEDURE first for full
        // Redshift DDL (including DISTKEY, SORTKEY, ENCODE), falling back to
        // pg_views / pg_proc on older clusters or restricted accounts.
        MetadataQuery::ObjectDefinition { schema, object } => {
            let qualified = format!("{}.{}", redshift_ident(schema), redshift_ident(object));
            let (s, o) = (redshift_string(schema), redshift_string(object));
            format!(
                "SHOW {CATALOG_MARKER} TABLE {qualified};\nSHOW {IF_FAILED} VIEW {qualified};\nSHOW {IF_FAILED} PROCEDURE {qualified};\nSELECT {IF_FAILED} definition FROM (SELECT {} AS definition, 1 AS ord FROM pg_catalog.pg_views v WHERE v.schemaname = {s} AND v.viewname = {o} UNION ALL SELECT '-- Body only. For a procedure, SHOW PROCEDURE prints the whole statement.' || CHR(10) || p.prosrc, 2 FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace WHERE n.nspname = {s} AND p.proname = {o}) AS definitions ORDER BY ord LIMIT 1",
                view_text("v.schemaname", "v.viewname", "v.definition")
            )
        }
        MetadataQuery::ObjectPermissions { schema, object } => catalog(&format!(
            "DISTINCT p.privilege_type AS permission_name, 'GRANT' AS state_desc, 'OBJECT' AS class_desc FROM svv_relation_privileges p WHERE p.namespace_name = {} AND p.relation_name = {} AND (p.identity_name = current_user OR p.identity_type = 'public') ORDER BY 1",
            redshift_string(schema),
            redshift_string(object)
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::safety::redshift::first_violation;

    /// One of each query that reads something, with names that try to break
    /// out of a literal.
    fn every_query() -> Vec<MetadataQuery> {
        let schema = || r"o'b\".to_string();
        let table = || "t\"; drop table x; --".to_string();
        vec![
            MetadataQuery::ServerCapability,
            MetadataQuery::ServerPermissions,
            MetadataQuery::ServerConfiguration,
            MetadataQuery::ServerStatus,
            MetadataQuery::Databases,
            MetadataQuery::Schemas,
            MetadataQuery::SchemaObjectCounts,
            MetadataQuery::Tables { schema: None },
            MetadataQuery::Tables {
                schema: Some(schema()),
            },
            MetadataQuery::Views { schema: None },
            MetadataQuery::ProgrammableObjects { schema: None },
            MetadataQuery::ObjectInventory { schema: None },
            MetadataQuery::ObjectInventory {
                schema: Some(schema()),
            },
            MetadataQuery::ObjectComments {
                schema: Some(schema()),
                table: Some(table()),
                search: Some("It's".to_string()),
            },
            MetadataQuery::Columns {
                schema: schema(),
                object: table(),
            },
            MetadataQuery::AllColumns,
            MetadataQuery::AllForeignKeys,
            MetadataQuery::AllPrimaryKeys,
            MetadataQuery::ProcedureParameters {
                schema: schema(),
                object: table(),
            },
            MetadataQuery::Indexes {
                schema: schema(),
                table: table(),
            },
            MetadataQuery::DependentViews {
                schema: schema(),
                table: table(),
            },
            MetadataQuery::Constraints {
                schema: schema(),
                table: table(),
            },
            MetadataQuery::ConstraintDefinition {
                schema: schema(),
                table: table(),
                name: table(),
            },
            MetadataQuery::MaterializedViews { schema: None },
            MetadataQuery::ExternalTables {
                schema: Some(schema()),
            },
            MetadataQuery::ExternalTableDefinition {
                schema: schema(),
                table: table(),
            },
            MetadataQuery::TableGeneral {
                schema: schema(),
                table: table(),
            },
            MetadataQuery::DatabaseGeneral { database: schema() },
            MetadataQuery::DatabasePermissions { database: schema() },
            MetadataQuery::ColumnGeneral {
                schema: schema(),
                table: table(),
                column: schema(),
            },
            MetadataQuery::ObjectGeneral {
                schema: schema(),
                object: table(),
            },
            MetadataQuery::ColumnDefaults {
                schema: schema(),
                table: table(),
            },
            MetadataQuery::ObjectDefinition {
                schema: schema(),
                object: table(),
            },
            MetadataQuery::ObjectPermissions {
                schema: schema(),
                object: table(),
            },
        ]
    }

    /// The driver runs marked text without the connection policy's wrap only
    /// after this same check, so a query it refuses would never run.
    #[test]
    fn every_query_is_marked_and_a_pure_read() {
        for query in every_query() {
            let text = redshift_sql(&query);
            assert!(
                text.starts_with(&format!("SELECT {CATALOG_MARKER} "))
                    || text.starts_with(&format!("SHOW {CATALOG_MARKER} ")),
                "{query:?}: {text}"
            );
            let found = first_violation(&text);
            assert!(found.is_none(), "{query:?}: {found:?}\n{text}");
        }
    }

    #[test]
    fn leader_only_functions_never_meet_compute_views() {
        const LEADER_ONLY: [&str; 9] = [
            "pg_catalog.",
            "has_database_privilege",
            "current_schema",
            "version()",
            "generate_series",
            "format_type",
            "pg_get_",
            "quote_ident",
            "array_upper",
        ];
        for query in every_query() {
            for statement in redshift_sql(&query)
                .split(";\nSELECT")
                .map(str::to_lowercase)
            {
                if !statement.contains(" svv_") {
                    continue;
                }
                for name in LEADER_ONLY {
                    assert!(!statement.contains(name), "{query:?} mixes {name}");
                }
            }
        }
    }

    #[test]
    fn nothing_newer_than_the_server_catalog_is_used() {
        for query in every_query() {
            let text = redshift_sql(&query).to_lowercase();
            for missing in ["lateral", "ordinality", "unnest", "prokind", "to_regclass"] {
                assert!(!text.contains(missing), "{query:?} uses {missing}");
            }
        }
    }

    #[test]
    fn literals_do_not_depend_on_backslash_rules() {
        assert_eq!(redshift_string("a'b"), "'a''b'");
        assert_eq!(redshift_string(r"a\b"), "('a' || CHR(92) || 'b')");
        assert_eq!(redshift_string(""), "''");
    }

    #[test]
    fn lists_survive_a_denied_view() {
        for query in [
            MetadataQuery::Databases,
            MetadataQuery::Schemas,
            MetadataQuery::Tables { schema: None },
            MetadataQuery::Views { schema: None },
            MetadataQuery::ProgrammableObjects { schema: None },
            MetadataQuery::AllColumns,
        ] {
            let text = redshift_sql(&query);
            let (first, second) = text.split_once(";\n").expect("has a fallback");
            assert!(first.contains("svv_"), "{first}");
            assert!(second.starts_with(&format!("SELECT {IF_FAILED}")));
            assert!(second.contains("pg_catalog.") && !second.contains("svv_"));
        }
    }

    #[test]
    fn object_definition_tries_native_show_before_catalog_fallback() {
        let sql = redshift_sql(&MetadataQuery::ObjectDefinition {
            schema: "sales".to_string(),
            object: "my\"table".to_string(),
        });
        let parts: Vec<&str> = sql.split(";\n").collect();
        assert_eq!(parts.len(), 4, "{sql}");
        assert_eq!(
            parts[0],
            format!("SHOW {CATALOG_MARKER} TABLE \"sales\".\"my\"\"table\"")
        );
        assert_eq!(
            parts[1],
            format!("SHOW {IF_FAILED} VIEW \"sales\".\"my\"\"table\"")
        );
        assert_eq!(
            parts[2],
            format!("SHOW {IF_FAILED} PROCEDURE \"sales\".\"my\"\"table\"")
        );
        assert!(parts[3].starts_with(&format!("SELECT {IF_FAILED} ")));
        assert!(parts[3].contains("pg_catalog.pg_views"));
        assert!(parts[3].contains("pg_catalog.pg_proc"));
        assert!(first_violation(&sql).is_none());
    }

    #[test]
    fn all_columns_includes_late_binding_views_with_fallback() {
        let sql = redshift_sql(&MetadataQuery::AllColumns);
        let parts: Vec<&str> = sql.split(";\n").collect();
        assert_eq!(parts.len(), 3, "{sql}");
        assert!(parts[0].contains("svv_all_columns"));
        assert!(parts[1].starts_with(&format!("SELECT {IF_FAILED} ")));
        assert!(parts[1].contains("pg_get_late_binding_view_cols()"));
        assert!(parts[1].contains("pg_catalog.pg_attribute"));
        assert!(parts[2].starts_with(&format!("SELECT {IF_FAILED} ")));
        assert!(!parts[2].contains("pg_get_late_binding_view_cols"));
        assert!(parts[2].contains("pg_catalog.pg_attribute"));
    }

    #[test]
    fn table_storage_health_queries_svv_table_info_safely() {
        let sql = table_storage_health_sql("o'b", "orders");
        assert!(sql.starts_with(&format!("SELECT {CATALOG_MARKER} ")));
        for col in [
            "diststyle",
            "sortkey1",
            "skew_rows",
            "unsorted",
            "stats_off",
            "size",
            "tbl_rows",
            "encoded",
        ] {
            assert!(sql.contains(col), "missing {col}: {sql}");
        }
        assert!(sql.contains("FROM svv_table_info"));
        assert!(sql.contains("'o''b'"));
        assert!(first_violation(&sql).is_none());
    }

    #[test]
    fn spectrum_and_datashare_catalogs_have_safe_if_failed_fallbacks() {
        for (sql, view) in [
            (external_schemas_sql(), "svv_external_schemas"),
            (external_tables_sql(None), "svv_external_tables"),
            (
                external_tables_sql(Some("spectrum_o'b")),
                "svv_external_tables",
            ),
            (datashares_sql(), "svv_datashares"),
            (
                redshift_sql(&MetadataQuery::ExternalTables { schema: None }),
                "svv_external_tables",
            ),
            (
                redshift_sql(&MetadataQuery::ExternalTableDefinition {
                    schema: "ext".into(),
                    table: "events".into(),
                }),
                "svv_external_tables",
            ),
        ] {
            assert!(
                sql.starts_with(&format!("SELECT {CATALOG_MARKER} ")),
                "{sql}"
            );
            let (first, fallback) = sql.split_once(";\n").expect("has if-failed fallback");
            assert!(first.contains(view), "missing {view}: {first}");
            assert!(
                fallback.starts_with(&format!("SELECT {IF_FAILED} ")),
                "{fallback}"
            );
            assert!(fallback.contains("WHERE 1 = 0"), "{fallback}");
            assert!(first_violation(&sql).is_none(), "{sql}");
        }
    }
}
