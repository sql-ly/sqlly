//! Compare scope controls: mode, per-version row budget and filter predicate.

use super::scope_model::{
    CompareScope, CompareScopeDraft, CompareScopeKind, PartialReason, ScopeCostNote, ScopeError,
    scope_controls_open,
};
use super::*;

pub(super) struct ScopePanel {
    pub(super) draft: CompareScopeDraft,
    /// The scope the displayed comparison ran with.
    pub(super) applied: Option<CompareScope>,
    pub(super) error: Option<ScopeError>,
    /// The user's open/closed choice for the scope fields; `None` follows
    /// [`scope_controls_open`]'s default.
    open: Option<bool>,
    /// A hand-off changed the draft; the fields show it on the next render.
    pending_sync: bool,
    kind_select: Entity<SelectState<Vec<String>>>,
    budget_input: Entity<InputState>,
    filter_input: Entity<InputState>,
}

impl ScopePanel {
    pub(super) fn new(
        window: &mut Window,
        cx: &mut Context<LanceTimeMachineView>,
    ) -> (Self, Vec<Subscription>) {
        let draft = CompareScopeDraft::default();
        let kind_select = cx.new(|cx| {
            let labels = crate::localization::select_labels(window, cx, || {
                CompareScopeKind::ALL
                    .iter()
                    .map(|kind| crate::localization::text(kind.label_key()))
                    .collect()
            });
            SelectState::new(labels, Some(IndexPath::new(0)), window, cx)
        });
        let budget = draft.budget.clone();
        let budget_input = cx.new(|cx| {
            let mut state =
                InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                    window,
                    cx,
                    "lance.time_machine.scope_budget_placeholder",
                ));
            state.set_value(budget, window, cx);
            state
        });
        let filter_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.time_machine.scope_filter_placeholder",
            ))
        });
        let subscriptions = vec![
            cx.subscribe_in(
                &kind_select,
                window,
                |this, select, event: &SelectEvent<Vec<String>>, _window, cx| {
                    let SelectEvent::Confirm(Some(_)) = event else {
                        return;
                    };
                    let kind = select
                        .read(cx)
                        .selected_index(cx)
                        .and_then(|index| CompareScopeKind::from_index(index.row));
                    if let Some(kind) = kind
                        && kind != this.scope.draft.kind
                    {
                        this.scope.draft.kind = kind;
                        this.scope_changed(cx);
                    }
                },
            ),
            cx.subscribe_in(
                &budget_input,
                window,
                |this, input, event: &InputEvent, _window, cx| {
                    if matches!(event, InputEvent::Change) {
                        let value = input.read(cx).value().to_string();
                        if value != this.scope.draft.budget {
                            this.scope.draft.budget = value;
                            this.scope_changed(cx);
                        }
                    }
                },
            ),
            cx.subscribe_in(
                &filter_input,
                window,
                |this, input, event: &InputEvent, _window, cx| {
                    if matches!(event, InputEvent::Change) {
                        let value = input.read(cx).value().to_string();
                        if value != this.scope.draft.filter {
                            this.scope.draft.filter = value;
                            this.scope_changed(cx);
                        }
                    }
                },
            ),
        ];
        let panel = Self {
            draft,
            applied: None,
            error: None,
            open: None,
            pending_sync: false,
            kind_select,
            budget_input,
            filter_input,
        };
        (panel, subscriptions)
    }
}

impl LanceTimeMachineView {
    fn scope_changed(&mut self, cx: &mut Context<Self>) {
        self.scope.error = None;
        if self.compare_operation.is_active() {
            return;
        }
        self.invalidate_comparison();
        self.invalidate_restore(cx);
    }

    /// "Show history in Time Machine": scopes the next comparison to the
    /// rows matching `filter` (one record) and opens the scope fields so the
    /// predicate is in view. The comparison itself waits for Compare.
    pub fn filter_to_record(&mut self, filter: String, cx: &mut Context<Self>) {
        if self.restore_commit_operation.is_active() || self.compare_operation.is_active() {
            return;
        }
        self.tab = TimeMachineTab::Diff;
        self.scope.draft.kind = CompareScopeKind::Filtered;
        self.scope.draft.filter = filter;
        self.scope.open = Some(true);
        self.scope.pending_sync = true;
        self.scope_changed(cx);
        cx.notify();
    }

