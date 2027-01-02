//! The rename inside a dbt project: model SQL with its `ref`, `source` and
//! `this` calls, and the names in the project's YAML.

use std::path::Path;

use sqlly_intel::dbt::template::{TagKind, scan_tags};
use sqlly_intel::dbt::{DbtCall, DbtProject, Relation, call_at};

use super::resolve::{
    Catalog, Certainty, Found, Reading, StandIn, Target, Why, find, stored_key, word_spans,
};

/// How a dbt relation compares with the table being renamed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Same {
    Yes,
    /// The table name fits, the schema dbt builds into does not.
    OtherSchema,
    No,
}

pub fn same(relation: &Relation, target: &Target) -> Same {
    let key = |s: &str| stored_key(target.db, s).to_lowercase();
    if key(&relation.identifier) != key(&target.table) {
        return Same::No;
    }
    let schema = relation
        .schema
        .as_deref()
        .is_some_and(|s| key(s) == key(&target.schema));
    // Engines whose schema is the database name only one of the two.
    let database = relation
        .database
        .as_deref()
        .is_none_or(|d| key(d) == key(&target.database) || key(d) == key(&target.schema));
    if schema && database {
        Same::Yes
    } else {
        Same::OtherSchema
    }
}

/// Whether the model at `file` builds the table being renamed.
pub fn builds(project: &DbtProject, file: &Path, target: &Target) -> Same {
    project
        .this_relation(file)
        .map_or(Same::No, |relation| same(&relation, target))
}

/// The dbt name of a call and the relation it stands for.
fn relation_of<'p>(project: &'p DbtProject, call: &DbtCall) -> Option<(&'p str, &'p Relation)> {
    match call {
        DbtCall::Ref { package, name } => project
            .find_ref(package.as_deref(), name)
            .map(|n| (n.name.as_str(), &n.relation)),
        DbtCall::Source { source, table } => project
            .find_source(source, table)
            .map(|s| (s.name.as_str(), &s.relation)),
    }
}

/// Every match in one model, macro or test.
pub fn find_in_sql(
    text: &str,
    file: &Path,
    project: &DbtProject,
    target: &Target,
    catalog: &Catalog,
) -> Vec<Found> {
    let mut sql = text.as_bytes().to_vec();
    let mut stand_ins: Vec<(String, StandIn)> = Vec::new();
    let mut found = Vec::new();
    let tags = scan_tags(text);
    for tag in &tags {
        for b in &mut sql[tag.span.clone()] {
            if *b != b'\n' && *b != b'\r' {
                *b = b' ';
            }
        }
        let inner = &text[tag.inner.clone()];
        if tag.kind == TagKind::Comment {
            for span in word_spans(inner, target.old_name()) {
                found.push(Found {
                    span: tag.inner.start + span.start..tag.inner.start + span.end,
                    replacement: Some(target.new_name.clone()),
                    certainty: Certainty::Unproven(Why::Comment),
                });
            }
            continue;
        }
        let call = call_at(text, tag.span.start);
        let hit = call.as_ref().and_then(|c| relation_of(project, c));
        if target.column.is_none()
            && let Some((name, relation)) = hit
            && let Some(at) = last_literal(inner, name)
        {
            let certainty = match same(relation, target) {
                // A model with an `alias` keeps its dbt name.
                Same::Yes if name.eq_ignore_ascii_case(&target.table) => Some(Certainty::Proven),
                Same::OtherSchema if name.eq_ignore_ascii_case(&target.table) => {
                    Some(Certainty::Unproven(Why::OtherSchema))
                }
                _ => None,
            };
            if let Some(certainty) = certainty {
                let start = tag.inner.start + at;
                found.push(Found {
                    span: start..start + name.len(),
                    replacement: Some(target.new_name.clone()),
                    certainty,
                });
            }
        }
        // An `alias`, a macro argument, a `unique_key`: nothing says what it is.
        for span in word_spans(inner, target.old_name()) {
            let span = tag.inner.start + span.start..tag.inner.start + span.end;
            if !found.iter().any(|f| overlaps(&f.span, &span)) {
                found.push(Found {
                    span,
                    replacement: Some(target.new_name.clone()),
                    certainty: Certainty::Unproven(Why::Text),
                });
            }
        }
        if tag.kind != TagKind::Expression || inner.trim_start().starts_with("config") {
            continue;
        }
        let relation = if inner.trim() == "this" {
            project.this_relation(file)
        } else {
            hit.map(|(_, relation)| relation.clone())
        };
        let name = format!("_j{}", stand_ins.len());
        let room = text[tag.span.clone()]
            .find(['\n', '\r'])
            .unwrap_or(tag.span.len());
        if name.len() <= room {
            sql[tag.span.start..tag.span.start + name.len()].copy_from_slice(name.as_bytes());
            let stand_in = match relation {
                Some(r) if same(&r, target) != Same::OtherSchema => StandIn::Relation {
                    schema: r.schema.unwrap_or_default(),
                    table: r.identifier,
                },
                _ => StandIn::Unknown,
            };
            stand_ins.push((name, stand_in));
        }
    }
    // Only ASCII was written over whole tags, so this is still UTF-8.
    let Ok(sql) = String::from_utf8(sql) else {
        return found;
    };
    found.extend(find(
        &sql,
        target,
        catalog,
        Reading {
            keep_output: true,
            trigger_table: None,
            stand_ins: &stand_ins,
            module_schema: None,
        },
    ));
    if target.column.is_some() && builds(project, file, target) != Same::No {
        // The model's own output is the column being renamed.
        for span in word_spans(&sql, target.old_name()) {
            if !found.iter().any(|f| overlaps(&f.span, &span)) {
                found.push(Found {
                    span,
                    replacement: Some(target.new_name.clone()),
                    certainty: Certainty::Unproven(Why::BuildsTable),
                });
            }
        }
    }
    found.sort_by_key(|f| (f.span.start, f.span.end));
    found
}

