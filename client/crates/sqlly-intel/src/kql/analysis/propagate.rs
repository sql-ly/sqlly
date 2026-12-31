//! Schema propagation: the columns out of the source and out of each stage operator.

use super::*;

/// The scope flowing into every stage `0..=upto` of `stages` (index 0 is the
/// input of the source stage: empty, or the enclosing input for an implicit
/// subquery), plus the scope out of stage `upto`.
pub fn pipeline_scopes(
    env: &Env<'_>,
    stages: &[StageSpan],
    upto: usize,
    implicit_input: Option<&Scope>,
    nesting: usize,
) -> Vec<Scope> {
    let mut scopes = Vec::with_capacity(upto + 2);
    let mut current = implicit_input.cloned().unwrap_or_default();
    for stage in stages.iter().take(upto + 1) {
        scopes.push(current.clone());
        current = if stage.index == 0 && implicit_input.is_none() {
            source_scope(env, stage.first, stage.end, nesting)
        } else {
            stage_output(env, stage, &current, nesting)
        };
    }
    scopes.push(current);
    scopes
}

/// The output of a whole tabular expression in `[first, end)`.
pub fn expression_scope(env: &Env<'_>, first: usize, end: usize, nesting: usize) -> Scope {
    if first >= end || nesting > MAX_NESTING {
        return Scope::unknown();
    }
    let region_start = env.toks[first].start;
    let region_end = env.toks[end - 1].end;
    let stages = split_pipeline(env, first, end, region_start, region_end);
    let last = stages.len() - 1;
    pipeline_scopes(env, &stages, last, None, nesting + 1)
        .pop()
        .unwrap_or_default()
}

pub(super) fn table_scope(env: &Env<'_>, name: &str, source_expr: String) -> Option<Scope> {
    if let Some(binding) = env.lets.get(name) {
        return match binding {
            LetBinding::Tabular(scope) => Some(scope.clone()),
            _ => Some(Scope::unknown()),
        };
    }
    let table = env.schema.table(name)?;
    // No columns means they are not loaded yet (a large schema arrives in
    // parts) or not known (a function's output), never that there are none.
    let exact = !table.columns.is_empty();
    Some(Scope {
        columns: Arc::new(
            table
                .columns
                .iter()
                .map(|c| ScopeColumn {
                    name: c.name.clone(),
                    ty: c.ty,
                    origin: ColumnOrigin::Table {
                        table: table.name.clone(),
                        column: c.name.clone(),
                    },
                })
                .collect(),
        ),
        exact,
        source_table: Some(table.name.clone()),
        source_expr: Some(source_expr),
    })
}

