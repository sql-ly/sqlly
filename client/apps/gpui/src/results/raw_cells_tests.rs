//! Every function that reads the values of a result must be on the list in
//! `raw_cells_allowed.txt`, with the reason why it shows no masked value. A
//! new view that reads them fails here until someone has thought about masks.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

const ALLOWED: &str = include_str!("raw_cells_allowed.txt");

/// Names that hand out values: of a result on screen, of the file of a large
/// one, or of a query's own events.
const READERS: [&str; 51] = [
    "QueryEvent::Rows",
    "ResultCache::default_store",
    "SpillReader::open",
    "SpillRowPager::open",
    "active_result_set",
    "cell_output",
    "completed_run",
    "display_row_source",
    "embedding_map",
    "execute_collect",
    "execute_collect_cancellable",
    "execute_collect_whole",
    "execute_collect_with_cap",
    "execute_full_values",
    "export_source",
    "first_rows",
    "form_source_row",
    "full_value_rows",
    "grid_source_row",
    "grid_source_rows",
    "hold_cell",
    "hold_grid_cell",
    "inputs_with",
    "measure_recall",
    "parse_sqlly_export_snapshot",
    "previous_output",
    "raw_cell",
    "raw_row_at",
    "read_spill_column",
    "read_spill_rows",
    "read_spill_window",
    "recorded_output",
    "resident_source_rows_for_slot",
    "resolve_visible_rows",
    "result_set_at",
    "row_of_result",
    "rows_from_grid_state",
    "run_query_whole",
    "run_query_with_cap",
    "run_read",
    "snapshot_output",
    "snapshot_sets",
    "snapshot_sets_for_move",
    "source_row_for_slot",
    "spill_cell_for_slot",
    "spill_rows_for_export",
    "spill_rows_for_slot_capped",
    "spill_scan_source",
    "take_spilled_rows",
    "visible_rows_for_slot",
    "visible_rows_for_slot_capped",
];

fn in_name(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn has_word(line: &str, word: &str) -> bool {
    line.match_indices(word).any(|(at, _)| {
        !line[..at].ends_with(in_name) && !line[at + word.len()..].starts_with(in_name)
    })
}

/// A field, not a method of the same name.
fn has_field(line: &str, field: &str) -> bool {
    line.match_indices(field)
        .any(|(at, _)| !line[at + field.len()..].starts_with(|c: char| in_name(c) || c == '('))
}

/// A free function, not a method of the same name.
fn calls(line: &str, function: &str) -> bool {
    line.match_indices(function)
        .any(|(at, _)| !line[..at].ends_with(|c: char| in_name(c) || c == '.'))
}

fn reads_values(path: &str, line: &str) -> bool {
    READERS.iter().any(|name| has_word(line, name))
        || has_field(line, ".pager")
        || has_field(line, ".data.rows")
        || ["run_query(", "read_table(", "read_table_within("]
            .iter()
            .any(|name| calls(line, name))
        || ["results/", "result_grid_menu", "workbench/"]
            .iter()
            .any(|start| path.starts_with(start))
            && has_field(line, ".rows")
        || path.starts_with("notebook/") && line.contains("outputs.get(")
}

fn function_name(line: &str) -> Option<&str> {
    let mut rest = line;
    if let Some((visibility, after)) = rest.split_once(')')
        && visibility.starts_with("pub(")
    {
        rest = after.trim_start();
    }
    for word in ["pub ", "default ", "const ", "async ", "unsafe "] {
        rest = rest.strip_prefix(word).unwrap_or(rest).trim_start();
    }
    let name = rest.strip_prefix("fn ")?;
    let end = name.find(|c: char| !in_name(c)).unwrap_or(name.len());
    Some(&name[..end])
}

/// The lines of `source`, a call chain written over several lines as one.
fn statements(source: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for line in source.lines() {
        let code = line.trim_start();
        let follows = code.starts_with('.') && !code.starts_with("..");
        match lines.last_mut() {
            Some(last) if follows && !last.trim_start().starts_with("//") => last.push_str(code),
            _ => lines.push(line.to_string()),
        }
    }
    lines
}

/// The functions of `source` that read values. Items under `#[cfg(test)]`
/// are left out, up to the brace that closes them.
fn readers_in(path: &str, source: &str) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let mut function = "(top)".to_string();
    let mut skipped: Option<usize> = None;
    let mut test_item: Option<usize> = None;
    for line in &statements(source) {
        let code = line.trim();
        let indent = line.len() - line.trim_start().len();
        if let Some(outer) = skipped {
            if indent == outer && code.starts_with('}') {
                skipped = None;
            }
            continue;
        }
        if let Some(outer) = test_item {
            if code.is_empty() || code.starts_with("#[") || code.starts_with("//") {
                continue;
            }
            if !code.ends_with([';', ',', '}']) {
                skipped = Some(outer);
            }
            test_item = None;
            continue;
        }
        if code == "#[cfg(test)]" || code.starts_with("#[cfg(all(test,") {
            test_item = Some(indent);
        } else if let Some(name) = function_name(code) {
            function = name.to_string();
        } else if !code.starts_with("//") && reads_values(path, line) {
            found.insert(format!("{path} {function}"));
        }
    }
    found
}

