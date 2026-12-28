//! Masks of what a cell made before it, or a cell it reads, was edited: past
//! runs, pinned snapshots, comparisons, exports and older outputs on screen.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{AppContext as _, Entity, TestAppContext, VisualTestContext};
use serde_json::{Value, json};
use sqlly_core::{CellValue, DatabaseType, RuleScope};
use sqlly_services::notebook::cells::ai::CompareRef;
use sqlly_services::notebook::cells::diff::{DiffCellSpec, SideSource};
use sqlly_services::notebook::cells::entity_detail::{
    Direction, EntityDetailSpec, EntitySource, Relationship, TableName,
};
use sqlly_services::notebook::cells::kpi::KpiCellSpec;
use sqlly_services::notebook::cells::local::{CacheSettings, CacheStorage, set_cache_settings};
use sqlly_services::notebook::{Cell, CellKind, CellOutput, Fingerprint, Provenance};
use sqlly_services::notebook_security::MemoryCacheKey;
use sqlly_services::notebook_security::cache::MasterKey;

use super::analysis::CellViewHandle;
use super::cells::entity_detail::RelatedRows;
use super::connection::ConnectionChoice;
use super::doc_adapter::RunScope;
use super::history::store::HistoryStores;
use super::history::{DETAILS_KEY, compared_key, details_of};
use super::local::cache::{CacheBackend, CacheKey, CachedOutput, StoreOptions};
use super::masked::HIDDEN_VALUE;
use super::masked_tests::{Bench, SQL, answer, cell, column, draw, engine_choice, open, sales};
use super::visual::VisualKind;
use crate::connection::ConnectionStore;
use crate::results::ResultsView;

const REGION: &str = "SELECT region AS x FROM {{orders}}";
const DAY: &str = "SELECT day AS x FROM {{orders}}";

/// A notebook with SQL cells after `orders`, whose runs are recorded.
struct Runs {
    bench: Bench,
    grids: Vec<Entity<ResultsView>>,
    stores: Arc<HistoryStores>,
    _dir: tempfile::TempDir,
}

fn sql_cell(id: &str, name: Option<&str>, source: &str) -> Cell {
    let mut cell = cell(id, CellKind::Sql, source, Value::Null);
    cell.name = name.map(str::to_string);
    cell
}

fn recorded(cells: Vec<Cell>, cx: &mut TestAppContext) -> (Runs, &mut VisualTestContext) {
    let sql: Vec<String> = cells
        .iter()
        .filter(|c| c.kind == CellKind::Sql)
        .map(|c| c.id.clone())
        .collect();
    let (bench, cx) = open(cells, Vec::new(), cx);
    let dir = tempfile::tempdir().unwrap();
    let key = MemoryCacheKey::with_key(MasterKey::from_bytes([9; 32]));
    let stores = Arc::new(HistoryStores::open(dir.path(), &key));
    draw(&bench.view, cx);
    let grids: Vec<Entity<ResultsView>> = sql
        .iter()
        .map(|_| cx.update(|_, cx| cx.new(ResultsView::new)))
        .collect();
    bench.view.update(cx, |nb, cx| {
        nb.set_history_stores(stores.clone());
        for (id, grid) in sql.iter().zip(&grids) {
            nb.attach_results(id, grid.clone(), cx);
        }
    });
    let runs = Runs {
        bench,
        grids,
        stores,
        _dir: dir,
    };
    (runs, cx)
}

impl Runs {
    /// Run every cell; the one after `orders` number `n` returns `values[n]`.
    fn run_all(&self, values: &[(&str, &str)], cx: &mut VisualTestContext) {
        self.bench.view.update(cx, |nb, cx| nb.run_all(cx));
        answer(&self.bench.results, SQL, sales(), cx);
        for (grid, value) in self.grids.iter().zip(values) {
            returns(grid, *value, cx);
        }
        draw(&self.bench.view, cx);
        cx.run_until_parked();
    }

    /// Run cell number `n` after `orders` alone.
    fn run_cell(&self, n: usize, value: (&str, &str), cx: &mut VisualTestContext) {
        let id = format!("cell_{}", n + 2);
        self.bench
            .view
            .update(cx, |nb, cx| nb.request_run_from_host(&id, cx));
        returns(&self.grids[n], value, cx);
        draw(&self.bench.view, cx);
        cx.run_until_parked();
    }

    fn edit(&self, id: &str, source: &str, cx: &mut VisualTestContext) {
        self.bench.view.update(cx, |nb, _| {
            nb.doc.set_source(id, source);
        });
    }

    fn mask_region(&self, cx: &mut VisualTestContext) {
        self.bench.mask_by_rule("region", RuleScope::ColumnName, cx);
    }

    /// Cell `id`'s output in recorded run `n` as History shows it.
    fn past(&self, n: usize, id: &str, cx: &mut VisualTestContext) -> String {
        self.bench.view.update(cx, |nb, cx| {
            let mut run = nb.recorded_runs()[n].clone();
            let outputs = nb.shown_run_outputs(&mut run, cx);
            let output = outputs.get(id).expect("the run kept the output");
            format!("{:?}", output.rows)
        })
    }

    /// Keep the output of `id` in run `n` as versions before this one did.
    fn as_saved_before(&self, n: usize, id: &str, cx: &mut VisualTestContext) {
        self.bench.view.update(cx, |nb, _| {
            let run = nb.recorded_runs()[n].clone();
            let scope = nb.trust.scope.clone().unwrap();
            let known = nb.recorded_output(&run.run_id, id).unwrap();
            let old = CellOutput::capped(
                known.columns.clone(),
                known.rows.to_vec(),
                None,
                100,
                1,
                known.run_id.clone(),
                known.fingerprint.clone(),
                Provenance::default(),
            );
            let identity = details_of(&run).identities.get(id).cloned();
            self.stores
                .put_run_output(&scope, identity.as_ref(), &run.run_id, id, &old)
                .unwrap();
        });
    }
}