pub(super) fn source_scope(env: &Env<'_>, first: usize, end: usize, nesting: usize) -> Scope {
    if first >= end {
        return Scope::unknown();
    }
    let t = &env.toks[first];
    if t.kind == TokenKind::LParen {
        let close = env.matching_close(first, end);
        return expression_scope(env, first + 1, close, nesting + 1);
    }
    let Some((name, after)) = env.name_at(first, end) else {
        return Scope::unknown();
    };
    let lower = name.to_ascii_lowercase();
    let expr_text =
        |from: usize, to: usize| env.text[env.toks[from].start..env.toks[to - 1].end].to_string();
    match lower.as_str() {
        "union" => {
            let stage = StageSpan {
                index: 0,
                first,
                end,
                region_start: t.start,
                region_end: env.toks[end - 1].end,
                operator: "union".into(),
            };
            return union_output(env, &stage, &Scope::default(), nesting, false);
        }
        "range" => {
            if let Some((col, _)) = env.name_at(first + 1, end) {
                let ty = if (first + 3..end).any(|i| {
                    env.is_word(i, "datetime") || env.is_word(i, "ago") || env.is_word(i, "now")
                }) {
                    KqlType::DateTime
                } else {
                    KqlType::Long
                };
                return Scope {
                    columns: Arc::new(vec![ScopeColumn {
                        name: col,
                        ty,
                        origin: ColumnOrigin::Stage {
                            index: 0,
                            operator: "range".into(),
                        },
                    }]),
                    exact: true,
                    ..Scope::default()
                };
            }
            return Scope::unknown();
        }
        "print" => {
            let mut scope = Scope {
                exact: true,
                ..Scope::default()
            };
            let mut n = 0;
            let origin = ColumnOrigin::Stage {
                index: 0,
                operator: "print".into(),
            };
            for item in items(env, first + 1, end) {
                if push_tuple(&item, &mut scope, &origin) {
                    continue;
                }
                let ty = infer_type(env, item.expr.0, item.expr.1, &Scope::default());
                let name = item.name.clone().unwrap_or_else(|| {
                    let name = format!("print_{n}");
                    n += 1;
                    name
                });
                scope.push(ScopeColumn {
                    name,
                    ty,
                    origin: origin.clone(),
                });
            }
            return scope;
        }
        "datatable" | "externaldata" => {
            if env.is(after, TokenKind::LParen) {
                let close = env.matching_close(after, end);
                let mut scope = Scope {
                    exact: true,
                    ..Scope::default()
                };
                for item in items(env, after + 1, close) {
                    let (s, e) = item.expr;
                    if let Some((col, next)) = env.name_at(s, e)
                        && env.is_op(next, ":")
                    {
                        let ty = if next + 1 < e {
                            KqlType::parse(env.tok_text(next + 1))
                        } else {
                            KqlType::Unknown
                        };
                        scope.push(ScopeColumn {
                            name: col,
                            ty,
                            origin: ColumnOrigin::Stage {
                                index: 0,
                                operator: lower.clone(),
                            },
                        });
                    }
                }
                return scope;
            }
            return Scope::unknown();
        }
        "cluster" | "database" => {
            // cluster('c').database('d').Table: the last name after a dot.
            let mut i = after;
            let mut table = None;
            while i < end {
                if env.is(i, TokenKind::LParen) {
                    i = env.matching_close(i, end) + 1;
                    continue;
                }
                if env.is(i, TokenKind::Dot)
                    && let Some((n, next)) = env.name_at(i + 1, end)
                {
                    if !(n.eq_ignore_ascii_case("database") && env.is(next, TokenKind::LParen)) {
                        table = Some((n, next));
                    }
                    i = next;
                    continue;
                }
                break;
            }
            if let Some((table, next)) = table {
                let mut scope = env
                    .schema
                    .table(&table)
                    .and_then(|_| table_scope(env, &table, expr_text(first, next)))
                    .unwrap_or_else(Scope::unknown);
                // Another database's table of the same name may differ.
                scope.exact = false;
                scope.source_expr = Some(expr_text(first, next));
                return scope;
            }
            return Scope::unknown();
        }
        _ => {}
    }
    match table_scope(env, &name, expr_text(first, after)) {
        Some(scope) => scope,
        None => Scope::unknown(),
    }
}

/// One comma-separated item of a stage: `[name =] expression`.
#[derive(Debug, Clone)]
pub struct Item {
    pub name: Option<String>,
    /// The names of `(a, b) = expression`; empty for any other item.
    pub tuple: Vec<String>,
    /// Token range of the name, when one is given.
    pub name_tokens: Option<(usize, usize)>,
    /// Token range of the expression.
    pub expr: (usize, usize),
}

/// The names of `(a, b) =` when that opens at `open`, and the index after
/// the `=`.
pub fn tuple_names(env: &Env<'_>, open: usize, end: usize) -> Option<(Vec<String>, usize)> {
    if open >= end || !env.is(open, TokenKind::LParen) {
        return None;
    }
    let mut names = Vec::new();
    let mut i = open + 1;
    loop {
        let (name, next) = env.name_at(i, end)?;
        names.push(name);
        if env.is(next, TokenKind::Comma) {
            i = next + 1;
            continue;
        }
        return (next + 1 < end && env.is(next, TokenKind::RParen) && env.is_op(next + 1, "="))
            .then_some((names, next + 2));
    }
}

/// Adds the columns of `(a, b) = expression`, if `item` is one. The
/// expression may return more columns than it has names.
fn push_tuple(item: &Item, out: &mut Scope, origin: &ColumnOrigin) -> bool {
    for name in &item.tuple {
        out.push(ScopeColumn {
            name: name.clone(),
            ty: KqlType::Unknown,
            origin: origin.clone(),
        });
        out.exact = false;
    }
    !item.tuple.is_empty()
}

/// Whether the automatic name of the expression `[s, e)` is certain to be
/// `ColumnN`. The service names some calls after the column inside them:
/// `tostring(d.x)` becomes `d_x`.
fn numbered_name(env: &Env<'_>, s: usize, e: usize) -> bool {
    !(s..e).any(|i| {
        matches!(
            env.toks[i].kind,
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace | TokenKind::Dot
        )
    })
}