fn overlaps(a: &std::ops::Range<usize>, b: &std::ops::Range<usize>) -> bool {
    a.start < b.end && b.start < a.end
}

/// Whether the match at `at` is a model's dbt name, which is its file name: a
/// `ref` argument, or the `name` of a model in the project's YAML. Those only
/// change together with the file.
pub fn names_a_model(text: &str, at: usize, yaml: bool) -> bool {
    if yaml {
        return yaml_names(text).iter().any(|n| {
            n.span.start == at
                && matches!(
                    n.keys.iter().map(String::as_str).collect::<Vec<_>>()[..],
                    ["models" | "seeds" | "snapshots", "name"]
                )
        });
    }
    let Some(before) = text.get(..at) else {
        return false;
    };
    let quoted = before.ends_with(['\'', '"']);
    quoted
        && before.rfind('(').is_some_and(|open| {
            let call = before[..open].trim_end();
            call.strip_suffix("ref")
                .is_some_and(|rest| !rest.ends_with(|c: char| c.is_alphanumeric() || c == '_'))
        })
}

/// Where the last quoted `name` starts in a tag: `ref('pkg', 'name')`.
fn last_literal(inner: &str, name: &str) -> Option<usize> {
    ['\'', '"']
        .iter()
        .filter_map(|q| inner.rfind(&format!("{q}{name}{q}")))
        .max()
        .map(|at| at + 1)
}

/// Every match in a project YAML file. A name is proven only where the block
/// layout says which model, source and column it belongs to.
pub fn find_in_yaml(text: &str, project: &DbtProject, target: &Target) -> Vec<Found> {
    let names = yaml_names(text);
    let mut found: Vec<Found> = Vec::new();
    for entry in &names {
        let keys: Vec<&str> = entry.keys.iter().map(String::as_str).collect();
        let owner = |i: usize| entry.owners.get(i).and_then(|o| o.as_deref());
        let (relation, name, column) = match keys.as_slice() {
            ["models" | "seeds" | "snapshots", "name"] => {
                let name = owner(0);
                (
                    name.and_then(|n| project.find_ref(None, n))
                        .map(|n| &n.relation),
                    name,
                    None,
                )
            }
            ["models" | "seeds" | "snapshots", "columns", "name"] => {
                let name = owner(0);
                (
                    name.and_then(|n| project.find_ref(None, n))
                        .map(|n| &n.relation),
                    name,
                    owner(1),
                )
            }
            ["sources", "tables", "name"] => (source(project, owner(0), owner(1)), owner(1), None),
            ["sources", "tables", "columns", "name"] => {
                (source(project, owner(0), owner(1)), owner(1), owner(2))
            }
            _ => continue,
        };
        let Some(relation) = relation else { continue };
        let fits = match (&target.column, column) {
            (None, None) => name.is_some_and(|n| n.eq_ignore_ascii_case(&target.table)),
            (Some(old), Some(column)) => column.eq_ignore_ascii_case(old),
            _ => false,
        };
        let certainty = match same(relation, target) {
            Same::Yes => Certainty::Proven,
            Same::OtherSchema => Certainty::Unproven(Why::OtherSchema),
            Same::No => continue,
        };
        if fits {
            found.push(Found {
                span: entry.span.clone(),
                replacement: Some(target.new_name.clone()),
                certainty,
            });
        }
    }
    if target.column.is_none() || !found.is_empty() || !word_spans(text, &target.table).is_empty() {
        for span in word_spans(text, target.old_name()) {
            if !found.iter().any(|f| overlaps(&f.span, &span)) {
                found.push(Found {
                    span,
                    replacement: Some(target.new_name.clone()),
                    certainty: Certainty::Unproven(Why::Text),
                });
            }
        }
    }
    found.sort_by_key(|f| f.span.start);
    found
}