/// Answer a run with one row: `value` in column `name`.
fn returns(grid: &Entity<ResultsView>, (name, value): (&str, &str), cx: &mut VisualTestContext) {
    let rows = vec![vec![CellValue::String(value.into())]];
    let result = (vec![column(name, "varchar")], rows);
    grid.update(cx, |grid, cx| grid.start_query(cx));
    answer(grid, &format!("SELECT {name} FROM y"), result, cx);
}

/// A cell that returned the regions in its first run, and the days since.
fn edited_cell(cx: &mut TestAppContext) -> (Runs, &mut VisualTestContext) {
    let (runs, cx) = recorded(vec![sql_cell("cell_2", None, REGION)], cx);
    runs.run_all(&[("x", "Westland")], cx);
    runs.edit("cell_2", DAY, cx);
    runs.run_cell(0, ("x", "2026-01-04"), cx);
    (runs, cx)
}

#[gpui::test]
fn masked_past_run_of_an_edited_cell_is_masked_by_its_own_text(cx: &mut TestAppContext) {
    let (runs, cx) = edited_cell(cx);
    assert!(runs.past(0, "cell_2", cx).contains("Westland"));
    runs.mask_region(cx);
    let first = runs.past(0, "cell_2", cx);
    assert!(!first.contains("Westland"), "{first}");
    assert!(first.contains(HIDDEN_VALUE), "{first}");
}

#[gpui::test]
fn masked_past_run_of_an_edited_cell_keeps_its_other_values(cx: &mut TestAppContext) {
    let (runs, cx) = recorded(vec![sql_cell("cell_2", None, DAY)], cx);
    runs.run_all(&[("x", "2026-01-04")], cx);
    runs.edit("cell_2", REGION, cx);
    runs.run_cell(0, ("x", "Westland"), cx);
    runs.mask_region(cx);
    assert!(runs.past(0, "cell_2", cx).contains("2026-01-04"));
    assert!(!runs.past(1, "cell_2", cx).contains("Westland"));
}

/// Three cells: `orders`, `mid`, which names a column of it `area`, and one
/// that reads `area`.
fn edited_input(cx: &mut TestAppContext) -> (Runs, &mut VisualTestContext) {
    let mid = "SELECT region AS area FROM {{orders}}";
    let cells = vec![
        sql_cell("cell_2", Some("mid"), mid),
        sql_cell("cell_3", None, "SELECT area AS x FROM {{mid}}"),
    ];
    let (runs, cx) = recorded(cells, cx);
    runs.run_all(&[("area", "Westland"), ("x", "Westland")], cx);
    runs.edit("cell_2", "SELECT day AS area FROM {{orders}}", cx);
    runs.run_cell(0, ("area", "2026-01-04"), cx);
    (runs, cx)
}

#[gpui::test]
fn masked_past_run_is_masked_by_the_input_cell_as_it_was(cx: &mut TestAppContext) {
    let (runs, cx) = edited_input(cx);
    runs.run_cell(1, ("x", "2026-01-04"), cx);
    assert!(runs.past(0, "cell_3", cx).contains("Westland"));
    runs.mask_region(cx);
    let first = runs.past(0, "cell_3", cx);
    assert!(!first.contains("Westland"), "{first}");
    assert!(runs.past(2, "cell_3", cx).contains("2026-01-04"));
}

#[gpui::test]
fn masked_output_on_screen_follows_the_input_cell_as_it_was(cx: &mut TestAppContext) {
    let (runs, cx) = edited_input(cx);
    runs.mask_region(cx);
    let shown = |id: &str, cx: &mut VisualTestContext| {
        runs.bench.view.read_with(cx, |nb, cx| {
            format!("{:?}", nb.shown_output(id, cx).unwrap().rows)
        })
    };
    let older = shown("cell_3", cx);
    assert!(!older.contains("Westland"), "{older}");
    assert!(shown("cell_2", cx).contains("2026-01-04"));
    let grid = runs.grids[1].read_with(cx, |grid, _| grid.notebook_masks().unwrap());
    assert_eq!(grid.1, [true], "its own grid masks it too");
}

#[gpui::test]
fn masked_past_run_of_one_cell_follows_the_cells_it_read(cx: &mut TestAppContext) {
    let (runs, cx) = recorded(vec![sql_cell("cell_2", None, REGION)], cx);
    runs.run_all(&[("x", "Westland")], cx);
    runs.run_cell(0, ("x", "Eastland"), cx);
    runs.mask_region(cx);
    let alone = runs.past(1, "cell_2", cx);
    assert!(!alone.contains("Eastland"), "{alone}");
}

#[gpui::test]
fn masked_past_run_compared_by_an_ai_cell_is_masked_by_its_own_text(cx: &mut TestAppContext) {
    let (runs, cx) = edited_cell(cx);
    runs.mask_region(cx);
    let (before, after) = runs.bench.view.update(cx, |nb, cx| {
        let compare = CompareRef {
            before: nb.recorded_runs()[0].run_id.clone(),
            after: nb.recorded_runs()[1].run_id.clone(),
        };
        let (before, after) = nb.ai_compare_runs(&compare, cx).expect("both runs");
        let after = after.expect("the second run");
        (
            format!("{:?}", before.outputs["cell_2"].rows),
            format!("{:?}", after.outputs["cell_2"].rows),
        )
    });
    assert!(!before.contains("Westland"), "{before}");
    assert!(after.contains("2026-01-04"), "{after}");
}

