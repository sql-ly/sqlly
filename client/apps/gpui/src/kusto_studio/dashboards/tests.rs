use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use gpui::{AppContext as _, Entity, TestAppContext, VisualTestContext};
use sqlly_core::{
    CellValue, ConnectionProfile, DatabaseType, ResultColumn, SecretProvider, SecretRef,
    StudioResult,
};
use sqlly_datatable::{ConditionalCondition, ConditionalKind};
use sqlly_kusto::RawTable;
use sqlly_kusto::dashboard::{
    Alert, AlertWatch, ApplyTo, Choices, ColorRule, Compare, Condition, ConditionOp, CrossFilter,
    Dashboard, DataSource, ParamKind, ParamValue, Parameter, Reading, RuleColor, RuleKind,
    Selection, SourceRef, Standing, Tile, TimeRange, TimeUnit, ValueType, Visual,
};
use sqlly_services::query::{QueryEvent, QueryExecutor, QueryHandle};

use super::board::{Board, Failure, Lists, Opening};
use super::store::{Entry, SaveError, Store};
use super::tile::{chart_spec, formatted, value_of_label};
use super::{edit, schedule};
use crate::kusto_studio::StudioContext;

/// Answers each query with the next prepared result and keeps what was sent.
#[derive(Default)]
struct Cluster {
    answers: Mutex<VecDeque<Result<Vec<Vec<CellValue>>, String>>>,
    sent: Mutex<Vec<(Option<String>, String)>>,
}

impl Cluster {
    fn sent(&self) -> Vec<(Option<String>, String)> {
        self.sent.lock().unwrap().clone()
    }

    fn answer(&self, answer: Result<Vec<Vec<CellValue>>, String>) {
        self.answers.lock().unwrap().push_back(answer);
    }
}

#[async_trait::async_trait]
impl QueryExecutor for Cluster {
    async fn execute(
        &self,
        profile: &ConnectionProfile,
        kql: &str,
        _: usize,
    ) -> StudioResult<QueryHandle> {
        self.sent
            .lock()
            .unwrap()
            .push((profile.database.clone(), kql.to_string()));
        let answer = self.answers.lock().unwrap().pop_front();
        let (tx, events) = tokio::sync::mpsc::channel(8);
        match answer.unwrap_or_else(|| Ok(vec![vec![CellValue::I64(1)]])) {
            Ok(rows) => {
                let columns = vec![column("n", "long")];
                let _ = tx.send(QueryEvent::ResultSet { index: 0, columns }).await;
                let _ = tx.send(QueryEvent::Rows { index: 0, rows }).await;
                let _ = tx.send(QueryEvent::Completed { elapsed_ms: 1 }).await;
            }
            Err(message) => {
                let _ = tx.send(QueryEvent::Error { message }).await;
            }
        }
        Ok(QueryHandle {
            task_id: "fake".into(),
            events,
        })
    }

    async fn cancel(&self, _: &str) -> StudioResult<()> {
        Ok(())
    }
}

fn column(name: &str, data_type: &str) -> ResultColumn {
    ResultColumn {
        name: name.into(),
        data_type: data_type.into(),
        nullable: true,
    }
}

fn profile() -> ConnectionProfile {
    let secret = SecretRef {
        provider: SecretProvider::InMemory,
        key: "k".into(),
    };
    let mut profile = ConnectionProfile::sql_login("c", "https://c.kusto.windows.net", "u", secret);
    profile.database_type = DatabaseType::Kusto;
    profile.database = Some("db".into());
    profile
}

fn text_filter() -> Parameter {
    Parameter {
        id: "p".into(),
        label: "State".into(),
        description: String::new(),
        pages: None,
        kind: ParamKind::Select {
            variable: "_state".into(),
            value_type: ValueType::String,
            multi: false,
            include_all: true,
            all_is_null: true,
            choices: Choices::Fixed { values: Vec::new() },
            default: Selection::All,
        },
    }
}

fn dashboard(queries: &[&str]) -> Dashboard {
    let mut doc = Dashboard::new("d", "Time");
    doc.parameters.push(text_filter());
    let page = doc.pages[0].id.clone();
    for query in queries {
        let mut tile = Tile::new(page.clone(), Visual::Stat);
        tile.text = (*query).to_string();
        doc.add_tile(tile);
    }
    doc
}

