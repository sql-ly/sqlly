//! Kusto tabs: the app side of the KQL productivity pack (grid → query
//! stages, run errors with fixes, and the query toolbar's time range chip).
//! The text work is in `crate::kql_productivity` and the editor's KQL code.

use super::*;
use crate::editor::kql::{KqlTimeChip, KqlTimeChoice};
use crate::kql_custom_range_dialog::{KqlCustomRangeDialog, KqlCustomRangeEvent};
use sqlly_lang::kql::format::TimeRange;

/// The chip's preset ranges, in menu order, with their menu labels.
fn presets() -> [(TimeRange, String); 5] {
    use crate::localization::text;
    [
        (
            TimeRange::Last15Minutes,
            text("kql_pack.time_range.menu_last_15_minutes").to_string(),
        ),
        (
            TimeRange::LastHour,
            text("kql_pack.time_range.menu_last_hour").to_string(),
        ),
        (
            TimeRange::Last24Hours,
            text("kql_pack.time_range.menu_last_24_hours").to_string(),
        ),
        (
            TimeRange::Last7Days,
            text("kql_pack.time_range.menu_last_7_days").to_string(),
        ),
        (
            TimeRange::Last30Days,
            text("kql_pack.time_range.menu_last_30_days").to_string(),
        ),
    ]
}

/// The chip's own label for the range the query has.
fn chip_label(range: Option<&TimeRange>) -> String {
    use crate::localization::text;
    match range {
        None => text("kql_pack.time_range.chip_none"),
        Some(TimeRange::Last15Minutes) => text("kql_pack.time_range.chip_last_15_minutes"),
        Some(TimeRange::LastHour) => text("kql_pack.time_range.chip_last_hour"),
        Some(TimeRange::Last24Hours) => text("kql_pack.time_range.chip_last_24_hours"),
        Some(TimeRange::Last7Days) => text("kql_pack.time_range.chip_last_7_days"),
        Some(TimeRange::Last30Days) => text("kql_pack.time_range.chip_last_30_days"),
        Some(TimeRange::Custom { .. }) => text("kql_pack.time_range.chip_custom"),
    }
    .to_string()
}

/// Where a generated stage goes: the end of the statement the results came
/// from while the buffer still is what it was then, else the caret. The
/// run's span is byte offsets taken at run time, so it is only trusted
/// while the editor still holds the run's result source (dropped by any
/// edit) or the anchor a previous stage left on the current revision. After
/// any other edit those offsets may sit in a different statement.
fn kql_stage_anchor(
    editor: &crate::editor::SqlEditor,
    last_executed_span: Option<(usize, usize)>,
) -> usize {
    let len = editor.text().len();
    if editor.result_source().is_some()
        && let Some((_, end)) = last_executed_span
    {
        return end.min(len);
    }
    editor
        .kql_stage_anchor()
        .unwrap_or_else(|| editor.cursor().min(len))
}

impl AppView {
    /// A saved snapshot has no query to add a stage to.
    fn report_snapshot_read_only(&mut self, cx: &mut Context<Self>) {
        self.set_status(
            StatusLevel::Info,
            crate::localization::text("kql_pack.grid.snapshot_read_only"),
        );
        cx.notify();
    }
}

impl AppView {
    /// A grid action could not write its stage: say why in the status bar
    /// instead of doing nothing.
    pub(super) fn report_kql_stage_refusal(
        &mut self,
        refusal: crate::kql_productivity::GridStageRefusal,
        cx: &mut Context<Self>,
    ) {
        use crate::kql_productivity::GridStageRefusal;
        let key = match refusal {
            GridStageRefusal::TooLong => "kql_pack.grid.value_too_long",
            GridStageRefusal::NoLiteral => "kql_pack.grid.no_literal",
            GridStageRefusal::DatatableTooLong => "kql_editor.datatable.too_long",
            GridStageRefusal::DatatableBytes => "kql_editor.datatable.has_bytes",
        };
        self.set_status(StatusLevel::Info, crate::localization::text(key));
        cx.notify();
    }

