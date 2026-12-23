//! Foreign-key data lineage, multi-hop join path discovery, soft-FK inference,
//! and referential-integrity orphan check SQL generation.
//!
//! Pure Rust and wasm32-safe.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use sqlly_core::{ConnectionKind, DatabaseType};

use crate::metadata::{BulkColumnRow, ForeignKeyRow, PrimaryKeyRow};

pub const DEFAULT_MAX_HOPS: usize = 5;
pub const DEFAULT_MAX_ORPHAN_CHECKS: usize = 50;
const MAX_JOIN_PATHS_RETURNED: usize = 16;
const ORPHAN_SAMPLE_LIMIT: usize = 10;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct JoinHop {
    pub from_schema: String,
    pub from_table: String,
    pub from_column: String,
    pub to_schema: String,
    pub to_table: String,
    pub to_column: String,
    pub constraint_name: String,
    /// `"outbound"` when following a foreign key from child to parent, or
    /// `"inbound"` when traversing from parent to child.
    pub direction: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JoinPathResult {
    pub from_table: String,
    pub to_table: String,
    pub paths: Vec<Vec<JoinHop>>,
    pub suggested_sql: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SoftFkCandidate {
    pub from_schema: String,
    pub from_table: String,
    pub from_column: String,
    pub to_schema: String,
    pub to_table: String,
    pub to_column: String,
    pub confidence: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrphanCheckSpec {
    pub constraint_name: String,
    pub child_schema: String,
    pub child_table: String,
    pub child_column: String,
    pub parent_schema: String,
    pub parent_table: String,
    pub parent_column: String,
    pub is_soft_fk: bool,
    pub count_sql: String,
    pub sample_sql: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrphanFinding {
    pub constraint_name: String,
    pub child_table: String,
    pub child_column: String,
    pub parent_table: String,
    pub parent_column: String,
    pub is_soft_fk: bool,
    pub orphan_count: u64,
    pub sample_keys: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReferentialIntegrityReport {
    pub checks_run: usize,
    pub total_orphans: u64,
    pub findings: Vec<OrphanFinding>,
    pub soft_fks_detected: usize,
}

type NodeKey = (String, String);

fn node_key(schema: &str, table: &str) -> NodeKey {
    (
        schema.trim().to_ascii_lowercase(),
        table.trim().to_ascii_lowercase(),
    )
}

fn qualified_name(schema: &str, table: &str) -> String {
    if schema.trim().is_empty() {
        table.trim().to_string()
    } else {
        format!("{}.{}", schema.trim(), table.trim())
    }
}

fn table_matches_query(schema: &str, table: &str, query: &str) -> bool {
    let q = query
        .trim()
        .trim_matches(|c| matches!(c, '"' | '`' | '[' | ']'));
    if q.is_empty() {
        return false;
    }
    if let Some((qs, qt)) = q.rsplit_once('.') {
        let qs_clean = qs
            .trim()
            .trim_matches(|c| matches!(c, '"' | '`' | '[' | ']'));
        let qt_clean = qt
            .trim()
            .trim_matches(|c| matches!(c, '"' | '`' | '[' | ']'));
        schema.trim().eq_ignore_ascii_case(qs_clean) && table.trim().eq_ignore_ascii_case(qt_clean)
    } else {
        table.trim().eq_ignore_ascii_case(q)
    }
}

fn quote_qualified_table(db_type: DatabaseType, schema: &str, table: &str) -> String {
    let clean_table = table
        .trim()
        .trim_matches(|c| matches!(c, '"' | '`' | '[' | ']'));
    let clean_schema = schema
        .trim()
        .trim_matches(|c| matches!(c, '"' | '`' | '[' | ']'));
    if clean_schema.is_empty() {
        db_type.quote_identifier(clean_table)
    } else {
        format!(
            "{}.{}",
            db_type.quote_identifier(clean_schema),
            db_type.quote_identifier(clean_table)
        )
    }
}

fn build_suggested_join_sql(path: &[JoinHop]) -> Option<String> {
    let first = path.first()?;
    let mut sql = String::new();
    let _ = writeln!(sql, "SELECT *");
    let _ = writeln!(
        sql,
        "FROM {} AS t0",
        qualified_name(&first.from_schema, &first.from_table)
    );
    for (i, hop) in path.iter().enumerate() {
        let prev_alias = format!("t{i}");
        let next_alias = format!("t{}", i + 1);
        let _ = writeln!(
            sql,
            "JOIN {} AS {next_alias} ON {prev_alias}.{} = {next_alias}.{}",
            qualified_name(&hop.to_schema, &hop.to_table),
            hop.from_column,
            hop.to_column
        );
    }
    Some(sql.trim_end().to_string())
}

/// Find shortest multi-hop join path(s) between `from_table` and `to_table`
/// over the undirected foreign-key graph using BFS.
pub fn find_join_paths(
    fks: &[ForeignKeyRow],
    from_table: &str,
    to_table: &str,
    max_hops: usize,
) -> JoinPathResult {
    let effective_max_hops = if max_hops == 0 {
        DEFAULT_MAX_HOPS
    } else {
        max_hops
    };

    // Build undirected adjacency list and collect known nodes.
    let mut adj: BTreeMap<NodeKey, Vec<JoinHop>> = BTreeMap::new();
    let mut nodes: BTreeMap<NodeKey, (String, String)> = BTreeMap::new();

    for fk in fks {
        let from_k = node_key(&fk.from_schema, &fk.from_table);
        let to_k = node_key(&fk.to_schema, &fk.to_table);
        nodes
            .entry(from_k.clone())
            .or_insert_with(|| (fk.from_schema.clone(), fk.from_table.clone()));
        nodes
            .entry(to_k.clone())
            .or_insert_with(|| (fk.to_schema.clone(), fk.to_table.clone()));

        adj.entry(from_k.clone()).or_default().push(JoinHop {
            from_schema: fk.from_schema.clone(),
            from_table: fk.from_table.clone(),
            from_column: fk.from_column.clone(),
            to_schema: fk.to_schema.clone(),
            to_table: fk.to_table.clone(),
            to_column: fk.to_column.clone(),
            constraint_name: fk.constraint_name.clone(),
            direction: "outbound".to_string(),
        });

        adj.entry(to_k).or_default().push(JoinHop {
            from_schema: fk.to_schema.clone(),
            from_table: fk.to_table.clone(),
            from_column: fk.to_column.clone(),
            to_schema: fk.from_schema.clone(),
            to_table: fk.from_table.clone(),
            to_column: fk.from_column.clone(),
            constraint_name: fk.constraint_name.clone(),
            direction: "inbound".to_string(),
        });
    }

    for edges in adj.values_mut() {
        edges.sort_by(|a, b| {
            (
                a.to_schema.to_ascii_lowercase(),
                a.to_table.to_ascii_lowercase(),
                a.constraint_name.to_ascii_lowercase(),
                a.from_column.to_ascii_lowercase(),
                a.to_column.to_ascii_lowercase(),
                &a.direction,
            )
                .cmp(&(
                    b.to_schema.to_ascii_lowercase(),
                    b.to_table.to_ascii_lowercase(),
                    b.constraint_name.to_ascii_lowercase(),
                    b.from_column.to_ascii_lowercase(),
                    b.to_column.to_ascii_lowercase(),
                    &b.direction,
                ))
        });
        edges.dedup();
    }

    let start_nodes: Vec<NodeKey> = nodes
        .iter()
        .filter(|(_, (s, t))| table_matches_query(s, t, from_table))
        .map(|(k, _)| k.clone())
        .collect();
    let target_nodes: BTreeSet<NodeKey> = nodes
        .iter()
        .filter(|(_, (s, t))| table_matches_query(s, t, to_table))
        .map(|(k, _)| k.clone())
        .collect();

    if start_nodes.is_empty() || target_nodes.is_empty() {
        return JoinPathResult {
            from_table: from_table.to_string(),
            to_table: to_table.to_string(),
            paths: Vec::new(),
            suggested_sql: None,
        };
    }

    // If start and target overlap on the exact same node, no join hops are needed.
    if start_nodes.iter().any(|k| target_nodes.contains(k)) {
        return JoinPathResult {
            from_table: from_table.to_string(),
            to_table: to_table.to_string(),
            paths: Vec::new(),
            suggested_sql: None,
        };
    }

    let mut queue: VecDeque<(NodeKey, Vec<JoinHop>, BTreeSet<NodeKey>)> = VecDeque::new();
    for start in start_nodes {
        let mut visited = BTreeSet::new();
        visited.insert(start.clone());
        queue.push_back((start, Vec::new(), visited));
    }

    let mut shortest_len: Option<usize> = None;
    let mut paths: Vec<Vec<JoinHop>> = Vec::new();

    while let Some((curr, path, visited)) = queue.pop_front() {
        if let Some(best) = shortest_len
            && path.len() >= best
        {
            continue;
        }
        if path.len() >= effective_max_hops {
            continue;
        }
        let Some(edges) = adj.get(&curr) else {
            continue;
        };
        for hop in edges {
            let next_key = node_key(&hop.to_schema, &hop.to_table);
            if visited.contains(&next_key) {
                continue;
            }
            let mut next_path = path.clone();
            next_path.push(hop.clone());
            if target_nodes.contains(&next_key) {
                let len = next_path.len();
                match shortest_len {
                    None => {
                        shortest_len = Some(len);
                        paths.push(next_path);
                    }
                    Some(best) if len == best && paths.len() < MAX_JOIN_PATHS_RETURNED => {
                        paths.push(next_path);
                    }
                    _ => {}
                }
            } else if shortest_len.is_none() && next_path.len() < effective_max_hops {
                let mut next_visited = visited.clone();
                next_visited.insert(next_key.clone());
                queue.push_back((next_key, next_path, next_visited));
            }
        }
    }

    let suggested_sql = paths.first().and_then(|p| build_suggested_join_sql(p));

    JoinPathResult {
        from_table: from_table.to_string(),
        to_table: to_table.to_string(),
        paths,
        suggested_sql,
    }
}

pub fn format_join_path_markdown(result: &JoinPathResult) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "# Join Path: `{}` → `{}`\n",
        result.from_table, result.to_table
    );

    if result.paths.is_empty() {
        let _ = writeln!(
            out,
            "No foreign-key join path found between `{}` and `{}`.",
            result.from_table, result.to_table
        );
        return out;
    }

    let hops = result.paths[0].len();
    let _ = writeln!(
        out,
        "Found {} shortest path(s) ({} hop{}).\n",
        result.paths.len(),
        hops,
        if hops == 1 { "" } else { "s" }
    );

    for (idx, path) in result.paths.iter().enumerate() {
        let _ = writeln!(out, "## Path {}\n", idx + 1);
        for (step, hop) in path.iter().enumerate() {
            let from_q = qualified_name(&hop.from_schema, &hop.from_table);
            let to_q = qualified_name(&hop.to_schema, &hop.to_table);
            let _ = writeln!(
                out,
                "{}. `{from_q}.{}` → `{to_q}.{}` ({}, constraint `{}`)",
                step + 1,
                hop.from_column,
                hop.to_column,
                hop.direction,
                hop.constraint_name
            );
        }
        out.push('\n');
    }

    if let Some(sql) = &result.suggested_sql {
        let _ = writeln!(out, "## Suggested SQL\n");
        let _ = writeln!(out, "```sql\n{sql}\n```");
    }

    out
}

/// Extract the candidate entity stem from a column name like `user_id`,
/// `order_item_id`, `customerId`, or `account_uuid`.
/// Returns `(stem_lowercase, is_direct)` where `is_direct` is true for clean
/// `<entity>_id` / `<entity>Id` patterns.
fn extract_fk_stems(col_name: &str) -> Vec<(String, bool)> {
    let trimmed = col_name.trim();
    let lower = trimmed.to_ascii_lowercase();
    let mut stems = Vec::new();

    // Snake-case suffixes.
    for suffix in ["_id", "_uuid", "_key"] {
        if let Some(prefix) = lower.strip_suffix(suffix)
            && !prefix.is_empty()
        {
            stems.push((prefix.to_string(), true));
            // Also try trailing segment for role-prefixed names like `created_by_user_id`.
            if let Some((_, tail)) = prefix.rsplit_once('_')
                && tail.len() >= 2
            {
                stems.push((tail.to_string(), false));
            }
            return stems;
        }
    }

    // CamelCase suffixes: `customerId`, `orderItemId`, `userUuid`.
    for suffix in ["Id", "ID", "Uuid", "UUID"] {
        if let Some(prefix) = trimmed.strip_suffix(suffix)
            && !prefix.is_empty()
            && !prefix.ends_with('_')
        {
            let snake = camel_to_snake(prefix);
            if !snake.is_empty() {
                stems.push((snake.clone(), true));
                if let Some((_, tail)) = snake.rsplit_once('_')
                    && tail.len() >= 2
                {
                    stems.push((tail.to_string(), false));
                }
            }
            return stems;
        }
    }

    stems
}

fn camel_to_snake(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 4);
    for (i, ch) in input.chars().enumerate() {
        if ch.is_ascii_uppercase() {
            if i > 0 && !out.ends_with('_') {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch.to_ascii_lowercase());
        }
    }
    out
}

fn stem_matches_table_name(stem: &str, table_lower: &str) -> bool {
    if stem.is_empty() || table_lower.is_empty() {
        return false;
    }
    if table_lower == stem {
        return true;
    }
    // Regular plural: user -> users
    if table_lower.len() == stem.len() + 1
        && table_lower.starts_with(stem)
        && table_lower.ends_with('s')
    {
        return true;
    }
    // -es plural: address -> addresses, status -> statuses
    if table_lower.len() == stem.len() + 2
        && table_lower.starts_with(stem)
        && table_lower.ends_with("es")
    {
        return true;
    }
    // -y -> -ies: category -> categories, company -> companies
    if let Some(root) = stem.strip_suffix('y')
        && !root.is_empty()
        && table_lower.len() == root.len() + 3
        && table_lower.starts_with(root)
        && table_lower.ends_with("ies")
    {
        return true;
    }
    // Underscore-insensitive match: order_item -> orderitems / order_items
    let stem_flat = stem.replace('_', "");
    let table_flat = table_lower.replace('_', "");
    if stem_flat != stem || table_flat != table_lower {
        if table_flat == stem_flat {
            return true;
        }
        if table_flat.len() == stem_flat.len() + 1
            && table_flat.starts_with(&stem_flat)
            && table_flat.ends_with('s')
        {
            return true;
        }
    }
    false
}

/// Detect likely "soft" (undeclared) foreign keys by matching column naming
/// conventions (`user_id`, `order_id`, `customerId`, etc.) against tables and
/// primary keys in the schema.
pub fn detect_soft_fks(
    columns: &[BulkColumnRow],
    existing_fks: &[ForeignKeyRow],
    pks: &[PrimaryKeyRow],
) -> Vec<SoftFkCandidate> {
    let declared_fk_cols: BTreeSet<(String, String, String)> = existing_fks
        .iter()
        .map(|fk| {
            (
                fk.from_schema.trim().to_ascii_lowercase(),
                fk.from_table.trim().to_ascii_lowercase(),
                fk.from_column.trim().to_ascii_lowercase(),
            )
        })
        .collect();

    // Group PKs per table (sorted by key_ordinal).
    let mut pk_map: BTreeMap<NodeKey, Vec<(i64, String)>> = BTreeMap::new();
    for pk in pks {
        pk_map
            .entry(node_key(&pk.schema, &pk.table))
            .or_default()
            .push((pk.key_ordinal, pk.column.clone()));
    }
    let pk_cols: BTreeMap<NodeKey, Vec<String>> = pk_map
        .into_iter()
        .map(|(k, mut v)| {
            v.sort_by_key(|(ord, _)| *ord);
            (k, v.into_iter().map(|(_, c)| c).collect())
        })
        .collect();

    // Collect table metadata: original (schema, table) and column names.
    struct TableMeta {
        schema: String,
        table: String,
        columns: Vec<String>,
    }
    let mut tables: BTreeMap<NodeKey, TableMeta> = BTreeMap::new();
    for col in columns {
        let key = node_key(&col.schema, &col.object);
        let entry = tables.entry(key).or_insert_with(|| TableMeta {
            schema: col.schema.clone(),
            table: col.object.clone(),
            columns: Vec::new(),
        });
        entry.columns.push(col.column.clone());
    }

    let mut results = Vec::new();
    let mut seen: BTreeSet<(String, String, String)> = BTreeSet::new();

    for col in columns {
        let src_key = node_key(&col.schema, &col.object);
        let col_lower = col.column.trim().to_ascii_lowercase();
        let fk_triple = (src_key.0.clone(), src_key.1.clone(), col_lower.clone());

        if declared_fk_cols.contains(&fk_triple) || seen.contains(&fk_triple) {
            continue;
        }

        // Skip if this column is the sole primary key of its own table.
        if let Some(src_pks) = pk_cols.get(&src_key)
            && src_pks.len() == 1
            && src_pks[0].eq_ignore_ascii_case(&col.column)
        {
            continue;
        }

        let stems = extract_fk_stems(&col.column);
        if stems.is_empty() {
            continue;
        }

        let mut best_match: Option<(&TableMeta, String, &'static str, u8)> = None;

        for (stem, is_direct) in &stems {
            for (tgt_key, tgt_meta) in &tables {
                if !stem_matches_table_name(stem, &tgt_key.1) {
                    continue;
                }
                // Avoid flagging `users.user_id -> users.user_id` when it's a self-PK or same column.
                if *tgt_key == src_key && *is_direct {
                    continue;
                }

                // Determine target column (prefer single-column PK, else `id`, else `<stem>_id`).
                let (tgt_col, has_pk) = if let Some(tpks) = pk_cols.get(tgt_key)
                    && tpks.len() == 1
                {
                    (tpks[0].clone(), true)
                } else if let Some(id_col) = tgt_meta
                    .columns
                    .iter()
                    .find(|c| c.eq_ignore_ascii_case("id"))
                {
                    (id_col.clone(), false)
                } else if let Some(same_col) = tgt_meta
                    .columns
                    .iter()
                    .find(|c| c.eq_ignore_ascii_case(&col.column))
                {
                    (same_col.clone(), false)
                } else {
                    continue;
                };

                let same_schema = tgt_key.0 == src_key.0;
                let (confidence, score) = match (*is_direct, has_pk, same_schema) {
                    (true, true, true) => ("high", 4),
                    (true, true, false) => ("high", 3),
                    (true, false, true) => ("medium", 2),
                    _ => ("low", 1),
                };

                if best_match
                    .as_ref()
                    .is_none_or(|(_, _, _, best_score)| score > *best_score)
                {
                    best_match = Some((tgt_meta, tgt_col, confidence, score));
                }
            }
            if best_match.is_some() {
                break;
            }
        }

        if let Some((tgt_meta, tgt_col, confidence, _)) = best_match {
            seen.insert(fk_triple);
            results.push(SoftFkCandidate {
                from_schema: col.schema.clone(),
                from_table: col.object.clone(),
                from_column: col.column.clone(),
                to_schema: tgt_meta.schema.clone(),
                to_table: tgt_meta.table.clone(),
                to_column: tgt_col,
                confidence: confidence.to_string(),
            });
        }
    }

    results.sort_by(|a, b| {
        (
            a.from_schema.to_ascii_lowercase(),
            a.from_table.to_ascii_lowercase(),
            a.from_column.to_ascii_lowercase(),
            a.to_schema.to_ascii_lowercase(),
            a.to_table.to_ascii_lowercase(),
        )
            .cmp(&(
                b.from_schema.to_ascii_lowercase(),
                b.from_table.to_ascii_lowercase(),
                b.from_column.to_ascii_lowercase(),
                b.to_schema.to_ascii_lowercase(),
                b.to_table.to_ascii_lowercase(),
            ))
    });

    results
}

fn build_orphan_sql_pair(
    db_type: DatabaseType,
    child_schema: &str,
    child_table: &str,
    child_col: &str,
    parent_schema: &str,
    parent_table: &str,
    parent_col: &str,
) -> (String, String) {
    let qchild = quote_qualified_table(db_type, child_schema, child_table);
    let qparent = quote_qualified_table(db_type, parent_schema, parent_table);
    let qcc = db_type.quote_identifier(child_col.trim());
    let qpc = db_type.quote_identifier(parent_col.trim());

    let join_where = format!(
        "FROM {qchild} c LEFT JOIN {qparent} p ON c.{qcc} = p.{qpc} WHERE c.{qcc} IS NOT NULL AND p.{qpc} IS NULL"
    );
    let count_sql = format!("SELECT COUNT(*) AS orphan_count {join_where}");
    let sample_sql = match db_type.connection_kind() {
        ConnectionKind::Tds => {
            format!("SELECT DISTINCT TOP {ORPHAN_SAMPLE_LIMIT} c.{qcc} {join_where}")
        }
        ConnectionKind::OracleNet => {
            format!(
                "SELECT DISTINCT c.{qcc} {join_where} FETCH FIRST {ORPHAN_SAMPLE_LIMIT} ROWS ONLY"
            )
        }
        _ => format!("SELECT DISTINCT c.{qcc} {join_where} LIMIT {ORPHAN_SAMPLE_LIMIT}"),
    };
    (count_sql, sample_sql)
}

/// Build dialect-quoted SQL checks for orphaned child rows across declared FKs
/// and inferred soft FKs.
pub fn build_orphan_check_specs(
    fks: &[ForeignKeyRow],
    soft_fks: &[SoftFkCandidate],
    db_type: DatabaseType,
    table_filter: Option<&str>,
    max_checks: usize,
) -> Vec<OrphanCheckSpec> {
    let limit = if max_checks == 0 {
        DEFAULT_MAX_ORPHAN_CHECKS
    } else {
        max_checks
    };
    let filter = table_filter.map(str::trim).filter(|s| !s.is_empty());

    let mut specs = Vec::new();

    for fk in fks {
        if specs.len() >= limit {
            break;
        }
        if let Some(f) = filter
            && !table_matches_query(&fk.from_schema, &fk.from_table, f)
            && !table_matches_query(&fk.to_schema, &fk.to_table, f)
        {
            continue;
        }
        let (count_sql, sample_sql) = build_orphan_sql_pair(
            db_type,
            &fk.from_schema,
            &fk.from_table,
            &fk.from_column,
            &fk.to_schema,
            &fk.to_table,
            &fk.to_column,
        );
        specs.push(OrphanCheckSpec {
            constraint_name: fk.constraint_name.clone(),
            child_schema: fk.from_schema.clone(),
            child_table: fk.from_table.clone(),
            child_column: fk.from_column.clone(),
            parent_schema: fk.to_schema.clone(),
            parent_table: fk.to_table.clone(),
            parent_column: fk.to_column.clone(),
            is_soft_fk: false,
            count_sql,
            sample_sql,
        });
    }

    for sfk in soft_fks {
        if specs.len() >= limit {
            break;
        }
        if let Some(f) = filter
            && !table_matches_query(&sfk.from_schema, &sfk.from_table, f)
            && !table_matches_query(&sfk.to_schema, &sfk.to_table, f)
        {
            continue;
        }
        let (count_sql, sample_sql) = build_orphan_sql_pair(
            db_type,
            &sfk.from_schema,
            &sfk.from_table,
            &sfk.from_column,
            &sfk.to_schema,
            &sfk.to_table,
            &sfk.to_column,
        );
        specs.push(OrphanCheckSpec {
            constraint_name: format!("soft_fk_{}_{}", sfk.from_table, sfk.from_column),
            child_schema: sfk.from_schema.clone(),
            child_table: sfk.from_table.clone(),
            child_column: sfk.from_column.clone(),
            parent_schema: sfk.to_schema.clone(),
            parent_table: sfk.to_table.clone(),
            parent_column: sfk.to_column.clone(),
            is_soft_fk: true,
            count_sql,
            sample_sql,
        });
    }

    specs
}

pub fn format_referential_integrity_markdown(report: &ReferentialIntegrityReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# Referential Integrity Report\n");
    let _ = writeln!(out, "- Checks run: {}", report.checks_run);
    let _ = writeln!(out, "- Total orphaned rows: {}", report.total_orphans);
    let _ = writeln!(out, "- Soft FKs detected: {}\n", report.soft_fks_detected);

    if report.findings.is_empty() {
        let _ = writeln!(
            out,
            "No orphaned rows detected across the checked relationships."
        );
        return out;
    }

    let _ = writeln!(out, "## Findings\n");
    let _ = writeln!(
        out,
        "| Constraint | Kind | Child | Parent | Orphans | Sample Keys |"
    );
    let _ = writeln!(out, "| --- | --- | --- | --- | ---: | --- |");
    for f in &report.findings {
        let kind = if f.is_soft_fk { "soft" } else { "declared" };
        let samples = if f.sample_keys.is_empty() {
            "—".to_string()
        } else {
            f.sample_keys.join(", ")
        };
        let _ = writeln!(
            out,
            "| `{}` | {} | `{}.{}` | `{}.{}` | {} | {} |",
            f.constraint_name,
            kind,
            f.child_table,
            f.child_column,
            f.parent_table,
            f.parent_column,
            f.orphan_count,
            samples
        );
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fk(
        name: &str,
        from_s: &str,
        from_t: &str,
        from_c: &str,
        to_s: &str,
        to_t: &str,
        to_c: &str,
    ) -> ForeignKeyRow {
        ForeignKeyRow {
            constraint_name: name.into(),
            from_schema: from_s.into(),
            from_table: from_t.into(),
            from_column: from_c.into(),
            to_schema: to_s.into(),
            to_table: to_t.into(),
            to_column: to_c.into(),
        }
    }

    fn col(schema: &str, object: &str, column: &str, ty: &str) -> BulkColumnRow {
        BulkColumnRow {
            schema: schema.into(),
            object: object.into(),
            column: column.into(),
            type_name: Some(ty.into()),
            nullable: Some(false),
            is_identity: false,
        }
    }

    fn pk(schema: &str, table: &str, column: &str, ord: i64) -> PrimaryKeyRow {
        PrimaryKeyRow {
            schema: schema.into(),
            table: table.into(),
            column: column.into(),
            key_ordinal: ord,
        }
    }

    #[test]
    fn finds_multi_hop_shortest_join_path_and_generates_sql() {
        let fks = vec![
            fk(
                "fk_orders_user",
                "public",
                "orders",
                "user_id",
                "public",
                "users",
                "id",
            ),
            fk(
                "fk_items_order",
                "public",
                "order_items",
                "order_id",
                "public",
                "orders",
                "id",
            ),
            fk(
                "fk_items_product",
                "public",
                "order_items",
                "product_id",
                "public",
                "products",
                "id",
            ),
        ];

        let res = find_join_paths(&fks, "USERS", "products", 5);
        assert_eq!(res.paths.len(), 1);
        assert_eq!(res.paths[0].len(), 3);
        assert_eq!(res.paths[0][0].direction, "inbound");
        assert_eq!(res.paths[0][1].direction, "inbound");
        assert_eq!(res.paths[0][2].direction, "outbound");

        let sql = res.suggested_sql.as_deref().unwrap();
        assert!(sql.contains("FROM public.users AS t0"));
        assert!(sql.contains("JOIN public.orders AS t1 ON t0.id = t1.user_id"));
        assert!(sql.contains("JOIN public.order_items AS t2 ON t1.id = t2.order_id"));
        assert!(sql.contains("JOIN public.products AS t3 ON t2.product_id = t3.id"));

        // Respects max_hops limit.
        let capped = find_join_paths(&fks, "users", "products", 2);
        assert!(capped.paths.is_empty());
        assert!(capped.suggested_sql.is_none());

        let md = format_join_path_markdown(&res);
        assert!(md.contains("Found 1 shortest path(s) (3 hops)"));
        assert!(md.contains("```sql"));
    }

    #[test]
    fn detects_soft_fks_and_skips_declared_ones() {
        let columns = vec![
            col("public", "users", "id", "int"),
            col("public", "customers", "id", "int"),
            col("public", "categories", "id", "int"),
            col("public", "orders", "id", "int"),
            col("public", "orders", "user_id", "int"),
            col("public", "orders", "customerId", "int"),
            col("public", "orders", "category_id", "int"),
        ];
        let pks = vec![
            pk("public", "users", "id", 1),
            pk("public", "customers", "id", 1),
            pk("public", "categories", "id", 1),
            pk("public", "orders", "id", 1),
        ];
        let existing = vec![fk(
            "fk_orders_user",
            "public",
            "orders",
            "user_id",
            "public",
            "users",
            "id",
        )];

        let soft = detect_soft_fks(&columns, &existing, &pks);
        assert_eq!(soft.len(), 2);

        let by_col: BTreeMap<&str, &SoftFkCandidate> =
            soft.iter().map(|s| (s.from_column.as_str(), s)).collect();
        assert!(!by_col.contains_key("user_id"));
        assert_eq!(by_col["customerId"].to_table, "customers");
        assert_eq!(by_col["customerId"].to_column, "id");
        assert_eq!(by_col["customerId"].confidence, "high");
        assert_eq!(by_col["category_id"].to_table, "categories");
        assert_eq!(by_col["category_id"].to_column, "id");
    }

    #[test]
    fn builds_dialect_aware_orphan_check_specs() {
        let fks = vec![fk(
            "fk_orders_user",
            "dbo",
            "orders",
            "user_id",
            "dbo",
            "users",
            "id",
        )];
        let soft = vec![SoftFkCandidate {
            from_schema: "dbo".into(),
            from_table: "invoices".into(),
            from_column: "order_id".into(),
            to_schema: "dbo".into(),
            to_table: "orders".into(),
            to_column: "id".into(),
            confidence: "high".into(),
        }];

        let mssql = build_orphan_check_specs(&fks, &soft, DatabaseType::SqlServer, None, 10);
        assert_eq!(mssql.len(), 2);
        assert!(!mssql[0].is_soft_fk);
        assert!(
            mssql[0]
                .count_sql
                .contains("FROM [dbo].[orders] c LEFT JOIN [dbo].[users] p")
        );
        assert!(
            mssql[0]
                .sample_sql
                .contains("SELECT DISTINCT TOP 10 c.[user_id]")
        );
        assert!(mssql[1].is_soft_fk);

        let pg =
            build_orphan_check_specs(&fks, &soft, DatabaseType::Postgres, Some("invoices"), 10);
        assert_eq!(pg.len(), 1);
        assert_eq!(pg[0].child_table, "invoices");
        assert!(pg[0].sample_sql.contains("LIMIT 10"));

        let ora = build_orphan_check_specs(&fks, &[], DatabaseType::Oracle, None, 10);
        assert!(ora[0].sample_sql.contains("FETCH FIRST 10 ROWS ONLY"));
    }

    #[test]
    fn formats_referential_integrity_markdown() {
        let report = ReferentialIntegrityReport {
            checks_run: 3,
            total_orphans: 12,
            soft_fks_detected: 1,
            findings: vec![OrphanFinding {
                constraint_name: "soft_fk_orders_customer_id".into(),
                child_table: "public.orders".into(),
                child_column: "customer_id".into(),
                parent_table: "public.customers".into(),
                parent_column: "id".into(),
                is_soft_fk: true,
                orphan_count: 12,
                sample_keys: vec!["42".into(), "99".into()],
            }],
        };
        let md = format_referential_integrity_markdown(&report);
        assert!(md.contains("# Referential Integrity Report"));
        assert!(md.contains("- Total orphaned rows: 12"));
        assert!(md.contains("soft_fk_orders_customer_id"));
        assert!(md.contains("42, 99"));
    }
}
