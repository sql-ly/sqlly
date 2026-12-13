//! What the caret's position asks for: locating its pipeline and stage.

use super::*;

/// What the caret's position asks for.
#[derive(Debug, Clone, PartialEq)]
pub enum Slot {
    /// Nothing useful: inside a comment, a number, a name being declared.
    Nothing,
    /// The start of a tabular expression: tables, functions, `let` names.
    Source,
    /// A table after `cluster(…).database(…).`: tables only.
    Tables,
    /// Right after a pipe: tabular operators.
    Operator,
    /// An expression position.
    Expression(ExprSlot),
    /// One word from a fixed list (join kinds, chart types, plugins).
    Choice(&'static [KeywordDoc]),
    /// A comparison's right-hand value.
    Value(ValueSlot),
    /// A path inside a dynamic column (`Properties.user.`).
    DynamicPath { column: ScopeColumn, parent: String },
    /// After `$left.` / `$right.` in a join's `on`.
    JoinSide { right: bool },
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ExprSlot {
    pub columns: bool,
    pub scalars: bool,
    pub aggregates: bool,
    /// Aggregates are the point of the position (summarize before `by`).
    pub prefer_aggregates: bool,
    /// Tables are valid here too (`union`, `join` right side).
    pub tables: bool,
    /// The caret follows a complete operand: offer `keywords` first.
    pub after_operand: bool,
    pub keywords: Vec<String>,
    /// The type the position wants, when a function parameter says so.
    pub expect: Option<KqlType>,
    /// Columns whose type fits the operator best (`on` wants datetime).
    pub prefer: Option<KqlType>,
    /// Leave out columns and functions whose known type cannot fit `expect`
    /// (the right side of `>` / `<`).
    pub strict: bool,
}

/// The column a comparison is about and how the value is written so far.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValueSlot {
    pub column: ScopeColumn,
    /// The comparison operator as written (`==`, `has`, `in`, `!startswith`).
    pub operator: String,
    /// The text typed for the value, without its opening quote.
    pub partial: String,
    /// The opening quote already typed, if any.
    pub quote: Option<char>,
    /// Inside an `in (…)` / `has_any (…)` list.
    pub list: bool,
    /// Where an accepted value replaces from (the opening quote, if typed).
    pub replace_start: usize,
}

/// The caret's context inside the script.
#[derive(Debug, Clone, PartialEq)]
pub struct CursorContext {
    pub slot: Slot,
    /// Typed word before the caret and where it starts.
    pub prefix: String,
    pub replace_start: usize,
    /// Zero-based stage index in the innermost pipeline.
    pub stage_index: usize,
    /// Lower-cased operator of the caret's stage ("" for the source).
    pub operator: String,
    /// Byte offset where the caret's stage begins.
    pub stage_start: usize,
    /// How many tabular groups enclose the caret (`join (…)` is 1).
    pub nesting: usize,
    /// The columns flowing into the caret's stage.
    pub input: Scope,
    /// For a join or lookup stage, the right side's columns.
    pub right: Option<Scope>,
    /// Byte range of the statement around the caret.
    pub statement: (usize, usize),
    /// Names bound by earlier `let` statements.
    pub lets: Vec<(String, LetBinding)>,
    /// `where` predicates of earlier stages that only constrain the source
    /// table's datetime columns, verbatim (the value sampler reuses them).
    pub time_filters: Vec<String>,
    /// Whether the caret's stage sees a serialized row set (after `sort`,
    /// `top`, `serialize`…, with no `summarize` or `join` since), where
    /// window functions such as `prev()` and `row_number()` are valid.
    pub serialized: bool,
}

impl CursorContext {
    pub(super) fn nothing(cursor: usize) -> Self {
        CursorContext {
            slot: Slot::Nothing,
            prefix: String::new(),
            replace_start: cursor,
            stage_index: 0,
            operator: String::new(),
            stage_start: cursor,
            nesting: 0,
            input: Scope::default(),
            right: None,
            statement: (cursor, cursor),
            lets: Vec::new(),
            time_filters: Vec::new(),
            serialized: false,
        }
    }
}

/// Where the caret sits: the innermost pipeline, its stage and the scope in.
pub struct Located {
    pub stages: Vec<StageSpan>,
    pub stage: usize,
    pub implicit_input: Option<Scope>,
    pub nesting: usize,
    pub statement: (usize, usize),
}

/// Finds the pipeline and stage holding `cursor`, descending into nested
/// tabular groups.
pub fn locate(env: &Env<'_>, parsed: &Parsed, cursor: usize) -> Option<Located> {
    let st_pos = parsed
        .statements
        .partition_point(|s| s.region_start <= cursor);
    let st = st_pos
        .checked_sub(1)
        .map(|i| parsed.statements[i])
        .filter(|s| cursor <= s.region_end.max(s.region_start));
    let (first, end, region_start, region_end, statement) = match st {
        Some(st) => {
            let statement = (env.toks[st.first].start, env.toks[st.last - 1].end);
            match st.kind {
                StatementKind::Tabular => {
                    (st.first, st.last, st.region_start, st.region_end, statement)
                }
                StatementKind::Let => {
                    let (_, after) = env.name_at(st.first + 1, st.last)?;
                    if !env.is_op(after, "=") || cursor < env.toks[after].end {
                        return None;
                    }
                    (
                        after + 1,
                        st.last,
                        env.toks[after].end,
                        st.region_end,
                        statement,
                    )
                }
                _ => return None,
            }
        }
        None => {
            // Empty space between statements: a fresh source.
            let i = env.toks.partition_point(|t| t.end <= cursor);
            (i, i, cursor, cursor, (cursor, cursor))
        }
    };
    let mut stages = split_pipeline(
        env,
        first,
        end,
        region_start.min(cursor),
        region_end.max(cursor),
    );
    let mut implicit_input: Option<Scope> = None;
    let mut nesting = 0;
    loop {
        let stage_pos = stages.partition_point(|s| s.region_start <= cursor);
        let stage = stage_pos
            .checked_sub(1)
            .filter(|&i| cursor <= stages[i].region_end)
            .unwrap_or(stages.len() - 1);
        let span = &stages[stage];
        // The innermost open bracket before the caret inside this stage.
        let mut stack: Vec<usize> = Vec::new();
        for i in span.first..span.end {
            if env.toks[i].start >= cursor {
                break;
            }
            match env.toks[i].kind {
                TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => stack.push(i),
                TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace
                    if env.toks[i].end <= cursor =>
                {
                    stack.pop();
                }
                _ => {}
            }
        }
        let mut descended = false;
        for &open in stack.iter().rev() {
            let close = env.matching_close(open, span.end);
            if let Some(implicit) = env.tabular_group(open, &span.operator, close) {
                if nesting >= MAX_NESTING {
                    break;
                }
                let input = if implicit {
                    let scopes =
                        pipeline_scopes(env, &stages, stage, implicit_input.as_ref(), nesting);
                    Some(scopes[stage].clone())
                } else {
                    None
                };
                let inner_end = if close < span.end { close } else { span.end };
                let region_end = if close < span.end {
                    env.toks[close].start
                } else {
                    span.region_end
                };
                stages = split_pipeline(env, open + 1, inner_end, env.toks[open].end, region_end);
                implicit_input = input;
                nesting += 1;
                descended = true;
                break;
            }
        }
        if !descended {
            return Some(Located {
                stages,
                stage,
                implicit_input,
                nesting,
                statement,
            });
        }
    }
}

/// The caret context for `text` at `cursor` against `schema`.
/// Whether stage `stage` (operator `operator`) runs over a serialized row
/// set: a `serialize` or `scan` stage itself, or any stage after a sorting
/// or serializing one with no stage that drops the order in between.
pub(super) fn serialized_at(stages: &[StageSpan], stage: usize, operator: &str) -> bool {
    if matches!(operator, "serialize" | "scan") {
        return true;
    }
    let mut serialized = false;
    for s in stages.iter().take(stage).skip(1) {
        match s.operator.as_str() {
            "serialize" | "sort" | "order" | "top" | "top-hitters" | "scan" | "getschema" => {
                serialized = true
            }
            "summarize" | "join" | "lookup" | "union" | "distinct" | "make-series" | "evaluate"
            | "mv-apply" | "partition" | "fork" | "facet" | "sample" | "sample-distinct" => {
                serialized = false
            }
            _ => {}
        }
    }
    serialized
}

pub fn cursor_context(text: &str, cursor: usize, schema: &KqlSchema) -> CursorContext {
    let text = &*crate::kql::mask_sqlly_directives(text);
    let cursor = floor_char_boundary(text, cursor);
    let parsed = parsed(text);
    let mut env = Env::new(text, &parsed, schema);
    bind_lets(&mut env, &parsed, cursor);
    let mut ctx = CursorContext::nothing(cursor);
    ctx.lets = env
        .lets
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    ctx.lets.sort_by(|a, b| a.0.cmp(&b.0));

    // Inside a comment: nothing. Inside a number: nothing.
    let at_idx = parsed.all.partition_point(|t| t.end < cursor);
    let at = parsed
        .all
        .get(at_idx)
        .filter(|t| t.start < cursor && cursor <= t.end);
    if let Some(t) = at
        && (t.kind == TokenKind::Comment || (t.kind == TokenKind::Number && cursor < t.end))
    {
        return ctx;
    }
    // A management command or set statement is not a query.
    let st_pos = parsed
        .statements
        .partition_point(|s| s.region_start <= cursor);
    if let Some(st) = st_pos
        .checked_sub(1)
        .map(|i| &parsed.statements[i])
        .filter(|s| cursor <= s.region_end)
        && !matches!(st.kind, StatementKind::Tabular | StatementKind::Let)
    {
        return ctx;
    }

    let Some(loc) = locate(&env, &parsed, cursor) else {
        return ctx;
    };
    let span = loc.stages[loc.stage].clone();
    let scopes = pipeline_scopes(
        &env,
        &loc.stages,
        loc.stage,
        loc.implicit_input.as_ref(),
        loc.nesting,
    );
    ctx.input = scopes[loc.stage].clone();
    ctx.stage_index = loc.stage;
    ctx.nesting = loc.nesting;
    ctx.statement = loc.statement;
    ctx.stage_start = span.region_start;
    let is_source = loc.stage == 0 && loc.implicit_input.is_none();
    ctx.operator = if is_source {
        String::new()
    } else {
        span.operator.clone()
    };
    ctx.time_filters = time_filters(&env, &loc.stages, loc.stage, &scopes);
    ctx.serialized = serialized_at(&loc.stages, loc.stage, &ctx.operator);
    if matches!(ctx.operator.as_str(), "join" | "lookup") {
        ctx.right = Some(join_right_scope(&env, &span, loc.nesting));
    }

    // The word being typed.
    let containing = env.toks[span.first..span.end]
        .iter()
        .position(|t| t.start < cursor && cursor <= t.end)
        .map(|k| span.first + k);
    let mut before_end = env.toks[span.first..span.end]
        .iter()
        .position(|t| t.start >= cursor)
        .map_or(span.end, |k| span.first + k);
    if let Some(i) = containing {
        let t = &env.toks[i];
        match t.kind {
            TokenKind::Ident => {
                ctx.prefix = text[t.start..cursor].to_string();
                ctx.replace_start = t.start;
                before_end = i;
            }
            TokenKind::String | TokenKind::Unknown
                if t.kind == TokenKind::Unknown || cursor < t.end =>
            {
                // A value being typed in quotes, or a bracketed name.
                ctx.slot = string_slot(&env, &ctx, span.first, i, cursor);
                if let Slot::Value(v) = &ctx.slot {
                    ctx.replace_start = v.replace_start;
                    ctx.prefix = v.partial.clone();
                }
                return ctx;
            }
            TokenKind::Number => return ctx,
            TokenKind::String => {}
            _ => {
                if cursor < t.end {
                    return ctx;
                }
            }
        }
    }
    let toks: Vec<usize> = (span.first..before_end).collect();

    // Hyphenated operator words being typed (`project-a`, `mv-`).
    if !is_source {
        let raw = &text[span.region_start..cursor];
        let trimmed = raw.trim_start();
        if !trimmed.is_empty()
            && trimmed
                .chars()
                .all(|c| c.is_ascii_alphabetic() || c == '-' || c == '~')
            && trimmed.contains('-')
        {
            ctx.prefix = trimmed.to_string();
            ctx.replace_start = cursor - trimmed.len();
            ctx.slot = Slot::Operator;
            return ctx;
        }
    }

    if toks.is_empty() {
        ctx.slot = if is_source {
            Slot::Source
        } else {
            Slot::Operator
        };
        return ctx;
    }
    ctx.slot = if is_source {
        source_slot(&env, &ctx, &toks)
    } else {
        stage_slot(&env, &ctx, &span, &toks)
    };
    ctx
}

/// The leading `where` stages that constrain only datetime columns of the
/// source table (`where Timestamp > ago(1h)`), as written.
pub(super) fn time_filters(
    env: &Env<'_>,
    stages: &[StageSpan],
    upto: usize,
    scopes: &[Scope],
) -> Vec<String> {
    let mut out = Vec::new();
    for stage in stages.iter().take(upto).skip(1) {
        if !matches!(stage.operator.as_str(), "where" | "filter") || stage.first + 1 >= stage.end {
            break;
        }
        let scope = &scopes[stage.index];
        let mut has_time = false;
        let mut pure = true;
        for i in stage.first + 1..stage.end {
            let t = &env.toks[i];
            if t.kind != TokenKind::Ident || env.is(i + 1, TokenKind::LParen) {
                continue;
            }
            if i > 0 && env.is(i - 1, TokenKind::Dot) {
                pure = false;
                break;
            }
            let word = t.text(env.text);
            if WORD_OPERATORS.contains(&word.to_ascii_lowercase().as_str())
                || matches!(word, "true" | "false")
            {
                continue;
            }
            match scope.column(word) {
                Some(c)
                    if c.ty == KqlType::DateTime
                        && matches!(c.origin, ColumnOrigin::Table { .. }) =>
                {
                    has_time = true
                }
                _ => {
                    pure = false;
                    break;
                }
            }
        }
        if has_time && pure {
            out.push(
                env.text[env.toks[stage.first + 1].start..env.toks[stage.end - 1].end].to_string(),
            );
        }
    }
    out
}

pub(super) fn floor_char_boundary(text: &str, mut i: usize) -> usize {
    i = i.min(text.len());
    while !text.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Comparison operators whose right side is a value worth sampling.
pub(super) fn is_value_operator(text: &str) -> bool {
    let t = text.trim_start_matches('!').to_ascii_lowercase();
    matches!(
        t.as_str(),
        "==" | "=~"
            | "<>"
            | "has"
            | "has_cs"
            | "hasprefix"
            | "hasprefix_cs"
            | "hassuffix"
            | "hassuffix_cs"
            | "contains"
            | "contains_cs"
            | "startswith"
            | "startswith_cs"
            | "endswith"
            | "endswith_cs"
            | "in"
            | "in~"
            | "has_any"
            | "has_all"
    ) || text == "!="
        || text == "!~"
}

/// The operator ending at token `op` (joining `!` + `hasprefix` and the
/// like), and the token index where it starts.
pub(super) fn operator_at(env: &Env<'_>, op: usize) -> Option<(String, usize)> {
    let t = &env.toks[op];
    let text = t.text(env.text);
    match t.kind {
        TokenKind::Op if is_value_operator(text) => Some((text.to_string(), op)),
        TokenKind::Ident if is_value_operator(text) => {
            if op > 0 && env.is_op(op - 1, "!") && env.toks[op - 1].end == t.start {
                Some((format!("!{text}"), op - 1))
            } else {
                Some((text.to_string(), op))
            }
        }
        _ => None,
    }
}

/// `col <op>` ending right before token index `at`: the column and operator.
pub(super) fn comparison_before(
    env: &Env<'_>,
    ctx: &CursorContext,
    first: usize,
    at: usize,
) -> Option<(ScopeColumn, String)> {
    if at == 0 || at <= first {
        return None;
    }
    let (op, op_start) = operator_at(env, at - 1)?;
    if op_start == 0 || op_start <= first {
        return None;
    }
    // The left operand: a name, or a bracketed name.
    let end = op_start;
    let mut s = end - 1;
    if env.is(s, TokenKind::RBracket) && s >= 2 && env.is(s - 2, TokenKind::LBracket) {
        s -= 2;
    }
    let (name, next) = env.name_at(s, end)?;
    if next != end || (s > first && env.is(s - 1, TokenKind::Dot)) {
        return None;
    }
    let column = ctx.input.column(&name).cloned()?;
    Some((column, op))
}
