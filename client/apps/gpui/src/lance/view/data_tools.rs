//! Data grid tools around the paged grid: quick search over the page, the
//! grid's right-click actions (distinct values, NULL filters, column
//! summaries, sensitive columns) and the bounded result cache.

use crate::lance::view_support::beside_inputs;
use crate::lance::view_support::{DisabledWhy as _, reason};
use futures::StreamExt as _;
use gpui_component::Disableable as _;
use gpui_component::button::ButtonVariants as _;
use gpui_component::menu::{DropdownMenu as _, PopupMenuItem};
use std::path::PathBuf;

use super::explain::{EXPLAIN_ANALYZE_KEY, EXPLAIN_PLAN_KEY};
use std::time::Instant;

use gpui::ClipboardItem;

use super::column_summary::{
    ColumnSummary, DistinctCount, SummaryKind, SummaryScope, page_summary, summary_statements,
    table_summary,
};
use super::grid_menu::{GridAction, LanceGridMenu};
use super::result_cache::{
    CacheRetention, CacheStore, CachedPage, PageCache, connection_cache_enabled,
    set_connection_cache_enabled,
};
use super::*;
use crate::lance::backend::PageRequest;
use crate::lance::view_support::WholePointSize as _;

/// Typed transient notice shown above the Data grid, resolved to localized
/// display text at render time instead of caching a translated string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DataNotice {
    CopiedDistinct { count: usize, column: String },
    CacheCleared,
    ExportRowsNoKey,
    ExportBusy,
}

impl DataNotice {
    pub(super) fn text(&self) -> String {
        match self {
            Self::CopiedDistinct { count, column } => crate::localization::format(
                "lance.data.copied_distinct",
                &[
                    ("count", &crate::localization::count(*count)),
                    ("column_name", column),
                ],
            ),
            Self::CacheCleared => crate::localization::text("lance.data.cache_cleared"),
            Self::ExportRowsNoKey => {
                crate::localization::text("lance.data.export_rows_no_key_note")
            }
            Self::ExportBusy => crate::localization::text("lance.disabled_reason.busy"),
        }
    }
}

pub(super) struct DataTools {
    pub cache: PageCache,
    /// The request of the page fetch in flight, stored on success.
    pub pending_request: Option<PageRequest>,
    /// The resolved version of the last fresh page; a newer one makes every
    /// cached page of the latest version stale.
    pub cache_version: Option<u64>,
    pub last_store: Option<CacheStore>,
    /// Set while the shown page came from the cache: when it was fetched.
    pub served_from_cache: Option<Instant>,
    pub masking: crate::masking_rules::MaskingRules,
    pub find_input: Entity<InputState>,
    pub find_query: String,
    /// The find bar under the toolbar, opened from More; it also stays
    /// while a query is set.
    pub find_open: bool,
    pub summary: Option<ColumnSummary>,
    pub summary_error: Option<BackendError>,
    pub summary_operation: OperationState,
    /// A filter set from the grid menu, copied into the filter box on the
    /// next render (which has the window the input needs).
    pub pending_filter_text: Option<String>,
    pub notice: Option<DataNotice>,
    /// Lance SQL & cross-engine Parquet join drawer (DataFusion vector UDFs +
    /// `query_sql_with_external_tables`).
    pub sql_panel_open: bool,
    pub sql_input: Entity<InputState>,
    pub sql_query: String,
    pub pending_sql_text: Option<String>,
    pub parquet_alias_input: Entity<InputState>,
    pub parquet_alias: String,
    pub parquet_path_input: Entity<InputState>,
    pub parquet_path: String,
    pub parquet_tables: Vec<(String, PathBuf)>,
    pub sql_operation: OperationState,
    pub sql_grid: Option<Entity<SqllyDataTable>>,
    pub sql_summary: Option<String>,
    pub sql_error: Option<BackendError>,
}

const VECTOR_UDF_SNIPPETS: [&str; 4] = [
    "cosine_distance(a, b)",
    "l2_distance(a, b)",
    "dot_product(a, b)",
    "hamming_distance(a, b)",
];

