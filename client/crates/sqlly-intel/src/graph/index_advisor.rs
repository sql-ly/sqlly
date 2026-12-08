//! Index advisor for edge tables.
//!
//! Features: 19. Owner: see `docs/graph/ownership.md`.
//!
//! Each engine's [`GraphSqlGen::index_advice`] knows which columns a
//! traversal walks (`SOURCE KEY` columns, SQL Server `$from_id`/`$to_id`,
//! AGE `start_id`/`end_id`) and writes the `CREATE INDEX` in its own syntax.
//! This module adds what the engine alone cannot:
//!
//! - the catalog query that lists the indexes that already exist on the
//!   graph's tables ([`existing_indexes_query`], [`parse_existing_indexes`]),
//!   per SQL family, with SQL Server's hidden graph columns read back as
//!   `$from_id` / `$to_id`;
//! - which endpoints are already covered, and by which index;
//! - vertex-key advice (the far side of every hop looks vertices up by key);
//! - ranking by edge table size and by plan evidence from feature 18
//!   ([`PlanEvidence`], produced by `plan_annotations`), with the reasons
//!   the UI shows beside each suggestion.
//!
//! Nothing here executes; the UI opens [`advice_script`] for review.

use super::catalog::{CatalogQuery, CatalogResult};
use super::sqlgen::{ExistingIndex, GraphSqlGen, IndexAdvice, IndexReason};
use super::target::GraphTarget;
use serde::{Deserialize, Serialize};
use sqlly_lang::graph::{GraphDialect, PropertyGraph, TableRef, name_eq};
use sqlly_lang::sqlmodel::Dialect;

pub const EXISTING_INDEXES_QUERY_ID: &str = "graph.existing_indexes";

/// An index from the catalog, with its key columns in order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogIndex {
    pub table: TableRef,
    pub name: String,
    pub columns: Vec<String>,
    pub unique: bool,
    pub primary: bool,
}

impl CatalogIndex {
    pub fn as_existing(&self) -> ExistingIndex {
        ExistingIndex {
            table: self.table.clone(),
            columns: self.columns.clone(),
        }
    }
}

/// What a plan showed about one table read (feature 18 produces these).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanEvidence {
    pub table: TableRef,
    /// The read went through the whole table or a whole index.
    pub full_scan: bool,
    /// Rows the read produced or examined, when the plan says.
    pub rows: Option<f64>,
    /// 1-based hop number in the pattern, when the read belongs to a hop.
    pub hop: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum AdvicePriority {
    High,
    Medium,
    Low,
}

impl AdvicePriority {
    pub fn key(self) -> &'static str {
        match self {
            AdvicePriority::High => "high",
            AdvicePriority::Medium => "medium",
            AdvicePriority::Low => "low",
        }
    }
}

/// Why a suggestion is ranked where it is.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AdviceNote {
    /// Outgoing traversals look edges up by their source.
    TraversalSource,
    /// Incoming and undirected traversals look edges up by their destination.
    TraversalDestination,
    /// Each hop finds the vertex at the far end by its key.
    VertexKeyLookup,
    /// Row count of the table.
    TableRows(u64),
    /// The table has no index at all.
    NoIndexOnTable,
    /// A captured plan read the whole table for this hop.
    FullScanInPlan { hop: Option<usize> },
}

impl AdviceNote {
    pub fn key(&self) -> &'static str {
        match self {
            AdviceNote::TraversalSource => "traversal_source",
            AdviceNote::TraversalDestination => "traversal_destination",
            AdviceNote::VertexKeyLookup => "vertex_key_lookup",
            AdviceNote::TableRows(_) => "table_rows",
            AdviceNote::NoIndexOnTable => "no_index_on_table",
            AdviceNote::FullScanInPlan { .. } => "full_scan_in_plan",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RankedAdvice {
    pub advice: IndexAdvice,
    /// Element-table alias the advice is for (edge or vertex table).
    pub element: String,
    pub priority: AdvicePriority,
    pub score: f64,
    pub notes: Vec<AdviceNote>,
}

/// An endpoint (or vertex key) that an existing index already serves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoveredEndpoint {
    pub element: String,
    pub table: TableRef,
    pub columns: Vec<String>,
    pub reason: IndexReason,
    /// The covering index, when the catalog named one.
    pub index: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AdvisorReport {
    /// Highest score first.
    pub suggestions: Vec<RankedAdvice>,
    pub covered: Vec<CoveredEndpoint>,
    /// True when the existing indexes were not known, so suggestions may
    /// repeat an index that is already there.
    pub existing_unknown: bool,
}

/// Inputs to [`advise`]. Everything but the graph is optional evidence.
#[derive(Debug, Clone, Copy)]
pub struct AdvisorInput<'a> {
    pub graph: &'a PropertyGraph,
    /// `None` when the catalog could not be read.
    pub existing: Option<&'a [CatalogIndex]>,
    /// `(element alias, rows)` for edge and vertex tables.
    pub row_counts: &'a [(String, u64)],
    pub plan_evidence: &'a [PlanEvidence],
}

impl<'a> AdvisorInput<'a> {
    pub fn new(graph: &'a PropertyGraph) -> Self {
        Self {
            graph,
            existing: None,
            row_counts: &[],
            plan_evidence: &[],
        }
    }
}

// ---- catalog --------------------------------------------------------------

fn sql_target(target: GraphTarget) -> Option<(Dialect, bool)> {
    match target {
        GraphTarget::Native(GraphDialect::FalkorDb | GraphDialect::DuckPgq) => None,
        GraphTarget::Native(GraphDialect::SqlServer) => Some((Dialect::SqlServer, true)),
        GraphTarget::Native(d) => d.sql_dialect().map(|s| (s, false)),
        GraphTarget::Relational(d) => Some((d, false)),
    }
}

fn graph_table_names(graph: &PropertyGraph) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for t in graph
        .vertex_tables
        .iter()
        .map(|v| &v.table)
        .chain(graph.edge_tables.iter().map(|e| &e.table))
    {
        if !out.iter().any(|n| name_eq(n, &t.name)) {
            out.push(t.name.clone());
        }
    }
    out
}

