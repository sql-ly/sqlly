//! Column lineage from data pipelines and Copy jobs.
//!
//! A mapping written in the definition is declared evidence. A copy with no
//! mapping pairs columns by name when it runs; the definition does not say
//! so for any one column, so those links are only name matches.

use std::collections::HashMap;

use serde_json::Value;

use super::build::tsql_home;
use super::graph::{
    Builder, Callee, DatasetKind, Evidence, Place, Process, ProcessId, ProcessKind, Site,
    UnknownReason, mentions, split_name,
};
use super::mentions::{Extent, Spans};
use super::relation::{Field, Gap, Relation, Write};
use super::scope::{UseSite, find_in, resolved, star};
use super::sql::{Routines, SqlReader};
use crate::definition::DecodedDefinition;
use crate::model::{ItemType, ResourceKey};

/// Activities that steer a pipeline or send a message. A type that is not
/// here and not read is listed as not followed.
const MOVES_NOTHING: &[&str] = &[
    "AppendVariable",
    "Approval",
    "Delete",
    "Email",
    "Fail",
    "Filter",
    "ForEach",
    "GetMetadata",
    "IfCondition",
    "MicrosoftTeams",
    "Office365Email",
    "Office365Outlook",
    "SetVariable",
    "Switch",
    "Teams",
    "Until",
    "Validation",
    "Wait",
    "WebHook",
];

/// Activities nested deeper than this are not read.
const MAX_DEPTH: usize = 16;

/// A setting as the definition holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Setting {
    Text(String),
    /// An expression only a run can answer.
    Dynamic(String),
    Missing,
}

/// `"x"`, `"@pipeline()…"` or `{ "value": …, "type": "Expression" }`.
fn setting(v: Option<&Value>) -> Setting {
    match v {
        Some(Value::String(s)) if s.starts_with("@@") => Setting::Text(s[1..].to_string()),
        Some(Value::String(s)) if s.starts_with('@') || s.contains("@{") => {
            Setting::Dynamic(s.clone())
        }
        Some(Value::String(s)) if s.trim().is_empty() => Setting::Missing,
        Some(Value::String(s)) => Setting::Text(s.clone()),
        Some(Value::Object(m)) => setting(m.get("value")),
        Some(Value::Null) | None => Setting::Missing,
        Some(other) => Setting::Text(other.to_string()),
    }
}

/// The setting `key` under `v`, nearest the top. A dataset can hold an empty
/// `"schema": []` list beside the setting of the same name; a list is not a
/// setting.
fn find_key<'v>(v: &'v Value, key: &str) -> Option<&'v Value> {
    let mut level = vec![v];
    for _ in 0..=8 {
        for v in &level {
            if let Some(hit) = v.get(key)
                && !hit.is_array()
                && setting(Some(hit)) != Setting::Missing
            {
                return Some(hit);
            }
        }
        level = level
            .into_iter()
            .flat_map(|v| -> Vec<&Value> {
                match v {
                    Value::Object(m) => m.values().collect(),
                    Value::Array(a) => a.iter().collect(),
                    _ => Vec::new(),
                }
            })
            .collect();
    }
    None
}

fn part<'d>(def: &'d DecodedDefinition, name: &str) -> Option<(&'d str, &'d str)> {
    def.parts
        .iter()
        .find(|p| p.path.rsplit('/').next() == Some(name))
        .and_then(|p| Some((p.path.as_str(), p.text.as_deref()?)))
}

/// Line of the first `"name": "<name>"`, so a report can point at it.
fn line_of(text: &str, name: &str) -> u32 {
    let quoted = Value::String(name.to_string()).to_string();
    text.lines()
        .position(|l| l.contains("\"name\"") && l.contains(&quoted))
        .map_or(1, |i| i as u32 + 1)
}

/// Where each value of a parsed definition stands in its text, by the
/// value's own address.
struct Places(HashMap<usize, Extent>);

impl Places {
    fn of(root: &Value, text: &str) -> Self {
        fn walk(
            v: &Value,
            pointer: &str,
            spans: &Spans,
            out: &mut HashMap<usize, Extent>,
            depth: usize,
        ) {
            if let Some(r) = spans.get(pointer) {
                let extent = Extent {
                    from: r.start,
                    to: r.end,
                    exact: false,
                };
                out.insert(std::ptr::from_ref(v) as usize, extent);
            }
            if depth > 100 {
                return;
            }
            match v {
                Value::Object(m) => {
                    for (k, v) in m {
                        let k = k.replace('~', "~0").replace('/', "~1");
                        walk(v, &format!("{pointer}/{k}"), spans, out, depth + 1);
                    }
                }
                Value::Array(a) => {
                    for (i, v) in a.iter().enumerate() {
                        walk(v, &format!("{pointer}/{i}"), spans, out, depth + 1);
                    }
                }
                _ => {}
            }
        }
        let mut out = HashMap::new();
        walk(root, "", &Spans::of(text), &mut out, 0);
        Self(out)
    }

