//! Graph stats panel model.
//!
//! Features: 20 (vertex/edge counts, degree distribution, hubs, orphans).
//! Owner: see `docs/graph/ownership.md`.
//!
//! The engine says what to run ([`GraphSqlGen::stats_queries`]); the caller
//! runs each query and hands the rows back as [`StatsResult`]s, in any order
//! and as they arrive. [`aggregate_stats`] folds whatever has arrived so far
//! into a [`GraphStats`] panel model: per-table counts, the out-degree
//! distribution with a summary and a log-binned histogram, the top hubs
//! across edge tables, orphan counts, and [`StatsInsight`]s worth calling
//! out. Everything is pure; the panel UI lives in the app's
//! `graph/stats_panel.rs`.
//!
//! [`GraphSqlGen::stats_queries`]: super::sqlgen::GraphSqlGen::stats_queries

use super::catalog::cell_text;
use super::sqlgen::{StatsKind, StatsQuery};
use serde::{Deserialize, Serialize};
use sqlly_core::event::{CellValue, ResultColumn};
use sqlly_lang::graph::{PropertyGraph, name_eq};

/// Rows of one finished stats query.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StatsRows {
    pub columns: Vec<ResultColumn>,
    pub rows: Vec<Vec<CellValue>>,
}

impl StatsRows {
    fn column(&self, names: &[&str]) -> Option<usize> {
        self.columns
            .iter()
            .position(|c| names.iter().any(|n| c.name.eq_ignore_ascii_case(n)))
    }
}

/// The outcome of one [`StatsQuery`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatsResult {
    pub kind: StatsKind,
    /// The rows, or the server's error text.
    pub outcome: Result<StatsRows, String>,
}

/// One bar of the exact out-degree distribution: `vertices` vertices have
/// exactly `degree` outgoing edges.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DegreeBucket {
    pub degree: u64,
    pub vertices: u64,
}

/// One bar of the log-binned histogram: degrees `low..=high`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistogramBin {
    pub low: u64,
    pub high: u64,
    pub vertices: u64,
}

/// Out-degree summary for one edge table's source side.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DegreeSummary {
    /// Distinct source vertices with at least one edge.
    pub sources: u64,
    /// Source-table vertices with no outgoing edge in this table, when the
    /// source vertex count is known.
    pub zero_out: Option<u64>,
    pub min: u64,
    pub max: u64,
    /// Mean over vertices with at least one edge.
    pub mean: f64,
    pub median: u64,
    pub p90: u64,
}

/// A vertex with many outgoing edges.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hub {
    pub edge_table: String,
    /// The vertex key as shown to the user (`42`, `Person #3`, `7, 2`).
    pub key: String,
    pub degree: u64,
    /// Share of the edge table's edges, 0..1, when its count is known.
    pub share: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VertexTableStats {
    pub alias: String,
    pub label: Option<String>,
    pub count: Option<u64>,
    pub orphans: Option<u64>,
}

