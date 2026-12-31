//! Shaping data inside the cluster: update policies, materialized views,
//! external tables, deduplication and continuous export. Every tool writes a
//! script to review; only an external table whose address holds a credential
//! is also created from here, so that the credential is never in a tab.

use std::rc::Rc;

use gpui::prelude::*;
use gpui::{AnyView, App, Context, Entity, Window};
use sqlly_kusto::ingest_plan::source::Secrets;
use sqlly_kusto::transforms::dedup::{Dedup, DedupIssue, Recipe};
use sqlly_kusto::transforms::export::{ContinuousExport, ExportIssue};
use sqlly_kusto::transforms::external_table::{ExternalIssue, ExternalKind, ExternalTable};
use sqlly_kusto::transforms::materialized_view::{MaterializedView, ViewIssue};
use sqlly_kusto::transforms::update_policy::{PolicyIssue, UpdatePolicy};

use super::ingest::forms::{
    Compare, Issue, Kind, Name, Output, ScriptTool, Spec, Submission, Test, Values,
};
use super::ingest::tools::{columns_from, hidden_note, source_fields, source_from};
use super::{StudioContext, kit};
use crate::localization::{format, text};
use crate::segmented::segmented_control;

/// Rows of the source a test run reads.
const TEST_ROWS: u32 = 1_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tab {
    UpdatePolicy,
    MaterializedView,
    ExternalTable,
    Dedup,
    Export,
}

impl Tab {
    const ALL: [Self; 5] = [
        Self::UpdatePolicy,
        Self::MaterializedView,
        Self::ExternalTable,
        Self::Dedup,
        Self::Export,
    ];

    fn spec(self) -> Spec {
        match self {
            Self::UpdatePolicy => update_policy(),
            Self::MaterializedView => materialized_view(),
            Self::ExternalTable => external_table(),
            Self::Dedup => dedup(),
            Self::Export => export(),
        }
    }
}

fn line(name: Name) -> (Name, Kind) {
    (name, Kind::Line(String::new()))
}

fn area(name: Name) -> (Name, Kind) {
    (name, Kind::Area(String::new()))
}

fn not_a_query() -> Issue {
    Issue::fatal(text("kusto_studio.transforms.issue.incomplete_query"))
}

fn policy_issue(issue: PolicyIssue) -> Issue {
    match issue {
        PolicyIssue::MissingSource => Issue::missing(Name::Source),
        PolicyIssue::MissingTarget => Issue::missing(Name::Target),
        PolicyIssue::SameTable => Issue::fatal(text("kusto_studio.transforms.policy.same_table")),
        PolicyIssue::Incomplete => not_a_query(),
        PolicyIssue::SourceNotUsed => {
            Issue::fatal(text("kusto_studio.transforms.policy.source_not_used"))
        }
        PolicyIssue::Forbidden(function) => Issue::fatal(format(
            "kusto_studio.transforms.policy.forbidden",
            &[("function", function)],
        )),
        PolicyIssue::LimitsRows => Issue::fatal(text("kusto_studio.transforms.policy.limits_rows")),
    }
}

fn update_policy() -> Spec {
    Spec {
        id: "kusto-transform-policy",
        title: text("kusto_studio.transforms.policy.title"),
        about: text("kusto_studio.transforms.policy.about"),
        docs: "https://learn.microsoft.com/kusto/management/update-policy",
        fields: vec![
            line(Name::Source),
            line(Name::Target),
            area(Name::Query),
            (Name::Transactional, Kind::Flag(true)),
            (Name::Propagate, Kind::Flag(false)),
        ],
        build: Rc::new(|values: &Values| {
            let policy = UpdatePolicy {
                source: values.text(Name::Source),
                target: values.text(Name::Target),
                query: values.text(Name::Query),
                transactional: values.flag(Name::Transactional),
                propagate: values.flag(Name::Propagate),
                enabled: true,
            };
            let mut issues: Vec<Issue> = policy.issues().into_iter().map(policy_issue).collect();
            issues.push(Issue::note(text(if policy.transactional {
                "kusto_studio.transforms.policy.transactional_note"
            } else {
                "kusto_studio.transforms.policy.loose_note"
            })));
            Output {
                issues,
                script: policy.add_command(),
                tests: vec![
                    Test {
                        label: text("kusto_studio.transforms.policy.test_button"),
                        query: policy.test_query(TEST_ROWS),
                        source: None,
                    },
                    Test {
                        label: text("kusto_studio.transforms.policy.show_button"),
                        query: policy.show_command(),
                        source: None,
                    },
                ],
                compare: Some(Compare {
                    query: policy.schema_query(),
                    table: policy.target.trim().to_string(),
                }),
                ..Output::default()
            }
        }),
    }
}

