//! Rules for the engines whose plans carry their own evidence: CockroachDB,
//! Trino and Spark (which have no PostgreSQL-style operator classification),
//! and DuckDB's filtered scans.
//!
//! Each rule fires only on something the plan states outright: a
//! `spans: FULL SCAN` line, an `Input` and `Filtered` figure, an empty
//! `PushedFilters` list, an estimated next to an actual cardinality. None of
//! them borrows advice written for another engine.

use super::facts::{Ctx, Op, count, ms, pct, ratio};
use super::strings::{Args, Template};
use super::{Draft, FindingConfidence as C, FindingKind as K, FindingSeverity as S};
use crate::plans::PlanDialect;
use crate::plans::analysis::engine_text;
use crate::plans::import::PlanEngine;
use crate::plans::warning::PlanWarning;

pub(super) const TEMPLATES: &[Template] = &[
    // ---- table_scan (CockroachDB)
    (
        "table_scan.cockroach_filtered.summary",
        "The scan of {table} reads all {rows_read} rows (spans: FULL SCAN) and the filter keeps {rows_kept} ({kept_percent}).",
        "summary: CockroachDB full scan under a filter that discards most rows, measured",
    ),
    (
        "table_scan.cockroach_filtered.why",
        "A full scan reads every row of the table from the key-value layer, so the work grows with the table and not with the rows the query returns.",
        "why a CockroachDB full scan under a selective filter costs, in the finding with measured rows",
    ),
    (
        "table_scan.cockroach_filtered.action",
        "Create an index whose leading columns are the ones the filter compares, and list the other columns the query reads in its STORING clause so the index covers the query. EXPLAIN prints an index recommendation under the plan when CockroachDB can work one out.",
        "action for a CockroachDB full scan under a selective filter, in the finding with measured rows",
    ),
    (
        "table_scan.cockroach_estimated.summary",
        "CockroachDB expects to read all {rows_read} rows of {table} (spans: FULL SCAN) and keep about {rows_kept}.",
        "summary: CockroachDB full scan under a filter that discards most rows, from estimates",
    ),
    (
        "table_scan.cockroach_estimated.why",
        "A full scan reads every row of the table from the key-value layer, so the work grows with the table and not with the rows the query returns.",
        "why a CockroachDB full scan under a selective filter costs, in the finding from estimated row counts",
    ),
    (
        "table_scan.cockroach_estimated.action",
        "Create an index whose leading columns are the ones the filter compares, and list the other columns the query reads in its STORING clause so the index covers the query. EXPLAIN prints an index recommendation under the plan when CockroachDB can work one out.",
        "action for a CockroachDB full scan under a selective filter, in the finding from estimated row counts",
    ),
    // ---- filter_discards_rows (Trino)
    (
        "filter_discards_rows.trino_scan.summary",
        "{operator} received {rows_read} rows from the connector and its filter kept {rows_kept} ({kept_percent}).",
        "summary: Trino ScanFilter or ScanFilterProject whose filter removed most of the rows the connector returned",
    ),
    (
        "filter_discards_rows.trino_scan.why",
        "The filter ran inside Trino after the connector had produced the rows, so all {rows_read} rows were read and decoded to find the ones that match.",
        "why a Trino filter over connector rows costs",
    ),
    (
        "filter_discards_rows.trino_scan.action",
        "Check whether the connector can apply this condition itself: through a partition or bucketing column for Hive, Iceberg and Delta Lake tables, or as a predicate the source database evaluates for JDBC connectors. Compare the column directly, with no function or cast around it, so the condition can be pushed down.",
        "action for a Trino filter over connector rows",
    ),
    // ---- non_sargable (Spark)
    (
        "non_sargable.spark_not_pushed.summary",
        "The scan of {table} filters on {filter}, and none of it is pushed to the {format} reader.",
        "summary: Spark file scan with DataFilters but no matching PushedFilters; {format} is Parquet or ORC",
    ),
    (
        "non_sargable.spark_not_pushed.why",
        "Spark can skip row groups using the file's minimum and maximum statistics only for conditions it pushes to the reader. This condition is evaluated after the rows are read, so every row group is read.",
        "why a Spark filter that is not pushed down costs",
    ),
    (
        "non_sargable.spark_not_pushed.action",
        "Compare the column itself with a literal of the column's type. A function or cast around the column, or a literal of another type that makes Spark cast the column, keeps the condition out of PushedFilters.",
        "action for a Spark filter that is not pushed down",
    ),
    // ---- estimate_mismatch (DuckDB)
    (
        "estimate_mismatch.duckdb_scan.summary",
        "DuckDB estimated {estimated_rows} rows from the filtered scan of {table} and {actual_rows} came out, off by a factor of {factor}.",
        "summary: DuckDB filtered table scan whose estimated cardinality is far from the actual one",
    ),
    (
        "estimate_mismatch.duckdb_scan.why",
        "DuckDB chooses the join order, and which input of each hash join to build the hash table from, by these estimates. An estimate this far off can put the larger input on the build side.",
        "why a wrong DuckDB scan estimate matters",
    ),
    (
        "estimate_mismatch.duckdb_scan.action",
        "Check the joins above this scan: the build side of a hash join, its right-hand input in DuckDB's own plan output, should be the smaller one. If it is not, write the filtered rows to a temporary table first and join that, so the real row count is known when the join is planned.",
        "action for a wrong DuckDB scan estimate",
    ),
    // ---- partition_pruning (Snowflake)
    (
        "partition_pruning.snowflake_unpruned_scan.summary",
        "The scan of {table} reads {partitions_scanned} of {partitions_total} micro-partitions ({pruned_percent} pruned).",
        "summary: Snowflake TableScan reading almost all or all micro-partitions of a large table",
    ),
    (
        "partition_pruning.snowflake_unpruned_scan.why",
        "Snowflake prunes micro-partitions using per-column min/max metadata. Scanning nearly every micro-partition drives up I/O time and virtual warehouse credit usage.",
        "why an unpruned Snowflake micro-partition scan costs",
    ),
    (
        "partition_pruning.snowflake_unpruned_scan.action",
        "Filter on a selective leading clustering column without wrapping it in a function, or define a clustering key on {table} (ALTER TABLE {table} CLUSTER BY (...)) matching your most common filter predicates.",
        "action for an unpruned Snowflake micro-partition scan",
    ),
    // ---- spill (Snowflake remote & local)
    (
        "spill.snowflake_remote_spill.summary",
        "{operator} spilled {spilled} to remote cloud storage.",
        "summary: Snowflake operator spilling intermediate data to remote object storage",
    ),
    (
        "spill.snowflake_remote_spill.why",
        "Remote storage spill happens after both node memory and local SSD fill up, adding severe network I/O latency and inflating warehouse runtime and credit cost.",
        "why Snowflake remote storage spill costs",
    ),
    (
        "spill.snowflake_remote_spill.action",
        "Scale up the virtual warehouse for more per-node memory and local SSD, or reduce intermediate volume by filtering earlier, projecting fewer columns, and removing unneeded ORDER BY or wide GROUP BY keys.",
        "action for Snowflake remote storage spill",
    ),
    (
        "spill.snowflake_local_spill.summary",
        "{operator} spilled {spilled} to local SSD storage.",
        "summary: Snowflake operator spilling intermediate data to local warehouse SSD",
    ),
    (
        "spill.snowflake_local_spill.why",
        "When an operator's working set exceeds warehouse node RAM, Snowflake spills to local SSD, slowing sorts, joins, and high-cardinality aggregations.",
        "why Snowflake local SSD spill costs",
    ),
    (
        "spill.snowflake_local_spill.action",
        "Narrow the columns carried into {operator} and filter rows earlier, or run the query on a larger virtual warehouse if the working set cannot be reduced.",
        "action for Snowflake local SSD spill",
    ),
    // ---- spill (BigQuery shuffle)
    (
        "spill.bigquery_shuffle_spill.summary",
        "Stage {operator} spilled {spilled} of shuffle data to disk.",
        "summary: BigQuery stage whose shuffleOutputBytesSpilled is greater than zero",
    ),
    (
        "spill.bigquery_shuffle_spill.why",
        "BigQuery shuffle spill occurs when intermediate stage output exceeds in-memory shuffle capacity, increasing slot time and wall-clock latency.",
        "why BigQuery shuffle spill costs",
    ),
    (
        "spill.bigquery_shuffle_spill.action",
        "Filter rows and drop unused columns before the join or aggregation, and check for skewed keys or high-cardinality GROUP BY columns.",
        "action for BigQuery shuffle spill",
    ),
    // ---- parallel_skew (BigQuery worker skew)
    (
        "parallel_skew.bigquery_worker_skew.summary",
        "Stage {operator} has skewed worker execution ({detail}).",
        "summary: BigQuery stage where one worker's compute or wait ratio is much higher than the average worker",
    ),
    (
        "parallel_skew.bigquery_worker_skew.why",
        "A few straggler workers process far more rows than the rest, keeping the entire stage waiting on the slowest shard.",
        "why BigQuery worker skew costs",
    ),
    (
        "parallel_skew.bigquery_worker_skew.action",
        "Check for hot keys (such as NULL or default sentinel values) in JOIN, GROUP BY, or PARTITION BY clauses; filter them out early or salt skewed join keys.",
        "action for BigQuery worker skew",
    ),
    // ---- join_fanout (BigQuery cartesian / row explosion)
    (
        "join_fanout.bigquery_cartesian_join.summary",
        "Stage {operator} multiplied row volume ({detail}).",
        "summary: BigQuery stage with a cross join or large recordsWritten-to-recordsRead explosion",
    ),
    (
        "join_fanout.bigquery_cartesian_join.why",
        "A cross join or many-to-many join expands intermediate rows dramatically, inflating shuffle bytes, slot milliseconds, and risk of shuffle spill.",
        "why a BigQuery cartesian or fanout join costs",
    ),
    (
        "join_fanout.bigquery_cartesian_join.action",
        "Verify the join predicate includes selective equality keys on both sides, or deduplicate and pre-aggregate the inputs before joining.",
        "action for a BigQuery cartesian or fanout join",
    ),
    // ---- join_fanout (Redshift distribution tags)
    (
        "join_fanout.redshift_bcast_inner.summary",
        "{operator} broadcasts the inner table to every slice (DS_BCAST_INNER).",
        "summary: Redshift join with DS_BCAST_INNER distribution",
    ),
    (
        "join_fanout.redshift_bcast_inner.why",
        "Broadcasting copies the entire inner result across the cluster network to every compute slice, which is expensive when the inner side is large.",
        "why Redshift DS_BCAST_INNER costs",
    ),
    (
        "join_fanout.redshift_bcast_inner.action",
        "Align DISTKEY on the join column for both tables to get a co-located DS_DIST_NONE join, or set DISTSTYLE ALL if the inner table is a small, slowly changing dimension.",
        "action for Redshift DS_BCAST_INNER",
    ),
    (
        "join_fanout.redshift_dist_both.summary",
        "{operator} redistributes both join inputs across slices (DS_DIST_BOTH).",
        "summary: Redshift join with DS_DIST_BOTH distribution",
    ),
    (
        "join_fanout.redshift_dist_both.why",
        "Neither input is distributed on the join key, so Redshift hashes and ships both sides over the network before joining.",
        "why Redshift DS_DIST_BOTH costs",
    ),
    (
        "join_fanout.redshift_dist_both.action",
        "Set matching DISTKEYs on the join column for both tables so matching rows live on the same slice (DS_DIST_NONE).",
        "action for Redshift DS_DIST_BOTH",
    ),
    (
        "join_fanout.redshift_dist_all_none.summary",
        "{operator} joins a DISTSTYLE ALL outer table with a co-located inner table (DS_DIST_ALL_NONE).",
        "summary: Redshift join with DS_DIST_ALL_NONE distribution",
    ),
    (
        "join_fanout.redshift_dist_all_none.why",
        "No network redistribution occurs during the join, but DISTSTYLE ALL duplicates the outer table on every node, increasing storage and load cost if that table is large.",
        "why Redshift DS_DIST_ALL_NONE matters",
    ),
    (
        "join_fanout.redshift_dist_all_none.action",
        "Confirm the outer table is a small dimension table; if it is large or frequently updated, switch it to DISTSTYLE KEY on the join column.",
        "action for Redshift DS_DIST_ALL_NONE",
    ),
];

