//! Disconnected metadata catalog ("smart-query") interchange (Spec §2 F03).
//!
//! Provides two pieces:
//!
//! 1. [`smart_query_sql`] — independently authored, strictly read-only SQL
//!    catalog queries for each supported dialect. Users run the query against
//!    an air-gapped or disconnected database and paste/save the resulting JSON.
//! 2. [`import_smart_query_json`] — a bounded, tolerant parser that converts
//!    portable metadata JSON (both our versioned native envelope and common
//!    flat `{ tables, columns, foreign_keys, indexes, views, enums }` shapes)
//!    into a canonical [`Diagram`], recording diagnostics for unknown fields
//!    and malformed entries rather than panicking or silently dropping data.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlly_diagram_model::{
    Cardinality, Column, ColumnId, Constraint, ConstraintId, ConstraintKind, CustomType,
    CustomTypeKind, DefaultExpr, Diagram, DiagramId, Dialect, EnforcementMeta, Entity, EntityId,
    EntityKind, GenerationKind, Index, IndexId, IndexKey, NameComparison, Provenance,
    ReferentialAction, Relationship, RelationshipId, RelationshipKind, Schema, SchemaId,
    SourceCapabilities, SourceDescriptor, SourceId, SourceIdentity, TypeId,
};

use crate::IoError;
use crate::sql::{DdlDiagnostic, DiagnosticSeverity, IdSource, RandomIds, canonical_type_name};

/// Current native smart-query JSON envelope format version.
pub const SMART_QUERY_FORMAT_VERSION: u32 = 1;

/// Hard upper bound on smart-query JSON input size (16 MiB).
pub const MAX_SMART_QUERY_BYTES: usize = 16 * 1024 * 1024;

/// Result of importing a smart-query metadata JSON payload.
#[derive(Clone, Debug)]
pub struct SmartQueryImportResult {
    /// The assembled canonical diagram.
    pub diagram: Diagram,
    /// Non-fatal findings (unknown top-level keys, malformed entries,
    /// unresolved foreign-key targets).
    pub diagnostics: Vec<DdlDiagnostic>,
    /// Detected envelope format version, or `None` for unversioned flat JSON.
    pub detected_version: Option<u32>,
}

/// Returns an independently authored, strictly read-only metadata catalog SQL
/// query for `dialect` that produces a portable JSON document consumable by
/// [`import_smart_query_json`].
///
/// Every query uses only read-only catalog views (`information_schema`,
/// `pg_catalog`, `sys.*`, `sqlite_master`/`pragma_*`, `system.*`) and never
/// modifies database state.
#[must_use]
pub fn smart_query_sql(dialect: Dialect) -> Option<&'static str> {
    match dialect {
        Dialect::Postgres => Some(POSTGRES_SMART_QUERY),
        Dialect::CockroachDb => Some(COCKROACHDB_SMART_QUERY),
        Dialect::MySql => Some(MYSQL_SMART_QUERY),
        Dialect::MariaDb => Some(MARIADB_SMART_QUERY),
        Dialect::SqlServer => Some(SQLSERVER_SMART_QUERY),
        Dialect::Sqlite => Some(SQLITE_SMART_QUERY),
        Dialect::ClickHouse => Some(CLICKHOUSE_SMART_QUERY),
    }
}

const POSTGRES_SMART_QUERY: &str = r#"WITH tbls AS (
  SELECT table_schema AS schema, table_name AS name, table_type AS kind,
         obj_description((quote_ident(table_schema) || '.' || quote_ident(table_name))::regclass, 'pg_class') AS comment
  FROM information_schema.tables
  WHERE table_schema NOT IN ('pg_catalog', 'information_schema')
    AND table_type IN ('BASE TABLE', 'VIEW')
),
cols AS (
  SELECT c.table_schema AS schema, c.table_name AS table, c.column_name AS name,
         c.ordinal_position AS ordinal, c.data_type AS data_type, c.udt_name AS udt_name,
         c.character_maximum_length AS length, c.numeric_precision AS precision,
         c.numeric_scale AS scale, (c.is_nullable = 'YES') AS nullable,
         c.column_default AS default_expr, (c.is_identity = 'YES') AS identity,
         c.collation_name AS collation,
         col_description((quote_ident(c.table_schema) || '.' || quote_ident(c.table_name))::regclass, c.ordinal_position) AS comment
  FROM information_schema.columns c
  WHERE c.table_schema NOT IN ('pg_catalog', 'information_schema')
),
pks AS (
  SELECT tc.table_schema AS schema, tc.table_name AS table, kcu.column_name AS column,
         tc.constraint_name AS name, kcu.ordinal_position AS ordinal
  FROM information_schema.table_constraints tc
  JOIN information_schema.key_column_usage kcu
    ON tc.constraint_name = kcu.constraint_name AND tc.table_schema = kcu.table_schema
  WHERE tc.constraint_type = 'PRIMARY KEY'
    AND tc.table_schema NOT IN ('pg_catalog', 'information_schema')
),
fks AS (
  SELECT con.conname AS name,
         src_ns.nspname AS source_schema, src_rel.relname AS source_table, src_att.attname AS source_column,
         tgt_ns.nspname AS target_schema, tgt_rel.relname AS target_table, tgt_att.attname AS target_column,
         con.confdeltype AS on_delete, con.confupdtype AS on_update
  FROM pg_catalog.pg_constraint con
  JOIN pg_catalog.pg_class src_rel ON src_rel.oid = con.conrelid
  JOIN pg_catalog.pg_namespace src_ns ON src_ns.oid = src_rel.relnamespace
  JOIN pg_catalog.pg_class tgt_rel ON tgt_rel.oid = con.confrelid
  JOIN pg_catalog.pg_namespace tgt_ns ON tgt_ns.oid = tgt_rel.relnamespace
  JOIN unnest(con.conkey, con.confkey) WITH ORDINALITY AS k(src_num, tgt_num, ord) ON true
  JOIN pg_catalog.pg_attribute src_att ON src_att.attrelid = src_rel.oid AND src_att.attnum = k.src_num
  JOIN pg_catalog.pg_attribute tgt_att ON tgt_att.attrelid = tgt_rel.oid AND tgt_att.attnum = k.tgt_num
  WHERE con.contype = 'f'
    AND src_ns.nspname NOT IN ('pg_catalog', 'information_schema')
),
idxs AS (
  SELECT ns.nspname AS schema, tbl.relname AS table, idx_rel.relname AS name,
         ix.indisunique AS unique, am.amname AS method,
         att.attname AS column
  FROM pg_catalog.pg_index ix
  JOIN pg_catalog.pg_class tbl ON tbl.oid = ix.indrelid
  JOIN pg_catalog.pg_namespace ns ON ns.oid = tbl.relnamespace
  JOIN pg_catalog.pg_class idx_rel ON idx_rel.oid = ix.indexrelid
  JOIN pg_catalog.pg_am am ON am.oid = idx_rel.relam
  JOIN pg_catalog.pg_attribute att ON att.attrelid = tbl.oid AND att.attnum = ANY(ix.indkey)
  WHERE NOT ix.indisprimary
    AND ns.nspname NOT IN ('pg_catalog', 'information_schema')
),
vws AS (
  SELECT schemaname AS schema, viewname AS name, definition AS definition, false AS materialized
  FROM pg_catalog.pg_views
  WHERE schemaname NOT IN ('pg_catalog', 'information_schema')
  UNION ALL
  SELECT schemaname AS schema, matviewname AS name, definition AS definition, true AS materialized
  FROM pg_catalog.pg_matviews
  WHERE schemaname NOT IN ('pg_catalog', 'information_schema')
),
enms AS (
  SELECT ns.nspname AS schema, t.typname AS name,
         json_agg(e.enumlabel ORDER BY e.enumsortorder) AS values
  FROM pg_catalog.pg_type t
  JOIN pg_catalog.pg_enum e ON e.enumtypid = t.oid
  JOIN pg_catalog.pg_namespace ns ON ns.oid = t.typnamespace
  WHERE ns.nspname NOT IN ('pg_catalog', 'information_schema')
  GROUP BY ns.nspname, t.typname
)
SELECT json_build_object(
  'format_version', 1,
  'dialect', 'postgres',
  'database', current_database(),
  'tables', COALESCE((SELECT json_agg(tbls) FROM tbls), '[]'::json),
  'columns', COALESCE((SELECT json_agg(cols) FROM cols), '[]'::json),
  'primary_keys', COALESCE((SELECT json_agg(pks) FROM pks), '[]'::json),
  'foreign_keys', COALESCE((SELECT json_agg(fks) FROM fks), '[]'::json),
  'indexes', COALESCE((SELECT json_agg(idxs) FROM idxs), '[]'::json),
  'views', COALESCE((SELECT json_agg(vws) FROM vws), '[]'::json),
  'enums', COALESCE((SELECT json_agg(enms) FROM enms), '[]'::json)
) AS metadata_json;"#;

