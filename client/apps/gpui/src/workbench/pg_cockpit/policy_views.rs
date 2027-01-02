//! The grids and results of the row security section.

use gpui::Context;
use gpui::prelude::*;
use sqlly_core::CellValue;
use sqlly_services::pg_cockpit::policies::{
    Policy, RlsTable, command_sql, takes_check, takes_using,
};
use sqlly_services::security_simulator::{
    DataOutcome, Decision, Outcome, PolicyCommand, ProbeExecutionResult,
};

use super::policies::PoliciesPane;
use super::ui;
use crate::localization;
use crate::security_simulator::labels::{data_outcome_label, outcome_label, sim_text};

/// What a check found, and for whom.
pub(super) struct Checked {
    pub role: String,
    pub table: (String, String),
    pub with_draft: bool,
    pub decisions: Vec<(PolicyCommand, Decision)>,
    pub grid: ui::Grid,
}

pub(super) fn kind_label(permissive: bool) -> String {
    localization::text(if permissive {
        "workbench.pg_cockpit.policies.permissive"
    } else {
        "workbench.pg_cockpit.policies.restrictive"
    })
}

pub(super) fn live_view(result: &ProbeExecutionResult) -> gpui::Div {
    ui::column()
        .child(localization::format(
            "workbench.pg_cockpit.policies.live_result",
            &[
                ("access", outcome_label(result.authorization_outcome)),
                ("rows", data_outcome_label(result.row_outcome)),
            ],
        ))
        .child(ui::note(sim_text(&result.explanation)))
}

pub(super) fn result_view(checked: &Checked) -> gpui::Div {
    let mut limits: Vec<String> = checked
        .decisions
        .iter()
        .flat_map(|(_, decision)| decision.limitations.iter().map(sim_text))
        .collect();
    limits.sort();
    limits.dedup();
    let reads = checked
        .decisions
        .iter()
        .find(|(command, _)| *command == PolicyCommand::Select)
        .map(|(_, decision)| {
            let reads = matches!(
                decision.authorization,
                Outcome::Allowed | Outcome::Conditional
            );
            let sees = reads && decision.row_access == DataOutcome::FullRows;
            let text = format!(
                "{}: {}",
                outcome_label(decision.authorization),
                data_outcome_label(decision.row_access)
            );
            // Every row is worth a second look where policies are in use.
            if sees {
                ui::warning(text)
            } else {
                gpui::div().child(text)
            }
        });
    ui::column()
        .child(ui::heading(localization::format(
            if checked.with_draft {
                "workbench.pg_cockpit.policies.result_draft"
            } else {
                "workbench.pg_cockpit.policies.result"
            },
            &[
                ("role", checked.role.clone()),
                ("table", format!("{}.{}", checked.table.0, checked.table.1)),
            ],
        )))
        .children(reads)
        .children(ui::grid_view(&checked.grid, 170.0))
        .children(limits.into_iter().map(ui::note))
}

pub(super) fn decisions_grid(
    decisions: &[(PolicyCommand, Decision)],
    cx: &mut Context<PoliciesPane>,
) -> ui::Grid {
    let rows = decisions
        .iter()
        .map(|(command, decision)| {
            let shown = |applies: bool, outcome: DataOutcome| {
                if applies {
                    ui::string(data_outcome_label(outcome))
                } else {
                    CellValue::Null
                }
            };
            vec![
                ui::string(command_sql(*command)),
                ui::string(outcome_label(decision.authorization)),
                shown(takes_using(*command), decision.row_access),
                shown(takes_check(*command), decision.write_check_access),
                ui::string(decision.applied_policies.join(", ")),
            ]
        })
        .collect();
    let table = ui::table(
        vec![
            localization::text("workbench.pg_cockpit.policies.command"),
            localization::text("workbench.pg_cockpit.policies.access"),
            localization::text("workbench.pg_cockpit.policies.existing_rows"),
            localization::text("workbench.pg_cockpit.policies.written_rows"),
            localization::text("workbench.pg_cockpit.policies.policies"),
        ],
        rows,
    );
    ui::grid(&table, cx)
}

pub(super) fn tables_grid(tables: &[RlsTable], cx: &mut Context<PoliciesPane>) -> ui::Grid {
    let rows = tables
        .iter()
        .map(|t| {
            vec![
                ui::string(t.schema.clone()),
                ui::string(t.table.clone()),
                ui::string(ui::yes_no(t.enabled)),
                ui::string(ui::yes_no(t.forced)),
                ui::whole(Some(t.policies)),
                ui::string(t.owner.clone()),
            ]
        })
        .collect();
    let table = ui::table(
        vec![
            localization::text("workbench.pg_cockpit.shared.schema"),
            localization::text("workbench.pg_cockpit.shared.table"),
            localization::text("workbench.pg_cockpit.policies.enabled"),
            localization::text("workbench.pg_cockpit.policies.forced"),
            localization::text("workbench.pg_cockpit.policies.policies"),
            localization::text("workbench.pg_cockpit.policies.owner"),
        ],
        rows,
    );
    ui::grid(&table, cx)
}

pub(super) fn policies_grid(policies: &[Policy], cx: &mut Context<PoliciesPane>) -> ui::Grid {
    let rows = policies
        .iter()
        .map(|p| {
            let roles = if p.roles.is_empty() {
                "PUBLIC".to_string()
            } else {
                p.roles.join(", ")
            };
            vec![
                ui::string(p.name.clone()),
                ui::string(command_sql(p.command)),
                ui::string(kind_label(p.permissive)),
                ui::string(roles),
                ui::optional(p.using.clone()),
                ui::optional(p.check.clone()),
            ]
        })
        .collect();
    let table = ui::table(
        vec![
            localization::text("workbench.pg_cockpit.shared.name"),
            localization::text("workbench.pg_cockpit.policies.command"),
            localization::text("workbench.pg_cockpit.policies.kind"),
            localization::text("workbench.pg_cockpit.policies.applies_to"),
            "USING".to_string(),
            "WITH CHECK".to_string(),
        ],
        rows,
    );
    ui::grid(&table, cx)
}
