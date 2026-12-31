//! Taking a Kusto result elsewhere: as a KQL script,
//! a link with the query and rows, a Power Query expression, or a file that
//! reopens with its query and chart. Also the time line and group totals of
//! the loaded rows. What the texts look like is decided in
//! `sqlly_kusto::result_bundle`; this module gathers the rows, with the
//! export masks applied, and the connection.

use gpui::{App, ClipboardItem, WeakEntity};
use sqlly_core::{CellValue, DisplayMessage, ResultColumn};
use sqlly_datatable::{ContextMenuItem, ContextMenuRequest, GridState};
use sqlly_kusto::result_bundle::{self, BundleInfo};
use sqlly_lang::sqlmodel::DatabaseType;

use super::ResultGridMenuProvider;
use crate::export_options::ExportOptions;
use crate::localization;
use crate::results::kusto_view::KustoViewKind;
use crate::results::{ExportFormat, ExportMasks, MaskedExport, ResultsView, export_masked_text};

const SHARE: &str = "kusto_copy_link_query_results";
const POWER_QUERY: &str = "kusto_copy_power_query";
const CHART: &str = "kusto_open_chart";
const TIMELINE: &str = "kusto_open_timeline";
const GROUPS: &str = "kusto_open_groups";
const SCRIPT: &str = "kusto_save_script";
const BUNDLE: &str = "kusto_save_bundle";

/// Rows of the table in a shared message.
const SHARED_ROWS: usize = 50;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ShareAction {
    Share,
    PowerQuery,
    View(KustoViewKind),
    Script,
    Bundle,
}

pub(super) fn action(id: &str) -> Option<ShareAction> {
    Some(match id {
        SHARE => ShareAction::Share,
        POWER_QUERY => ShareAction::PowerQuery,
        CHART => ShareAction::View(KustoViewKind::Chart),
        TIMELINE => ShareAction::View(KustoViewKind::Timeline),
        GROUPS => ShareAction::View(KustoViewKind::Groups(None)),
        SCRIPT => ShareAction::Script,
        BUNDLE => ShareAction::Bundle,
        _ => return None,
    })
}

/// Entries for Copy As.
pub(super) fn copy_items(kusto: bool) -> Vec<ContextMenuItem> {
    if !kusto {
        return Vec::new();
    }
    vec![
        ContextMenuItem::action(SHARE, localization::text("kusto_results.menu.share")),
        ContextMenuItem::action(
            POWER_QUERY,
            localization::text("kusto_results.menu.power_query"),
        ),
    ]
}

/// Entries for Tools.
pub(super) fn tool_items(kusto: bool) -> Vec<ContextMenuItem> {
    if !kusto {
        return Vec::new();
    }
    vec![
        ContextMenuItem::separator(),
        ContextMenuItem::action(CHART, localization::text("kusto_results.menu.chart")),
        ContextMenuItem::action(TIMELINE, localization::text("kusto_results.menu.timeline")),
        ContextMenuItem::action(GROUPS, localization::text("kusto_results.menu.groups")),
        ContextMenuItem::separator(),
        ContextMenuItem::action(SCRIPT, localization::text("kusto_results.menu.script")),
        ContextMenuItem::action(BUNDLE, localization::text("kusto_results.menu.bundle")),
    ]
}

