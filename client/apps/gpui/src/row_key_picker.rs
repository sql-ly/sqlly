//! "Choose Row Key Columns" dialog: asks which columns identify a row of a
//! table that has no primary key, for row editing, staged deletes and Copy
//! as SQL UPDATE.

use gpui::{
    EventEmitter, FocusHandle, Focusable, InteractiveElement as _, IntoElement, ParentElement,
    Render, Styled, Window, div, px,
};
use gpui_component::Disableable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use sqlly_services::row_editing::{ChosenRowKey, RowKeyChoice};

use crate::dialog::{Dialog, DialogFrame};
use crate::theme::Theme;

/// The picker's state: the offered columns and which are ticked.
#[derive(Debug, Clone, PartialEq)]
pub struct RowKeyPickerModel {
    pub choice: RowKeyChoice,
    pub ticked: Vec<bool>,
}

impl RowKeyPickerModel {
    /// Starts with the previous choice ticked, else the table's first unique
    /// index (see [`RowKeyChoice::preselected`]).
    pub fn new(choice: RowKeyChoice) -> Self {
        let preselected = choice.preselected();
        let ticked = choice
            .columns
            .iter()
            .map(|column| preselected.contains(&column.name))
            .collect();
        Self { choice, ticked }
    }

    pub fn toggle(&mut self, index: usize) {
        if let Some(ticked) = self.ticked.get_mut(index) {
            *ticked = !*ticked;
        }
    }

    /// Ticked columns in the table's column order.
    pub fn selected(&self) -> Vec<String> {
        self.choice
            .columns
            .iter()
            .zip(&self.ticked)
            .filter(|(_, ticked)| **ticked)
            .map(|(column, _)| column.name.clone())
            .collect()
    }

    pub fn can_confirm(&self) -> bool {
        self.ticked.iter().any(|ticked| *ticked)
    }

    /// The key to remember, or `None` while nothing is ticked.
    pub fn chosen_key(&self) -> Option<ChosenRowKey> {
        self.can_confirm().then(|| ChosenRowKey {
            target: self.choice.target.clone(),
            columns: self.selected(),
        })
    }

