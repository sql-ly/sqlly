//! Lineage evidence stronger than an ID found in text. Declared edges are
//! dependencies an item's definition states in a structured field; observed
//! edges come from what a pipeline run actually did.
//!
//! Each reader looks at one documented part and only at the field that names
//! the dependency: a report's `definition.pbir` dataset reference, a semantic
//! model's `Sql.Database` or OneLake source, a notebook's attached lakehouses
//! and warehouses, a pipeline activity's item reference, an eventstream's
//! sources and destinations, and a lakehouse's OneLake shortcuts. An edge is
//! made only when the referenced ID is an item SQLly listed; a name is never
//! matched.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::definition::DecodedDefinition;
use crate::jobs::{ActivityRun, JobInstance};
use crate::lineage::{DependencyEdge, EdgeKind};
use crate::model::{Item, ResourceKey};

/// The all-zero GUID Fabric uses for "the current item / workspace".
pub(crate) const EMPTY_GUID: &str = "00000000-0000-0000-0000-000000000000";

/// Pipeline activity properties that name another Fabric item.
pub(crate) const PIPELINE_ITEM_KEYS: &[&str] = &[
    "notebookId",
    "pipelineId",
    "artifactId",
    "itemId",
    "dataflowId",
    "datasetId",
    "semanticModelId",
    "lakehouseId",
    "warehouseId",
];

/// Of [`PIPELINE_ITEM_KEYS`], the ones naming an item the pipeline runs.
const PIPELINE_RUNS_KEYS: &[&str] = &["notebookId", "pipelineId", "dataflowId"];

/// Edges each owner's definition declares. Upstream is the referenced item;
/// downstream is the owner, matching the direction of ID-in-definition edges.
pub fn declared_edges(
    items: &[Item],
    definitions: &[(ResourceKey, &DecodedDefinition)],
    observed_at: DateTime<Utc>,
) -> Vec<DependencyEdge> {
    let by_id: BTreeMap<String, &ResourceKey> = items
        .iter()
        .map(|i| (i.key.item_id.to_ascii_lowercase(), &i.key))
        .collect();
    let mut out = Vec::new();
    for (owner, definition) in definitions {
        let mut found = Found {
            owner,
            by_id: &by_id,
            observed_at,
            out: &mut out,
        };
        for part in &definition.parts {
            let Some(text) = part.text.as_deref() else {
                continue;
            };
            let path = part.path.as_str();
            let name = path.rsplit('/').next().unwrap_or(path);
            if path == "definition.pbir" {
                report_dataset(text, &mut found);
            } else if name.ends_with(".tmdl") || path == "model.bim" {
                model_sources(path, text, &mut found);
            } else if name.starts_with("notebook-content.") {
                notebook_meta(path, text, &mut found);
            } else if path == "artifact.content.ipynb" {
                if let Ok(v) = serde_json::from_str::<Value>(text) {
                    notebook_dependencies(path, v.pointer("/metadata/dependencies"), &mut found);
                }
            } else if path == "pipeline-content.json" {
                if let Ok(v) = serde_json::from_str::<Value>(text) {
                    pipeline_refs(&v, None, false, &mut found);
                }
            } else if path == "eventstream.json" {
                if let Ok(v) = serde_json::from_str::<Value>(text) {
                    eventstream_refs(&v, &mut found);
                }
            } else if path == "shortcuts.metadata.json"
                && let Ok(v) = serde_json::from_str::<Value>(text)
            {
                shortcuts(&v, &mut found);
            } else if path == "copyjob-content.json"
                && let Ok(v) = serde_json::from_str::<Value>(text)
            {
                copyjob_refs(&v, &mut found);
            } else if name.eq_ignore_ascii_case("mashup.pq") || name.ends_with(".pq") {
                dataflow_sources(path, text, &mut found);
            } else if path == "SparkJobDefinitionV1.json"
                && let Ok(v) = serde_json::from_str::<Value>(text)
            {
                spark_job_refs(path, &v, &mut found);
            } else if (path == "RealTimeQueryset.json" || path == "RealTimeDashboard.json")
                && let Ok(v) = serde_json::from_str::<Value>(text)
            {
                kql_item_refs(path, &v, &mut found);
            }
        }
    }
    out
}

