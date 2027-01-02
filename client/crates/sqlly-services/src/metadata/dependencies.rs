//! What uses an object and what it uses, from each engine's own catalog, and
//! a text search of stored source. Names are hostile strings: every one is
//! escaped for the literal or identifier it lands in.

use sqlly_lang::sqlmodel::{ConnectionKind, DatabaseType};

/// Double embedded single quotes so `s` is inert inside a `'…'` literal.
fn sql_literal(s: &str) -> String {
    s.replace('\'', "''")
}

/// `[name]` with embedded `]` doubled — T-SQL identifier quoting.
fn bracket_quote(s: &str) -> String {
    format!("[{}]", s.replace(']', "]]"))
}

/// `"name"` with embedded `"` doubled — PostgreSQL identifier quoting.
fn pg_quote(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

/// Body of the `OBJECT_ID(N'…')` literal for the target: bracket-quote each
/// part (so `]` cannot escape the identifier), then literal-escape (so `'`
/// cannot escape the string).
fn tds_target_literal(schema: &str, name: &str) -> String {
    let qualified = if schema.is_empty() {
        bracket_quote(name)
    } else {
        format!("{}.{}", bracket_quote(schema), bracket_quote(name))
    };
    sql_literal(&qualified)
}

/// Body of the `to_regclass('…')` literal for the target: double-quote each
/// part, then literal-escape.
fn pg_target_literal(schema: &str, name: &str) -> String {
    let qualified = if schema.is_empty() {
        pg_quote(name)
    } else {
        format!("{}.{}", pg_quote(schema), pg_quote(name))
    };
    sql_literal(&qualified)
}

/// LIKE-pattern fragment for T-SQL: backslash-escape the escape char itself
/// and the wildcards `% _ [ ]` (paired with `ESCAPE '\'`), then literal-escape.
fn tds_like_fragment(name: &str) -> String {
    sql_literal(
        &name
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_")
            .replace('[', "\\[")
            .replace(']', "\\]"),
    )
}

/// LIKE-pattern fragment for PostgreSQL: backslash is the default escape
/// character, so escape it and the `% _` wildcards, then literal-escape.
fn pg_like_fragment(name: &str) -> String {
    sql_literal(
        &name
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_"),
    )
}

/// MySQL string-literal body: backslash is an escape character under the
/// default sql_mode, so it is doubled along with the quote — a catalog name
/// ending in `\` must not swallow the closing quote.
fn mysql_literal(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\'', "''")
}

fn mysql_schema_value(schema: &str) -> String {
    if schema.is_empty() {
        "DATABASE()".to_string()
    } else {
        format!("'{}'", mysql_literal(schema))
    }
}

