//! Edits staged in the grid are saved in the table and the place they were made
//! in, whatever the tab shows by then.

use std::sync::Arc;

use sqlly_core::{CellValue, ResultColumn};
use sqlly_services::row_editing::{RowEditSession, StagedOp};

use super::agent_tabs::{Desk, Pin, pin};
use super::notebook::settle;
use super::row_saves::{Rows, session_of};
use super::*;
use crate::connection::ConnectionStore;
use crate::pending_changes::{CellEdit, row_key_from_result_row};
use crate::row_editor::{RowEditorEvent, RowEditorIntent, RowEditorMode, StagedRowOp};

const WAYS: [&str; 5] = ["edit", "insert", "delete", "paste", "dialog"];

/// The same in every place, so only the place can stop a change.
fn row() -> Vec<CellValue> {
    vec![CellValue::I64(1), CellValue::String("five".into())]
}

fn second_row() -> Vec<CellValue> {
    vec![CellValue::I64(2), CellValue::String("five".into())]
}

fn columns() -> Vec<ResultColumn> {
    let column = |name: &str| ResultColumn {
        name: name.into(),
        data_type: if name == "id" { "int" } else { "nvarchar" }.into(),
        nullable: true,
    };
    vec![column("id"), column("a")]
}

struct Grid<'a> {
    desk: Desk<'a>,
    rows: Arc<Rows>,
    table: String,
    /// The rows of each batch that was sent, by their key.
    sent: Vec<CellValue>,
}

impl<'a> Grid<'a> {
    /// Tab 0 shows the rows of `t1` on Shop / sales.
    fn open(cx: &'a mut TestAppContext) -> Self {
        let mut desk = Desk::open(cx);
        let rows = Arc::new(Rows::default());
        let (queries, editing) = (desk.tab.server.clone(), rows.clone());
        desk.tab.with(|app, _| {
            let none = sqlly_services::remote::unavailable_services("test");
            let services = sqlly_services::Services::from_parts(
                none.connections.clone(),
                none.intellisense.clone(),
                queries,
                none.catalog.clone(),
                none.metadata.clone(),
                none.admin_tools.clone(),
                editing,
            );
            app.service_router = crate::service_router::ServiceRouter::new(services);
        });
        desk.tab.cx.update(|window, _| window.activate_window());
        let mut grid = Self {
            desk,
            rows,
            table: String::new(),
            sent: Vec::new(),
        };
        grid.reads("t1");
        grid
    }

    fn sql(&self) -> String {
        format!("SELECT id, a FROM {}", self.table)
    }

    fn reads(&mut self, table: &str) {
        self.table = table.into();
        self.runs(&self.sql(), false);
    }

    /// `swapped`: `a` comes before `id`.
    fn runs(&mut self, sql: &str, swapped: bool) {
        let server = self.desk.tab.server.clone();
        let entry = format!("execute {sql}");
        let times = || server.log().iter().filter(|sent| **sent == entry).count();
        let before = times();
        self.desk.tab.with(|app, cx| {
            let editor = app.tabs[0].editor.clone();
            editor.update(cx, |editor, cx| editor.set_text(sql, cx));
            app.execute_query(0, cx);
        });
        // SQLly asks the server things of its own too, before or after it.
        let arrived = self.desk.tab.until(|_| times() > before);
        assert!(arrived, "{}", self.desk.tab.status());
        self.answers(swapped);
    }

    /// Until the run is over, for up to a minute. SQLly asks the server things
    /// of its own too, before the statement or after it.
    fn answers(&mut self, swapped: bool) {
        let server = self.desk.tab.server.clone();
        let asked = || !server.running.lock().unwrap().is_empty();
        let tab = &mut self.desk.tab;
        for _ in 0..12 {
            if asked() {
                for tx in server.running.lock().unwrap().iter() {
                    let (index, mut columns, mut rows) = (0, columns(), vec![row(), second_row()]);
                    if swapped {
                        columns.reverse();
                        rows.iter_mut().for_each(|row| row.reverse());
                    }
                    tx.try_send(QueryEvent::ResultSet { index, columns })
                        .expect("room");
                    tx.try_send(QueryEvent::Rows { index, rows }).expect("room");
                }
                server.finish();
            }
            tab.until(|app| !app.tabs[0].can_cancel() || asked());
            if !tab.with(|app, _| app.tabs[0].can_cancel()) {
                return settle(tab);
            }
        }
        panic!("the run did not end, too much load? {:?}", server.log());
    }

