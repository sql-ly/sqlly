//! What each Schema view shows, worked out from data alone so it can be
//! tested without a window: notes, one grid and one script.

use sqlly_fabric::ResourceKey;
use sqlly_fabric::schema::catalog::{Catalog, CatalogPart, UnreadProblem};
use sqlly_fabric::schema::checks::{CheckKind, CheckPlan, NotChecked, Outcome};
use sqlly_fabric::schema::compare::{
    Change, Effect, GitSync, What, compare, deploy_script, likely_renames, likely_table_renames,
};
use sqlly_fabric::schema::depends::{Source, Use, dependencies};
use sqlly_fabric::schema::migrate::{CopyMethod, Issue, Level, Migration, Origin, copy_steps};
use sqlly_fabric::schema::movement::{
    AddressProblem, FileType, check_address, copy_into, create_table_as,
};
use sqlly_fabric::schema::notes::{NotePath, Notes};
use sqlly_fabric::schema::project;
use sqlly_fabric::schema::relations::{mermaid, relations};
use sqlly_fabric::schema::script::{TableRows, full_script, unscripted_keys};

use crate::localization::{format as tf, text as t};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(super) enum View {
    #[default]
    Script,
    Compare,
    Depends,
    Diagram,
    Notes,
    Checks,
    Load,
    Project,
    Migrate,
}

impl View {
    pub(super) const ALL: [View; 9] = [
        Self::Script,
        Self::Compare,
        Self::Depends,
        Self::Diagram,
        Self::Notes,
        Self::Checks,
        Self::Load,
        Self::Project,
        Self::Migrate,
    ];

    pub(super) fn label_key(self) -> &'static str {
        match self {
            Self::Script => "fabric_studio.schema.view_script",
            Self::Compare => "fabric_studio.schema.view_compare",
            Self::Depends => "fabric_studio.schema.view_depends",
            Self::Diagram => "fabric_studio.schema.view_diagram",
            Self::Notes => "fabric_studio.schema.view_notes",
            Self::Checks => "fabric_studio.schema.view_checks",
            Self::Load => "fabric_studio.schema.view_load",
            Self::Project => "fabric_studio.schema.view_project",
            Self::Migrate => "fabric_studio.schema.view_migrate",
        }
    }

    /// Needs a warehouse to be read first.
    pub(super) fn reads_item(self) -> bool {
        self != Self::Migrate
    }
}

/// A line above the grid. A warning gets the warning glyph.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Line {
    pub(super) warn: bool,
    pub(super) text: String,
}

fn info(text: String) -> Line {
    Line { warn: false, text }
}