/// What one pipeline run did: for each activity that succeeded, the items its
/// input and output name (a notebook it ran, a lakehouse a Copy wrote to).
/// Observed edges carry the run's end time.
pub fn observed_edges(
    items: &[Item],
    run: &JobInstance,
    activities: &[ActivityRun],
) -> Vec<DependencyEdge> {
    let by_id: BTreeMap<String, &ResourceKey> = items
        .iter()
        .map(|i| (i.key.item_id.to_ascii_lowercase(), &i.key))
        .collect();
    let Some(observed_at) = run.end.or(run.start) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut found = Found {
        owner: &run.item,
        by_id: &by_id,
        observed_at,
        out: &mut out,
    };
    for activity in activities.iter().filter(|a| a.succeeded()) {
        let name = Some(activity.name.as_str());
        item_refs(&activity.input, name, false, Some(&run.id), &mut found);
        item_refs(&activity.output, name, true, Some(&run.id), &mut found);
    }
    out
}

struct Found<'a> {
    owner: &'a ResourceKey,
    by_id: &'a BTreeMap<String, &'a ResourceKey>,
    observed_at: DateTime<Utc>,
    out: &'a mut Vec<DependencyEdge>,
}

impl Found<'_> {
    fn key(&self, id: &str) -> Option<ResourceKey> {
        let id = id.trim().to_ascii_lowercase();
        if id.len() < 8 || id == EMPTY_GUID {
            return None;
        }
        self.by_id.get(&id).map(|k| (*k).clone())
    }

    /// `upstream → owner`. Self references are dropped: they say nothing
    /// about lineage.
    fn feeds_owner(&mut self, id: &str, kind: EdgeKind, evidence: String) {
        if let Some(from) = self.key(id).filter(|k| k != self.owner) {
            self.push(from, self.owner.clone(), kind, evidence);
        }
    }

    /// `owner → downstream`.
    fn fed_by_owner(&mut self, id: &str, kind: EdgeKind, evidence: String) {
        if let Some(to) = self.key(id).filter(|k| k != self.owner) {
            self.push(self.owner.clone(), to, kind, evidence);
        }
    }

    fn push(&mut self, from: ResourceKey, to: ResourceKey, kind: EdgeKind, evidence: String) {
        let duplicate = self
            .out
            .iter()
            .any(|e| e.from == from && e.to == to && e.kind == kind);
        if !duplicate {
            self.out.push(DependencyEdge {
                from,
                to,
                kind,
                evidence,
                observed_at: self.observed_at,
            });
        }
    }
}

/// `definition.pbir`: `datasetReference.byConnection` names the model either
/// as `connectionString: "semanticmodelid=<id>"` (current reports) or as
/// `pbiModelDatabaseName: "<id>"` (older reports). `byPath` names a folder in
/// a Git export, which is a name, so it is not used.
fn report_dataset(text: &str, found: &mut Found) {
    let Ok(v) = serde_json::from_str::<Value>(text) else {
        return;
    };
    let Some(conn) = v.pointer("/datasetReference/byConnection") else {
        return;
    };
    let evidence = || "definition.pbir datasetReference".to_string();
    if let Some(cs) = conn.get("connectionString").and_then(Value::as_str) {
        for pair in cs.split(';') {
            if let Some((k, val)) = pair.split_once('=')
                && k.trim().eq_ignore_ascii_case("semanticmodelid")
            {
                found.feeds_owner(val, EdgeKind::Declared, evidence());
            }
        }
    }
    if let Some(db) = conn.get("pbiModelDatabaseName").and_then(Value::as_str) {
        found.feeds_owner(db, EdgeKind::Declared, evidence());
    }
}

/// A semantic model's source: `Sql.Database("<host>", "<endpoint id>")` in an
/// M expression, or a OneLake URL `onelake.dfs.fabric.microsoft.com/<ws>/<item>`.
fn model_sources(path: &str, text: &str, found: &mut Found) {
    for args in calls(text, "Sql.Database(") {
        if let Some(db) = args.get(1) {
            found.feeds_owner(
                db,
                EdgeKind::Declared,
                format!("{path} Sql.Database source"),
            );
        }
    }
    let lower = text.to_ascii_lowercase();
    for (at, _) in lower.match_indices("onelake.dfs.fabric.microsoft.com/") {
        let rest = &text[at + "onelake.dfs.fabric.microsoft.com/".len()..];
        let mut segments = rest.split(['/', '"', '\'', ')', '?', ' ', '\n', '\r', '\t']);
        let _workspace = segments.next();
        if let Some(item) = segments.next() {
            found.feeds_owner(item, EdgeKind::Declared, format!("{path} OneLake source"));
        }
    }
}