impl DataTools {
    pub fn new(window: &mut Window, cx: &mut Context<LanceTableView>) -> (Self, Vec<Subscription>) {
        let find_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.data.find_placeholder",
            ))
        });
        let sql_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.data.sql_query_placeholder",
            ))
        });
        let parquet_alias_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.data.parquet_alias_placeholder",
            ))
        });
        let parquet_path_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.data.parquet_path_placeholder",
            ))
        });
        let subscriptions = vec![
            cx.subscribe_in(
                &find_input,
                window,
                |this, input, event: &InputEvent, _window, cx| match event {
                    InputEvent::Change => {
                        this.tools.find_query = input.read(cx).value().to_string();
                        this.apply_find(cx);
                    }
                    InputEvent::PressEnter { shift, .. } => this.step_find(!*shift, cx),
                    _ => {}
                },
            ),
            cx.subscribe_in(
                &sql_input,
                window,
                |this, input, event: &InputEvent, _window, cx| match event {
                    InputEvent::Change => {
                        this.tools.sql_query = input.read(cx).value().to_string();
                        cx.notify();
                    }
                    InputEvent::PressEnter { .. } => this.run_lance_sql_with_external_tables(cx),
                    _ => {}
                },
            ),
            cx.subscribe_in(
                &parquet_alias_input,
                window,
                |this, input, event: &InputEvent, _window, cx| {
                    if let InputEvent::Change = event {
                        this.tools.parquet_alias = input.read(cx).value().to_string();
                        cx.notify();
                    }
                },
            ),
            cx.subscribe_in(
                &parquet_path_input,
                window,
                |this, input, event: &InputEvent, _window, cx| match event {
                    InputEvent::Change => {
                        this.tools.parquet_path = input.read(cx).value().to_string();
                        cx.notify();
                    }
                    InputEvent::PressEnter { .. } => this.attach_parquet_table(cx),
                    _ => {}
                },
            ),
        ];
        (
            Self {
                cache: PageCache::default(),
                pending_request: None,
                cache_version: None,
                last_store: None,
                served_from_cache: None,
                masking: <crate::masking_rules::MaskingRules as crate::preferences::MaskingRulesFile>::load(),
                find_input,
                find_query: String::new(),
                find_open: false,
                summary: None,
                summary_error: None,
                summary_operation: OperationState::default(),
                pending_filter_text: None,
                notice: None,
                sql_panel_open: false,
                sql_input,
                sql_query: String::new(),
                pending_sql_text: None,
                parquet_alias_input,
                parquet_alias: String::new(),
                parquet_path_input,
                parquet_path: String::new(),
                parquet_tables: Vec::new(),
                sql_operation: OperationState::default(),
                sql_grid: None,
                sql_summary: None,
                sql_error: None,
            },
            subscriptions,
        )
    }
}

impl LanceTableView {
    /// The Data grid with the Lance right-click menu and the user's
    /// per-column formats (time zones included), with the find query kept.
    pub(super) fn build_data_grid(
        &self,
        data: &TableRows,
        cx: &mut Context<Self>,
    ) -> Option<Entity<SqllyDataTable>> {
        let sensitive = data
            .columns
            .iter()
            .filter(|column| self.tools.cache.is_marked_sensitive(&column.name))
            .map(|column| column.name.clone())
            .collect();
        let menu = LanceGridMenu {
            view: cx.weak_entity(),
            columns: data
                .columns
                .iter()
                .map(|column| column.name.clone())
                .collect(),
            sensitive,
            vectors: self
                .form
                .vectors
                .iter()
                .filter(|vector| data.columns.iter().any(|column| column.name == vector.path))
                .map(|vector| vector.path.clone())
                .collect(),
            record_ids: self.grid_has_record_ids(&data.columns),
            source: super::handoff::RecordSource::Data,
        };
        let grid =
            crate::tool_dialog::build_data_grid_from_slices(&data.columns, &data.rows, menu, cx);
        // Number the gutter from the page's first row so it matches the
        // "Rows X–Y" caption instead of restarting at 1 on every page.
        if let Some(grid) = &grid {
            let offset = self.page.offset();
            let state = grid.read(cx).state.clone();
            state.update(cx, |state, _| state.set_row_number_offset(offset));
        }
        if let Some(grid) = &grid
            && !self.tools.find_query.trim().is_empty()
        {
            let query = self.tools.find_query.clone();
            let state = grid.read(cx).state.clone();
            state.update(cx, |state, _| state.set_search_query(&query));
        }
        grid
    }

    fn connection_cache_enabled(&self) -> bool {
        connection_cache_enabled(self.profile.id.0)
    }

    fn is_sensitive(&self, column: &str) -> bool {
        let saved = crate::connection::ConnectionStore::global().masking(self.profile.id.0);
        crate::masking_rules::should_mask(
            &self.tools.masking,
            saved.as_ref().unwrap_or(&self.profile.masking),
            column,
            Some(&self.table),
        )
    }

    /// Paging, ordering, filtering and page-size changes: a page still in
    /// the result cache is shown again without a read; anything else is
    /// fetched (and then cached).
    pub(super) fn navigate_data(&mut self, cx: &mut Context<Self>) {
        let request = self.page.request(&self.table, self.version);
        let enabled = self.connection_cache_enabled();
        let Some(hit) = self.tools.cache.get(&request, enabled, Instant::now()) else {
            self.load_data(cx);
            return;
        };
        let Some((generation, _)) = self.scan_operation.begin() else {
            return;
        };
        self.scan_operation.succeed(generation);
        self.vector_operation.invalidate();
        self.data_error = None;
        self.vector_error = None;
        self.page.has_next = hit.has_next;
        self.forget_page_summary();
        self.data_grid = self.build_data_grid(&hit.rows, cx);
        self.data = Some(hit.rows);
        self.data_elapsed_ms = None;
        self.tools.served_from_cache = Some(hit.fetched_at);
        self.loaded_vector_rows.clear();
        self.search_lab_dirty = true;
        self.reset_inspector_focus();
        cx.notify();
    }