fn warn(text: String) -> Line {
    Line { warn: true, text }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Output {
    pub(super) lines: Vec<Line>,
    pub(super) headers: Vec<String>,
    pub(super) rows: Vec<Vec<String>>,
    pub(super) script: String,
    /// The script is SQL for a query tab; otherwise it is only copied.
    pub(super) sql: bool,
}

fn headers(keys: &[&str]) -> Vec<String> {
    keys.iter().map(|k| t(k)).collect()
}

fn count(key: &str, n: usize) -> String {
    tf(key, &[("count", &n.to_string())])
}

fn part_word(part: CatalogPart) -> String {
    t(match part {
        CatalogPart::Columns => "fabric_studio.schema.part_columns",
        CatalogPart::Keys => "fabric_studio.schema.part_keys",
        CatalogPart::ForeignKeys => "fabric_studio.schema.part_foreign_keys",
        CatalogPart::Clustering => "fabric_studio.schema.part_clustering",
        CatalogPart::Modules => "fabric_studio.schema.part_modules",
        CatalogPart::References => "fabric_studio.schema.part_references",
        CatalogPart::Protection => "fabric_studio.schema.part_protection",
    })
}

/// One line per part of the catalog that is missing or cut off.
pub(super) fn gaps(catalog: &Catalog) -> Vec<Line> {
    let mut out: Vec<Line> = catalog
        .unread
        .iter()
        .map(|u| {
            let part = part_word(u.part);
            warn(match &u.problem {
                UnreadProblem::Failed(error) => tf(
                    "fabric_studio.schema.gap_failed",
                    &[("part", &part), ("error", error)],
                ),
                UnreadProblem::CutOff => tf("fabric_studio.schema.gap_cut_off", &[("part", &part)]),
            })
        })
        .collect();
    let hidden = catalog
        .modules
        .iter()
        .filter(|m| m.definition.is_none())
        .count();
    if hidden > 0 {
        out.push(warn(count("fabric_studio.schema.gap_definitions", hidden)));
    }
    out
}

/// How many missing keys a warning names.
const KEYS_NAMED: usize = 5;

/// Warns about keys the warehouse lists but no script made from this catalog
/// holds, because their columns could not be read.
fn missing_keys(catalog: &Catalog) -> Option<Line> {
    let missing = unscripted_keys(catalog);
    if missing.is_empty() {
        return None;
    }
    let names: Vec<String> = missing
        .iter()
        .take(KEYS_NAMED)
        .map(|k| format!("{} ({})", k.name, k.table))
        .collect();
    let (count, keys) = (missing.len().to_string(), names.join(", "));
    let arguments = [("count", count.as_str()), ("keys", keys.as_str())];
    Some(warn(tf(
        if missing.len() > KEYS_NAMED {
            "fabric_studio.schema.keys_not_scripted_many"
        } else {
            "fabric_studio.schema.keys_not_scripted"
        },
        &arguments,
    )))
}

/// Warns about masks and row-level security, which no script creates and no
/// comparison compares.
fn left_out_protection(catalog: &Catalog) -> Option<Line> {
    let places: std::collections::BTreeSet<String> =
        catalog.protections.iter().map(|p| p.place()).collect();
    if places.is_empty() {
        return None;
    }
    let mut names: Vec<String> = places.iter().take(KEYS_NAMED).cloned().collect();
    if places.len() > KEYS_NAMED {
        names.push("…".into());
    }
    Some(warn(tf(
        "fabric_studio.schema.protection_left_out",
        &[
            ("count", &places.len().to_string()),
            ("places", &names.join(", ")),
        ],
    )))
}

pub(super) fn script_view(catalog: &Catalog, rows: &[TableRows]) -> Output {
    let mut lines = gaps(catalog);
    lines.extend(missing_keys(catalog));
    lines.extend(left_out_protection(catalog));
    let cut = rows.iter().filter(|r| r.cut_off).count();
    if cut > 0 {
        lines.push(warn(count("fabric_studio.schema.rows_cut_off", cut)));
    }
    let failed = rows.iter().filter(|r| r.error.is_some()).count();
    if failed > 0 {
        lines.push(warn(count("fabric_studio.schema.rows_failed", failed)));
    }
    let table = |name: String, kind: String, columns: String| vec![name, kind, columns];
    let mut list: Vec<Vec<String>> = catalog
        .tables
        .iter()
        .map(|x| {
            table(
                x.full_name(),
                t("fabric_studio.schema.kind_table"),
                x.columns.len().to_string(),
            )
        })
        .collect();
    list.extend(
        catalog
            .modules
            .iter()
            .map(|m| table(m.full_name(), m.kind.keyword().to_string(), String::new())),
    );
    Output {
        lines,
        headers: headers(&[
            "fabric_studio.schema.col_object",
            "fabric_studio.schema.col_kind",
            "fabric_studio.schema.col_columns",
        ]),
        rows: list,
        script: full_script(catalog, rows),
        sql: true,
    }
}

fn effect_word(effect: Effect) -> String {
    t(match effect {
        Effect::LosesData => "fabric_studio.schema.effect_loses_data",
        Effect::RebuildsTable => "fabric_studio.schema.effect_rebuilds",
        Effect::CanBreakCallers => "fabric_studio.schema.effect_breaks",
        Effect::ChangesDefinition => "fabric_studio.schema.effect_definition",
        Effect::AddsOnly => "fabric_studio.schema.effect_adds",
    })
}

fn git_word(git: GitSync) -> String {
    t(match git {
        GitSync::Applies => "fabric_studio.schema.git_applies",
        GitSync::BlockedByDataLoss => "fabric_studio.schema.git_blocked_loss",
        GitSync::BlockedByRebuild => "fabric_studio.schema.git_blocked_rebuild",
        GitSync::LeavesObject => "fabric_studio.schema.git_leaves",
    })
}

fn what_word(what: What) -> String {
    t(match what {
        What::TableMissing | What::ModuleMissing => "fabric_studio.schema.what_missing",
        What::TableExtra | What::ModuleExtra => "fabric_studio.schema.what_extra",
        What::ColumnAdded => "fabric_studio.schema.what_column_added",
        What::ColumnRemoved => "fabric_studio.schema.what_column_removed",
        What::TypeWidened | What::TypeChanged => "fabric_studio.schema.what_type",
        What::NullabilityChanged => "fabric_studio.schema.what_nullability",
        What::IdentityChanged => "fabric_studio.schema.what_identity",
        What::CollationChanged => "fabric_studio.schema.what_collation",
        What::ClusteringChanged => "fabric_studio.schema.what_clustering",
        What::KeyAdded => "fabric_studio.schema.what_key_added",
        What::KeyRemoved => "fabric_studio.schema.what_key_removed",
        What::ModuleChanged => "fabric_studio.schema.what_code",
    })
}

pub(super) fn compare_view(source: &Catalog, target: &Catalog, drops: bool) -> Output {
    let changes: Vec<Change> = compare(source, target);
    let mut lines = gaps(source);
    lines.extend(gaps(target));
    lines.extend(missing_keys(source));
    lines.extend(left_out_protection(source));
    lines.extend(missing_keys(target));
    lines.extend(left_out_protection(target));
    let of = |effect| changes.iter().filter(|c| c.effect == effect).count();
    let lost = of(Effect::LosesData);
    if changes.is_empty() {
        lines.push(info(t(if lines.is_empty() {
            "fabric_studio.schema.compare_same"
        } else {
            "fabric_studio.schema.compare_same_partial"
        })));
    }
    if lost > 0 {
        lines.push(warn(count("fabric_studio.schema.compare_loses", lost)));
    }
    let rebuilt = of(Effect::RebuildsTable);
    if rebuilt > 0 {
        lines.push(warn(count(
            "fabric_studio.schema.compare_rebuilds",
            rebuilt,
        )));
    }
    for (old, new, statement) in likely_table_renames(source, &changes, target) {
        lines.push(warn(tf(
            "fabric_studio.schema.compare_table_rename",
            &[("old", &old), ("new", &new), ("statement", &statement)],
        )));
    }
    for (table, old, new, statement) in likely_renames(source, &changes, target) {
        lines.push(info(tf(
            "fabric_studio.schema.compare_rename",
            &[
                ("table", &table),
                ("old", &old),
                ("new", &new),
                ("statement", &statement),
            ],
        )));
    }
    if !changes.is_empty() {
        lines.push(info(t("fabric_studio.schema.compare_git_note")));
    }
    Output {
        lines,
        headers: headers(&[
            "fabric_studio.schema.col_effect",
            "fabric_studio.schema.col_object",
            "fabric_studio.schema.col_part",
            "fabric_studio.schema.col_change",
            "fabric_studio.schema.col_source",
            "fabric_studio.schema.col_target",
            "fabric_studio.schema.col_git",
        ]),
        rows: changes
            .iter()
            .map(|c| {
                vec![
                    effect_word(c.effect),
                    c.object.clone(),
                    c.part.clone(),
                    what_word(c.what),
                    c.source.clone(),
                    c.target.clone(),
                    git_word(c.git),
                ]
            })
            .collect(),
        script: deploy_script(source, target, &changes, drops),
        sql: true,
    }
}

pub(super) fn depends_view(catalog: &Catalog) -> Output {
    let (found, incomplete) = dependencies(catalog);
    let mut lines = vec![info(t("fabric_studio.schema.depends_note"))];
    lines.extend(gaps(catalog));
    if !incomplete.is_empty() {
        lines.push(warn(tf(
            "fabric_studio.schema.depends_incomplete",
            &[("objects", &incomplete.join(", "))],
        )));
    }
    let rows = found
        .iter()
        .map(|d| {
            vec![
                d.from.clone(),
                t(match d.how {
                    Use::Reads => "fabric_studio.schema.use_reads",
                    Use::Writes => "fabric_studio.schema.use_writes",
                    Use::Runs => "fabric_studio.schema.use_runs",
                    Use::Refers => "fabric_studio.schema.use_refers",
                }),
                d.to.clone(),
                t(match d.source {
                    Source::Parsed => "fabric_studio.schema.source_parsed",
                    Source::ForeignKey => "fabric_studio.schema.source_foreign_key",
                    Source::Catalog => "fabric_studio.schema.source_catalog",
                }),
                t(if d.found {
                    "fabric_studio.schema.found_here"
                } else {
                    "fabric_studio.schema.found_elsewhere"
                }),
            ]
        })
        .collect();
    Output {
        lines,
        headers: headers(&[
            "fabric_studio.schema.col_object",
            "fabric_studio.schema.col_use",
            "fabric_studio.schema.col_uses",
            "fabric_studio.schema.col_found_by",
            "fabric_studio.schema.col_where",
        ]),
        rows,
        script: String::new(),
        sql: false,
    }
}

pub(super) fn diagram_view(catalog: &Catalog) -> Output {
    let found = relations(catalog);
    let mut lines = gaps(catalog);
    if found.iter().any(|r| r.guessed) {
        lines.push(info(t("fabric_studio.schema.diagram_guess_note")));
    }
    Output {
        lines,
        headers: headers(&[
            "fabric_studio.schema.col_table",
            "fabric_studio.schema.col_columns",
            "fabric_studio.schema.col_parent",
            "fabric_studio.schema.col_parent_columns",
            "fabric_studio.schema.col_found_by",
        ]),
        rows: found
            .iter()
            .map(|r| {
                vec![
                    r.child.clone(),
                    r.child_columns.join(", "),
                    r.parent.clone(),
                    r.parent_columns.join(", "),
                    t(if r.guessed {
                        "fabric_studio.schema.source_guessed"
                    } else {
                        "fabric_studio.schema.source_foreign_key"
                    }),
                ]
            })
            .collect(),
        script: mermaid(catalog),
        sql: false,
    }
}

/// Every table and column a description can be written for.
pub(super) fn note_paths(catalog: &Catalog) -> Vec<NotePath> {
    let mut out = Vec::new();
    for x in &catalog.tables {
        let path = |column: Option<String>| NotePath {
            schema: x.schema.clone(),
            object: x.name.clone(),
            column,
        };
        out.push(path(None));
        out.extend(x.columns.iter().map(|c| path(Some(c.name.clone()))));
    }
    out.extend(catalog.modules.iter().map(|m| NotePath {
        schema: m.schema.clone(),
        object: m.name.clone(),
        column: None,
    }));
    out
}

pub(super) fn notes_view(
    item: &ResourceKey,
    name: &str,
    notes: &Notes,
    catalog: &Catalog,
    kept: bool,
) -> Output {
    let mut lines = vec![info(t(if kept {
        "fabric_studio.schema.notes_local"
    } else {
        "fabric_studio.schema.notes_memory_only"
    }))];
    lines.extend(gaps(catalog));
    let orphans = notes.orphans(item, catalog);
    if !orphans.is_empty() {
        let names: Vec<String> = orphans.iter().map(NotePath::label).collect();
        lines.push(warn(tf(
            "fabric_studio.schema.notes_orphans",
            &[("objects", &names.join(", "))],
        )));
    }
    let rows = note_paths(catalog)
        .into_iter()
        .chain(orphans)
        .filter_map(|p| notes.get(item, &p).map(|text| vec![p.label(), text.into()]))
        .collect();
    Output {
        lines,
        headers: headers(&[
            "fabric_studio.schema.col_object",
            "fabric_studio.schema.col_description",
        ]),
        rows,
        script: notes.dictionary(item, name, catalog),
        sql: false,
    }
}

pub(super) fn checks_view(catalog: &Catalog, plan: &CheckPlan, outcomes: &[Outcome]) -> Output {
    let mut lines = vec![info(t("fabric_studio.schema.checks_note"))];
    lines.extend(gaps(catalog));
    let done = outcomes
        .iter()
        .filter(|o| !matches!(o, Outcome::Waiting))
        .count();
    let bad = outcomes
        .iter()
        .filter(|o| matches!(o, Outcome::Found(_)))
        .count();
    lines.push(Line {
        warn: bad > 0,
        text: tf(
            "fabric_studio.schema.checks_summary",
            &[
                ("done", &done.to_string()),
                ("total", &plan.checks.len().to_string()),
                ("bad", &bad.to_string()),
                ("skipped", &plan.skipped.len().to_string()),
            ],
        ),
    });
    let mut rows: Vec<Vec<String>> = plan
        .checks
        .iter()
        .enumerate()
        .map(|(ix, c)| {
            vec![
                match outcomes.get(ix).unwrap_or(&Outcome::Waiting) {
                    Outcome::Waiting => t("fabric_studio.schema.check_waiting"),
                    Outcome::Passed => t("fabric_studio.schema.check_passed"),
                    Outcome::Found(n) => tf(
                        "fabric_studio.schema.check_found",
                        &[("count", &n.to_string())],
                    ),
                    Outcome::Failed(error) => tf(
                        "fabric_studio.schema.check_failed",
                        &[("error", error.as_str())],
                    ),
                },
                t(match c.kind {
                    CheckKind::DuplicateKey => "fabric_studio.schema.check_duplicates",
                    CheckKind::NullInKey => "fabric_studio.schema.check_nulls",
                    CheckKind::OrphanedRows => "fabric_studio.schema.check_orphans",
                }),
                c.table.clone(),
                c.key.clone(),
                c.columns.join(", "),
            ]
        })
        .collect();
    rows.extend(plan.skipped.iter().map(|x| {
        vec![
            t("fabric_studio.schema.check_skipped"),
            t(match x.why {
                NotChecked::NoKeyDeclared => "fabric_studio.schema.skip_no_key",
                NotChecked::ParentMissing => "fabric_studio.schema.skip_no_parent",
                NotChecked::KeysNotRead => "fabric_studio.schema.skip_keys_unread",
                NotChecked::ForeignKeysNotRead => "fabric_studio.schema.skip_foreign_unread",
            }),
            x.table.clone(),
            x.key.clone(),
            String::new(),
        ]
    }));
    // The script to open: the bad rows found, or every count when none are.
    let found: Vec<&str> = plan
        .checks
        .iter()
        .zip(outcomes)
        .filter(|(_, o)| matches!(o, Outcome::Found(_)))
        .map(|(c, _)| c.rows_sql.as_str())
        .collect();
    let script = if found.is_empty() {
        sqlly_fabric::schema::checks::script(plan)
    } else {
        found.join("\n\n")
    };
    Output {
        lines,
        headers: headers(&[
            "fabric_studio.schema.col_result",
            "fabric_studio.schema.col_check",
            "fabric_studio.schema.col_table",
            "fabric_studio.schema.col_key",
            "fabric_studio.schema.col_columns",
        ]),
        rows,
        script,
        sql: true,
    }
}

pub(super) fn address_problem(problem: AddressProblem) -> String {
    t(match problem {
        AddressProblem::Empty => "fabric_studio.schema.address_empty",
        AddressProblem::NotHttps => "fabric_studio.schema.address_not_https",
        AddressProblem::UnknownHost => "fabric_studio.schema.address_unknown_host",
        AddressProblem::HasSignature => "fabric_studio.schema.address_signature",
    })
}

/// The load statements of one table: `COPY INTO` once there is an address,
/// and `CREATE TABLE AS SELECT` always.
pub(super) fn load_view(
    catalog: &Catalog,
    table: Option<&NotePath>,
    address: &str,
    file: FileType,
) -> Output {
    let mut out = Output {
        sql: true,
        ..Output::default()
    };
    let Some(table) = table.and_then(|p| catalog.table(&p.schema, &p.object)) else {
        out.lines
            .push(info(t("fabric_studio.schema.load_pick_table")));
        return out;
    };
    let copy = match check_address(address).and_then(|()| copy_into(table, address, file)) {
        Ok(sql) => {
            if FileType::from_address(address).is_some_and(|guess| guess != file) {
                out.lines
                    .push(warn(t("fabric_studio.schema.address_type_differs")));
            }
            format!("{sql}\n\n")
        }
        Err(problem) => {
            out.lines.push(Line {
                warn: problem != AddressProblem::Empty,
                text: address_problem(problem),
            });
            String::new()
        }
    };
    out.lines
        .push(info(t("fabric_studio.schema.load_export_note")));
    out.script = format!(
        "{copy}{}",
        create_table_as(table, &format!("{}_copy", table.name))
    );
    out
}

pub(super) fn project_view(name: &str, server: Option<&str>, catalog: &Catalog) -> Output {
    let mut lines = gaps(catalog);
    lines.extend(missing_keys(catalog));
    lines.extend(left_out_protection(catalog));
    lines.push(info(tf(
        "fabric_studio.schema.project_note",
        &[
            ("sdk", project::SDK_VERSION),
            ("dacpac", project::SYSTEM_DACPAC_VERSION),
        ],
    )));
    Output {
        lines,
        headers: headers(&["fabric_studio.schema.col_file"]),
        rows: project::files(name, catalog)
            .into_iter()
            .map(|f| vec![f.path])
            .collect(),
        script: project::commands(name, server, Some(name)),
        sql: false,
    }
}

fn level_word(level: Level) -> String {
    t(match level {
        Level::Fix => "fabric_studio.schema.level_fix",
        Level::Check => "fabric_studio.schema.level_check",
        Level::Done => "fabric_studio.schema.level_done",
    })
}

fn migration_issue_key(issue: Issue) -> &'static str {
    match issue {
        Issue::TypeMapped => "fabric_studio.schema.issue_type_mapped",
        Issue::TypeHasNoMatch => "fabric_studio.schema.issue_type_no_match",
        Issue::OffsetLost => "fabric_studio.schema.issue_offset_lost",
        Issue::FractionCut => "fabric_studio.schema.issue_fraction_cut",
        Issue::LengthInBytes => "fabric_studio.schema.issue_length_in_bytes",
        Issue::BecomesMax => "fabric_studio.schema.issue_becomes_max",
        Issue::LargeValueLimit => "fabric_studio.schema.issue_large_value_limit",
        Issue::PaddingLost => "fabric_studio.schema.issue_padding_lost",
        Issue::IdentitySeedLost => "fabric_studio.schema.issue_identity_seed_lost",
        Issue::IdentityBecomesBigint => "fabric_studio.schema.issue_identity_bigint",
        Issue::ReferencesBigint => "fabric_studio.schema.issue_references_bigint",
        Issue::ComputedColumn => "fabric_studio.schema.issue_computed_column",
        Issue::DefaultDropped => "fabric_studio.schema.issue_default_dropped",
        Issue::CheckDropped => "fabric_studio.schema.issue_check_dropped",
        Issue::ColumnOption => "fabric_studio.schema.issue_column_option",
        Issue::TableOption => "fabric_studio.schema.issue_table_option",
        Issue::KeyNotEnforced => "fabric_studio.schema.issue_key_not_enforced",
        Issue::KeyOnLargeColumn => "fabric_studio.schema.issue_key_on_large_column",
        Issue::CollationChanges => "fabric_studio.schema.issue_collation_changes",
        Issue::TooManyColumns => "fabric_studio.schema.issue_too_many_columns",
        Issue::BadName => "fabric_studio.schema.issue_bad_name",
        Issue::ObjectNotSupported => "fabric_studio.schema.issue_object_not_supported",
        Issue::IndexNotNeeded => "fabric_studio.schema.issue_index_not_needed",
        Issue::TriggerNotSupported => "fabric_studio.schema.issue_trigger_not_supported",
        Issue::CodeToChange => "fabric_studio.schema.issue_code_to_change",
        Issue::NotRead => "fabric_studio.schema.issue_not_read",
    }
}

