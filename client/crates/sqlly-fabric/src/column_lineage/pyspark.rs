//! Column lineage from notebooks: Spark SQL cells, `spark.sql(...)`, and the
//! common DataFrame calls when their names are written out.
//!
//! Nothing here runs Python. A value is followed only while it is one of the
//! shapes below; anything else is opaque, and a write that depends on an
//! opaque value is reported as not followed.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde_json::Value;

use super::graph::{
    Builder, Callee, DatasetId, DatasetKind, Evidence, NodeId, Place, Process, ProcessId,
    ProcessKind, Site, UnknownReason, Usage, Written, glob, shorten,
};
use super::hide::Pivot;
use super::lit::Lit;
use super::mentions::{Extent, Spans};
use super::pyast::{Comp, FPart, Py, Stmt, parse};
use super::relation::{Field, Gap, Relation, Write, add_origin, either};
use super::scope::{Lookup, Scope, Source, UseSite, find_in, resolved, star, whole};
use super::sql::{
    Routines, SqlFlavor, SqlHome, SqlReader, Target, is_aggregate, may_move, over_named,
};
use crate::definition::DecodedDefinition;
use crate::model::{ItemType, ResourceKey};

/// Function calls followed into each other.
const MAX_CALLS: usize = 8;
/// Items of a literal list a `for` loop is unrolled over.
const MAX_LOOP: usize = 200;
/// Rounds of a loop read before giving up on its values settling.
const MAX_ROUNDS: usize = 4;
/// Values one comprehension may give before it counts as not known.
const MAX_VALUES: usize = 2_000;
/// Names and SQL texts held in variables whose place is kept.
const MAX_LITERALS: usize = 2_000;

/// `Tables/orders` and `Tables/sales/orders` as `(schema, table)`; also with
/// a leading slash, a mount prefix or a trailing slash. `None` for `Files/`.
pub fn table_path(path: &str) -> Option<(String, String)> {
    let path = path.trim().trim_end_matches('/');
    let at = path
        .to_ascii_lowercase()
        .rfind("tables/")
        .filter(|i| *i == 0 || path.as_bytes()[i - 1] == b'/')?;
    let rest: Vec<&str> = path[at + "tables/".len()..]
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let plain = |s: &&str| !s.contains(WILD);
    if !rest.iter().all(plain) {
        return None;
    }
    match rest.as_slice() {
        // The schema's folder, with every table in it.
        [schema] if schema.eq_ignore_ascii_case("dbo") => None,
        [table] => Some(("dbo".into(), (*table).into())),
        [schema, table] => Some(((*schema).into(), (*table).into())),
        _ => None,
    }
}

/// What Spark and Python read as a pattern in a path.
pub const WILD: [char; 4] = ['*', '{', '?', '['];

/// The parts of a path below `Tables/` when they do not name one table: a
/// pattern, all of `Tables`, or something inside a table's folder. Lowercase.
pub fn wild_path(path: &str) -> Option<Vec<String>> {
    let path = path.trim().trim_end_matches('/').to_lowercase();
    let at = path
        .rfind("tables/")
        .filter(|i| *i == 0 || path.as_bytes()[i - 1] == b'/')
        .map(|i| i + "tables/".len())
        .or_else(|| (path == "tables" || path.ends_with("/tables")).then_some(path.len()));
    match at {
        Some(at) => (table_path(&path).is_none()).then(|| {
            path[at..]
                .split('/')
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        }),
        // `/lakehouse/default/*/orders`
        None => (path.contains(WILD)
            && !path.contains("files/")
            && path.split('/').any(|s| glob(s, "tables")))
        .then(Vec::new),
    }
}

/// Calls on `spark.catalog` that leave tables and names as they are.
const CATALOG_CALLS: &[&str] = &[
    "cacheTable",
    "clearCache",
    "currentCatalog",
    "currentDatabase",
    "databaseExists",
    "dropGlobalTempView",
    "dropTempView",
    "functionExists",
    "getDatabase",
    "getFunction",
    "getTable",
    "isCached",
    "listCatalogs",
    "listColumns",
    "listDatabases",
    "listFunctions",
    "listTables",
    "recoverPartitions",
    "refreshByPath",
    "refreshTable",
    "registerFunction",
    "tableExists",
    "uncacheTable",
];

/// Modules whose names are known not to be anyone's tables.
const LIBRARIES: &[&str] = &[
    "collections",
    "contextlib",
    "dataclasses",
    "datetime",
    "delta",
    "decimal",
    "enum",
    "functools",
    "itertools",
    "json",
    "math",
    "matplotlib",
    "mssparkutils",
    "notebookutils",
    "numpy",
    "os",
    "pandas",
    "pathlib",
    "polars",
    "pyspark",
    "re",
    "sempy",
    "time",
    "typing",
];

// ---- notebook files ------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lang {
    Python,
    SparkSql,
    Tsql,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Cell {
    lang: Lang,
    text: String,
    /// Line of the first line of `text` in the file.
    line: u32,
    parameters: bool,
    /// Where the cell stands in a file whose lines are not the cell's lines.
    fixed: Option<Extent>,
    /// `%%tsql -artifact NAME`
    artifact: Option<String>,
}

#[derive(Clone, Debug, Default)]
struct Notebook {
    cells: Vec<Cell>,
    meta: Value,
    /// The default lakehouse a `%%configure` cell sets.
    configured: Option<Value>,
}

impl Notebook {
    fn keep(&mut self, cell: Cell) {
        let body = cell.text.trim_start();
        if let Some(rest) = body.strip_prefix("%%configure") {
            let json = rest.split_once('\n').map_or("", |(_, b)| b);
            if let Ok(v) = serde_json::from_str::<Value>(json)
                && let Some(lakehouse) = v.get("defaultLakehouse")
            {
                self.configured = Some(lakehouse.clone());
            }
        }
        self.cells.extend(unmagic(cell));
    }
}

fn lang_of(raw: &str) -> Lang {
    match raw.trim().to_lowercase().as_str() {
        "python" | "pyspark" | "synapse_pyspark" | "jupyter_python" | "jupyter" => Lang::Python,
        "sparksql" | "sql" => Lang::SparkSql,
        "tsql" | "sqldatawarehouse" => Lang::Tsql,
        _ => Lang::Other,
    }
}

/// Takes a leading `%%magic` off a cell.
fn unmagic(mut cell: Cell) -> Option<Cell> {
    let trimmed = cell.text.trim_start_matches([' ', '\n', '\r', '\t']);
    let skipped = cell.text.len() - trimmed.len();
    cell.line += cell.text[..skipped].matches('\n').count() as u32;
    cell.text = trimmed.to_string();
    let Some(rest) = cell.text.strip_prefix("%%") else {
        return Some(cell);
    };
    let (head, body) = rest.split_once('\n').unwrap_or((rest, ""));
    let word = head.split_whitespace().next().unwrap_or("").to_lowercase();
    cell.lang = match word.as_str() {
        "sql" | "sparksql" => Lang::SparkSql,
        "pyspark" | "python" => Lang::Python,
        "tsql" => Lang::Tsql,
        "spark" | "sparkr" | "scala" | "csharp" | "r" => Lang::Other,
        // %%configure, %%sh, %%html: not code that moves columns.
        _ => return None,
    };
    let mut words = head.split_whitespace();
    if words.any(|w| w == "-artifact") {
        cell.artifact = words
            .next()
            .map(|w| w.trim_matches(['"', '\'']).to_string());
    }
    cell.line += 1;
    cell.text = body.to_string();
    Some(cell)
}

/// Fabric's Git format: `# CELL ***` banners, `# META` JSON, `# MAGIC` lines
/// for cells in another language. `--` starts the comment in `.sql` files.
fn git_notebook(path: &str, text: &str) -> Notebook {
    let sql = path.ends_with(".sql");
    let scala = path.ends_with(".scala");
    let mark = if sql {
        "--"
    } else if scala {
        "//"
    } else {
        "#"
    };
    let mut nb = Notebook::default();
    let mut metas: Vec<String> = Vec::new();
    let mut in_meta = false;
    // (first line, text, parameters)
    let mut cell: Option<(u32, String, bool)> = None;
    let mut cells: Vec<(u32, String, bool)> = Vec::new();
    let banner = |line: &str, word: &str| {
        line.strip_prefix(mark)
            .map(str::trim_start)
            .and_then(|l| l.strip_prefix(word))
            .is_some_and(|l| l.trim_start().starts_with("****"))
    };
    for (i, line) in text.lines().enumerate() {
        let line = line.trim_end_matches('\r');
        let n = i as u32 + 1;
        let starts = [("CELL", false), ("PARAMETERS CELL", true)]
            .into_iter()
            .find(|(w, _)| banner(line, w));
        if starts.is_some() || banner(line, "METADATA") || banner(line, "MARKDOWN") {
            if let Some(done) = cell.take() {
                cells.push(done);
            }
            in_meta = banner(line, "METADATA");
            if in_meta {
                metas.push(String::new());
            }
            cell = starts.map(|(_, p)| (n + 1, String::new(), p));
            continue;
        }
        if in_meta {
            if let Some(rest) = line
                .strip_prefix(mark)
                .map(str::trim_start)
                .and_then(|l| l.strip_prefix("META"))
                && let Some(m) = metas.last_mut()
            {
                m.push_str(rest);
                m.push('\n');
            }
            continue;
        }
        let Some((_, body, _)) = &mut cell else {
            continue;
        };
        let magic_line = line
            .strip_prefix(mark)
            .map(str::trim_start)
            .and_then(|l| l.strip_prefix("MAGIC"))
            .map(|l| l.strip_prefix(' ').unwrap_or(l));
        body.push_str(magic_line.unwrap_or(line));
        body.push('\n');
    }
    if let Some(done) = cell.take() {
        cells.push(done);
    }
    if cells.is_empty() && metas.is_empty() {
        // Plain code saved under the name of a notebook.
        cells.push((1, text.to_string(), false));
    }
    let parsed: Vec<Value> = metas
        .iter()
        .map(|m| serde_json::from_str(m).unwrap_or(Value::Null))
        .collect();
    nb.meta = parsed.first().cloned().unwrap_or(Value::Null);
    let default = nb
        .meta
        .pointer("/kernel_info/name")
        .and_then(Value::as_str)
        .map(lang_of)
        .filter(|l| *l != Lang::Other);
    let by_file = if sql {
        match default {
            Some(Lang::Tsql) => Lang::Tsql,
            _ => Lang::SparkSql,
        }
    } else if path.ends_with(".py") {
        Lang::Python
    } else {
        Lang::Other
    };
    for (line, text, parameters) in cells {
        let cell = Cell {
            lang: by_file,
            text,
            line,
            parameters,
            fixed: None,
            artifact: None,
        };
        nb.keep(cell);
    }
    nb
}

fn ipynb(text: &str) -> Option<Notebook> {
    let v = serde_json::from_str::<Value>(text).ok()?;
    let meta = v.get("metadata").cloned().unwrap_or(Value::Null);
    let lang = [
        "/language_info/name",
        "/kernel_info/name",
        "/kernelspec/name",
    ]
    .iter()
    .filter_map(|p| meta.pointer(p).and_then(Value::as_str))
    .map(lang_of)
    .find(|l| *l != Lang::Other)
    .unwrap_or(Lang::Python);
    let mut nb = Notebook {
        meta,
        ..Notebook::default()
    };
    let spans = Spans::of(text);
    let starts: Vec<u32> = text.match_indices('\n').map(|(i, _)| i as u32).collect();
    let line_of = |at: u32| starts.partition_point(|s| *s < at) as u32 + 1;
    for (n, c) in v
        .get("cells")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
    {
        if c.get("cell_type").and_then(Value::as_str) != Some("code") {
            continue;
        }
        let text = match c.get("source") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(list)) => list.iter().filter_map(Value::as_str).collect(),
            _ => continue,
        };
        let own = c
            .pointer("/metadata/microsoft/language")
            .and_then(Value::as_str)
            .map(lang_of);
        let parameters = c
            .pointer("/metadata/tags")
            .and_then(Value::as_array)
            .is_some_and(|t| t.iter().any(|t| t == "parameters"));
        // Written out as editors do, each line of code is a line of the
        // file. Anywhere else, lines count from the start of the cell.
        let at = |p: String| spans.get(&p).map(|r| line_of(r.start));
        let count = c.get("source").and_then(Value::as_array).map(Vec::len);
        let first = at(format!("/cells/{n}/source/0"));
        let in_file = first.filter(|first| {
            count.is_some_and(|k| {
                (k == 1 || at(format!("/cells/{n}/source/1")) == Some(first + 1))
                    && at(format!("/cells/{n}/source/{}", k.max(1) - 1))
                        == Some(first + k.max(1) as u32 - 1)
                    && text.matches('\n').count() < k.max(1)
            })
        });
        let fixed = match in_file {
            Some(_) => None,
            None => spans.get(&format!("/cells/{n}/source")).map(|r| Extent {
                from: r.start,
                to: r.end,
                exact: false,
            }),
        };
        nb.keep(Cell {
            lang: own.unwrap_or(lang),
            text,
            line: in_file.unwrap_or(1),
            parameters,
            fixed,
            artifact: None,
        });
    }
    Some(nb)
}

/// The notebook in a definition; `None` when there is none that can be read.
fn notebook_of(def: &DecodedDefinition) -> Option<(String, Notebook)> {
    def.parts.iter().find_map(|p| {
        let text = p.text.as_deref()?;
        let name = p.path.rsplit('/').next().unwrap_or(&p.path);
        if name.ends_with(".ipynb") {
            Some((p.path.clone(), ipynb(text)?))
        } else if name.starts_with("notebook-content.") {
            Some((p.path.clone(), git_notebook(&p.path, text)))
        } else {
            None
        }
    })
}

/// A notebook states its default lakehouse by ID and by name. In a Git
/// folder the ID is not one of the items read, but the name is, so the pair
/// lets the ID be used wherever else it appears.
pub fn learn_item_ids(b: &mut Builder, key: &ResourceKey, def: &DecodedDefinition) {
    if b.item_type(key) != Some(&ItemType::Notebook) {
        return;
    }
    let Some((_, nb)) = notebook_of(def) else {
        return;
    };
    let get = |p: &str| nb.meta.pointer(p).and_then(Value::as_str);
    if let (Some(id), Some(name)) = (
        get("/dependencies/lakehouse/default_lakehouse"),
        get("/dependencies/lakehouse/default_lakehouse_name"),
    ) && b.item_by_id(id).is_none()
        && let Some(found) = b.item_by_name_and_type(&key.workspace_id, name, &ItemType::Lakehouse)
    {
        b.alias_item(id, &found);
    }
}

pub fn read_item(b: &mut Builder, key: &ResourceKey, def: &DecodedDefinition, routines: &Routines) {
    if b.item_type(key) == Some(&ItemType::SparkJobDefinition) {
        read_spark_job(b, key, def, routines);
        return;
    }
    let Some((path, nb)) = notebook_of(def) else {
        // Nothing in it is a notebook this can read.
        let process = b.process(Process {
            item: Some(key.clone()),
            kind: ProcessKind::Notebook,
            name: "notebook content".into(),
            path: def
                .parts
                .iter()
                .find(|p| p.path != ".platform" && p.text.is_some())
                .map(|p| p.path.clone())
                .unwrap_or_default(),
            line: 1,
            defines: None,
        });
        let text: String = def
            .parts
            .iter()
            .filter(|p| p.path != ".platform")
            .filter_map(|p| p.text.as_deref())
            .collect();
        let gap = Gap::new(UnknownReason::NotParsed, "notebook content", 1);
        if let Some(at) = b.gap(process, &gap, &text) {
            b.cover_item(key, at);
        }
        return;
    };
    let get = |p: &str| nb.meta.pointer(p).and_then(Value::as_str);
    let lakehouse = get("/dependencies/lakehouse/default_lakehouse")
        .and_then(|id| b.item_by_id(id))
        .or_else(|| {
            let name = get("/dependencies/lakehouse/default_lakehouse_name")?;
            b.store_by_name(&key.workspace_id, name)
        });
    let lakehouse = match &nb.configured {
        // `{"parameterName": …}` is only known when it runs.
        Some(set) => ["/id", "/name"]
            .iter()
            .filter_map(|p| set.pointer(p).and_then(Value::as_str))
            .find_map(|n| {
                b.item_by_id(n)
                    .or_else(|| b.store_by_name(&key.workspace_id, n))
            }),
        None => lakehouse,
    };
    let warehouse =
        get("/dependencies/warehouse/default_warehouse").and_then(|id| b.item_by_id(id));
    let home = SqlHome::new(SqlFlavor::Spark, key.workspace_id.clone(), lakehouse);
    let mut shared = Shared::default();
    let mut locals = HashMap::new();
    let mut home_now = home;
    // Where `USE` left the T-SQL cells, if one had it.
    let mut tsql_now: Option<SqlHome> = None;
    let mut last_python = None;
    for (i, cell) in nb.cells.iter().enumerate() {
        if cell.text.trim().is_empty() {
            continue;
        }
        let process = b.process(Process {
            item: Some(key.clone()),
            kind: ProcessKind::Notebook,
            name: format!("cell {}", i + 1),
            path: path.clone(),
            line: cell.line,
            defines: None,
        });
        b.extent = cell.fixed;
        match cell.lang {
            Lang::Python => {
                let mut sql = SqlReader::new(b, home_now.clone(), process, routines);
                sql.locals = locals;
                sql.line_base = cell.line.saturating_sub(1);
                let mut reader = Reader {
                    sql,
                    env: shared.env,
                    calls: 0,
                    loops: 0,
                    changed: false,
                    called: shared.called,
                    classes: shared.classes,
                    subject: String::new(),
                    line: cell.line,
                    fixed: cell.fixed,
                    globals: BTreeSet::new(),
                };
                reader.cell(cell);
                shared = Shared {
                    env: reader.env,
                    called: reader.called,
                    classes: reader.classes,
                };
                last_python = Some(process);
                locals = reader.sql.locals;
                home_now = reader.sql.home;
            }
            Lang::SparkSql => {
                let mut sql = SqlReader::new(b, home_now.clone(), process, routines);
                sql.locals = locals;
                sql.line_base = cell.line.saturating_sub(1);
                sql.read_spark(&cell.text);
                locals = sql.locals;
                home_now = sql.home;
            }
            Lang::Tsql => {
                let store = match &cell.artifact {
                    Some(name) => b
                        .item_by_id(name)
                        .or_else(|| b.store_by_name(&key.workspace_id, name)),
                    None => warehouse.clone().or_else(|| home_now.store.clone()),
                };
                let mut tsql = SqlHome::new(SqlFlavor::Tsql, key.workspace_id.clone(), store);
                if cell.artifact.is_none()
                    && let Some(now) = &tsql_now
                {
                    // Nobody says whether the cells share a connection.
                    tsql.merge(now);
                }
                let mut sql = SqlReader::new(b, tsql, process, routines);
                sql.line_base = cell.line.saturating_sub(1);
                sql.read_tsql(&cell.text);
                if cell.artifact.is_none() && sql.home.moved {
                    tsql_now = Some(sql.home);
                }
            }
            Lang::Other => {
                let mut gap = Gap::new(UnknownReason::NotFollowed, cell.text.clone(), cell.line);
                // Scala and R cells see the same temporary views.
                over_named(&mut gap, &locals, &cell.text);
                b.gap(process, &gap, &cell.text);
            }
        }
        b.extent = None;
    }
    if let Some(process) = last_python {
        not_called(b, process, &shared, &locals);
    }
}

/// Names, temporary tables and the current database.
type Kept = (Env, HashMap<String, Relation>, SqlHome);

/// What one cell leaves for the next.
#[derive(Default)]
struct Shared {
    env: Env,
    called: BTreeSet<u32>,
    /// Lines and text of the classes, whose code is not followed.
    classes: Vec<(u32, String)>,
}

/// Functions this code defines and does not call. Another notebook that runs
/// this one can, so what they name is not lost.
fn not_called(
    b: &mut Builder,
    process: ProcessId,
    shared: &Shared,
    locals: &HashMap<String, Relation>,
) {
    let env = &shared.env;
    let gap_of = |text: &str, line: u32| {
        let first = text.lines().next().unwrap_or("");
        let mut gap = Gap::new(UnknownReason::NotFollowed, first, line);
        for v in captured(env, text) {
            handed(&v, &mut gap);
        }
        over_named(&mut gap, locals, text);
        gap
    };
    // A class can use what is only filled in after it.
    for (line, text) in &shared.classes {
        let gap = gap_of(text, *line);
        if !gap.candidates.is_empty() || !gap.tables.is_empty() {
            b.gap(process, &gap, text);
        }
    }
    for v in env.values() {
        if let Val::Def(def) = v
            && !shared.called.contains(&def.line)
        {
            let gap = gap_of(&def.text, def.line);
            let lines = def.text.matches('\n').count() as u32;
            b.extent = def
                .place
                .or_else(|| b.piece(process, def.line, def.line + lines));
            b.gap(process, &gap, &def.text);
            b.extent = None;
        }
    }
}