/// Splits `[first, end)` at depth-0 commas into items.
pub fn items(env: &Env<'_>, first: usize, end: usize) -> Vec<Item> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut begin = first;
    let flush = |b: usize, e: usize, out: &mut Vec<Item>| {
        if b >= e {
            return;
        }
        if let Some((name, next)) = env.name_at(b, e)
            && env.is_op(next, "=")
            && next < e
        {
            out.push(Item {
                name: Some(name),
                tuple: Vec::new(),
                name_tokens: Some((b, next)),
                expr: (next + 1, e),
            });
            return;
        }
        let (tuple, expr) = tuple_names(env, b, e).unwrap_or((Vec::new(), b));
        out.push(Item {
            name: None,
            tuple,
            name_tokens: None,
            expr: (expr, e),
        });
    };
    for i in first..end {
        match env.toks[i].kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => depth -= 1,
            TokenKind::Comma if depth == 0 => {
                flush(begin, i, &mut out);
                begin = i + 1;
            }
            _ => {}
        }
    }
    flush(begin, end, &mut out);
    out
}

/// Index of the first depth-0 identifier `word` in `[first, end)`.
pub fn find_word(env: &Env<'_>, first: usize, end: usize, word: &str) -> Option<usize> {
    let mut depth = 0i32;
    for i in first..end {
        match env.toks[i].kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => depth -= 1,
            TokenKind::Ident if depth == 0 && env.tok_text(i).eq_ignore_ascii_case(word) => {
                return Some(i);
            }
            _ => {}
        }
    }
    None
}

/// Skips `name=value` parameters (`kind=inner`, `hint.strategy=shuffle`,
/// `withsource=T`) right after an operator word.
pub(super) fn skip_params(
    env: &Env<'_>,
    mut i: usize,
    end: usize,
) -> (usize, Vec<(String, String)>) {
    let mut params = Vec::new();
    loop {
        // name, or dotted name (hint.strategy)
        let mut j = i;
        let mut name = String::new();
        while j < end && env.is(j, TokenKind::Ident) {
            name.push_str(env.tok_text(j));
            if env.is(j + 1, TokenKind::Dot) {
                name.push('.');
                j += 2;
            } else {
                j += 1;
                break;
            }
        }
        let known = name.starts_with("hint.")
            || matches!(
                name.to_ascii_lowercase().as_str(),
                "kind"
                    | "withsource"
                    | "isfuzzy"
                    | "bagexpansion"
                    | "with_itemindex"
                    | "with_match_id"
            );
        if known && env.is_op(j, "=") && j + 1 < end {
            let value = env.tok_text(j + 1).to_string();
            params.push((name.to_ascii_lowercase(), value));
            i = j + 2;
        } else {
            return (i, params);
        }
    }
}

pub(super) fn stage_origin(stage: &StageSpan) -> ColumnOrigin {
    ColumnOrigin::Stage {
        index: stage.index,
        operator: stage.operator.clone(),
    }
}

