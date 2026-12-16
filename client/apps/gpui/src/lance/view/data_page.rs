//! The paged Data grid: one window of rows per request with an explicit
//! ordering key (or an "unstable order" label), a pushed-down filter, page
//! navigation, on-demand vector loading and the SQL editor hand-off.

use super::paging::{PageScope, PageStability, VectorReadRefusal};
use super::*;
use crate::lance::view_support::beside_inputs;
use crate::lance::view_support::{DisabledWhy as _, reason};

impl LanceTableView {
    pub(super) fn page_subscriptions(
        filter_input: &Entity<InputState>,
        order_select: &Entity<SelectState<Vec<String>>>,
        page_size_select: &Entity<SelectState<Vec<String>>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Subscription> {
        vec![
            cx.subscribe_in(
                filter_input,
                window,
                |this, input, event: &InputEvent, _window, cx| {
                    if let InputEvent::PressEnter { .. } = event {
                        let value = input.read(cx).value().to_string();
                        this.apply_filter(&value, cx);
                    }
                },
            ),
            cx.subscribe_in(
                order_select,
                window,
                |this, select, event: &SelectEvent<Vec<String>>, _window, cx| {
                    let SelectEvent::Confirm(Some(_)) = event else {
                        return;
                    };
                    if this.syncing_selects {
                        return;
                    }
                    let Some(index) = select.read(cx).selected_index(cx).map(|index| index.row)
                    else {
                        return;
                    };
                    // Row 0 is "engine order"; the rest are sortable columns.
                    let column = index
                        .checked_sub(1)
                        .and_then(|index| this.page.sortable.get(index).cloned());
                    let descending = this
                        .page
                        .order
                        .as_ref()
                        .is_some_and(|order| order.descending);
                    if this.page.set_order(column.as_deref(), descending) {
                        this.navigate_data(cx);
                    }
                },
            ),
            cx.subscribe_in(
                page_size_select,
                window,
                |this, select, event: &SelectEvent<Vec<String>>, _window, cx| {
                    let SelectEvent::Confirm(Some(_)) = event else {
                        return;
                    };
                    if this.syncing_selects {
                        return;
                    }
                    let size = select
                        .read(cx)
                        .selected_index(cx)
                        .and_then(|index| paging::PAGE_SIZES.get(index.row).copied());
                    if let Some(size) = size
                        && this.page.set_page_size(size)
                    {
                        this.navigate_data(cx);
                    }
                },
            ),
        ]
    }

    pub(super) fn sync_page_selects(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.page_selects_dirty {
            return;
        }
        self.syncing_selects = true;
        let mut items = vec![crate::localization::text("lance.data.order_engine")];
        items.extend(self.page.sortable.iter().cloned());
        let selected = match &self.page.order {
            Some(order) => self
                .page
                .sortable
                .iter()
                .position(|column| column == &order.column)
                .map(|index| index + 1),
            None => Some(0),
        };
        self.order_select.update(cx, |select, cx| {
            select.set_items(items, window, cx);
            select.set_selected_index(selected.map(IndexPath::new), window, cx);
        });
        let size_index = paging::PAGE_SIZES
            .iter()
            .position(|size| *size == self.page.page_size);
        self.page_size_select.update(cx, |select, cx| {
            select.set_selected_index(size_index.map(IndexPath::new), window, cx);
        });
        self.syncing_selects = false;
        self.page_selects_dirty = false;
    }

    /// Re-reads the page's columns from a freshly loaded schema; the ID role
    /// (user override first, then the inferred ID column) is the default key.
    pub(super) fn configure_page(&mut self, metadata: &SchemaMetadata) {
        let roles = roles::ResolvedRoles::resolve(&self.role_overrides, metadata);
        self.page.configure(metadata, roles.id.column());
        self.page_selects_dirty = true;
    }

    /// Fetches the current page from the table (never from the result
    /// cache) and caches it; see [`Self::navigate_data`] for cached reads.
    pub(super) fn load_data(&mut self, cx: &mut Context<Self>) {
        let Some((generation, cancellation)) = self.scan_operation.begin() else {
            return;
        };
        self.vector_operation.invalidate();
        self.data_error = None;
        self.vector_error = None;
        let request = self.page.request(&self.table, self.version);
        self.tools.pending_request = Some(request.clone());
        self.spawn_request(
            generation,
            cancellation,
            move |backend, cancellation| async move { backend.page(request, cancellation).await },
            |this, cx, generation, result| this.apply_page(generation, result, cx),
            cx,
        );
        cx.notify();
    }

    pub(super) fn apply_page(
        &mut self,
        generation: u64,
        result: BackendResult<PageRows>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(page) => {
                if !self.scan_operation.succeed(generation) {
                    return;
                }
                #[cfg(test)]
                self.successful_scan_versions
                    .push(page.table.resolved_version);
                let data = Arc::new(self.page.accept(page.table));
                let request = self.tools.pending_request.take();
                self.remember_page(request, &data);
                self.forget_page_summary();
                self.data_grid = self.build_data_grid(&data, cx);
                self.data = Some(data);
                self.data_elapsed_ms = Some(page.elapsed_ms);
                self.loaded_vector_rows.clear();
                self.data_error = None;
                self.search_lab_dirty = true;
                self.reset_inspector_focus();
            }
            Err(error) => {
                let kind = error.kind;
                if !self.scan_operation.fail(generation, kind) {
                    return;
                }
                self.data_error = (kind != LanceErrorKind::Cancelled).then_some(error);
            }
        }
        cx.notify();
    }

