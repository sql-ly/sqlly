//! Local type inference for expressions.

use super::*;

/// Every comparison operator (the one list; `error_fix` narrows it).
pub(in crate::kql) const COMPARISONS: &[&str] =
    &["==", "!=", "=~", "!~", "<", ">", "<=", ">=", "<>"];

/// The type of the expression `[s, e)`, as far as can be told locally.
pub fn infer_type(env: &Env<'_>, s: usize, e: usize, scope: &Scope) -> KqlType {
    if s >= e {
        return KqlType::Unknown;
    }
    // A depth-0 comparison or logical word makes it a predicate.
    let mut depth = 0i32;
    for i in s..e {
        let t = &env.toks[i];
        match t.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => depth -= 1,
            TokenKind::Op if depth == 0 => {
                let text = t.text(env.text);
                if COMPARISONS.contains(&text) || text.starts_with('!') {
                    return KqlType::Bool;
                }
            }
            TokenKind::Ident if depth == 0 && i > s => {
                let w = t.text(env.text).to_ascii_lowercase();
                if WORD_OPERATORS.contains(&w.as_str()) {
                    return KqlType::Bool;
                }
            }
            _ => {}
        }
    }
    // Binary arithmetic at depth 0: split at the last `+`/`-` (lowest
    // precedence, left-associative), else at the last `*`/`/`/`%`.
    if let Some(split) = arithmetic_split(env, s, e) {
        let op = env.toks[split].text(env.text);
        let left = infer_type(env, s, split, scope);
        let right = infer_type(env, split + 1, e, scope);
        return arithmetic_type(op, left, right);
    }
    let t = &env.toks[s];
    if s + 1 < e && (env.is_op(s, "-") || env.is_op(s, "+")) {
        return infer_type(env, s + 1, e, scope);
    }
    match t.kind {
        TokenKind::String => KqlType::String,
        TokenKind::Number => number_literal_type(t.text(env.text)),
        TokenKind::LParen => {
            let close = env.matching_close(s, e);
            infer_type(env, s + 1, close, scope)
        }
        TokenKind::Ident | TokenKind::LBracket => {
            let Some((name, next)) = env.name_at(s, e) else {
                return KqlType::Unknown;
            };
            if next < e && env.is(next, TokenKind::LParen) {
                return call_type(env, &name, next, e, scope);
            }
            if next < e && (env.is(next, TokenKind::Dot) || env.is(next, TokenKind::LBracket)) {
                return KqlType::Dynamic;
            }
            match name.as_str() {
                "true" | "false" => return KqlType::Bool,
                _ => {}
            }
            if let Some(c) = scope.column(&name) {
                return c.ty;
            }
            if let Some(LetBinding::Scalar(ty)) = env.lets.get(&name) {
                return *ty;
            }
            KqlType::Unknown
        }
        _ => KqlType::Unknown,
    }
}

/// The type of a number token as written: `1d`, `5minutes` and `1.5h` are
/// timespans (a unit suffix), `1.5` and `1e5` are reals, the rest are longs.
/// The one place number literals are typed, for inference and error fixes.
pub fn number_literal_type(text: &str) -> KqlType {
    let hex = text.starts_with("0x") || text.starts_with("0X");
    if !hex && text.chars().last().is_some_and(|c| c.is_ascii_alphabetic()) {
        KqlType::TimeSpan
    } else if !hex && text.contains(['.', 'e', 'E']) {
        KqlType::Real
    } else {
        KqlType::Long
    }
}

/// The depth-0 binary arithmetic operator `[s, e)` splits at, if any. An
/// operator at the start, or after another operator, `(` or `,`, is unary.
pub(super) fn arithmetic_split(env: &Env<'_>, s: usize, e: usize) -> Option<usize> {
    let mut depth = 0i32;
    let mut additive = None;
    let mut multiplicative = None;
    for i in s..e {
        let t = &env.toks[i];
        match t.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => depth -= 1,
            TokenKind::Op if depth == 0 && i > s => {
                let prev = &env.toks[i - 1];
                if matches!(
                    prev.kind,
                    TokenKind::Op | TokenKind::LParen | TokenKind::Comma
                ) {
                    continue;
                }
                match t.text(env.text) {
                    "+" | "-" => additive = Some(i),
                    "*" | "/" | "%" => multiplicative = Some(i),
                    _ => {}
                }
            }
            _ => {}
        }
    }
    additive.or(multiplicative).filter(|&i| i + 1 < e)
}

/// The result type of `left op right` under Kusto's arithmetic rules;
/// `Unknown` when an operand is unknown or the pair is not numeric or time.
pub(super) fn arithmetic_type(op: &str, left: KqlType, right: KqlType) -> KqlType {
    use KqlType::*;
    let numeric = |t: KqlType| matches!(t, Int | Long | Real | Decimal);
    match (left, right) {
        (DateTime, DateTime) if op == "-" => TimeSpan,
        (DateTime, TimeSpan) if op == "+" || op == "-" => DateTime,
        (TimeSpan, DateTime) if op == "+" => DateTime,
        (TimeSpan, TimeSpan) if op == "+" || op == "-" => TimeSpan,
        (TimeSpan, TimeSpan) if op == "/" => Real,
        (TimeSpan, n) if numeric(n) && (op == "*" || op == "/") => TimeSpan,
        (n, TimeSpan) if numeric(n) && op == "*" => TimeSpan,
        (a, b) if numeric(a) && numeric(b) => {
            if a == Decimal || b == Decimal {
                Decimal
            } else if a == Real || b == Real {
                Real
            } else if a == Int && b == Int {
                Int
            } else {
                Long
            }
        }
        _ => Unknown,
    }
}

pub(super) fn call_type(
    env: &Env<'_>,
    name: &str,
    open: usize,
    e: usize,
    scope: &Scope,
) -> KqlType {
    let literal = KqlType::parse(name);
    if literal != KqlType::Unknown && name != "string" {
        // datetime(…), timespan(…), dynamic(…), guid(…), int(…), long(…)…
        return literal;
    }
    match name {
        "time" => return KqlType::TimeSpan,
        "typeof" => return KqlType::Unknown,
        _ => {}
    }
    let ty = env.vocab.return_type(name);
    if ty != KqlType::Unknown {
        return ty;
    }
    // "any": the type of the argument that carries the value.
    let close = env.matching_close(open, e);
    let args = items(env, open + 1, close);
    let carrier = match name {
        "iff" | "iif" => 1,
        _ => 0,
    };
    args.get(carrier)
        .map(|a| infer_type(env, a.expr.0, a.expr.1, scope))
        .map(|t| match name {
            "sum" | "sumif" if t == KqlType::Int => KqlType::Long,
            _ => t,
        })
        .unwrap_or(KqlType::Unknown)
}
