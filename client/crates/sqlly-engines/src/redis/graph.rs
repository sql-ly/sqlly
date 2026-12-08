//! Native FalkorDB graph support (feature 17 engine slice).
//!
//! The pure catalog/SQL contract for this engine lives in
//! `sqlly_intel::graph::engines::falkordb`; this module holds what needs a
//! live connection or the raw reply:
//!
//! - `GRAPH.QUERY` / `GRAPH.RO_QUERY` run with `--compact` (added when the
//!   user did not type it), so every value arrives typed. Nodes, edges and
//!   paths become JSON cells in the element shape
//!   `sqlly_intel::graph::result::parse_element_json` reads
//!   (`{"id", "labels", "properties"}`, edges with `type` / `src_node` /
//!   `dest_node`, paths as an array of elements), which is what the graph
//!   result view draws (features 10-13). Label, relationship-type and
//!   property-key ids are resolved through `db.labels()` /
//!   `db.relationshipTypes()` / `db.propertyKeys()`, fetched in one
//!   pipeline only when the reply holds an element. A write without
//!   `RETURN` answers with its statistics as rows.
//! - `GRAPH.EXPLAIN` / `GRAPH.PROFILE` become one row per plan operation.
//! - `GRAPH.LIST` becomes one `graph` row per key.
//! - [`probe`] reads `MODULE LIST` into a graph profile.

use redis::Value;
use serde_json::{Map, Value as Json};
use sqlly_core::{CellValue, StudioError, StudioResult};
use sqlly_intel::graph::engines::falkordb::plan::parse_plan;
use sqlly_intel::query::safety::redis::RedisCommand;
use sqlly_lang::graph::GraphEngineProfile;
use sqlly_lang::sqlmodel::DatabaseType;

use super::RedisClient;
use super::shape::{Shaped, column};

/// Commands this module shapes; everything else takes the generic path.
pub(super) fn handles(name: &str) -> bool {
    matches!(
        name,
        "GRAPH.QUERY" | "GRAPH.RO_QUERY" | "GRAPH.EXPLAIN" | "GRAPH.PROFILE" | "GRAPH.LIST"
    )
}

/// Run a `GRAPH.*` command the module shapes.
pub(super) async fn run(client: &RedisClient, command: &RedisCommand) -> StudioResult<Shaped> {
    let name = command.name();
    match name.as_str() {
        "GRAPH.QUERY" | "GRAPH.RO_QUERY" => {
            let mut args = command.args.clone();
            if !args
                .iter()
                .skip(1)
                .any(|a| a.eq_ignore_ascii_case(b"--compact"))
            {
                args.push(b"--compact".to_vec());
            }
            let reply = client.run_args(&args).await?;
            let graph = command.args.get(1).cloned().unwrap_or_default();
            let schema = if reply_has_elements(&reply) {
                fetch_schema(client, &graph).await?
            } else {
                GraphSchema::default()
            };
            decode_compact(reply, &schema)
        }
        "GRAPH.EXPLAIN" | "GRAPH.PROFILE" => {
            let reply = client.run_args(&command.args).await?;
            Ok(plan_rows(&reply, name == "GRAPH.PROFILE"))
        }
        _ => {
            let reply = client.run_args(&command.args).await?;
            Ok(list_rows(reply))
        }
    }
}

/// The server's graph profile from `MODULE LIST` (FalkorDB registers as
/// `graph`). A refused or failed `MODULE LIST` reads as "no graph".
pub async fn probe(client: &RedisClient, db: DatabaseType) -> GraphEngineProfile {
    let mut cmd = redis::cmd("MODULE");
    cmd.arg("LIST");
    let names = match client.run(&cmd).await {
        Ok(reply) => module_names(&reply),
        Err(_) => Vec::new(),
    };
    sqlly_intel::graph::engines::falkordb::profile_from_modules(db, &names)
}

