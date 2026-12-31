//! Types into the editor as a person does, one character at a time, for the
//! languages with completion of their own. A panic in any of the passes a
//! keystroke starts closes the app.

use super::*;
use gpui::TestAppContext;
use sqlly_intel::fabric_tsql::{FabricContext, FabricSurface};
use sqlly_lang::sqlmodel::DatabaseType;

/// Beginnings that leave something open, and text before and after them.
const TEXTS: [&str; 12] = [
    "--",
    "--\n\nx",
    "//\n\n",
    "/* a",
    "'a\"b",
    "[a (b {c",
    "```\na",
    "é🎉 | ü",
    "--\nSELECT * FROM T\n\n\n",
    "T | where a == 'é' // b\n\nT",
    "EVALUATE FILTER('T', [é] > 1)\n\n",
    "SELECT AI_TRANSLATE(N'é', ",
];

fn open(
    cx: &mut TestAppContext,
    db: DatabaseType,
    fabric: Option<FabricSurface>,
) -> (gpui::Entity<SqlEditor>, &mut gpui::VisualTestContext) {
    cx.update(|cx| {
        cx.bind_keys([gpui::KeyBinding::new("enter", Enter, Some("SqlEditor"))]);
    });
    cx.add_window_view(|window, cx| {
        let mut editor = SqlEditor::new(cx);
        editor.set_services(Services::new(), cx);
        editor.set_database_type(db, cx);
        if let Some(surface) = fabric {
            let fabric = crate::app::FabricConnection {
                context: FabricContext::guess(surface),
                database: Some("Sales".into()),
            };
            editor.set_fabric(Some(std::sync::Arc::new(fabric)), cx);
        }
        editor.focus_handle.focus(window, cx);
        editor
    })
}

/// Lets the delayed checks run and draws a frame.
fn settle(cx: &mut gpui::VisualTestContext) {
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(400));
    cx.run_until_parked();
    cx.update(|window, cx| {
        window.refresh();
        let arena = window.draw(cx);
        arena.clear(cx);
    });
}

fn type_and_move(cx: &mut TestAppContext, db: DatabaseType, fabric: Option<FabricSurface>) {
    let (view, cx) = open(cx, db, fabric);
    for text in TEXTS {
        view.update(cx, |editor, cx| {
            editor.set_text("", cx);
            editor.place_cursor(0, cx);
        });
        for ch in text.chars() {
            if ch == '\n' {
                cx.simulate_keystrokes("enter");
            } else {
                cx.simulate_input(&ch.to_string());
            }
            settle(cx);
        }
        let typed = view.read_with(cx, |editor, _| editor.content.len());
        assert!(typed >= text.trim().len(), "{db:?}: {text:?} was not typed");

        // The caret at every place of the exact text, brackets not closed.
        view.update(cx, |editor, cx| editor.set_text(text, cx));
        for at in (0..=text.len()).filter(|at| text.is_char_boundary(*at)) {
            view.update(cx, |editor, cx| {
                editor.place_cursor(at, cx);
                assert_eq!(editor.cursor, at, "{db:?}: {text:?}");
                let _ = editor.hover_at_for_test(at);
                let _ = editor.statement_span_at_cursor();
                let _ = editor.word_at_cursor();
                editor.trigger_completions_with_kind(
                    IntelliSenseTriggerKind::ManualShortcut,
                    true,
                    cx,
                );
            });
            settle(cx);
        }
        view.update(cx, |editor, cx| editor.format_sql_document(cx));
        settle(cx);
    }
}

#[gpui::test]
fn typing_kusto_never_panics(cx: &mut TestAppContext) {
    type_and_move(cx, DatabaseType::Kusto, None);
}

#[gpui::test]
fn typing_dax_never_panics(cx: &mut TestAppContext) {
    type_and_move(cx, DatabaseType::AnalysisServices, None);
}

#[gpui::test]
fn typing_in_a_fabric_warehouse_never_panics(cx: &mut TestAppContext) {
    type_and_move(cx, DatabaseType::SqlServer, Some(FabricSurface::Warehouse));
}

#[gpui::test]
fn typing_in_a_fabric_sql_endpoint_never_panics(cx: &mut TestAppContext) {
    type_and_move(
        cx,
        DatabaseType::SqlServer,
        Some(FabricSurface::SqlAnalyticsEndpoint),
    );
}