/// The columns out of one non-source stage.
pub fn stage_output(env: &Env<'_>, stage: &StageSpan, input: &Scope, nesting: usize) -> Scope {
    let (first, end) = (stage.first + 1, stage.end);
    let mut out = input.clone();
    let origin = stage_origin(stage);
    let op = stage.operator.as_str();
    match op {
        "where" | "filter" | "take" | "limit" | "sample" | "sort" | "order" | "top" | "render"
        | "as" | "serialize" | "project-reorder" | "project-smart" | "consume" => {
            if op == "serialize" {
                extend_items(env, first, end, &mut out, &origin, input);
            }
        }
        "extend" => extend_items(env, first, end, &mut out, &origin, input),
        "project" => {
            out.columns = Arc::default();
            let mut n = 1;
            for item in items(env, first, end) {
                if push_tuple(&item, &mut out, &origin) {
                    continue;
                }
                if let Some(name) = item.name.clone() {
                    let ty = infer_type(env, item.expr.0, item.expr.1, input);
                    out.push(ScopeColumn {
                        name,
                        ty,
                        origin: origin.clone(),
                    });
                } else if let Some(col) = column_ref(env, item.expr.0, item.expr.1, input) {
                    out.push(col.clone());
                } else {
                    // `project` takes no wildcards (those are for
                    // project-away / -keep / -reorder): `Width * Height`
                    // here is arithmetic and gets an automatic name.
                    let auto = auto_name(env, item.expr.0, item.expr.1);
                    out.exact &= auto.is_some() || numbered_name(env, item.expr.0, item.expr.1);
                    let name = auto.unwrap_or_else(|| {
                        let name = format!("Column{n}");
                        n += 1;
                        name
                    });
                    let ty = infer_type(env, item.expr.0, item.expr.1, input);
                    out.push(ScopeColumn {
                        name,
                        ty,
                        origin: origin.clone(),
                    });
                }
            }
        }
        "project-away" => {
            for item in items(env, first, end) {
                if let Some(pattern) = wildcard(env, item.expr.0, item.expr.1) {
                    out.columns_mut()
                        .retain(|c| !wildcard_match(&pattern, &c.name));
                } else if let Some((name, _)) = env.name_at(item.expr.0, item.expr.1) {
                    out.remove(&name);
                }
            }
        }
        "project-keep" => {
            let patterns: Vec<String> = items(env, first, end)
                .iter()
                .filter_map(|item| {
                    wildcard(env, item.expr.0, item.expr.1)
                        .or_else(|| env.name_at(item.expr.0, item.expr.1).map(|(n, _)| n))
                })
                .collect();
            out.columns_mut()
                .retain(|c| patterns.iter().any(|p| wildcard_match(p, &c.name)));
        }
        "project-rename" => {
            for item in items(env, first, end) {
                if let (Some(new), Some((old, _))) =
                    (item.name.clone(), env.name_at(item.expr.0, item.expr.1))
                    && let Some(col) = out.columns_mut().iter_mut().find(|c| c.name == old)
                {
                    col.name = new;
                    col.origin = origin.clone();
                }
            }
        }
        "summarize" => {
            let (body, _) = skip_params(env, first, end);
            out = summarize_output(env, body, end, input, &origin);
        }
        "count" => {
            out = Scope {
                columns: Arc::new(vec![ScopeColumn {
                    name: "Count".into(),
                    ty: KqlType::Long,
                    origin,
                }]),
                exact: input.exact,
                source_table: input.source_table.clone(),
                source_expr: input.source_expr.clone(),
            };
        }
        "distinct" => {
            out.columns = Arc::default();
            for item in items(env, first, end) {
                if env.is_op(item.expr.0, "*") {
                    out.columns = input.columns.clone();
                } else if let Some(col) = column_ref(env, item.expr.0, item.expr.1, input) {
                    out.push(col.clone());
                } else if let Some(name) = item.name.clone() {
                    let ty = infer_type(env, item.expr.0, item.expr.1, input);
                    out.push(ScopeColumn {
                        name,
                        ty,
                        origin: origin.clone(),
                    });
                } else {
                    out.exact = false;
                }
            }
        }
        "getschema" => {
            *out.columns_mut() = [
                ("ColumnName", KqlType::String),
                ("ColumnOrdinal", KqlType::Int),
                ("DataType", KqlType::String),
                ("ColumnType", KqlType::String),
            ]
            .into_iter()
            .map(|(n, ty)| ScopeColumn {
                name: n.into(),
                ty,
                origin: origin.clone(),
            })
            .collect();
        }
        "join" | "lookup" => out = join_output(env, stage, input, nesting),
        "union" => out = union_output(env, stage, input, nesting, true),
        "mv-expand" => {
            let (body, params) = skip_params(env, first, end);
            for item in items(env, body, end) {
                let (s, mut e) = item.expr;
                if let Some(to) = find_word(env, s, e, "to") {
                    e = to;
                }
                if let Some(limit) = find_word(env, s, e, "limit") {
                    e = limit;
                }
                let ty = typeof_after(env, item.expr.0, item.expr.1).unwrap_or(KqlType::Dynamic);
                if let Some(name) = item.name.clone() {
                    out.push(ScopeColumn {
                        name,
                        ty,
                        origin: origin.clone(),
                    });
                } else if let Some(col) = column_ref(env, s, e, input) {
                    let mut col = col.clone();
                    col.ty = ty;
                    out.push(col);
                } else {
                    // `mv-expand d.items` adds a column named after the path.
                    out.exact = false;
                }
            }
            if let Some((_, idx)) = params.iter().find(|(k, _)| k == "with_itemindex") {
                out.push(ScopeColumn {
                    name: idx.clone(),
                    ty: KqlType::Long,
                    origin: origin.clone(),
                });
            }
        }
        "parse" | "parse-where" => {
            if let Some(with) = find_word(env, first, end, "with") {
                parse_pattern_columns(env, with + 1, end, &mut out, &origin);
            } else {
                out.exact = false;
            }
        }
        "parse-kv" => {
            if let Some(as_) = find_word(env, first, end, "as")
                && env.is(as_ + 1, TokenKind::LParen)
            {
                let close = env.matching_close(as_ + 1, end);
                for item in items(env, as_ + 2, close) {
                    if let Some((name, next)) = env.name_at(item.expr.0, item.expr.1) {
                        let ty = if env.is_op(next, ":") && next + 1 < item.expr.1 {
                            KqlType::parse(env.tok_text(next + 1))
                        } else {
                            KqlType::String
                        };
                        out.push(ScopeColumn {
                            name,
                            ty,
                            origin: origin.clone(),
                        });
                    }
                }
            } else {
                out.exact = false;
            }
        }
        "make-series" => out = make_series_output(env, first, end, input, &origin),
        _ => {
            // evaluate, invoke, mv-apply, top-nested, fork, facet, scan, …:
            // keep the columns, but no longer vouch for them.
            out.exact = false;
        }
    }
    out
}