/// Power Query M (`mashup.pq` in Dataflow Gen2): extracts `Sql.Database`,
/// `Fabric.Warehouse`, `Lakehouse.Contents`, `AzureStorage.DataLake`, and
/// OneLake URLs.
fn dataflow_sources(path: &str, text: &str, found: &mut Found) {
    model_sources(path, text, found);
    for fn_name in [
        "Fabric.Warehouse(",
        "Lakehouse.Contents(",
        "AzureStorage.DataLake(",
    ] {
        for args in calls(text, fn_name) {
            for arg in args {
                found.feeds_owner(
                    arg,
                    EdgeKind::Declared,
                    format!("{path} {} source", fn_name.trim_end_matches('(')),
                );
            }
        }
    }
}

/// `copyjob-content.json`: source feeds the copy job; copy job feeds destination.
fn copyjob_refs(v: &Value, found: &mut Found) {
    let walk = |node: Option<&Value>, label: &str, writes: bool, found: &mut Found| {
        let Some(node) = node else { return };
        for (_, id) in crate::cross_env::guids_in(&node.to_string()) {
            if writes {
                found.fed_by_owner(
                    &id,
                    EdgeKind::Declared,
                    format!("copyjob-content.json {label}"),
                );
            } else {
                found.feeds_owner(
                    &id,
                    EdgeKind::Declared,
                    format!("copyjob-content.json {label}"),
                );
            }
        }
    };
    if let Some(props) = v.get("properties") {
        walk(props.get("source"), "source", false, found);
        walk(props.get("destination"), "destination", true, found);
    }
    if let Some(activities) = v.get("activities").and_then(Value::as_array) {
        for act in activities {
            walk(act.get("source"), "activity source", false, found);
            walk(act.get("destination"), "activity destination", true, found);
        }
    }
}

/// `SparkJobDefinitionV1.json`: defaultLakehouseArtifactId / environmentArtifactId.
fn spark_job_refs(path: &str, v: &Value, found: &mut Found) {
    for key in ["defaultLakehouseArtifactId", "environmentArtifactId"] {
        if let Some(id) = v.get(key).and_then(Value::as_str) {
            found.feeds_owner(id, EdgeKind::Declared, format!("{path} {key}"));
        }
    }
}

/// `RealTimeQueryset.json` / `RealTimeDashboard.json`: dataSources[].databaseItemId / clusterUri.
fn kql_item_refs(path: &str, v: &Value, found: &mut Found) {
    fn visit(node: &Value, path: &str, found: &mut Found) {
        match node {
            Value::Object(map) => {
                for key in [
                    "databaseItemId",
                    "dataSourceId",
                    "eventhouseId",
                    "kqlDatabaseId",
                ] {
                    if let Some(id) = map.get(key).and_then(Value::as_str) {
                        found.feeds_owner(id, EdgeKind::Declared, format!("{path} {key}"));
                    }
                }
                for val in map.values() {
                    visit(val, path, found);
                }
            }
            Value::Array(arr) => {
                for val in arr {
                    visit(val, path, found);
                }
            }
            _ => {}
        }
    }
    visit(v, path, found);
}

/// The string arguments of each `name(...)` call in `text`, in order.
fn calls<'t>(text: &'t str, name: &str) -> Vec<Vec<&'t str>> {
    let mut out = Vec::new();
    for (at, _) in text.match_indices(name) {
        let mut args = Vec::new();
        let mut rest = &text[at + name.len()..];
        loop {
            rest = rest.trim_start();
            let Some(after_quote) = rest.strip_prefix('"') else {
                break;
            };
            let Some(end) = after_quote.find('"') else {
                break;
            };
            args.push(&after_quote[..end]);
            rest = after_quote[end + 1..].trim_start();
            match rest.strip_prefix(',') {
                Some(r) => rest = r,
                None => break,
            }
        }
        out.push(args);
    }
    out
}

/// `notebook-content.*` (Fabric Git format): each `# META` run is one JSON
/// object; the notebook-level one carries `dependencies`.
fn notebook_meta(path: &str, text: &str, found: &mut Found) {
    let mut block = String::new();
    let flush = |block: &mut String, found: &mut Found| {
        if !block.is_empty() {
            if let Ok(v) = serde_json::from_str::<Value>(block) {
                notebook_dependencies(path, v.get("dependencies"), found);
            }
            block.clear();
        }
    };
    for line in text.lines() {
        // `# META` lines only: the `# METADATA ****` banner shares the prefix.
        let line = line.trim_end();
        let meta = if line == "# META" {
            Some("")
        } else {
            line.strip_prefix("# META ")
        };
        match meta {
            Some(rest) => {
                block.push_str(rest);
                block.push('\n');
            }
            None => flush(&mut block, found),
        }
    }
    flush(&mut block, found);
}