fn view_issue(issue: ViewIssue) -> Issue {
    let fatal = issue.is_fatal();
    let message = match issue {
        ViewIssue::MissingName => return Issue::missing(Name::Renamed),
        ViewIssue::MissingSource => return Issue::missing(Name::Source),
        ViewIssue::Incomplete => return not_a_query(),
        ViewIssue::NoSummarize | ViewIssue::TwoSummarizes | ViewIssue::SummarizeNotLast => {
            text("kusto_studio.transforms.view.one_summarize")
        }
        ViewIssue::DependsOnTime(name) | ViewIssue::ForbiddenOperator(name) => format(
            "kusto_studio.transforms.view.not_allowed",
            &[("name", name)],
        ),
        ViewIssue::BadLookback => text("kusto_studio.transforms.issue.bad_duration"),
        ViewIssue::LookbackNotAllowed => text("kusto_studio.transforms.view.lookback_refused"),
        ViewIssue::BadEffectiveDate => text("kusto_studio.transforms.view.bad_date"),
        ViewIssue::DateWithoutBackfill => text("kusto_studio.transforms.view.date_unused"),
        ViewIssue::BackfillReadsAll => text("kusto_studio.transforms.view.backfill_all"),
    };
    Issue {
        fatal,
        text: message,
    }
}

fn materialized_view() -> Spec {
    Spec {
        id: "kusto-transform-view",
        title: text("kusto_studio.transforms.view.title"),
        about: text("kusto_studio.transforms.view.about"),
        docs: "https://learn.microsoft.com/kusto/management/materialized-views/materialized-view-create",
        fields: vec![
            line(Name::Renamed),
            line(Name::Source),
            area(Name::Query),
            (Name::Backfill, Kind::Flag(false)),
            line(Name::EffectiveFrom),
            line(Name::Lookback),
            line(Name::Folder),
        ],
        build: Rc::new(|values: &Values| {
            let view = MaterializedView {
                name: values.text(Name::Renamed),
                source: values.text(Name::Source),
                query: values.text(Name::Query),
                backfill: values.flag(Name::Backfill),
                effective_from: values.text(Name::EffectiveFrom),
                lookback: values.text(Name::Lookback),
                folder: values.text(Name::Folder),
                doc: String::new(),
            };
            let mut issues: Vec<Issue> = view.issues().into_iter().map(view_issue).collect();
            if !view.lookback.trim().is_empty() {
                issues.push(Issue::note(text(
                    "kusto_studio.transforms.view.lookback_note",
                )));
            }
            Output {
                issues,
                script: view.command(),
                tests: vec![Test {
                    label: text("kusto_studio.transforms.view.test_button"),
                    query: view.test_query(TEST_ROWS),
                    source: None,
                }],
                ..Output::default()
            }
        }),
    }
}

fn external_issue(issue: ExternalIssue) -> Issue {
    match issue {
        ExternalIssue::MissingName => Issue::missing(Name::Renamed),
        ExternalIssue::NoColumns => Issue::missing(Name::Columns),
        ExternalIssue::MissingFormat => Issue::missing(Name::Format),
        ExternalIssue::PartitionColumnMissing(column)
        | ExternalIssue::PartitionColumnNotDatetime(column) => Issue::fatal(format(
            "kusto_studio.transforms.external.bad_partition",
            &[("column", column)],
        )),
        ExternalIssue::StoresCredential => {
            Issue::note(text("kusto_studio.transforms.external.stores_credential"))
        }
    }
}

fn external_table() -> Spec {
    let mut fields = vec![
        (
            Name::Kind,
            Kind::Choice(vec![
                text("kusto_studio.transforms.external.files_option"),
                "Delta Lake".to_string(),
            ]),
        ),
        line(Name::Renamed),
    ];
    fields.extend(source_fields());
    fields.extend([
        area(Name::Columns),
        (Name::Format, Kind::Line("parquet".into())),
        line(Name::PartitionBy),
        (Name::Header, Kind::Flag(false)),
        line(Name::Extension),
        line(Name::Folder),
    ]);
    Spec {
        id: "kusto-transform-external",
        title: text("kusto_studio.transforms.external.title"),
        about: text("kusto_studio.transforms.external.about"),
        docs: "https://learn.microsoft.com/kusto/management/external-tables-azure-storage",
        fields,
        build: Rc::new(|values: &Values| {
            let mut out = Output::default();
            let kind = values.choice(Name::Kind, &[ExternalKind::Files, ExternalKind::Delta]);
            // A Delta table may leave its columns to the files.
            let columns =
                if kind == ExternalKind::Delta && values.text(Name::Columns).trim().is_empty() {
                    Some(Vec::new())
                } else {
                    columns_from(values, &mut out.issues)
                };
            let location = match source_from(values) {
                Ok(location) => location,
                Err(issue) => {
                    out.issues.push(issue);
                    return out;
                }
            };
            let Some(columns) = columns else {
                return out;
            };
            hidden_note(&location, &mut out.issues);
            let table = ExternalTable {
                name: values.text(Name::Renamed),
                kind,
                columns,
                format: values.text(Name::Format),
                partition_by: values.text(Name::PartitionBy),
                headers: values.flag(Name::Header),
                extension: values.text(Name::Extension),
                folder: values.text(Name::Folder),
                location,
            };
            out.issues
                .extend(table.issues().into_iter().map(external_issue));
            out.issues.push(Issue::note(text(
                "kusto_studio.transforms.external.replaces_note",
            )));
            out.script = table.command(Secrets::Hidden);
            out.tests = vec![Test {
                label: text("kusto_studio.transforms.external.sample_button"),
                query: table.sample_query(),
                source: None,
            }];
            if table.location.has_secret() {
                out.send = Some(Submission {
                    command: table.command(Secrets::Sent),
                    table: table.name.trim().to_string(),
                    source: table.location,
                    counts_files: false,
                });
            }
            out
        }),
    }
}

