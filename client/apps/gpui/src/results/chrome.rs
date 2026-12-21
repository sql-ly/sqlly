//! Output-panel tab chrome and empty-state helpers, split from the flat
//! `results` module.

use super::*;

/// Unified bottom output-panel tab (Phase 9) — everything shares one strip so
/// the editor stays on screen. Results, Messages, and History are always
/// present; Plan, DDL, Preview SQL, Diff, and Statistics appear only when they
/// have content (see [`TabVisibility`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OutputPanelTab {
    #[default]
    Results,
    Messages,
    Plan,
    History,
    Ddl,
    PreviewSql,
    Diff,
    Statistics,
    /// Kusto execution profiler ("Stats"), present for Kusto results only.
    KustoStats,
    /// What a Snowflake, BigQuery, Databricks or Redshift run cost ("Stats").
    WarehouseStats,
}

/// Which of the conditional output tabs currently have something to show.
///
/// `Plan` and `Ddl` used to be permanent members of the tab strip and sat
/// there empty for every run that had neither. They are conditional now: the
/// Plan tab appears for a run that asked for an execution plan, and the DDL
/// tab appears when a DDL viewer has been bound to the pane.
#[derive(Debug, Clone, Copy, Default)]
pub struct TabVisibility {
    /// Whether the output chrome is up at all (false before the first run).
    pub chrome_visible: bool,
    pub plan: bool,
    pub ddl: bool,
    pub preview_sql: bool,
    pub diff: bool,
    pub stats: bool,
    /// The results came from a Kusto connection (Stats tab).
    pub kusto_stats: bool,
    /// The results came from a cloud warehouse (Stats tab).
    pub warehouse_stats: bool,
}

impl TabVisibility {
    /// Chrome up with only the always-present tabs — the shape most tests want.
    #[cfg(test)]
    pub fn chrome_only() -> Self {
        Self {
            chrome_visible: true,
            ..Self::default()
        }
    }
}

impl OutputPanelTab {
    pub fn label(self) -> String {
        crate::localization::text(match self {
            Self::Results => "results.output_tabs.results",
            Self::Messages => "results.output_tabs.messages",
            Self::Plan => "results.output_tabs.plan",
            Self::History => "results.output_tabs.history",
            Self::Ddl => "results.output_tabs.ddl",
            Self::PreviewSql => "results.output_tabs.preview_sql",
            Self::Diff => "results.output_tabs.diff",
            Self::Statistics => "results.output_tabs.statistics",
            Self::KustoStats => "results.output_tabs.kusto_stats",
            Self::WarehouseStats => "warehouse.stats.tab_label",
        })
    }

    /// Cmd+1…5 (and Cmd+6 for Diff when visible). Kusto Stats shares Cmd+3
    /// with Plan, which Kusto tabs never show. Statistics has no numbered
    /// shortcut.
    pub fn shortcut_index(self) -> Option<u8> {
        match self {
            Self::Results => Some(1),
            Self::Messages => Some(2),
            Self::Plan => Some(3),
            Self::History => Some(4),
            Self::Ddl => Some(5),
            Self::Diff => Some(6),
            Self::Statistics => None,
            // Kusto tabs have no Plan tab, so Stats takes its number.
            Self::KustoStats => Some(3),
            Self::PreviewSql => None,
            Self::WarehouseStats => None,
        }
    }