pub(super) fn extend_items(
    env: &Env<'_>,
    first: usize,
    end: usize,
    out: &mut Scope,
    origin: &ColumnOrigin,
    input: &Scope,
) {
    let mut n = 1;
    for item in items(env, first, end) {
        if push_tuple(&item, out, origin) {
            continue;
        }
        // Earlier items of the same stage are in scope for later ones.
        let ty = infer_type(env, item.expr.0, item.expr.1, out);
        let name = match item.name.clone() {
            Some(name) => name,
            None => match auto_name(env, item.expr.0, item.expr.1) {
                Some(name) => name,
                None => {
                    out.exact &= numbered_name(env, item.expr.0, item.expr.1);
                    while input.column(&format!("Column{n}")).is_some() {
                        n += 1;
                    }
                    let name = format!("Column{n}");
                    n += 1;
                    name
                }
            },
        };
        out.push(ScopeColumn {
            name,
            ty,
            origin: origin.clone(),
        });
    }
}

/// The automatic name of an unnamed `project`/`extend` expression: a dotted
/// dynamic path becomes `a_b`; anything else gets `ColumnN` (None here).
pub(super) fn auto_name(env: &Env<'_>, s: usize, e: usize) -> Option<String> {
    let (first, mut next) = env.name_at(s, e)?;
    let mut name = first;
    let mut dotted = false;
    while next < e && env.is(next, TokenKind::Dot) {
        let (part, after) = env.name_at(next + 1, e)?;
        name.push('_');
        name.push_str(&part);
        next = after;
        dotted = true;
    }
    (dotted && next == e).then_some(name)
}

/// A bare column reference spanning exactly `[s, e)`.
pub fn column_ref<'s>(
    env: &Env<'_>,
    s: usize,
    e: usize,
    scope: &'s Scope,
) -> Option<&'s ScopeColumn> {
    let (name, next) = env.name_at(s, e)?;
    if next != e {
        return None;
    }
    scope.column(&name)
}

/// A column-name wildcard spanning exactly `[s, e)` (`Damage*`, `*Id`,
/// `a*b`, `*`): names, numbers and `*` written with nothing between them.
/// `Width * Height` is arithmetic, not a pattern.
pub(super) fn wildcard(env: &Env<'_>, s: usize, e: usize) -> Option<String> {
    if s >= e {
        return None;
    }
    let mut star = false;
    for i in s..e {
        let t = &env.toks[i];
        match t.kind {
            TokenKind::Ident | TokenKind::Number => {}
            TokenKind::Op if t.text(env.text) == "*" => star = true,
            _ => return None,
        }
        if i > s && env.toks[i - 1].end != t.start {
            return None;
        }
    }
    star.then(|| env.text[env.toks[s].start..env.toks[e - 1].end].to_string())
}

pub fn wildcard_match(pattern: &str, name: &str) -> bool {
    if !pattern.contains('*') {
        return pattern == name;
    }
    let parts: Vec<&str> = pattern.split('*').collect();
    let mut rest = name;
    for (i, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        if i == 0 {
            match rest.strip_prefix(part) {
                Some(r) => rest = r,
                None => return false,
            }
        } else if i == parts.len() - 1 {
            return rest.ends_with(part);
        } else {
            match rest.find(part) {
                Some(at) => rest = &rest[at + part.len()..],
                None => return false,
            }
        }
    }
    true
}