    /// Changes the row shown, or adds one. With `rerun` the statement is run
    /// again before that is finished.
    fn stages(&mut self, way: &str, rerun: bool) {
        let (sql, table) = (self.sql(), self.table.clone());
        self.desk.tab.with(|app, cx| {
            app.status_message.clear();
            let results = app.tabs[0].results.clone();
            let before = results.read(cx).run_generation();
            match way {
                "edit" => {
                    let action = crate::cell_actions::CellAction::SetText("7".into());
                    let column = ("a".into(), 1);
                    let of = (results, before);
                    app.stage_cell_action(of, 0, columns(), row(), sql, column, action, cx)
                }
                "delete" => {
                    let of = (results, before);
                    app.stage_delete_many(of, 0, columns(), vec![row()], row(), sql, cx)
                }
                "paste" => app.handle_paste_requested(
                    (results, before),
                    0,
                    columns(),
                    Some(row()),
                    sql,
                    "7".into(),
                    (0, 1),
                    true,
                    None,
                    cx,
                ),
                "insert" if !rerun => {
                    let event = inserted(&table);
                    app.handle_batch_insert_event(results, (0, before), &event, cx)
                }
                "insert" => {}
                _ => app.open_row_editor_dialog(
                    (results, before),
                    0,
                    columns(),
                    row(),
                    sql,
                    RowEditorIntent::Edit,
                    RowEditorMode::Stage,
                    cx,
                ),
            }
            if rerun && way != "dialog" {
                app.execute_query(0, cx);
            }
            if rerun && way == "insert" {
                let results = app.tabs[0].results.clone();
                app.handle_batch_insert_event(results, (0, before), &inserted(&table), cx)
            }
        });
        settle(&mut self.desk.tab);
        if way == "dialog" {
            if rerun {
                self.desk.tab.with(|app, cx| app.execute_query(0, cx));
                settle(&mut self.desk.tab);
            }
            self.changes_in_dialog();
        }
        self.waits();
    }

    fn changes_in_dialog(&mut self) {
        let table = self.table.clone();
        self.desk.tab.with(|app, cx| {
            // It does not open if nothing could be staged in it.
            let Some((dialog, ..)) = app.overlays.row_editor.clone() else {
                return;
            };
            dialog.update(cx, |_, cx| {
                cx.emit(changed(&table));
                cx.emit(RowEditorEvent::Dismissed { saved: false });
            });
        });
        settle(&mut self.desk.tab);
        self.desk
            .tab
            .with(|app, _| assert!(app.overlays.row_editor.is_none()));
    }

    /// The person was told that the rows are other ones by now.
    fn says_rows_changed(&mut self) -> bool {
        let text = crate::localization::text("shell.cells.results_changed_before_staging");
        self.desk.tab.status().contains(&text)
    }

    /// The opened session comes from the runtime.
    fn waits(&mut self) {
        for _ in 0..3 {
            std::thread::sleep(Duration::from_millis(5));
            settle(&mut self.desk.tab);
        }
    }

    /// With the second row selected. Says what the person reads.
    fn uses(&mut self, tool: &str) -> String {
        self.desk.tab.with(|app, _| app.status_message.clear());
        self.on_results(|results, cx| {
            if tool == "Replace All" {
                return results.replaces_all("five", "six", cx);
            }
            let grid = results.active_grid_state(cx).expect("a grid");
            grid.update(cx, |grid, _| {
                grid.selection = sqlly_datatable::Selection::Row(1);
            });
            results.stage_delete_from_grid(cx);
        });
        self.waits();
        let status = self.desk.tab.status();
        let said = self
            .desk
            .tab
            .with(|app, cx| app.tabs[0].results.read(cx).said().last().cloned());
        format!("{status} {}", said.unwrap_or_default())
    }

    fn staged(&mut self) -> usize {
        self.desk.tab.with(|app, cx| {
            app.tabs[0].results.update(cx, |results, _| {
                let (edited, new, deleted) = results.pending_for_test().counts();
                edited + new + deleted
            })
        })
    }

    #[track_caller]
    fn is_staged(&mut self, way: &str) {
        self.stages(way, false);
        assert_eq!(self.staged(), 1, "{way}: {}", self.desk.tab.status());
    }