    /// Keeps a freshly fetched page (already trimmed to the page size).
    pub(super) fn remember_page(&mut self, request: Option<PageRequest>, data: &Arc<TableRows>) {
        self.tools.served_from_cache = None;
        if self.version.is_none() && self.tools.cache_version != Some(data.resolved_version) {
            // The latest version moved: cached pages show older data.
            self.tools.cache.clear();
        }
        self.tools.cache_version = Some(data.resolved_version);
        let Some(request) = request else {
            return;
        };
        let enabled = self.connection_cache_enabled();
        let page = CachedPage {
            rows: Arc::clone(data),
            fetched_at: Instant::now(),
            has_next: self.page.has_next,
        };
        let mut cache = std::mem::take(&mut self.tools.cache);
        let stored = cache.put(request, page, enabled, &|column| self.is_sensitive(column));
        self.tools.cache = cache;
        self.tools.last_store = Some(stored);
    }

    /// A current-page summary describes rows no longer shown once the page
    /// changes; a filtered-table summary keeps its own scope label.
    pub(super) fn forget_page_summary(&mut self) {
        if self
            .tools
            .summary
            .as_ref()
            .is_some_and(|summary| summary.scope == SummaryScope::CurrentPage)
        {
            self.tools.summary = None;
        }
        self.tools.notice = None;
    }

    pub(super) fn handle_grid_action(&mut self, action: GridAction, cx: &mut Context<Self>) {
        match action {
            // Copy is handled by the grid itself.
            GridAction::Copy { .. } => {}
            GridAction::CopyDistinct(column) => self.copy_distinct(&column, cx),
            GridAction::FilterNull { column, is_null } => {
                let filter = null_filter(self.page.filter.as_deref(), &column, is_null);
                if self.page.set_filter(&filter) {
                    self.tools.pending_filter_text = Some(filter);
                    self.navigate_data(cx);
                }
            }
            GridAction::Summarize { column, scope } => self.summarize(&column, scope, cx),
            GridAction::ExportRows => self.export_data_rows(cx),
            GridAction::SearchLikeRow { row, column } => self.search_like_row(row, column, cx),
            GridAction::InvestigateRecord { row, source } => {
                self.investigate_record(source, row, cx)
            }
            GridAction::RecordHistory { row, source } => self.show_record_history(source, row, cx),
            GridAction::MarkSensitive { column, sensitive } => {
                self.tools.cache.set_marked_sensitive(&column, sensitive);
                if let Some(data) = self.data.clone() {
                    self.data_grid = self.build_data_grid(&data, cx);
                }
                cx.notify();
            }
        }
    }

    fn copy_distinct(&mut self, column: &str, cx: &mut Context<Self>) {
        let Some(data) = &self.data else {
            return;
        };
        let Some(index) = data.columns.iter().position(|got| got.name == column) else {
            return;
        };
        let values: Vec<CellValue> = data
            .rows
            .iter()
            .map(|row| row.get(index).cloned().unwrap_or(CellValue::Null))
            .collect();
        let text = crate::result_grid_menu::distinct_column_lines(&values);
        let count = text.lines().count();
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.tools.notice = Some(DataNotice::CopiedDistinct {
            count,
            column: column.to_string(),
        });
        cx.notify();
    }

    fn column_kind(&self, column: &str) -> SummaryKind {
        self.schema_metadata
            .as_ref()
            .and_then(|metadata| metadata.arrow_schema.field_with_name(column).ok())
            .map_or(SummaryKind::CountOnly, |field| {
                SummaryKind::of(field.data_type())
            })
    }

    pub(super) fn summarize(&mut self, column: &str, scope: SummaryScope, cx: &mut Context<Self>) {
        let kind = self.column_kind(column);
        self.tools.summary_error = None;
        match scope {
            SummaryScope::CurrentPage => {
                self.tools.summary_operation.invalidate();
                let lazy = self.page.lazy.iter().any(|lazy| lazy.name == column);
                self.tools.summary = self
                    .data
                    .as_ref()
                    .and_then(|data| page_summary(data, column, kind, lazy));
                cx.notify();
            }
            SummaryScope::FilteredTable => {
                let Some(version) = self.data.as_ref().map(|data| data.resolved_version) else {
                    return;
                };
                let Some((generation, cancellation)) = self.tools.summary_operation.begin() else {
                    return;
                };
                self.tools.summary = None;
                let statements = summary_statements(column, kind, self.page.filter.as_deref());
                let table = self.table.clone();
                let column = column.to_string();
                self.spawn_request(
                    generation,
                    cancellation,
                    move |backend, cancellation| async move {
                        let aggregate = backend
                            .summary_query(
                                &table,
                                Some(version),
                                statements.aggregate,
                                cancellation.clone(),
                            )
                            .await?;
                        let distinct = match statements.distinct {
                            Some(sql) => Some(
                                backend
                                    .summary_query(&table, Some(version), sql, cancellation)
                                    .await?,
                            ),
                            None => None,
                        };
                        table_summary(&column, kind, version, &aggregate, distinct.as_ref())
                            .ok_or_else(|| BackendError::new(LanceErrorKind::Unknown, ""))
                    },
                    |this, cx, generation, result| this.apply_summary(generation, result, cx),
                    cx,
                );
                cx.notify();
            }
        }
    }

