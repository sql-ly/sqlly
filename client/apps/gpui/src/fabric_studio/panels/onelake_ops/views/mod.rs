//! Drawing. Every view has the same bones: the section header with the view
//! switcher and the item picker, a line saying what is read, then the state
//! or the result.

mod files;
mod lifecycle;
mod mirroring;
mod retention;
mod shortcuts;
mod storage;
mod tables;

use sqlly_core::{CellValue, ResultColumn};
use sqlly_fabric::duckdb_onelake::{OneLakeFileFormat, OneLakeTarget, generate_duckdb_query};
use sqlly_fabric::onelake_ops::browse::{DOWNLOAD_MAX_BYTES, parent_dir};
use sqlly_fabric::onelake_ops::mirror_limits::{Impact, LimitFinding, LimitRule};
use sqlly_fabric::onelake_ops::mirroring::{
    DOCS_MONITOR, DOCS_TROUBLESHOOTING, LagBasis, MirrorVerdict, TableReport, TableVerdict,
};
use sqlly_fabric::onelake_ops::report::{
    Sheet, delta_sheet, folder_sheet, iceberg_sheet, lifecycle_sheet, limits_sheet, mirror_sheet,
    retention_sheet, shortcut_sheet, storage_sheet, tables_sheet,
};
use sqlly_fabric::onelake_ops::retention::{DOCS_MIRROR_RETENTION, DurationSetting};
use sqlly_fabric::onelake_ops::shortcuts::{
    DOCS_SHORTCUT_SECURITY, DOCS_SHORTCUTS, ReadOutcome, ShortcutBilling, ShortcutIdentity,
};
use sqlly_fabric::onelake_ops::shown_name;
use sqlly_fabric::onelake_ops::storage::{Billing, DOCS_ITEM_SIZE, DOCS_SOFT_DELETE};
use sqlly_fabric::onelake_ops::tables_api::{DOCS_TABLE_APIS, TableColumn};
use sqlly_fabric::onelake_ops::tiers::{DOCS_TIERS, RuleClock, StoragePrices, TierUse, move_cost};
use sqlly_fabric::portal_workspace_url;

use super::*;

/// A failure as a copied report names it: English, like the rest of it.
fn sheet_reason(f: &Failure) -> String {
    match f {
        Failure::Api(e) => e.to_string(),
        Failure::Token(message) => message.clone(),
        other => format!("{other:?}"),
    }
}

type Rows = (Vec<&'static str>, Vec<Vec<String>>);

/// Snapshots listed under an Iceberg table.
const SNAPSHOTS_SHOWN: usize = 20;
/// Rows with buttons drawn at once.
const LIST_PAGE: usize = 100;

fn bytes_text(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = n as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{n} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// `45 s`, `12 min`, `9 h 11 min`, `3 d 4 h`: the units are the same in
/// every language the app has.
fn span_text(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs} s"),
        60..3_600 => format!("{} min", secs / 60),
        3_600..86_400 => format!("{} h {} min", secs / 3_600, secs % 3_600 / 60),
        _ => format!("{} d {} h", secs / 86_400, secs % 86_400 / 3_600),
    }
}

fn unknown() -> String {
    t("fabric_studio.onelake_ops.unknown")
}

fn yes_no(v: bool) -> String {
    t(if v {
        "fabric_studio.onelake_ops.yes"
    } else {
        "fabric_studio.onelake_ops.no"
    })
}

fn time_or(at: Option<DateTime<Utc>>, or: impl FnOnce() -> String) -> String {
    at.map_or_else(or, utc)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tone {
    Good,
    Info,
    Warning,
}

fn line(tone: Tone, text: String) -> Div {
    let mark = match tone {
        Tone::Good => glyph(IconName::CircleCheck, Theme::success()),
        Tone::Info => icon(AppIcon::Info, Theme::text_dim()),
        Tone::Warning => glyph(IconName::TriangleAlert, Theme::warning()),
    };
    div()
        .flex()
        .flex_row()
        .items_start()
        .gap(s(8.0))
        .child(div().flex_none().pt(s(3.0)).child(mark))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .whitespace_normal()
                .child(code_text(text)),
        )
}