fn read_spark_job(
    b: &mut Builder,
    key: &ResourceKey,
    def: &DecodedDefinition,
    routines: &Routines,
) {
    let settings: Value = def
        .parts
        .iter()
        .find(|p| p.path.ends_with("SparkJobDefinitionV1.json"))
        .and_then(|p| p.text.as_deref())
        .and_then(|t| serde_json::from_str(t).ok())
        .unwrap_or(Value::Null);
    let store = settings
        .get("defaultLakehouseArtifactId")
        .and_then(Value::as_str)
        .and_then(|id| b.item_by_id(id));
    for part in &def.parts {
        let Some(text) = part.text.as_deref().filter(|_| part.path.ends_with(".py")) else {
            continue;
        };
        let process = b.process(Process {
            item: Some(key.clone()),
            kind: ProcessKind::Notebook,
            name: part.path.clone(),
            path: part.path.clone(),
            line: 1,
            defines: None,
        });
        let home = SqlHome::new(SqlFlavor::Spark, key.workspace_id.clone(), store.clone());
        let mut reader = Reader {
            sql: SqlReader::new(b, home, process, routines),
            env: Env::default(),
            calls: 0,
            loops: 0,
            changed: false,
            called: BTreeSet::new(),
            classes: Vec::new(),
            subject: String::new(),
            line: 1,
            fixed: None,
            globals: BTreeSet::new(),
        };
        reader.cell(&Cell {
            lang: Lang::Python,
            text: text.to_string(),
            line: 1,
            parameters: false,
            fixed: None,
            artifact: None,
        });
        reader.sql.b.extent = None;
        let (shared, locals) = (
            Shared {
                env: reader.env,
                called: reader.called,
                classes: reader.classes,
            },
            reader.sql.locals,
        );
        not_called(b, process, &shared, &locals);
    }
    // A compiled job, or a script kept somewhere else.
    let main = settings.get("executableFile").and_then(Value::as_str);
    let file = |path: &str| path.rsplit(['/', '\\']).next().map(str::to_lowercase);
    if let Some(main) = main.filter(|m| !m.trim().is_empty())
        && !def
            .parts
            .iter()
            .any(|p| p.path.ends_with(".py") && p.text.is_some() && file(&p.path) == file(main))
    {
        let process = b.process(Process {
            item: Some(key.clone()),
            kind: ProcessKind::Notebook,
            name: main.to_string(),
            path: "SparkJobDefinitionV1.json".into(),
            line: 1,
            defines: None,
        });
        b.gap(
            process,
            &Gap::new(UnknownReason::NotFollowed, main, 1),
            main,
        );
    }
}

/// What a path without an address starts from.
enum Root {
    /// The lakehouse the code is attached to.
    Own,
    /// Something mounted there.
    Mount(String),
    /// The folder the code happens to be in.
    Relative,
}

fn root(path: &str) -> Root {
    let trimmed = path.trim();
    let bare = trimmed
        .strip_prefix("file:")
        .unwrap_or(trimmed)
        .trim_start_matches("./");
    let lower = bare.to_lowercase();
    let lower = lower.trim_start_matches('/');
    let lower = lower.strip_prefix("lakehouse/default").unwrap_or(lower);
    let lower = lower.trim_start_matches('/');
    if lower.is_empty() || lower.starts_with("tables") || lower.starts_with("files") {
        return Root::Own;
    }
    let below = ["/tables", "/files"]
        .iter()
        .filter_map(|w| lower.rfind(w))
        .max();
    match below {
        Some(at) => Root::Mount(lower[..at].to_string()),
        // `orders` after `os.chdir`; `orders.csv` is a file of its own.
        None if !bare.starts_with('/') && !lower.rsplit('/').next().unwrap_or("").contains('.')
            || lower.contains(WILD) =>
        {
            Root::Relative
        }
        None => Root::Own,
    }
}

impl SqlReader<'_> {
    /// The table or file a path leads to. When it is not one, the reason is
    /// recorded and returned.
    pub fn path_to(&mut self, path: &str, line: u32) -> Result<DatasetId, Gap> {
        let outside = |b: &mut Builder| {
            Ok(b.dataset(
                Place::External(path.to_string()),
                "",
                path.rsplit('/').find(|s| !s.is_empty()).unwrap_or(path),
                DatasetKind::File,
            ))
        };
        let store = if let Some(rest) = path.strip_prefix("abfss://") {
            let onelake = rest.split_once('@').filter(|(_, r)| {
                r.to_lowercase()
                    .starts_with("onelake.dfs.fabric.microsoft.com/")
            });
            let Some((ws, rest)) = onelake else {
                return outside(self.b);
            };
            let item = rest.split('/').nth(1).unwrap_or("");
            match super::openlineage::onelake_item(self.b, ws, item) {
                Some(k) => Place::Item(k),
                None => Place::External(format!("{ws}/{item}")),
            }
        } else if path.contains("://") {
            return outside(self.b);
        } else {
            match (root(path), &self.home.own) {
                (Root::Own, Some(store)) => Place::Item(store.clone()),
                // `/m/Tables/orders`: which item is mounted there is not
                // followed.
                (Root::Mount(at), _) => Place::External(at),
                _ => {
                    let gap = Gap::new(UnknownReason::OutsideSource, path, line);
                    let at = self.b.gap(self.process, &gap, path);
                    if let (Some(at), Some(parts)) = (at, wild_path(path)) {
                        self.b.wild(at, None, parts);
                    }
                    return Err(gap);
                }
            }
        };
        let named = table_path(path);
        // `Tables/sales`, where `sales` is a schema.
        let folder = named.as_ref().map(|(_, name)| name.clone()).filter(|n| {
            path.trim_end_matches('/')
                .rsplit('/')
                .nth(1)
                .is_some_and(|p| p.eq_ignore_ascii_case("tables"))
                && matches!(&store, Place::Item(k) if self.b.has_schema(k, n))
        });
        if let Some((schema, table)) = named.filter(|_| folder.is_none()) {
            let id = self.b.dataset(store, &schema, &table, DatasetKind::Table);
            if !path.contains("://") {
                self.b.bare(self.process, id, line);
            }
            return Ok(id);
        }
        if let Some(parts) = folder
            .map(|n| vec![n.to_lowercase()])
            .or_else(|| wild_path(path))
        {
            // It could be any table here.
            let gap = Gap::new(UnknownReason::Ambiguous, path, line);
            if let Some(at) = self.b.gap(self.process, &gap, path) {
                self.b.wild(at, Some(store), parts);
            }
            return Err(gap);
        }
        let lower = path.to_ascii_lowercase();
        let file = lower.rfind("files/").map_or(path, |i| &path[i..]);
        Ok(self
            .b
            .dataset(store, "", file.trim_end_matches('/'), DatasetKind::File))
    }
}

// ---- values --------------------------------------------------------------

/// A column expression not yet tied to a DataFrame.
#[derive(Clone, Debug, Default, PartialEq)]
struct Col {
    /// The output name, when Spark's own naming is known.
    name: String,
    parts: Vec<(Part, Usage)>,
    /// `lit(...)`, `current_date()`: no column at all, by design.
    text: String,
}

#[derive(Clone, Debug, PartialEq)]
enum Part {
    /// Looked up when the expression is used.
    Name(Lit),
    /// `df.a`, looked up when it was written.
    Bound(Field),
    Sql(Lit),
    Gap(String),
    /// One of the frame's columns, picked by a name that is not known here.
    Any(String),
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Frame {
    rel: Relation,
    /// The aliased sides, for `"s.id"`.
    sides: Vec<(String, Relation)>,
}

#[derive(Clone, Debug, PartialEq)]
struct Def {
    params: Vec<(String, Option<Py>)>,
    body: Vec<Stmt>,
    /// The source, for what is said when it is not followed.
    text: String,
    line: u32,
    /// What its lines count from.
    base: u32,
    /// Where a lambda stands, or a function in a file without real lines.
    place: Option<Extent>,
    lambda: bool,
}

/// Rows brought into Python: a pandas or Polars frame, a list of rows, one
/// row, an RDD.
#[derive(Clone, Debug, Default, PartialEq)]
struct Pulled {
    rel: Relation,
    /// Lowercase names the code gave columns itself.
    own: BTreeSet<String>,
    /// Nothing has been read yet and no column was picked.
    lazy: bool,
}

/// How a DataFrame is about to be written.
#[derive(Clone, Debug, Default, PartialEq)]
struct How {
    /// `append`, `overwrite`; empty when not said.
    mode: String,
    /// The write may change the table's columns.
    reshapes: bool,
    path: Option<Val>,
    /// `partitionBy` and the like.
    by: Vec<Lit>,
    replace: Option<Lit>,
    format: String,
}

/// How a run of statements ended.
enum Flow {
    On,
    /// One path returned this; another went on.
    Maybe(Val),
    Done(Val),
}

#[derive(Clone, Debug, PartialEq)]
enum Action {
    Update(Option<Vec<(Lit, Col)>>),
    Insert(Option<Vec<(Lit, Col)>>),
    /// A condition that narrows a clause.
    When(Col),
}

#[derive(Clone, Debug, PartialEq)]
struct DeltaMerge {
    target: DatasetId,
    target_alias: Option<String>,
    source: Frame,
    on: Col,
    actions: Vec<Action>,
    /// New source columns are added to the target.
    evolves: bool,
}

#[derive(Clone, Debug, PartialEq)]
enum Val {
    Frame(Box<Frame>),
    Grouped(Box<Frame>, Vec<Col>),
    Col(Col),
    Str(Lit),
    /// Text built from something not known here.
    Dyn(String),
    List(Vec<Val>),
    Dict(Vec<(Val, Val)>),
    /// `pyspark.sql.functions` and other imported paths.
    Path(String),
    Spark,
    Reader {
        format: String,
        options: Vec<(String, Val)>,
    },
    Writer {
        frame: Box<Frame>,
        /// `writeTo("t")`
        table: Option<Lit>,
        how: Box<How>,
    },
    Rows(Box<Pulled>),
    /// Values taken out of these columns.
    Drawn(Vec<NodeId>),
    /// `notebookutils.data.connect_to_artifact(…)`
    Connection(Option<ResourceKey>),
    Delta {
        id: DatasetId,
        alias: Option<String>,
    },
    Merge(Box<DeltaMerge>),
    Window(Vec<(Part, Usage)>),
    Def(Box<Def>),
    /// A number, a boolean, `None`, the result of an action: carries no
    /// column and is not a gap.
    Plain,
    /// Not followed, and why.
    Opaque(String),
}

type Env = BTreeMap<String, Val>;

struct Reader<'a> {
    sql: SqlReader<'a>,
    env: Env,
    calls: usize,
    /// Loops being read, one inside the other.
    loops: usize,
    /// The last function followed changed a list or dict it was given.
    changed: bool,
    /// First lines of the functions that were followed.
    called: BTreeSet<u32>,
    classes: Vec<(u32, String)>,
    /// The statement being read, for gaps.
    subject: String,
    line: u32,
    /// Where the code stands when its lines are not lines of the file.
    fixed: Option<Extent>,
    /// Names the function being read declared `global`.
    globals: BTreeSet<String>,
}

/// What a loop runs over.
enum Items {
    Known(Vec<Val>),
    /// Any number of these.
    Each(Val),
}

/// How a `pyspark.sql.functions` call treats a plain string argument.
enum Strings {
    /// Every one is a column name.
    Columns,
    /// Only the first is.
    First,
    /// Only the second is.
    Second,
    /// All but the first are.
    Rest,
    /// None is.
    Literals,
}

fn strings_of(name: &str) -> Option<Strings> {
    let lower = name.to_lowercase();
    Some(match lower.as_str() {
        "lit"
        | "current_date"
        | "current_timestamp"
        | "now"
        | "monotonically_increasing_id"
        | "rand"
        | "randn"
        | "uuid"
        | "row_number"
        | "rank"
        | "dense_rank"
        | "percent_rank"
        | "cume_dist"
        | "ntile"
        | "input_file_name"
        | "spark_partition_id"
        | "typedlit"
        | "make_interval" => Strings::Literals,
        "date_trunc" | "format_string" | "locate" => Strings::Second,
        "concat_ws" => Strings::Rest,
        "date_format"
        | "to_date"
        | "to_timestamp"
        | "trunc"
        | "regexp_replace"
        | "regexp_extract"
        | "regexp_extract_all"
        | "substring"
        | "lpad"
        | "rpad"
        | "split"
        | "round"
        | "bround"
        | "date_add"
        | "date_sub"
        | "add_months"
        | "get_json_object"
        | "from_json"
        | "instr"
        | "translate"
        | "repeat"
        | "element_at"
        | "approx_count_distinct"
        | "percentile_approx"
        | "lag"
        | "lead"
        | "nth_value"
        | "unix_timestamp"
        | "to_unix_timestamp"
        | "from_unixtime"
        | "from_utc_timestamp"
        | "to_utc_timestamp"
        | "json_tuple"
        | "sha2"
        | "conv"
        | "format_number"
        | "array_contains"
        | "sort_array"
        | "first"
        | "last"
        | "array_join"
        | "slice"
        | "to_json"
        | "to_csv"
        | "from_csv"
        | "window"
        | "next_day"
        | "substring_index"
        | "decode"
        | "encode"
        | "to_char"
        | "to_number"
        | "overlay"
        | "schema_of_json"
        | "array_remove"
        | "array_position"
        | "nanvl_literal"
        | "rlike"
        | "contains"
        | "startswith"
        | "endswith"
        | "left"
        | "right"
        | "split_part" => Strings::First,
        "upper" | "lower" | "trim" | "ltrim" | "rtrim" | "initcap" | "length" | "reverse"
        | "sum" | "avg" | "mean" | "count" | "countdistinct" | "count_distinct" | "sumdistinct"
        | "sum_distinct" | "max" | "min" | "max_by" | "min_by" | "coalesce" | "concat"
        | "greatest" | "least" | "abs" | "ceil" | "floor" | "sqrt" | "exp" | "log" | "log10"
        | "pow" | "signum" | "year" | "quarter" | "month" | "weekofyear" | "dayofmonth"
        | "dayofweek" | "dayofyear" | "hour" | "minute" | "second" | "last_day" | "datediff"
        | "date_diff" | "months_between" | "struct" | "array" | "create_map"
        | "map_from_arrays" | "hash" | "xxhash64" | "md5" | "sha1" | "crc32" | "base64"
        | "unbase64" | "hex" | "unhex" | "explode" | "explode_outer" | "posexplode"
        | "posexplode_outer" | "size" | "isnull" | "isnan" | "nanvl" | "ifnull" | "nvl"
        | "nvl2" | "nullif" | "collect_list" | "collect_set" | "stddev" | "stddev_pop"
        | "stddev_samp" | "variance" | "var_pop" | "var_samp" | "corr" | "covar_pop"
        | "covar_samp" | "median" | "mode" | "asc" | "desc" | "asc_nulls_first"
        | "asc_nulls_last" | "desc_nulls_first" | "desc_nulls_last" | "first_value"
        | "last_value" | "any_value" | "map_keys" | "map_values" | "array_distinct" | "flatten"
        | "array_max" | "array_min" | "soundex" | "ascii" | "bit_length" | "negative"
        | "count_if" | "bool_and" | "bool_or" | "to_binary" | "make_date" | "to_varchar"
        | "inline" => Strings::Columns,
        _ => return None,
    })
}

const FUNCTIONS: &str = "pyspark.sql.functions";