pub(super) fn run(ctx: &Ctx<'_>, drafts: &mut Vec<Draft>) {
    for position in 0..ctx.len() {
        if !ctx.executed(position) {
            continue;
        }
        match ctx.engine {
            PlanEngine::CockroachDb => cockroach_full_scan(ctx, position, drafts),
            PlanEngine::Trino => trino_scan_filter(ctx, position, drafts),
            PlanEngine::Spark | PlanEngine::Databricks => {
                spark_cross_join(ctx, position, drafts);
                spark_filter_not_pushed(ctx, position, drafts);
            }
            PlanEngine::DuckDb => duckdb_scan_estimate(ctx, position, drafts),
            PlanEngine::Snowflake => {
                snowflake_unpruned_scan(ctx, position, drafts);
                snowflake_disk_spill(ctx, position, drafts);
            }
            PlanEngine::BigQuery => {
                bigquery_shuffle_spill(ctx, position, drafts);
                bigquery_worker_skew(ctx, position, drafts);
                bigquery_cartesian_join(ctx, position, drafts);
            }
            PlanEngine::Redshift | PlanEngine::Postgres => {
                redshift_distribution(ctx, position, drafts);
            }
            _ => {}
        }
    }
}

fn kept_percent(read: f64, kept: f64) -> String {
    if read <= 0.0 {
        return "0%".to_string();
    }
    let percent = kept / read * 100.0;
    if percent <= 0.0 {
        "0%".to_string()
    } else if percent < 0.01 {
        crate::plans::phrases::styled("<0.01%".to_string())
    } else if percent < 1.0 {
        crate::plans::phrases::styled(format!("{percent:.2}%"))
    } else {
        format!("{percent:.0}%")
    }
}

