//! Visual Data Pipeline DAG parser and activity bottleneck waterfall analyzer.
//!
//! Parses Fabric Data Pipeline definition JSON (`properties.activities`) into a
//! directed acyclic graph with topological execution waves, cycle detection,
//! and critical-path analysis. Combines the DAG with per-activity execution
//! metrics to produce a waterfall timeline and bottleneck findings, with
//! Mermaid, Markdown, CSV, and JSON exporters.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::definition::DecodedDefinition;

/// Condition on a `dependsOn` edge between two pipeline activities.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum DependencyCondition {
    Succeeded,
    Failed,
    Completed,
    Skipped,
    Other(String),
}

impl DependencyCondition {
    pub fn from_api(raw: &str) -> Self {
        match raw.to_ascii_lowercase().as_str() {
            "succeeded" => Self::Succeeded,
            "failed" => Self::Failed,
            "completed" => Self::Completed,
            "skipped" => Self::Skipped,
            _ => Self::Other(raw.to_string()),
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Succeeded => "Succeeded",
            Self::Failed => "Failed",
            Self::Completed => "Completed",
            Self::Skipped => "Skipped",
            Self::Other(s) => s.as_str(),
        }
    }
}

/// One activity node in a Data Pipeline DAG.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PipelineNode {
    pub name: String,
    pub activity_type: String,
    pub description: Option<String>,
    /// Zero-based topological execution wave (`None` when blocked by a cycle).
    pub wave: Option<usize>,
    /// True when this node is part of or downstream of a dependency cycle.
    pub in_cycle: bool,
}

/// A directed dependency edge (`from` must finish before `to` starts).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PipelineEdge {
    pub from: String,
    pub to: String,
    pub conditions: Vec<DependencyCondition>,
}

/// Parsed Data Pipeline DAG with topological waves, cycle diagnostics, and
/// structural critical path (longest chain by activity count).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PipelineDag {
    pub pipeline_name: String,
    pub nodes: Vec<PipelineNode>,
    pub edges: Vec<PipelineEdge>,
    /// Activities grouped by topological level (parallel execution waves).
    pub waves: Vec<Vec<String>>,
    pub has_cycle: bool,
    pub cycle_nodes: Vec<String>,
    /// `(missing_upstream_activity, dependent_activity)` pairs whose upstream
    /// reference is not present in `properties.activities`.
    pub dangling_dependencies: Vec<(String, String)>,
    /// Longest structural path through the acyclic subgraph.
    pub critical_path: Vec<String>,
}

