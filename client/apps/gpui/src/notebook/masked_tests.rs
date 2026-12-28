//! Values of masked columns in the notebook: none may be drawn, listed,
//! found or exported, whichever cell shows them, while cells still compute
//! from the real ones.

use std::rc::Rc;

use gpui::{
    AppContext as _, Entity, ParentElement as _, Styled as _, TestAppContext, VisualTestContext,
    px, size,
};
use serde_json::{Value, json};
use sqlly_core::{CellValue, DatabaseType, MaskRule, ResultColumn, RuleScope};
use sqlly_services::QueryEvent;
use sqlly_services::notebook::cells::spec::CrossFilter;
use sqlly_services::notebook::params::{AllowedValues, ParamType, ParameterDef};
use sqlly_services::notebook::{Cell, CellKind, ExecutionPolicy, NotebookDoc};

use super::connection::ConnectionChoice;
use super::view::{NotebookOpening, NotebookView};
use super::visual::VisualKind;
use crate::connection::{ConnectionStore, TestStoreGuard};
use crate::results::ResultsView;

const HIDDEN: &str = "••••••";
pub(super) const SQL: &str = "SELECT region, day, revenue FROM sales";

/// A notebook on a connection of its own, away from the user's files.
pub(super) struct Bench {
    _dir: tempfile::TempDir,
    _store: TestStoreGuard,
    connection: uuid::Uuid,
    pub(super) view: Entity<NotebookView>,
    pub(super) results: Entity<ResultsView>,
}

impl Drop for Bench {
    fn drop(&mut self) {
        super::autosave::set_test_root(None);
    }
}

impl Bench {
    /// Mask `column` in the grid of the SQL cell, as "Mask here" does.
    pub(super) fn mask_here(&self, column: &str, cx: &mut VisualTestContext) {
        self.results
            .update(cx, |results, cx| results.mask_column_here(column, cx));
        cx.run_until_parked();
        draw(&self.view, cx);
        cx.run_until_parked();
        draw(&self.view, cx);
    }

    /// Mask what `pattern` matches on the connection.
    pub(super) fn mask_by_rule(&self, pattern: &str, scope: RuleScope, cx: &mut VisualTestContext) {
        let store = ConnectionStore::global();
        let mut profile = store.get(self.connection).unwrap();
        profile.masking.include.push(MaskRule {
            pattern: pattern.into(),
            scope,
        });
        store.update(self.connection, profile);
        draw(&self.view, cx);
        cx.run_until_parked();
        draw(&self.view, cx);
    }
}

pub(super) fn draw(view: &Entity<NotebookView>, cx: &mut VisualTestContext) {
    let view = view.clone();
    cx.draw(
        gpui::Point::default(),
        size(px(1400.0), px(2800.0)),
        move |_, _| gpui::div().size_full().child(view.clone()),
    );
}

pub(super) fn cell(id: &str, kind: CellKind, source: &str, spec: Value) -> Cell {
    let mut cell = Cell::new(id, kind, ExecutionPolicy::default());
    cell.source = source.to_string();
    cell.spec = spec;
    cell
}

pub(super) fn column(name: &str, data_type: &str) -> ResultColumn {
    ResultColumn {
        name: name.into(),
        data_type: data_type.into(),
        nullable: true,
    }
}

pub(super) fn sales() -> (Vec<ResultColumn>, Vec<Vec<CellValue>>) {
    let rows = [("Westland", 10.0), ("Eastland", 4.0), ("Westland", 6.0)];
    (
        vec![
            column("region", "varchar"),
            column("day", "date"),
            column("revenue", "float"),
        ],
        rows.iter()
            .map(|(region, revenue)| {
                vec![
                    CellValue::String((*region).into()),
                    CellValue::String("2026-01-04".into()),
                    CellValue::F64(*revenue),
                ]
            })
            .collect(),
    )
}

