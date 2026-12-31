//! OpenLineage events: column lineage a run reported, read as observed
//! evidence.
//!
//! Dataset names follow <https://openlineage.io/docs/spec/naming/>. Older
//! Fabric events name a table by its OneLake path; both forms are read, and
//! `symlinks` and Fabric's own facet are tried before a name is given up on.
//! A dataset that cannot be tied to an item read here keeps its own name.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use super::graph::{
    Builder, DatasetId, DatasetKind, Edge, Evidence, NodeId, Place, Process, ProcessId,
    ProcessKind, StarPass, UnknownReason, Usage, split_name,
};
use super::pyspark::table_path;
use super::relation::Gap;
use crate::model::ResourceKey;

/// The events of a file (one, an array, or one per line) and the first line
/// that is not JSON. `None` when cancelled.
fn events(content: &str, cancelled: &dyn Fn() -> bool) -> Option<(Vec<Value>, Option<u32>)> {
    let trimmed = content.trim_start_matches('\u{feff}').trim();
    match serde_json::from_str::<Value>(trimmed) {
        Ok(Value::Array(list)) => return Some((list, None)),
        Ok(one) => return Some((vec![one], None)),
        Err(_) => {}
    }
    let mut list = Vec::new();
    let mut unread = None;
    for (i, line) in trimmed.lines().enumerate() {
        if i % 256 == 0 && cancelled() {
            return None;
        }
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(line) {
            Ok(e) => list.push(e),
            Err(_) => unread = unread.or(Some(i as u32 + 1)),
        }
    }
    Some((list, unread))
}

/// The job an event is about; without one it is not an event.
fn job(e: &Value) -> Option<(&str, &str)> {
    Some((text(e, "/job/namespace")?, text(e, "/job/name")?))
}

/// How many OpenLineage events `content` holds, and the first line that
/// could not be read, so a wrong file can be refused when it is picked.
pub fn count_events(content: &str) -> (usize, Option<u32>) {
    let (list, unread) = events(content, &|| false).unwrap_or_default();
    (list.iter().filter(|e| job(e).is_some()).count(), unread)
}

/// Reads one file of events. Returns `false` when cancelled.
pub fn import(b: &mut Builder, file: &str, content: &str, cancelled: &dyn Fn() -> bool) -> bool {
    let mut jobs: HashMap<(String, String), ProcessId> = HashMap::new();
    let Some((events, unread)) = events(content, cancelled) else {
        return false;
    };
    // A failed run did not write what it planned to, whichever of its events
    // said what that was.
    let failed: HashSet<&str> = events
        .iter()
        .filter(|e| matches!(text(e, "/eventType"), Some("FAIL" | "ABORT")))
        .filter_map(|e| text(e, "/run/runId"))
        .collect();
    let mut count = 0usize;
    for (i, e) in events.iter().enumerate() {
        if i % 256 == 0 && cancelled() {
            return false;
        }
        let dead = matches!(text(e, "/eventType"), Some("FAIL" | "ABORT"))
            || text(e, "/run/runId").is_some_and(|id| failed.contains(id));
        count += usize::from(event(b, file, e, dead, &mut jobs));
    }
    if count == 0 || unread.is_some() {
        let process = b.process(Process {
            item: None,
            kind: ProcessKind::Run,
            name: file.to_string(),
            path: file.to_string(),
            line: unread.unwrap_or(1),
            defines: None,
        });
        let gap = Gap::new(UnknownReason::NotParsed, file, unread.unwrap_or(1));
        b.gap(process, &gap, "");
    }
    true
}

fn text<'v>(v: &'v Value, pointer: &str) -> Option<&'v str> {
    v.pointer(pointer).and_then(Value::as_str)
}

