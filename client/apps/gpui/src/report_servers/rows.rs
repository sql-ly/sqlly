//! Rows of the window's grids.

use std::collections::BTreeMap;

use chrono::{DateTime, Local, Utc};
use sqlly_core::{CellValue, ResultColumn};
use sqlly_ssrs::compare::{Compared, Side};
use sqlly_ssrs::deploy::Outcome;
use sqlly_ssrs::impact::{Confidence, Impact};
use sqlly_ssrs::model::{ItemKind, path_key};
use sqlly_ssrs::plan::Action;
use sqlly_ssrs::readiness::Level;
use sqlly_ssrs::report::{Inventory, ReportEntry};
use sqlly_ssrs::state::Difference;
use sqlly_ssrs::text::Text;
use sqlly_ssrs::usage::{ReportUsage, UnusedReport, UsageLog};

use super::work::{Prepared, Written};
use crate::localization::{message, text as t};
use crate::tool_dialog::ToolQuerySet;

pub fn say(text: &Text) -> String {
    message(text.message())
}

pub fn kind(kind: ItemKind) -> String {
    say(&kind.text())
}

/// The reader's own time zone, in a form that sorts.
pub fn when(at: Option<DateTime<Utc>>) -> String {
    at.map(|at| {
        at.with_timezone(&Local)
            .format("%Y-%m-%d %H:%M")
            .to_string()
    })
    .unwrap_or_default()
}

fn text(value: impl Into<String>) -> CellValue {
    CellValue::String(value.into())
}

fn number(value: u64) -> CellValue {
    CellValue::I64(i64::try_from(value).unwrap_or(i64::MAX))
}

/// `(header, is a number)`.
fn set(columns: Vec<(String, bool)>, rows: Vec<Vec<CellValue>>) -> ToolQuerySet {
    ToolQuerySet {
        columns: columns
            .into_iter()
            .map(|(name, number)| ResultColumn {
                name,
                data_type: if number { "bigint" } else { "nvarchar" }.into(),
                nullable: true,
            })
            .collect(),
        rows,
    }
}

fn joined(parts: impl IntoIterator<Item = String>) -> String {
    parts.into_iter().collect::<Vec<_>>().join("; ")
}

pub fn action(action: Action) -> String {
    t(match action {
        Action::Create => "report_servers.actions.create",
        Action::Update => "report_servers.actions.replace",
        Action::Unchanged => "report_servers.actions.unchanged",
        Action::Skip => "report_servers.actions.keep",
        Action::Conflict => "report_servers.actions.conflict",
    })
}

