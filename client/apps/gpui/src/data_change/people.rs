//! The People page: this person's key and the people they trust.

use gpui::{AnyElement, Context, IntoElement, ParentElement as _, SharedString, Styled as _, div};
use gpui_component::Disableable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::Input;
use sqlly_services::data_change::identity::fingerprint;

use super::render::{code, column, field, gap, line, problem, quiet, strong};
use super::{DataChangeView, text};
use crate::theme::Theme;

fn shown_fingerprint(key: &str) -> gpui::Div {
    quiet(crate::localization::format(
        "data_change.people.fingerprint",
        &[("fingerprint", &fingerprint(key))],
    ))
}

impl DataChangeView {
    pub(super) fn render_people(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut page = column();
        if let Some(error) = &self.crew_error {
            page = page.child(problem(text::one_line(&crate::localization::message(
                error,
            ))));
        }
        page.child(self.render_me(cx))
            .child(self.render_trusted(cx))
            .into_any_element()
    }

    fn render_me(&self, cx: &mut Context<Self>) -> AnyElement {
        let idle = self.busy.is_none();
        let part = column()
            .child(strong(crate::localization::text(
                "data_change.people.me_title",
            )))
            .child(field(
                crate::localization::text("data_change.people.my_name_label"),
                line()
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&self.my_name).disabled(!idle)),
                    )
                    .child(
                        Button::new("data-change-save-name")
                            .label(crate::localization::text("data_change.people.save_name"))
                            .disabled(!idle)
                            .on_click(cx.listener(|this, _, _, cx| this.save_my_name(cx))),
                    ),
            ));
        let Some(me) = self.crew.as_ref().and_then(|crew| crew.me.as_ref()) else {
            return part
                .child(quiet(crate::localization::text(
                    "data_change.people.no_key",
                )))
                .into_any_element();
        };
        let key = me.public_key();
        part.child(quiet(crate::localization::text(
            "data_change.people.my_key",
        )))
        .child(code(key.clone()))
        .child(shown_fingerprint(&key))
        .child(
            line().child(
                Button::new("data-change-copy-key")
                    .label(crate::localization::text("data_change.people.copy_key"))
                    .on_click(cx.listener(|this, _, _, cx| this.copy_my_key(cx))),
            ),
        )
        .into_any_element()
    }

    pub(crate) fn copy_my_key(&mut self, cx: &mut Context<Self>) {
        let Some(me) = self.crew.as_ref().and_then(|crew| crew.me.as_ref()) else {
            return;
        };
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(me.public_key()));
        self.tell(
            false,
            crate::localization::deferred_text("data_change.people.key_copied"),
            cx,
        );
    }

    fn render_trusted(&self, cx: &mut Context<Self>) -> AnyElement {
        let idle = self.busy.is_none();
        let people = self
            .crew
            .as_ref()
            .map(|crew| crew.people.people.as_slice())
            .unwrap_or_default();
        let mut part = column()
            .child(strong(crate::localization::text(
                "data_change.people.trusted_title",
            )))
            .child(quiet(crate::localization::text(
                "data_change.people.compare",
            )));
        if people.is_empty() {
            part = part.child(quiet(crate::localization::text(
                "data_change.people.nobody",
            )));
        }
        for (row, person) in people.iter().enumerate() {
            let key = person.key.clone();
            part = part.child(
                line()
                    .p(gap())
                    .border_1()
                    .border_color(Theme::border())
                    .child(
                        column()
                            .flex_1()
                            .child(text::one_line(&person.name))
                            .child(shown_fingerprint(&person.key)),
                    )
                    .child(
                        Button::new(SharedString::from(format!("data-change-remove-{row}")))
                            .label(crate::localization::text("data_change.people.remove"))
                            .danger()
                            .disabled(!idle)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.remove_person(key.clone(), cx)
                            })),
                    ),
            );
        }
        part.child(field(
            crate::localization::text("data_change.people.person_name_label"),
            Input::new(&self.person_name).disabled(!idle),
        ))
        .child(field(
            crate::localization::text("data_change.people.person_key_label"),
            Input::new(&self.person_key).disabled(!idle),
        ))
        .child(
            line().child(
                Button::new("data-change-add-person")
                    .label(crate::localization::text("data_change.people.add"))
                    .primary()
                    .disabled(!idle)
                    .on_click(cx.listener(|this, _, window, cx| this.add_person(window, cx))),
            ),
        )
        .into_any_element()
    }
}