const COCKROACHDB_SMART_QUERY: &str = r#"WITH tbls AS (
  SELECT table_schema AS schema, table_name AS name, table_type AS kind
  FROM information_schema.tables
  WHERE table_schema NOT IN ('pg_catalog', 'information_schema', 'crdb_internal', 'pg_extension')
    AND table_type IN ('BASE TABLE', 'VIEW')
),
cols AS (
  SELECT table_schema AS schema, table_name AS table, column_name AS name,
         ordinal_position AS ordinal, data_type AS data_type,
         character_maximum_length AS length, numeric_precision AS precision,
         numeric_scale AS scale, (is_nullable = 'YES') AS nullable,
         column_default AS default_expr
  FROM information_schema.columns
  WHERE table_schema NOT IN ('pg_catalog', 'information_schema', 'crdb_internal', 'pg_extension')
),
fks AS (
  SELECT kcu.constraint_name AS name,
         kcu.table_schema AS source_schema, kcu.table_name AS source_table, kcu.column_name AS source_column,
         ccu.table_schema AS target_schema, ccu.table_name AS target_table, ccu.column_name AS target_column,
         rc.delete_rule AS on_delete, rc.update_rule AS on_update
  FROM information_schema.table_constraints tc
  JOIN information_schema.key_column_usage kcu
    ON tc.constraint_name = kcu.constraint_name AND tc.table_schema = kcu.table_schema
  JOIN information_schema.referential_constraints rc
    ON tc.constraint_name = rc.constraint_name AND tc.table_schema = rc.constraint_schema
  JOIN information_schema.constraint_column_usage ccu
    ON rc.unique_constraint_name = ccu.constraint_name AND rc.unique_constraint_schema = ccu.constraint_schema
  WHERE tc.constraint_type = 'FOREIGN KEY'
    AND tc.table_schema NOT IN ('pg_catalog', 'information_schema', 'crdb_internal', 'pg_extension')
),
vws AS (
  SELECT table_schema AS schema, table_name AS name, view_definition AS definition
  FROM information_schema.views
  WHERE table_schema NOT IN ('pg_catalog', 'information_schema', 'crdb_internal', 'pg_extension')
)
SELECT json_build_object(
  'format_version', 1,
  'dialect', 'cockroach_db',
  'database', current_database(),
  'tables', COALESCE((SELECT json_agg(tbls) FROM tbls), '[]'::json),
  'columns', COALESCE((SELECT json_agg(cols) FROM cols), '[]'::json),
  'foreign_keys', COALESCE((SELECT json_agg(fks) FROM fks), '[]'::json),
  'views', COALESCE((SELECT json_agg(vws) FROM vws), '[]'::json)
) AS metadata_json;"#;

const MYSQL_SMART_QUERY: &str = r#"SELECT JSON_OBJECT(
  'format_version', 1,
  'dialect', 'my_sql',
  'database', DATABASE(),
  'tables', COALESCE((
    SELECT JSON_ARRAYAGG(JSON_OBJECT(
      'schema', TABLE_SCHEMA, 'name', TABLE_NAME, 'kind', TABLE_TYPE, 'comment', TABLE_COMMENT
    ))
    FROM information_schema.TABLES
    WHERE TABLE_SCHEMA = DATABASE() AND TABLE_TYPE IN ('BASE TABLE', 'SYSTEM VERSIONED', 'VIEW')
  ), JSON_ARRAY()),
  'columns', COALESCE((
    SELECT JSON_ARRAYAGG(JSON_OBJECT(
      'schema', TABLE_SCHEMA, 'table', TABLE_NAME, 'name', COLUMN_NAME,
      'ordinal', ORDINAL_POSITION, 'data_type', DATA_TYPE, 'raw_type', COLUMN_TYPE,
      'length', CHARACTER_MAXIMUM_LENGTH, 'precision', NUMERIC_PRECISION, 'scale', NUMERIC_SCALE,
      'nullable', (IS_NULLABLE = 'YES'), 'default', COLUMN_DEFAULT,
      'primary_key', (COLUMN_KEY = 'PRI'), 'unique', (COLUMN_KEY = 'UNI'),
      'identity', (EXTRA LIKE '%auto_increment%'), 'collation', COLLATION_NAME,
      'comment', COLUMN_COMMENT
    ))
    FROM information_schema.COLUMNS
    WHERE TABLE_SCHEMA = DATABASE()
  ), JSON_ARRAY()),
  'foreign_keys', COALESCE((
    SELECT JSON_ARRAYAGG(JSON_OBJECT(
      'name', kcu.CONSTRAINT_NAME,
      'source_schema', kcu.TABLE_SCHEMA, 'source_table', kcu.TABLE_NAME, 'source_column', kcu.COLUMN_NAME,
      'target_schema', kcu.REFERENCED_TABLE_SCHEMA, 'target_table', kcu.REFERENCED_TABLE_NAME, 'target_column', kcu.REFERENCED_COLUMN_NAME,
      'on_delete', rc.DELETE_RULE, 'on_update', rc.UPDATE_RULE
    ))
    FROM information_schema.KEY_COLUMN_USAGE kcu
    JOIN information_schema.REFERENTIAL_CONSTRAINTS rc
      ON rc.CONSTRAINT_SCHEMA = kcu.CONSTRAINT_SCHEMA AND rc.CONSTRAINT_NAME = kcu.CONSTRAINT_NAME
    WHERE kcu.TABLE_SCHEMA = DATABASE() AND kcu.REFERENCED_TABLE_NAME IS NOT NULL
  ), JSON_ARRAY()),
  'indexes', COALESCE((
    SELECT JSON_ARRAYAGG(JSON_OBJECT(
      'schema', TABLE_SCHEMA, 'table', TABLE_NAME, 'name', INDEX_NAME,
      'column', COLUMN_NAME, 'unique', (NON_UNIQUE = 0), 'method', LOWER(INDEX_TYPE)
    ))
    FROM information_schema.STATISTICS
    WHERE TABLE_SCHEMA = DATABASE() AND INDEX_NAME <> 'PRIMARY'
  ), JSON_ARRAY()),
  'views', COALESCE((
    SELECT JSON_ARRAYAGG(JSON_OBJECT(
      'schema', TABLE_SCHEMA, 'name', TABLE_NAME, 'definition', VIEW_DEFINITION
    ))
    FROM information_schema.VIEWS
    WHERE TABLE_SCHEMA = DATABASE()
  ), JSON_ARRAY())
) AS metadata_json;"#;