    /// The predicate the next comparison is scoped to, if it is filtered.
    pub fn record_filter(&self) -> Option<&str> {
        (self.scope.draft.kind == CompareScopeKind::Filtered)
            .then_some(self.scope.draft.filter.as_str())
    }

    /// Puts a handed-off draft into the scope fields.
    pub(super) fn sync_scope_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !std::mem::take(&mut self.scope.pending_sync) {
            return;
        }
        let kind = self.scope.draft.kind.index();
        let filter = self.scope.draft.filter.clone();
        self.scope.kind_select.update(cx, |select, cx| {
            select.set_selected_index(Some(IndexPath::new(kind)), window, cx);
        });
        self.scope
            .filter_input
            .update(cx, |input, cx| input.set_value(filter, window, cx));
    }

    pub(super) fn render_scope_controls(&self, cx: &mut Context<Self>) -> AnyElement {
        let open = scope_controls_open(
            self.scope.open,
            self.comparison.is_some(),
            self.scope.error.is_some(),
        );
        let toggle = disclosure_toggle(
            "lance-time-scope-toggle",
            "lance.time_machine.scope_toggle",
            open,
            cx.listener(move |this, _, _, cx| {
                this.scope.open = Some(!open);
                cx.notify();
            }),
        );
        if !open {
            // One line in the band: what the comparison on screen used.
            let summary = crate::localization::format(
                "lance.time_machine.scope_summary",
                &[
                    (
                        "scope",
                        crate::localization::text(self.scope.draft.kind.label_key()).to_string(),
                    ),
                    (
                        "row_budget",
                        // Grouped like every other count; a budget still
                        // being typed shows as typed.
                        self.scope
                            .draft
                            .budget
                            .trim()
                            .parse::<u64>()
                            .map(crate::localization::count)
                            .unwrap_or_else(|_| self.scope.draft.budget.trim().to_string()),
                    ),
                ],
            );
            return div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(Theme::scaled(8.0)))
                .child(toggle)
                .child(note(summary))
                .into_any_element();
        }
        let busy = self.restore_commit_operation.is_active() || self.compare_operation.is_active();
        let filtered = self.scope.draft.kind == CompareScopeKind::Filtered;
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(4.0)))
            .child(toggle)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_end()
                    .gap(px(Theme::scaled(8.0)))
                    .child(field(
                        "lance.time_machine.scope_label",
                        Select::new(&self.scope.kind_select)
                            .w(px(Theme::scaled(220.0)))
                            .disabled(busy)
                            .into_any_element(),
                    ))
                    .child(field(
                        "lance.time_machine.scope_budget_label",
                        div()
                            .w(px(Theme::scaled(140.0)))
                            .child(Input::new(&self.scope.budget_input).disabled(busy))
                            .into_any_element(),
                    ))
                    .when(filtered, |element| {
                        element.child(field(
                            "lance.time_machine.scope_filter_label",
                            div()
                                .w(px(Theme::scaled(320.0)))
                                .child(Input::new(&self.scope.filter_input).disabled(busy))
                                .into_any_element(),
                        ))
                    }),
            );
        if let Some(error) = &self.scope.error {
            body = body.child(warning_text(crate::localization::text(error.message_key())));
        } else if let Ok(scope) = self.scope.draft.validate() {
            body = body.child(scope_cost_element(scope.cost_note()));
        }
        body.into_any_element()
    }
}

fn scope_cost_element(note_kind: ScopeCostNote) -> AnyElement {
    match note_kind {
        ScopeCostNote::FullScan {
            row_budget,
            expensive,
        } => {
            let text = crate::localization::format(
                "lance.time_machine.scope_full_cost_note",
                &[("row_budget", &crate::localization::count(row_budget))],
            );
            if expensive {
                warning_text(text)
            } else {
                note(text)
            }
        }
        ScopeCostNote::Sample { row_budget } => warning_text(crate::localization::format(
            "lance.time_machine.scope_sample_note",
            &[("row_budget", &crate::localization::count(row_budget))],
        )),
        ScopeCostNote::Filtered { row_budget } => note(crate::localization::format(
            "lance.time_machine.scope_filtered_note",
            &[("row_budget", &crate::localization::count(row_budget))],
        )),
    }
}

/// The localized partial-coverage reason for a comparison's reason code.
pub(super) fn partial_reason_text(reason: &str) -> String {
    PartialReason::from_code(reason)
        .map(|reason| crate::localization::text(reason.message_key()))
        .unwrap_or_else(|| reason.to_owned())
}
