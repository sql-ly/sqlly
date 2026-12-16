//! The references section: current branch and lineage, tags, branches,
//! read-only checkouts and safe experiments.

use crate::lance::view_support::DisabledEdge as _;
use crate::lance::view_support::{DisabledWhy as _, reason};
use gpui_component::IconName;
use gpui_component::menu::{DropdownMenu as _, PopupMenuItem};
use sqlly_lance::RefSelector;
use sqlly_lance::history::DatasetRefs;

use super::super::view_support::section_label;
use super::refs_model::{PendingDelete, RefKind};
use super::text_refs::{lineage_text, refs_gate_text, refs_notice_text};
use super::*;
use crate::lance::view_support::WholePointSize as _;

impl LanceTimeMachineView {
    pub(super) fn render_refs(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(7.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)))
            .child(
                div()
                    .text_size(px(Theme::font_size()))
                    .child(crate::localization::text("lance.time_machine.refs.title")),
            );
        if let Some(refs) = self.refs.model.refs() {
            body = body.child(Self::render_current(refs));
        }
        body = body
            .child(self.render_ref_actions(cx))
            .child(note_text("lance.time_machine.refs.experiment_note"));
        // Lance reports merge as unsupported; say so instead of offering it.
        if self.refs.model.merge_unavailable_reason().is_some() {
            body = body.child(warning_text(crate::localization::text(
                "lance.time_machine.refs.merge_unavailable",
            )));
        }
        if let Some(gate) = &self.refs.validation {
            body = body.child(warning_text(self.refs_gate_message(gate)));
        }
        for (error, operation) in [
            (&self.refs.load_error, "lance.time_machine.refs.load_failed"),
            (
                &self.refs.write_error,
                "lance.time_machine.refs.write_failed",
            ),
            (
                &self.refs.checkout_error,
                "lance.time_machine.refs.checkout_failed",
            ),
            (&self.refs.copy_error, "lance.time_machine.refs.copy_failed"),
        ] {
            if let Some(error) = error {
                body = body
                    .child(error_text(crate::localization::text(operation)))
                    .child(note(time_machine_error_message(error)));
            }
        }
        body = body.children(self.busy_note());
        if let Some(notice) = &self.refs.notice {
            body = body.child(
                div()
                    .text_color(Theme::success())
                    .child(refs_notice_text(notice)),
            );
        }
        if let Some(copy) = &self.refs.copy_receipt {
            body = body.child(div().text_color(Theme::success()).child(
                crate::localization::format(
                    "lance.time_machine.refs.copy_receipt",
                    &[
                        ("source_version", copy.source_version.to_string()),
                        ("path", copy.path.display().to_string()),
                        ("copy_table", copy.copy_table.clone()),
                        ("copy_version", copy.copy_version.to_string()),
                    ],
                ),
            ));
        }
        match self.refs.model.refs() {
            Some(refs) => {
                let refs = refs.clone();
                body = body
                    .child(self.render_tags(&refs, cx))
                    .child(self.render_branches(&refs, cx));
            }
            None if !self.refs.load_operation.is_active() && self.refs.load_error.is_none() => {
                body = body.child(empty_text("lance.time_machine.refs.not_loaded"));
            }
            None => {}
        }
        body.into_any_element()
    }

    fn busy_note(&self) -> Option<AnyElement> {
        let busy = [
            (&self.refs.load_operation, "lance.time_machine.refs.loading"),
            (
                &self.refs.write_operation,
                "lance.time_machine.refs.writing",
            ),
            (
                &self.refs.checkout_operation,
                "lance.time_machine.refs.checking_out",
            ),
            (&self.refs.copy_operation, "lance.time_machine.refs.copying"),
        ];
        busy.into_iter()
            .find(|(operation, _)| operation.is_active())
            .map(|(operation, key)| {
                note_text(if operation.phase() == OperationPhase::CancelRequested {
                    "lance.time_machine.refs.cancelling"
                } else {
                    key
                })
            })
    }

    fn render_current(refs: &DatasetRefs) -> AnyElement {
        let branch = refs.current.branch.clone().unwrap_or_else(|| {
            crate::localization::text("lance.time_machine.refs.current_main_branch")
        });
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(2.0)))
            .child(crate::localization::format(
                "lance.time_machine.refs.current",
                &[
                    ("branch", branch),
                    ("version", refs.current.head_version.to_string()),
                ],
            ))
            .child(note(if refs.current.lineage.is_empty() {
                crate::localization::text("lance.time_machine.refs.no_lineage")
            } else {
                crate::localization::format(
                    "lance.time_machine.refs.lineage",
                    &[("lineage", lineage_text(&refs.current.lineage))],
                )
            }))
            .into_any_element()
    }

    fn render_ref_actions(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let writing = self.refs.busy();
        let checking_out = self.refs.checkout_operation.is_active();
        // Normal height: these share the row with normal-size inputs.
        let row_button = |id: &'static str, key: &'static str, disabled: bool| {
            Button::new(id)
                .disabled_why(reason(disabled, "lance.disabled_reason.busy"))
                .label(crate::localization::text(key))
        };
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_end()
            .gap(px(Theme::scaled(8.0)))
            .child(field(
                "lance.time_machine.refs.version_label",
                Select::new(&self.refs.version_select)
                    .w(px(Theme::scaled(140.0)))
                    .into_any_element(),
            ))
            .child(beside_inputs(
                row_button(
                    "lance-refs-open-version",
                    "lance.time_machine.refs.open_version_button",
                    checking_out,
                )
                .on_click(cx.listener(|this, _, _, cx| this.checkout_selected_version(cx))),
            ))
            .child(field(
                "lance.time_machine.refs.tag_name_label",
                Input::new(&self.refs.tag_name_input)
                    .w(px(Theme::scaled(160.0)))
                    .into_any_element(),
            ))
            .child(beside_inputs(
                row_button(
                    "lance-refs-create-tag",
                    "lance.time_machine.refs.create_tag_button",
                    writing,
                )
                .on_click(cx.listener(|this, _, _, cx| this.create_tag(cx))),
            ))
            .child(field(
                "lance.time_machine.refs.branch_name_label",
                Input::new(&self.refs.branch_name_input)
                    .w(px(Theme::scaled(160.0)))
                    .into_any_element(),
            ))
            .child(beside_inputs(
                row_button(
                    "lance-refs-create-branch",
                    "lance.time_machine.refs.create_branch_button",
                    writing,
                )
                .on_click(cx.listener(|this, _, _, cx| this.create_branch(None, cx))),
            ))
            .child(beside_inputs(
                row_button(
                    "lance-refs-copy",
                    "lance.time_machine.refs.copy_button",
                    writing,
                )
                .on_click(cx.listener(|this, _, _, cx| this.choose_copy_destination(cx))),
            ))
            .child(beside_inputs(
                row_button(
                    "lance-refs-reload",
                    "lance.time_machine.refs.reload_button",
                    self.refs.load_operation.is_active(),
                )
                .on_click(cx.listener(|this, _, _, cx| this.load_refs(cx))),
            ))
            .into_any_element()
    }

    fn render_tags(&self, refs: &DatasetRefs, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.refs.busy();
        let mut list = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(3.0)))
            .child(section_label("lance.time_machine.refs.tags_label"));
        if refs.tags.is_empty() {
            return list
                .child(note_text("lance.time_machine.refs.no_tags"))
                .into_any_element();
        }
        let pending = self.refs.model.pending_delete().cloned();
        for (index, tag) in refs.tags.iter().enumerate() {
            let label = match &tag.branch {
                None => crate::localization::format(
                    "lance.time_machine.refs.tag_row",
                    &[
                        ("name", tag.name.clone()),
                        ("version", tag.version.to_string()),
                    ],
                ),
                Some(branch) => crate::localization::format(
                    "lance.time_machine.refs.tag_row_branch",
                    &[
                        ("name", tag.name.clone()),
                        ("version", tag.version.to_string()),
                        ("branch", branch.clone()),
                    ],
                ),
            };
            let open = tag.name.clone();
            let branch_from = tag.name.clone();
            let delete = tag.name.clone();
            list = list.child(
                ref_row(label)
                    .child(
                        Button::new(("lance-refs-open-tag", index))
                            .small_whole()
                            .disabled_why(reason(
                                self.refs.checkout_operation.is_active(),
                                "lance.disabled_reason.busy",
                            ))
                            .label(crate::localization::text(
                                "lance.time_machine.refs.open_tag_button",
                            ))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.checkout(RefSelector::Tag(open.clone()), cx)
                            })),
                    )
                    .child(
                        Button::new(("lance-refs-branch-from-tag", index))
                            .small_whole()
                            .disabled_why(reason(busy, "lance.disabled_reason.busy"))
                            .label(crate::localization::text(
                                "lance.time_machine.refs.branch_from_tag_button",
                            ))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.create_branch(Some(branch_from.clone()), cx)
                            })),
                    )
                    .child(self.ref_overflow_menu(
                        ("lance-refs-tag-more", index),
                        RefKind::Tag,
                        delete,
                        busy,
                        cx,
                    )),
            );
            list = list.children(
                pending
                    .as_ref()
                    .filter(|pending| pending.kind == RefKind::Tag && pending.name == tag.name)
                    .map(|pending| self.render_delete_confirmation(pending, cx)),
            );
        }
        list.into_any_element()
    }

    fn render_branches(&self, refs: &DatasetRefs, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.refs.busy();
        let mut list = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(3.0)))
            .child(section_label("lance.time_machine.refs.branches_label"));
        if refs.branches.is_empty() {
            return list
                .child(note_text("lance.time_machine.refs.no_branches"))
                .into_any_element();
        }
        let pending = self.refs.model.pending_delete().cloned();
        for (index, branch) in refs.branches.iter().enumerate() {
            let parent = branch.parent_branch.clone().unwrap_or_else(|| {
                crate::localization::text("lance.time_machine.refs.parent_main_branch")
            });
            let label = crate::localization::format(
                "lance.time_machine.refs.branch_row",
                &[
                    ("name", branch.name.clone()),
                    ("parent", parent),
                    ("version", branch.parent_version.to_string()),
                ],
            );
            let open = branch.name.clone();
            let delete = branch.name.clone();
            list = list.child(
                ref_row(label)
                    .child(
                        Button::new(("lance-refs-open-branch", index))
                            .small_whole()
                            .disabled_why(reason(
                                self.refs.checkout_operation.is_active(),
                                "lance.disabled_reason.busy",
                            ))
                            .label(crate::localization::text(
                                "lance.time_machine.refs.open_branch_button",
                            ))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.checkout(RefSelector::Branch(open.clone()), cx)
                            })),
                    )
                    .child(self.ref_overflow_menu(
                        ("lance-refs-branch-more", index),
                        RefKind::Branch,
                        delete,
                        busy,
                        cx,
                    )),
            );
            list = list.children(
                pending
                    .as_ref()
                    .filter(|pending| {
                        pending.kind == RefKind::Branch && pending.name == branch.name
                    })
                    .map(|pending| self.render_delete_confirmation(pending, cx)),
            );
        }
        list.into_any_element()
    }

    /// The "more" menu at the end of a tag or branch row. Delete lives here
    /// rather than beside Open, so the destructive action is one deliberate
    /// step away. Outlined like Open beside it: a ghost icon button read as
    /// a stray "···" glyph rather than something to click.
    fn ref_overflow_menu(
        &self,
        id: (&'static str, usize),
        kind: RefKind,
        name: String,
        busy: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let view = cx.entity().downgrade();
        let label_key = match kind {
            RefKind::Tag => "lance.time_machine.refs.delete_tag_button",
            RefKind::Branch => "lance.time_machine.refs.delete_branch_button",
        };
        Button::new(id)
            .small_icon_whole()
            .icon(IconName::Ellipsis)
            .disabled_edged(busy)
            .tooltip(crate::localization::format(
                "lance.time_machine.refs.more_actions_tooltip",
                &[("name", name.as_str())],
            ))
            .dropdown_menu(move |menu, _, _| {
                let view = view.clone();
                let name = name.clone();
                menu.item(
                    PopupMenuItem::new(crate::localization::text(label_key)).on_click(
                        move |_, _, app| {
                            let _ = view.update(app, |this, cx| {
                                this.request_delete(kind, &name, cx);
                            });
                        },
                    ),
                )
            })
            .into_any_element()
    }

    fn render_delete_confirmation(
        &self,
        pending: &PendingDelete,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (prompt_key, effect_key) = match pending.kind {
            RefKind::Tag => (
                "lance.time_machine.refs.delete_tag_prompt",
                "lance.time_machine.refs.delete_tag_effect",
            ),
            RefKind::Branch => (
                "lance.time_machine.refs.delete_branch_prompt",
                "lance.time_machine.refs.delete_branch_effect",
            ),
        };
        let busy = self.refs.write_operation.is_active();
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(4.0)))
            .p(px(Theme::scaled(8.0)))
            .border_1()
            .border_color(Theme::warning())
            .rounded(px(Theme::scaled(4.0)))
            .child(warning_text(crate::localization::format(
                prompt_key,
                &[("name", pending.name.as_str())],
            )))
            .child(note_text(effect_key))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(Theme::scaled(8.0)))
                    .child(
                        Input::new(&self.refs.delete_input)
                            .w(px(Theme::scaled(200.0)))
                            .disabled(busy),
                    )
                    .child(danger_style(
                        Button::new("lance-refs-confirm-delete")
                            .label(crate::localization::text(
                                "lance.time_machine.refs.confirm_delete_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.confirm_delete(cx))),
                        !busy && self.refs.model.delete_confirmation() == pending.name,
                    ))
                    .child(
                        Button::new("lance-refs-cancel-delete")
                            .disabled_why(reason(busy, "lance.disabled_reason.busy"))
                            .label(crate::localization::text(
                                "lance.time_machine.refs.cancel_delete_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.cancel_delete(cx))),
                    ),
            )
            .into_any_element()
    }
}

fn ref_row(label: String) -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(Theme::scaled(6.0)))
        // A fixed label column keeps tag and branch actions lined up; long
        // labels wrap inside it.
        .child(div().flex_none().w(px(Theme::scaled(320.0))).child(label))
}

impl LanceTimeMachineView {
    /// [`refs_gate_text`], except that a cloud connection's read-only gate
    /// says it stays read-only instead of pointing at a setting.
    pub(super) fn refs_gate_message(&self, gate: &super::refs_model::RefsGate) -> String {
        let cloud = match gate {
            super::refs_model::RefsGate::Permission(gate) => {
                crate::lance::view_support::cloud_gate_text(*gate, self.profile.is_lance_remote())
            }
            _ => None,
        };
        cloud.unwrap_or_else(|| refs_gate_text(gate))
    }
}