pub(super) fn origin_word(origin: Origin) -> String {
    t(match origin {
        Origin::SqlServer2022 => "fabric_studio.schema.origin_sql_2022",
        Origin::SqlServerOlder => "fabric_studio.schema.origin_sql_older",
        Origin::AzureSqlDatabase => "fabric_studio.schema.origin_azure_sql",
        Origin::ManagedInstance => "fabric_studio.schema.origin_managed",
        Origin::Synapse => "fabric_studio.schema.origin_synapse",
    })
}

pub(super) fn migrate_view(migration: Option<&Migration>, origin: Origin) -> Output {
    let Some(m) = migration else {
        return Output {
            lines: vec![info(t("fabric_studio.schema.migrate_start"))],
            sql: true,
            ..Output::default()
        };
    };
    let (fix, check, done) = m.counts();
    let mut lines = Vec::new();
    if m.source.tables.is_empty() && m.source.modules.is_empty() {
        lines.push(warn(t("fabric_studio.schema.migrate_nothing")));
    } else {
        lines.push(Line {
            warn: fix > 0,
            text: tf(
                "fabric_studio.schema.migrate_summary",
                &[
                    ("tables", &m.source.tables.len().to_string()),
                    ("modules", &m.source.modules.len().to_string()),
                    ("fix", &fix.to_string()),
                    ("check", &check.to_string()),
                    ("done", &done.to_string()),
                ],
            ),
        });
        lines.push(info(t(if origin.writes_parquet() {
            "fabric_studio.schema.migrate_copy_both"
        } else {
            "fabric_studio.schema.migrate_copy_only"
        })));
        let single = copy_steps(m, origin)
            .iter()
            .filter(|step| step.methods.contains(&CopyMethod::SingleCopy))
            .count();
        if single > 0 {
            lines.push(info(count("fabric_studio.schema.migrate_no_split", single)));
        }
    }
    Output {
        lines,
        headers: headers(&[
            "fabric_studio.schema.col_level",
            "fabric_studio.schema.col_object",
            "fabric_studio.schema.col_part",
            "fabric_studio.schema.col_from",
            "fabric_studio.schema.col_to",
            "fabric_studio.schema.col_note",
        ]),
        rows: m
            .findings
            .iter()
            .map(|f| {
                vec![
                    level_word(f.level),
                    f.object.clone(),
                    f.part.clone(),
                    f.from.clone(),
                    f.to.clone(),
                    t(migration_issue_key(f.issue)),
                ]
            })
            .collect(),
        script: m.script(),
        sql: true,
    }
}