impl Reader<'_> {
    fn b(&mut self) -> &mut Builder {
        self.sql.b
    }

    fn process(&self) -> ProcessId {
        self.sql.process
    }

    fn site(&self) -> UseSite {
        UseSite {
            process: self.sql.process,
            line: self.line,
            site: Site::Unknown,
            record: true,
        }
    }

    fn note(&mut self, reason: UnknownReason) {
        let subject = self.subject.clone();
        let line = self.line;
        self.sql.note(reason, &subject, &subject, line);
    }

    /// The same, with more code whose names count.
    fn note_with(&mut self, reason: UnknownReason, more: &str) {
        let subject = self.subject.clone();
        let line = self.line;
        self.sql
            .note(reason, &subject, &format!("{subject}\n{more}"), line);
    }

    /// The text behind values that were not followed: SQL built from pieces,
    /// and functions handed over by name.
    fn text_in(&self, args: &[Val]) -> String {
        let mut out = String::new();
        for a in args {
            match a {
                Val::Dyn(s) => out.push_str(s),
                Val::Str(s) => out.push_str(s),
                Val::Def(d) => out.push_str(&d.text),
                Val::List(items) => out.push_str(&self.text_in(items)),
                _ => {}
            }
            out.push('\n');
        }
        out
    }

    fn opaque(&self) -> Val {
        Val::Opaque(shorten(&self.subject))
    }

    fn cell(&mut self, cell: &Cell) {
        // Line magics are not Python.
        let mut text = String::new();
        for (i, line) in cell.text.lines().enumerate() {
            let t = line.trim_start();
            if let Some(rest) = t.strip_prefix("%run") {
                self.at(i as u32 + 1, t);
                let name = rest.split_whitespace().next().unwrap_or("");
                self.run_notebook(name);
                self.run_here(name);
                // It shares its names with this notebook.
                self.note(UnknownReason::NotFollowed);
            }
            if !t.starts_with(['%', '!']) {
                text.push_str(line);
            }
            text.push('\n');
        }
        match parse(&text) {
            Some(body) => {
                self.body(&body);
                if cell.parameters {
                    // A pipeline can replace what a parameters cell sets.
                    for stmt in &body {
                        if let Stmt::Assign { targets, .. } = stmt {
                            for t in targets {
                                if let Py::Name(n) = t {
                                    self.env
                                        .insert(n.to_string(), Val::Dyn(format!("parameter {n}")));
                                }
                            }
                        }
                    }
                }
            }
            None => {
                self.at(1, &text);
                self.note(UnknownReason::NotParsed);
                self.may_have_moved(&text);
            }
        }
    }

    /// Code that is not followed ran: does it say another current database?
    fn may_have_moved(&mut self, text: &str) {
        if may_move(text) {
            self.sql.home.lose();
        }
    }

    /// Another notebook runs with the lakehouse this one has now.
    fn lends(&mut self, name: &str) -> Option<ResourceKey> {
        let name = name.trim().trim_matches(['"', '\'']);
        let ws = self.sql.home.workspace_id.clone();
        let item = self
            .b()
            .item_by_name_and_type(&ws, name, &ItemType::Notebook)?;
        let process = self.process();
        let caller = self.b().graph.processes[process as usize].item.clone()?;
        let home = &self.sql.home;
        let place = home
            .store
            .clone()
            .map(Place::Item)
            .or_else(|| home.outside.clone().map(Place::External));
        self.b().runs(caller, item.clone(), place);
        Some(item)
    }

    /// `%run`: the other notebook runs in this session, with this lakehouse,
    /// and what it does to the current database stays done.
    fn run_here(&mut self, name: &str) {
        let Some(item) = self.lends(name) else {
            return;
        };
        let ws = self.sql.home.workspace_id.clone();
        // The notebooks it runs itself count too.
        let mut seen = BTreeSet::from([item.clone()]);
        let mut next = vec![item];
        while let Some(key) = next.pop() {
            let texts: Vec<std::sync::Arc<str>> = self
                .b()
                .graph
                .texts
                .sources
                .iter()
                .filter(|s| s.item == key)
                .map(|s| s.text.clone())
                .collect();
            for text in texts {
                self.may_have_moved(&text);
                for (at, _) in text.match_indices("%run ") {
                    let name = text[at + 5..]
                        .split(|c: char| c.is_whitespace() || "\"'\\".contains(c))
                        .find(|n| !n.is_empty());
                    let found = name
                        .and_then(|n| self.b().item_by_name_and_type(&ws, n, &ItemType::Notebook));
                    next.extend(found.filter(|k| seen.insert(k.clone())));
                }
            }
        }
    }

    /// Runs statements in order.
    fn body(&mut self, body: &[Stmt]) -> Flow {
        let mut maybe: Option<Val> = None;
        for s in body {
            if self.sql.b.full() {
                self.note(UnknownReason::Limit);
                break;
            }
            match self.stmt(s) {
                Flow::On => {}
                Flow::Maybe(v) => maybe = Some(self.or(maybe, v)),
                Flow::Done(v) => return Flow::Done(self.or(maybe, v)),
            }
        }
        maybe.map_or(Flow::On, Flow::Maybe)
    }

    fn or(&mut self, before: Option<Val>, v: Val) -> Val {
        match before {
            Some(b) => self.either(b, v),
            None => v,
        }
    }

    fn at(&mut self, line: u32, text: &str) {
        self.line = self.sql.line_base + line;
        self.subject = text.to_string();
        let last = self.line + text.matches('\n').count() as u32;
        let process = self.process();
        self.sql.b.extent = self
            .fixed
            .or_else(|| self.sql.b.piece(process, self.line, last));
    }

    /// A name the code makes up itself.
    fn own(&mut self, name: &Lit) {
        let (process, line) = (self.process(), self.line);
        self.naming(name, |r| r.b().saw(process, name, line, Site::Unknown));
    }

    /// The names in a value were used on something that is not known here.
    fn missed(&mut self, v: &Val) {
        let mut found = Vec::new();
        texts_in(v, &mut found);
        let (process, line) = (self.process(), self.line);
        for name in &found {
            self.naming(name, |r| r.b().missed(process, name, line, Site::Unknown));
        }
    }

    /// Runs `f` while `name` is what is looked up.
    fn naming<T>(&mut self, name: &Lit, f: impl FnOnce(&mut Self) -> T) -> T {
        let before = std::mem::replace(&mut self.sql.b.written, Written::name(name));
        let out = f(self);
        self.sql.b.written = before;
        out
    }

    /// The literal, with its place in the file.
    fn placed(&self, lit: &Lit) -> Lit {
        let (base, fixed) = (self.sql.line_base, self.fixed);
        let mut out = lit.clone();
        out.move_bits(|b| {
            b.line += base;
            b.end += base;
            b.fixed = fixed;
        });
        out
    }

    /// Reads SQL text with its own lines where they are known.
    fn sql_text<T>(&mut self, sql: &Lit, read: impl FnOnce(&mut Self) -> T) -> T {
        let (base, extent) = (self.sql.line_base, self.sql.b.extent);
        self.sql.line_base = self.line.saturating_sub(1);
        if let Some(b) = sql.bits().first()
            && b.plain
            && b.fixed.is_none()
        {
            self.sql.line_base = b.line.saturating_sub(1);
            if let Some(e) = &mut self.sql.b.extent {
                e.exact = true;
            }
        }
        let written = Written::sql(sql, self.sql.line_base);
        let before = std::mem::replace(&mut self.sql.b.written, written);
        let out = read(self);
        self.sql.b.written = before;
        self.sql.b.extent = extent;
        self.sql.line_base = base;
        out
    }

    fn stmt(&mut self, s: &Stmt) -> Flow {
        match s {
            Stmt::Expr { value, line, text } => {
                self.at(*line, text);
                let v = self.eval(value);
                self.loose(v);
            }
            Stmt::Assign {
                targets,
                value,
                line,
                text,
            } => {
                self.at(*line, text);
                let v = self.eval(value);
                for t in targets {
                    self.assign(t, v.clone());
                }
            }
            Stmt::Import(names, line) => {
                for (name, path) in names {
                    if name == "*" {
                        // Whatever it holds may replace a name used here.
                        let top = path.split('.').next().unwrap_or("");
                        if !LIBRARIES.contains(&top) {
                            self.at(*line, &format!("from {path} import *"));
                            self.note(UnknownReason::NotFollowed);
                        }
                        self.env.insert(format!("*{path}"), Val::Path(path.clone()));
                    } else {
                        self.env.insert(name.clone(), Val::Path(path.clone()));
                    }
                }
            }
            Stmt::If { body, orelse } => {
                let before = self.kept();
                let a = self.body(body);
                let after = self.kept();
                self.back_to(before);
                let b = self.body(orelse);
                return match (a, b) {
                    (Flow::Done(a), Flow::Done(b)) => {
                        self.join(after);
                        Flow::Done(self.either(a, b))
                    }
                    // What follows runs only where nothing was returned.
                    (Flow::Done(v), other) => match other {
                        Flow::Maybe(w) => Flow::Maybe(self.either(v, w)),
                        _ => Flow::Maybe(v),
                    },
                    (other, Flow::Done(v)) => {
                        self.back_to(after);
                        match other {
                            Flow::Maybe(w) => Flow::Maybe(self.either(w, v)),
                            _ => Flow::Maybe(v),
                        }
                    }
                    (a, b) => {
                        self.join(after);
                        match (a, b) {
                            (Flow::Maybe(a), Flow::Maybe(b)) => Flow::Maybe(self.either(a, b)),
                            (Flow::Maybe(v), _) | (_, Flow::Maybe(v)) => Flow::Maybe(v),
                            _ => Flow::On,
                        }
                    }
                };
            }
            Stmt::For {
                target,
                iter,
                body,
                line,
                text,
            } => {
                self.at(*line, text);
                let over = self.eval(iter);
                match self.items(over) {
                    Items::Known(items) => {
                        let mut maybe = None;
                        for v in items {
                            self.assign(target, v);
                            match self.body(body) {
                                Flow::On => {}
                                Flow::Maybe(v) => maybe = Some(self.or(maybe, v)),
                                Flow::Done(v) => return Flow::Done(self.or(maybe, v)),
                            }
                        }
                        if let Some(v) = maybe {
                            return Flow::Maybe(v);
                        }
                    }
                    Items::Each(v) => {
                        return self.again(Some((target, v)), body);
                    }
                }
            }
            Stmt::While { body } => {
                return self.again(None, body);
            }
            Stmt::Block { body, handlers } => {
                let ran = self.body(body);
                let handled = if handlers.is_empty() {
                    Flow::On
                } else {
                    self.perhaps(handlers)
                };
                return match (ran, handled) {
                    (Flow::Done(a), Flow::Done(b) | Flow::Maybe(b)) => {
                        Flow::Done(self.either(a, b))
                    }
                    (Flow::Maybe(a), Flow::Done(b) | Flow::Maybe(b)) => {
                        Flow::Maybe(self.either(a, b))
                    }
                    (ran, Flow::On) => ran,
                    (Flow::On, Flow::Done(v) | Flow::Maybe(v)) => Flow::Maybe(v),
                };
            }
            Stmt::Def {
                name,
                params,
                body,
                line,
                text,
            } => {
                self.env.insert(
                    name.clone(),
                    Val::Def(Box::new(Def {
                        params: params.clone(),
                        body: body.clone(),
                        text: text.clone(),
                        line: self.sql.line_base + line,
                        base: self.sql.line_base,
                        place: self.fixed,
                        lambda: false,
                    })),
                );
            }
            Stmt::Return { value, line, text } => {
                // A lambda is one expression and stands where it was written.
                if !text.is_empty() {
                    self.at(*line, text);
                }
                return Flow::Done(value.as_ref().map_or(Val::Plain, |v| self.eval(v)));
            }
            Stmt::Global(names) => self.globals.extend(names.iter().cloned()),
            Stmt::Unread { line, text } => {
                self.at(*line, text);
                self.note(UnknownReason::NotFollowed);
                self.may_have_moved(text);
                let used = captured(&self.env, text);
                if used
                    .iter()
                    .any(|v| holds_data(v) || matches!(v, Val::Def(_)))
                {
                    self.unread_call(&used, &[]);
                }
                let mut gap = Gap::new(UnknownReason::NotFollowed, self.subject.clone(), self.line);
                over_named(&mut gap, &self.sql.locals, text);
                if !gap.candidates.is_empty() || !gap.tables.is_empty() {
                    let process = self.process();
                    self.b().gap(process, &gap, text);
                }
                if text.trim_start().starts_with("class") {
                    self.classes.push((self.line, text.clone()));
                }
            }
            Stmt::Pass => {}
        }
        Flow::On
    }

    /// Runs a body that may run any number of times, or not at all.
    fn perhaps(&mut self, body: &[Stmt]) -> Flow {
        let before = self.kept();
        let flow = self.body(body);
        self.join(before);
        match flow {
            Flow::Done(v) => Flow::Maybe(v),
            other => other,
        }
    }

    /// Runs the body of a loop until a further round changes nothing: what
    /// one round leaves behind is what the next one starts with.
    fn again(&mut self, each: Option<(&Py, Val)>, body: &[Stmt]) -> Flow {
        // Loops inside loops are cut short, and that is said.
        let rounds = if self.loops < 2 { MAX_ROUNDS } else { 1 };
        self.loops += 1;
        let mut maybe = None;
        let mut settled = false;
        for _ in 0..rounds {
            let before = self.kept();
            if let Some((target, v)) = &each {
                self.assign(target, v.clone());
            }
            if let Flow::Maybe(v) | Flow::Done(v) = self.body(body) {
                maybe = Some(self.or(maybe, v));
            }
            let same = |now: &Self| {
                before.0.iter().all(|(k, v)| now.env.get(k) == Some(v))
                    && before
                        .1
                        .iter()
                        .all(|(k, v)| now.sql.locals.get(k) == Some(v))
                    && before.2.is_at(&now.sql.home)
            };
            settled = same(self);
            self.join(before.clone());
            settled |= same(self);
            if settled {
                break;
            }
        }
        self.loops -= 1;
        if !settled {
            self.note(UnknownReason::Limit);
        }
        maybe.map_or(Flow::On, Flow::Maybe)
    }

    /// What a path through the code leaves behind.
    fn kept(&self) -> Kept {
        (
            self.env.clone(),
            self.sql.locals.clone(),
            self.sql.home.clone(),
        )
    }

    fn back_to(&mut self, kept: Kept) {
        (self.env, self.sql.locals, self.sql.home) = kept;
    }

    /// Merges what another path left behind.
    fn join(&mut self, other: Kept) {
        self.sql.home.merge(&other.2);
        for (name, v) in other.0 {
            let merged = match self.env.remove(&name) {
                Some(mine) => self.either(mine, v),
                None => v,
            };
            self.env.insert(name, merged);
        }
        let line = self.line;
        for (name, rel) in other.1 {
            let merged = match self.sql.locals.remove(&name) {
                Some(mine) if mine == rel => mine,
                Some(mine) => mine.union_by_position(rel, line),
                None => rel,
            };
            self.sql.locals.insert(name, merged);
        }
    }

    /// A value that is one of two things.
    fn either(&mut self, a: Val, b: Val) -> Val {
        if a == b {
            return a;
        }
        match (a, b) {
            // `df = None` before the loop that fills it.
            (Val::Plain, v @ (Val::Frame(_) | Val::Rows(_) | Val::Delta { .. }))
            | (v @ (Val::Frame(_) | Val::Rows(_) | Val::Delta { .. }), Val::Plain) => v,
            (Val::Frame(a), Val::Frame(b)) => {
                let line = self.line;
                // Same shape on both paths, or it is not known which.
                if a.rel.closed() && b.rel.closed() {
                    let same = a.rel.fields.len() == b.rel.fields.len()
                        && a.rel
                            .fields
                            .iter()
                            .zip(&b.rel.fields)
                            .all(|(x, y)| x.name.eq_ignore_ascii_case(&y.name));
                    if same {
                        return frame(a.rel.union_by_position(b.rel, line));
                    }
                }
                frame(self.one_of(&[&a.rel, &b.rel]))
            }
            (Val::Frame(f), Val::Opaque(_)) | (Val::Opaque(_), Val::Frame(f)) => {
                frame(self.one_of(&[&f.rel]))
            }
            (Val::Rows(a), Val::Rows(b)) => Val::Rows(Box::new(Pulled {
                rel: self.one_of(&[&a.rel, &b.rel]),
                own: a.own.union(&b.own).cloned().collect(),
                lazy: a.lazy || b.lazy,
            })),
            (Val::Rows(p), Val::Frame(f)) | (Val::Frame(f), Val::Rows(p)) => {
                Val::Rows(Box::new(Pulled {
                    rel: self.one_of(&[&p.rel, &f.rel]),
                    ..*p
                }))
            }
            (Val::Rows(p), Val::Opaque(_)) | (Val::Opaque(_), Val::Rows(p)) => {
                Val::Rows(Box::new(Pulled {
                    rel: self.one_of(&[&p.rel]),
                    ..*p
                }))
            }
            (Val::Drawn(mut a), Val::Drawn(b)) => {
                a.extend(b);
                a.sort_unstable();
                a.dedup();
                Val::Drawn(a)
            }
            (Val::Str(a), Val::Str(b)) => Val::Dyn(format!("{a}\n{b}")),
            (Val::Dyn(a), Val::Dyn(b)) if a.lines().any(|l| l == b) => Val::Dyn(a),
            (Val::Dyn(a), Val::Dyn(b)) => Val::Dyn(format!("{a}\n{b}")),
            (Val::Dyn(a), Val::Str(b)) | (Val::Str(b), Val::Dyn(a)) => {
                if a.lines().any(|l| b == *l) {
                    Val::Dyn(a)
                } else {
                    Val::Dyn(format!("{a}\n{b}"))
                }
            }
            _ => self.opaque(),
        }
    }

    /// Rows of one of several sources: which one is not known, so nothing
    /// read from them has a known source, and all of them may be it.
    fn one_of(&self, rels: &[&Relation]) -> Relation {
        let mut gap = Gap::new(
            UnknownReason::NotFollowed,
            shorten(&self.subject),
            self.line,
        );
        let mut out = Relation::default();
        for r in rels {
            gap.over(r);
            out.absorb_rows_from(&r.rows, &r.row_gaps);
        }
        out.opaque = Some(gap);
        out
    }

    /// An expression statement: anything it could not follow is a gap only
    /// if it looks like it writes or reads tables.
    fn loose(&mut self, v: Val) {
        if let Val::Opaque(_) = v {
            let s = &self.subject;
            let telling = [
                "saveAsTable",
                "insertInto",
                ".save(",
                "writeTo",
                ".sql(",
                "toTable",
                "synapsesql",
                "foreachBatch",
                "DeltaTable",
                ".write.",
            ]
            .iter()
            .any(|w| s.contains(w));
            if telling {
                self.note(UnknownReason::NotFollowed);
            }
        }
    }

    fn items(&self, v: Val) -> Items {
        match v {
            Val::List(items) if items.len() <= MAX_LOOP => Items::Known(items),
            Val::Dict(d) if d.len() <= MAX_LOOP => {
                Items::Known(d.into_iter().map(|(k, _)| k).collect())
            }
            Val::Rows(_) | Val::Drawn(_) => Items::Each(v),
            _ => Items::Each(Val::Dyn("loop variable".into())),
        }
    }

    /// `[item for … in … if …]`, run over what is known and read once over
    /// what is not.
    fn comprehension(&mut self, c: &Comp) -> Val {
        let outer = self.env.clone();
        let mut out = Vec::new();
        let sure = self.clause(c, 0, &mut out);
        self.env = outer;
        if sure {
            if c.value.is_none() {
                return Val::List(out);
            }
            return Val::Dict(
                out.as_chunks::<2>()
                    .0
                    .iter()
                    .map(|[k, v]| (k.clone(), v.clone()))
                    .collect(),
            );
        }
        // Any number of them, but all taken from the same place.
        let mut nodes = Vec::new();
        for v in &out {
            match v {
                Val::Drawn(n) => nodes.extend(n),
                Val::Plain => {}
                Val::Rows(_) if out.len() == 1 => return v.clone(),
                _ => return self.opaque(),
            }
        }
        nodes.sort_unstable();
        nodes.dedup();
        Val::Drawn(nodes)
    }

    fn clause(&mut self, c: &Comp, at: usize, out: &mut Vec<Val>) -> bool {
        let Some((target, iter, conds)) = c.clauses.get(at) else {
            let item = self.eval(&c.item);
            out.push(item);
            if let Some(v) = &c.value {
                let v = self.eval(v);
                out.push(v);
            }
            return out.len() <= MAX_VALUES;
        };
        let over = self.eval(iter);
        let (items, mut sure) = match self.items(over) {
            Items::Known(items) => (items, true),
            Items::Each(v) => (vec![v], false),
        };
        for v in items {
            self.assign(target, v);
            for cond in conds {
                self.eval(cond);
                sure = false;
            }
            if out.len() > MAX_VALUES || self.sql.b.full() {
                self.note(UnknownReason::Limit);
                return false;
            }
            sure &= self.clause(c, at + 1, out);
        }
        sure
    }

    fn assign(&mut self, target: &Py, v: Val) {
        match target {
            Py::Name(n) => {
                let name = self.placed(n);
                self.own(&name);
                self.env.insert(n.to_string(), v);
            }
            Py::List(names) => match v {
                Val::List(items) if items.len() == names.len() => {
                    for (n, v) in names.iter().zip(items) {
                        self.assign(n, v);
                    }
                }
                // A row taken apart, or `(index, row)`.
                Val::Dyn(_) | Val::Rows(_) | Val::Drawn(_) => {
                    for n in names {
                        self.assign(n, v.clone());
                    }
                }
                _ => {
                    let v = self.opaque();
                    for n in names {
                        self.assign(n, v.clone());
                    }
                }
            },
            // x[...] = … or x.a = …: the container is no longer known.
            Py::Index(base, _) | Py::Attr(base, _) => {
                if let Py::Name(n) = base.as_ref() {
                    if let Some(Val::Rows(p)) = self.env.get(&**n) {
                        let mut p = p.clone();
                        let name = match target {
                            Py::Attr(_, name) => Some(self.placed(name)),
                            Py::Index(_, ix) => match self.eval(ix) {
                                Val::Str(s) => Some(s),
                                _ => None,
                            },
                            _ => None,
                        };
                        match name {
                            Some(name) => {
                                self.own(&name);
                                p.own.insert(name.to_lowercase());
                                self.env.insert(n.to_string(), Val::Rows(p));
                            }
                            None => {
                                self.eval(target);
                            }
                        }
                        return;
                    }
                    if let (Py::Index(_, ix), Some(Val::List(_) | Val::Dict(_))) =
                        (target, self.env.get(&**n))
                    {
                        self.store(n, ix, v);
                        return;
                    }
                    let old = self.env.get(&**n).cloned();
                    self.put_away(old.iter().chain([&v]).cloned().collect());
                    let spark = matches!(old, None | Some(Val::Spark | Val::Path(_)));
                    if !spark {
                        let v = self.opaque();
                        self.env.insert(n.to_string(), v);
                    }
                } else {
                    if holds_data(&v) && !matches!(self.eval(base), Val::Rows(_)) {
                        self.put_away(vec![v]);
                    }
                    // `pdf.loc[mask, "a"] = …` names a column all the same.
                    self.eval(target);
                }
            }
            _ => {}
        }
    }

    /// Data kept where it is not followed can be used from there unseen.
    fn put_away(&mut self, given: Vec<Val>) {
        if given.iter().any(holds_data) {
            self.unread_call(&given, &[]);
        }
    }

    /// `x[at] = v` for a list or dictionary that is spelled out.
    fn store(&mut self, name: &str, at: &Py, v: Val) {
        let key = self.eval(at);
        let nth = match at {
            Py::Num(n) => n.parse::<usize>().ok(),
            _ => None,
        };
        let now = match (self.env.remove(name), key) {
            (Some(Val::Dict(mut items)), key @ Val::Str(_)) => {
                match items.iter_mut().find(|(k, _)| *k == key) {
                    Some((_, old)) => *old = v,
                    None => items.push((key, v)),
                }
                Val::Dict(items)
            }
            (Some(Val::List(mut items)), _) if nth.is_some_and(|n| n < items.len()) => {
                items[nth.unwrap_or_default()] = v;
                Val::List(items)
            }
            // Any of them may have been replaced.
            (Some(Val::Dict(items)), key) => {
                let mut items: Vec<_> = items
                    .into_iter()
                    .map(|(k, old)| (k, self.either(old, v.clone())))
                    .collect();
                items.push((key, v));
                Val::Dict(items)
            }
            (Some(Val::List(items)), _) => Val::List(
                items
                    .into_iter()
                    .map(|old| self.either(old, v.clone()))
                    .collect(),
            ),
            (Some(other), _) => other,
            (None, _) => return,
        };
        self.env.insert(name.to_string(), now);
    }

    // ---- expressions -----------------------------------------------------

    fn eval(&mut self, e: &Py) -> Val {
        self.b().work(0);
        match e {
            Py::Name(n) => self.name(n),
            Py::Str(s) => Val::Str(self.placed(s)),
            Py::FStr(parts) => {
                let mut out = Lit::default();
                let mut known = true;
                for p in parts {
                    match p {
                        FPart::Text(t) => out.push(&self.placed(t)),
                        FPart::Expr(e) => match self.eval(e) {
                            Val::Str(s) => out.push(&s),
                            _ => {
                                known = false;
                                out.push(&"{…}".into());
                            }
                        },
                    }
                }
                if known {
                    Val::Str(out)
                } else {
                    Val::Dyn(out.to_string())
                }
            }
            Py::Num(_) | Py::Const => Val::Plain,
            Py::List(items) => Val::List(items.iter().map(|i| self.eval(i)).collect()),
            Py::Dict(items) => Val::Dict(
                items
                    .iter()
                    .map(|(k, v)| (self.eval(k), self.eval(v)))
                    .collect(),
            ),
            Py::Bin(op, a, b) => self.binary(op, a, b),
            Py::Unary(e) => match self.eval(e) {
                Val::Col(mut c) => {
                    c.name.clear();
                    Val::Col(raise(c, Usage::Transformation))
                }
                v @ (Val::Plain | Val::Drawn(_) | Val::Rows(_)) => v,
                _ => self.opaque(),
            },
            Py::IfElse(a, cond, b) => {
                self.eval(cond);
                let a = self.eval(a);
                let b = self.eval(b);
                self.either(a, b)
            }
            Py::Star(e) => self.eval(e),
            Py::Index(base, ix) => self.index(base, ix),
            Py::Attr(base, name) => {
                let base = self.eval(base);
                let name = self.placed(name);
                self.attr(base, &name)
            }
            Py::Call(f, args, named) => self.call(f, args, named),
            Py::Walrus(name, value) => {
                let v = self.eval(value);
                self.env.insert(name.to_string(), v.clone());
                v
            }
            Py::Slice(parts) => {
                for p in parts {
                    self.eval(p);
                }
                Val::Plain
            }
            Py::Lambda(params, body, text) => Val::Def(Box::new(Def {
                params: params.clone(),
                body: vec![Stmt::Return {
                    value: Some(body.as_ref().clone()),
                    line: 0,
                    text: String::new(),
                }],
                text: text.clone(),
                line: self.line,
                base: self.sql.line_base,
                place: self.sql.b.extent,
                lambda: true,
            })),
            Py::Comp(c, _) => self.comprehension(c),
            Py::Other(text) => {
                if !text.trim().is_empty() {
                    self.note(UnknownReason::NotParsed);
                }
                self.opaque()
            }
        }
    }

    fn name(&mut self, n: &Lit) -> Val {
        if let Some(v) = self.env.get(&**n).cloned() {
            // A variable is no column or table of that name.
            let n = self.placed(n);
            self.own(&n);
            return v;
        }
        if *n == "spark" || *n == "sqlContext" {
            return Val::Spark;
        }
        // `from pyspark.sql.functions import *`
        let starred = self.env.contains_key("*pyspark.sql.functions");
        if starred && (strings_of(n).is_some() || ["col", "column", "expr", "when"].contains(&&**n))
        {
            return Val::Path(format!("{FUNCTIONS}.{n}"));
        }
        if matches!(&**n, "SparkSession" | "SQLContext" | "HiveContext")
            && self.env.keys().any(|k| k.starts_with("*pyspark"))
        {
            return Val::Path(format!("pyspark.sql.{n}"));
        }
        if *n == "DeltaTable" && self.env.contains_key("*delta.tables") {
            return Val::Path("delta.tables.DeltaTable".into());
        }
        if *n == "Window" && self.env.keys().any(|k| k.starts_with("*pyspark.sql")) {
            return Val::Path("pyspark.sql.Window".into());
        }
        match &**n {
            "mssparkutils" | "notebookutils" | "display" | "print" | "len" | "str" | "int"
            | "float" | "bool" | "range" | "enumerate" | "zip" | "sorted" | "list" | "dict"
            | "set" | "tuple" | "type" | "max" | "min" | "sum" | "map" | "filter" | "any"
            | "all" | "next" | "iter" | "reversed" => Val::Path(n.into()),
            _ => Val::Opaque(n.into()),
        }
    }

    fn binary(&mut self, op: &str, a: &Py, b: &Py) -> Val {
        // Long `+` and `&` chains lean left; walk them without recursing.
        let mut rights = vec![b];
        let mut left = a;
        while let Py::Bin(inner, l, r) = left {
            if inner != op {
                break;
            }
            rights.push(r);
            left = l;
        }
        let mut acc = self.eval(left);
        // Raising is idempotent, and a sum can have thousands of terms.
        let mut raised = false;
        for r in rights.into_iter().rev() {
            let right = self.eval(r);
            acc = match (acc, right) {
                (Val::Str(mut a), Val::Str(b)) if op == "+" => {
                    a.push(&b);
                    Val::Str(a)
                }
                (a @ (Val::Str(_) | Val::Dyn(_)), b @ (Val::Str(_) | Val::Dyn(_))) if op == "+" => {
                    Val::Dyn(said(&a) + &said(&b))
                }
                (Val::List(mut a), Val::List(b)) if op == "+" => {
                    a.extend(b);
                    Val::List(a)
                }
                (Val::Col(a), b) => {
                    let mut c = if raised {
                        a
                    } else {
                        raise(a, Usage::Transformation)
                    };
                    raised = true;
                    c.name.clear();
                    self.merge_arg(&mut c, b);
                    Val::Col(c)
                }
                (a, Val::Col(b)) => {
                    let mut c = raise(b, Usage::Transformation);
                    c.name.clear();
                    self.merge_arg(&mut c, a);
                    Val::Col(c)
                }
                (a @ (Val::Str(_) | Val::Dyn(_)), Val::Drawn(_)) if op == "+" || op == "%" => {
                    Val::Dyn(said(&a))
                }
                (Val::Drawn(mut a), Val::Drawn(b)) => {
                    a.extend(b);
                    Val::Drawn(a)
                }
                (Val::Drawn(a), _) | (_, Val::Drawn(a)) => Val::Drawn(a),
                (Val::Rows(_), _) | (_, Val::Rows(_)) => Val::Drawn(Vec::new()),
                (Val::Plain | Val::Str(_), Val::Plain | Val::Str(_)) => Val::Plain,
                (a @ (Val::Str(_) | Val::Dyn(_)), _) if op == "+" || op == "%" => {
                    Val::Dyn(said(&a))
                }
                _ => self.opaque(),
            };
        }
        acc
    }

    /// An operand or method argument next to a column. Strings are values.
    fn merge_arg(&mut self, c: &mut Col, v: Val) {
        match v {
            Val::Col(o) => c.parts.extend(raise(o, Usage::Transformation).parts),
            Val::Opaque(why) => c.parts.push((Part::Gap(why), Usage::Transformation)),
            Val::List(items) => {
                for v in items {
                    self.merge_arg(c, v);
                }
            }
            _ => {}
        }
    }

    fn one_item(&mut self, items: Vec<Val>) -> Val {
        let mut items = items.into_iter();
        let Some(first) = items.next() else {
            return self.opaque();
        };
        items.fold(first, |a, b| self.either(a, b))
    }

    fn index(&mut self, base: &Py, ix: &Py) -> Val {
        let base = self.eval(base);
        let at = match (ix, &base) {
            (Py::Num(n), _) => n.parse::<usize>().ok(),
            (Py::Unary(n), Val::List(items)) => match &**n {
                Py::Num(n) => n
                    .parse::<usize>()
                    .ok()
                    .and_then(|n| items.len().checked_sub(n)),
                _ => None,
            },
            _ => None,
        };
        let ix = self.eval(ix);
        match (base, ix) {
            (Val::Frame(f), Val::Str(name)) => Val::Col(self.bound(&f, &name)),
            (Val::Frame(f), Val::List(items)) => {
                let cols = items.into_iter().map(|v| self.col_of(v, true)).collect();
                self.select(*f, cols)
            }
            (Val::Frame(f), Val::Col(c)) => self.filter(*f, c),
            (Val::Col(c), _) => {
                let mut c = raise(c, Usage::Transformation);
                c.name.clear();
                Val::Col(c)
            }
            (Val::Dict(items), Val::Str(k)) => items
                .into_iter()
                .fold(None, |found: Option<Val>, (key, v)| match key {
                    Val::Str(s) if s == k => Some(v),
                    // Stored under a name that is not known.
                    Val::Dyn(_) | Val::Opaque(_) => found.or(Some(v)),
                    _ => found,
                })
                .unwrap_or_else(|| self.opaque()),
            (Val::Rows(p), ix) => self.pick(*p, ix),
            (Val::Opaque(_), ix) => {
                self.missed(&ix);
                self.opaque()
            }
            (Val::Drawn(n), _) => Val::Drawn(n),
            (Val::List(mut items), _) if at.is_some_and(|at| at < items.len()) => {
                items.swap_remove(at.unwrap_or_default())
            }
            // One of them; which one is not known.
            (Val::List(items), _) if items.len() <= MAX_LOOP => self.one_item(items),
            (Val::Dict(items), _) if items.len() <= MAX_LOOP => {
                self.one_item(items.into_iter().map(|(_, v)| v).collect())
            }
            (Val::Plain | Val::Dyn(_), _) => Val::Dyn("value read at run time".into()),
            _ => self.opaque(),
        }
    }

    /// `df.a` and `df["a"]`.
    fn bound(&mut self, f: &Frame, name: &Lit) -> Col {
        let field = self.lookup(f, name);
        Col {
            name: name.to_string(),
            parts: vec![(Part::Bound(field), Usage::Identity)],
            text: String::new(),
        }
    }

    fn attr(&mut self, base: Val, name: &Lit) -> Val {
        match base {
            Val::Opaque(_) => {
                self.missed(&Val::Str(name.clone()));
                self.opaque()
            }
            Val::Path(p) => Val::Path(format!("{p}.{name}")),
            Val::Spark => match &**name {
                "read" | "readStream" => Val::Reader {
                    format: String::new(),
                    options: Vec::new(),
                },
                _ => Val::Path(format!("spark.{name}")),
            },
            Val::Frame(f) => match &**name {
                "write" | "writeStream" => Val::Writer {
                    frame: f,
                    table: None,
                    how: Box::new(How {
                        // A stream adds to what is there.
                        mode: if name == "writeStream" { "append" } else { "" }.into(),
                        ..How::default()
                    }),
                },
                "na" => Val::Frame(f),
                "rdd" => self.pull(&f),
                "sparkSession" => Val::Spark,
                // Methods are taken at the call; a bare one is a value here.
                "schema" | "columns" | "dtypes" | "stat" => {
                    Val::Opaque(format!("DataFrame.{name}"))
                }
                _ => Val::Col(self.bound(&f, name)),
            },
            Val::Col(c) => {
                // A struct field: `col("a").b`.
                let mut c = raise(c, Usage::Transformation);
                c.name = name.to_string();
                Val::Col(c)
            }
            Val::Rows(p) => match &**name {
                "loc" | "iloc" | "at" | "iat" | "T" | "values" | "index" | "str" | "dt"
                | "write" => Val::Rows(p),
                "columns" | "dtypes" | "schema" | "shape" | "size" | "empty" | "ndim" | "width"
                | "height" => Val::Dyn(format!("rows.{name}")),
                _ => Val::Drawn(self.taken(&p, name)),
            },
            Val::Drawn(n) => Val::Drawn(n),
            Val::Plain => Val::Plain,
            Val::Dyn(d) => Val::Dyn(d),
            _ => self.opaque(),
        }
    }

    // ---- rows in Python --------------------------------------------------

    /// All of a frame is brought into Python. What is then done with a
    /// column is followed as far as the code names it.
    fn pull(&mut self, f: &Frame) -> Val {
        self.looked_at(&f.rel);
        Val::Rows(Box::new(Pulled {
            rel: f.rel.clone(),
            ..Pulled::default()
        }))
    }

    /// A whole frame is shown or taken: its columns are read, and what could
    /// not be followed on the way is said.
    fn looked_at(&mut self, rel: &Relation) {
        let site = self.site();
        whole(self.b(), rel, site);
        self.say(rel);
    }

    fn say(&mut self, rel: &Relation) {
        let gaps: BTreeSet<Gap> = rel
            .fields
            .iter()
            .flat_map(|f| f.gaps.iter())
            .chain(&rel.row_gaps)
            .chain(&rel.opaque)
            .cloned()
            .collect();
        let process = self.process();
        for gap in &gaps {
            self.b().gap(process, gap, "");
        }
    }

    /// Rows are compared as a whole, so every column decides which ones stay.
    fn as_one(&mut self, rel: &mut Relation) {
        let site = self.site();
        let mut all = whole(self.b(), rel, site);
        self.doubt(&Lit::default(), &all);
        all.gaps.clear();
        rel.influence(&all, Usage::Filter);
    }

    /// Nothing about a frame's columns matters, only that it can be read.
    fn counted(&mut self, rel: &Relation) {
        let mut tables: BTreeSet<DatasetId> = rel.open_tables().collect();
        for n in rel.nodes() {
            tables.insert(self.sql.b.graph.nodes[n as usize].dataset);
        }
        let process = self.process();
        self.b().settled(process, tables);
        self.say(rel);
    }

    /// One column of rows that are in Python, by name. A name the source
    /// does not have was made by the code.
    fn taken(&mut self, p: &Pulled, name: &Lit) -> Vec<NodeId> {
        if p.own.contains(&name.to_lowercase()) {
            self.own(name);
            return Vec::new();
        }
        let (site, line) = (self.site(), self.line);
        let found = self.naming(name, |r| find_in(r.b(), &p.rel, name, site));
        match found {
            Lookup::One(f) => {
                let process = self.process();
                for gap in &f.gaps {
                    self.b().gap(process, gap, name);
                }
                f.origins.into_keys().collect()
            }
            Lookup::Missing | Lookup::Quiet => Vec::new(),
            other => {
                let process = self.process();
                for gap in &resolved(other, name, line).gaps {
                    self.b().gap(process, gap, name);
                }
                Vec::new()
            }
        }
    }

    /// `rows[…]`: a column, some columns, or some of the rows.
    fn pick(&mut self, mut p: Pulled, ix: Val) -> Val {
        match ix {
            Val::Str(name) => Val::Drawn(self.taken(&p, &name)),
            Val::List(items) => {
                let mut named = false;
                for i in items {
                    match i {
                        Val::Str(name) => {
                            self.taken(&p, &name);
                            named = true;
                        }
                        Val::List(more) => {
                            for m in more {
                                if let Val::Str(name) = m {
                                    self.taken(&p, &name);
                                    named = true;
                                }
                            }
                        }
                        Val::Dyn(_) | Val::Opaque(_) => self.unsure_of(&p),
                        _ => {}
                    }
                }
                p.lazy &= !named;
                Val::Rows(Box::new(p))
            }
            Val::Dyn(_) | Val::Opaque(_) => {
                self.unsure_of(&p);
                Val::Rows(Box::new(p))
            }
            _ => Val::Rows(Box::new(p)),
        }
    }

    /// A column of these rows is used, and the code does not say which.
    fn unsure_of(&mut self, p: &Pulled) {
        let gap = self.gap_over(UnknownReason::Dynamic, &p.rel);
        let process = self.process();
        self.b().gap(process, &gap, "");
    }

    fn gap_over(&self, reason: UnknownReason, rel: &Relation) -> Gap {
        let mut gap = Gap::new(reason, shorten(&self.subject), self.line);
        gap.over(rel);
        gap
    }

    /// Functions handed over run on `item`; gives what the last one gives.
    fn run_on(&mut self, args: &[Val], kw: &[(Lit, Val)], item: &Val) -> Option<Val> {
        let defs: Vec<Box<Def>> = args
            .iter()
            .chain(kw.iter().map(|(_, v)| v))
            .filter_map(|v| match v {
                Val::Def(d) => Some(d.clone()),
                _ => None,
            })
            .collect();
        let mut out = None;
        for d in defs {
            let given = vec![item.clone(); d.params.len()];
            out = Some(self.user_function(&d, given, Vec::new()));
        }
        out
    }

    /// Methods of pandas and Polars frames, rows and RDDs. Only those that
    /// take column names have their texts looked up.
    fn rows_method(&mut self, mut p: Pulled, m: &str, args: Vec<Val>, kw: &[(Lit, Val)]) -> Val {
        const BY_NAME: &[&str] = &[
            "select",
            "groupby",
            "group_by",
            "sort_values",
            "sort",
            "set_index",
            "drop",
            "drop_duplicates",
            "unique",
            "pivot",
            "pivot_table",
            "melt",
            "explode",
            "agg",
            "aggregate",
            "astype",
            "cast",
            "fillna",
            "rename",
            "get",
            "get_column",
            "getAs",
            "column",
            "columns",
            "filter",
            "with_columns",
            "to_pandas",
            "to_pyarrow_table",
            "to_arrow",
            "plot",
            "partition_by",
            "sum",
            "mean",
            "value_counts",
            "dropna",
            "drop_nulls",
            "merge",
            "join",
            "assign",
            "nunique",
            "duplicated",
            "corrwith",
        ];
        const KEYS: &[&str] = &[
            "by",
            "on",
            "left_on",
            "right_on",
            "columns",
            "subset",
            "index",
            "values",
            "id_vars",
            "value_vars",
            "keys",
            "x",
            "y",
            "exprs",
            "aggs",
            "partition_by",
            "column",
            "c",
            "hue",
        ];
        let everything = p.lazy
            && (matches!(
                m,
                "collect" | "fetch" | "to_pandas" | "to_arrow" | "to_pyarrow_table"
            ) || m.starts_with("sink_"))
            && !kw.iter().any(|(k, _)| k == "columns");
        if everything {
            let rel = p.rel.clone();
            self.looked_at(&rel);
            p.lazy = false;
        }
        const STAYS: &[&str] = &[
            "to_dict",
            "to_dicts",
            "to_list",
            "to_pylist",
            "to_numpy",
            "to_string",
            "to_datetime",
            "to_series",
            "to_frame",
            "to_pandas",
            "to_arrow",
            "to_polars",
            "to_records",
            "to_timestamp",
            "to_period",
            "to_pyarrow_table",
            "to_dummies",
            "to_html",
            "to_markdown",
            "to_json",
        ];
        let leaves = ["write", "save", "insert", "sink_", "createOrReplace"]
            .iter()
            .any(|w| m.starts_with(w))
            || m.starts_with("to_") && !STAYS.contains(&m);
        if leaves {
            let path = args
                .iter()
                .chain(kw.iter().map(|(_, v)| v))
                .find_map(|v| match v {
                    Val::Str(s) if s.contains("Tables/") => Some(Val::Str(s.clone())),
                    _ => None,
                });
            match path {
                Some(path) => self.write_rows_to(&[path, Val::Rows(Box::new(p.clone()))], &[]),
                None => {
                    let gap = self.gap_over(UnknownReason::NotFollowed, &p.rel);
                    let process = self.process();
                    self.b().gap(process, &gap, "");
                }
            }
        }
        let rows = Val::Rows(Box::new(p.clone()));
        let run = self.run_on(&args, kw, &rows);
        if BY_NAME.contains(&m) {
            let mut others = Vec::new();
            for v in &args {
                if let Val::Rows(o) = v {
                    others.push(o.clone());
                }
            }
            let mut names = Vec::new();
            let mut unsure = false;
            if !matches!(m, "merge") {
                for v in &args {
                    names_in(v, m == "rename" || m == "fillna", &mut names, &mut unsure);
                }
            }
            for (k, v) in kw {
                if KEYS.contains(&k.as_str()) {
                    names_in(v, true, &mut names, &mut unsure);
                } else if matches!(m, "agg" | "aggregate" | "group_by" | "with_columns") {
                    // agg(total=("amount", "sum"))
                    match v {
                        Val::List(pair) => {
                            if let Some(first) = pair.first() {
                                names_in(first, true, &mut names, &mut unsure);
                            }
                        }
                        v => names_in(v, true, &mut names, &mut unsure),
                    }
                }
            }
            // `drop(columns=["a"], errors="ignore")` runs without the column.
            let optional = m == "drop"
                && kw.iter().any(|(k, v)| match v {
                    Val::Str(s) => *k == "errors" && *s == "ignore",
                    _ => false,
                });
            for n in &names {
                if optional {
                    self.own(n);
                    continue;
                }
                self.taken(&p, n);
                for o in &others {
                    self.taken(o, n);
                }
            }
            if unsure {
                self.unsure_of(&p);
            }
            // The other side of a join is not known, and holds the name too.
            if matches!(m, "merge" | "join") && args.iter().any(|v| matches!(v, Val::Opaque(_))) {
                for n in &names {
                    self.missed(&Val::Str(n.clone()));
                }
            }
            if m == "rename" || m == "assign" {
                for v in args.iter().chain(kw.iter().map(|(_, v)| v)) {
                    if let Val::Dict(items) = v {
                        for (_, to) in items {
                            if let Val::Str(to) = to {
                                self.own(to);
                                p.own.insert(to.to_lowercase());
                            }
                        }
                    }
                }
                if m == "assign" {
                    for (k, _) in kw {
                        self.own(k);
                        p.own.insert(k.to_lowercase());
                    }
                }
            }
            for o in others {
                p.rel = p.rel.beside(o.rel);
                p.own.extend(o.own);
            }
            p.lazy &= names.is_empty();
            return Val::Rows(Box::new(p));
        }
        match run {
            Some(_) if m == "sortBy" => rows,
            Some(v) => match v {
                Val::Rows(_) | Val::Drawn(_) | Val::List(_) => v,
                _ => Val::Drawn(p.rel.nodes().collect()),
            },
            None => Val::Rows(Box::new(p)),
        }
    }

    /// A file or table opened by a Python library.
    fn open_rows(&mut self, path: Option<&Val>, kw: &[(Lit, Val)], lazy: bool) -> Val {
        let named = |k: &[&str]| {
            kw.iter()
                .find(|(n, _)| k.contains(&n.as_str()))
                .map(|(_, v)| v)
        };
        let path = path.or_else(|| named(&["path", "source", "table_or_uri", "table_uri", "io"]));
        let place = match path {
            Some(Val::Str(p)) => self.place_path(&p.clone()),
            Some(_) => {
                self.note(UnknownReason::Dynamic);
                None
            }
            None => None,
        };
        let Some(id) = place else {
            return self.opaque();
        };
        let line = self.line;
        let process = self.process();
        self.b().touch(process, id, line);
        let p = Pulled {
            rel: Relation::table(self.sql.b, id),
            own: BTreeSet::new(),
            lazy,
        };
        if let Some(columns) = named(&["columns", "usecols"]).cloned() {
            return match self.pick(p.clone(), columns) {
                v @ Val::Rows(_) => v,
                _ => Val::Rows(Box::new(p)),
            };
        }
        if !lazy {
            self.looked_at(&p.rel);
        }
        Val::Rows(Box::new(p))
    }

    /// T-SQL sent to an item over its own connection.
    fn query_item(&mut self, store: Option<ResourceKey>, m: &str, args: &[Val]) -> Val {
        let Some(Val::Str(sql)) = args.first().cloned() else {
            if !args.is_empty() {
                let text = self.text_in(args);
                self.note_with(UnknownReason::Dynamic, &text);
            }
            return if args.is_empty() {
                Val::Plain
            } else {
                self.opaque()
            };
        };
        let Some(store) = store else {
            self.note_with(UnknownReason::OutsideSource, &sql);
            return self.opaque();
        };
        let mut home = SqlHome::new(SqlFlavor::Tsql, store.workspace_id.clone(), Some(store));
        if self.sql.home.linked {
            // Which connection `USE` ran on is not followed.
            home.lose();
        }
        let home = std::mem::replace(&mut self.sql.home, home);
        let locals = std::mem::take(&mut self.sql.locals);
        let rel = self.sql_text(&sql, |r| {
            if m == "query" {
                Some(r.sql.read_query(&sql))
            } else {
                r.sql.read_tsql(&sql);
                None
            }
        });
        let after = std::mem::replace(&mut self.sql.home, home);
        self.sql.home.linked |= after.moved;
        self.sql.locals = locals;
        match rel {
            Some(rel) => self.pull(&Frame {
                rel,
                sides: Vec::new(),
            }),
            None => Val::Plain,
        }
    }

    /// A semantic model table read with SemPy.
    fn model_table(&mut self, args: &[Val], kw: &[(Lit, Val)]) -> Val {
        let get = |i: usize, k: &str| match args
            .get(i)
            .or_else(|| kw.iter().find(|(n, _)| n == k).map(|(_, v)| v))
        {
            Some(Val::Str(s)) => Some(s.clone()),
            _ => None,
        };
        let (Some(model), Some(table)) = (get(0, "dataset"), get(1, "table")) else {
            self.note(UnknownReason::Dynamic);
            return self.opaque();
        };
        let ws = self.sql.home.workspace_id.clone();
        let found = self.sql.b.item_by_id(&model).or_else(|| {
            self.sql
                .b
                .item_by_name_and_type(&ws, &model, &ItemType::SemanticModel)
        });
        let Some(key) = found else {
            self.note(UnknownReason::OutsideSource);
            return self.opaque();
        };
        let id = self
            .sql
            .b
            .dataset(Place::Item(key), "", &table, DatasetKind::ModelTable);
        self.own(&table);
        let rel = Relation::table(self.sql.b, id);
        self.pull(&Frame {
            rel,
            sides: Vec::new(),
        })
    }

    fn args(&mut self, args: &[Py]) -> Vec<Val> {
        let mut out = Vec::new();
        for a in args {
            if let Py::Star(inner) = a {
                match self.eval(inner) {
                    Val::List(items) => out.extend(items),
                    _ => out.push(self.opaque()),
                }
            } else {
                out.push(self.eval(a));
            }
        }
        out
    }

    fn call(&mut self, f: &Py, args: &[Py], named: &[(Lit, Py)]) -> Val {
        // A method: the receiver decides what the name means.
        if let Py::Attr(base, method) = f {
            if let Py::Name(n) = base.as_ref()
                && matches!(self.env.get(&**n), Some(Val::List(_) | Val::Dict(_)))
                && let Some(v) = self.mutate(n, method, args)
            {
                return v;
            }
            let receiver = self.eval(base);
            if !matches!(receiver, Val::Path(_) | Val::Spark) {
                let mut a = self.args(args);
                let kw = self.named_args(named);
                if a.is_empty()
                    && let Some((_, v)) = kw.first()
                    && !matches!(
                        receiver,
                        Val::Reader { .. }
                            | Val::Writer { .. }
                            | Val::Merge(_)
                            | Val::Rows(_)
                            | Val::Drawn(_)
                    )
                {
                    a.push(v.clone());
                }
                return self.method(receiver, method, a, &kw);
            }
        }
        let callee = self.eval(f);
        let a = self.args(args);
        let kw = self.named_args(named);
        match callee {
            Val::Path(path) => self.function(&path, a, &kw),
            Val::Def(def) => {
                let out = self.user_function(&def, a, kw);
                if std::mem::take(&mut self.changed) {
                    for arg in args.iter().chain(named.iter().map(|(_, v)| v)) {
                        if let Py::Name(n) = arg
                            && matches!(self.env.get(&**n), Some(Val::List(_) | Val::Dict(_)))
                        {
                            let v = self.opaque();
                            self.env.insert(n.to_string(), v);
                        }
                    }
                }
                out
            }
            Val::Opaque(why) => {
                self.unread_call(&a, &kw);
                Val::Opaque(why)
            }
            _ => self.opaque(),
        }
    }

    fn named_args(&mut self, named: &[(Lit, Py)]) -> Vec<(Lit, Val)> {
        named
            .iter()
            .map(|(k, v)| (self.placed(k), self.eval(v)))
            .collect()
    }

    /// Methods that change a list or dict in place. `None` when `m` is not
    /// one of them.
    fn mutate(&mut self, name: &str, m: &str, args: &[Py]) -> Option<Val> {
        if !matches!(
            m,
            "append"
                | "extend"
                | "insert"
                | "remove"
                | "pop"
                | "popitem"
                | "clear"
                | "reverse"
                | "sort"
                | "update"
                | "setdefault"
        ) {
            return None;
        }
        let given = self.args(args);
        let now = match (self.env.remove(name), m, given.as_slice()) {
            (Some(Val::List(mut items)), "append", [one]) => {
                items.push(one.clone());
                Val::List(items)
            }
            (Some(Val::List(mut items)), "extend", [Val::List(more)]) => {
                items.extend(more.iter().cloned());
                Val::List(items)
            }
            (Some(Val::List(_)), "clear", []) => Val::List(Vec::new()),
            (Some(Val::Dict(_)), "clear", []) => Val::Dict(Vec::new()),
            (Some(Val::Dict(mut items)), "update", [Val::Dict(more)]) => {
                for (k, v) in more {
                    items.retain(|(old, _)| old != k);
                    items.push((k.clone(), v.clone()));
                }
                Val::Dict(items)
            }
            _ => self.opaque(),
        };
        self.env.insert(name.to_string(), now);
        Some(Val::Plain)
    }

    /// A call that is not followed may still use or write what it is given.
    fn unread_call(&mut self, args: &[Val], kw: &[(Lit, Val)]) {
        let mut gap = Gap::new(UnknownReason::NotFollowed, self.subject.clone(), self.line);
        let mut tells = false;
        // A function handed over takes along what it names.
        let mut texts = String::new();
        let mut all: Vec<&Val> = args.iter().chain(kw.iter().map(|(_, v)| v)).collect();
        all.iter().for_each(|v| code_in(v, &mut texts));
        let inside = captured(&self.env, &texts);
        over_named(&mut gap, &self.sql.locals, &texts);
        let given = args.iter().chain(kw.iter().map(|(_, v)| v));
        let given: Vec<Val> = given.cloned().collect();
        for text in [&texts, &self.text_in(&given)] {
            self.may_have_moved(text);
        }
        all.extend(&inside);
        for v in &all {
            self.missed(v);
            tells |= handed(v, &mut gap);
        }
        if tells {
            let given: Vec<Val> = all.into_iter().cloned().collect();
            let text = format!("{}\n{}", self.subject, self.text_in(&given));
            let process = self.process();
            self.b().gap(process, &gap, &text);
        }
    }

    fn user_function(&mut self, def: &Def, args: Vec<Val>, kw: Vec<(Lit, Val)>) -> Val {
        if self.calls >= MAX_CALLS {
            self.note(UnknownReason::Limit);
            return self.opaque();
        }
        let mut outer = self.env.clone();
        let subject = self.subject.clone();
        let line = self.line;
        let base = std::mem::replace(&mut self.sql.line_base, def.base);
        let extent = self.sql.b.extent;
        let fixed = self.fixed;
        let globals = std::mem::take(&mut self.globals);
        self.line = def.line;
        if def.lambda {
            self.subject.clone_from(&def.text);
            self.sql.b.extent = def.place;
        } else {
            self.fixed = def.place;
            // Its defaults stand in its first line.
            let first = def.text.lines().next().unwrap_or("").to_string();
            self.at(def.line.saturating_sub(def.base), &first);
        }
        let mut given = args.into_iter();
        for (name, default) in &def.params {
            let named = kw.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone());
            let v = match given.next().or(named) {
                Some(v) => v,
                None => match default {
                    Some(d) => self.eval(d),
                    None => Val::Opaque(name.clone()),
                },
            };
            self.env.insert(name.clone(), v);
        }
        self.calls += 1;
        self.called.insert(def.line);
        let given = self.env.clone();
        let out = match self.body(&def.body) {
            Flow::Done(v) => v,
            Flow::Maybe(v) => self.either(v, Val::Plain),
            Flow::On => Val::Plain,
        };
        self.calls -= 1;
        // A list or dict the function changed is changed for its caller too.
        let changed: Vec<String> = given
            .iter()
            .filter(|(k, v)| {
                matches!(v, Val::List(_) | Val::Dict(_)) && self.env.get(*k) != Some(*v)
            })
            .map(|(k, _)| k.clone())
            .collect();
        for name in std::mem::replace(&mut self.globals, globals) {
            if let Some(v) = self.env.get(&name) {
                outer.insert(name, v.clone());
            }
        }
        self.env = outer;
        self.subject = subject;
        self.line = line;
        self.sql.line_base = base;
        self.sql.b.extent = extent;
        self.fixed = fixed;
        self.changed = !changed.is_empty();
        if self.changed {
            self.note_with(UnknownReason::NotFollowed, &def.text);
            for name in changed {
                if self.env.contains_key(&name) {
                    let v = self.opaque();
                    self.env.insert(name, v);
                }
            }
        }
        out
    }

    // ---- free functions --------------------------------------------------

    fn function(&mut self, path: &str, args: Vec<Val>, kw: &[(Lit, Val)]) -> Val {
        if let Some(name) = path.strip_prefix("pyspark.sql.functions.") {
            return self.spark_function(name, args);
        }
        // `SparkSession.builder.appName("x").getOrCreate()`
        if let Some(rest) = path
            .strip_prefix("pyspark.sql.SparkSession")
            .or_else(|| path.strip_prefix("pyspark.sql.session.SparkSession"))
        {
            let mut all = args.clone();
            all.extend(kw.iter().map(|(_, v)| v.clone()));
            let settings = self.text_in(&all);
            self.may_have_moved(&settings);
            return match rest.rsplit('.').next() {
                Some("getOrCreate" | "getActiveSession" | "active" | "create") => Val::Spark,
                _ => Val::Path("pyspark.sql.SparkSession.builder".into()),
            };
        }
        if let Some(v) = self.library(path, &args, kw) {
            return v;
        }
        let text = |v: Option<&Val>| match v {
            Some(Val::Str(s)) => Some(s.clone()),
            _ => None,
        };
        match path {
            "spark.sql" => match args.first().cloned() {
                // `args=` fills in values, never names.
                Some(Val::Str(sql)) if kw.iter().all(|(k, _)| k == "args") => {
                    let rel = self.sql_text(&sql, |r| r.sql.read_spark(&sql));
                    frame(rel)
                }
                _ => {
                    let text = self.text_in(&args);
                    self.note_with(UnknownReason::Dynamic, &text);
                    let code = self.subject.clone();
                    self.may_have_moved(&text);
                    self.may_have_moved(&code);
                    self.dynamic()
                }
            },
            // Python inside: only its arguments can reach the result.
            "user.udf" => {
                let mut c = Col {
                    text: "udf(…)".into(),
                    ..Col::default()
                };
                for v in flatten(args) {
                    let v = self.col_of(v, true);
                    c.parts.extend(raise(v, Usage::Transformation).parts);
                }
                Val::Col(c)
            }
            "spark.table" => match args.first() {
                Some(Val::Str(t)) => self.table(t),
                _ => self.dynamic(),
            },
            "spark.range" => frame(Relation {
                fields: vec![Field::named("id")],
                ..Relation::default()
            }),
            "spark.createDataFrame" => {
                let names = kw
                    .iter()
                    .find(|(k, _)| k == "schema")
                    .map(|(_, v)| v.clone())
                    .or_else(|| args.get(1).cloned());
                // Rows written out here come from no table; anything else may.
                let mut gap = Gap::new(
                    UnknownReason::NotFollowed,
                    shorten(&self.subject),
                    self.line,
                );
                let literal = args.first().is_some_and(|v| written_out(v, &mut gap));
                match names {
                    Some(Val::List(names)) if names.iter().all(|n| matches!(n, Val::Str(_))) => {
                        frame(Relation {
                            fields: names
                                .iter()
                                .filter_map(|n| text(Some(n)))
                                .map(|n| {
                                    self.own(&n);
                                    let mut f = Field::named(&n);
                                    if !literal {
                                        f.gaps.insert(gap.clone());
                                    }
                                    f
                                })
                                .collect(),
                            ..Relation::default()
                        })
                    }
                    _ => frame(Relation {
                        opaque: Some(gap),
                        ..Relation::default()
                    }),
                }
            }
            "delta.tables.DeltaTable.forName" | "delta.tables.DeltaTable.forPath" => {
                let place = args.iter().rev().find_map(|v| text(Some(v)));
                let id = match place {
                    Some(p) if path.ends_with("forName") => self.place(&p),
                    Some(p) => self.place_path(&p),
                    None => {
                        self.note(UnknownReason::Dynamic);
                        None
                    }
                };
                match id {
                    Some(id) => Val::Delta { id, alias: None },
                    None => self.opaque(),
                }
            }
            "str" | "sorted" | "list" | "tuple" | "set" | "next" | "iter" | "reversed" => {
                if let Some(first) = args.first().cloned() {
                    self.run_on(&[], kw, &first);
                }
                args.into_iter().next().unwrap_or(Val::Plain)
            }
            "map" | "filter" => {
                let each = match args.get(1).cloned().map(|v| self.items(v)) {
                    Some(Items::Known(items)) => items,
                    Some(Items::Each(v)) => {
                        let out = self.run_on(&args[..1], &[], &v);
                        return match out {
                            Some(out) if path == "map" => match out {
                                Val::Rows(_) | Val::Drawn(_) => out,
                                _ => Val::Dyn("mapped at run time".into()),
                            },
                            Some(_) => v,
                            None => {
                                self.unread_call(&args, kw);
                                self.opaque()
                            }
                        };
                    }
                    None => return self.opaque(),
                };
                let mut out = Vec::new();
                for v in each {
                    match self.run_on(&args[..1], &[], &v) {
                        Some(v) => out.push(v),
                        None => return self.opaque(),
                    }
                }
                if path == "map" {
                    Val::List(out)
                } else {
                    self.opaque()
                }
            }
            "functools.reduce" => match args.as_slice() {
                [Val::Def(def), Val::List(items), start] if items.len() <= MAX_LOOP => {
                    let mut acc = start.clone();
                    for v in items.clone() {
                        acc = self.user_function(def, vec![acc, v], Vec::new());
                    }
                    acc
                }
                [Val::Def(def), Val::List(items)] if items.len() <= MAX_LOOP => {
                    let mut items = items.clone().into_iter();
                    let mut acc = items.next().unwrap_or(Val::Plain);
                    for v in items {
                        acc = self.user_function(def, vec![acc, v], Vec::new());
                    }
                    acc
                }
                _ => {
                    self.unread_call(&args, kw);
                    self.opaque()
                }
            },
            "enumerate" => match args.into_iter().next() {
                Some(v @ (Val::Rows(_) | Val::Drawn(_))) => v,
                Some(Val::List(items)) => Val::List(
                    items
                        .into_iter()
                        .map(|v| Val::List(vec![Val::Plain, v]))
                        .collect(),
                ),
                _ => self.opaque(),
            },
            "zip"
                if args
                    .iter()
                    .any(|a| matches!(a, Val::Rows(_) | Val::Drawn(_))) =>
            {
                let mut nodes = Vec::new();
                for a in &args {
                    match a {
                        Val::Rows(p) => nodes.extend(p.rel.nodes()),
                        Val::Drawn(n) => nodes.extend(n),
                        _ => {}
                    }
                }
                Val::Drawn(nodes)
            }
            "zip" => {
                let lists: Option<Vec<Vec<Val>>> = args
                    .into_iter()
                    .map(|a| match a {
                        Val::List(l) => Some(l),
                        _ => None,
                    })
                    .collect();
                match lists {
                    Some(lists) => {
                        let n = lists.iter().map(Vec::len).min().unwrap_or(0);
                        Val::List(
                            (0..n)
                                .map(|i| Val::List(lists.iter().map(|l| l[i].clone()).collect()))
                                .collect(),
                        )
                    }
                    None => self.opaque(),
                }
            }
            "display" => {
                for a in &args {
                    if let Val::Frame(f) = a {
                        self.looked_at(&f.rel);
                    }
                }
                Val::Plain
            }
            "print" | "len" | "int" | "float" | "bool" | "type" | "max" | "min" | "sum" | "any"
            | "all" => match args.into_iter().next() {
                Some(v @ (Val::Rows(_) | Val::Drawn(_))) if path != "print" => {
                    self.run_on(&[], kw, &v);
                    v
                }
                _ => Val::Plain,
            },
            "range" => Val::Opaque("range".into()),
            "mssparkutils.notebook.run" | "notebookutils.notebook.run" => {
                match text(args.first()) {
                    Some(name) => {
                        self.run_notebook(&name);
                        let code = self.subject.to_lowercase();
                        if code.contains("userootdefaultlakehouse") {
                            self.lends(&name);
                        }
                    }
                    None => self.note(UnknownReason::Dynamic),
                }
                Val::Dyn("notebook result".into())
            }
            "mssparkutils.notebook.runMultiple" | "notebookutils.notebook.runMultiple" => {
                match args.first() {
                    Some(Val::List(names)) => {
                        for n in names.clone() {
                            match n {
                                Val::Str(n) => self.run_notebook(&n),
                                _ => self.note(UnknownReason::NotFollowed),
                            }
                        }
                    }
                    _ => self.note(UnknownReason::NotFollowed),
                }
                Val::Plain
            }
            p if p.starts_with("pyspark.sql.Window.")
                || p.starts_with("pyspark.sql.window.Window.") =>
            {
                self.window(Vec::new(), p.rsplit('.').next().unwrap_or(""), args)
            }
            "spark.conf.set" => {
                let mut all = args.clone();
                all.extend(kw.iter().map(|(_, v)| v.clone()));
                if may_move(&self.text_in(&all)) {
                    self.sql.lose_database(self.line);
                }
                Val::Dyn(path.to_string())
            }
            p if p.starts_with("pyspark.sql.types.")
                || p.starts_with("mssparkutils.")
                || p.starts_with("notebookutils.")
                || p.starts_with("spark.conf.") =>
            {
                Val::Dyn(p.to_string())
            }
            p if p.starts_with("spark.catalog.") => {
                let m = p.rsplit('.').next().unwrap_or("").to_string();
                match m.as_str() {
                    "setCurrentDatabase" | "setCurrentCatalog" => {
                        let line = self.line;
                        let name = args.first().or_else(|| kw.first().map(|(_, v)| v));
                        match text(name) {
                            Some(name) => {
                                let parts = super::graph::split_name(&name);
                                let catalog = m == "setCurrentCatalog";
                                self.sql.move_to(&parts, catalog, line);
                            }
                            None => self.sql.lose_database(line),
                        }
                        Val::Plain
                    }
                    // These make a table, or something this does not know.
                    m if !CATALOG_CALLS.contains(&m) => {
                        self.note(UnknownReason::NotFollowed);
                        self.unread_call(&args, kw);
                        self.opaque()
                    }
                    _ => Val::Plain,
                }
            }
            _ => {
                self.unread_call(&args, kw);
                self.opaque()
            }
        }
    }

    /// Reads and writes through Python libraries other than Spark.
    fn library(&mut self, path: &str, args: &[Val], kw: &[(Lit, Val)]) -> Option<Val> {
        let (module, f) = path.rsplit_once('.')?;
        Some(match (module, f) {
            (
                "pandas" | "polars" | "pyarrow.parquet" | "pyarrow.dataset",
                "read_parquet" | "read_csv" | "read_json" | "read_excel" | "read_delta"
                | "read_orc" | "read_feather" | "read_table" | "read_ndjson" | "dataset",
            ) => self.open_rows(args.first(), kw, false),
            ("polars", "scan_delta" | "scan_parquet" | "scan_csv" | "scan_ndjson" | "scan_ipc") => {
                self.open_rows(args.first(), kw, true)
            }
            ("polars", "col") => {
                let mut out = Col::default();
                for a in flatten(args.to_vec()) {
                    if let Val::Str(n) = a {
                        out.parts.extend(named(&n).parts);
                    }
                }
                Val::Col(out)
            }
            ("polars", "lit") => Val::Plain,
            ("pandas" | "polars", "DataFrame" | "concat" | "from_pandas" | "Series" | "merge") => {
                let given = flatten(args.to_vec());
                let mut rows = given.iter().filter_map(|v| match v {
                    Val::Rows(p) => Some(p.clone()),
                    _ => None,
                });
                let Some(first) = rows.next() else {
                    let mut nodes = Vec::new();
                    for v in &given {
                        nodes_in(v, &mut nodes);
                    }
                    return Some(if nodes.is_empty() {
                        self.opaque()
                    } else {
                        Val::Drawn(nodes)
                    });
                };
                let mut all = *first;
                for p in rows {
                    all.rel = all.rel.beside(p.rel);
                    all.own.extend(p.own);
                }
                if f == "merge" {
                    let mut names = Vec::new();
                    for (k, v) in kw {
                        if matches!(k.as_str(), "on" | "left_on" | "right_on") {
                            names_in(v, true, &mut names, &mut false);
                        }
                    }
                    for v in &given {
                        if let Val::Rows(p) = v {
                            for n in &names {
                                self.taken(p, n);
                            }
                        }
                    }
                }
                Val::Rows(Box::new(all))
            }
            ("pandas" | "polars", "read_sql" | "read_sql_query" | "read_database") => {
                let text = self.text_in(args);
                self.note_with(UnknownReason::OutsideSource, &text);
                self.opaque()
            }
            ("deltalake" | "deltalake.table", "DeltaTable") => match args.first() {
                Some(Val::Str(p)) => match self.place_path(&p.clone()) {
                    Some(id) => {
                        let (process, line) = (self.process(), self.line);
                        self.b().touch(process, id, line);
                        Val::Delta { id, alias: None }
                    }
                    None => self.opaque(),
                },
                _ => {
                    self.note(UnknownReason::Dynamic);
                    self.opaque()
                }
            },
            ("deltalake" | "deltalake.writer", "write_deltalake") => {
                self.write_rows_to(args, kw);
                Val::Plain
            }
            ("sempy.fabric", "read_table") => self.model_table(args, kw),
            ("sempy.fabric", "evaluate_dax" | "evaluate_measure") => {
                let mut all = args.to_vec();
                all.extend(kw.iter().map(|(_, v)| v.clone()));
                let text = self.text_in(&all);
                self.note_with(UnknownReason::NotFollowed, &text);
                self.opaque()
            }
            ("notebookutils.data" | "mssparkutils.data", "connect_to_artifact") => {
                let ws = self.sql.home.workspace_id.clone();
                Val::Connection(match args.first() {
                    Some(Val::Str(n)) => self
                        .sql
                        .b
                        .item_by_id(n)
                        .or_else(|| self.sql.b.store_by_name(&ws, n)),
                    _ => None,
                })
            }
            ("pyspark.sql", "SQLContext" | "HiveContext") => Val::Spark,
            // It starts at the default database, and from here on it is not
            // followed which session `USE` ran in.
            ("spark", "newSession") => {
                if self.sql.home.moved {
                    self.sql.lose_database(self.line);
                }
                self.sql.home.sessions = true;
                Val::Spark
            }
            _ => return None,
        })
    }

    /// `write_deltalake(path, rows)`
    fn write_rows_to(&mut self, args: &[Val], kw: &[(Lit, Val)]) {
        let named = |k: &str| kw.iter().find(|(n, _)| n == k).map(|(_, v)| v);
        let target = match args.first().or_else(|| named("table_or_uri")) {
            Some(Val::Str(p)) => self.place_path(&p.clone()),
            Some(Val::Delta { id, .. }) => Some(*id),
            _ => {
                self.note(UnknownReason::Dynamic);
                None
            }
        };
        let Some(target) = target else { return };
        let mut gap = Gap::new(
            UnknownReason::NotFollowed,
            shorten(&self.subject),
            self.line,
        );
        if let Some(v) = args.get(1).or_else(|| named("data")) {
            match v {
                Val::Rows(p) => {
                    gap.over(&p.rel);
                }
                v => nodes_in(v, &mut gap.candidates),
            }
        }
        let rel = Relation {
            opaque: Some(gap),
            ..Relation::default()
        };
        let mut how = How {
            mode: "append".into(),
            ..How::default()
        };
        if let Some(v) = named("partition_by") {
            names_in(v, true, &mut how.by, &mut false);
        }
        self.lands(target, &rel, &how);
        let w = self.write_to(target);
        self.b().write_by_name(w, &rel);
    }

    fn run_notebook(&mut self, name: &str) {
        let name = name.trim().trim_matches(['"', '\'']);
        let ws = self.sql.home.workspace_id.clone();
        let found = self
            .b()
            .item_by_name_and_type(&ws, name, &ItemType::Notebook)
            .and_then(|k| self.b().item_index(&k));
        match found {
            Some(ix) => {
                let process = self.process();
                self.b().call(process, Callee::Item(ix));
            }
            None => self.note(UnknownReason::OutsideSource),
        }
    }

    fn window(&mut self, mut parts: Vec<(Part, Usage)>, method: &str, args: Vec<Val>) -> Val {
        if matches!(method, "partitionBy" | "orderBy") {
            for v in flatten(args) {
                let c = self.col_of(v, true);
                parts.extend(c.parts.into_iter().map(|(p, _)| (p, Usage::Window)));
            }
        }
        Val::Window(parts)
    }

    fn spark_function(&mut self, name: &str, args: Vec<Val>) -> Val {
        let args = flatten(args);
        let lower = name.to_lowercase();
        let first = match args.first() {
            Some(Val::Str(s)) => Some(s.clone()),
            _ => None,
        };
        match lower.as_str() {
            "col" | "column" => {
                return match first {
                    Some(n) => Val::Col(named(&n)),
                    None => Val::Col(gap_col(&self.subject)),
                };
            }
            "expr" => {
                return match first {
                    Some(sql) => Val::Col(Col {
                        name: String::new(),
                        text: sql.to_string(),
                        parts: vec![(Part::Sql(sql), Usage::Identity)],
                    }),
                    None => Val::Col(gap_col(&self.subject)),
                };
            }
            "when" => {
                let mut c = Col {
                    text: "when(…)".into(),
                    ..Col::default()
                };
                let mut args = args.into_iter();
                if let Some(v) = args.next() {
                    let cond = self.col_of(v, true);
                    c.parts
                        .extend(cond.parts.into_iter().map(|(p, _)| (p, Usage::Conditional)));
                }
                if let Some(v) = args.next() {
                    self.merge_arg(&mut c, v);
                }
                return Val::Col(c);
            }
            "broadcast" => {
                return args.into_iter().next().unwrap_or_else(|| self.opaque());
            }
            // The function body is Python: the arguments are known, what it
            // does with them is not, but only they can reach the result.
            "udf" | "pandas_udf" => return Val::Path("user.udf".into()),
            _ => {}
        }
        let role = if is_aggregate(&lower) || lower == "countdistinct" || lower == "count_distinct"
        {
            Usage::Aggregation
        } else {
            Usage::Transformation
        };
        let kind = strings_of(&lower);
        let mut c = Col::default();
        for (i, v) in args.into_iter().enumerate() {
            match v {
                Val::Str(s) => {
                    let is_column = match kind {
                        Some(Strings::Columns) => true,
                        Some(Strings::First) => i == 0,
                        Some(Strings::Second) => i == 1,
                        Some(Strings::Rest) => i > 0,
                        Some(Strings::Literals) => false,
                        None => {
                            // Column or value? The call does not say.
                            c.parts.push((
                                Part::Gap(format!("{name}(\"{s}\")")),
                                Usage::Transformation,
                            ));
                            false
                        }
                    };
                    if is_column && !(s == "*" && lower == "count") {
                        c.parts
                            .extend(named(&s).parts.into_iter().map(|(p, u)| (p, role.after(u))));
                    }
                }
                Val::Col(o) => c.parts.extend(raise(o, role).parts),
                // `transform("list", lambda x: x + col("a"))`
                Val::Def(def) => {
                    let given = vec![Val::Col(Col::default()); def.params.len()];
                    let v = self.user_function(&def, given, Vec::new());
                    self.merge_arg(&mut c, v);
                }
                Val::Dyn(_) | Val::Opaque(_) => {
                    let could_be_column = !matches!(kind, Some(Strings::Literals))
                        && (i == 0 || !matches!(kind, Some(Strings::First)));
                    if could_be_column {
                        c.parts.push((Part::Gap(self.subject.clone()), role));
                    }
                }
                _ => {}
            }
        }
        let inner: Vec<&str> = c
            .parts
            .iter()
            .filter_map(|(p, _)| match p {
                Part::Name(n) => Some(n.as_str()),
                _ => None,
            })
            .collect();
        c.text = format!("{lower}({})", inner.join(", "));
        // Spark's own name for a simple aggregate, so a later step can use it.
        if role == Usage::Aggregation && inner.len() == 1 && c.parts.len() == 1 {
            c.name.clone_from(&c.text);
        }
        Val::Col(c)
    }

    // ---- methods ---------------------------------------------------------

    /// `pivot("ssn", ["a", "b"])` names columns after values.
    fn note_pivot(&mut self, args: &[Val], kw: &[(Lit, Val)]) {
        let named = |name: &str| kw.iter().find(|(k, _)| k.as_str() == name).map(|(_, v)| v);
        let by = match args.first().or_else(|| named("pivot_col")) {
            Some(Val::Str(s)) => s.as_str().to_string(),
            Some(Val::Col(c)) => c.name.clone(),
            _ => String::new(),
        };
        let Some(Val::List(values)) = args.get(1).or_else(|| named("values")) else {
            return;
        };
        let names = values
            .iter()
            .filter_map(|v| match v {
                Val::Str(s) => Some(s.as_str().to_string()),
                _ => None,
            })
            .collect();
        let pivot = Pivot {
            process: self.sql.process,
            line: self.line,
            by,
            of: Vec::new(),
            unsure: true,
            names,
        };
        self.sql.b.pivot(pivot);
    }

    fn method(&mut self, receiver: Val, m: &str, args: Vec<Val>, kw: &[(Lit, Val)]) -> Val {
        if m == "pivot" {
            self.note_pivot(&args, kw);
        }
        match receiver {
            Val::Frame(f) => self.frame_method(*f, m, args, kw),
            Val::Grouped(f, keys) => self.grouped(*f, &keys, m, args),
            Val::Col(c) => self.col_method(c, m, args),
            Val::Reader { format, options } => self.reader(format, options, m, args, kw),
            Val::Writer { frame, table, how } => self.writer(*frame, table, *how, m, args, kw),
            Val::Rows(p) => self.rows_method(*p, m, args, kw),
            Val::Drawn(n) => {
                self.run_on(&args, kw, &Val::Drawn(n.clone()));
                Val::Drawn(n)
            }
            Val::Connection(store) => self.query_item(store, m, &args),
            Val::Delta { id, alias } => self.delta(id, alias, m, args, kw),
            Val::Merge(merge) => self.merge(*merge, m, args, kw),
            Val::Window(parts) => self.window(parts, m, args),
            Val::Str(s) => match m {
                "strip" => Val::Str(s.respelled(s.trim().to_string())),
                "lower" => Val::Str(s.respelled(s.to_lowercase())),
                "upper" => Val::Str(s.respelled(s.to_uppercase())),
                _ => Val::Dyn(s.to_string()),
            },
            Val::Dyn(s) => Val::Dyn(s),
            Val::Plain => Val::Plain,
            Val::Dict(items) => match m {
                "items" => Val::List(
                    items
                        .into_iter()
                        .map(|(k, v)| Val::List(vec![k, v]))
                        .collect(),
                ),
                "keys" => Val::List(items.into_iter().map(|(k, _)| k).collect()),
                "values" => Val::List(items.into_iter().map(|(_, v)| v).collect()),
                "get" => {
                    let want = args.first().cloned();
                    items
                        .into_iter()
                        .find(|(k, _)| Some(k) == want.as_ref())
                        .map_or_else(|| self.opaque(), |(_, v)| v)
                }
                _ => self.opaque(),
            },
            Val::Opaque(why) => {
                self.unread_call(&args, kw);
                Val::Opaque(why)
            }
            // Text put together while it runs, and what is done with it.
            _ => {
                for v in &args {
                    self.missed(v);
                }
                self.opaque()
            }
        }
    }

    fn col_method(&mut self, c: Col, m: &str, args: Vec<Val>) -> Val {
        let first = match args.first() {
            Some(Val::Str(s)) => Some(s.clone()),
            _ => None,
        };
        match m {
            "alias" | "name" => {
                let text = c.text.clone();
                match first {
                    Some(n) => {
                        self.own(&n);
                        Val::Col(Col {
                            name: n.into(),
                            text,
                            ..c
                        })
                    }
                    None => Val::Col(gap_col(&self.subject)),
                }
            }
            "cast" | "astype" | "try_cast" => {
                let name = c.name.clone();
                let mut c = raise(c, Usage::Transformation);
                c.name = name;
                if c.text.is_empty() {
                    c.text = format!("cast({})", c.name);
                }
                Val::Col(c)
            }
            "asc" | "desc" | "asc_nulls_first" | "asc_nulls_last" | "desc_nulls_first"
            | "desc_nulls_last" => Val::Col(c),
            "over" => {
                let mut c = c;
                match args.into_iter().next() {
                    Some(Val::Window(parts)) => c.parts.extend(parts),
                    _ => c
                        .parts
                        .push((Part::Gap(self.subject.clone()), Usage::Window)),
                }
                c.name.clear();
                Val::Col(c)
            }
            "when" => {
                let mut c = c;
                let mut args = args.into_iter();
                if let Some(v) = args.next() {
                    let cond = self.col_of(v, true);
                    c.parts
                        .extend(cond.parts.into_iter().map(|(p, _)| (p, Usage::Conditional)));
                }
                if let Some(v) = args.next() {
                    self.merge_arg(&mut c, v);
                }
                Val::Col(c)
            }
            "otherwise" => {
                let mut c = c;
                for v in args {
                    self.merge_arg(&mut c, v);
                }
                Val::Col(c)
            }
            _ => {
                let mut c = raise(c, Usage::Transformation);
                c.name.clear();
                for v in args {
                    self.merge_arg(&mut c, v);
                }
                if c.text.is_empty() {
                    c.text = shorten(&format!(".{m}(…)"));
                }
                Val::Col(c)
            }
        }
    }

    fn reader(
        &mut self,
        format: String,
        mut options: Vec<(String, Val)>,
        m: &str,
        args: Vec<Val>,
        kw: &[(Lit, Val)],
    ) -> Val {
        let first = args.first().or_else(|| kw.first().map(|(_, v)| v)).cloned();
        let path_of = |v: Option<Val>| match v {
            Some(Val::Str(s)) => Some(s),
            Some(Val::List(items)) => match items.as_slice() {
                [Val::Str(one)] => Some(one.clone()),
                _ => None,
            },
            _ => None,
        };
        match m {
            "format" => Val::Reader {
                format: match first {
                    Some(Val::Str(s)) => s.to_lowercase(),
                    _ => String::new(),
                },
                options,
            },
            "option" => {
                if let [Val::Str(k), v] = args.as_slice() {
                    options.push((k.to_lowercase(), v.clone()));
                }
                Val::Reader { format, options }
            }
            "options" => {
                options.extend(kw.iter().map(|(k, v)| (k.to_lowercase(), v.clone())));
                Val::Reader { format, options }
            }
            "schema" => Val::Reader { format, options },
            "table" => match first {
                Some(Val::Str(t)) => self.table(&t),
                _ => self.dynamic(),
            },
            "synapsesql" => match first {
                Some(Val::Str(t)) => self.table(&t),
                _ => self.dynamic(),
            },
            "parquet" | "orc" if args.len() > 1 => {
                let mut gap = Gap::new(
                    UnknownReason::NotFollowed,
                    shorten(&self.subject),
                    self.line,
                );
                for a in &args {
                    if let Val::Str(p) = a {
                        gap.tables.extend(self.place_path(p));
                    }
                }
                frame(Relation {
                    opaque: Some(gap),
                    ..Relation::default()
                })
            }
            "load" | "parquet" | "csv" | "json" | "orc" | "text" | "delta" => {
                let option = |k: &str| options.iter().find(|(o, _)| o == k).map(|(_, v)| v.clone());
                let path = first.or_else(|| option("path"));
                match path_of(path) {
                    Some(p) => match self.path_to(&p) {
                        Ok(id) => {
                            let (process, line) = (self.process(), self.line);
                            self.b().touch(process, id, line);
                            frame(Relation::table(self.sql.b, id))
                        }
                        Err(gap) => {
                            frame(Relation::opaque(gap.reason, gap.subject.clone(), gap.line))
                        }
                    },
                    // `format("jdbc").option(…).load()` reads elsewhere.
                    None if args.is_empty() && m == "load" => {
                        let given: Vec<Val> = options.into_iter().map(|(_, v)| v).collect();
                        self.read_elsewhere(&given)
                    }
                    None => self.dynamic(),
                }
            }
            "jdbc" => {
                let mut given = args;
                given.extend(kw.iter().map(|(_, v)| v.clone()));
                self.read_elsewhere(&given)
            }
            _ => Val::Reader { format, options },
        }
    }

    /// A read over a connection: nothing says which item, if any, it is.
    fn read_elsewhere(&mut self, given: &[Val]) -> Val {
        let text = self.text_in(given);
        self.note_with(UnknownReason::OutsideSource, &text);
        frame(Relation::opaque(
            UnknownReason::OutsideSource,
            shorten(&self.subject),
            self.line,
        ))
    }

    /// A read whose name is only known when it runs. The frame is usable, so
    /// what is written from it says why it has no source.
    fn dynamic(&mut self) -> Val {
        let line = self.line;
        frame(Relation::opaque(
            UnknownReason::Dynamic,
            shorten(&self.subject),
            line,
        ))
    }

    fn table(&mut self, name: &Lit) -> Val {
        let parts = super::graph::split_name(name);
        let line = self.line;
        // Temp views first, then stored tables.
        frame(self.naming(name, |r| r.sql.source_relation(&parts, line)))
    }

    fn place(&mut self, name: &Lit) -> Option<DatasetId> {
        let parts = super::graph::split_name(name);
        let line = self.line;
        match self.naming(name, |r| r.sql.place(&parts, line)) {
            Target::Stored(id) => Some(id),
            Target::Unplaced(gap) => {
                let process = self.process();
                self.b().gap(process, &gap, "");
                None
            }
            Target::Local(_) | Target::System => {
                self.note(UnknownReason::NotFollowed);
                None
            }
        }
    }

    /// `Tables/…`, `Files/…` or an `abfss://` OneLake address.
    fn place_path(&mut self, path: &Lit) -> Option<DatasetId> {
        self.path_to(path).ok()
    }

    fn path_to(&mut self, path: &Lit) -> Result<DatasetId, Gap> {
        let line = self.line;
        let id = self.sql.path_to(path, line)?;
        let name = self.b().graph.datasets[id as usize].name.clone();
        let (process, line) = (self.process(), self.line);
        self.naming(path, |r| r.b().saw(process, &name, line, Site::Unknown));
        Ok(id)
    }

    fn write_to(&self, target: DatasetId) -> Write {
        Write {
            target,
            process: self.sql.process,
            evidence: Evidence::Parsed,
            line: self.line,
        }
    }

    fn writer(
        &mut self,
        f: Frame,
        table: Option<Lit>,
        mut how: How,
        m: &str,
        args: Vec<Val>,
        kw: &[(Lit, Val)],
    ) -> Val {
        let first = args.first().or_else(|| {
            kw.iter()
                .find(|(k, _)| matches!(k.as_str(), "name" | "path" | "tableName"))
                .map(|(_, v)| v)
        });
        let target = match m {
            "saveAsTable" | "toTable" | "insertInto" | "synapsesql" => match first {
                Some(Val::Str(t)) => self.place(&t.clone()),
                _ => {
                    self.note(UnknownReason::Dynamic);
                    None
                }
            },
            "save" | "start" | "parquet" | "csv" | "json" | "orc" | "text" | "delta" => match first
            {
                Some(Val::Str(p)) => self.place_path(&p.clone()),
                None => match how.path.clone() {
                    Some(Val::Str(p)) => self.place_path(&p),
                    // A JDBC save, or a sink that is no table.
                    _ => {
                        self.note_frame(&f);
                        None
                    }
                },
                Some(_) => {
                    self.note(UnknownReason::Dynamic);
                    None
                }
            },
            "append"
            | "create"
            | "createOrReplace"
            | "replace"
            | "overwrite"
            | "overwritePartitions"
                if table.is_some() =>
            {
                table.as_ref().and_then(|t| self.place(t))
            }
            "foreachBatch" => {
                let text = self.text_in(&args);
                self.note_with(UnknownReason::NotFollowed, &text);
                return Val::Plain;
            }
            _ => {
                let value = |v: Option<&Val>| match v {
                    Some(Val::Str(s)) => s.to_lowercase(),
                    _ => String::new(),
                };
                let mut options: Vec<(String, Val)> = Vec::new();
                match m {
                    "mode" => {
                        how.mode = match value(first) {
                            s if s.is_empty() => "unknown".into(),
                            s => s,
                        }
                    }
                    "format" | "using" => how.format = value(first),
                    "option" | "tableProperty" => {
                        if let [Val::Str(k), v] = args.as_slice() {
                            options.push((k.to_lowercase(), v.clone()));
                        }
                    }
                    "options" => {
                        options.extend(kw.iter().map(|(k, v)| (k.to_lowercase(), v.clone())));
                    }
                    "partitionBy" | "partitionedBy" | "bucketBy" | "sortBy" | "clusterBy" => {
                        for v in flatten(args) {
                            match v {
                                Val::Str(n) => {
                                    self.lookup(&f, &n);
                                    how.by.push(n);
                                }
                                Val::Plain => {}
                                v => {
                                    let c = self.col_of(v, true);
                                    let field = self.bind(&f, &c, Usage::Window);
                                    self.say_field(&field);
                                }
                            }
                        }
                    }
                    _ => {}
                }
                for (k, v) in options {
                    match (k.as_str(), v) {
                        ("overwriteschema" | "mergeschema", v) => {
                            how.reshapes |=
                                !matches!(&v, Val::Str(s) if s.eq_ignore_ascii_case("false"));
                        }
                        ("path", v) => how.path = Some(v),
                        ("replacewhere", Val::Str(sql)) => {
                            let field = self.sql_expr(&f, &sql);
                            self.say_field(&field);
                            how.replace = Some(sql);
                        }
                        ("partitionoverwritemode" | "checkpointlocation", _) => {}
                        _ => {}
                    }
                }
                return Val::Writer {
                    frame: Box::new(f),
                    table,
                    how: Box::new(how),
                };
            }
        };
        if let Some(target) = target {
            self.carried(&f.rel);
            match m {
                "append" | "overwrite" | "overwritePartitions" => how.mode = "append".into(),
                "create" | "createOrReplace" | "replace" => how.mode.clear(),
                "toTable" | "insertInto" => how.mode = "append".into(),
                _ => {}
            }
            let w = self.write_to(target);
            if m == "insertInto" {
                // By position: every column of the table has its place.
                let (process, line) = (self.process(), self.line);
                let own = Relation::table(self.sql.b, target);
                let nodes: Vec<NodeId> = own.nodes().collect();
                for n in &nodes {
                    self.b().column_use(*n, process, line, false);
                }
                if nodes.is_empty() {
                    let rows = self.b().rows(target);
                    self.b().column_use(rows, process, line, true);
                }
                self.b().write_by_position(w, None, &f.rel);
            } else {
                if matches!(&*how.mode, "" | "overwrite" | "error" | "errorifexists") {
                    self.b().graph.made.insert(target);
                }
                self.lands(target, &f.rel, &how);
                self.b().write_by_name(w, &f.rel);
            }
        }
        Val::Plain
    }

    /// A frame that goes somewhere this cannot name.
    fn note_frame(&mut self, f: &Frame) {
        let gap = self.gap_over(UnknownReason::NotFollowed, &f.rel);
        let process = self.process();
        self.b().gap(process, &gap, "");
    }

    fn say_field(&mut self, f: &Field) {
        let process = self.process();
        for gap in &f.gaps {
            self.b().gap(process, gap, "");
        }
    }

    /// Records the target's columns a write relies on. Rows added to a Delta
    /// table, or put in place of its rows, must fit its columns; a write that
    /// makes or reshapes the table only changes with it.
    fn lands(&mut self, target: DatasetId, rel: &Relation, how: &How) {
        let set = &self.sql.b.graph.datasets[target as usize];
        if !matches!(set.kind, DatasetKind::Table | DatasetKind::View) {
            return;
        }
        let must_fit = matches!(how.mode.as_str(), "append" | "overwrite") && !how.reshapes;
        let (process, line) = (self.process(), self.line);
        for f in rel.fields.iter().filter(|f| !f.name.is_empty()) {
            let node = self.b().column(target, &f.name);
            self.b().column_use(node, process, line, !must_fit);
        }
        for name in &how.by {
            let node = self.b().column(target, name);
            self.b().column_use(node, process, line, false);
        }
        if let Some(sql) = &how.replace {
            let own = Frame {
                rel: Relation::table(self.sql.b, target),
                sides: Vec::new(),
            };
            self.sql_expr(&own, sql);
        }
        if !rel.open.is_empty() || rel.opaque.is_some() {
            let rows = self.b().rows(target);
            self.b().column_use(rows, process, line, true);
        }
    }

    /// Records the stored columns a write carries along. One that goes
    /// through under its own name, and is named nowhere, is only missed when
    /// it is gone; nothing fails.
    fn carried(&mut self, rel: &Relation) {
        let (process, line) = (self.process(), self.line);
        for f in &rel.fields {
            for (n, u) in &f.origins {
                let same = *u == Usage::Identity
                    && self.b().graph.nodes[*n as usize]
                        .name
                        .eq_ignore_ascii_case(&f.name);
                self.b().column_use(*n, process, line, same);
            }
        }
    }

    // ---- DataFrame -------------------------------------------------------

    fn scope<'s>(&self, f: &Frame) -> Scope<'s> {
        // The sides carry the aliases; the whole answers bare names.
        let mut scope = Scope::default();
        for (alias, rel) in &f.sides {
            scope.sources.push(Source {
                alias: Some(alias.to_lowercase()),
                path: Vec::new(),
                rel: rel.clone(),
                hidden: false,
            });
        }
        scope
    }

    /// A column name as Spark reads it: `a`, `s.a` or `struct.field`.
    fn lookup(&mut self, f: &Frame, name: &Lit) -> Field {
        let line = self.line;
        let site = self.site();
        // `struct("*")`, `countDistinct("t.*")`
        if let Some(side) = name.strip_suffix('*')
            && (side.is_empty() || side.ends_with('.'))
        {
            let of = self.scope(f);
            let rel = match side.strip_suffix('.').map(|s| of.by_alias(s)) {
                Some(Some(s)) => s.rel.clone(),
                _ => f.rel.clone(),
            };
            return whole(self.b(), &rel, site);
        }
        let out = self.naming(name, |r| r.look(f, name, site, line));
        self.doubt(name, &out);
        out
    }

    /// A column that may be one of several is said here: what is made of it
    /// may never be written or shown.
    fn doubt(&mut self, name: &Lit, field: &Field) {
        let process = self.process();
        let mut unknown = false;
        for gap in &field.gaps {
            unknown |= matches!(
                gap.reason,
                UnknownReason::NotFollowed | UnknownReason::Dynamic
            );
            if !gap.candidates.is_empty() || !gap.tables.is_empty() {
                self.b().gap(process, gap, name);
            }
        }
        if unknown && field.origins.is_empty() {
            self.missed(&Val::Str(name.clone()));
        }
    }

    fn look(&mut self, f: &Frame, name: &str, site: UseSite, line: u32) -> Field {
        let parts = super::graph::split_name(name);
        if let [side, column, ..] = parts.as_slice() {
            let scope = self.scope(f);
            if let Some(s) = scope.by_alias(side) {
                let l = find_in(self.b(), &s.rel, column, site);
                return resolved(l, column, line);
            }
            let l = find_in(self.b(), &f.rel, side, site);
            let mut field = resolved(l, name, line);
            let inner = std::mem::take(&mut field.origins);
            for (n, u) in inner {
                add_origin(&mut field.origins, n, Usage::Transformation.after(u));
            }
            return field;
        }
        let own = parts.first().map_or(name, String::as_str);
        let l = find_in(self.b(), &f.rel, own, site);
        resolved(l, own, line)
    }

    /// Ties an expression to a DataFrame.
    fn bind(&mut self, f: &Frame, c: &Col, usage: Usage) -> Field {
        let mut out = Field::named(c.name.clone());
        out.text.clone_from(&c.text);
        for (part, role) in &c.parts {
            let found = match part {
                Part::Name(n) => self.lookup(f, n),
                Part::Bound(field) => field.clone(),
                Part::Sql(sql) => {
                    let found = self.sql_expr(f, sql);
                    if out.name.is_empty() && c.parts.len() == 1 {
                        out.name.clone_from(&found.name);
                    }
                    found
                }
                Part::Any(why) => {
                    let mut gap = self.gap_over(UnknownReason::Dynamic, &f.rel);
                    gap.subject.clone_from(why);
                    let mut g = Field::default();
                    g.gaps.insert(gap);
                    g
                }
                Part::Gap(why) => {
                    // Some column of this frame; the code does not say which.
                    let mut gap = self.gap_over(UnknownReason::NotFollowed, &f.rel);
                    gap.subject.clone_from(why);
                    let mut g = Field::default();
                    g.gaps.insert(gap);
                    g
                }
            };
            out.absorb(&found, usage.after(*role));
        }
        out
    }

    /// A SQL fragment over a DataFrame and its aliased sides.
    fn sql_expr(&mut self, f: &Frame, sql: &Lit) -> Field {
        let mut scope = self.scope(f);
        if scope.sources.is_empty() {
            scope.sources.push(Source {
                alias: None,
                path: Vec::new(),
                rel: f.rel.clone(),
                hidden: false,
            });
        }
        self.sql_text(sql, |r| r.sql.read_expr(sql, &scope, Usage::Identity))
    }

    /// A value used where Spark takes a column. `names`: strings name columns.
    fn col_of(&mut self, v: Val, names: bool) -> Col {
        match v {
            Val::Col(c) => c,
            Val::Str(s) if names => named(&s),
            Val::Str(_) | Val::Plain => Col::default(),
            Val::Dyn(_) if names => Col {
                parts: vec![(Part::Any(shorten(&self.subject)), Usage::Transformation)],
                ..Col::default()
            },
            _ => gap_col(&self.subject),
        }
    }

    fn select(&mut self, f: Frame, cols: Vec<Col>) -> Val {
        let mut out = Relation::default();
        for c in cols {
            // select("*", …) and select("s.*")
            if let [(Part::Name(n), Usage::Identity)] = c.parts.as_slice()
                && (n == "*" || n.ends_with(".*"))
            {
                let rel = match n.strip_suffix(".*") {
                    Some(side) => self.scope(&f).by_alias(side).map(|s| s.rel.clone()),
                    None => Some(f.rel.clone()),
                };
                let site = self.site();
                let all = match rel {
                    Some(rel) => star(self.b(), &[&rel], site),
                    None => Relation::opaque(UnknownReason::NotFollowed, n, site.line),
                };
                out.fields.extend(all.fields);
                out.open.extend(all.open);
                out.opaque = either(out.opaque.take(), all.opaque);
                continue;
            }
            let field = self.bind(&f, &c, Usage::Identity);
            out.fields.push(field);
        }
        out.absorb_rows_from(&f.rel.rows, &f.rel.row_gaps);
        frame(out)
    }

    fn filter(&mut self, mut f: Frame, c: Col) -> Val {
        let field = self.bind(&f, &c, Usage::Filter);
        f.rel.influence(&field, Usage::Filter);
        Val::Frame(Box::new(f))
    }

    fn sql_or_col(&mut self, v: Option<Val>) -> Col {
        match v {
            Some(Val::Str(sql)) => Col {
                name: String::new(),
                text: sql.to_string(),
                parts: vec![(Part::Sql(sql), Usage::Identity)],
            },
            Some(v) => self.col_of(v, true),
            None => Col::default(),
        }
    }

    fn names_of(&mut self, args: Vec<Val>) -> Option<Vec<Lit>> {
        flatten(args)
            .into_iter()
            .map(|v| match v {
                Val::Str(s) => Some(s),
                Val::Col(c) => match c.parts.as_slice() {
                    [(Part::Name(n), _)] => Some(n.clone()),
                    _ if c.name.is_empty() => None,
                    _ => Some(c.name.into()),
                },
                _ => None,
            })
            .collect()
    }

    /// The whole frame becomes unknown, keeping the columns it may hold.
    fn lost(&mut self, f: &Frame) -> Val {
        let rel = self.one_of(&[&f.rel]);
        // Said here: what comes out may never be written or shown.
        if let Some(gap) = &rel.opaque {
            let process = self.process();
            self.b().gap(process, gap, "");
        }
        frame(rel)
    }

    fn frame_method(&mut self, mut f: Frame, m: &str, args: Vec<Val>, kw: &[(Lit, Val)]) -> Val {
        let named_arg = |k: &str| kw.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        let count = args.len();
        self.b().work(f.rel.fields.len());
        if self.sql.b.full() {
            self.note(UnknownReason::Limit);
            return self.lost(&f);
        }
        match m {
            "distinct" => {
                self.as_one(&mut f.rel);
                Val::Frame(Box::new(f))
            }
            "cache" | "persist" | "unpersist" | "limit" | "coalesce" | "hint"
            | "checkpoint" | "localCheckpoint" | "sample" | "observe" | "offset" | "to" => {
                Val::Frame(Box::new(f))
            }
            "repartition" | "repartitionByRange" | "withWatermark" => {
                let mut names = flatten(args);
                if m == "withWatermark" {
                    names.truncate(1);
                }
                for v in names.into_iter().filter(|v| *v != Val::Plain) {
                    let c = self.col_of(v, true);
                    let field = self.bind(&f, &c, Usage::Window);
                    self.say_field(&field);
                }
                Val::Frame(Box::new(f))
            }
            // The values that are filled in are constants, but the columns
            // are named.
            "fillna" | "fill" | "replace" => {
                let subset = named_arg("subset").or_else(|| {
                    let at = if m == "replace" { 2 } else { 1 };
                    args.get(at).cloned()
                });
                let keys = match args.first() {
                    Some(Val::Dict(items)) if m != "replace" => {
                        items.iter().map(|(k, _)| k.clone()).collect()
                    }
                    _ => Vec::new(),
                };
                let names = subset.into_iter().chain(keys).collect();
                for n in self.names_of(names).unwrap_or_default() {
                    self.lookup(&f, &n);
                }
                Val::Frame(Box::new(f))
            }
            // `df.na.drop()` has no column to drop.
            "drop" | "dropna" | "dropDuplicates" | "drop_duplicates"
                if m != "drop"
                    || args.is_empty()
                    || kw.iter().any(|(k, _)| k == "subset" || k == "how")
                    || matches!(args.first(), Some(Val::Str(s)) if *s == "any" || *s == "all") =>
            {
                let subset = named_arg("subset").filter(|s| !args.contains(s));
                let names = self.names_of(
                    args.into_iter()
                        .chain(subset)
                        .filter(|a| *a != Val::Plain)
                        .collect(),
                );
                if names.is_none() {
                    return self.lost(&f);
                }
                let mut names = names.unwrap_or_default();
                names.retain(|n| *n != "any" && *n != "all");
                if names.is_empty() {
                    self.as_one(&mut f.rel);
                }
                for n in names {
                    let field = self.lookup(&f, &n);
                    f.rel.influence(&field, Usage::Filter);
                }
                Val::Frame(Box::new(f))
            }
            "drop"
                if args.iter().any(
                    |a| matches!(a, Val::Col(c) if matches!(c.parts.as_slice(), [(Part::Bound(_), _)])),
                ) =>
            {
                for a in flatten(args) {
                    match a {
                        Val::Col(c) => match c.parts.as_slice() {
                            [(Part::Bound(field), _)] => {
                                f.rel.remove_bound(self.sql.b, &c.name, field);
                                f.sides
                                    .retain(|(_, side)| !side.nodes().any(|n| field.origins.contains_key(&n)));
                            }
                            _ if !c.name.is_empty() => f.rel.remove(&c.name),
                            _ => return self.lost(&f),
                        },
                        Val::Str(n) => {
                            self.own(&n);
                            f.rel.remove(&n);
                        }
                        _ => return self.lost(&f),
                    }
                }
                Val::Frame(Box::new(f))
            }
            "drop" => match self.names_of(args) {
                Some(names) => {
                    for n in &names {
                        // Spark leaves out a column that is not there.
                        self.own(n);
                        f.rel.remove(n);
                        for (_, side) in &mut f.sides {
                            side.remove(n);
                        }
                    }
                    Val::Frame(Box::new(f))
                }
                None => self.lost(&f),
            },
            "alias" => match args.first() {
                Some(Val::Str(a)) => {
                    f.sides = vec![(a.into(), f.rel.clone())];
                    Val::Frame(Box::new(f))
                }
                _ => Val::Frame(Box::new(f)),
            },
            "select" => {
                let cols = flatten(args)
                    .into_iter()
                    .map(|v| self.col_of(v, true))
                    .collect();
                self.select(f, cols)
            }
            "selectExpr" => {
                let mut cols = Vec::new();
                for v in flatten(args) {
                    cols.push(match v {
                        Val::Str(s) if s.trim() == "*" => named(&"*".into()),
                        Val::Str(s) => Col {
                            name: String::new(),
                            parts: vec![(Part::Sql(s.clone()), Usage::Identity)],
                            text: String::new(),
                        },
                        _ => gap_col(&self.subject),
                    });
                }
                self.select(f, cols)
            }
            "filter" | "where" => {
                let c = self.sql_or_col(args.into_iter().next());
                self.filter(f, c)
            }
            "withColumn" => {
                let mut args = args.into_iter();
                match (args.next(), args.next()) {
                    (Some(Val::Str(name)), Some(v)) => {
                        self.own(&name);
                        let c = self.col_of(v, false);
                        let mut field = self.bind(&f, &c, Usage::Identity);
                        field.name = name.into();
                        self.put(&mut f, field);
                        Val::Frame(Box::new(f))
                    }
                    _ => self.lost(&f),
                }
            }
            "withColumns" => match args.into_iter().next() {
                Some(Val::Dict(items)) => {
                    let before = f.clone();
                    for (k, v) in items {
                        let Val::Str(name) = k else {
                            return self.lost(&f);
                        };
                        self.own(&name);
                        let c = self.col_of(v, false);
                        let mut field = self.bind(&before, &c, Usage::Identity);
                        field.name = name.into();
                        self.put(&mut f, field);
                    }
                    Val::Frame(Box::new(f))
                }
                _ => self.lost(&f),
            },
            "withColumnRenamed" => match args.as_slice() {
                [Val::Str(a), Val::Str(b)] => {
                    self.rename(&mut f, a, b);
                    Val::Frame(Box::new(f))
                }
                _ => self.lost(&f),
            },
            "withColumnsRenamed" => match args.into_iter().next() {
                Some(Val::Dict(items)) => {
                    for (k, v) in items {
                        match (k, v) {
                            (Val::Str(a), Val::Str(b)) => self.rename(&mut f, &a, &b),
                            _ => return self.lost(&f),
                        }
                    }
                    Val::Frame(Box::new(f))
                }
                _ => self.lost(&f),
            },
            "toDF" => match self.names_of(args) {
                Some(names) => {
                    let line = self.line;
                    for n in &names {
                        self.own(n);
                    }
                    let names: Vec<String> = names.iter().map(String::from).collect();
                    frame(f.rel.rename_all(&names, line))
                }
                None => self.lost(&f),
            },
            "orderBy" | "sort" | "sortWithinPartitions" => {
                for v in flatten(args) {
                    if v == Val::Plain {
                        continue;
                    }
                    let c = self.col_of(v, true);
                    let field = self.bind(&f, &c, Usage::Sort);
                    f.rel.influence(&field, Usage::Sort);
                }
                Val::Frame(Box::new(f))
            }
            "groupBy" | "groupby" | "rollup" | "cube" => {
                let keys = flatten(args)
                    .into_iter()
                    .map(|v| self.col_of(v, true))
                    .collect();
                Val::Grouped(Box::new(f), keys)
            }
            "agg" => self.grouped(f, &[], "agg", args),
            "join" | "crossJoin" => {
                let mut args = args.into_iter();
                let Some(Val::Frame(other)) = args.next() else {
                    return self.lost(&f);
                };
                let on = args.next().or_else(|| named_arg("on"));
                let how = match args.next().or_else(|| named_arg("how")) {
                    Some(Val::Str(s)) => s.to_lowercase().replace('_', ""),
                    None => "inner".into(),
                    Some(_) => String::new(),
                };
                self.join_frames(f, *other, on, &how)
            }
            "union" | "unionAll" => match args.into_iter().next() {
                Some(Val::Frame(o)) => {
                    let line = self.line;
                    frame(f.rel.union_by_position(o.rel, line))
                }
                _ => self.lost(&f),
            },
            "unionByName" => match args.into_iter().next() {
                Some(Val::Frame(o)) => {
                    // `allowMissingColumns=True`, or anything but no argument.
                    let same = kw.iter().all(|(k, _)| k == "other") && count == 1;
                    let rel = f.rel.union_by_name(self.sql.b, o.rel, same);
                    frame(rel)
                }
                _ => self.lost(&f),
            },
            "intersect" | "intersectAll" | "exceptAll" | "subtract" => {
                if let Some(Val::Frame(mut o)) = args.into_iter().next() {
                    self.as_one(&mut f.rel);
                    self.as_one(&mut o.rel);
                    f.rel.absorb_rows_from(&o.rel.rows, &o.rel.row_gaps);
                    for field in &o.rel.fields {
                        f.rel.influence(field, Usage::Filter);
                    }
                    Val::Frame(Box::new(f))
                } else {
                    self.lost(&f)
                }
            }
            "transform" => match args.into_iter().next() {
                Some(Val::Def(def)) => {
                    self.user_function(&def, vec![Val::Frame(Box::new(f))], kw.to_vec())
                }
                _ => self.lost(&f),
            },
            "writeTo" => match args.first() {
                Some(Val::Str(t)) => Val::Writer {
                    frame: Box::new(f),
                    table: Some(t.clone()),
                    how: Box::default(),
                },
                _ => {
                    self.note(UnknownReason::Dynamic);
                    Val::Plain
                }
            },
            "createOrReplaceTempView"
            | "createTempView"
            | "registerTempTable"
            | "createOrReplaceGlobalTempView"
            | "createGlobalTempView" => {
                match args.first() {
                    Some(Val::Str(n)) => {
                        self.own(n);
                        self.sql.locals.insert(n.to_lowercase(), f.rel);
                    }
                    _ => self.note(UnknownReason::Dynamic),
                }
                Val::Plain
            }
            "count" | "printSchema" | "explain" | "isEmpty" => {
                self.counted(&f.rel);
                Val::Plain
            }
            "show" => {
                self.looked_at(&f.rel);
                Val::Plain
            }
            "describe" | "summary" => {
                let names = self.names_of(args).unwrap_or_default();
                if names.is_empty() || m == "summary" {
                    self.looked_at(&f.rel);
                }
                if m == "describe" {
                    for n in names {
                        self.lookup(&f, &n);
                    }
                }
                Val::Plain
            }
            "collect" | "first" | "head" | "take" | "tail" | "toLocalIterator" | "toPandas"
            | "pandas_api" | "to_pandas_on_spark" | "to_koalas" | "toArrow" | "toJSON" => {
                self.pull(&f)
            }
            "foreach" | "foreachPartition" | "mapInPandas" | "mapInArrow" => {
                let rows = self.pull(&f);
                if self.run_on(&args, kw, &rows).is_none() {
                    self.unread_call(&[Val::Frame(Box::new(f))], &[]);
                    return self.opaque();
                }
                if m.starts_with("map") {
                    return self.lost(&f);
                }
                Val::Plain
            }
            _ => self.lost(&f),
        }
    }

    fn put(&mut self, f: &mut Frame, field: Field) {
        for (_, side) in &mut f.sides {
            side.remove(&field.name);
        }
        f.rel.set(field);
    }

    /// Renames a column. A name the source does not list leaves it as it is,
    /// as Spark does.
    fn rename(&mut self, f: &mut Frame, from: &Lit, to: &Lit) {
        let field = self.lookup(f, from);
        if field
            .gaps
            .iter()
            .any(|g| g.reason == UnknownReason::ColumnNotFound)
        {
            return;
        }
        self.own(to);
        f.rel.remove(from);
        f.rel.set(Field {
            name: to.to_string(),
            ..field
        });
    }

    fn join_frames(&mut self, a: Frame, b: Frame, on: Option<Val>, how: &str) -> Val {
        let line = self.line;
        let one_sided = ["semi", "leftsemi", "anti", "leftanti"].contains(&how);
        let mut sides = a.sides.clone();
        sides.extend(b.sides.clone());
        let keys = match on {
            Some(Val::Str(k)) => Some(vec![k]),
            Some(Val::List(items)) if items.iter().all(|v| matches!(v, Val::Str(_))) => {
                self.names_of(items)
            }
            Some(other) => {
                let both = Frame {
                    rel: a.rel.clone().beside(b.rel.clone()),
                    sides: sides.clone(),
                };
                let conds: Vec<Val> = match other {
                    Val::List(items) => items,
                    v => vec![v],
                };
                let mut rel = if one_sided {
                    let mut r = a.rel.clone();
                    r.absorb_rows_from(&b.rel.rows, &b.rel.row_gaps);
                    r.base = None;
                    r
                } else {
                    both.rel.clone()
                };
                for v in conds {
                    let c = self.col_of(v, true);
                    let field = self.bind(&both, &c, Usage::Join);
                    rel.influence(&field, Usage::Join);
                }
                return Val::Frame(Box::new(Frame {
                    rel,
                    sides: if one_sided { a.sides } else { sides },
                }));
            }
            None => None,
        };
        let Some(keys) = keys else {
            // A cross join.
            return Val::Frame(Box::new(Frame {
                rel: a.rel.beside(b.rel),
                sides,
            }));
        };
        let site = self.site();
        let mut left = a.rel.clone();
        let mut right = b.rel.clone();
        let mut merged = Vec::new();
        for k in &keys {
            let l = self.naming(k, |r| find_in(r.b(), &a.rel, k, site));
            let l = resolved(l, k, line);
            let r = self.naming(k, |r| find_in(r.b(), &b.rel, k, site));
            let r = resolved(r, k, line);
            left.influence(&l, Usage::Join);
            left.influence(&r, Usage::Join);
            let mut key = Field::named(k);
            // The key comes from the side whose rows are kept.
            match how {
                "right" | "rightouter" => key.absorb(&r, Usage::Identity),
                "outer" | "full" | "fullouter" | "" => {
                    key.absorb(&l, Usage::Identity);
                    key.absorb(&r, Usage::Identity);
                }
                _ => key.absorb(&l, Usage::Identity),
            }
            right.remove(k);
            merged.push(key);
        }
        let mut rel = if one_sided {
            left.absorb_rows_from(&right.rows, &right.row_gaps);
            left.base = None;
            left
        } else {
            left.beside(right)
        };
        if !one_sided {
            for key in merged {
                rel.set(key);
            }
        }
        Val::Frame(Box::new(Frame {
            rel,
            sides: if one_sided { a.sides } else { sides },
        }))
    }

    fn grouped(&mut self, f: Frame, keys: &[Col], m: &str, args: Vec<Val>) -> Val {
        let mut out = Relation::default();
        out.absorb_rows_from(&f.rel.rows, &f.rel.row_gaps);
        for k in keys {
            let field = self.bind(&f, k, Usage::Identity);
            out.influence(&field, Usage::GroupBy);
            out.fields.push(field);
        }
        let mut aggregates: Vec<Col> = Vec::new();
        match m {
            "agg" => {
                for v in flatten(args) {
                    match v {
                        Val::Dict(items) => {
                            for (k, v) in items {
                                match (k, v) {
                                    (Val::Str(c), Val::Str(a)) => {
                                        let v = self.spark_function(&a, vec![Val::Str(c)]);
                                        aggregates.push(self.col_of(v, true));
                                    }
                                    _ => aggregates.push(gap_col(&self.subject)),
                                }
                            }
                        }
                        v => aggregates.push(self.col_of(v, false)),
                    }
                }
            }
            "count" => out.fields.push(Field::named("count")),
            "sum" | "avg" | "mean" | "min" | "max" => {
                let names = self.names_of(args);
                match names {
                    Some(names) if !names.is_empty() => {
                        for n in names {
                            let v = self.spark_function(m, vec![Val::Str(n)]);
                            aggregates.push(self.col_of(v, true));
                        }
                    }
                    _ => return self.lost(&f),
                }
            }
            "applyInPandas" | "apply" | "applyInArrow" => {
                let rows = self.pull(&f);
                self.run_on(&args, &[], &rows);
                return self.lost(&f);
            }
            _ => return self.lost(&f),
        }
        for c in aggregates {
            let field = self.bind(&f, &c, Usage::Identity);
            out.fields.push(field);
        }
        frame(out)
    }

    // ---- Delta tables ----------------------------------------------------

    fn assignments(&mut self, v: Option<Val>) -> Option<Vec<(Lit, Col)>> {
        let Some(Val::Dict(items)) = v else {
            return None;
        };
        items
            .into_iter()
            .map(|(k, v)| {
                let name = match k {
                    Val::Str(s) => s,
                    Val::Col(c) if !c.name.is_empty() => c.name.into(),
                    _ => return None,
                };
                // `t.amount` names the target's own column.
                let name = name.respelled(super::graph::split_name(&name).pop()?);
                Some((name, self.sql_or_col(Some(v))))
            })
            .collect()
    }

    fn delta(
        &mut self,
        id: DatasetId,
        alias: Option<String>,
        m: &str,
        args: Vec<Val>,
        kw: &[(Lit, Val)],
    ) -> Val {
        let named_arg = |k: &str| kw.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        let own = |b: &Builder| {
            let rel = Relation::table(b, id);
            Frame {
                sides: alias.iter().map(|a| (a.clone(), rel.clone())).collect(),
                rel,
            }
        };
        match m {
            "alias" => match args.first() {
                Some(Val::Str(a)) => Val::Delta {
                    id,
                    alias: Some(a.into()),
                },
                _ => Val::Delta { id, alias },
            },
            "toDF" => Val::Frame(Box::new(own(self.sql.b))),
            "merge" => {
                let source = args.first().cloned().or_else(|| named_arg("source"));
                let on = args.get(1).cloned().or_else(|| named_arg("condition"));
                match source {
                    Some(Val::Frame(source)) => Val::Merge(Box::new(DeltaMerge {
                        target: id,
                        target_alias: alias,
                        source: *source,
                        on: self.sql_or_col(on),
                        actions: Vec::new(),
                        evolves: false,
                    })),
                    _ => {
                        self.note(UnknownReason::NotFollowed);
                        Val::Plain
                    }
                }
            }
            "update" => {
                let f = own(self.sql.b);
                // update(condition, set) or update(set=…)
                let set = named_arg("set")
                    .or_else(|| args.get(1).cloned())
                    .or_else(|| args.first().filter(|v| matches!(v, Val::Dict(_))).cloned());
                let cond = named_arg("condition")
                    .or_else(|| args.first().filter(|v| !matches!(v, Val::Dict(_))).cloned());
                let rows = match cond {
                    Some(c) => {
                        let c = self.sql_or_col(Some(c));
                        self.bind(&f, &c, Usage::Filter)
                    }
                    None => Field::default(),
                };
                match self.assignments(set) {
                    Some(sets) => {
                        for (name, c) in sets {
                            let mut field = self.bind(&f, &c, Usage::Identity);
                            field.absorb(&rows, Usage::Identity);
                            self.sets(id, &name);
                            let w = self.write_to(id);
                            self.b().write_field(w, &name, &field);
                        }
                    }
                    None => self.note(UnknownReason::NotFollowed),
                }
                Val::Plain
            }
            "delete" => {
                let f = own(self.sql.b);
                if let Some(c) = args.into_iter().next() {
                    let c = self.sql_or_col(Some(c));
                    let field = self.bind(&f, &c, Usage::Filter);
                    let mut rel = Relation::default();
                    rel.influence(&field, Usage::Filter);
                    let w = self.write_to(id);
                    self.b().write_rows(w, &rel);
                }
                Val::Plain
            }
            // deltalake
            "to_pandas" | "to_pyarrow_table" | "to_pyarrow_dataset" => {
                let f = own(self.sql.b);
                match named_arg("columns") {
                    Some(columns) => {
                        let p = Pulled {
                            rel: f.rel,
                            ..Pulled::default()
                        };
                        self.pick(p, columns)
                    }
                    None => self.pull(&f),
                }
            }
            "optimize" => Val::Delta { id, alias },
            "executeZOrderBy" | "z_order" => {
                let f = own(self.sql.b);
                for n in self.names_of(args).unwrap_or_default() {
                    self.lookup(&f, &n);
                }
                Val::Plain
            }
            "where" => {
                let f = own(self.sql.b);
                if let Some(Val::Str(sql)) = args.first() {
                    let field = self.sql_expr(&f, sql);
                    self.say_field(&field);
                }
                Val::Delta { id, alias }
            }
            _ => Val::Plain,
        }
    }

    /// A column of the target is set by name.
    fn sets(&mut self, target: DatasetId, name: &Lit) {
        self.own(name);
        let (process, line) = (self.process(), self.line);
        let node = self.b().column(target, name);
        self.b().column_use(node, process, line, false);
    }

    fn merge(&mut self, mut mg: DeltaMerge, m: &str, args: Vec<Val>, kw: &[(Lit, Val)]) -> Val {
        let named_arg = |k: &str| kw.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        let is_map = |v: &&Val| matches!(v, Val::Dict(_));
        let condition = named_arg("condition").or_else(|| {
            args.iter()
                .find(|v| matches!(v, Val::Str(_) | Val::Col(_)))
                .cloned()
        });
        if let Some(c) = condition.filter(|v| *v != Val::Plain) {
            let c = self.sql_or_col(Some(c));
            mg.actions.push(Action::When(c));
        }
        let set = named_arg("set")
            .or_else(|| named_arg("values"))
            .or_else(|| args.iter().find(is_map).cloned());
        match m {
            "whenMatchedUpdateAll" => mg.actions.push(Action::Update(None)),
            "whenNotMatchedInsertAll" => mg.actions.push(Action::Insert(None)),
            "whenMatchedUpdate" | "whenNotMatchedBySourceUpdate" | "whenNotMatchedInsert" => {
                match self.assignments(set) {
                    Some(sets) if m == "whenNotMatchedInsert" => {
                        mg.actions.push(Action::Insert(Some(sets)));
                    }
                    Some(sets) => mg.actions.push(Action::Update(Some(sets))),
                    None => self.note(UnknownReason::NotFollowed),
                }
            }
            "whenMatchedDelete" | "whenNotMatchedBySourceDelete" => {}
            "withSchemaEvolution" => mg.evolves = true,
            "execute" => {
                self.run_merge(&mg);
                return Val::Plain;
            }
            _ => {
                self.note(UnknownReason::NotFollowed);
                return Val::Plain;
            }
        }
        Val::Merge(Box::new(mg))
    }

    fn run_merge(&mut self, mg: &DeltaMerge) {
        let target = Relation::table(self.sql.b, mg.target);
        let mut sides: Vec<(String, Relation)> = mg
            .target_alias
            .iter()
            .map(|a| (a.clone(), target.clone()))
            .collect();
        sides.extend(mg.source.sides.clone());
        let both = Frame {
            rel: target.clone().beside(mg.source.rel.clone()),
            sides,
        };
        let mut rows = Relation::default();
        rows.absorb_rows_from(&mg.source.rel.rows, &mg.source.rel.row_gaps);
        let on = self.bind(&both, &mg.on, Usage::Join);
        rows.influence(&on, Usage::Join);
        let w = self.write_to(mg.target);
        for a in &mg.actions {
            match a {
                Action::When(c) => {
                    let field = self.bind(&both, c, Usage::Filter);
                    rows.influence(&field, Usage::Filter);
                }
                Action::Update(None) | Action::Insert(None) => {
                    let site = self.site();
                    let mut all = star(self.b(), &[&mg.source.rel], site);
                    all.rows.clear();
                    if target.closed() && !target.fields.is_empty() && !mg.evolves {
                        all.fields.retain(|f| {
                            target
                                .fields
                                .iter()
                                .any(|t| t.name.eq_ignore_ascii_case(&f.name))
                        });
                    }
                    self.carried(&all);
                    star(self.b(), &[&target], site);
                    self.b().write_by_name(w, &all);
                }
                Action::Update(Some(sets)) => {
                    for (name, c) in sets {
                        let field = self.bind(&both, c, Usage::Identity);
                        self.sets(mg.target, name);
                        self.b().write_field(w, name, &field);
                    }
                }
                // An insert can only read the source.
                Action::Insert(Some(sets)) => {
                    for (name, c) in sets {
                        let field = self.bind(&mg.source, c, Usage::Identity);
                        self.sets(mg.target, name);
                        self.b().write_field(w, name, &field);
                    }
                }
            }
        }
        self.b().write_rows(w, &rows);
    }
}

