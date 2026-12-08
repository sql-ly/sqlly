//! Hosts the "Choose Row Key Columns" dialog: opened when row editing, a
//! staged delete or Copy as SQL UPDATE hits a table without a primary key,
//! from the row editor's "Change…" link, and from the grid's Row ▸ Change
//! Row Key Columns… item.

use super::*;
use sqlly_core::ConnectionProfile;
use sqlly_services::row_editing::RowKeyChoice;

/// What to run again once the user has picked a key.
pub(super) type RowKeyRetry = Box<dyn FnOnce(&mut AppView, &mut Context<AppView>)>;

impl AppView {
    /// Opens the key picker for `choice`. On confirm the key is remembered
    /// for this connection and database and `retry` runs (with no `retry`,
    /// the status bar confirms the saved key). On cancel the `notice` (why
    /// the picker opened) goes to the status bar when an action was waiting
    /// on the key; a plain change (no `retry`) just closes.
    pub(super) fn ask_for_row_key(
        &mut self,
        profile: &ConnectionProfile,
        choice: RowKeyChoice,
        notice: String,
        retry: Option<RowKeyRetry>,
        cx: &mut Context<Self>,
    ) {
        if self.overlays.row_key_picker.is_some() {
            return;
        }
        let dialog =
            cx.new(|cx| crate::row_key_picker::RowKeyPicker::new(choice, notice.clone(), cx));
        let profile = profile.clone();
        let mut retry = retry;
        cx.subscribe(
            &dialog,
            move |this: &mut Self, _view, event: &crate::row_key_picker::RowKeyPickerEvent, cx| {
                this.overlays.row_key_picker = None;
                this.restore_editor_focus(cx);
                match event {
                    crate::row_key_picker::RowKeyPickerEvent::Confirmed(key) => {
                        if let Err(err) = crate::row_key_choices::remember(&profile, key.clone()) {
                            this.set_status(
                                StatusLevel::Error,
                                crate::localization::format(
                                    "results.row_key_picker.save_failed",
                                    &[("error", &err)],
                                ),
                            );
                        }
                        if let Some(retry) = retry.take() {
                            // Re-run after this event finishes so the retry
                            // sees the closed picker.
                            let weak = cx.weak_entity();
                            cx.defer(move |app| {
                                let _ = weak.update(app, |this, cx| retry(this, cx));
                            });
                        } else {
                            this.set_status(
                                StatusLevel::Info,
                                crate::localization::format(
                                    "results.row_key_picker.saved",
                                    &[("columns", &key.columns.join(", "))],
                                ),
                            );
                        }
                    }
                    crate::row_key_picker::RowKeyPickerEvent::Cancelled => {
                        if retry.is_some() {
                            this.set_status(StatusLevel::Info, notice.clone());
                        }
                    }
                }
                cx.notify();
            },
        )
        .detach();
        self.overlays.row_key_picker = Some(dialog);
        cx.notify();
    }

    /// Handles a not-editable open outcome that asks for a row key: opens the
    /// picker and returns `true`. Returns `false` for any other outcome.
    pub(super) fn ask_for_row_key_if_needed(
        &mut self,
        profile: &ConnectionProfile,
        outcome: &sqlly_services::row_editing::RowEditOpenOutcome,
        retry: RowKeyRetry,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some((choice, notice)) = crate::row_key_choices::key_request(outcome) else {
            return false;
        };
        self.ask_for_row_key(profile, choice, notice, Some(retry), cx);
        true
    }
}

/// The status-bar text for a refused open.
pub(super) fn not_editable_status(
    outcome: sqlly_services::row_editing::RowEditOpenOutcome,
) -> String {
    match outcome {
        sqlly_services::row_editing::RowEditOpenOutcome::NotEditable {
            reason, message, ..
        } => crate::localization::stored_message_or(message.as_ref(), reason),
        sqlly_services::row_editing::RowEditOpenOutcome::Editable(_) => String::new(),
    }
}
