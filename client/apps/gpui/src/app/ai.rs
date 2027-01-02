use super::*;
use sqlly_ai::catalog::WrittenLanguage;

/// A failed query's error text together with the SQL that produced it, captured
/// at failure time so "Explain Last Error" always pairs matching halves.
#[derive(Clone, Debug)]
pub(crate) struct LastQueryError {
    pub error: String,
    pub sql: String,
    /// The tab whose run failed, so an error-fix conversation can be bound
    /// to it (and only it) when "Explain this error" starts.
    pub tab_id: String,
    /// The connection it failed on. The active connection may be another by
    /// the time the user asks.
    pub profile: ConnectionProfile,
    /// What the failed run was made with, whatever the tab shows now.
    pub source: crate::results::RunSource,
}

pub(crate) use crate::ai_panel::ErrorFixContext;

/// The saved connection behind `held`, on the database `held` names. A copy
/// kept since a run or a conversation misses later edits, and with them the
/// safety flags set since. `None` when the connection is not saved.
pub(super) fn saved_profile_for(held: &ConnectionProfile) -> Option<ConnectionProfile> {
    let mut saved = ConnectionStore::global().get(held.id.0)?;
    saved.database = held.database.clone();
    Some(ConnectionStore::global().with_its_tunnel(saved))
}

/// Whether both sign in to the same server in the same way, so that a token
/// of one is good for the other. The stored password is not compared: a live
/// copy holds the password itself, a saved one only its place.
fn same_sign_in(a: &ConnectionProfile, b: &ConnectionProfile) -> bool {
    let without_secret = |profile: &ConnectionProfile| {
        let mut authentication = profile.authentication.clone();
        if let Some(secret) = authentication.secret_ref_mut() {
            secret.provider = sqlly_core::SecretProvider::InMemory;
            secret.key.clear();
        }
        authentication
    };
    a.server.eq_ignore_ascii_case(&b.server)
        && a.port == b.port
        && a.database_type == b.database_type
        && a.entra_account == b.entra_account
        && without_secret(a) == without_secret(b)
}

/// The fixed SQL, ready to drop into the failing statement's place: trimmed,
/// with one trailing terminator removed. The replacement range ends BEFORE
/// the original `;`, so keeping the AI's own terminator would double it.
/// Line endings are normalized to `\n` here, the same way the editor's
/// `replace_document` stores text, so offsets computed from the result (the
/// post-replace selection) match the buffer exactly.
pub(crate) fn fixed_sql_for_replacement(sql: &str) -> String {
    let sql = sql.replace("\r\n", "\n").replace('\r', "\n");
    let trimmed = sql.trim();
    trimmed
        .strip_suffix(';')
        .unwrap_or(trimmed)
        .trim_end()
        .to_string()
}