fn sources(folder: &Path, into: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(folder).expect("the sources") {
        let path = entry.expect("an entry").path();
        if path.is_dir() {
            sources(&path, into);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            into.push(path);
        }
    }
}

#[test]
fn every_reader_of_result_values_is_known() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    sources(&root, &mut files);
    let mut found = BTreeSet::new();
    for file in files {
        let path = file.strip_prefix(&root).expect("below src");
        let path = path.to_string_lossy().replace('\\', "/");
        if path.ends_with("tests.rs") || path.ends_with("_bench.rs") || path.contains("tests/") {
            continue;
        }
        let source = std::fs::read_to_string(&file).expect("a source file");
        found.extend(readers_in(&path, &source));
    }

    let mut allowed = BTreeMap::new();
    for line in ALLOWED.lines().filter(|line| !line.starts_with('#')) {
        let (name, reason) = line.split_once(" | ").expect("`path function | reason`");
        assert!(!reason.trim().is_empty(), "no reason for {name}");
        let twice = allowed.insert(name.to_string(), reason);
        assert!(twice.is_none(), "{name} is listed twice");
    }
    let new: Vec<_> = found.iter().filter(|n| !allowed.contains_key(*n)).collect();
    assert!(
        new.is_empty(),
        "these read the values of a result; make sure they show no masked one, \
         then list them in results/raw_cells_allowed.txt: {new:#?}"
    );
    let gone: Vec<_> = allowed.keys().filter(|n| !found.contains(*n)).collect();
    assert!(gone.is_empty(), "listed, but no longer there: {gone:#?}");
}

/// The scan itself: what it finds, and what it leaves out.
#[test]
fn a_new_reader_of_result_values_is_found() {
    let source = "\
impl View {
    pub(crate) async fn shows(&self) {
        // set.rows
        let rows = set.rows.clone();
    }
    fn counts(&self) -> usize {
        self.rows()
    }
    #[cfg(test)]
    fn only_a_test(&self) {
        self.set.rows.clear();
    }
    fn asks(&self) {
        self.result_set_at(0);
    }
}
#[cfg(test)]
mod tests {
    fn a() {
        self.raw_cell(0, 0);
    }
}
fn last() {
    self.raw_cell(0, 0);
}
";
    let found = |path: &str| readers_in(path, source).into_iter().collect::<Vec<_>>();
    assert_eq!(
        found("results/a.rs"),
        [
            "results/a.rs asks",
            "results/a.rs last",
            "results/a.rs shows"
        ]
    );
    assert_eq!(found("other.rs"), ["other.rs asks", "other.rs last"]);
    assert!(!reads_values("other.rs", "let raw_cells = my_raw_cell(1);"));
    assert!(reads_values(
        "workbench/kit.rs",
        "read_table(executor, &sql)"
    ));
    assert!(!reads_values("workbench/kit.rs", "text(\"no_read_table\")"));
    assert!(reads_values("notebook/x.rs", "self.outputs.get(&id)"));
    let split = "fn a(&self) {\n    self\n        .outputs\n        .get(id)\n}\n";
    let found = readers_in("notebook/x.rs", split);
    assert_eq!(found.into_iter().collect::<Vec<_>>(), ["notebook/x.rs a"]);
}