/// Parses a Fabric Data Pipeline definition JSON string into a [`PipelineDag`].
///
/// Accepts either the full pipeline content object (`{ "properties": { "activities": [...] } }`)
/// or a properties object with a top-level `activities` array.
pub fn parse_pipeline_dag(
    pipeline_name: &str,
    definition_json: &str,
) -> Result<PipelineDag, String> {
    let text = definition_json
        .strip_prefix('\u{feff}')
        .unwrap_or(definition_json);
    let root: Value =
        serde_json::from_str(text).map_err(|e| format!("invalid pipeline definition JSON: {e}"))?;

    let activities = root
        .get("properties")
        .and_then(|p| p.get("activities"))
        .or_else(|| root.get("activities"))
        .and_then(Value::as_array)
        .ok_or_else(|| {
            "pipeline definition JSON is missing a `properties.activities` array".to_string()
        })?;

    let mut nodes: Vec<PipelineNode> = Vec::with_capacity(activities.len());
    let mut node_index: BTreeMap<String, usize> = BTreeMap::new();
    let mut raw_edges: Vec<(String, String, Vec<DependencyCondition>)> = Vec::new();

    for (idx, act) in activities.iter().enumerate() {
        let name = act
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("activity at index {idx} is missing a non-empty `name`"))?
            .to_string();

        let activity_type = act
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("Unknown")
            .to_string();

        let description = act
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        if node_index.contains_key(&name) {
            return Err(format!("duplicate activity name `{name}` in pipeline"));
        }

        node_index.insert(name.clone(), nodes.len());
        nodes.push(PipelineNode {
            name: name.clone(),
            activity_type,
            description,
            wave: None,
            in_cycle: false,
        });

        if let Some(deps) = act.get("dependsOn").and_then(Value::as_array) {
            for dep in deps {
                let Some(upstream) = dep
                    .get("activity")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let conditions: Vec<DependencyCondition> = dep
                    .get("dependencyConditions")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(DependencyCondition::from_api)
                            .collect()
                    })
                    .unwrap_or_else(|| vec![DependencyCondition::Succeeded]);
                raw_edges.push((upstream.to_string(), name.clone(), conditions));
            }
        }
    }

    let mut edges: Vec<PipelineEdge> = Vec::new();
    let mut dangling_dependencies: Vec<(String, String)> = Vec::new();
    let mut adj: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    let mut in_degree: Vec<usize> = vec![0; nodes.len()];

    for (from, to, conditions) in raw_edges {
        if let (Some(&u), Some(&v)) = (node_index.get(&from), node_index.get(&to)) {
            adj.entry(u).or_default().push(v);
            in_degree[v] += 1;
            edges.push(PipelineEdge {
                from,
                to,
                conditions,
            });
        } else {
            dangling_dependencies.push((from, to));
        }
    }

    // Kahn's algorithm grouped by level (execution waves).
    let mut queue: VecDeque<usize> = VecDeque::new();
    let mut initial_roots: Vec<usize> = (0..nodes.len()).filter(|&i| in_degree[i] == 0).collect();
    initial_roots.sort_by(|&a, &b| nodes[a].name.cmp(&nodes[b].name));
    for r in initial_roots {
        queue.push_back(r);
    }

    let mut waves: Vec<Vec<String>> = Vec::new();
    let mut topo_order: Vec<usize> = Vec::with_capacity(nodes.len());
    let mut visited = vec![false; nodes.len()];

    while !queue.is_empty() {
        let wave_idx = waves.len();
        let mut current_wave: Vec<usize> = Vec::with_capacity(queue.len());
        while let Some(u) = queue.pop_front() {
            current_wave.push(u);
        }
        current_wave.sort_by(|&a, &b| nodes[a].name.cmp(&nodes[b].name));

        let mut next_candidates: BTreeSet<usize> = BTreeSet::new();
        let mut wave_names: Vec<String> = Vec::with_capacity(current_wave.len());

        for &u in &current_wave {
            visited[u] = true;
            nodes[u].wave = Some(wave_idx);
            topo_order.push(u);
            wave_names.push(nodes[u].name.clone());

            if let Some(neighbors) = adj.get(&u) {
                for &v in neighbors {
                    in_degree[v] = in_degree[v].saturating_sub(1);
                    if in_degree[v] == 0 {
                        next_candidates.insert(v);
                    }
                }
            }
        }

        waves.push(wave_names);

        let mut next_sorted: Vec<usize> = next_candidates.into_iter().collect();
        next_sorted.sort_by(|&a, &b| nodes[a].name.cmp(&nodes[b].name));
        for v in next_sorted {
            queue.push_back(v);
        }
    }

    let mut cycle_nodes: Vec<String> = Vec::new();
    for (idx, &seen) in visited.iter().enumerate() {
        if !seen {
            nodes[idx].in_cycle = true;
            cycle_nodes.push(nodes[idx].name.clone());
        }
    }
    cycle_nodes.sort();
    let has_cycle = !cycle_nodes.is_empty();

    // Structural critical path (longest chain by hop count) over acyclic nodes.
    let critical_path = longest_weighted_path(&nodes, &adj, &topo_order, |_| 1);

    Ok(PipelineDag {
        pipeline_name: pipeline_name.to_string(),
        nodes,
        edges,
        waves,
        has_cycle,
        cycle_nodes,
        dangling_dependencies,
        critical_path,
    })
}

/// Locates the pipeline content JSON inside a [`DecodedDefinition`] and parses
/// it into a [`PipelineDag`].
pub fn parse_pipeline_dag_from_definition(
    pipeline_name: &str,
    def: &DecodedDefinition,
) -> Result<PipelineDag, String> {
    let part = def
        .parts
        .iter()
        .find(|p| p.path.eq_ignore_ascii_case("pipeline-content.json"))
        .or_else(|| {
            def.parts.iter().find(|p| {
                p.text
                    .as_deref()
                    .is_some_and(|t| t.contains("\"activities\""))
            })
        })
        .ok_or_else(|| "no pipeline-content.json part found in definition".to_string())?;

    let text = part
        .text
        .as_deref()
        .ok_or_else(|| format!("pipeline part `{}` is not UTF-8 text", part.path))?;
    parse_pipeline_dag(pipeline_name, text)
}

fn longest_weighted_path(
    nodes: &[PipelineNode],
    adj: &BTreeMap<usize, Vec<usize>>,
    topo_order: &[usize],
    weight: impl Fn(&str) -> u64,
) -> Vec<String> {
    if topo_order.is_empty() {
        return Vec::new();
    }

    let mut dist: Vec<u64> = vec![0; nodes.len()];
    let mut prev: Vec<Option<usize>> = vec![None; nodes.len()];

    for &u in topo_order {
        let w = weight(&nodes[u].name);
        if dist[u] < w {
            dist[u] = w;
        }
        if let Some(neighbors) = adj.get(&u) {
            for &v in neighbors {
                let candidate = dist[u].saturating_add(weight(&nodes[v].name));
                if candidate > dist[v] {
                    dist[v] = candidate;
                    prev[v] = Some(u);
                }
            }
        }
    }

    let Some(&end) = topo_order.iter().max_by(|&&a, &&b| {
        dist[a]
            .cmp(&dist[b])
            .then_with(|| nodes[b].name.cmp(&nodes[a].name))
    }) else {
        return Vec::new();
    };

    let mut path = Vec::new();
    let mut cur = Some(end);
    while let Some(u) = cur {
        path.push(nodes[u].name.clone());
        cur = prev[u];
    }
    path.reverse();
    path
}

