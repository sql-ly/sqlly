//! The Data grid's right-click menu: the grid's own column actions (pin,
//! reorder, hide, sort, group, filter) plus copy, distinct values, NULL
//! filters pushed to the table, column summaries and the sensitive-column
//! mark that keeps a column out of the result cache.

use gpui::{App, WeakEntity};
use sqlly_datatable::{
    ContextMenuItem, ContextMenuProvider, ContextMenuRequest, ContextMenuTarget, GridState,
};

use super::LanceTableView;
use super::column_summary::SummaryScope;
use super::handoff::RecordSource;

/// What a custom menu item asks the Data tab to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GridAction {
    Copy {
        with_headers: bool,
    },
    /// Distinct values of the column on the current page, one per line.
    CopyDistinct(String),
    /// Adds `column IS [NOT] NULL` to the page filter (whole table).
    FilterNull {
        column: String,
        is_null: bool,
    },
    Summarize {
        column: String,
        scope: SummaryScope,
    },
    MarkSensitive {
        column: String,
        sensitive: bool,
    },
    /// Opens Management → Export for the selected rows, else the filter.
    ExportRows,
    /// Opens Search with this page row's stored vector from `column`.
    SearchLikeRow {
        row: usize,
        column: String,
    },
    /// Opens the Detective with this row's record as the expected one.
    InvestigateRecord {
        row: usize,
        source: RecordSource,
    },
    /// Opens Time Machine scoped to this row's record.
    RecordHistory {
        row: usize,
        source: RecordSource,
    },
}

fn source_code(source: RecordSource) -> &'static str {
    match source {
        RecordSource::Data => "data",
        RecordSource::Search => "search",
    }
}

fn parse_source(code: &str) -> Option<RecordSource> {
    match code {
        "data" => Some(RecordSource::Data),
        "search" => Some(RecordSource::Search),
        _ => None,
    }
}

const SEPARATOR: char = '\u{1f}';

impl GridAction {
    pub fn id(&self) -> String {
        match self {
            Self::Copy { with_headers } => format!("copy{SEPARATOR}{with_headers}"),
            Self::CopyDistinct(column) => format!("distinct{SEPARATOR}{column}"),
            Self::FilterNull { column, is_null } => {
                format!("null{SEPARATOR}{is_null}{SEPARATOR}{column}")
            }
            Self::Summarize { column, scope } => {
                let scope = match scope {
                    SummaryScope::CurrentPage => "page",
                    SummaryScope::FilteredTable => "table",
                };
                format!("summary{SEPARATOR}{scope}{SEPARATOR}{column}")
            }
            Self::MarkSensitive { column, sensitive } => {
                format!("sensitive{SEPARATOR}{sensitive}{SEPARATOR}{column}")
            }
            Self::ExportRows => format!("export{SEPARATOR}rows"),
            Self::SearchLikeRow { row, column } => {
                format!("like{SEPARATOR}{row}{SEPARATOR}{column}")
            }
            Self::InvestigateRecord { row, source } => {
                format!(
                    "investigate{SEPARATOR}{row}{SEPARATOR}{}",
                    source_code(*source)
                )
            }
            Self::RecordHistory { row, source } => {
                format!("history{SEPARATOR}{row}{SEPARATOR}{}", source_code(*source))
            }
        }
    }

    pub fn parse(id: &str) -> Option<Self> {
        let mut parts = id.splitn(3, SEPARATOR);
        let kind = parts.next()?;
        let first = parts.next()?;
        let rest = parts.next();
        Some(match (kind, rest) {
            ("copy", None) => Self::Copy {
                with_headers: first.parse().ok()?,
            },
            ("distinct", None) => Self::CopyDistinct(first.to_string()),
            ("null", Some(column)) => Self::FilterNull {
                column: column.to_string(),
                is_null: first.parse().ok()?,
            },
            ("summary", Some(column)) => Self::Summarize {
                column: column.to_string(),
                scope: match first {
                    "page" => SummaryScope::CurrentPage,
                    "table" => SummaryScope::FilteredTable,
                    _ => return None,
                },
            },
            ("sensitive", Some(column)) => Self::MarkSensitive {
                column: column.to_string(),
                sensitive: first.parse().ok()?,
            },
            ("export", None) if first == "rows" => Self::ExportRows,
            ("like", Some(column)) => Self::SearchLikeRow {
                row: first.parse().ok()?,
                column: column.to_string(),
            },
            ("investigate", Some(source)) => Self::InvestigateRecord {
                row: first.parse().ok()?,
                source: parse_source(source)?,
            },
            ("history", Some(source)) => Self::RecordHistory {
                row: first.parse().ok()?,
                source: parse_source(source)?,
            },
            _ => return None,
        })
    }