/// Answer the run of a SQL cell shown in `results`.
pub(super) fn answer(
    results: &Entity<ResultsView>,
    sql: &str,
    (columns, rows): (Vec<ResultColumn>, Vec<Vec<CellValue>>),
    cx: &mut VisualTestContext,
) {
    results.update(cx, |results, cx| {
        results.set_query_sql(sql, cx);
        results.handle_event(QueryEvent::Started, cx);
        results.handle_event(QueryEvent::ResultSet { index: 0, columns }, cx);
        results.handle_event(QueryEvent::Rows { index: 0, rows }, cx);
        results.handle_event(QueryEvent::Completed { elapsed_ms: 3 }, cx);
    });
    cx.run_until_parked();
}

/// A connection to `engine` that a cell can be switched to.
pub(super) fn engine_choice(engine: DatabaseType) -> ConnectionChoice {
    let id = uuid::Uuid::from_u128(if engine == DatabaseType::MySql { 1 } else { 2 });
    ConnectionChoice {
        profile_id: id.to_string(),
        label: format!("{engine:?}"),
        database_type: engine,
        ..ConnectionChoice::default()
    }
}

fn engine_choices() -> Vec<ConnectionChoice> {
    vec![
        engine_choice(DatabaseType::MySql),
        engine_choice(DatabaseType::Postgres),
    ]
}

/// A notebook with SQL cell `orders` (`cell_1`) and `cells`, not run yet.
pub(super) fn open(
    cells: Vec<Cell>,
    parameters: Vec<ParameterDef>,
    cx: &mut TestAppContext,
) -> (Bench, &mut VisualTestContext) {
    let dir = tempfile::tempdir().unwrap();
    super::autosave::set_test_root(Some(dir.path().join("autosave")));
    let store = ConnectionStore::from_path(dir.path().join("connections.json"));
    let store = TestStoreGuard::with(store);
    let profile =
        ConnectionStore::create_sql_login("X", "127.0.0.1", 1, None, "u", "", true, false);
    let connection = profile.id.0;
    ConnectionStore::global().add(profile);
    let mut model = NotebookDoc::empty("nbmasked", "Masked");
    let mut orders = cell("cell_1", CellKind::Sql, SQL, Value::Null);
    orders.name = Some("orders".into());
    model.cells.push(orders);
    model.cells.extend(cells);
    model.parameters = parameters;
    cx.update(|cx| {
        if cx.try_global::<gpui_component::Theme>().is_none() {
            gpui_component::init(cx);
        }
        crate::editor::register_keybindings(cx);
    });
    let (root, cx) = cx.add_window_view(|window, cx| {
        let notebook = cx.new(|cx| {
            NotebookView::with_choices(model, NotebookOpening::New, Rc::new(engine_choices), cx)
        });
        gpui_component::Root::new(notebook, window, cx)
    });
    let view = cx.update(|_, cx| {
        let view = root.read(cx).view().clone();
        view.downcast::<NotebookView>().unwrap()
    });
    let results = cx.update(|_, cx| cx.new(ResultsView::new));
    view.update(cx, |nb, cx| {
        nb.attach_results("cell_1", results.clone(), cx)
    });
    let bench = Bench {
        _dir: dir,
        _store: store,
        connection,
        view,
        results,
    };
    (bench, cx)
}

/// [`open`], run and drawn.
pub(super) fn run(cells: Vec<Cell>, cx: &mut TestAppContext) -> (Bench, &mut VisualTestContext) {
    let (bench, cx) = open(cells, Vec::new(), cx);
    draw(&bench.view, cx);
    bench.view.update(cx, |nb, cx| nb.run_all(cx));
    answer(&bench.results, SQL, sales(), cx);
    draw(&bench.view, cx);
    cx.run_until_parked();
    (bench, cx)
}

fn chart() -> Cell {
    cell(
        "cell_2",
        CellKind::Chart,
        "",
        json!({"input": "cell_1", "chart": {"kind": "bar", "x": {"column": "region"},
            "y": [{"column": "revenue"}], "aggregate": "sum"}}),
    )
}

