//! Names a script binds: `let` statements and declared query parameters.

use super::*;

/// Binds every `let` statement that ends before `before` (byte offset), in
/// order, so later statements see earlier names. Each query runs on its own,
/// so only the names of the query around `before` count.
pub fn bind_lets(env: &mut Env<'_>, parsed: &Parsed, before: usize) {
    let mut query = 0;
    for st in &parsed.statements {
        if st.region_start <= before && st.query != query {
            env.lets.clear();
            query = st.query;
        }
        if st.region_end > before {
            continue;
        }
        bind_statement(env, st);
    }
}

/// Binds the names one statement declares: a `let`, or the parameters of
/// `declare query_parameters(name:type, …)`. Other statements bind nothing.
pub(super) fn bind_statement(env: &mut Env<'_>, st: &StatementSpan) {
    match st.kind {
        StatementKind::Let => {
            let Some((name, after)) = env.name_at(st.first + 1, st.last) else {
                return;
            };
            if !env.is_op(after, "=") {
                return;
            }
            let binding = let_body_binding(env, after + 1, st.last);
            env.lets.insert(name, binding);
        }
        StatementKind::Declare => bind_query_parameters(env, st),
        _ => {}
    }
}

/// `declare query_parameters(p:string, n:long = 5, T:(x:long))`: each
/// parameter is a name later statements may use.
pub(super) fn bind_query_parameters(env: &mut Env<'_>, st: &StatementSpan) {
    if !env.is_word(st.first + 1, "query_parameters") || !env.is(st.first + 2, TokenKind::LParen) {
        return;
    }
    let open = st.first + 2;
    let close = env.matching_close(open, st.last);
    for item in items(env, open + 1, close) {
        let (s, e) = item.expr;
        let Some((name, next)) = env.name_at(s, e) else {
            continue;
        };
        if !env.is_op(next, ":") || next + 1 >= e {
            continue;
        }
        let binding = if env.is(next + 1, TokenKind::LParen) {
            LetBinding::Tabular(Scope::unknown())
        } else {
            LetBinding::Scalar(KqlType::parse(env.tok_text(next + 1)))
        };
        env.lets.insert(name, binding);
    }
}

pub(super) fn let_body_binding(env: &Env<'_>, body: usize, end: usize) -> LetBinding {
    if body >= end {
        return LetBinding::Scalar(KqlType::Unknown);
    }
    // `let f = (a:int) { … }` or `let f = view () { … }`.
    if env.is_word(body, "view")
        || (env.is(body, TokenKind::LParen) && {
            let close = env.matching_close(body, end);
            env.is(close + 1, TokenKind::LBrace)
        })
    {
        return LetBinding::Function;
    }
    let tabular = (body..end).any(|i| env.is(i, TokenKind::Pipe))
        || env.name_at(body, end).is_some_and(|(n, next)| {
            (next == end || env.is(next, TokenKind::Dot) || env.is(next, TokenKind::LParen))
                && (env.schema.table(&n).is_some()
                    || matches!(env.lets.get(&n), Some(LetBinding::Tabular(_)))
                    || matches!(
                        n.as_str(),
                        "datatable"
                            | "materialize"
                            | "union"
                            | "range"
                            | "print"
                            | "cluster"
                            | "database"
                    ))
        });
    if tabular {
        let inner = if env.is_word(body, "materialize") && env.is(body + 1, TokenKind::LParen) {
            let close = env.matching_close(body + 1, end);
            (body + 2, close)
        } else {
            (body, end)
        };
        return LetBinding::Tabular(expression_scope(env, inner.0, inner.1, 1));
    }
    LetBinding::Scalar(infer_type(env, body, end, &Scope::default()))
}
