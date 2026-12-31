//! Kusto (KQL) tabs: the editor side of `sqlly_intel::kql`.
//!
//! KQL is not SQL, so a Kusto tab skips the SQL engine the way a Redis tab
//! does: completion, hover, signature help, the lint, highlighting and the
//! statement (query block) spans all come from the KQL provider. The app
//! pushes the schema (built from the explorer's data model) and runs the
//! bounded value-sampling queries the provider asks for.

use std::sync::Arc;

use gpui::{Context, Hsla};
use sqlly_intel::intellisense::{HoverInfo, SignatureHelp};
use sqlly_intel::kql::{
    KqlCompletion, KqlCompletionOptions, KqlDiagnostic, KqlFeedbackContext, KqlLanguageService,
    KqlSchema, KqlSeverity, KqlValueCatalog, KqlValueRequest, NativeKqlService, SampledValues,
};
use sqlly_services::IntelliSenseTriggerKind;

use super::{
    DiagnosticFix, DiagnosticSeverity, DiagnosticSource, SqlEditor, SqlEditorEvent,
    ValidationDiagnostic,
};
use crate::theme::Theme;

/// What a Kusto tab knows beyond its text.
pub(crate) struct KqlEditorState {
    /// Tables, views and functions of the tab's database (empty until the
    /// explorer's data model arrives; then completion still offers
    /// operators, functions and keywords).
    pub schema: Arc<KqlSchema>,
    /// The connection's cluster URI as configured; only its host ever
    /// leaves the app (feedback reports).
    pub cluster: String,
    /// Sampled column values, per sampling query. Replaced (not cleared)
    /// with the schema, so an answer for the old database is told apart.
    pub values: Arc<KqlValueCatalog>,
    /// The sampling request the app is running (at most one per tab: a
    /// newer one supersedes it and cancels its query).
    pub pending: std::collections::HashSet<String>,
    /// The sampling request waiting out the debounce, and its timer. Typing
    /// on replaces both, so only a caret that rests asks the cluster.
    sample_wanted: Option<KqlValueRequest>,
    sample_debounce: Option<gpui::Task<()>>,
    /// Quick fixes of the last failed run's error, offered by the context
    /// menu on its range while the buffer is unchanged.
    pub error_fixes: Option<KqlRunErrorFixes>,
    /// The time column the user picked on the time range chip.
    pub time_column: Option<String>,
    /// The last lint pass, before the finding under the caret is held
    /// back: `(content revision, findings)`.
    pub lints: std::rc::Rc<(u64, Vec<KqlDiagnostic>)>,
    /// Which findings (by index into `lints`) the applied set held back
    /// for the caret; `None` forces the next apply.
    pub lint_held: Option<Vec<usize>>,
    /// The time range chip for [`ChipKey`]: the toolbar reads it on every
    /// frame, and working it out parses the whole script.
    chip_cache: std::cell::RefCell<Option<(ChipKey, Option<KqlTimeChip>)>>,
    /// `(content revision, command mode, writes)`: the status bar reads
    /// both flags on every frame, and `writes` lexes the whole script.
    command_cache: std::cell::Cell<Option<(u64, bool, bool)>>,
    /// Where the last grid → query stage ended, at the revision that edit
    /// produced: the next one chains from it while the buffer is unchanged.
    stage_anchor: Option<(u64, usize)>,
    /// Whether the popup's items include sampled values (the provider's
    /// own flag, so the footer note never reads an item's display text).
    popup_values_sampled: bool,
    /// The Rename bar, while it is open.
    pub(super) rename: Option<super::kql_symbols::KqlRenameBar>,
}

/// What a cached time range chip was computed from.
#[derive(Clone, PartialEq, Eq)]
struct ChipKey {
    revision: u64,
    cursor: usize,
    /// The schema's address: a new schema is a new `Arc`.
    schema: usize,
    time_column: Option<String>,
}

/// A failed run's fixes, valid only at `revision`.
#[derive(Clone)]
pub(crate) struct KqlRunErrorFixes {
    pub revision: u64,
    pub start: usize,
    pub end: usize,
    pub fixes: Vec<(String, Vec<sqlly_intel::kql::KqlEdit>)>,
}

/// A time range chip choice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KqlTimeChoice {
    Range(sqlly_lang::kql::format::TimeRange),
    Remove,
    Column(String),
}

/// What the query toolbar's time range chip shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KqlTimeChip {
    pub range: Option<sqlly_lang::kql::format::TimeRange>,
    pub column: String,
    pub columns: Vec<String>,
    /// A time filter right after the source that the chip does not
    /// recognize (`where StartTime > datetime(2007-06-01)`): its column. A
    /// preset then replaces it instead of stacking a second filter.
    pub other_filter: Option<String>,
}

impl Default for KqlEditorState {
    fn default() -> Self {
        Self {
            schema: Arc::new(KqlSchema::default()),
            cluster: String::new(),
            values: Arc::new(KqlValueCatalog::new()),
            pending: std::collections::HashSet::new(),
            sample_wanted: None,
            sample_debounce: None,
            error_fixes: None,
            time_column: None,
            lints: std::rc::Rc::new((u64::MAX, Vec::new())),
            lint_held: None,
            chip_cache: std::cell::RefCell::new(None),
            command_cache: std::cell::Cell::new(None),
            stage_anchor: None,
            popup_values_sampled: false,
            rename: None,
        }
    }
}

impl Drop for KqlEditorState {
    /// A closed tab stops its sampling query on the cluster.
    fn drop(&mut self) {
        self.values.cancel_flight();
    }
}

/// The provider behind every Kusto tab.
fn service() -> &'static NativeKqlService {
    static SERVICE: NativeKqlService = NativeKqlService;
    &SERVICE
}

/// Whether `text` is in management-command mode: its first statement
/// (after blank lines and `//` comments) starts with `.`.
pub(crate) fn is_command_script(text: &str) -> bool {
    for line in sqlly_lang::kql::lexer::lines_inclusive(text) {
        let line = line.trim_start();
        if line.is_empty()
            || line.starts_with("//")
            || sqlly_lang::kql::directives::is_directive_line(line)
        {
            continue;
        }
        return line.starts_with('.');
    }
    false
}

/// Per-line highlighting state for a KQL script, carried in the editor's
/// per-line state slot: a line that starts inside a multi-line string
/// records the string's fence byte as its depth (so the shape cache keys
/// it apart from the same text outside a string).
pub(crate) fn line_states(text: &str) -> Vec<crate::sql_syntax::CommentState> {
    sqlly_intel::kql::line_states(text)
        .into_iter()
        .map(comment_state)
        .collect()
}

pub(super) fn comment_state(
    state: sqlly_intel::kql::KqlLineState,
) -> crate::sql_syntax::CommentState {
    crate::sql_syntax::CommentState {
        depth: state.fence.map_or(0, u16::from),
        cypher_tag: None,
    }
}

pub(super) fn line_state(entry: crate::sql_syntax::CommentState) -> sqlly_intel::kql::KqlLineState {
    sqlly_intel::kql::KqlLineState {
        fence: (entry.depth > 0).then_some(entry.depth as u8),
    }
}

/// (start, end, color, bold) for every colored word of one KQL line.
pub(crate) fn spans(
    line: &str,
    entry: crate::sql_syntax::CommentState,
    bold: &crate::preferences::SyntaxBoldPreferences,
) -> Vec<(usize, usize, Hsla, bool)> {
    token_spans(
        sqlly_intel::kql::classify_line(line, line_state(entry)).0,
        bold,
    )
}