/// `dependencies.lakehouse` / `dependencies.warehouse`: the default item and
/// the known (attached) ones.
fn notebook_dependencies(path: &str, deps: Option<&Value>, found: &mut Found) {
    let Some(deps) = deps else { return };
    for (section, default_key, known_key, what) in [
        (
            "lakehouse",
            "default_lakehouse",
            "known_lakehouses",
            "lakehouse",
        ),
        (
            "warehouse",
            "default_warehouse",
            "known_warehouses",
            "warehouse",
        ),
    ] {
        let Some(sec) = deps.get(section) else {
            continue;
        };
        if let Some(id) = sec.get(default_key).and_then(Value::as_str) {
            found.feeds_owner(id, EdgeKind::Declared, format!("{path} default {what}"));
        }
        for known in sec
            .get(known_key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(id) = known.get("id").and_then(Value::as_str) {
                found.feeds_owner(id, EdgeKind::Declared, format!("{path} attached {what}"));
            }
        }
    }
}

/// `pipeline-content.json`: any activity property in [`PIPELINE_ITEM_KEYS`]
/// that holds a listed item's ID, at any nesting (ForEach, If Condition and
/// Until hold activities of their own). Evidence names the activity.
fn pipeline_refs(v: &Value, activity: Option<&str>, writes: bool, found: &mut Found) {
    item_refs(v, activity, writes, None, found);
}

/// Walks a pipeline definition (`run: None`, Declared edges) or one
/// activity's run input and output (`run: Some(id)`, Observed edges).
fn item_refs(
    v: &Value,
    activity: Option<&str>,
    writes: bool,
    run: Option<&str>,
    found: &mut Found,
) {
    match v {
        Value::Object(map) => {
            let here = match (map.get("name"), map.get("type")) {
                (Some(Value::String(n)), Some(Value::String(_))) => Some(n.as_str()),
                _ => activity,
            };
            for (k, child) in map {
                if PIPELINE_ITEM_KEYS.contains(&k.as_str())
                    && let Value::String(id) = child
                {
                    let (kind, evidence) = match (run, here) {
                        (Some(run), Some(name)) => (
                            EdgeKind::ObservedExecution,
                            format!("Run {run} activity {name}"),
                        ),
                        (Some(run), None) => (EdgeKind::ObservedExecution, format!("Run {run}")),
                        (None, Some(name)) => (
                            EdgeKind::Declared,
                            format!("pipeline-content.json activity {name}"),
                        ),
                        (None, None) => (EdgeKind::Declared, "pipeline-content.json".to_string()),
                    };
                    // The pipeline runs a notebook, pipeline or dataflow, and
                    // writes to a Copy sink or an activity output: those are
                    // downstream of it. Anything else it reads.
                    if writes || PIPELINE_RUNS_KEYS.contains(&k.as_str()) {
                        found.fed_by_owner(id, kind, evidence);
                    } else {
                        found.feeds_owner(id, kind, evidence);
                    }
                } else {
                    // A Copy activity's `sink` and an activity's `outputs`
                    // are written to; its `source` and `inputs` are read.
                    let writes = match k.as_str() {
                        "sink" | "outputs" => true,
                        "source" | "inputs" => false,
                        _ => writes,
                    };
                    item_refs(child, here, writes, run, found);
                }
            }
        }
        Value::Array(list) => {
            for child in list {
                item_refs(child, activity, writes, run, found);
            }
        }
        _ => {}
    }
}

/// `eventstream.json`: a source item feeds the stream; the stream feeds each
/// destination item.
fn eventstream_refs(v: &Value, found: &mut Found) {
    for (list, into_stream) in [("sources", true), ("destinations", false)] {
        for node in v.get(list).and_then(Value::as_array).into_iter().flatten() {
            let Some(id) = node.pointer("/properties/itemId").and_then(Value::as_str) else {
                continue;
            };
            let name = node.get("name").and_then(Value::as_str).unwrap_or("");
            if into_stream {
                found.feeds_owner(id, EdgeKind::Declared, format!("Eventstream source {name}"));
            } else {
                found.fed_by_owner(
                    id,
                    EdgeKind::Declared,
                    format!("Eventstream destination {name}"),
                );
            }
        }
    }
}

