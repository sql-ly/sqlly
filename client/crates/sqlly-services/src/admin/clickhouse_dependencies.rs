//! ClickHouse object-dependency queries for View Dependencies / Find Usages:
//! reads `system.tables` (`dependencies_database`, `dependencies_table`,
//! `create_table_query`, `as_select`) without touching `system.view_refreshes`
//! (which does not exist prior to ClickHouse 23.12). Refreshable materialized
//! views are still classified via `create_table_query` (`REFRESH EVERY/AFTER`).

/// Escape a ClickHouse string literal (`\` and `'` escaped).
fn ch_literal(value: &str) -> String {
    value.replace('\\', "\\\\").replace('\'', "''")
}

/// Database filter expression: explicit literal, or `currentDatabase()` when blank.
fn database_expr(schema: &str) -> String {
    if schema.is_empty() {
        "currentDatabase()".to_string()
    } else {
        format!("'{}'", ch_literal(schema))
    }
}

/// Dependency listing for `schema.name`, three columns:
/// `Direction` (`Uses` / `Used by`), `Object`, `Type`.
///
/// Uses only `system.tables` (`dependencies_database`, `dependencies_table`,
/// `as_select`, and `create_table_query`) so it runs cleanly on ClickHouse
/// < 23.12 where `system.view_refreshes` does not exist.
pub fn dependencies_sql(schema: &str, name: &str, limit: usize) -> String {
    let db = database_expr(schema);
    let name_lit = ch_literal(name);
    let cap = limit.max(1);
    format!(
        r#"SELECT Direction, Object, Type FROM (
  SELECT DISTINCT 'Used by' AS Direction,
         concat('`', d.database, '`.`', d.name, '`') AS Object,
         multiIf(
           d.engine = 'MaterializedView' AND positionCaseInsensitive(d.create_table_query, 'REFRESH ') > 0, 'REFRESHABLE MATERIALIZED VIEW',
           d.engine = 'MaterializedView', 'MATERIALIZED VIEW',
           d.engine = 'Dictionary', 'DICTIONARY',
           d.engine IN ('View', 'LiveView', 'WindowView'), 'VIEW',
           'TABLE'
         ) AS Type
  FROM system.tables AS d
  WHERE (d.database, d.name) IN (
    SELECT dep_database, dep_table FROM system.tables
    ARRAY JOIN dependencies_database AS dep_database, dependencies_table AS dep_table
    WHERE database = {db} AND name = '{name_lit}'
  )
  UNION ALL
  SELECT DISTINCT 'Uses' AS Direction,
         concat('`', src.database, '`.`', src.name, '`') AS Object,
         multiIf(
           src.engine = 'MaterializedView', 'MATERIALIZED VIEW',
           src.engine = 'Dictionary', 'DICTIONARY',
           src.engine IN ('View', 'LiveView', 'WindowView'), 'VIEW',
           'TABLE'
         ) AS Type
  FROM system.tables AS src
  ARRAY JOIN src.dependencies_database AS dep_database, src.dependencies_table AS dep_table
  WHERE dep_database = {db} AND dep_table = '{name_lit}'
  UNION ALL
  SELECT DISTINCT 'Used by' AS Direction,
         concat('`', v.database, '`.`', v.name, '`') AS Object,
         if(v.engine = 'MaterializedView', 'MATERIALIZED VIEW', 'VIEW') || ' DEFINITION MATCH' AS Type
  FROM system.tables AS v
  WHERE v.engine IN ('View', 'LiveView', 'WindowView', 'MaterializedView')
    AND NOT (v.database = {db} AND v.name = '{name_lit}')
    AND positionCaseInsensitive(v.as_select, '{name_lit}') > 0
  UNION ALL
  SELECT DISTINCT 'Uses' AS Direction,
         concat('`', t.database, '`.`', t.name, '`') AS Object,
         'TABLE DEFINITION MATCH' AS Type
  FROM system.tables AS t
  WHERE t.database = {db}
    AND t.name <> '{name_lit}'
    AND t.engine NOT IN ('View', 'LiveView', 'WindowView', 'MaterializedView')
    AND positionCaseInsensitive(
      coalesce((SELECT any(as_select) FROM system.tables WHERE database = {db} AND name = '{name_lit}'), ''),
      t.name
    ) > 0
) AS dep ORDER BY Direction, Object LIMIT {cap}"#
    )
}

/// Textual search for `name` across ClickHouse view / table DDL and SQL UDFs,
/// three columns: `Object`, `Type`, `Preview` (first 200 chars).
pub fn usages_sql(schema: &str, name: &str, limit: usize) -> String {
    let db = database_expr(schema);
    let name_lit = ch_literal(name);
    let cap = limit.max(1);
    format!(
        r#"SELECT Object, Type, Preview FROM (
  SELECT concat('`', database, '`.`', name, '`') AS Object,
         multiIf(
           engine = 'MaterializedView', 'MATERIALIZED VIEW',
           engine = 'Dictionary', 'DICTIONARY',
           engine IN ('View', 'LiveView', 'WindowView'), 'VIEW',
           'TABLE'
         ) AS Type,
         substringUTF8(if(as_select != '', as_select, create_table_query), 1, 200) AS Preview
  FROM system.tables
  WHERE database NOT IN ('system', 'INFORMATION_SCHEMA', 'information_schema')
    AND NOT (database = {db} AND name = '{name_lit}')
    AND (positionCaseInsensitive(as_select, '{name_lit}') > 0
         OR positionCaseInsensitive(create_table_query, '{name_lit}') > 0)
  UNION ALL
  SELECT name AS Object,
         'FUNCTION' AS Type,
         substringUTF8(create_query, 1, 200) AS Preview
  FROM system.functions
  WHERE origin = 'SQLUserDefined'
    AND positionCaseInsensitive(create_query, '{name_lit}') > 0
) AS u ORDER BY Object LIMIT {cap}"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dependencies_sql_avoids_view_refreshes_and_loading_dependencies() {
        let sql = dependencies_sql("analytics", "orders", 500);
        assert!(!sql.contains("view_refreshes"), "{sql}");
        assert!(!sql.contains("loading_dependencies"), "{sql}");
        assert!(sql.contains("dependencies_database"), "{sql}");
        assert!(sql.contains("create_table_query"), "{sql}");
        assert!(sql.contains("LIMIT 500"));
    }

    #[test]
    fn escapes_quotes_and_backslashes_and_defaults_empty_schema() {
        let sql = dependencies_sql("", r"weird'name\x", 10);
        assert!(sql.contains("currentDatabase()"), "{sql}");
        assert!(sql.contains(r"'weird''name\\x'"), "{sql}");
        let usages = usages_sql("", r"weird'name\x", 10);
        assert!(usages.contains(r"'weird''name\\x'"), "{usages}");
    }
}
