//! Dialect-aware SQL migration script generator from a [`SchemaDiffReport`].
//!
//! Direction convention: `left` is the **current** schema and `right` is the
//! **target** (desired) schema.
//!
//! - `tables_only_right` → `CREATE TABLE` (topologically ordered, parent tables first)
//! - `tables_only_left` → `DROP TABLE` (reverse topological order, child tables first;
//!   commented out with a warning unless [`MigrationOptions::include_drops`] is `true`)
//! - `table_changes` → `ALTER TABLE` (`ADD`/`ALTER`/`DROP` column, PK changes,
//!   index create/drop, FK constraint add/drop)
//!
//! Pure Rust and wasm32-safe.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use sqlly_core::DatabaseType;
use sqlly_intel::metadata::column_properties::LostProperty;

use crate::alter::script::tds::{is_character_type, is_collation_name};
use crate::mcp::diff::{
    ColumnDiff, ColumnSnapshot, SchemaDiffReport, SchemaSnapshot, TableSchemaDiff,
    TableSnapshotInfo, only_match,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MigrationOptions {
    pub include_drops: bool,
    pub include_rollback: bool,
    pub wrap_in_transaction: bool,
}

impl Default for MigrationOptions {
    fn default() -> Self {
        Self {
            include_drops: false,
            include_rollback: true,
            wrap_in_transaction: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MigrationScript {
    pub dialect: String,
    pub up_sql: String,
    pub down_sql: Option<String>,
    pub statements_count: usize,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MigrationDialect {
    Postgres,
    MySql,
    SqlServer,
    Sqlite,
    ClickHouse,
    DuckDb,
    Oracle,
    Ansi,
}

impl MigrationDialect {
    fn from_db_type(db_type: DatabaseType) -> Self {
        match db_type {
            DatabaseType::Postgres
            | DatabaseType::CockroachDb
            | DatabaseType::YugabyteDb
            | DatabaseType::AmazonAuroraPostgres
            | DatabaseType::AmazonRdsPostgres
            | DatabaseType::AzurePostgresFlexible
            | DatabaseType::CloudSqlPostgres
            | DatabaseType::Neon
            | DatabaseType::Supabase
            | DatabaseType::WarehousePg => Self::Postgres,
            DatabaseType::MySql
            | DatabaseType::MariaDb
            | DatabaseType::AmazonAurora
            | DatabaseType::AmazonRds
            | DatabaseType::AzureMySqlFlexible
            | DatabaseType::CloudSqlMySql
            | DatabaseType::PlanetScale
            | DatabaseType::TiDb => Self::MySql,
            DatabaseType::SqlServer | DatabaseType::AzureSqlDatabase => Self::SqlServer,
            DatabaseType::Sqlite | DatabaseType::LibSql => Self::Sqlite,
            DatabaseType::ClickHouse => Self::ClickHouse,
            DatabaseType::DuckDb => Self::DuckDb,
            DatabaseType::Oracle => Self::Oracle,
            _ => Self::Ansi,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedFk {
    constraint_name: String,
    from_columns: Vec<String>,
    to_table: String,
    to_columns: Vec<String>,
}

/// Parse a foreign key descriptor formatted as `name(col -> target_table.target_col)`
/// (or compound `name(c1, c2 -> target_table.t1, target_table.t2)`).
fn parse_fk_spec(raw: &str) -> Option<ParsedFk> {
    let trimmed = raw.trim();
    let open = trimmed.find('(')?;
    let close = trimmed.rfind(')')?;
    if close <= open {
        return None;
    }
    let constraint_name = trimmed[..open].trim().to_string();
    let body = trimmed[open + 1..close].trim();
    let (lhs, rhs) = body.split_once("->")?;

    let from_columns: Vec<String> = lhs
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if from_columns.is_empty() {
        return None;
    }

    let rhs_parts: Vec<&str> = rhs
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if rhs_parts.is_empty() {
        return None;
    }

    let mut to_table = String::new();
    let mut to_columns = Vec::new();
    for part in rhs_parts {
        if let Some((tbl, col)) = part.rsplit_once('.') {
            if to_table.is_empty() {
                to_table = tbl.trim().to_string();
            }
            let c = col.trim();
            if !c.is_empty() {
                to_columns.push(c.to_string());
            }
        } else if !to_table.is_empty() {
            to_columns.push(part.to_string());
        } else {
            return None;
        }
    }

    if to_table.is_empty() || to_columns.is_empty() {
        return None;
    }

    Some(ParsedFk {
        constraint_name,
        from_columns,
        to_table,
        to_columns,
    })
}

fn quote_ident(db_type: DatabaseType, ident: &str) -> String {
    let bare = ident
        .trim()
        .trim_matches(|c| matches!(c, '"' | '`' | '[' | ']'));
    db_type.quote_identifier(bare)
}

fn quote_table(db_type: DatabaseType, table: &str) -> String {
    table
        .trim()
        .split('.')
        .map(|seg| quote_ident(db_type, seg))
        .collect::<Vec<_>>()
        .join(".")
}

fn bare_table_name(table: &str) -> &str {
    table.rsplit('.').next().unwrap_or(table).trim()
}

fn lookup_table<'a>(snapshot: &'a SchemaSnapshot, table: &str) -> Option<&'a TableSnapshotInfo> {
    only_match(&snapshot.tables, table, |(name, _)| name.as_str()).map(|(_, info)| info)
}

/// The column that a comparison wrote as its name and type. Both can hold
/// spaces.
fn lookup_column<'a>(table: &'a TableSnapshotInfo, col_spec: &str) -> Option<&'a ColumnSnapshot> {
    table.columns.iter().find(|c| {
        let data_type = col_spec
            .strip_prefix(c.name.as_str())
            .and_then(|rest| rest.strip_prefix(' '));
        data_type == Some(c.data_type.as_str())
    })
}

fn parse_column_fallback(col_spec: &str) -> ColumnSnapshot {
    let trimmed = col_spec.trim();
    match trimmed.split_once(char::is_whitespace) {
        Some((name, ty)) => ColumnSnapshot {
            name: name.trim().to_string(),
            data_type: ty.trim().to_string(),
            nullable: true,
            server: None,
        },
        None => ColumnSnapshot {
            name: trimmed.to_string(),
            data_type: "TEXT".to_string(),
            nullable: true,
            server: None,
        },
    }
}

fn parse_index_spec(spec: &str) -> (String, Vec<String>) {
    let trimmed = spec.trim();
    if let Some(open) = trimmed.find('(')
        && let Some(close) = trimmed.rfind(')')
        && close > open
    {
        let name = trimmed[..open].trim().to_string();
        let cols = trimmed[open + 1..close]
            .split(',')
            .map(|c| c.trim().to_string())
            .filter(|c| !c.is_empty())
            .collect();
        return (name, cols);
    }
    (trimmed.to_string(), Vec::new())
}

/// Topologically order `tables` so parent tables (referenced by FKs) appear
/// before child tables. Returns `(ordered_tables, had_cycle)`.
fn topological_order_tables(tables: &[String], snapshot: &SchemaSnapshot) -> (Vec<String>, bool) {
    if tables.len() <= 1 {
        return (tables.to_vec(), false);
    }

    // Map both full qualified name and bare name (lowercased) to index in `tables`.
    let mut full_to_idx: BTreeMap<String, usize> = BTreeMap::new();
    let mut bare_to_idx: BTreeMap<String, usize> = BTreeMap::new();
    for (idx, t) in tables.iter().enumerate() {
        full_to_idx.insert(t.to_ascii_lowercase(), idx);
        bare_to_idx
            .entry(bare_table_name(t).to_ascii_lowercase())
            .or_insert(idx);
    }

    let n = tables.len();
    // Edge `parent -> child` means `parent` must come before `child`.
    let mut dependents: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); n];
    let mut in_degree: Vec<usize> = vec![0; n];

    for (child_idx, tbl) in tables.iter().enumerate() {
        let Some(info) = lookup_table(snapshot, tbl) else {
            continue;
        };
        for fk_raw in &info.foreign_keys {
            let Some(fk) = parse_fk_spec(fk_raw) else {
                continue;
            };
            let target_lower = fk.to_table.to_ascii_lowercase();
            let target_bare = bare_table_name(&fk.to_table).to_ascii_lowercase();
            let parent_idx = full_to_idx
                .get(&target_lower)
                .or_else(|| bare_to_idx.get(&target_bare))
                .copied();
            if let Some(p_idx) = parent_idx
                && p_idx != child_idx
                && dependents[p_idx].insert(child_idx)
            {
                in_degree[child_idx] += 1;
            }
        }
    }

    // Kahn's algorithm with deterministic alphabetical tie-breaking.
    let mut ready: BTreeSet<(String, usize)> = BTreeSet::new();
    for (idx, &deg) in in_degree.iter().enumerate() {
        if deg == 0 {
            ready.insert((tables[idx].to_ascii_lowercase(), idx));
        }
    }

    let mut ordered = Vec::with_capacity(n);
    while let Some((_, idx)) = ready.pop_first() {
        ordered.push(tables[idx].clone());
        for &dep in &dependents[idx] {
            in_degree[dep] -= 1;
            if in_degree[dep] == 0 {
                ready.insert((tables[dep].to_ascii_lowercase(), dep));
            }
        }
    }

    let had_cycle = ordered.len() < n;
    if had_cycle {
        let mut remaining: Vec<usize> = (0..n).filter(|&i| in_degree[i] > 0).collect();
        remaining.sort_by(|&a, &b| {
            tables[a]
                .to_ascii_lowercase()
                .cmp(&tables[b].to_ascii_lowercase())
        });
        for idx in remaining {
            ordered.push(tables[idx].clone());
        }
    }

    (ordered, had_cycle)
}

fn format_column_def(
    db_type: DatabaseType,
    dialect: MigrationDialect,
    col: &ColumnSnapshot,
) -> String {
    let qname = quote_ident(db_type, &col.name);
    if dialect == MigrationDialect::ClickHouse {
        let ty = if col.nullable && !col.data_type.to_ascii_lowercase().starts_with("nullable(") {
            format!("Nullable({})", col.data_type)
        } else {
            col.data_type.clone()
        };
        return format!("{qname} {ty}");
    }
    let null_kw = if col.nullable { "NULL" } else { "NOT NULL" };
    format!("{qname} {} {null_kw}", col.data_type)
}

fn render_create_table(
    db_type: DatabaseType,
    dialect: MigrationDialect,
    table_name: &str,
    info: &TableSnapshotInfo,
    inline_fks: bool,
) -> String {
    let qtable = quote_table(db_type, table_name);
    let mut lines: Vec<String> = info
        .columns
        .iter()
        .map(|c| format!("    {}", format_column_def(db_type, dialect, c)))
        .collect();

    if !info.primary_key.is_empty() && dialect != MigrationDialect::ClickHouse {
        let pk_cols: Vec<String> = info
            .primary_key
            .iter()
            .map(|c| quote_ident(db_type, c))
            .collect();
        lines.push(format!("    PRIMARY KEY ({})", pk_cols.join(", ")));
    }

    if inline_fks {
        for fk_raw in &info.foreign_keys {
            if let Some(fk) = parse_fk_spec(fk_raw) {
                let from_cols = fk
                    .from_columns
                    .iter()
                    .map(|c| quote_ident(db_type, c))
                    .collect::<Vec<_>>()
                    .join(", ");
                let to_cols = fk
                    .to_columns
                    .iter()
                    .map(|c| quote_ident(db_type, c))
                    .collect::<Vec<_>>()
                    .join(", ");
                let qtarget = quote_table(db_type, &fk.to_table);
                if fk.constraint_name.is_empty() {
                    lines.push(format!(
                        "    FOREIGN KEY ({from_cols}) REFERENCES {qtarget} ({to_cols})"
                    ));
                } else {
                    let qname = quote_ident(db_type, &fk.constraint_name);
                    lines.push(format!(
                        "    CONSTRAINT {qname} FOREIGN KEY ({from_cols}) REFERENCES {qtarget} ({to_cols})"
                    ));
                }
            }
        }
    }

    if dialect == MigrationDialect::ClickHouse {
        let order_by = if info.primary_key.is_empty() {
            "tuple()".to_string()
        } else {
            let cols: Vec<String> = info
                .primary_key
                .iter()
                .map(|c| quote_ident(db_type, c))
                .collect();
            format!("({})", cols.join(", "))
        };
        format!(
            "CREATE TABLE {qtable} (\n{}\n) ENGINE = MergeTree()\nORDER BY {order_by};",
            lines.join(",\n")
        )
    } else {
        format!("CREATE TABLE {qtable} (\n{}\n);", lines.join(",\n"))
    }
}

fn render_add_column(
    db_type: DatabaseType,
    dialect: MigrationDialect,
    table_name: &str,
    col: &ColumnSnapshot,
) -> String {
    let qtable = quote_table(db_type, table_name);
    let col_def = format_column_def(db_type, dialect, col);
    match dialect {
        MigrationDialect::SqlServer => format!("ALTER TABLE {qtable} ADD {col_def};"),
        MigrationDialect::Oracle => format!("ALTER TABLE {qtable} ADD ({col_def});"),
        _ => format!("ALTER TABLE {qtable} ADD COLUMN {col_def};"),
    }
}

fn render_drop_column(db_type: DatabaseType, table_name: &str, col_name: &str) -> String {
    let qtable = quote_table(db_type, table_name);
    let qcol = quote_ident(db_type, col_name);
    format!("ALTER TABLE {qtable} DROP COLUMN {qcol};")
}

/// The type `ALTER COLUMN` has to name on SQL Server so that the column keeps
/// what the comparison does not show, or why it cannot be written. `current`
/// is the column in the database the script runs on. The answer is the same
/// for the way there and back, so nothing is undone that was never done.
fn sql_server_type(
    change: &ColumnDiff,
    current: Option<&ColumnSnapshot>,
    left: Option<&ColumnSnapshot>,
    right: Option<&ColumnSnapshot>,
) -> Result<String, &'static str> {
    const UNREAD: &str = "it could not be read whether the column is masked or sparse, and ALTER COLUMN removes both unless they are repeated";
    let read = |side: Option<&ColumnSnapshot>| {
        side.and_then(|column| column.server.clone())
            .filter(|server| server.lost() != Some(LostProperty::Unknown))
            .ok_or(UNREAD)
    };
    let current = read(current)?;
    let (left, right) = (read(left)?, read(right)?);
    match current.lost() {
        Some(LostProperty::Masked) => {
            return Err(
                "the column is masked, and ALTER COLUMN removes the mask unless MASKED WITH is repeated",
            );
        }
        Some(LostProperty::Sparse) => {
            return Err(
                "the column is sparse, and ALTER COLUMN removes that unless SPARSE is repeated",
            );
        }
        Some(LostProperty::Unknown) => return Err(UNREAD),
        None => {}
    }
    if left.type_hidden || right.type_hidden {
        return Err(
            "the login cannot see the column's own type, and the built-in type would replace it",
        );
    }
    if left.has_xml_schema || right.has_xml_schema {
        return Err(
            "the column is bound to an XML schema collection, which the statement would have to name",
        );
    }
    if let Some(alias) = right.alias_type {
        return Ok(alias);
    }
    match current.collation {
        Some(own) if is_character_type(&change.right_type) => {
            if !is_collation_name(&own) {
                return Err("the column's collation could not be read, and it would be lost");
            }
            Ok(format!("{} COLLATE {own}", change.right_type))
        }
        _ => Ok(change.right_type.clone()),
    }
}

/// What a column written from its type alone does not take over from the
/// target, for SQL Server.
fn not_taken_over(
    dialect: MigrationDialect,
    table_name: &str,
    col: &ColumnSnapshot,
) -> Option<String> {
    if dialect != MigrationDialect::SqlServer {
        return None;
    }
    let what = match col.server.as_ref()?.lost()? {
        LostProperty::Masked => "is masked in the target; this script does not add the mask",
        LostProperty::Sparse => "is sparse in the target; this script leaves that out",
        LostProperty::Unknown => {
            "may be masked or sparse in the target; that could not be read, and this script names neither"
        }
    };
    Some(format!("Column `{table_name}.{}` {what}.", col.name))
}

/// Add a warning to the script itself as well: whoever runs it may not see
/// the list.
/// The names of tables and columns of which it is not known which one is
/// which. No key or index that uses one is created or dropped.
struct Ambiguous<'a>(&'a SchemaDiffReport);