    fn apply_summary(
        &mut self,
        generation: u64,
        result: BackendResult<ColumnSummary>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(summary) => {
                if self.tools.summary_operation.succeed(generation) {
                    self.tools.summary = Some(summary);
                }
            }
            Err(error) => {
                let kind = error.kind;
                if self.tools.summary_operation.fail(generation, kind) {
                    self.tools.summary_error = (kind != LanceErrorKind::Cancelled).then_some(error);
                }
            }
        }
        cx.notify();
    }

    fn data_grid_state(&self, cx: &App) -> Option<Entity<sqlly_datatable::GridState>> {
        self.data_grid
            .as_ref()
            .map(|grid| grid.read(cx).state.clone())
    }

    fn apply_find(&mut self, cx: &mut Context<Self>) {
        let query = self.tools.find_query.clone();
        if let Some(state) = self.data_grid_state(cx) {
            state.update(cx, |state, cx| {
                state.set_search_query(&query);
                cx.notify();
            });
        }
        cx.notify();
    }

    fn step_find(&mut self, forward: bool, cx: &mut Context<Self>) {
        if let Some(state) = self.data_grid_state(cx) {
            state.update(cx, |state, cx| {
                if forward {
                    state.search_next();
                } else {
                    state.search_prev();
                }
                cx.notify();
            });
        }
        cx.notify();
    }

    fn clear_result_cache(&mut self, cx: &mut Context<Self>) {
        self.tools.cache.clear();
        self.tools.last_store = None;
        self.tools.notice = Some(DataNotice::CacheCleared);
        cx.notify();
    }

    fn toggle_connection_cache(&mut self, cx: &mut Context<Self>) {
        let enabled = !self.connection_cache_enabled();
        set_connection_cache_enabled(self.profile.id.0, enabled);
        if !enabled {
            self.tools.cache.clear();
        }
        cx.notify();
    }

    /// Copies a filter chosen in the grid menu into the filter box, and
    /// syncs any pending Lance SQL snippet into the SQL input.
    pub(super) fn sync_data_tools(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = self.tools.pending_filter_text.take() {
            self.filter_input
                .update(cx, |input, cx| input.set_value(text, window, cx));
        }
        if let Some(text) = self.tools.pending_sql_text.take() {
            self.tools.sql_query = text.clone();
            self.tools
                .sql_input
                .update(cx, |input, cx| input.set_value(text, window, cx));
        }
    }

    fn find_count_text(&self, cx: &App) -> Option<String> {
        if self.tools.find_query.trim().is_empty() {
            return None;
        }
        let state = self.data_grid_state(cx)?;
        let state = state.read(cx);
        Some(crate::localization::format(
            "lance.data.find_count",
            &[("matches", &state.search_count_label())],
        ))
    }

    fn cache_status_text(&self) -> String {
        if !self.connection_cache_enabled() {
            return crate::localization::text("lance.data.cache_off_for_connection");
        }
        let mut parts = vec![crate::localization::format(
            "lance.data.cache_status",
            &[
                ("pages", &crate::localization::count(self.tools.cache.len())),
                (
                    "rows",
                    &crate::localization::count(self.tools.cache.cached_rows()),
                ),
            ],
        )];
        if let Some(CacheStore::Sensitive(column)) = &self.tools.last_store {
            parts.push(crate::localization::format(
                "lance.data.cache_skipped_sensitive",
                &[("column_name", column)],
            ));
        }
        parts.join(" · ")
    }

    /// "From the result cache, fetched 12 s ago", when the page came from it.
    pub(super) fn cache_origin_text(&self) -> Option<String> {
        let fetched = self.tools.served_from_cache?;
        Some(crate::localization::format(
            "lance.data.from_cache",
            &[("seconds", &fetched.elapsed().as_secs().to_string())],
        ))
    }

    /// Opens the find bar and puts the cursor in its box.
    fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.tools.find_open = true;
        self.tools
            .find_input
            .read(cx)
            .focus_handle(cx)
            .focus(window, cx);
        cx.notify();
    }

    /// Closes the find bar and clears its query and highlights.
    fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.tools.find_open = false;
        if !self.tools.find_query.is_empty() {
            self.tools
                .find_input
                .update(cx, |input, cx| input.set_value("", window, cx));
            self.tools.find_query.clear();
            self.apply_find(cx);
        }
        cx.notify();
    }

    fn toggle_sql_panel(&mut self, cx: &mut Context<Self>) {
        self.tools.sql_panel_open = !self.tools.sql_panel_open;
        if self.tools.sql_panel_open && self.tools.sql_query.trim().is_empty() {
            self.tools.pending_sql_text = Some(format!("SELECT * FROM {} LIMIT 50", self.table));
        }
        cx.notify();
    }

    fn insert_vector_udf(&mut self, snippet: &str, cx: &mut Context<Self>) {
        let current = self.tools.sql_query.trim();
        let next = if current.is_empty() {
            format!(
                "SELECT *, {snippet} AS distance FROM {} LIMIT 50",
                self.table
            )
        } else {
            format!("{current} {snippet}")
        };
        self.tools.pending_sql_text = Some(next);
        cx.notify();
    }

    fn attach_parquet_table(&mut self, cx: &mut Context<Self>) {
        let alias = self.tools.parquet_alias.trim().to_owned();
        let path_str = self.tools.parquet_path.trim().to_owned();
        if alias.is_empty() || alias.contains('.') {
            self.tools.sql_error = Some(BackendError::new(
                LanceErrorKind::Failed,
                crate::localization::text("lance.data.parquet_alias_invalid"),
            ));
            cx.notify();
            return;
        }
        if path_str.is_empty() {
            self.tools.sql_error = Some(BackendError::new(
                LanceErrorKind::Failed,
                crate::localization::text("lance.data.parquet_path_required"),
            ));
            cx.notify();
            return;
        }
        if self
            .tools
            .parquet_tables
            .iter()
            .any(|(existing, _)| existing.eq_ignore_ascii_case(&alias))
        {
            self.tools.sql_error = Some(BackendError::new(
                LanceErrorKind::Failed,
                crate::localization::format(
                    "lance.data.parquet_alias_duplicate",
                    &[("alias", &alias)],
                ),
            ));
            cx.notify();
            return;
        }
        self.tools.sql_error = None;
        self.tools
            .parquet_tables
            .push((alias, PathBuf::from(path_str)));
        self.tools.parquet_alias.clear();
        self.tools.parquet_path.clear();
        cx.notify();
    }

    fn remove_parquet_table(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.tools.parquet_tables.len() {
            self.tools.parquet_tables.remove(index);
            cx.notify();
        }
    }

    fn run_lance_sql_with_external_tables(&mut self, cx: &mut Context<Self>) {
        let sql = self.tools.sql_query.trim().to_owned();
        if sql.is_empty() {
            return;
        }
        let Some((generation, cancellation)) = self.tools.sql_operation.begin() else {
            return;
        };
        self.tools.sql_error = None;
        self.tools.sql_grid = None;
        self.tools.sql_summary = None;
        let profile = self.profile.clone();
        let parquet_tables = self.tools.parquet_tables.clone();
        let started = Instant::now();
        op_host::spawn_blocking(
            cx,
            async move {
                let adapter =
                    crate::lance::management_backend::open_read_adapter(&profile, &cancellation)
                        .await
                        .map_err(BackendError::from_management)?;
                let result = adapter
                    .query_sql_with_external_tables(
                        &sql,
                        500,
                        Vec::new(),
                        parquet_tables,
                        &cancellation,
                    )
                    .await
                    .map_err(|error| {
                        BackendError::new(LanceErrorKind::Failed, error.to_string())
                    })?;
                let columns = result
                    .schema
                    .fields()
                    .iter()
                    .map(|field| sqlly_engines::lance::arrow::result_column(field))
                    .collect::<Vec<_>>();
                let mut stream = result.stream;
                let mut rows = Vec::new();
                while let Some(batch) = stream.next().await {
                    let batch = batch.map_err(|error| {
                        BackendError::new(LanceErrorKind::Failed, error.to_string())
                    })?;
                    for row in 0..batch.num_rows() {
                        rows.push(sqlly_engines::lance::arrow::row_values(&batch, row));
                    }
                }
                let elapsed_ms = started.elapsed().as_millis();
                Ok::<_, BackendError>((columns, rows, elapsed_ms))
            },
            move |this, result, cx| {
                match result {
                    Ok((columns, rows, elapsed_ms)) => {
                        if !this.tools.sql_operation.succeed(generation) {
                            return;
                        }
                        let row_count = rows.len();
                        this.tools.sql_grid =
                            crate::lance::view_support::search_result_grid(&columns, &rows, cx);
                        this.tools.sql_summary = Some(crate::localization::format(
                            "lance.data.sql_result_summary",
                            &[
                                ("rows", &row_count.to_string()),
                                ("ms", &elapsed_ms.to_string()),
                            ],
                        ));
                    }
                    Err(error) => {
                        let kind = error.kind;
                        op_host::record_failure(
                            &mut this.tools.sql_error,
                            &mut this.tools.sql_operation,
                            generation,
                            kind,
                            error,
                        );
                    }
                }
                cx.notify();
            },
        );
        cx.notify();
    }

    fn render_sql_joins_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.tools.sql_panel_open {
            return None;
        }
        let running = self.tools.sql_operation.is_active();
        let udf_pills = VECTOR_UDF_SNIPPETS
            .into_iter()
            .enumerate()
            .map(|(i, snippet)| {
                Button::new(("lance-udf-pill", i))
                    .label(snippet)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.insert_vector_udf(snippet, cx);
                    }))
            });
        let parquet_chips =
            self.tools
                .parquet_tables
                .iter()
                .enumerate()
                .map(|(idx, (alias, path))| {
                    let file_name = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .map(str::to_owned)
                        .unwrap_or_else(|| path.display().to_string());
                    Button::new(("lance-parquet-remove", idx))
                        .label(format!("{alias} → {file_name} ×"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.remove_parquet_table(idx, cx);
                        }))
                });
        let sql_row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_end()
            .gap(px(Theme::scaled(8.0)))
            .child(div().flex_1().min_w(px(Theme::scaled(320.0))).child(
                super::super::view_support::field(
                    "lance.data.sql_query_label",
                    Input::new(&self.tools.sql_input).into_any_element(),
                ),
            ))
            .child(beside_inputs(if running {
                crate::lance::view_support::query_cancel_button("lance-sql-cancel").on_click(
                    cx.listener(|this, _, _, cx| {
                        this.tools.sql_operation.cancel();
                        cx.notify();
                    }),
                )
            } else {
                Button::new("lance-sql-run")
                    .primary()
                    .label(crate::localization::text("lance.data.sql_run_button"))
                    .disabled(self.tools.sql_query.trim().is_empty())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.run_lance_sql_with_external_tables(cx);
                    }))
            }))
            .child(beside_inputs(
                crate::lance::view_support::panel_close_button("lance-sql-close").on_click(
                    cx.listener(|this, _, _, cx| {
                        this.tools.sql_panel_open = false;
                        cx.notify();
                    }),
                ),
            ));
        let parquet_row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_end()
            .gap(px(Theme::scaled(8.0)))
            .child(super::super::view_support::field(
                "lance.data.parquet_alias_label",
                Input::new(&self.tools.parquet_alias_input)
                    .w(px(Theme::scaled(140.0)))
                    .into_any_element(),
            ))
            .child(super::super::view_support::field(
                "lance.data.parquet_path_label",
                Input::new(&self.tools.parquet_path_input)
                    .w(px(Theme::scaled(280.0)))
                    .into_any_element(),
            ))
            .child(beside_inputs(
                Button::new("lance-parquet-attach")
                    .label(crate::localization::text(
                        "lance.data.parquet_attach_button",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.attach_parquet_table(cx);
                    })),
            ));
        let udf_row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(Theme::scaled(6.0)))
            .child(super::super::view_support::note(crate::localization::text(
                "lance.data.vector_udfs_label",
            )))
            .children(udf_pills);
        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(Theme::scaled(6.0)))
                .px(px(Theme::scaled(12.0)))
                .py(px(Theme::scaled(8.0)))
                .border_b_1()
                .border_color(Theme::border())
                .child(sql_row)
                .child(udf_row)
                .child(parquet_row)
                .when(!self.tools.parquet_tables.is_empty(), |col| {
                    col.child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap(px(Theme::scaled(6.0)))
                            .children(parquet_chips),
                    )
                })
                .children(
                    self.tools
                        .sql_summary
                        .as_ref()
                        .map(|summary| super::super::view_support::note(summary.clone())),
                )
                .children(
                    self.tools
                        .sql_error
                        .as_ref()
                        .map(|error| super::super::view_support::error_text(error.display_text())),
                )
                .children(self.tools.sql_grid.as_ref().map(|grid| {
                    div()
                        .h(px(Theme::scaled(200.0)))
                        .w_full()
                        .child(grid.clone())
                }))
                .into_any_element(),
        )
    }

    /// Find in page (and/or the Lance SQL & Parquet Joins bar), on its own row
    /// under the toolbar once opened from More.
    pub(super) fn render_find_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let no_query = self.tools.find_query.trim().is_empty();
        let find_bar = (self.tools.find_open || !no_query).then(|| {
            div()
                .flex()
                .flex_row()
                .items_end()
                .gap(px(Theme::scaled(8.0)))
                .px(px(Theme::scaled(12.0)))
                .pb(px(Theme::scaled(6.0)))
                .child(
                    div()
                        .w(px(Theme::scaled(240.0)))
                        .child(super::super::view_support::field(
                            "lance.data.find_label",
                            Input::new(&self.tools.find_input).into_any_element(),
                        )),
                )
                .child(beside_inputs(
                    Button::new("lance-find-previous")
                        .disabled_why(reason(no_query, "lance.disabled_reason.find_empty"))
                        .label(crate::localization::text("lance.data.find_previous_button"))
                        .on_click(cx.listener(|this, _, _, cx| this.step_find(false, cx))),
                ))
                .child(beside_inputs(
                    Button::new("lance-find-next")
                        .disabled_why(reason(no_query, "lance.disabled_reason.find_empty"))
                        .label(crate::localization::text("lance.data.find_next_button"))
                        .on_click(cx.listener(|this, _, _, cx| this.step_find(true, cx))),
                ))
                .child(beside_inputs(
                    crate::lance::view_support::panel_close_button("lance-find-close")
                        .on_click(cx.listener(|this, _, window, cx| this.close_find(window, cx))),
                ))
                .child(
                    div()
                        .pb(px(Theme::scaled(8.0)))
                        .whitespace_nowrap()
                        .children(
                            self.find_count_text(cx)
                                .map(super::super::view_support::note),
                        ),
                )
                .into_any_element()
        });
        let sql_bar = self.render_sql_joins_bar(cx);
        if find_bar.is_none() && sql_bar.is_none() {
            return None;
        }
        Some(
            div()
                .flex()
                .flex_col()
                .children(find_bar)
                .children(sql_bar)
                .into_any_element(),
        )
    }

    /// Why "Load vectors for selected row" cannot run, or `None` when it
    /// can. Only asked while the page has deferred vector columns.
    pub(super) fn load_vectors_blocker(&self) -> Option<&'static str> {
        if self.vector_operation.is_active() {
            Some("lance.data.load_vectors_running")
        } else if self.focused_page_row().is_none() {
            Some("lance.data.load_vectors_needs_row")
        } else {
            None
        }
    }

    /// The Data toolbar's More menu: find on this page, the less frequent
    /// actions (explain, export, open in SQL, load vectors) and the result
    /// cache settings, so the toolbar itself keeps to filter, order and
    /// paging on one row.
    pub(super) fn render_data_more_menu(&self, cx: &mut Context<Self>) -> AnyElement {
        let this = cx.entity();
        let explain = self.explain_availability(LanceSection::Data);
        let branch = self.is_branch_checkout();
        let load_vectors = (!self.page.lazy.is_empty()).then(|| self.load_vectors_blocker());
        let connection_enabled = self.connection_cache_enabled();
        let retention = self.tools.cache.retention();
        let cache_empty = self.tools.cache.len() == 0;
        let find_open = self.tools.find_open;
        let sql_panel_open = self.tools.sql_panel_open;
        Button::new("lance-data-more")
            .icon(crate::icons::chevron_down())
            .label(crate::localization::text("lance.data.more_button"))
            .dropdown_menu(move |menu, _window, cx| {
                let cache_status = this.read(cx).cache_status_text();
                let item = |key: &str| PopupMenuItem::new(crate::localization::text(key));
                let on = |action: fn(&mut LanceTableView, &mut Context<LanceTableView>)| {
                    let this = this.clone();
                    move |_: &gpui::ClickEvent, _: &mut Window, app: &mut App| {
                        this.update(app, action);
                    }
                };
                let find = {
                    let this = this.clone();
                    move |_: &gpui::ClickEvent, window: &mut Window, app: &mut App| {
                        this.update(app, |view, cx| {
                            if find_open {
                                view.close_find(window, cx);
                            } else {
                                view.open_find(window, cx);
                            }
                        });
                    }
                };
                let mut menu = menu
                    .item(
                        item("lance.data.find_menu_item")
                            .checked(find_open)
                            .on_click(find),
                    )
                    .item(
                        item("lance.data.sql_joins_menu_item")
                            .checked(sql_panel_open)
                            .disabled(branch)
                            .on_click(on(|view, cx| view.toggle_sql_panel(cx))),
                    )
                    .separator()
                    .item(
                        item(EXPLAIN_PLAN_KEY)
                            .disabled(explain.busy || !explain.has_target)
                            .on_click(on(|view, cx| {
                                view.request_explain(LanceSection::Data, false, cx)
                            })),
                    );
                if explain.analyze_offered {
                    menu = menu.item(item(EXPLAIN_ANALYZE_KEY).disabled(explain.busy).on_click(
                        on(|view, cx| view.request_explain(LanceSection::Data, true, cx)),
                    ));
                }
                menu = menu
                    .separator()
                    .item(
                        item("lance.data.export_rows_button")
                            .disabled(branch)
                            .on_click(on(|view, cx| view.export_data_rows(cx))),
                    )
                    .item(
                        item("lance.sql.open_editor_button")
                            .disabled(branch)
                            .on_click(on(|view, cx| {
                                let sql = view.editor_sql();
                                cx.emit(LanceTableEvent::OpenSql(sql));
                            })),
                    );
                if let Some(blocker) = load_vectors {
                    // A disabled menu item cannot show a tooltip, so its
                    // label carries the reason instead.
                    menu = menu.item(
                        item(blocker.unwrap_or("lance.data.load_vectors_button"))
                            .disabled(blocker.is_some())
                            .on_click(on(|view, cx| view.load_row_vectors(cx))),
                    );
                }
                menu = menu.separator().label(crate::localization::text(
                    "lance.data.cache_retention_label",
                ));
                for choice in CacheRetention::ALL {
                    let this = this.clone();
                    menu = menu.item(
                        item(choice.label_key())
                            .checked(choice == retention)
                            .disabled(!connection_enabled)
                            .on_click(move |_, _, app| {
                                this.update(app, |view, cx| {
                                    view.tools.cache.set_retention(choice);
                                    cx.notify();
                                });
                            }),
                    );
                }
                menu.item(
                    item(if connection_enabled {
                        "lance.data.cache_disable_connection_button"
                    } else {
                        "lance.data.cache_enable_connection_button"
                    })
                    .on_click(on(|view, cx| view.toggle_connection_cache(cx))),
                )
                .item(
                    item("lance.data.cache_clear_button")
                        .disabled(cache_empty)
                        .on_click(on(|view, cx| view.clear_result_cache(cx))),
                )
                .label(cache_status.clone())
            })
            .into_any_element()
    }

    /// The column summary (or its progress/error) and the last notice.
    pub(super) fn render_data_notes(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let mut lines: Vec<AnyElement> = Vec::new();
        if let Some(notice) = &self.tools.notice {
            lines.push(super::super::view_support::note(notice.text()));
        }
        if self.tools.summary_operation.is_active() {
            lines.push(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(Theme::scaled(8.0)))
                    .child(super::super::view_support::note_text(
                        "lance.data.summary_running",
                    ))
                    .child(
                        Button::new("lance-summary-cancel")
                            .small_whole()
                            .label(crate::localization::text(
                                "lance.data.summary_cancel_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                if this.tools.summary_operation.cancel() {
                                    cx.notify();
                                }
                            })),
                    )
                    .into_any_element(),
            );
        } else if let Some(error) = &self.tools.summary_error {
            lines.push(super::super::view_support::error_text(
                crate::localization::format(
                    "lance.data.summary_failed",
                    &[("error", &error.display_text())],
                ),
            ));
        } else if let Some(summary) = &self.tools.summary {
            lines.push(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(Theme::scaled(8.0)))
                    .child(super::super::view_support::note(summary_text(summary)))
                    .child(
                        Button::new("lance-summary-close")
                            .small_whole()
                            .label(crate::localization::text("lance.data.summary_close_button"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.tools.summary = None;
                                cx.notify();
                            })),
                    )
                    .into_any_element(),
            );
        }
        (!lines.is_empty()).then(|| {
            div()
                .flex()
                .flex_col()
                .px(px(Theme::scaled(12.0)))
                .children(lines)
                .into_any_element()
        })
    }
}

