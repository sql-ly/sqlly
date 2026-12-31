//! The Rules page: alert, summary, search-job and export templates.

use gpui::prelude::*;
use gpui::{Context, Div};
use sqlly_kusto::monitor::refs::split_ids;
use sqlly_kusto::monitor::rules::{
    self, Aggregation, Alert, DataExport, Field, Measure, RuleError, SUMMARY_BINS, SearchJob,
    SummaryRule,
};

use super::{
    MonitorView, Rule, area, choices, column, field, note, output, read, read_area, warning,
};
use crate::localization;

/// The label over the field, so an error names what the user sees.
fn field_label(field: Field, rule: Rule) -> String {
    match field {
        Field::Workspace if rule == Rule::Alert => {
            localization::text("kusto_studio.monitor.rule_scope_label")
        }
        Field::Workspace => rule_workspace_label(),
        Field::ResourceGroup => rule_group_label(),
        Field::Name if rule == Rule::Search => {
            localization::text("kusto_studio.monitor.rule_results_table_label")
        }
        Field::Name => rule_name_label(),
        Field::Query => query_label(),
        Field::Table => localization::text("kusto_studio.monitor.rule_tables_label"),
        Field::Destination if rule == Rule::Summary => {
            localization::text("kusto_studio.monitor.rule_summary_table_label")
        }
        Field::Destination => localization::text("kusto_studio.monitor.rule_destination_label"),
        Field::Start => localization::text("kusto_studio.monitor.rule_start_label"),
        Field::End => localization::text("kusto_studio.monitor.rule_end_label"),
        Field::Limit => localization::text("kusto_studio.monitor.rule_limit_label"),
        Field::Bin => localization::text("kusto_studio.monitor.rule_bin_label"),
        Field::Threshold => localization::text("kusto_studio.monitor.rule_threshold_label"),
        Field::MeasureColumn => localization::text("kusto_studio.monitor.rule_column_label"),
        Field::ActionGroup => localization::text("kusto_studio.monitor.rule_action_group_label"),
        Field::Window => localization::text("kusto_studio.monitor.rule_window_label"),
    }
}

fn refusal(error: &RuleError, rule: Rule) -> String {
    match error {
        RuleError::Missing(field) => localization::format(
            "kusto_studio.monitor.rule_missing",
            &[("field", field_label(*field, rule))],
        ),
        RuleError::Invalid(field, value) => localization::format(
            "kusto_studio.monitor.rule_invalid",
            &[
                ("field", field_label(*field, rule)),
                ("value", value.clone()),
            ],
        ),
        RuleError::NotInSummaryRule(name) => localization::format(
            "kusto_studio.monitor.rule_summary_refused",
            &[("name", name)],
        ),
        RuleError::ManyTables => localization::text("kusto_studio.monitor.rule_search_one_table"),
    }
}

impl MonitorView {
    pub(super) fn rules_page(&self, cx: &mut Context<Self>) -> Div {
        let options = vec![
            (
                Rule::Alert,
                localization::text("kusto_studio.monitor.rule_alert"),
            ),
            (
                Rule::Summary,
                localization::text("kusto_studio.monitor.rule_summary"),
            ),
            (
                Rule::Search,
                localization::text("kusto_studio.monitor.rule_search"),
            ),
            (
                Rule::Export,
                localization::text("kusto_studio.monitor.rule_export"),
            ),
        ];
        let page = column()
            .child(choices(
                "kusto-monitor-rule",
                self.rule,
                options,
                |this, rule, _| this.rule = rule,
                cx,
            ))
            .child(note(match self.rule {
                Rule::Alert => localization::text("kusto_studio.monitor.rule_alert_help"),
                Rule::Summary => localization::text("kusto_studio.monitor.rule_summary_help"),
                Rule::Search => localization::text("kusto_studio.monitor.rule_search_help"),
                Rule::Export => localization::text("kusto_studio.monitor.rule_export_help"),
            }));
        let (page, result) = match self.rule {
            Rule::Alert => self.alert_form(page, cx),
            Rule::Summary => self.summary_form(page, cx),
            Rule::Search => self.search_form(page, cx),
            Rule::Export => self.export_form(page, cx),
        };
        match result {
            Ok(text) => page
                .child(output("kusto-monitor-rule-text", text, None, cx))
                .child(note(localization::text("kusto_studio.monitor.rule_review"))),
            Err(error) => page.child(note(refusal(&error, self.rule))),
        }
    }

