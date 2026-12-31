//! What an import or export left out, in words.

use sqlly_kusto::dashboard::adx::{At, Issue, What};

use crate::localization;

fn place(at: &At) -> Option<String> {
    match at {
        At::Dashboard => None,
        At::Tile(name) if name.trim().is_empty() => Some(localization::text(
            "kusto_studio.dashboards.report.untitled_tile",
        )),
        At::Tile(name) => Some(localization::format(
            "kusto_studio.dashboards.report.at_tile",
            &[("name", name)],
        )),
        At::Parameter(name) => Some(localization::format(
            "kusto_studio.dashboards.report.at_filter",
            &[("name", name)],
        )),
        At::Source(name) => Some(localization::format(
            "kusto_studio.dashboards.report.at_source",
            &[("name", name)],
        )),
    }
}

fn what(what: &What) -> String {
    let named = |key: &str, name: &str| localization::format(key, &[("name", name)]);
    match what {
        What::NewerSchema(version) => named("kusto_studio.dashboards.report.newer_schema", version),
        What::RefreshRaised(asked) => named("kusto_studio.dashboards.report.refresh_raised", asked),
        What::LiveUpdates => localization::text("kusto_studio.dashboards.report.live_updates"),
        What::Visual { name, shown } => localization::format(
            "kusto_studio.dashboards.report.visual",
            &[("name", name.as_str()), ("shown", *shown)],
        ),
        What::Setting(name) => named("kusto_studio.dashboards.report.setting", name),
        What::Drillthrough => localization::text("kusto_studio.dashboards.report.drillthrough"),
        What::RulePart(name) => named("kusto_studio.dashboards.report.rule_part", name),
        What::ExtraSeries => localization::text("kusto_studio.dashboards.report.extra_series"),
        What::Missing(name) => named("kusto_studio.dashboards.report.missing", name),
        What::Kind(name) => named("kusto_studio.dashboards.report.kind", name),
        What::BaseSource(name) => named("kusto_studio.dashboards.report.base_source", name),
        What::Alert => localization::text("kusto_studio.dashboards.report.alert"),
        What::Variable(name) => named("kusto_studio.dashboards.report.variable", name),
    }
}

/// One line for one thing left out.
pub(super) fn line(issue: &Issue) -> String {
    let what = what(&issue.what);
    match place(&issue.at) {
        Some(place) => localization::format(
            "kusto_studio.dashboards.report.line",
            &[("place", place), ("problem", what)],
        ),
        None => what,
    }
}