fn heading(text: String) -> Div {
    div()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(Theme::text())
        .child(text)
}

fn doc_link(id: &'static str, label: String, url: &'static str) -> Button {
    Button::new(id)
        .small()
        .ghost()
        .label(label)
        .tooltip(url)
        .on_click(move |_, _, cx| cx.open_url(url))
}

fn wrap_row() -> Div {
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(s(8.0))
}

fn column_body() -> Div {
    div()
        .flex()
        .flex_col()
        .gap(s(12.0))
        .max_w(s(SECTION_MAX_WIDTH))
}

/// One name on a line, cut at its end when it does not fit.
fn name_cell(name: &str) -> Div {
    div()
        .flex_1()
        .min_w_0()
        .overflow_hidden()
        .text_ellipsis()
        .whitespace_nowrap()
        .font_family(mono())
        .text_color(Theme::text())
        .child(shown_name(name))
}

/// `complete` is false when the service left tables out of its list.
fn mirror_text(v: MirrorVerdict, complete: bool) -> String {
    t(match v {
        MirrorVerdict::Healthy if !complete => "fabric_studio.onelake_ops.mirror.healthy_partial",
        MirrorVerdict::Healthy => "fabric_studio.onelake_ops.mirror.healthy",
        MirrorVerdict::CapacityPaused => "fabric_studio.onelake_ops.mirror.capacity_paused",
        MirrorVerdict::Paused => "fabric_studio.onelake_ops.mirror.paused",
        MirrorVerdict::Stopped => "fabric_studio.onelake_ops.mirror.stopped",
        MirrorVerdict::Starting => "fabric_studio.onelake_ops.mirror.starting",
        MirrorVerdict::RunningButStalled => "fabric_studio.onelake_ops.mirror.stalled",
        MirrorVerdict::SomeTables => "fabric_studio.onelake_ops.mirror.some_tables",
        MirrorVerdict::NoTables => "fabric_studio.onelake_ops.mirror.no_tables",
        MirrorVerdict::Unknown => "fabric_studio.onelake_ops.mirror.unknown_status",
    })
}

fn table_verdict_text(v: TableVerdict) -> String {
    t(match v {
        TableVerdict::Current => "fabric_studio.onelake_ops.verdict.current",
        TableVerdict::Copying => "fabric_studio.onelake_ops.verdict.copying",
        TableVerdict::Slow => "fabric_studio.onelake_ops.verdict.slow",
        TableVerdict::NoRecentSync => "fabric_studio.onelake_ops.verdict.no_recent_sync",
        TableVerdict::NeverSynced => "fabric_studio.onelake_ops.verdict.never_synced",
        TableVerdict::MirrorHalted => "fabric_studio.onelake_ops.verdict.mirror_halted",
        TableVerdict::Stopped => "fabric_studio.onelake_ops.verdict.stopped",
        TableVerdict::Failed => "fabric_studio.onelake_ops.verdict.failed",
    })
}

fn lag_text(r: &TableReport) -> (String, String) {
    match r.lag() {
        Some((secs, basis)) => (
            span_text(secs),
            t(match basis {
                LagBasis::ReportedDelay => "fabric_studio.onelake_ops.lag.reported_delay",
                LagBasis::SinceLastSync => "fabric_studio.onelake_ops.lag.since_last_sync",
            }),
        ),
        None => (unknown(), String::new()),
    }
}

fn impact_text(i: Impact) -> String {
    t(match i {
        Impact::BlocksDatabase => "fabric_studio.onelake_ops.limits.blocks_database",
        Impact::BlocksTable => "fabric_studio.onelake_ops.limits.blocks_table",
        Impact::DropsColumn => "fabric_studio.onelake_ops.limits.drops_column",
        Impact::ChangesValues => "fabric_studio.onelake_ops.limits.changes_values",
    })
}