fn open<'a>(
    cluster: &Arc<Cluster>,
    doc: Dashboard,
    cx: &'a mut TestAppContext,
) -> (Entity<Board>, &'a mut VisualTestContext) {
    open_with(cluster, doc, Opening::default(), cx)
}

fn open_with<'a>(
    cluster: &Arc<Cluster>,
    doc: Dashboard,
    opening: Opening,
    cx: &'a mut TestAppContext,
) -> (Entity<Board>, &'a mut VisualTestContext) {
    crate::ensure_test_tokio_runtime();
    cx.executor().allow_parking();
    cx.update(|cx| {
        if cx.try_global::<gpui_component::Theme>().is_none() {
            gpui_component::init(cx);
        }
    });
    let ctx = StudioContext {
        executor: cluster.clone(),
        profile: profile(),
        emit: Rc::new(|_, _| {}),
    };
    cx.add_window_view(|window, cx| Board::new(ctx, doc, opening, window, cx))
}

#[gpui::test]
fn escape_closes_the_full_window(cx: &mut TestAppContext) {
    let cluster = Arc::new(Cluster::default());
    let (board, inner) = open(&cluster, dashboard(&["T | count"]), cx);
    settle(&board, inner);
    cx.update(|cx| {
        cx.bind_keys(crate::app::escape_key_bindings());
        cx.on_action(crate::app::handle_global_cancel_tab_switcher);
    });
    let full = cx.add_window(|window, cx| {
        let full = cx.new(|cx| super::FullWindow {
            title: "Time".into(),
            board,
            focus: cx.focus_handle(),
        });
        gpui_component::Root::new(full, window, cx)
    });
    cx.run_until_parked();
    let windows = cx.windows().len();
    cx.simulate_keystrokes(full.into(), "escape");
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), windows - 1);
}

