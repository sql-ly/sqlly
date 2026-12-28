//! What of a notebook's outputs may be shown ([`super::masked`]): masks that
//! follow the data from cell to cell, analysis cells, and past runs.

use std::sync::Arc;

use gpui::{AppContext as _, Entity, TestAppContext, VisualTestContext};
use serde_json::{Value, json};
use sqlly_core::{CellValue, DatabaseType};
use sqlly_services::analytics::OutputView;
use sqlly_services::analytics::diff::diff_outputs;
use sqlly_services::notebook::cells::diff::DiffCellSpec;
use sqlly_services::notebook::{CellKind, CellOutput};
use sqlly_services::notebook_security::MemoryCacheKey;
use sqlly_services::notebook_security::cache::MasterKey;

use super::analysis::CellViewHandle;
use super::history::store::HistoryStores;
use super::masked::HIDDEN_VALUE;
use super::masked_tests::{Bench, answer, cell, column, draw, engine_choice, open, run, sales};
use super::view::NotebookView;
use crate::results::ResultsView;

fn shown(view: &Entity<NotebookView>, id: &str, cx: &mut VisualTestContext) -> CellOutput {
    view.read_with(cx, |nb, cx| (*nb.shown_output(id, cx).unwrap()).clone())
}

/// A notebook whose second SQL cell reads the first and returns `value` as
/// its only column `x`.
fn dependent<'a>(
    source: &str,
    value: &str,
    cx: &'a mut TestAppContext,
) -> (Bench, Entity<ResultsView>, &'a mut VisualTestContext) {
    let second = cell("cell_2", CellKind::Sql, source, Value::Null);
    let (bench, cx) = open(vec![second], Vec::new(), cx);
    draw(&bench.view, cx);
    let other = cx.update(|_, cx| cx.new(ResultsView::new));
    bench.view.update(cx, |nb, cx| {
        nb.attach_results("cell_2", other.clone(), cx);
        nb.run_all(cx);
    });
    answer(&bench.results, super::masked_tests::SQL, sales(), cx);
    let rows = vec![vec![CellValue::String(value.into())]];
    let result = (vec![column("x", "varchar")], rows);
    answer(&other, "SELECT x FROM y", result, cx);
    draw(&bench.view, cx);
    (bench, other, cx)
}

#[test]
fn masked_notebook_hidden_value_is_the_one_kpis_know() {
    use sqlly_services::analytics::kpi::HIDDEN_CELL;
    assert_eq!(HIDDEN_VALUE, HIDDEN_CELL);
}

#[gpui::test]
fn masked_notebook_registry_keeps_the_real_values(cx: &mut TestAppContext) {
    let (bench, cx) = run(Vec::new(), cx);
    let same = bench.view.read_with(cx, |nb, cx| {
        let raw = nb.outputs.get("cell_1").unwrap();
        Arc::ptr_eq(&raw, &nb.shown_output("cell_1", cx).unwrap())
    });
    assert!(same, "nothing is masked, nothing is copied");
    bench.mask_here("region", cx);
    let output = shown(&bench.view, "cell_1", cx);
    assert!(
        output
            .rows
            .iter()
            .all(|row| row[0] == CellValue::String(HIDDEN_VALUE.into()))
    );
    assert_eq!(output.rows[0][2], CellValue::F64(10.0));
    bench.view.read_with(cx, |nb, _| {
        let raw = nb.outputs.get("cell_1").unwrap();
        assert_eq!(raw.rows[0][0], CellValue::String("Westland".into()));
    });
}

#[gpui::test]
fn masked_notebook_follows_a_renamed_column_into_the_next_cell(cx: &mut TestAppContext) {
    let (bench, other, cx) = dependent("SELECT region AS x FROM {{orders}}", "Westland", cx);
    bench.mask_here("region", cx);
    let output = shown(&bench.view, "cell_2", cx);
    assert_eq!(output.rows[0][0], CellValue::String(HIDDEN_VALUE.into()));
    let grid = other.read_with(cx, |results, _| results.notebook_masks().unwrap());
    assert_eq!(grid.1, [true], "its own grid masks it too");
}

#[gpui::test]
fn masked_notebook_leaves_the_other_columns_of_the_next_cell(cx: &mut TestAppContext) {
    let (bench, _, cx) = dependent("SELECT day AS x FROM {{orders}}", "2026-01-04", cx);
    bench.mask_here("region", cx);
    let output = shown(&bench.view, "cell_2", cx);
    assert_eq!(output.rows[0][0], CellValue::String("2026-01-04".into()));
}

