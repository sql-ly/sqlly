//! Dynamic JSON Explorer: the pure half of the Cell Details JSON tools.
//!
//! Path breadcrumbs, value lookup by viewer path, KQL generation for the
//! focused node (through `sqlly_lang::kql::json_path`), the schema census
//! over the rows already loaded in the grid, and the heuristic sensitive-key
//! check. The rendering lives in `structured_data_viewer`.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;
use sqlly_lang::kql::json_path::{
    self, Cast, Literal, PathAction, PathError, Segment, WhereOp, parse_viewer_path, to_viewer_path,
};
use sqlly_lang::sqlmodel::DatabaseType;

use crate::structured_data::JsonType;

/// Whether the Generate KQL footer is offered for a JSON cell: always for a
/// Kusto `dynamic` column, and for any JSON cell when the tab runs KQL.
pub fn kql_tools_enabled(column_type: &str, engine: Option<DatabaseType>) -> bool {
    column_type.trim().eq_ignore_ascii_case("dynamic") || tab_is_kql(engine)
}

/// Whether results from `engine` came from a KQL tab.
///
/// Every JSON cell on a Kusto tab gets the KQL tools, not only `dynamic`
/// columns.
pub fn tab_is_kql(engine: Option<DatabaseType>) -> bool {
    engine.is_some_and(|e| e.is_kql())
}

/// One clickable breadcrumb segment: its label and the viewer path it
/// focuses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Crumb {
    pub label: String,
    pub path: String,
}

/// Breadcrumb segments for a viewer path: `$`, then one per key or index.
/// Odd keys keep their quoted form (`["c d"]`) so the label is unambiguous.
pub fn breadcrumb(path: &str) -> Vec<Crumb> {
    let Some(segments) = parse_viewer_path(path) else {
        return vec![Crumb {
            label: path.to_string(),
            path: path.to_string(),
        }];
    };
    let mut crumbs = vec![Crumb {
        label: "$".to_string(),
        path: "$".to_string(),
    }];
    for end in 1..=segments.len() {
        let prefix = to_viewer_path(&segments[..end]);
        let label = match &segments[end - 1] {
            Segment::Key(k) => {
                let one = to_viewer_path(std::slice::from_ref(&segments[end - 1]));
                // `$.key` → `key`; `$["c d"]` → `["c d"]`.
                one.strip_prefix("$.")
                    .map(str::to_string)
                    .unwrap_or_else(|| one.strip_prefix('$').unwrap_or(k).to_string())
            }
            Segment::Index(i) => format!("[{i}]"),
            Segment::AllElements => "[*]".to_string(),
        };
        crumbs.push(Crumb {
            label,
            path: prefix,
        });
    }
    crumbs
}

/// The value at `segments` inside `root`. `[*]` reads the first element, so
/// a census path focuses a representative entry. `None` when the path is
/// missing from this value (as opposed to present and `null`).
pub fn value_at<'a>(root: &'a Value, segments: &[Segment]) -> Option<&'a Value> {
    let mut cur = root;
    for seg in segments {
        cur = match (seg, cur) {
            (Segment::Key(k), Value::Object(map)) => map.get(k)?,
            (Segment::Index(i), Value::Array(arr)) => arr.get(*i)?,
            (Segment::AllElements, Value::Array(arr)) => arr.first()?,
            _ => return None,
        };
    }
    Some(cur)
}

/// The tree path that shows `segments` in this value: `[*]` becomes `[0]`.
pub fn tree_path_for(segments: &[Segment]) -> String {
    let concrete: Vec<Segment> = segments
        .iter()
        .map(|s| match s {
            Segment::AllElements => Segment::Index(0),
            other => other.clone(),
        })
        .collect();
    to_viewer_path(&concrete)
}

/// `segments` with its last index replaced by `[*]` (every element of that
/// array instead of one entry). `None` when the path has no index.
pub fn all_elements_variant(segments: &[Segment]) -> Option<Vec<Segment>> {
    let pos = segments
        .iter()
        .rposition(|s| matches!(s, Segment::Index(_)))?;
    let mut out = segments.to_vec();
    out[pos] = Segment::AllElements;
    Some(out)
}

/// The stage the Generate KQL footer writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KqlMode {
    Extend,
    Where,
    MvExpand,
    BagUnpack,
    BagKeys,
}

impl KqlMode {
    pub const ALL: [KqlMode; 5] = [
        KqlMode::Extend,
        KqlMode::Where,
        KqlMode::MvExpand,
        KqlMode::BagUnpack,
        KqlMode::BagKeys,
    ];