/// The theme's colors for classified words.
pub(super) fn token_spans(
    tokens: Vec<sqlly_intel::kql::KqlToken>,
    bold: &crate::preferences::SyntaxBoldPreferences,
) -> Vec<(usize, usize, Hsla, bool)> {
    use crate::sql_syntax::SyntaxTokenKind;
    use sqlly_intel::kql::KqlTokenKind as K;
    tokens
        .into_iter()
        .map(|token| {
            let (kind, weight) = match token.kind {
                K::Operator | K::Keyword | K::Command => (SyntaxTokenKind::Keyword, bold.keywords),
                K::Function => (SyntaxTokenKind::Function, bold.functions),
                K::Type => (SyntaxTokenKind::Type, bold.system_types),
                K::String => (SyntaxTokenKind::String, bold.literals),
                K::Number => (SyntaxTokenKind::Number, bold.literals),
                K::Constant => (SyntaxTokenKind::Constant, bold.literals),
                K::Comment => (SyntaxTokenKind::Comment, false),
            };
            (token.start, token.end, Theme::syntax_color(kind), weight)
        })
        .collect()
}

/// Editor-matching KQL colours for a small input outside the editor (the
/// debugger's what-if stage), as textarea decorations over `text`'s bytes.
pub(crate) fn text_decorations(
    text: &str,
    bold: &crate::preferences::SyntaxBoldPreferences,
) -> Vec<gpui_component::input::TextDecoration> {
    use gpui::{FontWeight, HighlightStyle};
    use gpui_component::input::TextDecoration;
    let mut decorations = Vec::new();
    let mut offset = 0;
    for (line, entry) in text.split('\n').zip(line_states(text)) {
        for (start, end, color, weight) in spans(line, entry, bold) {
            decorations.push(TextDecoration::new(
                offset + start..offset + end,
                HighlightStyle {
                    color: Some(color),
                    font_weight: weight.then_some(FontWeight::BOLD),
                    ..Default::default()
                },
            ));
        }
        offset += line.len() + 1;
    }
    decorations
}

/// The queries of a KQL script, as Run splits it.
pub(crate) fn statement_spans(text: &str) -> Vec<super::statements::StatementSpan> {
    sqlly_intel::kql::query_ranges(text)
        .into_iter()
        .map(|(start, end)| super::statements::StatementSpan { start, end })
        .collect()
}

/// Whether an automatic (typing) trigger should open the popup with nothing
/// typed yet: right after a pipe, an opening bracket, a comma, a dot, `=`,
/// a quote, or a word that takes an argument list (`by`, `on`, an operator).
fn auto_popup_after(text: &str, cursor: usize) -> bool {
    let before = &text[..cursor];
    let trimmed = before.trim_end();
    let Some(last) = trimmed.chars().next_back() else {
        return false;
    };
    if matches!(last, '|' | '(' | ',' | '.' | '=' | '"' | '\'' | '[') {
        return true;
    }
    if trimmed.len() == before.len() {
        // Still inside a word that was finished without a space.
        return false;
    }
    let word: String = trimmed
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let word = word.to_ascii_lowercase();
    matches!(word.as_str(), "by" | "on" | "and" | "or" | "not")
        || sqlly_intel::kql::vocabulary().operator(&word).is_some()
}

impl SqlEditor {
    /// The user's bold-per-word-kind syntax preference, for inputs that
    /// highlight KQL the way this editor does.
    pub(crate) fn syntax_bold(&self) -> crate::preferences::SyntaxBoldPreferences {
        self.editor_prefs.syntax_bold
    }

    /// Install the schema of a Kusto tab's database (the app builds it from
    /// the explorer's data model) and the cluster it lives on.
    pub fn set_kql_schema(
        &mut self,
        schema: Arc<KqlSchema>,
        cluster: String,
        cx: &mut Context<Self>,
    ) {
        if Arc::ptr_eq(&self.kql.schema, &schema) && self.kql.cluster == cluster {
            return;
        }
        let new_database =
            self.kql.schema.database != schema.database || self.kql.cluster != cluster;
        self.kql.schema = schema.clone();
        self.kql.cluster = cluster.clone();
        if new_database {
            // A sample still running against the old database is stopped.
            self.kql.values.cancel_flight();
            self.kql.values = Arc::new(KqlValueCatalog::new());
            self.kql.pending.clear();
            self.kql.sample_wanted = None;
            self.kql.sample_debounce = None;
        }
        let values = self.kql.values.clone();
        self.forward_to_shared_view(cx, move |view, cx| {
            view.kql.schema = schema;
            view.kql.cluster = cluster;
            view.kql.values = values;
            cx.notify();
        });
        cx.notify();
    }

    /// True on a Kusto tab whose script starts with a management command
    /// (`.show`, `.create`, …): the status bar says so in the warning color.
    pub fn kql_command_mode(&self) -> bool {
        self.database_type.is_kql() && self.kql_command_flags().0
    }

    /// True when a command script holds a command that changes the
    /// database (anything but a read such as `.show`).
    pub fn kql_command_writes(&self) -> bool {
        self.database_type.is_kql() && self.kql_command_flags().1
    }

    /// `(command mode, writes)` for the current text, worked out once per
    /// content revision: the status bar asks on every frame.
    fn kql_command_flags(&self) -> (bool, bool) {
        if let Some((revision, mode, writes)) = self.kql.command_cache.get()
            && revision == self.content_revision
        {
            return (mode, writes);
        }
        let mode = is_command_script(&self.content);
        let writes = mode
            && sqlly_intel::query::safety::kusto::non_read_statements(&self.content)
                .iter()
                .any(|s| s.access == sqlly_intel::query::safety::kusto::KustoAccess::Write);
        self.kql
            .command_cache
            .set(Some((self.content_revision, mode, writes)));
        (mode, writes)
    }

    /// Where a grid → query stage goes when the buffer still is what the
    /// last such edit left: the end of the statement it extended. `None`
    /// once the text has changed since.
    pub fn kql_stage_anchor(&self) -> Option<usize> {
        self.kql
            .stage_anchor
            .filter(|(revision, _)| *revision == self.content_revision)
            .map(|(_, end)| end.min(self.content.len()))
    }

    /// Record where the grid → query stage just written ends (call after
    /// the edit, so the current revision is the one it produced).
    pub fn set_kql_stage_anchor(&mut self, end: usize) {
        self.kql.stage_anchor = Some((self.content_revision, end));
    }

    /// Whether the open popup lists sampled values (a Kusto tab only).
    pub(super) fn kql_popup_values_sampled(&self) -> bool {
        self.database_type.is_kql() && self.kql.popup_values_sampled
    }

    pub(super) fn kql_hover_at(&self, offset: usize) -> Option<(HoverInfo, (usize, usize))> {
        service().hover(&self.content, offset, &self.kql.schema)
    }

    pub(super) fn kql_signature_help(&self) -> Option<SignatureHelp> {
        service().signature_help(&self.content, self.cursor, &self.kql.schema)
    }

    fn kql_complete_now(&self) -> KqlCompletion {
        // Snapshot the Arc under the lock (O(1)) so the mutex is never held
        // across completion work.
        let history = self
            .accept_history
            .lock()
            .ok()
            .map(|guard| Arc::clone(&guard));
        let mut options = KqlCompletionOptions::new(&self.kql.schema);
        options.history = history.as_deref();
        options.values = Some(&self.kql.values);
        // Sampling needs a connected tab with a schema behind it.
        options.allow_value_requests = !self.kql.schema.is_empty();
        service().complete(&self.content, self.cursor, options)
    }