/// A CockroachDB `scan` with `spans: FULL SCAN` whose rows a filter then
/// mostly throws away.
fn cockroach_full_scan(ctx: &Ctx<'_>, position: usize, drafts: &mut Vec<Draft>) {
    let node = ctx.node(position);
    if !node
        .property("spans")
        .is_some_and(|spans| spans.starts_with("FULL SCAN"))
    {
        return;
    }
    let Some(rel) = ctx.rel(position) else {
        return;
    };
    // The recommendation CockroachDB printed is the better finding.
    let recommended = ctx.plan.warnings.iter().any(|warning| {
        matches!(warning, PlanWarning::MissingIndex(missing)
            if missing.table.eq_ignore_ascii_case(&rel.name))
    });
    if recommended {
        return;
    }
    // The filter is on the scan itself or on a `filter` operator directly
    // above it.
    let own = ctx.a(position).filter.as_ref().map(|f| f.text.clone());
    let above = ctx.up(position).filter(|parent| {
        ctx.kids(*parent).len() == 1
            && ctx.op_name(*parent).starts_with("FILTER")
            && ctx.a(*parent).filter.is_some()
    });
    let (top, filter) = match (own, above) {
        (Some(filter), _) => (position, filter),
        (None, Some(parent)) => {
            let Some(filter) = ctx.a(parent).filter.as_ref().map(|f| f.text.clone()) else {
                return;
            };
            (parent, filter)
        }
        (None, None) => return,
    };
    let measured = if top == position {
        node.rows_read.zip(ctx.m(position).rows_out)
    } else {
        ctx.m(position).rows_out.zip(ctx.m(top).rows_out)
    };
    let estimated = if top == position {
        None
    } else {
        ctx.m(position)
            .estimated_rows
            .zip(ctx.m(top).estimated_rows)
    };
    let (variant, read, kept, confidence) = match (measured, estimated) {
        (Some((read, kept)), _) => ("cockroach_filtered", read, kept, C::High),
        (None, Some((read, kept))) => ("cockroach_estimated", read, kept, C::Medium),
        (None, None) => return,
    };
    if read < 1_000.0 || kept > read * 0.1 {
        return;
    }
    let severity =
        if variant == "cockroach_filtered" && ctx.share(top).is_some_and(|share| share >= 0.3) {
            S::Warning
        } else {
            S::Info
        };
    let args: Args = vec![
        ("table", rel.display()),
        ("rows_read", count(read)),
        ("rows_kept", count(kept)),
        ("kept_percent", kept_percent(read, kept)),
    ];
    let mut draft = Draft::new(K::TableScan, severity, confidence, variant, args)
        .at(top)
        .also(position)
        .ev("table", rel.display())
        .ev_opt("index", ctx.a(position).index.clone())
        .ev("filter", filter);
    if variant == "cockroach_filtered" {
        draft = draft
            .ev("rows_read", count(read))
            .ev("rows_returned", count(kept));
        if ctx.timed {
            draft = draft.ev_opt("time", ctx.m(top).inclusive_time_ms.map(ms));
        }
    } else {
        draft = draft
            .ev("estimated_rows", count(read))
            .note("common.note.estimated_only", &[]);
    }
    drafts.push(draft);
}