    /// Save Changes. Says where the batch went, if it was sent, and to which
    /// table.
    fn saves(&mut self) -> Vec<(Pin, String)> {
        self.desk.tab.with(|app, cx| {
            app.status_message.clear();
            let results = app.tabs[0].results.clone();
            results.update(cx, |results, cx| results.save_staged(cx));
        });
        for _ in 0..3 {
            settle(&mut self.desk.tab);
            std::thread::sleep(Duration::from_millis(5));
        }
        settle(&mut self.desk.tab);
        // The rows may be read again.
        if self.desk.tab.with(|app, _| app.tabs[0].can_cancel()) {
            self.answers(false);
        }
        let batches = std::mem::take(&mut *self.rows.0.lock().unwrap());
        let places = std::mem::take(&mut *self.rows.1.lock().unwrap());
        let tables = batches.into_iter().map(|batch| {
            self.sent = batch.ops.iter().map(key_of).collect();
            batch.target.expect("a table").table
        });
        places.into_iter().zip(tables).collect()
    }

    fn goes_to(&mut self, place: &ConnectionProfile) {
        let place = place.clone();
        self.desk.tab.with(|app, cx| {
            if app.active_profile.as_ref().map(|p| p.id) == Some(place.id) {
                app.switch_database(place.database.clone().unwrap(), cx);
            } else {
                app.connect_profile(place.clone(), cx);
            }
        });
        settle(&mut self.desk.tab);
        assert_eq!(self.desk.active(), pin(&place));
    }

    fn undoes(&mut self) {
        self.on_results(|results, cx| results.stage_undo(cx));
    }

    fn discards(&mut self) {
        self.on_results(|results, cx| results.discard_staged(cx));
        assert_eq!(self.staged(), 0);
    }

    fn on_results(&mut self, act: impl FnOnce(&mut ResultsView, &mut Context<ResultsView>)) {
        self.desk.tab.with(|app, cx| {
            let results = app.tabs[0].results.clone();
            results.update(cx, act);
        });
    }

    /// Another server, another database there, and a connection with the same
    /// name and database that leads elsewhere.
    fn places(&self) -> [ConnectionProfile; 3] {
        let shop = self.desk.tab.profile.clone();
        let mut namesake = shop.clone();
        namesake.id = sqlly_core::ConnectionId::new();
        namesake.server = "second.example".into();
        ConnectionStore::global().change_in_memory(namesake.id.0, Some(namesake.clone()));
        [self.desk.other.clone(), database("hr", &shop), namesake]
    }
}

fn key_of(op: &StagedOp) -> CellValue {
    match op {
        StagedOp::Update(request) => request.key[0].1.clone(),
        StagedOp::Insert(request) => request.values[0].1.clone(),
        StagedOp::Delete { request, .. } => request.key[0].1.clone(),
    }
}

fn session(table: &str) -> RowEditSession {
    session_of(table, ["id", "a"], row())
}

fn inserted(table: &str) -> crate::batch_insert_dialog::BatchInsertEvent {
    crate::batch_insert_dialog::BatchInsertEvent::Staged {
        session: Box::new(session(table)),
        rows: vec![vec![
            ("id".into(), CellValue::I64(2)),
            ("a".into(), CellValue::String("7".into())),
        ]],
    }
}

fn changed(table: &str) -> RowEditorEvent {
    let session = session(table);
    let key = row_key_from_result_row(&session, &columns(), &row()).expect("a key");
    let seven = CellEdit::Value(CellValue::String("7".into()));
    RowEditorEvent::Staged {
        session,
        op: StagedRowOp::Update {
            key,
            original_row: row(),
            changes: [("a".to_string(), seven)].into(),
        },
    }
}

const MADE_ON: &str = "These changes were made on Shop / sales";

#[gpui::test]
fn staged_edits_are_saved_where_they_were_made(cx: &mut TestAppContext) {
    for way in WAYS {
        for place in 0..3 {
            for reads in [true, false] {
                let mut grid = Grid::open(&mut *cx);
                let shop = grid.desk.tab.profile.clone();
                let elsewhere = grid.places()[place].clone();
                grid.is_staged(way);
                grid.goes_to(&elsewhere);
                if reads {
                    grid.reads("t1");
                }
                assert_eq!(grid.saves(), [], "{way} {place} {reads}");
                let status = grid.desk.tab.status();
                assert!(status.starts_with(MADE_ON), "{status}");
                assert!(status.contains("Nothing was saved."), "{status}");
                let second = status.contains("second.example");
                assert_eq!(second, place == 2, "told apart: {status}");
                assert_eq!(grid.staged(), 1, "{way} {place} {reads}");

                grid.goes_to(&shop);
                let saved = grid.saves();
                assert_eq!(saved, [(pin(&shop), "t1".into())], "{way} {place} {reads}");
                assert_eq!(grid.staged(), 0);
                assert_eq!(grid.saves(), [], "once");
            }
        }
    }
}