    fn item(&self, key: &str) -> ContextMenuItem {
        ContextMenuItem::action(self.id(), crate::localization::text(key))
    }
}

/// The menu for one built grid. `columns` are the grid's columns in data
/// order; `sensitive` are those the user marked sensitive in this tab.
pub(crate) struct LanceGridMenu {
    pub view: WeakEntity<LanceTableView>,
    pub columns: Vec<String>,
    pub sensitive: Vec<String>,
    /// Searchable vector columns shown in the grid, for "Search like this
    /// row".
    pub vectors: Vec<String>,
    /// The grid shows the record ID column, so rows can be handed to the
    /// Detective and Time Machine.
    pub record_ids: bool,
    /// Which grid this menu serves (Data or Search results).
    pub source: RecordSource,
}

impl LanceGridMenu {
    fn column_items(&self, column: &str) -> Vec<ContextMenuItem> {
        let column = column.to_string();
        let sensitive = self.sensitive.contains(&column);
        vec![
            GridAction::CopyDistinct(column.clone()).item("lance.data.menu_copy_distinct"),
            ContextMenuItem::submenu(
                crate::localization::text("lance.data.menu_null_filter"),
                vec![
                    GridAction::FilterNull {
                        column: column.clone(),
                        is_null: true,
                    }
                    .item("lance.data.menu_only_null"),
                    GridAction::FilterNull {
                        column: column.clone(),
                        is_null: false,
                    }
                    .item("lance.data.menu_only_not_null"),
                ],
            ),
            ContextMenuItem::submenu(
                crate::localization::text("lance.data.menu_summarize"),
                vec![
                    GridAction::Summarize {
                        column: column.clone(),
                        scope: SummaryScope::CurrentPage,
                    }
                    .item("lance.data.menu_summary_page"),
                    GridAction::Summarize {
                        column: column.clone(),
                        scope: SummaryScope::FilteredTable,
                    }
                    .item("lance.data.menu_summary_table"),
                ],
            ),
            GridAction::MarkSensitive {
                column,
                sensitive: !sensitive,
            }
            .item(if sensitive {
                "lance.data.menu_unmark_sensitive"
            } else {
                "lance.data.menu_mark_sensitive"
            }),
        ]
    }

    /// "Search like this row": one item for a single vector column, else
    /// a submenu naming each column.
    fn search_like_items(&self, row: usize) -> Vec<ContextMenuItem> {
        let action = |column: &String| GridAction::SearchLikeRow {
            row,
            column: column.clone(),
        };
        match self.vectors.as_slice() {
            [] => Vec::new(),
            [column] => vec![
                ContextMenuItem::separator(),
                action(column).item("lance.data.menu_search_like_row"),
            ],
            columns => vec![
                ContextMenuItem::separator(),
                ContextMenuItem::submenu(
                    crate::localization::text("lance.data.menu_search_like_row"),
                    columns
                        .iter()
                        .map(|column| ContextMenuItem::action(action(column).id(), column.clone()))
                        .collect(),
                ),
            ],
        }
    }

    fn copy_items(&self) -> Vec<ContextMenuItem> {
        let mut items = vec![
            GridAction::Copy {
                with_headers: false,
            }
            .item("lance.data.menu_copy"),
            GridAction::Copy { with_headers: true }.item("lance.data.menu_copy_with_headers"),
        ];
        // Export rows exports the Data tab's selection or filter.
        if self.source == RecordSource::Data {
            items.push(ContextMenuItem::separator());
            items.push(GridAction::ExportRows.item("lance.data.menu_export_rows"));
        }
        items
    }