/// The catalog query listing key columns of every index on the graph's
/// tables, one row per (index, column) with columns `schema_name`,
/// `table_name`, `index_name`, `column_name`, `key_ordinal`, `is_unique`,
/// `is_primary`. `None` where the engine has no such catalog (FalkorDB,
/// whose relationship endpoints are always indexed, and DuckDB, whose
/// catalog exposes index expressions only) or the graph has no tables.
pub fn existing_indexes_query(target: GraphTarget, graph: &PropertyGraph) -> Option<CatalogQuery> {
    let (dialect, sqlserver_graph) = sql_target(target)?;
    let names = graph_table_names(graph);
    if names.is_empty() {
        return None;
    }
    let list = names
        .iter()
        .map(|n| format!("'{}'", n.to_lowercase().replace('\'', "''")))
        .collect::<Vec<_>>()
        .join(", ");
    let text = match dialect {
        Dialect::Postgres => format!(
            "SELECT n.nspname AS schema_name, t.relname AS table_name, i.relname AS index_name, \
             a.attname AS column_name, k.ord AS key_ordinal, ix.indisunique AS is_unique, \
             ix.indisprimary AS is_primary \
             FROM pg_index ix \
             JOIN pg_class t ON t.oid = ix.indrelid \
             JOIN pg_namespace n ON n.oid = t.relnamespace \
             JOIN pg_class i ON i.oid = ix.indexrelid \
             CROSS JOIN LATERAL unnest(ix.indkey) WITH ORDINALITY AS k(attnum, ord) \
             JOIN pg_attribute a ON a.attrelid = t.oid AND a.attnum = k.attnum \
             WHERE k.ord <= ix.indnkeyatts AND lower(t.relname) IN ({list}) \
             ORDER BY 1, 2, 3, 5"
        ),
        Dialect::SqlServer => {
            let column = if sqlserver_graph {
                // Graph pseudo-columns are stored as hidden internal columns
                // (`from_obj_id_…`, `from_id_…`); read them back by role.
                "CASE WHEN c.graph_type IN (3, 4, 5) THEN N'$from_id' \
                 WHEN c.graph_type IN (6, 7, 8) THEN N'$to_id' \
                 WHEN c.graph_type IN (1, 2) THEN CASE WHEN t.is_edge = 1 THEN N'$edge_id' ELSE N'$node_id' END \
                 ELSE c.name END"
            } else {
                "c.name"
            };
            format!(
                "SELECT s.name AS schema_name, t.name AS table_name, i.name AS index_name, \
                 {column} AS column_name, ic.key_ordinal AS key_ordinal, i.is_unique AS is_unique, \
                 i.is_primary_key AS is_primary \
                 FROM sys.indexes i \
                 JOIN sys.tables t ON t.object_id = i.object_id \
                 JOIN sys.schemas s ON s.schema_id = t.schema_id \
                 JOIN sys.index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id AND ic.key_ordinal > 0 \
                 JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id \
                 WHERE i.type > 0 AND LOWER(t.name) IN ({list}) \
                 ORDER BY 1, 2, 3, 5"
            )
        }
        Dialect::MySql => format!(
            "SELECT TABLE_SCHEMA AS schema_name, TABLE_NAME AS table_name, INDEX_NAME AS index_name, \
             COLUMN_NAME AS column_name, SEQ_IN_INDEX AS key_ordinal, \
             CASE WHEN NON_UNIQUE = 0 THEN 1 ELSE 0 END AS is_unique, \
             CASE WHEN INDEX_NAME = 'PRIMARY' THEN 1 ELSE 0 END AS is_primary \
             FROM information_schema.STATISTICS \
             WHERE TABLE_SCHEMA = DATABASE() AND COLUMN_NAME IS NOT NULL AND LOWER(TABLE_NAME) IN ({list}) \
             ORDER BY 1, 2, 3, 5"
        ),
        Dialect::Sqlite => format!(
            "SELECT NULL AS schema_name, m.name AS table_name, il.name AS index_name, \
             ii.name AS column_name, ii.seqno + 1 AS key_ordinal, il.\"unique\" AS is_unique, \
             CASE WHEN il.origin = 'pk' THEN 1 ELSE 0 END AS is_primary \
             FROM sqlite_master m \
             JOIN pragma_index_list(m.name) il \
             JOIN pragma_index_info(il.name) ii \
             WHERE m.type = 'table' AND ii.name IS NOT NULL AND lower(m.name) IN ({list}) \
             UNION ALL \
             SELECT NULL, m.name, 'rowid', p.name, 1, 1, 1 \
             FROM sqlite_master m JOIN pragma_table_info(m.name) p \
             WHERE m.type = 'table' AND p.pk = 1 AND lower(p.type) = 'integer' \
             AND (SELECT COUNT(*) FROM pragma_table_info(m.name) q WHERE q.pk > 0) = 1 \
             AND lower(m.name) IN ({list}) \
             ORDER BY 2, 3, 5"
        ),
        Dialect::Oracle => format!(
            "SELECT ic.table_owner AS schema_name, ic.table_name AS table_name, ic.index_name AS index_name, \
             ic.column_name AS column_name, ic.column_position AS key_ordinal, \
             CASE WHEN i.uniqueness = 'UNIQUE' THEN 1 ELSE 0 END AS is_unique, \
             CASE WHEN c.constraint_name IS NULL THEN 0 ELSE 1 END AS is_primary \
             FROM all_ind_columns ic \
             JOIN all_indexes i ON i.owner = ic.index_owner AND i.index_name = ic.index_name \
             LEFT JOIN all_constraints c ON c.owner = i.table_owner AND c.index_name = i.index_name AND c.constraint_type = 'P' \
             WHERE ic.table_owner = SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA') AND LOWER(ic.table_name) IN ({list}) \
             ORDER BY 1, 2, 3, 5"
        ),
    };
    Some(CatalogQuery::new(EXISTING_INDEXES_QUERY_ID, text))
}