    fn get(&self, v: &Value) -> Option<Extent> {
        self.0.get(&(std::ptr::from_ref(v) as usize)).copied()
    }
}

struct Reader<'a> {
    b: &'a mut Builder,
    key: &'a ResourceKey,
    path: &'a str,
    text: &'a str,
    routines: &'a Routines,
    places: Places,
    /// What each lookup gives, by activity name.
    lookups: HashMap<String, Relation>,
    /// What `item()` is, innermost loop last.
    items: Vec<Option<Relation>>,
}

/// One value an expression takes from a row.
#[derive(Debug, PartialEq)]
struct Taken {
    /// The activity that gave the row; `None` for `item()`.
    activity: Option<String>,
    /// The column; `None` when the whole list is taken.
    column: Option<String>,
}

/// Columns the expressions in `text` take: `activity('x').output.firstRow.c`,
/// `activity('x').output.value[0].c` and `item().c`.
fn taken(text: &str) -> Vec<Taken> {
    /// `.a?['b'][0]` from `at` on, and where it ends.
    fn chain(text: &str, mut at: usize) -> (Vec<String>, usize) {
        let mut out = Vec::new();
        loop {
            let rest = &text[at..];
            let skip = usize::from(rest.starts_with('?'));
            let rest = &rest[skip..];
            if let Some(r) = rest.strip_prefix('.') {
                let end = r
                    .find(|c: char| !(c.is_alphanumeric() || c == '_'))
                    .unwrap_or(r.len());
                if end == 0 {
                    return (out, at);
                }
                out.push(r[..end].to_string());
                at += skip + 1 + end;
            } else if rest.starts_with('[') {
                let Some(end) = rest.find(']') else {
                    return (out, at);
                };
                let key = rest[1..end].trim();
                if let Some(k) = key.strip_prefix('\'').and_then(|k| k.strip_suffix('\'')) {
                    out.push(k.to_string());
                }
                at += skip + end + 1;
            } else {
                return (out, at);
            }
        }
    }
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(i) = text[at..].find("activity(") {
        at += i + "activity(".len();
        let Some(name) = text[at..].trim_start().strip_prefix('\'') else {
            continue;
        };
        let Some(len) = name.find('\'') else { break };
        let activity = Some(name[..len].to_string());
        at = text.len() - name.len() + len + 1;
        let Some(close) = text[at..].find(')') else {
            break;
        };
        let (mut path, mut end) = chain(text, at + close + 1);
        if path.len() == 2 && text[end..].starts_with(')') {
            // `first(activity('x').output.value).c`
            let more;
            (more, end) = chain(text, end + 1);
            path.extend(more);
        }
        at = end;
        let rows = matches!(path.get(1).map(String::as_str), Some("firstRow" | "value"));
        if path.first().is_some_and(|p| p == "output") && rows {
            out.push(Taken {
                activity,
                column: path.get(2).cloned(),
            });
        }
    }
    at = 0;
    while let Some(i) = text[at..].find("item()") {
        let (path, end) = chain(text, at + i + "item()".len());
        at = end;
        if let Some(column) = path.into_iter().next() {
            out.push(Taken {
                activity: None,
                column: Some(column),
            });
        }
    }
    out
}

/// Every text under `v`, without the activities nested in it.
fn texts<'v>(v: &'v Value, out: &mut Vec<&'v Value>, depth: usize) {
    if depth > 64 {
        return;
    }
    match v {
        Value::String(_) => out.push(v),
        Value::Array(a) => a.iter().for_each(|v| texts(v, out, depth + 1)),
        Value::Object(m) => {
            for (k, v) in m {
                if !k.ends_with("ctivities") && k != "cases" {
                    texts(v, out, depth + 1);
                }
            }
        }
        _ => {}
    }
}

pub fn read_pipeline(
    b: &mut Builder,
    key: &ResourceKey,
    def: &DecodedDefinition,
    routines: &Routines,
) {
    let Some((path, text)) = part(def, "pipeline-content.json") else {
        return;
    };
    let parsed = serde_json::from_str::<Value>(text);
    let mut r = Reader {
        b,
        key,
        path,
        text,
        routines,
        places: Places::of(parsed.as_ref().unwrap_or(&Value::Null), text),
        lookups: HashMap::new(),
        items: Vec::new(),
    };
    match &parsed {
        Ok(v) => {
            let list = v
                .pointer("/properties/activities")
                .or_else(|| v.get("activities"));
            r.own_names(list);
            // The rows a lookup gives can be used anywhere, in any order.
            r.find_lookups(list, 0);
            r.activities(list, 0);
        }
        Err(_) => r.unparsed(),
    }
    r.b.extent = None;
}

