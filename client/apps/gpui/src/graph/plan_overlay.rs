//! Plan annotations for graph queries (feature 18): the "Graph hops" strip
//! in the plan pane's Summary.
//!
//! The mapping itself is `sqlly_intel::graph::plan_annotations`; the plan
//! view computes it once per capture ([`annotate`], stored on
//! `StatementPlans`) and draws it with [`render_hops`]. Read-only: clicking
//! a hop only selects the plan step that completes it.

use std::rc::Rc;

use gpui::{
    AnyElement, App, IntoElement, MouseButton, ParentElement, Styled, Window, div, prelude::*, px,
};
use gpui_component::Sizable as _;
use gpui_component::button::Button;
use sqlly_intel::graph::index_advisor::PlanEvidence;
use sqlly_intel::graph::plan_annotations::{
    AccessKind, HopAnnotation, HopFlag, PlanGraphAnnotations, annotate_statement,
};
use sqlly_services::plans::ExecutionPlan;

use crate::theme::Theme;

/// A plan's edge-table reads, handed to the Graph Index Advisor. Equality
/// compares the reads (tables, hops, full-scan flags, rows) so the plan
/// view's events stay comparable.
#[derive(Debug, Clone)]
pub struct HopEvidence(pub Vec<PlanEvidence>);

impl PartialEq for HopEvidence {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl Eq for HopEvidence {}

/// Map `plan` onto the graph pattern in its statement. `query_text` is the
/// batch text, used when the plan document carries no statement text.
/// `None` when the statement has no graph pattern or no hop could be tied
/// to the plan.
pub fn annotate(plan: &ExecutionPlan, query_text: Option<&str>) -> Option<PlanGraphAnnotations> {
    let text = if plan.statement_text.trim().is_empty() {
        query_text?
    } else {
        plan.statement_text.as_str()
    };
    annotate_statement(plan, text, None).filter(|a| a.has_mapping())
}

fn count(n: f64) -> String {
    if !n.is_finite() {
        return "—".to_string();
    }
    let style = crate::execution_plan_view::plan_number_style();
    group_digits(n.round().max(0.0) as u64, style.group)
}

/// `1234567` → `1,234,567` with the interface language's group separator.
pub(crate) fn group_digits(n: u64, group: char) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(group);
        }
        out.push(c);
    }
    out
}

fn edge_table(plan: &ExecutionPlan, hop: &HopAnnotation) -> String {
    hop.edge_reads
        .first()
        .and_then(|id| plan.nodes.iter().find(|n| n.id == *id))
        .and_then(|n| n.relation.clone())
        .or_else(|| hop.edge_label.clone())
        .unwrap_or_default()
}

/// One flag as text.
pub(crate) fn flag_text(plan: &ExecutionPlan, hop: &HopAnnotation, flag: &HopFlag) -> String {
    match flag {
        HopFlag::EdgeFullScan => crate::localization::format(
            "graph.plan.flag_edge_full_scan",
            &[("table", &edge_table(plan, hop))],
        ),
        HopFlag::Misestimate { factor } => {
            let shown = if *factor >= 1.0 {
                *factor
            } else {
                1.0 / factor
            };
            crate::localization::format("graph.plan.flag_misestimate", &[("factor", &count(shown))])
        }
        HopFlag::EdgeNotFound => crate::localization::text("graph.plan.flag_edge_not_found"),
        HopFlag::Ambiguous => crate::localization::text("graph.plan.flag_ambiguous"),
    }
}

fn access_text(access: AccessKind) -> String {
    crate::localization::text(match access {
        AccessKind::FullScan => "graph.plan.access_full_scan",
        AccessKind::IndexSeek => "graph.plan.access_index_seek",
        AccessKind::Lookup => "graph.plan.access_lookup",
        AccessKind::Other => "graph.plan.access_other",
    })
}