/// Queries run on a real runtime, so wait for them.
fn settle(board: &Entity<Board>, cx: &mut VisualTestContext) {
    for _ in 0..400 {
        cx.run_until_parked();
        if board.read_with(cx, |b, _| b.runs.values().all(|r| !r.busy())) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("the tiles never finished");
}

fn first(board: &Board) -> Tile {
    board.doc.tiles[0].clone()
}

#[gpui::test]
fn a_filter_change_sends_a_bound_value_and_never_the_raw_text(cx: &mut TestAppContext) {
    let cluster = Arc::new(Cluster::default());
    let (board, cx) = open(&cluster, dashboard(&["T | where State == _state"]), cx);
    settle(&board, cx);
    let hostile = "x'; .drop table T //";
    board.update(cx, |b, cx| {
        let value = ParamValue::Selection(Selection::Values(vec![hostile.into()]));
        b.set_value("p", value, cx);
    });
    settle(&board, cx);
    let sent = cluster.sent();
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert!(
        sent[1]
            .1
            .starts_with(r"let _state = 'x\'; .drop table T //';"),
        "{}",
        sent[1].1
    );
    assert!(sent[1].1.ends_with("T | where State == _state"));
}

#[gpui::test]
fn a_failed_refresh_hides_the_old_figure(cx: &mut TestAppContext) {
    let cluster = Arc::new(Cluster::default());
    let (board, cx) = open(&cluster, dashboard(&["T | count"]), cx);
    settle(&board, cx);
    board.read_with(cx, |b, _| assert!(b.standing(&first(b)).is_current()));
    cluster.answer(Err("the cluster said no".into()));
    board.update(cx, |b, cx| b.refresh_all(cx));
    settle(&board, cx);
    board.read_with(cx, |b, _| {
        let tile = first(b);
        assert_eq!(b.standing(&tile), Standing::Failed);
        let run = &b.runs[&tile.id];
        assert!(run.shown.is_none());
        assert!(matches!(run.failed, Some(Failure::Fetch(_))));
    });
}

#[gpui::test]
fn an_edited_query_marks_the_shown_result(cx: &mut TestAppContext) {
    let cluster = Arc::new(Cluster::default());
    let (board, cx) = open(&cluster, dashboard(&["T | count"]), cx);
    settle(&board, cx);
    board.update(cx, |b, cx| {
        b.edit(cx, |doc| doc.tiles[0].text = "T | take 1".into());
        assert!(matches!(
            b.standing(&first(b)),
            Standing::OtherFilters { .. }
        ));
    });
}

#[gpui::test]
fn only_reads_on_this_cluster_are_sent(cx: &mut TestAppContext) {
    let cluster = Arc::new(Cluster::default());
    let mut doc = dashboard(&[".drop table T", "T | count", "T | count"]);
    for (id, address) in [
        ("far", "https://evil.example.com"),
        ("near", "https://C.kusto.windows.net/"),
    ] {
        doc.sources.push(DataSource {
            id: id.into(),
            name: id.into(),
            cluster: Some(address.into()),
            database: Some("other".into()),
        });
    }
    doc.tiles[1].source = SourceRef::Source { id: "far".into() };
    doc.tiles[2].source = SourceRef::Source { id: "near".into() };
    let ids: Vec<String> = doc.tiles.iter().map(|t| t.id.clone()).collect();
    let (board, cx) = open(&cluster, doc, cx);
    settle(&board, cx);
    board.read_with(cx, |b, _| {
        assert!(matches!(b.runs[&ids[0]].failed, Some(Failure::NotRead)));
        assert!(matches!(
            b.runs[&ids[1]].failed,
            Some(Failure::OtherCluster(_))
        ));
    });
    assert_eq!(
        cluster.sent(),
        [(Some("other".to_string()), "T | count".to_string())]
    );
}

#[gpui::test]
fn a_dashboard_nobody_sees_sends_nothing(cx: &mut TestAppContext) {
    let cluster = Arc::new(Cluster::default());
    let mut doc = dashboard(&["T | count"]);
    doc.refresh.enabled = true;
    let id = doc.tiles[0].id.clone();
    let (board, cx) = open(&cluster, doc, cx);
    settle(&board, cx);
    board.update(cx, |b, cx| {
        let run = b.runs.get_mut(&id).unwrap();
        run.ended = Some(chrono::Utc::now() - chrono::Duration::days(2));
        b.drawn = false;
        b.tick(cx);
        assert!(!b.runs[&id].busy());
        b.drawn = true;
        b.tick(cx);
        assert!(b.runs[&id].busy());
        // Still running, so the next look sends nothing more.
        b.drawn = true;
        b.tick(cx);
    });
    settle(&board, cx);
    assert_eq!(cluster.sent().len(), 2);
}

#[gpui::test]
fn a_paid_model_call_waits_for_a_click(cx: &mut TestAppContext) {
    let cluster = Arc::new(Cluster::default());
    let doc = dashboard(&["T | where State == _state | evaluate ai_embeddings(Text, 'm')"]);
    let id = doc.tiles[0].id.clone();
    let page = doc.pages[0].id.clone();
    let choose = |state: &str| ParamValue::Selection(Selection::Values(vec![state.into()]));
    let (board, cx) = open(&cluster, doc, cx);
    settle(&board, cx);
    board.update(cx, |b, cx| {
        assert!(b.waits_for_click(&first(b)).is_some());
        b.show_page(page.clone(), cx);
        b.set_value("p", choose("OHIO"), cx);
        assert!(!b.runs[&id].busy());
    });
    assert!(cluster.sent().is_empty());
    board.update(cx, |b, cx| {
        b.refresh_all(cx);
        assert!(b.waits_for_click(&first(b)).is_none());
    });
    settle(&board, cx);
    assert_eq!(cluster.sent().len(), 1);
    board.update(cx, |b, cx| {
        assert!(b.standing(&first(b)).is_current());
        // The old answer stays, marked, until someone asks again.
        b.set_value("p", choose("TEXAS"), cx);
        assert!(b.waits_for_click(&first(b)).is_some());
        assert!(matches!(
            b.standing(&first(b)),
            Standing::OtherFilters { .. }
        ));
        // Back to the filter it answers: nothing to ask for.
        b.set_value("p", choose("OHIO"), cx);
        assert!(b.waits_for_click(&first(b)).is_none());
    });
    assert_eq!(cluster.sent().len(), 1);
}

#[test]
fn an_exported_schedule_warns_about_a_paid_model() {
    let warning = crate::localization::text("kusto_studio.dashboards.schedule.export_paid_model");
    assert!(schedule::export_notes(true).contains(&warning));
    assert!(!schedule::export_notes(false).contains(&warning));
}

#[gpui::test]
fn the_timer_never_repeats_a_paid_model_call(cx: &mut TestAppContext) {
    let cluster = Arc::new(Cluster::default());
    let mut doc = dashboard(&["T | evaluate ai_embeddings(Text, 'm')"]);
    doc.refresh.enabled = true;
    let id = doc.tiles[0].id.clone();
    let (board, cx) = open(&cluster, doc, cx);
    settle(&board, cx);
    board.update(cx, |b, cx| {
        let run = b.runs.get_mut(&id).unwrap();
        run.ended = Some(chrono::Utc::now() - chrono::Duration::days(2));
        b.drawn = true;
        b.tick(cx);
        assert!(!b.runs[&id].busy());
        // The person's own click still runs it.
        b.refresh_tile(&id, cx);
        assert!(b.runs[&id].busy());
    });
    settle(&board, cx);
    assert_eq!(cluster.sent().len(), 1);
}

#[gpui::test]
fn a_second_click_on_a_value_clears_the_filter(cx: &mut TestAppContext) {
    let cluster = Arc::new(Cluster::default());
    let mut doc = dashboard(&["T | where State == _state"]);
    doc.tiles[0].cross_filters.push(CrossFilter {
        column: "State".into(),
        parameter: "p".into(),
    });
    let id = doc.tiles[0].id.clone();
    let (board, cx) = open(&cluster, doc, cx);
    settle(&board, cx);
    board.update(cx, |b, cx| {
        b.click_value(&id, "state", "TEXAS", cx);
        assert_eq!(
            b.value("p"),
            Some(ParamValue::Selection(Selection::Values(vec![
                "TEXAS".into()
            ])))
        );
        b.click_value(&id, "state", "TEXAS", cx);
        assert_eq!(b.value("p"), Some(ParamValue::Selection(Selection::All)));
    });
}

fn storms() -> RawTable {
    let row = |time: &str, state: &str, n: i64| {
        vec![
            CellValue::String(time.into()),
            CellValue::String(state.into()),
            CellValue::I64(n),
        ]
    };
    RawTable {
        columns: vec![
            column("Time", "datetime"),
            column("State", "string"),
            column("Count", "long"),
        ],
        rows: vec![
            row("2026-01-01T00:00:00Z", "TEXAS", 5),
            row("2026-01-02T00:00:00Z", "OHIO", 50),
        ],
        truncated: false,
    }
}

#[test]
fn a_chart_picks_its_columns_and_keeps_the_ones_named() {
    let table = storms();
    let mut tile = Tile::new("p", Visual::TimeChart);
    let spec = chart_spec(&tile, &table);
    assert_eq!(spec.x.unwrap().column, "Time");
    assert_eq!(spec.y[0].column, "Count");
    assert_eq!(spec.series.unwrap().column, "State");
    tile.visual = Visual::Pie;
    tile.options.x = Some("State".into());
    let spec = chart_spec(&tile, &table);
    assert_eq!(spec.x.unwrap().column, "State");
    assert!(spec.series.is_none());
}

#[test]
fn a_chart_label_leads_back_to_the_value_and_other_to_none() {
    let table = storms();
    assert_eq!(value_of_label(&table, "Count", "50").as_deref(), Some("50"));
    assert_eq!(value_of_label(&table, "State", "Other"), None);
    assert_eq!(value_of_label(&table, "Gone", "OHIO"), None);
}

fn rule(name: &str, column: &str, op: ConditionOp, value: &str, apply: ApplyTo) -> ColorRule {
    ColorRule {
        id: name.into(),
        name: name.into(),
        apply,
        kind: RuleKind::Condition {
            any: false,
            conditions: vec![Condition {
                column: Some(column.into()),
                op,
                values: vec![value.into()],
            }],
            color: Some(RuleColor::Red),
            bold: false,
            tag: String::new(),
        },
    }
}

#[test]
fn the_last_rule_wins_and_a_row_rule_names_its_rows() {
    let mut tile = Tile::new("p", Visual::Table);
    let cell = || ApplyTo::Column(None);
    tile.color_rules = vec![
        rule("low", "Count", ConditionOp::Greater, "1", cell()),
        rule("high", "Count", ConditionOp::Greater, "10", cell()),
        rule("texas", "State", ConditionOp::Equal, "TEXAS", ApplyTo::Row),
    ];
    let (table, rules) = formatted(&tile, &storms());
    let ConditionalKind::Rule { condition, .. } = &rules[0].kind else {
        panic!("a rule");
    };
    assert_eq!(*condition, ConditionalCondition::GreaterThan(10.0));
    assert_eq!(table.columns.len(), 4);
    assert_eq!(table.rows[0][0], CellValue::String("texas".into()));
    assert_eq!(table.rows[1][0], CellValue::Null);
}

#[test]
fn a_damaged_library_is_never_written_over() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("d.json");
    let store = Store::at(path.clone());
    let first = Dashboard::new("one", "Time");
    let mark = store.add(&first, false).unwrap();
    let mut second = Dashboard::new("two", "Time");
    let second_mark = store.add(&second, false).unwrap();
    second.title = "renamed".into();
    store.save(&second, &second_mark).unwrap();
    let titles: Vec<String> = store
        .list()
        .unwrap()
        .iter()
        .map(|e| match e {
            Entry::Ready(d, _) => d.title.clone(),
            Entry::Unreadable { .. } => panic!("readable"),
        })
        .collect();
    assert_eq!(titles, ["one", "renamed"]);
    std::fs::write(&path, "{ not json").unwrap();
    assert!(matches!(
        store.save(&first, &mark),
        Err(SaveError::Failed(_))
    ));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ not json");
}