impl ResultGridMenuProvider {
    pub(super) fn kql_share_action(
        &self,
        id: &str,
        action: ShareAction,
        request: &ContextMenuRequest,
        state: &GridState,
        cx: &mut App,
    ) {
        if let ShareAction::View(kind) = action {
            let slot = self.slot_index;
            let clicked = request
                .target
                .column_index()
                .and_then(|column| self.result_column(column, state, cx));
            let kind = match kind {
                KustoViewKind::Groups(None) => KustoViewKind::Groups(clicked),
                kind => kind,
            };
            self.defer_host(cx, move |view, cx| view.open_kusto_view(slot, kind, cx));
            return;
        }
        if action == ShareAction::PowerQuery {
            self.copy_power_query(cx);
            return;
        }
        if self.defer_until_export_rows(id, request, cx) {
            return;
        }
        let Some(results) = self.results.upgrade() else {
            return;
        };
        let Some(payload) = self.resolve_export_payload(state, cx) else {
            return;
        };
        let slot = self.slot_index;
        let (source, query, chart, complete) = {
            let view = results.read(cx);
            (
                view.cli_source().map(|(profile, _)| profile),
                view.query_sql().unwrap_or_default().to_string(),
                view.kusto_chart_spec(slot, cx),
                view.rows_complete_for_slot(slot),
            )
        };
        let truncated = payload.spill_truncated || !complete;
        // Long values arrive cut short; the Messages tab says so.
        self.defer_host(cx, move |view, cx| {
            view.note_preview_cells_in_export(slot, cx);
            if truncated {
                view.note_truncated_export_for_slot(slot, cx);
            }
        });
        let (columns, rows) = (payload.columns, payload.rows);
        match action {
            ShareAction::Share => {
                let link = source.as_ref().and_then(|profile| {
                    result_bundle::deep_link(
                        &profile.server,
                        profile.database.as_deref(),
                        &query,
                        crate::results::kusto_chart::pack_query,
                    )
                });
                let shown = &rows[..rows.len().min(SHARED_ROWS)];
                let mut table = crate::result_export::markdown(&columns, shown, true);
                if shown.len() < rows.len() || truncated {
                    table.push_str("\n\n");
                    table.push_str(&localization::format(
                        "kusto_results.share.first_rows",
                        &[("rows", localization::count(shown.len()))],
                    ));
                }
                copy(
                    result_bundle::share_text(link.as_deref(), &query, &table),
                    cx,
                );
            }
            ShareAction::Script => {
                let comment = localization::format(
                    if truncated {
                        "kusto_results.script.comment_first_rows"
                    } else {
                        "kusto_results.script.comment"
                    },
                    &[("rows", localization::count(rows.len()))],
                );
                match masked_script(&query, &comment, &columns, &rows, &payload.masks) {
                    Ok((script, note)) => {
                        self.note_masked(note, cx);
                        save("results.kql", script, self.results.clone(), cx);
                    }
                    Err(all_masked) => self.note_masked(Some(all_masked), cx),
                }
            }
            ShareAction::Bundle => {
                let info = BundleInfo {
                    query,
                    connection: source.as_ref().map(|profile| profile.name.clone()),
                    database: source.and_then(|profile| profile.database),
                    chart,
                    truncated,
                };
                let db = self.source_db(cx).unwrap_or(DatabaseType::Kusto);
                if let Some(text) = bundle_text(db, &columns, &rows, &payload.masks, &info) {
                    save("results.sqllyexport", text, self.results.clone(), cx);
                }
            }
            ShareAction::View(_) | ShareAction::PowerQuery => {}
        }
    }

    fn copy_power_query(&self, cx: &mut App) {
        let Some(results) = self.results.upgrade() else {
            return;
        };
        let source = results.read(cx).cli_source();
        let text = source.as_ref().and_then(|(profile, query)| {
            result_bundle::power_query(&profile.server, profile.database.as_deref()?, query)
        });
        match text {
            Some(text) => copy(text, cx),
            None => {
                let refused = source.is_some_and(|(_, query)| result_bundle::holds_secret(&query));
                self.defer_host(cx, move |view, cx| {
                    view.note_export_write_failed_messages(
                        localization::text(if refused {
                            "kusto_results.power_query.holds_secret"
                        } else {
                            "kusto_results.power_query.no_database"
                        }),
                        cx,
                    );
                });
            }
        }
    }
}

/// The query and its rows as KQL, and a message about the columns left out.
/// Running it would make the masks into values, so like every script it holds
/// no masked column and names those it lacks. An error when all are masked.
fn masked_script(
    query: &str,
    comment: &str,
    columns: &[ResultColumn],
    rows: &[Vec<CellValue>],
    masks: &ExportMasks,
) -> Result<(String, Option<DisplayMessage>), DisplayMessage> {
    let export = MaskedExport::new(ExportFormat::SqlValues, columns, masks)?;
    let left_out = export.left_out();
    let comment = match &left_out {
        Some(note) => format!("{comment} {}", localization::message(note)),
        None => comment.to_string(),
    };
    let script = result_bundle::kql_script(query, &comment, &export.columns, &export.rows(rows));
    Ok((script, left_out))
}

/// A result file with the query and chart, which lists the masked columns so
/// that they are masked when it is opened again.
fn bundle_text(
    db: DatabaseType,
    columns: &[ResultColumn],
    rows: &[Vec<CellValue>],
    masks: &ExportMasks,
    info: &BundleInfo,
) -> Option<String> {
    let format = ExportFormat::SqllyExport;
    let options = ExportOptions::default_for(format);
    // Only scripts are refused for their masks, not this format.
    let envelope = export_masked_text(format, db, columns, rows, masks, &options).ok()??;
    Some(result_bundle::with_bundle_info(&envelope, info))
}