const MARIADB_SMART_QUERY: &str = r#"SELECT JSON_OBJECT(
  'format_version', 1,
  'dialect', 'maria_db',
  'database', DATABASE(),
  'tables', COALESCE((
    SELECT JSON_ARRAYAGG(JSON_OBJECT(
      'schema', TABLE_SCHEMA, 'name', TABLE_NAME, 'kind', TABLE_TYPE, 'comment', TABLE_COMMENT
    ))
    FROM information_schema.TABLES
    WHERE TABLE_SCHEMA = DATABASE() AND TABLE_TYPE IN ('BASE TABLE', 'SYSTEM VERSIONED', 'VIEW')
  ), JSON_ARRAY()),
  'columns', COALESCE((
    SELECT JSON_ARRAYAGG(JSON_OBJECT(
      'schema', TABLE_SCHEMA, 'table', TABLE_NAME, 'name', COLUMN_NAME,
      'ordinal', ORDINAL_POSITION, 'data_type', DATA_TYPE, 'raw_type', COLUMN_TYPE,
      'length', CHARACTER_MAXIMUM_LENGTH, 'precision', NUMERIC_PRECISION, 'scale', NUMERIC_SCALE,
      'nullable', (IS_NULLABLE = 'YES'), 'default', COLUMN_DEFAULT,
      'primary_key', (COLUMN_KEY = 'PRI'), 'unique', (COLUMN_KEY = 'UNI'),
      'identity', (EXTRA LIKE '%auto_increment%'), 'collation', COLLATION_NAME,
      'comment', COLUMN_COMMENT
    ))
    FROM information_schema.COLUMNS
    WHERE TABLE_SCHEMA = DATABASE()
  ), JSON_ARRAY()),
  'foreign_keys', COALESCE((
    SELECT JSON_ARRAYAGG(JSON_OBJECT(
      'name', kcu.CONSTRAINT_NAME,
      'source_schema', kcu.TABLE_SCHEMA, 'source_table', kcu.TABLE_NAME, 'source_column', kcu.COLUMN_NAME,
      'target_schema', kcu.REFERENCED_TABLE_SCHEMA, 'target_table', kcu.REFERENCED_TABLE_NAME, 'target_column', kcu.REFERENCED_COLUMN_NAME,
      'on_delete', rc.DELETE_RULE, 'on_update', rc.UPDATE_RULE
    ))
    FROM information_schema.KEY_COLUMN_USAGE kcu
    JOIN information_schema.REFERENTIAL_CONSTRAINTS rc
      ON rc.CONSTRAINT_SCHEMA = kcu.CONSTRAINT_SCHEMA AND rc.CONSTRAINT_NAME = kcu.CONSTRAINT_NAME
    WHERE kcu.TABLE_SCHEMA = DATABASE() AND kcu.REFERENCED_TABLE_NAME IS NOT NULL
  ), JSON_ARRAY()),
  'indexes', COALESCE((
    SELECT JSON_ARRAYAGG(JSON_OBJECT(
      'schema', TABLE_SCHEMA, 'table', TABLE_NAME, 'name', INDEX_NAME,
      'column', COLUMN_NAME, 'unique', (NON_UNIQUE = 0), 'method', LOWER(INDEX_TYPE)
    ))
    FROM information_schema.STATISTICS
    WHERE TABLE_SCHEMA = DATABASE() AND INDEX_NAME <> 'PRIMARY'
  ), JSON_ARRAY()),
  'views', COALESCE((
    SELECT JSON_ARRAYAGG(JSON_OBJECT(
      'schema', TABLE_SCHEMA, 'name', TABLE_NAME, 'definition', VIEW_DEFINITION
    ))
    FROM information_schema.VIEWS
    WHERE TABLE_SCHEMA = DATABASE()
  ), JSON_ARRAY())
) AS metadata_json;"#;

const SQLSERVER_SMART_QUERY: &str = r#"SELECT
  1 AS format_version,
  'sql_server' AS dialect,
  DB_NAME() AS [database],
  (
    SELECT s.name AS [schema], t.name AS [name], 'BASE TABLE' AS [kind]
    FROM sys.tables t
    JOIN sys.schemas s ON s.schema_id = t.schema_id
    WHERE t.is_ms_shipped = 0
    FOR JSON PATH
  ) AS tables,
  (
    SELECT s.name AS [schema], o.name AS [table], c.name AS [name],
           c.column_id AS [ordinal], COALESCE(ty.name, TYPE_NAME(c.system_type_id)) AS [data_type],
           c.max_length AS [length], c.precision AS [precision], c.scale AS [scale],
           c.is_nullable AS [nullable], c.is_identity AS [identity],
           dc.definition AS [default], c.collation_name AS [collation]
    FROM sys.columns c
    JOIN sys.objects o ON o.object_id = c.object_id
    JOIN sys.schemas s ON s.schema_id = o.schema_id
    LEFT JOIN sys.types ty ON ty.user_type_id = c.user_type_id
    LEFT JOIN sys.default_constraints dc ON dc.object_id = c.default_object_id
    WHERE o.type IN ('U', 'V') AND o.is_ms_shipped = 0
    FOR JSON PATH
  ) AS columns,
  (
    SELECT fk.name AS [name],
           src_s.name AS source_schema, src_t.name AS source_table, src_c.name AS source_column,
           tgt_s.name AS target_schema, tgt_t.name AS target_table, tgt_c.name AS target_column,
           fk.delete_referential_action_desc AS on_delete,
           fk.update_referential_action_desc AS on_update
    FROM sys.foreign_keys fk
    JOIN sys.foreign_key_columns fkc ON fkc.constraint_object_id = fk.object_id
    JOIN sys.tables src_t ON src_t.object_id = fk.parent_object_id
    JOIN sys.schemas src_s ON src_s.schema_id = src_t.schema_id
    JOIN sys.columns src_c ON src_c.object_id = src_t.object_id AND src_c.column_id = fkc.parent_column_id
    JOIN sys.tables tgt_t ON tgt_t.object_id = fk.referenced_object_id
    JOIN sys.schemas tgt_s ON tgt_s.schema_id = tgt_t.schema_id
    JOIN sys.columns tgt_c ON tgt_c.object_id = tgt_t.object_id AND tgt_c.column_id = fkc.referenced_column_id
    FOR JSON PATH
  ) AS foreign_keys,
  (
    SELECT s.name AS [schema], t.name AS [table], i.name AS [name],
           c.name AS [column], i.is_unique AS [unique], i.filter_definition AS [predicate]
    FROM sys.indexes i
    JOIN sys.tables t ON t.object_id = i.object_id
    JOIN sys.schemas s ON s.schema_id = t.schema_id
    JOIN sys.index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id AND ic.is_included_column = 0
    JOIN sys.columns c ON c.object_id = t.object_id AND c.column_id = ic.column_id
    WHERE i.is_primary_key = 0 AND i.name IS NOT NULL AND t.is_ms_shipped = 0
    FOR JSON PATH
  ) AS indexes,
  (
    SELECT s.name AS [schema], v.name AS [name], m.definition AS [definition]
    FROM sys.views v
    JOIN sys.schemas s ON s.schema_id = v.schema_id
    LEFT JOIN sys.sql_modules m ON m.object_id = v.object_id
    WHERE v.is_ms_shipped = 0
    FOR JSON PATH
  ) AS views
FOR JSON PATH, WITHOUT_ARRAY_WRAPPER;"#;

const SQLITE_SMART_QUERY: &str = r#"SELECT json_object(
  'format_version', 1,
  'dialect', 'sqlite',
  'tables', COALESCE((
    SELECT json_group_array(json_object('name', name, 'kind', UPPER(type)))
    FROM sqlite_master
    WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite_%'
  ), json('[]')),
  'columns', COALESCE((
    SELECT json_group_array(json_object(
      'table', m.name, 'name', p.name, 'ordinal', p.cid, 'data_type', p.type,
      'nullable', (p."notnull" = 0), 'default', p.dflt_value, 'primary_key', (p.pk > 0)
    ))
    FROM sqlite_master m
    JOIN pragma_table_info(m.name) p
    WHERE m.type = 'table' AND m.name NOT LIKE 'sqlite_%'
  ), json('[]')),
  'foreign_keys', COALESCE((
    SELECT json_group_array(json_object(
      'source_table', m.name, 'source_column', fk."from",
      'target_table', fk."table", 'target_column', fk."to",
      'on_delete', fk.on_delete, 'on_update', fk.on_update
    ))
    FROM sqlite_master m
    JOIN pragma_foreign_key_list(m.name) fk
    WHERE m.type = 'table' AND m.name NOT LIKE 'sqlite_%'
  ), json('[]')),
  'indexes', COALESCE((
    SELECT json_group_array(json_object(
      'table', m.name, 'name', il.name, 'column', ii.name, 'unique', (il."unique" = 1)
    ))
    FROM sqlite_master m
    JOIN pragma_index_list(m.name) il
    JOIN pragma_index_info(il.name) ii
    WHERE m.type = 'table' AND m.name NOT LIKE 'sqlite_%' AND il.origin = 'c'
  ), json('[]')),
  'views', COALESCE((
    SELECT json_group_array(json_object('name', name, 'definition', sql))
    FROM sqlite_master
    WHERE type = 'view' AND name NOT LIKE 'sqlite_%'
  ), json('[]'))
) AS metadata_json;"#;