impl Ambiguous<'_> {
    fn table(&self, name: &str) -> bool {
        let keys = &self.0.ambiguous_table_keys;
        keys.iter().any(|key| names_table(name, key))
    }

    fn columns(&self, table: &str, columns: &[String]) -> bool {
        let of_table = |tc: &&TableSchemaDiff| names_table(table, &tc.table);
        self.0.table_changes.iter().filter(of_table).any(|tc| {
            columns.iter().any(|column| {
                // An index can have a direction behind the name.
                let column = column.trim().to_ascii_lowercase();
                let name = column.split_whitespace().next().unwrap_or_default();
                let keys = &tc.ambiguous_column_keys;
                keys.contains(&column) || keys.contains(name)
            })
        })
    }

    fn foreign_key(&self, table: &str, fk: &ParsedFk) -> bool {
        self.columns(table, &fk.from_columns)
            || self.table(&fk.to_table)
            || self.columns(&fk.to_table, &fk.to_columns)
    }
}

/// Whether `name`, with or without its schema, can mean the table `full`.
fn names_table(name: &str, full: &str) -> bool {
    let name = name.trim();
    name.eq_ignore_ascii_case(full)
        || !name.contains('.') && name.eq_ignore_ascii_case(bare_table_name(full))
}

fn left_for_its_names(what: &str, table: &str) -> String {
    format!(
        "Not changed by this script: {what} on `{table}`, because it uses a table or a column whose name differs from another one only in case."
    )
}

