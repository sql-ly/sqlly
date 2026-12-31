//! Navigation, rename and code actions on Kusto tabs: the editor side of
//! `sqlly_intel::kql`'s symbols and actions. Everything here answers a click
//! or a command; nothing runs while you type.

use gpui::prelude::*;
use gpui::{Context, Entity, Focusable as _, KeyDownEvent, Window, div, px};
use gpui_component::Sizable;
use gpui_component::input::{Input, InputEvent, InputState};
use sqlly_intel::kql::{self, KqlCodeActionKind, KqlDefinition, KqlReferences, RenameRefusal};

use super::dialogs::{ContextCommand, EditorContextAction, StandardContextItem};
use super::{SqlEditor, SqlEditorEvent};
use crate::app::StatusLevel;
use crate::theme::Theme;

/// References listed in the popup; the title of the last entry says how many
/// more there are.
const MAX_LISTED_REFERENCES: usize = 40;

/// Characters of a reference's line shown in the popup.
const MAX_LINE_CHARS: usize = 80;

/// The Rename bar: the name at `offset` as it was when the bar opened.
pub(super) struct KqlRenameBar {
    input: Entity<InputState>,
    offset: usize,
    /// The bar closes itself when the text changes under it.
    revision: u64,
    label: String,
    _subscription: gpui::Subscription,
}

impl SqlEditor {
    fn kql_status(&self, level: StatusLevel, message: String, cx: &mut Context<Self>) {
        cx.emit(SqlEditorEvent::Status { level, message });
    }

    /// Moves to the definition of the name at `offset` when this document
    /// holds it. `false` leaves it to the app, which knows the explorer.
    pub(super) fn kql_go_to_local_definition(
        &mut self,
        offset: usize,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.database_type.is_kql() {
            return false;
        }
        match kql::definition_at(&self.content, offset, &self.kql.schema) {
            Some(KqlDefinition::Document { start, .. }) => {
                self.go_to_offset(start, cx);
                true
            }
            _ => false,
        }
    }