/// The copy scripts of every table, one after another.
pub(super) fn copy_script(m: &Migration, origin: Origin) -> String {
    copy_steps(m, origin)
        .into_iter()
        .map(|step| step.script)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Why a read failed, for the words on screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReadProblem {
    Denied,
    Throttled,
    Other,
}

/// Sorts a server message. Anything not clearly a refusal or a full
/// capacity is shown as it came.
pub(super) fn read_problem(message: &str) -> ReadProblem {
    let m = message.to_lowercase();
    if m.contains("permission") || m.contains("login failed") || m.contains("not authorized") {
        ReadProblem::Denied
    } else if m.contains("capacity") && (m.contains("limit") || m.contains("exceed")) {
        ReadProblem::Throttled
    } else {
        ReadProblem::Other
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_fabric::schema::{checks, migrate, samples};

    fn key() -> ResourceKey {
        ResourceKey {
            workspace_id: "w".into(),
            item_id: "i".into(),
        }
    }

    #[test]
    fn a_key_missing_from_the_script_is_a_named_warning() {
        let mut catalog = samples::dev();
        assert!(missing_keys(&catalog).is_none());
        let table = catalog
            .tables
            .iter_mut()
            .find(|t| t.primary_key.is_some())
            .expect("a table with a key");
        let key = table.primary_key.as_mut().unwrap();
        key.columns.clear();
        let name = key.name.clone();
        let warned = |view: &Output| view.lines.iter().any(|l| l.text.contains(&name));
        assert!(warned(&script_view(&catalog, &[])));
        assert!(warned(&compare_view(&catalog, &samples::dev(), false)));
        assert!(warned(&project_view("Sales", None, &catalog)));
        assert!(missing_keys(&catalog).is_some_and(|l| l.warn));
    }

    #[test]
    fn every_view_has_something_to_show_for_the_sample() {
        let (dev, test) = (samples::dev(), samples::test());
        let plan = checks::plan(&dev);
        let m = migrate::analyze(samples::SQL_SERVER, &|_| Vec::new());
        for out in [
            script_view(&dev, &samples::rows()),
            compare_view(&dev, &test, false),
            depends_view(&dev),
            diagram_view(&dev),
            checks_view(&dev, &plan, &[]),
            project_view("Sales", None, &dev),
            migrate_view(Some(&m), Origin::Synapse),
        ] {
            assert!(!out.rows.is_empty(), "{:?}", out.headers);
            assert!(out.rows.iter().all(|r| r.len() == out.headers.len()));
        }
    }

    #[test]
    fn a_likely_table_rename_is_a_warning() {
        let target = samples::dev();
        let mut source = target.clone();
        let old = source.tables[0].full_name();
        source.tables[0].name = "renamed_here".into();
        let new = source.tables[0].full_name();
        let out = compare_view(&source, &target, true);
        assert!(
            out.lines
                .iter()
                .any(|l| l.warn && l.text.contains(&old) && l.text.contains(&new)),
            "{:?}",
            out.lines.iter().map(|l| &l.text).collect::<Vec<_>>()
        );
    }

    #[test]
    fn no_differences_needs_every_part_read_on_both_sides() {
        let same = t("fabric_studio.schema.compare_same");
        let says_same = |a: &Catalog, b: &Catalog| {
            compare_view(a, b, false)
                .lines
                .iter()
                .any(|l| l.text == same)
        };
        let full = samples::dev();
        assert!(says_same(&full, &full));
        for part in CatalogPart::ALL {
            let mut partial = full.clone();
            partial.apply(part, Err("denied".into()));
            assert!(!says_same(&partial, &full), "{part:?}");
            assert!(!says_same(&full, &partial), "{part:?}");
        }
    }

    #[test]
    fn masks_and_row_security_are_named_and_never_called_the_same() {
        let mut dev = samples::dev();
        dev.apply(
            CatalogPart::Protection,
            Ok(vec![
                ["dbo", "people", "MASK", "email"]
                    .iter()
                    .map(|c| Some(c.to_string()))
                    .collect(),
            ]),
        );
        assert!(
            script_view(&dev, &[])
                .lines
                .iter()
                .any(|l| l.warn && l.text.contains("dbo.people.email"))
        );
        assert!(
            !compare_view(&dev, &samples::dev(), false)
                .lines
                .iter()
                .any(|l| l.text == t("fabric_studio.schema.compare_same"))
        );
    }

    #[test]
    fn unread_parts_never_look_like_no_differences() {
        let mut dev = samples::dev();
        dev.apply(CatalogPart::Modules, Err("denied".into()));
        dev.apply(CatalogPart::Columns, Err("denied".into()));
        let out = compare_view(&dev, &dev.clone(), false);
        assert!(out.lines.iter().any(|l| l.warn));
        assert!(
            !out.lines
                .iter()
                .any(|l| l.text == t("fabric_studio.schema.compare_same"))
        );
    }

    #[test]
    fn a_check_that_did_not_run_is_not_a_pass() {
        let dev = samples::dev();
        let out = checks_view(&dev, &checks::plan(&dev), &[]);
        let passed = t("fabric_studio.schema.check_passed");
        assert!(out.rows.iter().all(|r| r[0] != passed));
    }

    #[test]
    fn an_address_with_a_secret_makes_no_statement() {
        let dev = samples::dev();
        let path = &note_paths(&dev)[0];
        let out = load_view(
            &dev,
            Some(path),
            "https://a.blob.core.windows.net/c/a.csv?sig=secret",
            FileType::Csv,
        );
        assert!(!out.script.contains("secret") && !out.script.contains("COPY INTO"));
    }

    #[test]
    fn descriptions_show_for_their_item_only() {
        let dev = samples::dev();
        let mut notes = Notes::default();
        notes
            .set(&key(), note_paths(&dev)[0].clone(), "Buyers")
            .unwrap();
        assert_eq!(notes_view(&key(), "n", &notes, &dev, true).rows.len(), 1);
    }

    #[test]
    fn refusals_and_full_capacities_are_told_apart() {
        assert_eq!(
            read_problem("The SELECT permission was denied on x"),
            ReadProblem::Denied
        );
        assert_eq!(
            read_problem("Your organization's capacity has exceeded its limits"),
            ReadProblem::Throttled
        );
        assert_eq!(read_problem("timeout"), ReadProblem::Other);
    }
}
