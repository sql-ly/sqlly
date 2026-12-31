//! Running a tile's query while nobody has the dashboard open: a notebook
//! for this computer's scheduler, or a script for the cluster.

use std::path::Path;

use gpui::prelude::*;
use gpui::{Context, Div, div, px};
use gpui_component::Sizable as _;
use gpui_component::button::Button;
use gpui_component::menu::{DropdownMenu as _, PopupMenuItem};
use serde_json::{Value, json};
use sqlly_core::ConnectionProfile;
use sqlly_kusto::RawTable;
use sqlly_kusto::dashboard::schedule::{self, Every};
use sqlly_kusto::dashboard::{Alert, AlertWatch, Compare, Tile};
use sqlly_services::notebook::document::{ConnectionRef, RandomIds, new_notebook_id};
use sqlly_services::notebook::{CellKind, NotebookDoc};

use super::board::{Board, tile_name};
use super::view::{dim, failure_text, warn};
use crate::localization;
use crate::theme::Theme;

const EXTERNAL_TABLE: &str = "ExternalTableName";

fn every_label(every: Every) -> String {
    localization::text(match every {
        Every::FifteenMinutes => "kusto_studio.dashboards.schedule.fifteen_minutes",
        Every::Hour => "kusto_studio.dashboards.schedule.hour",
        Every::Day => "kusto_studio.dashboards.schedule.day",
    })
}

/// The check that fails when `alert` would fire. Where the alert watches the
/// first row, the notebook watches every row: it has no check for one.
fn assertion(alert: &Alert, table: Option<&RawTable>) -> Option<Value> {
    let limit = alert.limit;
    if alert.watch == AlertWatch::RowCount {
        let whole = |n: f64| n.clamp(0.0, 9e15) as u64;
        return Some(match alert.compare {
            Compare::Greater => json!({"kind": "row_count", "max": whole(limit.floor())}),
            Compare::AtLeast => json!({"kind": "row_count", "max": whole(limit.ceil() - 1.0)}),
            Compare::Less => json!({"kind": "row_count", "min": whole(limit.ceil())}),
            Compare::AtMost => json!({"kind": "row_count", "min": whole(limit.floor() + 1.0)}),
        });
    }
    let column = match table {
        Some(table) => alert.column_in(table)?,
        None => alert.column.clone().filter(|c| !c.is_empty())?,
    };
    let (bound, exclusive) = match alert.compare {
        Compare::Greater => ("max", false),
        Compare::AtLeast => ("max", true),
        Compare::Less => ("min", false),
        Compare::AtMost => ("min", true),
    };
    let mut check = json!({"kind": "value_range", "column": column, "exclusive": exclusive});
    check[bound] = json!(limit);
    Some(check)
}

/// A notebook with the tile's query and, when it has an alert SQLLY can
/// restate, a check of it.
pub(super) fn notebook(
    tile: &Tile,
    kql: &str,
    profile: &ConnectionProfile,
    table: Option<&RawTable>,
) -> NotebookDoc {
    let mut ids = RandomIds;
    let mut doc = NotebookDoc::empty(new_notebook_id(&mut ids), tile_name(tile));
    doc.connection_refs.push(ConnectionRef {
        id: "kusto".to_string(),
        profile_id: Some(profile.id.0.to_string()),
        label: profile.name.clone(),
        database: profile.database.clone(),
        extra: Default::default(),
    });
    let query = doc.add_cell(CellKind::Sql, None, &mut ids);
    doc.cells[query].name = Some("tile".to_string());
    doc.cells[query].source = kql.to_string();
    doc.cells[query].connection_ref = Some("kusto".to_string());
    if let Some(check) = tile.alert.as_ref().and_then(|a| assertion(a, table)) {
        let at = doc.add_cell(CellKind::Assertion, Some(query), &mut ids);
        doc.cells[at].spec = json!({ "input": "tile", "assertions": [check] });
    }
    doc
}

/// A file name from a title: letters, digits, spaces and dashes.
pub(super) fn file_stem(title: &str) -> String {
    let name: String = title
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || " -_".contains(c) {
                c
            } else {
                ' '
            }
        })
        .take(80)
        .collect();
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    if name.is_empty() {
        "dashboard".to_string()
    } else {
        name
    }
}

/// The comments above an export script.
pub(super) fn export_notes(calls_paid_model: bool) -> Vec<String> {
    let mut notes = vec![localization::text(
        "kusto_studio.dashboards.schedule.export_review",
    )];
    if calls_paid_model {
        notes.push(localization::text(
            "kusto_studio.dashboards.schedule.export_paid_model",
        ));
    }
    notes.extend([
        localization::format(
            "kusto_studio.dashboards.schedule.export_table",
            &[("table", EXTERNAL_TABLE)],
        ),
        localization::text("kusto_studio.dashboards.schedule.export_new_only"),
        localization::text("kusto_studio.dashboards.schedule.export_disabled"),
    ]);
    notes
}