pub(super) fn typeof_after(env: &Env<'_>, s: usize, e: usize) -> Option<KqlType> {
    let to = find_word(env, s, e, "to")?;
    if env.is_word(to + 1, "typeof") && env.is(to + 2, TokenKind::LParen) && to + 3 < e {
        return Some(KqlType::parse(env.tok_text(to + 3)));
    }
    None
}

pub(super) fn parse_pattern_columns(
    env: &Env<'_>,
    first: usize,
    end: usize,
    out: &mut Scope,
    origin: &ColumnOrigin,
) {
    let mut i = first;
    while i < end {
        if let Some((name, next)) = env.name_at(i, end)
            && env.toks[i].kind == TokenKind::Ident
        {
            let ty = if env.is_op(next, ":") && next + 1 < end {
                KqlType::parse(env.tok_text(next + 1))
            } else {
                KqlType::String
            };
            out.push(ScopeColumn {
                name,
                ty,
                origin: origin.clone(),
            });
            i = if env.is_op(next, ":") { next + 2 } else { next };
            continue;
        }
        i += 1;
    }
}

/// The output columns of `summarize`: the group-by columns first, then the
/// aggregates, under KQL's automatic names when none is given.
pub(super) fn summarize_output(
    env: &Env<'_>,
    first: usize,
    end: usize,
    input: &Scope,
    origin: &ColumnOrigin,
) -> Scope {
    let by = find_word(env, first, end, "by");
    let agg_end = by.unwrap_or(end);
    let mut out = Scope {
        columns: Arc::default(),
        exact: input.exact,
        source_table: input.source_table.clone(),
        source_expr: input.source_expr.clone(),
    };
    let mut n = 1;
    if let Some(by) = by {
        for item in items(env, by + 1, end) {
            group_column(env, &item, input, origin, &mut out, &mut n);
        }
    }
    for item in items(env, first, agg_end) {
        aggregate_columns(env, &item, input, origin, &mut out);
    }
    out
}

pub(super) fn group_column(
    env: &Env<'_>,
    item: &Item,
    input: &Scope,
    origin: &ColumnOrigin,
    out: &mut Scope,
    n: &mut usize,
) {
    if push_tuple(item, out, origin) {
        return;
    }
    let (s, e) = item.expr;
    let ty = infer_type(env, s, e, input);
    if let Some(name) = item.name.clone() {
        out.push(ScopeColumn {
            name,
            ty,
            origin: origin.clone(),
        });
        return;
    }
    if let Some(col) = column_ref(env, s, e, input) {
        out.push(col.clone());
        return;
    }
    // bin(Timestamp, 1h) and its aliases keep the column's name.
    if let Some((f, next)) = env.name_at(s, e)
        && matches!(f.as_str(), "bin" | "bin_at" | "floor" | "bin_auto")
        && env.is(next, TokenKind::LParen)
        && let Some((col, _)) = env.name_at(next + 1, e)
        && let Some(found) = input.column(&col)
    {
        out.push(ScopeColumn {
            name: found.name.clone(),
            ty,
            origin: origin.clone(),
        });
        return;
    }
    let auto = auto_name(env, s, e);
    out.exact &= auto.is_some() || numbered_name(env, s, e);
    let name = auto.unwrap_or_else(|| {
        let name = format!("Column{n}");
        *n += 1;
        name
    });
    out.push(ScopeColumn {
        name,
        ty,
        origin: origin.clone(),
    });
}