/// Execution telemetry for a single pipeline activity run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActivityRunMetric {
    pub activity_name: String,
    pub activity_type: String,
    pub status: String,
    /// Start timestamp in milliseconds (relative to pipeline start or Unix epoch).
    pub start_ms: u64,
    pub queued_ms: u64,
    pub execution_ms: u64,
    pub copy_bytes_read: Option<u64>,
    pub copy_throughput_mbps: Option<f64>,
    pub notebook_cold_start_ms: Option<u64>,
    pub retry_attempt: u32,
}

impl ActivityRunMetric {
    /// Combined queue + execution duration in milliseconds.
    pub fn total_ms(&self) -> u64 {
        self.queued_ms.saturating_add(self.execution_ms)
    }

    /// Completion timestamp in milliseconds.
    pub fn end_ms(&self) -> u64 {
        self.start_ms.saturating_add(self.total_ms())
    }
}

/// Categories of bottlenecks detected in an [`ActivityWaterfall`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum BottleneckKind {
    QueueBottleneck,
    SlowCopyThroughput,
    NotebookColdStart,
    RetryLoop,
    LongRunningActivity,
}

impl BottleneckKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::QueueBottleneck => "Queue Bottleneck",
            Self::SlowCopyThroughput => "Slow Copy Throughput",
            Self::NotebookColdStart => "Notebook Cold Start",
            Self::RetryLoop => "Retry Loop",
            Self::LongRunningActivity => "Long-Running Activity",
        }
    }
}

/// Severity of a detected pipeline bottleneck.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum BottleneckSeverity {
    Info,
    Warning,
    Critical,
}

impl BottleneckSeverity {
    pub fn label(self) -> &'static str {
        match self {
            Self::Info => "Info",
            Self::Warning => "Warning",
            Self::Critical => "Critical",
        }
    }
}

/// One actionable bottleneck finding from a pipeline run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BottleneckFinding {
    pub kind: BottleneckKind,
    pub severity: BottleneckSeverity,
    pub activity_name: String,
    pub summary: String,
    pub detail: String,
    /// Estimated milliseconds attributable to this bottleneck.
    pub impact_ms: u64,
}

/// Configurable thresholds for bottleneck detection.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BottleneckThresholds {
    /// Flag queue wait above this duration (ms) or when queue ratio exceeds `queue_ratio_warn`.
    pub queue_ms_warn: u64,
    /// Minimum queue share of activity total time (0.0..=1.0) to flag as queue-bound.
    pub queue_ratio_warn: f64,
    /// Minimum acceptable Copy activity throughput in MB/s when `copy_bytes_read >= copy_min_bytes`.
    pub copy_min_mbps: f64,
    /// Minimum bytes read before evaluating Copy throughput (avoids flagging tiny metadata copies).
    pub copy_min_bytes: u64,
    /// Flag notebook Spark session cold starts at or above this duration (ms).
    pub notebook_cold_start_ms_warn: u64,
    /// Flag activities running at or above this duration (ms).
    pub long_running_ms_warn: u64,
    /// Flag activities accounting for at least this fraction of total wall-clock time (when wall-clock >= 60s).
    pub long_running_share_warn: f64,
}

impl Default for BottleneckThresholds {
    fn default() -> Self {
        Self {
            queue_ms_warn: 30_000,
            queue_ratio_warn: 0.35,
            copy_min_mbps: 5.0,
            copy_min_bytes: 1_000_000,
            notebook_cold_start_ms_warn: 60_000,
            long_running_ms_warn: 600_000,
            long_running_share_warn: 0.50,
        }
    }
}

/// One row in the activity waterfall timeline.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WaterfallRow {
    pub activity_name: String,
    pub activity_type: String,
    pub status: String,
    pub wave: Option<usize>,
    /// Start offset in milliseconds relative to the earliest activity start.
    pub offset_ms: u64,
    pub queued_ms: u64,
    pub execution_ms: u64,
    pub total_ms: u64,
    pub on_critical_path: bool,
    pub copy_bytes_read: Option<u64>,
    pub copy_throughput_mbps: Option<f64>,
    pub notebook_cold_start_ms: Option<u64>,
    pub retry_attempt: u32,
}

/// Combined pipeline execution waterfall and bottleneck audit.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActivityWaterfall {
    pub pipeline_name: String,
    pub total_wall_clock_ms: u64,
    pub total_queue_ms: u64,
    pub total_execution_ms: u64,
    pub critical_path: Vec<String>,
    pub critical_path_ms: u64,
    pub rows: Vec<WaterfallRow>,
    pub findings: Vec<BottleneckFinding>,
}

/// Builds an [`ActivityWaterfall`] using default bottleneck thresholds.
pub fn build_activity_waterfall(
    dag: &PipelineDag,
    metrics: &[ActivityRunMetric],
) -> ActivityWaterfall {
    build_activity_waterfall_with_thresholds(dag, metrics, &BottleneckThresholds::default())
}