    /// The KQL operator the mode writes (an identifier, not translated).
    pub fn label(self) -> &'static str {
        match self {
            KqlMode::Extend => "extend",
            KqlMode::Where => "where",
            KqlMode::MvExpand => "mv-expand",
            KqlMode::BagUnpack => "bag_unpack",
            KqlMode::BagKeys => "bag_keys",
        }
    }

    /// Whether the mode applies to a node of `ty` (`None`: missing here).
    /// A missing path allows every mode: the census found it in other rows.
    pub fn applies_to(self, ty: Option<JsonType>) -> bool {
        match (self, ty) {
            (_, None) => true,
            (KqlMode::Extend, _) => true,
            (KqlMode::Where, Some(t)) => !matches!(t, JsonType::Object | JsonType::Array(_)),
            (KqlMode::MvExpand, Some(t)) => matches!(t, JsonType::Array(_)),
            (KqlMode::BagUnpack | KqlMode::BagKeys, Some(t)) => t == JsonType::Object,
        }
    }

    /// The mode a newly focused node starts in.
    pub fn default_for(ty: Option<JsonType>) -> Self {
        match ty {
            Some(JsonType::Array(_)) => KqlMode::MvExpand,
            _ => KqlMode::Extend,
        }
    }
}

/// The casts the footer offers, after "None".
pub const CASTS: [Cast; 6] = [
    Cast::ToString,
    Cast::ToInt,
    Cast::ToLong,
    Cast::ToReal,
    Cast::ToDateTime,
    Cast::ToBool,
];

/// The cast a newly focused scalar starts with. A dynamic property stays
/// `dynamic` without one, which trips up `sum()` and comparisons, so the
/// footer suggests the cast that matches the sampled value.
pub fn default_cast(value: Option<&Value>) -> Option<Cast> {
    match value? {
        Value::String(_) => Some(Cast::ToString),
        Value::Number(n) if n.is_i64() || n.is_u64() => Some(Cast::ToLong),
        Value::Number(_) => Some(Cast::ToReal),
        Value::Bool(_) => Some(Cast::ToBool),
        _ => None,
    }
}

/// The longest Where value the footer prefills, in bytes. A longer string
/// (a base64 payload, a stack trace) would be copied into the value box and
/// the preview and laid out on every frame, and the stage it wrote would
/// not fit a query.
pub const WHERE_VALUE_MAX_BYTES: usize = 4 * 1024;

/// Text prefilled into the Where value box for the focused value; `None`
/// for containers and null (null compares with `isnull`). The flag is set
/// when a string was cut to its first [`WHERE_VALUE_MAX_BYTES`]: the stage
/// then matches the start of the value (`startswith`), since `==` on a cut
/// value would match nothing.
pub fn where_prefill(value: Option<&Value>) -> Option<(String, bool)> {
    match value? {
        Value::String(s) if s.len() > WHERE_VALUE_MAX_BYTES => {
            let mut end = WHERE_VALUE_MAX_BYTES;
            while !s.is_char_boundary(end) {
                end -= 1;
            }
            Some((s[..end].to_string(), true))
        }
        Value::String(s) => Some((s.clone(), false)),
        Value::Number(n) => Some((n.to_string(), false)),
        Value::Bool(b) => Some((b.to_string(), false)),
        _ => None,
    }
}

/// `text` for a one-line display: at most `max_chars` characters, with an
/// ellipsis when cut. The generated stage itself is never shortened.
pub fn display_excerpt(text: &str, max_chars: usize) -> std::borrow::Cow<'_, str> {
    match text.char_indices().nth(max_chars) {
        Some((end, _)) => std::borrow::Cow::Owned(format!("{}\u{2026}", &text[..end])),
        None => std::borrow::Cow::Borrowed(text),
    }
}

/// The literal for typed Where text, read by the focused node's type: a
/// number node parses as long or real, a bool node as bool, anything else
/// (or text that does not parse) is a string.
pub fn literal_for(text: &str, ty: Option<JsonType>) -> Literal {
    let trimmed = text.trim();
    match ty {
        Some(JsonType::Number) => {
            if let Ok(n) = trimmed.parse::<i64>() {
                return Literal::Long(n);
            }
            if let Ok(r) = trimmed.parse::<f64>() {
                return Literal::Real(r);
            }
        }
        Some(JsonType::Bool) => match trimmed {
            "true" => return Literal::Bool(true),
            "false" => return Literal::Bool(false),
            _ => {}
        },
        _ => {}
    }
    Literal::String(text.to_string())
}

/// Everything the footer needs to write one stage.
#[derive(Debug, Clone, PartialEq)]
pub struct KqlRequest<'a> {
    pub column: &'a str,
    pub segments: &'a [Segment],
    pub mode: KqlMode,
    /// The focused node's type; `None` when it is missing from this value.
    pub node_type: Option<JsonType>,
    /// Alias box text (empty → the default alias).
    pub alias: &'a str,
    pub cast: Option<Cast>,
    /// Where value box text.
    pub value: &'a str,
    /// The value box holds only the start of a long string: compare with
    /// `startswith` instead of `==`.
    pub value_is_prefix: bool,
}

