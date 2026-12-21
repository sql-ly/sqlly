//! BigQuery `statistics.query.queryPlan` stage DAG parser.
//!
//! BigQuery returns execution plans as an array of stages under
//! `statistics.query.queryPlan` on a finished `Job` resource (which is also
//! captured verbatim in `ServerStatistics.raw_json`). Each stage lists its
//! upstream `inputStages`, row counts (`recordsRead`, `recordsWritten`),
//! slot time (`slotMs`), shuffle bytes and disk spills (`shuffleOutputBytes`,
//! `shuffleOutputBytesSpilled`), worker time ratios (`waitRatioMax`,
//! `readRatioMax`, `computeRatioMax`, `writeRatioMax` and their `*Avg`
//! counterparts), and detailed `steps` (`READ`, `JOIN`, `AGGREGATE`, `SORT`,
//! `COMPUTE`, `WRITE`).
//!
//! This parser accepts any of the four shapes a caller may hold:
//! - A raw `queryPlan` JSON array (`[{ "id": "0", "name": "S00: Input", ... }]`)
//! - A `statistics.query` JSON object (`{ "queryPlan": [...] }`)
//! - A `statistics` JSON object (`{ "query": { "queryPlan": [...] } }`)
//! - A full BigQuery `Job` JSON object (`{ "statistics": { "query": { "queryPlan": [...] } } }`)

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use super::common;
use crate::plans::error::{PlanError, PlanResult};
use crate::plans::model::{ExecutionPlan, PlanEdge, PlanNode, PlanProperty, PlanSpill};
use crate::plans::warning::PlanWarning;

/// Maximum stages accepted from a single document to guard against pathological input.
const MAX_STAGES: usize = 4_096;

/// Minimum max-to-avg ratio to flag data skew when the max ratio is significant.
const SKEW_RATIO_THRESHOLD: f64 = 4.0;
const SKEW_MIN_MAX_RATIO: f64 = 0.25;

/// Minimum output-to-input expansion factor to flag a cartesian / cross-join explosion.
const EXPLOSION_FACTOR_THRESHOLD: f64 = 10.0;
const EXPLOSION_MIN_RECORDS_WRITTEN: f64 = 1_000.0;

/// Fast heuristic check for whether `doc` looks like a BigQuery `queryPlan`
/// JSON document (array, `statistics.query`, `statistics`, or `Job`).
pub fn looks_like_bigquery_query_plan(doc: &str) -> bool {
    let trimmed = doc.trim();
    if !trimmed.starts_with(['[', '{']) {
        return false;
    }
    let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
        return false;
    };
    extract_stages(&value)
        .and_then(Value::as_array)
        .is_some_and(|stages| !stages.is_empty() && stages.iter().any(looks_like_stage))
}

fn looks_like_stage(stage: &Value) -> bool {
    stage.is_object()
        && stage.get("name").and_then(Value::as_str).is_some()
        && (stage.get("steps").is_some()
            || stage.get("recordsRead").is_some()
            || stage.get("recordsWritten").is_some()
            || stage.get("slotMs").is_some()
            || stage.get("shuffleOutputBytes").is_some()
            || stage.get("inputStages").is_some())
}

fn extract_stages(root: &Value) -> Option<&Value> {
    if root.is_array() {
        return Some(root);
    }
    root.get("queryPlan")
        .or_else(|| root.get("query").and_then(|q| q.get("queryPlan")))
        .or_else(|| {
            root.get("statistics")
                .and_then(|s| s.get("query"))
                .and_then(|q| q.get("queryPlan"))
        })
}

fn extract_statistics_root(root: &Value) -> (&Value, &Value) {
    if let Some(stats) = root.get("statistics").filter(|v| v.is_object()) {
        return (stats, &stats["query"]);
    }
    if let Some(query) = root.get("query").filter(|v| v.is_object()) {
        return (root, query);
    }
    (&Value::Null, root)
}

fn json_u64(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
}

fn json_i32(value: &Value) -> Option<i32> {
    value
        .as_i64()
        .and_then(|n| i32::try_from(n).ok())
        .or_else(|| value.as_str().and_then(|s| s.trim().parse::<i32>().ok()))
}

