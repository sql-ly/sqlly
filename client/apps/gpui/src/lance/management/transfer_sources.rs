//! Export row scopes (whole table, filter, query, selected rows) and the
//! "SQLLY query results" import source, plus the hand-off the data view
//! uses to export a filtered or selected subset.

use std::cell::Cell;

use sqlly_lance::transfer::ExportScope;

use super::transfer_model::{
    self, ExportScopeError, ExportScopeKind, ImportSourceKind, SelectedRows,
};
use super::*;

pub(super) struct TransferSourceControls {
    pub export_scope_select: Entity<SelectState<Vec<String>>>,
    pub export_scope_input: Entity<TextareaState>,
    pub export_scope_kind: ExportScopeKind,
    pub export_scope_text: String,
    pub selected_rows: Option<SelectedRows>,
    /// A hand-off to apply to the controls on the next render.
    pub pending_scope: Option<ExportScope>,
    pub import_source_select: Entity<SelectState<Vec<String>>>,
    pub import_source_kind: ImportSourceKind,
    pub query_connection_select: Entity<SelectState<Vec<String>>>,
    pub query_profiles: Vec<ConnectionProfile>,
    pub query_connection: Option<usize>,
    /// Set when entering the Import tab so newly saved connections appear.
    pub profiles_dirty: bool,
    pub query_input: Entity<TextareaState>,
    pub query_sql: String,
    /// The scope the export box's placeholder describes, shared with its
    /// language-change rewording.
    pub placeholder_scope: Rc<Cell<ExportScopeKind>>,
    /// Cached select width keyed by localization chrome revision.
    pub scope_width_cache: Cell<(u64, gpui::Pixels)>,
    pub table: String,
}

/// The export box's placeholder for `kind`: a SELECT over `table` in Query
/// mode, a filter expression otherwise.
fn export_scope_placeholder(kind: ExportScopeKind, table: &str) -> String {
    match kind {
        ExportScopeKind::Query => {
            crate::localization::format("lance.export.scope_query_placeholder", &[("table", table)])
        }
        _ => crate::localization::text("lance.export.scope_text_placeholder"),
    }
}

fn export_scope_labels() -> Vec<String> {
    ExportScopeKind::ALL
        .iter()
        .map(|kind| {
            crate::localization::text(match kind {
                ExportScopeKind::Table => "lance.export.scope_table",
                ExportScopeKind::Filter => "lance.export.scope_filter",
                ExportScopeKind::Query => "lance.export.scope_query",
                ExportScopeKind::Selected => "lance.export.scope_selected",
            })
        })
        .collect()
}

fn import_source_labels() -> Vec<String> {
    vec![
        crate::localization::text("lance.import.source_kind_file"),
        crate::localization::text("lance.import.source_kind_query"),
    ]
}