    /// Open (or refresh) the KQL completion popup at the caret, and ask the
    /// app to sample values when the caret is in a value position. Runs KQL
    /// completion on the background executor with a generation guard so large
    /// scripts or schemas never block the UI thread.
    pub(super) fn trigger_kql_completions(
        &mut self,
        trigger: IntelliSenseTriggerKind,
        manual: bool,
        cx: &mut Context<Self>,
    ) {
        self.completion_generation = self.completion_generation.wrapping_add(1);
        let generation = self.completion_generation;
        let text = self.content.clone();
        let cursor = self.cursor;
        let schema = self.kql.schema.clone();
        let values = self.kql.values.clone();
        let accept_history = self.accept_history.clone();
        let weak_self = cx.weak_entity();
        let async_cx = cx.to_async();
        cx.spawn(async move |_this, _cx| {
            let response = async_cx
                .background_executor()
                .spawn(async move {
                    let history = accept_history.lock().ok().map(|guard| Arc::clone(&guard));
                    let mut options = KqlCompletionOptions::new(&schema);
                    options.history = history.as_deref();
                    options.values = Some(&values);
                    // Sampling needs a connected tab with a schema behind it.
                    options.allow_value_requests = !schema.is_empty();
                    service().complete(&text, cursor, options)
                })
                .await;
            let mut cx = async_cx.clone();
            weak_self
                .update(&mut cx, |editor, cx| {
                    if editor.completion_generation != generation
                        || editor.cursor != cursor
                        || !editor.database_type.is_kql()
                    {
                        return;
                    }
                    editor.apply_kql_completion_response(response, trigger, manual, cx);
                })
                .ok();
        })
        .detach();
    }

    fn apply_kql_completion_response(
        &mut self,
        response: KqlCompletion,
        trigger: IntelliSenseTriggerKind,
        manual: bool,
        cx: &mut Context<Self>,
    ) {
        let typed = response.replace_start < self.cursor;
        if !manual
            && !typed
            && response.value_request.is_none()
            && !auto_popup_after(&self.content, self.cursor)
        {
            self.close_completions(cx);
            return;
        }
        self.last_completion_trigger = Some((trigger, manual));
        match response.value_request.clone() {
            Some(request) => self.request_kql_values(request, cx),
            // The caret left the value position before the debounce ran out:
            // nothing is asked.
            None => {
                self.kql.sample_wanted = None;
                self.kql.sample_debounce = None;
            }
        }
        self.kql.popup_values_sampled = response.values_sampled;
        self.completions = std::rc::Rc::new(response.items);
        self.completion_index = 0;
        self.completion_scroll_offset = 0;
        self.completion_replace_start = response.replace_start;
        self.set_completion_visible(self.completion_manual_open || !self.completions.is_empty());
        self.completion_user_navigated = false;
        cx.notify();
    }

    /// Note that completion wants `request` sampled. Nothing is sent until
    /// the caret has rested for the debounce; each newer request restarts
    /// the wait, so typing through a literal sends at most one query.
    fn request_kql_values(&mut self, request: KqlValueRequest, cx: &mut Context<Self>) {
        if self.kql.values.contains(&request.key) || self.kql.pending.contains(&request.key) {
            return;
        }
        if self
            .kql
            .sample_wanted
            .as_ref()
            .is_some_and(|wanted| wanted.key == request.key)
        {
            // Already waiting for this one; the popup refreshing must not
            // push the request further out.
            return;
        }
        self.kql.sample_wanted = Some(request);
        let weak_self = cx.weak_entity();
        let async_cx = cx.to_async();
        self.kql.sample_debounce = Some(cx.spawn(async move |_this, _cx| {
            async_cx
                .background_executor()
                .timer(std::time::Duration::from_millis(
                    sqlly_intel::kql::REQUEST_DEBOUNCE_MS,
                ))
                .await;
            let mut cx = async_cx.clone();
            weak_self
                .update(&mut cx, |editor, cx| editor.send_kql_value_request(cx))
                .ok();
        }));
    }

    /// The debounce ran out: send the request that is still wanted. It
    /// becomes the tab's one request in flight; whichever was running is
    /// superseded and its query cancelled (`KqlValueCatalog::begin_flight`).
    fn send_kql_value_request(&mut self, cx: &mut Context<Self>) {
        self.kql.sample_debounce = None;
        let Some(request) = self.kql.sample_wanted.take() else {
            return;
        };
        if self.kql.values.contains(&request.key) {
            return;
        }
        self.kql.pending.clear();
        self.kql.pending.insert(request.key.clone());
        self.kql.values.begin_flight(&request.key);
        cx.emit(SqlEditorEvent::KqlValuesRequested {
            request,
            catalog: self.kql.values.clone(),
        });
    }

    /// The app's answer to a sampling request: `None` when it failed (the
    /// popup keeps its templates). An answer for a catalog this tab no
    /// longer uses (the database changed meanwhile) is dropped. When the
    /// popup is still up it is rebuilt so the values appear in place.
    pub fn apply_kql_values(
        &mut self,
        catalog: &Arc<KqlValueCatalog>,
        key: &str,
        values: Option<SampledValues>,
        cx: &mut Context<Self>,
    ) {
        if !Arc::ptr_eq(catalog, &self.kql.values) {
            return;
        }
        catalog.end_flight(key);
        // An answer for a superseded request is no longer pending: dropped.
        // A failure (`None`) still clears its key, so the position can ask
        // again instead of waiting forever.
        if !self.kql.pending.remove(key) {
            return;
        }
        if let Some(values) = values {
            self.kql.values.insert(key.to_string(), values);
            // New samples can show that a `==` value differs only in case
            // (KQL007); re-lint so the hint appears without another edit.
            self.schedule_insert_hints(cx);
        }
        if self.completion_visible
            && let Some((trigger, manual)) = self.last_completion_trigger
        {
            self.trigger_kql_completions(trigger, manual, cx);
        }
    }

    #[cfg(test)]
    pub(crate) fn kql_pending_values(&self) -> usize {
        self.kql.pending.len()
    }

    /// Whether a sampling request is waiting out the debounce.
    #[cfg(test)]
    pub(crate) fn kql_sample_waiting(&self) -> bool {
        self.kql.sample_wanted.is_some()
    }

    /// The lint plus the case hints (KQL007), which read only the values
    /// already sampled for value completion and never send a request.
    fn kql_all_diagnostics(&self) -> Vec<KqlDiagnostic> {
        let mut all = service().diagnostics(&self.content, &self.kql.schema);
        all.extend(sqlly_intel::kql::case_hints(
            &self.content,
            &self.kql.schema,
            &self.kql.values,
        ));
        all.sort_by_key(|d| (d.start, d.end));
        all
    }

    /// The lint findings for the current text as editor diagnostics. A
    /// finding under the caret is held back while the word is being typed.
    /// The live path is [`Self::run_kql_lints`]; tests read it directly.
    #[cfg(test)]
    pub(super) fn kql_lint_diagnostics(&self) -> Vec<ValidationDiagnostic> {
        let index = self.line_index();
        self.kql_all_diagnostics()
            .into_iter()
            .filter(|d| !caret_in(d, self.cursor))
            .map(|d| kql_validation_diagnostic(&d, index.line_col_for_offset(d.start).0))
            .collect()
    }

    /// The debounced lint pass: every finding is kept (the caret's
    /// included), then applied for the caret.
    pub(super) fn run_kql_lints(&mut self, cx: &mut Context<Self>) {
        self.kql.lints = std::rc::Rc::new((self.content_revision, self.kql_all_diagnostics()));
        self.kql.lint_held = None;
        self.apply_kql_lints(cx);
    }

    /// Re-apply the last lint pass for the caret: a finding under it is
    /// held back while the token is being typed, so moving the caret off
    /// it is what shows it, with no new pass and no edit. Findings for an
    /// older revision are left as painted until the debounced pass catches
    /// up: their offsets point into text that has since changed.
    pub(super) fn apply_kql_lints(&mut self, cx: &mut Context<Self>) {
        if self.kql.lints.0 != self.content_revision {
            return;
        }
        let lints = self.kql.lints.clone();
        let held: Vec<usize> = lints
            .1
            .iter()
            .enumerate()
            .filter(|(_, d)| caret_in(d, self.cursor))
            .map(|(i, _)| i)
            .collect();
        if self.kql.lint_held.as_ref() == Some(&held) {
            return;
        }
        let index = self.line_index();
        let shown = lints
            .1
            .iter()
            .enumerate()
            .filter(|(i, _)| !held.contains(i))
            .map(|(_, d)| kql_validation_diagnostic(d, index.line_col_for_offset(d.start).0))
            .collect();
        self.kql.lint_held = Some(held);
        self.apply_lint_diagnostics(shown, cx);
    }