fn total() -> Cell {
    let mut total = cell(
        "cell_2",
        CellKind::Scalar,
        "sum(orders.revenue)",
        json!({"inputs": ["cell_1"]}),
    );
    total.name = Some("total".into());
    total
}

/// The rows that visual cell `cell_2` draws from.
fn drawn_from(bench: &Bench, kind: VisualKind, cx: &mut VisualTestContext) -> String {
    bench.view.read_with(cx, |nb, cx| {
        let inputs = nb.visual_inputs("cell_2", kind, false, cx);
        let (_, rows) = inputs.input_rows().expect("the input ran");
        assert_eq!(rows.len(), 3);
        format!("{rows:?}")
    })
}

#[gpui::test]
fn masked_notebook_chart_draws_no_masked_value(cx: &mut TestAppContext) {
    let (bench, cx) = run(vec![chart()], cx);
    let svg = |cx: &mut VisualTestContext| {
        bench.view.read_with(cx, |nb, cx| {
            let chart = nb.visual.slots["cell_2"].view.read(cx);
            chart.chart_svg(960.0, 360.0).unwrap()
        })
    };
    assert!(svg(cx).contains("Westland"));
    bench.mask_here("region", cx);
    let shown = svg(cx);
    assert!(!shown.contains("Westland") && !shown.contains("Eastland"));
    assert!(!drawn_from(&bench, VisualKind::Chart, cx).contains("Westland"));
}

#[gpui::test]
fn masked_notebook_table_grid_holds_no_masked_value(cx: &mut TestAppContext) {
    let table = cell("cell_2", CellKind::Table, "", json!({"input": "cell_1"}));
    let (bench, cx) = run(vec![table], cx);
    let grid = |cx: &mut VisualTestContext| {
        bench.view.read_with(cx, |nb, cx| {
            let table = nb.visual.slots["cell_2"].view.read(cx);
            let results = table.table.results.as_ref().unwrap().read(cx);
            format!("{:?}", results.result_set_at(0).unwrap().rows)
        })
    };
    assert!(grid(cx).contains("Westland"));
    bench.mask_here("region", cx);
    let shown = grid(cx);
    assert!(!shown.contains("Westland"), "{shown}");
    assert!(shown.contains(HIDDEN) && shown.contains("10"), "{shown}");
}

#[gpui::test]
fn masked_notebook_pivot_groups_by_no_masked_value(cx: &mut TestAppContext) {
    let pivot = cell(
        "cell_2",
        CellKind::Pivot,
        "",
        json!({"input": "cell_1", "pivot": {"rows": ["region"], "value": "revenue"}}),
    );
    let (bench, cx) = run(vec![pivot], cx);
    assert!(drawn_from(&bench, VisualKind::Pivot, cx).contains("Westland"));
    bench.mask_here("region", cx);
    assert!(!drawn_from(&bench, VisualKind::Pivot, cx).contains("Westland"));
}

#[gpui::test]
fn masked_notebook_kpi_of_a_masked_column_has_no_value(cx: &mut TestAppContext) {
    let kpi = cell(
        "cell_2",
        CellKind::Kpi,
        "",
        json!({"input": "cell_1", "tiles": [{"label": "Total", "kpi": {
            "value": {"kind": "aggregate", "column": "revenue", "aggregate": "sum"}}}]}),
    );
    let (bench, cx) = run(vec![kpi], cx);
    let figures = |cx: &mut VisualTestContext| {
        bench.view.read_with(cx, |nb, cx| {
            let inputs = nb.visual_inputs("cell_2", VisualKind::Kpi, false, cx);
            format!("{:?}", super::visual::kpi::evaluate(&inputs).unwrap().1)
        })
    };
    assert!(figures(cx).contains("20"));
    bench.mask_here("revenue", cx);
    let shown = figures(cx);
    assert!(!shown.contains("20"), "{shown}");
}