/// The measurements line of one hop: operator, edge access, rows.
fn hop_detail(hop: &HopAnnotation) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(op) = &hop.operator {
        parts.push(op.clone());
    }
    if let Some(access) = hop.edge_access {
        parts.push(crate::localization::format(
            "graph.plan.edge_access",
            &[("access", &access_text(access))],
        ));
    }
    if let Some(e) = hop.estimated_rows {
        parts.push(crate::localization::format(
            "graph.plan.estimated_rows",
            &[("rows", &count(e))],
        ));
    }
    if let Some(a) = hop.actual_rows {
        parts.push(crate::localization::format(
            "graph.plan.actual_rows",
            &[("rows", &count(a))],
        ));
    }
    if hop.quantified {
        parts.push(crate::localization::text("graph.plan.quantified"));
    }
    parts.join(" · ")
}

/// The strip: a heading, then one clickable row per hop. `selected` is the
/// plan view's selected node; the hop that owns it is highlighted.
pub fn render_hops(
    plan: &ExecutionPlan,
    annotations: &PlanGraphAnnotations,
    selected: Option<i32>,
    on_select: impl Fn(i32, &mut Window, &mut App) + 'static,
    on_advice: impl Fn(HopEvidence, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let s = Theme::scaled;
    let on_select = Rc::new(on_select);
    // Offer index advice when some hop reads a whole edge table.
    let evidence = annotations.index_evidence(plan);
    let advice_button = evidence.iter().any(|e| e.full_scan).then(|| {
        Button::new("graph-hops-index-advice")
            .xsmall()
            .label(crate::localization::text("graph.plan.suggest_indexes"))
            .on_click(move |_, window, app| on_advice(HopEvidence(evidence.clone()), window, app))
    });
    let selected_hop = selected.and_then(|id| annotations.hop_for_node(id).map(|h| h.number));
    let rows = annotations.hops.iter().map(|hop| {
        // A hop that reads its whole edge table selects that read (the
        // slow part); otherwise the join that completes the hop.
        let target = if hop.flags.contains(&HopFlag::EdgeFullScan) {
            hop.edge_reads.first().copied().or(hop.completing_node)
        } else {
            hop.completing_node
        };
        let is_selected = selected_hop == Some(hop.number);
        let warn = hop
            .flags
            .iter()
            .any(|f| matches!(f, HopFlag::EdgeFullScan | HopFlag::Misestimate { .. }));
        let flags: Vec<String> = hop.flags.iter().map(|f| flag_text(plan, hop, f)).collect();
        let on_select = on_select.clone();
        let mut row = div()
            .id(("graph-hop", hop.number))
            .flex()
            .flex_col()
            .w_full()
            .gap(px(s(2.0)))
            .px(px(s(8.0)))
            .py(px(s(5.0)))
            .rounded(px(s(5.0)))
            .bg(if is_selected {
                Theme::selection()
            } else {
                gpui::transparent_black()
            })
            .hover(|style| style.bg(Theme::row_hover()))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(s(8.0)))
                    .items_baseline()
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(Theme::font_size_ratio(0.8)))
                            .text_color(Theme::accent())
                            .child(crate::localization::format(
                                "graph.plan.hop_label",
                                &[("number", &hop.number.to_string())],
                            )),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .font_family(Theme::editor_font_family())
                            .text_size(px(Theme::font_size_ratio(0.9)))
                            .text_color(Theme::text())
                            .child(hop.text.clone()),
                    ),
            )
            .child(
                div()
                    .whitespace_normal()
                    .text_size(px(Theme::font_size_ratio(0.82)))
                    .text_color(Theme::text_dim())
                    .child(hop_detail(hop)),
            )
            .children((!flags.is_empty()).then(|| {
                div()
                    .whitespace_normal()
                    .text_size(px(Theme::font_size_ratio(0.82)))
                    .text_color(if warn {
                        Theme::warning()
                    } else {
                        Theme::text_dim()
                    })
                    .child(flags.join(" · "))
            }));
        if let Some(id) = target {
            row = row
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, move |_, window, app| {
                    on_select(id, window, app)
                });
        }
        row
    });
    div()
        .flex()
        .flex_col()
        .flex_shrink_0()
        .w_full()
        .px(px(s(12.0)))
        .py(px(s(8.0)))
        .gap(px(s(2.0)))
        .border_b_1()
        .border_color(Theme::border())
        .child(
            div()
                .flex()
                .flex_row()
                .gap(px(s(8.0)))
                .items_baseline()
                .child(
                    div()
                        .text_size(px(Theme::font_size_ratio(0.85)))
                        .text_color(Theme::text_dim())
                        .child(crate::localization::text("graph.plan.heading")),
                )
                .child(
                    div()
                        .flex_1()
                        .text_size(px(Theme::font_size_ratio(0.78)))
                        .text_color(Theme::text_dim())
                        .child(crate::localization::text("graph.plan.hint")),
                )
                .children(advice_button),
        )
        .children(rows)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_services::plans::{PlanEdge, PlanNode};

    fn node(id: i32, op: &str, rel: Option<&str>) -> PlanNode {
        PlanNode {
            id,
            logical_op: op.into(),
            physical_op: op.into(),
            relation: rel.map(str::to_string),
            estimated_rows: 10.0,
            ..Default::default()
        }
    }

    fn knows_plan(statement: &str) -> ExecutionPlan {
        ExecutionPlan {
            statement_text: statement.into(),
            nodes: vec![
                node(1, "Hash Join", None),
                node(2, "Hash Join", None),
                node(3, "Seq Scan", Some("Knows")),
                node(4, "Seq Scan", Some("Person")),
                node(5, "Seq Scan", Some("Person")),
            ],
            edges: [(1, 2), (2, 3), (2, 4), (1, 5)]
                .iter()
                .map(|&(from_node, to_node)| PlanEdge { from_node, to_node })
                .collect(),
            dialect: Some(sqlly_services::plans::PlanDialect::Postgres),
            ..Default::default()
        }
    }

    #[test]
    fn annotates_graph_statements_only() {
        let sql = "SELECT * FROM cypher('g', $$ MATCH (a:Person)-[k:Knows]->(b:Person) RETURN b $$) AS (b agtype)";
        let ann = annotate(&knows_plan(sql), None).expect("graph statement");
        assert_eq!(ann.hops.len(), 1);
        assert_eq!(ann.hops[0].completing_node, Some(1));
        // Falls back to the batch text when the plan has none.
        assert!(annotate(&knows_plan(""), Some(sql)).is_some());
        assert!(annotate(&knows_plan("SELECT 1"), None).is_none());
        assert!(annotate(&knows_plan(""), None).is_none());
    }

    #[test]
    fn digits_group_by_three() {
        assert_eq!(group_digits(0, ','), "0");
        assert_eq!(group_digits(999, ','), "999");
        assert_eq!(group_digits(1000, ','), "1,000");
        assert_eq!(group_digits(1234567, '.'), "1.234.567");
    }

    #[test]
    fn details_and_flags_read_as_text() {
        let sql = "SELECT * FROM cypher('g', $$ MATCH (a:Person)-[k:Knows]->(b:Person) RETURN b $$) AS (b agtype)";
        let plan = knows_plan(sql);
        let ann = annotate(&plan, None).unwrap();
        let hop = &ann.hops[0];
        let detail = hop_detail(hop);
        assert!(detail.starts_with("Hash Join · "), "{detail}");
        assert!(detail.contains("10"), "{detail}");
        let full = flag_text(&plan, hop, &HopFlag::EdgeFullScan);
        assert!(full.contains("Knows"), "{full}");
        let mis = flag_text(&plan, hop, &HopFlag::Misestimate { factor: 0.05 });
        assert!(mis.contains("20"), "{mis}");
    }
}