#[gpui::test]
fn masked_past_run_in_an_export_is_masked_by_its_own_text(cx: &mut TestAppContext) {
    let (runs, cx) = edited_cell(cx);
    runs.mask_region(cx);
    let exported = runs.bench.view.read_with(cx, |nb, cx| {
        let runs = nb.export_snapshot(cx).runs;
        assert_eq!(runs.len(), 2);
        let rows = runs.iter().map(|run| &run.outputs["cell_2"].rows);
        format!("{:?}", rows.collect::<Vec<_>>())
    });
    assert!(!exported.contains("Westland"), "{exported}");
    assert!(exported.contains("2026-01-04"), "{exported}");
}

/// The result of comparing `left` of `cell_2` with its current output, raw
/// and as shown.
fn compared(runs: &Runs, left: SideSource, cx: &mut VisualTestContext) -> (String, String) {
    let mut diff = DiffCellSpec::default();
    diff.left.cell = "cell_2".into();
    diff.left.source = left;
    diff.right.cell = "cell_2".into();
    let id = runs.bench.view.update(cx, |nb, cx| {
        let at = nb.doc.len();
        let id = nb.insert_cell(super::analysis::KIND_DIFF, at, cx);
        nb.set_cell_spec(&id, diff.to_spec(), cx);
        id
    });
    draw(&runs.bench.view, cx);
    runs.bench
        .view
        .update(cx, |nb, cx| nb.request_run_from_host(&id, cx));
    cx.run_until_parked();
    draw(&runs.bench.view, cx);
    runs.bench.view.read_with(cx, |nb, cx| {
        let Some(CellViewHandle::Diff(view)) = nb.analysis.views.get(&id) else {
            panic!("a diff view");
        };
        let view = view.read(cx);
        let raw = view.result().expect("a result").as_ref().unwrap();
        (
            format!("{raw:?}"),
            format!("{:?}", view.shown_diff(cx).unwrap()),
        )
    })
}

#[gpui::test]
fn masked_diff_with_a_past_run_is_masked_by_the_text_of_that_run(cx: &mut TestAppContext) {
    let (runs, cx) = edited_cell(cx);
    runs.mask_region(cx);
    let first = runs
        .bench
        .view
        .update(cx, |nb, _| nb.recorded_runs()[0].run_id.clone());
    let (raw, shown) = compared(&runs, SideSource::Run(first), cx);
    assert!(raw.contains("Westland") && raw.contains("2026-01-04"));
    assert!(!shown.contains("Westland"), "{shown}");
}

#[gpui::test]
fn masked_pinned_snapshot_is_masked_by_the_text_that_made_it(cx: &mut TestAppContext) {
    let (runs, cx) = recorded(vec![sql_cell("cell_2", None, REGION)], cx);
    runs.run_all(&[("x", "Westland")], cx);
    runs.bench.view.update(cx, |nb, cx| {
        assert!(nb.pin_snapshot("cell_2", "first", cx));
    });
    runs.edit("cell_2", DAY, cx);
    runs.run_cell(0, ("x", "2026-01-04"), cx);
    runs.mask_region(cx);
    let (raw, shown) = compared(&runs, SideSource::Snapshot("first".into()), cx);
    assert!(raw.contains("Westland"));
    assert!(!shown.contains("Westland"), "{shown}");
}

#[gpui::test]
fn masked_past_check_of_an_edited_cell_shows_no_evidence(cx: &mut TestAppContext) {
    let accepted = |column: &str| {
        json!({"input": "cell_1", "assertions": [
            {"kind": "accepted_values", "column": column, "values": ["Westland"]}
        ]})
    };
    let checks = cell("cell_2", CellKind::Assertion, "", accepted("region"));
    let (runs, cx) = recorded(vec![checks], cx);
    runs.run_all(&[], cx);
    let evidence = |cx: &mut VisualTestContext| {
        runs.bench.view.update(cx, |nb, cx| {
            let mut run = nb.recorded_runs()[0].clone();
            nb.shown_run_outputs(&mut run, cx);
            format!("{:?}", details_of(&run).assertions["cell_2"])
        })
    };
    assert!(evidence(cx).contains("Eastland"));
    runs.mask_region(cx);
    runs.bench.view.update(cx, |nb, cx| {
        nb.set_cell_spec("cell_2", accepted("day"), cx);
    });
    let shown = evidence(cx);
    assert!(!shown.contains("Eastland"), "{shown}");
}

// ── Cells that read an output that has been replaced since ───────────────

/// Answer the run of cell number `n` after `orders` with one number in `x`.
fn returns_number(runs: &Runs, n: usize, value: f64, cx: &mut VisualTestContext) {
    let grid = &runs.grids[n];
    let result = (
        vec![column("x", "float")],
        vec![vec![CellValue::F64(value)]],
    );
    grid.update(cx, |grid, cx| grid.start_query(cx));
    answer(grid, "SELECT x FROM y", result, cx);
    draw(&runs.bench.view, cx);
    cx.run_until_parked();
    draw(&runs.bench.view, cx);
}

/// The checks of `cell_3` as they show on screen.
fn checks_on_screen(runs: &Runs, cx: &mut VisualTestContext) -> String {
    draw(&runs.bench.view, cx);
    runs.bench.view.read_with(cx, |nb, cx| {
        let Some(CellViewHandle::Assertion(checks)) = nb.analysis.views.get("cell_3") else {
            panic!("an assertion view");
        };
        let checks = checks.read(cx);
        format!(
            "{:?}{:?}",
            checks.shown_outcomes(cx),
            checks.shown_sample(0, cx)
        )
    })
}