fn warn_in_script(warning: String, blocks: &mut Vec<String>, warnings: &mut Vec<String>) {
    let line = crate::script_set::comment_safe(&warning);
    blocks.push(format!("-- WARNING: {line}"));
    warnings.push(warning);
}

fn render_alter_column(
    db_type: DatabaseType,
    dialect: MigrationDialect,
    table_name: &str,
    change: &ColumnDiff,
    data_type: &str,
    warnings: &mut Vec<String>,
) -> Vec<String> {
    let qtable = quote_table(db_type, table_name);
    let qcol = quote_ident(db_type, &change.column);
    let null_kw = if change.right_nullable {
        "NULL"
    } else {
        "NOT NULL"
    };
    let type_changed = !change.left_type.eq_ignore_ascii_case(&change.right_type);
    let null_changed = change.left_nullable != change.right_nullable;

    match dialect {
        MigrationDialect::Postgres | MigrationDialect::DuckDb | MigrationDialect::Ansi => {
            let mut stmts = Vec::new();
            if type_changed {
                stmts.push(format!(
                    "ALTER TABLE {qtable} ALTER COLUMN {qcol} TYPE {};",
                    change.right_type
                ));
            }
            if null_changed {
                let action = if change.right_nullable {
                    "DROP NOT NULL"
                } else {
                    "SET NOT NULL"
                };
                stmts.push(format!(
                    "ALTER TABLE {qtable} ALTER COLUMN {qcol} {action};"
                ));
            }
            stmts
        }
        MigrationDialect::MySql => {
            warnings.push(format!(
                "MODIFY COLUMN replaces the whole definition of `{table_name}.{}`. The script names only the type and NULL; add the default, comment, character set, collation and other attributes the column has before you run it.",
                change.column
            ));
            vec![format!(
                "ALTER TABLE {qtable} MODIFY COLUMN {qcol} {} {null_kw};",
                change.right_type
            )]
        }
        MigrationDialect::SqlServer => vec![format!(
            "ALTER TABLE {qtable} ALTER COLUMN {qcol} {data_type} {null_kw};"
        )],
        MigrationDialect::Oracle => vec![format!(
            "ALTER TABLE {qtable} MODIFY ({qcol} {} {null_kw});",
            change.right_type
        )],
        MigrationDialect::ClickHouse => {
            let ty = if change.right_nullable
                && !change
                    .right_type
                    .to_ascii_lowercase()
                    .starts_with("nullable(")
            {
                format!("Nullable({})", change.right_type)
            } else {
                change.right_type.clone()
            };
            if null_changed {
                warnings.push(format!(
                    "ClickHouse column `{}.{}` nullability changed; verify Nullable() compatibility with sorting key.",
                    table_name, change.column
                ));
            }
            vec![format!("ALTER TABLE {qtable} MODIFY COLUMN {qcol} {ty};")]
        }
        MigrationDialect::Sqlite => {
            warnings.push(format!(
                "SQLite does not support ALTER COLUMN on `{}.{}` ({} -> {}); manual table recreation is required.",
                table_name, change.column, change.left_type, change.right_type
            ));
            Vec::new()
        }
    }
}

fn render_create_index(
    db_type: DatabaseType,
    table_name: &str,
    index_name: &str,
    cols: &[String],
) -> String {
    let qidx = quote_ident(db_type, index_name);
    let qtable = quote_table(db_type, table_name);
    let qcols: Vec<String> = cols.iter().map(|c| quote_ident(db_type, c)).collect();
    format!("CREATE INDEX {qidx} ON {qtable} ({});", qcols.join(", "))
}

fn render_drop_index(
    db_type: DatabaseType,
    dialect: MigrationDialect,
    table_name: &str,
    index_name: &str,
) -> String {
    let qidx = quote_ident(db_type, index_name);
    let qtable = quote_table(db_type, table_name);
    match dialect {
        MigrationDialect::MySql | MigrationDialect::SqlServer => {
            format!("DROP INDEX {qidx} ON {qtable};")
        }
        MigrationDialect::ClickHouse => {
            format!("ALTER TABLE {qtable} DROP INDEX {qidx};")
        }
        _ => format!("DROP INDEX {qidx};"),
    }
}

fn render_add_fk(db_type: DatabaseType, table_name: &str, fk: &ParsedFk) -> String {
    let qtable = quote_table(db_type, table_name);
    let qtarget = quote_table(db_type, &fk.to_table);
    let from_cols = fk
        .from_columns
        .iter()
        .map(|c| quote_ident(db_type, c))
        .collect::<Vec<_>>()
        .join(", ");
    let to_cols = fk
        .to_columns
        .iter()
        .map(|c| quote_ident(db_type, c))
        .collect::<Vec<_>>()
        .join(", ");
    if fk.constraint_name.is_empty() {
        format!(
            "ALTER TABLE {qtable} ADD FOREIGN KEY ({from_cols}) REFERENCES {qtarget} ({to_cols});"
        )
    } else {
        let qname = quote_ident(db_type, &fk.constraint_name);
        format!(
            "ALTER TABLE {qtable} ADD CONSTRAINT {qname} FOREIGN KEY ({from_cols}) REFERENCES {qtarget} ({to_cols});"
        )
    }
}

fn render_drop_fk(
    db_type: DatabaseType,
    dialect: MigrationDialect,
    table_name: &str,
    constraint_name: &str,
) -> String {
    let qtable = quote_table(db_type, table_name);
    let qname = quote_ident(db_type, constraint_name);
    match dialect {
        MigrationDialect::MySql => format!("ALTER TABLE {qtable} DROP FOREIGN KEY {qname};"),
        _ => format!("ALTER TABLE {qtable} DROP CONSTRAINT {qname};"),
    }
}

struct GeneratedPass {
    sql: String,
    statements_count: usize,
    warnings: Vec<String>,
}

