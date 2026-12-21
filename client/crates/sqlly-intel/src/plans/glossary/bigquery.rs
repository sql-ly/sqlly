//! BigQuery stage operator glossary.
//!
//! Covers the stage names in `statistics.query.queryPlan` (after stripping the
//! `S00:` stage prefix, e.g. `Input`, `Join`, `Aggregate`, `Sort`, `Output`).

use super::{OperatorEntry, op};

pub(super) static OPERATORS: &[OperatorEntry] = &[
    op!(
        "bigquery",
        "input",
        ["Input"],
        Scan,
        "Reads columns from BigQuery Capacitor storage, applying partition and cluster pruning plus pushed-down filters.",
        "Check bytes billed and recordsRead: avoid SELECT * and filter on partitioning and clustering columns to minimize scanned data.",
    ),
    op!(
        "bigquery",
        "join",
        ["Join", "Join+"],
        JoinHash,
        "Combines rows from two upstream stages across distributed shuffle workers.",
        "Watch for shuffleOutputBytesSpilled, worker computeRatio skew, and cross-join row explosions where recordsWritten far exceeds recordsRead.",
    ),
    op!(
        "bigquery",
        "aggregate",
        ["Aggregate", "Aggregate+"],
        Aggregate,
        "Groups rows and evaluates aggregate functions across distributed slots.",
        "High-cardinality grouping keys increase shuffle volume and can spill; filter rows before aggregating and avoid skewed keys.",
    ),
    op!(
        "bigquery",
        "sort",
        ["Sort", "Sort+"],
        Sort,
        "Orders rows by the ORDER BY keys, often feeding a LIMIT or analytic window.",
        "A global ORDER BY without LIMIT forces all rows through a single worker at the end; add LIMIT or remove unneeded sorts.",
    ),
    op!(
        "bigquery",
        "repartition",
        ["Repartition"],
        Parallelism,
        "Redistributes rows across shuffle workers to rebalance data or align hash keys for a downstream join or aggregation.",
        "High shuffleOutputBytes or spilled shuffle bytes indicate large intermediate data movement.",
    ),
    op!(
        "bigquery",
        "coalesce",
        ["Coalesce"],
        Parallelism,
        "Combines small output partitions from upstream workers into fewer shards.",
        "Usually inexpensive; high waitRatioMax can indicate an upstream straggler worker.",
    ),
    op!(
        "bigquery",
        "compute",
        ["Compute", "Compute+"],
        Compute,
        "Evaluates expressions, projections, filters, or analytic functions on rows from an upstream stage.",
        "High computeRatioMax relative to computeRatioAvg signals worker skew or expensive UDF/regex evaluation.",
    ),
    op!(
        "bigquery",
        "output",
        ["Output"],
        Result,
        "Writes the final query result to a temporary or destination table for client retrieval.",
        "Large output stages with a single worker can bottleneck on writeRatioMax.",
    ),
    op!(
        "bigquery",
        "limit",
        ["Limit"],
        Limit,
        "Stops reading once the requested number of rows has been produced.",
        "Pushing LIMIT down reduces downstream shuffle and sort work.",
    ),
    op!(
        "bigquery",
        "analytic",
        ["Analytic"],
        Window,
        "Evaluates window functions (OVER PARTITION BY ... ORDER BY ...) on partitioned streams.",
        "A window without PARTITION BY or with a heavily skewed partition key bottlenecks on a single slot and can spill.",
    ),
    op!(
        "bigquery",
        "filter",
        ["Filter"],
        Filter,
        "Filters rows that did not match predicates evaluated after storage scan or join.",
        "Ensure selective predicates can be pushed into the Input stage to avoid reading and shuffling discarded rows.",
    ),
    op!(
        "bigquery",
        "union",
        ["Union"],
        SetOp,
        "Combines rows from multiple upstream branches (UNION ALL or UNION DISTINCT).",
        "Prefer UNION ALL over UNION DISTINCT when deduplication is unnecessary.",
    ),
];