/// A text as far as it is known.
fn said(v: &Val) -> String {
    match v {
        Val::Str(s) => s.to_string(),
        Val::Dyn(s) => s.clone(),
        _ => String::new(),
    }
}

fn frame(rel: Relation) -> Val {
    Val::Frame(Box::new(Frame {
        rel,
        sides: Vec::new(),
    }))
}

fn named(n: &Lit) -> Col {
    Col {
        name: super::graph::split_name(n).pop().unwrap_or_default(),
        parts: vec![(Part::Name(n.clone()), Usage::Identity)],
        text: String::new(),
    }
}

fn gap_col(subject: &str) -> Col {
    Col {
        name: String::new(),
        parts: vec![(Part::Gap(shorten(subject)), Usage::Transformation)],
        text: String::new(),
    }
}

/// The column now feeds a computation.
fn raise(mut c: Col, usage: Usage) -> Col {
    for (_, u) in &mut c.parts {
        *u = usage.after(*u);
    }
    c
}

/// `select(["a", "b"])` is `select("a", "b")`.
fn flatten(args: Vec<Val>) -> Vec<Val> {
    let mut out = Vec::new();
    for a in args {
        match a {
            Val::List(items) => out.extend(items),
            v => out.push(v),
        }
    }
    out
}

/// Every text a value holds.
fn texts_in(v: &Val, out: &mut Vec<Lit>) {
    if out.len() >= MAX_LITERALS {
        return;
    }
    let mut keep = |s: &Lit| {
        if !s.trim().is_empty() {
            out.push(s.clone());
        }
    };
    match v {
        Val::Str(s) => keep(s),
        Val::Col(c) => {
            for (part, _) in &c.parts {
                if let Part::Name(s) | Part::Sql(s) = part {
                    keep(s);
                }
            }
        }
        Val::List(items) => items.iter().for_each(|v| texts_in(v, out)),
        Val::Dict(items) => {
            for (k, v) in items {
                texts_in(k, out);
                texts_in(v, out);
            }
        }
        _ => {}
    }
}