#[gpui::test]
fn edits_from_another_place_are_not_added(cx: &mut TestAppContext) {
    for place in 0..3 {
        let mut grid = Grid::open(&mut *cx);
        let shop = grid.desk.tab.profile.clone();
        let elsewhere = grid.places()[place].clone();
        grid.is_staged("insert");
        grid.goes_to(&elsewhere);
        grid.reads("t1");
        for way in WAYS {
            grid.stages(way, false);
            assert_eq!(grid.staged(), 1, "{way} {place}");
            let status = grid.desk.tab.status();
            assert!(status.starts_with(MADE_ON), "{way}: {status}");
        }
        grid.goes_to(&shop);
        assert_eq!(grid.saves(), [(pin(&shop), "t1".into())]);
    }
}

#[gpui::test]
fn staged_edits_outlive_a_run_in_the_same_place(cx: &mut TestAppContext) {
    for way in WAYS {
        let mut grid = Grid::open(&mut *cx);
        let shop = grid.desk.tab.profile.clone();
        grid.is_staged(way);
        grid.reads("t1");
        assert_eq!(grid.staged(), 1, "{way}");
        // The rules of a connection may change without it leading elsewhere.
        let mut asks = shop.clone();
        asks.confirm_data_changes = true;
        ConnectionStore::global().change_in_memory(shop.id.0, Some(asks));
        grid.stages("insert", false);
        assert_eq!(grid.staged(), 2, "{way}: {}", grid.desk.tab.status());
        grid.undoes();
        assert_eq!(grid.staged(), 1, "{way}");
        grid.on_results(|results, cx| results.stage_redo(cx));
        assert_eq!(grid.staged(), 2, "{way}");
        grid.undoes();
        assert_eq!(grid.saves(), [], "{way}: it asks first");
        grid.desk.tab.with(|app, cx| app.confirm_staged_save(cx));
        assert_eq!(grid.saves(), [(pin(&shop), "t1".into())], "{way}: once");
    }
}

/// Undo brings the edits back together with where they belong.
#[gpui::test]
fn discarded_edits_leave_no_place_behind(cx: &mut TestAppContext) {
    let mut grid = Grid::open(cx);
    let (shop, live) = (grid.desk.tab.profile.clone(), grid.desk.other.clone());
    grid.is_staged("edit");
    grid.goes_to(&live);
    grid.reads("t1");
    grid.discards();
    grid.is_staged("edit");
    grid.undoes();
    assert_eq!(grid.staged(), 0);
    grid.undoes();
    assert_eq!(grid.staged(), 1);
    assert_eq!(grid.saves(), []);
    assert!(grid.desk.tab.status().starts_with(MADE_ON));
    grid.discards();
    grid.is_staged("insert");
    assert_eq!(grid.saves(), [(pin(&live), "t1".into())]);
    grid.goes_to(&shop);
    assert_eq!(grid.saves(), []);
}

#[gpui::test]
fn staged_edits_of_a_deleted_connection(cx: &mut TestAppContext) {
    let mut grid = Grid::open(cx);
    let (shop, live) = (grid.desk.tab.profile.clone(), grid.desk.other.clone());
    grid.goes_to(&live);
    grid.reads("t1");
    grid.is_staged("edit");
    grid.goes_to(&shop);
    ConnectionStore::global().remove(live.id.0);
    for reads in [false, true] {
        if reads {
            grid.reads("t1");
        }
        assert_eq!(grid.saves(), []);
        let status = grid.desk.tab.status();
        let deleted = "These changes were made on Live / orders, but that connection no longer";
        assert!(status.starts_with(deleted), "{status}");
        assert_eq!(grid.staged(), 1);
    }
    grid.discards();
    grid.is_staged("edit");
    assert_eq!(grid.saves(), [(pin(&shop), "t1".into())]);
}

/// The row was picked from rows that are gone.
#[gpui::test]
fn an_edit_begun_before_a_new_run_is_not_staged(cx: &mut TestAppContext) {
    for way in WAYS {
        let mut grid = Grid::open(&mut *cx);
        grid.stages(way, true);
        let status = grid.desk.tab.status();
        assert_eq!(grid.staged(), 0, "{way}: {status}");
        let said = grid
            .desk
            .tab
            .with(|app, _| app.said_in_corner.last().cloned());
        let changed = "The results changed before the edits could be staged.";
        let told = |text: &str| text.starts_with(changed);
        assert!(
            told(&status) || said.is_some_and(|said| told(&said)),
            "{way}"
        );
    }
}