impl LanceManagementView {
    pub(super) fn transfer_source_controls(
        table: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (TransferSourceControls, Vec<Subscription>) {
        let export_scope_select = cx.new(|cx| {
            SelectState::new(
                crate::localization::select_labels(window, cx, export_scope_labels),
                Some(IndexPath::new(0)),
                window,
                cx,
            )
        });
        let placeholder_scope = Rc::new(Cell::new(ExportScopeKind::Table));
        let export_scope_input = cx.new(|cx| {
            let scope = placeholder_scope.clone();
            let table = table.to_owned();
            TextareaState::new(window, cx).auto_grow(2, 6).placeholder(
                crate::localization::input_placeholder_with(window, cx, move || {
                    export_scope_placeholder(scope.get(), &table)
                }),
            )
        });
        let import_source_select = cx.new(|cx| {
            SelectState::new(
                crate::localization::select_labels(window, cx, import_source_labels),
                Some(IndexPath::new(0)),
                window,
                cx,
            )
        });
        let query_profiles = transfer_model::query_source_profiles(
            crate::connection::ConnectionStore::global().list(),
        );
        let names = query_profiles
            .iter()
            .map(|profile| profile.name.clone())
            .collect::<Vec<_>>();
        let query_connection_select = cx.new(|cx| SelectState::new(names, None, window, cx));
        let query_input = cx.new(|cx| {
            TextareaState::new(window, cx).auto_grow(3, 8).placeholder(
                crate::localization::input_placeholder(
                    window,
                    cx,
                    "lance.import.query_placeholder",
                ),
            )
        });
        let subscriptions = vec![
            cx.subscribe_in(
                &export_scope_select,
                window,
                |this, select, event: &SelectEvent<Vec<String>>, window, cx| {
                    let SelectEvent::Confirm(Some(_)) = event else {
                        return;
                    };
                    if this.syncing_inputs {
                        return;
                    }
                    let Some(kind) = select
                        .read(cx)
                        .selected_index(cx)
                        .and_then(|index| ExportScopeKind::at(index.row))
                    else {
                        return;
                    };
                    if this.sources.export_scope_kind != kind {
                        this.sources.export_scope_kind = kind;
                        this.sync_scope_placeholder(window, cx);
                        this.export_receipt = None;
                        this.export_error = None;
                        this.validation = None;
                        cx.notify();
                    }
                },
            ),
            cx.subscribe_in(
                &export_scope_input,
                window,
                |this, input, event: &InputEvent, _, cx| {
                    if this.syncing_inputs {
                        return;
                    }
                    if matches!(event, InputEvent::Change) {
                        let value = input.read(cx).value().to_string();
                        if this.sources.export_scope_text != value {
                            this.sources.export_scope_text = value;
                            this.export_receipt = None;
                            cx.notify();
                        }
                    }
                },
            ),
            cx.subscribe_in(
                &import_source_select,
                window,
                |this, select, event: &SelectEvent<Vec<String>>, _, cx| {
                    let SelectEvent::Confirm(Some(_)) = event else {
                        return;
                    };
                    if this.syncing_inputs {
                        return;
                    }
                    let Some(kind) = select
                        .read(cx)
                        .selected_index(cx)
                        .and_then(|index| ImportSourceKind::at(index.row))
                    else {
                        return;
                    };
                    if this.sources.import_source_kind != kind {
                        this.sources.import_source_kind = kind;
                        this.invalidate_import(cx);
                    }
                },
            ),
            cx.subscribe_in(
                &query_connection_select,
                window,
                |this, select, event: &SelectEvent<Vec<String>>, _, cx| {
                    let SelectEvent::Confirm(Some(_)) = event else {
                        return;
                    };
                    if this.syncing_inputs {
                        return;
                    }
                    let index = select.read(cx).selected_index(cx).map(|index| index.row);
                    if this.sources.query_connection != index {
                        this.sources.query_connection = index;
                        this.invalidate_import(cx);
                    }
                },
            ),
            cx.subscribe_in(
                &query_input,
                window,
                |this, input, event: &InputEvent, _, cx| {
                    if this.syncing_inputs {
                        return;
                    }
                    if matches!(event, InputEvent::Change) {
                        let value = input.read(cx).value().to_string();
                        if this.sources.query_sql != value {
                            this.sources.query_sql = value;
                            this.invalidate_import(cx);
                        }
                    }
                },
            ),
        ];
        let initial_width = (
            crate::localization::chrome_revision(),
            crate::lance::view_support::select_width(export_scope_labels(), 220.0, 360.0),
        );
        (
            TransferSourceControls {
                export_scope_select,
                export_scope_input,
                export_scope_kind: ExportScopeKind::Table,
                export_scope_text: String::new(),
                selected_rows: None,
                pending_scope: None,
                import_source_select,
                import_source_kind: ImportSourceKind::File,
                query_connection_select,
                query_profiles,
                query_connection: None,
                profiles_dirty: false,
                query_input,
                query_sql: String::new(),
                placeholder_scope,
                scope_width_cache: Cell::new(initial_width),
                table: table.to_owned(),
            },
            subscriptions,
        )
    }

    /// Opens the Export tab preset to `scope` for `table`: a filter or query
    /// fills the scope text, selected keys become the "Selected rows" scope.
    /// The user still picks the destination and format and runs the export.
    /// Returns false, changing nothing, when `table` is not this panel's
    /// table or an export is running.
    ///
    /// Build `scope` with [`transfer_model::export_scope_for`] from the data
    /// view's filter, key column and selected key values.
    pub fn request_scoped_export(
        &mut self,
        table: &str,
        scope: ExportScope,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.closed || table != self.table || self.export_operation.is_active() {
            return false;
        }
        self.sources.pending_scope = Some(scope);
        self.export_receipt = None;
        self.export_error = None;
        self.set_section(ManagementSection::Export, cx);
        cx.notify();
        true
    }

    /// Applies a pending hand-off to the scope picker and text, and refreshes
    /// saved query connections when entering the Import tab.
    pub(super) fn sync_transfer_sources(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.sources.profiles_dirty) {
            let selected_id = self
                .sources
                .query_connection
                .and_then(|idx| self.sources.query_profiles.get(idx))
                .map(|profile| profile.id);
            let profiles = transfer_model::query_source_profiles(
                crate::connection::ConnectionStore::global().list(),
            );
            let names: Vec<String> = profiles.iter().map(|p| p.name.clone()).collect();
            let restored =
                selected_id.and_then(|id| profiles.iter().position(|profile| profile.id == id));
            self.sources.query_profiles = profiles;
            self.sources.query_connection = restored;
            self.syncing_inputs = true;
            self.sources
                .query_connection_select
                .update(cx, |select, cx| {
                    select.set_items(names, window, cx);
                    select.set_selected_index(restored.map(IndexPath::new), window, cx);
                });
            self.syncing_inputs = false;
        }
        let Some(scope) = self.sources.pending_scope.take() else {
            return;
        };
        let kind = ExportScopeKind::of(&scope);
        let text = match &scope {
            ExportScope::Filter { predicate } => Some(predicate.clone()),
            ExportScope::Query { sql } => Some(sql.clone()),
            ExportScope::Table | ExportScope::Keys { .. } => None,
        };
        if let ExportScope::Keys { key_column, keys } = scope {
            self.sources.selected_rows = Some(SelectedRows { key_column, keys });
        }
        self.sources.export_scope_kind = kind;
        self.syncing_inputs = true;
        self.sources.export_scope_select.update(cx, |select, cx| {
            select.set_selected_index(Some(IndexPath::new(kind.index())), window, cx);
        });
        self.sync_scope_placeholder(window, cx);
        if let Some(text) = text {
            self.sources.export_scope_text = text.clone();
            self.sources.export_scope_input.update(cx, |input, cx| {
                input.set_value(text, window, cx);
            });
        }
        self.syncing_inputs = false;
    }