    pub fn command_id(self) -> &'static str {
        match self {
            Self::Results => "view.selectOutputResults",
            Self::Messages => "view.selectOutputMessages",
            Self::Plan => "view.selectOutputPlan",
            Self::History => "view.selectOutputHistory",
            Self::Ddl => "view.selectOutputDdl",
            Self::PreviewSql => "view.selectOutputPreviewSql",
            Self::Diff => "view.selectOutputDiff",
            Self::Statistics => "view.selectOutputStatistics",
            Self::KustoStats => "view.selectOutputKustoStats",
            Self::WarehouseStats => "view.selectOutputWarehouseStats",
        }
    }

    /// Tabs that are always present once the output chrome is up. Everything
    /// else — Plan, DDL, Preview SQL, Diff, Statistics — appears only when it
    /// has something to show; see [`TabVisibility`]. Test-only: `visible_tabs`
    /// interleaves the conditional tabs rather than appending to this list, so
    /// this exists to pin the always-present set.
    #[cfg(test)]
    pub fn core_tabs() -> [Self; 3] {
        [Self::Results, Self::Messages, Self::History]
    }

    /// Visible output chrome tabs. Empty before the first run (Phase 8 12b).
    pub fn visible_tabs(visibility: TabVisibility) -> Vec<Self> {
        if !visibility.chrome_visible {
            return Vec::new();
        }
        let mut tabs = vec![Self::Results, Self::Messages];
        // Kusto's Stats sits beside Messages: both describe the run.
        if visibility.kusto_stats {
            tabs.push(Self::KustoStats);
        }
        if visibility.warehouse_stats {
            tabs.push(Self::WarehouseStats);
        }
        // Plan sits next to Results because that is where it reads; it is
        // present only for a run that actually asked for an execution plan.
        if visibility.plan {
            tabs.push(Self::Plan);
        }
        tabs.push(Self::History);
        if visibility.ddl {
            tabs.push(Self::Ddl);
        }
        if visibility.preview_sql {
            tabs.push(Self::PreviewSql);
        }
        if visibility.diff {
            tabs.push(Self::Diff);
        }
        if visibility.stats {
            tabs.push(Self::Statistics);
        }
        tabs
    }

    pub(super) fn tooltip(self) -> String {
        let hint = crate::keybindings::shortcut_hint(self.command_id());
        if !hint.is_empty() {
            crate::localization::format(
                "results.output_tabs.tooltip_with_shortcut",
                &[("tab_name", &self.label()), ("shortcut", &hint)],
            )
        } else if let Some(i) = self.shortcut_index() {
            crate::localization::format(
                "results.output_tabs.tooltip_with_index",
                &[("tab_name", &self.label()), ("shortcut", &i.to_string())],
            )
        } else {
            self.label()
        }
    }
}

/// Compact superscript digits for results chrome tab counts (`Messages³`).
pub(super) fn tab_count_superscript(count: usize) -> String {
    const DIGITS: [char; 10] = ['⁰', '¹', '²', '³', '⁴', '⁵', '⁶', '⁷', '⁸', '⁹'];
    count
        .to_string()
        .chars()
        .map(|c| DIGITS[(c as u8 - b'0') as usize])
        .collect()
}

/// Sans tab caption: label plus a count superscript when `count > 0`.
pub(super) fn chrome_tab_caption(label: impl AsRef<str>, count: usize) -> String {
    let label = label.as_ref();
    if count == 0 {
        label.to_string()
    } else {
        format!("{label}{}", tab_count_superscript(count))
    }
}

/// Shared chrome for Results / Messages / Diff / Plan / per-set tabs: one
/// segment of the strip's segmented control (see [`chrome_tab_track`]).
pub(super) fn chrome_tab_shell(
    id: impl Into<ElementId>,
    is_active: bool,
) -> gpui::Stateful<gpui::Div> {
    crate::segmented::segment_shell(id, is_active)
}

/// The muted track the result/output tab segments sit in.
pub(super) fn chrome_tab_track() -> gpui::Div {
    crate::segmented::segmented_track()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_tab_labels_match_the_source_catalog() {
        for (tab, expected) in [
            (OutputPanelTab::Results, "Results"),
            (OutputPanelTab::Messages, "Messages"),
            (OutputPanelTab::Plan, "Plan"),
            (OutputPanelTab::History, "History"),
            (OutputPanelTab::Ddl, "DDL"),
            (OutputPanelTab::PreviewSql, "Preview SQL"),
            (OutputPanelTab::Diff, "Diff"),
            (OutputPanelTab::Statistics, "Statistics"),
            (OutputPanelTab::KustoStats, "Stats"),
        ] {
            assert_eq!(tab.label(), expected);
        }
    }

    #[test]
    fn warehouse_stats_tab_shows_only_for_warehouse_results() {
        let plain = OutputPanelTab::visible_tabs(TabVisibility::chrome_only());
        assert!(!plain.contains(&OutputPanelTab::WarehouseStats));
        let warehouse = OutputPanelTab::visible_tabs(TabVisibility {
            warehouse_stats: true,
            ..TabVisibility::chrome_only()
        });
        assert_eq!(warehouse[2], OutputPanelTab::WarehouseStats);
    }

    #[test]
    fn kusto_stats_tab_sits_beside_messages_only_for_kusto_results() {
        let plain = OutputPanelTab::visible_tabs(TabVisibility::chrome_only());
        assert!(!plain.contains(&OutputPanelTab::KustoStats));
        let kusto = OutputPanelTab::visible_tabs(TabVisibility {
            kusto_stats: true,
            ..TabVisibility::chrome_only()
        });
        assert_eq!(
            &kusto[..3],
            [
                OutputPanelTab::Results,
                OutputPanelTab::Messages,
                OutputPanelTab::KustoStats
            ]
        );
    }
}