/// How many of each, leaving out what did not happen.
pub fn tally<const N: usize>(counts: [(String, usize); N]) -> String {
    counts
        .into_iter()
        .filter(|(_, n)| *n > 0)
        .map(|(label, n)| format!("{label}: {n}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The engine's sentences start in lower case, to follow a colon. This is for
/// where one stands alone.
pub fn sentence(text: &str) -> String {
    let mut letters = text.chars();
    letters
        .next()
        .map(|first| first.to_uppercase().chain(letters).collect())
        .unwrap_or_default()
}

pub fn outcome(outcome: Outcome) -> String {
    t(match outcome {
        Outcome::Created => "report_servers.outcomes.created",
        Outcome::Updated => "report_servers.outcomes.replaced",
        Outcome::Partial => "report_servers.outcomes.partial",
        Outcome::Unknown => "report_servers.outcomes.unknown",
        Outcome::Unchanged => "report_servers.outcomes.unchanged",
        Outcome::Skipped => "report_servers.outcomes.kept",
        Outcome::Conflict => "report_servers.outcomes.conflict",
        Outcome::Failed => "report_servers.outcomes.failed",
        Outcome::NotRun => "report_servers.outcomes.not_run",
    })
}

pub fn confidence(confidence: Confidence) -> String {
    t(match confidence {
        Confidence::Certain => "report_servers.impact.uses_it",
        Confidence::Possible => "report_servers.impact.may_use_it",
        Confidence::Unknown => "report_servers.impact.cannot_tell",
    })
}

pub fn level(level: Level) -> String {
    t(match level {
        Level::Blocker => "report_servers.upgrade.level_blocker",
        Level::Action => "report_servers.upgrade.level_action",
        Level::Info => "report_servers.upgrade.level_info",
    })
}

fn differences(found: &[Difference]) -> String {
    found
        .iter()
        .map(|d| say(&d.text()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// One row per entry, in the order of `inventory.entries`.
pub fn reports(inventory: &Inventory) -> ToolQuerySet {
    let row = |entry: &ReportEntry| {
        let sources = entry.sources.iter().map(|s| {
            if s.broken {
                return t("report_servers.reports.broken_source");
            }
            match &s.shared_path {
                Some(path) => path.clone(),
                None => s.name.clone(),
            }
        });
        let mut tables: Vec<String> = entry
            .datasets
            .iter()
            .flat_map(|d| d.usage.objects.iter().map(|o| o.object.to_string()))
            .collect();
        tables.sort_unstable_by_key(|n| n.to_lowercase());
        tables.dedup_by_key(|n| n.to_lowercase());
        vec![
            text(&entry.path),
            text(kind(entry.kind)),
            text(joined(sources)),
            text(tables.join(", ")),
            number(entry.datasets.len() as u64),
            number(entry.definition.parameters.len() as u64),
            number(entry.subscriptions.len() as u64),
            text(when(entry.modified)),
            text(entry.modified_by.clone().unwrap_or_default()),
            text(entry.problem.as_ref().map(say).unwrap_or_default()),
        ]
    };
    set(
        vec![
            (t("report_servers.reports.column_path"), false),
            (t("report_servers.reports.column_kind"), false),
            (t("report_servers.reports.column_sources"), false),
            (t("report_servers.reports.column_objects"), false),
            (t("report_servers.reports.column_datasets"), true),
            (t("report_servers.reports.column_parameters"), true),
            (t("report_servers.reports.column_subscriptions"), true),
            (t("report_servers.reports.column_modified"), false),
            (t("report_servers.reports.column_modified_by"), false),
            (t("report_servers.reports.column_problem"), false),
        ],
        inventory.entries.iter().map(row).collect(),
    )
}

pub fn impact(impact: &Impact) -> ToolQuerySet {
    set(
        vec![
            (t("report_servers.impact.column_confidence"), false),
            (t("report_servers.impact.column_path"), false),
            (t("report_servers.impact.column_dataset"), false),
            (t("report_servers.impact.column_reason"), false),
            (t("report_servers.impact.column_shared"), false),
        ],
        impact
            .hits
            .iter()
            .map(|hit| {
                vec![
                    text(confidence(hit.confidence)),
                    text(&hit.path),
                    text(&hit.dataset),
                    text(say(&hit.reason.text())),
                    text(hit.shared_dataset.clone().unwrap_or_default()),
                ]
            })
            .chain(impact.not_searched.iter().map(|(path, why)| {
                vec![
                    text(t("report_servers.impact.not_searched")),
                    text(path),
                    text(String::new()),
                    text(say(why)),
                    text(String::new()),
                ]
            }))
            .collect(),
    )
}

pub fn plan(prepared: &Prepared) -> ToolQuerySet {
    let mut rows = Vec::new();
    for target in &prepared.targets {
        let Ok(plan) = &target.plan else { continue };
        for item in &plan.items {
            rows.push(vec![
                text(&target.profile.name),
                text(action(item.action)),
                text(&item.path),
                text(kind(item.kind)),
                text(differences(&item.differences)),
                text(joined(item.notes.iter().map(say))),
            ]);
        }
        for name in &plan.schedules {
            rows.push(vec![
                text(&target.profile.name),
                text(action(Action::Create)),
                text(name),
                text(t("report_servers.review.shared_schedule")),
                text(String::new()),
                text(String::new()),
            ]);
        }
    }
    set(
        vec![
            (t("report_servers.review.column_server"), false),
            (t("report_servers.review.column_action"), false),
            (t("report_servers.review.column_path"), false),
            (t("report_servers.review.column_kind"), false),
            (t("report_servers.review.column_differences"), false),
            (t("report_servers.review.column_notes"), false),
        ],
        rows,
    )
}

pub fn results(written: &[Written]) -> ToolQuerySet {
    let rows = written
        .iter()
        .flat_map(|w| {
            w.result.items.iter().map(|item| {
                vec![
                    text(&w.profile.name),
                    text(outcome(item.outcome)),
                    text(&item.path),
                    text(kind(item.kind)),
                    text(joined(item.messages.iter().map(say))),
                ]
            })
        })
        .collect();
    set(
        vec![
            (t("report_servers.results.column_server"), false),
            (t("report_servers.results.column_outcome"), false),
            (t("report_servers.results.column_path"), false),
            (t("report_servers.results.column_kind"), false),
            (t("report_servers.results.column_message"), false),
        ],
        rows,
    )
}

pub fn compared(rows: &[Compared], only_differences: bool) -> ToolQuerySet {
    set(
        vec![
            (t("report_servers.compare.column_path"), false),
            (t("report_servers.compare.column_kind"), false),
            (t("report_servers.compare.column_result"), false),
            (t("report_servers.compare.column_differences"), false),
            (t("report_servers.compare.column_note"), false),
        ],
        rows.iter()
            .filter(|row| !only_differences || row.side != Side::Same)
            .map(|row| {
                vec![
                    text(&row.path),
                    text(kind(row.kind)),
                    text(t(match row.side {
                        Side::OnlyLeft => "report_servers.compare.only_left",
                        Side::OnlyRight => "report_servers.compare.only_right",
                        Side::Different => "report_servers.compare.different",
                        Side::Same => "report_servers.compare.same",
                        Side::Unknown => "report_servers.compare.unknown",
                    })),
                    text(differences(&row.differences)),
                    text(row.note.as_ref().map(say).unwrap_or_default()),
                ]
            })
            .collect(),
    )
}

/// Every report with what the log says about it, never-run ones included.
pub fn usage(inventory: &Inventory, log: &UsageLog, unused: &[UnusedReport]) -> ToolQuerySet {
    let by_path = log.by_path();
    let idle: BTreeMap<String, &UnusedReport> =
        unused.iter().map(|u| (path_key(&u.path), u)).collect();
    let nothing = ReportUsage::default();
    let rows = inventory
        .entries
        .iter()
        .filter(|e| e.kind.is_paginated() && e.kind != ItemKind::DataSet)
        .map(|entry| {
            let key = path_key(&entry.path);
            let used = by_path.get(&key).copied().unwrap_or(&nothing);
            let state = match idle.get(&key) {
                Some(u) if !u.used_by.is_empty() => t("report_servers.usage.state_shown_by_others"),
                Some(_) => t("report_servers.usage.state_no_run"),
                None if used.failures > 0 && used.last_failure >= used.last_run => {
                    t("report_servers.usage.state_failing")
                }
                None if used.runs == 0 => t("report_servers.usage.state_unknown"),
                None => t("report_servers.usage.state_used"),
            };
            let shown_by = idle.get(&key).map(|u| u.used_by.join(", "));
            vec![
                text(&entry.path),
                text(state),
                number(used.runs),
                number(used.subscription_runs),
                number(used.users),
                text(when(used.last_run)),
                number(used.failures),
                text(when(used.last_failure)),
                text(used.failure_status.clone().unwrap_or_default()),
                used.average_ms.map_or(CellValue::Null, number),
                text(shown_by.unwrap_or_default()),
            ]
        })
        .collect();
    set(
        vec![
            (t("report_servers.usage.column_path"), false),
            (t("report_servers.usage.column_state"), false),
            (t("report_servers.usage.column_runs"), true),
            (t("report_servers.usage.column_subscription_runs"), true),
            (t("report_servers.usage.column_users"), true),
            (t("report_servers.usage.column_last_run"), false),
            (t("report_servers.usage.column_failures"), true),
            (t("report_servers.usage.column_last_failure"), false),
            (t("report_servers.usage.column_failure_status"), false),
            (t("report_servers.usage.column_average"), true),
            (t("report_servers.usage.column_shown_by"), false),
        ],
        rows,
    )
}