pub fn read_copy_job(
    b: &mut Builder,
    key: &ResourceKey,
    def: &DecodedDefinition,
    routines: &Routines,
) {
    let Some((path, text)) = part(def, "copyjob-content.json") else {
        return;
    };
    let parsed = serde_json::from_str::<Value>(text);
    let mut r = Reader {
        b,
        key,
        path,
        text,
        routines,
        places: Places::of(parsed.as_ref().unwrap_or(&Value::Null), text),
        lookups: HashMap::new(),
        items: Vec::new(),
    };
    let Ok(v) = &parsed else {
        r.unparsed();
        return;
    };
    let empty = Value::Null;
    let from = v.pointer("/properties/source").unwrap_or(&empty);
    let to = v.pointer("/properties/destination").unwrap_or(&empty);
    let list = v
        .get("activities")
        .or_else(|| v.pointer("/properties/activities"))
        .and_then(Value::as_array);
    for (i, a) in list.into_iter().flatten().enumerate() {
        let p = a.get("properties").unwrap_or(a);
        let source = p.get("source").unwrap_or(&empty);
        let sink = p
            .get("destination")
            .or_else(|| p.get("sink"))
            .unwrap_or(&empty);
        let name = table_setting(source, "table")
            .map_or_else(|| format!("copy {}", i + 1), |t| format!("copy {t}"));
        let process = r.process(ProcessKind::Copy, &name, 1);
        r.b.extent = r.places.get(a);
        r.copy(
            process,
            &End {
                own: source,
                shared: Some(from),
            },
            &End {
                own: sink,
                shared: Some(to),
            },
            p.get("translator"),
            1,
        );
        r.b.extent = None;
    }
}

fn table_setting(v: &Value, key: &str) -> Option<String> {
    match setting(find_key(v, key)) {
        Setting::Text(t) => Some(t),
        _ => None,
    }
}

/// One side of a copy: its own settings, then the ones it shares.
struct End<'v> {
    own: &'v Value,
    shared: Option<&'v Value>,
}

impl End<'_> {
    fn value(&self, key: &str) -> Option<&Value> {
        find_key(self.own, key).or_else(|| find_key(self.shared?, key))
    }

    fn get(&self, key: &str) -> Setting {
        setting(self.value(key))
    }

    /// What there is to call an end nothing could be resolved for.
    fn describe(&self) -> String {
        let text = |key| match self.get(key) {
            Setting::Text(t) => Some(t),
            _ => None,
        };
        let kind = text("type").unwrap_or_default();
        match text("table").or_else(|| text("tableName")) {
            Some(table) => format!("{kind} {table}").trim().to_string(),
            None => kind,
        }
    }
}

/// The lists of activities inside an activity.
fn nested(props: &Value) -> Vec<&Value> {
    let mut out: Vec<&Value> = [
        "activities",
        "ifTrueActivities",
        "ifFalseActivities",
        "defaultActivities",
    ]
    .iter()
    .filter_map(|k| props.get(*k))
    .collect();
    let cases = props.get("cases").and_then(Value::as_array);
    out.extend(
        cases
            .into_iter()
            .flatten()
            .filter_map(|c| c.get("activities")),
    );
    out
}

/// A dataset, or why there is none.
type Placed = Result<u32, Gap>;