/// The checks of `cell_3` in recorded run `n` as History and exports get them.
fn checks_in_run(runs: &Runs, n: usize, cx: &mut VisualTestContext) -> String {
    runs.bench.view.update(cx, |nb, cx| {
        let mut run = nb.recorded_runs()[n].clone();
        nb.shown_run_outputs(&mut run, cx);
        details_of(&run).assertions["cell_3"].to_string()
    })
}

const REVENUE: &str = "SELECT revenue AS x FROM {{orders}}";

fn drift(baseline: Value) -> Cell {
    let spec = json!({"input": "cell_2", "baseline": baseline, "assertions": [
        {"kind": "distribution_drift", "column": "x", "metric": "mean_shift"}
    ]});
    cell("cell_3", CellKind::Assertion, "", spec)
}

/// A check that compares a run of `after` with the one of `before`, whose
/// only value is 73251.
fn drifted<'a>(
    before: &str,
    after: &str,
    cx: &'a mut TestAppContext,
) -> (Runs, &'a mut VisualTestContext) {
    let cells = vec![
        sql_cell("cell_2", None, before),
        drift(json!("previous_run")),
    ];
    let (runs, cx) = recorded(cells, cx);
    runs.run_all(&[], cx);
    returns_number(&runs, 0, 73251.0, cx);
    runs.edit("cell_2", after, cx);
    runs.run_all(&[], cx);
    returns_number(&runs, 0, 12.5, cx);
    (runs, cx)
}

#[gpui::test]
fn masked_drift_check_hides_the_figures_of_a_masked_baseline(cx: &mut TestAppContext) {
    let (runs, cx) = drifted(REVENUE, DAY, cx);
    assert!(checks_on_screen(&runs, cx).contains("73251"));
    runs.bench
        .mask_by_rule("revenue", RuleScope::ColumnName, cx);
    let shown = checks_on_screen(&runs, cx);
    assert!(!shown.contains("73251"), "{shown}");
}

#[gpui::test]
fn masked_drift_check_in_history_hides_the_figures_of_a_masked_baseline(cx: &mut TestAppContext) {
    let (runs, cx) = drifted(REVENUE, DAY, cx);
    assert!(checks_in_run(&runs, 1, cx).contains("73251"));
    runs.bench
        .mask_by_rule("revenue", RuleScope::ColumnName, cx);
    let shown = checks_in_run(&runs, 1, cx);
    assert!(!shown.contains("73251"), "{shown}");
}

#[gpui::test]
fn masked_drift_check_keeps_the_figures_of_other_columns(cx: &mut TestAppContext) {
    let (runs, cx) = drifted(DAY, REGION, cx);
    runs.bench
        .mask_by_rule("revenue", RuleScope::ColumnName, cx);
    assert!(checks_on_screen(&runs, cx).contains("73251"));
    assert!(checks_in_run(&runs, 1, cx).contains("73251"));
}

#[gpui::test]
fn masked_drift_check_hides_the_figures_of_a_masked_snapshot(cx: &mut TestAppContext) {
    let cells = vec![
        sql_cell("cell_2", None, REVENUE),
        drift(json!({"snapshot": "first"})),
    ];
    let (runs, cx) = recorded(cells, cx);
    runs.run_all(&[], cx);
    returns_number(&runs, 0, 73251.0, cx);
    runs.bench.view.update(cx, |nb, cx| {
        assert!(nb.pin_snapshot("cell_2", "first", cx));
    });
    runs.edit("cell_2", DAY, cx);
    runs.run_all(&[], cx);
    returns_number(&runs, 0, 12.5, cx);
    assert!(checks_on_screen(&runs, cx).contains("73251"));
    runs.bench
        .mask_by_rule("revenue", RuleScope::ColumnName, cx);
    let shown = checks_on_screen(&runs, cx);
    assert!(!shown.contains("73251"), "{shown}");
    let shown = checks_in_run(&runs, 1, cx);
    assert!(!shown.contains("73251"), "{shown}");
}

/// `reader`, run on an output of `cell_2` that held a region; `cell_2` has
/// been edited and run alone since, and returned a day.
fn reader_of_replaced(reader: Cell, cx: &mut TestAppContext) -> (Runs, &mut VisualTestContext) {
    let (runs, cx) = recorded(vec![sql_cell("cell_2", None, REGION), reader], cx);
    runs.run_all(&[("x", "Westland")], cx);
    runs.edit("cell_2", DAY, cx);
    runs.run_cell(0, ("x", "2026-01-04"), cx);
    (runs, cx)
}

#[gpui::test]
fn masked_check_of_a_replaced_output_shows_no_evidence(cx: &mut TestAppContext) {
    let spec = json!({"input": "cell_2", "assertions": [
        {"kind": "accepted_values", "column": "x", "values": ["Nowhere"]}
    ]});
    let checks = cell("cell_3", CellKind::Assertion, "", spec);
    let (runs, cx) = reader_of_replaced(checks, cx);
    assert!(checks_on_screen(&runs, cx).contains("Westland"));
    runs.mask_region(cx);
    let shown = checks_on_screen(&runs, cx);
    assert!(!shown.contains("Westland"), "{shown}");
}

#[gpui::test]
fn masked_profile_of_a_replaced_output_tells_no_value(cx: &mut TestAppContext) {
    let profile = cell("cell_3", CellKind::Profile, "", json!({"input": "cell_2"}));
    let (runs, cx) = reader_of_replaced(profile, cx);
    let shown = |cx: &mut VisualTestContext| {
        draw(&runs.bench.view, cx);
        runs.bench.view.read_with(cx, |nb, cx| {
            let Some(CellViewHandle::Profile(profile)) = nb.analysis.views.get("cell_3") else {
                panic!("a profile view");
            };
            let profile = profile.read(cx);
            format!("{:?}{:?}", profile.profile().unwrap(), profile.summary())
        })
    };
    assert!(shown(cx).contains("Westland"));
    runs.mask_region(cx);
    let after = shown(cx);
    assert!(!after.contains("Westland"), "{after}");
}