const CLICKHOUSE_SMART_QUERY: &str = r#"SELECT
  1 AS format_version,
  'click_house' AS dialect,
  currentDatabase() AS database,
  (
    SELECT groupArray(map('schema', database, 'name', name, 'kind', engine, 'comment', comment))
    FROM system.tables
    WHERE database = currentDatabase() AND engine NOT IN ('View', 'MaterializedView')
  ) AS tables,
  (
    SELECT groupArray(map(
      'schema', database, 'table', table, 'name', name,
      'ordinal', toString(position), 'data_type', type,
      'default', default_expression, 'comment', comment
    ))
    FROM system.columns
    WHERE database = currentDatabase()
  ) AS columns,
  (
    SELECT groupArray(map(
      'schema', database, 'name', name,
      'definition', as_select, 'materialized', toString(engine = 'MaterializedView')
    ))
    FROM system.tables
    WHERE database = currentDatabase() AND engine IN ('View', 'MaterializedView')
  ) AS views
FORMAT JSONEachRow;"#;

/// Parses a smart-query metadata JSON document into a canonical [`Diagram`].
///
/// Rejects inputs exceeding [`MAX_SMART_QUERY_BYTES`] (16 MiB) with
/// [`IoError::PayloadTooLarge`], syntax errors with [`IoError::JsonSyntax`],
/// non-object payloads with [`IoError::JsonNotAnObject`], and unsupported
/// envelope versions with [`IoError::UnsupportedFormatVersion`].
pub fn import_smart_query_json(
    input: &str,
    dialect: Dialect,
) -> Result<SmartQueryImportResult, IoError> {
    let mut ids = RandomIds;
    let diagram_id = DiagramId::from(ids.next_id());
    import_smart_query_json_with_ids(input, dialect, diagram_id, "Smart Query Import", &mut ids)
}

/// Deterministic variant of [`import_smart_query_json`] accepting an explicit
/// [`DiagramId`], diagram name, and [`IdSource`] (use [`crate::sql::SeededIds`]
/// in tests).
pub fn import_smart_query_json_with_ids(
    input: &str,
    dialect: Dialect,
    diagram_id: DiagramId,
    diagram_name: &str,
    ids: &mut dyn IdSource,
) -> Result<SmartQueryImportResult, IoError> {
    if input.len() > MAX_SMART_QUERY_BYTES {
        return Err(IoError::PayloadTooLarge {
            len: input.len() as u64,
            max: MAX_SMART_QUERY_BYTES,
        });
    }

    let root: Value = serde_json::from_str(input).map_err(|err| IoError::JsonSyntax {
        line: err.line(),
        column: err.column(),
        message: err.to_string(),
    })?;

    let root_obj = match root {
        Value::Object(map) => map,
        other => {
            return Err(IoError::JsonNotAnObject {
                found: json_type_name(&other).to_string(),
            });
        }
    };

    // Detect and validate format/schema version when present.
    let detected_version = detect_version(&root_obj)?;

    // Support both flat top-level objects and envelope wrappers (`metadata` / `data`).
    let payload_obj = match root_obj
        .get("metadata")
        .or_else(|| root_obj.get("data"))
        .and_then(Value::as_object)
    {
        Some(inner) => inner,
        None => &root_obj,
    };

    let mut diagnostics: Vec<DdlDiagnostic> = Vec::new();
    check_unknown_keys(&root_obj, &mut diagnostics);
    if !std::ptr::eq(payload_obj, &root_obj) {
        check_unknown_keys(payload_obj, &mut diagnostics);
    }

    let effective_name = root_obj
        .get("name")
        .or_else(|| root_obj.get("database"))
        .or_else(|| root_obj.get("database_name"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(diagram_name);

    let mut diagram = Diagram::new(diagram_id, effective_name, dialect);

    let source_id = SourceId::from(ids.next_id());
    let fingerprint: [u8; 32] = Sha256::digest(input.as_bytes()).into();
    let catalog_name = root_obj
        .get("database")
        .or_else(|| root_obj.get("database_name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    diagram.sources.insert(
        source_id,
        SourceDescriptor {
            engine: format!("{dialect:?}").to_ascii_lowercase(),
            catalog: catalog_name,
            connection_ref: None,
            snapshot_fingerprint: fingerprint,
            capabilities: SourceCapabilities::default(),
        },
    );

    let mut builder = SmartQueryBuilder {
        dialect,
        source_id,
        diagram: &mut diagram,
        ids,
        diagnostics: &mut diagnostics,
        schema_by_name: HashMap::new(),
        entity_by_key: HashMap::new(),
        entity_by_bare_name: HashMap::new(),
        column_by_key: HashMap::new(),
        pk_columns: BTreeMap::new(),
    };

    // 1. Tables (including optional nested `columns` per table).
    if let Some(tables_val) = payload_obj.get("tables") {
        builder.ingest_tables(tables_val);
    }

    // 2. Views (explicit `views` section).
    if let Some(views_val) = payload_obj.get("views") {
        builder.ingest_views(views_val);
    }

    // 3. Flat `columns` array.
    if let Some(cols_val) = payload_obj.get("columns") {
        builder.ingest_columns(cols_val);
    }

    // 4. Primary keys (`primary_keys` / `pk_info`).
    if let Some(pks_val) = payload_obj
        .get("primary_keys")
        .or_else(|| payload_obj.get("pk_info"))
    {
        builder.ingest_primary_keys(pks_val);
    }
    builder.finalize_primary_keys();

    // 5. Foreign keys (`foreign_keys` / `fk_info` / `relationships` / `relations`).
    if let Some(fks_val) = payload_obj
        .get("foreign_keys")
        .or_else(|| payload_obj.get("fk_info"))
        .or_else(|| payload_obj.get("relationships"))
        .or_else(|| payload_obj.get("relations"))
    {
        builder.ingest_foreign_keys(fks_val);
    }

    // 6. Indexes (`indexes`).
    if let Some(idxs_val) = payload_obj.get("indexes") {
        builder.ingest_indexes(idxs_val);
    }

    // 7. Enums / custom types (`enums` / `custom_types` / `types`).
    if let Some(enums_val) = payload_obj
        .get("enums")
        .or_else(|| payload_obj.get("custom_types"))
        .or_else(|| payload_obj.get("types"))
    {
        builder.ingest_enums(enums_val);
    }

    Ok(SmartQueryImportResult {
        diagram,
        diagnostics,
        detected_version,
    })
}

fn json_type_name(val: &Value) -> &'static str {
    match val {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn detect_version(obj: &serde_json::Map<String, Value>) -> Result<Option<u32>, IoError> {
    let raw = obj
        .get("format_version")
        .or_else(|| obj.get("schema_version"))
        .or_else(|| obj.get("version"));
    let Some(val) = raw else {
        return Ok(None);
    };
    let parsed: u32 = match val {
        Value::Number(n) => {
            let Some(u) = n.as_u64() else {
                return Err(IoError::JsonSemantic {
                    path: "format_version".to_string(),
                    message: format!("expected a positive integer version, found `{n}`"),
                });
            };
            u32::try_from(u).unwrap_or(u32::MAX)
        }
        Value::String(s) => {
            let major = s.trim().split('.').next().unwrap_or("");
            major.parse::<u32>().map_err(|_| IoError::JsonSemantic {
                path: "format_version".to_string(),
                message: format!("expected a numeric version string, found `{s}`"),
            })?
        }
        other => {
            return Err(IoError::JsonSemantic {
                path: "format_version".to_string(),
                message: format!(
                    "expected integer or string version, found {}",
                    json_type_name(other)
                ),
            });
        }
    };

    if parsed == 0 || parsed > SMART_QUERY_FORMAT_VERSION {
        return Err(IoError::UnsupportedFormatVersion {
            found: parsed,
            supported: SMART_QUERY_FORMAT_VERSION,
        });
    }
    Ok(Some(parsed))
}

const KNOWN_TOP_LEVEL_KEYS: &[&str] = &[
    "format_version",
    "schema_version",
    "version",
    "dialect",
    "database",
    "database_name",
    "name",
    "metadata",
    "data",
    "tables",
    "columns",
    "primary_keys",
    "pk_info",
    "foreign_keys",
    "fk_info",
    "relationships",
    "relations",
    "indexes",
    "views",
    "enums",
    "custom_types",
    "types",
];

fn check_unknown_keys(obj: &serde_json::Map<String, Value>, diagnostics: &mut Vec<DdlDiagnostic>) {
    for key in obj.keys() {
        if !KNOWN_TOP_LEVEL_KEYS.contains(&key.as_str()) {
            diagnostics.push(DdlDiagnostic::new(
                DiagnosticSeverity::Warning,
                "smart_query_unknown_field",
                format!("unrecognized smart-query top-level field `{key}`; ignored"),
                0,
                0,
            ));
        }
    }
}

fn default_schema_for_dialect(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Postgres | Dialect::CockroachDb => "public",
        Dialect::SqlServer => "dbo",
        Dialect::MySql | Dialect::MariaDb | Dialect::Sqlite | Dialect::ClickHouse => "",
    }
}

fn str_field<'a>(obj: &'a serde_json::Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        if let Some(val) = obj.get(*key)
            && let Some(s) = val.as_str()
        {
            return Some(s);
        }
    }
    None
}

fn opt_nonempty_str(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<String> {
    str_field(obj, keys)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn bool_field(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<bool> {
    for key in keys {
        let Some(val) = obj.get(*key) else {
            continue;
        };
        match val {
            Value::Bool(b) => return Some(*b),
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    return Some(i != 0);
                }
            }
            Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                "true" | "yes" | "y" | "1" | "t" => return Some(true),
                "false" | "no" | "n" | "0" | "f" => return Some(false),
                _ => {}
            },
            _ => {}
        }
    }
    None
}

fn u32_field(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<u32> {
    for key in keys {
        let Some(val) = obj.get(*key) else {
            continue;
        };
        match val {
            Value::Number(n) => {
                if let Some(u) = n.as_u64()
                    && let Ok(v) = u32::try_from(u)
                {
                    return Some(v);
                }
            }
            Value::String(s) => {
                if let Ok(v) = s.trim().parse::<u32>() {
                    return Some(v);
                }
            }
            _ => {}
        }
    }
    None
}

fn i32_field(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<i32> {
    for key in keys {
        let Some(val) = obj.get(*key) else {
            continue;
        };
        match val {
            Value::Number(n) => {
                if let Some(i) = n.as_i64()
                    && let Ok(v) = i32::try_from(i)
                {
                    return Some(v);
                }
            }
            Value::String(s) => {
                if let Ok(v) = s.trim().parse::<i32>() {
                    return Some(v);
                }
            }
            _ => {}
        }
    }
    None
}

fn parse_referential_action(raw: &str) -> Option<ReferentialAction> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "CASCADE" | "C" => Some(ReferentialAction::Cascade),
        "RESTRICT" | "R" => Some(ReferentialAction::Restrict),
        "NO ACTION" | "NO_ACTION" | "A" => Some(ReferentialAction::NoAction),
        "SET NULL" | "SET_NULL" | "N" => Some(ReferentialAction::SetNull),
        "SET DEFAULT" | "SET_DEFAULT" | "D" => Some(ReferentialAction::SetDefault),
        _ => None,
    }
}

struct SmartQueryBuilder<'a> {
    dialect: Dialect,
    source_id: SourceId,
    diagram: &'a mut Diagram,
    ids: &'a mut dyn IdSource,
    diagnostics: &'a mut Vec<DdlDiagnostic>,
    schema_by_name: HashMap<String, SchemaId>,
    entity_by_key: HashMap<(String, String), EntityId>,
    /// Bare table name -> `(lexicographically smallest schema_key, EntityId)`
    /// for O(1) schema-omitted fallback lookup matching `BTreeMap` order.
    entity_by_bare_name: HashMap<String, (String, EntityId)>,
    column_by_key: HashMap<(EntityId, String), ColumnId>,
    pk_columns: BTreeMap<EntityId, (Option<String>, Vec<ColumnId>)>,
}