    /// The text and caret after applying the KQL fix of the finding at
    /// `start` with lint `code`, recomputed from the current buffer.
    pub(super) fn kql_fix_at(&self, code: &str, start: usize) -> Option<(String, usize)> {
        let finding = self
            .kql_all_diagnostics()
            .into_iter()
            .find(|d| d.code == code && d.start == start)?;
        let fix = finding.fix?;
        let mut edits = fix.edits;
        edits.sort_by_key(|e| std::cmp::Reverse(e.start));
        let mut text = self.content.to_string();
        let mut caret = self.cursor;
        for edit in &edits {
            if edit.end > text.len() || edit.start > edit.end {
                return None;
            }
            text.replace_range(edit.start..edit.end, &edit.text);
            caret = edit.start + edit.text.len();
        }
        Some((text, caret))
    }

    /// The `kql` block of an IntelliSense report from this tab: masked and
    /// revealed (the dialog's "Mask literals" picks one at submit).
    pub(super) fn kql_feedback_contexts(&self) -> (KqlFeedbackContext, KqlFeedbackContext) {
        let completion = self.kql_complete_now();
        let diagnostics: Vec<KqlDiagnostic> =
            service().diagnostics(&self.content, &self.kql.schema);
        let capture = |mask_literals| {
            sqlly_intel::kql::feedback::capture(&sqlly_intel::kql::KqlCaptureInput {
                text: &self.content,
                cursor: self.cursor,
                engine: "kusto",
                cluster_uri: &self.kql.cluster,
                schema: &self.kql.schema,
                offered: &self.completions,
                selected: (self.completion_index < self.completions.len())
                    .then_some(self.completion_index),
                completion: &completion,
                diagnostics: &diagnostics,
                mask_literals,
            })
        };
        (capture(true), capture(false))
    }
}

/// The label of a run-error quick fix; marked when it can change results.
fn error_fix_label(fix: &sqlly_intel::kql::ErrorFix) -> String {
    use sqlly_intel::kql::ErrorFixKind;
    let title = match &fix.kind {
        ErrorFixKind::ReplaceName { name, .. } => {
            crate::localization::format("kql_pack.error_fix.replace_name", &[("name", name)])
        }
        ErrorFixKind::QuoteName { name } => crate::localization::format(
            "kql_pack.error_fix.quote_name",
            &[(
                "quoted_name",
                &format!(
                    "[{}]",
                    sqlly_lang::kql::json_path::string_literal(name.as_str())
                ),
            )],
        ),
        ErrorFixKind::Cast { function, .. } => crate::localization::format(
            "kql_pack.error_fix.cast",
            &[("function", function.function())],
        ),
    };
    if fix.changes_semantics {
        crate::localization::format("kql_pack.error_fix.changes_results", &[("title", &title)])
            .to_string()
    } else {
        title.to_string()
    }
}

impl SqlEditor {
    /// The schema of a Kusto tab's database (empty until it arrives).
    pub fn kql_schema(&self) -> Arc<KqlSchema> {
        self.kql.schema.clone()
    }

    /// Underline a failed Kusto run's error where the cluster blamed it,
    /// with the closest-name / quote / cast fixes: the first is the hover
    /// popup's link, all of them are in the context menu on the range.
    /// `run_text` is what the run took from the buffer at `region_start`
    /// when the buffer was at `revision`. Returns where it placed one.
    pub fn set_kql_run_error(
        &mut self,
        run_text: &str,
        region_start: usize,
        revision: u64,
        message: &str,
        cx: &mut Context<Self>,
    ) -> Option<usize> {
        if !self.database_type.is_kql() || self.content_revision != revision {
            return None;
        }
        let mapped = crate::kql_productivity::map_run_error(
            run_text,
            region_start,
            message,
            &self.kql.schema,
        )?;
        let len = self.content.len();
        if mapped.start > len {
            return None;
        }
        let end = mapped.end.min(len).max(mapped.start);
        let fixes: Vec<(String, Vec<sqlly_intel::kql::KqlEdit>)> = mapped
            .fixes
            .iter()
            .map(|f| (error_fix_label(f), f.edits.clone()))
            .collect();
        let line = self.content[..mapped.start].matches('\n').count();
        let diagnostic = ValidationDiagnostic {
            severity: DiagnosticSeverity::Error,
            source: DiagnosticSource::Execution,
            message: mapped.message.clone(),
            line,
            identifier: None,
            start_byte: mapped.start,
            end_byte: end,
            explainer: None,
            fix: fixes.first().map(|(label, edits)| DiagnosticFix::KqlEdits {
                label: label.clone(),
                edits: edits.clone(),
            }),
        };
        self.set_execution_error(diagnostic, cx);
        self.kql.error_fixes = Some(KqlRunErrorFixes {
            revision: self.content_revision,
            start: mapped.start,
            end,
            fixes,
        });
        Some(mapped.start)
    }

    /// Drop a previous run's error underline (a new run is starting).
    pub fn clear_kql_run_error(&mut self, cx: &mut Context<Self>) {
        self.kql.error_fixes = None;
        if !self
            .diagnostics
            .iter()
            .any(|d| d.source == DiagnosticSource::Execution)
        {
            return;
        }
        let next: Vec<ValidationDiagnostic> = self
            .diagnostics
            .iter()
            .filter(|d| {
                d.source != DiagnosticSource::Execution && d.source != DiagnosticSource::Lint
            })
            .cloned()
            .collect();
        self.set_diagnostics(next, cx);
    }

    /// The run-error fixes for the context menu at `offset`.
    pub(super) fn kql_error_fix_actions(&self, offset: usize) -> Vec<super::EditorContextAction> {
        let Some(fixes) = &self.kql.error_fixes else {
            return Vec::new();
        };
        if fixes.revision != self.content_revision || offset < fixes.start || offset > fixes.end {
            return Vec::new();
        }
        fixes
            .fixes
            .iter()
            .filter_map(|(label, edits)| {
                let (sql, cursor) = crate::kql_productivity::apply_edits(&self.content, edits)?;
                Some(super::EditorContextAction::KqlErrorFix {
                    label: label.clone(),
                    sql,
                    cursor,
                })
            })
            .collect()
    }

    /// Format the KQL in `range` as one undoable edit. A refusal changes
    /// nothing and, for a `Command`, says why in the status bar.
    pub(super) fn format_kql_range(
        &mut self,
        range: std::ops::Range<usize>,
        trigger: super::format_decline::FormatTrigger,
        cx: &mut Context<Self>,
    ) {
        use sqlly_lang::kql::format::{FormatError, format_kql_part};
        let range = super::utf8_safe_edit_range(&self.content, range);
        let target = &self.content[range.clone()];
        // `format_kql` normalizes `-- sqlly` directive lines internally while
        // emitting their original text verbatim.
        let formatted = match format_kql_part(&self.content, range.clone()) {
            Ok(formatted) => formatted,
            Err(error) => {
                if trigger == super::format_decline::FormatTrigger::Command {
                    let message = match error {
                        FormatError::UnrecognizedToken { offset } => {
                            let at = range.start + offset.min(target.len());
                            let (line, column) = self.line_col_for_offset(at);
                            crate::localization::format(
                                "kql_pack.format.refused_unrecognized",
                                &[
                                    ("line", &(line + 1).to_string()),
                                    ("column", &(column + 1).to_string()),
                                ],
                            )
                            .to_string()
                        }
                        FormatError::ManagementCommand { .. } => {
                            crate::localization::text("kql_pack.format.refused_command").to_string()
                        }
                        FormatError::WouldChangeMeaning => {
                            crate::localization::text("kql_pack.format.refused_unsafe").to_string()
                        }
                    };
                    cx.emit(SqlEditorEvent::Status {
                        level: crate::app::StatusLevel::Info,
                        message,
                    });
                }
                return;
            }
        };
        if formatted == target {
            if trigger == super::format_decline::FormatTrigger::Command
                && sqlly_lang::kql::request::is_tsql(target)
            {
                cx.emit(SqlEditorEvent::Status {
                    level: crate::app::StatusLevel::Info,
                    message: crate::localization::text("kql_pack.format.refused_unsafe")
                        .to_string(),
                });
            }
            return;
        }
        self.replace_formatted(range, &formatted, cx);
    }