    /// The context menu's Kusto entries, after the ones every tab has first.
    pub(super) fn with_kql_items(
        &self,
        mut items: Vec<StandardContextItem>,
    ) -> Vec<StandardContextItem> {
        if !self.database_type.is_kql() {
            return items;
        }
        let symbol = kql::symbol_at(&self.content, self.cursor, &self.kql.schema);
        if let Some(StandardContextItem::Command { enabled, .. }) = items.first_mut() {
            *enabled = symbol.is_some();
        }
        let command = |label: &'static str, run: ContextCommand| StandardContextItem::Command {
            label,
            enabled: symbol.is_some(),
            action: None,
            run,
        };
        let at = items.len().min(1);
        items.splice(
            at..at,
            [
                command("Find All References", |_e, w, cx| {
                    // The menu that ran this closes first.
                    let editor = cx.entity().downgrade();
                    w.on_next_frame(move |window, cx| {
                        editor
                            .update(cx, |e, cx| e.open_kql_references(window, cx))
                            .ok();
                    });
                }),
                command("Rename Symbol…", |_e, w, cx| {
                    let editor = cx.entity().downgrade();
                    w.on_next_frame(move |window, cx| {
                        editor
                            .update(cx, |e, cx| e.open_kql_rename(window, cx))
                            .ok();
                    });
                }),
            ],
        );
        items
    }

    /// Lists every use of the name at the caret; picking one goes there.
    pub(super) fn open_kql_references(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let found = kql::references_at(&self.content, self.cursor, &self.kql.schema);
        let (Some(found), Some(position)) = (found, self.cursor_menu_position()) else {
            self.kql_status(StatusLevel::Info, nothing_here(), cx);
            return;
        };
        self.kql_status(StatusLevel::Info, reference_count(&found), cx);
        let actions = reference_actions(&found);
        self.open_context_menu(position, actions, false, window, cx);
    }

    /// Opens the Rename bar for the name at the caret.
    pub(super) fn open_kql_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(symbol) = kql::symbol_at(&self.content, self.cursor, &self.kql.schema) else {
            self.kql_status(StatusLevel::Info, nothing_here(), cx);
            return;
        };
        let input = cx.new(|cx| InputState::new(window, cx));
        let subscription = cx.subscribe(&input, |this, state, event: &InputEvent, cx| {
            if let InputEvent::PressEnter { .. } = event {
                let name = state.read(cx).value().to_string();
                this.apply_kql_rename(&name, cx);
            }
        });
        // A name the cluster defines is only pointed somewhere else here.
        let label = if symbol.defined_here {
            crate::localization::format("kql_editor.rename.label", &[("name", &symbol.name)])
        } else {
            crate::localization::format("kql_editor.rename.label_stored", &[("name", &symbol.name)])
        };
        input.update(cx, |state, cx| {
            state.set_value(symbol.name.clone(), window, cx)
        });
        input.focus_handle(cx).focus(window, cx);
        self.kql.rename = Some(KqlRenameBar {
            input,
            offset: symbol.start,
            revision: self.content_revision,
            label,
            _subscription: subscription,
        });
        cx.notify();
    }

    /// Closes the Rename bar; `false` when none was open.
    pub(super) fn close_kql_rename(&mut self, cx: &mut Context<Self>) -> bool {
        let open = self.kql.rename.take().is_some();
        if open {
            self.request_focus(cx);
            cx.notify();
        }
        open
    }

    fn apply_kql_rename(&mut self, name: &str, cx: &mut Context<Self>) {
        let Some((offset, revision)) = self.kql.rename.as_ref().map(|b| (b.offset, b.revision))
        else {
            return;
        };
        if revision != self.content_revision {
            self.close_kql_rename(cx);
            return;
        }
        match kql::rename_edits(&self.content, offset, name, &self.kql.schema) {
            Ok(edits) => {
                self.close_kql_rename(cx);
                let count = edits.len();
                if count == 0 {
                    return;
                }
                if let Some((text, caret)) =
                    crate::kql_productivity::apply_edits(&self.content, &edits)
                {
                    self.cursor = caret;
                    self.replace_text_with_history(text, cx);
                    let message = if count == 1 {
                        crate::localization::text("kql_editor.rename.done_one")
                    } else {
                        crate::localization::format(
                            "kql_editor.rename.done_many",
                            &[("count", &crate::localization::count(count))],
                        )
                    };
                    self.kql_status(StatusLevel::Success, message, cx);
                }
            }
            // The bar stays open, so the name can be corrected.
            Err(refusal) => {
                let message = match refusal {
                    RenameRefusal::NoSymbol => nothing_here(),
                    RenameRefusal::InvalidName => {
                        crate::localization::text("kql_editor.rename.invalid_name")
                    }
                    RenameRefusal::Taken => crate::localization::format(
                        "kql_editor.rename.taken",
                        &[("name", &name.trim())],
                    ),
                    RenameRefusal::Unsafe => {
                        crate::localization::text("kql_editor.rename.unsafe_here")
                    }
                };
                self.kql_status(StatusLevel::Error, message, cx);
            }
        }
    }

    /// The Rename bar, in the Go to Line bar's place.
    pub(super) fn kql_rename_overlay(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let bar = self
            .kql
            .rename
            .as_ref()
            .filter(|bar| bar.revision == self.content_revision)?;
        let s = Theme::scaled;
        Some(
            div()
                .id("kql-rename-bar")
                .absolute()
                .top(px(s(6.0)))
                .right(px(s(24.0)))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(s(6.0)))
                .p(px(s(6.0)))
                .rounded_md()
                .border_1()
                .border_color(Theme::border())
                .bg(Theme::popup_bg())
                .occlude()
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _window, cx| {
                    if event.keystroke.key.as_str() == "escape" {
                        this.close_kql_rename(cx);
                        cx.stop_propagation();
                    }
                }))
                .child(
                    div()
                        .text_size(px(Theme::font_size_ratio(0.85)))
                        .text_color(Theme::text_dim())
                        .child(bar.label.clone()),
                )
                .child(div().w(px(s(200.0))).child(Input::new(&bar.input).small()))
                .into_any_element(),
        )
    }

    /// The fixes of the lint findings at `offset`, and extracting the
    /// literal there into a `let`.
    pub(super) fn kql_code_actions(&self, offset: usize) -> Vec<EditorContextAction> {
        if !self.database_type.is_kql() {
            return Vec::new();
        }
        let fresh;
        let findings = if self.kql.lints.0 == self.content_revision {
            &self.kql.lints.1
        } else {
            fresh = kql::diagnostics(&self.content, &self.kql.schema);
            &fresh
        };
        // The failed run's own fixes are listed already.
        let from_run = self.kql_error_fix_actions(offset);
        kql::code_actions(&self.content, offset, &self.kql.schema, findings)
            .into_iter()
            .filter_map(|action| {
                let (sql, cursor) =
                    crate::kql_productivity::apply_edits(&self.content, &action.fix.edits)?;
                if from_run.iter().any(
                    |a| matches!(a, EditorContextAction::KqlErrorFix { sql: s, .. } if *s == sql),
                ) {
                    return None;
                }
                let label = match action.kind {
                    KqlCodeActionKind::ExtractLet => crate::localization::format(
                        "kql_editor.action.extract_let",
                        &[("name", &action.fix.title)],
                    ),
                    KqlCodeActionKind::Fix if action.fix.changes_semantics => {
                        crate::localization::format(
                            "editor.kql.fix_changes_results",
                            &[("title", &action.fix.title)],
                        )
                    }
                    KqlCodeActionKind::Fix => action.fix.title,
                };
                Some(EditorContextAction::KqlErrorFix { label, sql, cursor })
            })
            .chain(self.kql_selection_to_datatable())
            .collect()
    }

    /// Selected rows of delimited text (pasted from a spreadsheet, say) as a
    /// `datatable` in their place.
    fn kql_selection_to_datatable(&self) -> Option<EditorContextAction> {
        use crate::kql_productivity::datatable;
        let range = self
            .selection_range()
            .filter(|r| r.len() <= datatable::MAX_DATATABLE_BYTES)?;
        let table = datatable::delimited_to_datatable(self.content.get(range.clone())?)?.ok()?;
        let mut sql = self.content.to_string();
        sql.replace_range(range.clone(), &table);
        Some(EditorContextAction::KqlErrorFix {
            label: crate::localization::text("kql_editor.datatable.from_selection"),
            sql,
            cursor: range.start + table.len(),
        })
    }
}