/// Builds an [`ActivityWaterfall`] with custom [`BottleneckThresholds`].
pub fn build_activity_waterfall_with_thresholds(
    dag: &PipelineDag,
    metrics: &[ActivityRunMetric],
    thresholds: &BottleneckThresholds,
) -> ActivityWaterfall {
    let min_start = metrics.iter().map(|m| m.start_ms).min().unwrap_or(0);
    let max_end = metrics
        .iter()
        .map(ActivityRunMetric::end_ms)
        .max()
        .unwrap_or(min_start);
    let total_wall_clock_ms = max_end.saturating_sub(min_start);
    let total_queue_ms: u64 = metrics.iter().map(|m| m.queued_ms).sum();
    let total_execution_ms: u64 = metrics.iter().map(|m| m.execution_ms).sum();

    // Map activity name -> summed duration across retries for critical-path weighting.
    let mut duration_by_name: BTreeMap<&str, u64> = BTreeMap::new();
    for m in metrics {
        *duration_by_name
            .entry(m.activity_name.as_str())
            .or_insert(0) += m.total_ms();
    }

    // Build adjacency and topological order from the DAG to compute duration-weighted critical path.
    let node_index: BTreeMap<&str, usize> = dag
        .nodes
        .iter()
        .enumerate()
        .map(|(i, n)| (n.name.as_str(), i))
        .collect();
    let mut adj: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for edge in &dag.edges {
        if let (Some(&u), Some(&v)) = (
            node_index.get(edge.from.as_str()),
            node_index.get(edge.to.as_str()),
        ) {
            adj.entry(u).or_default().push(v);
        }
    }
    let topo_order: Vec<usize> = dag
        .waves
        .iter()
        .flat_map(|w| w.iter())
        .filter_map(|name| node_index.get(name.as_str()).copied())
        .collect();

    let critical_path = if metrics.is_empty() {
        dag.critical_path.clone()
    } else {
        longest_weighted_path(&dag.nodes, &adj, &topo_order, |name| {
            duration_by_name.get(name).copied().unwrap_or(0)
        })
    };
    let critical_path_ms: u64 = critical_path
        .iter()
        .map(|name| duration_by_name.get(name.as_str()).copied().unwrap_or(0))
        .sum();
    let critical_set: BTreeSet<&str> = critical_path.iter().map(String::as_str).collect();

    let wave_by_name: BTreeMap<&str, Option<usize>> = dag
        .nodes
        .iter()
        .map(|n| (n.name.as_str(), n.wave))
        .collect();

    let mut rows: Vec<WaterfallRow> = metrics
        .iter()
        .map(|m| WaterfallRow {
            activity_name: m.activity_name.clone(),
            activity_type: m.activity_type.clone(),
            status: m.status.clone(),
            wave: wave_by_name
                .get(m.activity_name.as_str())
                .copied()
                .flatten(),
            offset_ms: m.start_ms.saturating_sub(min_start),
            queued_ms: m.queued_ms,
            execution_ms: m.execution_ms,
            total_ms: m.total_ms(),
            on_critical_path: critical_set.contains(m.activity_name.as_str()),
            copy_bytes_read: m.copy_bytes_read,
            copy_throughput_mbps: m.copy_throughput_mbps,
            notebook_cold_start_ms: m.notebook_cold_start_ms,
            retry_attempt: m.retry_attempt,
        })
        .collect();

    rows.sort_by(|a, b| {
        a.offset_ms
            .cmp(&b.offset_ms)
            .then_with(|| a.activity_name.cmp(&b.activity_name))
            .then_with(|| a.retry_attempt.cmp(&b.retry_attempt))
    });

    let mut findings: Vec<BottleneckFinding> = Vec::new();
    for m in metrics {
        let total = m.total_ms();

        // 1. Queue bottleneck.
        let queue_ratio = if total > 0 {
            m.queued_ms as f64 / total as f64
        } else {
            0.0
        };
        if m.queued_ms >= thresholds.queue_ms_warn
            || (total >= 5_000 && queue_ratio >= thresholds.queue_ratio_warn)
        {
            let severity = if m.queued_ms >= thresholds.queue_ms_warn.saturating_mul(3)
                || queue_ratio >= 0.60
            {
                BottleneckSeverity::Critical
            } else {
                BottleneckSeverity::Warning
            };
            findings.push(BottleneckFinding {
                kind: BottleneckKind::QueueBottleneck,
                severity,
                activity_name: m.activity_name.clone(),
                summary: format!(
                    "Queued for {} ({:.0}% of activity time)",
                    format_ms(m.queued_ms),
                    queue_ratio * 100.0
                ),
                detail: format!(
                    "Activity `{}` spent {} waiting in queue before executing for {}.",
                    m.activity_name,
                    format_ms(m.queued_ms),
                    format_ms(m.execution_ms)
                ),
                impact_ms: m.queued_ms,
            });
        }

        // 2. Slow copy throughput.
        if let Some(mbps) = m.copy_throughput_mbps {
            let bytes = m.copy_bytes_read.unwrap_or(0);
            if bytes >= thresholds.copy_min_bytes && mbps < thresholds.copy_min_mbps {
                let severity = if mbps < thresholds.copy_min_mbps / 2.0 {
                    BottleneckSeverity::Critical
                } else {
                    BottleneckSeverity::Warning
                };
                findings.push(BottleneckFinding {
                    kind: BottleneckKind::SlowCopyThroughput,
                    severity,
                    activity_name: m.activity_name.clone(),
                    summary: format!("Copy throughput {:.2} MB/s (< {:.1} MB/s target)", mbps, thresholds.copy_min_mbps),
                    detail: format!(
                        "Copy activity `{}` read {:.1} MB at {:.2} MB/s over {}. Consider staging, partitioning, or increasing DIUs.",
                        m.activity_name,
                        bytes as f64 / 1_048_576.0,
                        mbps,
                        format_ms(m.execution_ms)
                    ),
                    impact_ms: m.execution_ms,
                });
            }
        }

        // 3. Notebook cold start.
        if let Some(cold_ms) = m.notebook_cold_start_ms
            && cold_ms >= thresholds.notebook_cold_start_ms_warn
        {
            let severity = if cold_ms >= thresholds.notebook_cold_start_ms_warn.saturating_mul(2) {
                BottleneckSeverity::Critical
            } else {
                BottleneckSeverity::Warning
            };
            findings.push(BottleneckFinding {
                kind: BottleneckKind::NotebookColdStart,
                severity,
                activity_name: m.activity_name.clone(),
                summary: format!("Spark session cold start took {}", format_ms(cold_ms)),
                detail: format!(
                    "Notebook `{}` waited {} for Spark session startup. Consider starter pools or high-concurrency session sharing.",
                    m.activity_name,
                    format_ms(cold_ms)
                ),
                impact_ms: cold_ms,
            });
        }

        // 4. Retry loop.
        if m.retry_attempt > 0 {
            let severity = if m.retry_attempt >= 3 {
                BottleneckSeverity::Critical
            } else {
                BottleneckSeverity::Warning
            };
            findings.push(BottleneckFinding {
                kind: BottleneckKind::RetryLoop,
                severity,
                activity_name: m.activity_name.clone(),
                summary: format!("Required {} retry attempt(s)", m.retry_attempt),
                detail: format!(
                    "Activity `{}` ran on retry attempt {} (status: {}, duration: {}).",
                    m.activity_name,
                    m.retry_attempt,
                    m.status,
                    format_ms(total)
                ),
                impact_ms: total,
            });
        }

        // 5. Long-running activity.
        let wall_share = if total_wall_clock_ms > 0 {
            total as f64 / total_wall_clock_ms as f64
        } else {
            0.0
        };
        if total >= thresholds.long_running_ms_warn
            || (total_wall_clock_ms >= 60_000 && wall_share >= thresholds.long_running_share_warn)
        {
            let severity = if total >= thresholds.long_running_ms_warn.saturating_mul(2)
                || wall_share >= 0.70
            {
                BottleneckSeverity::Critical
            } else {
                BottleneckSeverity::Warning
            };
            findings.push(BottleneckFinding {
                kind: BottleneckKind::LongRunningActivity,
                severity,
                activity_name: m.activity_name.clone(),
                summary: format!(
                    "Ran for {} ({:.0}% of wall clock)",
                    format_ms(total),
                    wall_share * 100.0
                ),
                detail: format!(
                    "Activity `{}` ({}) dominated the pipeline run with {} total duration.",
                    m.activity_name,
                    m.activity_type,
                    format_ms(total)
                ),
                impact_ms: total,
            });
        }
    }

    findings.sort_by(|a, b| {
        b.severity
            .cmp(&a.severity)
            .then_with(|| b.impact_ms.cmp(&a.impact_ms))
            .then_with(|| a.activity_name.cmp(&b.activity_name))
            .then_with(|| a.kind.cmp(&b.kind))
    });

    ActivityWaterfall {
        pipeline_name: dag.pipeline_name.clone(),
        total_wall_clock_ms,
        total_queue_ms,
        total_execution_ms,
        critical_path,
        critical_path_ms,
        rows,
        findings,
    }
}

