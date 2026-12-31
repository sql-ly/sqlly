//! The "May be restricted" chip above results from a Fabric SQL endpoint.
//!
//! Row filters shorten a result without an error, so the chip says what was
//! found on the connection and how it is known. No chip is not a promise of
//! full results; when nothing could be checked, the chip says that instead.

use std::sync::Arc;

use gpui::{AnyElement, IntoElement, ParentElement, Styled, div, prelude::*, px};
use gpui_component::Icon;
use sqlly_fabric::governance::restrictions::{EvidenceKind, RestrictionReport, Verdict};

use super::ResultsView;
use crate::localization::{format as tf, text as t};
use crate::theme::Theme;
use crate::tooltip::AppTooltip;

/// Rules the tooltip names before it only counts them.
const NAMED_RULES: usize = 6;

/// Connection, server and database: one saved connection can move between
/// databases, and each has rules of its own.
pub(crate) type RestrictionSource = (uuid::Uuid, String, String);

#[derive(Default)]
pub(super) struct RestrictionState {
    source: Option<RestrictionSource>,
    report: Option<Arc<RestrictionReport>>,
}

/// The display key of a kind of restriction.
pub(crate) fn evidence_key(kind: EvidenceKind) -> &'static str {
    match kind {
        EvidenceKind::RowFilter => "fabric_studio.governance.evidence_row_filter",
        EvidenceKind::ColumnRule => "fabric_studio.governance.evidence_column",
        EvidenceKind::MaskedColumn => "fabric_studio.governance.evidence_mask",
        EvidenceKind::OneLakeRoleInSql => "fabric_studio.governance.evidence_onelake",
    }
}

/// The chip's label and tooltip for a check, given the query that ran.
/// `None` when the check found nothing to say.
fn chip_text(report: &RestrictionReport, sql: &str) -> Option<(String, String)> {
    match report.verdict() {
        Verdict::NothingFound { .. } => None,
        Verdict::NotChecked => Some((
            t("fabric_studio.governance.chip_not_checked"),
            t("fabric_studio.governance.verdict_not_checked"),
        )),
        Verdict::MayBeRestricted => {
            let named = report.named_in(sql);
            // A view can read a restricted table the query never names.
            let (intro, rules) = if named.is_empty() {
                (
                    t("fabric_studio.governance.chip_in_database"),
                    report.evidence.iter().collect(),
                )
            } else {
                (t("fabric_studio.governance.chip_in_query"), named)
            };
            let mut lines = vec![intro];
            lines.extend(rules.iter().take(NAMED_RULES).map(|e| {
                let kind = t(evidence_key(e.kind));
                match &e.table {
                    Some(table) => format!("{kind}: {table} ({})", e.detail),
                    None => format!("{kind}: {}", e.detail),
                }
            }));
            if rules.len() > NAMED_RULES {
                lines.push(tf(
                    "fabric_studio.governance.chip_more",
                    &[("count", (rules.len() - NAMED_RULES).to_string().as_str())],
                ));
            }
            lines.push(t("fabric_studio.governance.chip_basis"));
            Some((
                t("fabric_studio.governance.chip_restricted"),
                lines.join("\n"),
            ))
        }
    }
}

impl ResultsView {
    /// What is known to hold data back on this run's connection; `None` for
    /// any connection that is not a Fabric SQL endpoint, or not checked yet.
    pub(crate) fn set_restrictions(&mut self, report: Option<Arc<RestrictionReport>>) {
        self.restrictions.report = report;
    }

    /// Starts a run on `source`, forgetting what was known of the last one.
    pub(crate) fn set_restriction_source(&mut self, source: Option<RestrictionSource>) {
        self.restrictions = RestrictionState {
            source,
            report: None,
        };
    }

    /// The connection the results came from, when it is one that is checked.
    pub(crate) fn restriction_source(&self) -> Option<&RestrictionSource> {
        self.restrictions.source.as_ref()
    }

    pub(super) fn restriction_chip(&self) -> Option<AnyElement> {
        let report = self.restrictions.report.as_ref()?;
        let (label, tip) = chip_text(report, self.query_sql.as_deref().unwrap_or_default())?;
        Some(
            div()
                .id("results-restricted")
                .flex()
                .items_center()
                .gap(px(Theme::scaled(4.0)))
                .h(px(Theme::scaled(22.0)))
                .px(px(Theme::scaled(6.0)))
                .rounded(px(Theme::scaled(6.0)))
                .text_size(px(Theme::font_size()))
                .text_color(Theme::text())
                .hover(|style| style.bg(Theme::row_hover()))
                .app_tooltip_wrapping(tip)
                .child(
                    Icon::empty()
                        .path(crate::icon_catalog::AppIcon::Security.path())
                        .size(px(Theme::scaled(14.0)))
                        .text_color(Theme::warning()),
                )
                .child(label)
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_fabric::governance::RowSet;
    use sqlly_fabric::governance::restrictions::SqlProbe;

    fn report(rows: &[[&str; 3]]) -> RestrictionReport {
        let mut report = RestrictionReport::default();
        report.add_sql(
            SqlProbe::RowPolicies,
            Ok(RowSet {
                columns: ["schema_name", "object_name", "detail", "active"]
                    .map(str::to_string)
                    .to_vec(),
                rows: rows
                    .iter()
                    .map(|r| {
                        r.iter()
                            .map(|v| Some(v.to_string()))
                            .chain([Some("1".to_string())])
                            .collect()
                    })
                    .collect(),
            }),
        );
        report
    }

    #[test]
    fn nothing_found_shows_no_chip_and_a_failed_check_shows_one() {
        assert!(chip_text(&report(&[]), "select 1").is_none());
        let mut failed = RestrictionReport::default();
        failed.add_sql(SqlProbe::Masks, Err("denied".to_string()));
        assert!(chip_text(&failed, "select 1").is_some());
    }

    #[test]
    fn rules_on_tables_the_query_names_come_alone() {
        let r = report(&[["dbo", "orders", "Region"], ["dbo", "stores", "Area"]]);
        let (_, tip) = chip_text(&r, "SELECT * FROM dbo.orders").unwrap();
        assert!(tip.contains("dbo.orders") && !tip.contains("dbo.stores"));
        let (_, tip) = chip_text(&r, "SELECT * FROM dbo.sales_view").unwrap();
        assert!(tip.contains("dbo.orders") && tip.contains("dbo.stores"));
    }
}