/// A batch is for one table.
#[gpui::test]
fn edits_of_another_table_are_not_added(cx: &mut TestAppContext) {
    for way in WAYS {
        let mut grid = Grid::open(&mut *cx);
        let shop = pin(&grid.desk.tab.profile);
        grid.is_staged(way);
        grid.reads("t2");
        for other in WAYS {
            grid.stages(other, false);
            assert_eq!(grid.staged(), 1, "{way}, {other}");
            assert_eq!(
                grid.desk.tab.status(),
                "You still have unsaved changes to [dbo].[t1]. Save or discard them before you \
                 edit another table."
            );
        }
        assert_eq!(grid.saves(), [(shop.clone(), "t1".into())], "{way}: once");
        assert_eq!(grid.saves(), []);

        // Free for the other table now, as after Discard.
        grid.is_staged(way);
        grid.discards();
        grid.is_staged(way);
        assert_eq!(grid.saves(), [(shop, "t2".into())], "{way}");
    }
}

/// Nothing was changed in the table shown now.
#[gpui::test]
fn staged_edits_go_to_their_table_while_another_is_shown(cx: &mut TestAppContext) {
    for way in WAYS {
        let mut grid = Grid::open(&mut *cx);
        let shop = pin(&grid.desk.tab.profile);
        grid.is_staged(way);
        grid.reads("t2");
        assert_eq!(grid.saves(), [(shop, "t1".into())], "{way}");
    }
}

/// They work on the rows that are shown, with what is known about those.
const TOOLS: [&str; 2] = ["Delete", "Replace All"];

#[gpui::test]
fn grid_tools_do_not_change_another_table(cx: &mut TestAppContext) {
    for tool in TOOLS {
        let mut grid = Grid::open(&mut *cx);
        let shop = pin(&grid.desk.tab.profile);
        grid.is_staged("edit");
        grid.reads("t2");
        let said = grid.uses(tool);
        let expected = "You still have unsaved changes to [dbo].[t1].";
        assert!(said.contains(expected), "{tool}: {said}");
        assert_eq!(grid.saves(), [(shop.clone(), "t1".into())], "{tool}");
        assert_eq!(grid.sent, [CellValue::I64(1)], "{tool}");
    }
}

/// The key is in another column than for the edit staged first.
#[gpui::test]
fn grid_tools_after_a_run_with_other_columns(cx: &mut TestAppContext) {
    for tool in TOOLS {
        let mut grid = Grid::open(&mut *cx);
        let shop = pin(&grid.desk.tab.profile);
        grid.is_staged("edit");
        grid.runs("SELECT a, id FROM t1", true);
        let said = grid.uses(tool);
        assert_eq!(grid.staged(), 2, "{tool}: {said}");
        assert_eq!(grid.saves(), [(shop, "t1".into())], "{tool}");
        let both = |key| grid.sent.contains(&CellValue::I64(key));
        assert!(both(1) && both(2), "{tool}: {:?}", grid.sent);
    }
}

/// Without another run they go on as they began.
#[gpui::test]
fn grid_tools_add_to_the_batch_of_their_rows(cx: &mut TestAppContext) {
    for tool in TOOLS {
        let mut grid = Grid::open(&mut *cx);
        let shop = pin(&grid.desk.tab.profile);
        grid.is_staged("edit");
        let said = grid.uses(tool);
        assert_eq!(grid.staged(), 2, "{tool}: {said}");
        assert_eq!(grid.saves(), [(shop, "t1".into())], "{tool}");
        assert_eq!(grid.sent.len(), 2, "{tool}");
    }
}

/// These rows are from another database than the one the script ends in. What
/// was staged before knows its own.
#[gpui::test]
fn rows_read_before_a_use_are_not_added(cx: &mut TestAppContext) {
    let script = "USE hr;\nSELECT id, a FROM t1;\nUSE sales;\nSELECT id, a FROM t1";
    for before in [true, false] {
        let mut grid = Grid::open(&mut *cx);
        let shop = pin(&grid.desk.tab.profile);
        if before {
            grid.is_staged("edit");
        }
        grid.runs(script, false);
        let staged = usize::from(before);
        let reason = crate::localization::text("shell.execute.rows_read_before_use");
        for tool in TOOLS {
            let said = grid.uses(tool);
            assert_eq!(grid.staged(), staged, "{tool}: {said}");
            // Nothing staged: the key does nothing by itself.
            let silent = tool == "Delete" && !before;
            assert_eq!(said.contains(&reason), !silent, "{tool}: {said}");
        }
        for way in WAYS {
            grid.stages(way, false);
            assert_eq!(grid.staged(), staged, "{way}: {}", grid.desk.tab.status());
        }
        if before {
            assert_eq!(grid.saves(), [(shop, "t1".into())]);
            assert_eq!(grid.sent, [CellValue::I64(1)]);
        }
    }
}