/// The column names in an argument that takes them.
fn names_in(v: &Val, keys: bool, out: &mut Vec<Lit>, unsure: &mut bool) {
    match v {
        Val::Str(s) => out.push(s.clone()),
        Val::Col(c) => {
            for (part, _) in &c.parts {
                if let Part::Name(s) = part {
                    out.push(s.clone());
                }
            }
        }
        Val::List(items) => items.iter().for_each(|v| names_in(v, keys, out, unsure)),
        Val::Dict(items) => {
            for (k, v) in items {
                names_in(k, keys, out, unsure);
                if !keys && let Val::Col(_) = v {
                    names_in(v, keys, out, unsure);
                }
            }
        }
        Val::Dyn(_) | Val::Opaque(_) => *unsure = true,
        _ => {}
    }
}

/// Whether a value lets the code that gets it read a table; `gap` gets which.
fn handed(v: &Val, gap: &mut Gap) -> bool {
    match v {
        Val::Frame(f) | Val::Grouped(f, _) => gap.over(&f.rel),
        Val::Rows(p) => gap.over(&p.rel),
        Val::Writer { frame, .. } => gap.over(&frame.rel),
        Val::Delta { id, .. } => gap.tables.push(*id),
        // Code that gets the session can read any table.
        Val::Def(_) | Val::Spark => {}
        Val::List(items) => return items.iter().fold(false, |any, v| handed(v, gap) | any),
        Val::Dict(items) => {
            return items.iter().fold(false, |any, (_, v)| handed(v, gap) | any);
        }
        _ => return false,
    }
    true
}

