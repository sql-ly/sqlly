//! A data transfer in the task list, which holds back updates while it runs.

use gpui::TestAppContext;

use super::session_restore_tests::{SessionFileGuard, open_app};
use crate::background_tasks::{TaskState, reported_task};
use crate::tool_dialog::ToolDialogEvent;

/// The pane that started it need not be there any more, and a worker that
/// panicked says nothing.
#[gpui::test]
fn a_transfer_leaves_the_running_tasks_however_it_ends(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    for end in [Some(TaskState::Finished), Some(TaskState::Cancelled), None] {
        let (reporter, task) = reported_task(Default::default());
        let progress = task.progress.clone();
        app.update(cx, |app, cx| {
            assert!(!app.apply_tool_dialog_event(&ToolDialogEvent::TransferStarted(task), cx));
            assert_eq!(app.background_tasks.running_count(), 1);
            let id = app.background_tasks.tasks()[0].id;
            app.background_tasks.cancel(id);
        });
        assert!(progress.is_cancelled());
        match end.clone() {
            Some(state) => reporter.end(state),
            None => drop(reporter),
        }
        cx.run_until_parked();
        app.read_with(cx, |app, _| {
            assert_eq!(app.background_tasks.running_count(), 0, "{end:?}");
            let state = &app.background_tasks.tasks()[0].state;
            match &end {
                Some(end) => assert_eq!(state, end),
                None => assert!(matches!(state, TaskState::Failed(_)), "{state:?}"),
            }
        });
    }
}