fn copy(text: String, cx: &mut App) {
    cx.write_to_clipboard(ClipboardItem::new_string(text));
}

fn save(name: &str, text: String, results: WeakEntity<ResultsView>, cx: &mut App) {
    let chosen = cx.prompt_for_new_path(&crate::results::default_export_directory(), Some(name));
    cx.spawn(async move |cx| {
        let Ok(Ok(Some(path))) = chosen.await else {
            return;
        };
        let written = cx
            .background_executor()
            .spawn(async move {
                crate::results::write_export_bytes_deferred(&path, text.as_bytes(), false)
            })
            .await;
        if let Err(message) = written {
            let _ = results.update(cx, |view, cx| {
                view.note_export_write_failed_messages(localization::message(message), cx);
            });
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_entry_has_an_action_and_other_engines_have_none() {
        let ids: Vec<String> = copy_items(true)
            .into_iter()
            .chain(tool_items(true))
            .filter_map(|item| match item {
                ContextMenuItem::Action { id, .. } => Some(id.to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(ids.len(), 7);
        assert!(ids.iter().all(|id| action(id).is_some()), "{ids:?}");
        assert!(copy_items(false).is_empty() && tool_items(false).is_empty());
        assert_eq!(action("copy_as_csv"), None);
    }

    fn masked_result(applied: bool) -> (Vec<ResultColumn>, Vec<Vec<CellValue>>, ExportMasks) {
        use crate::preferences::{ColumnFormat, ResultFormattingPreferences, ResultKind};
        let columns = ["Id", "Email"].map(|name| ResultColumn {
            name: name.into(),
            data_type: "string".into(),
            nullable: true,
        });
        let email = if applied {
            "••••••"
        } else {
            "ann@x.org"
        };
        let row = ["a1", email].map(|text| CellValue::String(text.into()));
        let mut prefs = ResultFormattingPreferences {
            exports_masked: applied,
            ..Default::default()
        };
        let mask = ColumnFormat::default_for_kind(ResultKind::Mask);
        prefs.column_overrides.insert("Email".into(), mask);
        (
            columns.to_vec(),
            vec![row.to_vec()],
            ExportMasks::of(&prefs),
        )
    }

    #[test]
    fn a_script_leaves_masked_columns_out_and_names_them() {
        let (columns, rows, masks) = masked_result(true);
        let (script, note) = masked_script("T", "1 row.", &columns, &rows, &masks).unwrap();
        let (comment, table) = script.split_once("datatable(").unwrap();
        assert!(
            comment.contains("// 1 row.") && comment.contains("Email"),
            "{script}"
        );
        assert!(table.contains("a1"), "{script}");
        assert!(!table.contains("Email") && !table.contains('•'), "{script}");
        assert!(note.is_some());

        let only_email = &columns[1..];
        assert!(masked_script("T", "", only_email, &[], &masks).is_err());
    }

    #[test]
    fn a_result_file_lists_its_masked_columns() {
        use crate::preferences::{ColumnFormat, ResultFormattingPreferences, ResultKind};
        let columns = ["id", "email"].map(|name| ResultColumn {
            name: name.into(),
            data_type: "string".into(),
            nullable: true,
        });
        let rows = [["1", "ann@x.example"]
            .map(|v| CellValue::String(v.into()))
            .to_vec()];
        let info = BundleInfo {
            query: "T | take 1".into(),
            ..BundleInfo::default()
        };
        let mut prefs = ResultFormattingPreferences::default();
        let mask = ColumnFormat::default_for_kind(ResultKind::Mask);
        prefs.column_overrides.insert("email".into(), mask);
        for exports_masked in [true, false] {
            prefs.exports_masked = exports_masked;
            let masks = ExportMasks::of(&prefs);
            let text = bundle_text(DatabaseType::Kusto, &columns, &rows, &masks, &info).unwrap();
            let opened = crate::import_export::parse_sqlly_export_snapshot(&text).unwrap();
            assert_eq!(opened.masked, [1], "exports masked: {exports_masked}");
            assert_eq!(opened.kusto.as_ref(), Some(&info));
        }
    }
}
