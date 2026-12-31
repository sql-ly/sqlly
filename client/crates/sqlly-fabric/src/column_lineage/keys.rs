//! Property names that belong to the Fabric file formats. `"name"` in front
//! of a colon in a report file is the format's word, not a column.

use std::ops::Range;

use crate::model::ItemType;

/// Names the formats give to properties and that columns are also called.
const FORMAT: &[&str] = &[
    "$schema",
    "active",
    "activities",
    "annotations",
    "category",
    "color",
    "column",
    "columns",
    "config",
    "connection",
    "count",
    "dataset",
    "description",
    "direction",
    "displayname",
    "entity",
    "expression",
    "field",
    "file",
    "filter",
    "filters",
    "folder",
    "format",
    "group",
    "height",
    "id",
    "key",
    "kind",
    "label",
    "language",
    "length",
    "level",
    "location",
    "measure",
    "metadata",
    "method",
    "mode",
    "name",
    "notebookid",
    "operator",
    "order",
    "path",
    "position",
    "precision",
    "properties",
    "property",
    "query",
    "queryref",
    "row",
    "rows",
    "scale",
    "schema",
    "section",
    "settings",
    "size",
    "sort",
    "source",
    "state",
    "status",
    "table",
    "tables",
    "target",
    "text",
    "timeout",
    "title",
    "type",
    "url",
    "value",
    "values",
    "version",
    "visual",
    "width",
    "workspaceid",
    "x",
    "y",
    "z",
];

/// Under these the keys are the user's own, at any depth.
const OPEN: &[&str] = &[
    "body",
    "columnmapping",
    "columnmappings",
    "columnproperties",
    "content",
    "data",
    "defaultvalue",
    "headers",
    "payload",
    "value",
];
/// The same in a pipeline or copy job; a report has filters of its own.
const OPEN_IN_JOBS: &[&str] = &["filter", "schemamapping"];
/// Under these the direct keys are the user's own.
const NAMED: &[&str] = &[
    "libraryvariables",
    "parameters",
    "queriesmetadata",
    "storedprocedureparameters",
    "variables",
];

/// Whether Fabric itself decides what the keys of this file are. Anything
/// else in an item's folder is the user's.
fn is_fabric_file(path: &str, of: &ItemType) -> bool {
    let path = path.to_ascii_lowercase();
    if [".platform", ".schedules", "alm.settings.json"].contains(&path.as_str()) {
        return true;
    }
    let one_of = |list: &[&str]| list.contains(&path.as_str());
    match of {
        ItemType::Report => {
            one_of(&[
                "definition.pbir",
                "report.json",
                "mobilestate.json",
                "semanticmodeldiagramlayout.json",
                ".pbi/localsettings.json",
            ]) || ["definition/", "staticresources/"]
                .iter()
                .any(|d| path.starts_with(d))
        }
        ItemType::SemanticModel => one_of(&[
            "definition.pbism",
            "diagramlayout.json",
            "model.bim",
            ".pbi/editorsettings.json",
            ".pbi/localsettings.json",
        ]),
        ItemType::DataPipeline => path == "pipeline-content.json",
        ItemType::CopyJob => path == "copyjob-content.json",
        ItemType::Dataflow => path == "querymetadata.json",
        ItemType::Notebook => path == "notebook-content.ipynb",
        ItemType::SparkJobDefinition => path == "sparkjobdefinitionv1.json",
        ItemType::Lakehouse => one_of(&[
            "lakehouse.metadata.json",
            "shortcuts.metadata.json",
            "data-access-roles.json",
        ]),
        other => match other.api_name() {
            "VariableLibrary" => {
                one_of(&["variables.json", "settings.json"]) || path.starts_with("valuesets/")
            }
            "Environment" => path == "libraries/publiclibraries/environment.yml",
            "Eventstream" => one_of(&["eventstream.json", "eventstreamproperties.json"]),
            "MirroredDatabase" => path == "mirroring.json",
            "KQLDashboard" => path == "realtimedashboard.json",
            "Reflex" => path == "reflexentities.json",
            _ => false,
        },
    }
}