/// A Trino `ScanFilter` / `ScanFilterProject` whose `Input` is large and
/// whose filter removed nearly all of it.
fn trino_scan_filter(ctx: &Ctx<'_>, position: usize, drafts: &mut Vec<Draft>) {
    if !ctx.op_name(position).starts_with("SCANFILTER") {
        return;
    }
    let node = ctx.node(position);
    let Some(filter) = ctx.a(position).filter.as_ref().map(|f| f.text.clone()) else {
        return;
    };
    let (Some(read), Some(removed)) = (node.rows_read, node.rows_removed_by_filter) else {
        return;
    };
    let Some(rel) = ctx.rel(position) else {
        return;
    };
    if read < 10_000.0 || removed < read * 0.9 {
        return;
    }
    let kept = (read - removed).max(0.0);
    let severity = if ctx.share(position).is_some_and(|share| share >= 0.3) {
        S::Warning
    } else {
        S::Info
    };
    let args: Args = vec![
        ("operator", ctx.title(position)),
        ("rows_read", count(read)),
        ("rows_kept", count(kept)),
        ("kept_percent", kept_percent(read, kept)),
    ];
    let mut draft = Draft::new(K::FilterDiscardsRows, severity, C::High, "trino_scan", args)
        .at(position)
        .ev("table", rel.display())
        .ev("filter", filter)
        .ev("rows_read", count(read))
        .ev("rows_returned", count(kept))
        .ev("rows_removed", count(removed));
    if ctx.timed {
        draft = draft.ev_opt("time", ctx.m(position).inclusive_time_ms.map(ms));
    } else {
        draft = draft.ev_opt("cost_share", ctx.share(position).map(pct));
    }
    drafts.push(draft);
}