#[gpui::test]
fn masked_notebook_edit_after_the_run_unmasks_nothing(cx: &mut TestAppContext) {
    let (bench, _, cx) = dependent("SELECT region AS x FROM {{orders}}", "Westland", cx);
    bench.view.update(cx, |nb, _| {
        nb.doc.set_source("cell_2", "SELECT 1 AS x");
    });
    bench.mask_here("region", cx);
    let output = shown(&bench.view, "cell_2", cx);
    assert_eq!(output.rows[0][0], CellValue::String(HIDDEN_VALUE.into()));
}

#[gpui::test]
fn masked_notebook_edit_during_the_run_unmasks_nothing(cx: &mut TestAppContext) {
    let source = "SELECT region AS x FROM {{orders}}";
    let second = cell("cell_2", CellKind::Sql, source, Value::Null);
    let (bench, cx) = open(vec![second], Vec::new(), cx);
    draw(&bench.view, cx);
    let other = cx.update(|_, cx| cx.new(ResultsView::new));
    bench.view.update(cx, |nb, cx| {
        nb.attach_results("cell_2", other.clone(), cx);
        nb.run_all(cx);
    });
    answer(&bench.results, super::masked_tests::SQL, sales(), cx);
    bench.view.update(cx, |nb, _| {
        nb.mark_started("cell_2");
        nb.doc.set_source("cell_2", "SELECT 1 AS x");
    });
    let rows = vec![vec![CellValue::String("Westland".into())]];
    let result = (vec![column("x", "varchar")], rows);
    answer(&other, "SELECT x FROM y", result, cx);
    bench.mask_here("region", cx);
    let output = shown(&bench.view, "cell_2", cx);
    assert_eq!(output.rows[0][0], CellValue::String(HIDDEN_VALUE.into()));
}

/// To MySQL `5--1` is a sum, so what follows returns the regions; to
/// PostgreSQL it is a comment.
#[gpui::test]
fn masked_notebook_follows_the_engine_that_ran_the_cell(cx: &mut TestAppContext) {
    use DatabaseType::{MySql, Postgres};
    let source = "SELECT day AS x FROM {{orders}} WHERE 1=5--1 \
                  UNION SELECT region FROM sales WHERE region SOUNDS LIKE 'Westland'";
    for (ran, switched_during_the_run, masked) in [
        (MySql, Some(true), true),
        (MySql, Some(false), true),
        // The query has to be one that PostgreSQL returns nothing masked for.
        (Postgres, None, false),
    ] {
        let second = cell("cell_2", CellKind::Sql, source, Value::Null);
        let (bench, cx) = open(vec![second], Vec::new(), cx);
        draw(&bench.view, cx);
        let other = cx.update(|_, cx| cx.new(ResultsView::new));
        let connect = |engine: DatabaseType, cx: &mut VisualTestContext| {
            bench.view.update(cx, |nb, cx| {
                nb.set_cell_connection("cell_2", Some(engine_choice(engine)), cx);
                assert_eq!(nb.doc.database_type_for("cell_2"), engine);
            });
        };
        connect(ran, cx);
        bench.view.update(cx, |nb, cx| {
            nb.attach_results("cell_2", other.clone(), cx);
            nb.run_all(cx);
        });
        answer(&bench.results, super::masked_tests::SQL, sales(), cx);
        bench.view.update(cx, |nb, _| nb.mark_started("cell_2"));
        // As the app does when it runs the cell.
        other.update(cx, |results, _| results.set_source_db_type(ran));
        if switched_during_the_run == Some(true) {
            connect(Postgres, cx);
        }
        let rows = vec![vec![CellValue::String("Westland".into())]];
        let result = (vec![column("x", "varchar")], rows);
        answer(&other, "SELECT x FROM y", result, cx);
        if switched_during_the_run == Some(false) {
            connect(Postgres, cx);
        }
        let real = CellValue::String("Westland".into());
        assert_eq!(shown(&bench.view, "cell_2", cx).rows[0][0], real);
        bench.mask_here("region", cx);
        let output = shown(&bench.view, "cell_2", cx);
        assert_eq!(output.provenance.engine, Some(ran));
        let hidden = CellValue::String(HIDDEN_VALUE.into());
        let expected = if masked { hidden } else { real };
        assert_eq!(
            output.rows[0][0], expected,
            "{ran:?}, switched during the run: {switched_during_the_run:?}"
        );
        let grid = other.read_with(cx, |results, _| results.notebook_masks().unwrap());
        assert_eq!(grid.1, [masked], "its own grid does the same");
    }
}

