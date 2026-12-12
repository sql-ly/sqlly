//! The slot at the caret inside a stage: strings, lists, sources, operators and member access.

use super::*;

pub(super) fn string_slot(
    env: &Env<'_>,
    ctx: &CursorContext,
    first: usize,
    i: usize,
    cursor: usize,
) -> Slot {
    let t = &env.toks[i];
    let raw = &env.text[t.start..cursor];
    let quote_at = raw.find(['"', '\'']);
    let Some(q) = quote_at else {
        return Slot::Nothing;
    };
    let quote = raw[q..].chars().next();
    let partial = unquote_partial(&raw[q + 1..]);
    // `col == "…`, or inside `col in ("a", "…`
    let found = comparison_before(env, ctx, first, i)
        .map(|(c, op)| (c, op, false))
        .or_else(|| list_owner(env, ctx, first, i).map(|(c, op)| (c, op, true)));
    match found {
        Some((column, operator, list)) => Slot::Value(ValueSlot {
            column,
            operator,
            partial,
            quote,
            list,
            replace_start: t.start,
        }),
        None => Slot::Nothing,
    }
}

pub(super) fn unquote_partial(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(n) = chars.next() {
                out.push(n);
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Inside `col in (…` before token `at`: the column and operator.
pub(super) fn list_owner(
    env: &Env<'_>,
    ctx: &CursorContext,
    first: usize,
    at: usize,
) -> Option<(ScopeColumn, String)> {
    let mut depth = 0i32;
    let mut i = at;
    while i > first {
        i -= 1;
        match env.toks[i].kind {
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => depth += 1,
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => {
                if depth == 0 {
                    if env.toks[i].kind != TokenKind::LParen {
                        return None;
                    }
                    let (column, op) = comparison_before(env, ctx, first, i)?;
                    let lower = op.trim_start_matches('!').to_ascii_lowercase();
                    return matches!(lower.as_str(), "in" | "in~" | "has_any" | "has_all")
                        .then_some((column, op));
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    None
}

pub(super) fn source_slot(env: &Env<'_>, ctx: &CursorContext, toks: &[usize]) -> Slot {
    let last = *toks.last().unwrap();
    let first_word = env.tok_text(toks[0]).to_ascii_lowercase();
    if env.is(last, TokenKind::Dot) {
        if matches!(first_word.as_str(), "cluster" | "database")
            && last > 0
            && env.is(last - 1, TokenKind::RParen)
        {
            return Slot::Tables;
        }
        return Slot::Nothing;
    }
    match first_word.as_str() {
        "union" => {
            let span = StageSpan {
                index: 0,
                first: toks[0],
                end: last + 1,
                region_start: env.toks[toks[0]].start,
                region_end: env.toks[last].end,
                operator: "union".into(),
            };
            stage_slot(env, ctx, &span, toks)
        }
        "print" => Slot::Expression(ExprSlot {
            columns: false,
            scalars: true,
            ..ExprSlot::default()
        }),
        _ => Slot::Nothing,
    }
}

/// Keywords an operator takes, as offered after an operand.
pub(super) fn op_keywords(operator: &str) -> Vec<String> {
    vocabulary()
        .operator(operator)
        .map(|o| o.keywords.clone())
        .unwrap_or_default()
}

pub(super) fn stage_slot(
    env: &Env<'_>,
    ctx: &CursorContext,
    span: &StageSpan,
    toks: &[usize],
) -> Slot {
    let op = span.operator.as_str();
    // `order by` / `sort by`
    let body_first = toks[0] + 1;
    let rest: Vec<usize> = toks.iter().copied().filter(|&i| i >= body_first).collect();

    // The innermost open group among the typed tokens.
    let mut stack: Vec<usize> = Vec::new();
    for &i in &rest {
        match env.toks[i].kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => stack.push(i),
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                stack.pop();
            }
            _ => {}
        }
    }
    let group = stack.last().copied();
    let local_first = group.map_or(body_first, |g| g + 1);
    let local: Vec<usize> = rest.iter().copied().filter(|&i| i >= local_first).collect();
    let last = local.last().copied();
    let last_text = last
        .map(|i| env.tok_text(i).to_ascii_lowercase())
        .unwrap_or_default();
    let before_last = last.and_then(|l| if l > local_first { Some(l - 1) } else { None });
    let cursor_tok = toks.last().map_or(span.first, |&l| l + 1);

    // `kind=` and friends.
    if env.is_op(last.unwrap_or(usize::MAX), "=")
        && let Some(b) = before_last
    {
        let param = env.tok_text(b).to_ascii_lowercase();
        let list: Option<&'static [KeywordDoc]> = match (op, param.as_str()) {
            ("join", "kind") => Some(JOIN_KINDS),
            ("lookup", "kind") => Some(LOOKUP_KINDS),
            ("union", "kind") => Some(UNION_KINDS),
            ("parse" | "parse-where", "kind") => Some(PARSE_KINDS),
            ("render", "kind") => Some(RENDER_KINDS),
            ("mv-expand", "bagexpansion") => Some(BAG_EXPANSION_KINDS),
            _ => None,
        };
        if let Some(list) = list {
            return Slot::Choice(list);
        }
        if matches!(
            param.as_str(),
            "withsource" | "with_itemindex" | "default" | "isfuzzy" | "strategy"
        ) || (env.is(b, TokenKind::Ident) && b > 0 && env.is(b - 1, TokenKind::Dot))
        {
            return Slot::Nothing;
        }
    }

    // An ordering comparison wants an operand of the left side's type.
    if let Some(l) = last
        && env.toks[l].kind == TokenKind::Op
        && matches!(env.tok_text(l), "<" | ">" | "<=" | ">=")
        && l > local_first
        && let Some((name, next)) = env.name_at(l - 1, l)
        && next == l
        && let Some(col) = ctx.input.column(&name)
        && col.ty != KqlType::Unknown
    {
        return Slot::Expression(ExprSlot {
            columns: true,
            scalars: true,
            expect: Some(col.ty),
            strict: true,
            ..ExprSlot::default()
        });
    }

    // Comparison value: `col == ` (no quote yet), or inside `col in (`.
    if let Some((column, operator)) =
        comparison_before(env, ctx, local_first.min(cursor_tok), cursor_tok)
    {
        return Slot::Value(ValueSlot {
            column,
            operator,
            partial: ctx.prefix.clone(),
            quote: None,
            list: false,
            replace_start: ctx.replace_start,
        });
    }
    if group.is_some()
        && (last.is_none() || env.is(last.unwrap(), TokenKind::Comma))
        && let Some((column, operator)) =
            list_owner(env, ctx, body_first.saturating_sub(1), cursor_tok)
    {
        return Slot::Value(ValueSlot {
            column,
            operator,
            partial: ctx.prefix.clone(),
            quote: None,
            list: true,
            replace_start: ctx.replace_start,
        });
    }

    // Member access.
    if let Some(l) = last
        && env.is(l, TokenKind::Dot)
    {
        return dot_slot(env, ctx, local_first, l);
    }

    // Inside a call's parentheses.
    if let Some(g) = group
        && env.is(g, TokenKind::LParen)
        && g > 0
    {
        let callee = env.tok_text(g - 1).to_ascii_lowercase();
        if env.is(g - 1, TokenKind::Ident) {
            if callee == "with" && op == "render" {
                if before_last.is_some_and(|b| env.is_word(b, "kind")) {
                    return Slot::Choice(RENDER_KINDS);
                }
                if last.is_none() || env.is(last.unwrap(), TokenKind::Comma) {
                    return Slot::Choice(RENDER_PROPERTIES);
                }
                if last.is_some_and(|l| env.is_op(l, "=")) {
                    return Slot::Expression(ExprSlot {
                        columns: true,
                        ..ExprSlot::default()
                    });
                }
                return Slot::Nothing;
            }
            if callee == "typeof" {
                return Slot::Nothing;
            }
            let in_aggregate = stack
                .iter()
                .any(|&o| o > 0 && env.vocab.is_aggregate(env.tok_text(o - 1)));
            let expect = call_arg_expectation(env, g, cursor_tok);
            let after_operand = last.is_some_and(|l| is_operand(env, l));
            return Slot::Expression(ExprSlot {
                columns: true,
                scalars: true,
                aggregates: allows_aggregates(env, op, span, g) && !in_aggregate,
                after_operand,
                keywords: if after_operand {
                    predicate_keywords()
                } else {
                    Vec::new()
                },
                expect,
                ..ExprSlot::default()
            });
        }
    }

    let after_operand = last.is_some_and(|l| is_operand(env, l)) && !is_keyword_of(op, &last_text);
    let has = |w: &str| find_word(env, local_first, cursor_tok, w).is_some();
    let expr = |after_operand: bool| ExprSlot {
        columns: true,
        scalars: true,
        after_operand,
        ..ExprSlot::default()
    };
    let left_type = last
        .and_then(|l| env.name_at(l, l + 1))
        .and_then(|(n, _)| ctx.input.column(&n).map(|c| c.ty))
        .unwrap_or(KqlType::Unknown);
    match op {
        "where" | "filter" | "search" => Slot::Expression(ExprSlot {
            keywords: if after_operand {
                predicate_keywords_for(left_type)
            } else {
                Vec::new()
            },
            ..expr(after_operand)
        }),
        "extend" | "project" | "serialize" => {
            if after_operand {
                return Slot::Nothing;
            }
            Slot::Expression(expr(false))
        }
        "project-away" | "project-keep" | "project-reorder" | "distinct" | "project-smart" => {
            if after_operand {
                return if op == "project-reorder" {
                    Slot::Expression(ExprSlot {
                        after_operand: true,
                        keywords: vec!["asc".into(), "desc".into()],
                        ..ExprSlot::default()
                    })
                } else {
                    Slot::Nothing
                };
            }
            Slot::Expression(ExprSlot {
                columns: true,
                ..ExprSlot::default()
            })
        }
        "project-rename" => {
            if last.is_some_and(|l| env.is_op(l, "=")) {
                Slot::Expression(ExprSlot {
                    columns: true,
                    ..ExprSlot::default()
                })
            } else {
                Slot::Nothing
            }
        }
        "summarize" => {
            if has("by") {
                if after_operand {
                    return Slot::Nothing;
                }
                Slot::Expression(ExprSlot {
                    prefer: Some(KqlType::DateTime),
                    ..expr(false)
                })
            } else if after_operand {
                Slot::Expression(ExprSlot {
                    after_operand: true,
                    keywords: vec!["by".into()],
                    ..ExprSlot::default()
                })
            } else {
                Slot::Expression(ExprSlot {
                    scalars: true,
                    aggregates: true,
                    prefer_aggregates: true,
                    ..ExprSlot::default()
                })
            }
        }
        "make-series" => {
            let after = |w: &str| last_text == w;
            if after("on") {
                Slot::Expression(ExprSlot {
                    columns: true,
                    prefer: Some(KqlType::DateTime),
                    ..ExprSlot::default()
                })
            } else if after("from") || after("to") || after("step") {
                Slot::Expression(ExprSlot {
                    scalars: true,
                    ..ExprSlot::default()
                })
            } else if after("by") || (has("by") && !after_operand) {
                Slot::Expression(expr(false))
            } else if after_operand {
                Slot::Expression(ExprSlot {
                    after_operand: true,
                    keywords: op_keywords(op),
                    ..ExprSlot::default()
                })
            } else if has("on") {
                Slot::Nothing
            } else {
                Slot::Expression(ExprSlot {
                    scalars: true,
                    aggregates: true,
                    prefer_aggregates: true,
                    ..ExprSlot::default()
                })
            }
        }
        "sort" | "order" | "top" => {
            let by_typed = has("by");
            if !by_typed {
                if op == "top" && local.is_empty() {
                    return Slot::Nothing;
                }
                return Slot::Expression(ExprSlot {
                    after_operand: true,
                    keywords: vec!["by".into()],
                    ..ExprSlot::default()
                });
            }
            if after_operand {
                return Slot::Expression(ExprSlot {
                    after_operand: true,
                    keywords: vec![
                        "asc".into(),
                        "desc".into(),
                        "nulls first".into(),
                        "nulls last".into(),
                    ],
                    ..ExprSlot::default()
                });
            }
            if matches!(last_text.as_str(), "asc" | "desc" | "first" | "last") {
                return Slot::Nothing;
            }
            Slot::Expression(expr(false))
        }
        "join" | "lookup" => {
            if has("on") {
                if after_operand {
                    return Slot::Expression(ExprSlot {
                        after_operand: true,
                        keywords: vec!["==".into(), "and".into()],
                        ..ExprSlot::default()
                    });
                }
                return Slot::Expression(ExprSlot {
                    columns: true,
                    keywords: vec!["$left".into(), "$right".into()],
                    ..ExprSlot::default()
                });
            }
            if after_operand {
                return Slot::Expression(ExprSlot {
                    after_operand: true,
                    keywords: vec!["on".into()],
                    ..ExprSlot::default()
                });
            }
            Slot::Expression(ExprSlot {
                tables: true,
                keywords: vec!["kind=".into(), "hint.strategy=".into()],
                ..ExprSlot::default()
            })
        }
        "union" => {
            if after_operand {
                return Slot::Nothing;
            }
            Slot::Expression(ExprSlot {
                tables: true,
                keywords: vec!["kind=".into(), "withsource=".into(), "isfuzzy=".into()],
                ..ExprSlot::default()
            })
        }
        "mv-expand" | "mv-apply" => {
            if after_operand {
                return Slot::Expression(ExprSlot {
                    after_operand: true,
                    keywords: if op == "mv-apply" {
                        vec!["to typeof(".into(), "on".into()]
                    } else {
                        vec!["to typeof(".into(), "limit".into()]
                    },
                    ..ExprSlot::default()
                });
            }
            Slot::Expression(ExprSlot {
                columns: true,
                prefer: Some(KqlType::Dynamic),
                keywords: if local.is_empty() {
                    vec!["bagexpansion=".into(), "with_itemindex=".into()]
                } else {
                    Vec::new()
                },
                ..ExprSlot::default()
            })
        }
        "parse" | "parse-where" | "parse-kv" => {
            if has("with") || has("as") {
                return Slot::Nothing;
            }
            if after_operand {
                return Slot::Expression(ExprSlot {
                    after_operand: true,
                    keywords: vec![if op == "parse-kv" {
                        "as".into()
                    } else {
                        "with".into()
                    }],
                    ..ExprSlot::default()
                });
            }
            Slot::Expression(ExprSlot {
                columns: true,
                scalars: true,
                prefer: Some(KqlType::String),
                keywords: if local.is_empty() && op != "parse-kv" {
                    vec!["kind=".into()]
                } else {
                    Vec::new()
                },
                ..ExprSlot::default()
            })
        }
        "render" => {
            if local.is_empty() {
                Slot::Choice(RENDER_CHARTS)
            } else if after_operand && !has("with") {
                Slot::Expression(ExprSlot {
                    after_operand: true,
                    keywords: vec!["with".into()],
                    ..ExprSlot::default()
                })
            } else {
                Slot::Nothing
            }
        }
        "evaluate" => {
            if local.is_empty()
                || last.is_some_and(|l| {
                    env.is_op(l, "=")
                        || env.is(l, TokenKind::Number)
                        || env.is(l, TokenKind::Ident) && last_text.contains("hint")
                })
            {
                Slot::Choice(PLUGINS)
            } else {
                Slot::Nothing
            }
        }
        "take" | "limit" | "sample" | "count" | "getschema" | "consume" | "as"
        | "sample-distinct" | "range" => Slot::Nothing,
        _ => {
            if after_operand {
                Slot::Nothing
            } else {
                Slot::Expression(expr(false))
            }
        }
    }
}

pub(super) fn predicate_keywords() -> Vec<String> {
    predicate_keywords_for(KqlType::Unknown)
}

/// Predicate operators after an operand of type `ty`: ordering comparisons
/// for numbers and times, term and text operators for strings.
pub(super) fn predicate_keywords_for(ty: KqlType) -> Vec<String> {
    let ordered = ty.is_numeric() || matches!(ty, KqlType::DateTime | KqlType::TimeSpan);
    let words: Vec<&str> = if ordered {
        vec![
            "==", "!=", ">", "<", ">=", "<=", "between", "!between", "in", "!in", "and", "or",
        ]
    } else if ty == KqlType::String {
        crate::kql::vocabulary::PREDICATE_OPERATORS
            .iter()
            .copied()
            .filter(|w| !matches!(*w, ">" | "<" | ">=" | "<="))
            .collect()
    } else {
        crate::kql::vocabulary::PREDICATE_OPERATORS.to_vec()
    };
    words.into_iter().map(str::to_string).collect()
}

/// Whether aggregates are valid at the call opened at `group`.
pub(super) fn allows_aggregates(env: &Env<'_>, op: &str, span: &StageSpan, group: usize) -> bool {
    match op {
        "summarize" => find_word(env, span.first, group, "by").is_none(),
        "make-series" => {
            find_word(env, span.first, group, "on").is_none()
                && find_word(env, span.first, group, "by").is_none()
        }
        "top-nested" => true,
        _ => false,
    }
}

/// Words that belong to the operator's own syntax, so the token before the
/// caret being one of them means an operand is expected next.
pub(super) fn is_keyword_of(op: &str, word: &str) -> bool {
    matches!(
        word,
        "by" | "on"
            | "with"
            | "and"
            | "or"
            | "not"
            | "kind"
            | "asc"
            | "desc"
            | "nulls"
            | "of"
            | "from"
            | "to"
            | "step"
    ) || (op == "top" && word.chars().all(|c| c.is_ascii_digit()))
}

/// Whether token `i` ends a complete operand.
pub(super) fn is_operand(env: &Env<'_>, i: usize) -> bool {
    let t = &env.toks[i];
    match t.kind {
        TokenKind::Number | TokenKind::String | TokenKind::RParen | TokenKind::RBracket => true,
        TokenKind::Ident => {
            let w = t.text(env.text).to_ascii_lowercase();
            !WORD_OPERATORS.contains(&w.as_str())
                && !matches!(
                    w.as_str(),
                    "by" | "on" | "with" | "kind" | "of" | "from" | "to" | "step" | "nulls"
                )
        }
        _ => false,
    }
}

/// The type the argument at the caret wants, from the callee's first
/// overload that accepts that position.
pub(super) fn call_arg_expectation(
    env: &Env<'_>,
    open: usize,
    cursor_tok: usize,
) -> Option<KqlType> {
    let callee = env.tok_text(open - 1);
    let f = env.vocab.function(callee)?;
    let mut depth = 0i32;
    let mut arg = 0usize;
    for i in open + 1..cursor_tok {
        match env.toks[i].kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => depth -= 1,
            TokenKind::Comma if depth == 0 => arg += 1,
            _ => {}
        }
    }
    let sig = &f.signatures[f.best_signature(arg)];
    let p = sig.param_for_arg(arg)?;
    let ty = KqlType::parse(&sig.params[p].ty);
    (ty != KqlType::Unknown).then_some(ty)
}

pub(super) fn dot_slot(env: &Env<'_>, ctx: &CursorContext, local_first: usize, dot: usize) -> Slot {
    if dot == 0 || dot <= local_first.saturating_sub(1) {
        return Slot::Nothing;
    }
    let owner = dot - 1;
    let word = env.tok_text(owner);
    if env.is(owner, TokenKind::Ident) && (word == "$left" || word == "$right") {
        return Slot::JoinSide {
            right: word == "$right",
        };
    }
    // Walk back over a dotted path: Col.a.b. or Col['a'].b.
    let mut path: Vec<String> = Vec::new();
    let mut j = owner;
    loop {
        let start =
            if env.is(j, TokenKind::RBracket) && j >= 2 && env.is(j - 2, TokenKind::LBracket) {
                j - 2
            } else {
                j
            };
        let Some((name, next)) = env.name_at(start, dot) else {
            return Slot::Nothing;
        };
        if next != j + 1 {
            return Slot::Nothing;
        }
        path.push(name);
        if start >= 2 && start > local_first && env.is(start - 1, TokenKind::Dot) {
            j = start - 2;
        } else {
            break;
        }
    }
    path.reverse();
    let root = &path[0];
    match ctx.input.column(root) {
        Some(col) if matches!(col.ty, KqlType::Dynamic | KqlType::Unknown) => Slot::DynamicPath {
            column: col.clone(),
            parent: path[1..].join("."),
        },
        _ => Slot::Nothing,
    }
}