/// Exports a [`PipelineDag`] as a Mermaid `flowchart LR` diagram.
pub fn pipeline_dag_to_mermaid(dag: &PipelineDag) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "flowchart LR");

    let mut id_by_name: BTreeMap<&str, String> = BTreeMap::new();
    for (idx, node) in dag.nodes.iter().enumerate() {
        let id = format!("n{idx}_{}", sanitize_mermaid_id(&node.name));
        id_by_name.insert(node.name.as_str(), id.clone());
        let label = format!(
            "{}\\n[{}]",
            escape_mermaid_label(&node.name),
            escape_mermaid_label(&node.activity_type)
        );
        let _ = writeln!(out, "    {id}[\"{label}\"]");
    }

    for edge in &dag.edges {
        if let (Some(u), Some(v)) = (
            id_by_name.get(edge.from.as_str()),
            id_by_name.get(edge.to.as_str()),
        ) {
            let is_default_succeeded =
                edge.conditions.len() == 1 && edge.conditions[0] == DependencyCondition::Succeeded;
            if is_default_succeeded || edge.conditions.is_empty() {
                let _ = writeln!(out, "    {u} --> {v}");
            } else {
                let conds: Vec<&str> = edge
                    .conditions
                    .iter()
                    .map(DependencyCondition::as_str)
                    .collect();
                let _ = writeln!(out, "    {u} -->|{}| {v}", conds.join(", "));
            }
        }
    }

    if !dag.critical_path.is_empty() {
        let _ = writeln!(
            out,
            "    classDef critical stroke:#d97706,stroke-width:3px;"
        );
        let ids: Vec<&str> = dag
            .critical_path
            .iter()
            .filter_map(|n| id_by_name.get(n.as_str()).map(String::as_str))
            .collect();
        if !ids.is_empty() {
            let _ = writeln!(out, "    class {} critical;", ids.join(","));
        }
    }

    if !dag.cycle_nodes.is_empty() {
        let _ = writeln!(
            out,
            "    classDef cycle stroke:#dc2626,stroke-width:3px,stroke-dasharray: 5 5;"
        );
        let ids: Vec<&str> = dag
            .cycle_nodes
            .iter()
            .filter_map(|n| id_by_name.get(n.as_str()).map(String::as_str))
            .collect();
        if !ids.is_empty() {
            let _ = writeln!(out, "    class {} cycle;", ids.join(","));
        }
    }

    out
}