fn rule_text(f: &LimitFinding) -> String {
    let detail = f.detail.as_str();
    let key = match f.rule {
        LimitRule::TooManyTables => {
            return tf(
                "fabric_studio.onelake_ops.limits.too_many_tables",
                &[("count", detail)],
            );
        }
        LimitRule::KeyType => {
            return tf(
                "fabric_studio.onelake_ops.limits.key_type",
                &[("type", detail)],
            );
        }
        LimitRule::JsonOrVector => {
            return tf(
                "fabric_studio.onelake_ops.limits.json_or_vector",
                &[("type", detail)],
            );
        }
        LimitRule::ColumnType => {
            return tf(
                "fabric_studio.onelake_ops.limits.column_type",
                &[("type", detail)],
            );
        }
        LimitRule::Precision => {
            return tf(
                "fabric_studio.onelake_ops.limits.precision",
                &[("type", detail)],
            );
        }
        LimitRule::LargeValue => {
            return tf(
                "fabric_studio.onelake_ops.limits.large_value",
                &[("type", detail)],
            );
        }
        LimitRule::CdcEnabled => "fabric_studio.onelake_ops.limits.cdc_enabled",
        LimitRule::CdcMissing => "fabric_studio.onelake_ops.limits.cdc_missing",
        LimitRule::Replication => "fabric_studio.onelake_ops.limits.replication",
        LimitRule::DelayedDurability => "fabric_studio.onelake_ops.limits.delayed_durability",
        LimitRule::NoPrimaryKey => "fabric_studio.onelake_ops.limits.no_primary_key",
        LimitRule::ClusteredColumnstore => "fabric_studio.onelake_ops.limits.clustered_columnstore",
        LimitRule::TemporalHistory => "fabric_studio.onelake_ops.limits.temporal_history",
        LimitRule::LedgerHistory => "fabric_studio.onelake_ops.limits.ledger_history",
        LimitRule::InMemory => "fabric_studio.onelake_ops.limits.in_memory",
        LimitRule::Graph => "fabric_studio.onelake_ops.limits.graph",
        LimitRule::External => "fabric_studio.onelake_ops.limits.external",
        LimitRule::AlwaysEncrypted => "fabric_studio.onelake_ops.limits.always_encrypted",
    };
    t(key)
}

fn tier_text(tier: Tier) -> String {
    t(match tier {
        Tier::Hot => "fabric_studio.onelake_ops.tier.hot",
        Tier::Cool => "fabric_studio.onelake_ops.tier.cool",
        Tier::Cold => "fabric_studio.onelake_ops.tier.cold",
    })
}

fn tier_choices() -> [(Tier, String); 3] {
    Tier::ALL.map(|tier| (tier, tier_text(tier)))
}

fn access_text(test: Option<&Load<ReadTest>>) -> String {
    match test {
        None | Some(Load::NotLoaded) => t("fabric_studio.onelake_ops.access.not_tested"),
        Some(Load::Loading) => t("fabric_studio.onelake_ops.access.testing"),
        Some(Load::Failed(f)) => tf(
            "fabric_studio.onelake_ops.access.inconclusive",
            &[("message", failure_line(f))],
        ),
        Some(Load::Ready(test)) => {
            let time = utc(test.at);
            match &test.outcome {
                ReadOutcome::Listed { .. } => {
                    tf("fabric_studio.onelake_ops.access.listed", &[("time", time)])
                }
                ReadOutcome::Denied(_) => {
                    tf("fabric_studio.onelake_ops.access.denied", &[("time", time)])
                }
                ReadOutcome::TargetMissing(_) => tf(
                    "fabric_studio.onelake_ops.access.target_missing",
                    &[("time", time)],
                ),
                ReadOutcome::Inconclusive(e) => tf(
                    "fabric_studio.onelake_ops.access.inconclusive",
                    &[("message", api_error_line(e))],
                ),
            }
        }
    }
}