/// Whether `e` was an event at all.
fn event(
    b: &mut Builder,
    file: &str,
    e: &Value,
    dead: bool,
    jobs: &mut HashMap<(String, String), ProcessId>,
) -> bool {
    let Some((namespace, name)) = job(e) else {
        return false;
    };
    if dead {
        return true;
    }
    // Without a run the event is design-time metadata: somebody's
    // declaration, not something that happened.
    let evidence = if e.get("run").is_some() {
        Evidence::Observed
    } else {
        Evidence::Declared
    };
    let outputs = e.get("outputs").and_then(Value::as_array);
    for out in outputs.into_iter().flatten() {
        // SQLly's own export says how sure each link was; coming back in does
        // not make any of them surer.
        let own = out.pointer("/facets/sqlly_evidence");
        let facet = out.pointer("/facets/columnLineage");
        if facet.is_none() && own.is_none() {
            continue;
        }
        let process = *jobs
            .entry((namespace.to_string(), name.to_string()))
            .or_insert_with(|| {
                let item =
                    text(e, "/run/facets/fabric_spark/itemId").and_then(|id| b.item_by_id(id));
                b.process(Process {
                    item,
                    kind: ProcessKind::Run,
                    name: name.to_string(),
                    path: file.to_string(),
                    line: 1,
                    defines: None,
                })
            });
        let target = dataset(b, out);
        let said = |v: Option<&Value>| {
            v.and_then(|v| serde_json::from_value::<Evidence>(v.clone()).ok())
                .map_or(evidence, |e| e.min(evidence))
        };
        if let Some(own) = own {
            own_links(b, own, target, process, &said);
        }
        let fields = facet
            .and_then(|f| f.get("fields"))
            .and_then(Value::as_object);
        for (column, f) in fields.into_iter().flatten() {
            let to = b.column(target, column);
            let evidence = match own {
                Some(own) => said(own.get("fields").and_then(|f| f.get(column))),
                None => evidence,
            };
            // Deprecated, but still written by older clients.
            let old = f.get("transformationDescription").and_then(Value::as_str);
            for input in f
                .get("inputFields")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                field(b, input, to, process, evidence, old);
            }
        }
        let influences = facet
            .and_then(|f| f.get("dataset"))
            .and_then(Value::as_array);
        let evidence = if own.is_some() {
            evidence.min(Evidence::Parsed)
        } else {
            evidence
        };
        for input in influences.into_iter().flatten() {
            let to = b.rows(target);
            field(b, input, to, process, evidence, None);
        }
    }
    true
}

/// What SQLly's own facet adds to the standard one: links that are only name
/// matches, and tables read through `*`.
fn own_links(
    b: &mut Builder,
    own: &Value,
    target: DatasetId,
    process: ProcessId,
    said: &dyn Fn(Option<&Value>) -> Evidence,
) {
    let list = |k: &str| own.get(k).and_then(Value::as_array).cloned();
    for g in list("nameMatches").into_iter().flatten() {
        let (Some(_), Some(from), Some(to)) =
            (text(&g, "/name"), text(&g, "/column"), text(&g, "/field"))
        else {
            continue;
        };
        let source = dataset(b, &g);
        let from = b.column(source, from);
        let to = b.column(target, to);
        b.edge(Edge {
            from,
            to,
            usage: Usage::Identity,
            evidence: Evidence::NameMatch,
            process,
            line: 1,
            expression: String::new(),
        });
    }
    for s in list("allColumnsFrom").into_iter().flatten() {
        let from = dataset(b, &s);
        let except = s
            .get("except")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_lowercase))
            .collect();
        b.star_pass(StarPass {
            from,
            to: target,
            except,
            evidence: said(s.get("evidence")),
            process,
            line: 1,
        });
    }
}

fn field(
    b: &mut Builder,
    input: &Value,
    to: NodeId,
    process: ProcessId,
    evidence: Evidence,
    description: Option<&str>,
) {
    let Some(name) = input.get("field").and_then(Value::as_str) else {
        return;
    };
    let ds = dataset(b, input);
    let from = b.column(ds, name);
    let mut add = |usage, expression: &str| {
        b.edge(Edge {
            from,
            to,
            usage,
            evidence,
            process,
            line: 1,
            expression: super::graph::shorten(expression),
        });
    };
    let list = input.get("transformations").and_then(Value::as_array);
    match list {
        Some(list) if !list.is_empty() => {
            for t in list {
                let direct = !text(t, "/type").is_some_and(|t| t.eq_ignore_ascii_case("INDIRECT"));
                let usage = match (
                    text(t, "/subtype").unwrap_or("").to_uppercase().as_str(),
                    direct,
                ) {
                    ("IDENTITY", _) => Usage::Identity,
                    ("AGGREGATION", _) => Usage::Aggregation,
                    ("JOIN", _) => Usage::Join,
                    ("GROUP_BY", _) => Usage::GroupBy,
                    ("FILTER", _) => Usage::Filter,
                    ("SORT", _) => Usage::Sort,
                    ("WINDOW", _) => Usage::Window,
                    ("CONDITION" | "CONDITIONAL", _) => Usage::Conditional,
                    (_, true) => Usage::Transformation,
                    (_, false) => Usage::Filter,
                };
                add(usage, text(t, "/description").unwrap_or(""));
            }
        }
        _ => add(Usage::Transformation, description.unwrap_or("")),
    }
}