#[gpui::test]
fn masked_notebook_cells_follow_the_masks_of_the_connection(cx: &mut TestAppContext) {
    let (bench, cx) = run(vec![chart()], cx);
    assert!(drawn_from(&bench, VisualKind::Chart, cx).contains("Westland"));
    bench.mask_by_rule("reg*", RuleScope::ColumnName, cx);
    assert!(!drawn_from(&bench, VisualKind::Chart, cx).contains("Westland"));
}

#[gpui::test]
fn masked_notebook_cells_follow_a_rule_for_one_table(cx: &mut TestAppContext) {
    let (bench, cx) = run(vec![chart()], cx);
    bench.mask_by_rule("sales.city", RuleScope::TableDotColumn, cx);
    assert!(drawn_from(&bench, VisualKind::Chart, cx).contains("Westland"));
    bench.mask_by_rule("sales.region", RuleScope::TableDotColumn, cx);
    assert!(!drawn_from(&bench, VisualKind::Chart, cx).contains("Westland"));
}

/// An output can be older than the query its cell shows now, so the table that
/// query reads does not lift a rule: the column's name decides.
#[gpui::test]
fn masked_notebook_cells_follow_a_table_rule_by_the_name_of_the_column(cx: &mut TestAppContext) {
    let (bench, cx) = run(vec![chart()], cx);
    assert!(drawn_from(&bench, VisualKind::Chart, cx).contains("Westland"));
    bench.mask_by_rule("other.region", RuleScope::TableDotColumn, cx);
    assert!(!drawn_from(&bench, VisualKind::Chart, cx).contains("Westland"));
}

#[gpui::test]
fn masked_notebook_scalar_is_hidden_in_text_and_still_runs(cx: &mut TestAppContext) {
    let (bench, cx) = run(
        vec![
            total(),
            cell(
                "cell_3",
                CellKind::Markdown,
                "Total: {{total}}",
                Value::Null,
            ),
            cell(
                "cell_4",
                CellKind::Sql,
                "SELECT * FROM t WHERE amount > {{total}}",
                Value::Null,
            ),
        ],
        cx,
    );
    let text = |cx: &mut VisualTestContext| {
        let view = &bench.view;
        view.read_with(cx, |nb, _| nb.interpolate_markdown("cell_3").unwrap())
    };
    assert_eq!(text(cx), "Total: 20");
    bench.mask_here("revenue", cx);
    assert!(!text(cx).contains("20"), "{}", text(cx));
    bench.view.read_with(cx, |nb, _| {
        let request = nb.run_request("cell_4").unwrap();
        assert!(request.sql.contains("amount > 20"), "the database gets it");
        let kept = request.history_sql.expect("history has its own text");
        assert!(kept.contains("amount > "), "{kept}");
        assert!(!kept.contains("20"), "{kept}");
    });
}

#[gpui::test]
fn masked_notebook_find_matches_no_masked_value(cx: &mut TestAppContext) {
    let (bench, cx) = run(Vec::new(), cx);
    let found = |cx: &mut VisualTestContext| {
        bench.view.update(cx, |nb, cx| {
            nb.open_find(false, cx);
            nb.set_find_options(|find| find.include_data = true, cx);
            nb.set_find_query("Westland", cx);
            nb.editing.find.as_ref().unwrap().matches.len()
        })
    };
    assert!(found(cx) > 0);
    bench.mask_here("region", cx);
    assert_eq!(found(cx), 0);
}

#[gpui::test]
fn masked_notebook_export_has_no_masked_value(cx: &mut TestAppContext) {
    let table = cell("cell_2", CellKind::Table, "", json!({"input": "cell_1"}));
    let (bench, cx) = run(vec![table], cx);
    let exported = |cx: &mut VisualTestContext| {
        bench.view.read_with(cx, |nb, cx| {
            let snapshot = nb.export_snapshot(cx);
            assert_eq!(snapshot.outputs.len(), 2);
            format!("{:?}", snapshot.outputs)
        })
    };
    assert!(exported(cx).contains("Westland"));
    bench.mask_here("region", cx);
    assert!(!exported(cx).contains("Westland"));
}