/// An entity detail cell on the first row of `cell_2`. Its relationship names
/// a column that the row does not have, so it asks no connection.
fn detail_of_cell_2() -> Cell {
    let spec = EntityDetailSpec {
        source: EntitySource::Row {
            cell: "cell_2".into(),
            row: 0,
        },
        table: TableName {
            schema: None,
            name: "sales".into(),
        },
        relationships: vec![Relationship {
            name: String::new(),
            direction: Direction::Outgoing,
            schema: None,
            table: "regions".into(),
            columns: vec![("missing".into(), "code".into())],
        }],
        ..EntityDetailSpec::default()
    };
    cell("cell_3", CellKind::EntityDetail, "", spec.to_spec())
}

#[gpui::test]
fn masked_row_details_of_a_replaced_output_stay_masked(cx: &mut TestAppContext) {
    let (runs, cx) = reader_of_replaced(detail_of_cell_2(), cx);
    let shown = |cx: &mut VisualTestContext| {
        draw(&runs.bench.view, cx);
        runs.bench.view.read_with(cx, |nb, cx| {
            let Some(CellViewHandle::EntityDetail(detail)) = nb.analysis.views.get("cell_3") else {
                panic!("a row detail view");
            };
            format!("{:?}", detail.read(cx).shown_rows(None, cx).unwrap().1)
        })
    };
    assert!(shown(cx).contains("Westland"));
    runs.mask_region(cx);
    let after = shown(cx);
    assert!(!after.contains("Westland"), "{after}");
}

/// Two sets of related rows, opened as details of their own one after the
/// other: a cell made from the first one must be seen not to be of the second.
#[gpui::test]
fn masked_drill_downs_are_told_apart(cx: &mut TestAppContext) {
    let cells = vec![sql_cell("cell_2", None, REGION), detail_of_cell_2()];
    let (runs, cx) = recorded(cells, cx);
    runs.run_all(&[("x", "Westland")], cx);
    let view = runs.bench.view.read_with(cx, |nb, _| {
        let Some(CellViewHandle::EntityDetail(view)) = nb.analysis.views.get("cell_3") else {
            panic!("a row detail view");
        };
        view.clone()
    });
    let mut drill = || {
        view.update(cx, |view, cx| {
            let row = vec![CellValue::String("Westland".into())];
            let related = RelatedRows {
                index: 0,
                result: Ok((vec![column("code", "varchar")], vec![row.clone()])),
                truncated: false,
            };
            view.set_result((vec![column("x", "varchar")], row), vec![related], cx);
            view.drill(0, cx);
        });
        runs.bench.view.read_with(cx, |nb, _| {
            let output = &nb.analysis.outputs["cell_3"];
            let origin = output.provenance.origin.as_ref().expect("what made it");
            assert_eq!(origin.run_id.as_ref(), Some(&output.run_id));
            output.run_id.clone()
        })
    };
    let (first, second) = (drill(), drill());
    assert_ne!(first, second);
}

// ── Runs kept by older versions ───────────────────────────────────────────

#[gpui::test]
fn masked_older_run_of_an_edited_cell_is_hidden(cx: &mut TestAppContext) {
    let (runs, cx) = edited_cell(cx);
    runs.as_saved_before(0, "cell_2", cx);
    runs.mask_region(cx);
    let first = runs.past(0, "cell_2", cx);
    assert!(!first.contains("Westland"), "{first}");
}

/// The figures of a check on `x` with `region` masked: of a run of only the
/// check in History, and of a run of the check and `orders`, but not of the
/// cell it reads, in an export. (A run without any output has no export.)
fn check_without_its_input(source: &str, value: &str, cx: &mut TestAppContext) -> [String; 2] {
    let spec = json!({"input": "cell_2", "assertions": [
        {"kind": "accepted_values", "column": "x", "values": ["Nowhere"]}
    ]});
    let checks = cell("cell_3", CellKind::Assertion, "", spec);
    let (runs, cx) = recorded(vec![sql_cell("cell_2", None, source), checks], cx);
    let view = &runs.bench.view;
    runs.run_all(&[("x", value)], cx);
    view.update(cx, |nb, cx| nb.request_run_from_host("cell_3", cx));
    cx.run_until_parked();
    draw(view, cx);
    view.update(cx, |nb, cx| {
        nb.selected = vec!["cell_1".into(), "cell_3".into()];
        nb.run_scope(RunScope::Selected, None, cx);
    });
    answer(&runs.bench.results, SQL, sales(), cx);
    draw(view, cx);
    cx.run_until_parked();
    view.update(cx, |nb, _| {
        let recorded = nb.recorded_runs();
        assert_eq!(recorded.len(), 3);
        for run in &recorded[1..] {
            assert!(run.cells.iter().all(|cell| cell.cell_id != "cell_2"));
            let checks = details_of(run).assertions["cell_3"].to_string();
            assert!(checks.contains(value), "{checks}");
        }
    });
    runs.mask_region(cx);
    let exported = view.read_with(cx, |nb, cx| {
        let runs = nb.export_snapshot(cx).runs;
        let run = runs.iter().find(|run| !run.outputs.contains_key("cell_2"));
        details_of(&run.expect("the run").record).assertions["cell_3"].to_string()
    });
    [checks_in_run(&runs, 1, cx), exported]
}