#[test]
fn opening_our_own_file_never_reuses_its_id() {
    let dashboard = Dashboard::new("one", "Time");
    let (opened, issues) = super::read_file(&dashboard.to_json()).unwrap();
    assert_ne!(opened.id, dashboard.id);
    assert_eq!(opened.title, "one");
    assert!(issues.is_none());
    assert!(super::read_file("{}").is_err());
}

#[test]
fn the_scheduled_check_fails_exactly_when_the_alert_fires() {
    let mut tile = Tile::new("p", Visual::Stat);
    tile.title = "Errors / hour".into();
    tile.alert = Some(Alert {
        watch: AlertWatch::AnyRow,
        column: None,
        compare: Compare::AtLeast,
        limit: 10.0,
    });
    let doc = schedule::notebook(&tile, "T | count", &profile(), Some(&storms()));
    assert_eq!(doc.cells[0].source, "T | count");
    let check = &doc.cells[1].spec["assertions"][0];
    assert_eq!(check["column"], "Count");
    assert_eq!(check["max"], 10.0);
    assert_eq!(check["exclusive"], true);
    tile.alert = Some(Alert {
        watch: AlertWatch::RowCount,
        compare: Compare::Less,
        limit: 2.5,
        ..Default::default()
    });
    let doc = schedule::notebook(&tile, "T", &profile(), None);
    assert_eq!(doc.cells[1].spec["assertions"][0]["min"], 3);
    assert_eq!(schedule::file_stem(&tile.title), "Errors hour");
}

