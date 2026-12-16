//! Palette jumps to inner tabs and row hand-offs on a live table view.

use std::cell::RefCell;
use std::rc::Rc;

use gpui::{TestAppContext, VisualTestContext};

use super::*;
use crate::lance::backend::fake::FakeBackend;

fn open_view(cx: &mut TestAppContext) -> (Entity<LanceTableView>, &mut VisualTestContext) {
    crate::ensure_test_tokio_runtime();
    cx.update(|cx| {
        if cx.try_global::<gpui_component::Theme>().is_none() {
            gpui_component::init(cx);
        }
        crate::theme::sync_component_theme(cx);
    });
    let mut profile = ConnectionProfile::sql_login(
        "local-lance",
        "/tmp/chunks.lance",
        "",
        sqlly_core::SecretRef {
            provider: sqlly_core::SecretProvider::InMemory,
            key: String::new(),
        },
    );
    profile.database_type = DatabaseType::LanceDb;
    let slot = Rc::new(RefCell::new(None));
    let opened = slot.clone();
    let backend = Arc::new(FakeBackend::default());
    let (_root, cx) = cx.add_window_view(move |window, cx| {
        let view = cx.new(|cx| {
            LanceTableView::with_backend(backend, profile, "chunks".into(), None, window, cx)
        });
        *opened.borrow_mut() = Some(view.clone());
        gpui_component::Root::new(view, window, cx)
    });
    let view = slot.borrow().clone().expect("Lance view was opened");
    (view, cx)
}

fn settle_data(view: &Entity<LanceTableView>, cx: &mut VisualTestContext) {
    for _ in 0..200 {
        if !cx.executor().tick() {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        if view.read_with(cx, |view, _| view.data.is_some()) {
            return;
        }
    }
    panic!("the Data page did not load");
}

#[gpui::test]
fn palette_jumps_land_on_the_section_and_its_inner_tab(cx: &mut TestAppContext) {
    let (view, cx) = open_view(cx);
    settle_data(&view, cx);
    view.update(cx, |view, cx| {
        view.show_inner_tab(LanceSection::Indexes, 1, cx)
    });
    view.read_with(cx, |view, _| {
        assert_eq!(view.section, LanceSection::Indexes);
        assert!(view.indexes_maintenance);
    });
    // ⌘⌥1 picks the first inner tab of the current section.
    view.update(cx, |view, cx| view.show_numbered_tab(0, cx));
    view.read_with(cx, |view, _| assert!(!view.indexes_maintenance));
    // A tab whose view is built on first render waits for it.
    view.update(cx, |view, cx| {
        view.show_inner_tab(LanceSection::Observatory, 1, cx)
    });
    view.read_with(cx, |view, _| {
        assert_eq!(view.section, LanceSection::Observatory)
    });
    cx.run_until_parked();
    view.read_with(cx, |view, cx| {
        let observatory = view.observatory_view.as_ref().expect("built on render");
        assert_eq!(observatory.read(cx).selected_tab(), 1);
        assert!(view.handoffs.pending_inner_tab.is_none());
    });
    // A number past the section's tab row does nothing.
    view.update(cx, |view, cx| view.show_numbered_tab(5, cx));
    view.update(cx, |view, cx| view.show_numbered_tab(4, cx));
    view.read_with(cx, |view, cx| {
        let observatory = view.observatory_view.as_ref().unwrap();
        assert_eq!(observatory.read(cx).selected_tab(), 4);
    });
}

#[gpui::test]
fn data_rows_hand_their_record_to_time_machine_and_the_detective(cx: &mut TestAppContext) {
    let (view, cx) = open_view(cx);
    settle_data(&view, cx);
    let (id_column, first_id) = view.read_with(cx, |view, _| {
        let data = view.data.as_ref().unwrap();
        let index = data
            .columns
            .iter()
            .position(|column| column.name == view.retrieval_id_column())
            .expect("the fake table has an id column");
        (view.retrieval_id_column(), data.rows[0][index].clone())
    });
    view.read_with(cx, |view, _| {
        assert!(view.grid_has_record_ids(&view.data.as_ref().unwrap().columns));
    });
    view.update(cx, |view, cx| {
        view.handle_grid_action(
            super::super::grid_menu::GridAction::RecordHistory {
                row: 0,
                source: RecordSource::Data,
            },
            cx,
        )
    });
    cx.run_until_parked();
    let expected_filter = record_filter(&id_column, &first_id).unwrap();
    view.read_with(cx, |view, cx| {
        assert_eq!(view.section, LanceSection::TimeMachine);
        let time_machine = view.time_machine_view.as_ref().expect("opened");
        assert_eq!(
            time_machine.read(cx).record_filter(),
            Some(expected_filter.as_str())
        );
    });
    // No retrieval backend in this test: the investigation waits for the
    // Detective with the record as the expected one.
    view.update(cx, |view, cx| {
        view.investigate_record(RecordSource::Data, 0, cx)
    });
    view.read_with(cx, |view, _| {
        assert_eq!(view.section, LanceSection::Detective);
        let pending = view
            .handoffs
            .pending_investigation
            .as_ref()
            .expect("waits for the Detective");
        assert_eq!(Some(pending.expected_id.clone()), record_id_text(&first_id));
        assert_eq!(pending.id_column, id_column);
    });
}