#[gpui::test]
fn masked_check_run_alone_keeps_the_figures_of_other_columns(cx: &mut TestAppContext) {
    for shown in check_without_its_input(DAY, "2026-01-04", cx) {
        assert!(shown.contains("2026-01-04"), "{shown}");
    }
}

#[gpui::test]
fn masked_check_run_alone_hides_the_figures_of_a_masked_column(cx: &mut TestAppContext) {
    for shown in check_without_its_input(REGION, "Westland", cx) {
        assert!(!shown.contains("Westland"), "{shown}");
    }
}

/// The parent held masked values when the check read it, and does not now.
#[gpui::test]
fn masked_check_against_a_replaced_parent_shows_no_evidence(cx: &mut TestAppContext) {
    let spec = json!({"input": "cell_1", "assertions": [
        {"kind": "referential", "column": "day", "parent": "cell_2", "parent_column": "x"}
    ]});
    let checks = cell("cell_3", CellKind::Assertion, "", spec);
    let (runs, cx) = recorded(vec![sql_cell("cell_2", None, REGION), checks], cx);
    runs.run_all(&[("x", "Westland")], cx);
    runs.bench
        .view
        .update(cx, |nb, cx| nb.request_run_from_host("cell_3", cx));
    cx.run_until_parked();
    runs.edit("cell_2", DAY, cx);
    runs.run_cell(0, ("x", "2026-01-04"), cx);
    let shown = |cx: &mut VisualTestContext| {
        draw(&runs.bench.view, cx);
        runs.bench.view.read_with(cx, |nb, cx| {
            let Some(CellViewHandle::Assertion(checks)) = nb.analysis.views.get("cell_3") else {
                panic!("an assertion view");
            };
            format!("{:?}", checks.read(cx).shown_outcomes(cx))
        })
    };
    assert!(shown(cx).contains("2026-01-04"));
    runs.mask_region(cx);
    let after = shown(cx);
    assert!(!after.contains("2026-01-04"), "{after}");
}

/// The app has no value of the previous run, so nothing of it can show.
#[gpui::test]
fn masked_live_kpi_with_a_previous_run_still_shows(cx: &mut TestAppContext) {
    let spec = json!({"input": "cell_1", "baseline": "previous_run", "tiles": [
        {"label": "Total", "kpi": {
            "value": {"kind": "aggregate", "column": "revenue", "aggregate": "sum"},
            "comparison": {"kind": "baseline"}}}
    ]});
    let (runs, cx) = recorded(vec![cell("cell_2", CellKind::Kpi, "", spec)], cx);
    runs.run_all(&[], cx);
    let seen = |cx: &mut VisualTestContext| {
        draw(&runs.bench.view, cx);
        runs.bench.view.update(cx, |nb, cx| {
            // A dashboard tile draws from these inputs too.
            let inputs = nb.visual_inputs("cell_2", VisualKind::Kpi, false, cx);
            let drawn = super::visual::kpi::evaluate(&inputs).unwrap().1;
            let exported = nb.export_snapshot(cx).outputs;
            let read_by_ai = super::ai::inputs::outputs(nb, cx);
            nb.open_find(false, cx);
            nb.set_find_options(|find| find.include_data = true, cx);
            nb.set_find_query("Total", cx);
            let found = nb.editing.find.as_ref().unwrap().matches.len();
            let texts = [
                format!("{drawn:?}"),
                format!("{:?}", nb.shown_output("cell_2", cx).unwrap().rows),
                format!("{:?}", exported["cell_2"].rows),
                format!("{:?}", read_by_ai["cell_2"].rows),
            ];
            (texts, found)
        })
    };
    let before = seen(cx);
    for text in &before.0 {
        assert!(text.contains("20"), "{text}");
    }
    runs.mask_region(cx);
    assert_eq!(seen(cx), before);
}

/// As [`masked_command_line_kpi_hides_the_value_of_the_previous_run`], with
/// the output kept.
#[gpui::test]
fn masked_command_line_kpi_output_hides_the_value_of_the_previous_run(cx: &mut TestAppContext) {
    let spec = json!({"input": "cell_1", "baseline": "previous_run",
        "value": {"kind": "aggregate", "column": "revenue", "aggregate": "sum"},
        "comparison": {"kind": "baseline"}});
    let (runs, cx) = recorded(vec![cell("cell_2", CellKind::Kpi, "", spec)], cx);
    runs.run_all(&[], cx);
    runs.bench.view.update(cx, |nb, _| {
        let run = nb.recorded_runs()[0].clone();
        let scope = nb.trust.scope.clone().unwrap();
        let output = CellOutput::capped(
            vec![column("value", "double"), column("comparison", "double")],
            vec![vec![CellValue::F64(20.0), CellValue::F64(73251.0)]],
            None,
            100,
            1,
            run.run_id.clone(),
            Fingerprint(String::new()),
            Provenance::default(),
        );
        runs.stores
            .put_run_output(&scope, None, &run.run_id, "cell_2", &output)
            .unwrap();
    });
    runs.mask_region(cx);
    let shown = runs.past(0, "cell_2", cx);
    assert!(!shown.contains("73251"), "{shown}");
}

