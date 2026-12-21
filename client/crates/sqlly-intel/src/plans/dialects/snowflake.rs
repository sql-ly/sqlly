//! Snowflake execution plan parsers:
//!
//! 1. `EXPLAIN USING JSON <sql>` (estimated plan):
//!    Returns a JSON object with `GlobalStats` (`partitionsTotal`,
//!    `partitionsAssigned`, `bytesAssigned`) and `Operations` (an array of
//!    operator arrays, each operator carrying `id`, `operation`,
//!    `parentOperators`, `expressions`, `objects`, `partitionsAssigned`,
//!    `partitionsTotal`, `bytesAssigned`).
//! 2. `TABLE(GET_QUERY_OPERATOR_STATS('<query_id>'))` (actual runtime profile):
//!    Returns a JSON array of operator rows with `OPERATOR_ID`,
//!    `PARENT_OPERATORS`, `OPERATOR_TYPE`, `OPERATOR_ATTRIBUTES`,
//!    `EXECUTION_TIME_BREAKDOWN`, and `OPERATOR_STATISTICS` (`io`, `pruning`,
//!    `spilling`, `output_rows`, `input_rows`).

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use super::common;
use crate::plans::dialects::PlanDialect;
use crate::plans::error::{PlanError, PlanResult};
use crate::plans::model::{ExecutionPlan, PlanEdge, PlanNode, PlanProperty, PlanSpill};
use crate::plans::warning::PlanWarning;

/// Maximum operators accepted from a single document to guard against pathological input.
const MAX_OPERATORS: usize = 4_096;

/// Minimum total micro-partitions to warn on an unpruned full table scan.
const UNPRUNED_MIN_PARTITIONS: u32 = 100;

/// Minimum bytes scanned (100 MiB) before warning about a low warehouse cache hit rate.
const LOW_CACHE_MIN_BYTES: u64 = 100 * 1024 * 1024;

/// Cache hit ratio threshold (20%) below which a large scan warns about cold cache.
const LOW_CACHE_THRESHOLD: f64 = 0.20;

/// Fast heuristic check for whether `text` looks like Snowflake `EXPLAIN USING JSON` output.
pub fn looks_like_snowflake_explain_json(text: &str) -> bool {
    let trimmed = text.trim();
    if !trimmed.starts_with('{') {
        return false;
    }
    let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
        return false;
    };
    is_snowflake_explain_json(&value)
}

pub(crate) fn is_snowflake_explain_json(value: &Value) -> bool {
    let Some(obj) = value.as_object() else {
        return false;
    };
    let Some(ops) = obj.get("Operations").and_then(Value::as_array) else {
        return false;
    };
    if ops.is_empty() {
        return false;
    }
    let has_global_stats = obj
        .get("GlobalStats")
        .and_then(Value::as_object)
        .is_some_and(|g| {
            g.contains_key("partitionsTotal")
                || g.contains_key("partitionsAssigned")
                || g.contains_key("bytesAssigned")
        });
    let has_op = ops.iter().any(|entry| {
        if let Some(group) = entry.as_array() {
            group.iter().any(looks_like_explain_op)
        } else {
            looks_like_explain_op(entry)
        }
    });
    has_op && (has_global_stats || ops.iter().any(|e| e.is_array()))
}

fn looks_like_explain_op(op: &Value) -> bool {
    op.is_object()
        && op.get("operation").and_then(Value::as_str).is_some()
        && (op.get("parentOperators").is_some()
            || op.get("id").is_some()
            || op.get("partitionsAssigned").is_some()
            || op.get("partitionsTotal").is_some()
            || op.get("bytesAssigned").is_some()
            || op.get("objects").is_some())
}

/// Fast heuristic check for whether `text` looks like JSON rows from
/// `TABLE(GET_QUERY_OPERATOR_STATS('<query_id>'))`.
pub fn looks_like_snowflake_operator_stats(text: &str) -> bool {
    let trimmed = text.trim();
    if !trimmed.starts_with(['[', '{']) {
        return false;
    }
    let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
        return false;
    };
    is_snowflake_operator_stats(&value)
}

pub(crate) fn is_snowflake_operator_stats(value: &Value) -> bool {
    let Some(rows) = extract_stats_rows(value) else {
        return false;
    };
    !rows.is_empty() && rows.iter().any(|row| looks_like_stats_row(row))
}

fn looks_like_stats_row(row: &Value) -> bool {
    let Some(obj) = row.as_object() else {
        return false;
    };
    let has_id = get_ci(obj, "OPERATOR_ID").is_some();
    let has_type = get_ci(obj, "OPERATOR_TYPE")
        .and_then(Value::as_str)
        .is_some();
    let has_stats = get_ci(obj, "OPERATOR_STATISTICS").is_some()
        || get_ci(obj, "EXECUTION_TIME_BREAKDOWN").is_some()
        || get_ci(obj, "PARENT_OPERATORS").is_some();
    has_id && has_type && has_stats
}

fn extract_stats_rows(root: &Value) -> Option<Vec<&Value>> {
    if let Some(arr) = root.as_array() {
        return Some(arr.iter().collect());
    }
    if let Some(obj) = root.as_object() {
        if let Some(arr) = get_ci(obj, "rows")
            .or_else(|| get_ci(obj, "data"))
            .and_then(Value::as_array)
        {
            return Some(arr.iter().collect());
        }
        if looks_like_stats_row(root) {
            return Some(vec![root]);
        }
    }
    None
}