/// Exports an [`ActivityWaterfall`] as a Markdown report.
pub fn waterfall_to_markdown(waterfall: &ActivityWaterfall) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# Pipeline Waterfall: {}\n", waterfall.pipeline_name);
    let _ = writeln!(
        out,
        "- **Wall-clock duration**: {}",
        format_ms(waterfall.total_wall_clock_ms)
    );
    let _ = writeln!(
        out,
        "- **Total queue time**: {}",
        format_ms(waterfall.total_queue_ms)
    );
    let _ = writeln!(
        out,
        "- **Total execution time**: {}",
        format_ms(waterfall.total_execution_ms)
    );
    let _ = writeln!(
        out,
        "- **Critical path** ({}): {}\n",
        format_ms(waterfall.critical_path_ms),
        if waterfall.critical_path.is_empty() {
            "(none)".to_string()
        } else {
            waterfall.critical_path.join(" -> ")
        }
    );

    let _ = writeln!(out, "## Activity Timeline\n");
    let _ = writeln!(
        out,
        "| Activity | Type | Status | Wave | Offset | Queue | Exec | Total | Critical | Retries |"
    );
    let _ = writeln!(
        out,
        "| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | :---: | ---: |"
    );
    for row in &waterfall.rows {
        let wave = row.wave.map_or_else(|| "-".to_string(), |w| w.to_string());
        let crit = if row.on_critical_path { "Yes" } else { "" };
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            escape_md(&row.activity_name),
            escape_md(&row.activity_type),
            escape_md(&row.status),
            wave,
            format_ms(row.offset_ms),
            format_ms(row.queued_ms),
            format_ms(row.execution_ms),
            format_ms(row.total_ms),
            crit,
            row.retry_attempt
        );
    }

    if !waterfall.findings.is_empty() {
        let _ = writeln!(out, "\n## Bottleneck Findings\n");
        let _ = writeln!(out, "| Severity | Kind | Activity | Summary | Impact |");
        let _ = writeln!(out, "| --- | --- | --- | --- | ---: |");
        for f in &waterfall.findings {
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {} |",
                f.severity.label(),
                f.kind.label(),
                escape_md(&f.activity_name),
                escape_md(&f.summary),
                format_ms(f.impact_ms)
            );
        }
    }

    out
}

/// Exports an [`ActivityWaterfall`] as RFC 4180 CSV with LF line endings.
pub fn waterfall_to_csv(waterfall: &ActivityWaterfall) -> String {
    let mut out = String::new();
    out.push_str("pipeline_name,activity_name,activity_type,status,wave,offset_ms,queued_ms,execution_ms,total_ms,on_critical_path,copy_bytes_read,copy_throughput_mbps,notebook_cold_start_ms,retry_attempt\n");
    for row in &waterfall.rows {
        let wave = row.wave.map_or_else(String::new, |w| w.to_string());
        let bytes = row
            .copy_bytes_read
            .map_or_else(String::new, |v| v.to_string());
        let mbps = row
            .copy_throughput_mbps
            .map_or_else(String::new, |v| format!("{v:.2}"));
        let cold = row
            .notebook_cold_start_ms
            .map_or_else(String::new, |v| v.to_string());
        let fields = [
            csv_escape(&waterfall.pipeline_name),
            csv_escape(&row.activity_name),
            csv_escape(&row.activity_type),
            csv_escape(&row.status),
            wave,
            row.offset_ms.to_string(),
            row.queued_ms.to_string(),
            row.execution_ms.to_string(),
            row.total_ms.to_string(),
            row.on_critical_path.to_string(),
            bytes,
            mbps,
            cold,
            row.retry_attempt.to_string(),
        ];
        out.push_str(&fields.join(","));
        out.push('\n');
    }
    out
}

