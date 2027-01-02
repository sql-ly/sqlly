//! Escape and a click outside close a dialog nobody typed in, and leave one
//! with unsaved input alone. Driven with real keys and clicks through the
//! `AppView` that hosts the dialogs.

use super::AppView;
use super::session_restore_tests::open_app;
use gpui::{Context, Entity, Focusable as _, TestAppContext, VisualTestContext, Window};
use gpui_component::input::InputState;
use sqlly_core::DatabaseType;
use sqlly_intel::intellisense::{CompletionCatalog, CompletionObject};
use std::sync::Arc;

/// Opens a dialog the way its menu entry does and returns a text box in it.
type Show = fn(&mut AppView, &mut Window, &mut Context<AppView>) -> Entity<InputState>;

fn open_app_on(
    db: DatabaseType,
    cx: &mut TestAppContext,
) -> (Entity<AppView>, &mut VisualTestContext) {
    let (app, cx) = open_app(cx);
    let mut profile = crate::tool_dialog::unreachable_tool_context(db).profile;
    profile.database = Some("shop".into());
    cx.update(|_, cx| {
        cx.bind_keys(super::tab_switcher::escape_key_bindings());
        app.update(cx, |app, _| app.active_profile = Some(profile));
    });
    (app, cx)
}

fn show(app: &Entity<AppView>, show: Show, cx: &mut VisualTestContext) -> Entity<InputState> {
    let input = cx.update(|window, cx| app.update(cx, |app, cx| show(app, window, cx)));
    cx.run_until_parked();
    cx.update(|window, cx| input.update(cx, |input, cx| input.focus(window, cx)));
    cx.run_until_parked();
    input
}

/// Presses the left edge of the window, which no dialog's card reaches.
fn click_outside(cx: &mut VisualTestContext) {
    let middle = cx.update(|window, _| window.viewport_size().height / 2.);
    cx.simulate_click(
        gpui::point(gpui::px(3.), middle),
        gpui::Modifiers::default(),
    );
    cx.run_until_parked();
}

fn closes_untouched(
    app: &Entity<AppView>,
    show_dialog: Show,
    is_open: fn(&AppView) -> bool,
    cx: &mut VisualTestContext,
) {
    // As it is for the user: the editor has the keyboard, the dialog opens
    // and nobody clicks into it.
    let editor = app.read_with(cx, |app, _| app.tabs[app.active_tab].editor.clone());
    cx.update(|window, cx| window.focus(&editor.read(cx).focus_handle(cx), cx));
    cx.run_until_parked();
    cx.update(|window, cx| app.update(cx, |app, cx| show_dialog(app, window, cx)));
    cx.run_until_parked();
    assert!(app.read_with(cx, |app, _| is_open(app)), "the dialog opens");
    cx.update(|window, cx| {
        assert!(
            !editor.read(cx).focus_handle(cx).is_focused(window),
            "typing must not reach the editor behind the dialog"
        );
    });
    cx.simulate_keystrokes("escape");
    assert!(
        !app.read_with(cx, |app, _| is_open(app)),
        "Escape closes an untouched dialog"
    );
    cx.run_until_parked();
    cx.update(|window, cx| {
        assert!(
            editor.read(cx).focus_handle(cx).is_focused(window),
            "the editor has the keyboard again"
        );
    });
    show(app, show_dialog, cx);
    assert!(app.read_with(cx, |app, _| is_open(app)), "it opens again");
    click_outside(cx);
    assert!(
        !app.read_with(cx, |app, _| is_open(app)),
        "a click outside closes an untouched dialog"
    );
}

fn keeps_typed_text(
    app: &Entity<AppView>,
    show_dialog: Show,
    is_open: fn(&AppView) -> bool,
    cx: &mut VisualTestContext,
) {
    let input = show(app, show_dialog, cx);
    cx.simulate_input("orders");
    let typed = |cx: &VisualTestContext| input.read_with(cx, |input, _| input.value().to_string());
    assert_eq!(typed(cx), "orders", "the text box has the keyboard");
    cx.simulate_keystrokes("escape");
    assert!(
        app.read_with(cx, |app, _| is_open(app)),
        "Escape must not throw the text away"
    );
    assert_eq!(typed(cx), "orders");
    click_outside(cx);
    assert!(
        app.read_with(cx, |app, _| is_open(app)),
        "a click outside must not throw the text away"
    );
    assert_eq!(typed(cx), "orders");
}

#[gpui::test]
fn the_table_designer_keeps_a_typed_table_name(cx: &mut TestAppContext) {
    let (app, cx) = open_app_on(DatabaseType::SqlServer, cx);
    let show: Show = |app, window, cx| {
        app.handle_designers(&super::Designers, window, cx);
        let dialog = app.overlays.designer_dialog.as_ref().expect("opens");
        dialog.read(cx).table_name_input().clone()
    };
    let is_open = |app: &AppView| app.overlays.designer_dialog.is_some();
    closes_untouched(&app, show, is_open, cx);
    keeps_typed_text(&app, show, is_open, cx);
}