/// Parse Snowflake `EXPLAIN USING JSON` output into an [`ExecutionPlan`].
pub fn parse_snowflake_explain_json(text: &str) -> PlanResult<ExecutionPlan> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(PlanError::InvalidStructure(
            "Snowflake EXPLAIN USING JSON: empty document".to_string(),
        ));
    }
    let root: Value = serde_json::from_str(trimmed)
        .map_err(|e| PlanError::InvalidStructure(format!("Snowflake EXPLAIN USING JSON: {e}")))?;

    let ops_outer = root
        .get("Operations")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            PlanError::InvalidStructure(
                "Snowflake EXPLAIN USING JSON: missing `Operations` array".to_string(),
            )
        })?;

    let mut raw_ops: Vec<&Value> = Vec::new();
    for entry in ops_outer {
        if let Some(group) = entry.as_array() {
            for op in group {
                raw_ops.push(op);
            }
        } else if entry.is_object() {
            raw_ops.push(entry);
        }
    }

    if raw_ops.is_empty() {
        return Err(PlanError::InvalidStructure(
            "Snowflake EXPLAIN USING JSON: `Operations` contains no operators".to_string(),
        ));
    }
    if raw_ops.len() > MAX_OPERATORS {
        return Err(PlanError::InvalidStructure(format!(
            "Snowflake EXPLAIN USING JSON: too many operators ({} > {MAX_OPERATORS})",
            raw_ops.len()
        )));
    }

    let mut nodes: Vec<PlanNode> = Vec::with_capacity(raw_ops.len());
    let mut id_map: HashMap<i32, i32> = HashMap::with_capacity(raw_ops.len());
    let mut used_ids: HashSet<i32> = HashSet::with_capacity(raw_ops.len());
    let mut raw_parents: Vec<(i32, Vec<i32>)> = Vec::with_capacity(raw_ops.len());
    let mut plan_warnings: Vec<PlanWarning> = Vec::new();
    let mut sum_bytes: u64 = 0;

    for (index, op) in raw_ops.iter().enumerate() {
        if !op.is_object() {
            return Err(PlanError::InvalidStructure(format!(
                "Snowflake EXPLAIN USING JSON: operator {index} is not an object"
            )));
        }

        let raw_id = json_i32(&op["id"]).unwrap_or(index as i32);
        let mut node_id = raw_id;
        while !used_ids.insert(node_id) {
            node_id = node_id.saturating_add(1);
        }
        id_map.entry(raw_id).or_insert(node_id);

        let parents: Vec<i32> = op["parentOperators"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(json_i32)
            .collect();
        raw_parents.push((node_id, parents));

        let operation = op["operation"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("Unknown")
            .trim()
            .to_string();

        let partitions_assigned =
            json_u64(&op["partitionsAssigned"]).and_then(|n| u32::try_from(n).ok());
        let partitions_total = json_u64(&op["partitionsTotal"]).and_then(|n| u32::try_from(n).ok());
        let bytes_assigned = json_u64(&op["bytesAssigned"]);
        if let Some(b) = bytes_assigned {
            sum_bytes = sum_bytes.saturating_add(b);
        }

        let mut node = PlanNode {
            id: node_id,
            logical_op: operation.clone(),
            physical_op: operation.clone(),
            estimated_cost: bytes_assigned.map(|b| b as f64).unwrap_or(0.0),
            partitions_scanned: partitions_assigned,
            partitions_total,
            ..Default::default()
        };

        // Parse objects (table names).
        let objects: Vec<String> = op["objects"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        if let Some(first_obj) = objects.first() {
            set_relation(&mut node, first_obj);
        }
        if objects.len() > 1 {
            push_prop(&mut node.properties, "objects", objects.join(", "));
        }

        // Parse expressions (filters, join keys, group keys, sort keys, projections).
        let expressions: Vec<String> = op["expressions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        apply_explain_expressions(&operation, &expressions, &mut node);

        // Attach partition pruning & byte properties.
        if let Some(bytes) = bytes_assigned {
            push_prop(&mut node.properties, "bytesAssigned", format_bytes(bytes));
        }
        if let (Some(assigned), Some(total)) = (partitions_assigned, partitions_total) {
            if total > 0 {
                let pruned = total.saturating_sub(assigned);
                let pruned_pct = (pruned as f64 / total as f64) * 100.0;
                push_prop(
                    &mut node.properties,
                    "partitionPruning",
                    format!("{assigned}/{total} scanned ({pruned_pct:.1}% pruned)"),
                );
            }
            if assigned == total && total > UNPRUNED_MIN_PARTITIONS {
                let target = node.relation.clone().unwrap_or_else(|| operation.clone());
                let schema = node.schema.clone().unwrap_or_default();
                let scan_warn = PlanWarning::TableScan {
                    table: target.clone(),
                    schema,
                };
                node.warnings.push(scan_warn.clone());
                plan_warnings.push(scan_warn);

                let bytes_note = bytes_assigned
                    .map(|b| format!(" ({})", format_bytes(b)))
                    .unwrap_or_default();
                let msg = format!(
                    "Unpruned full table scan on {target}: all {total} of {total} micro-partitions assigned{bytes_note}"
                );
                node.warnings.push(PlanWarning::Other(msg.clone()));
                plan_warnings.push(PlanWarning::Other(msg));
            }
        }

        nodes.push(node);
    }

    // Build edges: from_node = parent, to_node = child.
    let mut edges: Vec<PlanEdge> = Vec::new();
    let mut has_parent: HashSet<i32> = HashSet::new();
    for (child_id, parents) in &raw_parents {
        for raw_parent in parents {
            let parent_id = id_map.get(raw_parent).copied().unwrap_or(*raw_parent);
            if parent_id != *child_id && used_ids.contains(&parent_id) {
                edges.push(PlanEdge {
                    from_node: parent_id,
                    to_node: *child_id,
                });
                has_parent.insert(*child_id);
            }
        }
    }

    let ordered_nodes = order_root_first(nodes, &edges, &has_parent);

    let mut notes = Vec::new();
    let mut global_bytes = sum_bytes;
    if let Some(global) = root.get("GlobalStats").and_then(Value::as_object) {
        let p_total = global.get("partitionsTotal").and_then(json_u64);
        let p_assigned = global.get("partitionsAssigned").and_then(json_u64);
        let b_assigned = global.get("bytesAssigned").and_then(json_u64);
        if let Some(b) = b_assigned {
            global_bytes = b;
        }
        let mut parts = Vec::new();
        if let (Some(a), Some(t)) = (p_assigned, p_total) {
            if t > 0 {
                let pct = (t.saturating_sub(a) as f64 / t as f64) * 100.0;
                parts.push(format!("partitions: {a}/{t} assigned ({pct:.1}% pruned)"));
            } else {
                parts.push(format!("partitions: {a}/{t}"));
            }
        }
        if let Some(b) = b_assigned {
            parts.push(format!("bytes assigned: {}", format_bytes(b)));
        }
        if !parts.is_empty() {
            notes.push(format!("GlobalStats: {}", parts.join(", ")));
        }
    }

    let mut plan = ExecutionPlan {
        statement_type: "EXPLAIN".to_string(),
        nodes: ordered_nodes,
        edges,
        total_subtree_cost: global_bytes as f64,
        estimated_rows: 0.0,
        warnings: plan_warnings,
        dialect: Some(PlanDialect::Snowflake),
        source_format: Some("snowflake-json".to_string()),
        has_actuals: false,
        notes,
        ..Default::default()
    };

    common::finish_plan(&mut plan);
    Ok(plan)
}

/// Parse JSON output from Snowflake `TABLE(GET_QUERY_OPERATOR_STATS('<query_id>'))`
/// into an [`ExecutionPlan`] with actual runtime metrics and FinOps warnings.
pub fn parse_snowflake_operator_stats(text: &str) -> PlanResult<ExecutionPlan> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(PlanError::InvalidStructure(
            "Snowflake GET_QUERY_OPERATOR_STATS: empty document".to_string(),
        ));
    }
    let root: Value = serde_json::from_str(trimmed).map_err(|e| {
        PlanError::InvalidStructure(format!("Snowflake GET_QUERY_OPERATOR_STATS: {e}"))
    })?;

    let rows = extract_stats_rows(&root).ok_or_else(|| {
        PlanError::InvalidStructure(
            "Snowflake GET_QUERY_OPERATOR_STATS: expected JSON array of operator stat rows"
                .to_string(),
        )
    })?;

    if rows.is_empty() {
        return Err(PlanError::InvalidStructure(
            "Snowflake GET_QUERY_OPERATOR_STATS: operator array is empty".to_string(),
        ));
    }
    if rows.len() > MAX_OPERATORS {
        return Err(PlanError::InvalidStructure(format!(
            "Snowflake GET_QUERY_OPERATOR_STATS: too many operators ({} > {MAX_OPERATORS})",
            rows.len()
        )));
    }

    let mut nodes: Vec<PlanNode> = Vec::with_capacity(rows.len());
    let mut id_map: HashMap<i32, i32> = HashMap::with_capacity(rows.len());
    let mut used_ids: HashSet<i32> = HashSet::with_capacity(rows.len());
    let mut raw_parents: Vec<(i32, Vec<i32>)> = Vec::with_capacity(rows.len());
    let mut plan_warnings: Vec<PlanWarning> = Vec::new();
    let mut total_pct_cost: f64 = 0.0;

    for (index, row) in rows.iter().enumerate() {
        let Some(obj) = row.as_object() else {
            return Err(PlanError::InvalidStructure(format!(
                "Snowflake GET_QUERY_OPERATOR_STATS: row {index} is not an object"
            )));
        };

        let raw_id = get_ci(obj, "OPERATOR_ID")
            .and_then(json_i32)
            .unwrap_or(index as i32);
        let mut node_id = raw_id;
        while !used_ids.insert(node_id) {
            node_id = node_id.saturating_add(1);
        }
        id_map.entry(raw_id).or_insert(node_id);

        let parents = parse_parent_operators(obj);
        raw_parents.push((node_id, parents));

        let op_type = get_ci(obj, "OPERATOR_TYPE")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("Unknown")
            .trim()
            .to_string();

        let breakdown = get_ci(obj, "EXECUTION_TIME_BREAKDOWN")
            .and_then(parse_variant_value)
            .unwrap_or(Value::Null);
        let stats = get_ci(obj, "OPERATOR_STATISTICS")
            .and_then(parse_variant_value)
            .unwrap_or(Value::Null);
        let attrs = get_ci(obj, "OPERATOR_ATTRIBUTES")
            .and_then(parse_variant_value)
            .unwrap_or(Value::Null);

        let overall_pct = breakdown
            .get("overall_percentage")
            .and_then(json_f64)
            .map(|p| if p <= 1.0 { p * 100.0 } else { p });
        if let Some(p) = overall_pct {
            total_pct_cost += p;
        }

        let output_rows = stats.get("output_rows").and_then(json_f64).or_else(|| {
            stats
                .get("output_rows")
                .and_then(json_u64)
                .map(|n| n as f64)
        });
        let input_rows = stats
            .get("input_rows")
            .and_then(json_f64)
            .or_else(|| stats.get("input_rows").and_then(json_u64).map(|n| n as f64));

        let io = stats.get("io").unwrap_or(&Value::Null);
        let bytes_scanned = io.get("bytes_scanned").and_then(json_u64);
        let cache_ratio = io
            .get("percentage_scanned_from_cache")
            .and_then(json_f64)
            .map(|v| if v > 1.0 { v / 100.0 } else { v });

        let pruning = stats.get("pruning").unwrap_or(&Value::Null);
        let partitions_scanned = pruning
            .get("partitions_scanned")
            .and_then(json_u64)
            .and_then(|n| u32::try_from(n).ok());
        let partitions_total = pruning
            .get("partitions_total")
            .and_then(json_u64)
            .and_then(|n| u32::try_from(n).ok());

        let spilling = stats.get("spilling").unwrap_or(&Value::Null);
        let spilled_local = spilling
            .get("bytes_spilled_local_storage")
            .and_then(json_u64)
            .unwrap_or(0);
        let spilled_remote = spilling
            .get("bytes_spilled_remote_storage")
            .and_then(json_u64)
            .unwrap_or(0);

        let mut node = PlanNode {
            id: node_id,
            logical_op: op_type.clone(),
            physical_op: op_type.clone(),
            estimated_rows: output_rows.unwrap_or(0.0),
            estimated_cost: overall_pct.unwrap_or(0.0),
            actual_rows: output_rows,
            actual_rows_total: output_rows,
            rows_read: input_rows,
            partitions_scanned,
            partitions_total,
            ..Default::default()
        };

        apply_operator_attributes(&op_type, &attrs, &mut node);

        // Attach runtime properties.
        if let Some(p) = overall_pct {
            push_prop(
                &mut node.properties,
                "overallPercentage",
                format!("{p:.1}%"),
            );
        }
        for (key, label) in [
            ("processing", "processingPct"),
            ("local_disk_io", "localDiskIoPct"),
            ("remote_disk_io", "remoteDiskIoPct"),
            ("network_communication", "networkPct"),
            ("synchronization", "syncPct"),
            ("initialization", "initPct"),
        ] {
            if let Some(val) = breakdown.get(key).and_then(json_f64)
                && val > 0.0
            {
                let pct = if val <= 1.0 { val * 100.0 } else { val };
                push_prop(&mut node.properties, label, format!("{pct:.1}%"));
            }
        }
        if let Some(bytes) = bytes_scanned {
            push_prop(&mut node.properties, "bytesScanned", format_bytes(bytes));
        }
        if let Some(ratio) = cache_ratio {
            push_prop(
                &mut node.properties,
                "cacheHitPercent",
                format!("{:.1}%", ratio * 100.0),
            );
        }
        if let (Some(scanned), Some(total)) = (partitions_scanned, partitions_total)
            && total > 0
        {
            let pruned_pct = (total.saturating_sub(scanned) as f64 / total as f64) * 100.0;
            push_prop(
                &mut node.properties,
                "partitionPruning",
                format!("{scanned}/{total} scanned ({pruned_pct:.1}% pruned)"),
            );
        }
        if spilled_local > 0 {
            push_prop(
                &mut node.properties,
                "spilledLocalBytes",
                format_bytes(spilled_local),
            );
        }
        if spilled_remote > 0 {
            push_prop(
                &mut node.properties,
                "spilledRemoteBytes",
                format_bytes(spilled_remote),
            );
        }

        // Spill struct + warnings.
        if spilled_remote > 0 || spilled_local > 0 {
            let total_spilled = spilled_local.saturating_add(spilled_remote);
            node.spill = Some(PlanSpill {
                kind: if spilled_remote > 0 {
                    "remote".to_string()
                } else {
                    "local".to_string()
                },
                level: None,
                threads: None,
                written_kb: Some(total_spilled as f64 / 1024.0),
            });
            node.warnings.push(PlanWarning::SpillToTempDb);
            plan_warnings.push(PlanWarning::SpillToTempDb);

            if spilled_remote > 0 {
                let msg = format!(
                    "Remote storage spill in {op_type}: {} spilled to remote storage",
                    format_bytes(spilled_remote)
                );
                node.warnings.push(PlanWarning::Other(msg.clone()));
                plan_warnings.push(PlanWarning::Other(msg));
            }
            if spilled_local > 0 {
                let msg = format!(
                    "Local disk spill in {op_type}: {} spilled to local storage",
                    format_bytes(spilled_local)
                );
                node.warnings.push(PlanWarning::Other(msg.clone()));
                plan_warnings.push(PlanWarning::Other(msg));
            }
        }

        let target = node.relation.clone().unwrap_or_else(|| op_type.clone());

        // Pruning warning.
        if let (Some(scanned), Some(total)) = (partitions_scanned, partitions_total)
            && total > UNPRUNED_MIN_PARTITIONS
            && (scanned as f64 / total as f64) >= 0.90
        {
            let schema = node.schema.clone().unwrap_or_default();
            let scan_warn = PlanWarning::TableScan {
                table: target.clone(),
                schema,
            };
            node.warnings.push(scan_warn.clone());
            plan_warnings.push(scan_warn);

            let pruned_pct = (total.saturating_sub(scanned) as f64 / total as f64) * 100.0;
            let msg = format!(
                "Low micro-partition pruning on {target}: {scanned} of {total} partitions scanned ({pruned_pct:.1}% pruned)"
            );
            node.warnings.push(PlanWarning::Other(msg.clone()));
            plan_warnings.push(PlanWarning::Other(msg));
        }

        // Low cache hit warning.
        if let (Some(bytes), Some(ratio)) = (bytes_scanned, cache_ratio)
            && bytes >= LOW_CACHE_MIN_BYTES
            && ratio < LOW_CACHE_THRESHOLD
        {
            let msg = format!(
                "Low warehouse cache hit on {target}: {:.1}% of {} scanned from local cache",
                ratio * 100.0,
                format_bytes(bytes)
            );
            node.warnings.push(PlanWarning::Other(msg.clone()));
            plan_warnings.push(PlanWarning::Other(msg));
        }

        nodes.push(node);
    }

    // Build edges: from_node = parent, to_node = child.
    let mut edges: Vec<PlanEdge> = Vec::new();
    let mut has_parent: HashSet<i32> = HashSet::new();
    for (child_id, parents) in &raw_parents {
        for raw_parent in parents {
            let parent_id = id_map.get(raw_parent).copied().unwrap_or(*raw_parent);
            if parent_id != *child_id && used_ids.contains(&parent_id) {
                edges.push(PlanEdge {
                    from_node: parent_id,
                    to_node: *child_id,
                });
                has_parent.insert(*child_id);
            }
        }
    }

    let ordered_nodes = order_root_first(nodes, &edges, &has_parent);
    let estimated_rows = ordered_nodes
        .first()
        .map(|root| root.estimated_rows)
        .unwrap_or(0.0);

    let mut plan = ExecutionPlan {
        statement_type: "GET_QUERY_OPERATOR_STATS".to_string(),
        nodes: ordered_nodes,
        edges,
        total_subtree_cost: if total_pct_cost > 0.0 {
            total_pct_cost
        } else {
            100.0
        },
        estimated_rows,
        warnings: plan_warnings,
        dialect: Some(PlanDialect::Snowflake),
        source_format: Some("snowflake-operator-stats".to_string()),
        has_actuals: true,
        ..Default::default()
    };

    common::finish_plan(&mut plan);
    Ok(plan)
}

fn order_root_first(
    nodes: Vec<PlanNode>,
    edges: &[PlanEdge],
    has_parent: &HashSet<i32>,
) -> Vec<PlanNode> {
    let mut by_id: HashMap<i32, PlanNode> = nodes.into_iter().map(|n| (n.id, n)).collect();
    let mut roots: Vec<i32> = by_id
        .keys()
        .copied()
        .filter(|id| !has_parent.contains(id))
        .collect();
    roots.sort();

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
        children.reverse();
        for child in children {
            if !visited.contains(&child) {
                stack.push(child);
            }
        }
    }

    let mut remaining: Vec<i32> = by_id.keys().copied().collect();
    remaining.sort();
    for id in remaining {
        if let Some(node) = by_id.remove(&id) {
            ordered.push(node);
        }
    }
    ordered
}