#[gpui::test]
fn masked_notebook_parameter_offers_no_masked_value(cx: &mut TestAppContext) {
    let mut region = ParameterDef::new("region", ParamType::Enum);
    region.allowed_values = Some(AllowedValues::FromCell {
        from_cell: "orders".into(),
        value_column: "region".into(),
        label_column: None,
        limit: None,
    });
    let (bench, cx) = open(Vec::new(), vec![region], cx);
    draw(&bench.view, cx);
    bench.view.update(cx, |nb, cx| nb.run_all(cx));
    answer(&bench.results, SQL, sales(), cx);
    draw(&bench.view, cx);
    let offered = |cx: &mut VisualTestContext| {
        bench.view.read_with(cx, |nb, cx| {
            let place = super::params::widget::Surface::Rail;
            let widget = nb.param_ui.widget(&place, "region").unwrap();
            widget.read(cx).status().options.len()
        })
    };
    assert_eq!(offered(cx), 2);
    bench.mask_here("region", cx);
    assert_eq!(offered(cx), 0);
    let state = bench.view.read_with(cx, |nb, cx| {
        let place = super::params::widget::Surface::Rail;
        let widget = nb.param_ui.widget(&place, "region").unwrap();
        widget.read(cx).status().options_state.clone()
    });
    let said = crate::localization::text("notebook.params.options.values_masked");
    assert_eq!(state, super::params::widget::OptionsState::Failed(said));
}

#[gpui::test]
fn masked_notebook_filter_does_not_pick_rows_by_a_masked_value(cx: &mut TestAppContext) {
    let table = cell(
        "cell_3",
        CellKind::Table,
        "",
        json!({"input": "cell_1", "follows": "cell_2"}),
    );
    let (bench, cx) = run(vec![chart(), table], cx);
    let rows = |cx: &mut VisualTestContext| {
        bench.view.read_with(cx, |nb, cx| {
            let inputs = nb.visual_inputs("cell_3", VisualKind::Table, false, cx);
            let output = nb.outputs.get("cell_3").unwrap();
            (inputs.input_rows().unwrap().1.len(), output.rows.len())
        })
    };
    bench.view.update(cx, |nb, cx| {
        let filter = CrossFilter {
            source: "cell_2".into(),
            column: "region".into(),
            value: "Eastland".into(),
            grain: None,
        };
        let event = super::visual::VisualEvent::Filter {
            source: "cell_2".into(),
            filter: Some(filter),
        };
        nb.on_visual_event("cell_2", &event, cx);
    });
    assert_eq!(rows(cx), (1, 1));
    bench.mask_here("region", cx);
    assert_eq!(rows(cx), (3, 3));
}

#[gpui::test]
fn masked_notebook_search_does_not_find_a_masked_value(cx: &mut TestAppContext) {
    let spec = json!({"input": "cell_1", "search": "Eastland"});
    let (bench, cx) = run(vec![cell("cell_2", CellKind::Table, "", spec)], cx);
    let rows = |cx: &mut VisualTestContext| {
        let view = &bench.view;
        view.read_with(cx, |nb, _| nb.outputs.get("cell_2").unwrap().rows.len())
    };
    assert_eq!(rows(cx), 1);
    bench.mask_here("region", cx);
    assert_eq!(rows(cx), 0);
}

pub(super) fn dashboard() -> Cell {
    cell(
        "cell_2",
        CellKind::Layout,
        "",
        json!({"sections": [{"id": "s1", "tabs": [{"id": "tab1", "tiles": [{
            "id": "t1", "cell": "cell_1", "span": 12,
            "drill": {"section": "s1", "param": "region", "column": "region"}
        }]}]}]}),
    )
}

