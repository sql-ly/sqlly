//! Seeing a masked value: a reason first where the Production rules ask for
//! one, an entry on the audit trail, and the mask back after a while.
//!
//! The value stays hidden until its entry is on disk. The browser has no
//! audit trail; a reveal there lasts until the user masks again.

use super::*;

/// What the user asked to see.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Unmask {
    Cell {
        row: usize,
        col: usize,
    },
    Columns(Vec<usize>),
    /// Stop masking this column on its connection, for good.
    Never(String),
}

#[cfg(target_arch = "wasm32")]
#[derive(Default)]
pub(super) struct UnmaskState;

#[cfg(target_arch = "wasm32")]
impl UnmaskState {
    pub(super) fn forget(&mut self, _slot: usize) {}
}

#[cfg(target_arch = "wasm32")]
impl ResultsView {
    pub(crate) fn request_unmask(&mut self, slot: usize, what: Unmask, cx: &mut Context<Self>) {
        self.show_unmasked(slot, &what, cx);
    }

    pub(super) fn render_unmask_prompt(
        &mut self,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        None
    }
}

impl ResultsView {
    fn show_unmasked(&mut self, slot: usize, what: &Unmask, cx: &mut Context<Self>) {
        match what {
            Unmask::Cell { row, col } => self.reveal_cell(slot, *row, *col, cx),
            Unmask::Columns(cols) => {
                for col in cols {
                    self.reveal_column(slot, *col, cx);
                }
            }
            Unmask::Never(column) => self.request_masking_override(column.clone(), false, cx),
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) use native::UnmaskState;

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use super::*;
    use crate::localization;
    use sqlly_services::audit_trail::{self, AuditAction, AuditEntry, rules::Rules};

    /// Dropped with the results it belongs to, which ends its timers.
    #[derive(Default)]
    pub(in crate::results) struct UnmaskState {
        prompt: Option<Prompt>,
        shown: Vec<Shown>,
        last_id: u64,
    }

    impl UnmaskState {
        /// Nothing shown in `slot` comes back when another reveal ends.
        pub(in crate::results) fn forget(&mut self, slot: usize) {
            self.shown.retain(|shown| shown.slot != slot);
        }
    }

    struct Prompt {
        slot: usize,
        what: Unmask,
        input: Option<Entity<InputState>>,
        error: Option<String>,
        /// The entry being written; its end shows the value.
        saving: Option<gpui::Task<()>>,
        seconds: u32,
        _subscription: Option<gpui::Subscription>,
    }

    struct Shown {
        id: u64,
        slot: usize,
        what: Unmask,
        _timer: gpui::Task<()>,
    }

    impl ResultsView {
        /// Show a masked value, after its reason and its entry.
        pub(crate) fn request_unmask(&mut self, slot: usize, what: Unmask, cx: &mut Context<Self>) {
            if matches!(&what, Unmask::Columns(cols) if cols.is_empty()) {
                return;
            }
            if !audit_trail::is_on() {
                self.show_unmasked(slot, &what, cx);
                return;
            }
            let rules = Rules::load();
            self.unmask.prompt = Some(Prompt {
                slot,
                what,
                input: None,
                error: None,
                saving: None,
                seconds: rules.unmask_seconds,
                _subscription: None,
            });
            if !rules.needs_unmask_reason(self.comes_from_production()) {
                self.record_unmask(None, cx);
            }
            cx.notify();
        }

        /// A result whose connection is not known counts as production.
        fn comes_from_production(&self) -> bool {
            let store = crate::connection::ConnectionStore::global();
            let sources = self.result_connections();
            sources.is_empty()
                || sources.into_iter().any(|id| {
                    store
                        .get(id)
                        .is_none_or(|p| crate::app::production_rules::is_production(&p))
                })
        }

        fn confirm_unmask(&mut self, cx: &mut Context<Self>) {
            let Some(prompt) = &mut self.unmask.prompt else {
                return;
            };
            if prompt.saving.is_some() {
                return;
            }
            let reason = prompt
                .input
                .as_ref()
                .map(|input| input.read(cx).value().trim().to_string())
                .unwrap_or_default();
            if reason.is_empty() {
                prompt.error = Some(localization::text(
                    "workbench.audit_trail.unmask_reason_needed",
                ));
                cx.notify();
                return;
            }
            self.record_unmask(Some(reason), cx);
        }

        fn unmask_entry(&self, slot: usize, what: &Unmask, reason: Option<String>) -> AuditEntry {
            let name = |col: &usize| {
                self.result_sets
                    .get(slot)
                    .and_then(|rs| rs.columns.get(*col))
                    .map(|column| column.name.clone())
                    .unwrap_or_default()
            };
            let subject = match what {
                Unmask::Cell { row, col } => format!("column {}, row {}", name(col), row + 1),
                Unmask::Columns(cols) => {
                    let names: Vec<String> = cols.iter().map(name).collect();
                    format!("every row of {}", names.join(", "))
                }
                Unmask::Never(column) => {
                    format!("column {column} is no longer masked on this connection")
                }
            };
            let mut entry = AuditEntry::new(AuditAction::Unmask).subject(subject);
            let store = crate::connection::ConnectionStore::global();
            if let Some(profile) = self
                .result_connections()
                .first()
                .and_then(|id| store.get(*id))
                && let Some(sql) = &self.query_sql
            {
                entry = entry.sql(sql, profile.database_type);
            }
            entry.reason = reason;
            self.name_source(entry)
        }

        fn record_unmask(&mut self, reason: Option<String>, cx: &mut Context<Self>) {
            let Some(prompt) = &self.unmask.prompt else {
                return;
            };
            let entry = self.unmask_entry(prompt.slot, &prompt.what, reason);
            let write = cx
                .background_executor()
                .spawn(async move { audit_trail::record(entry) });
            let task = cx.spawn(async move |this, cx| {
                let written = write.await;
                let _ = this.update(cx, |this, cx| {
                    match written {
                        Ok(()) => this.unmask_recorded(cx),
                        Err(error) => {
                            if let Some(prompt) = &mut this.unmask.prompt {
                                prompt.saving = None;
                                prompt.error = Some(localization::format(
                                    "workbench.audit_trail.unmask_failed",
                                    &[("error", error)],
                                ));
                            }
                        }
                    }
                    cx.notify();
                });
            });
            if let Some(prompt) = &mut self.unmask.prompt {
                prompt.error = None;
                prompt.saving = Some(task);
            }
            cx.notify();
        }

        pub(in crate::results) fn unmask_recorded(&mut self, cx: &mut Context<Self>) {
            let Some(mut prompt) = self.unmask.prompt.take() else {
                return;
            };
            // This runs inside the task the prompt holds.
            if let Some(task) = prompt.saving.take() {
                task.detach();
            }
            let (slot, what) = (prompt.slot, prompt.what);
            self.show_unmasked(slot, &what, cx);
            if matches!(what, Unmask::Never(_)) {
                return;
            }
            self.unmask.last_id += 1;
            let id = self.unmask.last_id;
            let time = std::time::Duration::from_secs(u64::from(prompt.seconds));
            let timer = cx.background_executor().timer(time);
            let timer = cx.spawn(async move |this, cx| {
                timer.await;
                let _ = this.update(cx, |this, cx| this.end_unmask(id, cx));
            });
            self.unmask.shown.push(Shown {
                id,
                slot,
                what,
                _timer: timer,
            });
        }

        /// Mask again what `id` showed, and leave what others still show.
        pub(in crate::results) fn end_unmask(&mut self, id: u64, cx: &mut Context<Self>) {
            let Some(at) = self.unmask.shown.iter().position(|shown| shown.id == id) else {
                return;
            };
            let ended = self.unmask.shown.remove(at);
            // The timer that called this must run to its end.
            ended._timer.detach();
            self.mask_slot(ended.slot, cx);
            let still: Vec<Unmask> = self
                .unmask
                .shown
                .iter()
                .filter(|shown| shown.slot == ended.slot)
                .map(|shown| shown.what.clone())
                .collect();
            for what in still {
                self.show_unmasked(ended.slot, &what, cx);
            }
            cx.notify();
        }

        pub(in crate::results) fn render_unmask_prompt(
            &mut self,
            window: &mut Window,
            cx: &mut Context<Self>,
        ) -> Option<gpui::AnyElement> {
            let prompt = self.unmask.prompt.as_ref()?;
            // Without a reason to ask for, only a failure needs the dialog.
            if prompt.input.is_none() && prompt.saving.is_some() {
                return None;
            }
            if prompt.input.is_none() {
                let input = cx.new(|cx| {
                    InputState::new(window, cx).placeholder(localization::input_placeholder(
                        window,
                        cx,
                        "workbench.audit_trail.unmask_reason_placeholder",
                    ))
                });
                let subscription =
                    cx.subscribe(&input, |this: &mut Self, _, event: &InputEvent, cx| {
                        if let InputEvent::PressEnter { .. } = event {
                            this.confirm_unmask(cx);
                        }
                    });
                input.update(cx, |state, cx| state.focus(window, cx));
                if let Some(prompt) = &mut self.unmask.prompt {
                    prompt.input = Some(input);
                    prompt._subscription = Some(subscription);
                }
            }
            let prompt = self.unmask.prompt.as_ref()?;
            let input = prompt.input.clone()?;
            let saving = prompt.saving.is_some();
            let error = prompt.error.clone();
            let (title, confirm) = match &prompt.what {
                Unmask::Never(_) => (
                    localization::text("workbench.audit_trail.unmask_never_title"),
                    localization::text("workbench.audit_trail.unmask_never_confirm"),
                ),
                Unmask::Cell { .. } | Unmask::Columns(_) => (
                    localization::text("workbench.audit_trail.unmask_title"),
                    localization::text("workbench.audit_trail.unmask_confirm"),
                ),
            };
            let explanation = match &prompt.what {
                Unmask::Never(column) => localization::format(
                    "workbench.audit_trail.unmask_never_explanation",
                    &[("column", column)],
                ),
                Unmask::Cell { .. } | Unmask::Columns(_) => localization::format(
                    "workbench.audit_trail.unmask_explanation",
                    &[("seconds", prompt.seconds)],
                ),
            };
            let dialog = crate::dialog::Dialog::new("results-unmask", |this: &mut Self| {
                this.dialog_frames.get("results-unmask", || {
                    crate::dialog::DialogFrame::new_auto(Theme::scaled(420.0))
                })
            })
            .title(title)
            .on_close(|this, _window, cx| {
                this.unmask.prompt = None;
                cx.notify();
            })
            .child(
                div()
                    .text_size(px(Theme::font_size_ratio(0.82)))
                    .text_color(Theme::text_dim())
                    .child(explanation),
            )
            .child(Input::new(&input))
            .children_body(error.map(|error| {
                div()
                    .text_size(px(Theme::font_size_ratio(0.82)))
                    .text_color(Theme::error())
                    .child(error)
            }))
            .button(
                Button::new("results-unmask-confirm")
                    .primary()
                    .label(confirm)
                    .loading(saving)
                    .on_click(cx.listener(|this, _ev, _w, cx| this.confirm_unmask(cx))),
            )
            .build(self, window, cx);
            Some(crate::dialog::window_layer(dialog, window))
        }
    }
}