    /// "Investigate in Detective" and "Show history in Time Machine" for
    /// the row's record, when the grid shows its ID.
    fn record_items(&self, row: usize) -> Vec<ContextMenuItem> {
        if !self.record_ids {
            return Vec::new();
        }
        let source = self.source;
        vec![
            ContextMenuItem::separator(),
            GridAction::InvestigateRecord { row, source }
                .item("lance.data.menu_investigate_record"),
            GridAction::RecordHistory { row, source }.item("lance.data.menu_record_history"),
        ]
    }
}

impl ContextMenuProvider for LanceGridMenu {
    fn menu_items(&self, request: &ContextMenuRequest) -> Vec<ContextMenuItem> {
        match &request.target {
            ContextMenuTarget::ColumnHeader { column_index }
            | ContextMenuTarget::SortButton { column_index } => {
                let mut items = ContextMenuItem::standard_column_header_items();
                if let Some(column) = self.columns.get(*column_index) {
                    items.push(ContextMenuItem::separator());
                    items.extend(self.column_items(column));
                }
                items
            }
            ContextMenuTarget::Cell {
                source_row_index, ..
            } => {
                let mut items = self.copy_items();
                items.extend(self.search_like_items(*source_row_index));
                items.extend(self.record_items(*source_row_index));
                let column = request
                    .clicked_cell()
                    .map(|cell| cell.column_name)
                    .filter(|name| self.columns.contains(name));
                if let Some(column) = column {
                    items.push(ContextMenuItem::separator());
                    items.extend(self.column_items(&column));
                }
                items
            }
            ContextMenuTarget::RowHeader {
                source_row_index, ..
            } => {
                let mut items = self.copy_items();
                items.extend(self.search_like_items(*source_row_index));
                items.extend(self.record_items(*source_row_index));
                items
            }
        }
    }

    fn on_action(
        &self,
        action_id: &str,
        _request: &ContextMenuRequest,
        state: &mut GridState,
        cx: &mut App,
    ) {
        let Some(action) = GridAction::parse(action_id) else {
            return;
        };
        if let GridAction::Copy { with_headers } = action {
            state.copy_selection(with_headers, cx);
            return;
        }
        // The grid is mid-update here; the tab reads it when it handles the
        // action, so that waits for the next turn of the event loop.
        let view = self.view.clone();
        cx.defer(move |cx| {
            view.update(cx, |view, cx| view.handle_grid_action(action, cx))
                .ok();
        });
    }
}

#[cfg(test)]
mod tests {
    use sqlly_datatable::{CellValue, ColumnContext, ColumnKind};

    use super::*;

    fn every_action() -> Vec<GridAction> {
        vec![
            GridAction::Copy { with_headers: true },
            GridAction::Copy {
                with_headers: false,
            },
            GridAction::CopyDistinct("a:b".into()),
            GridAction::FilterNull {
                column: "x y".into(),
                is_null: false,
            },
            GridAction::Summarize {
                column: "price".into(),
                scope: SummaryScope::FilteredTable,
            },
            GridAction::Summarize {
                column: "price".into(),
                scope: SummaryScope::CurrentPage,
            },
            GridAction::MarkSensitive {
                column: "email".into(),
                sensitive: true,
            },
            GridAction::ExportRows,
            GridAction::SearchLikeRow {
                row: 3,
                column: "a:b".into(),
            },
        ]
    }

    #[test]
    fn action_ids_round_trip_any_column_name() {
        for action in every_action() {
            assert_eq!(GridAction::parse(&action.id()), Some(action.clone()));
        }
        assert_eq!(GridAction::parse("unknown"), None);
        assert_eq!(GridAction::parse("summary\u{1f}nope\u{1f}c"), None);
    }

    fn menu() -> LanceGridMenu {
        LanceGridMenu {
            view: WeakEntity::new_invalid(),
            columns: vec!["id".into(), "email".into()],
            sensitive: vec!["email".into()],
            vectors: Vec::new(),
            record_ids: false,
            source: RecordSource::Data,
        }
    }

    fn action_ids(items: &[ContextMenuItem]) -> Vec<String> {
        let mut ids = Vec::new();
        for item in items {
            match item {
                ContextMenuItem::Action { id, .. } => ids.push(id.clone()),
                ContextMenuItem::Submenu { items, .. } => ids.extend(action_ids(items)),
                _ => {}
            }
        }
        ids
    }