impl VertexTableStats {
    /// Orphans as a share of the table, 0..1.
    pub fn orphan_share(&self) -> Option<f64> {
        match (self.orphans, self.count) {
            (Some(o), Some(c)) if c > 0 => Some(o as f64 / c as f64),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EdgeTableStats {
    pub alias: String,
    pub label: Option<String>,
    /// Source / destination vertex table aliases of the first connection.
    pub source: Option<String>,
    pub destination: Option<String>,
    pub count: Option<u64>,
    /// Exact distribution, ascending by degree.
    pub distribution: Vec<DegreeBucket>,
    pub histogram: Vec<HistogramBin>,
    pub degree: Option<DegreeSummary>,
    /// This table's top vertices by out-degree, highest first.
    pub hubs: Vec<Hub>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct GraphTotals {
    /// Sum over vertex tables whose count arrived.
    pub vertices: Option<u64>,
    pub edges: Option<u64>,
    pub orphans: Option<u64>,
    /// Edges per vertex (mean out-degree over the whole graph).
    pub average_degree: Option<f64>,
}

/// Something in the numbers worth pointing out.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum StatsInsight {
    EmptyVertexTable {
        vertex_table: String,
    },
    EmptyEdgeTable {
        edge_table: String,
    },
    /// One vertex holds a large share of an edge table's edges.
    HubConcentration {
        edge_table: String,
        key: String,
        percent: u32,
    },
    /// The busiest vertex has far more edges than the typical one.
    SkewedDegrees {
        edge_table: String,
        max: u64,
        mean: f64,
    },
    ManyOrphans {
        vertex_table: String,
        orphans: u64,
        percent: u32,
    },
}

impl StatsInsight {
    /// Stable id (`hub_concentration`), for translation keys and tests.
    pub fn key(&self) -> &'static str {
        match self {
            StatsInsight::EmptyVertexTable { .. } => "empty_vertex_table",
            StatsInsight::EmptyEdgeTable { .. } => "empty_edge_table",
            StatsInsight::HubConcentration { .. } => "hub_concentration",
            StatsInsight::SkewedDegrees { .. } => "skewed_degrees",
            StatsInsight::ManyOrphans { .. } => "many_orphans",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatsError {
    pub kind: StatsKind,
    pub message: String,
}

/// The stats panel model.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GraphStats {
    pub vertex_tables: Vec<VertexTableStats>,
    pub edge_tables: Vec<EdgeTableStats>,
    pub totals: GraphTotals,
    /// Top hubs across all edge tables, highest degree first.
    pub top_hubs: Vec<Hub>,
    pub insights: Vec<StatsInsight>,
    pub errors: Vec<StatsError>,
}

/// How many hubs [`GraphStats::top_hubs`] keeps.
pub const TOP_HUBS: usize = 10;

/// Thresholds for [`StatsInsight`]s.
const HUB_SHARE: f64 = 0.2;
const HUB_MIN_EDGES: u64 = 20;
const SKEW_RATIO: f64 = 10.0;
const SKEW_MIN_MAX: u64 = 50;
const ORPHAN_SHARE: f64 = 0.25;
const ORPHAN_MIN_VERTICES: u64 = 10;

/// Fold the results that have arrived into the panel model. Queries without
/// a result yet simply leave their numbers `None`.
pub fn aggregate_stats(graph: &PropertyGraph, results: &[StatsResult]) -> GraphStats {
    let mut out = GraphStats::default();
    let find = |pred: &dyn Fn(&StatsKind) -> bool| results.iter().find(|r| pred(&r.kind));

    for r in results {
        if let Err(message) = &r.outcome {
            out.errors.push(StatsError {
                kind: r.kind.clone(),
                message: message.clone(),
            });
        }
    }

    // Vertex tables: the graph's own, then any the results name that the
    // graph does not (FalkorDB counts by label).
    let mut vertex_names: Vec<(String, Option<String>)> = graph
        .vertex_tables
        .iter()
        .map(|v| (v.alias.clone(), v.labels.first().map(|l| l.name.clone())))
        .collect();
    let mut edge_names: Vec<(String, Option<String>)> = graph
        .edge_tables
        .iter()
        .map(|e| (e.alias.clone(), e.labels.first().map(|l| l.name.clone())))
        .collect();
    for r in results {
        match &r.kind {
            StatsKind::VertexCount { vertex_table } | StatsKind::OrphanCount { vertex_table } => {
                if !vertex_names.iter().any(|(a, _)| name_eq(a, vertex_table)) {
                    vertex_names.push((vertex_table.clone(), None));
                }
            }
            StatsKind::EdgeCount { edge_table }
            | StatsKind::OutDegreeDistribution { edge_table }
            | StatsKind::TopHubs { edge_table } => {
                if !edge_names.iter().any(|(a, _)| name_eq(a, edge_table)) {
                    edge_names.push((edge_table.clone(), None));
                }
            }
        }
    }

    for (alias, label) in vertex_names {
        let count = find(&|k| matches!(k, StatsKind::VertexCount { vertex_table } if name_eq(vertex_table, &alias)))
            .and_then(|r| r.outcome.as_ref().ok())
            .and_then(|rows| single_count(rows, &["vertices", "count"]));
        let orphans = find(&|k| matches!(k, StatsKind::OrphanCount { vertex_table } if name_eq(vertex_table, &alias)))
            .and_then(|r| r.outcome.as_ref().ok())
            .and_then(|rows| single_count(rows, &["orphans", "count"]));
        out.vertex_tables.push(VertexTableStats {
            alias,
            label,
            count,
            orphans,
        });
    }

    for (alias, label) in edge_names {
        let edge = graph.edge(&alias);
        let connection = edge.and_then(|e| e.connections.first());
        let source = connection.map(|c| c.source.vertex.clone());
        let destination = connection.map(|c| c.destination.vertex.clone());
        let count = find(
            &|k| matches!(k, StatsKind::EdgeCount { edge_table } if name_eq(edge_table, &alias)),
        )
        .and_then(|r| r.outcome.as_ref().ok())
        .and_then(|rows| single_count(rows, &["edges", "count"]));
        let distribution = find(&|k| matches!(k, StatsKind::OutDegreeDistribution { edge_table } if name_eq(edge_table, &alias)))
            .and_then(|r| r.outcome.as_ref().ok())
            .map(parse_distribution)
            .unwrap_or_default();
        let hubs: Vec<Hub> = find(
            &|k| matches!(k, StatsKind::TopHubs { edge_table } if name_eq(edge_table, &alias)),
        )
        .and_then(|r| r.outcome.as_ref().ok())
        .map(|rows| parse_hubs(rows, &alias, count))
        .unwrap_or_default();
        let source_count = source.as_deref().and_then(|s| {
            out.vertex_tables
                .iter()
                .find(|v| name_eq(&v.alias, s))
                .and_then(|v| v.count)
        });
        let degree = summarize_degrees(&distribution, source_count);
        let histogram = histogram(&distribution, degree.and_then(|d| d.zero_out));
        out.edge_tables.push(EdgeTableStats {
            alias,
            label,
            source,
            destination,
            count,
            histogram,
            distribution,
            degree,
            hubs,
        });
    }

    out.totals = totals(&out.vertex_tables, &out.edge_tables);
    let mut all_hubs: Vec<Hub> = out
        .edge_tables
        .iter()
        .flat_map(|e| e.hubs.iter().cloned())
        .collect();
    all_hubs.sort_by(|a, b| {
        b.degree
            .cmp(&a.degree)
            .then_with(|| a.edge_table.cmp(&b.edge_table))
            .then_with(|| a.key.cmp(&b.key))
    });
    all_hubs.truncate(TOP_HUBS);
    out.top_hubs = all_hubs;
    out.insights = insights(&out);
    out
}

fn totals(vertices: &[VertexTableStats], edges: &[EdgeTableStats]) -> GraphTotals {
    let sum = |it: &mut dyn Iterator<Item = Option<u64>>| {
        let mut any = false;
        let mut total = 0u64;
        for n in it.flatten() {
            any = true;
            total = total.saturating_add(n);
        }
        any.then_some(total)
    };
    let v = sum(&mut vertices.iter().map(|v| v.count));
    let e = sum(&mut edges.iter().map(|e| e.count));
    let o = sum(&mut vertices.iter().map(|v| v.orphans));
    GraphTotals {
        vertices: v,
        edges: e,
        orphans: o,
        average_degree: match (v, e) {
            (Some(v), Some(e)) if v > 0 => Some(e as f64 / v as f64),
            _ => None,
        },
    }
}

fn insights(stats: &GraphStats) -> Vec<StatsInsight> {
    let mut out = Vec::new();
    for v in &stats.vertex_tables {
        if v.count == Some(0) {
            out.push(StatsInsight::EmptyVertexTable {
                vertex_table: v.alias.clone(),
            });
        }
    }
    for e in &stats.edge_tables {
        if e.count == Some(0) {
            out.push(StatsInsight::EmptyEdgeTable {
                edge_table: e.alias.clone(),
            });
            continue;
        }
        if let (Some(top), Some(count)) = (e.hubs.first(), e.count)
            && count >= HUB_MIN_EDGES
            && let Some(share) = top.share
            && share >= HUB_SHARE
        {
            out.push(StatsInsight::HubConcentration {
                edge_table: e.alias.clone(),
                key: top.key.clone(),
                percent: (share * 100.0).round() as u32,
            });
        }
        if let Some(d) = e.degree
            && d.max >= SKEW_MIN_MAX
            && d.mean > 0.0
            && d.max as f64 >= SKEW_RATIO * d.mean
        {
            out.push(StatsInsight::SkewedDegrees {
                edge_table: e.alias.clone(),
                max: d.max,
                mean: d.mean,
            });
        }
    }
    for v in &stats.vertex_tables {
        if let (Some(orphans), Some(count), Some(share)) = (v.orphans, v.count, v.orphan_share())
            && count >= ORPHAN_MIN_VERTICES
            && share >= ORPHAN_SHARE
        {
            out.push(StatsInsight::ManyOrphans {
                vertex_table: v.alias.clone(),
                orphans,
                percent: (share * 100.0).round() as u32,
            });
        }
    }
    out
}

/// Read a cell as a non-negative whole number (integers, whole floats and
/// numeric text, as some engines return counts as strings or decimals).
pub fn cell_u64(cell: &CellValue) -> Option<u64> {
    match cell {
        CellValue::I64(n) => u64::try_from(*n).ok(),
        CellValue::F64(f) if f.is_finite() && *f >= 0.0 => Some(f.round() as u64),
        CellValue::Bool(_) | CellValue::Null | CellValue::F64(_) => None,
        CellValue::String(_) | CellValue::Bytes(_) => {
            let text = cell_text(cell)?;
            let t = text.trim();
            t.parse::<u64>().ok().or_else(|| {
                t.parse::<f64>()
                    .ok()
                    .filter(|f| f.is_finite() && *f >= 0.0)
                    .map(|f| f.round() as u64)
            })
        }
    }
}

/// The single count a `SELECT COUNT(*) AS …` query returns: the named
/// column of the first row, else its first numeric cell.
fn single_count(rows: &StatsRows, names: &[&str]) -> Option<u64> {
    let row = rows.rows.first()?;
    if let Some(i) = rows.column(names) {
        return row.get(i).and_then(cell_u64);
    }
    row.iter().find_map(cell_u64)
}

fn parse_distribution(rows: &StatsRows) -> Vec<DegreeBucket> {
    let degree_col = rows.column(&["degree"]).unwrap_or(0);
    let vertices_col = rows
        .column(&["vertices", "count"])
        .unwrap_or(if degree_col == 0 { 1 } else { 0 });
    let mut out: Vec<DegreeBucket> = Vec::new();
    for row in &rows.rows {
        let (Some(degree), Some(vertices)) = (
            row.get(degree_col).and_then(cell_u64),
            row.get(vertices_col).and_then(cell_u64),
        ) else {
            continue;
        };
        match out.iter_mut().find(|b| b.degree == degree) {
            Some(b) => b.vertices = b.vertices.saturating_add(vertices),
            None => out.push(DegreeBucket { degree, vertices }),
        }
    }
    out.sort_by_key(|b| b.degree);
    out
}

fn parse_hubs(rows: &StatsRows, edge_table: &str, edge_count: Option<u64>) -> Vec<Hub> {
    let width = rows
        .columns
        .len()
        .max(rows.rows.first().map_or(0, Vec::len));
    if width < 2 {
        return Vec::new();
    }
    let degree_col = rows.column(&["degree"]).unwrap_or(width - 1);
    let mut out: Vec<Hub> = rows
        .rows
        .iter()
        .filter_map(|row| {
            let degree = row.get(degree_col).and_then(cell_u64)?;
            let key_cells: Vec<&CellValue> = row
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != degree_col)
                .map(|(_, c)| c)
                .collect();
            Some(Hub {
                edge_table: edge_table.to_string(),
                key: format_hub_key(&key_cells),
                degree,
                share: edge_count
                    .filter(|c| *c > 0)
                    .map(|c| degree as f64 / c as f64),
            })
        })
        .collect();
    out.sort_by(|a, b| b.degree.cmp(&a.degree).then_with(|| a.key.cmp(&b.key)));
    out
}

/// Show a hub's key cells. SQL Server `$from_id` JSON
/// (`{"type":"node","schema":"dbo","table":"Person","id":3}`) and AGE /
/// FalkorDB element JSON with an `id` read as `Person #3`; anything else is
/// its text, comma separated.
pub fn format_hub_key(cells: &[&CellValue]) -> String {
    cells
        .iter()
        .map(|c| {
            let text = cell_text(c).unwrap_or_else(|| "NULL".to_string());
            pretty_node_ref(&text).unwrap_or(text)
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn pretty_node_ref(text: &str) -> Option<String> {
    let t = text.trim();
    if !t.starts_with('{') {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(t).ok()?;
    let id = v.get("id")?;
    let id = match id {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let label = v
        .get("table")
        .or_else(|| v.get("label"))
        .and_then(|l| l.as_str());
    Some(match label {
        Some(l) => format!("{l} #{id}"),
        None => format!("#{id}"),
    })
}

/// Summary of a degree distribution. `source_count` (vertices in the source
/// table) adds the zero-out-degree count.
pub fn summarize_degrees(
    distribution: &[DegreeBucket],
    source_count: Option<u64>,
) -> Option<DegreeSummary> {
    let active: Vec<&DegreeBucket> = distribution
        .iter()
        .filter(|b| b.degree > 0 && b.vertices > 0)
        .collect();
    let sources: u64 = active.iter().map(|b| b.vertices).sum();
    if sources == 0 {
        return None;
    }
    let edges: u128 = active
        .iter()
        .map(|b| u128::from(b.degree) * u128::from(b.vertices))
        .sum();
    let quantile = |q: f64| {
        // Smallest degree whose cumulative share reaches q.
        let target = ((sources as f64) * q).ceil().max(1.0) as u64;
        let mut seen = 0u64;
        for b in &active {
            seen += b.vertices;
            if seen >= target {
                return b.degree;
            }
        }
        active.last().map_or(0, |b| b.degree)
    };
    Some(DegreeSummary {
        sources,
        zero_out: source_count.map(|c| c.saturating_sub(sources)),
        min: active.first().map_or(0, |b| b.degree),
        max: active.last().map_or(0, |b| b.degree),
        mean: edges as f64 / sources as f64,
        median: quantile(0.5),
        p90: quantile(0.9),
    })
}

/// Power-of-two bins: `0` (when `zero_out` is given and non-zero), `1`, `2`,
/// `3-4`, `5-8`, `9-16`, … up to the largest degree. Empty inner bins are
/// kept so the bars line up on a log axis.
pub fn histogram(distribution: &[DegreeBucket], zero_out: Option<u64>) -> Vec<HistogramBin> {
    let mut out = Vec::new();
    if let Some(z) = zero_out.filter(|z| *z > 0) {
        out.push(HistogramBin {
            low: 0,
            high: 0,
            vertices: z,
        });
    }
    let Some(max) = distribution
        .iter()
        .filter(|b| b.degree > 0 && b.vertices > 0)
        .map(|b| b.degree)
        .max()
    else {
        return out;
    };
    let mut low = 1u64;
    let mut high = 1u64;
    loop {
        let vertices = distribution
            .iter()
            .filter(|b| b.degree >= low && b.degree <= high)
            .map(|b| b.vertices)
            .sum();
        out.push(HistogramBin {
            low,
            high,
            vertices,
        });
        if high >= max {
            break;
        }
        low = high + 1;
        high = high.saturating_mul(2).max(low);
    }
    out
}

/// The stats queries plus a combined script for "Open queries in editor":
/// each query preceded by a comment naming what it measures, separated so
/// the editor runs them one by one.
pub fn stats_script(queries: &[StatsQuery], separator: &str) -> String {
    queries
        .iter()
        .map(|q| {
            let what = match &q.kind {
                StatsKind::VertexCount { vertex_table } => format!("vertices in {vertex_table}"),
                StatsKind::EdgeCount { edge_table } => format!("edges in {edge_table}"),
                StatsKind::OutDegreeDistribution { edge_table } => {
                    format!("out-degree distribution of {edge_table}")
                }
                StatsKind::TopHubs { edge_table } => format!("top hubs of {edge_table}"),
                StatsKind::OrphanCount { vertex_table } => format!("orphans in {vertex_table}"),
            };
            // Redis commands have no comment syntax.
            if q.sql.starts_with("GRAPH.") {
                q.sql.clone()
            } else {
                format!("-- {what}\n{}", q.sql)
            }
        })
        .collect::<Vec<_>>()
        .join(separator)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{GraphTarget, graph_engine};
    use sqlly_lang::graph::GraphDialect;
    use sqlly_lang::graph::model::sample_social_graph;

    fn col(name: &str) -> ResultColumn {
        ResultColumn {
            name: name.to_string(),
            data_type: String::new(),
            nullable: true,
        }
    }

    fn rows(cols: &[&str], data: Vec<Vec<CellValue>>) -> Result<StatsRows, String> {
        Ok(StatsRows {
            columns: cols.iter().map(|c| col(c)).collect(),
            rows: data,
        })
    }

    fn n(v: i64) -> CellValue {
        CellValue::I64(v)
    }

    fn result(kind: StatsKind, outcome: Result<StatsRows, String>) -> StatsResult {
        StatsResult { kind, outcome }
    }

    fn social_results() -> Vec<StatsResult> {
        vec![
            result(
                StatsKind::VertexCount {
                    vertex_table: "person".into(),
                },
                rows(&["vertices"], vec![vec![n(100)]]),
            ),
            result(
                StatsKind::VertexCount {
                    vertex_table: "company".into(),
                },
                rows(&["vertices"], vec![vec![n(0)]]),
            ),
            result(
                StatsKind::EdgeCount {
                    edge_table: "knows".into(),
                },
                rows(&["edges"], vec![vec![n(300)]]),
            ),
            result(
                StatsKind::OutDegreeDistribution {
                    edge_table: "knows".into(),
                },
                // 40 people with 1, 20 with 2, 10 with 4, 1 with 160.
                rows(
                    &["degree", "vertices"],
                    vec![
                        vec![n(1), n(40)],
                        vec![n(2), n(20)],
                        vec![n(4), n(10)],
                        vec![n(160), n(1)],
                    ],
                ),
            ),
            result(
                StatsKind::TopHubs {
                    edge_table: "knows".into(),
                },
                rows(
                    &["person_id", "degree"],
                    vec![vec![n(7), n(160)], vec![n(3), n(4)]],
                ),
            ),
            result(
                StatsKind::OrphanCount {
                    vertex_table: "person".into(),
                },
                rows(&["orphans"], vec![vec![n(29)]]),
            ),
            result(
                StatsKind::EdgeCount {
                    edge_table: "likes".into(),
                },
                Err("permission denied for table likes".into()),
            ),
        ]
    }

    #[test]
    fn aggregates_counts_degrees_hubs_and_orphans() {
        let g = sample_social_graph();
        let s = aggregate_stats(&g, &social_results());
        let person = &s.vertex_tables[0];
        assert_eq!(person.alias, "person");
        assert_eq!(person.label.as_deref(), Some("Person"));
        assert_eq!(person.count, Some(100));
        assert_eq!(person.orphans, Some(29));
        assert_eq!(s.vertex_tables.len(), 4, "every graph vertex table listed");
        assert_eq!(s.vertex_tables[2].count, None, "post has no result yet");

        let knows = &s.edge_tables[0];
        assert_eq!(knows.count, Some(300));
        assert_eq!(knows.source.as_deref(), Some("person"));
        let d = knows.degree.unwrap();
        assert_eq!(d.sources, 71);
        assert_eq!(d.zero_out, Some(29));
        assert_eq!((d.min, d.max), (1, 160));
        assert_eq!(d.median, 1);
        assert_eq!(d.p90, 4);
        assert!((d.mean - 280.0 / 71.0).abs() < 1e-9);
        assert_eq!(knows.hubs[0].key, "7");
        assert_eq!(knows.hubs[0].share, Some(160.0 / 300.0));

        assert_eq!(s.totals.vertices, Some(100));
        assert_eq!(s.totals.edges, Some(300));
        assert_eq!(s.totals.average_degree, Some(3.0));
        assert_eq!(s.top_hubs.len(), 2);
        assert_eq!(s.errors.len(), 1);
        assert_eq!(s.errors[0].message, "permission denied for table likes");

        let keys: Vec<&str> = s.insights.iter().map(|i| i.key()).collect();
        assert_eq!(
            keys,
            vec![
                "empty_vertex_table",
                "hub_concentration",
                "skewed_degrees",
                "many_orphans"
            ]
        );
        assert_eq!(
            s.insights[1],
            StatsInsight::HubConcentration {
                edge_table: "knows".into(),
                key: "7".into(),
                percent: 53
            }
        );
    }

    #[test]
    fn histogram_uses_power_of_two_bins() {
        let dist = [
            DegreeBucket {
                degree: 1,
                vertices: 40,
            },
            DegreeBucket {
                degree: 2,
                vertices: 20,
            },
            DegreeBucket {
                degree: 4,
                vertices: 10,
            },
            DegreeBucket {
                degree: 20,
                vertices: 1,
            },
        ];
        let bins: Vec<(u64, u64, u64)> = histogram(&dist, Some(5))
            .into_iter()
            .map(|b| (b.low, b.high, b.vertices))
            .collect();
        assert_eq!(
            bins,
            vec![
                (0, 0, 5),
                (1, 1, 40),
                (2, 2, 20),
                (3, 4, 10),
                (5, 8, 0),
                (9, 16, 0),
                (17, 32, 1)
            ]
        );
        assert!(histogram(&[], None).is_empty());
        assert_eq!(histogram(&[], Some(3)).len(), 1);
    }

    #[test]
    fn counts_parse_from_text_floats_and_unnamed_columns() {
        let r = StatsRows {
            columns: vec![col("count(n)")],
            rows: vec![vec![CellValue::String(" 12 ".into())]],
        };
        assert_eq!(single_count(&r, &["vertices"]), Some(12));
        let r = StatsRows {
            columns: vec![],
            rows: vec![vec![CellValue::F64(7.0)]],
        };
        assert_eq!(single_count(&r, &["vertices"]), Some(7));
        assert_eq!(cell_u64(&CellValue::I64(-1)), None);
        assert_eq!(cell_u64(&CellValue::String("x".into())), None);
        assert_eq!(cell_u64(&CellValue::Null), None);
    }

    #[test]
    fn sql_server_and_age_hub_keys_read_well() {
        let json =
            CellValue::String(r#"{"type":"node","schema":"dbo","table":"Person","id":3}"#.into());
        assert_eq!(format_hub_key(&[&json]), "Person #3");
        let plain = CellValue::String("{not json".into());
        assert_eq!(format_hub_key(&[&plain]), "{not json");
        assert_eq!(format_hub_key(&[&n(1), &n(2)]), "1, 2");
        assert_eq!(format_hub_key(&[&CellValue::Null]), "NULL");
    }

    #[test]
    fn falkordb_labels_not_in_the_model_still_show() {
        let g = PropertyGraph::new("social");
        let results = vec![
            result(
                StatsKind::VertexCount {
                    vertex_table: "Person".into(),
                },
                rows(&["vertices"], vec![vec![n(5)]]),
            ),
            result(
                StatsKind::OutDegreeDistribution {
                    edge_table: "KNOWS".into(),
                },
                rows(&["degree", "vertices"], vec![vec![n(2), n(5)]]),
            ),
        ];
        let s = aggregate_stats(&g, &results);
        assert_eq!(s.vertex_tables[0].alias, "Person");
        assert_eq!(s.edge_tables[0].alias, "KNOWS");
        assert_eq!(s.edge_tables[0].degree.unwrap().zero_out, None);
        assert_eq!(s.edge_tables[0].degree.unwrap().mean, 2.0);
    }

    #[test]
    fn distribution_merges_duplicates_and_skips_bad_rows() {
        let r = StatsRows {
            columns: vec![col("degree"), col("vertices")],
            rows: vec![
                vec![n(2), n(1)],
                vec![n(1), n(3)],
                vec![n(2), n(4)],
                vec![CellValue::Null, n(9)],
            ],
        };
        assert_eq!(
            parse_distribution(&r),
            vec![
                DegreeBucket {
                    degree: 1,
                    vertices: 3
                },
                DegreeBucket {
                    degree: 2,
                    vertices: 5
                }
            ]
        );
        assert_eq!(summarize_degrees(&[], Some(10)), None);
    }

    #[test]
    fn empty_results_give_an_empty_but_complete_model() {
        let g = sample_social_graph();
        let s = aggregate_stats(&g, &[]);
        assert_eq!(s.vertex_tables.len(), 4);
        assert_eq!(s.edge_tables.len(), 4);
        assert_eq!(s.totals, GraphTotals::default());
        assert!(s.insights.is_empty());
    }

    #[test]
    fn script_comments_each_query() {
        let g = sample_social_graph();
        let pg = graph_engine(GraphTarget::Native(GraphDialect::PgPgq));
        let queries = pg.stats_queries(&g);
        let script = stats_script(&queries, ";\n\n");
        assert!(
            script.starts_with("-- vertices in person\nSELECT COUNT(*) AS vertices FROM person")
        );
        assert!(script.contains("-- out-degree distribution of knows\n"));
        let falkor = graph_engine(GraphTarget::Native(GraphDialect::FalkorDb));
        let mut fg = PropertyGraph::new("social");
        fg.vertex_tables = g.vertex_tables.clone();
        let fscript = stats_script(&falkor.stats_queries(&fg), "\n");
        // FalkorDB stats are read-only commands, so they run on locked connections.
        assert!(fscript.starts_with("GRAPH.RO_QUERY"), "{fscript}");
    }
}
