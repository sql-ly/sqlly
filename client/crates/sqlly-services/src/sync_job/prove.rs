//! Comparing both sides after a run, or again later.

use std::collections::HashMap;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use super::plan::SyncPlan;
use super::pull::{Puller, Sessions};
use super::receipt::Receipt;
use super::resolve::{Carry, Resolution, Resolved, others};
use super::run::{
    Ends, Found, MOST_ROWS, OnStep, Phase, Step, SyncError, bad_key, canonical_counting,
    key_digest, key_places, look, too_large,
};
use crate::datacompare::proof::checkpoint::{Checkpoint, Earlier};
use crate::datacompare::proof::digest::{DiffCounts, Hash, RangeChecksum, row_digest};
use crate::datacompare::proof::doubt::{DoubtAbout, acceptances};
use crate::datacompare::proof::plan::{
    LeftOut, LeftOutReason, Limits, PLAN_VERSION, Plan, TableName,
};
use crate::datacompare::proof::reader::{ReadError, SideCatalog};
use crate::datacompare::proof::report::{Activity, ColumnReport, NotRun, Report, TableReport};
use crate::datacompare::proof::rules::Tolerances;
use crate::datacompare::proof::run::{self as proof, OnProgress, Progress};

/// The migration check's plan for the same tables and columns.
pub fn proof_plan(plan: &SyncPlan, found: &Found, resolution: &Resolution, ends: &Ends) -> Plan {
    let named = |target: bool| -> Vec<TableName> {
        resolution
            .tables
            .iter()
            .map(|t| {
                if target {
                    &t.pair.target
                } else {
                    &t.pair.source
                }
            })
            .cloned()
            .collect()
    };
    let left_out = |catalog: &SideCatalog, named: &[TableName]| -> Vec<LeftOut> {
        others(&catalog.catalog, named)
            .chain(catalog.unread.iter().map(|l| &l.table))
            .map(|table| LeftOut {
                table: table.clone(),
                reason: LeftOutReason::Excluded,
            })
            .collect()
    };
    let mut out = Plan {
        version: PLAN_VERSION,
        name: plan.name.clone(),
        source: plan.source.clone(),
        target: plan.target.clone(),
        tolerances: plan.tolerances.clone(),
        limits: Limits::default(),
        structure: false,
        server_checksums: true,
        values_in_report: true,
        accepted_unknowns: Vec::new(),
        tables: resolution.tables.iter().map(|t| t.pair.clone()).collect(),
        source_left_out: left_out(&found.source, &named(false)),
        target_left_out: left_out(&found.target, &named(true)),
    };
    if plan.different_databases {
        let those = acceptances(
            DoubtAbout::Identity,
            &ends.source.profile,
            &ends.target.profile,
        );
        out.set_accepted(&those, true);
    }
    out
}

/// Compare both sides as they are now and put the answer in the receipt.
pub(super) async fn prove(
    receipt: &mut Receipt,
    found: &Found,
    resolution: &Resolution,
    ends: &Ends,
    cancel: &CancellationToken,
    on: &OnStep,
) {
    receipt.proof = None;
    receipt.query_proof = None;
    receipt.proof_error = None;
    receipt.cancelled = false;
    if receipt.plan.query.is_some() {
        let Some(table) = resolution.tables.first() else {
            return;
        };
        let tolerances = receipt.plan.tolerances.clone();
        match prove_query(table, tolerances, ends, cancel, on).await {
            Ok(report) => receipt.query_proof = Some(report),
            Err(error) => {
                receipt.cancelled = error.is_cancelled();
                receipt.proof_error = Some(error.to_string());
            }
        }
        return;
    }
    let plan = proof_plan(&receipt.plan, found, resolution, ends);
    match prove_tables(plan, ends, cancel, on).await {
        Ok(mut report) => {
            report.produced_by.clone_from(&receipt.produced_by);
            receipt.cancelled = report.cancelled;
            receipt.proof = Some(report);
        }
        Err(error) => {
            receipt.cancelled = matches!(error, ReadError::Cancelled);
            receipt.proof_error = Some(error.to_string());
        }
    }
}

async fn prove_tables(
    plan: Plan,
    ends: &Ends,
    cancel: &CancellationToken,
    on: &OnStep,
) -> Result<Report, ReadError> {
    let names: Vec<String> = plan.tables.iter().map(|t| t.target.to_string()).collect();
    let on = on.clone();
    let progress: OnProgress = Arc::new(move |event| {
        if let Progress::Rows { table, rows } | Progress::RowsAgain { table, rows, .. } = event {
            on(Step {
                phase: Phase::Proving,
                table: names.get(table).cloned().unwrap_or_default(),
                rows,
            });
        }
    });
    proof::run(
        plan,
        ends.source.clone(),
        ends.target.clone(),
        Checkpoint::none(),
        Earlier::default(),
        cancel.clone(),
        progress,
    )
    .await
}

/// Run only the comparison of a receipt again, against the data as it is now.
pub async fn check_again(
    receipt: &Receipt,
    ends: &Ends,
    cancel: &CancellationToken,
    on: &OnStep,
) -> Result<Receipt, SyncError> {
    let plan = &receipt.plan;
    let found = look(
        ends,
        (&plan.source.schemas[..], &plan.target.schemas[..]),
        plan.query.as_deref(),
        cancel,
    )
    .await?;
    // Tables without a key are fine here: nothing is matched to be written.
    let fresh: Vec<TableName> = plan.tables.iter().map(|t| t.target.clone()).collect();
    let resolution = found.resolve(plan, ends, &fresh);
    if resolution.tables.len() != plan.tables.len() || !resolution.blockers.is_empty() {
        return Err(SyncError::Refused(resolution.blockers));
    }
    let mut out = receipt.clone();
    out.started_at = proof::now();
    prove(&mut out, &found, &resolution, ends, cancel, on).await;
    out.finished_at = proof::now();
    Ok(out)
}