#[gpui::test]
fn the_query_builder_keeps_a_typed_expression(cx: &mut TestAppContext) {
    let (app, cx) = open_app_on(DatabaseType::SqlServer, cx);
    let show: Show = |app, window, cx| {
        app.handle_query_builder(&super::QueryBuilder, window, cx);
        let view = app.overlays.query_builder.as_ref().expect("opens");
        view.read(cx).custom_column_input().clone()
    };
    let is_open = |app: &AppView| app.overlays.query_builder.is_some();
    closes_untouched(&app, show, is_open, cx);
    keeps_typed_text(&app, show, is_open, cx);
}

/// The button that was clicked has the keyboard when the dialog goes away.
#[gpui::test]
fn the_close_button_gives_the_keyboard_back(cx: &mut TestAppContext) {
    let (app, cx) = open_app_on(DatabaseType::SqlServer, cx);
    let editor = app.read_with(cx, |app, _| app.tabs[app.active_tab].editor.clone());
    cx.update(|window, cx| window.focus(&editor.read(cx).focus_handle(cx), cx));
    cx.run_until_parked();
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.handle_query_builder(&super::QueryBuilder, window, cx);
        });
    });
    cx.run_until_parked();
    let input = app.read_with(cx, |app, cx| {
        let view = app.overlays.query_builder.as_ref().expect("opens");
        view.read(cx).custom_column_input().clone()
    });
    cx.update(|window, cx| input.update(cx, |input, cx| input.focus(window, cx)));
    cx.simulate_input("total");
    let card = cx
        .debug_bounds("dialog-card-query-builder")
        .expect("the card is painted");
    let close = gpui::point(card.right() - gpui::px(28.), card.top() + gpui::px(25.));
    cx.simulate_click(close, gpui::Modifiers::default());
    cx.run_until_parked();
    assert!(app.read_with(cx, |app, _| app.overlays.query_builder.is_none()));
    cx.update(|window, cx| {
        assert!(editor.read(cx).focus_handle(cx).is_focused(window));
    });
}

/// The second output opens in the same moment as the first one closes.
#[gpui::test]
fn a_waiting_tool_output_takes_the_keyboard_from_the_one_before(cx: &mut TestAppContext) {
    let (app, cx) = open_app_on(DatabaseType::SqlServer, cx);
    let editor = app.read_with(cx, |app, _| app.tabs[app.active_tab].editor.clone());
    cx.update(|window, cx| window.focus(&editor.read(cx).focus_handle(cx), cx));
    cx.run_until_parked();
    app.update(cx, |app, cx| {
        for title in ["first", "second"] {
            app.show_tool_output(title, "text".into(), false, cx);
        }
    });
    cx.run_until_parked();
    let has_keyboard = |cx: &mut VisualTestContext| {
        cx.update(|window, cx| editor.read(cx).focus_handle(cx).is_focused(window))
    };
    for _ in ["first", "second"] {
        assert!(app.read_with(cx, |app, _| app.overlays.tool_output_view.is_some()));
        assert!(!has_keyboard(cx), "the output has the keyboard");
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
    }
    assert!(app.read_with(cx, |app, _| app.overlays.tool_output_view.is_none()));
    assert!(has_keyboard(cx), "the editor has it again");
}

/// Design Query puts the table on the canvas, which is not the user's work
/// yet; a table they add themselves is.
#[gpui::test]
fn the_query_builder_counts_only_tables_the_user_added(cx: &mut TestAppContext) {
    let (app, cx) = open_app_on(DatabaseType::SqlServer, cx);
    let design = |cx: &mut VisualTestContext| {
        cx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.completion_catalog = Arc::new(CompletionCatalog {
                    objects: ["Orders", "Customers"]
                        .map(|name| CompletionObject::table("dbo", name, vec!["Id".into()]))
                        .to_vec(),
                    ..Default::default()
                });
                app.open_query_builder_with_table("dbo", "Orders", window, cx);
            });
        });
        cx.run_until_parked();
        let view = app
            .read_with(cx, |app, _| app.overlays.query_builder.clone())
            .expect("opens");
        view.read_with(cx, |view, _| assert_eq!(view.state.tables.len(), 1));
        view
    };
    let is_open =
        |cx: &VisualTestContext| app.read_with(cx, |app, _| app.overlays.query_builder.is_some());

    design(cx);
    cx.simulate_keystrokes("escape");
    assert!(!is_open(cx), "the table it opened with is no change");

    let view = design(cx);
    view.update(cx, |view, cx| view.add_table_named("dbo", "Customers", cx));
    cx.run_until_parked();
    cx.simulate_keystrokes("escape");
    assert!(is_open(cx), "the added table would be lost");
    view.read_with(cx, |view, _| assert_eq!(view.state.tables.len(), 2));
}