/// Exports an [`ActivityWaterfall`] as pretty-printed JSON.
pub fn waterfall_to_json(waterfall: &ActivityWaterfall) -> String {
    serde_json::to_string_pretty(waterfall).unwrap_or_else(|_| "{}".to_string())
}

/// Returns a realistic synthetic Data Pipeline DAG and waterfall demonstrating
/// parallel waves, critical path analysis, and bottleneck detection.
pub fn sample_pipeline_waterfall() -> (PipelineDag, ActivityWaterfall) {
    let def_json = r#"{
        "properties": {
            "activities": [
                {
                    "name": "Lookup_Watermark",
                    "type": "Lookup",
                    "dependsOn": []
                },
                {
                    "name": "Copy_ERP_Orders",
                    "type": "Copy",
                    "dependsOn": [
                        { "activity": "Lookup_Watermark", "dependencyConditions": ["Succeeded"] }
                    ]
                },
                {
                    "name": "NB_Clean_Orders",
                    "type": "TridentNotebook",
                    "dependsOn": [
                        { "activity": "Copy_ERP_Orders", "dependencyConditions": ["Succeeded"] }
                    ]
                },
                {
                    "name": "NB_Enrich_Customers",
                    "type": "TridentNotebook",
                    "dependsOn": [
                        { "activity": "Copy_ERP_Orders", "dependencyConditions": ["Succeeded"] }
                    ]
                },
                {
                    "name": "Refresh_Sales_Model",
                    "type": "SemanticModelRefresh",
                    "dependsOn": [
                        { "activity": "NB_Clean_Orders", "dependencyConditions": ["Succeeded"] },
                        { "activity": "NB_Enrich_Customers", "dependencyConditions": ["Succeeded"] }
                    ]
                }
            ]
        }
    }"#;

    let dag = parse_pipeline_dag("pl_nightly_sales_lakehouse", def_json)
        .expect("sample pipeline JSON is valid");

    let metrics = vec![
        ActivityRunMetric {
            activity_name: "Lookup_Watermark".into(),
            activity_type: "Lookup".into(),
            status: "Succeeded".into(),
            start_ms: 0,
            queued_ms: 1_200,
            execution_ms: 2_800,
            copy_bytes_read: None,
            copy_throughput_mbps: None,
            notebook_cold_start_ms: None,
            retry_attempt: 0,
        },
        ActivityRunMetric {
            activity_name: "Copy_ERP_Orders".into(),
            activity_type: "Copy".into(),
            status: "Succeeded".into(),
            start_ms: 4_000,
            queued_ms: 42_000,
            execution_ms: 260_000,
            copy_bytes_read: Some(450_000_000),
            copy_throughput_mbps: Some(1.65),
            notebook_cold_start_ms: None,
            retry_attempt: 1,
        },
        ActivityRunMetric {
            activity_name: "NB_Clean_Orders".into(),
            activity_type: "TridentNotebook".into(),
            status: "Succeeded".into(),
            start_ms: 306_000,
            queued_ms: 12_000,
            execution_ms: 195_000,
            copy_bytes_read: None,
            copy_throughput_mbps: None,
            notebook_cold_start_ms: Some(98_000),
            retry_attempt: 0,
        },
        ActivityRunMetric {
            activity_name: "NB_Enrich_Customers".into(),
            activity_type: "TridentNotebook".into(),
            status: "Succeeded".into(),
            start_ms: 306_000,
            queued_ms: 8_000,
            execution_ms: 85_000,
            copy_bytes_read: None,
            copy_throughput_mbps: None,
            notebook_cold_start_ms: Some(22_000),
            retry_attempt: 0,
        },
        ActivityRunMetric {
            activity_name: "Refresh_Sales_Model".into(),
            activity_type: "SemanticModelRefresh".into(),
            status: "Succeeded".into(),
            start_ms: 513_000,
            queued_ms: 3_000,
            execution_ms: 44_000,
            copy_bytes_read: None,
            copy_throughput_mbps: None,
            notebook_cold_start_ms: None,
            retry_attempt: 0,
        },
    ];

    let waterfall = build_activity_waterfall(&dag, &metrics);
    (dag, waterfall)
}

fn sanitize_mermaid_id(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

fn escape_mermaid_label(s: &str) -> String {
    s.replace('"', "'").replace('\n', " ")
}

fn escape_md(s: &str) -> String {
    s.replace('|', "\\|").replace('\n', " ")
}

fn csv_escape(field: &str) -> String {
    if field.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", field.replace('"', "\"\""))
    } else {
        field.to_string()
    }
}