/// `shortcuts.metadata.json`: each OneLake shortcut reads from its target
/// item. An empty item ID means the lakehouse itself, which is not lineage.
fn shortcuts(v: &Value, found: &mut Found) {
    for s in v.as_array().into_iter().flatten() {
        let Some(id) = s.pointer("/target/oneLake/itemId").and_then(Value::as_str) else {
            continue;
        };
        let path = s.get("path").and_then(Value::as_str).unwrap_or("");
        let name = s.get("name").and_then(Value::as_str).unwrap_or("");
        let at = format!("{}/{name}", path.trim_matches('/'));
        found.feeds_owner(
            id,
            EdgeKind::ShortcutTarget,
            format!("Shortcut {}", at.trim_start_matches('/')),
        );
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;
    use crate::definition::{DecodedPart, PartKind};
    use crate::model::ItemType;

    const WS: &str = "11111111-1111-1111-1111-111111111111";
    const WS2: &str = "22222222-2222-2222-2222-222222222222";
    const LAKE: &str = "aaaaaaaa-0000-0000-0000-000000000001";
    const LAKE2: &str = "aaaaaaaa-0000-0000-0000-000000000002";
    const SQL: &str = "aaaaaaaa-0000-0000-0000-000000000003";
    const MODEL: &str = "aaaaaaaa-0000-0000-0000-000000000004";
    const REPORT: &str = "aaaaaaaa-0000-0000-0000-000000000005";
    const NOTEBOOK: &str = "aaaaaaaa-0000-0000-0000-000000000006";
    const PIPELINE: &str = "aaaaaaaa-0000-0000-0000-000000000007";
    const STREAM: &str = "aaaaaaaa-0000-0000-0000-000000000008";
    const KQL: &str = "aaaaaaaa-0000-0000-0000-000000000009";
    const WAREHOUSE: &str = "aaaaaaaa-0000-0000-0000-00000000000a";
    const OTHER_WS_LAKE: &str = "bbbbbbbb-0000-0000-0000-000000000001";

    fn at() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 9, 12, 0, 0).unwrap()
    }

    fn key(id: &str) -> ResourceKey {
        let ws = if id == OTHER_WS_LAKE { WS2 } else { WS };
        ResourceKey {
            workspace_id: ws.into(),
            item_id: id.into(),
        }
    }

    fn items() -> Vec<Item> {
        [
            (LAKE, ItemType::Lakehouse),
            (LAKE2, ItemType::Lakehouse),
            (SQL, ItemType::SqlEndpoint),
            (MODEL, ItemType::SemanticModel),
            (REPORT, ItemType::Report),
            (NOTEBOOK, ItemType::Notebook),
            (PIPELINE, ItemType::DataPipeline),
            (STREAM, ItemType::Eventstream),
            (KQL, ItemType::KqlDatabase),
            (WAREHOUSE, ItemType::Warehouse),
            (OTHER_WS_LAKE, ItemType::Lakehouse),
        ]
        .into_iter()
        .map(|(id, t)| Item {
            key: key(id),
            item_type: t,
            display_name: id.into(),
            description: None,
            folder_id: None,
        })
        .collect()
    }

    fn def(parts: &[(&str, &str)]) -> DecodedDefinition {
        DecodedDefinition {
            format: None,
            parts: parts
                .iter()
                .map(|(path, text)| DecodedPart {
                    path: (*path).into(),
                    kind: PartKind::Text,
                    bytes: text.as_bytes().to_vec(),
                    sha256: String::new(),
                    text: Some((*text).into()),
                })
                .collect(),
            rejected: Vec::new(),
        }
    }

    fn edges_of(owner: &str, parts: &[(&str, &str)]) -> Vec<(String, String, EdgeKind, String)> {
        let d = def(parts);
        declared_edges(&items(), &[(key(owner), &d)], at())
            .into_iter()
            .map(|e| (e.from.item_id, e.to.item_id, e.kind, e.evidence))
            .collect()
    }

    fn edge(
        from: &str,
        to: &str,
        kind: EdgeKind,
        evidence: &str,
    ) -> (String, String, EdgeKind, String) {
        (from.into(), to.into(), kind, evidence.into())
    }

    fn run_of(item: &str) -> JobInstance {
        JobInstance {
            id: "run-1".into(),
            item: key(item),
            job_type: "Pipeline".into(),
            invoke_type: "Manual".into(),
            status: crate::jobs::JobStatus::Completed,
            failure_code: None,
            failure_message: None,
            root_activity_id: None,
            start: Some(at()),
            end: Some(at()),
        }
    }

    fn activity(name: &str, status: &str, input: Value, output: Value) -> ActivityRun {
        ActivityRun {
            name: name.into(),
            activity_type: "TridentNotebook".into(),
            status: status.into(),
            input,
            output,
        }
    }

    #[test]
    fn a_pipeline_run_shows_what_its_activities_touched() {
        let acts = [
            activity(
                "Build Gold",
                "Succeeded",
                serde_json::json!({ "notebookId": NOTEBOOK, "workspaceId": WS }),
                Value::Null,
            ),
            activity(
                "Copy orders",
                "Succeeded",
                serde_json::json!({ "source": { "artifactId": LAKE2 } }),
                serde_json::json!({ "sink": { "artifactId": LAKE } }),
            ),
            activity(
                "Never ran",
                "Failed",
                serde_json::json!({ "notebookId": KQL }),
                Value::Null,
            ),
        ];
        let got: Vec<_> = observed_edges(&items(), &run_of(PIPELINE), &acts)
            .into_iter()
            .map(|e| (e.from.item_id, e.to.item_id, e.kind, e.evidence))
            .collect();
        let obs = EdgeKind::ObservedExecution;
        assert_eq!(
            got,
            [
                edge(PIPELINE, NOTEBOOK, obs, "Run run-1 activity Build Gold"),
                edge(LAKE2, PIPELINE, obs, "Run run-1 activity Copy orders"),
                edge(PIPELINE, LAKE, obs, "Run run-1 activity Copy orders"),
            ]
        );
    }

    #[test]
    fn report_names_its_model_by_connection_string() {
        let pbir = format!(
            r#"{{"version":"4.0","datasetReference":{{"byConnection":{{"connectionString":"Data Source=x;semanticmodelid={MODEL}"}}}}}}"#
        );
        assert_eq!(
            edges_of(REPORT, &[("definition.pbir", &pbir)]),
            [edge(
                MODEL,
                REPORT,
                EdgeKind::Declared,
                "definition.pbir datasetReference"
            )]
        );
    }

    /// The shape a real tenant returned for a report made through the API.
    #[test]
    fn older_report_names_its_model_by_database_name() {
        let pbir = format!(
            r#"{{"version":"1.0","datasetReference":{{"byConnection":{{"connectionString":null,"pbiServiceModelId":null,"pbiModelVirtualServerName":"sobe_wowvirtualserver","pbiModelDatabaseName":"{}","name":"EntityDataSource","connectionType":"pbiServiceXmlaStyleLive"}}}}}}"#,
            MODEL.to_uppercase()
        );
        assert_eq!(
            edges_of(REPORT, &[("definition.pbir", &pbir)]),
            [edge(
                MODEL,
                REPORT,
                EdgeKind::Declared,
                "definition.pbir datasetReference"
            )]
        );
    }

    #[test]
    fn report_by_path_is_a_name_and_makes_no_edge() {
        let pbir = r#"{"datasetReference":{"byPath":{"path":"../Sales.SemanticModel"}}}"#;
        assert!(edges_of(REPORT, &[("definition.pbir", pbir)]).is_empty());
    }

    #[test]
    fn model_source_is_the_second_sql_database_argument() {
        let tmdl = format!(
            "expression DatabaseQuery =\n\t\tlet\n\t\t    database = Sql.Database(\"x.datawarehouse.fabric.microsoft.com\", \"{SQL}\")\n\t\tin\n\t\t    database\n"
        );
        assert_eq!(
            edges_of(MODEL, &[("definition/expressions.tmdl", &tmdl)]),
            [edge(
                SQL,
                MODEL,
                EdgeKind::Declared,
                "definition/expressions.tmdl Sql.Database source"
            )]
        );
    }

    #[test]
    fn model_source_can_be_a_onelake_url() {
        let tmdl = format!(
            "expression DatabaseQuery = AzureStorage.DataLake(\"https://onelake.dfs.fabric.microsoft.com/{WS}/{LAKE}\")\n"
        );
        assert_eq!(
            edges_of(MODEL, &[("definition/expressions.tmdl", &tmdl)]),
            [edge(
                LAKE,
                MODEL,
                EdgeKind::Declared,
                "definition/expressions.tmdl OneLake source"
            )]
        );
    }

    #[test]
    fn notebook_declares_its_default_and_attached_lakehouses() {
        let nb = format!(
            "# Fabric notebook source\n\n# METADATA ********************\n\n# META {{\n# META   \"kernel_info\": {{ \"name\": \"synapse_pyspark\" }},\n# META   \"dependencies\": {{\n# META     \"lakehouse\": {{\n# META       \"default_lakehouse\": \"{LAKE}\",\n# META       \"default_lakehouse_workspace_id\": \"{WS}\",\n# META       \"known_lakehouses\": [ {{ \"id\": \"{LAKE}\" }}, {{ \"id\": \"{LAKE2}\" }} ]\n# META     }},\n# META     \"warehouse\": {{ \"default_warehouse\": \"{WAREHOUSE}\" }}\n# META   }}\n# META }}\n\n# CELL ********************\n\ndf = spark.read.load('Tables/x')\n\n# METADATA ********************\n\n# META {{\n# META   \"language\": \"python\"\n# META }}\n"
        );
        assert_eq!(
            edges_of(NOTEBOOK, &[("notebook-content.py", &nb)]),
            [
                edge(
                    LAKE,
                    NOTEBOOK,
                    EdgeKind::Declared,
                    "notebook-content.py default lakehouse"
                ),
                edge(
                    LAKE2,
                    NOTEBOOK,
                    EdgeKind::Declared,
                    "notebook-content.py attached lakehouse"
                ),
                edge(
                    WAREHOUSE,
                    NOTEBOOK,
                    EdgeKind::Declared,
                    "notebook-content.py default warehouse"
                ),
            ]
        );
    }

    #[test]
    fn ipynb_notebook_dependencies_are_read_too() {
        let nb = format!(
            r#"{{"metadata":{{"dependencies":{{"lakehouse":{{"default_lakehouse":"{LAKE}"}}}}}},"cells":[]}}"#
        );
        assert_eq!(
            edges_of(NOTEBOOK, &[("artifact.content.ipynb", &nb)]),
            [edge(
                LAKE,
                NOTEBOOK,
                EdgeKind::Declared,
                "artifact.content.ipynb default lakehouse"
            )]
        );
    }

    #[test]
    fn pipeline_activities_declare_items_at_any_depth() {
        let pipe = format!(
            r#"{{"properties":{{"activities":[
                {{"name":"Copy orders to Gold","type":"TridentNotebook","typeProperties":{{"notebookId":"{NOTEBOOK}","workspaceId":"{WS}"}}}},
                {{"name":"Each region","type":"ForEach","typeProperties":{{"activities":[
                    {{"name":"Load region","type":"Copy","typeProperties":{{"sink":{{"datasetSettings":{{"linkedService":{{"properties":{{"typeProperties":{{"artifactId":"{LAKE}","workspaceId":"{WS}"}}}}}}}}}}}}}}
                ]}}}}
            ]}}}}"#
        );
        assert_eq!(
            edges_of(PIPELINE, &[("pipeline-content.json", &pipe)]),
            [
                edge(
                    PIPELINE,
                    NOTEBOOK,
                    EdgeKind::Declared,
                    "pipeline-content.json activity Copy orders to Gold"
                ),
                edge(
                    PIPELINE,
                    LAKE,
                    EdgeKind::Declared,
                    "pipeline-content.json activity Load region"
                ),
            ]
        );
    }

    #[test]
    fn activity_outputs_are_written_and_inputs_are_read() {
        let pipe = format!(
            r#"{{"properties":{{"activities":[
                {{"name":"Copy orders to Gold","type":"Copy",
                  "typeProperties":{{"source":{{"type":"LakehouseTableSource"}},"sink":{{"type":"LakehouseTableSink"}}}},
                  "inputs":[{{"referenceName":"Silver","type":"Lakehouse","artifactId":"{LAKE2}","workspaceId":"{WS}"}}],
                  "outputs":[{{"referenceName":"Gold","type":"Lakehouse","artifactId":"{LAKE}","workspaceId":"{WS}"}}]}},
                {{"name":"Archive","type":"Copy",
                  "outputs":[{{"referenceName":"Wh","type":"Warehouse","artifactId":"{WAREHOUSE}"}}],
                  "inputs":[{{"referenceName":"Gold","type":"Lakehouse","artifactId":"{LAKE}"}}]}}
            ]}}}}"#
        );
        let mut got = edges_of(PIPELINE, &[("pipeline-content.json", &pipe)]);
        got.sort();
        let mut want = [
            edge(
                LAKE2,
                PIPELINE,
                EdgeKind::Declared,
                "pipeline-content.json activity Copy orders to Gold",
            ),
            edge(
                PIPELINE,
                LAKE,
                EdgeKind::Declared,
                "pipeline-content.json activity Copy orders to Gold",
            ),
            edge(
                PIPELINE,
                WAREHOUSE,
                EdgeKind::Declared,
                "pipeline-content.json activity Archive",
            ),
            edge(
                LAKE,
                PIPELINE,
                EdgeKind::Declared,
                "pipeline-content.json activity Archive",
            ),
        ];
        want.sort();
        assert_eq!(got, want);
    }

    #[test]
    fn eventstream_sources_feed_it_and_it_feeds_destinations() {
        let es = format!(
            r#"{{"sources":[{{"name":"lake in","type":"Lakehouse","properties":{{"workspaceId":"{WS}","itemId":"{LAKE}"}}}}],
                "destinations":[{{"name":"clicks","type":"Eventhouse","properties":{{"workspaceId":"{WS}","itemId":"{KQL}"}}}}],
                "operators":[],"streams":[]}}"#
        );
        assert_eq!(
            edges_of(STREAM, &[("eventstream.json", &es)]),
            [
                edge(
                    LAKE,
                    STREAM,
                    EdgeKind::Declared,
                    "Eventstream source lake in"
                ),
                edge(
                    STREAM,
                    KQL,
                    EdgeKind::Declared,
                    "Eventstream destination clicks"
                ),
            ]
        );
    }

    #[test]
    fn lakehouse_shortcuts_point_at_their_target_across_workspaces() {
        let sc = format!(
            r#"[{{"name":"orders_landing","path":"/Tables","target":{{"type":"OneLake","oneLake":{{"path":"Tables/orders","itemId":"{LAKE2}","workspaceId":"{WS}"}}}}}},
                {{"name":"shared","path":"Files","target":{{"type":"OneLake","oneLake":{{"path":"Files/x","itemId":"{OTHER_WS_LAKE}","workspaceId":"{WS2}"}}}}}},
                {{"name":"self","path":"Tables","target":{{"type":"OneLake","oneLake":{{"path":"Tables/y","itemId":"00000000-0000-0000-0000-000000000000","workspaceId":"00000000-0000-0000-0000-000000000000"}}}}}},
                {{"name":"s3","path":"Files","target":{{"type":"AmazonS3","amazonS3":{{"location":"https://b.s3.amazonaws.com","subpath":"/x"}}}}}}]"#
        );
        assert_eq!(
            edges_of(LAKE, &[("shortcuts.metadata.json", &sc)]),
            [
                edge(
                    LAKE2,
                    LAKE,
                    EdgeKind::ShortcutTarget,
                    "Shortcut Tables/orders_landing"
                ),
                edge(
                    OTHER_WS_LAKE,
                    LAKE,
                    EdgeKind::ShortcutTarget,
                    "Shortcut Files/shared"
                ),
            ]
        );
    }

    #[test]
    fn unlisted_ids_self_references_and_bad_json_make_no_edge() {
        let unknown = "cccccccc-0000-0000-0000-000000000001";
        let pbir = format!(
            r#"{{"datasetReference":{{"byConnection":{{"connectionString":"semanticmodelid={unknown}"}}}}}}"#
        );
        assert!(edges_of(REPORT, &[("definition.pbir", &pbir)]).is_empty());
        let selfref =
            format!(r#"{{"name":"p","type":"X","typeProperties":{{"pipelineId":"{PIPELINE}"}}}}"#);
        assert!(edges_of(PIPELINE, &[("pipeline-content.json", &selfref)]).is_empty());
        assert!(edges_of(PIPELINE, &[("pipeline-content.json", "{not json")]).is_empty());
        assert!(edges_of(LAKE, &[("shortcuts.metadata.json", "[")]).is_empty());
    }

    #[test]
    fn a_reference_repeated_in_one_definition_is_one_edge() {
        let pipe = format!(
            r#"{{"activities":[{{"name":"a","type":"TridentNotebook","typeProperties":{{"notebookId":"{NOTEBOOK}"}}}},{{"name":"b","type":"TridentNotebook","typeProperties":{{"notebookId":"{NOTEBOOK}"}}}}]}}"#
        );
        assert_eq!(
            edges_of(PIPELINE, &[("pipeline-content.json", &pipe)]).len(),
            1
        );
    }
}