/// The row is still the one of the run before the sign-in.
#[gpui::test]
fn an_edit_that_waits_for_a_sign_in_keeps_its_run(cx: &mut TestAppContext) {
    for way in WAYS {
        let mut grid = Grid::open(&mut *cx);
        let live = grid.desk.other.clone();
        grid.desk
            .tab
            .with(|app, _| app.late_sign_ins = Some(Vec::new()));
        grid.stages(way, false);
        let held = grid.desk.tab.with(|app, _| app.late_sign_ins.take());
        let held = held.expect("held back");
        if way == "insert" {
            // Its dialog is open already, and that waited.
            assert_eq!(held.len(), 0);
            continue;
        }
        assert_eq!(held.len(), 1, "{way}");
        assert_eq!(grid.staged(), 0, "{way}");
        grid.goes_to(&live);
        grid.reads("t1");
        grid.desk.tab.with(|app, cx| {
            for end in held {
                end(app, None, cx);
            }
        });
        grid.waits();
        if way == "dialog" {
            grid.changes_in_dialog();
        }
        assert!(
            grid.says_rows_changed(),
            "{way}: {}",
            grid.desk.tab.status()
        );
        assert_eq!(grid.staged(), 0, "{way}: {}", grid.desk.tab.status());
        assert_eq!(grid.saves(), [], "{way}");
    }
}

/// Without a database the server decides which one it is. If the connection
/// gets one later, that says nothing about the edits staged before.
#[gpui::test]
fn edits_staged_without_a_database(cx: &mut TestAppContext) {
    for way in WAYS {
        let mut grid = Grid::open(&mut *cx);
        let mut plain = grid.desk.tab.profile.clone();
        plain.id = sqlly_core::ConnectionId::new();
        plain.database = None;
        let save = |profile: &ConnectionProfile| {
            ConnectionStore::global().change_in_memory(profile.id.0, Some(profile.clone()));
        };
        save(&plain);
        grid.goes_to(&plain);
        grid.reads("t1");
        grid.is_staged(way);
        grid.reads("t1");
        grid.stages("insert", false);
        assert_eq!(grid.staged(), 2, "{way}: {}", grid.desk.tab.status());
        assert_eq!(grid.saves(), [(pin(&plain), "t1".into())], "{way}");

        grid.reads("t1");
        grid.is_staged(way);
        let hr = database("hr", &plain);
        save(&hr);
        grid.goes_to(&hr);
        assert_eq!(grid.saves(), [], "{way}");
        grid.reads("t1");
        grid.stages("insert", false);
        assert_eq!(grid.staged(), 1, "{way}: {}", grid.desk.tab.status());
        assert_eq!(grid.saves(), [], "{way}");
        grid.discards();
        grid.is_staged(way);
        assert_eq!(grid.saves(), [(pin(&hr), "t1".into())], "{way}");
    }
}

/// A file has no database to choose, so it has none, or an empty name.
#[gpui::test]
fn edits_in_a_file(cx: &mut TestAppContext) {
    use sqlly_core::DatabaseType::{DuckDb, Sqlite};
    let cases = [
        (Sqlite, "/data/shop.db", None, None),
        (Sqlite, "/data/shop.db", None, Some("")),
        (Sqlite, "/data/shop.db", Some(""), Some("")),
        (Sqlite, "/data/shop.db", Some("main"), Some("main")),
        (Sqlite, ":memory:", None, None),
        (DuckDb, "/data/shop.duckdb", None, None),
        (DuckDb, "/data/shop.duckdb", None, Some("")),
        (DuckDb, "/data/shop.duckdb", Some("shop"), Some("shop")),
    ];
    for (number, (engine, file, first, then)) in cases.into_iter().enumerate() {
        let ways = match then {
            None => WAYS.to_vec(),
            Some(_) => vec![WAYS[number % WAYS.len()]],
        };
        for way in ways {
            let case = format!("{way} {engine:?} {file} {first:?} {then:?}");
            let mut grid = Grid::open(&mut *cx);
            let mut place = in_file(&grid, engine, file, first);
            grid.goes_to(&place);
            grid.reads("t1");
            grid.is_staged(way);
            grid.reads("t1");
            grid.reads("t1");
            if let Some(then) = then {
                place.database = Some(then.into());
                grid.goes_to(&place);
            }
            grid.stages("insert", false);
            assert_eq!(grid.staged(), 2, "{case}: {}", grid.desk.tab.status());
            let expected = [(grid.desk.active(), "t1".into())];
            assert_eq!(grid.saves(), expected, "{case}");
        }
    }
}