fn apply_explain_expressions(operation: &str, expressions: &[String], node: &mut PlanNode) {
    if expressions.is_empty() {
        return;
    }
    let op_lower = operation.to_ascii_lowercase();
    if op_lower == "filter" || op_lower == "joinfilter" {
        node.filter = Some(expressions.join(" AND "));
    } else if op_lower.contains("join") {
        node.join_type = derive_join_type(&op_lower);
        let mut preds = Vec::new();
        for expr in expressions {
            if let Some(rest) = expr
                .strip_prefix("joinKey:")
                .or_else(|| expr.strip_prefix("joinFilter:"))
            {
                let trimmed = rest.trim();
                if !trimmed.is_empty() {
                    preds.push(trimmed.to_string());
                }
            } else {
                preds.push(expr.clone());
            }
        }
        if !preds.is_empty() {
            node.join_predicate = Some(preds.join(" AND "));
        }
    } else if op_lower == "aggregate" || op_lower == "groupingsets" {
        for expr in expressions {
            if let Some(rest) = expr.strip_prefix("groupKeys:") {
                for key in split_bracket_list(rest) {
                    node.group_keys.push(key);
                }
            }
        }
    } else if op_lower.starts_with("sort") {
        for expr in expressions {
            let trimmed = expr.strip_prefix("sortKeys:").unwrap_or(expr);
            for key in split_bracket_list(trimmed) {
                node.sort_keys.push(key);
            }
        }
    }
    node.output_list = expressions.to_vec();
}