    fn apply_filter(&mut self, value: &str, cx: &mut Context<Self>) {
        if self.page.set_filter(value) {
            self.navigate_data(cx);
        }
    }

    fn change_page(&mut self, moved: bool, cx: &mut Context<Self>) {
        if moved {
            self.navigate_data(cx);
        }
    }

    fn toggle_order_direction(&mut self, cx: &mut Context<Self>) {
        let Some(order) = self.page.order.clone() else {
            return;
        };
        if self.page.set_order(Some(&order.column), !order.descending) {
            self.navigate_data(cx);
        }
    }

    /// The row the inspector is focused on, as an index into the page.
    pub(super) fn focused_page_row(&self) -> Option<usize> {
        (self.section == LanceSection::Data)
            .then_some(self.last_focus?)
            .map(|focus| focus.source_row)
    }

    /// Loads the vector components of the focused row only; every other
    /// row keeps its placeholder.
    pub(super) fn load_row_vectors(&mut self, cx: &mut Context<Self>) {
        let Some(row) = self.focused_page_row() else {
            return;
        };
        let Some(rows) = self.data.as_ref() else {
            return;
        };
        let request = match self.page.vector_request(&self.table, rows, row) {
            Ok(request) => request,
            Err(VectorReadRefusal::NotAvailable) => return,
            Err(VectorReadRefusal::UnstableOrder) => {
                self.vector_error = Some(BackendError::deferred(
                    LanceErrorKind::Unsupported,
                    crate::localization::deferred_text("lance.data.vector_reread_unstable"),
                ));
                cx.notify();
                return;
            }
        };
        let Some((generation, cancellation)) = self.vector_operation.begin() else {
            return;
        };
        self.vector_error = None;
        self.spawn_request(
            generation,
            cancellation,
            move |backend, cancellation| async move {
                backend.full_row(request, cancellation).await
            },
            move |this, cx, generation, result| this.apply_row_vectors(generation, row, result, cx),
            cx,
        );
        cx.notify();
    }