    /// The explorer's Insert into Query on a Kusto table or function: its
    /// name at the caret, qualified when the tab runs somewhere else, or an
    /// empty `datatable` with its columns. Never runs.
    pub(super) fn insert_kql_reference(
        &mut self,
        context: &crate::schema_tree::ExplorerActionContext,
        as_datatable: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(name) = context.name.as_deref().filter(|n| !n.is_empty()) else {
            return;
        };
        let Some(tab) = self.tabs.get(self.active_tab) else {
            return;
        };
        if tab.snapshot_only {
            self.report_snapshot_read_only(cx);
            return;
        }
        let editor = tab.editor.clone();
        if !editor.read(cx).database_type().is_kql() {
            self.set_status(
                StatusLevel::Info,
                crate::localization::text("kql_editor.insert.no_kusto_tab"),
            );
            cx.notify();
            return;
        }
        let text = if as_datatable {
            let columns: Vec<sqlly_intel::kql::KqlColumn> = context
                .columns
                .iter()
                .map(|c| {
                    sqlly_intel::kql::KqlColumn::new(
                        c.name.as_str(),
                        sqlly_intel::kql::KqlType::parse(&c.data_type),
                    )
                })
                .collect();
            crate::kql_productivity::datatable::empty_datatable(&columns)
        } else {
            let here = self.active_profile.as_ref();
            let target = self.resolve_explorer_target(
                context.server_id.as_ref(),
                context.database.as_deref(),
                cx,
            );
            let same_cluster = match (here, &target) {
                (Some(here), Some(target)) => here.server == target.server,
                _ => true,
            };
            let database = context.database.as_deref().filter(|d| {
                !d.is_empty()
                    && (!same_cluster || here.and_then(|p| p.database.as_deref()) != Some(*d))
            });
            let cluster = target
                .as_ref()
                .filter(|_| !same_cluster)
                .map(|t| t.server.as_str());
            Some(crate::kql_productivity::entity_reference(
                name,
                match context.kind {
                    crate::schema_tree::NodeKind::Function { .. } => {
                        sqlly_intel::kql::KqlEntityKind::Function
                    }
                    crate::schema_tree::NodeKind::ExternalTable { .. } => {
                        sqlly_intel::kql::KqlEntityKind::ExternalTable
                    }
                    _ => sqlly_intel::kql::KqlEntityKind::Table,
                },
                cluster,
                database,
            ))
        };
        let Some(text) = text else {
            self.set_status(
                StatusLevel::Info,
                crate::localization::format(
                    "kql_editor.insert.columns_not_loaded",
                    &[("name", name)],
                ),
            );
            cx.notify();
            return;
        };
        editor.update(cx, |e, cx| {
            e.insert(&text, cx);
            e.request_focus(cx);
        });
    }

    /// The JSON explorer's "Insert at cursor". A generated stage (`| …`) on
    /// a Kusto tab is appended to the statement the results came from, the
    /// way a grid stage is, so it never lands in the middle of a token; any
    /// other text goes in at the caret. A read-only snapshot tab is left
    /// alone.
    pub(super) fn insert_explorer_text(
        &mut self,
        results: &Entity<ResultsView>,
        text: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(tab_idx) = self.tabs.iter().position(|tab| &tab.results == results) else {
            return;
        };
        let tab = &self.tabs[tab_idx];
        if tab.snapshot_only {
            self.report_snapshot_read_only(cx);
            return;
        }
        let editor = tab.editor.clone();
        // Generated text is one stage or several, each on its own line and
        // starting with `|` (an `mv-expand` then a `where`); the first `|`
        // is the one `append_stage` writes.
        let stage = text
            .strip_prefix('|')
            .map(str::trim_start)
            .filter(|_| editor.read(cx).database_type().is_kql());
        if let Some(stage) = stage {
            self.apply_kql_grid_stage(results, stage, cx);
        } else {
            editor.update(cx, |e, cx| {
                let text = pipe_stage_on_own_line(e.text(), e.cursor(), text);
                e.insert(&text, cx);
            });
        }
        editor.update(cx, |e, cx| e.request_focus(cx));
    }