    #[test]
    fn headers_keep_the_grid_column_actions_and_add_lance_ones() {
        let request = ContextMenuRequest::for_test(
            ContextMenuTarget::ColumnHeader { column_index: 1 },
            None,
            Vec::new(),
            Vec::new(),
        );
        let items = menu().menu_items(&request);
        let built_in = items
            .iter()
            .filter(|item| matches!(item, ContextMenuItem::BuiltIn(_)))
            .count();
        assert_eq!(
            built_in,
            ContextMenuItem::standard_column_header_items()
                .iter()
                .filter(|item| matches!(item, ContextMenuItem::BuiltIn(_)))
                .count(),
            "pin, reorder, hide, sort and filter stay available"
        );
        let ids = action_ids(&items);
        assert!(ids.contains(&GridAction::CopyDistinct("email".into()).id()));
        assert!(
            ids.contains(
                &GridAction::FilterNull {
                    column: "email".into(),
                    is_null: true
                }
                .id()
            )
        );
        assert!(
            ids.contains(
                &GridAction::MarkSensitive {
                    column: "email".into(),
                    sensitive: false
                }
                .id()
            ),
            "a marked column offers unmarking"
        );
    }

    #[test]
    fn cells_offer_copy_and_the_clicked_columns_actions() {
        let columns = vec![
            ColumnContext {
                index: 0,
                name: "id".into(),
                kind: ColumnKind::Integer,
            },
            ColumnContext {
                index: 1,
                name: "email".into(),
                kind: ColumnKind::Text,
            },
        ];
        let request = ContextMenuRequest::for_test(
            ContextMenuTarget::Cell {
                display_row_index: 0,
                source_row_index: 0,
                column_index: 0,
            },
            None,
            vec![vec![CellValue::Integer(1), CellValue::Text("a@b".into())]],
            columns,
        );
        let ids = action_ids(&menu().menu_items(&request));
        assert_eq!(
            ids[0],
            GridAction::Copy {
                with_headers: false
            }
            .id()
        );
        assert!(
            ids.contains(
                &GridAction::Summarize {
                    column: "id".into(),
                    scope: SummaryScope::FilteredTable
                }
                .id()
            )
        );
        assert!(
            ids.contains(
                &GridAction::MarkSensitive {
                    column: "id".into(),
                    sensitive: true
                }
                .id()
            )
        );
        let row = ContextMenuRequest::for_test(
            ContextMenuTarget::RowHeader {
                display_row_index: 0,
                source_row_index: 0,
            },
            None,
            Vec::new(),
            Vec::new(),
        );
        let row_ids = action_ids(&menu().menu_items(&row));
        assert_eq!(row_ids.len(), 3);
        assert_eq!(row_ids[2], GridAction::ExportRows.id());
    }

    #[test]
    fn rows_offer_search_like_this_row_per_vector_column() {
        let row_header = ContextMenuRequest::for_test(
            ContextMenuTarget::RowHeader {
                display_row_index: 0,
                source_row_index: 4,
            },
            None,
            Vec::new(),
            Vec::new(),
        );
        let mut one = menu();
        one.vectors = vec!["embedding".into()];
        let ids = action_ids(&one.menu_items(&row_header));
        assert_eq!(
            ids.last(),
            Some(
                &GridAction::SearchLikeRow {
                    row: 4,
                    column: "embedding".into()
                }
                .id()
            ),
            "the source row, not the display row, is searched"
        );
        let mut two = menu();
        two.vectors = vec!["text_vec".into(), "image_vec".into()];
        let items = two.menu_items(&row_header);
        let Some(ContextMenuItem::Submenu { items: sub, .. }) = items.last() else {
            panic!("several vector columns get a submenu");
        };
        assert_eq!(sub.len(), 2);
        assert_eq!(
            action_ids(sub)[1],
            GridAction::SearchLikeRow {
                row: 4,
                column: "image_vec".into()
            }
            .id()
        );
        assert_eq!(action_ids(&menu().menu_items(&row_header)).len(), 3);
    }
}