impl Board {
    pub(super) fn schedule_editor(&self, id: &str, cx: &mut Context<Self>) -> Div {
        let board = cx.entity().downgrade();
        let current = self.every;
        let (save, script) = (id.to_string(), id.to_string());
        let paid = self
            .doc
            .tile(id)
            .is_some_and(|tile| self.calls_paid_model(tile));
        let mut out = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(6.0)))
            .child(
                div()
                    .pt(px(Theme::scaled(6.0)))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(localization::text(
                        "kusto_studio.dashboards.schedule.heading",
                    )),
            )
            .child(dim(localization::text(
                "kusto_studio.dashboards.schedule.hint",
            )))
            .children(paid.then(|| {
                warn(localization::text(
                    "kusto_studio.dashboards.schedule.paid_model_warning",
                ))
            }))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(Theme::scaled(6.0)))
                    .child(
                        Button::new("kusto-schedule-every")
                            .small()
                            .outline()
                            .dropdown_caret(true)
                            .label(every_label(current))
                            .dropdown_menu(move |mut menu, _, _| {
                                for every in Every::ALL {
                                    let board = board.clone();
                                    menu = menu.item(
                                        PopupMenuItem::new(every_label(every))
                                            .checked(every == current)
                                            .on_click(move |_, _, app| {
                                                let _ = board.update(app, |this, cx| {
                                                    this.every = every;
                                                    this.command = None;
                                                    cx.notify();
                                                });
                                            }),
                                    );
                                }
                                menu
                            }),
                    )
                    .child(
                        Button::new("kusto-schedule-notebook")
                            .small()
                            .outline()
                            .label(localization::text(
                                "kusto_studio.dashboards.schedule.notebook_button",
                            ))
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.save_notebook(&save, cx)),
                            ),
                    )
                    .child(
                        Button::new("kusto-schedule-export")
                            .small()
                            .outline()
                            .label(localization::text(
                                "kusto_studio.dashboards.schedule.export_button",
                            ))
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.export_script(&script, cx)),
                            ),
                    ),
            );
        if let Some(command) = &self.command {
            let copied = command.clone();
            out = out
                .child(dim(localization::text(
                    "kusto_studio.dashboards.schedule.command_hint",
                )))
                .child(
                    div()
                        .p(px(Theme::scaled(6.0)))
                        .border_1()
                        .border_color(Theme::border())
                        .font_family(Theme::editor_font_family())
                        .text_size(px(Theme::font_size_ratio(0.85)))
                        .child(command.clone()),
                )
                .child(
                    div().flex().flex_row().child(
                        Button::new("kusto-schedule-copy")
                            .small()
                            .outline()
                            .label(localization::text(
                                "kusto_studio.dashboards.schedule.copy_button",
                            ))
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                    copied.clone(),
                                ));
                            }),
                    ),
                );
        }
        out
    }

    fn save_notebook(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(tile) = self.doc.tile(id) else {
            return;
        };
        let plan = match self.plan(&tile.text, &tile.source) {
            Ok(plan) => plan,
            Err(failure) => {
                self.notice = Some(failure_text(&failure));
                cx.notify();
                return;
            }
        };
        // A notebook reads `{{name}}` as a reference of its own.
        if plan.moving.contains("{{") {
            self.notice = Some(localization::text(
                "kusto_studio.dashboards.schedule.braces",
            ));
            cx.notify();
            return;
        }
        let table = self
            .runs
            .get(id)
            .and_then(|r| r.shown.as_ref())
            .map(|s| s.table.clone());
        let doc = notebook(tile, &plan.moving, &plan.ctx.profile, table.as_deref());
        let name = format!("{}.sqllynb", file_stem(&tile_name(tile)));
        let every = self.every;
        let chosen =
            cx.prompt_for_new_path(&crate::results::default_export_directory(), Some(&name));
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(path))) = chosen.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                match write_notebook(&path, &doc) {
                    Ok(()) => {
                        this.command = Some(schedule::local_command(
                            &path.display().to_string(),
                            every,
                            cfg!(windows),
                        ));
                    }
                    Err(reason) => {
                        this.notice = Some(localization::format(
                            "kusto_studio.dashboards.file.write_failed",
                            &[("reason", reason)],
                        ));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn export_script(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(tile) = self.doc.tile(id) else {
            return;
        };
        let name = tile_name(tile);
        match self.plan(&tile.text, &tile.source) {
            Ok(plan) => {
                let script = schedule::continuous_export(
                    &file_stem(&name).replace(' ', "_"),
                    EXTERNAL_TABLE,
                    &plan.moving,
                    self.every,
                    &export_notes(plan.calls_paid_model()),
                );
                plan.ctx.open_kql(name, script, cx);
            }
            Err(failure) => {
                self.notice = Some(failure_text(&failure));
                cx.notify();
            }
        }
    }
}

fn write_notebook(path: &Path, doc: &NotebookDoc) -> Result<(), String> {
    let text = sqlly_services::notebook::save(&path.display().to_string(), doc);
    crate::fs_safe::write_document_atomic(path, text.as_bytes()).map_err(|e| e.to_string())
}