    /// Rewords the export box's placeholder for the chosen scope (a SELECT
    /// example in Query mode).
    fn sync_scope_placeholder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let kind = self.sources.export_scope_kind;
        if self.sources.placeholder_scope.replace(kind) == kind {
            return;
        }
        let placeholder = export_scope_placeholder(kind, &self.sources.table);
        self.sources.export_scope_input.update(cx, |input, cx| {
            input.set_placeholder(placeholder, window, cx);
        });
    }

    /// The scope the Export tab runs, or the reason it cannot run.
    /// Whether the chosen export scope can carry search score columns: a
    /// SQL query or rows handed over from results can, a whole-table or
    /// filtered scan cannot.
    pub(super) fn export_scope_has_scores(&self) -> bool {
        matches!(
            self.sources.export_scope_kind,
            ExportScopeKind::Query | ExportScopeKind::Selected
        )
    }

    pub(super) fn current_export_scope(&self) -> Result<ExportScope, ExportScopeError> {
        transfer_model::export_scope(
            self.sources.export_scope_kind,
            &self.sources.export_scope_text,
            self.sources.selected_rows.as_ref(),
        )
    }

    /// The import source picker and, for a query source, its connection and SQL.
    pub(super) fn render_import_source(&self, busy: bool) -> AnyElement {
        let picker = field(
            "lance.import.source_kind_label",
            Select::new(&self.sources.import_source_select)
                .w(px(Theme::scaled(180.0)))
                .disabled(busy)
                .into_any_element(),
        );
        if self.sources.import_source_kind == ImportSourceKind::File {
            return picker;
        }
        let mut block = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(6.0)))
            .child(picker);
        block = if self.sources.query_profiles.is_empty() {
            block.child(empty_text("lance.import.query_no_connections"))
        } else {
            block.child(field(
                "lance.import.query_connection_label",
                Select::new(&self.sources.query_connection_select)
                    .w(px(Theme::scaled(260.0)))
                    .disabled(busy)
                    .into_any_element(),
            ))
        };
        block
            .child(field(
                "lance.import.query_label",
                Textarea::new(&self.sources.query_input)
                    .disabled(busy)
                    .into_any_element(),
            ))
            .child(note(crate::localization::format(
                "lance.import.query_read_only_note",
                &[(
                    "row_limit",
                    &query_source::MAX_QUERY_IMPORT_ROWS.to_string(),
                )],
            )))
            .into_any_element()
    }

    /// The export scope picker and the filter or query text it needs.
    pub(super) fn render_export_scope(&self, busy: bool) -> AnyElement {
        let rev = crate::localization::chrome_revision();
        let (cached_rev, cached_width) = self.sources.scope_width_cache.get();
        let scope_width = if cached_rev == rev {
            cached_width
        } else {
            let width =
                crate::lance::view_support::select_width(export_scope_labels(), 220.0, 360.0);
            self.sources.scope_width_cache.set((rev, width));
            width
        };
        let mut block = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(6.0)))
            .child(field(
                "lance.export.scope_label",
                Select::new(&self.sources.export_scope_select)
                    .w(scope_width)
                    .disabled(busy)
                    .into_any_element(),
            ));
        match self.sources.export_scope_kind {
            ExportScopeKind::Table => {}
            ExportScopeKind::Filter | ExportScopeKind::Query => {
                let (label, help) = if self.sources.export_scope_kind == ExportScopeKind::Filter {
                    ("lance.export.filter_label", "lance.export.filter_help")
                } else {
                    ("lance.export.query_label", "lance.export.query_help")
                };
                block = block
                    .child(field(
                        label,
                        Textarea::new(&self.sources.export_scope_input)
                            .disabled(busy)
                            .into_any_element(),
                    ))
                    .child(note_text(help));
            }
            ExportScopeKind::Selected => {
                block = block.child(match &self.sources.selected_rows {
                    Some(rows) => note(crate::localization::format(
                        "lance.export.selected_rows_note",
                        &[
                            ("row_count", &crate::localization::count(rows.keys.len())),
                            ("key_column", &rows.key_column),
                        ],
                    )),
                    None => warning_text(crate::localization::text(
                        "lance.export.selected_rows_missing",
                    )),
                });
            }
        }
        block.into_any_element()
    }
}