/// A statement's text for comparison: whitespace runs collapsed, one
/// trailing `;` dropped.
fn normalized_statement(text: &str) -> String {
    let text = text.trim();
    let text = text.strip_suffix(';').unwrap_or(text);
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whether the AI's fixed SQL is really a rewrite of the whole script rather
/// than just the failing statement: it holds several statements and either
/// repeats one of the script's OTHER statements or has as many statements as
/// the script. Pasting such an answer over one statement would duplicate the
/// rest of the script, so the caller widens the replacement to the whole run.
pub(crate) fn fix_rewrites_whole_run(
    run_sql: &str,
    statement_span: (usize, usize),
    fixed: &str,
    dialect: sqlly_lang::sqlmodel::Dialect,
) -> bool {
    let run_slices = sqlly_lang::sqllex::split_statements(run_sql, dialect);
    let fixed_statements: Vec<String> = sqlly_lang::sqllex::split_statements(fixed, dialect)
        .iter()
        .filter_map(|slice| fixed.get(slice.span.start..slice.span.end))
        .map(normalized_statement)
        .filter(|text| !text.is_empty())
        .collect();
    if run_slices.len() < 2 || fixed_statements.len() < 2 {
        return false;
    }
    let others: Vec<String> = run_slices
        .iter()
        .filter(|slice| slice.span.end <= statement_span.0 || slice.span.start >= statement_span.1)
        .filter_map(|slice| run_sql.get(slice.span.start..slice.span.end))
        .map(normalized_statement)
        .filter(|text| !text.is_empty())
        .collect();
    fixed_statements.len() >= run_slices.len()
        || others.iter().any(|other| fixed_statements.contains(other))
}

/// Where in `buffer` the recorded run text still lives, or None when the
/// buffer has drifted past an honest match. Precise first: the run region the
/// tab recorded at dispatch still holds the run text byte-for-byte. Then the
/// forgiving check: the run text occurs exactly once in the buffer (an edit
/// above it shifts offsets but cannot hide it). Anything else — the statement
/// itself edited, the same text duplicated, a rewritten buffer — is drift.
pub(crate) fn ai_fix_region_start(
    buffer: &str,
    run_sql: &str,
    last_executed_span: Option<(usize, usize)>,
) -> Option<usize> {
    if run_sql.trim().is_empty() {
        return None;
    }
    if let Some((start, end)) = last_executed_span
        && end <= buffer.len()
        && buffer.get(start..end) == Some(run_sql)
    {
        return Some(start);
    }
    let mut matches = buffer.match_indices(run_sql);
    match (matches.next(), matches.next()) {
        (Some((at, _)), None) => Some(at),
        _ => None,
    }
}

/// Byte range within `run_sql` of the statement that produced `error`: the
/// engine's reported error position (the same `execution_error::locate` parse
/// that drives the editor's error underline) expanded to the full statement
/// by the dialect splitter (the same splitter "Run current statement" uses).
/// `None` when the engine reported no usable position — guessing a statement
/// would be worse than the caller's insert-at-cursor fallback.
pub(crate) fn failing_statement_span(
    run_sql: &str,
    error: &str,
    db_type: sqlly_core::DatabaseType,
    auto_wrap_rollback: bool,
) -> Option<(usize, usize)> {
    let location = crate::execution_error::locate(&crate::execution_error::LocateInput {
        db_type,
        auto_wrap_rollback,
        run_sql,
        message: error,
    });
    if db_type.is_kql() {
        return failing_kql_span(run_sql, location.map(|location| location.start));
    }
    if db_type.is_dax() {
        return failing_dax_span(run_sql, error);
    }
    let location = location?;
    statement_span_covering(run_sql, location.start, db_type.family())
}

/// The KQL query at `at` with its `let` statements, or the only query there
/// is when the cluster did not say where the error was.
fn failing_kql_span(run: &str, at: Option<usize>) -> Option<(usize, usize)> {
    let blocks = sqlly_intel::kql::query_ranges(run);
    match at {
        Some(at) => blocks
            .into_iter()
            .find(|(start, end)| *start <= at && at <= *end),
        None if blocks.len() == 1 => blocks.into_iter().next(),
        None => None,
    }
}

/// The DAX query, with its `DEFINE`, that the error points into, or the only
/// one there is when the server did not say where the error was.
fn failing_dax_span(run: &str, error: &str) -> Option<(usize, usize)> {
    let mut all = sqlly_lang::dax::queries(run).into_iter();
    let found = match sqlly_lang::dax::error_span(error, run) {
        Some((at, _)) => all.find(|query| query.start <= at && at <= query.end)?,
        None => all.next().filter(|_| all.next().is_none())?,
    };
    Some((found.start, found.end))
}

/// The splitter slice holding byte offset `at` (a gap between statements —
/// whitespace or a comment — attaches to the nearest following statement,
/// then the previous one). Leading trivia of the chosen slice (blank lines,
/// line comments, block comments) is kept OUT of the returned span so
/// replacing it cannot silently eat the note above the statement.
fn statement_span_covering(
    sql: &str,
    at: usize,
    dialect: sqlly_lang::sqlmodel::Dialect,
) -> Option<(usize, usize)> {
    let slices = sqlly_lang::sqllex::split_statements(sql, dialect);
    if slices.is_empty() {
        return None;
    }
    let at = at.min(sql.len());
    let mut chosen = None;
    for slice in &slices {
        let (start, end) = (slice.span.start, slice.span.end);
        if (at >= start && at < end) || (at == end && end == sql.len()) || start > at {
            chosen = Some((start, end));
            break;
        }
    }
    let (start, end) = chosen.or_else(|| slices.last().map(|s| (s.span.start, s.span.end)))?;
    let start = trim_leading_trivia(sql, start, end);
    (start < end).then_some((start, end))
}

/// First byte at or after `start` that is not whitespace or a `--`/`/* */`
/// comment (an unterminated block comment leaves the span alone rather than
/// eating the buffer).
fn trim_leading_trivia(sql: &str, start: usize, end: usize) -> usize {
    let mut i = start.min(end);
    while i < end {
        let rest = &sql[i..end];
        if let Some(after) = rest.strip_prefix("--") {
            match after.find('\n') {
                Some(nl) => i += 2 + nl + 1,
                None => return end,
            }
        } else if let Some(after) = rest.strip_prefix("/*") {
            match after.find("*/") {
                Some(close) => i += 2 + close + 2,
                None => return start,
            }
        } else if rest.chars().next().is_some_and(char::is_whitespace) {
            i += rest.chars().next().map(char::len_utf8).unwrap_or(1);
        } else {
            break;
        }
    }
    i.min(end)
}

/// Whether the tab's connection wraps runs in a rollback transaction (it
/// shifts the engine's reported line numbers).
fn tab_auto_wrap(tab: &crate::tabs::QueryTab) -> bool {
    tab.connection_target
        .as_ref()
        .and_then(|target| crate::connection::ConnectionStore::global().get(target.profile_id))
        .map(|profile| profile.auto_wrap_rollback)
        .unwrap_or(false)
}

/// Where "Replace failing statement" puts `fixed` in `buffer`, composing the
/// drift check ([`ai_fix_region_start`]) with the statement location captured
/// in the context, and whether that is the whole run region (the answer
/// rewrote the whole script) rather than just the failing statement. Every
/// "can't honestly tell" returns None so the caller falls back to
/// insert-at-cursor with an honest note.
pub(crate) fn ai_fix_replacement_plan(
    buffer: &str,
    context: &ErrorFixContext,
    fixed: &str,
    db_type: sqlly_core::DatabaseType,
) -> Option<(usize, usize, bool)> {
    let region = ai_fix_region_start(buffer, &context.run_sql, context.last_executed_span)?;
    let (start, end) = context.statement_span?;
    // A KQL query and its `let` statements are one unit, already in the span,
    // and so are a DAX query and its `DEFINE`.
    if !db_type.is_kql()
        && !db_type.is_dax()
        && fix_rewrites_whole_run(&context.run_sql, (start, end), fixed, db_type.family())
    {
        let run_end = region + context.run_sql.trim_end().trim_end_matches(';').len();
        return Some((region, run_end, true));
    }
    Some((region + start, region + end, false))
}

impl AppView {
    /// Whether FIM inline completion is live for `tab_idx`: the global
    /// preference switch AND the tab's toolbar sparkle toggle must both be on.
    pub(super) fn fim_effective_enabled(&self, tab_idx: usize) -> bool {
        self.fim_prefs.enabled
            && self
                .tabs
                .get(tab_idx)
                .is_some_and(|t| t.fim_autocomplete_enabled)
    }

    pub(super) fn schedule_fim_completion(&mut self, tab_idx: usize, cx: &mut Context<Self>) {
        if self.fim_prefs.trigger_kind == crate::fim_completion::FimTriggerKind::Manual {
            return;
        }
        let delay = self.fim_prefs.generation_delay_secs;
        self.schedule_fim_completion_with_delay(tab_idx, delay, cx);
    }

    /// Manual FIM request (the `TriggerAiCompletion` shortcut): fires
    /// immediately, in both Automatic and Manual trigger modes. Respects the
    /// same enablement gates as the automatic path.
    pub(super) fn trigger_fim_completion_manually(
        &mut self,
        tab_idx: usize,
        cx: &mut Context<Self>,
    ) {
        self.schedule_fim_completion_with_delay(tab_idx, 0.0, cx);
    }

    /// Schedule a debounced FIM (fill-in-the-middle) completion request for the
    /// editor in the given tab. Mirrors the Swift `scheduleFIMCompletion()`:
    /// cancel any pending request, increment the token, start a debounce
    /// timer, then fire the request.
    pub(super) fn schedule_fim_completion_with_delay(
        &mut self,
        tab_idx: usize,
        delay: f64,
        cx: &mut Context<Self>,
    ) {
        // Gate: FIM must be enabled globally and for this tab.
        if !self.fim_effective_enabled(tab_idx) {
            return;
        }
        // FIM operates on the focused VIEW: in a same-buffer split with the
        // second pane focused, ghost text belongs there, not in the
        // canonical editor.
        let editor = match self.focused_editor_for_tab(tab_idx) {
            Some(e) => e,
            None => return,
        };
        // Cancel any pending debounce.
        self.fim_debounce_task = None;
        // Hide any existing FIM suggestion — the prefix changed.
        editor.update(cx, |e, cx| e.hide_fim_suggestion(cx));
        // Gate: a cursor-anchored suggestion makes no sense over a selection,
        // and ghost text under the IntelliSense popup would fight it for the
        // same keystrokes (Swift `shouldRequestFIM` parity).
        {
            let e = editor.read(cx);
            if e.completion_popup_visible() || e.has_selection() {
                return;
            }
        }

        let token = self.fim_request_token + 1;
        self.fim_request_token = token;

        let prefs = self.fim_prefs.clone();
        let engine = editor.read(cx).database_type();
        let weak_self = cx.weak_entity();
        let editor_entity = editor.clone();
        let tab_editor = self.tabs.get(tab_idx).map(|tab| tab.editor.entity_id());
        let async_cx = cx.to_async();

        self.fim_debounce_task = Some(cx.spawn(async move |_this, _cx| {
            // Debounce: wait for the configured delay before firing.
            if delay > 0.0 {
                async_cx
                    .background_executor()
                    .timer(std::time::Duration::from_secs_f32(delay as f32))
                    .await;
            }
            // Build the configured local Ollama or cloud FIM service.
            let service =
                match crate::fim_completion::FimCompletionService::from_prefs(prefs.clone()) {
                    Ok(s) => s.for_engine(engine),
                    Err(_) => return,
                };
            let include_schema = prefs.may_send_schema(service.target_is_remote_cloud());
            let schema_max_chars = prefs
                .schema_context_max_tokens
                .saturating_mul(crate::fim_completion::CHARS_PER_TOKEN_ESTIMATE);

            // Snapshot the editor text, cursor, and optional schema context at
            // fire time from the focused view.
            let snapshot = {
                let mut cx = async_cx.clone();
                let editor_entity = editor_entity.clone();
                weak_self
                    .update(&mut cx, |_this, cx| {
                        let editor = editor_entity.read(cx);
                        let content = editor.text().to_string();
                        let cursor = editor.cursor();
                        let schema_ctx = if include_schema {
                            editor.fim_schema_context(&content, schema_max_chars)
                        } else {
                            None
                        };
                        let (before, after) = super::fk_follow::split_without_followed_keys(
                            tab_editor, &content, cursor,
                        )?;
                        Some((before, after, schema_ctx))
                    })
                    .ok()
                    .flatten()
            };
            let (prefix, suffix, schema_ctx) = match snapshot {
                Some(s) => s,
                None => return,
            };
            // Gate: suppress if the prefix ends with a suppress token.
            if prefs.should_suppress(&prefix) {
                return;
            }
            // Gate: skip if the prefix is empty or just whitespace.
            if prefix.trim().is_empty() {
                return;
            }

            // Check in-memory LRU cache before hitting the network.
            let cache_key = crate::fim_completion::FimCompletionCache::make_key(
                &service.cache_id(),
                &prefix,
                &suffix,
            );
            if prefs.enable_cache {
                let mut cx = async_cx.clone();
                let cached = weak_self
                    .update(&mut cx, |this, _cx| {
                        if this.fim_request_token == token {
                            this.fim_cache.get(&cache_key)
                        } else {
                            None
                        }
                    })
                    .ok()
                    .flatten();
                if let Some(text) = cached {
                    let mut cx = async_cx.clone();
                    editor_entity.update(&mut cx, |e, cx| {
                        e.show_fim_suggestion(&text, cx);
                    });
                    return;
                }
            }

            match service
                .complete_with_schema(&prefix, &suffix, schema_ctx.as_deref())
                .await
            {
                Ok(raw) => {
                    let text = crate::fim_completion::sanitize_fim_completion(
                        &prefix,
                        &suffix,
                        &raw,
                        prefs.max_suggestion_lines,
                    );
                    if !text.trim().is_empty() {
                        let mut cx = async_cx.clone();
                        let still_valid = weak_self
                            .update(&mut cx, |this, _cx| {
                                if prefs.enable_cache {
                                    this.fim_cache.insert(cache_key.clone(), text.clone());
                                }
                                this.fim_request_token == token
                            })
                            .unwrap_or(false);
                        if still_valid {
                            let mut cx = async_cx.clone();
                            editor_entity.update(&mut cx, |e, cx| {
                                e.show_fim_suggestion(&text, cx);
                            });
                        }
                    }
                }
                Err(_) => {
                    let mut cx = async_cx.clone();
                    editor_entity.update(&mut cx, |e, cx| {
                        e.hide_fim_suggestion(cx);
                    });
                }
            }
        }));
    }

    /// Rough pixel width available to display the AI summary for `tab_idx`:
    /// the editor viewport width (the summary bar spans the same column)
    /// minus the "Update Summary" button and separators. `None` before the
    /// first layout, so callers fall back to the default word budget.
    pub(super) fn ai_summary_display_width(
        &self,
        tab_idx: usize,
        cx: &Context<Self>,
    ) -> Option<f32> {
        let editor_width = self.tabs.get(tab_idx)?.editor.read(cx).viewport_width();
        (editor_width > 0.0).then_some((editor_width - 160.0).max(0.0))
    }

    /// Recompute the ideal long-summary word count from the current query
    /// editor width. Called on every render, which includes every resize.
    /// Only the stored number changes — the next generation run uses the new
    /// budget; nothing is regenerated on the fly.
    pub(super) fn refresh_ai_summary_word_budget(&mut self, cx: &Context<Self>) {
        if let Some(width) = self.ai_summary_display_width(self.active_tab, cx) {
            self.ai_summary_long_word_budget =
                Some(crate::query_ai_summary::word_budget_for_width(width));
        }
    }

    /// Word budget for the next long-summary generation: the budget captured
    /// on the last layout, falling back to a fresh width measurement before
    /// the first render has stored one.
    pub(super) fn ai_summary_word_budget(
        &self,
        tab_idx: usize,
        cx: &Context<Self>,
    ) -> Option<usize> {
        self.ai_summary_long_word_budget.or_else(|| {
            self.ai_summary_display_width(tab_idx, cx)
                .map(crate::query_ai_summary::word_budget_for_width)
        })
    }

    /// Schedule a debounced AI summary refresh for the active tab's SQL,
    /// mirroring the Swift `QueryWorkspaceController.refreshDirtyAISummaries`.
    /// Uses a 5s debounce (vs. the Swift app's 120s/600s polling timers) — the
    /// debounce fires once after the user stops typing for 5 seconds.
    pub(super) fn schedule_ai_summary(&mut self, tab_idx: usize, cx: &mut Context<Self>) {
        if !self.ai_summary_enabled {
            return;
        }
        let tab = match self.tabs.get(tab_idx) {
            Some(t) => t,
            None => return,
        };
        // Gate: check which summaries can run (dirty + throttle).
        let now = Instant::now();
        let run_short = tab
            .ai_summary
            .can_run(crate::query_ai_summary::QueryAISummaryKind::Short, now);
        let run_long = tab
            .ai_summary
            .can_run(crate::query_ai_summary::QueryAISummaryKind::Long, now);
        if !run_short && !run_long {
            return;
        }

        // Cancel any pending debounce.
        self.ai_summary_debounce_task = None;

        let token = self.ai_summary_request_token + 1;
        self.ai_summary_request_token = token;

        let sql = self.sql_for_ai(tab, tab.editor.read(cx).text());
        let language = WrittenLanguage::of(tab.editor.read(cx).database_type());
        // Size the long description to the space that will display it: the
        // budget captured on the last layout (kept fresh across resizes).
        let word_budget = self.ai_summary_word_budget(tab_idx, cx);
        let model = self.ai_summary_model.clone();
        let weak_self = cx.weak_entity();
        let async_cx = cx.to_async();
        let tab_id = tab.id.clone();

        self.ai_summary_debounce_task = Some(cx.spawn(async move |_this, _cx| {
            // Debounce: wait 5s before firing.
            async_cx
                .background_executor()
                .timer(std::time::Duration::from_secs(5))
                .await;

            // Gate: skip if the SQL is empty or just whitespace.
            if sql.trim().is_empty() {
                return;
            }

            // The same runtime Ask, autocomplete and AI review use.
            let base_url = crate::query_ai_summary::local_runtime_base_url();

            // Generate every dirty kind; a failed kind is silently skipped —
            // the summary bar keeps showing the last successful summary.
            let mut generated = Vec::new();
            for (run, kind) in [
                (
                    run_short,
                    crate::query_ai_summary::QueryAISummaryKind::Short,
                ),
                (run_long, crate::query_ai_summary::QueryAISummaryKind::Long),
            ] {
                if !run {
                    continue;
                }
                if let Ok(text) = crate::query_ai_summary::generate_summary_with_budget(
                    &sql,
                    language,
                    kind,
                    &base_url,
                    &model,
                    word_budget,
                )
                .await
                {
                    generated.push((kind, text));
                }
            }
            if generated.is_empty() {
                return;
            }

            let mut cx = async_cx.clone();
            let still_valid = weak_self
                .update(&mut cx, |this, _cx| this.ai_summary_request_token == token)
                .unwrap_or(false);
            if still_valid {
                let mut cx = async_cx.clone();
                let _ = weak_self.update(&mut cx, |this, cx| {
                    // Compute the active connection before the mutable
                    // borrow of `this.tabs` to avoid borrow conflict.
                    let active_conn = this.active_connection_metadata();
                    if let Some(tab) = this.tabs.iter_mut().find(|t| t.id == tab_id) {
                        for (kind, text) in generated {
                            tab.ai_summary.set_summary(kind, text, Instant::now());
                        }
                        // Flush to the metadata store (with resume +
                        // connection metadata). Use the tab's
                        // remembered connection, falling back to active.
                        let connection = tab.pending_resume_connection.clone().or(active_conn);
                        let resume = tab.current_resume_metadata();
                        let key = tab.metadata_key();
                        let record = tab
                            .ai_summary
                            .make_record_with(connection.as_ref(), resume.as_ref());
                        this.ai_summary_metadata.set(key, record);
                        if let Some(path) = crate::query_ai_summary::ai_summary_metadata_file() {
                            let _ = crate::query_ai_summary::QueryAISummaryMetadataStore::save(
                                &this.ai_summary_metadata,
                                &path,
                            );
                        }
                    }
                    cx.notify();
                });
            }
        }));
    }

    /// Force-refresh the AI summary for the active tab, bypassing the
    /// dirty/throttle gate. Mirrors the Swift
    /// `forceRefreshSummaries(for:)` flow.
    pub(super) fn force_ai_summary_refresh(&mut self, cx: &mut Context<Self>) {
        let tab_idx = self.active_tab;
        let (sql, language) = match self.tabs.get(tab_idx) {
            Some(t) => {
                let editor = t.editor.read(cx);
                let language = WrittenLanguage::of(editor.database_type());
                (self.sql_for_ai(t, editor.text()), language)
            }
            None => return,
        };
        if let Some(tab) = self.tabs.get_mut(tab_idx) {
            tab.ai_summary
                .mark_needs_refresh(crate::query_ai_summary::QueryAISummaryKind::Short);
            tab.ai_summary
                .mark_needs_refresh(crate::query_ai_summary::QueryAISummaryKind::Long);
        }

        let token = self.ai_summary_request_token + 1;
        self.ai_summary_request_token = token;

        let tab_id = match self.tabs.get(tab_idx) {
            Some(t) => t.id.clone(),
            None => return,
        };
        let word_budget = self.ai_summary_word_budget(tab_idx, cx);
        let model = self.ai_summary_model.clone();
        let weak_self = cx.weak_entity();
        let async_cx = cx.to_async();

        cx.spawn(async move |_this, _cx| {
            if sql.trim().is_empty() {
                return;
            }
            let base_url = crate::query_ai_summary::local_runtime_base_url();
            let mut generated = Vec::new();
            for kind in [
                crate::query_ai_summary::QueryAISummaryKind::Short,
                crate::query_ai_summary::QueryAISummaryKind::Long,
            ] {
                if let Ok(text) = crate::query_ai_summary::generate_summary_with_budget(
                    &sql,
                    language,
                    kind,
                    &base_url,
                    &model,
                    word_budget,
                )
                .await
                {
                    generated.push((kind, text));
                }
            }
            if !generated.is_empty() {
                let mut cx = async_cx.clone();
                let _ = weak_self.update(&mut cx, |this, cx| {
                    let active_conn = this.active_connection_metadata();
                    if let Some(tab) = this.tabs.iter_mut().find(|t| t.id == tab_id) {
                        for (kind, text) in generated {
                            tab.ai_summary.set_summary(kind, text, Instant::now());
                        }
                        let connection = tab.pending_resume_connection.clone().or(active_conn);
                        let resume = tab.current_resume_metadata();
                        let key = tab.metadata_key();
                        let record = tab
                            .ai_summary
                            .make_record_with(connection.as_ref(), resume.as_ref());
                        this.ai_summary_metadata.set(key, record);
                        if let Some(path) = crate::query_ai_summary::ai_summary_metadata_file() {
                            let _ = crate::query_ai_summary::QueryAISummaryMetadataStore::save(
                                &this.ai_summary_metadata,
                                &path,
                            );
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(super) fn handle_ai_event(
        &mut self,
        _panel: Entity<AiPanel>,
        event: &AiPanelEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            AiPanelEvent::InsertSql(_, _) | AiPanelEvent::InsertName(_) => {
                let (AiPanelEvent::InsertSql(sql, _) | AiPanelEvent::InsertName(sql)) = event
                else {
                    return;
                };
                if let AiPanelEvent::InsertSql(_, written_on) = event
                    && self.refuses_to_insert(self.active_tab, written_on.as_ref(), cx)
                {
                    return;
                }
                if let Some(tab) = self.tabs.get(self.active_tab) {
                    let editor = tab.editor.clone();
                    // Insert at the cursor, which is what "Insert" says and what
                    // the user asked for. `set_text` replaced the whole document
                    // and cleared the undo stack, so accepting an AI suggestion
                    // silently destroyed whatever was already in the tab.
                    editor.update(cx, |e, cx| {
                        e.insert(sql, cx);
                    });
                }
                self.set_status(
                    StatusLevel::Info,
                    crate::localization::text("shell.ai.sql_inserted"),
                );
                cx.notify();
            }
            AiPanelEvent::ReplaceFailingStatement { sql, context } => {
                self.replace_failing_statement(sql.clone(), context.clone(), cx);
            }
            AiPanelEvent::OpenSqlInNewQuery(sql, written_on) => {
                let sql = sql.clone();
                self.on_connection_written_for(written_on.as_ref(), cx, move |app, cx| {
                    app.new_tab(cx, Some(sql));
                    app.set_status(
                        StatusLevel::Info,
                        crate::localization::text("shell.ai.sql_opened_new_query"),
                    );
                    cx.notify();
                });
            }
            AiPanelEvent::OpenSqlAtOffset {
                sql,
                offset,
                written_on,
            } => {
                let (sql, offset) = (sql.clone(), *offset);
                self.on_connection_written_for(written_on.as_ref(), cx, move |app, cx| {
                    app.new_tab(cx, Some(sql));
                    if let Some(tab) = app.tabs.get(app.active_tab) {
                        let editor = tab.editor.clone();
                        editor.update(cx, |editor, cx| {
                            editor.adopt_caret_state(offset, None, cx);
                        });
                    }
                    app.set_status(
                        StatusLevel::Info,
                        crate::localization::text("shell.ai.sql_opened_flagged_offset"),
                    );
                    cx.notify();
                });
            }
            AiPanelEvent::RunSql(sql) => {
                if self.refuses_ai_sql(cx) {
                    return;
                }
                let tool = self.active_tab().is_some_and(|tab| tab.is_tool_tab());
                if tool || self.tab_belongs_elsewhere(self.active_tab, cx) {
                    self.new_tab(cx, Some(sql.clone()));
                }
                let proc_dialect = self.active_proc_dialect();
                if let Some(tab) = self.tabs.get_mut(self.active_tab) {
                    tab.proc_mode.refresh_from_script_for(sql, proc_dialect);
                    let editor = tab.editor.clone();
                    editor.update(cx, |e, cx| {
                        e.set_text(sql, cx);
                    });
                    self.run_ai_sql(cx);
                }
            }
            AiPanelEvent::OpenInlineResultInTab { sql } => {
                if self.refuses_ai_sql(cx) {
                    return;
                }
                self.new_tab(cx, Some(sql.clone()));
                self.run_ai_sql(cx);
            }
            AiPanelEvent::InlineRunRequested { index, sql } => {
                let Some(profile) = self.ai_panel.read(cx).run_profile().cloned() else {
                    self.say_ai_has_no_connection(cx);
                    return;
                };
                let production = self.ai_profile_is_production(cx);
                if let Some(message) = self.inline_reads_blocked_message(Some(&profile)) {
                    self.set_status(StatusLevel::Error, message.clone());
                    self.ai_panel.update(cx, |panel, cx| {
                        panel.set_inline_policy(Some(message), production);
                        cx.notify();
                    });
                } else {
                    let index = *index;
                    let sql = sql.clone();
                    self.ai_panel.update(cx, |panel, cx| {
                        panel.set_inline_policy(None, production);
                        panel.start_inline_run(index, sql, cx);
                    });
                }
            }
            AiPanelEvent::AutoRunRequested { index, sql } => {
                // Production always waits for a click.
                if !self.ai_profile_is_production(cx) {
                    let (index, sql) = (*index, sql.clone());
                    self.ai_panel.update(cx, |panel, cx| {
                        panel.request_inline_run(index, sql, cx);
                    });
                }
            }
            AiPanelEvent::ConvertSelectionForFabric => self.convert_selection_for_fabric(cx),
            AiPanelEvent::ProposeWrite { sql } => {
                if self.refuses_ai_sql(cx) {
                    return;
                }
                let grant = self
                    .active_profile
                    .as_ref()
                    .map(|profile| crate::agent_grant::WriteGrant::new(sql.as_str(), profile));
                self.new_tab(cx, Some(sql.clone()));
                let tab_id = self.tabs.get(self.active_tab).map(|tab| tab.id.clone());
                self.agent_write_grant = tab_id.zip(grant);
                self.execute_query_with_origin(
                    self.active_tab,
                    super::execute::ExecuteOrigin::AgentGrant { sql: sql.clone() },
                    cx,
                );
            }
            AiPanelEvent::ProfileChanged => self.sync_ai_inline_policy(cx),
            AiPanelEvent::RevealSchemaObject { schema, name } => {
                let server_id = self
                    .ai_panel
                    .read(cx)
                    .run_profile()
                    .map(|profile| profile.id.0);
                let revealed = self.sidebar.update(cx, |sidebar, cx| {
                    sidebar.reveal_object(server_id, schema.as_deref(), name, cx)
                });
                if revealed {
                    self.sidebar_visible = true;
                    self.set_status(
                        StatusLevel::Info,
                        crate::localization::format("shell.ai.object_revealed", &[("name", name)]),
                    );
                } else {
                    self.set_status(
                        StatusLevel::Info,
                        crate::localization::format(
                            "shell.ai.object_not_loaded",
                            &[("name", name)],
                        ),
                    );
                }
                cx.notify();
            }
            AiPanelEvent::OpenSchemaObject { schema, name, kind } => {
                self.open_model_object_ddl(schema.clone(), name.clone(), *kind, cx)
            }
            AiPanelEvent::ActiveSectionChanged => self.save_workspace_session(cx),
            AiPanelEvent::NewChat => {
                if let Some(profile) = self.active_profile.clone() {
                    let services = self.services_for_profile(&profile);
                    self.ai_panel.update(cx, |panel, cx| {
                        panel.set_services(services, cx);
                        panel.retarget_profile(profile, cx);
                    });
                }
            }
        }
    }

    pub(super) fn handle_toggle_agent_mode(
        &mut self,
        _action: &ToggleAgentMode,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ai_panel
            .update(cx, |panel, cx| panel.toggle_agent_mode(cx));
    }

    pub(super) fn handle_toggle_ai_panel(
        &mut self,
        _action: &ToggleAiPanel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.ai_visible {
            self.ai_panel
                .update(cx, |panel, cx| panel.dismiss_floating_ui(cx));
            self.restore_workbench_focus(Some(window), cx);
            self.ai_visible = false;
        } else {
            self.sync_ai_panel_context(cx);
            self.select_mid_region_tab(MidRegionTab::Ai, cx);
        }
        self.save_workspace_session(cx);
        cx.notify();
    }

    /// `sql` of `tab` as the AI gets it.
    fn sql_for_ai(&self, tab: &crate::tabs::QueryTab, sql: &str) -> String {
        super::fk_follow::without_followed_keys(Some(tab.editor.entity_id()), sql)
    }

    pub(super) fn sync_ai_panel_context(&mut self, cx: &mut Context<Self>) {
        let selection = self
            .tabs
            .get(self.active_tab)
            .and_then(|tab| {
                let selected = tab.editor.read(cx).selected_text()?;
                Some(self.sql_for_ai(tab, &selected))
            })
            .filter(|text| !text.trim().is_empty());
        let root = self.project_file_picker_root.clone();
        self.sync_ai_inline_policy(cx);
        self.ai_panel.update(cx, |panel, _cx| {
            panel.set_editor_selection(selection);
            panel.set_project_root(root);
        });
    }

    fn sync_ai_inline_policy(&mut self, cx: &mut Context<Self>) {
        let profile = self.ai_panel.read(cx).run_profile().cloned();
        let blocked = self.inline_reads_blocked_message(profile.as_ref());
        let production = self.ai_profile_is_production(cx);
        self.ai_panel.update(cx, |panel, _cx| {
            panel.set_inline_policy(blocked, production);
        });
    }

    /// Whether the connection the AI panel runs its SQL on is production.
    /// That is not always the active tab's. Without a connection the answer
    /// is yes, so nothing runs by itself.
    pub(crate) fn ai_profile_is_production(&self, cx: &gpui::App) -> bool {
        self.ai_panel.read(cx).run_profile().is_none_or(|profile| {
            let store = crate::connection::ConnectionStore::global();
            let saved = saved_profile_for(profile);
            crate::mutation_review::SafetyFeatures::effective_for_profile(
                saved.as_ref().unwrap_or(profile),
                store,
            )
            .is_production
        })
    }

    /// The connection a failed run used, as it is saved now and ready to
    /// use: with its password and the tokens the live copy holds. `None` when
    /// it was deleted, or its tunnel was.
    fn current_profile_for(&self, failed: &ConnectionProfile) -> Option<ConnectionProfile> {
        let active = self.active_profile.as_ref().filter(|p| p.id == failed.id);
        let Some(mut profile) = saved_profile_for(failed) else {
            // Never saved, but still connected.
            let mut profile = active?.clone();
            profile.database = failed.database.clone();
            return Some(profile);
        };
        ConnectionStore::resolve_tunnel_profile(&mut profile).ok()?;
        // A password that cannot be read is reported by the next request.
        if let Ok(hydrated) = crate::sql_credentials::hydrate_profile(profile.clone()) {
            profile = hydrated;
        }
        let live = active.unwrap_or(failed);
        if same_sign_in(live, &profile) {
            profile.runtime_entra_access_token = live.runtime_entra_access_token.clone();
            profile.runtime_cloud_iam_token = live.runtime_cloud_iam_token.clone();
            profile.runtime_database_user = live.runtime_database_user.clone();
        }
        Some(profile)
    }

    fn is_active_connection(&self, profile: &ConnectionProfile) -> bool {
        self.active_profile
            .as_ref()
            .is_some_and(|active| active.id == profile.id && active.database == profile.database)
    }

    pub(super) fn say_ai_has_no_connection(&mut self, cx: &mut Context<Self>) {
        self.set_status(
            StatusLevel::Error,
            crate::localization::text("shell.ai.panel_not_connected"),
        );
        cx.notify();
    }

    /// Calls `then` with the AI panel's connection active, the one its SQL was
    /// written for and shown with. It takes the window there, so it only opens
    /// SQL and never sends any. Without a connection in the panel nothing
    /// happens except a message.
    fn run_on_ai_connection(
        &mut self,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, &ConnectionProfile, &mut Context<Self>) + 'static,
    ) {
        let Some(profile) = self.ai_panel.read(cx).run_profile().cloned() else {
            self.say_ai_has_no_connection(cx);
            return;
        };
        self.run_on_connection(profile, cx, then);
    }

    pub(super) fn run_on_connection(
        &mut self,
        profile: ConnectionProfile,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, &ConnectionProfile, &mut Context<Self>) + 'static,
    ) {
        // This can become the active connection, whose flags every check reads.
        let profile = saved_profile_for(&profile).unwrap_or(profile);
        // A retarget reads a missing database as "whichever is active".
        let connect = profile.database.is_none()
            && self
                .active_profile
                .as_ref()
                .is_some_and(|active| active.id == profile.id)
            && !self.is_active_connection(&profile);
        let target = profile.clone();
        let checked = move |app: &mut Self, cx: &mut Context<Self>| {
            if app.is_active_connection(&target) {
                then(app, &target, cx);
            } else {
                app.say_agent_grant_mismatch();
                cx.notify();
            }
        };
        if connect {
            // The SQL gets a tab of its own; this one keeps its connection.
            let next = super::connection::ConnectionFor::NextTab;
            self.connect_profile_for(next, profile, cx, checked);
        } else {
            self.with_explorer_target_active(Some(profile), cx, checked);
        }
    }

    /// Like [`Self::run_on_ai_connection`] for SQL that is only opened: with
    /// no connection in the panel it still opens.
    fn on_ai_connection(
        &mut self,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, &mut Context<Self>) + 'static,
    ) {
        if self.ai_panel.read(cx).run_profile().is_some() {
            self.run_on_ai_connection(cx, move |app, _, cx| then(app, cx));
        } else {
            then(self, cx);
        }
    }

    /// [`Self::on_ai_connection`], or for SQL of a chat that was saved
    /// elsewhere the connection of that chat. If that one was deleted, nothing
    /// is opened and the person reads why.
    fn on_connection_written_for(
        &mut self,
        written_on: Option<&crate::ai_conversations::WrittenPlace>,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, &mut Context<Self>) + 'static,
    ) {
        let Some(place) = written_on else {
            self.on_ai_connection(cx, then);
            return;
        };
        match place.profile() {
            Some(profile) => {
                self.run_on_connection(profile, cx, move |app, _, cx| then(app, cx));
            }
            None => self.say_connection_of_sql_is_gone(place, cx),
        }
    }

    /// Reuses [`super::execute::run_gate_decision`] so inline SELECTs honour
    /// the same production read-lock as the editor Run path, without editing
    /// execute.rs.
    pub(super) fn inline_reads_blocked_message(
        &self,
        profile: Option<&sqlly_core::ConnectionProfile>,
    ) -> Option<String> {
        let store = crate::connection::ConnectionStore::global();
        match super::execute::run_gate_decision(
            "SELECT 1",
            &super::execute::ExecuteOrigin::AiRun,
            "",
            None,
            profile,
            None,
            store,
            profile.and_then(|profile| self.production_unlock(profile)),
            sqlly_intel::query::safety::Instant::now(),
        ) {
            super::execute::RunGateDecision::BlockProductionReadOnly { message } => Some(message),
            _ => None,
        }
    }

    pub(super) fn handle_generate_sql(
        &mut self,
        _action: &GenerateSql,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sync_ai_panel_context(cx);
        self.ai_panel.update(cx, |p, cx| {
            p.set_active_section(AiSection::GenerateSql, cx);
        });
        self.ai_visible = true;
        cx.notify();
    }

    pub(super) fn handle_ask_schema(
        &mut self,
        _action: &AskSchema,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sync_ai_panel_context(cx);
        self.ai_panel.update(cx, |p, cx| {
            p.set_active_section(AiSection::AskSchema, cx);
        });
        self.ai_visible = true;
        cx.notify();
    }

    pub(super) fn handle_send_selection_to_ai(
        &mut self,
        _action: &SendSelectionToAi,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sync_ai_panel_context(cx);
        let Some(sel) = self
            .tabs
            .get(self.active_tab)
            .and_then(|tab| {
                let selected = tab.editor.read(cx).selected_text()?;
                Some(self.sql_for_ai(tab, &selected))
            })
            .filter(|text| !text.trim().is_empty())
        else {
            self.set_status(
                StatusLevel::Info,
                crate::localization::text("shell.ai.select_sql_first"),
            );
            cx.notify();
            return;
        };
        let tab = self.tabs.get(self.active_tab);
        let language = tab.map_or_else(Default::default, |tab| {
            WrittenLanguage::of(tab.editor.read(cx).database_type())
        });
        const MAX_SQL: usize = 4_000;
        let mut bounded: String = sel.chars().take(MAX_SQL).collect();
        if sel.chars().count() > MAX_SQL {
            bounded.push_str(&crate::localization::text("shell.ai.truncated_sql_comment"));
        }
        let root = self.project_file_picker_root.clone();
        self.ai_panel.update(cx, |panel, cx| {
            panel.set_editor_selection(Some(sel.clone()));
            panel.set_project_root(root);
            let question = match language {
                WrittenLanguage::Sql => crate::localization::format(
                    "shell.ai.explain_selection_prompt",
                    &[("sql", &bounded)],
                ),
                other => crate::localization::format(
                    "shell.ai.explain_selection_in_prompt",
                    &[("language", other.name()), ("query", bounded.as_str())],
                ),
            };
            panel.open_ask_with_prompt(
                crate::ai_history_prompt::AiPrompt::about_selection(question),
                cx,
            );
        });
        self.ai_visible = true;
        cx.notify();
    }

    /// Seeds the AI drawer with a request to convert the selected script for
    /// the connected Fabric warehouse or endpoint. Nothing is sent until the
    /// user sends the prompt.
    pub(super) fn convert_selection_for_fabric(&mut self, cx: &mut Context<Self>) {
        // A script cut in the middle would come back looking complete.
        const MAX_SCRIPT_CHARS: usize = 12_000;
        self.sync_ai_panel_context(cx);
        let Some(mode) = self
            .active_profile
            .as_ref()
            .and_then(sqlly_services::fabric_ai::fabric_sql_mode)
        else {
            return;
        };
        let selection = self
            .tabs
            .get(self.active_tab)
            .and_then(|tab| {
                let selected = tab.editor.read(cx).selected_text()?;
                Some(self.sql_for_ai(tab, &selected))
            })
            .filter(|text| !text.trim().is_empty());
        let problem = match &selection {
            None => Some(crate::localization::text("shell.ai.select_sql_first")),
            Some(sql) if sql.chars().count() > MAX_SCRIPT_CHARS => {
                Some(crate::localization::format(
                    "shell.ai.fabric_script_too_long",
                    &[("limit", &MAX_SCRIPT_CHARS.to_string())],
                ))
            }
            Some(_) => None,
        };
        if let Some(problem) = problem {
            self.set_status(StatusLevel::Info, problem);
            cx.notify();
            return;
        }
        let prompt = crate::ai_history_prompt::AiPrompt::about_selection(
            sqlly_services::fabric_ai::convert_script_prompt(
                mode,
                selection.as_deref().unwrap_or_default(),
            ),
        );
        self.ai_panel
            .update(cx, |panel, cx| panel.open_ask_with_prompt(prompt, cx));
        cx.notify();
    }

    /// Open the AI drawer seeded with a plain-language "explain this error"
    /// prompt for the most recent failed query. No-op with no recorded error.
    pub(super) fn handle_explain_last_error(&mut self, cx: &mut Context<Self>) {
        let Some(mut failure) = self.last_query_error.clone() else {
            self.set_status(
                StatusLevel::Info,
                crate::localization::text("shell.ai.no_recent_error"),
            );
            cx.notify();
            return;
        };
        // A notebook cell's error is explained in the notebook, by an AI
        // cell aimed at the failed cell, so its fix can be proposed as an
        // edit to that cell.
        if let Some(nb) = self
            .tab_index_by_id(&failure.tab_id)
            .and_then(|index| self.tabs.get(index))
            .and_then(|tab| tab.notebook.clone())
            && let Some(cell) = nb.read(cx).last_failed_cell()
        {
            nb.update(cx, |nb, cx| nb.explain_with_ai(&cell, cx));
            return;
        }
        // The SQL comes from the recorded failure, not the active editor: the
        // user may have switched tabs or edited since, and the prompt must not
        // assert that unrelated SQL produced this error. The fix context is
        // captured NOW, bound to the failing tab, and travels with the
        // conversation; with the tab gone there is nothing to replace into,
        // so the conversation is explain-only.
        // The database may quote a stored value in its error; a masked one is
        // not for the AI provider.
        let masking = failure.source.masking();
        let engine = failure.source.only_engine();
        let tab = self.tab_index_by_id(&failure.tab_id);
        let editor = tab.and_then(|index| Some(self.tabs.get(index)?.editor.entity_id()));
        let followed = super::fk_follow::followed_values(editor, &failure.sql);
        let sql = super::fk_follow::without(&followed, &failure.sql);
        let error = super::fk_follow::without(&followed, &failure.error);
        let error = crate::ai_history_prompt::MaskedText::on(engine, &masking, &sql, &error);
        failure.error = error.to_string();
        // The context quotes the statement as it ran, with a followed key.
        let context = (sql == failure.sql)
            .then(|| self.error_fix_context_for(&failure, cx))
            .flatten();
        let target = self
            .current_profile_for(&failure.profile)
            .map(|profile| (self.services_for_profile(&profile), profile));
        self.ai_panel.update(cx, |p, cx| {
            if let Some((services, profile)) = target {
                p.set_services(services, cx);
                p.retarget_profile(profile, cx);
            }
            p.open_explain_error(&error, &sql, context, cx)
        });
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(index) = tab {
            self.attach_catalog_facts(index, sql, cx);
        }
        self.ai_visible = true;
        cx.notify();
    }

    /// Bind a recorded failure to its tab: the run region, the tab's run
    /// generation, and the failing statement's span, as of right now.
    fn error_fix_context_for(
        &self,
        failure: &LastQueryError,
        cx: &mut Context<Self>,
    ) -> Option<ErrorFixContext> {
        let index = self.tab_index_by_id(&failure.tab_id)?;
        let tab = self.tabs.get(index)?;
        if tab.snapshot_only || tab.is_tool_tab() || tab.notebook.is_some() {
            return None;
        }
        let db_type = tab.editor.read(cx).database_type();
        let statement_span =
            failing_statement_span(&failure.sql, &failure.error, db_type, tab_auto_wrap(tab));
        Some(ErrorFixContext {
            tab_id: failure.tab_id.clone(),
            error: failure.error.clone(),
            run_sql: failure.sql.clone(),
            last_executed_span: tab.last_executed_span,
            run_generation: tab.results.read(cx).run_generation(),
            statement_span,
        })
    }

    /// "Replace failing statement" on an AI error-fix answer: swap the failing
    /// statement in its originating tab for the AI's fixed SQL as ONE
    /// undoable edit, then select the new text so the change is visible.
    /// Works only from the context captured when the conversation started,
    /// and only in that tab. When the statement cannot be located honestly
    /// (the text drifted, or the engine reported no position) the fix is
    /// inserted at that tab's caret with the reason stated; when the tab is
    /// gone or has run again since, nothing is changed and the fix is
    /// disarmed.
    fn replace_failing_statement(
        &mut self,
        fixed_sql: String,
        context: ErrorFixContext,
        cx: &mut Context<Self>,
    ) {
        let fixed = fixed_sql_for_replacement(&fixed_sql);
        let disarm = |this: &mut Self, level: StatusLevel, note: &str, cx: &mut Context<Self>| {
            this.ai_panel.update(cx, |p, cx| p.disarm_error_fix(cx));
            this.set_status(level, note.to_string());
            cx.notify();
        };
        let Some(index) = self.tab_index_by_id(&context.tab_id) else {
            disarm(
                self,
                StatusLevel::Info,
                crate::localization::text("shell.ai.fix_tab_closed").as_str(),
                cx,
            );
            return;
        };
        let Some(tab) = self.tabs.get(index) else {
            return;
        };
        if tab.snapshot_only || tab.is_tool_tab() || tab.notebook.is_some() {
            disarm(
                self,
                StatusLevel::Info,
                crate::localization::text("shell.ai.fix_not_editable").as_str(),
                cx,
            );
            return;
        }
        if tab.results.read(cx).run_generation() != context.run_generation {
            disarm(
                self,
                StatusLevel::Info,
                crate::localization::text("shell.ai.fix_stale_run").as_str(),
                cx,
            );
            return;
        }
        let editor = tab.editor.clone();
        // The tab may belong to another connection by now.
        if self.refuses_to_insert(index, None, cx) {
            return;
        }
        if index != self.active_tab {
            self.activate_tab_for_ai_fix(index, cx);
        }
        if fixed.is_empty() {
            self.set_status(
                StatusLevel::Info,
                crate::localization::text("shell.ai.fix_empty_sql"),
            );
            cx.notify();
            return;
        }
        let (buffer, db_type) = {
            let e = editor.read(cx);
            (e.text().to_string(), e.database_type())
        };
        let Some((start, end, whole_run)) =
            ai_fix_replacement_plan(&buffer, &context, &fixed, db_type)
        else {
            editor.update(cx, |e, cx| e.insert(&fixed, cx));
            let key = if context.statement_span.is_none() {
                "shell.ai.fix_missing_position"
            } else {
                "shell.ai.fix_changed_statement"
            };
            self.set_status(StatusLevel::Info, crate::localization::text(key));
            cx.notify();
            return;
        };
        // `replace_document` makes the swap ONE undoable edit (Ctrl+Z brings
        // the old statement back) and emits no Change event, so drive what a
        // typed edit would: dirty flag, proc-mode rescan, session autosave.
        let mut new_text = String::with_capacity(buffer.len() - (end - start) + fixed.len());
        new_text.push_str(&buffer[..start]);
        new_text.push_str(&fixed);
        new_text.push_str(&buffer[end..]);
        let proc_dialect = sqlly_services::proc_dialect(db_type);
        if let Some(tab) = self.tabs.get_mut(index) {
            tab.proc_mode
                .refresh_from_script_for(&new_text, proc_dialect);
            tab.dirty = true;
        }
        // `fixed` is already `\n`-normalized, like the stored document, so
        // this offset lands exactly on the end of the inserted text.
        let select_end = start + fixed.len();
        editor.update(cx, |e, cx| {
            e.replace_document(new_text, cx);
            e.adopt_caret_state(select_end, Some(start), cx);
        });
        self.schedule_session_autosave(cx);
        // Applied: the context's offsets no longer describe the buffer.
        self.ai_panel.update(cx, |p, cx| p.disarm_error_fix(cx));
        self.set_status(
            StatusLevel::Success,
            if whole_run {
                crate::localization::text("shell.ai.fix_replaced_whole_run")
            } else {
                crate::localization::text("shell.ai.fix_replaced_statement")
            },
        );
        cx.notify();
    }

    pub(super) fn activate_tab_for_ai_fix(&mut self, index: usize, cx: &mut Context<Self>) {
        self.active_tab = index;
        self.record_tab_activation(index);
        self.retarget_same_buffer_view(cx);
        self.sync_toolbar_to_active_tab();
        self.sync_connection_to_active_tab(cx);
    }

    /// Open the AI drawer seeded with a digest of the captured execution plan
    /// (findings + expensive operators) and a request to explain it. No-op when
    /// no plan has been captured for the active tab.
    pub(super) fn handle_explain_plan_with_ai(&mut self, cx: &mut Context<Self>) {
        let prompt = self.tabs.get(self.active_tab).and_then(|t| {
            let results = t.results.read(cx);
            let prompt = results.ai_plan_explain_prompt(cx)?;
            let editor = Some(t.editor.entity_id());
            let sql = results.plan_sql().unwrap_or_default();
            let followed = super::fk_follow::followed_values(editor, sql);
            let followed: Vec<&str> = followed.iter().map(String::as_str).collect();
            Some(prompt.without_values(&followed))
        });
        #[cfg(not(target_arch = "wasm32"))]
        let sql = self.tabs.get(self.active_tab).and_then(|tab| {
            let of_plan = tab.results.read(cx).plan_sql().map(str::to_string);
            let sql = of_plan.or_else(|| tab.last_run_sql.clone())?;
            // The facts go to the AI provider: no followed key in them.
            let followed = super::fk_follow::followed_values(Some(tab.editor.entity_id()), &sql);
            Some(super::fk_follow::without(&followed, &sql))
        });
        let Some(prompt) = prompt else {
            self.set_status(
                StatusLevel::Info,
                crate::localization::text("shell.ai.capture_plan_first"),
            );
            cx.notify();
            return;
        };
        self.ai_panel
            .update(cx, |p, cx| p.open_ask_with_prompt(prompt, cx));
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(sql) = sql {
            self.attach_catalog_facts(self.active_tab, sql, cx);
        }
        self.ai_visible = true;
        cx.notify();
    }

    /// Open the AI drawer seeded with context from the active tab's most
    /// recent query run, including live error text and plan digest when present.
    pub(super) fn handle_analyze_last_run_with_ai(&mut self, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(self.active_tab) else {
            self.set_status(
                StatusLevel::Info,
                crate::localization::text("shell.ai.no_active_query"),
            );
            cx.notify();
            return;
        };
        let results = tab.results.read(cx);
        let ran = tab.last_run_sql.is_some() || results.run_generation() > 0;
        // Everything below is about this one run, whichever is on screen.
        let run = results.current_run_facts();
        let sql = run.source.sql().or(tab.last_run_sql.as_deref());
        let sql = sql.filter(|sql| ran && !sql.trim().is_empty());
        let Some(sql) = sql.map(str::to_string) else {
            self.set_status(
                StatusLevel::Info,
                crate::localization::text("shell.ai.run_query_first"),
            );
            cx.notify();
            return;
        };
        let masking = run.source.masking();
        let followed = super::fk_follow::followed_values(Some(tab.editor.entity_id()), &sql);
        let error = run.error.as_deref().map(|error| {
            let known = super::fk_follow::without(&followed, &sql);
            let error = super::fk_follow::without(&followed, error);
            let engine = run.source.only_engine();
            crate::ai_history_prompt::MaskedText::on(engine, &masking, &known, &error)
        });
        let outcome = if error.is_some() {
            "failed"
        } else if results.is_running() {
            "unknown"
        } else {
            "succeeded"
        };
        // The run may be of other connections than the active one.
        let store = ConnectionStore::global();
        let ran_on: Vec<_> = run
            .source
            .connections()
            .into_iter()
            .filter_map(|id| {
                let active = self.active_profile.clone().filter(|own| own.id.0 == id);
                active.or_else(|| store.list().into_iter().find(|own| own.id.0 == id))
            })
            .collect();
        let names: Vec<&str> = ran_on.iter().map(|own| own.name.as_str()).collect();
        let server = if names.is_empty() {
            "unknown".to_string()
        } else {
            names.join(", ")
        };
        let only = ran_on.first().filter(|_| ran_on.len() == 1);
        let database = only.and_then(|own| own.database.as_deref());
        let engine = run
            .source
            .only_engine()
            .or(only.map(|own| own.database_type));
        #[cfg(not(target_arch = "wasm32"))]
        use std::time::SystemTime;
        #[cfg(target_arch = "wasm32")]
        use web_time::SystemTime;
        let started = run
            .started
            .and_then(|at| at.duration_since(SystemTime::UNIX_EPOCH).ok())
            .and_then(|at| chrono::DateTime::from_timestamp_millis(at.as_millis() as i64))
            .unwrap_or_else(chrono::Utc::now);
        let timestamp = started.format("%Y-%m-%dT%H:%M:%SZ").to_string();
        let same_statement = results
            .plan_sql()
            .is_some_and(|planned| planned.trim() == sql.trim());
        let plan_digest = results
            .ai_plan_explain_prompt(cx)
            .filter(|_| same_statement)
            .map(|prompt| {
                let followed: Vec<&str> = followed.iter().map(String::as_str).collect();
                prompt.without_values(&followed)
            });
        let input = crate::ai_history_prompt::HistoryAnalysisInput {
            sql: &sql,
            engine,
            server: &server,
            database,
            timestamp: &timestamp,
            duration_ms: run.elapsed_ms,
            outcome,
            rows_affected: Some(run.rows as u64),
            error_text: error.as_ref(),
            plan_digest: plan_digest.as_ref(),
        };
        let prompt = crate::ai_history_prompt::build_history_analysis_prompt(&input);
        self.ai_panel
            .update(cx, |p, cx| p.open_ask_with_prompt(prompt, cx));
        #[cfg(not(target_arch = "wasm32"))]
        self.attach_catalog_facts(self.active_tab, sql, cx);
        self.ai_visible = true;
        cx.notify();
    }

    /// Precompute the AI cache and vector embeddings for the active connection's
    /// catalog, then report the embedding counts. Long-running and cancellable
    /// by disconnecting; needs a connected profile.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn handle_build_ai_catalog(&mut self, cx: &mut Context<Self>) {
        let Some(profile) = self.active_profile.clone() else {
            self.set_status(
                StatusLevel::Info,
                crate::localization::text("shell.ai.connect_build_catalog"),
            );
            cx.notify();
            return;
        };
        let services = self.services_for_profile(&profile);
        self.set_status(
            StatusLevel::Info,
            crate::localization::text("shell.ai.building_catalog"),
        );
        cx.notify();

        let (tx, rx) = tokio::sync::oneshot::channel();
        cx.background_spawn(async move {
            crate::tokio_handle()
                .spawn(async move {
                    let result = match services.catalog.build_ai_cache(&profile).await {
                        Ok(()) => services
                            .catalog
                            .build_embeddings(&profile)
                            .await
                            .map_err(|e| e.to_string()),
                        Err(e) => Err(e.to_string()),
                    };
                    let _ = tx.send(result);
                })
                .await
                .ok();
        })
        .detach();

        let mut async_cx = cx.to_async();
        let weak_self = cx.weak_entity();
        cx.spawn(async move |_this, _cx| {
            if let Ok(result) = rx.await {
                weak_self
                    .update(&mut async_cx, |this, cx| {
                        match result {
                            Ok(report) => this.set_status(
                                StatusLevel::Success,
                                crate::localization::format(
                                    "shell.ai.catalog_built",
                                    &[
                                        ("embedded", &report.embedded.to_string()),
                                        ("processed", &report.processed.to_string()),
                                        ("failed", &report.failed.to_string()),
                                        ("stale", &report.remaining_stale.to_string()),
                                    ],
                                ),
                            ),
                            Err(error) => this.set_status(
                                StatusLevel::Error,
                                crate::localization::format(
                                    "shell.ai.catalog_build_failed",
                                    &[("error", &crate::ai_send_preview::in_app_language(error))],
                                ),
                            ),
                        }
                        cx.notify();
                    })
                    .ok();
            }
        })
        .detach();
    }

    /// Wipe all AI-derived catalog data (cards + embeddings) for the active
    /// connection, keeping structural catalog knowledge. Needs a connected
    /// profile.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn handle_invalidate_ai_data(&mut self, cx: &mut Context<Self>) {
        let Some(profile) = self.active_profile.clone() else {
            self.set_status(
                StatusLevel::Info,
                crate::localization::text("shell.ai.connect_clear_data"),
            );
            cx.notify();
            return;
        };
        let services = self.services_for_profile(&profile);
        self.set_status(
            StatusLevel::Info,
            crate::localization::text("shell.ai.clearing_catalog"),
        );
        cx.notify();

        let (tx, rx) = tokio::sync::oneshot::channel();
        cx.background_spawn(async move {
            crate::tokio_handle()
                .spawn(async move {
                    let result = services
                        .catalog
                        .invalidate_ai_cache(&profile)
                        .await
                        .map_err(|e| e.to_string());
                    let _ = tx.send(result);
                })
                .await
                .ok();
        })
        .detach();

        let mut async_cx = cx.to_async();
        let weak_self = cx.weak_entity();
        cx.spawn(async move |_this, _cx| {
            if let Ok(result) = rx.await {
                weak_self
                    .update(&mut async_cx, |this, cx| {
                        match result {
                            Ok(report) => this.set_status(
                                StatusLevel::Success,
                                crate::localization::format(
                                    "shell.ai.data_cleared",
                                    &[
                                        ("cards", &report.invalidated.to_string()),
                                        ("embeddings", &report.embeddings_deleted.to_string()),
                                    ],
                                ),
                            ),
                            Err(error) => this.set_status(
                                StatusLevel::Error,
                                crate::localization::format(
                                    "shell.ai.clear_failed",
                                    &[("error", &error)],
                                ),
                            ),
                        }
                        cx.notify();
                    })
                    .ok();
            }
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::session_restore_tests::{SessionFileGuard, open_app};
    use crate::workspace_session::WorkspaceSession;

    /// Port 9 refuses, so nothing in these tests reaches a database.
    fn connection(name: &str, production: bool) -> ConnectionProfile {
        let secret = sqlly_core::SecretRef {
            provider: sqlly_core::SecretProvider::InMemory,
            key: "k".to_string(),
        };
        let mut profile = ConnectionProfile::sql_login(name, "127.0.0.1", "sa", secret);
        profile.port = 9;
        profile.database = Some(name.to_string());
        profile.production_override = production.then_some(true);
        profile
    }

    #[gpui::test]
    fn production_is_judged_by_the_ai_panels_own_connection(cx: &mut gpui::TestAppContext) {
        let _guard = SessionFileGuard::with(&WorkspaceSession::new());
        let (app, cx) = open_app(cx);
        cx.run_until_parked();
        let _runtime = crate::tokio_handle().enter();
        let (dev, prod) = (connection("dev", false), connection("prod", true));
        for (active, panel, expected) in [(&dev, &prod, true), (&prod, &dev, false)] {
            cx.update(|_, cx| {
                app.update(cx, |app, cx| {
                    app.active_profile = Some(active.clone());
                    app.ai_panel.update(cx, |p, cx| {
                        p.retarget_profile(panel.clone(), cx);
                    });
                    assert_eq!(app.ai_profile_is_production(cx), expected);
                })
            });
            cx.run_until_parked();
            // The panel's change alone brought its policy up to date.
            app.read_with(cx, |app, cx| {
                let (blocked, production) = app.ai_panel.read(cx).inline_policy_for_test();
                assert_eq!(production, expected);
                assert_eq!(
                    blocked,
                    app.inline_reads_blocked_message(Some(panel)).as_ref()
                );
            });
        }
        cx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.ai_panel.update(cx, |p, cx| p.set_profile(None, cx));
                assert!(app.ai_profile_is_production(cx), "nothing runs by itself");
            })
        });
    }

    /// A change is not sent to a server that the window does not show. Opened
    /// in a new query, the SQL is on the panel's connection.
    #[gpui::test]
    fn a_proposed_write_stays_off_other_connections(cx: &mut gpui::TestAppContext) {
        let _guard = SessionFileGuard::with(&WorkspaceSession::new());
        let (app, cx) = open_app(cx);
        cx.run_until_parked();
        let _runtime = crate::tokio_handle().enter();
        let (active, shown) = (connection("active", false), connection("shown", false));
        let sql = "UPDATE dbo.t SET x = 1 WHERE id = 1".to_string();
        cx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.active_profile = Some(active.clone());
                let panel = app.ai_panel.clone();
                let tabs = app.tabs.len();
                for on in [None, Some(shown.clone())] {
                    panel.update(cx, |p, cx| p.set_profile(on, cx));
                    let propose = AiPanelEvent::ProposeWrite { sql: sql.clone() };
                    app.handle_ai_event(panel.clone(), &propose, cx);
                    assert_eq!(app.tabs.len(), tabs);
                    assert!(app.agent_write_grant.is_none());
                    assert_eq!(app.active_profile.as_ref().map(|p| p.id), Some(active.id));
                }
                app.handle_ai_event(
                    panel,
                    &AiPanelEvent::OpenSqlInNewQuery(sql.clone(), None),
                    cx,
                );
            })
        });
        cx.run_until_parked();
        app.read_with(cx, |app, cx| {
            assert_eq!(app.active_profile.as_ref().map(|p| p.id), Some(shown.id));
            let tab = &app.tabs[app.active_tab];
            assert_eq!(tab.editor.read(cx).text(), sql);
            let target = tab.connection_target.as_ref().expect("the tab is pinned");
            assert_eq!(target.profile_id, shown.id.0);
            assert_eq!(target.database.as_deref(), Some("shown"));
        });
    }

    fn store(dir: &tempfile::TempDir) -> crate::connection::TestStoreGuard {
        crate::connection::TestStoreGuard::with(ConnectionStore::from_path(
            dir.path().join("connections.json"),
        ))
    }

    /// The window is on the panel's connection, the tab in front is not.
    #[gpui::test]
    fn ai_sql_never_runs_on_another_connection_of_the_tab(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let _store = store(&dir);
        let _guard = SessionFileGuard::with(&WorkspaceSession::new());
        let (app, cx) = open_app(cx);
        cx.run_until_parked();
        let _runtime = crate::tokio_handle().enter();
        let (own, shown) = (connection("own", false), connection("shown", false));
        ConnectionStore::global().add(own.clone());
        ConnectionStore::global().add(shown.clone());
        let (before, text) = cx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.active_profile = Some(shown.clone());
                let panel = app.ai_panel.clone();
                panel.update(cx, |p, cx| p.retarget_profile(shown.clone(), cx));
                let tab = &mut app.tabs[app.active_tab];
                tab.connection_target = Some(crate::tabs::TabConnectionTarget {
                    profile_id: own.id.0,
                    database: own.database.clone(),
                });
                let before = (tab.id.clone(), tab.editor.read(cx).text().to_string());
                let sql = "SELECT 1 AS from_ai".to_string();
                app.handle_ai_event(panel, &AiPanelEvent::RunSql(sql), cx);
                before
            })
        });
        cx.run_until_parked();
        app.read_with(cx, |app, cx| {
            let old = app.tabs.iter().find(|tab| tab.id == before).unwrap();
            assert_eq!(old.editor.read(cx).text(), text);
            let pin = old.connection_target.as_ref().unwrap();
            assert_eq!(pin.profile_id, own.id.0);
            let new = &app.tabs[app.active_tab];
            assert_ne!(new.id, before);
            assert_eq!(new.editor.read(cx).text(), "SELECT 1 AS from_ai");
            let pin = new.connection_target.as_ref().unwrap();
            assert_eq!(pin.profile_id, shown.id.0);
        });
    }

    /// Marks the saved connection as production, on another database.
    fn mark_production(profile: &ConnectionProfile) {
        let mut edited = profile.clone();
        edited.production_override = Some(true);
        edited.block_all_but_select = true;
        edited.database = Some("elsewhere".to_string());
        ConnectionStore::global().update(profile.id.0, edited);
    }

    #[gpui::test]
    fn explaining_an_error_uses_the_connection_as_saved_now(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let _store = store(&dir);
        let _guard = SessionFileGuard::with(&WorkspaceSession::new());
        let (app, cx) = open_app(cx);
        cx.run_until_parked();
        let _runtime = crate::tokio_handle().enter();
        let (failed, other) = (connection("failed", false), connection("other", false));
        ConnectionStore::global().add(failed.clone());
        ConnectionStore::global().add(other.clone());
        cx.update(|_, cx| {
            app.update(cx, |app, cx| {
                let mut ran = failed.clone();
                ran.runtime_entra_access_token = Some("token".to_string());
                app.last_query_error = Some(LastQueryError {
                    error: "Invalid column name 'x'.".to_string(),
                    sql: "SELECT x".to_string(),
                    tab_id: app.tabs[app.active_tab].id.clone(),
                    profile: ran,
                    source: Default::default(),
                });
                mark_production(&failed);
                app.handle_explain_last_error(cx);
                let panel = app.ai_panel.read(cx).run_profile().expect("a target");
                assert_eq!(panel.id, failed.id);
                assert!(panel.block_all_but_select);
                assert_eq!(panel.database.as_deref(), Some("failed"));
                assert_eq!(panel.runtime_entra_access_token.as_deref(), Some("token"));
                assert!(app.ai_profile_is_production(cx));

                // Deleted since: the panel stays where it is.
                app.ai_panel
                    .update(cx, |p, cx| p.set_profile(Some(other.clone()), cx));
                ConnectionStore::global().remove(failed.id.0);
                app.handle_explain_last_error(cx);
                let panel = app.ai_panel.read(cx).run_profile().expect("a target");
                assert_eq!(panel.id, other.id);
            })
        });
    }

    #[gpui::test]
    fn ai_sql_never_connects_with_flags_from_before_an_edit(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let _store = store(&dir);
        let _guard = SessionFileGuard::with(&WorkspaceSession::new());
        let (app, cx) = open_app(cx);
        cx.run_until_parked();
        // As in the app, where the main thread never leaves the runtime: what
        // the connection starts may still run when the test is over.
        std::mem::forget(crate::tokio_handle().enter());
        let (active, shown) = (connection("active", false), connection("shown", false));
        ConnectionStore::global().add(shown.clone());
        cx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.active_profile = Some(active.clone());
                app.ai_panel
                    .update(cx, |p, cx| p.retarget_profile(shown.clone(), cx));
                mark_production(&shown);
                assert!(app.ai_profile_is_production(cx));
                app.run_on_ai_connection(cx, |_, _, _| {});
            })
        });
        cx.run_until_parked();
        app.read_with(cx, |app, _| {
            let now = app.active_profile.as_ref().expect("connected");
            assert_eq!(now.id, shown.id);
            assert!(now.block_all_but_select);
            assert_eq!(now.database.as_deref(), Some("shown"));
        });
    }

    const TDS: sqlly_core::DatabaseType = sqlly_core::DatabaseType::SqlServer;
    const PG: sqlly_core::DatabaseType = sqlly_core::DatabaseType::Postgres;
    const MYSQL: sqlly_core::DatabaseType = sqlly_core::DatabaseType::MySql;

    fn range_of(haystack: &str, needle: &str) -> (usize, usize) {
        let start = haystack.find(needle).unwrap();
        (start, start + needle.len())
    }

    #[test]
    fn fixed_sql_trims_and_drops_one_terminator() {
        assert_eq!(fixed_sql_for_replacement("  SELECT 2;  "), "SELECT 2");
        assert_eq!(fixed_sql_for_replacement("SELECT 2"), "SELECT 2");
        assert_eq!(
            fixed_sql_for_replacement("UPDATE t SET x = 1;\nSELECT 2;\n"),
            "UPDATE t SET x = 1;\nSELECT 2"
        );
        assert_eq!(fixed_sql_for_replacement("   "), "");
    }

    #[test]
    fn region_prefers_the_recorded_run_span() {
        let buffer = "SELECT 1;\nSELECT 1;";
        // Two identical copies: without the recorded span this is drift, with
        // it the second copy is found precisely.
        assert_eq!(ai_fix_region_start(buffer, "SELECT 1;", None), None);
        assert_eq!(
            ai_fix_region_start(buffer, "SELECT 1;", Some((10, 19))),
            Some(10)
        );
    }

    #[test]
    fn region_detects_edits_inside_and_above_the_run() {
        let run = "SELECT id FORM users;";
        let buffer = format!("-- header\n{run}\n");
        // An edit above the run shifts offsets but the text is still findable.
        assert_eq!(
            ai_fix_region_start(&buffer, run, Some((0, run.len()))),
            Some("-- header\n".len()),
            "stale span falls through to unique containment"
        );
        // An edit inside the statement hides the run text entirely.
        let edited = buffer.replace("FORM", "FROM");
        assert_eq!(ai_fix_region_start(&edited, run, None), None);
        assert!(ai_fix_region_start("", run, None).is_none());
        assert!(ai_fix_region_start(&buffer, "", None).is_none());
    }

    #[test]
    fn tds_error_line_expands_to_the_failing_statement() {
        let run_sql = "SELECT 1;\nSELECT Nmae FROM users;\nSELECT 3;";
        let error = "Msg 207, Level 16, State 1, Line 2\nInvalid column name 'Nmae'.";
        let (start, end) = failing_statement_span(run_sql, error, TDS, false).unwrap();
        // The slice excludes the terminator: replacing it leaves the original
        // `;` in place.
        assert_eq!(&run_sql[start..end], "SELECT Nmae FROM users");
        assert_eq!(&run_sql[end..end + 1], ";");
    }

    #[test]
    fn tds_span_respects_go_batches() {
        let run_sql = "SELECT 1\nGO\nSELECT Nmae FROM t\nGO\nSELECT 3";
        let error = "Msg 207, Level 16, State 1, Line 3\nInvalid column name 'Nmae'.";
        let (start, end) = failing_statement_span(run_sql, error, TDS, false).unwrap();
        assert_eq!(&run_sql[start..end], "SELECT Nmae FROM t");
    }

    #[test]
    fn pg_position_maps_to_statement() {
        let run_sql = "SELECT 1;\nSELECT * FROM nowhere_table;\nSELECT 3;";
        let at = run_sql.find("nowhere_table").unwrap() + 1; // POSITION is 1-based
        let error = format!("relation \"nowhere_table\" does not exist\nPOSITION: {at}");
        let (start, end) = failing_statement_span(run_sql, &error, PG, false).unwrap();
        assert_eq!(&run_sql[start..end], "SELECT * FROM nowhere_table");
    }

    #[test]
    fn mysql_line_maps_to_statement() {
        let run_sql = "SELECT 1;\nSELECT a FORM t;\nSELECT 3;";
        let error =
            "ERROR 1064 (42000): You have an error in your SQL syntax near 'FORM t' at line 2";
        let (start, end) = failing_statement_span(run_sql, error, MYSQL, false).unwrap();
        assert_eq!(&run_sql[start..end], "SELECT a FORM t");
    }

    #[test]
    fn comment_above_the_statement_survives_the_span() {
        let run_sql = "SELECT 1;\n-- daily revenue\nSELECT revenu FROM sales;\nSELECT 3;";
        let error = "Msg 207, Level 16, State 1, Line 3\nInvalid column name 'revenu'.";
        let (start, end) = failing_statement_span(run_sql, error, TDS, false).unwrap();
        assert_eq!(&run_sql[start..end], "SELECT revenu FROM sales");
        let replaced = format!(
            "{}SELECT revenue FROM sales{}",
            &run_sql[..start],
            &run_sql[end..]
        );
        assert!(replaced.contains("-- daily revenue\nSELECT revenue FROM sales;"));
    }

    fn context(run_sql: &str, error: &str, db: sqlly_core::DatabaseType) -> ErrorFixContext {
        ErrorFixContext {
            tab_id: "tab-1".into(),
            error: error.into(),
            run_sql: run_sql.into(),
            last_executed_span: None,
            run_generation: 3,
            statement_span: failing_statement_span(run_sql, error, db, false),
        }
    }

    #[test]
    fn a_failing_dax_query_is_replaced_with_its_define() {
        const MODEL: sqlly_core::DatabaseType = sqlly_core::DatabaseType::AnalysisServices;
        let one = "DEFINE VAR a = 'Sales'\nEVALUATE a";
        let two = "EVALUATE {Nope}";
        let run = format!("{one}\n;\n{two}");
        let span = |error: &str, run: &str| {
            failing_statement_span(run, error, MODEL, false).map(|(a, b)| run[a..b].to_string())
        };
        assert_eq!(
            span("Query (4, 11) Cannot find 'Nope'.", &run).as_deref(),
            Some(two)
        );
        assert_eq!(span("Query (2, 10) Bad.", &run).as_deref(), Some(one));
        // Without a place it is only certain when there is one query.
        assert_eq!(span("Bad.", &run), None);
        assert_eq!(span("Bad.", one).as_deref(), Some(one));
        let ctx = context(&run, "Query (4, 11) Cannot find 'Nope'.", MODEL);
        let (start, end, whole) =
            ai_fix_replacement_plan(&run, &ctx, "EVALUATE {1}", MODEL).unwrap();
        assert_eq!((&run[start..end], whole), (two, false));
    }

    #[test]
    fn full_replacement_range_composes_region_and_statement() {
        let run_sql = "SELECT 1;\nSELECT Nmae FROM users;";
        let buffer = format!("-- leading comment\n\n{run_sql}");
        let error = "Msg 207, Level 16, State 1, Line 2\nInvalid column name 'Nmae'.";
        let ctx = context(run_sql, error, TDS);
        assert_eq!(ctx.failing_statement(), Some("SELECT Nmae FROM users"));
        let (start, end, whole) =
            ai_fix_replacement_plan(&buffer, &ctx, "SELECT Name FROM users", TDS).unwrap();
        assert!(!whole);
        assert_eq!(&buffer[start..end], "SELECT Nmae FROM users");
        let (want_start, want_end) = range_of(&buffer, "SELECT Nmae FROM users");
        assert_eq!((start, end), (want_start, want_end));
    }

    /// Regression: an answer that repeats the whole script used to be pasted
    /// over the one failing statement, duplicating everything around it.
    #[test]
    fn whole_script_answers_replace_the_whole_run() {
        let run_sql = "SELECT 1;\nSELECT Nmae FROM users;\nSELECT 3;";
        let buffer = format!("-- top\n{run_sql}\n-- after");
        let error = "Msg 207, Level 16, State 1, Line 2\nInvalid column name 'Nmae'.";
        let ctx = context(run_sql, error, TDS);
        let answer = fixed_sql_for_replacement("SELECT 1;\nSELECT Name FROM users;\nSELECT 3;");
        let (start, end, whole) = ai_fix_replacement_plan(&buffer, &ctx, &answer, TDS).unwrap();
        assert!(whole, "the answer repeats the other statements");
        let replaced = format!("{}{}{}", &buffer[..start], answer, &buffer[end..]);
        assert_eq!(
            replaced,
            "-- top\nSELECT 1;\nSELECT Name FROM users;\nSELECT 3;\n-- after"
        );
        assert_eq!(
            replaced.matches("SELECT 3").count(),
            1,
            "nothing duplicated"
        );

        // A two-statement fix that does not repeat the script stays scoped to
        // the failing statement.
        let scoped = "SET NOCOUNT ON;\nSELECT Name FROM users";
        let (start, end, whole) = ai_fix_replacement_plan(&buffer, &ctx, scoped, TDS).unwrap();
        assert!(!whole);
        assert_eq!(&buffer[start..end], "SELECT Nmae FROM users");
    }

    #[test]
    fn whole_run_detection_ignores_whitespace_and_terminators() {
        let run_sql = "SELECT 1;\nSELECT Nmae FROM users;";
        let span = range_of(run_sql, "SELECT Nmae FROM users");
        let dialect = TDS.family();
        assert!(fix_rewrites_whole_run(
            run_sql,
            span,
            "SELECT   1\n;\nSELECT Name\n  FROM users",
            dialect
        ));
        assert!(!fix_rewrites_whole_run(
            run_sql,
            span,
            "SELECT Name FROM users",
            dialect
        ));
        // A single-statement script can never be "rewritten whole" beyond
        // the statement itself.
        assert!(!fix_rewrites_whole_run(
            "SELECT Nmae FROM users",
            (0, 22),
            "SELECT 1; SELECT Name FROM users",
            dialect
        ));
    }

    #[test]
    fn crlf_answers_are_normalized_before_offsets_are_taken() {
        let fixed = fixed_sql_for_replacement("SELECT a,\r\n       b\r\nFROM t;\r\n");
        assert_eq!(fixed, "SELECT a,\n       b\nFROM t");
        assert!(!fixed.contains('\r'));
    }

    #[test]
    fn a_context_without_a_located_statement_has_no_plan() {
        let ctx = context("GET x", "unknown command", TDS);
        assert_eq!(ctx.failing_statement(), None);
        assert!(ai_fix_replacement_plan("GET x", &ctx, "GET y", TDS).is_none());
    }

    #[test]
    fn unpositioned_errors_yield_no_span() {
        // Redis/ClickHouse-style messages carry no line or position: no span,
        // so the caller falls back instead of guessing.
        assert!(failing_statement_span("GET x", "unknown command", TDS, false).is_none());
        assert!(
            failing_statement_span("", "Msg 207, Level 16, State 1, Line 1\nx", TDS, false)
                .is_none()
        );
    }
}