fn duration_text(d: &DurationSetting) -> String {
    let days = |hours: u64| span_text(hours.saturating_mul(3_600));
    match d {
        DurationSetting::Set { hours } => days(*hours),
        DurationSetting::Default { hours } => tf(
            "fabric_studio.onelake_ops.retention.delta_default",
            &[("time", days(*hours))],
        ),
        DurationSetting::Unreadable(raw) => shown_name(raw),
        DurationSetting::Unknown => unknown(),
    }
}

fn column_rows(columns: &[TableColumn]) -> Rows {
    (
        vec![
            "fabric_studio.onelake_ops.col.column",
            "fabric_studio.onelake_ops.col.type",
            "fabric_studio.onelake_ops.col.nullable",
            "fabric_studio.onelake_ops.col.partition",
        ],
        columns
            .iter()
            .map(|c| {
                vec![
                    shown_name(&c.name),
                    shown_name(&c.data_type),
                    c.nullable.map_or_else(unknown, yes_no),
                    c.is_partition.map_or_else(unknown, yes_no),
                ]
            })
            .collect(),
    )
}

impl FabricStudioView {
    /// A read-only grid, kept while `sig` stays the same.
    fn ops_grid(
        &self,
        slot: usize,
        sig: String,
        count: usize,
        rows: impl FnOnce() -> Rows,
        cx: &mut Context<Self>,
    ) -> Div {
        let sig = format!(
            "{}|{}|{sig}",
            self.generation,
            crate::localization::chrome_revision()
        );
        let grid = self.panels.onelake_ops.grids[slot].get_or_build(sig, || {
            let (columns, cells) = rows();
            let set = crate::tool_dialog::ToolQuerySet {
                columns: columns
                    .into_iter()
                    .map(|key| ResultColumn {
                        name: t(key),
                        data_type: "nvarchar".into(),
                        nullable: false,
                    })
                    .collect(),
                rows: cells
                    .into_iter()
                    .map(|row| row.into_iter().map(CellValue::String).collect())
                    .collect(),
            };
            crate::tool_dialog::build_result_grid(&set, cx)
        });
        let shown = count.clamp(1, 12) as f32;
        let height = (shown + 1.5) * Theme::row_height() + Theme::scaled(16.0);
        div()
            .w_full()
            .h(px(height))
            .when_some(grid, |d, grid| d.child(grid))
    }

    /// The report on show as text for the clipboard.
    fn ops_sheet(&self) -> Option<Sheet> {
        let panel = &self.panels.onelake_ops;
        let data = &panel.data;
        let item = self.ops_item()?;
        let name = item.display_name.as_str();
        let key = &item.key;
        match panel.view {
            OpsView::Mirroring => data
                .mirrors
                .get(key)
                .and_then(Load::ready)
                .map(|r| mirror_sheet(name, r)),
            OpsView::Files => data
                .browser
                .as_ref()
                .filter(|b| &b.item == key)
                .and_then(|b| b.page.ready())
                .map(folder_sheet),
            OpsView::Storage => data
                .storage
                .get(key)
                .and_then(Load::ready)
                .map(|r| storage_sheet(name, r, &StoragePrices::default())),
            OpsView::Shortcuts => data.shortcuts.get(key).and_then(Load::ready).map(|l| {
                let rows: Vec<(ShortcutInfo, Option<ReadTest>)> = l
                    .items
                    .iter()
                    .map(|s| {
                        let test = data
                            .read_tests
                            .get(&(key.clone(), s.full_path()))
                            .and_then(Load::ready);
                        (s.clone(), test.cloned())
                    })
                    .collect();
                shortcut_sheet(name, key, &rows, l.complete)
            }),
            OpsView::Tables => match &data.table {
                Some((item, table, Load::Ready(TableDetails::Delta(d)))) if item == key => {
                    Some(delta_sheet(&table.display(), d))
                }
                Some((item, table, Load::Ready(TableDetails::Iceberg(d)))) if item == key => {
                    Some(iceberg_sheet(&table.display(), d))
                }
                _ => data
                    .tables
                    .get(key)
                    .and_then(Load::ready)
                    .map(|l| tables_sheet(name, &l.items, l.complete)),
            },
            OpsView::Retention => data.retention.get(key).and_then(Load::ready).map(|r| {
                let mirror = r.mirror.as_ref().map(|m| m.as_ref().map_err(sheet_reason));
                retention_sheet(name, mirror, &r.tables, !r.partial)
            }),
            OpsView::Lifecycle => data
                .lifecycle
                .get(&key.workspace_id)
                .and_then(Load::ready)
                .map(|l| lifecycle_sheet(&l.settings, l.rules.as_deref())),
        }
    }