/// The text of the functions in a value.
fn code_in(v: &Val, out: &mut String) {
    match v {
        Val::Def(d) => {
            out.push_str(&d.text);
            out.push('\n');
        }
        Val::List(items) => items.iter().for_each(|v| code_in(v, out)),
        Val::Dict(items) => items.iter().for_each(|(_, v)| code_in(v, out)),
        _ => {}
    }
}

/// What the names in code that is not followed stand for, through the
/// functions it names as well.
fn captured(env: &Env, code: &str) -> Vec<Val> {
    let mut out = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut todo = vec![code.to_string()];
    while let Some(code) = todo.pop() {
        for word in code.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
            if word.is_empty() || seen.contains(word) {
                continue;
            }
            let Some(v) = env.get(word) else { continue };
            seen.insert(word.to_string());
            if matches!(v, Val::Plain | Val::Spark | Val::Path(_)) {
                continue;
            }
            let mut inner = String::new();
            code_in(v, &mut inner);
            if !inner.is_empty() {
                todo.push(inner);
            }
            out.push(v.clone());
        }
    }
    out
}

fn holds_data(v: &Val) -> bool {
    match v {
        Val::Frame(_) | Val::Grouped(..) | Val::Rows(_) | Val::Writer { .. } => true,
        Val::Delta { .. } => true,
        Val::List(items) => items.iter().any(holds_data),
        Val::Dict(items) => items.iter().any(|(_, v)| holds_data(v)),
        _ => false,
    }
}

fn nodes_in(v: &Val, out: &mut Vec<NodeId>) {
    match v {
        Val::Drawn(n) => out.extend(n),
        Val::Rows(p) => out.extend(p.rel.nodes()),
        Val::List(items) => items.iter().for_each(|v| nodes_in(v, out)),
        Val::Dict(items) => items.iter().for_each(|(_, v)| nodes_in(v, out)),
        _ => {}
    }
}

/// Whether data is spelled out in the code. If not, the gap gets what it may
/// come from.
fn written_out(v: &Val, gap: &mut Gap) -> bool {
    match v {
        Val::Plain | Val::Str(_) => true,
        Val::List(items) => items.iter().fold(true, |all, v| written_out(v, gap) & all),
        Val::Dict(items) => items
            .iter()
            .fold(true, |all, (_, v)| written_out(v, gap) & all),
        Val::Rows(p) => {
            gap.over(&p.rel);
            false
        }
        Val::Drawn(n) => {
            gap.candidates.extend(n);
            false
        }
        _ => false,
    }
}