impl Reader<'_> {
    fn unparsed(&mut self) {
        let name = self.path.to_string();
        let process = self.process(ProcessKind::Pipeline, &name, 1);
        let gap = Gap::new(UnknownReason::NotParsed, name, 1);
        let text = self.text;
        if let Some(at) = self.b.gap(process, &gap, text) {
            self.b
                .cover(process, at, 1, text.lines().count() as u32 + 1);
        }
    }

    fn process(&mut self, kind: ProcessKind, name: &str, line: u32) -> ProcessId {
        self.b.process(Process {
            item: Some(self.key.clone()),
            kind,
            name: name.to_string(),
            path: self.path.to_string(),
            line,
            defines: None,
        })
    }

    fn activities(&mut self, list: Option<&Value>, depth: usize) {
        for a in list.and_then(Value::as_array).into_iter().flatten() {
            self.activity(a, depth);
        }
    }

    /// What activities are called, there and where others wait for them, is
    /// no table and no column.
    fn own_names(&mut self, list: Option<&Value>) {
        fn walk<'v>(list: Option<&'v Value>, out: &mut Vec<&'v Value>, depth: usize) {
            for a in list.and_then(Value::as_array).into_iter().flatten() {
                out.extend(a.get("name"));
                let waits = a.get("dependsOn").and_then(Value::as_array);
                out.extend(
                    waits
                        .into_iter()
                        .flatten()
                        .filter_map(|w| w.get("activity")),
                );
                if depth < MAX_DEPTH
                    && let Some(props) = a.get("typeProperties")
                {
                    for list in nested(props) {
                        walk(Some(list), out, depth + 1);
                    }
                }
            }
        }
        let mut named = Vec::new();
        walk(list, &mut named, 0);
        let texts = &mut self.b.graph.texts;
        let Some(source) = texts.find_source(self.key, self.path) else {
            return;
        };
        for v in named {
            if let (Some(name), Some(at)) = (v.as_str(), self.places.get(v)) {
                let mut words = mentions(name);
                words.insert(name.to_lowercase());
                let words = texts.own(words);
                texts.own_in(source, at.from..at.to, words);
            }
        }
    }

    /// Reads every lookup, so that what is done with its rows can be told.
    fn find_lookups(&mut self, list: Option<&Value>, depth: usize) {
        for a in list.and_then(Value::as_array).into_iter().flatten() {
            if a.get("state").and_then(Value::as_str) == Some("Inactive") {
                continue;
            }
            let empty = Value::Null;
            let props = a.get("typeProperties").unwrap_or(&empty);
            if a.get("type").and_then(Value::as_str) == Some("Lookup") {
                self.b.extent = self.places.get(a);
                self.lookup(a, props);
                self.b.extent = None;
            }
            if depth < MAX_DEPTH {
                for list in nested(props) {
                    self.find_lookups(Some(list), depth + 1);
                }
            }
        }
    }

    fn lookup(&mut self, a: &Value, props: &Value) {
        let empty = Value::Null;
        let name = a.get("name").and_then(Value::as_str).unwrap_or("Lookup");
        let line = line_of(self.text, name);
        let end = End {
            own: props.get("source").unwrap_or(&empty),
            shared: Some(a),
        };
        let process = self.process(ProcessKind::Script, name, line);
        let rel = self.source(process, &end, line);
        if rel.base.is_some() {
            // The whole table, when no query narrows it.
            let site = UseSite {
                process,
                line,
                site: Site::Next,
                record: true,
            };
            star(self.b, &[&rel], site);
        }
        if let Some(gap) = &rel.opaque {
            self.b.gap(process, gap, "");
        }
        for gap in rel.fields.iter().flat_map(|f| &f.gaps).chain(&rel.row_gaps) {
            self.b.gap(process, gap, "");
        }
        self.lookups.insert(name.to_string(), rel);
    }

    /// The rows a `@activity('x').output.value` stands for.
    fn rows_of(&self, v: Option<&Value>) -> Option<Relation> {
        let (Setting::Dynamic(text) | Setting::Text(text)) = setting(v) else {
            return None;
        };
        let found = taken(&text);
        let [one] = found.as_slice() else { return None };
        self.lookups.get(one.activity.as_ref()?).cloned()
    }

    /// Columns of looked-up rows this activity's own settings name.
    fn expressions(&mut self, a: &Value, name: &str, line: u32) {
        let mut all = Vec::new();
        texts(a, &mut all, 0);
        let mut process = None;
        for v in all {
            let text = v.as_str().unwrap_or("");
            if !text.contains('@') {
                continue;
            }
            for t in taken(text) {
                let Some(column) = t.column else { continue };
                let rel = match &t.activity {
                    Some(a) => self.lookups.get(a).cloned(),
                    None => self.items.last().cloned().flatten(),
                };
                let Some(rel) = rel else { continue };
                let p =
                    *process.get_or_insert_with(|| self.process(ProcessKind::Pipeline, name, line));
                let extent = self.places.get(v);
                let site = UseSite {
                    process: p,
                    line,
                    site: Site::Next,
                    record: true,
                };
                self.b.within(extent, |b| {
                    let found = find_in(b, &rel, &column, site);
                    for gap in &resolved(found, &column, line).gaps {
                        b.gap(p, gap, "");
                    }
                });
            }
        }
    }

    fn activity(&mut self, a: &Value, depth: usize) {
        let kind = a.get("type").and_then(Value::as_str).unwrap_or("");
        let name = a.get("name").and_then(Value::as_str).unwrap_or(kind);
        let line = line_of(self.text, name);
        let empty = Value::Null;
        let props = a.get("typeProperties").unwrap_or(&empty);
        if a.get("state").and_then(Value::as_str) == Some("Inactive") {
            // It does not run. What it names is still found by the search.
            return;
        }
        let rows = self.rows_of(props.get("items"));
        if kind == "Filter"
            && let Some(rows) = &rows
        {
            self.lookups.insert(name.to_string(), rows.clone());
        }
        if kind == "Filter" {
            self.items.push(rows.clone());
        }
        self.expressions(a, name, line);
        if kind == "Filter" {
            self.items.pop();
        }
        self.b.extent = self.places.get(a);
        match kind {
            "Copy" => {
                let process = self.process(ProcessKind::Copy, name, line);
                let source = props.get("source").unwrap_or(&empty);
                let sink = props.get("sink").unwrap_or(&empty);
                let input = a.pointer("/inputs/0");
                let output = a.pointer("/outputs/0");
                self.copy(
                    process,
                    &End {
                        own: source,
                        shared: input,
                    },
                    &End {
                        own: sink,
                        shared: output,
                    },
                    props.get("translator"),
                    line,
                );
            }
            "Script" => {
                let process = self.process(ProcessKind::Script, name, line);
                let store = self.store(a);
                // Nobody says whether its scripts share a connection.
                let mut home = store.as_ref().map(tsql_home);
                for s in props
                    .get("scripts")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    self.b.extent = s.get("text").and_then(|v| self.places.get(v));
                    match setting(s.get("text")) {
                        Setting::Text(sql) => match &mut home {
                            Some(home) => {
                                let mut r =
                                    SqlReader::new(self.b, home.clone(), process, self.routines);
                                r.line_base = line.saturating_sub(1);
                                r.read_tsql(&sql);
                                let after = r.home;
                                home.merge(&after);
                            }
                            None => self.gap(process, UnknownReason::OutsideSource, &sql, line),
                        },
                        Setting::Dynamic(sql) => {
                            self.gap(process, UnknownReason::Dynamic, &sql, line);
                        }
                        Setting::Missing => {}
                    }
                }
            }
            // Read before everything else.
            "Lookup" => {}
            "SqlServerStoredProcedure" | "SqlPoolStoredProcedure" => {
                let process = self.process(ProcessKind::Pipeline, name, line);
                let store = self.store(a);
                match (setting(props.get("storedProcedureName")), store) {
                    (Setting::Text(proc), Some(store)) => {
                        SqlReader::new(self.b, tsql_home(&store), process, self.routines)
                            .call_routine(&split_name(&proc), line);
                    }
                    (Setting::Text(proc), None) => {
                        self.gap(process, UnknownReason::OutsideSource, &proc, line);
                    }
                    (Setting::Dynamic(proc), _) => {
                        self.gap(process, UnknownReason::Dynamic, &proc, line);
                    }
                    (Setting::Missing, _) => {}
                }
            }
            "TridentNotebook"
            | "SparkJobDefinition"
            | "ExecutePipeline"
            | "InvokePipeline"
            | "RefreshDataflow"
            | "PBISemanticModelRefresh"
            | "InvokeCopyJob" => {
                let process = self.process(ProcessKind::Pipeline, name, line);
                self.run_item(process, kind, props, line);
            }
            kind if MOVES_NOTHING.contains(&kind) => {}
            _ => {
                let process = self.process(ProcessKind::Pipeline, name, line);
                let gap = Gap::new(UnknownReason::NotFollowed, format!("{kind} {name}"), line);
                self.b.gap(process, &gap, &a.to_string());
            }
        }
        self.b.extent = None;
        if depth >= MAX_DEPTH {
            let text = props.to_string();
            if text.contains("ctivities\"") {
                let process = self.process(ProcessKind::Pipeline, name, line);
                let gap = Gap::new(UnknownReason::Limit, name, line);
                self.b.gap(process, &gap, &text);
            }
            return;
        }
        if kind == "ForEach" {
            self.items.push(rows);
        }
        for list in nested(props) {
            self.activities(Some(list), depth + 1);
        }
        if kind == "ForEach" {
            self.items.pop();
        }
    }

    fn run_item(&mut self, process: ProcessId, kind: &str, props: &Value, line: u32) {
        let id = [
            "notebookId",
            "sparkJobDefinitionId",
            "pipelineId",
            "dataflowId",
            "datasetId",
            "copyJobId",
        ]
        .iter()
        .map(|k| setting(props.get(k)))
        .find(|s| *s != Setting::Missing)
        .unwrap_or_else(|| setting(props.pointer("/pipeline/referenceName")));
        match id {
            Setting::Text(id) => {
                let found = self
                    .b
                    .item_by_id(&id)
                    .or_else(|| {
                        let wanted = match kind {
                            "TridentNotebook" => ItemType::Notebook,
                            "SparkJobDefinition" => ItemType::SparkJobDefinition,
                            "RefreshDataflow" => ItemType::Dataflow,
                            "PBISemanticModelRefresh" => ItemType::SemanticModel,
                            "InvokeCopyJob" => ItemType::CopyJob,
                            _ => ItemType::DataPipeline,
                        };
                        self.b
                            .item_by_name_and_type(&self.key.workspace_id, &id, &wanted)
                    })
                    .and_then(|k| self.b.item_index(&k));
                match found {
                    Some(ix) => self.b.call(process, Callee::Item(ix)),
                    None => self.gap(process, UnknownReason::OutsideSource, &id, line),
                }
            }
            Setting::Dynamic(id) => self.gap(process, UnknownReason::Dynamic, &id, line),
            Setting::Missing => {}
        }
    }

    fn gap(&mut self, process: ProcessId, reason: UnknownReason, subject: &str, line: u32) {
        let gap = Gap::new(reason, subject, line);
        self.b.gap(process, &gap, subject);
    }

    /// The Fabric item an activity connects to.
    fn store(&self, v: &Value) -> Option<ResourceKey> {
        match setting(find_key(v, "artifactId")) {
            Setting::Text(id) => self.b.item_by_id(&id),
            _ => None,
        }
    }

    fn place(&mut self, end: &End<'_>, line: u32) -> Result<Place, Gap> {
        match end.get("artifactId") {
            Setting::Text(id) => Ok(match self.b.item_by_id(&id) {
                Some(k) => Place::Item(k),
                None => Place::External(format!("Fabric item {id}")),
            }),
            Setting::Dynamic(e) => Err(Gap::new(UnknownReason::Dynamic, e, line)),
            Setting::Missing => match end.get("connection") {
                Setting::Text(id) => Ok(Place::External(format!("connection {id}"))),
                Setting::Dynamic(e) => Err(Gap::new(UnknownReason::Dynamic, e, line)),
                Setting::Missing => {
                    Err(Gap::new(UnknownReason::OutsideSource, end.describe(), line))
                }
            },
        }
    }

    fn dataset(&mut self, end: &End<'_>, line: u32) -> Placed {
        let place = self.place(end, line)?;
        let schema = match end.get("schema") {
            Setting::Text(s) => s,
            Setting::Dynamic(e) => return Err(Gap::new(UnknownReason::Dynamic, e, line)),
            Setting::Missing => "dbo".into(),
        };
        let table = match end.get("table") {
            Setting::Text(t) => t,
            Setting::Dynamic(e) => return Err(Gap::new(UnknownReason::Dynamic, e, line)),
            Setting::Missing => {
                return match end.get("fileName") {
                    Setting::Text(f) => {
                        let folder = match end.get("folderPath") {
                            Setting::Text(p) => format!("{}/", p.trim_end_matches('/')),
                            _ => String::new(),
                        };
                        Ok(self
                            .b
                            .dataset(place, "", &format!("{folder}{f}"), DatasetKind::File))
                    }
                    Setting::Dynamic(e) => Err(Gap::new(UnknownReason::Dynamic, e, line)),
                    Setting::Missing => {
                        Err(Gap::new(UnknownReason::NotFollowed, end.describe(), line))
                    }
                };
            }
        };
        // `schema.table` in one field, as older definitions write it.
        let parts = split_name(&table);
        let (schema, table) = match parts.as_slice() {
            [s, t] => (s.clone(), t.clone()),
            _ => (schema, table),
        };
        Ok(self.b.dataset(place, &schema, &table, DatasetKind::Table))
    }

    fn source(&mut self, process: ProcessId, end: &End<'_>, line: u32) -> Relation {
        for key in ["sqlReaderQuery", "query"] {
            match end.get(key) {
                Setting::Text(sql) => {
                    return match self.place(end, line) {
                        Ok(Place::Item(store)) => {
                            let home = tsql_home(&store);
                            let extent = end.value(key).and_then(|v| self.places.get(v));
                            let routines = self.routines;
                            self.b.within(extent.or(self.b.extent), |b| {
                                let mut r = SqlReader::new(b, home, process, routines);
                                r.line_base = line.saturating_sub(1);
                                r.read_query(&sql)
                            })
                        }
                        _ => Relation::opaque(UnknownReason::OutsideSource, sql, line),
                    };
                }
                Setting::Dynamic(sql) => {
                    return Relation::opaque(UnknownReason::Dynamic, sql, line);
                }
                Setting::Missing => {}
            }
        }
        if let Setting::Text(proc) = end.get("sqlReaderStoredProcedureName") {
            if let Ok(Place::Item(store)) = self.place(end, line) {
                SqlReader::new(self.b, tsql_home(&store), process, self.routines)
                    .call_routine(&split_name(&proc), line);
            }
            return Relation::opaque(UnknownReason::NotFollowed, proc, line);
        }
        match self.dataset(end, line) {
            Ok(id) => {
                self.opens(process, id, line);
                Relation::table(self.b, id)
            }
            Err(gap) => Relation {
                opaque: Some(gap),
                ..Relation::default()
            },
        }
    }

    fn opens(&mut self, process: ProcessId, id: u32, line: u32) {
        let name = self.b.graph.datasets[id as usize].name.clone();
        self.b.saw(process, &name, line, Site::Next);
        self.b.touch(process, id, line);
    }

    /// `name` is a column of `target` this copy relies on.
    fn fills(&mut self, process: ProcessId, target: u32, name: &str, line: u32) {
        let node = self.b.column(target, name);
        self.b.column_use(node, process, line, false);
        self.b.saw(process, name, line, Site::Next);
    }

    /// Settings that name columns outside the mapping: columns added on the
    /// way, and the one a large read is split by.
    fn source_columns(
        &mut self,
        process: ProcessId,
        from: &End<'_>,
        source: &mut Relation,
        line: u32,
    ) {
        let site = UseSite {
            process,
            line,
            site: Site::Next,
            record: true,
        };
        if let Setting::Text(name) = from.get("partitionColumnName") {
            let found = find_in(self.b, source, &name, site);
            for gap in &resolved(found, &name, line).gaps {
                self.b.gap(process, gap, &name);
            }
        }
        let added = from.own.get("additionalColumns");
        let added = added.map(|v| v.get("value").unwrap_or(v));
        for c in added.and_then(Value::as_array).into_iter().flatten() {
            let Setting::Text(name) = setting(c.get("name")) else {
                continue;
            };
            let mut field = match setting(c.get("value")) {
                Setting::Text(v) if v.starts_with("$$COLUMN:") => {
                    let of = v["$$COLUMN:".len()..].trim();
                    let found = find_in(self.b, source, of, site);
                    resolved(found, of, line)
                }
                _ => Field::default(),
            };
            self.b.saw(process, &name, line, Site::Next);
            field.name = name;
            source.set(field);
        }
    }

    /// Settings of the receiving end that name its columns or run SQL there.
    fn sink_columns(&mut self, process: ProcessId, to: &End<'_>, target: Option<u32>, line: u32) {
        if let Some(v) = to.value("preCopyScript") {
            let extent = self.places.get(v).or(self.b.extent);
            let place = self.place(to, line);
            match (setting(Some(v)), place) {
                (Setting::Text(sql), Ok(Place::Item(store))) => {
                    let routines = self.routines;
                    self.b.within(extent, |b| {
                        let mut r = SqlReader::new(b, tsql_home(&store), process, routines);
                        r.line_base = line.saturating_sub(1);
                        r.read_tsql(&sql);
                    });
                }
                (Setting::Text(sql), _) => {
                    self.gap(process, UnknownReason::OutsideSource, &sql, line);
                }
                (Setting::Dynamic(sql), _) => {
                    self.gap(process, UnknownReason::Dynamic, &sql, line);
                }
                (Setting::Missing, _) => {}
            }
        }
        let Some(target) = target else { return };
        for (holder, key) in [
            (
                to.own.pointer("/upsertSettings/keys"),
                "upsertSettings.keys",
            ),
            (to.own.get("partitionNameList"), "partitionNameList"),
        ] {
            let Some(v) = holder else { continue };
            let list = v.get("value").unwrap_or(v);
            match list {
                Value::Array(names) => {
                    for n in names {
                        match setting(n.get("name").or(Some(n))) {
                            Setting::Text(n) => self.fills(process, target, &n, line),
                            Setting::Dynamic(e) => self.unsure(process, target, e, line),
                            Setting::Missing => {}
                        }
                    }
                }
                v => match setting(Some(v)) {
                    Setting::Dynamic(e) => self.unsure(process, target, e, line),
                    Setting::Text(_) => self.unsure(process, target, key.to_string(), line),
                    Setting::Missing => {}
                },
            }
        }
    }

    fn unsure(&mut self, process: ProcessId, target: u32, subject: String, line: u32) {
        let mut gap = Gap::new(UnknownReason::Dynamic, subject, line);
        gap.tables = vec![target];
        self.b.gap(process, &gap, "");
    }

    fn copy(
        &mut self,
        process: ProcessId,
        from: &End<'_>,
        to: &End<'_>,
        translator: Option<&Value>,
        line: u32,
    ) {
        let mut source = self.source(process, from, line);
        self.source_columns(process, from, &mut source, line);
        if let Setting::Text(proc) = to.get("sqlWriterStoredProcedureName") {
            // The procedure gets the rows; what it does with them is its own.
            if let Ok(Place::Item(store)) = self.place(to, line) {
                SqlReader::new(self.b, tsql_home(&store), process, self.routines)
                    .call_routine(&split_name(&proc), line);
            }
            let mut gap = Gap::new(UnknownReason::NotFollowed, proc, line);
            gap.over(&source);
            self.b.gap(process, &gap, "");
        }
        let target = self.dataset(to, line);
        self.sink_columns(process, to, target.as_ref().ok().copied(), line);
        let target = match target {
            Ok(id) => {
                self.opens(process, id, line);
                id
            }
            Err(gap) => {
                self.b.gap(process, &gap, "");
                // What the rows were is still read, whole.
                star(
                    self.b,
                    &[&source],
                    UseSite {
                        process,
                        line,
                        site: Site::Next,
                        record: true,
                    },
                );
                if let Some(gap) = &source.opaque {
                    self.b.gap(process, gap, "");
                }
                return;
            }
        };
        let write = |evidence| Write {
            target,
            process,
            evidence,
            line,
        };
        match mappings(translator) {
            Mapping::Listed(pairs) => {
                let site = UseSite {
                    process,
                    line,
                    site: Site::Next,
                    record: true,
                };
                for (from, to) in pairs {
                    let lost = |text: &str| Field {
                        gaps: [Gap::new(UnknownReason::NotFollowed, text, line)].into(),
                        ..Field::default()
                    };
                    let field = match &from {
                        Side::Name(from) => {
                            let found = find_in(self.b, &source, from, site);
                            resolved(found, from, line)
                        }
                        // A position means a column only when all are known.
                        Side::Ordinal(n) if source.closed() => {
                            match n.checked_sub(1).and_then(|i| source.fields.get(i)) {
                                Some(f) => {
                                    let name = f.name.clone();
                                    let found = find_in(self.b, &source, &name, site);
                                    resolved(found, &name, line)
                                }
                                None => lost(&from.text()),
                            }
                        }
                        Side::Ordinal(_) | Side::Other(_) => lost(&from.text()),
                    };
                    let known = self.b.graph.datasets[target as usize].known.as_ref();
                    let to = match &to {
                        Side::Name(n) => Some(n.clone()),
                        Side::Ordinal(n) => known
                            .and_then(|k| k.get(n.checked_sub(1)?))
                            .map(|n| self.b.graph.nodes[*n as usize].name.clone()),
                        Side::Other(_) => None,
                    };
                    let Some(to) = to else {
                        let mut gap = Gap::new(UnknownReason::NotFollowed, "column mapping", line);
                        gap.candidates = field.origins.into_keys().collect();
                        self.b.gap_into(process, &gap, "", Some(target));
                        continue;
                    };
                    self.fills(process, target, &to, line);
                    self.b.write_field(write(Evidence::Declared), &to, &field);
                }
                self.b.write_rows(write(Evidence::Parsed), &source);
            }
            Mapping::Dynamic(e) => {
                let mut gap = Gap::new(UnknownReason::Dynamic, e, line);
                gap.over(&source);
                self.b.gap(process, &gap, "");
            }
            Mapping::ByName => {
                // Rows are filtered by the query as written; only the
                // pairing of names is assumed.
                self.b.write_rows(write(Evidence::Parsed), &source);
                let mut rel = source;
                rel.rows.clear();
                rel.row_gaps.clear();
                // It writes into this table, and no name says which columns.
                for f in rel.fields.iter().filter(|f| !f.name.is_empty()) {
                    let node = self.b.column(target, &f.name);
                    self.b.column_use(node, process, line, true);
                }
                let rows = self.b.rows(target);
                self.b.column_use(rows, process, line, true);
                self.b.write_by_name(write(Evidence::NameMatch), &rel);
            }
        }
    }
}