/// Spark's `CartesianProduct`, or a `BroadcastNestedLoopJoin` with no
/// condition: every row of one input is paired with every row of the other.
fn spark_cross_join(ctx: &Ctx<'_>, position: usize, drafts: &mut Vec<Draft>) {
    let name = ctx.op_name(position);
    if !(name.starts_with("CARTESIANPRODUCT") || name.starts_with("BROADCASTNESTEDLOOPJOIN")) {
        return;
    }
    let node = ctx.node(position);
    let has_condition = ctx.a(position).join_predicate.is_some()
        || node.filter.as_deref().is_some_and(|f| !f.trim().is_empty());
    // An outer, semi or anti nested loop join always carries a condition
    // or is an existence test; only an inner or cross pairing is a product.
    let join_type = node.join_type.as_deref().unwrap_or("").to_ascii_lowercase();
    let pairing =
        join_type.is_empty() || join_type.contains("inner") || join_type.contains("cross");
    if has_condition || !pairing || ctx.kids(position).len() != 2 {
        return;
    }
    let args: Args = vec![("operator", ctx.title(position))];
    drafts.push(Draft::new(K::NoJoin, S::Info, C::Medium, "unknown", args).at(position));
}

/// Entries of a Spark bracketed list such as `[isnotnull(id#5L), (id#5L = 42)]`.
fn spark_list(text: &str) -> Vec<String> {
    let inner = text.trim();
    let inner = inner.strip_prefix('[').unwrap_or(inner);
    let inner = inner.strip_suffix(']').unwrap_or(inner);
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut current = String::new();
    for c in inner.chars() {
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' => depth -= 1,
            ',' if depth == 0 => {
                out.push(current.trim().to_string());
                current.clear();
                continue;
            }
            _ => {}
        }
        current.push(c);
    }
    out.push(current.trim().to_string());
    out.retain(|entry| !entry.is_empty());
    out
}