#[gpui::test]
fn masked_notebook_drill_through_offers_no_masked_value(cx: &mut TestAppContext) {
    let (bench, cx) = run(vec![dashboard()], cx);
    bench
        .view
        .update(cx, |nb, cx| nb.enter_dashboard("cell_2".into(), false, cx));
    draw(&bench.view, cx);
    let offered = |cx: &mut VisualTestContext| {
        let view = &bench.view;
        view.read_with(cx, |nb, _| nb.drill_choices("t1").len())
    };
    assert_eq!(offered(cx), 2);
    bench.mask_here("region", cx);
    assert_eq!(offered(cx), 0);
}

/// Missing values as zero must not turn masked ones into zeros.
#[gpui::test]
fn masked_notebook_chart_of_a_masked_measure_says_so(cx: &mut TestAppContext) {
    let mut chart = chart();
    chart.spec["chart"]["nulls"] = json!("zero");
    let (bench, cx) = run(vec![chart], cx);
    let drawn = |cx: &mut VisualTestContext| {
        bench.view.read_with(cx, |nb, cx| {
            let chart = nb.visual.slots["cell_2"].view.read(cx);
            chart.chart_svg(960.0, 360.0).unwrap()
        })
    };
    let before = drawn(cx);
    assert!(before.contains("Westland") && !before.contains("is masked"));
    bench.mask_here("revenue", cx);
    let said = drawn(cx);
    assert!(said.contains("revenue is masked"), "{said}");
    assert!(!said.contains("Westland"), "{said}");
}

/// The rows of the SQL cell that the agent of an AI cell reads.
fn read_by_ai(bench: &Bench, cx: &mut VisualTestContext) -> String {
    bench.view.read_with(cx, |nb, cx| {
        format!("{:?}", super::ai::inputs::outputs(nb, cx)["cell_1"].rows)
    })
}

#[gpui::test]
fn masked_notebook_ai_reads_no_masked_value(cx: &mut TestAppContext) {
    let (bench, cx) = run(Vec::new(), cx);
    assert!(read_by_ai(&bench, cx).contains("Westland"));
    bench.mask_here("region", cx);
    assert!(!read_by_ai(&bench, cx).contains("Westland"));
}

#[gpui::test]
fn masked_notebook_ai_reads_no_value_the_query_masks(cx: &mut TestAppContext) {
    let mask = "-- sqlly format: column=region; mask=2/2\n";
    for (directive, masked) in [("", false), (mask, true)] {
        let (bench, cx) = open(Vec::new(), Vec::new(), cx);
        draw(&bench.view, cx);
        bench.view.update(cx, |nb, cx| nb.run_all(cx));
        let sql = format!("{directive}{SQL}");
        answer(&bench.results, &sql, sales(), cx);
        draw(&bench.view, cx);
        assert_eq!(!read_by_ai(&bench, cx).contains("Westland"), masked);
    }
}

/// A Mask format saved in Settings after the run.
#[gpui::test]
fn masked_notebook_follows_a_format_saved_later(cx: &mut TestAppContext) {
    let table = cell("cell_2", CellKind::Table, "", json!({"input": "cell_1"}));
    let (bench, cx) = run(vec![table], cx);
    let shown = |cx: &mut VisualTestContext| {
        bench.view.read_with(cx, |nb, cx| {
            format!("{:?}", nb.shown_output("cell_1", cx).unwrap().rows)
        })
    };
    assert!(shown(cx).contains("Westland"));
    crate::tool_dialog::mask_by_format_for_test("region");
    crate::preferences::result_formats_changed_for_test();
    draw(&bench.view, cx);
    assert!(!shown(cx).contains("Westland"));
    crate::tool_dialog::mask_by_format_for_test("other");
    crate::preferences::result_formats_changed_for_test();
    draw(&bench.view, cx);
    assert!(shown(cx).contains("Westland"));
}