#[gpui::test]
fn masked_notebook_profile_tells_no_masked_value(cx: &mut TestAppContext) {
    let profile = cell("cell_2", CellKind::Profile, "", json!({"input": "cell_1"}));
    let (bench, cx) = run(vec![profile], cx);
    let profiled = |cx: &mut VisualTestContext| {
        bench.view.read_with(cx, |nb, cx| {
            let Some(CellViewHandle::Profile(profile)) = nb.analysis.views.get("cell_2") else {
                panic!("a profile view");
            };
            let profile = profile.read(cx);
            format!("{:?}{:?}", profile.profile().unwrap(), profile.summary())
        })
    };
    assert!(profiled(cx).contains("Westland"));
    bench.mask_here("region", cx);
    let after = profiled(cx);
    assert!(!after.contains("Westland") && !after.contains("Eastland"));
    assert!(after.contains("2026-01-04"), "the other columns stay");
    bench.view.read_with(cx, |nb, cx| {
        let names = nb.masked_in_profile("cell_2", cx);
        assert_eq!(names, ["region"]);
    });
}

#[gpui::test]
fn masked_notebook_check_shows_no_masked_evidence(cx: &mut TestAppContext) {
    let checks = cell(
        "cell_2",
        CellKind::Assertion,
        "",
        json!({"input": "cell_1", "assertions": [
            {"kind": "row_count", "min": 1},
            {"kind": "accepted_values", "column": "region", "values": ["Westland"]}
        ]}),
    );
    let (bench, cx) = run(vec![checks], cx);
    let seen = |cx: &mut VisualTestContext| {
        bench.view.read_with(cx, |nb, cx| {
            let Some(CellViewHandle::Assertion(checks)) = nb.analysis.views.get("cell_2") else {
                panic!("an assertion view");
            };
            let checks = checks.read(cx);
            let (outcomes, sample) = (checks.shown_outcomes(cx), checks.shown_sample(1, cx));
            (outcomes[1].status, format!("{outcomes:?}{sample:?}"))
        })
    };
    let (status, before) = seen(cx);
    assert!(before.contains("Eastland"));
    bench.mask_here("region", cx);
    let (after, text) = seen(cx);
    assert!(!text.contains("Eastland"), "{text}");
    assert_eq!(after, status, "the verdict comes from the real values");
}

#[gpui::test]
fn masked_notebook_diff_shows_no_masked_value(cx: &mut TestAppContext) {
    let table = cell("cell_2", CellKind::Table, "", json!({"input": "cell_1"}));
    let (bench, cx) = run(vec![table], cx);
    let mut diff = DiffCellSpec::default();
    diff.left.cell = "cell_1".into();
    diff.right.cell = "cell_2".into();
    bench.mask_here("region", cx);
    bench.view.update(cx, |nb, cx| {
        let at = nb.doc.len();
        let id = nb.insert_cell(super::analysis::KIND_DIFF, at, cx);
        nb.set_cell_spec(&id, diff.to_spec(), cx);
        let (columns, rows) = sales();
        let left = OutputView::complete(&columns, &rows);
        let right = OutputView::complete(&columns, &rows[..1]);
        let raw = diff_outputs(&left, &right, &diff.options()).unwrap();
        let whole = format!("{raw:?}");
        assert!(
            whole.contains("Westland") && whole.contains("Eastland"),
            "{whole}"
        );
        let shown = nb.shown_diff(&id, &raw, &columns, &columns, cx);
        let text = format!("{shown:?}");
        assert!(!text.contains("Westland") && !text.contains("Eastland"));
        assert_eq!(shown.summary, raw.summary);
    });
}

#[gpui::test]
fn masked_notebook_entity_rows_follow_the_key(cx: &mut TestAppContext) {
    use sqlly_services::notebook::cells::entity_detail::{
        Direction, EntityDetailSpec, EntitySource, Relationship, TableName,
    };
    let spec = EntityDetailSpec {
        source: EntitySource::Row {
            cell: "cell_1".into(),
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
            columns: vec![("region".into(), "code".into())],
        }],
        ..EntityDetailSpec::default()
    };
    let detail = cell("cell_2", CellKind::EntityDetail, "", spec.to_spec());
    let (bench, cx) = run(vec![detail], cx);
    bench.mask_here("region", cx);
    bench.view.read_with(cx, |nb, cx| {
        let (key, _) = sales();
        let masked = nb.masked_in_entity("cell_2", None, &key, cx);
        assert_eq!(masked, [true, false, false]);
        let related = [column("code", "varchar"), column("size", "int")];
        let masked = nb.masked_in_entity("cell_2", Some(0), &related, cx);
        assert_eq!(masked, [true, false], "the key under its other name");
    });
}

