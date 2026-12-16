//! Lance's controls start on whole points at 2x (see `lance::theme`): a
//! 1-point edge between two points is crisp on a Retina screen but blurs
//! into two half-strength pixels whenever the window is reduced to 1x,
//! as the published screenshots are.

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

fn settle(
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

/// The Ingestion Lab's Source step, where the fifth critique measured the
/// Source type and Connection selects blurred and the column pickers two
/// rows down crisp.
#[gpui::test]
fn ingestion_fields_start_and_end_on_whole_points(cx: &mut TestAppContext) {
    let (view, cx) = open_view(cx);
    settle(&view, cx, |view| view.data_grid.is_some());
    view.update(cx, |view, cx| view.set_section(LanceSection::Ingestion, cx));
    cx.run_until_parked();
    let scale = cx.update(|window, _| window.scale_factor());
    assert_eq!(scale, 2.0, "the test window paints at Retina scale");

    let selectors = [
        "lance-field-lance.ingestion.source_kind_label",
        "lance-field-lance.ingestion.connection_label",
        "lance-field-lance.ingestion.field_query",
        "lance-field-lance.ingestion.field_id_column",
        "lance-field-lance.ingestion.field_timestamp_column",
        "lance-field-lance.ingestion.field_max_records",
    ];
    let mut found = 0;
    let mut off_grid = Vec::new();
    for key in selectors {
        let Some(bounds) = cx.debug_bounds(key) else {
            continue;
        };
        found += 1;
        let edges = [
            ("top", f32::from(bounds.top())),
            ("bottom", f32::from(bounds.bottom())),
            ("left", f32::from(bounds.left())),
        ];
        for (edge, at) in edges {
            if at.fract() != 0.0 {
                off_grid.push(format!("{key} {edge} at {at}"));
            }
        }
    }
    assert!(found >= 3, "only {found} Source fields were drawn");
    assert!(off_grid.is_empty(), "{}", off_grid.join("\n"));
}