#[test]
fn typed_values_come_back_as_typed() {
    let choices = edit::parse_choices("TEXAS\n\nOH = Ohio\r\na=b");
    assert_eq!(edit::choices_text(&choices), "TEXAS\nOH = Ohio\na=b");
    assert_eq!(choices[1].label.as_deref(), Some("Ohio"));
}

#[test]
fn a_range_of_one_is_named_without_a_plural() {
    let _guard = crate::localization::test_language(crate::localization::Language::English);
    let name = |count, unit| super::filters::range_name(TimeRange::Last { count, unit });
    assert_eq!(name(1, TimeUnit::Hours), "Last hour");
    assert_eq!(name(4, TimeUnit::Hours), "Last 4 hours");
}

/// Every cell of the first tile's result, as text.
fn first_cells(board: &Board) -> String {
    let shown = board.runs[&first(board).id].shown.as_ref();
    format!("{:?}", shown.expect("a result").table.rows)
}

#[gpui::test]
fn a_tile_and_its_alert_do_not_show_a_masked_column(cx: &mut TestAppContext) {
    crate::tool_dialog::mask_by_format_for_test("n");
    let cluster = Arc::new(Cluster::default());
    cluster.answer(Ok(vec![vec![CellValue::I64(4711)]]));
    let mut doc = dashboard(&["T | take 1"]);
    doc.tiles[0].alert = Some(Alert {
        column: Some("n".into()),
        limit: 1.0,
        ..Default::default()
    });
    doc.tiles[0].cross_filters.push(CrossFilter {
        column: "n".into(),
        parameter: "p".into(),
    });
    let (board, cx) = open(&cluster, doc, cx);
    settle(&board, cx);
    board.update(cx, |b, cx| {
        assert!(!first_cells(b).contains("4711"), "{}", first_cells(b));
        let id = first(b).id;
        assert!(matches!(b.runs[&id].reading, Some(Reading::Unknown(_))));
        // The mask is not a value to filter by.
        b.click_value(&id, "n", "x", cx);
        assert_eq!(b.value("p"), Some(ParamValue::Selection(Selection::All)));
    });
}