#[gpui::test]
fn the_new_database_dialog_keeps_a_typed_name(cx: &mut TestAppContext) {
    let (app, cx) = open_app_on(DatabaseType::Postgres, cx);
    let show: Show = |app, window, cx| {
        app.open_database_dialog(
            crate::database_dialog::DatabaseDialogMode::Create,
            None,
            None,
            window,
            cx,
        );
        let dialog = app.overlays.database_dialog.as_ref().expect("opens");
        dialog.read(cx).name_input().clone()
    };
    let is_open = |app: &AppView| app.overlays.database_dialog.is_some();
    closes_untouched(&app, show, is_open, cx);
    keeps_typed_text(&app, show, is_open, cx);
}

#[gpui::test]
fn the_schema_snapshot_dialog_keeps_a_typed_label(cx: &mut TestAppContext) {
    let (app, cx) = open_app_on(DatabaseType::SqlServer, cx);
    let show: Show = |app, window, cx| {
        app.handle_save_schema_snapshot(&super::SaveSchemaSnapshot, window, cx);
        let dialog = app.overlays.save_schema_snapshot_dialog.as_ref();
        dialog.expect("opens").read(cx).label_input().clone()
    };
    let is_open = |app: &AppView| app.overlays.save_schema_snapshot_dialog.is_some();
    closes_untouched(&app, show, is_open, cx);
    keeps_typed_text(&app, show, is_open, cx);
}

#[gpui::test]
fn the_run_sql_file_dialog_keeps_a_typed_path(cx: &mut TestAppContext) {
    let (app, cx) = open_app_on(DatabaseType::SqlServer, cx);
    let show: Show = |app, window, cx| {
        app.handle_run_sql_file(&super::RunSqlFile, window, cx);
        let dialog = app.overlays.run_sql_file_dialog.as_ref().expect("opens");
        dialog.read(cx).path_input().clone()
    };
    let is_open = |app: &AppView| app.overlays.run_sql_file_dialog.is_some();
    closes_untouched(&app, show, is_open, cx);
    keeps_typed_text(&app, show, is_open, cx);
}

/// The template editor has its own Escape (it leaves the editor first), so
/// it asks the same question separately.
#[gpui::test]
fn the_template_editor_keeps_a_typed_name(cx: &mut TestAppContext) {
    let (app, cx) = open_app_on(DatabaseType::SqlServer, cx);
    let show_editor: Show = |app, window, cx| {
        app.handle_template_explorer(&super::TemplateExplorer, window, cx);
        let dialog = app.overlays.template_explorer_dialog.clone();
        dialog
            .expect("opens")
            .update(cx, |dialog, cx| dialog.open_new_editor_for_test(window, cx))
    };
    let is_open = |app: &AppView| app.overlays.template_explorer_dialog.is_some();
    show(&app, show_editor, cx);
    assert!(app.read_with(cx, |app, _| is_open(app)));
    click_outside(cx);
    assert!(
        !app.read_with(cx, |app, _| is_open(app)),
        "a click outside closes an untouched editor"
    );
    keeps_typed_text(&app, show_editor, is_open, cx);
}

#[gpui::test]
fn escape_closes_only_an_open_dropdown_in_a_dialog(cx: &mut TestAppContext) {
    let (app, cx) = open_app_on(DatabaseType::Postgres, cx);
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.open_database_dialog(
                crate::database_dialog::DatabaseDialogMode::Create,
                None,
                None,
                window,
                cx,
            );
        });
    });
    cx.run_until_parked();
    let dialog = app
        .read_with(cx, |app, _| app.overlays.database_dialog.clone())
        .expect("opens");
    let select = dialog.read_with(cx, |dialog, _| dialog.encoding_select().clone());
    // An open dropdown hands out its list's focus handle instead.
    let trigger = select.read_with(cx, |select, cx| select.focus_handle(cx));
    let dropped_down =
        |cx: &VisualTestContext| select.read_with(cx, |s, cx| s.focus_handle(cx) != trigger);
    let is_open =
        |cx: &VisualTestContext| app.read_with(cx, |app, _| app.overlays.database_dialog.is_some());
    cx.update(|window, cx| window.focus(&trigger, cx));
    cx.run_until_parked();
    cx.simulate_keystrokes("down");
    assert!(dropped_down(cx), "Down opens the dropdown");

    cx.simulate_keystrokes("escape");
    assert!(!dropped_down(cx), "Escape closes the dropdown");
    assert!(is_open(cx), "and nothing else");

    cx.simulate_keystrokes("escape");
    assert!(!is_open(cx), "the next Escape closes the untouched dialog");
}