fn apply_operator_attributes(op_type: &str, attrs: &Value, node: &mut PlanNode) {
    let Some(obj) = attrs.as_object() else {
        return;
    };
    if let Some(table) = obj.get("table_name").and_then(Value::as_str) {
        set_relation(node, table);
    }
    if let Some(filter) = obj.get("filter_condition").and_then(Value::as_str) {
        let trimmed = filter.trim();
        if !trimmed.is_empty() {
            node.filter = Some(trimmed.to_string());
        }
    }
    if let Some(jt) = obj.get("join_type").and_then(Value::as_str) {
        node.join_type =
            derive_join_type(&jt.to_ascii_lowercase()).or_else(|| Some(jt.to_string()));
    } else if op_type.to_ascii_lowercase().contains("join") {
        node.join_type = derive_join_type(&op_type.to_ascii_lowercase());
    }
    if let Some(cond) = obj
        .get("equality_join_condition")
        .or_else(|| obj.get("additional_join_condition"))
        .and_then(Value::as_str)
    {
        let trimmed = cond.trim();
        if !trimmed.is_empty() {
            node.join_predicate = Some(trimmed.to_string());
        }
    }
    if let Some(keys) = obj.get("grouping_keys").and_then(Value::as_array) {
        for key in keys.iter().filter_map(Value::as_str) {
            node.group_keys.push(key.to_string());
        }
    }
    if let Some(keys) = obj.get("sort_keys").and_then(Value::as_array) {
        for key in keys.iter().filter_map(Value::as_str) {
            node.sort_keys.push(key.to_string());
        }
    }
    if let Some(cols) = obj.get("columns").and_then(Value::as_array) {
        for col in cols.iter().filter_map(Value::as_str) {
            node.output_columns.push(col.to_string());
        }
    }
}