/// `current` is the database the script runs on, for the way back as well.
fn generate_single_pass(
    diff: &SchemaDiffReport,
    left: &SchemaSnapshot,
    right: &SchemaSnapshot,
    current: &SchemaSnapshot,
    db_type: DatabaseType,
    include_drops: bool,
    wrap_in_transaction: bool,
) -> GeneratedPass {
    let dialect = MigrationDialect::from_db_type(db_type);
    let mut blocks: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut statements_count = 0usize;

    let mut push_stmt = |stmt: String, blocks: &mut Vec<String>| {
        statements_count += 1;
        blocks.push(stmt);
    };

    let ambiguous = Ambiguous(diff);

    // 1. Drop removed foreign keys on modified tables first (avoids blocking column/table drops).
    for tc in &diff.table_changes {
        for fk_raw in &tc.fks_only_left {
            let Some(fk) = parse_fk_spec(fk_raw) else {
                warnings.push(format!(
                    "Could not parse foreign key `{fk_raw}` on `{}`; skipped DROP CONSTRAINT.",
                    tc.table
                ));
                continue;
            };
            if ambiguous.foreign_key(&tc.table, &fk) {
                let what = format!("foreign key `{}`", fk.constraint_name);
                let warning = left_for_its_names(&what, &tc.table);
                warn_in_script(warning, &mut blocks, &mut warnings);
                continue;
            }
            if dialect == MigrationDialect::Sqlite {
                warnings.push(format!(
                    "SQLite does not support ALTER TABLE DROP CONSTRAINT for `{}` on `{}`; manual table recreation is required.",
                    fk.constraint_name, tc.table
                ));
                blocks.push(format!(
                    "-- WARNING (SQLite): manual table recreation required to drop FK `{}` on `{}`",
                    fk.constraint_name, tc.table
                ));
                continue;
            }
            let stmt = render_drop_fk(db_type, dialect, &tc.table, &fk.constraint_name);
            if include_drops {
                push_stmt(stmt, &mut blocks);
            } else {
                warnings.push(format!(
                    "Skipped dropping foreign key `{}` on `{}` (set include_drops=true to emit DROP statements).",
                    fk.constraint_name, tc.table
                ));
                blocks.push(skipped_drop(&stmt));
            }
        }
    }

    // 2. CREATE TABLE for tables only in right (parent tables first).
    let (ordered_creates, create_cycle) = topological_order_tables(&diff.tables_only_right, right);
    if create_cycle {
        warnings.push(
            "Circular foreign key dependency detected among new tables; foreign keys will be added after table creation.".to_string(),
        );
    }

    let mut deferred_fks: Vec<(String, ParsedFk)> = Vec::new();
    let inline_sqlite_fks = dialect == MigrationDialect::Sqlite && !create_cycle;

    for tbl in &ordered_creates {
        let Some(info) = lookup_table(right, tbl) else {
            warnings.push(format!(
                "Table `{tbl}` listed in tables_only_right was not found in target snapshot."
            ));
            continue;
        };
        for col in &info.columns {
            if let Some(warning) = not_taken_over(dialect, tbl, col) {
                warn_in_script(warning, &mut blocks, &mut warnings);
            }
        }
        push_stmt(
            render_create_table(db_type, dialect, tbl, info, inline_sqlite_fks),
            &mut blocks,
        );

        // Indexes on newly created table.
        for (idx_name, idx_cols) in &info.indexes {
            if !idx_cols.is_empty() {
                push_stmt(
                    render_create_index(db_type, tbl, idx_name, idx_cols),
                    &mut blocks,
                );
            }
        }

        // Foreign keys on newly created table (deferred after all tables exist, except inline SQLite).
        if !inline_sqlite_fks {
            for fk_raw in &info.foreign_keys {
                if let Some(fk) = parse_fk_spec(fk_raw) {
                    deferred_fks.push((tbl.clone(), fk));
                } else {
                    warnings.push(format!(
                        "Could not parse foreign key `{fk_raw}` on new table `{tbl}`."
                    ));
                }
            }
        }
    }

    if dialect == MigrationDialect::SqlServer {
        for reason in &diff.unread_reasons {
            warn_in_script(reason.clone(), &mut blocks, &mut warnings);
        }
    }

    for names in &diff.ambiguous_tables {
        let warning = format!(
            "Not changed by this script: these tables, because their names differ only in case: {names}."
        );
        warn_in_script(warning, &mut blocks, &mut warnings);
    }

    // 3. ALTER TABLE for modified tables.
    for tc in &diff.table_changes {
        for names in &tc.ambiguous_columns {
            let warning = format!(
                "Not changed by this script: in `{}`, these columns, because their names differ only in case: {names}.",
                tc.table
            );
            warn_in_script(warning, &mut blocks, &mut warnings);
        }
        let left_info = lookup_table(left, &tc.table);
        let right_info = lookup_table(right, &tc.table);

        // 3a. ADD COLUMN
        for col_spec in &tc.columns_only_right {
            let col = right_info
                .and_then(|ti| lookup_column(ti, col_spec).cloned())
                .unwrap_or_else(|| parse_column_fallback(col_spec));
            if let Some(warning) = not_taken_over(dialect, &tc.table, &col) {
                warn_in_script(warning, &mut blocks, &mut warnings);
            }
            push_stmt(
                render_add_column(db_type, dialect, &tc.table, &col),
                &mut blocks,
            );
        }

        for note in &tc.column_notes {
            let warning = format!("Not changed by this script: in `{}`, {note}.", tc.table);
            warn_in_script(warning, &mut blocks, &mut warnings);
        }

        // 3b. ALTER COLUMN
        for ch in &tc.column_changes {
            let mut data_type = ch.right_type.clone();
            if dialect == MigrationDialect::SqlServer {
                let now = lookup_table(current, &tc.table).and_then(|ti| ti.column(&ch.column));
                let before = left_info.and_then(|ti| ti.column(&ch.column));
                let target = right_info.and_then(|ti| ti.column(&ch.column));
                match sql_server_type(ch, now, before, target) {
                    Ok(known) => data_type = known,
                    Err(reason) => {
                        let warning = format!(
                            "Column `{}.{}` is not changed ({} {} -> {} {}): {reason}. Write this statement by hand.",
                            tc.table,
                            ch.column,
                            ch.left_type,
                            if ch.left_nullable { "NULL" } else { "NOT NULL" },
                            ch.right_type,
                            if ch.right_nullable {
                                "NULL"
                            } else {
                                "NOT NULL"
                            },
                        );
                        warn_in_script(warning, &mut blocks, &mut warnings);
                        continue;
                    }
                }
                if let Some(warning) =
                    target.and_then(|col| not_taken_over(dialect, &tc.table, col))
                {
                    warn_in_script(warning, &mut blocks, &mut warnings);
                }
            }
            let stmts =
                render_alter_column(db_type, dialect, &tc.table, ch, &data_type, &mut warnings);
            if stmts.is_empty() && dialect == MigrationDialect::Sqlite {
                blocks.push(format!(
                    "-- WARNING (SQLite): cannot ALTER COLUMN `{}.{}` ({} -> {}); recreate table manually",
                    tc.table, ch.column, ch.left_type, ch.right_type
                ));
            } else {
                for stmt in stmts {
                    push_stmt(stmt, &mut blocks);
                }
            }
        }

        // 3c. Primary key changes
        if let Some((old_pk, new_pk)) = &tc.primary_key_changed {
            if ambiguous.columns(&tc.table, old_pk) || ambiguous.columns(&tc.table, new_pk) {
                let warning = left_for_its_names("the primary key", &tc.table);
                warn_in_script(warning, &mut blocks, &mut warnings);
            } else if dialect == MigrationDialect::Sqlite || dialect == MigrationDialect::ClickHouse
            {
                warnings.push(format!(
                    "{} does not support altering the primary key on `{}` ({:?} -> {:?}) in place.",
                    db_type.display_name(),
                    tc.table,
                    old_pk,
                    new_pk
                ));
                blocks.push(format!(
                    "-- WARNING: cannot alter primary key on `{}` in place for {}",
                    tc.table,
                    db_type.display_name()
                ));
            } else {
                let qtable = quote_table(db_type, &tc.table);
                if !old_pk.is_empty() {
                    let drop_pk = match dialect {
                        MigrationDialect::MySql => {
                            format!("ALTER TABLE {qtable} DROP PRIMARY KEY;")
                        }
                        _ => {
                            let pk_name = format!("pk_{}", bare_table_name(&tc.table));
                            format!(
                                "ALTER TABLE {qtable} DROP CONSTRAINT {};",
                                quote_ident(db_type, &pk_name)
                            )
                        }
                    };
                    if include_drops {
                        push_stmt(drop_pk, &mut blocks);
                    } else {
                        warnings.push(format!(
                            "Skipped dropping primary key on `{}` (set include_drops=true to emit DROP statements).",
                            tc.table
                        ));
                        blocks.push(skipped_drop(&drop_pk));
                    }
                }
                if !new_pk.is_empty() {
                    let pk_cols: Vec<String> =
                        new_pk.iter().map(|c| quote_ident(db_type, c)).collect();
                    push_stmt(
                        format!(
                            "ALTER TABLE {qtable} ADD PRIMARY KEY ({});",
                            pk_cols.join(", ")
                        ),
                        &mut blocks,
                    );
                }
            }
        }

        // 3d. Indexes dropped / changed / added
        for idx_spec in &tc.indexes_only_left {
            let (idx_name, cols) = parse_index_spec(idx_spec);
            if ambiguous.columns(&tc.table, &cols) {
                let warning = left_for_its_names(&format!("index `{idx_name}`"), &tc.table);
                warn_in_script(warning, &mut blocks, &mut warnings);
                continue;
            }
            let stmt = render_drop_index(db_type, dialect, &tc.table, &idx_name);
            if include_drops {
                push_stmt(stmt, &mut blocks);
            } else {
                warnings.push(format!(
                    "Skipped dropping index `{idx_name}` on `{}` (set include_drops=true to emit DROP statements).",
                    tc.table
                ));
                blocks.push(skipped_drop(&stmt));
            }
        }

        for (idx_name, old_cols, new_cols) in &tc.index_changes {
            if ambiguous.columns(&tc.table, old_cols) || ambiguous.columns(&tc.table, new_cols) {
                let warning = left_for_its_names(&format!("index `{idx_name}`"), &tc.table);
                warn_in_script(warning, &mut blocks, &mut warnings);
                continue;
            }
            let drop_stmt = render_drop_index(db_type, dialect, &tc.table, idx_name);
            if include_drops {
                push_stmt(drop_stmt, &mut blocks);
            } else {
                warnings.push(format!(
                    "Index `{idx_name}` on `{}` changed columns; DROP INDEX was skipped because include_drops=false.",
                    tc.table
                ));
                blocks.push(skipped_drop(&drop_stmt));
            }
            if !new_cols.is_empty() {
                push_stmt(
                    render_create_index(db_type, &tc.table, idx_name, new_cols),
                    &mut blocks,
                );
            }
        }

        for idx_spec in &tc.indexes_only_right {
            let (idx_name, parsed_cols) = parse_index_spec(idx_spec);
            let cols = right_info
                .and_then(|ti| {
                    ti.indexes
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case(&idx_name))
                        .map(|(_, v)| v.clone())
                })
                .filter(|v| !v.is_empty())
                .unwrap_or(parsed_cols);
            if ambiguous.columns(&tc.table, &cols) {
                let warning = left_for_its_names(&format!("index `{idx_name}`"), &tc.table);
                warn_in_script(warning, &mut blocks, &mut warnings);
                continue;
            }
            if !cols.is_empty() {
                push_stmt(
                    render_create_index(db_type, &tc.table, &idx_name, &cols),
                    &mut blocks,
                );
            }
        }

        // 3e. DROP COLUMN (guarded by include_drops)
        for col_spec in &tc.columns_only_left {
            let col_name = left_info
                .and_then(|ti| lookup_column(ti, col_spec).map(|c| c.name.clone()))
                .unwrap_or_else(|| parse_column_fallback(col_spec).name);
            let stmt = render_drop_column(db_type, &tc.table, &col_name);
            if include_drops {
                push_stmt(stmt, &mut blocks);
            } else {
                warnings.push(format!(
                    "Skipped dropping column `{}.{col_name}` (set include_drops=true to emit DROP statements).",
                    tc.table
                ));
                blocks.push(skipped_drop(&stmt));
            }
        }

        // 3f. Collect new FKs on modified tables for step 4.
        for fk_raw in &tc.fks_only_right {
            if let Some(fk) = parse_fk_spec(fk_raw) {
                deferred_fks.push((tc.table.clone(), fk));
            } else {
                warnings.push(format!(
                    "Could not parse foreign key `{fk_raw}` on `{}`.",
                    tc.table
                ));
            }
        }
    }

    // 4. Emit ADD CONSTRAINT FOREIGN KEY after all tables and columns exist.
    for (tbl, fk) in deferred_fks {
        if ambiguous.foreign_key(&tbl, &fk) {
            let what = format!("foreign key `{}`", fk.constraint_name);
            let warning = left_for_its_names(&what, &tbl);
            warn_in_script(warning, &mut blocks, &mut warnings);
            continue;
        }
        match dialect {
            MigrationDialect::Sqlite => {
                warnings.push(format!(
                    "SQLite does not support ALTER TABLE ADD CONSTRAINT FOREIGN KEY `{}` on `{}`; manual table recreation is required.",
                    fk.constraint_name, tbl
                ));
                blocks.push(format!(
                    "-- WARNING (SQLite): manual table recreation required to add FK `{}` on `{}`",
                    fk.constraint_name, tbl
                ));
            }
            MigrationDialect::ClickHouse => {
                warnings.push(format!(
                    "ClickHouse does not enforce foreign key constraint `{}` on `{}`; skipped.",
                    fk.constraint_name, tbl
                ));
                blocks.push(format!(
                    "-- WARNING (ClickHouse): foreign key `{}` on `{}` is not supported",
                    fk.constraint_name, tbl
                ));
            }
            _ => {
                push_stmt(render_add_fk(db_type, &tbl, &fk), &mut blocks);
            }
        }
    }

    // 5. DROP TABLE for tables only in left (reverse topological order: child tables first).
    let (mut drop_order, _) = topological_order_tables(&diff.tables_only_left, left);
    drop_order.reverse();
    for tbl in &drop_order {
        let stmt = format!("DROP TABLE {};", quote_table(db_type, tbl));
        if include_drops {
            push_stmt(stmt, &mut blocks);
        } else {
            warnings.push(format!(
                "Skipped dropping table `{tbl}` (set include_drops=true to emit DROP statements)."
            ));
            blocks.push(skipped_drop(&stmt));
        }
    }

    let mut sql = String::new();
    if blocks.is_empty() {
        sql.push_str("-- No schema changes detected.\n");
        return GeneratedPass {
            sql,
            statements_count: 0,
            warnings,
        };
    }

    let emit_tx = wrap_in_transaction && statements_count > 0;
    if emit_tx {
        match dialect {
            MigrationDialect::SqlServer => sql.push_str("BEGIN TRANSACTION;\n\n"),
            MigrationDialect::MySql => {
                warnings.push(
                    "MySQL/MariaDB DDL statements cause implicit commits; transaction rollback will not undo DDL.".to_string(),
                );
                sql.push_str("START TRANSACTION;\n\n");
            }
            MigrationDialect::Oracle => {
                warnings.push(
                    "Oracle DDL statements cause implicit commits; transaction rollback will not undo DDL.".to_string(),
                );
            }
            MigrationDialect::ClickHouse => {
                warnings.push(
                    "ClickHouse does not support transactional DDL; transaction wrapper omitted."
                        .to_string(),
                );
            }
            _ => sql.push_str("BEGIN;\n\n"),
        }
    }

    sql.push_str(&blocks.join("\n\n"));
    sql.push('\n');

    if emit_tx {
        match dialect {
            MigrationDialect::SqlServer => sql.push_str("\nCOMMIT TRANSACTION;\n"),
            MigrationDialect::Oracle | MigrationDialect::ClickHouse => {}
            _ => sql.push_str("\nCOMMIT;\n"),
        }
    }

    GeneratedPass {
        sql,
        statements_count,
        warnings,
    }
}