/// Fold the rows of [`existing_indexes_query`] into indexes. Rows may come
/// in any order; columns are ordered by `key_ordinal`, and consecutive
/// repeats (SQL Server stores `$from_id` as two hidden columns) collapse.
pub fn parse_existing_indexes(result: &CatalogResult<'_>) -> Vec<CatalogIndex> {
    struct Building {
        index: CatalogIndex,
        columns: Vec<(i64, String)>,
    }
    let mut building: Vec<Building> = Vec::new();
    for row in result.rows {
        let (Some(table), Some(name), Some(column)) = (
            result.text(row, "table_name"),
            result.text(row, "index_name"),
            result.text(row, "column_name"),
        ) else {
            continue;
        };
        let schema = result.text(row, "schema_name");
        let ordinal = result
            .text(row, "key_ordinal")
            .and_then(|t| t.trim().parse::<f64>().ok())
            .map_or(i64::MAX, |f| f as i64);
        let table_ref = TableRef {
            schema: schema.clone(),
            name: table,
        };
        let found = building
            .iter_mut()
            .find(|b| b.index.table == table_ref && b.index.name == name);
        let b = match found {
            Some(b) => b,
            None => {
                building.push(Building {
                    index: CatalogIndex {
                        table: table_ref,
                        name,
                        columns: Vec::new(),
                        unique: false,
                        primary: false,
                    },
                    columns: Vec::new(),
                });
                building.last_mut().expect("pushed")
            }
        };
        b.index.unique |= result.flag(row, "is_unique");
        b.index.primary |= result.flag(row, "is_primary");
        b.columns.push((ordinal, column));
    }
    building
        .into_iter()
        .map(|mut b| {
            b.columns.sort_by_key(|(o, _)| *o);
            let mut cols: Vec<String> = Vec::new();
            for (_, c) in b.columns {
                if cols.last().is_none_or(|last| !name_eq(last, &c)) {
                    cols.push(c);
                }
            }
            b.index.columns = cols;
            b.index
        })
        .collect()
}

// ---- advice ---------------------------------------------------------------

fn same_table(a: &TableRef, b: &TableRef) -> bool {
    name_eq(&a.name, &b.name)
        && match (&a.schema, &b.schema) {
            (Some(x), Some(y)) => name_eq(x, y),
            _ => true,
        }
}