    fn copy_ops_sheet(&mut self, format: fn(&Sheet) -> String, cx: &mut Context<Self>) {
        if let Some(sheet) = self.ops_sheet() {
            self.copy(format(&sheet), "fabric_studio.notices.copied", cx);
        }
    }

    /// Whether the view on show is reading, and whether it has a result.
    fn ops_status(&self, item: &Item) -> (bool, bool) {
        fn of<R>(load: Option<&Load<R>>) -> (bool, bool) {
            load.map_or((false, false), |l| (l.is_loading(), l.ready().is_some()))
        }
        let panel = &self.panels.onelake_ops;
        let data = &panel.data;
        let key = &item.key;
        match panel.view {
            OpsView::Mirroring => of(data.mirrors.get(key)),
            OpsView::Files => of(data
                .browser
                .as_ref()
                .filter(|b| &b.item == key)
                .map(|b| &b.page)),
            OpsView::Storage => of(data.storage.get(key)),
            OpsView::Shortcuts => of(data.shortcuts.get(key)),
            OpsView::Tables => of(data.tables.get(key)),
            OpsView::Retention => of(data.retention.get(key)),
            OpsView::Lifecycle => of(data.lifecycle.get(&key.workspace_id)),
        }
    }

    pub(super) fn render_ops_section(&self, cx: &mut Context<Self>) -> AnyElement {
        let view = self.panels.onelake_ops.view;
        let item = self.ops_item();
        let (loading, can_copy) = item.as_ref().map_or((false, false), |i| self.ops_status(i));
        let (action, note) = match view {
            OpsView::Mirroring => (
                "fabric_studio.onelake_ops.action.check_mirroring",
                "fabric_studio.onelake_ops.note.mirroring",
            ),
            OpsView::Files => (
                "fabric_studio.onelake_ops.action.browse",
                "fabric_studio.onelake_ops.note.files",
            ),
            OpsView::Storage => (
                "fabric_studio.onelake_ops.action.measure",
                "fabric_studio.onelake_ops.note.storage",
            ),
            OpsView::Shortcuts => (
                "fabric_studio.onelake_ops.action.list_shortcuts",
                "fabric_studio.onelake_ops.note.shortcuts",
            ),
            OpsView::Tables => (
                "fabric_studio.onelake_ops.action.list_tables",
                "fabric_studio.onelake_ops.note.tables",
            ),
            OpsView::Retention => (
                "fabric_studio.onelake_ops.action.read_retention",
                "fabric_studio.onelake_ops.note.retention",
            ),
            OpsView::Lifecycle => (
                "fabric_studio.onelake_ops.action.read_lifecycle",
                "fabric_studio.onelake_ops.note.lifecycle",
            ),
        };
        let this = cx.entity().downgrade();
        let switcher = segmented_control(
            "fabric-onelake-view",
            [
                (
                    OpsView::Mirroring,
                    t("fabric_studio.onelake_ops.view.mirroring"),
                ),
                (OpsView::Files, t("fabric_studio.onelake_ops.view.files")),
                (
                    OpsView::Storage,
                    t("fabric_studio.onelake_ops.view.storage"),
                ),
                (
                    OpsView::Shortcuts,
                    t("fabric_studio.onelake_ops.view.shortcuts"),
                ),
                (OpsView::Tables, t("fabric_studio.onelake_ops.view.tables")),
                (
                    OpsView::Retention,
                    t("fabric_studio.onelake_ops.view.retention"),
                ),
                (
                    OpsView::Lifecycle,
                    t("fabric_studio.onelake_ops.view.lifecycle"),
                ),
            ],
            view,
            move |view, _w, cx| {
                let _ = this.update(cx, |this, cx| {
                    this.panels.onelake_ops.view = view;
                    this.panels.onelake_ops.list_page = 0;
                    cx.notify();
                });
            },
        );
        let copy = |id: &'static str, label: &'static str, format: fn(&Sheet) -> String| {
            Button::new(id)
                .small()
                .outline()
                .label(t(label))
                .on_click(cx.listener(move |this, _, _, cx| this.copy_ops_sheet(format, cx)))
        };
        let copies = can_copy.then(|| {
            wrap_row()
                .child(copy(
                    "fabric-onelake-copy-csv",
                    "fabric_studio.health.copy_csv",
                    Sheet::to_csv,
                ))
                .child(copy(
                    "fabric-onelake-copy-md",
                    "fabric_studio.health.copy_markdown",
                    Sheet::to_markdown,
                ))
        });
        let header = self
            .section_header(Section::OneLake, cx)
            .child(switcher)
            .child(
                div().w(s(280.0)).child(
                    Select::new(&self.panels.onelake_ops.picker)
                        .small()
                        .menu_width(s(400.0))
                        .search_placeholder(item_search_placeholder()),
                ),
            )
            .child(div().flex_1())
            .children(copies)
            .child(primary_button(
                Button::new("fabric-onelake-run")
                    .small()
                    .label(if loading {
                        self.ops_progress_text()
                    } else {
                        t(action)
                    })
                    .on_click(cx.listener(|this, _, _, cx| this.run_ops_view(cx))),
                loading || item.is_none(),
            ));
        let note = div()
            .px(s(16.0))
            .py(s(6.0))
            .border_b_1()
            .border_color(Theme::border())
            .text_size(px(Theme::font_size_ratio(0.88)))
            .text_color(Theme::text_dim())
            .child(line(Tone::Info, t(note)));

        let body = match (&item, loading) {
            (None, _) => self.render_ops_without_item(cx),
            (Some(_), true) => self.render_center_state(
                AppIcon::Loading,
                self.ops_progress_text(),
                String::new(),
                None,
            ),
            (Some(item), false) => match view {
                OpsView::Mirroring => self.render_mirroring(item, cx),
                OpsView::Files => self.render_files(item, cx),
                OpsView::Storage => self.render_storage(item, cx),
                OpsView::Shortcuts => self.render_shortcuts(item, cx),
                OpsView::Tables => self.render_tables(item, cx),
                OpsView::Retention => self.render_retention(item, cx),
                OpsView::Lifecycle => self.render_lifecycle(item, cx),
            },
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(note)
            .child(
                div()
                    .id("fabric-onelake-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(body),
            )
            .into_any_element()
    }

    /// The rows of a long list drawn now, and the buttons to the rest.
    fn render_list_pager(
        &self,
        count: usize,
        cx: &mut Context<Self>,
    ) -> (Option<Div>, std::ops::Range<usize>) {
        let last = count.saturating_sub(1) / LIST_PAGE;
        let page = self.panels.onelake_ops.list_page.min(last);
        let shown = page * LIST_PAGE..count.min((page + 1) * LIST_PAGE);
        if last == 0 {
            return (None, shown);
        }
        let turn = |id: &'static str, label: &'static str, to: Option<usize>| {
            Button::new(id)
                .small()
                .outline()
                .label(t(label))
                .disabled(to.is_none())
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(to) = to {
                        this.panels.onelake_ops.list_page = to;
                        cx.notify();
                    }
                }))
        };
        let pager = wrap_row()
            .child(turn(
                "fabric-onelake-list-previous",
                "fabric_studio.onelake_ops.files.previous",
                page.checked_sub(1),
            ))
            .child(tf(
                "fabric_studio.onelake_ops.list_range",
                &[
                    ("first", shown.start + 1),
                    ("last", shown.end),
                    ("count", count),
                ],
            ))
            .child(turn(
                "fabric-onelake-list-next",
                "fabric_studio.onelake_ops.files.next",
                (page < last).then_some(page + 1),
            ));
        (Some(pager), shown)
    }

    fn ops_progress_text(&self) -> String {
        match self.panels.progress(Section::OneLake) {
            Some((done, 0)) => tf(
                "fabric_studio.onelake_ops.progress.files",
                &[("count", done.to_string())],
            ),
            Some((done, total)) => tf(
                "fabric_studio.health.reading_progress",
                &[("done", done.to_string()), ("total", total.to_string())],
            ),
            None => t("fabric_studio.onelake_ops.progress.reading"),
        }
    }

    /// No item to read. The limits check still works: it needs none.
    fn render_ops_without_item(&self, cx: &mut Context<Self>) -> AnyElement {
        let empty = self.render_pane_empty(
            t("fabric_studio.onelake_ops.empty.no_item_title"),
            t("fabric_studio.onelake_ops.empty.no_item_body"),
        );
        if self.panels.onelake_ops.view != OpsView::Mirroring {
            return empty;
        }
        column_body()
            .child(empty)
            .child(div().px(s(16.0)).child(self.render_limits(cx)))
            .into_any_element()
    }

    /// Before the first read, or after a failed one.
    fn render_ops_start(&self, failure: Option<&Failure>, cx: &mut Context<Self>) -> AnyElement {
        match failure {
            Some(f) => self.render_failure(f, RetryTarget::Panel(Section::OneLake), cx),
            None => self.render_pane_empty(
                t("fabric_studio.onelake_ops.empty.start_title"),
                t("fabric_studio.onelake_ops.empty.start_body"),
            ),
        }
    }
}