#[gpui::test]
fn a_tile_hides_a_column_masked_after_it_ran(cx: &mut TestAppContext) {
    let cluster = Arc::new(Cluster::default());
    cluster.answer(Ok(vec![vec![CellValue::I64(4711)]]));
    let (board, cx) = open(&cluster, dashboard(&["T | take 1"]), cx);
    settle(&board, cx);
    board.update(cx, |b, cx| {
        assert!(first_cells(b).contains("4711"));
        crate::tool_dialog::mask_by_format_for_test("n");
        crate::preferences::result_formats_changed_for_test();
        b.sync_masks(cx);
        assert!(!first_cells(b).contains("4711"), "{}", first_cells(b));
    });
    assert_eq!(cluster.sent().len(), 1);
}

#[gpui::test]
fn a_filter_does_not_list_the_values_of_a_masked_column(cx: &mut TestAppContext) {
    for masked in [false, true] {
        if masked {
            crate::tool_dialog::mask_by_format_for_test("n");
        }
        let cluster = Arc::new(Cluster::default());
        cluster.answer(Ok(vec![vec![CellValue::I64(4711)]]));
        let mut doc = dashboard(&[]);
        doc.parameters = vec![list_filter("T | distinct n")];
        let (board, cx) = open(&cluster, doc, cx);
        settle_lists(&board, cx);
        board.read_with(cx, |b, _| {
            assert_eq!(b.options.contains_key("p"), !masked);
            assert_eq!(b.lists["p"].masked, masked);
        });
    }
}

fn list_filter(query: &str) -> Parameter {
    let mut parameter = text_filter();
    if let ParamKind::Select { choices, .. } = &mut parameter.kind {
        *choices = Choices::Query {
            query: query.into(),
            source: SourceRef::default(),
            value_column: None,
            label_column: None,
        };
    }
    parameter
}

fn imported() -> Opening {
    let mut opening = Opening::default();
    opening.mark.imported = true;
    opening
}

