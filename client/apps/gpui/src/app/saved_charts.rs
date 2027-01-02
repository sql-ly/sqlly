//! Pinning a result to a board, and the menu command that opens the boards.

use super::*;

impl AppView {
    /// Tools ▸ Boards. Saved charts and the chart dashboard live there too.
    pub(super) fn handle_open_boards(
        &mut self,
        _action: &OpenBoards,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        #[cfg(target_arch = "wasm32")]
        self.boards_unavailable(cx);
        #[cfg(not(target_arch = "wasm32"))]
        self.open_workbench(crate::workbench::Surface::Boards, cx);
    }

    /// Boards are files on this computer, which a browser tab does not have.
    #[cfg(target_arch = "wasm32")]
    fn boards_unavailable(&mut self, cx: &mut Context<Self>) {
        self.set_status(
            StatusLevel::Info,
            crate::browser_preview::unavailable(&crate::localization::text(
                "workbench.boards.tab_title",
            )),
        );
        cx.notify();
    }

    /// Raised by a results view's "Pin to board…".
    pub(super) fn open_pin_dialog(
        &mut self,
        asked: &crate::results::PinRequest,
        cx: &mut Context<Self>,
    ) {
        #[cfg(target_arch = "wasm32")]
        {
            let _ = (&asked.profile, &asked.sql, asked.result_set_index);
            let _ = (&asked.columns, &asked.rows, asked.truncated, &asked.chart);
            self.boards_unavailable(cx);
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let Some(profile) = asked
                .profile
                .clone()
                .or_else(|| self.active_profile.clone())
            else {
                self.set_status(
                    StatusLevel::Info,
                    crate::localization::text("workbench.boards.connect_first"),
                );
                cx.notify();
                return;
            };
            // Which statement of a script made this result must be certain. A
            // text that cannot be pinned as it is opens for the person to
            // correct, and is checked when they press Pin.
            let sql = sqlly_services::boards::statement_of_result(
                &asked.sql,
                asked.result_set_index,
                profile.database_type,
            )
            .unwrap_or_else(|_| asked.sql.clone());
            let table = sqlly_services::tool_read::ToolTable {
                columns: asked.columns.clone(),
                rows: asked.rows.clone(),
                truncated: asked.truncated,
            };
            if let Err(why) = crate::saved_charts::move_old_charts() {
                self.set_status(StatusLevel::Error, why);
            }
            let chart = asked.chart.as_ref().map(crate::saved_charts::tile_view);
            let store = sqlly_services::boards::BoardStore::default_location();
            let dialog =
                cx.new(|_| crate::board_pin::PinDialog::pin(store, profile, sql, &table, chart));
            cx.subscribe(&dialog, Self::handle_pin_event).detach();
            self.overlays.pin_dialog = Some(dialog);
            cx.notify();
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn handle_pin_event(
        &mut self,
        _dialog: Entity<crate::board_pin::PinDialog>,
        event: &crate::board_pin::PinEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            crate::board_pin::PinEvent::Pinned { name, .. } => self.set_status(
                StatusLevel::Info,
                crate::localization::format("workbench.boards.pinned_status", &[("name", name)]),
            ),
            crate::board_pin::PinEvent::Closed => {
                self.overlays.pin_dialog = None;
                self.restore_editor_focus(cx);
            }
        }
        cx.notify();
    }
}
