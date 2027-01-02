//! The indexes a plan asks for, as data. The findings turn the same wishes
//! into text for one plan; a caller that looks at many plans merges them
//! first.

use super::advice::{IndexAdvice, index_advice};
use super::facts::Ctx;
use super::{FindingImpact, run_rules};
use crate::plans::ExecutionPlan;
use crate::plans::context::{PlanContext, needs_resolution, plan_with_context};

/// One index that would serve one step of a plan.
#[derive(Debug, Clone, PartialEq)]
pub struct IndexWish {
    pub schema: Option<String>,
    pub table: String,
    /// Key columns in order.
    pub key: Vec<String>,
    /// Key columns the statement wants sorted downwards.
    pub descending: Vec<String>,
    pub include: Vec<String>,
    pub node_id: Option<i32>,
    /// Share of the statement spent in the step the index would serve.
    pub impact: Option<FindingImpact>,
    /// The schema already has an index that fits, by name: another one would
    /// not help.
    pub exists: Option<String>,
}

/// Indexes the plan's findings ask for. Indexes on expressions are left out,
/// and so is any table known only by an alias, because neither can be merged
/// with the wishes of another plan.
pub fn index_wishes(plan: &ExecutionPlan, context: &PlanContext<'_>) -> Vec<IndexWish> {
    if needs_resolution(plan) {
        wishes(&plan_with_context(plan, context), context)
    } else {
        wishes(plan, context)
    }
}

fn wishes(plan: &ExecutionPlan, context: &PlanContext<'_>) -> Vec<IndexWish> {
    if plan.nodes.is_empty() && plan.warnings.is_empty() {
        return Vec::new();
    }
    let ctx = Ctx::new(plan, context.schema.filter(|schema| !schema.is_empty()));
    let mut out: Vec<IndexWish> = Vec::new();
    for draft in run_rules(&ctx) {
        let Some(index) = draft
            .index
            .as_ref()
            .filter(|index| index.expression.is_none() && !index.alias_only)
        else {
            continue;
        };
        let (key, include, exists) = match index_advice(&ctx, index) {
            IndexAdvice::Create(built) => (built.key, built.include, None),
            IndexAdvice::Exists(name) => (Vec::new(), Vec::new(), Some(name)),
            IndexAdvice::None => continue,
        };
        let impact = draft.share.or_else(|| {
            let node = draft.node?;
            Some(FindingImpact {
                share: ctx.share(node)?.clamp(0.0, 1.0),
                basis: ctx.basis()?,
                time_ms: None,
                optimizer_estimate: false,
            })
        });
        out.push(IndexWish {
            schema: index.schema.clone(),
            table: index.table.clone(),
            descending: index
                .sort
                .iter()
                .filter(|(column, down)| {
                    *down && key.iter().any(|name| name.eq_ignore_ascii_case(column))
                })
                .map(|(column, _)| column.clone())
                .collect(),
            key,
            include,
            node_id: draft.node.map(|node| ctx.node(node).id),
            impact,
            exists,
        });
    }
    out
}
