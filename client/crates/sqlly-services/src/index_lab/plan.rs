//! Parsing of Lance/DataFusion `explain_plan` and `analyze_plan` text.
//!
//! The raw text is always kept. Lines are parsed into an operator tree with
//! `key=value` properties and, for analyze output, `metrics=[...]`. Operators
//! SQLLY does not recognize are kept verbatim and listed as unknown; derived
//! facts are `None` when the text does not show them, never guessed.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanOperatorCategory {
    VectorIndexSearch,
    FlatVectorDistance,
    ScalarIndex,
    Scan,
    Filter,
    Sort,
    Limit,
    Projection,
    Take,
    Exchange,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanNode {
    pub depth: usize,
    pub operator: String,
    pub category: PlanOperatorCategory,
    pub properties: BTreeMap<String, String>,
    /// Analyze-plan metrics for this operator, when the text includes them.
    pub metrics: BTreeMap<String, String>,
    pub raw_line: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilterStage {
    /// The scan or read operator carries the filter (pushed down).
    PushedIntoScan,
    /// A filter operator sits below the vector search.
    BeforeVectorSearch,
    /// A filter operator sits above the vector search.
    AfterVectorSearch,
    /// A filter operator with no vector search in the plan.
    Standalone,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedFilter {
    pub operator: String,
    pub expression: String,
    pub stage: FilterStage,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanFacts {
    /// `Some(true)` only when an ANN operator appears; `Some(false)` when a
    /// flat distance operator appears without one; `None` otherwise.
    pub vector_index_used: Option<bool>,
    pub vector_index_names: Vec<String>,
    pub nprobes: Option<String>,
    pub refine_factor: Option<String>,
    pub ef: Option<String>,
    pub index_deltas: Option<String>,
    pub fragments_read: Option<u64>,
    pub scalar_index_used: Option<bool>,
    pub filters: Vec<ObservedFilter>,
    pub top_k: Option<u64>,
    /// Summed I/O metrics from analyze output (`bytes_read`, `iops`,
    /// `requests`), only for keys the engine printed.
    pub io_totals: BTreeMap<String, u64>,
    pub output_rows_root: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedPlan {
    pub raw: String,
    pub is_analyze: bool,
    pub nodes: Vec<PlanNode>,
    pub unknown_operators: Vec<String>,
    pub facts: PlanFacts,
    pub caveat: String,
}

const IO_METRICS: [&str; 4] = ["bytes_read", "iops", "requests", "indices_loaded"];

pub fn parse_execution_plan(raw: &str) -> ParsedPlan {
    let mut nodes = Vec::new();
    for line in raw.lines() {
        if line.trim().is_empty() {
            continue;
        }
        nodes.push(parse_line(line));
    }
    let min_depth = nodes.iter().map(|n| n.depth).min().unwrap_or(0);
    for node in &mut nodes {
        node.depth -= min_depth;
    }
    let mut unknown_operators: Vec<String> = nodes
        .iter()
        .filter(|n| n.category == PlanOperatorCategory::Unknown)
        .map(|n| n.operator.clone())
        .collect();
    unknown_operators.sort();
    unknown_operators.dedup();
    let is_analyze = nodes.iter().any(|n| !n.metrics.is_empty());
    let facts = derive_facts(&nodes);
    ParsedPlan {
        raw: raw.to_owned(),
        is_analyze,
        nodes,
        unknown_operators,
        facts,
        caveat: "Parsed by SQLLY from the engine's plan text. Operators it does not recognize are listed as unknown and their raw lines are kept; missing facts are not inferred.".to_owned(),
    }
}

fn parse_line(line: &str) -> PlanNode {
    let indent = line.len() - line.trim_start().len();
    let trimmed = line.trim();
    let (operator, rest) = match trimmed.find(':') {
        Some(colon) if !trimmed[..colon].contains([' ', '=', '[', '(']) => {
            (trimmed[..colon].to_owned(), trimmed[colon + 1..].trim())
        }
        _ => {
            let end = trimmed
                .find(|c: char| c.is_whitespace() || c == '(' || c == '[')
                .unwrap_or(trimmed.len());
            (trimmed[..end].to_owned(), trimmed[end..].trim())
        }
    };
    let mut properties = BTreeMap::new();
    let mut metrics = BTreeMap::new();
    for part in split_top_level(rest) {
        let Some((key, value)) = part.split_once('=') else {
            continue;
        };
        let key = key.trim().to_owned();
        let value = value.trim();
        if key == "metrics" {
            let inner = value.trim_start_matches('[').trim_end_matches(']');
            for metric in split_top_level(inner) {
                if let Some((k, v)) = metric.split_once('=') {
                    metrics.insert(k.trim().to_owned(), v.trim().to_owned());
                }
            }
        } else {
            properties.insert(key, value.to_owned());
        }
    }
    PlanNode {
        depth: indent / 2,
        category: categorize(&operator),
        operator,
        properties,
        metrics,
        raw_line: line.to_owned(),
    }
}

/// Splits on commas that are not inside brackets, parentheses or quotes.
fn split_top_level(text: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut quoted = false;
    let mut start = 0;
    for (i, c) in text.char_indices() {
        match c {
            '"' => quoted = !quoted,
            '[' | '(' | '{' if !quoted => depth += 1,
            ']' | ')' | '}' if !quoted => depth -= 1,
            ',' if !quoted && depth == 0 => {
                parts.push(text[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    let last = text[start..].trim();
    if !last.is_empty() {
        parts.push(last);
    }
    parts
}

fn categorize(operator: &str) -> PlanOperatorCategory {
    use PlanOperatorCategory as C;
    match operator {
        "ANNSubIndex" | "ANNIvfPartition" | "ANNIvfSubIndex" | "ANNIvfPQ" | "ANNIvfFlat"
        | "ANNHnsw" => C::VectorIndexSearch,
        "KNNVectorDistance" | "KNNFlat" | "KNNFlatSearch" | "FlatVectorDistance" => {
            C::FlatVectorDistance
        }
        "ScalarIndexQuery" | "MaterializeIndex" | "MapIndexExec" | "FlatMatchQuery"
        | "MatchQuery" | "BoostQuery" | "PhraseQuery" => C::ScalarIndex,
        "LanceScan" | "LanceRead" | "FilteredReadExec" | "LancePushdownScan" | "DataSourceExec"
        | "LanceTableScan" => C::Scan,
        "FilterExec" | "PrefilterExec" | "LanceFilterExec" => C::Filter,
        "SortExec" | "SortPreservingMergeExec" => C::Sort,
        "GlobalLimitExec" | "LocalLimitExec" | "LimitExec" => C::Limit,
        "ProjectionExec" | "ProjectionNode" => C::Projection,
        "Take" | "TakeExec" | "AddRowAddrExec" => C::Take,
        "RepartitionExec"
        | "CoalesceBatchesExec"
        | "CoalescePartitionsExec"
        | "UnionExec"
        | "StreamingTableExec" => C::Exchange,
        _ => C::Unknown,
    }
}

fn derive_facts(nodes: &[PlanNode]) -> PlanFacts {
    let mut facts = PlanFacts::default();
    let ann_depth = nodes
        .iter()
        .filter(|n| n.category == PlanOperatorCategory::VectorIndexSearch)
        .map(|n| n.depth)
        .min();
    let has_flat = nodes
        .iter()
        .any(|n| n.category == PlanOperatorCategory::FlatVectorDistance);
    facts.vector_index_used = match (ann_depth.is_some(), has_flat) {
        (true, _) => Some(true),
        (false, true) => Some(false),
        _ => None,
    };
    let vector_depth = ann_depth.or_else(|| {
        nodes
            .iter()
            .filter(|n| n.category == PlanOperatorCategory::FlatVectorDistance)
            .map(|n| n.depth)
            .max()
    });
    if nodes
        .iter()
        .any(|n| n.category == PlanOperatorCategory::ScalarIndex)
    {
        facts.scalar_index_used = Some(true);
    }
    for node in nodes {
        let prop = |key: &str| node.properties.get(key).cloned();
        if node.category == PlanOperatorCategory::VectorIndexSearch {
            if let Some(name) = prop("name")
                && !facts.vector_index_names.contains(&name)
            {
                facts.vector_index_names.push(name);
            }
            facts.nprobes = facts
                .nprobes
                .take()
                .or_else(|| prop("nprobes"))
                .or_else(|| prop("minimum_nprobes"));
            facts.ef = facts.ef.take().or_else(|| prop("ef"));
            facts.index_deltas = facts.index_deltas.take().or_else(|| prop("deltas"));
        }
        if let Some(refine) = prop("refine_factor") {
            facts.refine_factor = Some(refine);
        }
        if let Some(fragments) = prop("num_fragments").and_then(|v| v.parse::<u64>().ok()) {
            facts.fragments_read = Some(facts.fragments_read.unwrap_or(0) + fragments);
        }
        if node.category == PlanOperatorCategory::Sort
            && let Some(expr) = node.raw_line.split("TopK(fetch=").nth(1)
            && let Some(k) = expr.split(')').next().and_then(|v| v.parse().ok())
        {
            facts.top_k = Some(k);
        }
        for key in ["full_filter", "refine_filter", "filter"] {
            if let Some(expr) = prop(key)
                && expr != "--"
                && !expr.is_empty()
                && node.category == PlanOperatorCategory::Scan
            {
                facts.filters.push(ObservedFilter {
                    operator: node.operator.clone(),
                    expression: expr,
                    stage: FilterStage::PushedIntoScan,
                });
            }
        }
        if node.category == PlanOperatorCategory::Filter {
            let expression = prop("predicate")
                .or_else(|| {
                    node.raw_line
                        .split_once(':')
                        .map(|(_, r)| r.trim().to_owned())
                })
                .unwrap_or_default();
            let stage = match vector_depth {
                // Deeper in the tree runs earlier.
                Some(depth) if node.depth > depth => FilterStage::BeforeVectorSearch,
                Some(_) => FilterStage::AfterVectorSearch,
                None => FilterStage::Standalone,
            };
            facts.filters.push(ObservedFilter {
                operator: node.operator.clone(),
                expression,
                stage,
            });
        }
        for key in IO_METRICS {
            if let Some(value) = node.metrics.get(key).and_then(|v| parse_count(v)) {
                *facts.io_totals.entry(key.to_owned()).or_insert(0) += value;
            }
        }
    }
    facts.output_rows_root = nodes
        .first()
        .and_then(|root| root.metrics.get("output_rows"))
        .and_then(|v| parse_count(v));
    facts
}

/// Parses plain integer counts (underscores allowed); anything else, such as
/// `1.2K`, is left out rather than guessed.
fn parse_count(value: &str) -> Option<u64> {
    value.replace('_', "").parse::<u64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANN_PLAN: &str = "ProjectionExec: expr=[id@2 as id, _distance@0 as _distance]
  Take: columns=\"_distance, _rowid, (id)\"
    CoalesceBatchesExec: target_batch_size=1024
      SortExec: TopK(fetch=10), expr=[_distance@0 ASC NULLS LAST], preserve_partitioning=[false]
        ANNSubIndex: name=vec_idx, k=10, deltas=1
          ANNIvfPartition: uuid=abc, minimum_nprobes=20, maximum_nprobes=None, deltas=1
          ScalarIndexQuery: query=[category = 'shoe']@category_idx
          FancyNewExec: something=1";

    #[test]
    fn parses_operators_properties_and_ann_facts() {
        let plan = parse_execution_plan(ANN_PLAN);
        assert_eq!(plan.raw, ANN_PLAN);
        assert_eq!(plan.nodes.len(), 8);
        assert_eq!(plan.nodes[0].depth, 0);
        assert_eq!(plan.nodes[4].operator, "ANNSubIndex");
        assert_eq!(plan.facts.vector_index_used, Some(true));
        assert_eq!(plan.facts.vector_index_names, vec!["vec_idx"]);
        assert_eq!(plan.facts.nprobes.as_deref(), Some("20"));
        assert_eq!(plan.facts.top_k, Some(10));
        assert_eq!(plan.facts.scalar_index_used, Some(true));
        assert_eq!(plan.unknown_operators, vec!["FancyNewExec"]);
        assert!(!plan.is_analyze);
    }

    #[test]
    fn flat_plan_reports_no_index_and_pushed_filter() {
        let plan = parse_execution_plan(
            "SortExec: TopK(fetch=5), expr=[_distance@0 ASC]
  KNNVectorDistance: metric=l2
    LanceRead: uri=/t/data, projection=[vec], num_fragments=3, range_before=None, range_after=None, row_id=true, row_addr=false, full_filter=label = Utf8(\"a\"), refine_filter=--",
        );
        assert_eq!(plan.facts.vector_index_used, Some(false));
        assert_eq!(plan.facts.fragments_read, Some(3));
        assert_eq!(plan.facts.filters.len(), 1);
        assert_eq!(plan.facts.filters[0].stage, FilterStage::PushedIntoScan);
        assert!(plan.unknown_operators.is_empty());
    }

    #[test]
    fn analyze_metrics_and_filter_stage_relative_to_vector_search() {
        let plan = parse_execution_plan(
            "FilterExec: predicate=label@1 = a, metrics=[output_rows=4, elapsed_compute=1.2ms]
  ANNSubIndex: name=i, k=10, metrics=[output_rows=10, bytes_read=2048, iops=3]
    LanceScan: uri=/x, projection=[v], metrics=[bytes_read=100, iops=1]",
        );
        assert!(plan.is_analyze);
        assert_eq!(plan.facts.io_totals.get("bytes_read"), Some(&2148));
        assert_eq!(plan.facts.io_totals.get("iops"), Some(&4));
        assert_eq!(plan.facts.output_rows_root, Some(4));
        assert_eq!(plan.facts.filters[0].stage, FilterStage::AfterVectorSearch);
        assert_eq!(
            plan.nodes[0].metrics.get("elapsed_compute").unwrap(),
            "1.2ms"
        );
    }

    #[test]
    fn unrecognized_text_yields_no_invented_facts() {
        let plan = parse_execution_plan("Something completely different");
        assert_eq!(plan.facts, PlanFacts::default());
        assert_eq!(plan.unknown_operators, vec!["Something"]);
    }
}