fn dedup() -> Spec {
    let recipes = Recipe::ALL
        .iter()
        .map(|recipe| {
            text(match recipe {
                Recipe::Measure => "kusto_studio.transforms.dedup.measure_option",
                Recipe::AtQueryTime => "kusto_studio.transforms.dedup.query_option",
                Recipe::MaterializedView => "kusto_studio.transforms.dedup.view_option",
                Recipe::AtLoadTime => "kusto_studio.transforms.dedup.load_option",
                Recipe::SoftDelete => "kusto_studio.transforms.dedup.delete_option",
            })
        })
        .collect();
    Spec {
        id: "kusto-transform-dedup",
        title: text("kusto_studio.transforms.dedup.title"),
        about: text("kusto_studio.transforms.dedup.about"),
        docs: "https://learn.microsoft.com/azure/data-explorer/dealing-with-duplicates",
        fields: vec![
            (Name::Recipe, Kind::Choice(recipes)),
            line(Name::Table),
            line(Name::Keys),
            line(Name::NewestBy),
        ],
        build: Rc::new(|values: &Values| {
            let recipe = values.choice(Name::Recipe, &Recipe::ALL);
            let dedup = Dedup {
                table: values.text(Name::Table),
                keys: Dedup::keys_from(&values.text(Name::Keys)),
                newest_by: values.text(Name::NewestBy),
            };
            let mut issues: Vec<Issue> = dedup
                .issues()
                .into_iter()
                .filter(|issue| *issue != DedupIssue::MissingKeys || recipe != Recipe::AtLoadTime)
                .map(|issue| {
                    Issue::missing(match issue {
                        DedupIssue::MissingTable => Name::Table,
                        DedupIssue::MissingKeys => Name::Keys,
                    })
                })
                .collect();
            issues.push(Issue::note(text(match recipe {
                Recipe::Measure => "kusto_studio.transforms.dedup.measure_tradeoff",
                Recipe::AtQueryTime => "kusto_studio.transforms.dedup.query_tradeoff",
                Recipe::MaterializedView => "kusto_studio.transforms.dedup.view_tradeoff",
                Recipe::AtLoadTime => "kusto_studio.transforms.dedup.load_tradeoff",
                Recipe::SoftDelete => "kusto_studio.transforms.dedup.delete_tradeoff",
            })));
            let tests = if recipe == Recipe::Measure {
                vec![Test {
                    label: text("kusto_studio.transforms.dedup.measure_button"),
                    query: dedup.script(recipe),
                    source: None,
                }]
            } else {
                Vec::new()
            };
            Output {
                issues,
                script: dedup.script(recipe),
                tests,
                ..Output::default()
            }
        }),
    }
}

fn export_issue(issue: ExportIssue) -> Issue {
    match issue {
        ExportIssue::MissingName => Issue::missing(Name::Renamed),
        ExportIssue::MissingFactTable => Issue::missing(Name::Source),
        ExportIssue::MissingTarget => Issue::missing(Name::ExternalTable),
        ExportIssue::Incomplete => not_a_query(),
        ExportIssue::BadInterval => {
            Issue::fatal(text("kusto_studio.transforms.export.bad_interval"))
        }
        ExportIssue::IntervalTooShort => {
            Issue::fatal(text("kusto_studio.transforms.export.short_interval"))
        }
        ExportIssue::HistoryNotLimited => {
            Issue::fatal(text("kusto_studio.transforms.export.table_not_named"))
        }
    }
}