fn invert_diff_for_rollback(diff: &SchemaDiffReport, up_included_drops: bool) -> SchemaDiffReport {
    let tables_only_left = diff.tables_only_right.clone();
    let tables_only_right = if up_included_drops {
        diff.tables_only_left.clone()
    } else {
        Vec::new()
    };

    let mut table_changes = Vec::new();
    for tc in &diff.table_changes {
        let inverted = TableSchemaDiff {
            table: tc.table.clone(),
            columns_only_left: tc.columns_only_right.clone(),
            columns_only_right: if up_included_drops {
                tc.columns_only_left.clone()
            } else {
                Vec::new()
            },
            column_changes: tc
                .column_changes
                .iter()
                .map(|c| ColumnDiff {
                    column: c.column.clone(),
                    left_type: c.right_type.clone(),
                    right_type: c.left_type.clone(),
                    left_nullable: c.right_nullable,
                    right_nullable: c.left_nullable,
                })
                .collect(),
            primary_key_changed: tc
                .primary_key_changed
                .as_ref()
                .map(|(l, r)| (r.clone(), l.clone())),
            indexes_only_left: tc.indexes_only_right.clone(),
            indexes_only_right: if up_included_drops {
                tc.indexes_only_left.clone()
            } else {
                Vec::new()
            },
            index_changes: tc
                .index_changes
                .iter()
                .map(|(name, l, r)| (name.clone(), r.clone(), l.clone()))
                .collect(),
            fks_only_left: tc.fks_only_right.clone(),
            fks_only_right: if up_included_drops {
                tc.fks_only_left.clone()
            } else {
                Vec::new()
            },
            // The way there changes none of it.
            column_notes: Vec::new(),
            ambiguous_columns: tc.ambiguous_columns.clone(),
            ambiguous_column_keys: tc.ambiguous_column_keys.clone(),
        };
        if !inverted.is_empty() {
            table_changes.push(inverted);
        }
    }

    SchemaDiffReport {
        left_label: diff.right_label.clone(),
        right_label: diff.left_label.clone(),
        tables_only_left,
        tables_only_right,
        table_changes,
        identical_tables: diff.identical_tables,
        unread_tables: diff.unread_tables,
        unread_reasons: diff.unread_reasons.clone(),
        ambiguous_tables: diff.ambiguous_tables.clone(),
        ambiguous_table_keys: diff.ambiguous_table_keys.clone(),
    }
}

/// A statement left out of the script, as a comment. A name in it can hold a
/// line break.
fn skipped_drop(statement: &str) -> String {
    let statement = crate::script_set::comment_safe(statement);
    format!("-- SKIPPED (include_drops=false): {statement}")
}

/// Generate a dialect-aware SQL migration script that transforms `left`
/// (current schema) into `right` (target schema) based on `diff`.
pub fn generate_migration_sql(
    diff: &SchemaDiffReport,
    left: &SchemaSnapshot,
    right: &SchemaSnapshot,
    db_type: DatabaseType,
    opts: &MigrationOptions,
) -> MigrationScript {
    let up = generate_single_pass(
        diff,
        left,
        right,
        left,
        db_type,
        opts.include_drops,
        opts.wrap_in_transaction,
    );

    let down_sql = if opts.include_rollback {
        let inv = invert_diff_for_rollback(diff, opts.include_drops);
        let down = generate_single_pass(
            &inv,
            right,
            left,
            left,
            db_type,
            true,
            opts.wrap_in_transaction,
        );
        Some(down.sql)
    } else {
        None
    };

    MigrationScript {
        dialect: db_type.display_name().to_string(),
        up_sql: up.sql,
        down_sql,
        statements_count: up.statements_count,
        warnings: up.warnings,
    }
}