fn derive_join_type(lower: &str) -> Option<String> {
    if lower.contains("cartesian") || lower.contains("cross") {
        Some("Cross".to_string())
    } else if lower.contains("left") {
        Some("Left".to_string())
    } else if lower.contains("right") {
        Some("Right".to_string())
    } else if lower.contains("full") {
        Some("Full".to_string())
    } else if lower.contains("semi") {
        Some("Semi".to_string())
    } else if lower.contains("anti") {
        Some("Anti".to_string())
    } else if lower.contains("inner") {
        Some("Inner".to_string())
    } else {
        None
    }
}

fn split_bracket_list(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    let inner = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    inner
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn parse_parent_operators(obj: &serde_json::Map<String, Value>) -> Vec<i32> {
    if let Some(raw) = get_ci(obj, "PARENT_OPERATORS")
        && let Some(parsed) = parse_variant_value(raw)
    {
        if let Some(arr) = parsed.as_array() {
            return arr.iter().filter_map(json_i32).collect();
        }
        if let Some(id) = json_i32(&parsed) {
            return vec![id];
        }
    }
    if let Some(id) = get_ci(obj, "PARENT_OPERATOR").and_then(json_i32) {
        return vec![id];
    }
    Vec::new()
}

fn parse_variant_value(val: &Value) -> Option<Value> {
    match val {
        Value::Object(_) | Value::Array(_) => Some(val.clone()),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            serde_json::from_str::<Value>(trimmed).ok()
        }
        _ => None,
    }
}