/// The dataset an event names, tied to an item when one of its names is an
/// address this graph knows.
fn dataset(b: &mut Builder, v: &Value) -> DatasetId {
    let namespace = text(v, "/namespace").unwrap_or("");
    let name = text(v, "/name").unwrap_or("");
    if let Some(item) = text(v, "/facets/fabric_onelake/itemId").and_then(|id| b.item_by_id(id)) {
        let location = text(v, "/facets/fabric_onelake/location").unwrap_or("");
        let table = table_path(location)
            .or_else(|| table_path(name))
            .or_else(|| dotted(name));
        if let Some((schema, table)) = table {
            return b.dataset(Place::Item(item), &schema, &table, DatasetKind::Table);
        }
    }
    let links = v
        .pointer("/facets/symlinks/identifiers")
        .and_then(Value::as_array);
    let mut addresses = vec![(namespace, name)];
    for l in links.into_iter().flatten() {
        if let (Some(ns), Some(n)) = (text(l, "/namespace"), text(l, "/name")) {
            addresses.push((ns, n));
        }
    }
    for (ns, n) in addresses {
        if let Some((item, schema, table)) = address(b, ns, n) {
            return b.dataset(Place::Item(item), &schema, &table, DatasetKind::Table);
        }
    }
    b.dataset(
        Place::External(namespace.to_string()),
        "",
        name,
        DatasetKind::Table,
    )
}

fn dotted(name: &str) -> Option<(String, String)> {
    let mut parts = split_name(name);
    let table = parts.pop()?;
    Some((parts.pop().unwrap_or_else(|| "dbo".into()), table))
}

fn address(b: &Builder, ns: &str, name: &str) -> Option<(ResourceKey, String, String)> {
    let lower = ns.to_lowercase();
    if let Some(ws) = lower.strip_prefix("fabric-lakehouse://") {
        let parts = split_name(name);
        let [lakehouse, schema, table] = parts.as_slice() else {
            return None;
        };
        let item = b.store_by_name(ws.trim_end_matches('/'), lakehouse)?;
        return Some((item, schema.clone(), table.clone()));
    }
    for scheme in ["fabric-warehouse://", "sqlserver://", "mssql://"] {
        // A host says nothing about which item it serves unless the caller
        // mapped it.
        if let Some(host) = lower.strip_prefix(scheme) {
            let host = host.split([':', ',']).next().unwrap_or(host);
            let owner = b.item_by_id(host)?;
            let parts = split_name(name);
            let (database, schema, table) = match parts.as_slice() {
                [d, s, t] => (Some(d), s, t),
                [s, t] => (None, s, t),
                _ => return None,
            };
            let item = match database {
                Some(d) => b.store_by_name(&owner.workspace_id, d)?,
                None => owner,
            };
            return Some((item, schema.clone(), table.clone()));
        }
    }
    let rest = ns
        .strip_prefix("abfss://")
        .or_else(|| ns.strip_prefix("abfs://"))?;
    let (workspace, host) = rest.split_once('@')?;
    if !host.to_lowercase().contains("onelake") {
        return None;
    }
    let path = name.trim_start_matches('/');
    let (schema, table) = table_path(path)?;
    let item = onelake_item(b, workspace, path.split('/').next()?)?;
    Some((item, schema, table))
}

/// An item as OneLake paths name it: by IDs, or `Name.Lakehouse` in a
/// workspace given by name.
pub fn onelake_item(b: &Builder, workspace: &str, item: &str) -> Option<ResourceKey> {
    b.item_by_id(item).or_else(|| {
        let own = item.rsplit_once('.').map_or(item, |(n, _)| n);
        let ws = b
            .workspace_by_name(workspace)
            .unwrap_or_else(|| workspace.to_string());
        b.store_by_name(&ws, own)
    })
}