/// Parts of a file where `name` (lowercase) cannot be a column: a property of
/// the format, and in a `report` the fixed texts it shows or compares with.
/// Report files also keep JSON as text inside the JSON.
pub fn not_names(path: &str, text: &str, name: &str, of: &ItemType) -> Vec<Range<u32>> {
    let mut out = Vec::new();
    let report = *of == ItemType::Report;
    let format = FORMAT.binary_search(&name).is_ok();
    if *of == ItemType::Notebook && path.to_ascii_lowercase().starts_with("notebook-content.") {
        if format {
            meta(text, name, &mut out);
        }
        if !out.is_empty() {
            return out;
        }
    }
    if !is_fabric_file(path, of) {
        return out;
    }
    if path.to_ascii_lowercase().ends_with(".yml") {
        if format {
            settings(text, name, &mut out);
        }
        return out;
    }
    let start = text.trim_start_matches('\u{feff}');
    if !(format || report)
        || !start.trim_start().starts_with(['{', '['])
        // Not JSON after all: every place of the name counts.
        || serde_json::from_str::<serde::de::IgnoredAny>(start).is_err()
    {
        return out;
    }
    let mut walk = Walk {
        text,
        name: if format { name } else { "" },
        report,
        out,
    };
    walk.read(0..text.len(), 0);
    out = walk.out;
    // A nested text adds its parts before the ones that follow it.
    out.sort_unstable_by_key(|r| r.start);
    out
}

/// Keys in the settings a notebook file keeps in `# META` lines, which no
/// one writes by hand: `# META   "name": "synapse_pyspark"`.
fn meta(text: &str, name: &str, out: &mut Vec<Range<u32>>) {
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        let mark = ["#", "--", "//"]
            .iter()
            .find_map(|m| line.trim_start().strip_prefix(m))
            .and_then(|l| l.trim_start().strip_prefix("META"));
        if let Some(rest) = mark.filter(|r| r.starts_with([' ', '\t'])) {
            let mut from = at + line.len() - rest.len();
            for piece in rest.split_inclusive('"') {
                // The quote that closes a key has a colon behind it.
                let end = from + piece.len() - usize::from(piece.ends_with('"'));
                let key = text.get(from..end).unwrap_or("");
                if key.eq_ignore_ascii_case(name)
                    && text[..from].ends_with('"')
                    && text[from + piece.len()..].trim_start().starts_with(':')
                {
                    out.push(from as u32..end as u32);
                }
                from += piece.len();
            }
        }
        at += line.len();
    }
}

/// `name: value` lines of a library list.
fn settings(text: &str, name: &str, out: &mut Vec<Range<u32>>) {
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        let key = line.trim_start().trim_start_matches("- ").trim_start();
        let from = at + line.len() - key.len();
        if key
            .split_once(':')
            .is_some_and(|(k, _)| k.trim_end().eq_ignore_ascii_case(name))
        {
            out.push(from as u32..(from + name.len()) as u32);
        }
        at += line.len();
    }
}

/// What the keys of an object are.
#[derive(Clone, Copy, PartialEq)]
enum Keys {
    Format,
    /// The user's here, the format's below.
    Named,
    User,
}

struct Walk<'t> {
    text: &'t str,
    /// Empty when the name is no word of the format.
    name: &'t str,
    report: bool,
    out: Vec<Range<u32>>,
}