/// Engine-dispatched dependency listing for the target object, both
/// directions, three columns: Direction ('Uses' / 'Used by'), Object
/// (schema-qualified), Type. `None` when the engine has no server-side
/// dependency catalog wired yet (the dialog shows the capability reason).
pub fn dependencies_sql(
    db: DatabaseType,
    schema: &str,
    name: &str,
    limit: usize,
) -> Option<String> {
    match db.connection_kind() {
        ConnectionKind::Tds => {
            let target = tds_target_literal(schema, name);
            Some(format!(
                "SELECT N'Uses' AS [Direction],\n\
                 \x20      QUOTENAME(SCHEMA_NAME(o.schema_id)) + N'.' + QUOTENAME(o.name) AS [Object],\n\
                 \x20      o.type_desc AS [Type]\n\
                 FROM sys.sql_expression_dependencies d\n\
                 JOIN sys.objects o ON o.object_id = d.referenced_id\n\
                 WHERE d.referencing_id = OBJECT_ID(N'{target}')\n\
                 UNION\n\
                 SELECT N'Used by',\n\
                 \x20      QUOTENAME(SCHEMA_NAME(o.schema_id)) + N'.' + QUOTENAME(o.name),\n\
                 \x20      o.type_desc\n\
                 FROM sys.sql_expression_dependencies d\n\
                 JOIN sys.objects o ON o.object_id = d.referencing_id\n\
                 WHERE d.referenced_id = OBJECT_ID(N'{target}')\n\
                 ORDER BY [Direction], [Object];"
            ))
        }
        ConnectionKind::PostgresWire => {
            let target = pg_target_literal(schema, name);
            Some(format!(
                r#"SELECT "Direction", "Object", "Type" FROM (
  SELECT DISTINCT 'Used by' AS "Direction",
         n.nspname || '.' || c.relname AS "Object",
         CASE c.relkind WHEN 'r' THEN 'TABLE' WHEN 'p' THEN 'PARTITIONED TABLE'
              WHEN 'v' THEN 'VIEW' WHEN 'm' THEN 'MATERIALIZED VIEW'
              WHEN 'f' THEN 'FOREIGN TABLE' ELSE c.relkind::text END AS "Type"
  FROM pg_catalog.pg_depend d
  JOIN pg_catalog.pg_rewrite rw ON rw.oid = d.objid
  JOIN pg_catalog.pg_class c ON c.oid = rw.ev_class
  JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
  WHERE d.classid = 'pg_rewrite'::regclass
    AND d.refclassid = 'pg_class'::regclass
    AND d.refobjid = to_regclass('{target}')
    AND c.oid <> to_regclass('{target}')
    AND n.nspname NOT IN ('pg_catalog', 'information_schema')
  UNION
  SELECT DISTINCT 'Used by',
         n2.nspname || '.' || c2.relname,
         'FOREIGN KEY ' || con.conname
  FROM pg_catalog.pg_constraint con
  JOIN pg_catalog.pg_class c2 ON c2.oid = con.conrelid
  JOIN pg_catalog.pg_namespace n2 ON n2.oid = c2.relnamespace
  WHERE con.contype = 'f'
    AND con.confrelid = to_regclass('{target}')
    AND c2.oid <> to_regclass('{target}')
    AND n2.nspname NOT IN ('pg_catalog', 'information_schema')
  UNION
  SELECT DISTINCT 'Uses',
         n3.nspname || '.' || c3.relname,
         CASE c3.relkind WHEN 'r' THEN 'TABLE' WHEN 'p' THEN 'PARTITIONED TABLE'
              WHEN 'v' THEN 'VIEW' WHEN 'm' THEN 'MATERIALIZED VIEW'
              WHEN 'f' THEN 'FOREIGN TABLE' ELSE c3.relkind::text END
  FROM pg_catalog.pg_depend d2
  JOIN pg_catalog.pg_rewrite rw2 ON rw2.oid = d2.objid
  JOIN pg_catalog.pg_class c3 ON c3.oid = d2.refobjid
  JOIN pg_catalog.pg_namespace n3 ON n3.oid = c3.relnamespace
  WHERE d2.classid = 'pg_rewrite'::regclass
    AND d2.refclassid = 'pg_class'::regclass
    AND rw2.ev_class = to_regclass('{target}')
    AND c3.oid <> to_regclass('{target}')
    AND n3.nspname NOT IN ('pg_catalog', 'information_schema')
  UNION
  SELECT DISTINCT 'Uses',
         n4.nspname || '.' || c4.relname,
         'FOREIGN KEY ' || con2.conname
  FROM pg_catalog.pg_constraint con2
  JOIN pg_catalog.pg_class c4 ON c4.oid = con2.confrelid
  JOIN pg_catalog.pg_namespace n4 ON n4.oid = c4.relnamespace
  WHERE con2.contype = 'f'
    AND con2.conrelid = to_regclass('{target}')
    AND c4.oid <> to_regclass('{target}')
    AND n4.nspname NOT IN ('pg_catalog', 'information_schema')
) dep ORDER BY "Direction", "Object""#
            ))
        }
        ConnectionKind::MySqlWire => {
            let schema_value = mysql_schema_value(schema);
            let name = mysql_literal(name);
            Some(format!(
                r#"SELECT Direction, Object, Type FROM (
  SELECT 'Uses' AS Direction,
         CONCAT('`', referenced_table_schema, '`.`', referenced_table_name, '`') AS Object,
         CONCAT('FOREIGN KEY ', constraint_name) AS Type
  FROM information_schema.key_column_usage
  WHERE table_schema = {schema_value} AND table_name = '{name}'
    AND referenced_table_name IS NOT NULL
  UNION
  SELECT 'Used by',
         CONCAT('`', table_schema, '`.`', table_name, '`'),
         CONCAT('FOREIGN KEY ', constraint_name)
  FROM information_schema.key_column_usage
  WHERE referenced_table_schema = {schema_value} AND referenced_table_name = '{name}'
  UNION
  SELECT 'Uses',
         CONCAT('`', t.table_schema, '`.`', t.table_name, '`'),
         'VIEW DEFINITION MATCH'
  FROM information_schema.views v
  JOIN information_schema.tables t ON t.table_schema = v.table_schema AND t.table_name <> v.table_name
  WHERE v.table_schema = {schema_value} AND v.table_name = '{name}'
    AND LOCATE(LOWER(t.table_name), LOWER(COALESCE(v.view_definition, ''))) > 0
  UNION
  SELECT 'Used by', CONCAT('`', v.table_schema, '`.`', v.table_name, '`'), 'VIEW DEFINITION MATCH'
  FROM information_schema.views v
  WHERE v.table_schema = {schema_value} AND v.table_name <> '{name}'
    AND LOCATE(LOWER('{name}'), LOWER(COALESCE(v.view_definition, ''))) > 0
  UNION
  SELECT 'Used by', CONCAT('`', r.routine_schema, '`.`', r.routine_name, '`'), r.routine_type
  FROM information_schema.routines r
  WHERE r.routine_schema = {schema_value}
    AND LOCATE(LOWER('{name}'), LOWER(COALESCE(r.routine_definition, ''))) > 0
  UNION
  SELECT 'Used by', CONCAT('`', tr.trigger_schema, '`.`', tr.trigger_name, '`'), 'TRIGGER'
  FROM information_schema.triggers tr
  WHERE tr.trigger_schema = {schema_value}
    AND LOCATE(LOWER('{name}'), LOWER(COALESCE(tr.action_statement, ''))) > 0
  UNION
  SELECT 'Used by', CONCAT('`', e.event_schema, '`.`', e.event_name, '`'), 'EVENT'
  FROM information_schema.events e
  WHERE e.event_schema = {schema_value}
    AND LOCATE(LOWER('{name}'), LOWER(COALESCE(e.event_definition, ''))) > 0
) dep ORDER BY Direction, Object LIMIT {limit}"#
            ))
        }
        ConnectionKind::SqliteFile | ConnectionKind::HranaHttp => {
            let name = sql_literal(name);
            Some(format!(
                r#"WITH target AS (
  SELECT sql FROM sqlite_schema WHERE name = '{name}' AND sql IS NOT NULL LIMIT 1
)
SELECT Direction, Object, Type FROM (
  SELECT 'Uses' AS Direction, fk."table" AS Object, 'FOREIGN KEY' AS Type
  FROM pragma_foreign_key_list('{name}') fk
  UNION
  SELECT 'Used by', m.name, 'FOREIGN KEY'
  FROM sqlite_schema m
  JOIN pragma_foreign_key_list(m.name) fk
  WHERE m.type = 'table' AND lower(fk."table") = lower('{name}')
  UNION
  SELECT 'Uses', candidate.name, upper(candidate.type) || ' SQL DEFINITION MATCH'
  FROM target
  JOIN sqlite_schema candidate
    ON candidate.name <> '{name}'
   AND instr(lower(COALESCE(target.sql, '')), lower(candidate.name)) > 0
  WHERE candidate.type IN ('table', 'view')
    AND candidate.name NOT IN (SELECT fk2."table" FROM pragma_foreign_key_list('{name}') fk2)
  UNION
  SELECT 'Used by', m.name, upper(m.type) || ' SQL DEFINITION MATCH'
  FROM sqlite_schema m
  WHERE m.name <> '{name}' AND m.sql IS NOT NULL
    AND m.type IN ('table', 'view', 'trigger', 'index')
    AND instr(lower(m.sql), lower('{name}')) > 0
) dep ORDER BY Direction, Object LIMIT {limit}"#
            ))
        }
        // DuckDB records foreign keys, indexes, and sequence defaults in its
        // catalog functions; views and macros are late-bound, so their
        // source text is matched like SQLite's. `duckdb_dependencies()` is
        // deliberately not used: its OIDs join to nothing stable.
        ConnectionKind::DuckDbFile => {
            let name = sql_literal(name);
            let schema_value = duckdb_schema_value(schema);
            Some(format!(
                r#"SELECT "Direction", "Object", "Type" FROM (
  SELECT 'Uses' AS "Direction", schema_name || '.' || referenced_table AS "Object",
         'FOREIGN KEY ' || COALESCE(constraint_name, constraint_type || '_' || CAST(constraint_index AS VARCHAR)) AS "Type"
  FROM duckdb_constraints()
  WHERE database_name = current_database() AND schema_name = {schema_value}
    AND lower(table_name) = lower('{name}') AND constraint_type = 'FOREIGN KEY'
  UNION
  SELECT 'Used by', schema_name || '.' || table_name,
         'FOREIGN KEY ' || COALESCE(constraint_name, constraint_type || '_' || CAST(constraint_index AS VARCHAR))
  FROM duckdb_constraints()
  WHERE database_name = current_database() AND schema_name = {schema_value}
    AND lower(referenced_table) = lower('{name}') AND constraint_type = 'FOREIGN KEY'
  UNION
  SELECT 'Used by', schema_name || '.' || index_name, 'INDEX'
  FROM duckdb_indexes()
  WHERE database_name = current_database() AND schema_name = {schema_value}
    AND lower(table_name) = lower('{name}')
  UNION
  SELECT 'Uses', regexp_extract(column_default, 'nextval\(''([^'']+)''\)', 1), 'SEQUENCE'
  FROM duckdb_columns()
  WHERE database_name = current_database() AND schema_name = {schema_value}
    AND lower(table_name) = lower('{name}') AND column_default LIKE 'nextval(%'
  UNION
  SELECT 'Uses', t.schema_name || '.' || t.table_name, 'TABLE SQL DEFINITION MATCH'
  FROM duckdb_views() v
  JOIN duckdb_tables() t ON t.database_name = v.database_name AND NOT t.internal
  WHERE v.database_name = current_database() AND v.schema_name = {schema_value}
    AND lower(v.view_name) = lower('{name}')
    AND instr(lower(v.sql), lower(t.table_name)) > 0
  UNION
  SELECT 'Used by', schema_name || '.' || view_name, 'VIEW SQL DEFINITION MATCH'
  FROM duckdb_views()
  WHERE database_name = current_database() AND NOT internal
    AND lower(view_name) <> lower('{name}') AND instr(lower(sql), lower('{name}')) > 0
  UNION
  SELECT 'Used by', schema_name || '.' || function_name, 'MACRO SQL DEFINITION MATCH'
  FROM duckdb_functions()
  WHERE database_name = current_database() AND NOT internal
    AND function_type IN ('macro', 'table_macro')
    AND instr(lower(macro_definition), lower('{name}')) > 0
) dep ORDER BY "Direction", "Object" LIMIT {limit}"#
            ))
        }
        ConnectionKind::ClickHouseHttp => Some(
            crate::admin::clickhouse_dependencies::dependencies_sql(schema, name, limit),
        ),
        ConnectionKind::OracleNet => Some(crate::admin::oracle_dependencies::dependencies_sql(
            schema, name,
        )),
        _ => None,
    }
}