    fn alert_form(&self, page: Div, cx: &mut Context<Self>) -> (Div, Result<String, RuleError>) {
        let f = &self.fields;
        let query = read_area(&self.rule_query, cx);
        let mut page = page
            .child(field(
                localization::text("kusto_studio.monitor.rule_scope_label"),
                &f.scope,
            ))
            .child(field(rule_name_label(), &f.name))
            .child(area(query_label(), &self.rule_query))
            .child(choices(
                "kusto-monitor-measure",
                self.aggregation,
                vec![
                    (
                        None,
                        localization::text("kusto_studio.monitor.measure_rows"),
                    ),
                    (
                        Some(Aggregation::Average),
                        localization::text("kusto_studio.monitor.measure_average"),
                    ),
                    (
                        Some(Aggregation::Minimum),
                        localization::text("kusto_studio.monitor.measure_minimum"),
                    ),
                    (
                        Some(Aggregation::Maximum),
                        localization::text("kusto_studio.monitor.measure_maximum"),
                    ),
                    (
                        Some(Aggregation::Total),
                        localization::text("kusto_studio.monitor.measure_total"),
                    ),
                ],
                |this, aggregation, _| this.aggregation = aggregation,
                cx,
            ));
        if self.aggregation.is_some() {
            page = page.child(field(
                localization::text("kusto_studio.monitor.rule_column_label"),
                &f.column,
            ));
        } else if rules::summarizes(&query) {
            page = page.child(warning(localization::text(
                "kusto_studio.monitor.measure_rows_warning",
            )));
        }
        page = page
            .child(field(
                localization::text("kusto_studio.monitor.rule_threshold_label"),
                &f.threshold,
            ))
            .child(field(
                localization::text("kusto_studio.monitor.rule_window_label"),
                &f.window,
            ))
            .child(field(
                localization::text("kusto_studio.monitor.rule_action_group_label"),
                &f.action_group,
            ));
        let window = read(&f.window, cx);
        let result = window
            .parse::<u32>()
            .map_err(|_| RuleError::Invalid(Field::Window, window))
            .and_then(|window_minutes| {
                rules::alert(&Alert {
                    scope: read(&f.scope, cx),
                    name: read(&f.name, cx),
                    query,
                    measure: match self.aggregation {
                        None => Measure::Rows,
                        Some(aggregation) => Measure::Column {
                            name: read(&f.column, cx),
                            aggregation,
                        },
                    },
                    threshold: read(&f.threshold, cx),
                    window_minutes,
                    action_group: read(&f.action_group, cx),
                })
            });
        (page, result)
    }

    fn summary_form(&self, page: Div, cx: &mut Context<Self>) -> (Div, Result<String, RuleError>) {
        let f = &self.fields;
        let page = page
            .child(field(rule_workspace_label(), &f.workspace))
            .child(field(rule_name_label(), &f.name))
            .child(field(
                localization::text("kusto_studio.monitor.rule_description_label"),
                &f.description,
            ))
            .child(area(query_label(), &self.rule_query))
            .child(super::labelled(
                localization::text("kusto_studio.monitor.rule_bin_label"),
                choices(
                    "kusto-monitor-bin",
                    self.bin,
                    SUMMARY_BINS
                        .iter()
                        .map(|bin| (*bin, localization::count(*bin)))
                        .collect(),
                    |this, bin, _| this.bin = bin,
                    cx,
                ),
            ))
            .child(field(
                localization::text("kusto_studio.monitor.rule_summary_table_label"),
                &f.summary_table,
            ));
        let result = rules::summary_rule(&SummaryRule {
            workspace: read(&f.workspace, cx),
            name: read(&f.name, cx),
            description: read(&f.description, cx),
            query: read_area(&self.rule_query, cx),
            bin_minutes: self.bin,
            destination: read(&f.summary_table, cx),
        });
        (page, result)
    }

    fn search_form(&self, page: Div, cx: &mut Context<Self>) -> (Div, Result<String, RuleError>) {
        let f = &self.fields;
        let page = page
            .child(field(rule_group_label(), &f.group))
            .child(field(rule_workspace_label(), &f.workspace))
            .child(field(
                localization::text("kusto_studio.monitor.rule_results_table_label"),
                &f.results_table,
            ))
            .child(area(query_label(), &self.rule_query))
            .child(field(
                localization::text("kusto_studio.monitor.rule_start_label"),
                &f.start,
            ))
            .child(field(
                localization::text("kusto_studio.monitor.rule_end_label"),
                &f.end,
            ))
            .child(field(
                localization::text("kusto_studio.monitor.rule_limit_label"),
                &f.limit,
            ));
        let limit = read(&f.limit, cx);
        let result = limit
            .parse::<u64>()
            .map_err(|_| RuleError::Invalid(Field::Limit, limit))
            .and_then(|limit| {
                rules::search_job(&SearchJob {
                    resource_group: read(&f.group, cx),
                    workspace: read(&f.workspace, cx),
                    table: read(&f.results_table, cx),
                    query: read_area(&self.rule_query, cx),
                    start: read(&f.start, cx),
                    end: read(&f.end, cx),
                    limit,
                })
            });
        (page, result)
    }

    fn export_form(&self, page: Div, cx: &mut Context<Self>) -> (Div, Result<String, RuleError>) {
        let f = &self.fields;
        let page = page
            .child(field(rule_group_label(), &f.group))
            .child(field(rule_workspace_label(), &f.workspace))
            .child(field(rule_name_label(), &f.name))
            .child(field(
                localization::text("kusto_studio.monitor.rule_tables_label"),
                &f.tables,
            ))
            .child(field(
                localization::text("kusto_studio.monitor.rule_destination_label"),
                &f.destination,
            ))
            .child(field(
                localization::text("kusto_studio.monitor.rule_event_hub_label"),
                &f.event_hub,
            ));
        let result = rules::data_export(&DataExport {
            resource_group: read(&f.group, cx),
            workspace: read(&f.workspace, cx),
            name: read(&f.name, cx),
            tables: split_ids(&read(&f.tables, cx)),
            destination: read(&f.destination, cx),
            event_hub: read(&f.event_hub, cx),
        });
        (page, result)
    }
}

pub(super) fn query_label() -> String {
    localization::text("kusto_studio.monitor.query_label")
}

fn rule_group_label() -> String {
    localization::text("kusto_studio.monitor.rule_group_label")
}

fn rule_name_label() -> String {
    localization::text("kusto_studio.monitor.rule_name_label")
}

fn rule_workspace_label() -> String {
    localization::text("kusto_studio.monitor.rule_workspace_label")
}