#[gpui::test]
fn masked_notebook_past_run_is_masked_by_the_masks_of_today(cx: &mut TestAppContext) {
    let (bench, cx) = open(Vec::new(), Vec::new(), cx);
    let dir = tempfile::tempdir().unwrap();
    let key = MemoryCacheKey::with_key(MasterKey::from_bytes([9; 32]));
    let stores = Arc::new(HistoryStores::open(dir.path(), &key));
    bench
        .view
        .update(cx, |nb, _| nb.set_history_stores(stores.clone()));
    draw(&bench.view, cx);
    bench.view.update(cx, |nb, cx| nb.run_all(cx));
    answer(&bench.results, super::masked_tests::SQL, sales(), cx);
    draw(&bench.view, cx);
    let kept = |cx: &mut VisualTestContext| {
        bench.view.update(cx, |nb, cx| {
            let mut run = nb.recorded_runs()[0].clone();
            let outputs = nb.shown_run_outputs(&mut run, cx);
            assert_eq!(outputs.len(), 1, "the run kept its output");
            // An AI cell that compares runs reads the same.
            let compare = sqlly_services::notebook::cells::ai::CompareRef {
                before: run.run_id.clone(),
                after: String::new(),
            };
            let (before, _) = nb.ai_compare_runs(&compare, cx).expect("the run");
            assert_eq!(before.outputs.len(), 1);
            format!("{outputs:?} {:?}", before.outputs)
        })
    };
    assert!(kept(cx).contains("Westland"));
    bench.mask_here("region", cx);
    assert!(!kept(cx).contains("Westland"));
}

#[gpui::test]
fn masked_notebook_pivoted_transform_names_no_masked_value(cx: &mut TestAppContext) {
    let transform = cell(
        "cell_2",
        CellKind::Transform,
        "",
        json!({"input": "cell_1", "steps": [
            {"op": "pivot", "on": "region", "value": "revenue", "group_by": ["day"]}
        ]}),
    );
    crate::ensure_test_tokio_runtime();
    // The notebook's workspace opens on a tokio worker.
    cx.dispatcher.allow_parking();
    let (bench, cx) = run(vec![transform], cx);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while std::time::Instant::now() < deadline
        && bench
            .view
            .read_with(cx, |nb, _| nb.outputs.get("cell_2").is_none())
    {
        std::thread::sleep(std::time::Duration::from_millis(20));
        cx.run_until_parked();
    }
    let output = shown(&bench.view, "cell_2", cx);
    assert!(output.columns.iter().any(|c| c.name.contains("Westland")));
    bench.mask_here("region", cx);
    let output = shown(&bench.view, "cell_2", cx);
    assert!(!format!("{output:?}").contains("Westland"), "{output:?}");
    assert_eq!(output.columns[0].name, "day");
}

#[gpui::test]
fn masked_notebook_error_of_a_local_cell_quotes_no_value(cx: &mut TestAppContext) {
    let table = cell("cell_2", CellKind::Table, "", json!({"input": "cell_1"}));
    let (bench, cx) = run(vec![table], cx);
    let told = |cx: &mut VisualTestContext| {
        bench.view.read_with(cx, |nb, cx| {
            let error = "Could not convert string 'Westland' to INT32".to_string();
            let error = nb.hide_values_in_error("cell_2", error.into(), cx);
            crate::localization::message(&error)
        })
    };
    assert!(told(cx).contains("Westland"));
    bench.mask_here("region", cx);
    assert!(!told(cx).contains("Westland"));
}

#[gpui::test]
fn masked_notebook_dashboard_tile_grid_holds_no_masked_value(cx: &mut TestAppContext) {
    let (bench, cx) = run(vec![super::masked_tests::dashboard()], cx);
    bench
        .view
        .update(cx, |nb, cx| nb.enter_dashboard("cell_2".into(), false, cx));
    let tile = |cx: &mut VisualTestContext| {
        bench.view.update(cx, |nb, cx| {
            let grid = nb.tile_grid("cell_1", cx).unwrap();
            let state = grid.read(cx).state.read(cx);
            format!("{:?}", state.data.rows)
        })
    };
    assert!(tile(cx).contains("Westland"));
    bench.mask_here("region", cx);
    assert!(!tile(cx).contains("Westland"));
}