/// Only the command line compares a KPI with the previous run of its input.
#[gpui::test]
fn masked_command_line_kpi_hides_the_value_of_the_previous_run(cx: &mut TestAppContext) {
    let spec = json!({"input": "cell_2", "baseline": "previous_run",
        "value": {"kind": "aggregate", "column": "x", "aggregate": "sum"},
        "comparison": {"kind": "baseline"}});
    let parsed = KpiCellSpec::parse(&spec).unwrap();
    assert!(parsed.baseline_is_previous_run() && parsed.uses_baseline());
    let kpi = cell("cell_3", CellKind::Kpi, "", spec);
    let (runs, cx) = recorded(vec![sql_cell("cell_2", None, DAY), kpi], cx);
    runs.run_all(&[], cx);
    returns_number(&runs, 0, 12.5, cx);
    let kept = |cx: &mut VisualTestContext| {
        runs.bench.view.update(cx, |nb, cx| {
            let mut run = nb.recorded_runs()[0].clone();
            // As the command line keeps it: the result, and no output.
            run.cells.retain(|cell| cell.cell_id != "cell_3");
            let result = json!({"value": 12.5, "previous": 73251.0});
            run.extra.get_mut(DETAILS_KEY).unwrap()["kpis"] = json!({"cell_3": result});
            nb.shown_run_outputs(&mut run, cx);
            format!("{:?}", details_of(&run).kpis)
        })
    };
    runs.bench
        .mask_by_rule("revenue", RuleScope::ColumnName, cx);
    let shown = kept(cx);
    assert!(!shown.contains("73251"), "{shown}");
}

/// It does not say what the check compared with.
#[gpui::test]
fn masked_older_drift_check_is_hidden(cx: &mut TestAppContext) {
    let (runs, cx) = drifted(DAY, REGION, cx);
    runs.bench
        .mask_by_rule("revenue", RuleScope::ColumnName, cx);
    assert!(checks_in_run(&runs, 1, cx).contains("73251"));
    runs.as_saved_before(1, &compared_key("cell_3"), cx);
    let shown = checks_in_run(&runs, 1, cx);
    assert!(!shown.contains("73251"), "{shown}");
}

#[gpui::test]
fn masked_older_run_that_is_hidden_says_why(cx: &mut TestAppContext) {
    let (runs, cx) = edited_cell(cx);
    runs.as_saved_before(0, "cell_2", cx);
    runs.mask_region(cx);
    let hidden = |n: usize, cx: &mut VisualTestContext| {
        runs.bench.view.update(cx, |nb, cx| {
            let run = nb.recorded_runs()[n].run_id.clone();
            nb.open_run(&run, cx);
            let opened = nb.analysis.history.opened.as_ref().expect("an open run");
            opened.unknown.iter().cloned().collect::<Vec<_>>()
        })
    };
    assert_eq!(hidden(0, cx), ["cell_2"]);
    assert!(hidden(1, cx).is_empty(), "it knows what made its values");
    let first = runs
        .bench
        .view
        .update(cx, |nb, _| nb.recorded_runs()[0].run_id.clone());
    compared(&runs, SideSource::Run(first), cx);
    let said = runs.bench.view.read_with(cx, |nb, cx| {
        let mut diffs = nb.analysis.diff_sides.keys();
        nb.diff_of_unknown(diffs.next().expect("a diff"), cx)
    });
    assert!(said, "the diff says so too");
}

#[gpui::test]
fn masked_older_run_of_an_unchanged_cell_is_masked_as_now(cx: &mut TestAppContext) {
    let cells = vec![
        sql_cell("cell_2", None, REGION),
        sql_cell("cell_3", None, DAY),
    ];
    let (runs, cx) = recorded(cells, cx);
    runs.run_all(&[("x", "Westland"), ("x", "2026-01-04")], cx);
    for id in ["cell_1", "cell_2", "cell_3"] {
        runs.as_saved_before(0, id, cx);
    }
    runs.mask_region(cx);
    assert!(!runs.past(0, "cell_2", cx).contains("Westland"));
    assert!(runs.past(0, "cell_3", cx).contains("2026-01-04"));
    let orders = runs.past(0, "cell_1", cx);
    assert!(orders.contains("2026-01-04") && !orders.contains("Westland"));
}

#[gpui::test]
fn masked_older_run_of_a_deleted_cell_is_hidden(cx: &mut TestAppContext) {
    let (runs, cx) = recorded(vec![sql_cell("cell_2", None, REGION)], cx);
    runs.run_all(&[("x", "Westland")], cx);
    runs.as_saved_before(0, "cell_2", cx);
    runs.mask_region(cx);
    runs.bench.view.update(cx, |nb, _| {
        nb.doc.model_mut().cells.retain(|cell| cell.id != "cell_2");
    });
    let first = runs.past(0, "cell_2", cx);
    assert!(!first.contains("Westland"), "{first}");
}

/// To PostgreSQL `--1` starts a comment, to MySQL it does not, and the run
/// does not say which of them it was.
#[gpui::test]
fn masked_older_run_without_an_engine_is_read_as_any(cx: &mut TestAppContext) {
    let source = "SELECT day AS x FROM {{orders}} WHERE 1=5--1 \
                  UNION SELECT region FROM {{orders}}";
    let (runs, cx) = recorded(vec![sql_cell("cell_2", None, source)], cx);
    runs.bench.view.update(cx, |nb, cx| {
        let postgres = engine_choice(DatabaseType::Postgres);
        nb.set_cell_connection("cell_2", Some(postgres), cx);
    });
    runs.run_all(&[("x", "Westland")], cx);
    runs.as_saved_before(0, "cell_2", cx);
    runs.mask_region(cx);
    let first = runs.past(0, "cell_2", cx);
    assert!(!first.contains("Westland"), "{first}");
}