/// The `PathAction` for a request.
pub fn action_for(req: &KqlRequest<'_>) -> PathAction {
    let alias = (!req.alias.trim().is_empty()).then(|| req.alias.trim().to_string());
    match req.mode {
        KqlMode::Extend => PathAction::Extend {
            alias,
            cast: req.cast,
        },
        KqlMode::Where if req.node_type == Some(JsonType::Null) => PathAction::Where {
            op: WhereOp::IsNull,
            value: None,
            cast: None,
        },
        KqlMode::Where if req.value_is_prefix => PathAction::Where {
            op: WhereOp::StartsWith,
            value: Some(Literal::String(req.value.to_string())),
            cast: req.cast,
        },
        KqlMode::Where => PathAction::Where {
            op: WhereOp::Equal,
            value: Some(literal_for(req.value, req.node_type)),
            cast: req.cast,
        },
        KqlMode::MvExpand => PathAction::MvExpand {
            alias,
            cast: req.cast,
        },
        KqlMode::BagUnpack => PathAction::BagUnpack { prefix: None },
        KqlMode::BagKeys => PathAction::BagKeys { alias },
    }
}

/// The generated stage(s) for a request.
pub fn generate(req: &KqlRequest<'_>) -> Result<String, PathError> {
    json_path::generate(req.column, req.segments, &action_for(req))
}

/// Key fragments that suggest a secret or personal data. A heuristic for a
/// copy warning, never a classification.
const SENSITIVE_KEY_PARTS: &[&str] = &[
    "password",
    "passwd",
    "pwd",
    "token",
    "secret",
    "ssn",
    "email",
    "apikey",
    "accesskey",
    "privatekey",
    "credential",
    "creditcard",
    "cardnumber",
    "phone",
];

/// Whether a key name looks sensitive (case, `_` and `-` ignored).
pub fn is_sensitive_key(key: &str) -> bool {
    let norm: String = key
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    !norm.is_empty() && SENSITIVE_KEY_PARTS.iter().any(|p| norm.contains(p))
}

/// The first sensitive-looking key on the path to the copied value, or
/// (for an object/array) among the keys inside it, scanning at most
/// `budget` entries. `None` when nothing looks sensitive.
pub fn sensitive_key(segments: &[Segment], value: Option<&Value>) -> Option<String> {
    for seg in segments {
        if let Segment::Key(k) = seg
            && is_sensitive_key(k)
        {
            return Some(k.clone());
        }
    }
    let mut budget = 5_000usize;
    value.and_then(|v| sensitive_key_inside(v, &mut budget))
}