fn source<'p>(
    project: &'p DbtProject,
    source: Option<&str>,
    table: Option<&str>,
) -> Option<&'p Relation> {
    project.find_source(source?, table?).map(|s| &s.relation)
}

/// One `name:` value of a block-style YAML file.
#[derive(Debug, PartialEq, Eq)]
struct YamlName {
    span: std::ops::Range<usize>,
    /// The keys above it, itself last.
    keys: Vec<String>,
    /// The names of the list items it sits in, itself last.
    owners: Vec<Option<String>>,
}

enum Frame {
    Key(usize, String),
    Item(usize, usize),
}

impl Frame {
    fn indent(&self) -> usize {
        match self {
            Self::Key(indent, _) | Self::Item(indent, _) => *indent,
        }
    }
}

fn yaml_names(text: &str) -> Vec<YamlName> {
    let mut frames: Vec<Frame> = Vec::new();
    let mut item_names: Vec<Option<String>> = Vec::new();
    let mut raw: Vec<(std::ops::Range<usize>, Vec<String>, Vec<usize>)> = Vec::new();
    let mut line_start = 0;
    for line in text.split_inclusive('\n') {
        let start = line_start;
        line_start += line.len();
        let body = line.trim_end();
        let mut at = body.len() - body.trim_start_matches(' ').len();
        if body[at..].is_empty() || body[at..].starts_with(['#', '\t']) {
            continue;
        }
        while let Some(rest) = body[at..].strip_prefix("- ") {
            frames.retain(|f| f.indent() < at || (f.indent() == at && matches!(f, Frame::Key(..))));
            frames.push(Frame::Item(at, item_names.len()));
            item_names.push(None);
            at += 2 + (rest.len() - rest.trim_start_matches(' ').len());
        }
        let Some((key, value)) = body[at..].split_once(':') else {
            continue;
        };
        frames.retain(|f| f.indent() < at);
        frames.push(Frame::Key(at, key.trim().to_string()));
        if key.trim() != "name" {
            continue;
        }
        let lead = value.len() - value.trim_start().len();
        let value_at = at + key.len() + 1 + lead;
        let value = value.trim_start();
        let (value, value_at) = match value.chars().next() {
            Some(q @ ('\'' | '"')) => {
                let inner = &value[1..];
                (inner.split(q).next().unwrap_or(""), value_at + 1)
            }
            _ => (value.split(" #").next().unwrap_or("").trim_end(), value_at),
        };
        if value.is_empty() {
            continue;
        }
        let keys = frames
            .iter()
            .filter_map(|f| match f {
                Frame::Key(_, key) => Some(key.clone()),
                Frame::Item(..) => None,
            })
            .collect();
        let items: Vec<usize> = frames
            .iter()
            .filter_map(|f| match f {
                Frame::Item(_, id) => Some(*id),
                Frame::Key(..) => None,
            })
            .collect();
        if let Some(&item) = items.last() {
            item_names[item] = Some(value.to_string());
        }
        raw.push((
            start + value_at..start + value_at + value.len(),
            keys,
            items,
        ));
    }
    raw.into_iter()
        .map(|(span, keys, items)| YamlName {
            span,
            keys,
            owners: items.into_iter().map(|i| item_names[i].clone()).collect(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::DatabaseType;
    use sqlly_intel::dbt::LoadOptions;

    const YAML: &str = "version: 2\nsources:\n  - name: raw\n    schema: raw\n    tables:\n      - name: customers\n        columns:\n          - name: email\n            description: the email of customers\nmodels:\n- columns:\n  - name: email\n  name: \"clients\"\n";

    fn project(dir: &Path) -> DbtProject {
        let write = |name: &str, text: &str| {
            let path = dir.join(name);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            std::fs::write(path, text).expect("write");
        };
        write(
            "dbt_project.yml",
            "name: shop\nprofile: shop\nmodel-paths: [models]\n",
        );
        write(
            "profiles.yml",
            "shop:\n  target: dev\n  outputs:\n    dev:\n      type: postgres\n      schema: public\n      dbname: app\n",
        );
        write("models/schema.yml", YAML);
        write(
            "models/clients.sql",
            "select * from {{ source('raw', 'customers') }}",
        );
        write("models/report.sql", "select 1");
        DbtProject::load(dir, &LoadOptions::default()).expect("project")
    }

    fn target(schema: &str, table: &str, column: Option<&str>, new: &str) -> Target {
        Target {
            db: DatabaseType::Postgres,
            database: "app".into(),
            schema: schema.into(),
            table: table.into(),
            column: column.map(Into::into),
            new_name: new.into(),
        }
    }

    fn proven(text: &str, found: &[Found]) -> String {
        let mut out = text.to_string();
        for f in found.iter().rev() {
            if let (Certainty::Proven, Some(new)) = (f.certainty, &f.replacement) {
                out.replace_range(f.span.clone(), new);
            }
        }
        out
    }

    #[test]
    fn a_ref_follows_the_model_and_keeps_an_unrelated_name() {
        let dir = tempfile::tempdir().expect("dir");
        let project = project(dir.path());
        let target = target("public", "clients", None, "buyers");
        let sql = "select clients.id from {{ ref('clients') }} -- {{ ref('report') }}";
        let file = dir.path().join("models/report.sql");
        let found = find_in_sql(sql, &file, &project, &target, &Catalog::default());
        assert_eq!(
            proven(sql, &found),
            "select buyers.id from {{ ref('buyers') }} -- {{ ref('report') }}"
        );
    }

    #[test]
    fn a_source_column_is_renamed_and_the_model_keeps_its_output() {
        let dir = tempfile::tempdir().expect("dir");
        let project = project(dir.path());
        let target = target("raw", "customers", Some("email"), "contact");
        let sql = "select c.email from {{ source('raw', 'customers') }} c";
        let file = dir.path().join("models/report.sql");
        let found = find_in_sql(sql, &file, &project, &target, &Catalog::default());
        assert_eq!(
            proven(sql, &found),
            "select c.contact AS email from {{ source('raw', 'customers') }} c"
        );
    }

    #[test]
    fn yaml_names_are_proven_by_their_place() {
        let dir = tempfile::tempdir().expect("dir");
        let project = project(dir.path());
        let found = find_in_yaml(
            YAML,
            &project,
            &target("raw", "customers", Some("email"), "contact"),
        );
        let proven: Vec<_> = found
            .iter()
            .filter(|f| f.certainty == Certainty::Proven)
            .collect();
        assert_eq!(proven.len(), 1);
        assert_eq!(&YAML[proven[0].span.clone()], "email");
        // The description and the other model's column stay unproven.
        assert_eq!(found.len(), 3);
    }

    #[test]
    fn a_list_item_named_after_its_children_still_owns_them() {
        let names = yaml_names(YAML);
        let column = names
            .iter()
            .find(|n| n.keys == ["models", "columns", "name"])
            .expect("column");
        assert_eq!(
            column.owners,
            [Some("clients".to_string()), Some("email".to_string())]
        );
    }

    #[test]
    fn only_a_ref_or_a_model_entry_names_a_model() {
        let sql = "select * from {{ ref('pkg', 'clients') }}, {{ source('raw', 'clients') }}";
        let first = sql.find("clients").expect("ref");
        let second = sql.rfind("clients").expect("source");
        assert!(names_a_model(sql, first, false));
        assert!(!names_a_model(sql, second, false));
        let model = YAML.find("clients").expect("model");
        assert!(names_a_model(YAML, model, true));
        let source = YAML.find("customers").expect("source");
        assert!(!names_a_model(YAML, source, true));
    }

    #[test]
    fn a_name_in_a_config_is_listed_and_not_proven() {
        let dir = tempfile::tempdir().expect("dir");
        let project = project(dir.path());
        let target = target("raw", "customers", Some("email"), "contact");
        let sql = "{{ config(unique_key='email') }} select 1";
        let file = dir.path().join("models/report.sql");
        let found = find_in_sql(sql, &file, &project, &target, &Catalog::default());
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].certainty, Certainty::Unproven(Why::Text));
    }

    #[test]
    fn another_schema_is_not_proven() {
        let dir = tempfile::tempdir().expect("dir");
        let project = project(dir.path());
        let found = find_in_yaml(YAML, &project, &target("prod", "customers", None, "buyers"));
        assert!(found.iter().all(|f| f.certainty != Certainty::Proven));
        assert!(!found.is_empty());
    }
}