fn format_ms(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1_000.0)
    } else {
        let mins = ms / 60_000;
        let secs = (ms % 60_000) / 1_000;
        format!("{mins}m {secs:02}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_dag_waves_and_critical_path() {
        let (dag, _) = sample_pipeline_waterfall();
        assert!(!dag.has_cycle);
        assert!(dag.cycle_nodes.is_empty());
        assert!(dag.dangling_dependencies.is_empty());
        assert_eq!(dag.waves.len(), 4);
        assert_eq!(dag.waves[0], vec!["Lookup_Watermark"]);
        assert_eq!(dag.waves[1], vec!["Copy_ERP_Orders"]);
        assert_eq!(dag.waves[2], vec!["NB_Clean_Orders", "NB_Enrich_Customers"]);
        assert_eq!(dag.waves[3], vec!["Refresh_Sales_Model"]);
        assert_eq!(dag.critical_path.len(), 4);
        assert_eq!(dag.critical_path.first().unwrap(), "Lookup_Watermark");
        assert_eq!(dag.critical_path.last().unwrap(), "Refresh_Sales_Model");
    }

    #[test]
    fn detects_dependency_cycles() {
        let json = r#"{
            "properties": {
                "activities": [
                    { "name": "Start", "type": "Wait", "dependsOn": [] },
                    { "name": "A", "type": "Script", "dependsOn": [
                        { "activity": "Start", "dependencyConditions": ["Succeeded"] },
                        { "activity": "B", "dependencyConditions": ["Succeeded"] }
                    ]},
                    { "name": "B", "type": "Script", "dependsOn": [
                        { "activity": "A", "dependencyConditions": ["Succeeded"] }
                    ]}
                ]
            }
        }"#;
        let dag = parse_pipeline_dag("cyclic_pl", json).unwrap();
        assert!(dag.has_cycle);
        assert_eq!(dag.cycle_nodes, vec!["A", "B"]);
        assert_eq!(dag.waves, vec![vec!["Start"]]);
    }

    #[test]
    fn records_dangling_dependencies_without_failing() {
        let json = r#"{
            "properties": {
                "activities": [
                    { "name": "Step1", "type": "Copy", "dependsOn": [
                        { "activity": "Ghost_Activity", "dependencyConditions": ["Succeeded"] }
                    ]}
                ]
            }
        }"#;
        let dag = parse_pipeline_dag("dangling_pl", json).unwrap();
        assert_eq!(
            dag.dangling_dependencies,
            vec![("Ghost_Activity".to_string(), "Step1".to_string())]
        );
        assert_eq!(dag.waves, vec![vec!["Step1"]]);
    }

    #[test]
    fn waterfall_computes_weighted_critical_path_and_bottlenecks() {
        let (_, wf) = sample_pipeline_waterfall();
        assert_eq!(wf.total_wall_clock_ms, 560_000);
        assert_eq!(wf.total_queue_ms, 66_200);
        assert_eq!(wf.total_execution_ms, 586_800);
        assert_eq!(
            wf.critical_path,
            vec![
                "Lookup_Watermark",
                "Copy_ERP_Orders",
                "NB_Clean_Orders",
                "Refresh_Sales_Model"
            ]
        );

        let kinds: BTreeSet<BottleneckKind> = wf.findings.iter().map(|f| f.kind).collect();
        assert!(kinds.contains(&BottleneckKind::QueueBottleneck));
        assert!(kinds.contains(&BottleneckKind::SlowCopyThroughput));
        assert!(kinds.contains(&BottleneckKind::NotebookColdStart));
        assert!(kinds.contains(&BottleneckKind::RetryLoop));
        assert!(kinds.contains(&BottleneckKind::LongRunningActivity));
    }

    #[test]
    fn exporters_render_valid_mermaid_markdown_csv_and_json() {
        let (dag, wf) = sample_pipeline_waterfall();

        let mermaid = pipeline_dag_to_mermaid(&dag).replace("\r\n", "\n");
        assert!(mermaid.starts_with("flowchart LR\n"));
        assert!(mermaid.contains("Copy_ERP_Orders"));
        assert!(mermaid.contains("classDef critical"));

        let md = waterfall_to_markdown(&wf).replace("\r\n", "\n");
        assert!(md.contains("# Pipeline Waterfall: pl_nightly_sales_lakehouse"));
        assert!(md.contains("## Bottleneck Findings"));

        let csv = waterfall_to_csv(&wf).replace("\r\n", "\n");
        assert_eq!(csv.lines().count(), 6); // header + 5 activities
        assert!(csv.contains("Copy_ERP_Orders"));

        let json = waterfall_to_json(&wf);
        let parsed: ActivityWaterfall = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.pipeline_name, wf.pipeline_name);
        assert_eq!(parsed.rows.len(), wf.rows.len());
    }
}