/// A Spark Parquet or ORC scan that filters rows (`DataFilters`) without
/// handing any of the comparison to the reader (`PushedFilters`).
fn spark_filter_not_pushed(ctx: &Ctx<'_>, position: usize, drafts: &mut Vec<Draft>) {
    let node = ctx.node(position);
    let (Some(data), Some(pushed)) = (node.property("DataFilters"), node.property("PushedFilters"))
    else {
        return;
    };
    // A truncated list (`...`) proves nothing about what was pushed.
    if data.contains("...") || pushed.contains("...") {
        return;
    }
    let format = match node.property("Format") {
        Some(format) if format.eq_ignore_ascii_case("parquet") => "Parquet",
        Some(format) if format.eq_ignore_ascii_case("orc") => "ORC",
        _ => return,
    };
    let conditions: Vec<String> = spark_list(data)
        .into_iter()
        .filter(|entry| !entry.to_ascii_lowercase().starts_with("isnotnull("))
        .collect();
    let pushed_conditions = spark_list(pushed)
        .into_iter()
        .filter(|entry| !entry.starts_with("IsNotNull("))
        .count();
    if conditions.is_empty() || pushed_conditions > 0 {
        return;
    }
    let Some(rel) = ctx.rel(position) else {
        return;
    };
    let filter = conditions
        .iter()
        .map(|condition| engine_text(PlanEngine::Spark, condition))
        .collect::<Vec<_>>()
        .join(" AND ");
    let args: Args = vec![
        ("table", rel.display()),
        ("filter", filter.clone()),
        ("format", format.to_string()),
    ];
    drafts.push(
        Draft::new(K::NonSargable, S::Info, C::Medium, "spark_not_pushed", args)
            .at(position)
            .no_impact()
            .ev("table", rel.display())
            .ev("filter", filter),
    );
}

/// A DuckDB table scan with a pushed-down filter, below a join, that
/// returned at least ten times the rows DuckDB estimated.
fn duckdb_scan_estimate(ctx: &Ctx<'_>, position: usize, drafts: &mut Vec<Draft>) {
    if ctx.dialect != PlanDialect::DuckDb || ctx.op(position) != Op::FullScan {
        return;
    }
    let Some(filter) = ctx.a(position).filter.as_ref().map(|f| f.text.clone()) else {
        return;
    };
    let metrics = ctx.m(position);
    let (Some(estimated), Some(actual)) = (
        metrics.estimated_rows.filter(|rows| *rows > 0.0),
        metrics.rows_out,
    ) else {
        return;
    };
    // Only an underestimate is reported: it is the direction that makes
    // DuckDB build a hash table from an input far larger than it planned
    // for. An overestimate costs at most a cautious join order.
    let factor = actual / estimated.max(1.0);
    if factor < 10.0 || actual < 10_000.0 {
        return;
    }
    // The estimate matters where a join is planned from it.
    if !ctx
        .ancestors(position)
        .into_iter()
        .any(|at| ctx.op(at).is_join())
    {
        return;
    }
    let Some(rel) = ctx.rel(position) else {
        return;
    };
    let args: Args = vec![
        ("table", rel.display()),
        ("estimated_rows", count(estimated)),
        ("actual_rows", count(actual)),
        ("factor", ratio(factor)),
    ];
    drafts.push(
        Draft::new(K::EstimateMismatch, S::Info, C::Medium, "duckdb_scan", args)
            .at(position)
            .no_impact()
            .ev("table", rel.display())
            .ev("filter", filter)
            .ev("estimated_rows", count(estimated))
            .ev("actual_rows", count(actual)),
    );
}