/// To MySQL `b` reads `cell_3`, which reads `b`: what `cell_3` shows must not
/// be decided while the masks of `b` are not known yet.
#[gpui::test]
fn masked_cells_that_seem_to_read_each_other_stay_masked(cx: &mut TestAppContext) {
    let source = "SELECT region AS x FROM {{orders}} WHERE 1=5--1 \
                  AND 1 IN (SELECT 1 FROM {{cell_3}})";
    let cells = vec![
        sql_cell("cell_2", Some("b"), source),
        sql_cell("cell_3", None, "SELECT x AS y FROM {{b}}"),
    ];
    let (runs, cx) = recorded(cells, cx);
    runs.bench.view.update(cx, |nb, cx| {
        let postgres = engine_choice(DatabaseType::Postgres);
        nb.set_cell_connection("cell_2", Some(postgres), cx);
    });
    runs.grids[0].update(cx, |grid, _| grid.set_source_db_type(DatabaseType::MySql));
    runs.run_all(&[("x", "Westland"), ("y", "Westland")], cx);
    runs.mask_region(cx);
    let shown = runs.bench.view.read_with(cx, |nb, cx| {
        format!("{:?}", nb.shown_output("cell_3", cx).unwrap().rows)
    });
    assert!(!shown.contains("Westland"), "{shown}");
}

// ── A connection switched while a cell runs ───────────────────────────────

/// Two connections of the user's; only the first one masks `email`.
fn connections() -> [ConnectionChoice; 2] {
    ["A", "B"].map(|name| {
        let mut profile =
            ConnectionStore::create_sql_login(name, "127.0.0.1", 1, None, "u", "", true, false);
        if name == "A" {
            profile.masking.include.push(sqlly_core::MaskRule {
                pattern: "email".into(),
                scope: RuleScope::ColumnName,
            });
        }
        let id = profile.id.0;
        ConnectionStore::global().add(profile);
        ConnectionChoice {
            profile_id: id.to_string(),
            label: name.into(),
            database_type: DatabaseType::SqlServer,
            ..ConnectionChoice::default()
        }
    })
}

/// Run `orders` on the first connection, and switch to the second one before
/// it answers.
fn switch_during_the_run(runs: &Runs, cx: &mut VisualTestContext) -> [ConnectionChoice; 2] {
    let [a, b] = connections();
    let view = &runs.bench.view;
    view.update(cx, |nb, cx| {
        nb.set_tab_connection(Some(a.clone()), cx);
        nb.run_all(cx);
        nb.mark_started("cell_1");
    });
    let ran_on = a.profile_id.parse().unwrap();
    let profile = ConnectionStore::global().get(ran_on).unwrap();
    let grid = &runs.bench.results;
    grid.update(cx, |grid, _| grid.set_masking_sources([&profile]));
    view.update(cx, |nb, cx| nb.set_tab_connection(Some(b.clone()), cx));
    let rows = vec![vec![CellValue::String("westland@example.com".into())]];
    let result = (vec![column("email", "varchar")], rows);
    answer(grid, SQL, result, cx);
    draw(view, cx);
    [a, b]
}

#[gpui::test]
fn masked_run_belongs_to_the_connection_it_started_on(cx: &mut TestAppContext) {
    let (runs, cx) = recorded(Vec::new(), cx);
    let [a, b] = switch_during_the_run(&runs, cx);
    let connection = runs
        .bench
        .view
        .read_with(cx, |nb, _| nb.outputs.get("cell_1").unwrap())
        .provenance
        .connection_id;
    assert_eq!(connection.unwrap().to_string(), a.profile_id);
    let kept = |choice: &ConnectionChoice, cx: &mut VisualTestContext| {
        runs.bench.view.update(cx, |nb, cx| {
            nb.set_tab_connection(Some(choice.clone()), cx);
            let mut run = nb.recorded_runs()[0].clone();
            let outputs = nb.shown_run_outputs(&mut run, cx);
            outputs.get("cell_1").map(|o| format!("{:?}", o.rows))
        })
    };
    assert_eq!(kept(&b, cx), None, "the run was not B's");
    let shown = kept(&a, cx).expect("the run was A's");
    assert!(shown.contains(HIDDEN_VALUE), "{shown}");
}

#[gpui::test]
fn masked_snapshot_belongs_to_the_connection_it_was_read_from(cx: &mut TestAppContext) {
    let (runs, cx) = recorded(Vec::new(), cx);
    let [a, _] = switch_during_the_run(&runs, cx);
    runs.bench.view.update(cx, |nb, cx| {
        assert!(nb.pin_snapshot("cell_1", "first", cx));
        let scope = nb.trust.scope.clone().unwrap();
        let entries = runs.stores.snapshots(&scope);
        let identity = entries[0].identity.as_ref().expect("whose it is");
        assert_eq!(identity.profile_id, a.profile_id);
    });
}

/// Notes whose outputs it is asked to keep.
#[derive(Default)]
struct KeptFor(RefCell<Vec<String>>);

impl CacheBackend for KeptFor {
    fn store(&self, key: &CacheKey, _: &CellOutput, _: StoreOptions) -> Result<(), String> {
        self.0.borrow_mut().push(key.identity.profile_id.clone());
        Ok(())
    }

    fn load(&self, _: &CacheKey) -> Option<CachedOutput> {
        None
    }

    fn clear_profile(&self, _: &str) -> Result<usize, String> {
        Ok(0)
    }

    fn clear_all(&self) -> Result<usize, String> {
        Ok(0)
    }
}

#[gpui::test]
fn masked_cell_cache_files_rows_under_the_connection_they_came_from(cx: &mut TestAppContext) {
    let (runs, cx) = recorded(Vec::new(), cx);
    let kept = Rc::new(KeptFor::default());
    runs.bench.view.update(cx, |nb, _| {
        let settings = CacheSettings {
            storage: CacheStorage::EncryptedDisk,
            clear_on_disconnect: false,
        };
        set_cache_settings(nb.doc.model_mut().cell_mut("cell_1").unwrap(), settings);
        nb.encrypted_cache = Some(kept.clone());
    });
    let [a, _] = switch_during_the_run(&runs, cx);
    assert_eq!(*kept.0.borrow(), [a.profile_id]);
}