pub(super) fn aggregate_columns(
    env: &Env<'_>,
    item: &Item,
    input: &Scope,
    origin: &ColumnOrigin,
    out: &mut Scope,
) {
    if push_tuple(item, out, origin) {
        return;
    }
    let (s, e) = item.expr;
    let ty = infer_type(env, s, e, input);
    if let Some(name) = item.name.clone() {
        out.push(ScopeColumn {
            name,
            ty,
            origin: origin.clone(),
        });
        // One name for a call that returns several columns: the others keep
        // the names the service gives them.
        let several = ["arg_max", "arg_min", "take_any", "any", "percentiles"]
            .iter()
            .any(|f| env.is_word(s, f))
            && env.is(s + 1, TokenKind::LParen);
        if several && items(env, s + 2, env.matching_close(s + 1, e)).len() > 1 {
            out.exact = false;
        }
        return;
    }
    let Some((f, next)) = env.name_at(s, e) else {
        out.exact = false;
        return;
    };
    if !env.is(next, TokenKind::LParen) {
        out.exact = false;
        return;
    }
    let close = env.matching_close(next, e);
    // `sum(a) / count()` is no longer named after its function.
    if close + 1 < e {
        out.exact = false;
    }
    let args = items(env, next + 1, close);
    let arg_col = |k: usize| -> Option<String> {
        args.get(k).and_then(|a| {
            env.name_at(a.expr.0, a.expr.1)
                .filter(|(_, nx)| *nx == a.expr.1)
                .map(|(n, _)| n)
        })
    };
    let lower = f.to_ascii_lowercase();
    let push = |out: &mut Scope, name: String, ty: KqlType| {
        out.push(ScopeColumn {
            name,
            ty,
            origin: origin.clone(),
        });
    };
    match lower.as_str() {
        "arg_max" | "arg_min" | "take_any" | "any" => {
            let star = args
                .iter()
                .any(|a| env.is_op(a.expr.0, "*") && a.expr.1 == a.expr.0 + 1);
            for (k, a) in args.iter().enumerate() {
                if env.is_op(a.expr.0, "*") {
                    continue;
                }
                match (a.name.clone(), arg_col(k)) {
                    (Some(name), _) => push(out, name, infer_type(env, a.expr.0, a.expr.1, input)),
                    (None, Some(col)) => {
                        let ty = input.column(&col).map_or(KqlType::Unknown, |c| c.ty);
                        let name = if lower == "take_any" || lower == "any" {
                            if star { col } else { format!("any_{col}") }
                        } else {
                            col
                        };
                        push(out, name, ty);
                    }
                    _ => out.exact = false,
                }
            }
            if star {
                for c in input.columns.iter() {
                    if out.column(&c.name).is_none() {
                        out.push(c.clone());
                    }
                }
            }
        }
        "percentile" | "percentiles" | "percentilew" | "percentilesw" => {
            out.exact &= arg_col(0).is_some();
            let col = arg_col(0).unwrap_or_default();
            let skip = if lower.ends_with('w') { 2 } else { 1 };
            let col_ty = input.column(&col).map_or(KqlType::Unknown, |c| c.ty);
            for a in args.iter().skip(skip) {
                let p = env.text[env.toks[a.expr.0].start..env.toks[a.expr.1 - 1].end]
                    .replace('.', "_");
                push(out, format!("percentile_{col}_{p}"), col_ty);
            }
        }
        _ => {
            let base = match lower.as_str() {
                "make_list" | "make_list_if" | "make_list_with_nulls" => "list",
                "make_set" | "make_set_if" => "set",
                "make_bag" | "make_bag_if" => "bag",
                "take_anyif" => "anyif",
                other => other,
            };
            // `dcount(tostring(d.x))` is named after `x`.
            if !lower.starts_with("countif")
                && arg_col(0).is_none()
                && args
                    .first()
                    .is_some_and(|a| !numbered_name(env, a.expr.0, a.expr.1))
            {
                out.exact = false;
            }
            let name = match arg_col(0) {
                Some(col) if !matches!(lower.as_str(), "countif") => format!("{base}_{col}"),
                _ => format!("{base}_"),
            };
            push(out, name, ty);
        }
    }
}

pub(super) fn make_series_output(
    env: &Env<'_>,
    first: usize,
    end: usize,
    input: &Scope,
    origin: &ColumnOrigin,
) -> Scope {
    let mut out = Scope {
        columns: Arc::default(),
        exact: input.exact,
        source_table: input.source_table.clone(),
        source_expr: input.source_expr.clone(),
    };
    let on = find_word(env, first, end, "on");
    let by = find_word(env, first, end, "by");
    let mut n = 1;
    if let Some(by) = by {
        for item in items(env, by + 1, end) {
            group_column(env, &item, input, origin, &mut out, &mut n);
        }
    }
    let agg_end = on.or(by).unwrap_or(end);
    for item in items(env, first, agg_end) {
        let (s, mut e) = item.expr;
        if let Some(d) = find_word(env, s, e, "default") {
            e = d;
        }
        let trimmed = Item {
            name: item.name.clone(),
            tuple: item.tuple.clone(),
            name_tokens: item.name_tokens,
            expr: (s, e),
        };
        let before = out.columns.len();
        aggregate_columns(env, &trimmed, input, origin, &mut out);
        for c in out.columns_mut().iter_mut().skip(before) {
            c.ty = KqlType::Dynamic;
        }
    }
    if let Some(on) = on
        && let Some((axis, _)) = env.name_at(on + 1, end)
    {
        out.push(ScopeColumn {
            name: axis,
            ty: KqlType::Dynamic,
            origin: origin.clone(),
        });
    }
    out
}