/// `"col" IS [NOT] NULL`, added to the current filter.
pub(super) fn null_filter(current: Option<&str>, column: &str, is_null: bool) -> String {
    let predicate = format!(
        "{} IS {}NULL",
        crate::lance::backend::quote_identifier(column),
        if is_null { "" } else { "NOT " }
    );
    match current {
        Some(current) => format!("({current}) AND {predicate}"),
        None => predicate,
    }
}

/// One line: the scope label, then each statistic or "not available".
pub(super) fn summary_text(summary: &ColumnSummary) -> String {
    let unavailable = || crate::localization::text("lance.data.summary_not_available");
    let scope = match summary.scope {
        SummaryScope::CurrentPage => crate::localization::format(
            "lance.data.summary_scope_page",
            &[
                ("column_name", &summary.column),
                ("version", &summary.version.to_string()),
            ],
        ),
        SummaryScope::FilteredTable => crate::localization::format(
            "lance.data.summary_scope_table",
            &[
                ("column_name", &summary.column),
                ("version", &summary.version.to_string()),
            ],
        ),
    };
    let distinct = match &summary.distinct {
        Some(DistinctCount::Exact(count)) => crate::localization::count(count),
        Some(DistinctCount::MoreThan(count)) => crate::localization::format(
            "lance.data.summary_more_than",
            &[("count", &crate::localization::count(count))],
        ),
        None => unavailable(),
    };
    let value = |value: &Option<String>| value.clone().unwrap_or_else(unavailable);
    crate::localization::format(
        "lance.data.summary_line",
        &[
            ("scope", &scope),
            ("rows", &crate::localization::count(summary.rows)),
            ("nulls", &crate::localization::count(summary.nulls)),
            ("distinct", &distinct),
            ("min", &value(&summary.min)),
            ("max", &value(&summary.max)),
            ("sum", &value(&summary.sum)),
            ("average", &value(&summary.average)),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn null_filters_extend_the_current_filter() {
        assert_eq!(null_filter(None, "text", true), "\"text\" IS NULL");
        assert_eq!(
            null_filter(Some("id > 3"), "a\"b", false),
            "(id > 3) AND \"a\"\"b\" IS NOT NULL"
        );
    }

    #[test]
    fn summaries_name_their_scope_and_never_show_missing_values_as_zero() {
        let summary = ColumnSummary {
            column: "price".into(),
            scope: SummaryScope::FilteredTable,
            version: 7,
            rows: 10,
            nulls: 2,
            distinct: Some(DistinctCount::MoreThan(10_000)),
            min: Some("1".into()),
            max: Some("9".into()),
            sum: None,
            average: None,
        };
        let text = summary_text(&summary);
        let scope = crate::localization::format(
            "lance.data.summary_scope_table",
            &[
                ("column_name", &"price".to_string()),
                ("version", &"7".to_string()),
            ],
        );
        assert!(text.contains(&scope), "{text}");
        assert!(text.contains(&crate::localization::text(
            "lance.data.summary_not_available"
        )));
        let page = ColumnSummary {
            scope: SummaryScope::CurrentPage,
            ..summary
        };
        assert_ne!(summary_text(&page), text);
    }
}