fn sensitive_key_inside(value: &Value, budget: &mut usize) -> Option<String> {
    match value {
        Value::Object(map) => {
            for (k, child) in map {
                if *budget == 0 {
                    return None;
                }
                *budget -= 1;
                if is_sensitive_key(k) {
                    return Some(k.clone());
                }
                if let Some(found) = sensitive_key_inside(child, budget) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(arr) => {
            for child in arr {
                if *budget == 0 {
                    return None;
                }
                *budget -= 1;
                if let Some(found) = sensitive_key_inside(child, budget) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Schema census
// ---------------------------------------------------------------------------

/// Most loaded rows one census reads.
pub const CENSUS_MAX_ROWS: usize = 10_000;
/// Most distinct paths one census tracks; later paths are counted as
/// dropped, not silently lost.
pub const CENSUS_MAX_PATHS: usize = 2_000;
/// Deepest nesting the census walks.
pub const CENSUS_MAX_DEPTH: usize = 32;
/// Array elements read per array (lengths still use the full array).
pub const CENSUS_MAX_ELEMENTS: usize = 200;
/// Most JSON nodes one census visits across all rows. Depth and array caps
/// bound one path, not a whole result: 10,000 rows of wide documents would
/// otherwise walk for minutes. Past it the census stops reading rows.
pub const CENSUS_MAX_NODES: usize = 2_000_000;
/// Most cell text (bytes) handed to one census. The cells are copied off the
/// result on the UI thread, so this bounds that copy; later rows are left
/// out and `rows_sampled` says how many were read.
pub const CENSUS_MAX_BYTES: usize = 64 * 1024 * 1024;
/// Most distinct paths past [`CENSUS_MAX_PATHS`] that are remembered, so the
/// "not listed" count is of paths, not of visits.
const CENSUS_MAX_DROPPED_TRACKED: usize = 10_000;

/// What the census saw at one path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CensusPath {
    /// Viewer path with `[*]` for array elements (`$.items[*].name`).
    pub path: String,
    /// Rows in which the path exists (with any value, null included).
    pub rows_present: usize,
    /// Rows in which the path holds `null`.
    pub rows_null: usize,
    /// Type names observed (`null` excluded; arrays as `array`).
    pub types: BTreeSet<&'static str>,
    /// Shortest and longest array seen here.
    pub array_len: Option<(usize, usize)>,
}

impl CensusPath {
    /// Share of parsed rows holding the path, 0–100.
    pub fn percent_present(&self, rows_parsed: usize) -> f64 {
        if rows_parsed == 0 {
            0.0
        } else {
            self.rows_present as f64 * 100.0 / rows_parsed as f64
        }
    }

    /// Share of parsed rows holding `null` here, 0–100.
    pub fn percent_null(&self, rows_parsed: usize) -> f64 {
        if rows_parsed == 0 {
            0.0
        } else {
            self.rows_null as f64 * 100.0 / rows_parsed as f64
        }
    }

    /// The census list's Present cell (`100%`).
    pub fn present_cell(&self, rows_parsed: usize) -> String {
        format!("{:.0}%", self.percent_present(rows_parsed))
    }

    /// The census list's Null cell: a share like Present, `0%` when no row
    /// held null (never blank).
    pub fn null_cell(&self, rows_parsed: usize) -> String {
        format!("{:.0}%", self.percent_null(rows_parsed))
    }

    /// The census list's Array length cell: `3`, `1–4`, or a dash when the
    /// path never held an array.
    pub fn array_len_cell(&self) -> String {
        match self.array_len {
            Some((lo, hi)) if lo == hi => lo.to_string(),
            Some((lo, hi)) => format!("{lo}\u{2013}{hi}"),
            None => "\u{2014}".to_string(),
        }
    }

    /// More than one non-null type at this path.
    pub fn is_mixed(&self) -> bool {
        self.types.len() > 1
    }

    /// The census list's Path cell: the path below the column's root, as
    /// written after the column name (`TotalDamages`, `Details.Location`,
    /// `items[*].name`); the root itself stays `$`.
    pub fn label(&self) -> &str {
        match self.path.as_str() {
            "$" => "$",
            path => path
                .strip_prefix("$.")
                .or_else(|| path.strip_prefix('$'))
                .unwrap_or(path),
        }
    }
}

/// The census over a column's loaded rows.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Census {
    /// Loaded rows read (non-null cells and nulls alike).
    pub rows_sampled: usize,
    /// Rows whose cell parsed as JSON.
    pub rows_parsed: usize,
    /// Non-null cells that were not valid JSON.
    pub rows_invalid: usize,
    /// Paths in first-seen order.
    pub paths: Vec<CensusPath>,
    /// Distinct paths past [`CENSUS_MAX_PATHS`] that were not tracked (each
    /// counted once, however many rows held it; at most
    /// `CENSUS_MAX_DROPPED_TRACKED`).
    pub paths_dropped: usize,
}

impl Census {
    /// Whether any path ever held an array (the Array length column is
    /// only worth its width then).
    pub fn any_arrays(&self) -> bool {
        self.paths.iter().any(|p| p.array_len.is_some())
    }
}

#[derive(Default)]
struct PathAcc {
    order: usize,
    present: usize,
    null: usize,
    types: BTreeSet<&'static str>,
    array_len: Option<(usize, usize)>,
    last_row: Option<usize>,
    last_null_row: Option<usize>,
}

/// The cells of `column` a census reads, copied off the loaded rows: at most
/// [`CENSUS_MAX_ROWS`] rows and about [`CENSUS_MAX_BYTES`] of text (the row
/// that crosses the budget is the last one taken).
pub fn census_cells(rows: &[Vec<sqlly_core::CellValue>], column: usize) -> Vec<Option<String>> {
    use sqlly_core::CellValue;
    let mut bytes = 0usize;
    let mut cells = Vec::new();
    for row in rows.iter().take(CENSUS_MAX_ROWS) {
        if bytes >= CENSUS_MAX_BYTES {
            break;
        }
        let cell = match row.get(column) {
            None | Some(CellValue::Null) => None,
            Some(CellValue::String(s)) => Some(s.clone()),
            Some(other) => Some(crate::cell_detail_model::display_text(other)),
        };
        bytes += cell.as_ref().map_or(0, String::len);
        cells.push(cell);
    }
    cells
}

/// Survey `cells` (one loaded row each; `None` for SQL NULL). Reads at most
/// [`CENSUS_MAX_ROWS`]; never fetches anything.
#[cfg(test)]
pub fn census<'a>(cells: impl IntoIterator<Item = Option<&'a str>>) -> Census {
    census_until(cells, &std::sync::atomic::AtomicBool::new(false))
}

/// [`census`] that gives up between rows once `cancel` is set (the panel
/// moved to another column or closed) or the node budget
/// ([`CENSUS_MAX_NODES`]) is spent; `rows_sampled` says how far it got.
pub fn census_until<'a>(
    cells: impl IntoIterator<Item = Option<&'a str>>,
    cancel: &std::sync::atomic::AtomicBool,
) -> Census {
    let mut out = Census::default();
    let mut walk = CensusWalk {
        acc: BTreeMap::new(),
        dropped: std::collections::HashSet::new(),
        nodes_left: CENSUS_MAX_NODES,
        path: String::from("$"),
        row: 0,
    };
    for cell in cells.into_iter().take(CENSUS_MAX_ROWS) {
        if walk.nodes_left == 0 || cancel.load(std::sync::atomic::Ordering::Relaxed) {
            break;
        }
        walk.row = out.rows_sampled;
        out.rows_sampled += 1;
        let Some(text) = cell else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(text.trim()) else {
            out.rows_invalid += 1;
            continue;
        };
        out.rows_parsed += 1;
        walk.path.truncate(1);
        walk.visit(&value, 0);
    }
    out.paths_dropped = walk.dropped.len();
    let mut paths: Vec<(usize, CensusPath)> = walk
        .acc
        .into_iter()
        .map(|(path, a)| {
            (
                a.order,
                CensusPath {
                    path,
                    rows_present: a.present,
                    rows_null: a.null,
                    types: a.types,
                    array_len: a.array_len,
                },
            )
        })
        .collect();
    paths.sort_by_key(|(order, _)| *order);
    out.paths = paths.into_iter().map(|(_, p)| p).collect();
    out
}

/// One census pass: the paths seen so far and the path of the node being
/// visited, kept in one buffer so a visit allocates only for a new path.
struct CensusWalk {
    acc: BTreeMap<String, PathAcc>,
    /// Distinct paths met after the cap (itself capped: see
    /// [`CENSUS_MAX_DROPPED_TRACKED`]).
    dropped: std::collections::HashSet<String>,
    nodes_left: usize,
    path: String,
    row: usize,
}

impl CensusWalk {
    fn visit(&mut self, value: &Value, depth: usize) {
        if self.nodes_left == 0 {
            return;
        }
        self.nodes_left -= 1;
        if !self.acc.contains_key(self.path.as_str()) {
            if self.acc.len() >= CENSUS_MAX_PATHS {
                // Count the path once, however many rows and array
                // elements hold it.
                if self.dropped.len() < CENSUS_MAX_DROPPED_TRACKED
                    && !self.dropped.contains(self.path.as_str())
                {
                    self.dropped.insert(self.path.clone());
                }
                return;
            }
            let order = self.acc.len();
            self.acc.insert(
                self.path.clone(),
                PathAcc {
                    order,
                    ..Default::default()
                },
            );
        }
        let row = self.row;
        let Some(entry) = self.acc.get_mut(self.path.as_str()) else {
            return;
        };
        if entry.last_row != Some(row) {
            entry.last_row = Some(row);
            entry.present += 1;
        }
        match value {
            Value::Null => {
                if entry.last_null_row != Some(row) {
                    entry.last_null_row = Some(row);
                    entry.null += 1;
                }
            }
            other => {
                entry.types.insert(JsonType::of(other).name());
            }
        }
        if let Value::Array(arr) = value {
            let len = arr.len();
            entry.array_len = Some(match entry.array_len {
                Some((lo, hi)) => (lo.min(len), hi.max(len)),
                None => (len, len),
            });
        }
        if depth >= CENSUS_MAX_DEPTH {
            return;
        }
        let parent_len = self.path.len();
        match value {
            Value::Object(map) => {
                for (k, child) in map {
                    crate::structured_data::push_json_child_path(&mut self.path, k);
                    self.visit(child, depth + 1);
                    self.path.truncate(parent_len);
                }
            }
            Value::Array(arr) => {
                self.path.push_str("[*]");
                for child in arr.iter().take(CENSUS_MAX_ELEMENTS) {
                    self.visit(child, depth + 1);
                }
                self.path.truncate(parent_len);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn scalars_start_with_the_matching_cast() {
        let v = |text: &str| serde_json::from_str::<Value>(text).unwrap();
        assert_eq!(default_cast(Some(&v("6200000"))), Some(Cast::ToLong));
        assert_eq!(default_cast(Some(&v("1.5"))), Some(Cast::ToReal));
        assert_eq!(default_cast(Some(&v("\"TEXAS\""))), Some(Cast::ToString));
        assert_eq!(default_cast(Some(&v("true"))), Some(Cast::ToBool));
        assert_eq!(default_cast(Some(&v("{}"))), None);
        assert_eq!(default_cast(Some(&v("null"))), None);
        assert_eq!(default_cast(None), None);
    }

    use super::*;
    use crate::structured_data::{StructuredDataKind, StructuredNode, build_tree};

    fn all_paths(node: &StructuredNode, out: &mut Vec<String>) {
        if !node.is_truncation_marker() {
            out.push(node.path.clone());
        }
        for c in &node.children {
            all_paths(c, out);
        }
    }

    #[test]
    fn every_viewer_path_round_trips_through_the_kql_parser() {
        let json = r#"{"a":{"b":[1,2,{"c d":"x","q\"uote":1,"back\\slash":2,"nl\nkey":3,"ünï":4}]},"n":null,"_ok9":true,"9lead":0,"":1}"#;
        let tree = build_tree(json, StructuredDataKind::Json).unwrap();
        let mut paths = Vec::new();
        all_paths(&tree, &mut paths);
        assert!(paths.len() > 10);
        let root: Value = serde_json::from_str(json).unwrap();
        for path in paths {
            let segs = parse_viewer_path(&path).unwrap_or_else(|| panic!("unparsed {path}"));
            assert_eq!(to_viewer_path(&segs), path, "round trip");
            assert!(value_at(&root, &segs).is_some(), "resolves {path}");
        }
    }

    #[test]
    fn breadcrumb_segments_focus_each_prefix() {
        let crumbs = breadcrumb(r#"$.a.b[2]["c d"]"#);
        let labels: Vec<&str> = crumbs.iter().map(|c| c.label.as_str()).collect();
        assert_eq!(labels, vec!["$", "a", "b", "[2]", r#"["c d"]"#]);
        let paths: Vec<&str> = crumbs.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(
            paths,
            vec!["$", "$.a", "$.a.b", "$.a.b[2]", r#"$.a.b[2]["c d"]"#]
        );
        assert_eq!(breadcrumb("$").len(), 1);
    }

    #[test]
    fn null_and_missing_are_different() {
        let root: Value = serde_json::from_str(r#"{"n":null}"#).unwrap();
        let present = value_at(&root, &parse_viewer_path("$.n").unwrap());
        assert_eq!(present, Some(&Value::Null));
        assert_eq!(value_at(&root, &parse_viewer_path("$.gone").unwrap()), None);
    }

    fn req<'a>(
        segments: &'a [Segment],
        mode: KqlMode,
        node_type: Option<JsonType>,
        alias: &'a str,
        cast: Option<Cast>,
        value: &'a str,
    ) -> KqlRequest<'a> {
        KqlRequest {
            column: "payload",
            segments,
            mode,
            node_type,
            alias,
            cast,
            value,
            value_is_prefix: false,
        }
    }

    #[test]
    fn each_mode_generates_its_stage() {
        let segs = parse_viewer_path(r#"$.a.b[2]["c d"]"#).unwrap();
        let s = Some(JsonType::String);
        assert_eq!(
            generate(&req(&segs, KqlMode::Extend, s, "", None, "")).unwrap(),
            "| extend a_b_2_c_d = payload.a.b[2]['c d']"
        );
        assert_eq!(
            generate(&req(
                &segs,
                KqlMode::Extend,
                s,
                "name",
                Some(Cast::ToString),
                ""
            ))
            .unwrap(),
            "| extend name = tostring(payload.a.b[2]['c d'])"
        );
        assert_eq!(
            generate(&req(&segs, KqlMode::Where, s, "", None, "it's")).unwrap(),
            "| where tostring(payload.a.b[2]['c d']) == 'it\\'s'"
        );
        let arr = parse_viewer_path("$.a.b").unwrap();
        assert_eq!(
            generate(&req(
                &arr,
                KqlMode::MvExpand,
                Some(JsonType::Array(3)),
                "",
                None,
                ""
            ))
            .unwrap(),
            "| mv-expand a_b = payload.a.b"
        );
        let obj = parse_viewer_path("$.a").unwrap();
        let o = Some(JsonType::Object);
        assert_eq!(
            generate(&req(&obj, KqlMode::BagUnpack, o, "", None, "")).unwrap(),
            "| extend a = payload.a\n| evaluate bag_unpack(a)"
        );
        assert_eq!(
            generate(&req(&obj, KqlMode::BagKeys, o, "", None, "")).unwrap(),
            "| extend a_keys = bag_keys(payload.a)"
        );
    }

    #[test]
    fn where_reads_the_value_by_node_type() {
        let segs = parse_viewer_path("$.n").unwrap();
        let num = Some(JsonType::Number);
        assert_eq!(
            generate(&req(&segs, KqlMode::Where, num, "", None, "42")).unwrap(),
            "| where tolong(payload.n) == 42"
        );
        assert_eq!(
            generate(&req(&segs, KqlMode::Where, num, "", None, "1.5")).unwrap(),
            "| where toreal(payload.n) == 1.5"
        );
        assert_eq!(
            generate(&req(
                &segs,
                KqlMode::Where,
                Some(JsonType::Bool),
                "",
                None,
                "true"
            ))
            .unwrap(),
            "| where tobool(payload.n) == true"
        );
        assert_eq!(
            generate(&req(
                &segs,
                KqlMode::Where,
                Some(JsonType::Null),
                "",
                None,
                ""
            ))
            .unwrap(),
            "| where isnull(payload.n)"
        );
        let root: Value = serde_json::from_str(r#"{"n":7,"s":"x","o":{}}"#).unwrap();
        assert_eq!(where_prefill(root.get("n")), Some(("7".into(), false)));
        assert_eq!(where_prefill(root.get("s")), Some(("x".into(), false)));
        assert_eq!(where_prefill(root.get("o")), None);
    }

    /// A multi-megabyte string is never copied whole into the value box:
    /// the prefill is its start, and the stage says so with `startswith`.
    #[test]
    fn a_long_string_prefills_its_start_and_matches_by_prefix() {
        let long = format!("{}\u{e9}tail", "a".repeat(WHERE_VALUE_MAX_BYTES - 1));
        let value = Value::String(long.clone());
        let (text, cut) = where_prefill(Some(&value)).unwrap();
        assert!(cut);
        assert!(text.len() <= WHERE_VALUE_MAX_BYTES);
        assert!(long.starts_with(&text), "cut on a character boundary");
        let segs = parse_viewer_path("$.s").unwrap();
        let mut request = req(
            &segs,
            KqlMode::Where,
            Some(JsonType::String),
            "",
            None,
            "abc",
        );
        request.value_is_prefix = true;
        assert_eq!(
            generate(&request).unwrap(),
            "| where tostring(payload.s) startswith 'abc'"
        );
        assert_eq!(display_excerpt("abcdef", 3), "abc\u{2026}");
        assert_eq!(display_excerpt("abc", 3), "abc");
    }

    #[test]
    fn all_elements_expands_the_last_index() {
        let segs = parse_viewer_path("$.items[2].name").unwrap();
        let all = all_elements_variant(&segs).unwrap();
        assert_eq!(to_viewer_path(&all), "$.items[*].name");
        assert_eq!(
            generate(&req(
                &all,
                KqlMode::Extend,
                Some(JsonType::String),
                "",
                None,
                ""
            ))
            .unwrap(),
            "| mv-expand items_item = payload.items\n| extend items_name = items_item.name"
        );
        assert!(all_elements_variant(&parse_viewer_path("$.a").unwrap()).is_none());
        assert_eq!(tree_path_for(&all), "$.items[0].name");
    }

    #[test]
    fn alias_defaults_follow_the_path() {
        let alias = |p: &str| json_path::alias_for(&parse_viewer_path(p).unwrap());
        assert_eq!(alias("$.a.b[2].name"), "a_b_2_name");
        assert_eq!(alias(r#"$["c d"]"#), "c_d");
        assert_eq!(alias("$"), "value");
        assert_eq!(alias("$.where"), "where_");
    }

    #[test]
    fn modes_apply_by_type() {
        assert!(KqlMode::MvExpand.applies_to(Some(JsonType::Array(0))));
        assert!(!KqlMode::MvExpand.applies_to(Some(JsonType::Object)));
        assert!(KqlMode::BagKeys.applies_to(Some(JsonType::Object)));
        assert!(!KqlMode::BagUnpack.applies_to(Some(JsonType::String)));
        assert!(KqlMode::BagUnpack.applies_to(None));
        assert!(!KqlMode::Where.applies_to(Some(JsonType::Object)));
        assert!(KqlMode::Where.applies_to(Some(JsonType::Null)));
        assert_eq!(
            KqlMode::default_for(Some(JsonType::Array(2))),
            KqlMode::MvExpand
        );
    }

    #[test]
    fn kql_tools_follow_the_column_type() {
        assert!(kql_tools_enabled("dynamic", None));
        assert!(kql_tools_enabled(" Dynamic ", Some(DatabaseType::DuckDb)));
        assert!(!kql_tools_enabled("JSON", Some(DatabaseType::DuckDb)));
        assert!(!kql_tools_enabled("jsonb", None));
        assert!(kql_tools_enabled("string", Some(DatabaseType::Kusto)));
    }

    #[test]
    fn sensitive_keys_are_flagged_heuristically() {
        assert!(is_sensitive_key("Password"));
        assert!(is_sensitive_key("api_key") == is_sensitive_key("apiKey"));
        assert!(is_sensitive_key("user_email"));
        assert!(is_sensitive_key("refresh-token"));
        assert!(!is_sensitive_key("name"));
        let root: Value = serde_json::from_str(r#"{"user":{"profile":{"SSN":"x"}}}"#).unwrap();
        let segs = parse_viewer_path("$.user").unwrap();
        assert_eq!(
            sensitive_key(&segs, value_at(&root, &segs)),
            Some("SSN".to_string())
        );
        let pw = parse_viewer_path("$.auth.password").unwrap();
        assert_eq!(sensitive_key(&pw, None), Some("password".to_string()));
        assert_eq!(
            sensitive_key(&parse_viewer_path("$.a").unwrap(), None),
            None
        );
    }

    #[test]
    fn census_counts_presence_types_nulls_and_array_lengths() {
        let rows = [
            Some(r#"{"id":1,"tags":["a","b"],"meta":{"x":1}}"#),
            Some(r#"{"id":"2","tags":[],"meta":null}"#),
            Some(r#"{"id":3,"tags":["c","d","e"],"extra":true}"#),
            Some("not json"),
            None,
        ];
        let c = census(rows);
        assert_eq!(c.rows_sampled, 5);
        assert_eq!(c.rows_parsed, 3);
        assert_eq!(c.rows_invalid, 1);
        let get = |p: &str| c.paths.iter().find(|x| x.path == p).unwrap();
        assert_eq!(c.paths[0].path, "$");
        let id = get("$.id");
        assert_eq!(id.rows_present, 3);
        assert!(id.is_mixed(), "number and string");
        assert_eq!(id.percent_present(c.rows_parsed), 100.0);
        let tags = get("$.tags");
        assert_eq!(tags.array_len, Some((0, 3)));
        let tag = get("$.tags[*]");
        assert_eq!(
            tag.rows_present, 2,
            "a row counts once however many elements"
        );
        let meta = get("$.meta");
        assert_eq!((meta.rows_present, meta.rows_null), (2, 1));
        assert!(!meta.is_mixed(), "null is not a type conflict");
        let extra = get("$.extra");
        assert_eq!(extra.rows_present, 1);
        assert!((extra.percent_present(c.rows_parsed) - 33.33).abs() < 0.1);
        assert_eq!(get("$.meta.x").rows_present, 1);
        // Cells never blank: a share for Null, a dash for "never an array".
        assert_eq!(id.null_cell(c.rows_parsed), "0%");
        assert_eq!(id.present_cell(c.rows_parsed), "100%");
        assert_eq!(meta.null_cell(c.rows_parsed), "33%");
        assert_eq!(id.array_len_cell(), "\u{2014}");
        assert_eq!(tags.array_len_cell(), "0\u{2013}3");
        assert_eq!(get("$.tags[*]").null_cell(0), "0%", "no parsed rows");
    }

    #[test]
    fn census_paths_focus_through_the_tree() {
        let c = census([Some(r#"{"items":[{"name":"a"}],"odd key":{"v":1}}"#)]);
        let root: Value =
            serde_json::from_str(r#"{"items":[{"name":"a"}],"odd key":{"v":1}}"#).unwrap();
        for p in &c.paths {
            let segs = parse_viewer_path(&p.path).unwrap();
            assert!(value_at(&root, &segs).is_some(), "{}", p.path);
            assert!(
                parse_viewer_path(&tree_path_for(&segs)).is_some(),
                "{}",
                p.path
            );
        }
        assert!(c.paths.iter().any(|p| p.path == "$.items[*].name"));
        assert!(c.paths.iter().any(|p| p.path == r#"$["odd key"].v"#));
    }

    /// The Path cell names the path below the column (it was blank on every
    /// row), and the Array length column is only offered when some path
    /// held an array.
    #[test]
    fn census_rows_label_their_path() {
        let c = census([Some(
            r#"{"TotalDamages":1,"Details":{"Location":"FL"},"odd key":[1]}"#,
        )]);
        let mut labels: Vec<&str> = c.paths.iter().map(CensusPath::label).collect();
        assert_eq!(labels[0], "$", "the root row");
        labels.sort_unstable();
        assert_eq!(
            labels,
            [
                "$",
                "Details",
                "Details.Location",
                "TotalDamages",
                r#"["odd key"]"#,
                r#"["odd key"][*]"#,
            ]
        );
        assert!(labels.iter().all(|l| !l.is_empty()));
        assert!(c.any_arrays());
        let flat = census([Some(r#"{"TotalDamages":1,"Details":{"Location":"FL"}}"#)]);
        assert!(!flat.any_arrays());
    }

    #[test]
    fn census_stops_tracking_new_paths_at_the_cap() {
        let mut json = String::from("{");
        for i in 0..(CENSUS_MAX_PATHS + 50) {
            if i > 0 {
                json.push(',');
            }
            json.push_str(&format!("\"k{i}\":{i}"));
        }
        json.push('}');
        let c = census([Some(json.as_str())]);
        assert_eq!(c.paths.len(), CENSUS_MAX_PATHS);
        assert_eq!(c.paths_dropped, 51, "root takes one slot");
        // The same untracked paths on more rows (and in array elements) are
        // still 51 paths, not 51 per visit.
        let again = census([
            Some(json.as_str()),
            Some(json.as_str()),
            Some(json.as_str()),
        ]);
        assert_eq!(again.paths_dropped, 51);
    }

    #[test]
    fn census_cells_stop_at_the_byte_budget() {
        use sqlly_core::CellValue;
        let big = "x".repeat(CENSUS_MAX_BYTES / 2 + 1);
        let rows: Vec<Vec<CellValue>> = vec![
            vec![CellValue::String(big.clone())],
            vec![CellValue::Null],
            vec![CellValue::String(big)],
            vec![CellValue::String("{}".into())],
        ];
        let cells = census_cells(&rows, 0);
        assert_eq!(cells.len(), 3, "the row past the budget is left out");
        assert_eq!(cells[1], None);
        assert_eq!(census_cells(&rows[..2], 5), vec![None, None]);
    }

    #[test]
    fn census_stops_reading_rows_when_cancelled_or_out_of_budget() {
        use std::sync::atomic::AtomicBool;
        let rows = [Some(r#"{"a":1}"#); 5];
        let cancelled = census_until(rows, &AtomicBool::new(true));
        assert_eq!(cancelled.rows_sampled, 0);
        assert!(cancelled.paths.is_empty());
        let all = census_until(rows, &AtomicBool::new(false));
        assert_eq!((all.rows_sampled, all.rows_parsed), (5, 5));
        // One document wider than the node budget: the walk stops inside
        // it and no further row is read.
        let mut wide = String::from("[");
        for i in 0..CENSUS_MAX_ELEMENTS {
            if i > 0 {
                wide.push(',');
            }
            wide.push('[');
            wide.push_str(&vec!["[1,2,3,4,5,6,7,8]"; CENSUS_MAX_ELEMENTS].join(","));
            wide.push(']');
        }
        wide.push(']');
        let per_row = CENSUS_MAX_ELEMENTS * CENSUS_MAX_ELEMENTS * 9;
        let needed = CENSUS_MAX_NODES / per_row + 3;
        let many = vec![Some(wide.as_str()); needed];
        let capped = census_until(many, &AtomicBool::new(false));
        assert!(capped.rows_sampled < needed, "{}", capped.rows_sampled);
        assert!(capped.rows_sampled > 0);
    }
}