    /// Append a grid → query stage to the statement that produced the
    /// results of `results` (the last run's span while the buffer is
    /// unchanged since; the caret's statement otherwise), as one undoable
    /// edit. Never runs.
    pub(super) fn apply_kql_grid_stage(
        &mut self,
        results: &Entity<ResultsView>,
        stage: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(tab_idx) = self.tabs.iter().position(|tab| &tab.results == results) else {
            return;
        };
        let tab = &self.tabs[tab_idx];
        if tab.snapshot_only {
            self.report_snapshot_read_only(cx);
            return;
        }
        let editor = tab.editor.clone();
        let buffer = editor.read(cx).text().to_string();
        // The end of the run's span sits in (or just after) the statement
        // whose rows came back last.
        let anchor = kql_stage_anchor(editor.read(cx), tab.last_executed_span);
        let Some(applied) = crate::kql_productivity::append_stage(&buffer, anchor, stage) else {
            self.set_status(
                StatusLevel::Info,
                crate::localization::text("kql_pack.grid.no_statement"),
            );
            cx.notify();
            return;
        };
        if let Some(tab) = self.tabs.get_mut(tab_idx) {
            tab.last_executed_span = Some(applied.span);
            tab.dirty = true;
        }
        results.update(cx, |rv, cx| rv.mark_query_changed(cx));
        editor.update(cx, |e, cx| {
            e.replace_document(applied.text, cx);
            e.go_to_offset(applied.caret, cx);
            // The next stage chains from this statement until another edit.
            e.set_kql_stage_anchor(applied.span.1);
        });
        self.schedule_session_autosave(cx);
        let message = match &applied.before_limit {
            Some(operator) => crate::localization::format(
                "kql_pack.grid.stage_added_before_limit",
                &[("operator", operator.as_str())],
            ),
            None => crate::localization::text("kql_pack.grid.stage_added"),
        };
        self.set_status(StatusLevel::Success, message);
        cx.notify();
    }

    /// Underline a failed Kusto run's error with its quick fixes. `run_sql`
    /// is the text the run took from the buffer at `region`.
    pub(super) fn underline_kql_error(
        &mut self,
        tab_idx: usize,
        run_sql: &str,
        region: crate::execution_error::RunRegion,
        message: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(tab) = self.tabs.get(tab_idx) else {
            return false;
        };
        let editor = tab.editor.clone();
        let results = tab.results.clone();
        let placed = editor.update(cx, |e, cx| {
            e.set_kql_run_error(run_sql, region.start, region.revision, message, cx)
        });
        let headline = crate::kql_productivity::messages_error_headline(message);
        results.update(cx, |r, cx| {
            r.set_execution_error_headline(headline, cx);
            if let Some(start) = placed {
                r.set_execution_error_offset(Some(start), cx);
            }
        });
        placed.is_some()
    }

    /// The time range chip is shown on query tabs whose editor speaks KQL.
    fn kql_time_chip_available(&self, cx: &App) -> bool {
        self.active_tab().is_some_and(|t| {
            t.editor.read(cx).database_type().is_kql() && t.ddl_view.is_none() && !t.is_notebook()
        })
    }