/// Snowflake micro-partition scan reading all or nearly all partitions on a
/// table with more than 100 micro-partitions.
fn snowflake_unpruned_scan(ctx: &Ctx<'_>, position: usize, drafts: &mut Vec<Draft>) {
    let node = ctx.node(position);
    let (Some(scanned), Some(total)) = (node.partitions_scanned, node.partitions_total) else {
        return;
    };
    if total <= 100 || (scanned as f64 / total as f64) < 0.90 {
        return;
    }
    let table = ctx
        .rel(position)
        .map(|rel| rel.display())
        .or_else(|| node.relation.clone())
        .unwrap_or_else(|| ctx.title(position));
    let pruned_pct = (total.saturating_sub(scanned) as f64 / total as f64) * 100.0;
    let severity = if scanned >= total || total >= 1_000 {
        S::Warning
    } else {
        S::Info
    };
    let confidence = if ctx.plan.has_actuals {
        C::High
    } else {
        C::Medium
    };
    let args: Args = vec![
        ("table", table.clone()),
        ("partitions_scanned", scanned.to_string()),
        ("partitions_total", total.to_string()),
        ("pruned_percent", format!("{pruned_pct:.1}%")),
    ];
    let mut draft = Draft::new(
        K::PartitionPruning,
        severity,
        confidence,
        "snowflake_unpruned_scan",
        args,
    )
    .at(position)
    .ev("table", table)
    .ev("partitions", format!("{scanned} / {total}"));
    if !ctx.plan.has_actuals {
        draft = draft.note("common.note.estimated_only", &[]);
    }
    drafts.push(draft);
}

/// Snowflake operator spilling intermediate data to remote cloud storage
/// (critical) or local warehouse SSD (warning).
fn snowflake_disk_spill(ctx: &Ctx<'_>, position: usize, drafts: &mut Vec<Draft>) {
    let node = ctx.node(position);
    if let Some(remote) = node.property("spilledRemoteBytes") {
        let args: Args = vec![
            ("operator", ctx.title(position)),
            ("spilled", remote.to_string()),
        ];
        drafts.push(
            Draft::new(
                K::Spill,
                S::Critical,
                C::High,
                "snowflake_remote_spill",
                args,
            )
            .at(position)
            .ev("disk", remote.to_string()),
        );
        return;
    }
    if let Some(local) = node.property("spilledLocalBytes") {
        let args: Args = vec![
            ("operator", ctx.title(position)),
            ("spilled", local.to_string()),
        ];
        drafts.push(
            Draft::new(K::Spill, S::Warning, C::High, "snowflake_local_spill", args)
                .at(position)
                .ev("disk", local.to_string()),
        );
    }
}

/// BigQuery stage with non-zero `shuffleOutputBytesSpilled`.
fn bigquery_shuffle_spill(ctx: &Ctx<'_>, position: usize, drafts: &mut Vec<Draft>) {
    let node = ctx.node(position);
    let Some(spill) = node.spill.as_ref() else {
        return;
    };
    let spilled = node
        .property("shuffleOutputBytesSpilled")
        .map(str::to_string)
        .or_else(|| spill.written_kb.map(super::facts::mem_kb))
        .unwrap_or_else(|| "data".to_string());
    let args: Args = vec![
        ("operator", ctx.title(position)),
        ("spilled", spilled.clone()),
    ];
    drafts.push(
        Draft::new(
            K::Spill,
            S::Warning,
            C::High,
            "bigquery_shuffle_spill",
            args,
        )
        .at(position)
        .ev("disk", spilled),
    );
}