impl<'a> SmartQueryBuilder<'a> {
    fn warn(&mut self, code: &'static str, message: impl Into<String>) {
        self.diagnostics.push(DdlDiagnostic::new(
            DiagnosticSeverity::Warning,
            code,
            message,
            0,
            0,
        ));
    }

    fn normalize_key(&self, s: &str) -> String {
        match self.dialect.identifier_policy() {
            sqlly_diagram_model::IdentifierPolicy::CaseSensitive => s.to_string(),
            sqlly_diagram_model::IdentifierPolicy::CaseInsensitive
            | sqlly_diagram_model::IdentifierPolicy::CaseInsensitiveAscii => s.to_ascii_lowercase(),
        }
    }

    fn ensure_schema(&mut self, raw_schema: Option<&str>) -> (SchemaId, String) {
        let name = raw_schema
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| default_schema_for_dialect(self.dialect))
            .to_string();
        let key = self.normalize_key(&name);
        if let Some(&id) = self.schema_by_name.get(&key) {
            return (id, name);
        }
        let id = SchemaId::from(self.ids.next_id());
        let comparison = match self.dialect.identifier_policy() {
            sqlly_diagram_model::IdentifierPolicy::CaseSensitive => NameComparison::CaseSensitive,
            sqlly_diagram_model::IdentifierPolicy::CaseInsensitive
            | sqlly_diagram_model::IdentifierPolicy::CaseInsensitiveAscii => {
                NameComparison::CaseInsensitive
            }
        };
        self.diagram.schemas.insert(
            id,
            Schema {
                id,
                source: Some(self.source_id),
                name: name.clone(),
                comment: None,
                comparison,
            },
        );
        self.schema_by_name.insert(key, id);
        (id, name)
    }

    fn ensure_entity(
        &mut self,
        raw_schema: Option<&str>,
        name: &str,
        kind: EntityKind,
        comment: Option<String>,
        definition: Option<String>,
    ) -> EntityId {
        let (schema_id, schema_name) = self.ensure_schema(raw_schema);
        let key = (self.normalize_key(&schema_name), self.normalize_key(name));
        if let Some(&existing_id) = self.entity_by_key.get(&key) {
            if let Some(ent) = self.diagram.entities.get_mut(&existing_id) {
                if comment.is_some() && ent.comment.is_none() {
                    ent.comment = comment;
                }
                if definition.is_some() && ent.definition.is_none() {
                    ent.definition = definition;
                }
                if kind != EntityKind::Table && ent.kind == EntityKind::Table {
                    ent.kind = kind;
                }
            }
            return existing_id;
        }
        let entity_id = EntityId::from(self.ids.next_id());
        let qualified_name = if schema_name.is_empty() {
            name.to_string()
        } else {
            format!("{schema_name}.{name}")
        };
        let fp: [u8; 32] = Sha256::digest(qualified_name.as_bytes()).into();
        self.diagram.entities.insert(
            entity_id,
            Entity {
                id: entity_id,
                schema: schema_id,
                kind,
                name: name.to_string(),
                columns: Vec::new(),
                column_data: BTreeMap::new(),
                constraints: BTreeMap::new(),
                indexes: BTreeMap::new(),
                comment,
                definition,
                source_identity: Some(SourceIdentity {
                    source: self.source_id,
                    qualified_name,
                    object_ref: None,
                    fingerprint: fp,
                }),
            },
        );
        let (schema_key, name_key) = key.clone();
        self.entity_by_key.insert(key, entity_id);
        match self.entity_by_bare_name.get_mut(&name_key) {
            Some(entry) => {
                if schema_key < entry.0 {
                    *entry = (schema_key, entity_id);
                }
            }
            None => {
                self.entity_by_bare_name
                    .insert(name_key, (schema_key, entity_id));
            }
        }
        entity_id
    }

    fn lookup_entity(&self, raw_schema: Option<&str>, name: &str) -> Option<EntityId> {
        let schema_name = raw_schema
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| default_schema_for_dialect(self.dialect));
        let name_key = self.normalize_key(name);
        let key = (self.normalize_key(schema_name), name_key.clone());
        self.entity_by_key
            .get(&key)
            .copied()
            .or_else(|| self.entity_by_bare_name.get(&name_key).map(|&(_, id)| id))
    }

    fn ingest_tables(&mut self, value: &Value) {
        let Some(items) = value.as_array() else {
            self.warn(
                "smart_query_malformed_entry",
                "`tables` must be a JSON array; ignored",
            );
            return;
        };
        for (idx, item) in items.iter().enumerate() {
            let Some(obj) = item.as_object() else {
                self.warn(
                    "smart_query_malformed_entry",
                    format!("`tables[{idx}]` is not an object; skipped"),
                );
                continue;
            };
            let Some(name) = opt_nonempty_str(obj, &["name", "table_name"]) else {
                self.warn(
                    "smart_query_malformed_entry",
                    format!("`tables[{idx}]` is missing a table name; skipped"),
                );
                continue;
            };
            let schema = str_field(obj, &["schema", "table_schema", "schema_name"]);
            let kind_str = str_field(obj, &["kind", "table_type"]).unwrap_or("BASE TABLE");
            let kind = match kind_str.trim().to_ascii_uppercase().as_str() {
                "VIEW" => EntityKind::View,
                "MATERIALIZED VIEW" | "MATERIALIZED_VIEW" | "MATERIALIZEDVIEW" => {
                    EntityKind::MaterializedView
                }
                _ => EntityKind::Table,
            };
            let comment = opt_nonempty_str(obj, &["comment", "table_comment"]);
            let definition = opt_nonempty_str(obj, &["definition", "view_definition"]);
            let entity_id = self.ensure_entity(schema, &name, kind, comment, definition);

            if let Some(nested_cols) = obj.get("columns").and_then(Value::as_array) {
                for (c_idx, col_val) in nested_cols.iter().enumerate() {
                    if let Some(col_obj) = col_val.as_object() {
                        self.ingest_single_column(entity_id, col_obj, c_idx as u32);
                    } else {
                        self.warn(
                            "smart_query_malformed_entry",
                            format!("`tables[{idx}].columns[{c_idx}]` is not an object; skipped"),
                        );
                    }
                }
            }
        }
    }

    fn ingest_views(&mut self, value: &Value) {
        let Some(items) = value.as_array() else {
            self.warn(
                "smart_query_malformed_entry",
                "`views` must be a JSON array; ignored",
            );
            return;
        };
        for (idx, item) in items.iter().enumerate() {
            let Some(obj) = item.as_object() else {
                self.warn(
                    "smart_query_malformed_entry",
                    format!("`views[{idx}]` is not an object; skipped"),
                );
                continue;
            };
            let Some(name) = opt_nonempty_str(obj, &["name", "view_name", "table_name"]) else {
                self.warn(
                    "smart_query_malformed_entry",
                    format!("`views[{idx}]` is missing a view name; skipped"),
                );
                continue;
            };
            let schema = str_field(obj, &["schema", "view_schema", "table_schema"]);
            let materialized =
                bool_field(obj, &["materialized", "is_materialized"]).unwrap_or(false);
            let kind = if materialized {
                EntityKind::MaterializedView
            } else {
                EntityKind::View
            };
            let comment = opt_nonempty_str(obj, &["comment", "view_comment"]);
            let definition = opt_nonempty_str(obj, &["definition", "view_definition"]);
            self.ensure_entity(schema, &name, kind, comment, definition);
        }
    }

    fn ingest_columns(&mut self, value: &Value) {
        let Some(items) = value.as_array() else {
            self.warn(
                "smart_query_malformed_entry",
                "`columns` must be a JSON array; ignored",
            );
            return;
        };
        let mut last_entity: Option<(Option<&str>, &str, EntityId)> = None;
        for (idx, item) in items.iter().enumerate() {
            let Some(obj) = item.as_object() else {
                self.warn(
                    "smart_query_malformed_entry",
                    format!("`columns[{idx}]` is not an object; skipped"),
                );
                continue;
            };
            let Some(table_name) = str_field(obj, &["table", "table_name"])
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                self.warn(
                    "smart_query_malformed_entry",
                    format!("`columns[{idx}]` is missing a table name; skipped"),
                );
                continue;
            };
            let schema = str_field(obj, &["schema", "table_schema", "schema_name"]);
            let entity_id = match last_entity {
                Some((prev_schema, prev_table, eid))
                    if prev_schema == schema && prev_table == table_name =>
                {
                    eid
                }
                _ => {
                    let eid = self.ensure_entity(schema, table_name, EntityKind::Table, None, None);
                    last_entity = Some((schema, table_name, eid));
                    eid
                }
            };
            self.ingest_single_column(entity_id, obj, idx as u32);
        }
    }

    fn ingest_single_column(
        &mut self,
        entity_id: EntityId,
        obj: &serde_json::Map<String, Value>,
        fallback_ordinal: u32,
    ) {
        let Some(col_name) = opt_nonempty_str(obj, &["name", "column_name"]) else {
            self.warn(
                "smart_query_malformed_entry",
                "column entry is missing a column name; skipped",
            );
            return;
        };

        let raw_type = opt_nonempty_str(obj, &["raw_type", "column_type", "type", "data_type"])
            .unwrap_or_else(|| "text".to_string());
        let base_hint = opt_nonempty_str(obj, &["data_type", "type", "raw_type"])
            .unwrap_or_else(|| raw_type.clone());
        let (parsed_base, parsed_len, parsed_prec, parsed_scale) =
            parse_type_dimensions(&base_hint);
        let normalized_type = canonical_type_name(&parsed_base)
            .map(str::to_string)
            .unwrap_or(parsed_base);

        let length = u32_field(obj, &["length", "character_maximum_length"]).or(parsed_len);
        let precision = u32_field(obj, &["precision", "numeric_precision"]).or(parsed_prec);
        let scale = i32_field(obj, &["scale", "numeric_scale"]).or(parsed_scale);
        let ordinal = u32_field(obj, &["ordinal", "ordinal_position"]).unwrap_or(fallback_ordinal);
        let nullable = bool_field(obj, &["nullable", "is_nullable"]).unwrap_or(true);
        let default =
            opt_nonempty_str(obj, &["default", "default_expr", "column_default"]).map(|d| {
                if d.contains('(') {
                    DefaultExpr::Expression(d)
                } else {
                    DefaultExpr::Literal(d)
                }
            });
        let identity =
            bool_field(obj, &["identity", "is_identity", "auto_increment"]).unwrap_or(false);
        let generation = if identity {
            Some(GenerationKind::Identity)
        } else {
            None
        };
        let collation = opt_nonempty_str(obj, &["collation", "collation_name"]);
        let comment = opt_nonempty_str(obj, &["comment", "column_comment"]);

        let col_key = (entity_id, self.normalize_key(&col_name));
        let col_id = if let Some(&existing) = self.column_by_key.get(&col_key) {
            existing
        } else {
            let new_id = ColumnId::from(self.ids.next_id());
            self.column_by_key.insert(col_key, new_id);
            if let Some(entity) = self.diagram.entities.get_mut(&entity_id) {
                entity.columns.push(new_id);
                entity.column_data.insert(
                    new_id,
                    Column {
                        id: new_id,
                        name: col_name.clone(),
                        ordinal,
                        normalized_type,
                        raw_type,
                        length,
                        precision,
                        scale,
                        nullable,
                        default,
                        generation,
                        collation,
                        comment,
                    },
                );
            }
            new_id
        };

        if bool_field(obj, &["primary_key", "is_primary_key", "pk"]).unwrap_or(false) {
            let entry = self
                .pk_columns
                .entry(entity_id)
                .or_insert((None, Vec::new()));
            if !entry.1.contains(&col_id) {
                entry.1.push(col_id);
            }
        }
        if bool_field(obj, &["unique", "is_unique"]).unwrap_or(false) {
            let cid = ConstraintId::from(self.ids.next_id());
            if let Some(entity) = self.diagram.entities.get_mut(&entity_id) {
                entity.constraints.insert(
                    cid,
                    Constraint {
                        id: cid,
                        kind: ConstraintKind::Unique,
                        columns: vec![col_id],
                        name: None,
                        expression: None,
                        enforcement: EnforcementMeta::default(),
                    },
                );
            }
        }
    }

    fn ingest_primary_keys(&mut self, value: &Value) {
        let Some(items) = value.as_array() else {
            self.warn(
                "smart_query_malformed_entry",
                "`primary_keys` must be a JSON array; ignored",
            );
            return;
        };
        for (idx, item) in items.iter().enumerate() {
            let Some(obj) = item.as_object() else {
                self.warn(
                    "smart_query_malformed_entry",
                    format!("`primary_keys[{idx}]` is not an object; skipped"),
                );
                continue;
            };
            let Some(table) = opt_nonempty_str(obj, &["table", "table_name"]) else {
                continue;
            };
            let schema = str_field(obj, &["schema", "table_schema"]);
            let Some(entity_id) = self.lookup_entity(schema, &table) else {
                continue;
            };
            let pk_name = opt_nonempty_str(obj, &["name", "constraint_name"]);
            let cols = string_list_field(
                obj,
                &["columns", "column_names"],
                &["column", "column_name"],
            );
            for col_name in cols {
                let col_key = (entity_id, self.normalize_key(&col_name));
                if let Some(&col_id) = self.column_by_key.get(&col_key) {
                    let entry = self
                        .pk_columns
                        .entry(entity_id)
                        .or_insert((None, Vec::new()));
                    if entry.0.is_none() && pk_name.is_some() {
                        entry.0 = pk_name.clone();
                    }
                    if !entry.1.contains(&col_id) {
                        entry.1.push(col_id);
                    }
                }
            }
        }
    }

    fn finalize_primary_keys(&mut self) {
        for (entity_id, (name, cols)) in std::mem::take(&mut self.pk_columns) {
            if cols.is_empty() {
                continue;
            }
            let cid = ConstraintId::from(self.ids.next_id());
            if let Some(entity) = self.diagram.entities.get_mut(&entity_id) {
                entity.constraints.insert(
                    cid,
                    Constraint {
                        id: cid,
                        kind: ConstraintKind::PrimaryKey,
                        columns: cols,
                        name,
                        expression: None,
                        enforcement: EnforcementMeta::default(),
                    },
                );
            }
        }
    }

    fn ingest_foreign_keys(&mut self, value: &Value) {
        let Some(items) = value.as_array() else {
            self.warn(
                "smart_query_malformed_entry",
                "`foreign_keys` must be a JSON array; ignored",
            );
            return;
        };

        // Group composite FK rows by (source_entity, target_entity, constraint_name_or_index).
        type FkGroupKey = (EntityId, EntityId, String);
        struct FkGroup {
            name: Option<String>,
            src_cols: Vec<ColumnId>,
            tgt_cols: Vec<ColumnId>,
            on_delete: Option<ReferentialAction>,
            on_update: Option<ReferentialAction>,
        }
        let mut groups: BTreeMap<FkGroupKey, FkGroup> = BTreeMap::new();

        for (idx, item) in items.iter().enumerate() {
            let Some(obj) = item.as_object() else {
                self.warn(
                    "smart_query_malformed_entry",
                    format!("`foreign_keys[{idx}]` is not an object; skipped"),
                );
                continue;
            };
            let src_schema = str_field(
                obj,
                &["source_schema", "table_schema", "from_schema", "schema"],
            );
            let Some(src_table) = opt_nonempty_str(
                obj,
                &[
                    "source_table",
                    "table_name",
                    "from_table",
                    "fk_table",
                    "table",
                ],
            ) else {
                self.warn(
                    "smart_query_malformed_entry",
                    format!("`foreign_keys[{idx}]` is missing source table; skipped"),
                );
                continue;
            };
            let tgt_schema = str_field(
                obj,
                &[
                    "target_schema",
                    "ref_schema",
                    "referenced_table_schema",
                    "reference_schema",
                    "to_schema",
                ],
            )
            .or(src_schema);
            let Some(tgt_table) = opt_nonempty_str(
                obj,
                &[
                    "target_table",
                    "ref_table",
                    "referenced_table_name",
                    "reference_table",
                    "to_table",
                ],
            ) else {
                self.warn(
                    "smart_query_malformed_entry",
                    format!("`foreign_keys[{idx}]` is missing target table; skipped"),
                );
                continue;
            };

            let Some(src_entity) = self.lookup_entity(src_schema, &src_table) else {
                self.warn(
                    "smart_query_unresolved_fk",
                    format!("foreign key references unknown source table `{src_table}`; skipped"),
                );
                continue;
            };
            let Some(tgt_entity) = self.lookup_entity(tgt_schema, &tgt_table) else {
                self.warn(
                    "smart_query_unresolved_fk",
                    format!("foreign key references unknown target table `{tgt_table}`; skipped"),
                );
                continue;
            };

            let src_col_names = string_list_field(
                obj,
                &["source_columns", "columns", "from_columns"],
                &[
                    "source_column",
                    "column_name",
                    "from_column",
                    "fk_column",
                    "column",
                ],
            );
            let tgt_col_names = string_list_field(
                obj,
                &["target_columns", "ref_columns", "to_columns"],
                &[
                    "target_column",
                    "ref_column",
                    "referenced_column_name",
                    "reference_column",
                    "to_column",
                ],
            );
            if src_col_names.is_empty() || src_col_names.len() != tgt_col_names.len() {
                self.warn(
                    "smart_query_malformed_entry",
                    format!("`foreign_keys[{idx}]` has mismatched or empty column pairs; skipped"),
                );
                continue;
            }

            let mut resolved_pairs = Vec::with_capacity(src_col_names.len());
            let mut unresolved = false;
            for (sc, tc) in src_col_names.iter().zip(tgt_col_names.iter()) {
                let sc_id = self
                    .column_by_key
                    .get(&(src_entity, self.normalize_key(sc)))
                    .copied();
                let tc_id = self
                    .column_by_key
                    .get(&(tgt_entity, self.normalize_key(tc)))
                    .copied();
                match (sc_id, tc_id) {
                    (Some(s), Some(t)) => resolved_pairs.push((s, t)),
                    _ => {
                        self.warn(
                            "smart_query_unresolved_fk",
                            format!(
                                "foreign key column pair `{src_table}.{sc} -> {tgt_table}.{tc}` could not be resolved; skipped"
                            ),
                        );
                        unresolved = true;
                        break;
                    }
                }
            }
            if unresolved {
                continue;
            }

            let fk_name = opt_nonempty_str(obj, &["name", "constraint_name", "fk_name"]);
            let on_delete =
                str_field(obj, &["on_delete", "delete_rule"]).and_then(parse_referential_action);
            let on_update =
                str_field(obj, &["on_update", "update_rule"]).and_then(parse_referential_action);

            let group_label = fk_name
                .clone()
                .unwrap_or_else(|| format!("__anon_fk_{idx}"));
            let group = groups
                .entry((src_entity, tgt_entity, group_label))
                .or_insert_with(|| FkGroup {
                    name: fk_name,
                    src_cols: Vec::new(),
                    tgt_cols: Vec::new(),
                    on_delete,
                    on_update,
                });
            for (s, t) in resolved_pairs {
                if !group.src_cols.contains(&s) {
                    group.src_cols.push(s);
                    group.tgt_cols.push(t);
                }
            }
        }

        for ((src_entity, tgt_entity, _), group) in groups {
            let cid = ConstraintId::from(self.ids.next_id());
            if let Some(entity) = self.diagram.entities.get_mut(&src_entity) {
                entity.constraints.insert(
                    cid,
                    Constraint {
                        id: cid,
                        kind: ConstraintKind::ForeignKey {
                            ref_entity: tgt_entity,
                            ref_columns: group.tgt_cols.clone(),
                            on_delete: group.on_delete,
                            on_update: group.on_update,
                        },
                        columns: group.src_cols.clone(),
                        name: group.name.clone(),
                        expression: None,
                        enforcement: EnforcementMeta::default(),
                    },
                );
            }
            let rel_id = RelationshipId::from(self.ids.next_id());
            let column_pairs: Vec<(ColumnId, ColumnId)> =
                group.src_cols.into_iter().zip(group.tgt_cols).collect();
            self.diagram.relationships.insert(
                rel_id,
                Relationship {
                    id: rel_id,
                    source_entity: src_entity,
                    target_entity: tgt_entity,
                    column_pairs,
                    kind: RelationshipKind::ForeignKey,
                    cardinality: Cardinality::ManyToOne,
                    on_delete: group.on_delete,
                    on_update: group.on_update,
                    provenance: Provenance::Imported {
                        source: self.source_id,
                        constraint: Some(cid),
                    },
                    constraint_name: group.name,
                },
            );
        }
    }

    fn ingest_indexes(&mut self, value: &Value) {
        let Some(items) = value.as_array() else {
            self.warn(
                "smart_query_malformed_entry",
                "`indexes` must be a JSON array; ignored",
            );
            return;
        };

        struct IndexAcc {
            name: String,
            unique: bool,
            method: Option<String>,
            predicate: Option<String>,
            keys: Vec<IndexKey>,
            seen_cols: BTreeSet<ColumnId>,
        }
        let mut grouped: BTreeMap<(EntityId, String), IndexAcc> = BTreeMap::new();

        for (idx, item) in items.iter().enumerate() {
            let Some(obj) = item.as_object() else {
                self.warn(
                    "smart_query_malformed_entry",
                    format!("`indexes[{idx}]` is not an object; skipped"),
                );
                continue;
            };
            let schema = str_field(obj, &["schema", "table_schema"]);
            let Some(table) = opt_nonempty_str(obj, &["table", "table_name"]) else {
                self.warn(
                    "smart_query_malformed_entry",
                    format!("`indexes[{idx}]` is missing a table name; skipped"),
                );
                continue;
            };
            let Some(idx_name) = opt_nonempty_str(obj, &["name", "index_name"]) else {
                self.warn(
                    "smart_query_malformed_entry",
                    format!("`indexes[{idx}]` is missing an index name; skipped"),
                );
                continue;
            };
            let Some(entity_id) = self.lookup_entity(schema, &table) else {
                self.warn(
                    "smart_query_unresolved_index",
                    format!("index `{idx_name}` references unknown table `{table}`; skipped"),
                );
                continue;
            };
            let unique = bool_field(obj, &["unique", "is_unique"]).unwrap_or(false);
            let method = opt_nonempty_str(obj, &["method", "index_type"]);
            let predicate = opt_nonempty_str(obj, &["predicate", "filter_definition"]);
            let col_names = string_list_field(
                obj,
                &["columns", "column_names"],
                &["column", "column_name"],
            );

            let acc = grouped
                .entry((entity_id, self.normalize_key(&idx_name)))
                .or_insert_with(|| IndexAcc {
                    name: idx_name.clone(),
                    unique,
                    method: method.clone(),
                    predicate: predicate.clone(),
                    keys: Vec::new(),
                    seen_cols: BTreeSet::new(),
                });
            for col_name in col_names {
                if let Some(&col_id) = self
                    .column_by_key
                    .get(&(entity_id, self.normalize_key(&col_name)))
                {
                    if acc.seen_cols.insert(col_id) {
                        acc.keys.push(IndexKey {
                            column: Some(col_id),
                            direction: None,
                            expression: None,
                        });
                    }
                } else {
                    acc.keys.push(IndexKey {
                        column: None,
                        direction: None,
                        expression: Some(col_name),
                    });
                }
            }
        }

        for ((entity_id, _), acc) in grouped {
            if acc.keys.is_empty() {
                continue;
            }
            let id = IndexId::from(self.ids.next_id());
            if let Some(entity) = self.diagram.entities.get_mut(&entity_id) {
                entity.indexes.insert(
                    id,
                    Index {
                        id,
                        name: acc.name,
                        method: acc.method,
                        keys: acc.keys,
                        includes: Vec::new(),
                        predicate: acc.predicate,
                        unique: acc.unique,
                        vendor_properties: BTreeMap::new(),
                    },
                );
            }
        }
    }

    fn ingest_enums(&mut self, value: &Value) {
        let Some(items) = value.as_array() else {
            self.warn(
                "smart_query_malformed_entry",
                "`enums` must be a JSON array; ignored",
            );
            return;
        };
        for (idx, item) in items.iter().enumerate() {
            let Some(obj) = item.as_object() else {
                self.warn(
                    "smart_query_malformed_entry",
                    format!("`enums[{idx}]` is not an object; skipped"),
                );
                continue;
            };
            let Some(name) = opt_nonempty_str(obj, &["name", "type_name", "enum_name"]) else {
                self.warn(
                    "smart_query_malformed_entry",
                    format!("`enums[{idx}]` is missing a type name; skipped"),
                );
                continue;
            };
            let schema_raw = str_field(obj, &["schema", "type_schema", "schema_name"]);
            let schema = schema_raw.map(|s| self.ensure_schema(Some(s)).0);
            let kind = match str_field(obj, &["kind"]).map(|s| s.to_ascii_lowercase()) {
                Some(ref k) if k == "domain" => CustomTypeKind::Domain,
                Some(ref k) if k == "composite" => CustomTypeKind::Composite,
                Some(ref k) if k == "opaque" => CustomTypeKind::Opaque,
                _ => CustomTypeKind::Enum,
            };
            let definition = opt_nonempty_str(obj, &["definition"]).or_else(|| {
                let vals = string_list_field(obj, &["values", "enum_values"], &[]);
                if vals.is_empty() {
                    None
                } else {
                    let quoted = vals
                        .iter()
                        .map(|v| format!("'{}'", v.replace('\'', "''")))
                        .collect::<Vec<_>>()
                        .join(", ");
                    Some(format!("AS ENUM ({quoted})"))
                }
            });
            let id = TypeId::from(self.ids.next_id());
            self.diagram.custom_types.insert(
                id,
                CustomType {
                    id,
                    schema,
                    name,
                    kind,
                    definition,
                    dependencies: Vec::new(),
                },
            );
        }
    }
}