impl Walk<'_> {
    /// `level` is how many strings deep the text is: a quote there is written
    /// with `2^level - 1` backslashes.
    fn read(&mut self, range: Range<usize>, level: u32) {
        let text = self.text;
        let bytes = text.as_bytes();
        let slashes = (1usize << level) - 1;
        // What the keys of each open object are, and the key it stands under.
        let mut stack: Vec<(Keys, String)> = Vec::new();
        let mut next = Keys::Format;
        let mut under = String::new();
        let mut at = range.start;
        while at < range.end {
            match bytes[at] {
                b'{' | b'[' => {
                    // The objects of a list are what the list is.
                    stack.push((next, under.clone()));
                    at += 1;
                }
                b'}' | b']' => {
                    stack.pop();
                    at += 1;
                }
                b',' => {
                    let top = stack.last();
                    next = top.map_or(Keys::Format, |(k, _)| *k);
                    under = top.map_or(String::new(), |(_, u)| u.clone());
                    at += 1;
                }
                b'"' => {
                    let from = at + 1;
                    let Some(end) = closing(bytes, from, range.end, slashes) else {
                        return;
                    };
                    let inner = from..end - slashes;
                    at = end + 1;
                    let rest = bytes[at..range.end]
                        .iter()
                        .find(|b| !b.is_ascii_whitespace());
                    let place = inner.start as u32..inner.end as u32;
                    let here = stack.last();
                    if rest == Some(&b':') {
                        let key = text[inner].to_lowercase();
                        let keys = here.map_or(Keys::Format, |(k, _)| *k);
                        if keys == Keys::Format && !self.name.is_empty() && key == self.name {
                            self.out.push(place);
                        }
                        next = below(keys, &key, self.report);
                        under = key;
                    } else if self.report
                        && under == "value"
                        && here.is_some_and(|(_, u)| u == "literal")
                        // A field parameter compares with `'Orders'[Region]`.
                        && !text[inner.clone()].contains('[')
                    {
                        // `{"Literal": {"Value": "'By Region'"}}`
                        self.out.push(place);
                    } else if self.report
                        && level < 3
                        && text[inner.clone()].trim_start().starts_with(['{', '['])
                    {
                        self.read(inner, level + 1);
                    }
                }
                _ => at += 1,
            }
        }
    }
}

/// The keys of what stands under `key`.
fn below(here: Keys, key: &str, report: bool) -> Keys {
    match here {
        Keys::User => Keys::User,
        _ if OPEN.contains(&key) || !report && OPEN_IN_JOBS.contains(&key) => Keys::User,
        Keys::Format if NAMED.contains(&key) => Keys::Named,
        _ => Keys::Format,
    }
}