pub fn format_migration_markdown(script: &MigrationScript) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# Migration Script ({})\n", script.dialect);
    let _ = writeln!(out, "- Dialect: `{}`", script.dialect);
    let _ = writeln!(out, "- Executable statements: {}", script.statements_count);
    let _ = writeln!(out, "- Warnings: {}", script.warnings.len());
    let _ = writeln!(
        out,
        "- Rollback included: {}\n",
        if script.down_sql.is_some() {
            "yes"
        } else {
            "no"
        }
    );

    if !script.warnings.is_empty() {
        let _ = writeln!(out, "## Warnings\n");
        for w in &script.warnings {
            let _ = writeln!(out, "- {w}");
        }
        out.push('\n');
    }

    let _ = writeln!(out, "## Up Migration\n");
    let _ = writeln!(out, "```sql\n{}\n```", script.up_sql.trim_end());

    if let Some(down) = &script.down_sql {
        let _ = writeln!(out, "\n## Down Migration (Rollback)\n");
        let _ = writeln!(out, "```sql\n{}\n```", down.trim_end());
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::diff::compute_schema_diff;
    use sqlly_intel::metadata::column_properties::ColumnProperties;

    fn known(masked: bool, sparse: bool) -> ColumnProperties {
        ColumnProperties {
            masked: Some(masked),
            sparse: Some(sparse),
            ..ColumnProperties::default()
        }
    }

    /// The scripts there and back for `phone varchar(20) NULL` that becomes
    /// `varchar(40) NOT NULL`.
    fn phone_changed(
        left: Option<ColumnProperties>,
        right: Option<ColumnProperties>,
    ) -> MigrationScript {
        let side = |label: &str, ty: &str, nullable: bool, server| {
            let mut phone = col("phone", ty, nullable);
            phone.server = server;
            let info = TableSnapshotInfo {
                columns: vec![col("id", "int", false), phone],
                ..TableSnapshotInfo::default()
            };
            snap(label, vec![("dbo.people", info)])
        };
        let left = side("now", "varchar(20)", true, left);
        let right = side("target", "varchar(40)", false, right);
        let diff = compute_schema_diff(&left, &right);
        let opts = MigrationOptions::default();
        generate_migration_sql(&diff, &left, &right, DatabaseType::SqlServer, &opts)
    }

    const ALTER_PHONE: &str = "ALTER TABLE [dbo].[people] ALTER COLUMN [phone]";

    #[test]
    fn a_column_that_would_lose_something_is_not_altered_there_or_back() {
        let plain = || Some(known(false, false));
        let hidden = ColumnProperties {
            type_hidden: true,
            ..known(false, false)
        };
        let xml = ColumnProperties {
            has_xml_schema: true,
            ..known(false, false)
        };
        for (left, right, reason) in [
            (Some(known(true, false)), plain(), "is masked"),
            (Some(known(false, true)), plain(), "is sparse"),
            (
                Some(ColumnProperties::default()),
                plain(),
                "could not be read",
            ),
            (None, plain(), "could not be read"),
            (
                plain(),
                Some(ColumnProperties::default()),
                "could not be read",
            ),
            (plain(), None, "could not be read"),
            (Some(hidden.clone()), plain(), "cannot see"),
            (plain(), Some(hidden), "cannot see"),
            (Some(xml.clone()), plain(), "XML schema"),
            (plain(), Some(xml), "XML schema"),
        ] {
            let script = phone_changed(left, right);
            let down = script.down_sql.unwrap();
            for sql in [&script.up_sql, &down] {
                assert!(!sql.contains(ALTER_PHONE), "{reason}: {sql}");
                assert!(sql.contains("-- WARNING: Column `dbo.people.phone` is not changed"));
                assert!(sql.contains(reason), "{reason}: {sql}");
            }
            assert_eq!(script.statements_count, 0);
            assert!(script.warnings.iter().any(|w| w.contains(reason)));
        }
    }

    #[test]
    fn each_of_two_columns_that_differ_in_case_has_its_own_properties() {
        let side = |ty: &str, columns: [(&str, bool); 2]| {
            let columns = columns.map(|(name, masked)| {
                let mut column = col(name, ty, true);
                column.server = Some(known(masked, false));
                column
            });
            let info = TableSnapshotInfo {
                columns: columns.to_vec(),
                ..TableSnapshotInfo::default()
            };
            snap(ty, vec![("dbo.people", info)])
        };
        for columns in [
            [("Phone", true), ("phone", false)],
            [("phone", false), ("Phone", true)],
        ] {
            let (left, right) = (side("int", columns), side("bigint", columns));
            let diff = compute_schema_diff(&left, &right);
            let opts = MigrationOptions::default();
            let script =
                generate_migration_sql(&diff, &left, &right, DatabaseType::SqlServer, &opts);
            for sql in [&script.up_sql, script.down_sql.as_ref().unwrap()] {
                assert!(sql.contains("ALTER COLUMN [phone]"), "{sql}");
                assert!(!sql.contains("ALTER COLUMN [Phone]"), "{sql}");
            }
        }
    }

    #[test]
    fn nothing_is_dropped_where_only_the_case_tells_names_apart() {
        let table = |columns: &[&str]| TableSnapshotInfo {
            columns: columns.iter().map(|name| col(name, "int", true)).collect(),
            ..TableSnapshotInfo::default()
        };
        let left = snap(
            "now",
            vec![
                ("dbo.people", table(&["Phone", "phone", "old"])),
                ("dbo.Orders", table(&["id"])),
                ("dbo.orders", table(&["id"])),
            ],
        );
        let right = snap(
            "target",
            vec![
                ("dbo.people", table(&["PHONE"])),
                ("dbo.ORDERS", table(&["id"])),
            ],
        );
        let diff = compute_schema_diff(&left, &right);
        let opts = MigrationOptions {
            include_drops: true,
            include_rollback: true,
            wrap_in_transaction: false,
        };
        let script = generate_migration_sql(&diff, &left, &right, DatabaseType::SqlServer, &opts);
        assert!(script.up_sql.contains("DROP COLUMN [old];"));
        for sql in [&script.up_sql, script.down_sql.as_ref().unwrap()] {
            assert!(!sql.contains("DROP TABLE"), "{sql}");
            assert!(!sql.contains("CREATE TABLE"), "{sql}");
            assert!(!sql.to_lowercase().contains("[phone]"), "{sql}");
        }
        for names in [
            "left `Phone`, `phone`; right `PHONE`",
            "left `dbo.Orders`, `dbo.orders`; right `dbo.ORDERS`",
        ] {
            assert!(script.up_sql.contains(names), "{}", script.up_sql);
            assert!(script.down_sql.as_ref().unwrap().contains(names));
            assert!(script.warnings.iter().any(|w| w.contains(names)));
        }
    }

    /// The database that is changed may not tell the two apart.
    #[test]
    fn a_twin_that_only_the_target_has_is_neither_created_nor_dropped() {
        let table = |columns: &[&str]| TableSnapshotInfo {
            columns: columns.iter().map(|name| col(name, "int", true)).collect(),
            ..TableSnapshotInfo::default()
        };
        let left = snap(
            "now",
            vec![
                ("dbo.People", table(&["id"])),
                ("dbo.Orders", table(&["Phone"])),
            ],
        );
        let right = snap(
            "target",
            vec![
                ("dbo.People", table(&["id"])),
                ("dbo.people", table(&["id"])),
                ("dbo.Orders", table(&["Phone", "phone"])),
            ],
        );
        let diff = compute_schema_diff(&left, &right);
        for include_drops in [false, true] {
            let opts = MigrationOptions {
                include_drops,
                include_rollback: true,
                wrap_in_transaction: false,
            };
            let script =
                generate_migration_sql(&diff, &left, &right, DatabaseType::SqlServer, &opts);
            for sql in [&script.up_sql, script.down_sql.as_ref().unwrap()] {
                for word in ["CREATE", "ADD", "DROP", "ALTER"] {
                    assert!(!sql.contains(word), "{sql}");
                }
                assert!(sql.contains("left `dbo.People`; right `dbo.People`, `dbo.people`"));
                assert!(sql.contains("left `Phone`; right `Phone`, `phone`"));
            }
        }
        // Neither is a key or an index that uses one of them.
        let with = |columns: &[&str], pk: &str, index: (&str, &str), fk: &str| {
            let mut info = table(columns);
            info.primary_key = vec![pk.to_string()];
            info.indexes = BTreeMap::from([(index.0.to_string(), vec![index.1.to_string()])]);
            info.foreign_keys = BTreeSet::from([fk.to_string()]);
            info
        };
        let left = snap(
            "now",
            vec![
                ("dbo.People", table(&["id"])),
                (
                    "dbo.Orders",
                    with(
                        &["id", "Phone"],
                        "id",
                        ("ix_a", "Phone"),
                        "fk_a(Phone -> dbo.Lines.id)",
                    ),
                ),
                ("dbo.Lines", table(&["id"])),
            ],
        );
        let mut lines = table(&["id"]);
        lines.foreign_keys = BTreeSet::from(["fk_c(id -> dbo.people.id)".to_string()]);
        let right = snap(
            "target",
            vec![
                ("dbo.People", table(&["id"])),
                ("dbo.people", table(&["id"])),
                (
                    "dbo.Orders",
                    with(
                        &["id", "Phone", "phone"],
                        "phone",
                        ("ix_b", "phone"),
                        "fk_b(phone -> dbo.Lines.id)",
                    ),
                ),
                ("dbo.Lines", lines),
            ],
        );
        let diff = compute_schema_diff(&left, &right);
        let opts = MigrationOptions {
            include_drops: true,
            include_rollback: true,
            wrap_in_transaction: false,
        };
        let script = generate_migration_sql(&diff, &left, &right, DatabaseType::SqlServer, &opts);
        for sql in [&script.up_sql, script.down_sql.as_ref().unwrap()] {
            for word in ["CREATE", "ADD", "DROP", "ALTER"] {
                assert!(!sql.contains(word), "{sql}");
            }
            for named in [
                "the primary key",
                "`ix_a`",
                "`ix_b`",
                "`fk_a`",
                "`fk_b`",
                "`fk_c`",
            ] {
                assert!(sql.contains(named), "{named}: {sql}");
            }
        }
        assert_eq!(script.statements_count, 0);

        // Twins on the left prove that it tells them apart.
        let diff = compute_schema_diff(&right, &left);
        assert!(diff.ambiguous_table_keys.is_empty());
        assert_eq!(diff.tables_only_left, vec!["dbo.people"]);
        assert!(diff.ambiguous_tables.is_empty());
    }

    #[test]
    fn a_name_with_a_space_and_a_type_with_a_comma_are_kept() {
        let info = TableSnapshotInfo {
            columns: vec![
                col("Full", "int", true),
                col("Full Name", "decimal(10,2)", false),
            ],
            ..TableSnapshotInfo::default()
        };
        let left = snap("now", vec![("dbo.people", TableSnapshotInfo::default())]);
        let right = snap("target", vec![("dbo.people", info)]);
        let diff = compute_schema_diff(&left, &right);
        let opts = MigrationOptions::default();
        let script = generate_migration_sql(&diff, &left, &right, DatabaseType::SqlServer, &opts);
        let added = "ADD [Full Name] decimal(10,2) NOT NULL;";
        assert!(script.up_sql.contains(added), "{}", script.up_sql);
        assert!(script.up_sql.contains("ADD [Full] int NULL;"));
        let down = script.down_sql.unwrap();
        assert!(down.contains("DROP COLUMN [Full Name];"), "{down}");
        assert!(down.contains("DROP COLUMN [Full];"), "{down}");
    }

    #[test]
    fn an_altered_column_keeps_its_collation_and_names_an_alias_type() {
        let plain = phone_changed(Some(known(false, false)), Some(known(false, false)));
        assert!(plain.warnings.is_empty(), "{:?}", plain.warnings);
        let expected = format!("{ALTER_PHONE} varchar(40) NOT NULL;");
        assert!(plain.up_sql.contains(&expected), "{}", plain.up_sql);

        let own = ColumnProperties {
            collation: Some("Latin1_General_BIN2".into()),
            ..known(false, false)
        };
        let script = phone_changed(Some(own.clone()), Some(known(false, false)));
        let expected = format!("{ALTER_PHONE} varchar(40) COLLATE Latin1_General_BIN2 NOT NULL;");
        assert!(script.up_sql.contains(&expected), "{}", script.up_sql);
        let down = script.down_sql.unwrap();
        let expected = format!("{ALTER_PHONE} varchar(20) COLLATE Latin1_General_BIN2 NULL;");
        assert!(down.contains(&expected), "{down}");

        // An alias type brings its own collation and takes no COLLATE.
        let alias = ColumnProperties {
            alias_type: Some("[hr].[PhoneNo]".into()),
            ..known(false, false)
        };
        let script = phone_changed(Some(own), Some(alias));
        let expected = format!("{ALTER_PHONE} [hr].[PhoneNo] NOT NULL;");
        assert!(script.up_sql.contains(&expected), "{}", script.up_sql);
    }

    #[test]
    fn a_mask_only_the_target_has_is_named() {
        let script = phone_changed(Some(known(false, false)), Some(known(true, false)));
        assert!(script.up_sql.contains(ALTER_PHONE), "{}", script.up_sql);
        assert!(script.up_sql.contains("does not add the mask"));

        let mut phone = col("phone", "varchar(20)", true);
        phone.server = Some(known(true, false));
        let info = TableSnapshotInfo {
            columns: vec![phone],
            ..TableSnapshotInfo::default()
        };
        let left = snap("now", vec![]);
        let right = snap("target", vec![("dbo.people", info)]);
        let diff = compute_schema_diff(&left, &right);
        let opts = MigrationOptions::default();
        let new = generate_migration_sql(&diff, &left, &right, DatabaseType::SqlServer, &opts);
        assert!(new.up_sql.contains("CREATE TABLE [dbo].[people]"));
        assert!(new.up_sql.contains("does not add the mask"));
        // Other engines have no such property.
        let pg = generate_migration_sql(&diff, &left, &right, DatabaseType::Postgres, &opts);
        assert!(pg.warnings.is_empty(), "{:?}", pg.warnings);
    }

    fn col(name: &str, ty: &str, nullable: bool) -> ColumnSnapshot {
        ColumnSnapshot {
            name: name.to_string(),
            data_type: ty.to_string(),
            nullable,
            server: Some(known(false, false)),
        }
    }

    fn snap(label: &str, tables: Vec<(&str, TableSnapshotInfo)>) -> SchemaSnapshot {
        SchemaSnapshot {
            label: label.to_string(),
            tables: tables
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect(),
            unread: None,
        }
    }

    #[test]
    fn creates_tables_in_parent_before_child_order() {
        let left = snap("current", vec![]);
        let right = snap(
            "target",
            vec![
                (
                    "order_items",
                    TableSnapshotInfo {
                        columns: vec![
                            col("id", "INTEGER", false),
                            col("order_id", "INTEGER", false),
                        ],
                        primary_key: vec!["id".into()],
                        indexes: BTreeMap::new(),
                        foreign_keys: BTreeSet::from([
                            "fk_items_order(order_id -> orders.id)".into()
                        ]),
                    },
                ),
                (
                    "orders",
                    TableSnapshotInfo {
                        columns: vec![
                            col("id", "INTEGER", false),
                            col("user_id", "INTEGER", false),
                        ],
                        primary_key: vec!["id".into()],
                        indexes: BTreeMap::new(),
                        foreign_keys: BTreeSet::from(
                            ["fk_orders_user(user_id -> users.id)".into()],
                        ),
                    },
                ),
                (
                    "users",
                    TableSnapshotInfo {
                        columns: vec![col("id", "INTEGER", false), col("email", "TEXT", false)],
                        primary_key: vec!["id".into()],
                        indexes: BTreeMap::from([("idx_users_email".into(), vec!["email".into()])]),
                        foreign_keys: BTreeSet::new(),
                    },
                ),
            ],
        );

        let diff = compute_schema_diff(&left, &right);
        let script = generate_migration_sql(
            &diff,
            &left,
            &right,
            DatabaseType::Postgres,
            &MigrationOptions {
                include_drops: false,
                include_rollback: true,
                wrap_in_transaction: true,
            },
        );

        let pos_users = script.up_sql.find("CREATE TABLE \"users\"").unwrap();
        let pos_orders = script.up_sql.find("CREATE TABLE \"orders\"").unwrap();
        let pos_items = script.up_sql.find("CREATE TABLE \"order_items\"").unwrap();
        let pos_fk = script
            .up_sql
            .find("ADD CONSTRAINT \"fk_orders_user\"")
            .unwrap();

        assert!(
            pos_users < pos_orders,
            "users must be created before orders"
        );
        assert!(
            pos_orders < pos_items,
            "orders must be created before order_items"
        );
        assert!(pos_items < pos_fk, "FKs must be added after tables exist");
        assert!(script.up_sql.starts_with("BEGIN;\n"));
        assert!(script.up_sql.trim_end().ends_with("COMMIT;"));
        assert_eq!(script.statements_count, 6); // 3 tables + 1 index + 2 FKs

        // Rollback drops child tables before parent tables.
        let down = script.down_sql.as_ref().unwrap();
        let d_items = down.find("DROP TABLE \"order_items\"").unwrap();
        let d_orders = down.find("DROP TABLE \"orders\"").unwrap();
        let d_users = down.find("DROP TABLE \"users\"").unwrap();
        assert!(d_items < d_orders);
        assert!(d_orders < d_users);
    }

    #[test]
    fn drops_are_guarded_by_default_and_emitted_when_enabled() {
        let left = snap(
            "current",
            vec![(
                "legacy_logs",
                TableSnapshotInfo {
                    columns: vec![col("id", "INT", false)],
                    primary_key: vec!["id".into()],
                    indexes: BTreeMap::new(),
                    foreign_keys: BTreeSet::new(),
                },
            )],
        );
        let right = snap("target", vec![]);
        let diff = compute_schema_diff(&left, &right);

        let safe = generate_migration_sql(
            &diff,
            &left,
            &right,
            DatabaseType::Postgres,
            &MigrationOptions {
                include_drops: false,
                include_rollback: false,
                wrap_in_transaction: true,
            },
        );
        assert_eq!(safe.statements_count, 0);
        assert!(
            safe.up_sql
                .contains("-- SKIPPED (include_drops=false): DROP TABLE \"legacy_logs\";")
        );
        assert!(!safe.warnings.is_empty());
        assert!(safe.down_sql.is_none());

        let destructive = generate_migration_sql(
            &diff,
            &left,
            &right,
            DatabaseType::Postgres,
            &MigrationOptions {
                include_drops: true,
                include_rollback: true,
                wrap_in_transaction: false,
            },
        );
        assert_eq!(destructive.statements_count, 1);
        assert!(destructive.up_sql.contains("DROP TABLE \"legacy_logs\";"));
        assert!(!destructive.up_sql.contains("BEGIN;"));
        assert!(
            destructive
                .down_sql
                .as_deref()
                .unwrap()
                .contains("CREATE TABLE \"legacy_logs\"")
        );
    }

    #[test]
    fn a_line_break_in_a_skipped_drop_does_not_end_the_comment() {
        for line_break in ["\r\n", "\r", "\n"] {
            let table = format!("a{line_break}DELETE FROM t;");
            let info = TableSnapshotInfo {
                columns: vec![col("id", "INT", false)],
                primary_key: vec!["id".into()],
                indexes: BTreeMap::new(),
                foreign_keys: BTreeSet::new(),
            };
            let left = snap("current", vec![(table.as_str(), info)]);
            let right = snap("target", vec![]);
            let script = generate_migration_sql(
                &compute_schema_diff(&left, &right),
                &left,
                &right,
                DatabaseType::Postgres,
                &MigrationOptions {
                    include_drops: false,
                    include_rollback: false,
                    wrap_in_transaction: true,
                },
            );
            let sql = script.up_sql;
            assert!(sql.contains("-- SKIPPED"), "{sql:?}");
            let mut lines = sql.split(['\r', '\n']);
            assert!(!lines.any(|line| line.starts_with("DELETE")), "{sql:?}");
        }
    }

    #[test]
    fn sqlite_warns_on_alter_column_and_inlines_fks_on_create() {
        let left = snap(
            "current",
            vec![(
                "users",
                TableSnapshotInfo {
                    columns: vec![col("id", "INTEGER", false), col("age", "TEXT", true)],
                    primary_key: vec!["id".into()],
                    indexes: BTreeMap::new(),
                    foreign_keys: BTreeSet::new(),
                },
            )],
        );
        let right = snap(
            "target",
            vec![
                (
                    "users",
                    TableSnapshotInfo {
                        columns: vec![
                            col("id", "INTEGER", false),
                            col("age", "INTEGER", false),
                            col("bio", "TEXT", true),
                        ],
                        primary_key: vec!["id".into()],
                        indexes: BTreeMap::new(),
                        foreign_keys: BTreeSet::new(),
                    },
                ),
                (
                    "posts",
                    TableSnapshotInfo {
                        columns: vec![
                            col("id", "INTEGER", false),
                            col("user_id", "INTEGER", false),
                        ],
                        primary_key: vec!["id".into()],
                        indexes: BTreeMap::new(),
                        foreign_keys: BTreeSet::from(["fk_posts_user(user_id -> users.id)".into()]),
                    },
                ),
            ],
        );

        let diff = compute_schema_diff(&left, &right);
        let script = generate_migration_sql(
            &diff,
            &left,
            &right,
            DatabaseType::Sqlite,
            &MigrationOptions::default(),
        );

        assert!(
            script
                .warnings
                .iter()
                .any(|w| w.contains("SQLite does not support ALTER COLUMN"))
        );
        assert!(
            script
                .up_sql
                .contains("ALTER TABLE \"users\" ADD COLUMN \"bio\" TEXT NULL;")
        );
        assert!(script.up_sql.contains(
            "CONSTRAINT \"fk_posts_user\" FOREIGN KEY (\"user_id\") REFERENCES \"users\" (\"id\")"
        ));
    }

    #[test]
    fn dialect_specific_syntax_for_mysql_mssql_oracle_clickhouse_duckdb() {
        let left = snap(
            "current",
            vec![(
                "dbo.items",
                TableSnapshotInfo {
                    columns: vec![col("id", "INT", false), col("price", "INT", true)],
                    primary_key: vec!["id".into()],
                    indexes: BTreeMap::from([("idx_old".into(), vec!["price".into()])]),
                    foreign_keys: BTreeSet::new(),
                },
            )],
        );
        let right = snap(
            "target",
            vec![(
                "dbo.items",
                TableSnapshotInfo {
                    columns: vec![
                        col("id", "INT", false),
                        col("price", "DECIMAL(10,2)", false),
                        col("sku", "VARCHAR(32)", false),
                    ],
                    primary_key: vec!["id".into()],
                    indexes: BTreeMap::new(),
                    foreign_keys: BTreeSet::new(),
                },
            )],
        );
        let diff = compute_schema_diff(&left, &right);
        let opts = MigrationOptions {
            include_drops: true,
            include_rollback: false,
            wrap_in_transaction: true,
        };

        let mssql = generate_migration_sql(&diff, &left, &right, DatabaseType::SqlServer, &opts);
        assert!(mssql.up_sql.contains("BEGIN TRANSACTION;"));
        assert!(
            mssql
                .up_sql
                .contains("ALTER TABLE [dbo].[items] ADD [sku] VARCHAR(32) NOT NULL;")
        );
        assert!(
            mssql
                .up_sql
                .contains("ALTER TABLE [dbo].[items] ALTER COLUMN [price] DECIMAL(10,2) NOT NULL;")
        );
        assert!(
            mssql
                .up_sql
                .contains("DROP INDEX [idx_old] ON [dbo].[items];")
        );
        assert!(mssql.up_sql.contains("COMMIT TRANSACTION;"));

        let mysql = generate_migration_sql(&diff, &left, &right, DatabaseType::MySql, &opts);
        assert!(mysql.up_sql.contains("START TRANSACTION;"));
        assert!(
            mysql
                .up_sql
                .contains("MODIFY COLUMN `price` DECIMAL(10,2) NOT NULL;")
        );
        let whole = |w: &String| w.contains("replaces the whole definition of `dbo.items.price`");
        assert!(mysql.warnings.iter().any(whole), "{:?}", mysql.warnings);
        assert!(
            mysql
                .up_sql
                .contains("DROP INDEX `idx_old` ON `dbo`.`items`;")
        );

        let oracle = generate_migration_sql(&diff, &left, &right, DatabaseType::Oracle, &opts);
        assert!(
            oracle
                .up_sql
                .contains("ALTER TABLE \"dbo\".\"items\" ADD (\"sku\" VARCHAR(32) NOT NULL);")
        );
        assert!(
            oracle
                .up_sql
                .contains("MODIFY (\"price\" DECIMAL(10,2) NOT NULL);")
        );

        let ch = generate_migration_sql(&diff, &left, &right, DatabaseType::ClickHouse, &opts);
        assert!(ch.up_sql.contains("MODIFY COLUMN `price` DECIMAL(10,2);"));
        assert!(
            ch.up_sql
                .contains("ALTER TABLE `dbo`.`items` DROP INDEX `idx_old`;")
        );
        assert!(!ch.up_sql.contains("BEGIN;"));

        let duck = generate_migration_sql(&diff, &left, &right, DatabaseType::DuckDb, &opts);
        assert!(
            duck.up_sql
                .contains("ALTER COLUMN \"price\" TYPE DECIMAL(10,2);")
        );
        assert!(duck.up_sql.contains("ALTER COLUMN \"price\" SET NOT NULL;"));
    }

    #[test]
    fn format_migration_markdown_includes_sections() {
        let script = MigrationScript {
            dialect: "PostgreSQL".into(),
            up_sql: "BEGIN;\n\nCREATE TABLE \"t\" (\"id\" INT NOT NULL);\n\nCOMMIT;\n".into(),
            down_sql: Some("BEGIN;\n\nDROP TABLE \"t\";\n\nCOMMIT;\n".into()),
            statements_count: 1,
            warnings: vec!["Heads up".into()],
        };
        let md = format_migration_markdown(&script);
        assert!(md.contains("# Migration Script (PostgreSQL)"));
        assert!(md.contains("## Warnings"));
        assert!(md.contains("- Heads up"));
        assert!(md.contains("## Up Migration"));
        assert!(md.contains("## Down Migration (Rollback)"));
    }
}