/// How often each row is there: on the target, less those met on the source.
struct Tally {
    row: Hash,
    count: u64,
}

struct Reading {
    counts: DiffCounts,
    source: RangeChecksum,
    target: RangeChecksum,
    /// Values a tolerance changed, per column that decides.
    tolerated: Vec<u64>,
}

/// The check reads tables; a query's rows are compared here, with its own
/// encoding and digests. Read twice, as the check does where no server
/// counter tells whether data changed.
async fn prove_query(
    table: &Resolved,
    tolerances: Tolerances,
    ends: &Ends,
    cancel: &CancellationToken,
    on: &OnStep,
) -> Result<TableReport, SyncError> {
    let sessions = Sessions::new(ends);
    let first = read_query(table, ends, &sessions, cancel, on).await?;
    let second = read_query(table, ends, &sessions, cancel, on).await?;
    let activity = |a: &RangeChecksum, b: &RangeChecksum| {
        if a == b {
            Activity::SameTwice
        } else {
            Activity::Changed
        }
    };
    let mut report = TableReport::not_run(
        Some(table.table.source.clone()),
        Some(table.table.target.clone()),
        NotRun::Cancelled,
    );
    report.not_run = None;
    report.source_rows = Some(second.source.rows);
    report.target_rows = Some(second.target.rows);
    report.key.clone_from(&table.pair.key);
    report.counts = second.counts;
    report.source_activity = activity(&first.source, &second.source);
    report.target_activity = activity(&first.target, &second.target);
    report.tolerances = tolerances;
    report.ranges = 1;
    report.ranges_done = 1;
    report.finished_at = Some(proof::now());
    report
        .skipped_source_columns
        .clone_from(&table.pair.skipped_source_columns);
    report
        .skipped_target_columns
        .clone_from(&table.pair.skipped_target_columns);
    let decides: Vec<&Carry> = table.carries.iter().filter(|c| c.decides()).collect();
    for pair in &table.pair.columns {
        let carry = table.carries.iter().find(|c| c.source.name == pair.source);
        let read = carry.filter(|c| c.decides()).and_then(|c| {
            let comparison = c.comparison()?;
            Some((c, comparison.source.kind))
        });
        let Some((carry, kind)) = read else {
            // Written by the server itself, so not read here.
            report.skipped_target_columns.push(pair.target.clone());
            continue;
        };
        report.columns.push(ColumnReport {
            source: pair.source.clone(),
            target: pair.target.clone(),
            source_type: carry.source.ty.declared.clone(),
            target_type: carry.target.ty.declared.clone(),
            kind: Some(kind),
            conversions: Vec::new(),
            incomparable: None,
            skipped: false,
            masked: false,
            tolerated: decides
                .iter()
                .position(|c| c.source.name == pair.source)
                .and_then(|at| second.tolerated.get(at).copied())
                .unwrap_or(0),
            in_examples: 0,
            source_totals: None,
            target_totals: None,
        });
    }
    report.conclude();
    Ok(report)
}

async fn read_query(
    table: &Resolved,
    ends: &Ends,
    sessions: &Sessions,
    cancel: &CancellationToken,
    on: &OnStep,
) -> Result<Reading, SyncError> {
    let places = key_places(table);
    let mut rows: HashMap<Hash, Tally> = HashMap::new();
    let mut out = Reading {
        counts: DiffCounts::default(),
        source: RangeChecksum::default(),
        target: RangeChecksum::default(),
        tolerated: vec![0; table.carries.iter().filter(|c| c.decides()).count()],
    };
    for from_source in [false, true] {
        let (side, session, sql) = if from_source {
            (&ends.source, sessions.source(), &table.read_source)
        } else {
            (&ends.target, sessions.target(), &table.read_target)
        };
        let mut puller = Puller::open(side, &session, sql, cancel).await?;
        while let Some(batch) = puller.next(cancel).await? {
            for cells in &batch {
                let tolerated = &mut out.tolerated;
                let values = canonical_counting(table, cells, from_source, |at| {
                    tolerated[at] += 1;
                });
                let read = values.and_then(|values| {
                    let row = row_digest(&values);
                    let key = key_digest(&places, &values, row)
                        .ok_or_else(|| bad_key(&table.table.target))?;
                    Ok((key, row))
                });
                let (key, row) = match read {
                    Ok(read) => read,
                    Err(error) => {
                        puller.stop().await;
                        return Err(error);
                    }
                };
                if from_source {
                    out.source.add(&row);
                    match rows.get_mut(&key).filter(|tally| tally.count > 0) {
                        None => out.counts.missing += 1,
                        Some(tally) => {
                            tally.count -= 1;
                            if tally.row == row {
                                out.counts.equal += 1;
                            } else {
                                out.counts.changed += 1;
                            }
                        }
                    }
                } else {
                    out.target.add(&row);
                    if rows.len() >= MOST_ROWS {
                        puller.stop().await;
                        return Err(too_large(&table.table.target));
                    }
                    rows.entry(key).or_insert(Tally { row, count: 0 }).count += 1;
                }
            }
            on(Step {
                phase: Phase::Proving,
                table: table.table.target.to_string(),
                rows: out.source.rows + out.target.rows,
            });
        }
    }
    out.counts.extra = rows.values().map(|tally| tally.count).sum();
    Ok(out)
}