/// The quote that ends a string: the first with exactly `slashes`
/// backslashes before it.
fn closing(bytes: &[u8], from: usize, end: usize, slashes: usize) -> Option<usize> {
    let mut run = 0;
    for (i, b) in bytes[from..end].iter().enumerate() {
        match b {
            b'\\' => run += 1,
            b'"' if run == slashes => return Some(from + i),
            // `\\"` at the top level is a backslash, then the end.
            b'"' if slashes == 0 && run % 2 == 0 => return Some(from + i),
            _ => run = 0,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(text: &str, name: &str) -> Vec<String> {
        not_names("report.json", text, name, &ItemType::Report)
            .into_iter()
            .map(|r| text[r.start as usize..r.end as usize].to_string())
            .collect()
    }

    fn job(text: &str, name: &str) -> Vec<Range<u32>> {
        not_names("pipeline-content.json", text, name, &ItemType::DataPipeline)
    }

    /// Failed before: any JSON in an item's folder was taken for Fabric's.
    #[test]
    fn the_keys_of_a_users_own_file_are_names() {
        let text = r#"{"Name": "nm", "Status": "st"}"#;
        for (path, of) in [
            ("Files/map.json", ItemType::SparkJobDefinition),
            ("builtin/map.json", ItemType::Notebook),
            ("Setting/x.json", ItemType::from_api("Environment")),
            ("map.json", ItemType::DataPipeline),
        ] {
            assert!(not_names(path, text, "name", &of).is_empty(), "{path}");
        }
        assert_eq!(job(text, "name").len(), 1);
    }

    /// Failed before: these are columns, or parameters, a person named.
    #[test]
    fn keys_under_a_filter_or_a_mapping_are_names() {
        for text in [
            r#"{"typeProperties": {"filter": {"Name": "Open"}}}"#,
            r#"{"translator": {"schemaMapping": {"Name": "x"}}}"#,
            r#"{"storedProcedureParameters": {"Name": {"value": "1"}}}"#,
        ] {
            assert!(job(text, "name").is_empty(), "{text}");
        }
        let text = r#"{"filter": {"Version": 2, "From": [{"Name": "o"}]}}"#;
        assert_eq!(found(text, "name").len(), 1);
    }

    /// Failed before: every notebook has this line.
    #[test]
    fn only_the_settings_of_a_notebook_have_format_keys() {
        let text = "# META {\n# META   \"kernel_info\": {\"name\": \"name\"}\n# META }\nd = {\"name\": 1}\n# \"name\": 2\n";
        let at = not_names("notebook-content.py", text, "name", &ItemType::Notebook);
        assert_eq!(at.len(), 1);
        assert_eq!(at[0].start as usize, text.find("name\"").expect("there"));
    }

    #[test]
    fn the_list_is_sorted() {
        assert!(FORMAT.is_sorted());
    }

    #[test]
    fn a_property_of_the_format_is_not_a_name() {
        assert_eq!(found(r#"{"name": "pg0", "x": 1}"#, "name").len(), 1);
        assert_eq!(found(r#"{"a": "name", "b": ["name"]}"#, "name").len(), 0);
        assert_eq!(found(r#"[{"name": 1}, {"name": 2}]"#, "name").len(), 2);
    }

    #[test]
    fn keys_the_user_chose_are_names() {
        for text in [
            r#"{"parameters": {"name": {"type": "string"}}}"#,
            r#"{"activities": [{"body": {"rows": [{"name": 1}]}}]}"#,
            r#"{"columnProperties": {"name": {}}}"#,
            r#"{"variables": {"a": {"defaultValue": {"name": 1}}}}"#,
        ] {
            assert_eq!(found(text, "name"), Vec::<String>::new(), "{text}");
        }
        // Below a parameter the format speaks again.
        let text = r#"{"parameters": {"a": {"type": "x"}, "type": {"type": "y"}}}"#;
        assert_eq!(found(text, "type").len(), 2);
    }

    #[test]
    fn json_inside_json_is_read_where_a_report_keeps_it() {
        let text = r#"{"config": "{\"name\":\"a\",\"b\":{\"name\":\"name\"}}"}"#;
        assert_eq!(found(text, "name").len(), 2);
        assert_eq!(job(text, "name").len(), 0);
    }

    #[test]
    fn a_fixed_text_of_a_report_is_no_column() {
        let text = r#"{"expr": {"Literal": {"Value": "'By Region'"}}, "Property": "Region"}"#;
        assert_eq!(found(text, "region"), ["'By Region'"]);
        assert!(job(text, "region").is_empty());
        let text =
            r#"{"config": "{\"Literal\": {\"Value\": \"'Region'\"}, \"Value\": \"Region\"}"}"#;
        assert_eq!(found(text, "region"), ["'Region'"]);
    }

    #[test]
    fn a_library_list_names_no_columns() {
        let at = |t| {
            not_names(
                "Libraries/PublicLibraries/environment.yml",
                t,
                "name",
                &ItemType::from_api("Environment"),
            )
        };
        assert_eq!(
            at("name: env\ndependencies:\n  - name: x\n  - pip: name\n").len(),
            2
        );
    }

    #[test]
    fn what_is_no_json_has_no_keys() {
        assert_eq!(found(r#"{"name": 1"#, "name").len(), 0);
        assert_eq!(found(r#"df = {"name": 1}"#, "name").len(), 0);
    }
}