fn settle_lists(board: &Entity<Board>, cx: &mut VisualTestContext) {
    for _ in 0..400 {
        cx.run_until_parked();
        if board.read_with(cx, |b, _| b.lists.values().all(|l| l.running.is_none())) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("the lists never finished");
}

#[gpui::test]
fn a_dashboard_from_a_file_contacts_nobody_unasked(cx: &mut TestAppContext) {
    let far = "externaldata(x:string)['https://a.example/f.csv?sig=secret'] | count";
    let cluster = Arc::new(Cluster::default());
    // A dashboard made here goes on as before.
    let (board, ours) = open(&cluster, dashboard(&[far]), cx);
    settle(&board, ours);
    assert_eq!(cluster.sent().len(), 1);

    let cluster = Arc::new(Cluster::default());
    let mut doc = dashboard(&[
        far,
        "cluster('https://c.kusto.windows.net').database('d').T",
    ]);
    doc.refresh.enabled = true;
    let id = doc.tiles[0].id.clone();
    let (board, cx) = open_with(&cluster, doc, imported(), cx);
    settle(&board, cx);
    // Only the tile that stays on this cluster ran.
    assert_eq!(cluster.sent().len(), 1);
    board.update(cx, |b, cx| {
        let hold = b.waits_for_click(&first(b)).expect("it waits");
        assert_eq!(hold.contacts, ["https://a.example/f.csv"]);
        assert!(!hold.paid);
        b.drawn = true;
        b.tick(cx);
        assert!(!b.runs[&id].busy());
        b.refresh_tile(&id, cx);
        assert!(b.runs[&id].busy());
    });
    settle(&board, cx);
    assert_eq!(cluster.sent().len(), 2);
    board.update(cx, |b, cx| {
        // The same contact needs no second click, another one does.
        b.edit(cx, |doc| doc.tiles[0].text = format!("{far} | take 1"));
        assert!(b.waits_for_click(&first(b)).is_none());
        b.edit(cx, |doc| {
            doc.tiles[0].text = far.replace("a.example", "b.example")
        });
        assert!(b.waits_for_click(&first(b)).is_some());
        b.run_needed(cx);
        assert!(!b.runs[&id].busy());
    });
}

#[gpui::test]
fn a_value_list_waits_like_a_tile(cx: &mut TestAppContext) {
    for (opening, query) in [
        (
            Opening::default(),
            "T | evaluate ai_embeddings(Text, 'm') | distinct n",
        ),
        (imported(), "cluster('other').database('d').T | distinct n"),
    ] {
        let cluster = Arc::new(Cluster::default());
        let mut doc = dashboard(&[]);
        doc.parameters = vec![list_filter(query)];
        let (board, cx) = open_with(&cluster, doc, opening, cx);
        settle_lists(&board, cx);
        assert!(cluster.sent().is_empty(), "{query}");
        board.update(cx, |b, cx| {
            assert!(b.lists["p"].waits.is_some());
            b.load_lists(Lists::Needed, cx);
            assert!(b.lists["p"].running.is_none());
            b.load_lists(Lists::One("p"), cx);
            assert!(b.lists["p"].waits.is_none());
        });
        settle_lists(&board, cx);
        assert_eq!(cluster.sent().len(), 1, "{query}");
        board.read_with(cx, |b, _| assert!(b.options.contains_key("p")));
    }
}

#[test]
fn an_older_copy_never_replaces_a_newer_one() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::at(dir.path().join("d.json"));
    let mut doc = Dashboard::new("one", "Time");
    let mark = store.add(&doc, true).unwrap();
    doc.title = "theirs".into();
    let newer = store.save(&doc, &mark).unwrap();
    assert!(newer.imported, "it still came from a file");
    doc.title = "ours".into();
    assert_eq!(store.save(&doc, &mark), Err(SaveError::Changed));
    let (saved, read) = store.get(&doc.id).unwrap().unwrap();
    assert_eq!((saved.title.as_str(), &read), ("theirs", &newer));
    // Neither mark leaves with a file.
    assert!(!saved.to_json().contains("sqlly_"));

    store.remove(&doc.id).unwrap();
    assert_eq!(store.save(&doc, &newer), Err(SaveError::Gone));
    assert!(store.list().unwrap().is_empty());
}

#[test]
fn a_dashboard_that_could_not_be_read_back_is_not_written() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::at(dir.path().join("d.json"));
    let mut doc = dashboard(&["T | count"]);
    let mark = store.add(&doc, false).unwrap();
    doc.tiles[0].alert = Some(Alert {
        limit: f64::INFINITY,
        ..Default::default()
    });
    assert!(matches!(store.save(&doc, &mark), Err(SaveError::Failed(_))));
    assert!(store.get(&doc.id).unwrap().is_some());
    for text in ["inf", "NaN", "1e999"] {
        assert_eq!(edit::decimal(text), None, "{text}");
    }
    assert_eq!(edit::decimal("1.5"), Some(1.5));
}