    /// Put `formatted` in place of `range`, keeping the caret on its word.
    pub(super) fn replace_formatted(
        &mut self,
        range: std::ops::Range<usize>,
        formatted: &str,
        cx: &mut Context<Self>,
    ) {
        self.clear_extra_cursors();
        // Keep the caret on the same token: count the non-whitespace
        // characters before it in the range, then find the same count in
        // the formatted text.
        let caret = (self.cursor >= range.start && self.cursor <= range.end).then(|| {
            let before = &self.content[range.start..self.cursor];
            range.start + map_caret_through_format(before, formatted)
        });
        self.selection_anchor = Some(range.start);
        self.cursor = range.end;
        self.replace_selection(formatted, cx);
        if let Some(caret) = caret {
            self.cursor = caret.min(self.content.len());
            self.selection_anchor = None;
            cx.notify();
        }
    }

    /// The time range chip for the statement under the caret; `None` when
    /// the caret is in no tabular statement. Cached until the text, the
    /// caret, the schema or the picked column changes.
    pub fn kql_time_chip(&self) -> Option<KqlTimeChip> {
        let key = ChipKey {
            revision: self.content_revision,
            cursor: self.cursor,
            schema: Arc::as_ptr(&self.kql.schema) as usize,
            time_column: self.kql.time_column.clone(),
        };
        if let Some((cached, chip)) = self.kql.chip_cache.borrow().as_ref()
            && *cached == key
        {
            return chip.clone();
        }
        let chip = self.compute_kql_time_chip();
        *self.kql.chip_cache.borrow_mut() = Some((key, chip.clone()));
        chip
    }

    fn compute_kql_time_chip(&self) -> Option<KqlTimeChip> {
        use crate::kql_productivity::{chip_state_with, datetime_columns, default_time_column};
        let (state, statement) = chip_state_with(&self.content, self.cursor)?;
        let columns = datetime_columns(&self.kql.schema, state.table.as_deref());
        let other = self.other_time_filter(&state, &statement, &columns);
        let column = match &other {
            Some((column, _)) => column.clone(),
            None => default_time_column(&self.kql.schema, &state, self.kql.time_column.as_deref()),
        };
        Some(KqlTimeChip {
            range: state.filter.as_ref().map(|(_, r)| r.clone()),
            columns,
            column,
            other_filter: other.map(|(column, _)| column),
        })
    }

    /// A time filter the chip does not recognize, alone in the stage right
    /// after the source: its column and the byte range of that stage. See
    /// [`crate::kql_productivity::other_time_filter`].
    fn other_time_filter(
        &self,
        state: &crate::kql_productivity::ChipState,
        statement: &sqlly_lang::kql::pipeline::Statement,
        datetime_columns: &[String],
    ) -> Option<(String, std::ops::Range<usize>)> {
        if state.filter.is_some() {
            return None;
        }
        crate::kql_productivity::other_time_filter(&self.content, statement, datetime_columns)
    }

    /// Apply a time range chip choice to the statement under the caret as
    /// one undoable edit. Never runs anything.
    pub fn apply_kql_time_choice(&mut self, choice: KqlTimeChoice, cx: &mut Context<Self>) {
        use crate::kql_productivity::{
            chip_state_with, datetime_columns, default_time_column, remove_time_range,
        };
        use sqlly_lang::kql::format::apply_time_range;
        let Some((state, statement)) = chip_state_with(&self.content, self.cursor) else {
            return;
        };
        let text = self.content.to_string();
        let source_end = statement.stages[0].end;
        let columns = datetime_columns(&self.kql.schema, state.table.as_deref());
        let other = self.other_time_filter(&state, &statement, &columns);
        let next = match (choice, other) {
            (KqlTimeChoice::Remove, _) => remove_time_range(&text, state.statement),
            // A preset over an unrecognized time filter that is the whole
            // stage replaces it (one undo step) rather than adding a second
            // filter that ANDs with it; the chip's label named that filter
            // beforehand. A stage with more predicates is never such a
            // filter, so nothing the user wrote beside it is lost.
            (KqlTimeChoice::Range(range), Some((column, stage))) => {
                let mut without = String::with_capacity(text.len());
                without.push_str(&text[..source_end]);
                without.push_str(&text[stage.end..]);
                Some(apply_time_range(&without, state.statement, &column, range))
            }
            (KqlTimeChoice::Range(range), None) => {
                let column =
                    default_time_column(&self.kql.schema, &state, self.kql.time_column.as_deref());
                Some(apply_time_range(&text, state.statement, &column, range))
            }
            (KqlTimeChoice::Column(column), _) => {
                self.kql.time_column = Some(column.clone());
                state
                    .filter
                    .map(|(_, range)| apply_time_range(&text, state.statement, &column, range))
            }
        };
        if let Some(next) = next
            && next != text
        {
            // Keep the caret on the same statement: it moves by the length
            // change when the edit is before it.
            let delta = next.len() as isize - text.len() as isize;
            if self.cursor > source_end {
                self.cursor = self.cursor.saturating_add_signed(delta).max(source_end);
            }
            self.replace_text_with_history(next, cx);
        }
        cx.notify();
    }
}

/// The byte offset in `formatted` that sits after as many non-whitespace
/// characters as `before` holds (`before` is the original text up to the
/// caret). Formatting only moves whitespace, so this is the same token
/// position; a caret in whitespace stays right after the preceding token.
fn map_caret_through_format(before: &str, formatted: &str) -> usize {
    let wanted = before.chars().filter(|c| !c.is_whitespace()).count();
    if wanted == 0 {
        return 0;
    }
    let mut seen = 0;
    for (i, c) in formatted.char_indices() {
        if !c.is_whitespace() {
            seen += 1;
            if seen == wanted {
                return i + c.len_utf8();
            }
        }
    }
    formatted.len()
}

/// Whether the caret is in (or at either end of) a finding's span: the
/// token there may still be being typed.
pub(super) fn caret_in(d: &KqlDiagnostic, caret: usize) -> bool {
    d.start <= caret && caret <= d.end
}

