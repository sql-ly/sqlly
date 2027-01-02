//! The parts of an `explain` reply worth reading first.

use serde_json::Value;

use super::value::number;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PlanSummary {
    /// The winning plan's stages, the first to run last: `FETCH`, `IXSCAN`.
    pub stages: Vec<String>,
    pub indexes: Vec<String>,
    /// Some part reads a whole collection.
    pub scans_collection: bool,
    /// Only after a run, with `executionStats`.
    pub returned: Option<u64>,
    pub keys_examined: Option<u64>,
    pub documents_examined: Option<u64>,
    pub milliseconds: Option<u64>,
}

/// `None` when the reply has no plan this knows how to find.
pub fn summarize(reply: &Value) -> Option<PlanSummary> {
    let mut summary = PlanSummary::default();
    let mut plans = Vec::new();
    find(reply, "winningPlan", &mut plans, 0);
    for plan in &plans {
        stages(plan, &mut summary, 0);
    }
    if summary.stages.is_empty() {
        return None;
    }
    let mut stats = Vec::new();
    find(reply, "executionStats", &mut stats, 0);
    // The first is the whole statement; the ones inside it are its shards.
    if let Some(stats) = stats.first() {
        let count = |key: &str| stats.get(key).and_then(number).map(|n| n as u64);
        summary.returned = count("nReturned");
        summary.keys_examined = count("totalKeysExamined");
        summary.documents_examined = count("totalDocsExamined");
        summary.milliseconds = count("executionTimeMillis");
    }
    Some(summary)
}

fn find<'a>(value: &'a Value, key: &str, out: &mut Vec<&'a Value>, depth: usize) {
    if depth > 60 {
        return;
    }
    match value {
        Value::Object(map) => {
            for (name, value) in map {
                if name == key {
                    out.push(value);
                } else {
                    find(value, key, out, depth + 1);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                find(item, key, out, depth + 1);
            }
        }
        _ => {}
    }
}

fn stages(plan: &Value, summary: &mut PlanSummary, depth: usize) {
    if depth > 60 {
        return;
    }
    // The slot-based engine puts the readable plan one level down.
    if let Some(inner) = plan.get("queryPlan") {
        return stages(inner, summary, depth + 1);
    }
    if let Some(stage) = plan.get("stage").and_then(Value::as_str) {
        summary.stages.push(stage.to_string());
        summary.scans_collection |= stage == "COLLSCAN";
    }
    if let Some(index) = plan.get("indexName").and_then(Value::as_str)
        && !summary.indexes.iter().any(|seen| seen == index)
    {
        summary.indexes.push(index.to_string());
    }
    for key in [
        "inputStage",
        "outerStage",
        "innerStage",
        "thenStage",
        "elseStage",
    ] {
        if let Some(inner) = plan.get(key) {
            stages(inner, summary, depth + 1);
        }
    }
    for key in ["inputStages", "shards"] {
        if let Some(inner) = plan.get(key).and_then(Value::as_array) {
            for inner in inner {
                stages(
                    inner.get("winningPlan").unwrap_or(inner),
                    summary,
                    depth + 1,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_winning_plan_and_its_numbers() {
        let reply = json!({
            "queryPlanner": {"winningPlan": {"isCached": false, "queryPlan": {
                "stage": "FETCH", "inputStage": {"stage": "IXSCAN", "indexName": "a_1"}
            }}, "rejectedPlans": [{"stage": "COLLSCAN"}]},
            "executionStats": {
                "nReturned": 3, "totalKeysExamined": {"$numberLong": "4"},
                "totalDocsExamined": 3, "executionTimeMillis": 0
            }
        });
        let summary = summarize(&reply).unwrap();
        assert_eq!(summary.stages, ["FETCH", "IXSCAN"]);
        assert_eq!(summary.indexes, ["a_1"]);
        assert!(!summary.scans_collection);
        assert_eq!(summary.keys_examined, Some(4));
        assert_eq!(summary.milliseconds, Some(0));
    }

    #[test]
    fn a_plan_without_a_run_has_no_numbers() {
        let reply = json!({"stages": [{"$cursor": {"queryPlanner":
            {"winningPlan": {"stage": "COLLSCAN"}}}}, {"$group": {}}]});
        let summary = summarize(&reply).unwrap();
        assert!(summary.scans_collection);
        assert_eq!(summary.documents_examined, None);
        assert_eq!(summarize(&json!({"ok": 1})), None);
    }

    #[test]
    fn the_plan_of_every_shard_counts() {
        let reply = json!({"queryPlanner": {"winningPlan": {"stage": "SHARD_MERGE", "shards": [
            {"shardName": "a", "winningPlan": {"stage": "IXSCAN", "indexName": "x"}},
            {"shardName": "b", "winningPlan": {"stage": "COLLSCAN"}}
        ]}}});
        let summary = summarize(&reply).unwrap();
        assert_eq!(summary.stages, ["SHARD_MERGE", "IXSCAN", "COLLSCAN"]);
        assert!(summary.scans_collection);
    }
}
