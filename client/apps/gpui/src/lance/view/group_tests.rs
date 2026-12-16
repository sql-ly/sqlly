//! Section-group jumps: Cmd/Ctrl+1–4 with focus inside a child grid, under
//! the app's real binding order, and the palette's entry point.

use std::cell::RefCell;
use std::rc::Rc;

use gpui::{KeyBinding, TestAppContext, VisualTestContext};

use super::*;
use crate::lance::backend::fake::FakeBackend;
use crate::lance::model::GoToLanceRetrieve;

fn open_view(cx: &mut TestAppContext) -> (Entity<LanceTableView>, &mut VisualTestContext) {
    crate::ensure_test_tokio_runtime();
    cx.update(|cx| {
        if cx.try_global::<gpui_component::Theme>().is_none() {
            gpui_component::init(cx);
        }
        crate::theme::sync_component_theme(cx);
        // The app's order: the `LanceTable` group bindings from the shortcut
        // settings, then lib.rs's context-free output-tab bindings on the
        // same chords, which gpui ranks first.
        cx.bind_keys([
            KeyBinding::new("cmd-2", GoToLanceRetrieve, Some("LanceTable")),
            KeyBinding::new("cmd-1", crate::app::SelectOutputResults, None),
            KeyBinding::new("cmd-2", crate::app::SelectOutputMessages, None),
            KeyBinding::new("cmd-3", crate::app::SelectOutputPlan, None),
            KeyBinding::new("cmd-4", crate::app::SelectOutputHistory, None),
        ]);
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
    profile.database_type = sqlly_core::DatabaseType::LanceDb;
    let backend = Arc::new(FakeBackend::default());
    let slot = Rc::new(RefCell::new(None));
    let opened = slot.clone();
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

fn settle_until(
    view: &Entity<LanceTableView>,
    cx: &mut VisualTestContext,
    predicate: impl Fn(&LanceTableView) -> bool,
) {
    for _ in 0..200 {
        if !cx.executor().tick() {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        if view.read_with(cx, |view, _cx| predicate(view)) {
            return;
        }
    }
    panic!("Lance view did not reach the expected state within the bounded settle");
}

#[gpui::test]
fn cmd_digits_jump_groups_with_focus_inside_the_data_grid(cx: &mut TestAppContext) {
    let (view, cx) = open_view(cx);
    settle_until(&view, cx, |view| view.data_grid.is_some());
    cx.run_until_parked();
    view.update_in(cx, |view, window, cx| {
        let grid = view.data_grid.clone().expect("data grid");
        window.focus(&grid.read(cx).focus_handle(cx), cx);
    });
    cx.run_until_parked();

    cx.simulate_keystrokes("cmd-2");
    view.read_with(cx, |view, _cx| {
        assert_eq!(view.section.group(), LanceSectionGroup::Retrieve);
        assert_eq!(view.section, LanceSection::Search);
    });
    cx.simulate_keystrokes("cmd-4");
    view.read_with(cx, |view, _cx| {
        assert_eq!(view.section.group(), LanceSectionGroup::Change)
    });
    cx.simulate_keystrokes("cmd-3");
    view.read_with(cx, |view, _cx| {
        assert_eq!(view.section.group(), LanceSectionGroup::Inspect)
    });
    cx.simulate_keystrokes("cmd-1");
    view.read_with(cx, |view, _cx| {
        assert_eq!(view.section, LanceSection::Data, "Browse returns to Data")
    });
}

#[gpui::test]
fn palette_group_and_section_entries_switch_the_view(cx: &mut TestAppContext) {
    let (view, cx) = open_view(cx);
    settle_until(&view, cx, |view| view.data_grid.is_some());
    view.update(cx, |view, cx| view.show_section(LanceSection::IndexLab, cx));
    view.update(cx, |view, cx| {
        view.show_group(LanceSectionGroup::Browse, cx)
    });
    view.read_with(cx, |view, _cx| assert_eq!(view.section, LanceSection::Data));
    // The group remembers Index Autopsy.
    view.update(cx, |view, cx| {
        view.show_group(LanceSectionGroup::Retrieve, cx)
    });
    view.read_with(cx, |view, _cx| {
        assert_eq!(view.section, LanceSection::IndexLab)
    });
}

#[gpui::test]
fn a_cancelled_focus_request_leaves_focus_where_an_overlay_put_it(cx: &mut TestAppContext) {
    let (view, cx) = open_view(cx);
    settle_until(&view, cx, |view| view.data_grid.is_some());
    cx.run_until_parked();
    // "Go to Section…": the palette hands focus back to the tab, then the
    // picker focuses its own field in the same update.
    view.update_in(cx, |view, window, cx| {
        view.request_focus(cx);
        let grid = view.data_grid.clone().expect("data grid");
        window.focus(&grid.read(cx).focus_handle(cx), cx);
        view.cancel_focus_request();
    });
    cx.run_until_parked();
    view.update_in(cx, |view, window, cx| {
        let grid = view.data_grid.clone().expect("data grid");
        assert!(grid.read(cx).focus_handle(cx).is_focused(window));
        assert!(!view.focus_pending);
    });
}

#[gpui::test]
fn export_lives_in_browse_and_export_rows_lands_there(cx: &mut TestAppContext) {
    let (view, cx) = open_view(cx);
    settle_until(&view, cx, |view| view.data_grid.is_some());
    // "Export rows…" goes straight to Browse → Export and hands its scope
    // to the export-only view built there.
    view.update(cx, |view, cx| view.export_data_rows(cx));
    cx.run_until_parked();
    view.read_with(cx, |view, cx| {
        assert_eq!(view.section, LanceSection::Export);
        assert_eq!(view.section.group(), LanceSectionGroup::Browse);
        let export = view
            .export_view
            .as_ref()
            .expect("the export view is built on visit");
        assert!(
            export.read(cx).is_export_only(),
            "Browse → Export hosts the export-only Management panel"
        );
        assert!(
            view.pending_export_scope.is_none(),
            "the scope was delivered"
        );
        assert!(view.management_view.is_none(), "Management is not involved");
    });
    // Browse remembers Export; Change starts on Management, without Export.
    view.update(cx, |view, cx| {
        view.show_group(LanceSectionGroup::Change, cx)
    });
    view.read_with(cx, |view, _cx| {
        assert_eq!(view.section, LanceSection::Management)
    });
    view.update(cx, |view, cx| {
        view.show_group(LanceSectionGroup::Browse, cx)
    });
    view.read_with(cx, |view, _cx| {
        assert_eq!(view.section, LanceSection::Export)
    });
}

#[gpui::test]
fn the_explorer_export_entry_opens_the_export_only_panel(cx: &mut TestAppContext) {
    let (view, cx) = open_view(cx);
    settle_until(&view, cx, |view| view.data_grid.is_some());
    // The explorer's "Export…" opens the section with no scope.
    view.update(cx, |view, cx| view.show_section(LanceSection::Export, cx));
    cx.run_until_parked();
    view.read_with(cx, |view, cx| {
        assert_eq!(view.section, LanceSection::Export);
        assert!(view.export_view.as_ref().unwrap().read(cx).is_export_only());
        assert!(view.management_view.is_none());
    });
}

fn strip_focused(view: &Entity<LanceTableView>, cx: &mut VisualTestContext) -> bool {
    view.update_in(cx, |view, window, _cx| {
        view.group_strip_focus.is_focused(window)
    })
}

#[gpui::test]
fn the_group_strip_is_a_tab_stop_driven_by_arrows_home_and_end(cx: &mut TestAppContext) {
    let (view, cx) = open_view(cx);
    settle_until(&view, cx, |view| view.data_grid.is_some());
    cx.run_until_parked();
    view.update_in(cx, |view, window, cx| window.focus(&view.focus_handle, cx));
    cx.run_until_parked();

    // Tab walks the tab's controls in order and stops on the strip.
    let mut presses = 0;
    while !strip_focused(&view, cx) {
        presses += 1;
        assert!(presses <= 6, "Tab never reached the section-group strip");
        cx.simulate_keystrokes("tab");
    }

    let group = |view: &Entity<LanceTableView>, cx: &mut VisualTestContext| {
        view.read_with(cx, |view, _cx| view.section.group())
    };
    cx.simulate_keystrokes("right");
    assert_eq!(group(&view, cx), LanceSectionGroup::Retrieve);
    cx.simulate_keystrokes("end");
    assert_eq!(group(&view, cx), LanceSectionGroup::Change);
    cx.simulate_keystrokes("right");
    assert_eq!(group(&view, cx), LanceSectionGroup::Browse, "Right wraps");
    cx.simulate_keystrokes("left");
    assert_eq!(group(&view, cx), LanceSectionGroup::Change, "Left wraps");
    cx.simulate_keystrokes("home");
    assert_eq!(group(&view, cx), LanceSectionGroup::Browse);
    assert!(
        strip_focused(&view, cx),
        "switching groups keeps focus on the strip"
    );

    // Alt+Right is the tab's section switch, not the strip's.
    cx.simulate_keystrokes("alt-right");
    view.read_with(cx, |view, _cx| {
        assert_eq!(view.section, LanceSection::Overview)
    });

    // Tab leaves the strip and Shift-Tab comes back to it.
    cx.simulate_keystrokes("tab");
    assert!(!strip_focused(&view, cx));
    cx.simulate_keystrokes("shift-tab");
    assert!(strip_focused(&view, cx));
}

#[gpui::test]
fn clicking_a_group_switches_without_focusing_the_strip(cx: &mut TestAppContext) {
    let (view, cx) = open_view(cx);
    settle_until(&view, cx, |view| view.data_grid.is_some());
    cx.run_until_parked();
    let bounds = cx
        .debug_bounds("lance-group-1")
        .expect("the Retrieve segment is drawn");
    cx.simulate_click(bounds.center(), gpui::Modifiers::none());
    view.read_with(cx, |view, _cx| {
        assert_eq!(view.section.group(), LanceSectionGroup::Retrieve)
    });
    assert!(!strip_focused(&view, cx));
}