/// BigQuery stage whose worker max-to-avg compute or wait ratio indicates skew.
fn bigquery_worker_skew(ctx: &Ctx<'_>, position: usize, drafts: &mut Vec<Draft>) {
    let node = ctx.node(position);
    let skew_msg = node.warnings.iter().find_map(|w| match w {
        PlanWarning::Other(msg) if msg.to_ascii_lowercase().contains("skew") => Some(msg.as_str()),
        _ => None,
    });
    let Some(detail) = skew_msg else {
        return;
    };
    let args: Args = vec![
        ("operator", ctx.title(position)),
        ("detail", detail.to_string()),
    ];
    let mut draft = Draft::new(
        K::ParallelSkew,
        S::Warning,
        C::High,
        "bigquery_worker_skew",
        args,
    )
    .at(position);
    if let (Some(planned), Some(launched)) = (node.workers_planned, node.workers_launched) {
        draft = draft.ev("workers", format!("{launched} / {planned}"));
    }
    drafts.push(draft);
}

/// BigQuery stage with a cross join or large `recordsWritten` vs `recordsRead`
/// row explosion.
fn bigquery_cartesian_join(ctx: &Ctx<'_>, position: usize, drafts: &mut Vec<Draft>) {
    let node = ctx.node(position);
    let explosion_msg = node.warnings.iter().find_map(|w| match w {
        PlanWarning::Other(msg)
            if msg.to_ascii_lowercase().contains("explosion")
                || msg.to_ascii_lowercase().contains("cross join") =>
        {
            Some(msg.as_str())
        }
        _ => None,
    });
    let has_no_join_pred = node
        .warnings
        .iter()
        .any(|w| matches!(w, PlanWarning::NoJoinPredicate));
    if explosion_msg.is_none() && !has_no_join_pred {
        return;
    }
    let detail = explosion_msg
        .unwrap_or("cross join with no join predicate")
        .to_string();
    let severity = if has_no_join_pred {
        S::Critical
    } else {
        S::Warning
    };
    let args: Args = vec![("operator", ctx.title(position)), ("detail", detail)];
    let mut draft = Draft::new(
        K::JoinFanout,
        severity,
        C::High,
        "bigquery_cartesian_join",
        args,
    )
    .at(position);
    if let Some(read) = node.rows_read {
        draft = draft.ev("rows_read", count(read));
    }
    if let Some(written) = node.actual_rows_total() {
        draft = draft.ev("rows_returned", count(written));
    }
    drafts.push(draft);
}

/// Amazon Redshift join distribution tags: `DS_BCAST_INNER`, `DS_DIST_BOTH`,
/// and `DS_DIST_ALL_NONE`.
fn redshift_distribution(ctx: &Ctx<'_>, position: usize, drafts: &mut Vec<Draft>) {
    let node = ctx.node(position);
    let Some(dist) = node.property("Distribution") else {
        return;
    };
    let (variant, severity, confidence) = match dist {
        "DS_BCAST_INNER" => ("redshift_bcast_inner", S::Warning, C::High),
        "DS_DIST_BOTH" => ("redshift_dist_both", S::Warning, C::High),
        "DS_DIST_ALL_NONE" => ("redshift_dist_all_none", S::Info, C::Medium),
        _ => return,
    };
    let args: Args = vec![("operator", ctx.title(position))];
    let mut draft = Draft::new(K::JoinFanout, severity, confidence, variant, args).at(position);
    if let Some(pred) = ctx.a(position).join_predicate.as_ref() {
        draft = draft.ev("join_condition", pred.text.clone());
    }
    drafts.push(draft);
}