/// Module names from a raw `MODULE LIST` reply (RESP2 flat pairs or RESP3
/// maps).
pub fn module_names(reply: &Value) -> Vec<String> {
    items(reply)
        .iter()
        .filter_map(|m| match m {
            Value::Array(items) => items
                .chunks(2)
                .find(|kv| text(&kv[0]).is_some_and(|k| k.eq_ignore_ascii_case("name")))
                .and_then(|kv| kv.get(1).and_then(text)),
            Value::Map(pairs) => pairs
                .iter()
                .find(|(k, _)| text(k).is_some_and(|k| k.eq_ignore_ascii_case("name")))
                .and_then(|(_, v)| text(v)),
            _ => None,
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Compact replies
// ---------------------------------------------------------------------------

/// Id → name tables for one graph.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GraphSchema {
    pub labels: Vec<String>,
    pub relationship_types: Vec<String>,
    pub property_keys: Vec<String>,
}

impl GraphSchema {
    fn name(list: &[String], id: i64, fallback: &str) -> String {
        usize::try_from(id)
            .ok()
            .and_then(|i| list.get(i))
            .cloned()
            .unwrap_or_else(|| format!("{fallback}{id}"))
    }
}

const PROCEDURES: [&str; 3] = [
    "CALL db.labels()",
    "CALL db.relationshipTypes()",
    "CALL db.propertyKeys()",
];

/// The three id tables in one pipeline (verbose replies: one string column).
async fn fetch_schema(client: &RedisClient, graph: &[u8]) -> StudioResult<GraphSchema> {
    let mut pipe = redis::pipe();
    for procedure in PROCEDURES {
        pipe.cmd("GRAPH.RO_QUERY").arg(graph).arg(procedure);
    }
    let replies = client.run_pipeline(&pipe).await?;
    let column = |i: usize| -> Vec<String> {
        match replies.get(i) {
            Some(Value::Array(parts)) => match parts.get(1) {
                Some(Value::Array(rows)) => rows
                    .iter()
                    .filter_map(|row| match row {
                        Value::Array(cells) => cells.first().and_then(text),
                        other => text(other),
                    })
                    .collect(),
                _ => Vec::new(),
            },
            _ => Vec::new(),
        }
    };
    Ok(GraphSchema {
        labels: column(0),
        relationship_types: column(1),
        property_keys: column(2),
    })
}

fn text(v: &Value) -> Option<String> {
    match v {
        Value::BulkString(b) => Some(String::from_utf8_lossy(b).into_owned()),
        Value::SimpleString(s) | Value::VerbatimString { text: s, .. } => Some(s.clone()),
        Value::Int(n) => Some(n.to_string()),
        Value::Double(d) => Some(d.to_string()),
        Value::Okay => Some("OK".into()),
        _ => None,
    }
}

fn int(v: &Value) -> Option<i64> {
    match v {
        Value::Int(n) => Some(*n),
        Value::Double(d) => Some(*d as i64),
        other => text(other).and_then(|t| t.trim().parse().ok()),
    }
}

fn items(v: &Value) -> &[Value] {
    match v {
        Value::Array(a) | Value::Set(a) => a,
        _ => &[],
    }
}

// FalkorDB compact value types.
const T_NULL: i64 = 1;
const T_STRING: i64 = 2;
const T_INTEGER: i64 = 3;
const T_BOOLEAN: i64 = 4;
const T_DOUBLE: i64 = 5;
const T_ARRAY: i64 = 6;
const T_EDGE: i64 = 7;
const T_NODE: i64 = 8;
const T_PATH: i64 = 9;
const T_MAP: i64 = 10;
const T_POINT: i64 = 11;
const T_VECTORF32: i64 = 12;
const T_DATETIME: i64 = 13;
const T_DATE: i64 = 14;
const T_TIME: i64 = 15;
const T_DURATION: i64 = 16;

/// `[type, value]`.
fn typed(cell: &Value) -> Option<(i64, &Value)> {
    match items(cell) {
        [t, v] => Some((int(t)?, v)),
        [t] => Some((int(t)?, &Value::Nil)),
        _ => None,
    }
}

/// True when any cell of a compact reply holds a node, edge or path (so
/// the id tables are needed).
pub fn reply_has_elements(reply: &Value) -> bool {
    fn walk(v: &Value, depth: usize) -> bool {
        if depth > 64 {
            return false;
        }
        match typed(v) {
            Some((T_NODE | T_EDGE | T_PATH, _)) => true,
            Some((T_ARRAY, inner)) => items(inner).iter().any(|x| walk(x, depth + 1)),
            Some((T_MAP, inner)) => items(inner)
                .chunks(2)
                .any(|kv| kv.get(1).is_some_and(|x| walk(x, depth + 1))),
            _ => false,
        }
    }
    match items(reply) {
        [_, rows, _] => items(rows)
            .iter()
            .any(|row| items(row).iter().any(|c| walk(c, 0))),
        _ => false,
    }
}

/// A compact reply as a result set: `[header, rows, stats]`, or `[stats]`
/// for a write without `RETURN`.
pub fn decode_compact(reply: Value, schema: &GraphSchema) -> StudioResult<Shaped> {
    let parts = match reply {
        Value::Array(parts) => parts,
        Value::ServerError(e) => {
            return Err(StudioError::QueryExecution(format!("{e:?}")));
        }
        other => return Ok(super::shape::generic(other)),
    };
    match parts.as_slice() {
        [stats] => Ok(stats_rows(stats)),
        [header, rows, _stats] => {
            let names: Vec<String> = items(header)
                .iter()
                .map(|h| match items(h) {
                    [_, name] => text(name).unwrap_or_default(),
                    _ => text(h).unwrap_or_default(),
                })
                .collect();
            let rows: Vec<&[Value]> = items(rows).iter().map(items).collect();
            let types: Vec<&'static str> = (0..names.len())
                .map(|i| {
                    rows.iter()
                        .filter_map(|r| r.get(i).and_then(typed))
                        .map(|(t, _)| t)
                        .find(|t| *t != T_NULL)
                        .map(type_name)
                        .unwrap_or("nil")
                })
                .collect();
            let columns = names
                .iter()
                .zip(&types)
                .map(|(n, t)| column(n, t))
                .collect();
            let out_rows = rows
                .iter()
                .map(|r| {
                    (0..names.len())
                        .map(|i| {
                            r.get(i)
                                .map(|c| to_cell(c, schema))
                                .unwrap_or(CellValue::Null)
                        })
                        .collect()
                })
                .collect();
            Ok(Shaped {
                columns,
                rows: out_rows,
            })
        }
        _ => Ok(super::shape::generic(Value::Array(parts))),
    }
}

fn type_name(t: i64) -> &'static str {
    match t {
        T_STRING => "string",
        T_INTEGER => "integer",
        T_BOOLEAN => "boolean",
        T_DOUBLE => "double",
        T_ARRAY => "array",
        T_EDGE => "edge",
        T_NODE => "node",
        T_PATH => "path",
        T_MAP => "map",
        T_POINT => "point",
        T_VECTORF32 => "vector",
        T_DATETIME => "datetime",
        T_DATE => "date",
        T_TIME => "time",
        T_DURATION => "duration",
        _ => "string",
    }
}

/// `Nodes created: 4` lines as (statistic, value) rows.
fn stats_rows(stats: &Value) -> Shaped {
    let rows = items(stats)
        .iter()
        .filter_map(text)
        .map(|line| match line.split_once(": ") {
            Some((k, v)) => vec![CellValue::String(k.into()), CellValue::String(v.into())],
            None => vec![CellValue::String(line), CellValue::Null],
        })
        .collect();
    Shaped::new(&[("statistic", "string"), ("value", "string")], rows)
}

/// One compact cell as a grid cell: scalars typed, elements and containers
/// as JSON text.
fn to_cell(cell: &Value, schema: &GraphSchema) -> CellValue {
    let Some((t, v)) = typed(cell) else {
        return super::shape::cell(cell.clone());
    };
    match t {
        T_NULL => CellValue::Null,
        T_STRING => text(v).map(CellValue::String).unwrap_or(CellValue::Null),
        T_INTEGER => int(v).map(CellValue::I64).unwrap_or(CellValue::Null),
        T_BOOLEAN => match v {
            Value::Boolean(b) => CellValue::Bool(*b),
            Value::Int(n) => CellValue::Bool(*n != 0),
            other => CellValue::Bool(text(other).is_some_and(|s| s.eq_ignore_ascii_case("true"))),
        },
        T_DOUBLE => double(v).map(CellValue::F64).unwrap_or(CellValue::Null),
        T_DATETIME | T_DATE | T_TIME | T_DURATION => match to_json(cell, schema) {
            Json::String(s) => CellValue::String(s),
            other => CellValue::String(other.to_string()),
        },
        _ => CellValue::String(to_json(cell, schema).to_string()),
    }
}

fn double(v: &Value) -> Option<f64> {
    match v {
        Value::Double(d) => Some(*d),
        Value::Int(n) => Some(*n as f64),
        other => text(other).and_then(|t| t.trim().parse().ok()),
    }
}

fn properties(v: &Value, schema: &GraphSchema) -> Map<String, Json> {
    items(v)
        .iter()
        .filter_map(|p| match items(p) {
            [k, t, val] => {
                let key = GraphSchema::name(&schema.property_keys, int(k)?, "property");
                Some((
                    key,
                    to_json(&Value::Array(vec![t.clone(), val.clone()]), schema),
                ))
            }
            _ => None,
        })
        .collect()
}

fn node_json(v: &Value, schema: &GraphSchema) -> Json {
    let parts = items(v);
    let mut o = Map::new();
    o.insert(
        "id".into(),
        parts
            .first()
            .and_then(int)
            .map(Json::from)
            .unwrap_or(Json::Null),
    );
    o.insert(
        "labels".into(),
        Json::Array(
            parts
                .get(1)
                .map(items)
                .unwrap_or_default()
                .iter()
                .filter_map(int)
                .map(|l| Json::String(GraphSchema::name(&schema.labels, l, "label")))
                .collect(),
        ),
    );
    o.insert(
        "properties".into(),
        Json::Object(
            parts
                .get(2)
                .map(|p| properties(p, schema))
                .unwrap_or_default(),
        ),
    );
    Json::Object(o)
}

fn edge_json(v: &Value, schema: &GraphSchema) -> Json {
    let parts = items(v);
    let num = |i: usize| {
        parts
            .get(i)
            .and_then(int)
            .map(Json::from)
            .unwrap_or(Json::Null)
    };
    let mut o = Map::new();
    o.insert("id".into(), num(0));
    o.insert(
        "type".into(),
        parts
            .get(1)
            .and_then(int)
            .map(|t| Json::String(GraphSchema::name(&schema.relationship_types, t, "type")))
            .unwrap_or(Json::Null),
    );
    o.insert("src_node".into(), num(2));
    o.insert("dest_node".into(), num(3));
    o.insert(
        "properties".into(),
        Json::Object(
            parts
                .get(4)
                .map(|p| properties(p, schema))
                .unwrap_or_default(),
        ),
    );
    Json::Object(o)
}

/// A typed compact value as JSON.
pub fn to_json(cell: &Value, schema: &GraphSchema) -> Json {
    let Some((t, v)) = typed(cell) else {
        return super::shape::json(cell);
    };
    match t {
        T_NULL => Json::Null,
        T_STRING => text(v).map(Json::String).unwrap_or(Json::Null),
        T_INTEGER => int(v).map(Json::from).unwrap_or(Json::Null),
        T_BOOLEAN => Json::Bool(match v {
            Value::Boolean(b) => *b,
            Value::Int(n) => *n != 0,
            other => text(other).is_some_and(|s| s.eq_ignore_ascii_case("true")),
        }),
        T_DOUBLE => double(v)
            .and_then(serde_json::Number::from_f64)
            .map(Json::Number)
            .unwrap_or(Json::Null),
        T_ARRAY => Json::Array(items(v).iter().map(|x| to_json(x, schema)).collect()),
        T_NODE => node_json(v, schema),
        T_EDGE => edge_json(v, schema),
        T_PATH => {
            // [[ARRAY, [nodes…]], [ARRAY, [edges…]]] → n0, e0, n1, e1, …
            let parts = items(v);
            let list = |i: usize| -> Vec<Json> {
                parts
                    .get(i)
                    .map(|x| match to_json(x, schema) {
                        Json::Array(a) => a,
                        _ => Vec::new(),
                    })
                    .unwrap_or_default()
            };
            let nodes = list(0);
            let edges = list(1);
            let mut out = Vec::with_capacity(nodes.len() + edges.len());
            let mut e = edges.into_iter();
            for n in nodes {
                out.push(n);
                if let Some(edge) = e.next() {
                    out.push(edge);
                }
            }
            Json::Array(out)
        }
        T_MAP => Json::Object(
            items(v)
                .chunks(2)
                .filter_map(|kv| Some((text(&kv[0])?, to_json(kv.get(1)?, schema))))
                .collect(),
        ),
        T_POINT => {
            let p = items(v);
            let mut o = Map::new();
            for (i, k) in ["latitude", "longitude"].iter().enumerate() {
                o.insert(
                    (*k).into(),
                    p.get(i)
                        .and_then(double)
                        .and_then(serde_json::Number::from_f64)
                        .map(Json::Number)
                        .unwrap_or(Json::Null),
                );
            }
            Json::Object(o)
        }
        T_VECTORF32 => Json::Array(
            items(v)
                .iter()
                .filter_map(double)
                .filter_map(serde_json::Number::from_f64)
                .map(Json::Number)
                .collect(),
        ),
        T_DATETIME | T_DATE | T_TIME => match int(v) {
            Some(secs) => Json::String(temporal_text(t, secs)),
            None => Json::Null,
        },
        T_DURATION => match int(v) {
            Some(secs) => Json::String(duration_text(secs)),
            None => Json::Null,
        },
        _ => super::shape::json(v),
    }
}

/// Epoch seconds as ISO 8601 text: `2024-01-02T03:04:05`, `2024-01-02`,
/// `03:04:05`.
fn temporal_text(t: i64, secs: i64) -> String {
    match chrono::DateTime::from_timestamp(secs, 0) {
        Some(dt) => {
            let naive = dt.naive_utc();
            match t {
                T_DATE => naive.format("%Y-%m-%d").to_string(),
                T_TIME => naive.format("%H:%M:%S").to_string(),
                _ => naive.format("%Y-%m-%dT%H:%M:%S").to_string(),
            }
        }
        None => secs.to_string(),
    }
}

/// Seconds as an ISO 8601 duration (`P1DT2H`, `PT30S`, `PT0S`).
fn duration_text(secs: i64) -> String {
    let sign = if secs < 0 { "-" } else { "" };
    let mut s = secs.unsigned_abs();
    let days = s / 86_400;
    s %= 86_400;
    let (h, m, sec) = (s / 3600, (s % 3600) / 60, s % 60);
    let mut out = format!("{sign}P");
    if days > 0 {
        out.push_str(&format!("{days}D"));
    }
    if h > 0 || m > 0 || sec > 0 || days == 0 {
        out.push('T');
        if h > 0 {
            out.push_str(&format!("{h}H"));
        }
        if m > 0 {
            out.push_str(&format!("{m}M"));
        }
        if sec > 0 || (h == 0 && m == 0) {
            out.push_str(&format!("{sec}S"));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Plans and listings
// ---------------------------------------------------------------------------

/// `GRAPH.EXPLAIN` / `GRAPH.PROFILE` as one row per operation; the
/// operation column is indented by depth so the tree reads in the grid.
pub fn plan_rows(reply: &Value, profile: bool) -> Shaped {
    let lines: Vec<String> = match reply {
        Value::Array(lines) => lines.iter().filter_map(text).collect(),
        other => text(other).into_iter().collect(),
    };
    let steps = parse_plan(lines.iter().map(String::as_str));
    let rows = steps
        .into_iter()
        .enumerate()
        .map(|(i, s)| {
            let mut row = vec![
                CellValue::I64(i as i64 + 1),
                CellValue::I64(s.depth as i64),
                CellValue::String(format!("{}{}", "  ".repeat(s.depth), s.operation)),
                s.detail.map(CellValue::String).unwrap_or(CellValue::Null),
            ];
            if profile {
                row.push(s.records.map(CellValue::I64).unwrap_or(CellValue::Null));
                row.push(s.time_ms.map(CellValue::F64).unwrap_or(CellValue::Null));
            }
            row
        })
        .collect();
    let mut columns = vec![
        ("step", "integer"),
        ("depth", "integer"),
        ("operation", "string"),
        ("detail", "string"),
    ];
    if profile {
        columns.extend([("records", "integer"), ("time_ms", "double")]);
    }
    Shaped::new(&columns, rows)
}

/// `GRAPH.LIST` as one `graph` row per key.
pub fn list_rows(reply: Value) -> Shaped {
    let rows = items(&reply)
        .iter()
        .filter_map(text)
        .map(|g| vec![CellValue::String(g)])
        .collect();
    Shaped::new(&[("graph", "string")], rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bulk(s: &str) -> Value {
        Value::BulkString(s.as_bytes().to_vec())
    }

    fn arr(v: Vec<Value>) -> Value {
        Value::Array(v)
    }

    fn t(ty: i64, v: Value) -> Value {
        arr(vec![Value::Int(ty), v])
    }

    fn schema() -> GraphSchema {
        GraphSchema {
            labels: vec!["Person".into(), "Company".into(), "Admin".into()],
            relationship_types: vec!["KNOWS".into(), "WORKS_AT".into()],
            property_keys: vec!["name".into(), "age".into(), "since".into()],
        }
    }

    /// Node 0 (Person {name: Alice, age: 34}).
    fn alice() -> Value {
        arr(vec![
            Value::Int(0),
            arr(vec![Value::Int(0)]),
            arr(vec![
                arr(vec![Value::Int(0), Value::Int(T_STRING), bulk("Alice")]),
                arr(vec![Value::Int(1), Value::Int(T_INTEGER), Value::Int(34)]),
            ]),
        ])
    }

    fn bob() -> Value {
        arr(vec![
            Value::Int(1),
            arr(vec![Value::Int(0), Value::Int(2)]),
            arr(vec![arr(vec![
                Value::Int(0),
                Value::Int(T_STRING),
                bulk("Bob"),
            ])]),
        ])
    }

    fn knows() -> Value {
        arr(vec![
            Value::Int(0),
            Value::Int(0),
            Value::Int(0),
            Value::Int(1),
            arr(vec![arr(vec![
                Value::Int(2),
                Value::Int(T_INTEGER),
                Value::Int(2010),
            ])]),
        ])
    }

    fn header(names: &[&str]) -> Value {
        arr(names
            .iter()
            .map(|n| arr(vec![Value::Int(1), bulk(n)]))
            .collect())
    }

    #[test]
    fn decodes_nodes_edges_paths_and_scalars() {
        let path = t(
            T_PATH,
            arr(vec![
                t(T_ARRAY, arr(vec![t(T_NODE, alice()), t(T_NODE, bob())])),
                t(T_ARRAY, arr(vec![t(T_EDGE, knows())])),
            ]),
        );
        let row = arr(vec![
            t(T_NODE, alice()),
            t(T_EDGE, knows()),
            path,
            t(T_STRING, bulk("Alice")),
            t(T_DOUBLE, bulk("1.5")),
            t(T_BOOLEAN, bulk("true")),
            t(T_NULL, Value::Nil),
            t(
                T_ARRAY,
                arr(vec![t(T_INTEGER, Value::Int(1)), t(T_STRING, bulk("x"))]),
            ),
            t(T_MAP, arr(vec![bulk("k"), t(T_INTEGER, Value::Int(2))])),
            t(T_POINT, arr(vec![bulk("1.5"), bulk("2")])),
            t(T_DATE, Value::Int(1_704_153_600)),
            t(T_DATETIME, Value::Int(1_704_164_645)),
            t(T_DURATION, Value::Int(86_400)),
        ]);
        let reply = arr(vec![
            header(&[
                "a", "e", "p", "a.name", "d", "b", "n", "list", "map", "pt", "date", "dt", "dur",
            ]),
            arr(vec![row]),
            arr(vec![bulk("Cached execution: 0")]),
        ]);
        assert!(reply_has_elements(&reply));
        let shaped = decode_compact(reply, &schema()).unwrap();
        let types: Vec<&str> = shaped
            .columns
            .iter()
            .map(|c| c.data_type.as_str())
            .collect();
        assert_eq!(
            types,
            [
                "node", "edge", "path", "string", "double", "boolean", "nil", "array", "map",
                "point", "date", "datetime", "duration"
            ]
        );
        let row = &shaped.rows[0];
        let CellValue::String(node) = &row[0] else {
            panic!("node cell")
        };
        let node: Json = serde_json::from_str(node).unwrap();
        assert_eq!(
            node,
            serde_json::json!({"id":0,"labels":["Person"],"properties":{"name":"Alice","age":34}})
        );
        let CellValue::String(edge) = &row[1] else {
            panic!("edge cell")
        };
        let edge: Json = serde_json::from_str(edge).unwrap();
        assert_eq!(
            edge,
            serde_json::json!({"id":0,"type":"KNOWS","src_node":0,"dest_node":1,"properties":{"since":2010}})
        );
        let CellValue::String(path) = &row[2] else {
            panic!("path cell")
        };
        let path: Json = serde_json::from_str(path).unwrap();
        assert_eq!(path.as_array().unwrap().len(), 3);
        assert_eq!(path[1]["type"], "KNOWS");
        assert_eq!(path[2]["labels"], serde_json::json!(["Person", "Admin"]));
        assert_eq!(row[3], CellValue::String("Alice".into()));
        assert_eq!(row[4], CellValue::F64(1.5));
        assert_eq!(row[5], CellValue::Bool(true));
        assert_eq!(row[6], CellValue::Null);
        assert_eq!(row[7], CellValue::String(r#"[1,"x"]"#.into()));
        assert_eq!(row[8], CellValue::String(r#"{"k":2}"#.into()));
        assert_eq!(
            row[9],
            CellValue::String(r#"{"latitude":1.5,"longitude":2.0}"#.into())
        );
        assert_eq!(row[10], CellValue::String("2024-01-02".into()));
        assert_eq!(row[11], CellValue::String("2024-01-02T03:04:05".into()));
        assert_eq!(row[12], CellValue::String("P1D".into()));
    }

    /// The decoded cells are exactly what the shared result contract turns
    /// into a graph: nodes merge by id, the path is recorded.
    #[test]
    fn decoded_rows_extract_into_a_graph() {
        let path = t(
            T_PATH,
            arr(vec![
                t(T_ARRAY, arr(vec![t(T_NODE, alice()), t(T_NODE, bob())])),
                t(T_ARRAY, arr(vec![t(T_EDGE, knows())])),
            ]),
        );
        let reply = arr(vec![
            header(&["a", "e", "b", "p"]),
            arr(vec![arr(vec![
                t(T_NODE, alice()),
                t(T_EDGE, knows()),
                t(T_NODE, bob()),
                path,
            ])]),
            arr(vec![]),
        ]);
        let shaped = decode_compact(reply, &schema()).unwrap();
        let bindings = sqlly_intel::graph::infer_bindings(
            &shaped.columns,
            shaped.rows.first().map(Vec::as_slice),
            None,
            None,
        );
        assert_eq!(bindings.json_columns, ["a", "e", "b"]);
        assert_eq!(bindings.path_columns, ["p"]);
        let g = sqlly_intel::graph::extract_graph(&shaped.columns, &shaped.rows, &bindings);
        assert_eq!(g.nodes.len(), 2);
        assert_eq!(g.edges.len(), 1);
        assert_eq!(g.edges[0].source, "node:0");
        assert_eq!(g.edges[0].target, "node:1");
        // The explicit path `p` is the row's path; the loose a-e-b elements
        // describe the same walk and add no second one.
        assert_eq!(g.paths.len(), 1);
        assert_eq!(g.paths[0].nodes, ["node:0", "node:1"]);
        assert_eq!(g.node("node:1").unwrap().labels, ["Person", "Admin"]);
    }

    #[test]
    fn unknown_ids_fall_back_and_writes_become_statistics() {
        let reply = arr(vec![
            header(&["n"]),
            arr(vec![arr(vec![t(
                T_NODE,
                arr(vec![
                    Value::Int(9),
                    arr(vec![Value::Int(7)]),
                    arr(vec![arr(vec![
                        Value::Int(5),
                        Value::Int(T_INTEGER),
                        Value::Int(1),
                    ])]),
                ]),
            )])]),
            arr(vec![]),
        ]);
        let shaped = decode_compact(reply, &GraphSchema::default()).unwrap();
        let CellValue::String(n) = &shaped.rows[0][0] else {
            panic!()
        };
        assert_eq!(
            n,
            r#"{"id":9,"labels":["label7"],"properties":{"property5":1}}"#
        );

        let write = arr(vec![arr(vec![
            bulk("Nodes created: 4"),
            bulk("Query internal execution time: 0.49 milliseconds"),
        ])]);
        assert!(!reply_has_elements(&write));
        let shaped = decode_compact(write, &schema()).unwrap();
        assert_eq!(shaped.columns[0].name, "statistic");
        assert_eq!(shaped.rows[0][1], CellValue::String("4".into()));
        // An empty result keeps its header.
        let empty = arr(vec![header(&["x"]), arr(vec![]), arr(vec![])]);
        let shaped = decode_compact(empty, &schema()).unwrap();
        assert_eq!(shaped.columns[0].name, "x");
        assert!(shaped.rows.is_empty());
    }

    #[test]
    fn plans_lists_modules_and_durations() {
        let reply = arr(vec![
            bulk("Project | Records produced: 2, Execution time: 0.004666 ms"),
            bulk(
                "    Node By Label Scan | (a:Person) | Records produced: 3, Execution time: 0.004334 ms",
            ),
        ]);
        let shaped = plan_rows(&reply, true);
        assert_eq!(shaped.columns.len(), 6);
        assert_eq!(
            shaped.rows[1][2],
            CellValue::String("  Node By Label Scan".into())
        );
        assert_eq!(shaped.rows[1][4], CellValue::I64(3));
        let explain = plan_rows(&arr(vec![bulk("Project")]), false);
        assert_eq!(explain.columns.len(), 4);

        let list = list_rows(arr(vec![bulk("social"), bulk("roads")]));
        assert_eq!(list.rows.len(), 2);

        let modules = arr(vec![
            arr(vec![
                bulk("name"),
                bulk("graph"),
                bulk("ver"),
                Value::Int(60201),
            ]),
            Value::Map(vec![(bulk("name"), bulk("search"))]),
        ]);
        assert_eq!(module_names(&modules), ["graph", "search"]);

        assert_eq!(duration_text(0), "PT0S");
        assert_eq!(duration_text(90_061), "P1DT1H1M1S");
        assert_eq!(duration_text(3600), "PT1H");
        assert_eq!(duration_text(-30), "-PT30S");
        assert!(handles("GRAPH.RO_QUERY") && !handles("GRAPH.DELETE"));
    }
}