/// The right side of a join or lookup: a parenthesized subquery or a table.
pub(super) fn right_side(
    env: &Env<'_>,
    stage: &StageSpan,
    nesting: usize,
) -> (Scope, Option<String>, usize) {
    let (body, params) = skip_params(env, stage.first + 1, stage.end);
    let kind = params
        .iter()
        .find(|(k, _)| k == "kind")
        .map(|(_, v)| v.to_ascii_lowercase());
    if env.is(body, TokenKind::LParen) {
        let close = env.matching_close(body, stage.end);
        return (
            expression_scope(env, body + 1, close, nesting + 1),
            kind,
            close + 1,
        );
    }
    if let Some((_, after)) = env.name_at(body, stage.end) {
        let end = find_word(env, body, stage.end, "on").unwrap_or(after);
        return (source_scope(env, body, end, nesting + 1), kind, end);
    }
    (Scope::unknown(), kind, body)
}

/// Scope of the right side of the join or lookup stage `stage`.
pub fn join_right_scope(env: &Env<'_>, stage: &StageSpan, nesting: usize) -> Scope {
    right_side(env, stage, nesting).0
}

pub(super) fn join_output(env: &Env<'_>, stage: &StageSpan, left: &Scope, nesting: usize) -> Scope {
    let (right, kind, _) = right_side(env, stage, nesting);
    let kind = kind.unwrap_or_else(|| {
        if stage.operator == "lookup" {
            "leftouter".into()
        } else {
            "innerunique".into()
        }
    });
    let mut out = left.clone();
    out.exact = left.exact && right.exact;
    match kind.as_str() {
        "leftanti" | "leftsemi" | "leftantisemi" => return out,
        "rightanti" | "rightsemi" | "rightantisemi" => {
            let mut r = right;
            r.exact = out.exact;
            return r;
        }
        _ => {}
    }
    let keys: Vec<String> = find_word(env, stage.first, stage.end, "on")
        .map(|on| {
            items(env, on + 1, stage.end)
                .iter()
                .filter_map(|i| {
                    env.name_at(i.expr.0, i.expr.1)
                        .filter(|(_, n)| *n == i.expr.1)
                        .map(|(n, _)| n)
                })
                .collect()
        })
        .unwrap_or_default();
    for col in right.columns.iter() {
        if stage.operator == "lookup" && keys.contains(&col.name) {
            continue;
        }
        let mut name = col.name.clone();
        if out.column(&name).is_some() {
            let mut k = 1;
            while out.column(&format!("{}{k}", col.name)).is_some() {
                k += 1;
            }
            name = format!("{}{k}", col.name);
        }
        out.columns_mut().push(ScopeColumn {
            name,
            ..col.clone()
        });
    }
    out
}

pub(super) fn union_output(
    env: &Env<'_>,
    stage: &StageSpan,
    input: &Scope,
    nesting: usize,
    has_input: bool,
) -> Scope {
    let (body, params) = skip_params(env, stage.first + 1, stage.end);
    let mut out = if has_input {
        input.clone()
    } else {
        Scope {
            exact: true,
            ..Scope::default()
        }
    };
    let mut legs = 0;
    for item in items(env, body, stage.end) {
        let (s, e) = item.expr;
        let leg = if env.is(s, TokenKind::LParen) {
            let close = env.matching_close(s, e);
            expression_scope(env, s + 1, close, nesting + 1)
        } else if env.is(s, TokenKind::Ident)
            && env.text[env.toks[s].start..env.toks[e - 1].end].contains('*')
        {
            Scope::unknown()
        } else {
            source_scope(env, s, e, nesting + 1)
        };
        legs += 1;
        out.exact &= leg.exact;
        for c in leg.columns.iter() {
            match out.column(&c.name).map(|same| same.ty) {
                None => out.columns_mut().push(c.clone()),
                // Two types under one name become two columns, `a_long` and
                // `a_string`.
                Some(ty) if ty != c.ty || ty == KqlType::Unknown => out.exact = false,
                Some(_) => {}
            }
        }
    }
    if legs > 1 || has_input {
        out.source_table = None;
        out.source_expr = None;
    }
    if let Some((_, name)) = params.iter().find(|(k, _)| k == "withsource") {
        out.columns_mut().insert(
            0,
            ScopeColumn {
                name: name.clone(),
                ty: KqlType::String,
                origin: stage_origin(stage),
            },
        );
    }
    out
}