/// The existing index whose leading columns are `wanted` (a prefix match:
/// an index on `(a, b)` serves lookups on `a`). For a single wanted
/// column the leading column must match.
fn covering_index<'a>(
    existing: &'a [CatalogIndex],
    table: &TableRef,
    wanted: &[String],
) -> Option<&'a CatalogIndex> {
    // Engine advice may ask for a composite like ($from_id, $to_id) where
    // an index leading with $from_id already serves the lookup.
    let lead = &wanted[..1.min(wanted.len())];
    existing
        .iter()
        .filter(|ix| same_table(&ix.table, table))
        .find(|ix| {
            ix.columns.len() >= lead.len()
                && ix.columns.iter().zip(lead).all(|(a, b)| name_eq(a, b))
        })
}

fn rows_for(input: &AdvisorInput<'_>, alias: &str) -> Option<u64> {
    input
        .row_counts
        .iter()
        .find(|(a, _)| name_eq(a, alias))
        .map(|(_, n)| *n)
}

fn advice_key(a: &IndexAdvice) -> (String, Vec<String>) {
    (
        a.table.display().to_lowercase(),
        a.columns.iter().map(|c| c.to_lowercase()).collect(),
    )
}

/// On engines whose edge endpoints are ordinary columns (SQL/PGQ and the
/// relational fallback), put the other endpoint's columns after the walked
/// ones: `login (device_id, account_id)` lets a backwards hop read the index
/// alone instead of visiting the table for every edge. SQL Server, AGE and
/// FalkorDB keep their engine's own advice.
fn widen_to_covering<G: GraphSqlGen + ?Sized>(
    engine: &G,
    g: &PropertyGraph,
    a: IndexAdvice,
) -> IndexAdvice {
    let plain_columns = matches!(
        engine.target(),
        GraphTarget::Relational(_)
            | GraphTarget::Native(
                GraphDialect::PgPgq | GraphDialect::OraclePgq | GraphDialect::DuckPgq
            )
    );
    if !plain_columns || a.reason == IndexReason::VertexKey {
        return a;
    }
    let same = |x: &[String], y: &[String]| {
        x.len() == y.len() && x.iter().zip(y).all(|(p, q)| name_eq(p, q))
    };
    let other = g
        .edge_tables
        .iter()
        .filter(|e| same_table(&e.table, &a.table))
        .flat_map(|e| e.connections.iter())
        .find_map(|c| match a.reason {
            IndexReason::EdgeSource if same(&c.source.edge_columns, &a.columns) => {
                Some(c.destination.edge_columns.clone())
            }
            IndexReason::EdgeDestination if same(&c.destination.edge_columns, &a.columns) => {
                Some(c.source.edge_columns.clone())
            }
            _ => None,
        });
    let Some(other) = other else {
        return a;
    };
    let mut columns = a.columns.clone();
    for c in other {
        if !columns.iter().any(|x| name_eq(x, &c)) {
            columns.push(c);
        }
    }
    if columns.len() == a.columns.len() {
        return a;
    }
    let name = format!(
        "ix_{}_{}",
        a.table.name.to_ascii_lowercase(),
        columns.join("_").to_ascii_lowercase()
    );
    let ddl = format!(
        "CREATE INDEX {} ON {} ({})",
        engine.quote_ident(&name),
        engine.table_name(&a.table),
        columns
            .iter()
            .map(|c| engine.quote_ident(c))
            .collect::<Vec<_>>()
            .join(", ")
    );
    IndexAdvice { columns, ddl, ..a }
}

