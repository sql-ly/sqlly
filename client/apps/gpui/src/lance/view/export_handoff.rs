//! "Export rows…" from the Data tab: hands the selected rows (by key) or,
//! without a selection, the page filter to the Management Export tab. The
//! Export tab opens preset to that scope; the user still picks the
//! destination and format and runs the export there.

use std::collections::HashSet;

use sqlly_lance::transfer::{ExportKey, ExportScope};

use super::data_tools::DataNotice;
use super::*;
use crate::lance::management::transfer_model::export_scope_for;

/// Types a key value can be read from: integers and strings.
fn is_key_type(data_type: &str) -> bool {
    let data_type = data_type.trim();
    data_type.starts_with("Int")
        || data_type.starts_with("UInt")
        || matches!(data_type, "Utf8" | "LargeUtf8" | "Utf8View")
}

/// The column selected rows are exported by: `id`, else the first `*_id`
/// column, of an integer or string type. `None` when the table has neither,
/// so a selection cannot be expressed and the filter scope is used instead.
pub(super) fn export_key_column(columns: &[ResultColumn]) -> Option<usize> {
    let keyed = |pick: &dyn Fn(&str) -> bool| {
        columns
            .iter()
            .position(|column| is_key_type(&column.data_type) && pick(&column.name))
    };
    keyed(&|name| name.eq_ignore_ascii_case("id"))
        .or_else(|| keyed(&|name| name.to_ascii_lowercase().ends_with("_id")))
}

/// Key values of `source_rows` in column `key`, in selection order without
/// repeats. NULL and non-key cells are skipped.
pub(super) fn export_keys(
    rows: &[Vec<CellValue>],
    key: usize,
    source_rows: &[usize],
) -> Vec<ExportKey> {
    let mut keys: Vec<ExportKey> = Vec::with_capacity(source_rows.len());
    let mut seen_ints: HashSet<i64> = HashSet::new();
    let mut seen_texts: HashSet<&str> = HashSet::new();
    for row in source_rows {
        match rows.get(*row).and_then(|row| row.get(key)) {
            Some(CellValue::I64(value)) => {
                if seen_ints.insert(*value) {
                    keys.push(ExportKey::Int(*value));
                }
            }
            Some(CellValue::String(value)) => {
                if seen_texts.insert(value.as_str()) {
                    keys.push(ExportKey::Text(value.clone()));
                }
            }
            _ => continue,
        }
    }
    keys
}

impl LanceTableView {
    /// Source rows behind the Data grid's selection.
    fn selected_data_rows(&self, cx: &App) -> Vec<usize> {
        let Some(grid) = &self.data_grid else {
            return Vec::new();
        };
        let state = grid.read(cx).state.read(cx);
        let mut rows: Vec<usize> = state
            .selected_rows()
            .into_iter()
            .filter_map(|display| state.resident_row_for_display(display))
            .collect();
        rows.sort_unstable();
        rows.dedup();
        rows
    }

    /// The scope "Export rows…" hands off: selected rows win over the filter.
    pub(super) fn data_export_scope(&mut self, cx: &App) -> ExportScope {
        let filter = self.page.filter.clone();
        let Some(data) = &self.data else {
            return export_scope_for(filter.as_deref(), None, &[]);
        };
        let selected = self.selected_data_rows(cx);
        let key = export_key_column(&data.columns);
        let keys = key
            .map(|key| export_keys(&data.rows, key, &selected))
            .unwrap_or_default();
        if key.is_none() && !selected.is_empty() {
            self.tools.notice = Some(DataNotice::ExportRowsNoKey);
        }
        let key_column = key.map(|key| data.columns[key].name.as_str());
        export_scope_for(filter.as_deref(), key_column, &keys)
    }

    /// Opens Browse → Export preset to the Data tab's rows.
    pub(super) fn export_data_rows(&mut self, cx: &mut Context<Self>) {
        if self.is_branch_checkout() {
            return;
        }
        let scope = self.data_export_scope(cx);
        self.pending_export_scope = Some(scope);
        self.set_section(LanceSection::Export, cx);
        cx.notify();
    }

    /// Delivers a pending hand-off once the Browse → Export view exists (it
    /// is created on render, which has the window it needs).
    pub(super) fn deliver_pending_export(&mut self, cx: &mut Context<Self>) {
        let Some(view) = self.export_view.clone() else {
            return;
        };
        let Some(scope) = self.pending_export_scope.take() else {
            return;
        };
        let table = self.table.clone();
        let accepted = view.update(cx, |view, cx| view.request_scoped_export(&table, scope, cx));
        if !accepted {
            self.tools.notice = Some(DataNotice::ExportBusy);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(name: &str, data_type: &str) -> ResultColumn {
        ResultColumn {
            name: name.into(),
            data_type: data_type.into(),
            nullable: true,
        }
    }

    #[test]
    fn key_column_prefers_id_then_suffixed_ids_of_key_types() {
        let columns = vec![
            column("doc_id", "Utf8"),
            column("ID", "Int64"),
            column("vec", "FixedSizeList(Float32, 3)"),
        ];
        assert_eq!(export_key_column(&columns), Some(1));
        let columns = vec![column("id", "Float64"), column("doc_id", "LargeUtf8")];
        assert_eq!(export_key_column(&columns), Some(1), "a float id is no key");
        assert_eq!(export_key_column(&[column("text", "Utf8")]), None);
    }

    #[test]
    fn keys_follow_selection_skip_nulls_and_repeats() {
        let rows = vec![
            vec![CellValue::I64(7)],
            vec![CellValue::Null],
            vec![CellValue::I64(7)],
            vec![CellValue::I64(9)],
        ];
        assert_eq!(
            export_keys(&rows, 0, &[3, 1, 0, 2, 99]),
            vec![ExportKey::Int(9), ExportKey::Int(7)]
        );
        let rows = vec![vec![CellValue::String("a".into())]];
        assert_eq!(
            export_keys(&rows, 0, &[0]),
            vec![ExportKey::Text("a".into())]
        );
    }

    #[test]
    fn selection_wins_over_filter_and_no_selection_keeps_filter() {
        let keys = [ExportKey::Int(1)];
        assert_eq!(
            export_scope_for(Some("x > 1"), Some("id"), &keys),
            ExportScope::Keys {
                key_column: "id".into(),
                keys: keys.to_vec()
            }
        );
        assert_eq!(
            export_scope_for(Some("x > 1"), Some("id"), &[]),
            ExportScope::Filter {
                predicate: "x > 1".into()
            }
        );
        assert_eq!(export_scope_for(None, None, &[]), ExportScope::Table);
    }
}