fn export() -> Spec {
    Spec {
        id: "kusto-transform-export",
        title: text("kusto_studio.transforms.export.title"),
        about: text("kusto_studio.transforms.export.about"),
        docs: "https://learn.microsoft.com/kusto/management/data-export/continuous-data-export",
        fields: vec![
            line(Name::Renamed),
            line(Name::Source),
            line(Name::ExternalTable),
            area(Name::Query),
            (Name::Interval, Kind::Line("1h".into())),
            line(Name::Identity),
            (Name::StartDisabled, Kind::Flag(false)),
            line(Name::StartCursor),
        ],
        build: Rc::new(|values: &Values| {
            let export = ContinuousExport {
                name: values.text(Name::Renamed),
                fact_table: values.text(Name::Source),
                external_table: values.text(Name::ExternalTable),
                query: values.text(Name::Query),
                interval: values.text(Name::Interval),
                managed_identity: values.text(Name::Identity),
                start_disabled: values.flag(Name::StartDisabled),
            };
            let mut issues: Vec<Issue> = export.issues().into_iter().map(export_issue).collect();
            issues.push(Issue::note(text(
                "kusto_studio.transforms.export.targets_note",
            )));
            issues.push(Issue::note(text(
                "kusto_studio.transforms.export.replaces_note",
            )));
            // With the cursor of an export that exists, the older rows can
            // be written once; without it, the script makes the export.
            let cursor = values.text(Name::StartCursor);
            let script = if cursor.trim().is_empty() {
                export.script()
            } else {
                issues.extend(export.history_issue().map(export_issue));
                export.history_command(cursor.trim())
            };
            Output {
                issues,
                script,
                ..Output::default()
            }
        }),
    }
}

struct TransformsView {
    ctx: StudioContext,
    tab: Tab,
    tool: Entity<ScriptTool>,
}

impl TransformsView {
    fn choose(&mut self, tab: Tab, window: &mut Window, cx: &mut Context<Self>) {
        if self.tab != tab {
            self.tab = tab;
            let ctx = self.ctx.clone();
            self.tool = cx.new(|cx| ScriptTool::new(ctx, tab.spec(), window, cx));
            cx.notify();
        }
    }
}

impl Render for TransformsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        let tabs = Tab::ALL.map(|tab| {
            let label = text(match tab {
                Tab::UpdatePolicy => "kusto_studio.transforms.tab.update_policy",
                Tab::MaterializedView => "kusto_studio.transforms.tab.materialized_view",
                Tab::ExternalTable => "kusto_studio.transforms.tab.external_table",
                Tab::Dedup => "kusto_studio.transforms.tab.duplicates",
                Tab::Export => "kusto_studio.transforms.tab.continuous_export",
            });
            (tab, label)
        });
        kit::page(
            "kusto-transforms",
            text("kusto_studio.rail.transforms_item"),
            text("kusto_studio.transforms.page.summary"),
        )
        .child(gpui::div().flex().flex_row().child(segmented_control(
            "kusto-transforms-tabs",
            tabs,
            self.tab,
            move |tab, window, cx| this.update(cx, |this, cx| this.choose(tab, window, cx)),
        )))
        .child(self.tool.clone())
    }
}

pub fn build(ctx: StudioContext, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| {
        let tab = Tab::UpdatePolicy;
        let tool = cx.new(|cx| ScriptTool::new(ctx.clone(), tab.spec(), window, cx));
        TransformsView { ctx, tab, tool }
    })
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Run sends a tab that holds a command as one request.
    #[test]
    fn the_export_script_is_one_request() {
        let output = (export().build)(&Values::of(&[
            (Name::Renamed, "Export"),
            (Name::Source, "T"),
            (Name::ExternalTable, "Ext"),
            (Name::Query, "T"),
            (Name::Interval, "1h"),
        ]));
        let live: Vec<&str> = output
            .script
            .lines()
            .filter(|line| line.starts_with('.'))
            .collect();
        assert_eq!(live, [".create-or-alter continuous-export ['Export']"]);
    }

    /// With a start cursor the script is a one-time export, which must not
    /// write rows that the scheduled export writes too.
    #[test]
    fn older_rows_need_a_query_that_names_the_table() {
        let form = |query: &str, cursor: &str| {
            (export().build)(&Values::of(&[
                (Name::Renamed, "Export"),
                (Name::Source, "T"),
                (Name::ExternalTable, "Ext"),
                (Name::Query, query),
                (Name::Interval, "1h"),
                (Name::StartCursor, cursor),
            ]))
        };
        let refused = text("kusto_studio.transforms.export.table_not_named");
        let is_refused = |output: &Output| {
            output
                .issues
                .iter()
                .any(|issue| issue.fatal && issue.text == refused)
        };
        let filtered = form("T | where a > 1", "63");
        assert!(!is_refused(&filtered));
        assert!(filtered.script.contains("where a > 1"));
        assert!(is_refused(&form("table('T') | where a > 1", "63")));
        assert!(!is_refused(&form("table('T') | where a > 1", "")));
    }
}