/// Rank the engine's edge-endpoint advice plus vertex-key advice, and list
/// what is already covered.
pub fn advise<G: GraphSqlGen + ?Sized>(engine: &G, input: AdvisorInput<'_>) -> AdvisorReport {
    let g = input.graph;
    let existing: Vec<ExistingIndex> = input
        .existing
        .unwrap_or(&[])
        .iter()
        .map(CatalogIndex::as_existing)
        .collect();
    let all = engine.index_advice(g, &[]);
    let missing = engine.index_advice(g, &existing);
    let catalog = input.existing.unwrap_or(&[]);

    let element_of = |table: &TableRef| -> String {
        g.edge_tables
            .iter()
            .find(|e| same_table(&e.table, table))
            .map(|e| e.alias.clone())
            .or_else(|| {
                g.vertex_tables
                    .iter()
                    .find(|v| same_table(&v.table, table))
                    .map(|v| v.alias.clone())
            })
            .unwrap_or_else(|| table.name.clone())
    };

    let mut report = AdvisorReport {
        existing_unknown: input.existing.is_none(),
        ..AdvisorReport::default()
    };

    // Endpoints the engine would advise without the catalog but not with
    // it are covered by an existing index.
    for a in &all {
        if missing.iter().any(|m| advice_key(m) == advice_key(a)) {
            continue;
        }
        report.covered.push(CoveredEndpoint {
            element: element_of(&a.table),
            table: a.table.clone(),
            columns: a.columns.clone(),
            reason: a.reason,
            index: covering_index(catalog, &a.table, &a.columns).map(|ix| ix.name.clone()),
        });
    }

    let mut advice: Vec<IndexAdvice> = missing
        .into_iter()
        .map(|a| widen_to_covering(engine, g, a))
        .collect();

    // Vertex keys: only when the catalog was read (else every primary key
    // would look missing) and the engine speaks SQL.
    let sql_engine = !matches!(
        engine.target(),
        GraphTarget::Native(GraphDialect::FalkorDb | GraphDialect::SqlServer)
    );
    if input.existing.is_some() && sql_engine {
        for v in &g.vertex_tables {
            if v.key.is_empty() {
                continue;
            }
            // Only vertex tables some edge points at need key lookups.
            let referenced = g.edge_tables.iter().any(|e| {
                e.is_unconstrained()
                    || e.connections.iter().any(|c| {
                        name_eq(&c.source.vertex, &v.alias)
                            || name_eq(&c.destination.vertex, &v.alias)
                    })
            });
            if !referenced {
                continue;
            }
            if let Some(ix) = covering_index(catalog, &v.table, &v.key) {
                report.covered.push(CoveredEndpoint {
                    element: v.alias.clone(),
                    table: v.table.clone(),
                    columns: v.key.clone(),
                    reason: IndexReason::VertexKey,
                    index: Some(ix.name.clone()),
                });
                continue;
            }
            let name = format!(
                "ix_{}_{}",
                v.table.name.to_ascii_lowercase(),
                v.key.join("_").to_ascii_lowercase()
            );
            advice.push(IndexAdvice {
                table: v.table.clone(),
                columns: v.key.clone(),
                reason: IndexReason::VertexKey,
                ddl: format!(
                    "CREATE INDEX {} ON {} ({})",
                    engine.quote_ident(&name),
                    engine.table_name(&v.table),
                    v.key
                        .iter()
                        .map(|c| engine.quote_ident(c))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            });
        }
    }

    for a in advice {
        let element = element_of(&a.table);
        let mut notes = vec![match a.reason {
            IndexReason::EdgeSource => AdviceNote::TraversalSource,
            IndexReason::EdgeDestination => AdviceNote::TraversalDestination,
            IndexReason::VertexKey => AdviceNote::VertexKeyLookup,
        }];
        let mut score = match a.reason {
            IndexReason::EdgeSource => 3.0,
            IndexReason::EdgeDestination => 2.5,
            IndexReason::VertexKey => 2.0,
        };
        let rows = rows_for(&input, &element);
        match rows {
            Some(n) => {
                score *= ((n as f64) + 1.0).log10().max(0.1);
                notes.push(AdviceNote::TableRows(n));
            }
            None => score *= 2.0,
        }
        if input.existing.is_some() && !catalog.iter().any(|ix| same_table(&ix.table, &a.table)) {
            score += 1.0;
            notes.push(AdviceNote::NoIndexOnTable);
        }
        let mut plan_hit = false;
        for ev in input
            .plan_evidence
            .iter()
            .filter(|ev| ev.full_scan && same_table(&ev.table, &a.table))
        {
            if !notes
                .iter()
                .any(|n| matches!(n, AdviceNote::FullScanInPlan { hop } if *hop == ev.hop))
            {
                notes.push(AdviceNote::FullScanInPlan { hop: ev.hop });
                score += 10.0;
                plan_hit = true;
            }
        }
        let priority = if plan_hit || rows.is_some_and(|n| n >= 100_000) {
            AdvicePriority::High
        } else if rows.is_none_or(|n| n >= 1_000) {
            AdvicePriority::Medium
        } else {
            AdvicePriority::Low
        };
        report.suggestions.push(RankedAdvice {
            advice: a,
            element,
            priority,
            score,
            notes,
        });
    }
    report.suggestions.sort_by(|a, b| {
        a.priority
            .cmp(&b.priority)
            .then(
                b.score
                    .partial_cmp(&a.score)
                    .unwrap_or(std::cmp::Ordering::Equal),
            )
            .then_with(|| a.advice.ddl.cmp(&b.advice.ddl))
    });
    report
}

/// The chosen suggestions as one script for an editor tab: each statement
/// on its own, terminated, after a comment naming the table and why.
pub fn advice_script(advice: &[&RankedAdvice]) -> String {
    advice
        .iter()
        .map(|a| {
            let why = match a.advice.reason {
                IndexReason::EdgeSource => "edge source lookups",
                IndexReason::EdgeDestination => "edge destination lookups",
                IndexReason::VertexKey => "vertex key lookups",
            };
            format!("-- {} ({why})\n{};", a.advice.table.display(), a.advice.ddl)
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{GraphTarget, graph_engine};
    use sqlly_core::event::{CellValue, ResultColumn};
    use sqlly_lang::graph::model::sample_social_graph;
    use sqlly_lang::graph::{EdgeTable, LabelDef, VertexTable};

    fn ix(table: &str, name: &str, cols: &[&str]) -> CatalogIndex {
        CatalogIndex {
            table: TableRef::new(None, table),
            name: name.into(),
            columns: cols.iter().map(|c| c.to_string()).collect(),
            unique: false,
            primary: false,
        }
    }

    fn pg() -> &'static dyn crate::graph::GraphEngine {
        graph_engine(GraphTarget::Native(GraphDialect::PgPgq))
    }

    #[test]
    fn queries_exist_per_sql_family_and_filter_on_graph_tables() {
        let g = sample_social_graph();
        for t in [
            GraphTarget::Native(GraphDialect::PgPgq),
            GraphTarget::Native(GraphDialect::PgAge),
            GraphTarget::Native(GraphDialect::SqlServer),
            GraphTarget::Native(GraphDialect::OraclePgq),
            GraphTarget::Relational(Dialect::MySql),
            GraphTarget::Relational(Dialect::Sqlite),
            GraphTarget::Relational(Dialect::SqlServer),
        ] {
            let q = existing_indexes_query(t, &g).unwrap_or_else(|| panic!("{t:?}"));
            assert_eq!(q.id, EXISTING_INDEXES_QUERY_ID);
            assert!(
                q.text
                    .contains("'person', 'company', 'post', 'tag', 'knows'"),
                "{t:?}"
            );
            for c in [
                "schema_name",
                "table_name",
                "index_name",
                "column_name",
                "key_ordinal",
            ] {
                assert!(q.text.contains(c), "{t:?} lacks {c}");
            }
        }
        let native = existing_indexes_query(GraphTarget::Native(GraphDialect::SqlServer), &g)
            .unwrap()
            .text;
        assert!(native.contains("graph_type"));
        let plain = existing_indexes_query(GraphTarget::Relational(Dialect::SqlServer), &g)
            .unwrap()
            .text;
        assert!(
            !plain.contains("graph_type"),
            "SQL Server 2016 has no graph_type"
        );
        assert!(existing_indexes_query(GraphTarget::Native(GraphDialect::FalkorDb), &g).is_none());
        assert!(
            existing_indexes_query(
                GraphTarget::Native(GraphDialect::PgPgq),
                &PropertyGraph::new("x")
            )
            .is_none()
        );
    }

    #[test]
    fn names_with_quotes_are_escaped() {
        let mut g = PropertyGraph::new("g");
        g.vertex_tables.push(VertexTable {
            alias: "o'brien".into(),
            table: TableRef::new(None, "O'Brien"),
            key: vec!["id".into()],
            labels: vec![LabelDef::new("X", &[])],
        });
        let q = existing_indexes_query(GraphTarget::Relational(Dialect::Postgres), &g).unwrap();
        assert!(q.text.contains("IN ('o''brien')"), "{}", q.text);
    }

    fn col(name: &str) -> ResultColumn {
        ResultColumn {
            name: name.into(),
            data_type: String::new(),
            nullable: true,
        }
    }

    #[test]
    fn parses_rows_in_any_order_and_collapses_sqlserver_hidden_columns() {
        let columns: Vec<ResultColumn> = [
            "schema_name",
            "table_name",
            "index_name",
            "column_name",
            "key_ordinal",
            "is_unique",
            "is_primary",
        ]
        .iter()
        .map(|c| col(c))
        .collect();
        let s = |v: &str| CellValue::String(v.into());
        let rows = vec![
            vec![
                s("dbo"),
                s("Knows"),
                s("ix_from"),
                s("$to_id"),
                CellValue::I64(3),
                CellValue::Bool(false),
                CellValue::Bool(false),
            ],
            vec![
                s("dbo"),
                s("Knows"),
                s("ix_from"),
                s("$from_id"),
                CellValue::I64(1),
                CellValue::Bool(false),
                CellValue::Bool(false),
            ],
            vec![
                s("dbo"),
                s("Knows"),
                s("ix_from"),
                s("$from_id"),
                CellValue::I64(2),
                CellValue::Bool(false),
                CellValue::Bool(false),
            ],
            vec![
                s("dbo"),
                s("Person"),
                s("pk_person"),
                s("id"),
                CellValue::I64(1),
                CellValue::I64(1),
                CellValue::I64(1),
            ],
            vec![
                CellValue::Null,
                CellValue::Null,
                s("x"),
                s("y"),
                CellValue::I64(1),
                CellValue::Null,
                CellValue::Null,
            ],
        ];
        let r = CatalogResult {
            id: EXISTING_INDEXES_QUERY_ID,
            columns: &columns,
            rows: &rows,
        };
        let parsed = parse_existing_indexes(&r);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].name, "ix_from");
        assert_eq!(parsed[0].columns, vec!["$from_id", "$to_id"]);
        assert_eq!(parsed[0].table, TableRef::new(Some("dbo"), "Knows"));
        assert!(parsed[1].unique && parsed[1].primary);
    }

    #[test]
    fn relational_graph_advice_is_ranked_and_explains_itself() {
        let g = sample_social_graph();
        let existing = vec![
            ix("person", "person_pkey", &["id"]),
            ix("knows", "ix_knows_src", &["person_id", "other_person_id"]),
            ix("company", "company_pkey", &["id"]),
        ];
        let counts = vec![
            ("knows".to_string(), 2_000_000u64),
            ("likes".to_string(), 500u64),
            ("tagged".to_string(), 50_000u64),
        ];
        let evidence = vec![PlanEvidence {
            table: TableRef::new(None, "likes"),
            full_scan: true,
            rows: Some(500.0),
            hop: Some(2),
        }];
        let report = advise(
            pg(),
            AdvisorInput {
                graph: &g,
                existing: Some(&existing),
                row_counts: &counts,
                plan_evidence: &evidence,
            },
        );
        assert!(!report.existing_unknown);
        // knows source is covered by the composite index.
        let covered: Vec<(&str, IndexReason, Option<&str>)> = report
            .covered
            .iter()
            .map(|c| (c.element.as_str(), c.reason, c.index.as_deref()))
            .collect();
        assert!(covered.contains(&("knows", IndexReason::EdgeSource, Some("ix_knows_src"))));
        assert!(covered.contains(&("person", IndexReason::VertexKey, Some("person_pkey"))));
        assert!(covered.contains(&("company", IndexReason::VertexKey, Some("company_pkey"))));

        let first = &report.suggestions[0];
        // Plan evidence puts likes first even though knows is bigger.
        assert_eq!(first.element, "likes");
        assert_eq!(first.priority, AdvicePriority::High);
        assert!(
            first
                .notes
                .contains(&AdviceNote::FullScanInPlan { hop: Some(2) })
        );
        assert!(first.notes.contains(&AdviceNote::NoIndexOnTable));
        let knows_dst = report
            .suggestions
            .iter()
            .find(|s| s.element == "knows")
            .unwrap();
        assert_eq!(knows_dst.advice.reason, IndexReason::EdgeDestination);
        assert_eq!(knows_dst.priority, AdvicePriority::High, "2M rows");
        assert_eq!(
            knows_dst.advice.ddl,
            "CREATE INDEX ix_knows_other_person_id_person_id ON knows (other_person_id, person_id)"
        );
        // Vertex keys without an index are advised (post, tag).
        let vk: Vec<&str> = report
            .suggestions
            .iter()
            .filter(|s| s.advice.reason == IndexReason::VertexKey)
            .map(|s| s.element.as_str())
            .collect();
        assert_eq!(vk.len(), 2);
        assert!(vk.contains(&"post") && vk.contains(&"tag"));
        // Priorities are non-decreasing down the list.
        assert!(
            report
                .suggestions
                .windows(2)
                .all(|w| w[0].priority <= w[1].priority)
        );
    }

    /// Demo D5's acceptance case (docs/graph/demos/d5-why-is-hop-3-slow.md):
    /// `login`'s primary key leads with `account_id`, so only the backwards
    /// walk by `device_id` lacks an index; a plan showed hop 3 reading all
    /// of `login`.
    #[test]
    fn fraud_graph_gets_exactly_the_backwards_covering_index() {
        use sqlly_lang::graph::{EdgeConnection, EdgeEndpoint};
        let t = |n: &str| TableRef::new(Some("fraud"), n);
        let edge = |table: &str, src: &str, dst: &str| EdgeTable {
            alias: table.into(),
            table: t(table),
            key: vec![],
            connections: vec![EdgeConnection {
                source: EdgeEndpoint {
                    vertex: "account".into(),
                    edge_columns: vec![src.into()],
                    vertex_columns: vec![],
                },
                destination: EdgeEndpoint {
                    vertex: if table == "login" {
                        "device"
                    } else {
                        "account"
                    }
                    .into(),
                    edge_columns: vec![dst.into()],
                    vertex_columns: vec![],
                },
            }],
            labels: vec![LabelDef::new(table, &[])],
        };
        let vertex = |n: &str, key: &str| VertexTable {
            alias: n.into(),
            table: t(n),
            key: vec![key.into()],
            labels: vec![LabelDef::new(n, &[])],
        };
        let mut g = PropertyGraph::new("money");
        g.schema = Some("fraud".into());
        g.vertex_tables = vec![
            vertex("account", "account_id"),
            vertex("device", "device_id"),
        ];
        g.edge_tables = vec![
            edge("transfer", "src_account", "dst_account"),
            edge("login", "account_id", "device_id"),
        ];
        let at = |table: &str, name: &str, cols: &[&str]| CatalogIndex {
            table: t(table),
            ..ix(table, name, cols)
        };
        let existing = vec![
            at("account", "account_pkey", &["account_id"]),
            at("device", "device_pkey", &["device_id"]),
            at("transfer", "transfer_src_idx", &["src_account"]),
            at("transfer", "transfer_dst_idx", &["dst_account"]),
            at("login", "login_pkey", &["account_id", "device_id"]),
        ];
        let report = advise(
            pg(),
            AdvisorInput {
                graph: &g,
                existing: Some(&existing),
                row_counts: &[("login".into(), 6_000_012)],
                plan_evidence: &[PlanEvidence {
                    table: TableRef::new(None, "login"),
                    full_scan: true,
                    rows: Some(6_000_012.0),
                    hop: Some(3),
                }],
            },
        );
        assert_eq!(report.suggestions.len(), 1, "{:#?}", report.suggestions);
        let s = &report.suggestions[0];
        assert_eq!(
            s.advice.ddl,
            "CREATE INDEX ix_login_device_id_account_id ON fraud.login (device_id, account_id)"
        );
        assert_eq!(s.advice.reason, IndexReason::EdgeDestination);
        assert_eq!(s.priority, AdvicePriority::High);
        assert!(
            s.notes
                .contains(&AdviceNote::FullScanInPlan { hop: Some(3) })
        );
        assert!(s.notes.contains(&AdviceNote::TableRows(6_000_012)));
        let covered: Vec<&str> = report
            .covered
            .iter()
            .filter_map(|c| c.index.as_deref())
            .collect();
        for name in [
            "transfer_src_idx",
            "transfer_dst_idx",
            "login_pkey",
            "account_pkey",
            "device_pkey",
        ] {
            assert!(covered.contains(&name), "{name} missing from {covered:?}");
        }
    }

    #[test]
    fn unknown_catalog_skips_vertex_keys_and_says_so() {
        let g = sample_social_graph();
        let report = advise(pg(), AdvisorInput::new(&g));
        assert!(report.existing_unknown);
        assert!(report.covered.is_empty());
        assert_eq!(report.suggestions.len(), 8, "two endpoints per edge table");
        assert!(
            report
                .suggestions
                .iter()
                .all(|s| s.advice.reason != IndexReason::VertexKey)
        );
        assert!(
            report
                .suggestions
                .iter()
                .all(|s| s.priority == AdvicePriority::Medium)
        );
    }

    #[test]
    fn sqlserver_graph_uses_pseudo_columns_and_existing_leading_index() {
        let mut g = PropertyGraph::new("graph");
        g.dialect = Some(GraphDialect::SqlServer);
        g.vertex_tables.push(VertexTable {
            alias: "Person".into(),
            table: TableRef::new(Some("dbo"), "Person"),
            key: vec!["id".into()],
            labels: vec![LabelDef::new("Person", &[])],
        });
        g.edge_tables.push(EdgeTable {
            alias: "Knows".into(),
            table: TableRef::new(Some("dbo"), "Knows"),
            key: vec![],
            connections: vec![],
            labels: vec![LabelDef::new("Knows", &[])],
        });
        let engine = graph_engine(GraphTarget::Native(GraphDialect::SqlServer));
        let existing = vec![CatalogIndex {
            table: TableRef::new(Some("dbo"), "Knows"),
            name: "ix_knows_from".into(),
            columns: vec!["$from_id".into(), "$to_id".into()],
            unique: false,
            primary: false,
        }];
        let report = advise(
            engine,
            AdvisorInput {
                graph: &g,
                existing: Some(&existing),
                row_counts: &[("Knows".into(), 10)],
                plan_evidence: &[],
            },
        );
        assert_eq!(report.covered.len(), 1);
        assert_eq!(report.covered[0].index.as_deref(), Some("ix_knows_from"));
        assert_eq!(report.suggestions.len(), 1);
        let s = &report.suggestions[0];
        assert_eq!(s.advice.reason, IndexReason::EdgeDestination);
        assert!(
            s.advice.ddl.contains("($to_id, $from_id)"),
            "{}",
            s.advice.ddl
        );
        assert_eq!(s.priority, AdvicePriority::Low, "10-row table");
    }

    #[test]
    fn falkordb_has_nothing_to_advise() {
        let g = sample_social_graph();
        let engine = graph_engine(GraphTarget::Native(GraphDialect::FalkorDb));
        let report = advise(
            engine,
            AdvisorInput {
                existing: Some(&[]),
                ..AdvisorInput::new(&g)
            },
        );
        assert!(report.suggestions.is_empty());
    }

    #[test]
    fn script_terminates_and_labels_each_statement() {
        let g = sample_social_graph();
        let report = advise(pg(), AdvisorInput::new(&g));
        let picked: Vec<&RankedAdvice> = report.suggestions.iter().take(2).collect();
        let script = advice_script(&picked);
        assert_eq!(script.matches("CREATE INDEX").count(), 2);
        assert_eq!(script.matches(";\n").count() + 1, 2);
        assert!(script.starts_with("-- "));
        assert!(script.ends_with(';'));
    }
}