/// Another file, or an attached one, is another place.
#[gpui::test]
fn edits_in_another_file(cx: &mut TestAppContext) {
    use sqlly_core::DatabaseType::{DuckDb, Sqlite};
    let cases = [
        (DuckDb, "/data/shop.duckdb", "archive"),
        (Sqlite, "/data/shop.db", "/data/other.db"),
    ];
    for (engine, file, then) in cases {
        let mut grid = Grid::open(&mut *cx);
        let mut place = in_file(&grid, engine, file, None);
        grid.goes_to(&place);
        grid.reads("t1");
        grid.is_staged("edit");
        place.database = Some(then.into());
        grid.goes_to(&place);
        assert_eq!(grid.saves(), [], "{then}");
        grid.reads("t1");
        grid.stages("insert", false);
        assert_eq!(grid.staged(), 1, "{then}: {}", grid.desk.tab.status());
    }
}

fn in_file(
    grid: &Grid,
    engine: sqlly_core::DatabaseType,
    file: &str,
    database: Option<&str>,
) -> ConnectionProfile {
    let mut place = grid.desk.tab.profile.clone();
    place.id = sqlly_core::ConnectionId::new();
    place.database_type = engine;
    place.server = file.into();
    place.database = database.map(Into::into);
    ConnectionStore::global().change_in_memory(place.id.0, Some(place.clone()));
    place
}

/// A table without a key asks for its key columns first. The row is still the
/// one of the run before that.
#[gpui::test]
fn an_edit_that_waits_for_the_key_columns_keeps_its_run(cx: &mut TestAppContext) {
    for way in ["edit", "delete", "paste", "dialog"] {
        for again in ["run", "refresh", "no"] {
            let reruns = again != "no";
            let mut grid = Grid::open(&mut *cx);
            let table = format!("heap_{way}_{again}");
            grid.reads(&table);
            grid.stages(way, false);
            assert_eq!(grid.staged(), 0, "{way}");
            match again {
                "run" => grid.reads(&table),
                "refresh" => {
                    let server = grid.desk.tab.server.clone();
                    let before = server.log().len();
                    let last = grid.desk.tab.with(|app, cx| {
                        let long_ago = std::time::Instant::now() - Duration::from_secs(60);
                        app.tabs[0].last_run_completed_at = Some(long_ago);
                        app.tabs[0].auto_refresh_secs = Some(5);
                        app.auto_refresh_tick(cx);
                        app.tabs[0].auto_refresh_secs = None;
                        app.tabs[0].last_run_sql.clone()
                    });
                    let refreshes = || {
                        server.log()[before..]
                            .iter()
                            .any(|sent| sent.contains(&table))
                    };
                    let status = grid.desk.tab.status();
                    assert!(grid.desk.tab.until(|_| refreshes()), "{last:?} {status}");
                    grid.answers(false);
                }
                _ => {}
            }
            grid.desk.tab.with(|app, cx| {
                let picker = app.overlays.row_key_picker.clone().expect("it asks");
                let key = sqlly_services::row_editing::ChosenRowKey {
                    target: session(&table).target,
                    columns: vec!["id".into()],
                };
                picker.update(cx, |_, cx| {
                    cx.emit(crate::row_key_picker::RowKeyPickerEvent::Confirmed(key))
                });
            });
            grid.waits();
            if way == "dialog" {
                let opened = |app: &mut AppView| app.overlays.row_editor.is_some();
                let opened = grid.desk.tab.with(|app, _| opened(app));
                assert_eq!(opened, !reruns, "{}", grid.desk.tab.status());
                grid.changes_in_dialog();
            }
            let staged = usize::from(!reruns);
            assert_eq!(grid.staged(), staged, "{way}: {}", grid.desk.tab.status());
            assert_eq!(grid.says_rows_changed(), reruns, "{way}");
        }
    }
}