/// One end of a mapped pair.
enum Side {
    Name(String),
    /// Counted from 1.
    Ordinal(usize),
    /// A JSON path, or nothing this knows.
    Other(String),
}

impl Side {
    fn of(v: Option<&Value>) -> Self {
        let get = |k: &str| v.and_then(|v| v.get(k));
        if let Setting::Text(name) = setting(get("name")) {
            return Side::Name(name);
        }
        let ordinal = get("ordinal").and_then(|o| {
            o.as_u64()
                .or_else(|| o.as_str().and_then(|s| s.parse().ok()))
        });
        match ordinal {
            Some(n) => Side::Ordinal(usize::try_from(n).unwrap_or(usize::MAX)),
            None => Side::Other(v.map(Value::to_string).unwrap_or_default()),
        }
    }

    fn text(&self) -> String {
        match self {
            Side::Name(s) | Side::Other(s) => s.clone(),
            Side::Ordinal(n) => format!("column {n}"),
        }
    }
}

enum Mapping {
    /// Source and sink of each pair.
    Listed(Vec<(Side, Side)>),
    Dynamic(String),
    ByName,
}

fn mappings(translator: Option<&Value>) -> Mapping {
    let Some(t) = translator else {
        return Mapping::ByName;
    };
    if let Setting::Dynamic(e) = match t {
        Value::Object(m) if m.contains_key("mappings") || m.contains_key("columnMappings") => {
            Setting::Missing
        }
        v => setting(Some(v)),
    } {
        return Mapping::Dynamic(e);
    }
    match t.get("mappings") {
        Some(Value::Array(list)) if !list.is_empty() => {
            return Mapping::Listed(
                list.iter()
                    .map(|m| {
                        let sink = m.get("sink").or_else(|| m.get("destination"));
                        (Side::of(m.get("source")), Side::of(sink))
                    })
                    .collect(),
            );
        }
        Some(v) => {
            if let Setting::Dynamic(e) = setting(Some(v)) {
                return Mapping::Dynamic(e);
            }
        }
        None => {}
    }
    match t.get("columnMappings") {
        // "a: b, c: d"
        Some(Value::String(s)) if s.starts_with('@') => Mapping::Dynamic(s.clone()),
        Some(Value::String(s)) if !s.trim().is_empty() => Mapping::Listed(
            s.split(',')
                .filter_map(|p| p.split_once(':'))
                .map(|(a, b)| (Side::Name(a.trim().into()), Side::Name(b.trim().into())))
                .collect(),
        ),
        Some(Value::Object(m)) => Mapping::Listed(
            m.iter()
                .filter_map(|(a, b)| Some((Side::Name(a.clone()), Side::Name(b.as_str()?.into()))))
                .collect(),
        ),
        _ => Mapping::ByName,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expressions_name_the_columns_they_take() {
        let show = |text: &str| -> Vec<String> {
            taken(text)
                .into_iter()
                .map(|t| {
                    let of = t.activity.unwrap_or_else(|| "item".into());
                    format!("{of}.{}", t.column.unwrap_or_else(|| "*".into()))
                })
                .collect()
        };
        assert_eq!(
            show("@activity('L 1').output.firstRow.Region"),
            ["L 1.Region"]
        );
        assert_eq!(
            show("x=@{activity('L').output?.value[0]?['Net Amount']} @{item().Id}"),
            ["L.Net Amount", "item.Id"]
        );
        assert_eq!(
            show("@first(activity('L').output.value).Region"),
            ["L.Region"]
        );
        assert_eq!(show("@activity('L').output.value"), ["L.*"]);
        for odd in [
            "@activity(",
            "@activity('",
            "@activity('x'",
            "@item().",
            "@item()[",
        ] {
            taken(odd);
        }
        assert!(show("@activity('L').output.rowsCopied").is_empty());
    }
}
