//! DAX support in the query editor: completion, hover, signature help,
//! checks, highlighting and formatting from `sqlly_intel::dax`, drawn with
//! the same popup, cards and squiggles as every other language.

use std::sync::Arc;

use gpui::{Context, Hsla};
use sqlly_intel::dax::{DaxCompletion, DaxSchema};
use sqlly_intel::intellisense::{HoverInfo, SignatureHelp};
use sqlly_intel::kql::KqlDiagnostic;
use sqlly_services::IntelliSenseTriggerKind;

use super::{SqlEditor, SqlEditorEvent};

/// What a semantic model tab knows beyond its text.
#[derive(Default)]
pub(crate) struct DaxEditorState {
    /// Empty until the explorer's data model arrives.
    pub schema: Arc<DaxSchema>,
    /// The last check, before the finding under the caret is held back.
    lints: std::rc::Rc<(u64, Vec<KqlDiagnostic>)>,
    held: Option<Vec<usize>>,
}

pub(super) fn line_states(text: &str) -> Vec<crate::sql_syntax::CommentState> {
    sqlly_intel::dax::line_states(text)
        .into_iter()
        .map(super::kql::comment_state)
        .collect()
}

pub(super) fn spans(
    line: &str,
    entry: crate::sql_syntax::CommentState,
    bold: &crate::preferences::SyntaxBoldPreferences,
) -> Vec<(usize, usize, Hsla, bool)> {
    let (tokens, _) = sqlly_intel::dax::classify_line(line, super::kql::line_state(entry));
    super::kql::token_spans(tokens, bold)
}

/// The queries of a script, each one request to the server.
pub(crate) fn statement_spans(text: &str) -> Vec<super::statements::StatementSpan> {
    sqlly_lang::dax::queries(text)
        .into_iter()
        .map(|q| super::statements::StatementSpan {
            start: q.start,
            end: q.end,
        })
        .collect()
}

/// Whether typing should open the popup before a letter of a name.
fn auto_popup_after(before: &str) -> bool {
    before.trim_end().ends_with(['(', ',', '[', '\'', '{', '=']) || before.ends_with("$SYSTEM.")
}

impl SqlEditor {
    pub fn set_dax_schema(&mut self, schema: Arc<DaxSchema>, cx: &mut Context<Self>) {
        if self.dax.schema == schema {
            return;
        }
        self.dax.schema = schema;
        // Names are checked against the model that just arrived.
        self.schedule_insert_hints(cx);
        cx.notify();
    }

    pub(super) fn dax_hover_at(&self, offset: usize) -> Option<(HoverInfo, (usize, usize))> {
        sqlly_intel::dax::hover_at(&self.content, offset, &self.dax.schema)
    }

    pub(super) fn dax_signature_help(&self) -> Option<SignatureHelp> {
        sqlly_intel::dax::signature_help_at(&self.content, self.cursor)
    }

    pub(super) fn trigger_dax_completions(
        &mut self,
        trigger: IntelliSenseTriggerKind,
        manual: bool,
        cx: &mut Context<Self>,
    ) {
        self.completion_generation = self.completion_generation.wrapping_add(1);
        let generation = self.completion_generation;
        let text = self.content.clone();
        let cursor = self.cursor;
        let schema = self.dax.schema.clone();
        let accept_history = self.accept_history.clone();
        cx.spawn(async move |weak_self, cx| {
            let response = cx
                .background_executor()
                .spawn(async move {
                    let history = accept_history.lock().ok().map(|guard| Arc::clone(&guard));
                    sqlly_intel::dax::complete(&text, cursor, &schema, history.as_deref())
                })
                .await;
            weak_self
                .update(cx, |editor, cx| {
                    if editor.completion_generation == generation
                        && editor.cursor == cursor
                        && editor.database_type.is_dax()
                    {
                        editor.apply_dax_completions(response, trigger, manual, cx);
                    }
                })
                .ok();
        })
        .detach();
    }

    fn apply_dax_completions(
        &mut self,
        response: DaxCompletion,
        trigger: IntelliSenseTriggerKind,
        manual: bool,
        cx: &mut Context<Self>,
    ) {
        if !manual
            && response.replace_start >= self.cursor
            && !auto_popup_after(&self.content[..self.cursor])
        {
            self.close_completions(cx);
            return;
        }
        self.last_completion_trigger = Some((trigger, manual));
        self.completions = std::rc::Rc::new(response.items);
        self.completion_index = 0;
        self.completion_scroll_offset = 0;
        self.completion_replace_start = response.replace_start;
        self.set_completion_visible(self.completion_manual_open || !self.completions.is_empty());
        self.completion_user_navigated = false;
        cx.notify();
    }

    pub(super) fn run_dax_lints(&mut self, cx: &mut Context<Self>) {
        self.dax.lints = std::rc::Rc::new((
            self.content_revision,
            sqlly_intel::dax::diagnostics(&self.content, &self.dax.schema),
        ));
        self.dax.held = None;
        self.apply_dax_lints(cx);
    }

    /// Show the last check's findings, except those the caret is still in.
    pub(super) fn apply_dax_lints(&mut self, cx: &mut Context<Self>) {
        if self.dax.lints.0 != self.content_revision {
            return;
        }
        let lints = self.dax.lints.clone();
        let held: Vec<usize> = (0..lints.1.len())
            .filter(|&i| super::kql::caret_in(&lints.1[i], self.cursor))
            .collect();
        if self.dax.held.as_ref() == Some(&held) {
            return;
        }
        let index = self.line_index();
        let shown = lints
            .1
            .iter()
            .enumerate()
            .filter(|(i, _)| !held.contains(i))
            .map(|(_, d)| {
                super::kql::kql_validation_diagnostic(d, index.line_col_for_offset(d.start).0)
            })
            .collect();
        self.dax.held = Some(held);
        self.apply_lint_diagnostics(shown, cx);
    }

    /// Format the DAX in `range` as one undoable edit. A refusal changes
    /// nothing and, for a `Command`, says why in the status bar.
    pub(super) fn format_dax_range(
        &mut self,
        range: std::ops::Range<usize>,
        trigger: super::format_decline::FormatTrigger,
        cx: &mut Context<Self>,
    ) {
        use sqlly_lang::dax::FormatError;
        let range = super::utf8_safe_edit_range(&self.content, range);
        let target = &self.content[range.clone()];
        match sqlly_lang::dax::format_dax(target) {
            Ok(formatted) if formatted == target => {}
            Ok(formatted) => self.replace_formatted(range, &formatted, cx),
            Err(error) if trigger == super::format_decline::FormatTrigger::Command => {
                cx.emit(SqlEditorEvent::Status {
                    level: crate::app::StatusLevel::Info,
                    message: crate::localization::text(match error {
                        FormatError::Unbalanced => "semantic_model.format.unbalanced",
                        FormatError::NotDax => "semantic_model.format.not_dax",
                        FormatError::TooDeep => "semantic_model.format.too_deep",
                        FormatError::WouldChangeMeaning => "semantic_model.format.unsafe",
                    }),
                });
            }
            Err(_) => {}
        }
    }
}