/// The same for a row that is saved at once.
#[gpui::test]
fn a_row_editor_that_waits_for_the_key_columns_keeps_its_run(cx: &mut TestAppContext) {
    let mut grid = Grid::open(cx);
    let ran = grid.desk.tab.with(|app, cx| {
        let results = app.tabs[0].results.clone();
        let ran = results.read(cx).run_generation();
        (results, ran)
    });
    grid.reads("t1");
    let sql = grid.sql();
    grid.desk.tab.with(|app, cx| {
        app.open_row_editor_dialog(
            ran,
            0,
            columns(),
            row(),
            sql,
            RowEditorIntent::Edit,
            RowEditorMode::Commit,
            cx,
        )
    });
    grid.waits();
    grid.desk
        .tab
        .with(|app, _| assert!(app.overlays.row_editor.is_none()));
    assert!(grid.says_rows_changed());
}

/// The rows are of the database that the server chose. The connection was
/// given one of its own since, and nobody has read from that.
#[gpui::test]
fn rows_read_without_a_database_are_not_of_one_given_later(cx: &mut TestAppContext) {
    for way in WAYS {
        for edited in [true, false] {
            let mut grid = Grid::open(&mut *cx);
            let plain = without_database(&mut grid);
            let hr = database("hr", &plain);
            ConnectionStore::global().change_in_memory(hr.id.0, Some(hr.clone()));
            if edited {
                // As Save in Edit Connection does it.
                let saved = hr.clone();
                grid.desk
                    .tab
                    .with(|app, cx| app.adopt_saved_profile(saved, cx));
                settle(&mut grid.desk.tab);
                assert_eq!(grid.desk.active(), pin(&hr));
            } else {
                grid.goes_to(&hr);
            }
            grid.stages(way, false);
            // The dialog for new rows was open before. They keep their place,
            // so they are not saved in this one.
            let staged = usize::from(way == "insert");
            assert_eq!(grid.staged(), staged, "{way}: {}", grid.desk.tab.status());
            assert_eq!(grid.saves(), [], "{way}");
            if way != "insert" {
                grid.reads("t1");
                grid.is_staged(way);
                assert_eq!(grid.saves(), [(pin(&hr), "t1".into())], "{way}");
            }
        }
    }
}

/// Another window gave the connection a database. This one stays without.
#[gpui::test]
fn a_database_given_in_another_window(cx: &mut TestAppContext) {
    for way in WAYS {
        let mut grid = Grid::open(&mut *cx);
        let plain = without_database(&mut grid);
        let hr = database("hr", &plain);
        ConnectionStore::global().change_in_memory(hr.id.0, Some(hr));
        grid.is_staged(way);
        assert_eq!(grid.saves(), [(pin(&plain), "t1".into())], "{way}");
        grid.reads("t1");
        grid.is_staged(way);
        assert_eq!(grid.saves(), [(pin(&plain), "t1".into())], "{way}");
    }
}

/// Going to another tab and back, or the same connection saved again, is
/// nothing that rows or staged edits would notice.
#[gpui::test]
fn edits_after_ordinary_detours(cx: &mut TestAppContext) {
    for with_database in [true, false] {
        for detour in ["tab", "saved again", "signed in again"] {
            let case = format!("{with_database} {detour}");
            let mut grid = Grid::open(&mut *cx);
            if !with_database {
                without_database(&mut grid);
            }
            let live = grid.desk.other.clone();
            let now = grid.desk.tab.with(|app, _| app.active_profile.clone());
            let now = now.expect("connected");
            grid.is_staged("edit");
            grid.desk.tab.with(|app, cx| match detour {
                "tab" => {
                    app.new_tab(cx, None);
                    app.connect_profile(live, cx);
                }
                "saved again" => app.adopt_saved_profile(now.clone(), cx),
                _ => app.connect_profile(now.clone(), cx),
            });
            settle(&mut grid.desk.tab);
            if detour == "tab" {
                assert_ne!(grid.desk.active(), pin(&now), "{case}");
                grid.desk.select(0);
                settle(&mut grid.desk.tab);
            }
            assert_eq!(grid.desk.active(), pin(&now), "{case}");
            grid.stages("insert", false);
            assert_eq!(grid.staged(), 2, "{case}: {}", grid.desk.tab.status());
            assert_eq!(grid.saves(), [(pin(&now), "t1".into())], "{case}");
        }
    }
}

/// The grid shows rows that a connection without a database has read.
fn without_database(grid: &mut Grid) -> ConnectionProfile {
    let mut plain = grid.desk.tab.profile.clone();
    plain.id = sqlly_core::ConnectionId::new();
    plain.database = None;
    ConnectionStore::global().change_in_memory(plain.id.0, Some(plain.clone()));
    grid.goes_to(&plain);
    grid.reads("t1");
    plain
}