    /// The query toolbar's time range chip (quiet ghost button with a
    /// menu) for Kusto tabs; `None` elsewhere.
    /// `compact`: the query toolbar is too narrow for the label, so the
    /// chip shows only its icon and the range moves into the tooltip.
    pub(super) fn render_kql_time_chip(
        &self,
        this: Entity<Self>,
        compact: bool,
        cx: &App,
    ) -> Option<AnyElement> {
        if !self.kql_time_chip_available(cx) {
            return None;
        }
        let chip: Option<KqlTimeChip> = self.active_tab()?.editor.read(cx).kql_time_chip();
        let label = match chip.as_ref().and_then(|c| c.other_filter.as_deref()) {
            Some(column) => {
                crate::localization::format("kql_pack.time_range.chip_other", &[("column", column)])
                    .to_string()
            }
            None => chip_label(chip.as_ref().and_then(|c| c.range.as_ref())),
        };
        let active = chip.as_ref().is_some_and(|c| c.range.is_some());
        let tooltip = crate::localization::text("kql_pack.time_range.chip_tooltip");
        let button = Button::new("qbar-kql-time-range").ghost().xsmall();
        let button = if compact {
            button
                .icon(gpui_component::IconName::Calendar)
                .app_tooltip_text(format!("{label}\n{tooltip}"))
        } else {
            button.label(label).app_tooltip_text(tooltip)
        };
        let button = button
            .tab_stop(false)
            .disabled(chip.is_none())
            // Disabled (management command, no statement): disabled ink, so
            // it never looks like the enabled "no filter" state.
            .when(!active && chip.is_some(), |b| {
                b.text_color(Theme::text_dim())
            })
            .when(chip.is_none(), |b| b.text_color(Theme::text_disabled()))
            .dropdown_menu(move |menu, window, cx| {
                // While the menu is open the chip's own tooltip stays hidden
                // (it sat over the first item, under the pointer that opened
                // the menu). The menu is built once per opening and dropped
                // when it closes.
                crate::tooltip::menu_opened(cx);
                cx.on_release(|_, cx| crate::tooltip::menu_closed(cx))
                    .detach();
                let Some(chip) = chip.clone() else {
                    return menu;
                };
                let pick = |choice: KqlTimeChoice| {
                    let this = this.clone();
                    move |_: &gpui::ClickEvent, _: &mut Window, app: &mut App| {
                        let choice = choice.clone();
                        this.update(app, |view, cx| view.apply_kql_time_choice(choice, cx));
                    }
                };
                let mut menu = menu;
                for (range, label) in presets() {
                    let checked = chip.range.as_ref() == Some(&range);
                    menu = menu.item(
                        PopupMenuItem::new(label)
                            .checked(checked)
                            .on_click(pick(KqlTimeChoice::Range(range))),
                    );
                }
                let custom_this = this.clone();
                let current = match &chip.range {
                    Some(TimeRange::Custom { from, to }) => Some((from.clone(), to.clone())),
                    _ => None,
                };
                let column = chip.column.clone();
                menu = menu
                    .item(
                        PopupMenuItem::new(crate::localization::text(
                            "kql_pack.time_range.menu_custom",
                        ))
                        .checked(current.is_some())
                        .on_click(move |_, window, app| {
                            let current = current.clone();
                            let column = column.clone();
                            custom_this.update(app, |view, cx| {
                                view.open_kql_custom_range(current, column, window, cx)
                            });
                        }),
                    )
                    .separator()
                    .item(
                        PopupMenuItem::new(crate::localization::text(
                            "kql_pack.time_range.menu_remove",
                        ))
                        .disabled(chip.range.is_none())
                        .on_click(pick(KqlTimeChoice::Remove)),
                    )
                    .separator();
                let columns = chip.columns.clone();
                let selected = chip.column.clone();
                let column_this = this.clone();
                menu.submenu(
                    crate::localization::text("kql_pack.time_range.menu_column"),
                    window,
                    cx,
                    move |mut sub, _window, _cx| {
                        if columns.is_empty() {
                            return sub.item(
                                PopupMenuItem::new(crate::localization::text(
                                    "kql_pack.time_range.menu_no_columns",
                                ))
                                .disabled(true),
                            );
                        }
                        for column in &columns {
                            let this = column_this.clone();
                            let choice = KqlTimeChoice::Column(column.clone());
                            sub = sub.item(
                                PopupMenuItem::new(column.clone())
                                    .checked(*column == selected)
                                    .on_click(move |_, _, app| {
                                        let choice = choice.clone();
                                        this.update(app, |view, cx| {
                                            view.apply_kql_time_choice(choice, cx)
                                        });
                                    }),
                            );
                        }
                        sub
                    },
                )
            });
        Some(button.into_any_element())
    }

    /// Apply a chip choice to the active tab's editor (one undo step).
    fn apply_kql_time_choice(&mut self, choice: KqlTimeChoice, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(self.active_tab) else {
            return;
        };
        let editor = tab.editor.clone();
        editor.update(cx, |e, cx| e.apply_kql_time_choice(choice, cx));
        cx.notify();
    }

    fn open_kql_custom_range(
        &mut self,
        current: Option<(String, String)>,
        column: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.overlays.kql_custom_range.is_some() {
            return;
        }
        let dialog = cx.new(|cx| KqlCustomRangeDialog::new(current, column, window, cx));
        cx.subscribe(&dialog, Self::handle_kql_custom_range_event)
            .detach();
        self.overlays.kql_custom_range = Some(dialog);
        cx.notify();
    }

    fn handle_kql_custom_range_event(
        &mut self,
        _view: Entity<KqlCustomRangeDialog>,
        event: &KqlCustomRangeEvent,
        cx: &mut Context<Self>,
    ) {
        self.overlays.kql_custom_range = None;
        if let KqlCustomRangeEvent::Apply(range) = event {
            self.apply_kql_time_choice(KqlTimeChoice::Range(range.clone()), cx);
        }
        self.restore_editor_focus(cx);
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::{chip_label, presets};

    /// The chip names the range exactly as the menu item the user picked.
    #[test]
    fn chip_label_matches_the_menu_item_text() {
        for (range, menu) in presets() {
            assert_eq!(chip_label(Some(&range)), menu, "{range:?}");
        }
    }
}
