//! A shortcut that is held down runs once. After a release that was seen, the
//! next press counts at once.

use std::cell::Cell;
use std::rc::Rc;

use gpui::{KeyBinding, KeyDownEvent, KeyUpEvent, Keystroke};

use super::*;

/// The keys for the actions below, in their order.
const KEYS: [&str; 5] = ["f6", "f7", "ctrl-alt-3", "ctrl-alt-4", "ctrl-alt-5"];

/// Counts the keys whose action was taken, by whoever took it.
fn counts_actions(count: &Rc<Cell<i32>>, cx: &mut gpui::App) {
    let counted = count.clone();
    cx.observe_keystrokes(move |event, _, _| {
        if event.action.is_some() {
            counted.set(counted.get() + 1);
        }
    })
    .detach();
}

#[gpui::test]
fn a_held_shortcut_runs_once(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    let count = Rc::new(Cell::new(0));
    cx.update(|window, cx| {
        crate::held_key::install(cx);
        cx.bind_keys([
            KeyBinding::new(KEYS[0], ExecuteActiveQuery, None),
            KeyBinding::new(KEYS[1], EstimatedPlanViewer, None),
            KeyBinding::new(KEYS[2], ExecutionPlanViewer, None),
            KeyBinding::new(KEYS[3], crate::plsql_debugger::keys::RunToCursor, None),
            KeyBinding::new(KEYS[4], ZoomEditorIn, None),
        ]);
        counts_actions(&count, cx);
        // What the workbench does not take itself is taken here.
        macro_rules! takes {
            ($($action:ty),+) => {
                $(cx.on_action(|_: &$action, _| {});)+
            };
        }
        takes!(
            ExecuteActiveQuery,
            EstimatedPlanViewer,
            ExecutionPlanViewer,
            crate::plsql_debugger::keys::RunToCursor,
            ZoomEditorIn
        );
        app.update(cx, |app, cx| window.focus(&app.workbench_focus, cx));
    });
    cx.run_until_parked();
    for key in KEYS {
        let keystroke = Keystroke::parse(key).unwrap();
        let down = KeyDownEvent {
            keystroke: keystroke.clone(),
            is_held: false,
            prefer_character_input: false,
        };
        let repeats = key == KEYS[4];
        for (events, runs) in [(5, if repeats { 5 } else { 1 }), (1, 1), (1, 1)] {
            count.set(0);
            for _ in 0..events {
                cx.simulate_event(down.clone());
            }
            assert_eq!(count.get(), runs, "{key}, {events}");
            cx.simulate_event(KeyUpEvent {
                keystroke: keystroke.clone(),
            });
            cx.executor().advance_clock(Duration::from_millis(20));
        }
    }
}

/// The release goes to another window. The press right after coming back looks
/// like a repeat, and the person reads that it ran nothing.
#[gpui::test]
fn a_press_after_a_missed_release_is_said(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    let count = Rc::new(Cell::new(0));
    cx.update(|window, cx| {
        crate::held_key::install(cx);
        cx.bind_keys([KeyBinding::new("f6", ExecuteActiveQuery, None)]);
        counts_actions(&count, cx);
        cx.on_action(|_: &ExecuteActiveQuery, _| {});
        app.update(cx, |app, cx| window.focus(&app.workbench_focus, cx));
        window.activate_window();
    });
    cx.run_until_parked();
    let keystroke = Keystroke::parse("f6").unwrap();
    let down = KeyDownEvent {
        keystroke: keystroke.clone(),
        is_held: false,
        prefer_character_input: false,
    };
    let up = KeyUpEvent { keystroke };
    let says = crate::localization::text("shell.commands.shortcut_held");
    let press = |cx: &mut gpui::VisualTestContext| {
        app.update(cx, |app, _| app.status_message.clear());
        count.set(0);
        cx.simulate_event(down.clone());
        cx.run_until_parked();
        let status = app.read_with(cx, |app, _| app.status_message.to_string());
        (count.get(), status == says)
    };
    assert_eq!(press(cx), (1, false));
    cx.simulate_event(up.clone());
    cx.executor().advance_clock(Duration::from_millis(20));
    assert_eq!(press(cx), (1, false));
    assert_eq!(press(cx), (0, false), "held, and known to be");
    cx.simulate_event(up.clone());
    cx.executor().advance_clock(Duration::from_millis(20));

    assert_eq!(press(cx), (1, false));
    cx.deactivate_window();
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    assert_eq!(press(cx), (0, true));
    cx.simulate_event(up);
    cx.executor().advance_clock(Duration::from_millis(20));
    assert_eq!(press(cx), (1, false));
}