pub(super) fn kql_validation_diagnostic(d: &KqlDiagnostic, line: usize) -> ValidationDiagnostic {
    ValidationDiagnostic {
        severity: match d.severity {
            KqlSeverity::Error => DiagnosticSeverity::Error,
            KqlSeverity::Warning => DiagnosticSeverity::Warning,
            KqlSeverity::Info => DiagnosticSeverity::Info,
        },
        source: DiagnosticSource::Lint,
        // The plain message leads; the lint code closes the muted
        // evidence line, for anyone looking it up.
        message: d.message.clone(),
        line,
        identifier: None,
        start_byte: d.start,
        end_byte: d.end,
        explainer: Some(if d.evidence.is_empty() {
            d.code.to_string()
        } else {
            format!("{} · {}", d.evidence, d.code)
        }),
        fix: d.fix.as_ref().map(|fix| DiagnosticFix::Kql {
            label: if fix.changes_semantics {
                crate::localization::format(
                    "editor.kql.fix_changes_results",
                    &[("title", fix.title.as_str())],
                )
                .to_string()
            } else {
                fix.title.clone()
            },
            code: d.code.to_string(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_mode_reads_the_first_statement() {
        assert!(is_command_script("// list them\n\n  .show tables"));
        assert!(!is_command_script("StormEvents | take 1\n.show tables"));
        assert!(!is_command_script(""));
    }

    #[test]
    fn popup_opens_after_pipes_and_argument_words_only() {
        assert!(auto_popup_after("T | ", 4));
        assert!(auto_popup_after("T | where ", 10));
        assert!(auto_popup_after("T | summarize count() by ", 25));
        assert!(!auto_popup_after("T | take 10 ", 12));
        assert!(!auto_popup_after("T", 1));
    }

    fn storm_schema() -> Arc<KqlSchema> {
        use sqlly_intel::kql::{KqlColumn, KqlTable, KqlType};
        Arc::new(KqlSchema::new(
            "Samples",
            vec![KqlTable::new(
                "StormEvents",
                vec![
                    KqlColumn::new("StartTime", KqlType::DateTime),
                    KqlColumn::new("State", KqlType::String),
                    KqlColumn::new("EventType", KqlType::String),
                ],
            )],
        ))
    }

    fn kusto_editor<'a>(
        cx: &'a mut gpui::TestAppContext,
        text: &str,
    ) -> (gpui::Entity<SqlEditor>, &'a mut gpui::VisualTestContext) {
        let (view, cx) = cx.add_window_view(|_window, cx| SqlEditor::new(cx));
        let text = text.to_string();
        view.update(cx, |editor, cx| {
            editor.set_database_type(sqlly_lang::sqlmodel::DatabaseType::Kusto, cx);
            editor.set_kql_schema(storm_schema(), "https://help.kusto.windows.net".into(), cx);
            editor.set_text(&text, cx);
            editor.place_cursor(editor.content.len(), cx);
        });
        (view, cx)
    }

    #[gpui::test]
    fn a_kusto_tab_completes_columns_in_scope_and_hovers_kql(cx: &mut gpui::TestAppContext) {
        let (view, cx) = kusto_editor(cx, "StormEvents | project State, EventType | where ");
        view.update(cx, |editor, cx| {
            editor.trigger_completions_with_kind(
                IntelliSenseTriggerKind::AutomaticTyping,
                false,
                cx,
            );
        });
        cx.run_until_parked();
        view.update(cx, |editor, _| {
            let labels: Vec<&str> = editor
                .completions
                .iter()
                .map(|i| i.label.as_str())
                .collect();
            assert!(labels.contains(&"State"), "{labels:?}");
            assert!(!labels.contains(&"StartTime"), "projected away: {labels:?}");
            assert!(matches!(
                editor.hover_at(15),
                Some((HoverInfo::Command(_), _))
            ));
            // Query blocks, not SQL statements.
            assert_eq!(
                editor.statement_span_at_cursor(),
                Some((0, editor.content.trim_end().len()))
            );
            assert!(!editor.kql_command_mode());
        });
    }

    #[gpui::test]
    fn a_value_position_samples_once_and_shows_the_answer(cx: &mut gpui::TestAppContext) {
        let (view, cx) = kusto_editor(cx, "StormEvents | where State == \"");
        let requests = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen = requests.clone();
        cx.update(|_window, cx| {
            cx.subscribe(&view, move |_, event: &SqlEditorEvent, _| {
                if let SqlEditorEvent::KqlValuesRequested { request, catalog } = event {
                    seen.borrow_mut().push((request.clone(), catalog.clone()));
                }
            })
            .detach();
        });
        view.update(cx, |editor, cx| {
            for _ in 0..2 {
                editor.trigger_completions_with_kind(
                    IntelliSenseTriggerKind::AutomaticTyping,
                    false,
                    cx,
                );
            }
        });
        cx.run_until_parked();
        view.update(cx, |editor, _| {
            // Nothing is sent while the debounce runs.
            assert_eq!(editor.kql_pending_values(), 0);
            assert!(editor.kql_sample_waiting());
        });
        assert!(requests.borrow().is_empty(), "debounced");
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(
                sqlly_intel::kql::REQUEST_DEBOUNCE_MS + 50,
            ));
        cx.run_until_parked();
        view.update(cx, |editor, _| {
            assert_eq!(editor.kql_pending_values(), 1);
            assert!(!editor.kql_sample_waiting());
        });
        let (request, catalog) = {
            let got = requests.borrow();
            assert_eq!(got.len(), 1, "one request per column and filter");
            got[0].clone()
        };
        assert!(catalog.flight(&request.key).is_some(), "in flight");
        assert!(request.query.contains("| take 10000"), "{}", request.query);
        view.update(cx, |editor, cx| {
            // A stale catalog (another database) is ignored.
            let stale = Arc::new(KqlValueCatalog::new());
            editor.apply_kql_values(&stale, &request.key, None, cx);
            assert_eq!(editor.kql_pending_values(), 1);
            let values = sqlly_intel::kql::sampled_values_from_rows([("TEXAS", "12")]);
            editor.apply_kql_values(&catalog, &request.key, Some(values), cx);
            assert_eq!(editor.kql_pending_values(), 0);
            // The sampled values now answer the position, with no new request.
            editor.trigger_completions_with_kind(
                IntelliSenseTriggerKind::AutomaticTyping,
                false,
                cx,
            );
        });
        cx.run_until_parked();
        view.update(cx, |editor, _| {
            assert_eq!(editor.kql_pending_values(), 0);
            let labels: Vec<&str> = editor
                .completions
                .iter()
                .map(|i| i.label.as_str())
                .collect();
            assert_eq!(labels.first(), Some(&"TEXAS"), "{labels:?}");
        });
    }

    #[gpui::test]
    fn format_document_formats_kql_and_refuses_commands(cx: &mut gpui::TestAppContext) {
        let (view, cx) = kusto_editor(cx, "StormEvents|where State=='TX'|take 5");
        view.update(cx, |editor, cx| {
            editor.format_sql_document(cx);
            assert_eq!(
                editor.content.as_ref(),
                "StormEvents\n| where State == 'TX'\n| take 5"
            );
            editor.undo(cx);
            assert_eq!(
                editor.content.as_ref(),
                "StormEvents|where State=='TX'|take 5"
            );
            editor.set_text(".show   tables", cx);
            editor.format_sql_document(cx);
            assert_eq!(editor.content.as_ref(), ".show   tables");
        });
    }

    #[gpui::test]
    fn a_run_error_underlines_with_every_fix_until_the_next_edit(cx: &mut gpui::TestAppContext) {
        let text = "StormEvents | where Stat == 'TX'";
        let (view, cx) = kusto_editor(cx, text);
        view.update(cx, |editor, cx| {
            let revision = editor.content_revision;
            let at = editor.set_kql_run_error(
                text,
                0,
                revision,
                "Semantic error: 'where' operator: Failed to resolve scalar expression named 'Stat'",
                cx,
            );
            assert_eq!(at, Some(text.find("Stat").unwrap()));
            let diag = editor
                .diagnostics
                .iter()
                .find(|d| d.source == DiagnosticSource::Execution)
                .cloned()
                .expect("underlined");
            assert!(matches!(diag.fix, Some(DiagnosticFix::KqlEdits { .. })));
            let actions = editor.context_actions_at(diag.start_byte + 1);
            let fixed: Vec<&str> = actions
                .iter()
                .filter_map(|a| match a {
                    super::super::EditorContextAction::KqlErrorFix { sql, .. } => {
                        Some(sql.as_str())
                    }
                    _ => None,
                })
                .collect();
            assert!(
                fixed.contains(&"StormEvents | where State == 'TX'"),
                "{fixed:?}"
            );
            editor.insert(" ", cx);
            assert!(editor.kql_error_fix_actions(diag.start_byte + 1).is_empty());
            assert!(
                !editor
                    .diagnostics
                    .iter()
                    .any(|d| d.source == DiagnosticSource::Execution)
            );
        });
    }

    #[gpui::test]
    fn the_time_chip_writes_reads_and_removes_the_filter(cx: &mut gpui::TestAppContext) {
        use sqlly_lang::kql::format::TimeRange;
        let (view, cx) = kusto_editor(cx, "StormEvents | take 5");
        view.update(cx, |editor, cx| {
            let chip = editor.kql_time_chip().expect("chip");
            assert_eq!(chip.range, None);
            assert_eq!(chip.column, "StartTime");
            assert_eq!(chip.columns, vec!["StartTime".to_string()]);
            editor.apply_kql_time_choice(KqlTimeChoice::Range(TimeRange::Last24Hours), cx);
            assert_eq!(
                editor.content.as_ref(),
                "StormEvents | where StartTime > ago(24h) | take 5"
            );
            assert_eq!(
                editor.kql_time_chip().and_then(|c| c.range),
                Some(TimeRange::Last24Hours)
            );
            editor.apply_kql_time_choice(KqlTimeChoice::Range(TimeRange::LastHour), cx);
            assert_eq!(
                editor.content.as_ref(),
                "StormEvents | where StartTime > ago(1h) | take 5"
            );
            editor.apply_kql_time_choice(KqlTimeChoice::Remove, cx);
            assert_eq!(editor.content.as_ref(), "StormEvents | take 5");
        });
    }

    #[gpui::test]
    fn a_preset_replaces_an_unrecognized_time_filter(cx: &mut gpui::TestAppContext) {
        use sqlly_lang::kql::format::TimeRange;
        let (view, cx) = kusto_editor(
            cx,
            "StormEvents | where StartTime > datetime(2007-06-01) | take 5",
        );
        view.update(cx, |editor, cx| {
            let chip = editor.kql_time_chip().expect("chip");
            assert_eq!(chip.range, None);
            assert_eq!(chip.other_filter.as_deref(), Some("StartTime"));
            editor.apply_kql_time_choice(KqlTimeChoice::Range(TimeRange::Last7Days), cx);
            assert_eq!(
                editor.content.as_ref(),
                "StormEvents | where StartTime > ago(7d) | take 5"
            );
            assert_eq!(editor.kql_time_chip().unwrap().other_filter, None);
            // A non-time filter is not mistaken for one.
            editor.set_text("StormEvents | where State == 'TX' | take 5", cx);
            assert_eq!(editor.kql_time_chip().unwrap().other_filter, None);
        });
    }

    /// A preset replaces the whole stage, so a stage holding more than the
    /// time comparison is not "the time filter": the preset adds its own
    /// stage and every predicate the user wrote stays.
    #[gpui::test]
    fn a_preset_keeps_the_predicates_beside_a_time_comparison(cx: &mut gpui::TestAppContext) {
        use sqlly_lang::kql::format::TimeRange;
        let (view, cx) = kusto_editor(
            cx,
            "StormEvents | where StartTime > datetime(2007-06-01) and State == 'TX' | take 5",
        );
        view.update(cx, |editor, cx| {
            assert_eq!(editor.kql_time_chip().expect("chip").other_filter, None);
            editor.apply_kql_time_choice(KqlTimeChoice::Range(TimeRange::LastHour), cx);
            assert_eq!(
                editor.content.as_ref(),
                "StormEvents | where StartTime > ago(1h) | where StartTime > datetime(2007-06-01) and State == 'TX' | take 5"
            );
        });
    }

    /// The chip is read on every frame: it is worked out once per text,
    /// caret, schema and picked column, and follows each of them.
    #[gpui::test]
    fn the_time_chip_is_cached_until_its_inputs_change(cx: &mut gpui::TestAppContext) {
        use sqlly_lang::kql::format::TimeRange;
        let (view, cx) = kusto_editor(cx, "StormEvents | take 5");
        view.update(cx, |editor, cx| {
            let first = editor.kql_time_chip();
            assert!(editor.kql.chip_cache.borrow().is_some());
            assert_eq!(editor.kql_time_chip(), first);
            editor.apply_kql_time_choice(KqlTimeChoice::Range(TimeRange::LastHour), cx);
            assert_eq!(
                editor.kql_time_chip().and_then(|c| c.range),
                Some(TimeRange::LastHour),
                "an edit invalidates the cached chip"
            );
        });
    }

    /// Command mode and its write flag are read by the status bar on every
    /// frame; both follow the text.
    #[gpui::test]
    fn command_flags_follow_the_text(cx: &mut gpui::TestAppContext) {
        let (view, cx) = kusto_editor(cx, ".show tables");
        view.update(cx, |editor, cx| {
            assert!(editor.kql_command_mode());
            assert!(!editor.kql_command_writes());
            assert!(editor.kql_command_mode(), "second read is the cached one");
            editor.set_text(".drop table T", cx);
            assert!(editor.kql_command_mode());
            assert!(editor.kql_command_writes());
            editor.set_text("T | take 1", cx);
            assert!(!editor.kql_command_mode());
            assert!(!editor.kql_command_writes());
        });
    }

    /// The grid → query anchor is good only for the text it was taken on.
    #[gpui::test]
    fn the_stage_anchor_dies_with_the_next_edit(cx: &mut gpui::TestAppContext) {
        let (view, cx) = kusto_editor(cx, "A | take 1\n\nB | take 2");
        view.update(cx, |editor, cx| {
            assert_eq!(editor.kql_stage_anchor(), None);
            editor.set_kql_stage_anchor(10);
            assert_eq!(editor.kql_stage_anchor(), Some(10));
            editor.place_cursor(0, cx);
            editor.insert("// note\n", cx);
            assert_eq!(editor.kql_stage_anchor(), None);
        });
    }

    #[gpui::test]
    fn feedback_leaves_out_sampled_values_and_their_counts(cx: &mut gpui::TestAppContext) {
        let (view, cx) = kusto_editor(cx, "StormEvents | where State == \"");
        view.update(cx, |editor, cx| {
            let key = editor.kql_complete_now().value_request.unwrap().key;
            editor.kql.values.insert(
                key,
                sqlly_intel::kql::sampled_values_from_rows([("NEW TEXAS", "1372")]),
            );
            editor.trigger_kql_completions(IntelliSenseTriggerKind::ManualShortcut, true, cx);
        });
        cx.run_until_parked();
        let report = super::super::tests::feedback_without_values(
            &view,
            cx,
            &["NEW TEXAS", "sampled \u{b7} 1,372"],
        );
        let offered = &report.kql.expect("a Kusto block").offered;
        assert!(offered.iter().any(|i| i.label == "<sampled value>"));
    }

    #[gpui::test]
    fn the_case_hint_shows_once_the_caret_leaves_the_literal(cx: &mut gpui::TestAppContext) {
        let (view, cx) = kusto_editor(cx, "StormEvents | where State == \"TE");
        view.update(cx, |editor, cx| {
            // Values sampled earlier for value completion.
            let key = editor.kql_complete_now().value_request.unwrap().key;
            editor.kql.values.insert(
                key,
                sqlly_intel::kql::sampled_values_from_rows([("TEXAS", "12")]),
            );
            let text = "StormEvents | where State == \"Texas\"";
            editor.set_text(text, cx);
            editor.place_cursor(text.len(), cx);
            let literal = text.find("\"Texas\"").unwrap();
            let case_hint = |editor: &SqlEditor| {
                editor
                    .diagnostics
                    .iter()
                    .find(|d| {
                        d.explainer
                            .as_deref()
                            .is_some_and(|e| e.ends_with("KQL007"))
                    })
                    .cloned()
            };

            // Typing leaves the caret at the end of the literal: held back.
            editor.run_kql_lints(cx);
            assert!(case_hint(editor).is_none());
            // Still inside the literal: still held back.
            editor.move_left(false, cx);
            assert!(case_hint(editor).is_none());

            // The caret leaves the literal, with no edit: the hint shows.
            let revision = editor.content_revision;
            editor.move_home(false, cx);
            assert_eq!(editor.content_revision, revision);
            let hint = case_hint(editor).expect("KQL007 after the caret left");
            assert_eq!(hint.start_byte, literal);
            // One parenthetical: the fix title is bare, the editor marks it.
            match hint.fix {
                Some(DiagnosticFix::Kql { label, code }) => {
                    assert_eq!(code, "KQL007");
                    assert_eq!(label, "Use \"TEXAS\" (changes results)");
                }
                other => panic!("expected a KQL fix, got {other:?}"),
            }

            // Back into the literal hides it again; a word jump away shows it.
            editor.move_doc_end(false, cx);
            assert!(case_hint(editor).is_none());
            for _ in 0..5 {
                if editor.cursor < literal {
                    break;
                }
                editor.move_word_left(false, cx);
            }
            assert!(editor.cursor < literal, "caret {}", editor.cursor);
            assert!(case_hint(editor).is_some());
        });
    }

    #[gpui::test]
    fn management_commands_switch_on_command_mode(cx: &mut gpui::TestAppContext) {
        let (view, cx) = kusto_editor(cx, ".show tables");
        view.update(cx, |editor, _| assert!(editor.kql_command_mode()));
    }

    #[gpui::test]
    fn the_hover_shows_the_run_error_and_its_fix_not_the_lint(cx: &mut gpui::TestAppContext) {
        let text = "StormEvents\n| where Sate == 'TX'";
        let (view, cx) = kusto_editor(cx, text);
        let sate = text.find("Sate").unwrap();
        view.update(cx, |editor, cx| {
            let lints = editor.kql_lint_diagnostics();
            let lint = lints
                .iter()
                .find(|d| d.start_byte == sate)
                .cloned()
                .expect("KQL002 lint");
            // Plain message first, the code last in the muted evidence.
            assert_eq!(lint.message, "Unknown column 'Sate'. Did you mean 'State'?");
            assert_eq!(lint.severity, DiagnosticSeverity::Error);
            assert!(lint.explainer.as_deref().unwrap().ends_with("· KQL002"));
            editor.apply_lint_diagnostics(lints, cx);
            assert_eq!(
                editor.diagnostic_index_at(sate + 1).map(|i| editor.diagnostics[i].source),
                Some(DiagnosticSource::Lint)
            );
            let revision = editor.content_revision;
            editor.set_kql_run_error(
                text,
                0,
                revision,
                "Semantic error: 'where' operator: Failed to resolve scalar expression named 'Sate'",
                cx,
            );
            // One problem, one mark: the lint on the same text steps aside.
            assert!(
                !editor
                    .diagnostics
                    .iter()
                    .any(|d| d.source == DiagnosticSource::Lint && d.start_byte == sate)
            );
            let shown = &editor.diagnostics[editor.diagnostic_index_at(sate + 1).unwrap()];
            assert_eq!(shown.source, DiagnosticSource::Execution);
            assert!(matches!(shown.fix, Some(DiagnosticFix::KqlEdits { .. })));
            // A later lint pass does not bring the duplicate back either.
            let lints = editor.kql_lint_diagnostics();
            editor.apply_lint_diagnostics(lints, cx);
            assert_eq!(
                editor
                    .diagnostics
                    .iter()
                    .filter(|d| d.start_byte == sate)
                    .count(),
                1
            );
        });
    }

    #[gpui::test]
    fn overlapping_diagnostics_hover_the_most_severe(cx: &mut gpui::TestAppContext) {
        let (view, cx) = kusto_editor(cx, "StormEvents | take 5");
        view.update(cx, |editor, _| {
            let diag = |severity, fix: Option<DiagnosticFix>| ValidationDiagnostic {
                severity,
                source: DiagnosticSource::Validation,
                message: String::new(),
                line: 0,
                identifier: None,
                start_byte: 0,
                end_byte: 11,
                explainer: None,
                fix,
            };
            editor.diagnostics = std::rc::Rc::new(vec![
                diag(DiagnosticSeverity::Warning, None),
                diag(DiagnosticSeverity::Error, None),
                diag(
                    DiagnosticSeverity::Error,
                    Some(DiagnosticFix::Kql {
                        label: "Fix".into(),
                        code: "KQL001".into(),
                    }),
                ),
                diag(DiagnosticSeverity::Info, None),
            ]);
            assert_eq!(editor.diagnostic_index_at(3), Some(2));
            assert_eq!(editor.diagnostic_index_at(12), None);
        });
    }

    #[gpui::test]
    fn sqlly_directive_lines_stay_put_through_format(cx: &mut gpui::TestAppContext) {
        let text = "-- sqlly grid: pivot rows=State\nStormEvents|where State=='TX'|take 5";
        let (view, cx) = kusto_editor(cx, text);
        view.update(cx, |editor, cx| {
            assert!(editor.kql_lint_diagnostics().is_empty());
            editor.format_sql_document(cx);
            assert_eq!(
                editor.content.as_ref(),
                "-- sqlly grid: pivot rows=State\nStormEvents\n| where State == 'TX'\n| take 5"
            );
            editor.set_text("-- sqlly grid: x\n.show tables", cx);
            assert!(editor.kql_command_mode());
        });
        assert_eq!(
            sqlly_lang::kql::format::format_kql("-- sqlly a\n// sqlly b\nT").as_deref(),
            Ok("-- sqlly a\n// sqlly b\nT")
        );
    }

    #[gpui::test]
    fn stale_async_kql_completion_is_discarded_after_edit(cx: &mut gpui::TestAppContext) {
        let (view, cx) = kusto_editor(cx, "StormEvents | project State | where ");
        view.update(cx, |editor, cx| {
            editor.trigger_completions_with_kind(
                IntelliSenseTriggerKind::AutomaticTyping,
                false,
                cx,
            );
            // Move caret and close before the background pass finishes.
            editor.place_cursor(0, cx);
            editor.close_completions(cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |editor, _| {
            assert!(
                !editor.completion_visible,
                "stale KQL completion must not reopen popup after caret moved"
            );
            assert!(editor.completions.is_empty());
        });
    }

    #[gpui::test]
    fn format_keeps_the_caret_on_its_token(cx: &mut gpui::TestAppContext) {
        let text = "StormEvents|where State=='TX'|take 5";
        let (view, cx) = kusto_editor(cx, text);
        view.update(cx, |editor, cx| {
            editor.place_cursor(text.find("State").unwrap() + 2, cx);
            editor.format_sql_document(cx);
            assert_eq!(
                editor.cursor,
                editor.content.find("State").unwrap() + 2,
                "{:?}",
                editor.content
            );
        });
        assert_eq!(map_caret_through_format("a b", "a\n  b c"), 5);
        assert_eq!(map_caret_through_format("  ", "x"), 0);
    }

    #[test]
    fn text_decorations_colour_a_fragment_like_the_editor() {
        use crate::sql_syntax::SyntaxTokenKind;
        let bold = crate::preferences::SyntaxBoldPreferences::default();
        let text = "where Level == \"Error\"\n| take 10";
        let decorations = text_decorations(text, &bold);
        let at = |word: &str| {
            let start = text.find(word).unwrap();
            decorations
                .iter()
                .find(|d| d.range == (start..start + word.len()))
                .unwrap_or_else(|| panic!("no decoration for {word}: {decorations:?}"))
                .style
        };
        let keyword = Theme::syntax_color(SyntaxTokenKind::Keyword);
        assert_eq!(at("where").color, Some(keyword));
        // Offsets carry across lines.
        assert_eq!(at("take").color, Some(keyword));
        assert_eq!(
            at("\"Error\"").color,
            Some(Theme::syntax_color(SyntaxTokenKind::String))
        );
        assert_eq!(
            at("10").color,
            Some(Theme::syntax_color(SyntaxTokenKind::Number))
        );
        // Plain identifiers stay in the input's own ink.
        let level = text.find("Level").unwrap();
        assert!(!decorations.iter().any(|d| d.range.contains(&level)));
        // Bold follows the editor's per-kind preference.
        assert_eq!(
            at("where").font_weight,
            bold.keywords.then_some(gpui::FontWeight::BOLD)
        );
    }

    #[test]
    fn line_states_mark_multi_line_strings() {
        let states = line_states("print s = ```a\nb```\n| take 1");
        assert!(!states[0].is_inside());
        assert!(states[1].is_inside());
        assert!(!states[2].is_inside());
    }
}
