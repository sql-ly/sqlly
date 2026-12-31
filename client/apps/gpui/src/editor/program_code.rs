//! Make Code and Strip Code: SQL into and out of program source.

use super::*;
use sqlly_intel::query::program_code::{CodeLanguage, StripRefusal, make_code, strip_code};
use std::sync::atomic::{AtomicUsize, Ordering};

/// The language Make Code used last, for the shortcut. Index into
/// [`CodeLanguage::ALL`]; it lasts until the app closes.
static LAST_LANGUAGE: AtomicUsize = AtomicUsize::new(0);

impl SqlEditor {
    /// The selection, or the statement at the caret.
    fn program_code_source(&self) -> Option<String> {
        let text = self.selected_text().or_else(|| {
            let (start, end) = self.statement_span_at_cursor()?;
            self.content.get(start..end).map(str::to_string)
        })?;
        (!text.trim().is_empty()).then_some(text)
    }

    pub(super) fn copy_as_code(&mut self, language: CodeLanguage, cx: &mut Context<Self>) {
        if let Some(at) = CodeLanguage::ALL.iter().position(|l| *l == language) {
            LAST_LANGUAGE.store(at, Ordering::Relaxed);
        }
        let Some(sql) = self.program_code_source() else {
            cx.emit(SqlEditorEvent::Status {
                level: crate::app::StatusLevel::Info,
                message: crate::localization::text("editor.program_code.nothing_to_copy"),
            });
            return;
        };
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(make_code(
            sql.trim(),
            language,
        )));
        cx.emit(SqlEditorEvent::Status {
            level: crate::app::StatusLevel::Success,
            message: crate::localization::format(
                "editor.program_code.copied",
                &[("language", language.label())],
            ),
        });
    }

    pub(super) fn handle_make_code(
        &mut self,
        _: &MakeCode,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let last = LAST_LANGUAGE.load(Ordering::Relaxed);
        self.copy_as_code(CodeLanguage::ALL.get(last).copied().unwrap_or_default(), cx);
    }

    /// Replace the selection, or the whole text, with the SQL in its string
    /// literals. One undo step.
    pub(super) fn handle_strip_code(
        &mut self,
        _: &StripCode,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let selected = self.selected_text();
        let source = selected.clone().unwrap_or_else(|| self.content.to_string());
        let sql = match strip_code(&source) {
            Ok(sql) => sql,
            Err(refusal) => {
                cx.emit(SqlEditorEvent::Status {
                    level: crate::app::StatusLevel::Info,
                    message: crate::localization::text(match refusal {
                        StripRefusal::NoString => "editor.program_code.no_string",
                        StripRefusal::NotCode => "editor.program_code.not_code",
                        StripRefusal::UnclearEscapes => "editor.program_code.unclear_escapes",
                    }),
                });
                return;
            }
        };
        if selected.is_some() {
            self.replace_selection(&sql, cx);
        } else {
            self.replace_document(sql, cx);
        }
    }

    pub(super) fn handle_go_to_definition(
        &mut self,
        _: &GoToDefinition,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.kql_go_to_local_definition(self.cursor, cx) {
            return;
        }
        cx.emit(SqlEditorEvent::DdlNavigationRequested {
            offset: self.cursor,
            sql: self.content.clone(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn make_code_copies_and_strip_code_undoes_it(cx: &mut gpui::TestAppContext) {
        let (editor, cx) = cx.add_window_view(|_window, cx| SqlEditor::new(cx));
        editor.update(cx, |editor, cx| {
            editor.set_text("SELECT 'x'\nFROM dual", cx)
        });
        editor.update_in(cx, |editor, window, cx| {
            editor.copy_as_code(CodeLanguage::Java, cx);
            let code = cx.read_from_clipboard().and_then(|c| c.text()).unwrap();
            assert!(code.starts_with("String sql = "), "{code}");
            assert_eq!(editor.text(), "SELECT 'x'\nFROM dual");
            // The shortcut repeats the last language.
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(String::new()));
            editor.handle_make_code(&MakeCode, window, cx);
            assert_eq!(
                cx.read_from_clipboard().and_then(|c| c.text()).as_deref(),
                Some(code.as_str())
            );
            editor.replace_document(code.clone(), cx);
            editor.handle_strip_code(&StripCode, window, cx);
            assert_eq!(editor.text(), "SELECT 'x'\nFROM dual");
            editor.handle_undo(&Undo, window, cx);
            assert_eq!(editor.text(), code);
            // Plain SQL is not code, however many strings it holds.
            let sql = "SELECT a FROM t WHERE b = 'x';\nDELETE FROM t WHERE c = 'y';";
            editor.replace_document(sql.to_string(), cx);
            editor.handle_strip_code(&StripCode, window, cx);
            assert_eq!(editor.text(), sql);
        });
    }
}