    /// Whether the pre-ticked columns came from a unique index rather than an
    /// earlier choice.
    pub fn ticked_from_unique_index(&self) -> bool {
        self.choice.previous.is_empty() && !self.choice.suggested.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowKeyPickerEvent {
    Confirmed(ChosenRowKey),
    Cancelled,
}

impl EventEmitter<RowKeyPickerEvent> for RowKeyPicker {}

pub struct RowKeyPicker {
    model: RowKeyPickerModel,
    /// Why the picker opened (no primary key, or the last choice was
    /// rejected), already localized.
    notice: String,
    focus_handle: FocusHandle,
    focus_requested: bool,
    frame: DialogFrame,
}

impl Focusable for RowKeyPicker {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl RowKeyPicker {
    pub fn new(choice: RowKeyChoice, notice: String, cx: &mut gpui::Context<Self>) -> Self {
        Self {
            model: RowKeyPickerModel::new(choice),
            notice,
            focus_handle: cx.focus_handle(),
            focus_requested: false,
            frame: DialogFrame::new_auto(Theme::scaled(520.0)),
        }
    }

    fn confirm(&mut self, cx: &mut gpui::Context<Self>) {
        if let Some(key) = self.model.chosen_key() {
            cx.emit(RowKeyPickerEvent::Confirmed(key));
        }
    }
}

impl Render for RowKeyPicker {
    fn render(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
        if !self.focus_requested {
            self.focus_requested = true;
            window.focus(&self.focus_handle, cx);
        }
        let s = Theme::scaled;
        let small = px(Theme::font_size_ratio(0.87));
        let table = format!(
            "{}.{}",
            self.model.choice.target.schema, self.model.choice.target.table
        );

        let mut list = div().flex().flex_col().gap(px(s(6.0))).py(px(s(4.0)));
        for (index, column) in self.model.choice.columns.iter().enumerate() {
            let detail = if column.nullable {
                crate::localization::format(
                    "results.row_key_picker.column_detail_nullable",
                    &[("type", &column.data_type)],
                )
            } else {
                column.data_type.clone()
            };
            list = list.child(
                div()
                    .id(("row-key-column-row", index))
                    .flex()
                    .items_center()
                    .gap(px(s(8.0)))
                    .child(
                        Checkbox::new(("row-key-column", index))
                            .label(column.name.clone())
                            .checked(self.model.ticked[index])
                            .tab_stop(true)
                            .on_click(cx.listener(move |this, _checked, _window, cx| {
                                this.model.toggle(index);
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .text_size(small)
                            .text_color(Theme::text_dim())
                            .child(detail),
                    ),
            );
        }

        let mut dialog = Dialog::new("row-key-picker", |this: &mut Self| &mut this.frame)
            .title(crate::localization::text("results.row_key_picker.title"))
            .use_default_close(false)
            .on_close(|_this, _window, cx| cx.emit(RowKeyPickerEvent::Cancelled))
            .track_focus(&self.focus_handle.clone())
            .child(
                div()
                    .text_size(px(Theme::font_size()))
                    .text_color(Theme::text())
                    .child(self.notice.clone()),
            )
            .child(
                div()
                    .text_size(px(Theme::font_size()))
                    .text_color(Theme::text())
                    .child(crate::localization::format(
                        "results.row_key_picker.instructions",
                        &[("table", &table)],
                    )),
            )
            .child(
                div()
                    .p(px(s(8.0)))
                    .rounded(px(s(6.0)))
                    .border_1()
                    .border_color(Theme::warning())
                    .text_size(small)
                    .text_color(Theme::text())
                    .child(crate::localization::text("results.row_key_picker.warning")),
            );
        if self.model.ticked_from_unique_index() {
            dialog = dialog.child(div().text_size(small).text_color(Theme::text_dim()).child(
                crate::localization::text("results.row_key_picker.from_unique_index"),
            ));
        }
        dialog
            .child(list)
            .child(div().text_size(small).text_color(Theme::text_dim()).child(
                crate::localization::text("results.row_key_picker.remembered"),
            ))
            .button(
                Button::new("row-key-cancel")
                    .label(crate::localization::text("results.row_key_picker.cancel"))
                    .on_click(cx.listener(|_this, _, _window, cx| {
                        cx.emit(RowKeyPickerEvent::Cancelled);
                    })),
            )
            .button(
                Button::new("row-key-confirm")
                    .primary()
                    .label(crate::localization::text("results.row_key_picker.confirm"))
                    .disabled(!self.model.can_confirm())
                    .on_click(cx.listener(|this, _, _window, cx| this.confirm(cx))),
            )
            .build(self, window, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_services::row_editing::{RowKeyChoiceColumn, TableTarget};

    fn choice(suggested: &[&str], previous: &[&str]) -> RowKeyChoice {
        RowKeyChoice {
            target: TableTarget {
                schema: "dbo".into(),
                table: "tag".into(),
            },
            columns: ["grp", "code", "label"]
                .iter()
                .map(|name| RowKeyChoiceColumn {
                    name: name.to_string(),
                    data_type: "nvarchar".into(),
                    nullable: false,
                })
                .collect(),
            suggested: suggested.iter().map(|s| s.to_string()).collect(),
            previous: previous.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn opens_with_the_unique_index_ticked() {
        let model = RowKeyPickerModel::new(choice(&["code", "grp"], &[]));
        assert_eq!(model.ticked, vec![true, true, false]);
        assert!(model.ticked_from_unique_index());
        // Selected columns come back in table order.
        assert_eq!(
            model.selected(),
            vec!["grp".to_string(), "code".to_string()]
        );
    }

    #[test]
    fn opens_with_the_previous_choice_ticked_when_there_is_one() {
        let model = RowKeyPickerModel::new(choice(&["code"], &["label"]));
        assert_eq!(model.ticked, vec![false, false, true]);
        assert!(!model.ticked_from_unique_index());
    }

    #[test]
    fn nothing_ticked_cannot_confirm() {
        let mut model = RowKeyPickerModel::new(choice(&[], &[]));
        assert!(!model.can_confirm());
        assert_eq!(model.chosen_key(), None);
        model.toggle(2);
        model.toggle(99); // out of range is ignored
        let key = model.chosen_key().expect("one column ticked");
        assert_eq!(key.columns, vec!["label".to_string()]);
        assert_eq!(key.target.table, "tag");
        model.toggle(2);
        assert!(!model.can_confirm());
    }
}