#[gpui::test]
fn changes_that_clash_are_kept_until_someone_decides(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::at(dir.path().join("d.json"));
    let mut doc = Dashboard::new("one", "Time");
    let mark = store.add(&doc, false).unwrap();
    let opening = Opening {
        store: Some(store.clone()),
        mark: mark.clone(),
        ..Opening::default()
    };
    let (board, cx) = open_with(&Arc::new(Cluster::default()), doc.clone(), opening, cx);
    doc.title = "theirs".into();
    store.save(&doc, &mark).unwrap();
    board.update(cx, |b, cx| {
        b.edit(cx, |doc| doc.title = "ours".into());
        assert!(!b.save_now(cx));
        assert_eq!(b.unsaved, Some(SaveError::Changed));
        assert_eq!(b.doc.title, "ours");
        b.save_as_copy(cx);
        assert_eq!(b.unsaved, None);
        assert_ne!(b.doc.id, doc.id);
        b.edit(cx, |doc| doc.title = "ours again".into());
        assert!(b.save_now(cx));
    });
    let titles: Vec<String> = store
        .list()
        .unwrap()
        .into_iter()
        .map(|e| match e {
            Entry::Ready(d, _) => d.title,
            Entry::Unreadable { .. } => panic!("readable"),
        })
        .collect();
    assert_eq!(titles, ["theirs", "ours again"]);
}

#[gpui::test]
fn back_keeps_a_dashboard_open_whose_changes_are_not_saved(cx: &mut TestAppContext) {
    crate::ensure_test_tokio_runtime();
    cx.update(gpui_component::init);
    let dir = tempfile::tempdir().unwrap();
    let store = Store::at(dir.path().join("d.json"));
    let doc = Dashboard::new("one", "Time");
    store.add(&doc, false).unwrap();
    let ctx = StudioContext {
        executor: Arc::new(Cluster::default()),
        profile: profile(),
        emit: Rc::new(|_, _| {}),
    };
    let (page, cx) = cx.add_window_view(|_, _| super::Dashboards::new(ctx, store.clone()));
    page.update_in(cx, |page, window, cx| {
        page.open_saved(&doc.id, window, cx);
        let board = page.open.clone().expect("it is open");
        board.update(cx, |b, cx| b.edit(cx, |doc| doc.title = "ours".into()));
        store.remove(&doc.id).unwrap();
        page.close(cx);
        assert!(page.open.is_some());
        assert_eq!(board.read(cx).unsaved, Some(SaveError::Gone));
        board.update(cx, |b, _| b.discard_changes());
        page.close(cx);
        assert!(page.open.is_none());
    });
}

#[gpui::test]
fn a_changed_alert_starts_afresh(cx: &mut TestAppContext) {
    let cluster = Arc::new(Cluster::default());
    cluster.answer(Ok(vec![vec![CellValue::I64(50)]]));
    let mut doc = dashboard(&["T | count"]);
    let id = doc.tiles[0].id.clone();
    doc.tiles[0].alert = Some(Alert {
        limit: 100.0,
        ..Default::default()
    });
    let (board, cx) = open(&cluster, doc, cx);
    settle(&board, cx);
    board.update(cx, |b, cx| {
        assert_eq!(b.runs[&id].reading, Some(Reading::Within(50.0)));
        b.runs.get_mut(&id).unwrap().alert.firing = true;
        b.edit(cx, |doc| {
            if let Some(alert) = &mut doc.tiles[0].alert {
                alert.limit = 10.0;
            }
        });
        assert!(!b.runs[&id].alert.firing);
        assert_eq!(b.runs[&id].reading, Some(Reading::Over(50.0)));
    });
}

#[test]
fn a_small_figure_does_not_read_as_zero() {
    for (value, digits) in [(5.0, 0), (0.25, 2), (12.345, 2), (0.05, 3), (0.000_042, 6)] {
        assert_eq!(super::board::decimals(value), digits, "{value}");
    }
}