/// The status line when the caret is on nothing that has a name.
fn nothing_here() -> String {
    crate::localization::text("kql_editor.symbol.nothing_here")
}

fn reference_count(found: &KqlReferences) -> String {
    let count = found.references.len();
    if count == 1 {
        crate::localization::format(
            "kql_editor.references.count_one",
            &[("name", &found.symbol.name)],
        )
    } else {
        crate::localization::format(
            "kql_editor.references.count_many",
            &[
                ("name", &found.symbol.name),
                ("count", &crate::localization::count(count)),
            ],
        )
    }
}

fn reference_actions(found: &KqlReferences) -> Vec<EditorContextAction> {
    let mut actions: Vec<EditorContextAction> = found
        .references
        .iter()
        .take(MAX_LISTED_REFERENCES)
        .map(|reference| {
            let mut line: String = reference.line_text.chars().take(MAX_LINE_CHARS).collect();
            if line.len() < reference.line_text.len() {
                line.push('…');
            }
            // A line number, not a quantity: no digit grouping.
            let number = reference.line.to_string();
            let arguments = [("line", &number), ("text", &line)];
            EditorContextAction::KqlGoTo {
                label: if reference.is_definition {
                    crate::localization::format("kql_editor.references.definition", &arguments)
                } else {
                    crate::localization::format("kql_editor.references.use_at", &arguments)
                },
                offset: reference.start,
            }
        })
        .collect();
    // The rest is reached from the first one not listed.
    if let Some(next) = found.references.get(MAX_LISTED_REFERENCES) {
        let more = crate::localization::count(found.references.len() - MAX_LISTED_REFERENCES);
        actions.push(EditorContextAction::KqlGoTo {
            label: crate::localization::format("kql_editor.references.more", &[("count", &more)]),
            offset: next.start,
        });
    }
    actions
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_lang::sqlmodel::DatabaseType;

    fn kusto_editor<'a>(
        cx: &'a mut gpui::TestAppContext,
        text: &str,
    ) -> (Entity<SqlEditor>, &'a mut gpui::VisualTestContext) {
        let (view, cx) = cx.add_window_view(|_window, cx| SqlEditor::new(cx));
        let text = text.to_string();
        view.update(cx, |editor, cx| {
            editor.set_database_type(DatabaseType::Kusto, cx);
            editor.set_text(&text, cx);
        });
        (view, cx)
    }

    #[gpui::test]
    fn a_let_is_defined_in_the_document_and_a_table_is_not(cx: &mut gpui::TestAppContext) {
        let text = "let big = 5;\nT | take big";
        let (view, cx) = kusto_editor(cx, text);
        view.update(cx, |editor, cx| {
            assert!(editor.kql_go_to_local_definition(text.rfind("big").unwrap() + 1, cx));
            assert_eq!(editor.cursor, 4);
            assert!(!editor.kql_go_to_local_definition(text.find('T').unwrap(), cx));
        });
    }

    #[gpui::test]
    fn rename_is_one_undo_step_and_a_refusal_changes_nothing(cx: &mut gpui::TestAppContext) {
        // The columns of an unknown table could have the old name.
        let text = "let a = 5;\nlet b = 6;\nprint x = 1 | take a + b";
        let (view, cx) = kusto_editor(cx, text);
        view.update_in(cx, |editor, window, cx| {
            editor.go_to_offset(4, cx);
            editor.open_kql_rename(window, cx);
            editor.apply_kql_rename("b", cx);
            assert_eq!(editor.text(), text);
            assert!(editor.kql.rename.is_some(), "the bar stays for another try");
            editor.apply_kql_rename("limit rows", cx);
            assert_eq!(
                editor.text(),
                "let ['limit rows'] = 5;\nlet b = 6;\nprint x = 1 | take ['limit rows'] + b"
            );
            assert!(editor.kql.rename.is_none());
            editor.handle_undo(&super::super::Undo, window, cx);
            assert_eq!(editor.text(), text);
        });
    }

    #[gpui::test]
    fn a_long_reference_list_says_how_many_are_left(cx: &mut gpui::TestAppContext) {
        let text = format!("let n = 5;\nprint {}", vec!["n"; 60].join(" + "));
        let (view, cx) = kusto_editor(cx, &text);
        view.update(cx, |editor, _| {
            let found = kql::references_at(editor.text(), 4, &editor.kql.schema).unwrap();
            assert_eq!(found.references.len(), 61);
            let actions = reference_actions(&found);
            assert_eq!(actions.len(), MAX_LISTED_REFERENCES + 1);
            let Some(EditorContextAction::KqlGoTo { label, .. }) = actions.last() else {
                panic!("a go-to entry");
            };
            assert!(label.contains("21"), "{label}");
        });
    }
}