/// The schema literal for DuckDB catalog filters: the given schema, or the
/// connection's current schema when the caller has none.
fn duckdb_schema_value(schema: &str) -> String {
    if schema.is_empty() {
        "current_schema()".to_string()
    } else {
        format!("'{}'", sql_literal(schema))
    }
}

/// Engine-dispatched textual search for the object name across stored module
/// source, three columns: Object, Type, Preview (first 200 chars). `None`
/// when the engine has no server-side source catalog wired yet.
pub fn usages_sql(db: DatabaseType, schema: &str, name: &str, limit: usize) -> Option<String> {
    match db.connection_kind() {
        ConnectionKind::Tds => {
            let pattern = tds_like_fragment(name);
            Some(format!(
                "SELECT QUOTENAME(SCHEMA_NAME(o.schema_id)) + N'.' + QUOTENAME(o.name) AS [Object],\n\
                 \x20      o.type_desc AS [Type],\n\
                 \x20      LEFT(m.definition, 200) AS [Preview]\n\
                 FROM sys.sql_modules m\n\
                 JOIN sys.objects o ON o.object_id = m.object_id\n\
                 WHERE m.definition LIKE N'%{pattern}%' ESCAPE '\\'\n\
                 ORDER BY [Object];"
            ))
        }
        ConnectionKind::PostgresWire => {
            let pattern = pg_like_fragment(name);
            Some(format!(
                r#"SELECT "Object", "Type", "Preview" FROM (
  SELECT v.schemaname || '.' || v.viewname AS "Object",
         'VIEW' AS "Type",
         left(v.definition, 200) AS "Preview"
  FROM pg_catalog.pg_views v
  WHERE v.schemaname NOT IN ('pg_catalog', 'information_schema')
    AND v.definition LIKE '%{pattern}%'
  UNION ALL
  SELECT m.schemaname || '.' || m.matviewname,
         'MATERIALIZED VIEW',
         left(m.definition, 200)
  FROM pg_catalog.pg_matviews m
  WHERE m.schemaname NOT IN ('pg_catalog', 'information_schema')
    AND m.definition LIKE '%{pattern}%'
  UNION ALL
  SELECT n.nspname || '.' || p.proname,
         CASE p.prokind WHEN 'p' THEN 'PROCEDURE' WHEN 'a' THEN 'AGGREGATE'
              ELSE 'FUNCTION' END,
         left(p.prosrc, 200)
  FROM pg_catalog.pg_proc p
  JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace
  WHERE n.nspname NOT IN ('pg_catalog', 'information_schema')
    AND p.prosrc LIKE '%{pattern}%'
) u ORDER BY "Object""#
            ))
        }
        ConnectionKind::MySqlWire => {
            let schema_value = mysql_schema_value(schema);
            let name = mysql_literal(name);
            Some(format!(
                r#"SELECT Object, Type, Preview FROM (
  SELECT CONCAT('`', v.table_schema, '`.`', v.table_name, '`') AS Object,
         'VIEW' AS Type, LEFT(v.view_definition, 200) AS Preview
  FROM information_schema.views v
  WHERE v.table_schema = {schema_value}
    AND LOCATE(LOWER('{name}'), LOWER(COALESCE(v.view_definition, ''))) > 0
  UNION ALL
  SELECT CONCAT('`', r.routine_schema, '`.`', r.routine_name, '`'),
         r.routine_type, LEFT(r.routine_definition, 200)
  FROM information_schema.routines r
  WHERE r.routine_schema = {schema_value}
    AND LOCATE(LOWER('{name}'), LOWER(COALESCE(r.routine_definition, ''))) > 0
  UNION ALL
  SELECT CONCAT('`', tr.trigger_schema, '`.`', tr.trigger_name, '`'),
         'TRIGGER', LEFT(tr.action_statement, 200)
  FROM information_schema.triggers tr
  WHERE tr.trigger_schema = {schema_value}
    AND LOCATE(LOWER('{name}'), LOWER(COALESCE(tr.action_statement, ''))) > 0
  UNION ALL
  SELECT CONCAT('`', e.event_schema, '`.`', e.event_name, '`'),
         'EVENT', LEFT(e.event_definition, 200)
  FROM information_schema.events e
  WHERE e.event_schema = {schema_value}
    AND LOCATE(LOWER('{name}'), LOWER(COALESCE(e.event_definition, ''))) > 0
) usage_rows ORDER BY Object LIMIT {limit}"#
            ))
        }
        ConnectionKind::SqliteFile | ConnectionKind::HranaHttp => {
            let name = sql_literal(name);
            Some(format!(
                "SELECT name AS Object, upper(type) AS Type, substr(sql, 1, 200) AS Preview\n\
                 FROM sqlite_schema\n\
                 WHERE sql IS NOT NULL AND name <> '{name}'\n\
                 AND instr(lower(sql), lower('{name}')) > 0\n\
                 ORDER BY name LIMIT {limit}"
            ))
        }
        ConnectionKind::DuckDbFile => {
            let name = sql_literal(name);
            Some(format!(
                r#"SELECT "Object", "Type", "Preview" FROM (
  SELECT schema_name || '.' || view_name AS "Object", 'VIEW' AS "Type", left(sql, 200) AS "Preview"
  FROM duckdb_views()
  WHERE database_name = current_database() AND NOT internal
    AND lower(view_name) <> lower('{name}') AND instr(lower(sql), lower('{name}')) > 0
  UNION ALL
  SELECT schema_name || '.' || function_name, 'MACRO', left(macro_definition, 200)
  FROM duckdb_functions()
  WHERE database_name = current_database() AND NOT internal
    AND function_type IN ('macro', 'table_macro')
    AND instr(lower(macro_definition), lower('{name}')) > 0
  UNION ALL
  SELECT schema_name || '.' || table_name, 'TABLE', left(sql, 200)
  FROM duckdb_tables()
  WHERE database_name = current_database() AND NOT internal
    AND lower(table_name) <> lower('{name}') AND instr(lower(sql), lower('{name}')) > 0
) usage_rows ORDER BY "Object" LIMIT {limit}"#
            ))
        }
        ConnectionKind::ClickHouseHttp => Some(crate::admin::clickhouse_dependencies::usages_sql(
            schema, name, limit,
        )),
        ConnectionKind::OracleNet => Some(crate::admin::oracle_dependencies::usages_sql(
            schema, name, limit,
        )),
        _ => None,
    }
}