fn set_relation(node: &mut PlanNode, raw: &str) {
    let clean = raw.trim().trim_matches('"');
    if clean.is_empty() {
        return;
    }
    let parts: Vec<&str> = clean
        .split('.')
        .map(|p| p.trim().trim_matches('"'))
        .filter(|p| !p.is_empty())
        .collect();
    match parts.as_slice() {
        [db, schema, table] => {
            node.database = Some((*db).to_string());
            node.schema = Some((*schema).to_string());
            node.relation = Some((*table).to_string());
            node.relation_resolved = true;
        }
        [schema, table] => {
            node.schema = Some((*schema).to_string());
            node.relation = Some((*table).to_string());
            node.relation_resolved = true;
        }
        [table] => {
            node.relation = Some((*table).to_string());
            node.relation_resolved = true;
        }
        _ => {
            if let Some(table) = parts.last() {
                node.relation = Some((*table).to_string());
                node.relation_resolved = true;
            }
        }
    }
}

fn get_ci<'a>(obj: &'a serde_json::Map<String, Value>, key: &str) -> Option<&'a Value> {
    obj.get(key).or_else(|| {
        obj.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v)
    })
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

fn push_prop(props: &mut Vec<PlanProperty>, name: &str, value: String) {
    props.push(PlanProperty {
        name: name.to_string(),
        value,
    });
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    const TIB: f64 = GIB * 1024.0;
    let b = bytes as f64;
    if b >= TIB {
        format!("{:.2} TiB", b / TIB)
    } else if b >= GIB {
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

    const SNOWFLAKE_EXPLAIN_JSON: &str = r#"{
        "GlobalStats": {
            "partitionsTotal": 500,
            "partitionsAssigned": 500,
            "bytesAssigned": 10737418240
        },
        "Operations": [[
            {
                "id": 0,
                "operation": "Result",
                "parentOperators": [],
                "expressions": ["ORDERS.CUSTOMER_ID", "SUM(ORDERS.AMOUNT)"]
            },
            {
                "id": 1,
                "operation": "Aggregate",
                "parentOperators": [0],
                "expressions": ["aggExprs: [SUM(ORDERS.AMOUNT)]", "groupKeys: [ORDERS.CUSTOMER_ID]"]
            },
            {
                "id": 2,
                "operation": "Filter",
                "parentOperators": [1],
                "expressions": ["ORDERS.STATUS = 'PAID'"]
            },
            {
                "id": 3,
                "operation": "TableScan",
                "parentOperators": [2],
                "objects": ["PROD.PUBLIC.ORDERS"],
                "expressions": ["CUSTOMER_ID", "AMOUNT", "STATUS"],
                "partitionsAssigned": 500,
                "partitionsTotal": 500,
                "bytesAssigned": 10737418240
            }
        ]]
    }"#;

    const SNOWFLAKE_OPERATOR_STATS: &str = r#"[
        {
            "OPERATOR_ID": 0,
            "PARENT_OPERATORS": [],
            "OPERATOR_TYPE": "Result",
            "EXECUTION_TIME_BREAKDOWN": { "overall_percentage": 0.01 },
            "OPERATOR_STATISTICS": { "output_rows": 1200 }
        },
        {
            "OPERATOR_ID": 1,
            "PARENT_OPERATORS": [0],
            "OPERATOR_TYPE": "Sort",
            "OPERATOR_ATTRIBUTES": { "sort_keys": ["TOTAL DESC"] },
            "EXECUTION_TIME_BREAKDOWN": { "overall_percentage": 0.55, "remote_disk_io": 0.30, "local_disk_io": 0.15 },
            "OPERATOR_STATISTICS": {
                "output_rows": 1200,
                "input_rows": 5000000,
                "spilling": {
                    "bytes_spilled_local_storage": 536870912,
                    "bytes_spilled_remote_storage": 2147483648
                }
            }
        },
        {
            "OPERATOR_ID": 2,
            "PARENT_OPERATORS": [1],
            "OPERATOR_TYPE": "TableScan",
            "OPERATOR_ATTRIBUTES": { "table_name": "ANALYTICS.CORE.EVENTS" },
            "EXECUTION_TIME_BREAKDOWN": { "overall_percentage": 0.44, "remote_disk_io": 0.35 },
            "OPERATOR_STATISTICS": {
                "output_rows": 5000000,
                "io": {
                    "bytes_scanned": 5368709120,
                    "percentage_scanned_from_cache": 0.05
                },
                "pruning": {
                    "partitions_scanned": 480,
                    "partitions_total": 500
                }
            }
        }
    ]"#;

    #[test]
    fn detects_snowflake_explain_json() {
        assert!(looks_like_snowflake_explain_json(SNOWFLAKE_EXPLAIN_JSON));
        assert!(!looks_like_snowflake_explain_json(SNOWFLAKE_OPERATOR_STATS));
        assert!(!looks_like_snowflake_explain_json("{}"));
        assert!(!looks_like_snowflake_explain_json("SELECT 1"));
    }

    #[test]
    fn parses_snowflake_explain_json_tree_and_unpruned_warning() {
        let plan = parse_snowflake_explain_json(SNOWFLAKE_EXPLAIN_JSON).unwrap();
        assert_eq!(plan.dialect, Some(PlanDialect::Snowflake));
        assert_eq!(plan.source_format.as_deref(), Some("snowflake-json"));
        assert!(!plan.has_actuals);
        assert_eq!(plan.nodes.len(), 4);
        assert_eq!(plan.edges.len(), 3);
        assert_eq!(plan.nodes[0].physical_op, "Result");

        let scan = plan
            .nodes
            .iter()
            .find(|n| n.physical_op == "TableScan")
            .unwrap();
        assert_eq!(scan.database.as_deref(), Some("PROD"));
        assert_eq!(scan.schema.as_deref(), Some("PUBLIC"));
        assert_eq!(scan.relation.as_deref(), Some("ORDERS"));
        assert_eq!(scan.partitions_scanned, Some(500));
        assert_eq!(scan.partitions_total, Some(500));
        assert_eq!(scan.property("bytesAssigned"), Some("10.00 GiB"));
        assert!(
            scan.warnings
                .iter()
                .any(|w| matches!(w, PlanWarning::TableScan { table, .. } if table == "ORDERS"))
        );
        assert!(scan.warnings.iter().any(|w| matches!(
            w,
            PlanWarning::Other(msg) if msg.contains("Unpruned full table scan")
        )));

        let filter = plan
            .nodes
            .iter()
            .find(|n| n.physical_op == "Filter")
            .unwrap();
        assert_eq!(filter.filter.as_deref(), Some("ORDERS.STATUS = 'PAID'"));

        let agg = plan
            .nodes
            .iter()
            .find(|n| n.physical_op == "Aggregate")
            .unwrap();
        assert_eq!(agg.group_keys, vec!["ORDERS.CUSTOMER_ID"]);
    }

    #[test]
    fn pruned_scan_does_not_emit_unpruned_warning() {
        let doc = r#"{
            "GlobalStats": { "partitionsTotal": 500, "partitionsAssigned": 10, "bytesAssigned": 1048576 },
            "Operations": [[
                {
                    "id": 0,
                    "operation": "TableScan",
                    "parentOperators": [],
                    "objects": ["PROD.PUBLIC.ORDERS"],
                    "partitionsAssigned": 10,
                    "partitionsTotal": 500,
                    "bytesAssigned": 1048576
                }
            ]]
        }"#;
        let plan = parse_snowflake_explain_json(doc).unwrap();
        assert!(plan.warnings.is_empty());
        assert_eq!(
            plan.nodes[0].property("partitionPruning"),
            Some("10/500 scanned (98.0% pruned)")
        );
    }

    #[test]
    fn detects_and_parses_snowflake_operator_stats() {
        assert!(looks_like_snowflake_operator_stats(
            SNOWFLAKE_OPERATOR_STATS
        ));
        assert!(!looks_like_snowflake_operator_stats(SNOWFLAKE_EXPLAIN_JSON));

        let plan = parse_snowflake_operator_stats(SNOWFLAKE_OPERATOR_STATS).unwrap();
        assert_eq!(plan.dialect, Some(PlanDialect::Snowflake));
        assert_eq!(
            plan.source_format.as_deref(),
            Some("snowflake-operator-stats")
        );
        assert!(plan.has_actuals);
        assert_eq!(plan.nodes.len(), 3);
        assert_eq!(plan.edges.len(), 2);

        let sort = plan.nodes.iter().find(|n| n.physical_op == "Sort").unwrap();
        assert_eq!(sort.actual_rows, Some(1200.0));
        assert_eq!(sort.rows_read, Some(5_000_000.0));
        assert_eq!(sort.spill.as_ref().map(|s| s.kind.as_str()), Some("remote"));
        assert_eq!(sort.property("spilledLocalBytes"), Some("512.00 MiB"));
        assert_eq!(sort.property("spilledRemoteBytes"), Some("2.00 GiB"));
        assert!(
            sort.warnings
                .iter()
                .any(|w| matches!(w, PlanWarning::SpillToTempDb))
        );
        assert!(sort.warnings.iter().any(|w| matches!(
            w,
            PlanWarning::Other(m) if m.contains("Remote storage spill")
        )));
        assert!(sort.warnings.iter().any(|w| matches!(
            w,
            PlanWarning::Other(m) if m.contains("Local disk spill")
        )));

        let scan = plan
            .nodes
            .iter()
            .find(|n| n.physical_op == "TableScan")
            .unwrap();
        assert_eq!(scan.database.as_deref(), Some("ANALYTICS"));
        assert_eq!(scan.schema.as_deref(), Some("CORE"));
        assert_eq!(scan.relation.as_deref(), Some("EVENTS"));
        assert_eq!(scan.partitions_scanned, Some(480));
        assert_eq!(scan.partitions_total, Some(500));
        assert_eq!(scan.property("cacheHitPercent"), Some("5.0%"));
        assert!(scan.warnings.iter().any(|w| matches!(
            w,
            PlanWarning::Other(m) if m.contains("Low micro-partition pruning")
        )));
        assert!(scan.warnings.iter().any(|w| matches!(
            w,
            PlanWarning::Other(m) if m.contains("Low warehouse cache hit")
        )));
    }

    #[test]
    fn operator_stats_handles_stringified_variant_columns() {
        let doc = r#"[{
            "OPERATOR_ID": 0,
            "PARENT_OPERATORS": "[]",
            "OPERATOR_TYPE": "TableScan",
            "EXECUTION_TIME_BREAKDOWN": "{\"overall_percentage\": 1.0}",
            "OPERATOR_STATISTICS": "{\"output_rows\": 42, \"pruning\": {\"partitions_scanned\": 1, \"partitions_total\": 10}}"
        }]"#;
        assert!(looks_like_snowflake_operator_stats(doc));
        let plan = parse_snowflake_operator_stats(doc).unwrap();
        assert_eq!(plan.nodes[0].actual_rows, Some(42.0));
        assert_eq!(plan.nodes[0].partitions_scanned, Some(1));
        assert_eq!(plan.nodes[0].partitions_total, Some(10));
    }

    #[test]
    fn parsers_survive_mangled_input() {
        common::assert_survives_mangling(SNOWFLAKE_EXPLAIN_JSON, |doc| {
            let _ = looks_like_snowflake_explain_json(doc);
            let _ = parse_snowflake_explain_json(doc);
        });
        common::assert_survives_mangling(SNOWFLAKE_OPERATOR_STATS, |doc| {
            let _ = looks_like_snowflake_operator_stats(doc);
            let _ = parse_snowflake_operator_stats(doc);
        });
    }
}