fn json_f64(value: &Value) -> Option<f64> {
    let n = value
        .as_f64()
        .or_else(|| value.as_str().and_then(|s| s.trim().parse::<f64>().ok()))?;
    n.is_finite().then_some(n)
}

/// Parse a BigQuery `statistics.query.queryPlan` JSON payload into an
/// [`ExecutionPlan`] stage DAG.
pub fn parse_bigquery_query_plan(doc: &str) -> PlanResult<ExecutionPlan> {
    let trimmed = doc.trim();
    if trimmed.is_empty() {
        return Err(PlanError::InvalidStructure(
            "BigQuery queryPlan: empty document".to_string(),
        ));
    }
    let root: Value = serde_json::from_str(trimmed)
        .map_err(|e| PlanError::InvalidStructure(format!("BigQuery queryPlan: {e}")))?;

    let stages = extract_stages(&root)
        .and_then(Value::as_array)
        .ok_or_else(|| {
            PlanError::InvalidStructure(
                "BigQuery queryPlan: missing `queryPlan` stage array".to_string(),
            )
        })?;

    if stages.is_empty() {
        return Err(PlanError::InvalidStructure(
            "BigQuery queryPlan: stage array is empty".to_string(),
        ));
    }
    if stages.len() > MAX_STAGES {
        return Err(PlanError::InvalidStructure(format!(
            "BigQuery queryPlan: too many stages ({} > {MAX_STAGES})",
            stages.len()
        )));
    }

    let (stats_root, query_root) = extract_statistics_root(&root);

    let mut stage_nodes: Vec<PlanNode> = Vec::with_capacity(stages.len());
    let mut id_by_raw: HashMap<String, i32> = HashMap::with_capacity(stages.len());
    let mut raw_inputs: Vec<(i32, Vec<String>)> = Vec::with_capacity(stages.len());
    let mut used_ids: HashSet<i32> = HashSet::with_capacity(stages.len());
    let mut plan_warnings: Vec<PlanWarning> = Vec::new();
    let mut total_slot_ms: f64 = 0.0;
    let mut min_start_ms: Option<u64> = None;
    let mut max_end_ms: Option<u64> = None;

    for (index, stage) in stages.iter().enumerate() {
        if !stage.is_object() {
            return Err(PlanError::InvalidStructure(format!(
                "BigQuery queryPlan: stage {index} is not an object"
            )));
        }

        let raw_id = stage
            .get("id")
            .and_then(|v| {
                v.as_str()
                    .map(str::to_string)
                    .or_else(|| v.as_i64().map(|n| n.to_string()))
            })
            .unwrap_or_else(|| index.to_string());

        let mut node_id = json_i32(&stage["id"]).unwrap_or(index as i32);
        while !used_ids.insert(node_id) {
            node_id = node_id.saturating_add(1);
        }
        id_by_raw.insert(raw_id, node_id);

        let inputs: Vec<String> = stage["inputStages"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| {
                v.as_str()
                    .map(str::to_string)
                    .or_else(|| v.as_i64().map(|n| n.to_string()))
            })
            .collect();
        raw_inputs.push((node_id, inputs));

        let name = stage["name"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("Stage {node_id}"));

        let logical_op = derive_logical_op(&name, &stage["steps"]);

        let records_read = json_u64(&stage["recordsRead"]).map(|n| n as f64);
        let records_written = json_u64(&stage["recordsWritten"]).map(|n| n as f64);
        let slot_ms = json_u64(&stage["slotMs"]).map(|n| n as f64);
        if let Some(ms) = slot_ms {
            total_slot_ms += ms;
        }

        let start_ms = json_u64(&stage["startMs"]);
        let end_ms = json_u64(&stage["endMs"]);
        if let Some(s) = start_ms {
            min_start_ms = Some(min_start_ms.map_or(s, |cur| cur.min(s)));
        }
        if let Some(e) = end_ms {
            max_end_ms = Some(max_end_ms.map_or(e, |cur| cur.max(e)));
        }
        let duration_ms = match (start_ms, end_ms) {
            (Some(s), Some(e)) if e >= s => Some((e - s) as f64),
            _ => None,
        };

        let parallel_inputs =
            json_u64(&stage["parallelInputs"]).and_then(|n| u32::try_from(n).ok());
        let completed_inputs =
            json_u64(&stage["completedParallelInputs"]).and_then(|n| u32::try_from(n).ok());

        let shuffle_bytes = json_u64(&stage["shuffleOutputBytes"]);
        let shuffle_spilled = json_u64(&stage["shuffleOutputBytesSpilled"]);

        let mut node = PlanNode {
            id: node_id,
            logical_op,
            physical_op: name.clone(),
            estimated_rows: records_written.unwrap_or(0.0),
            estimated_cost: slot_ms.unwrap_or(0.0),
            actual_rows: records_written,
            actual_rows_total: records_written,
            rows_read: records_read,
            actual_time_ms: duration_ms,
            actual_self_time_ms: duration_ms,
            actual_cpu_ms: slot_ms,
            parallel: parallel_inputs.is_some_and(|n| n > 1),
            workers_planned: parallel_inputs,
            workers_launched: completed_inputs,
            ..Default::default()
        };

        if let Some(spilled) = shuffle_spilled.filter(|&b| b > 0) {
            node.spill = Some(PlanSpill {
                kind: "shuffle".to_string(),
                level: None,
                threads: None,
                written_kb: Some(spilled as f64 / 1024.0),
            });
        }

        // Parse steps for table reads, filters, joins, group/sort keys, outputs.
        let mut has_cross_join = false;
        parse_steps(&stage["steps"], &mut node, &mut has_cross_join);

        // Attach stage properties so no metric from BigQuery is lost.
        push_str_prop(&mut node.properties, "status", stage["status"].as_str());
        if let Some(ms) = slot_ms {
            push_prop(&mut node.properties, "slotMs", format!("{ms:.0}"));
        }
        if let Some(bytes) = shuffle_bytes {
            push_prop(
                &mut node.properties,
                "shuffleOutputBytes",
                format_bytes(bytes),
            );
        }
        if let Some(spilled) = shuffle_spilled {
            push_prop(
                &mut node.properties,
                "shuffleOutputBytesSpilled",
                format_bytes(spilled),
            );
        }
        for (phase, avg_key, max_key) in [
            ("waitRatio", "waitRatioAvg", "waitRatioMax"),
            ("readRatio", "readRatioAvg", "readRatioMax"),
            ("computeRatio", "computeRatioAvg", "computeRatioMax"),
            ("writeRatio", "writeRatioAvg", "writeRatioMax"),
        ] {
            if let (Some(avg), Some(max)) = (json_f64(&stage[avg_key]), json_f64(&stage[max_key])) {
                push_prop(
                    &mut node.properties,
                    phase,
                    format!("avg={avg:.3}, max={max:.3}"),
                );
            } else if let Some(max) = json_f64(&stage[max_key]) {
                push_prop(&mut node.properties, max_key, format!("{max:.3}"));
            }
        }
        for (phase, avg_key, max_key) in [
            ("waitMs", "waitMsAvg", "waitMsMax"),
            ("readMs", "readMsAvg", "readMsMax"),
            ("computeMs", "computeMsAvg", "computeMsMax"),
            ("writeMs", "writeMsAvg", "writeMsMax"),
        ] {
            if let (Some(avg), Some(max)) = (json_f64(&stage[avg_key]), json_f64(&stage[max_key])) {
                push_prop(
                    &mut node.properties,
                    phase,
                    format!("avg={avg:.0}ms, max={max:.0}ms"),
                );
            }
        }

        // Actionable warnings.
        // 1. Shuffle spill to disk.
        if let Some(spilled) = shuffle_spilled.filter(|&b| b > 0) {
            node.warnings.push(PlanWarning::SpillToTempDb);
            plan_warnings.push(PlanWarning::SpillToTempDb);
            let msg = format!(
                "Shuffle spill in {name}: {} spilled to disk",
                format_bytes(spilled)
            );
            node.warnings.push(PlanWarning::Other(msg.clone()));
            plan_warnings.push(PlanWarning::Other(msg));
        }

        // 2. Data skew (high max-to-avg ratio on compute or wait).
        detect_skew(stage, &name, &mut node.warnings, &mut plan_warnings);

        // 3. Cartesian / cross-join explosion (recordsWritten >> recordsRead).
        detect_row_explosion(
            &name,
            records_read,
            records_written,
            has_cross_join,
            &mut node.warnings,
            &mut plan_warnings,
        );

        stage_nodes.push(node);
    }

    // Build edges: from_node = parent (consumer), to_node = child (inputStage).
    let mut edges: Vec<PlanEdge> = Vec::new();
    let mut referenced_as_input: HashSet<i32> = HashSet::new();
    for (parent_id, inputs) in &raw_inputs {
        for input_raw in inputs {
            if let Some(&child_id) = id_by_raw.get(input_raw)
                && child_id != *parent_id
            {
                edges.push(PlanEdge {
                    from_node: *parent_id,
                    to_node: child_id,
                });
                referenced_as_input.insert(child_id);
            }
        }
    }

    // Order nodes root-first (output stages first, followed by their upstream
    // inputs in BFS/DFS order) so `plan.nodes[0]` is the final output stage.
    let ordered_nodes = order_root_first(stage_nodes, &edges, &referenced_as_input);

    let statement_type = query_root["statementType"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or("SELECT")
        .to_string();

    let total_slot = json_u64(&query_root["totalSlotMs"])
        .or_else(|| json_u64(&stats_root["totalSlotMs"]))
        .map(|n| n as f64)
        .unwrap_or(total_slot_ms);

    let execution_time_ms = match (
        json_u64(&stats_root["startTime"]),
        json_u64(&stats_root["endTime"]),
    ) {
        (Some(s), Some(e)) if e >= s => Some((e - s) as f64),
        _ => match (min_start_ms, max_end_ms) {
            (Some(s), Some(e)) if e >= s => Some((e - s) as f64),
            _ => None,
        },
    };

    let estimated_rows = ordered_nodes
        .first()
        .map(|root| root.estimated_rows)
        .unwrap_or(0.0);

    let mut plan = ExecutionPlan {
        statement_type,
        nodes: ordered_nodes,
        edges,
        total_subtree_cost: total_slot,
        estimated_rows,
        warnings: plan_warnings,
        dialect: Some(crate::plans::dialects::PlanDialect::BigQuery),
        source_format: Some("bigquery-query-plan".to_string()),
        has_actuals: true,
        execution_time_ms,
        cpu_time_ms: (total_slot > 0.0).then_some(total_slot),
        ..Default::default()
    };

    common::finish_plan(&mut plan);
    Ok(plan)
}

fn order_root_first(
    nodes: Vec<PlanNode>,
    edges: &[PlanEdge],
    referenced_as_input: &HashSet<i32>,
) -> Vec<PlanNode> {
    let mut by_id: HashMap<i32, PlanNode> = nodes.into_iter().map(|n| (n.id, n)).collect();
    let mut roots: Vec<i32> = by_id
        .keys()
        .copied()
        .filter(|id| !referenced_as_input.contains(id))
        .collect();
    // Highest stage id is usually the final Output stage in BigQuery.
    roots.sort_by(|a, b| b.cmp(a));

    let mut ordered = Vec::with_capacity(by_id.len());
    let mut visited = HashSet::with_capacity(by_id.len());
    let mut stack: Vec<i32> = roots.into_iter().rev().collect();

    while let Some(id) = stack.pop() {
        if !visited.insert(id) {
            continue;
        }
        if let Some(node) = by_id.remove(&id) {
            ordered.push(node);
        }
        let mut children: Vec<i32> = edges
            .iter()
            .filter(|e| e.from_node == id)
            .map(|e| e.to_node)
            .collect();
        // Push in reverse so first inputStage is visited first.
        children.reverse();
        for child in children {
            if !visited.contains(&child) {
                stack.push(child);
            }
        }
    }

    // Any disconnected or cyclic stages still get preserved deterministically.
    let mut remaining: Vec<i32> = by_id.keys().copied().collect();
    remaining.sort_by(|a, b| b.cmp(a));
    for id in remaining {
        if let Some(node) = by_id.remove(&id) {
            ordered.push(node);
        }
    }
    ordered
}

fn derive_logical_op(stage_name: &str, steps: &Value) -> String {
    if let Some((_, after)) = stage_name.split_once(':') {
        let trimmed = after.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Some(kinds) = steps.as_array().map(|arr| {
        arr.iter()
            .filter_map(|s| s["kind"].as_str())
            .collect::<Vec<_>>()
    }) && !kinds.is_empty()
    {
        return kinds.join(" -> ");
    }
    stage_name.to_string()
}

fn parse_steps(steps: &Value, node: &mut PlanNode, has_cross_join: &mut bool) {
    let Some(steps) = steps.as_array() else {
        return;
    };
    for step in steps {
        let kind = step["kind"].as_str().unwrap_or_default();
        let substeps: Vec<&str> = step["substeps"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        if !kind.is_empty() {
            if substeps.is_empty() {
                node.extra.push(kind.to_string());
            } else {
                node.extra.push(format!("{kind}: {}", substeps.join("; ")));
            }
        }
        match kind {
            "READ" => {
                for sub in &substeps {
                    let trimmed = sub.trim();
                    if let Some(from) = trimmed.strip_prefix("FROM ") {
                        let target = from.split_whitespace().next().unwrap_or_default();
                        if !target.is_empty() && !target.starts_with("__") {
                            set_relation(node, target);
                        }
                    } else if let Some(filter) = trimmed.strip_prefix("WHERE ") {
                        append_filter(node, filter);
                    }
                }
            }
            "FILTER" => {
                for sub in &substeps {
                    append_filter(node, sub.trim());
                }
            }
            "JOIN" => {
                for sub in &substeps {
                    let upper = sub.to_ascii_uppercase();
                    if upper.contains("CROSS") {
                        *has_cross_join = true;
                        node.join_type.get_or_insert_with(|| "Cross".to_string());
                    } else if upper.contains("LEFT") {
                        node.join_type.get_or_insert_with(|| "Left".to_string());
                    } else if upper.contains("RIGHT") {
                        node.join_type.get_or_insert_with(|| "Right".to_string());
                    } else if upper.contains("FULL") {
                        node.join_type.get_or_insert_with(|| "Full".to_string());
                    } else if upper.contains("SEMI") {
                        node.join_type.get_or_insert_with(|| "Semi".to_string());
                    } else if upper.contains("ANTI") {
                        node.join_type.get_or_insert_with(|| "Anti".to_string());
                    } else if upper.contains("INNER") {
                        node.join_type.get_or_insert_with(|| "Inner".to_string());
                    }
                    if let Some((_, on_clause)) = sub.split_once(" ON ") {
                        node.join_predicate = Some(on_clause.trim().to_string());
                    }
                }
            }
            "AGGREGATE" => {
                for sub in &substeps {
                    if let Some(keys) = sub.trim().strip_prefix("GROUP BY ") {
                        for key in keys.split(',') {
                            let key = key.trim();
                            if !key.is_empty() {
                                node.group_keys.push(key.to_string());
                            }
                        }
                    }
                }
            }
            "SORT" => {
                for sub in &substeps {
                    let key = sub.trim();
                    if !key.is_empty() {
                        node.sort_keys.push(key.to_string());
                    }
                }
            }
            "WRITE" => {
                for sub in &substeps {
                    let trimmed = sub.trim();
                    if !trimmed.is_empty() {
                        node.output_list.push(trimmed.to_string());
                    }
                }
            }
            _ => {}
        }
    }
}

fn set_relation(node: &mut PlanNode, target: &str) {
    let cleaned = target.trim_matches('`');
    let parts: Vec<&str> = cleaned.split('.').collect();
    match parts.as_slice() {
        [project, dataset, table] => {
            node.database = Some((*project).to_string());
            node.schema = Some((*dataset).to_string());
            node.relation = Some((*table).to_string());
            node.relation_resolved = true;
        }
        [dataset, table] => {
            node.schema = Some((*dataset).to_string());
            node.relation = Some((*table).to_string());
            node.relation_resolved = true;
        }
        [table] => {
            node.relation = Some((*table).to_string());
            node.relation_resolved = true;
        }
        _ => {
            node.relation = Some(cleaned.to_string());
        }
    }
}

fn append_filter(node: &mut PlanNode, clause: &str) {
    let clause = clause.trim();
    if clause.is_empty() {
        return;
    }
    node.filter = Some(match node.filter.take() {
        Some(existing) => format!("{existing} AND {clause}"),
        None => clause.to_string(),
    });
}

fn detect_skew(
    stage: &Value,
    stage_name: &str,
    node_warnings: &mut Vec<PlanWarning>,
    plan_warnings: &mut Vec<PlanWarning>,
) {
    for (phase, avg_key, max_key) in [
        ("compute", "computeRatioAvg", "computeRatioMax"),
        ("wait", "waitRatioAvg", "waitRatioMax"),
    ] {
        let Some(max) = json_f64(&stage[max_key]) else {
            continue;
        };
        if max < SKEW_MIN_MAX_RATIO {
            continue;
        }
        let avg = json_f64(&stage[avg_key]).unwrap_or(0.0);
        let skewed = if avg > 0.0 {
            (max / avg) >= SKEW_RATIO_THRESHOLD
        } else {
            max >= 0.5
        };
        if skewed {
            let msg = if avg > 0.0 {
                format!(
                    "Data skew in {stage_name}: {phase} max-to-avg ratio is {:.1}x (max={max:.2}, avg={avg:.2})",
                    max / avg
                )
            } else {
                format!(
                    "Data skew in {stage_name}: {phase} max ratio is {max:.2} with avg={avg:.2}"
                )
            };
            node_warnings.push(PlanWarning::Other(msg.clone()));
            plan_warnings.push(PlanWarning::Other(msg));
        }
    }
}

fn detect_row_explosion(
    stage_name: &str,
    records_read: Option<f64>,
    records_written: Option<f64>,
    has_cross_join: bool,
    node_warnings: &mut Vec<PlanWarning>,
    plan_warnings: &mut Vec<PlanWarning>,
) {
    if has_cross_join {
        node_warnings.push(PlanWarning::NoJoinPredicate);
        plan_warnings.push(PlanWarning::NoJoinPredicate);
    }
    let (Some(read), Some(written)) = (records_read, records_written) else {
        return;
    };
    if read > 0.0
        && written >= EXPLOSION_MIN_RECORDS_WRITTEN
        && (written / read) >= EXPLOSION_FACTOR_THRESHOLD
    {
        let factor = written / read;
        let msg = format!(
            "Row explosion in {stage_name}: wrote {:.0} rows from {:.0} input rows ({factor:.1}x expansion)",
            written, read
        );
        node_warnings.push(PlanWarning::Other(msg.clone()));
        plan_warnings.push(PlanWarning::Other(msg));
    }
}

fn push_prop(properties: &mut Vec<PlanProperty>, name: &str, value: String) {
    if !value.trim().is_empty() {
        properties.push(PlanProperty {
            name: name.to_string(),
            value,
        });
    }
}

fn push_str_prop(properties: &mut Vec<PlanProperty>, name: &str, value: Option<&str>) {
    if let Some(value) = value.filter(|s| !s.trim().is_empty()) {
        push_prop(properties, name, value.to_string());
    }
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.2} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.2} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REALISTIC_JOB_PLAN: &str = r#"{
        "startTime": "1700000000000",
        "endTime": "1700000005400",
        "totalSlotMs": "48200",
        "query": {
            "statementType": "SELECT",
            "totalSlotMs": "48200",
            "queryPlan": [
                {
                    "id": "0",
                    "name": "S00: Input",
                    "status": "COMPLETE",
                    "startMs": "1700000000100",
                    "endMs": "1700000001200",
                    "recordsRead": "500000",
                    "recordsWritten": "120000",
                    "shuffleOutputBytes": "15728640",
                    "shuffleOutputBytesSpilled": "0",
                    "slotMs": "8200",
                    "parallelInputs": "16",
                    "completedParallelInputs": "16",
                    "waitRatioAvg": 0.02,
                    "waitRatioMax": 0.05,
                    "readRatioAvg": 0.15,
                    "readRatioMax": 0.22,
                    "computeRatioAvg": 0.10,
                    "computeRatioMax": 0.18,
                    "writeRatioAvg": 0.04,
                    "writeRatioMax": 0.06,
                    "steps": [
                        {
                            "kind": "READ",
                            "substeps": [
                                "$1:customer_id, $2:amount",
                                "FROM my-proj.sales.orders",
                                "WHERE equal($3, 'US')"
                            ]
                        },
                        {
                            "kind": "WRITE",
                            "substeps": ["$1, $2", "TO __stage00_output", "BY HASH($1)"]
                        }
                    ]
                },
                {
                    "id": "1",
                    "name": "S01: Input",
                    "status": "COMPLETE",
                    "startMs": "1700000000150",
                    "endMs": "1700000000950",
                    "recordsRead": "50000",
                    "recordsWritten": "50000",
                    "shuffleOutputBytes": "2097152",
                    "shuffleOutputBytesSpilled": "0",
                    "slotMs": "2000",
                    "parallelInputs": "4",
                    "completedParallelInputs": "4",
                    "steps": [
                        {
                            "kind": "READ",
                            "substeps": ["$10:id, $11:segment", "FROM my-proj.sales.customers"]
                        }
                    ]
                },
                {
                    "id": "2",
                    "name": "S02: Join+",
                    "status": "COMPLETE",
                    "startMs": "1700000001250",
                    "endMs": "1700000004800",
                    "inputStages": ["0", "1"],
                    "recordsRead": "170000",
                    "recordsWritten": "2500000",
                    "shuffleOutputBytes": "268435456",
                    "shuffleOutputBytesSpilled": "67108864",
                    "slotMs": "35000",
                    "parallelInputs": "32",
                    "completedParallelInputs": "32",
                    "waitRatioAvg": 0.03,
                    "waitRatioMax": 0.08,
                    "computeRatioAvg": 0.10,
                    "computeRatioMax": 0.92,
                    "steps": [
                        {
                            "kind": "JOIN",
                            "substeps": ["INNER HASH JOIN EACH WITH EACH ON $1 = $10"]
                        },
                        {
                            "kind": "AGGREGATE",
                            "substeps": ["GROUP BY $11", "$20 := SUM($2)"]
                        }
                    ]
                },
                {
                    "id": "3",
                    "name": "S03: Output",
                    "status": "COMPLETE",
                    "startMs": "1700000004850",
                    "endMs": "1700000005350",
                    "inputStages": ["2"],
                    "recordsRead": "50",
                    "recordsWritten": "50",
                    "shuffleOutputBytes": "4096",
                    "shuffleOutputBytesSpilled": "0",
                    "slotMs": "3000",
                    "parallelInputs": "1",
                    "completedParallelInputs": "1",
                    "steps": [
                        {
                            "kind": "SORT",
                            "substeps": ["$20 DESC"]
                        },
                        {
                            "kind": "WRITE",
                            "substeps": ["$11, $20", "TO __stage03_output"]
                        }
                    ]
                }
            ]
        }
    }"#;

    #[test]
    fn parses_realistic_stage_dag_and_emits_actionable_warnings() {
        assert!(looks_like_bigquery_query_plan(REALISTIC_JOB_PLAN));

        let plan = parse_bigquery_query_plan(REALISTIC_JOB_PLAN).unwrap();
        assert_eq!(plan.source_format.as_deref(), Some("bigquery-query-plan"));
        assert_eq!(plan.statement_type, "SELECT");
        assert!(plan.has_actuals);
        assert_eq!(plan.execution_time_ms, Some(5400.0));
        assert_eq!(plan.cpu_time_ms, Some(48200.0));
        assert_eq!(plan.total_subtree_cost, 48200.0);
        assert_eq!(plan.nodes.len(), 4);

        // Root node is S03: Output (id 3).
        assert_eq!(plan.nodes[0].id, 3);
        assert_eq!(plan.nodes[0].physical_op, "S03: Output");
        assert_eq!(plan.nodes[0].logical_op, "Output");
        assert_eq!(plan.nodes[0].actual_rows, Some(50.0));
        assert_eq!(plan.nodes[0].sort_keys, ["$20 DESC"]);

        // DAG edges: 3 -> 2, 2 -> 0, 2 -> 1.
        assert_eq!(common::child_ids(&plan.edges, 3), vec![2]);
        assert_eq!(common::child_ids(&plan.edges, 2), vec![0, 1]);

        // Stage 0 extracted relation and filter.
        let s0 = plan.nodes.iter().find(|n| n.id == 0).unwrap();
        assert_eq!(s0.database.as_deref(), Some("my-proj"));
        assert_eq!(s0.schema.as_deref(), Some("sales"));
        assert_eq!(s0.relation.as_deref(), Some("orders"));
        assert_eq!(s0.filter.as_deref(), Some("equal($3, 'US')"));
        assert!(s0.parallel);
        assert_eq!(s0.workers_planned, Some(16));

        // Stage 2 has spill, data skew, and row explosion warnings.
        let s2 = plan.nodes.iter().find(|n| n.id == 2).unwrap();
        assert_eq!(s2.join_type.as_deref(), Some("Inner"));
        assert_eq!(s2.join_predicate.as_deref(), Some("$1 = $10"));
        assert_eq!(s2.group_keys, ["$11"]);
        assert!(s2.spill.is_some());
        assert_eq!(s2.spill.as_ref().unwrap().written_kb, Some(65536.0));
        assert!(
            s2.warnings
                .iter()
                .any(|w| matches!(w, PlanWarning::SpillToTempDb)),
            "expected SpillToTempDb warning: {:?}",
            s2.warnings
        );
        assert!(
            s2.warnings.iter().any(|w| matches!(
                w,
                PlanWarning::Other(msg) if msg.contains("Data skew") && msg.contains("compute")
            )),
            "expected data skew warning: {:?}",
            s2.warnings
        );
        assert!(
            s2.warnings.iter().any(|w| matches!(
                w,
                PlanWarning::Other(msg) if msg.contains("Row explosion")
            )),
            "expected row explosion warning: {:?}",
            s2.warnings
        );
    }

    #[test]
    fn accepts_raw_array_and_full_job_envelopes() {
        let raw_array = r#"[
            {
                "id": "0",
                "name": "S00: Input",
                "recordsRead": "10",
                "recordsWritten": "10",
                "slotMs": "50",
                "waitRatioAvg": 0.05,
                "waitRatioMax": 0.45
            }
        ]"#;
        assert!(looks_like_bigquery_query_plan(raw_array));
        let plan = parse_bigquery_query_plan(raw_array).unwrap();
        assert_eq!(plan.nodes.len(), 1);
        assert!(
            plan.warnings.iter().any(|w| matches!(
                w,
                PlanWarning::Other(msg) if msg.contains("Data skew") && msg.contains("wait")
            )),
            "expected wait skew warning: {:?}",
            plan.warnings
        );

        let full_job =
            format!(r#"{{"jobReference":{{"jobId":"j1"}},"statistics":{REALISTIC_JOB_PLAN}}}"#);
        assert!(looks_like_bigquery_query_plan(&full_job));
        let job_plan = parse_bigquery_query_plan(&full_job).unwrap();
        assert_eq!(job_plan.nodes.len(), 4);
    }

    #[test]
    fn cross_join_emits_no_join_predicate_warning() {
        let cross = r#"[{
            "id": "0",
            "name": "S00: Join",
            "recordsRead": "500",
            "recordsWritten": "250000",
            "steps": [{"kind": "JOIN", "substeps": ["CROSS JOIN EACH WITH ALL"]}]
        }]"#;
        let plan = parse_bigquery_query_plan(cross).unwrap();
        assert!(
            plan.warnings
                .iter()
                .any(|w| matches!(w, PlanWarning::NoJoinPredicate))
        );
        assert!(
            plan.warnings
                .iter()
                .any(|w| matches!(w, PlanWarning::Other(m) if m.contains("Row explosion")))
        );
    }

    #[test]
    fn survives_mangling_without_panicking() {
        common::assert_survives_mangling(REALISTIC_JOB_PLAN, |sample| {
            let _ = parse_bigquery_query_plan(sample);
        });
    }
}
