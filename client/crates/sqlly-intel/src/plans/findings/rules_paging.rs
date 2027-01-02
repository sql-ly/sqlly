//! A page far into a sorted list: the server produces every row before it
//! and throws them away.

use super::facts::{Ctx, Op, count, ms};
use super::strings::Template;
use super::{Draft, FindingConfidence as C, FindingKind as K, FindingSeverity as S};
use crate::plans::PlanDialect;

pub(super) const TEMPLATES: &[Template] = &[
    (
        "large_offset.skipped.summary",
        "{operator} received {rows_read} rows and returned {rows_returned}: the rest were read only to be skipped.",
        "summary: a LIMIT with a large OFFSET",
    ),
    (
        "large_offset.skipped.why",
        "OFFSET does not jump ahead. The server produces every row before the page, in order, and discards it, so each later page takes longer than the one before.",
        "why a large OFFSET costs time",
    ),
    (
        "large_offset.skipped.action",
        "Continue from the last row already shown in place of counting rows: keep its sort key and ask for the rows after it (WHERE sort_key > last_value ORDER BY sort_key), with an index on the sort columns. End the sort with a unique column so no row is repeated or missed.",
        "action for a large OFFSET",
    ),
];

/// Fewer skipped rows than this are not worth a rewrite.
const MIN_SKIPPED: f64 = 5_000.0;

pub(super) fn run(ctx: &Ctx<'_>, drafts: &mut Vec<Draft>) {
    // Only measured rows tell: an estimated plan shows what the input could
    // produce, not where the limit stopped it. Vectorised engines hand over
    // whole blocks, so there the surplus is not an offset.
    let measured = ctx.has_actuals()
        && matches!(
            ctx.dialect,
            PlanDialect::Postgres
                | PlanDialect::SqlServer
                | PlanDialect::MySql
                | PlanDialect::Oracle
        );
    if !measured {
        return;
    }
    for position in 0..ctx.len() {
        if ctx.op(position) != Op::Limit
            || !ctx.executed(position)
            || ctx.executions(position).is_some()
        {
            continue;
        }
        // With one ordered input, what came in and did not go out was
        // skipped.
        let [input] = ctx.kids(position) else {
            continue;
        };
        let (Some(read), Some(kept)) = (ctx.m(*input).rows_out, ctx.m(position).rows_out) else {
            continue;
        };
        let skipped = read - kept;
        if skipped < MIN_SKIPPED || skipped < read * 0.9 {
            continue;
        }
        let heavy = ctx.share(position).is_some_and(|share| share >= 0.25);
        drafts.push(
            Draft::new(
                K::LargeOffset,
                if heavy { S::Warning } else { S::Info },
                C::Medium,
                "skipped",
                vec![
                    ("operator", ctx.title(position)),
                    ("rows_read", count(read)),
                    ("rows_returned", count(kept)),
                ],
            )
            .at(position)
            .ev("rows_read", count(read))
            .ev("rows_returned", count(kept))
            .ev_opt("time", ctx.m(position).inclusive_time_ms.map(ms)),
        );
    }
}