/// Gap between a name and its button, outside a closure whose parameter is
/// called `s`.
fn s_gap() -> gpui::Pixels {
    s(8.0)
}

fn rule_row(r: &LifecycleRule) -> Vec<String> {
    let moves: Vec<String> = r
        .moves
        .iter()
        .map(|(tier, days, clock)| {
            tf(
                match clock {
                    RuleClock::LastAccess => "fabric_studio.onelake_ops.lifecycle.after_access",
                    RuleClock::Modified => "fabric_studio.onelake_ops.lifecycle.after_change",
                    RuleClock::Created => "fabric_studio.onelake_ops.lifecycle.after_creation",
                },
                &[("tier", tier_text(*tier)), ("days", days.to_string())],
            )
        })
        .collect();
    vec![
        shown_name(&r.name),
        yes_no(r.enabled),
        moves.join("; "),
        if r.prefixes.is_empty() {
            t("fabric_studio.onelake_ops.lifecycle.whole_workspace")
        } else {
            shown_name(&r.prefixes.join("; "))
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_and_spans_use_the_largest_fitting_unit() {
        assert_eq!(bytes_text(0), "0 B");
        assert_eq!(bytes_text(1023), "1023 B");
        assert_eq!(bytes_text(1536), "1.5 KB");
        assert_eq!(bytes_text(u64::MAX), "16777216.0 TB");
        assert_eq!(span_text(59), "59 s");
        assert_eq!(span_text(3_600), "1 h 0 min");
        assert_eq!(span_text(33_060), "9 h 11 min");
        assert_eq!(span_text(7 * 86_400), "7 d 0 h");
    }

    #[test]
    fn a_partial_mirror_list_never_reads_as_every_table() {
        let every = mirror_text(MirrorVerdict::Healthy, true);
        assert_eq!(every, t("fabric_studio.onelake_ops.mirror.healthy"));
        assert_ne!(mirror_text(MirrorVerdict::Healthy, false), every);
    }

    #[test]
    fn an_untested_shortcut_says_not_tested() {
        let text = access_text(None);
        assert_eq!(text, t("fabric_studio.onelake_ops.access.not_tested"));
        let listed = Load::Ready(ReadTest {
            outcome: ReadOutcome::Listed { empty: false },
            at: Utc::now(),
        });
        assert_ne!(access_text(Some(&listed)), text);
    }
}