fn string_list_field(
    obj: &serde_json::Map<String, Value>,
    array_keys: &[&str],
    scalar_keys: &[&str],
) -> Vec<String> {
    for key in array_keys {
        if let Some(val) = obj.get(*key) {
            match val {
                Value::Array(arr) => {
                    let out: Vec<String> = arr
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect();
                    if !out.is_empty() {
                        return out;
                    }
                }
                Value::String(s) => {
                    let out: Vec<String> = s
                        .split(',')
                        .map(str::trim)
                        .filter(|p| !p.is_empty())
                        .map(str::to_string)
                        .collect();
                    if !out.is_empty() {
                        return out;
                    }
                }
                _ => {}
            }
        }
    }
    for key in scalar_keys {
        if let Some(s) = obj
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return vec![s.to_string()];
        }
    }
    Vec::new()
}

/// Splits a SQL type string like `"varchar(255)"` or `"decimal(12, 2)"` into
/// `(lowercase_base, length, precision, scale)`.
fn parse_type_dimensions(raw: &str) -> (String, Option<u32>, Option<u32>, Option<i32>) {
    let trimmed = raw.trim();
    if let Some(open) = trimmed.find('(')
        && let Some(close) = trimmed[open + 1..].find(')')
    {
        let base = trimmed[..open].trim().to_ascii_lowercase();
        let inside = trimmed[open + 1..open + 1 + close].trim();
        if let Some((p, rest)) = inside.split_once(',') {
            if rest.contains(',') {
                return (base, None, None, None);
            }
            let prec = p.trim().parse::<u32>().ok();
            let scale = rest.trim().parse::<i32>().ok();
            return (base, None, prec, scale);
        }
        if let Ok(n) = inside.parse::<u32>() {
            if matches!(base.as_str(), "numeric" | "decimal" | "dec") {
                return (base, None, Some(n), None);
            }
            return (base, Some(n), None, None);
        }
        return (base, None, None, None);
    }
    (trimmed.to_ascii_lowercase(), None, None, None)
}
