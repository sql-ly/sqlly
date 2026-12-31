//! Kusto results: the selection (or the whole result) as a `datatable`
//! literal, copied or put into the query at the caret.

use gpui::{App, ClipboardItem};
use sqlly_core::{CellValue, DisplayMessage, ResultColumn};
use sqlly_datatable::{ContextMenuItem, ContextMenuRequest, ContextMenuTarget, GridState};

use super::ResultGridMenuProvider;
use crate::kql_productivity::GridStageRefusal;
use crate::kql_productivity::datatable::{DatatableRefusal, datatable_literal};
use crate::results::{ExportFormat, ExportMasks, MaskedExport, ResultsViewEvent};

pub(crate) const COPY: &str = "kql_copy_as_datatable";
pub(crate) const INSERT: &str = "kql_insert_as_datatable";

/// The submenu, on a cell of Kusto results only.
pub(crate) fn menu_items(
    source_db: Option<sqlly_lang::sqlmodel::DatabaseType>,
    request: &ContextMenuRequest,
) -> Vec<ContextMenuItem> {
    if !source_db.is_some_and(|db| db.is_kql())
        || !matches!(request.target, ContextMenuTarget::Cell { .. })
    {
        return Vec::new();
    }
    use crate::localization::text;
    vec![ContextMenuItem::submenu(
        text("kql_editor.datatable.submenu"),
        vec![
            ContextMenuItem::action(COPY, text("kql_editor.datatable.copy")),
            ContextMenuItem::action(INSERT, text("kql_editor.datatable.insert")),
        ],
    )]
}

/// The literal, and a message about the columns it leaves out. Running it
/// would make the masks into values, so like every script it holds no masked
/// column and names those it lacks. An error when all of them are masked.
fn masked_literal(
    columns: &[ResultColumn],
    rows: &[Vec<CellValue>],
    masks: &ExportMasks,
) -> Result<(Result<String, DatatableRefusal>, Option<DisplayMessage>), DisplayMessage> {
    let export = MaskedExport::new(ExportFormat::SqlValues, columns, masks)?;
    let literal = datatable_literal(&export.columns, &export.rows(rows))
        .map(|literal| export.kql_comment() + &literal);
    Ok((literal, export.left_out()))
}

impl ResultGridMenuProvider {
    /// Writes the literal from the export snapshot: the selection when there
    /// is one, without the columns whose masks apply to exports.
    pub(super) fn kql_datatable_action(&self, insert: bool, state: &GridState, cx: &mut App) {
        let Some(payload) = self.resolve_export_payload(state, cx) else {
            return;
        };
        let (written, note) = if payload.spill_truncated && payload.whole_set {
            (Err(DatatableRefusal::TooLong), None)
        } else {
            match masked_literal(&payload.columns, &payload.rows, &payload.masks) {
                Ok(written) => written,
                Err(all_masked) => {
                    self.note_masked(Some(all_masked), cx);
                    return;
                }
            }
        };
        self.note_masked(note.filter(|_| written.is_ok()), cx);
        let event = match written {
            Ok(text) if insert => ResultsViewEvent::InsertIntoEditor(text),
            Ok(text) => {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                return;
            }
            Err(DatatableRefusal::TooLong) => {
                ResultsViewEvent::KqlStageRefused(GridStageRefusal::DatatableTooLong)
            }
            Err(DatatableRefusal::Bytes) => {
                ResultsViewEvent::KqlStageRefused(GridStageRefusal::DatatableBytes)
            }
            Err(DatatableRefusal::NoColumns) => return,
        };
        self.defer_host(cx, move |_view, cx| cx.emit(event));
    }

    /// Say under Messages which masked columns a script leaves out.
    pub(super) fn note_masked(&self, note: Option<DisplayMessage>, cx: &mut App) {
        if let Some(note) = note {
            self.defer_host(cx, move |view, cx| {
                view.note_copy_notice(crate::localization::message(note), cx);
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preferences::{ColumnFormat, ResultFormattingPreferences, ResultKind};

    #[test]
    fn a_literal_leaves_masked_columns_out_and_names_them() {
        let columns = ["Id", "Email"].map(|name| ResultColumn {
            name: name.into(),
            data_type: "string".into(),
            nullable: true,
        });
        let rows = [["a1", "••••••"]
            .map(|text| CellValue::String(text.into()))
            .to_vec()];
        let mut prefs = ResultFormattingPreferences {
            exports_masked: true,
            ..Default::default()
        };
        let mut mask = |name: &str| {
            let mask = ColumnFormat::default_for_kind(ResultKind::Mask);
            prefs.column_overrides.insert(name.into(), mask);
            ExportMasks::of(&prefs)
        };

        let (literal, note) = masked_literal(&columns, &rows, &mask("Email")).unwrap();
        let literal = literal.unwrap();
        let (comment, table) = literal.split_once('\n').unwrap();
        assert!(
            comment.starts_with("// ") && comment.contains("Email"),
            "{comment}"
        );
        assert!(table.contains("a1"), "{table}");
        assert!(!table.contains("Email") && !table.contains('•'), "{table}");
        assert!(note.is_some());

        assert!(masked_literal(&columns, &rows, &mask("Id")).is_err());

        let (literal, note) = masked_literal(&columns, &rows, &ExportMasks::default()).unwrap();
        assert!(literal.unwrap().starts_with("datatable"));
        assert!(note.is_none());
    }
}