    fn apply_row_vectors(
        &mut self,
        generation: u64,
        row: usize,
        result: BackendResult<Vec<CellValue>>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(values) => {
                if !self.vector_operation.succeed(generation) {
                    return;
                }
                let Some(data) = self.data.take() else {
                    return;
                };
                let mut data = Arc::unwrap_or_clone(data);
                self.page.fill_vectors(&mut data, row, values);
                if !self.loaded_vector_rows.contains(&row) {
                    self.loaded_vector_rows.push(row);
                }
                let data = Arc::new(data);
                self.data_grid = self.build_data_grid(&data, cx);
                self.data = Some(data);
                self.reset_inspector_focus();
            }
            Err(error) => {
                let kind = error.kind;
                if !self.vector_operation.fail(generation, kind) {
                    return;
                }
                self.vector_error = (kind != LanceErrorKind::Cancelled).then_some(error);
            }
        }
        cx.notify();
    }

    /// The SQL the editor hand-off starts from: the page's own filter and
    /// order over the table under its real name.
    pub(super) fn editor_sql(&self) -> String {
        let mut sql = format!(
            "-- {}\nSELECT *\nFROM {}",
            crate::localization::format("lance.sql.editor_header", &[("table_name", &self.table)],),
            super::super::backend::quote_identifier(&self.table)
        );
        if let Some(filter) = &self.page.filter {
            sql.push_str(&format!("\nWHERE {filter}"));
        }
        if let Some(order) = &self.page.order {
            sql.push_str(&format!(
                "\nORDER BY {} {}",
                super::super::backend::quote_identifier(&order.column),
                if order.descending { "DESC" } else { "ASC" }
            ));
        }
        sql.push_str(&format!("\nLIMIT {}", self.page.page_size));
        sql
    }

    pub(super) fn page_summary(&self) -> String {
        let shown = self.data.as_ref().map_or(0, |data| data.rows.len());
        let range = match self.page.row_range(shown) {
            Some((first, last)) => crate::localization::format(
                "lance.data.row_range",
                &[("first", &first.to_string()), ("last", &last.to_string())],
            ),
            None => crate::localization::text("lance.data.no_rows_on_page"),
        };
        let scope = match self.page.scope() {
            PageScope::WholeTable => match self.overview.as_ref().map(|data| &data.overview.rows) {
                Some(sqlly_lance::RowCount::Exact(total)) => crate::localization::format(
                    "lance.data.scope_whole_exact",
                    &[("total", &crate::localization::count(total))],
                ),
                _ => crate::localization::text("lance.data.scope_whole_uncounted"),
            },
            PageScope::Filtered => crate::localization::text("lance.data.scope_filtered"),
        };
        let order = match self.page.stability() {
            PageStability::Ordered { column, descending } => crate::localization::format(
                if descending {
                    "lance.data.stable_order_desc"
                } else {
                    "lance.data.stable_order_asc"
                },
                &[("column_name", &column)],
            ),
            PageStability::Unstable => crate::localization::text("lance.data.unstable_order"),
        };
        let mut parts = vec![range, scope, order];
        if let Some(data) = &self.data {
            parts.push(resolved_version_text(Some(data.resolved_version)));
        }
        parts.extend(self.cache_origin_text());
        if let Some(elapsed) = self.data_elapsed_ms {
            parts.push(crate::localization::format(
                "lance.data.elapsed",
                &[("milliseconds", &elapsed.to_string())],
            ));
        }
        parts.join(" · ")
    }

    fn render_page_toolbar(&self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.scan_operation.is_active();
        let can_previous = !busy && self.page.page_index > 0;
        let can_next = !busy && self.page.has_next;
        let direction_key = if self
            .page
            .order
            .as_ref()
            .is_some_and(|order| order.descending)
        {
            "lance.data.order_descending_button"
        } else {
            "lance.data.order_ascending_button"
        };
        // One row that never wraps: filter, order, paging and More (find,
        // explain, export, cache). The filter takes the slack and gives it
        // back first on a narrow window.
        div()
            .flex()
            .flex_row()
            .items_end()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(6.0)))
            .child(
                div()
                    .flex_1()
                    .min_w(px(Theme::scaled(240.0)))
                    .max_w(px(Theme::scaled(520.0)))
                    .child(super::super::view_support::field(
                        "lance.data.filter_label",
                        Input::new(&self.filter_input).into_any_element(),
                    )),
            )
            .child(div().flex_shrink_0().w(px(Theme::scaled(180.0))).child(
                super::super::view_support::field(
                    "lance.data.order_label",
                    Select::new(&self.order_select).into_any_element(),
                ),
            ))
            .child(beside_inputs(
                Button::new("lance-page-direction")
                    .disabled_why(reason(busy, "lance.disabled_reason.busy").or_else(|| {
                        reason(
                            self.page.order.is_none(),
                            "lance.disabled_reason.page_order",
                        )
                    }))
                    .label(crate::localization::text(direction_key))
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_order_direction(cx))),
            ))
            .child(div().flex_shrink_0().w(px(Theme::scaled(90.0))).child(
                super::super::view_support::field(
                    "lance.data.page_size_label",
                    Select::new(&self.page_size_select).into_any_element(),
                ),
            ))
            .child(beside_inputs(
                Button::new("lance-page-first")
                    .disabled_why(
                        reason(busy, "lance.disabled_reason.busy")
                            .or_else(|| reason(!can_previous, "lance.disabled_reason.first_page")),
                    )
                    .label(crate::localization::text("lance.data.first_page_button"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        let moved = this.page.first();
                        this.change_page(moved, cx);
                    })),
            ))
            .child(beside_inputs(
                Button::new("lance-page-previous")
                    .disabled_why(
                        reason(busy, "lance.disabled_reason.busy")
                            .or_else(|| reason(!can_previous, "lance.disabled_reason.first_page")),
                    )
                    .label(crate::localization::text("lance.data.previous_page_button"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        let moved = this.page.previous();
                        this.change_page(moved, cx);
                    })),
            ))
            .child(beside_inputs(
                Button::new("lance-page-next")
                    .disabled_why(
                        reason(busy, "lance.disabled_reason.busy")
                            .or_else(|| reason(!can_next, "lance.disabled_reason.last_page")),
                    )
                    .label(crate::localization::text("lance.data.next_page_button"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        let moved = this.page.next();
                        this.change_page(moved, cx);
                    })),
            ))
            .child(div().flex_1())
            .child(beside_inputs(self.render_data_more_menu(cx)))
            .into_any_element()
    }

    pub(super) fn render_data(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let summary = div()
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(2.0)))
            .text_size(px(Theme::font_size_ratio(0.85)))
            .text_color(Theme::text_dim())
            .child(self.page_summary())
            .into_any_element();
        let vector_status = if let Some(error) = &self.vector_error {
            Some(super::super::view_support::error_text(
                crate::localization::format(
                    "lance.data.vector_load_failed",
                    &[("error", &error.display_text())],
                ),
            ))
        } else if self.vector_operation.is_active() {
            Some(super::super::view_support::note_text(
                "lance.data.vector_loading",
            ))
        } else if !self.page.lazy.is_empty() {
            // Kept after a row's vectors load (other rows stay deferred), so
            // the grid does not jump up when the line would disappear.
            Some(super::super::view_support::note_text(
                "lance.data.vectors_deferred_note",
            ))
        } else {
            None
        }
        .map(|element| div().px(px(Theme::scaled(12.0))).child(element));
        let body = if let Some(error) = &self.data_error {
            self.render_error(error, cx)
        } else if let Some(data) = &self.data {
            if data.rows.is_empty() {
                self.render_empty(match self.page.scope() {
                    PageScope::Filtered => "lance.data.no_matching_rows",
                    PageScope::WholeTable => "lance.table.no_rows",
                })
            } else {
                self.render_grid_with_inspector(cx)
            }
        } else {
            self.render_operation(LanceSection::Data, cx)
        };
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(self.render_page_toolbar(cx))
            .children(self.render_find_bar(cx))
            .children(self.render_explain_panel(LanceSection::Data, cx))
            .child(summary)
            .children(self.render_data_notes(cx))
            .children(vector_status)
            .child(self.render_inline_operation(LanceSection::Data, cx))
            .child(body)
            .into_any_element()
    }
}
