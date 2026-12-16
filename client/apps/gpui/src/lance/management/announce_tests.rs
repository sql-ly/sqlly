//! The export panel announces a finished export once per completion, not on
//! every frame it stays on screen.

use std::path::PathBuf;

use gpui::{TestAppContext, VisualTestContext};

use super::*;
use crate::announce::test_hook;
use crate::lance::management_native::NativeTransferBackend;

fn open_panel(cx: &mut TestAppContext) -> (Entity<LanceManagementView>, &mut VisualTestContext) {
    crate::ensure_test_tokio_runtime();
    cx.update(|cx| {
        if cx.try_global::<gpui_component::Theme>().is_none() {
            gpui_component::init(cx);
        }
        crate::theme::sync_component_theme(cx);
    });
    let mut profile = ConnectionProfile::sql_login(
        "local-lance",
        "/tmp/announce-tests.lance",
        "",
        sqlly_core::SecretRef {
            provider: sqlly_core::SecretProvider::InMemory,
            key: String::new(),
        },
    );
    profile.database_type = sqlly_core::DatabaseType::LanceDb;
    let slot = Rc::new(RefCell::new(None));
    let opened = slot.clone();
    let (_root, cx) = cx.add_window_view(move |window, cx| {
        let backend = Arc::new(NativeTransferBackend::new(profile.clone()));
        let view = cx.new(|cx| {
            let mut view =
                LanceManagementView::new(profile, "chunks".into(), None, backend, window, cx);
            view.set_export_only(cx);
            view
        });
        *opened.borrow_mut() = Some(view.clone());
        gpui_component::Root::new(view, window, cx)
    });
    let view = slot.borrow().clone().expect("panel was opened");
    (view, cx)
}

fn receipt() -> ExportReceipt {
    ExportReceipt {
        table: "chunks".into(),
        format: ExportFormat::Csv,
        destination: PathBuf::from("/tmp/chunks.csv"),
        resolved_version: 7,
        rows_written: 120,
        bytes_written: None,
        omitted_columns: Vec::new(),
        lossy_csv: false,
        warnings: Vec::new(),
    }
}

/// Redraws the window `frames` times.
fn redraw(view: &Entity<LanceManagementView>, cx: &mut VisualTestContext, frames: usize) {
    for _ in 0..frames {
        view.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
    }
}

fn announced_receipts() -> Vec<String> {
    let expected = super::render_transfer::export_receipt_text(&receipt());
    test_hook::take()
        .into_iter()
        .filter(|text| *text == expected)
        .collect()
}

#[gpui::test]
fn a_finished_export_is_announced_once_per_completion(cx: &mut TestAppContext) {
    let (view, cx) = open_panel(cx);
    redraw(&view, cx, 2);
    test_hook::take();

    view.update(cx, |view, cx| {
        view.export_receipt = Some(receipt());
        cx.notify();
    });
    redraw(&view, cx, 4);
    assert_eq!(
        announced_receipts().len(),
        1,
        "the receipt is spoken once while it stays on screen"
    );

    // A second export with the same result is a new completion.
    view.update(cx, |view, cx| {
        view.export_receipt = None;
        cx.notify();
    });
    redraw(&view, cx, 1);
    view.update(cx, |view, cx| {
        view.export_receipt = Some(receipt());
        cx.notify();
    });
    redraw(&view, cx, 3);
    assert_eq!(announced_receipts().len(), 1);
}

#[cfg(unix)]
#[gpui::test]
fn the_export_receipt_shows_the_path_as_typed(cx: &mut TestAppContext) {
    let (view, cx) = open_panel(cx);
    let temp = tempfile::tempdir().unwrap();
    let real = temp.path().join("real");
    std::fs::create_dir(&real).unwrap();
    let link = temp.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let written = real.join("chunks.csv");
    std::fs::write(&written, b"id\n").unwrap();
    let typed = link.join("chunks.csv");
    view.update(cx, |view, cx| {
        let (generation, _) = view.export_operation.begin().expect("export starts");
        let request = ExportRequest {
            table: "chunks".into(),
            version: None,
            scope: sqlly_lance::transfer::ExportScope::Table,
            destination: typed.clone(),
            format: ExportFormat::Csv,
            overwrite: false,
            include_score_fields: false,
        };
        // The writer reports the resolved path, like /private/tmp for /tmp.
        let reported = ExportReceipt {
            destination: std::fs::canonicalize(&written).unwrap(),
            ..receipt()
        };
        view.apply_export_receipt(generation, request, Ok(reported), cx);
    });
    view.read_with(cx, |view, _| {
        let receipt = view.export_receipt.as_ref().expect("receipt is shown");
        assert_eq!(receipt.destination, typed);
    });
}
