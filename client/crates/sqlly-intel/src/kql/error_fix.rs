//! Error → fix: reads a Kusto service error (plain text or the OneApiError
//! JSON body), maps it to a source range in the query that was sent, and
//! offers quick fixes from the schema in scope at that stage: the closest
//! names (case, spelling, abbreviation), bracket-quoting a name with special
//! characters, and an explicit cast for a type mismatch. Every fix says
//! whether it can change which rows come back.

use sqlly_lang::kql::lexer::{Token, TokenKind};

use super::analysis::{Env, LetBinding, all_pipelines, bind_lets, parsed, unquote};
use super::complete::quote_name;
use super::diagnostics::KqlEdit;
use super::schema::{KqlEntityKind, KqlSchema, KqlType};
use super::vocabulary::vocabulary;

/// Most name suggestions offered for one error.
pub const MAX_NAME_SUGGESTIONS: usize = 3;

/// What an unresolved name was expected to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameCategory {
    /// A column or scalar variable.
    Scalar,
    /// A column, table or tabular variable.
    TableOrColumn,
    Table,
    Function,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KustoErrorKind {
    UnresolvedName {
        name: String,
        category: NameCategory,
    },
    /// Operands of incompatible types; the types the message names, in order.
    TypeMismatch {
        types: Vec<KqlType>,
    },
    /// A function or operator was called with too few arguments.
    MissingArgument {
        function: Option<String>,
    },
    Syntax {
        token: Option<String>,
    },
    Other,
}

/// A Kusto error message, parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KustoError {
    pub kind: KustoErrorKind,
    /// `SEM0100`, `SYN0002`, `KS142`, … when present.
    pub code: Option<String>,
    /// The operator the message blames (`'where' operator: …`), lower-cased.
    pub operator: Option<String>,
    /// The most specific message text found.
    pub message: String,
    /// 1-based line and 0-based character column in the query text sent.
    pub position: Option<(usize, usize)>,
}

fn lower_find(hay: &str, needle: &str) -> Option<usize> {
    hay.to_ascii_lowercase().find(needle)
}

/// The text between the first pair of quotes (`'…'` or `"…"`) at or after `from`.
fn quoted_from(s: &str, from: usize) -> Option<String> {
    let rest = s.get(from..)?;
    let (open, quote) = rest.char_indices().find(|(_, c)| *c == '\'' || *c == '"')?;
    let body = &rest[open + 1..];
    // The service shows a name that needs quoting as `'["my col"]'`.
    if let Some(inner) = body.strip_prefix("[\"")
        && let Some(close) = inner.find("\"]")
    {
        return Some(inner[..close].to_string());
    }
    let close = body.find(quote)?;
    Some(body[..close].to_string())
}

fn quoted_after(s: &str, phrase: &str) -> Option<String> {
    let at = lower_find(s, phrase)?;
    quoted_from(s, at + phrase.len())
}

fn error_code(s: &str) -> Option<String> {
    s.split(|c: char| !c.is_ascii_alphanumeric())
        .find(|w| {
            let letters = w.chars().take_while(|c| c.is_ascii_uppercase()).count();
            (2..=4).contains(&letters)
                && w.len() > letters + 1
                && w[letters..].chars().all(|c| c.is_ascii_digit())
        })
        .map(str::to_string)
}

fn blamed_operator(s: &str) -> Option<String> {
    let at = lower_find(s, "' operator")?;
    let open = s[..at].rfind(['\'', '"'])?;
    let word = &s[open + 1..at];
    (!word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))
    .then(|| match word.to_ascii_lowercase().as_str() {
        "mvexpand" => "mv-expand".to_string(),
        "mvapply" => "mv-apply".to_string(),
        word => word.to_string(),
    })
}

/// Whether the service means the stage `written` when it blames `blamed`: it
/// says `order` for a `sort`, too.
fn same_operator(written: &str, blamed: &str) -> bool {
    let one_name = |word: &str| match word {
        "sort" => "order".to_string(),
        "filter" => "where".to_string(),
        "limit" => "take".to_string(),
        word => word.to_string(),
    };
    one_name(written) == one_name(blamed)
}

fn numbers_after(s: &str, marker: &str) -> Option<(usize, usize)> {
    let at = lower_find(s, marker)?;
    let rest = &s[at + marker.len()..];
    let mut nums = rest
        .split(|c: char| !c.is_ascii_digit())
        .filter(|w| !w.is_empty())
        .take(2)
        .map(|w| w.parse::<usize>().ok());
    let line = nums.next()??;
    let col = nums.next()??;
    Some((line.max(1), col))
}

/// The service counts characters from 1.
fn from_one((line, column): (usize, usize)) -> (usize, usize) {
    (line, column.saturating_sub(1))
}

fn message_types(s: &str) -> Vec<KqlType> {
    let from = lower_find(s, "type").unwrap_or(0);
    let mut out = Vec::new();
    for w in s[from..].split(|c: char| !(c.is_ascii_alphanumeric() || c == '.')) {
        let w = w.trim_end_matches('.');
        let ty = KqlType::parse(w);
        if ty != KqlType::Unknown
            && !w.eq_ignore_ascii_case("object")
            && !w.eq_ignore_ascii_case("time")
            && !w.eq_ignore_ascii_case("date")
            && !out.contains(&ty)
        {
            out.push(ty);
        }
    }
    out
}

fn parse_text(s: &str) -> KustoError {
    let lower = s.to_ascii_lowercase();
    const NAME_PHRASES: &[(&str, NameCategory)] = &[
        (
            "failed to resolve table or column or scalar expression named",
            NameCategory::TableOrColumn,
        ),
        (
            "failed to resolve table or column expression named",
            NameCategory::TableOrColumn,
        ),
        (
            "failed to resolve scalar expression named",
            NameCategory::Scalar,
        ),
        (
            "failed to resolve column or scalar expression named",
            NameCategory::Scalar,
        ),
        ("failed to resolve column named", NameCategory::Scalar),
        ("failed to resolve column reference", NameCategory::Scalar),
        (
            "failed to resolve table expression named",
            NameCategory::Table,
        ),
        ("failed to resolve table", NameCategory::Table),
        ("failed to resolve entity", NameCategory::Table),
        (
            "failed to resolve scalar function named",
            NameCategory::Function,
        ),
        ("failed to resolve function named", NameCategory::Function),
        ("failed to resolve function", NameCategory::Function),
        ("unknown function:", NameCategory::Function),
        ("unknown function", NameCategory::Function),
    ];
    let mut kind = KustoErrorKind::Other;
    for (phrase, category) in NAME_PHRASES {
        if let Some(name) = quoted_after(s, phrase) {
            kind = KustoErrorKind::UnresolvedName {
                name,
                category: *category,
            };
            break;
        }
    }
    // `project-away` and `project-keep` give the name with no quotes.
    const BARE_COLUMN: &str = "failed to resolve attribute as column entity:";
    if kind == KustoErrorKind::Other
        && let Some(at) = lower.find(BARE_COLUMN)
        && let Some(name) = s[at + BARE_COLUMN.len()..].lines().next()
        && !name.trim().is_empty()
    {
        kind = KustoErrorKind::UnresolvedName {
            name: name.trim().to_string(),
            category: NameCategory::Scalar,
        };
    }
    if kind == KustoErrorKind::Other
        && let Some(at) = lower.find("does not refer to any known")
    {
        let category = if lower[at..].starts_with("does not refer to any known function") {
            NameCategory::Function
        } else if lower[at..].starts_with("does not refer to any known table") {
            NameCategory::Table
        } else {
            NameCategory::TableOrColumn
        };
        let name_at = lower[..at].rfind("name").map_or(0, |i| i + 4);
        if let Some(name) = quoted_from(s, name_at) {
            kind = KustoErrorKind::UnresolvedName { name, category };
        }
    }
    if kind == KustoErrorKind::Other
        && [
            "cannot compare values of type",
            "cannot be applied",
            "cannot be used with",
            "type mismatch",
            "types are not compatible",
            "expected a value of type",
            "argument types",
        ]
        .iter()
        .any(|p| lower.contains(p))
    {
        kind = KustoErrorKind::TypeMismatch {
            types: message_types(s),
        };
    }
    if kind == KustoErrorKind::Other
        && (lower.contains("missing argument")
            || (lower.contains("expects") && lower.contains("argument"))
            || lower.contains("requires at least")
            || lower.contains("expected at least"))
    {
        let function = quoted_after(s, "function").or_else(|| {
            let at = lower.find("():")?;
            // The character before the name may be multi-byte (`función():`),
            // so step over its whole width, not one byte.
            let start = s[..at]
                .char_indices()
                .rev()
                .find(|(_, c)| !(c.is_ascii_alphanumeric() || *c == '_'))
                .map_or(0, |(i, c)| i + c.len_utf8());
            Some(s[start..at].to_string()).filter(|n| !n.is_empty())
        });
        kind = KustoErrorKind::MissingArgument { function };
    }
    if kind == KustoErrorKind::Other
        && (lower.contains("syntax error") || lower.contains("could not be parsed"))
    {
        kind = KustoErrorKind::Syntax {
            token: quoted_after(s, " at "),
        };
    }
    KustoError {
        kind,
        code: error_code(s),
        operator: blamed_operator(s),
        message: s.trim().to_string(),
        position: numbers_after(s, "line:position=")
            .map(from_one)
            .or_else(|| numbers_after(s, "on line [")),
    }
}

fn json_usize(v: &serde_json::Value) -> Option<usize> {
    v.as_u64()
        .map(|n| n as usize)
        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
}

/// Parses a Kusto error: plain text (`Semantic error: SEM0100: 'where'
/// operator: Failed to resolve scalar expression named 'x'`) or the
/// OneApiError JSON body (`{"error": {"@message": …, "@errorCode": …,
/// "@line": …, "@pos": …}}`).
pub fn parse_kusto_error(raw: &str) -> KustoError {
    let trimmed = raw.trim();
    if trimmed.starts_with('{')
        && let Ok(json) = serde_json::from_str::<serde_json::Value>(trimmed)
    {
        let err = json.get("error").unwrap_or(&json);
        let field = |k: &str| err.get(k).and_then(|v| v.as_str()).map(str::to_string);
        let message = field("@errorMessage")
            .or_else(|| field("@message"))
            .or_else(|| {
                err.get("innererror")
                    .and_then(|i| i.get("message"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
            })
            .or_else(|| field("message"))
            .unwrap_or_default();
        let mut parsed = parse_text(&message);
        if let Some(code) = field("@errorCode") {
            parsed.code = Some(code);
        }
        let line = err.get("@line").and_then(json_usize);
        let pos = err
            .get("@pos")
            .or_else(|| err.get("@charPositionInLine"))
            .and_then(json_usize);
        if let (Some(line), Some(pos)) = (line, pos) {
            parsed.position = Some(from_one((line.max(1), pos)));
        }
        if let (KustoErrorKind::Syntax { token: None }, Some(tok)) = (&parsed.kind, field("@token"))
        {
            parsed.kind = KustoErrorKind::Syntax { token: Some(tok) };
        }
        return parsed;
    }
    parse_text(trimmed)
}

/// How a suggested name relates to the unresolved one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameMatch {
    /// Same letters, different case (KQL names are case-sensitive).
    CaseOnly,
    /// Within a small edit distance (insert, delete, substitute, transpose).
    Spelling { distance: usize },
    /// A prefix, the initials (`TG` → `TimeGenerated`) or an in-order abbreviation.
    Abbreviation,
}

/// A conversion function for an explicit cast.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CastFunction {
    ToString,
    ToLong,
    ToInt,
    ToReal,
    ToDecimal,
    ToDateTime,
    ToTimeSpan,
    ToBool,
    ToGuid,
}

impl CastFunction {
    pub fn for_type(ty: KqlType) -> Option<CastFunction> {
        Some(match ty {
            KqlType::String => CastFunction::ToString,
            KqlType::Long => CastFunction::ToLong,
            KqlType::Int => CastFunction::ToInt,
            KqlType::Real => CastFunction::ToReal,
            KqlType::Decimal => CastFunction::ToDecimal,
            KqlType::DateTime => CastFunction::ToDateTime,
            KqlType::TimeSpan => CastFunction::ToTimeSpan,
            KqlType::Bool => CastFunction::ToBool,
            KqlType::Guid => CastFunction::ToGuid,
            KqlType::Dynamic | KqlType::Unknown => return None,
        })
    }

    pub fn function(self) -> &'static str {
        match self {
            CastFunction::ToString => "tostring",
            CastFunction::ToLong => "tolong",
            CastFunction::ToInt => "toint",
            CastFunction::ToReal => "toreal",
            CastFunction::ToDecimal => "todecimal",
            CastFunction::ToDateTime => "todatetime",
            CastFunction::ToTimeSpan => "totimespan",
            CastFunction::ToBool => "tobool",
            CastFunction::ToGuid => "toguid",
        }
    }
}

/// Which side of a comparison a cast wraps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CastTarget {
    Column,
    Literal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ErrorFixKind {
    ReplaceName {
        name: String,
        matched_by: NameMatch,
    },
    QuoteName {
        name: String,
    },
    Cast {
        function: CastFunction,
        target: CastTarget,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorFix {
    pub kind: ErrorFixKind,
    pub edits: Vec<KqlEdit>,
    /// True when applying the fix can change which rows the query returns.
    pub changes_semantics: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MappedKustoError {
    pub error: KustoError,
    /// Byte range in the query text, when the error could be located.
    pub range: Option<(usize, usize)>,
    pub fixes: Vec<ErrorFix>,
}

/// Optimal-string-alignment (restricted Damerau-Levenshtein) distance.
pub fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let (n, m) = (a.len(), b.len());
    let mut d = vec![vec![0usize; m + 1]; n + 1];
    for (i, row) in d.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in d[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=n {
        for j in 1..=m {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut v = (d[i - 1][j] + 1)
                .min(d[i][j - 1] + 1)
                .min(d[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                v = v.min(d[i - 2][j - 2] + 1);
            }
            d[i][j] = v;
        }
    }
    d[n][m]
}

fn initials(name: &str) -> String {
    let mut out = String::new();
    let mut prev: Option<char> = None;
    for c in name.chars() {
        let boundary = match prev {
            None => true,
            Some(p) => {
                (c.is_uppercase() && !p.is_uppercase())
                    || (c.is_alphanumeric() && !p.is_alphanumeric())
            }
        };
        if boundary && c.is_alphanumeric() {
            out.extend(c.to_lowercase());
        }
        prev = Some(c);
    }
    out
}

fn is_subsequence(short: &str, long: &str) -> bool {
    let mut it = long.chars();
    short.chars().all(|c| it.any(|l| l == c))
}

fn name_match(typed: &str, candidate: &str) -> Option<NameMatch> {
    if typed == candidate {
        return None;
    }
    let (t, c) = (typed.to_lowercase(), candidate.to_lowercase());
    if t == c {
        return Some(NameMatch::CaseOnly);
    }
    let len = t.chars().count();
    let limit = match len {
        0..=2 => 0,
        3..=5 => 1,
        6..=9 => 2,
        _ => 3,
    };
    // The distance is at least the difference in length, so a candidate
    // that much longer or shorter cannot be within the limit: skip the
    // matrix for it (most columns of a wide table).
    if len.abs_diff(c.chars().count()) <= limit {
        let distance = edit_distance(&t, &c);
        if distance <= limit {
            return Some(NameMatch::Spelling { distance });
        }
    }
    let first_same = t.chars().next() == c.chars().next();
    if len >= 2
        && first_same
        && (c.starts_with(&t) || initials(candidate) == t || (len >= 3 && is_subsequence(&t, &c)))
    {
        return Some(NameMatch::Abbreviation);
    }
    None
}

/// The closest candidates to `typed`, best first: case-only, then spelling
/// by distance, then abbreviations; ties by name.
pub fn closest_names<'a>(
    typed: &str,
    candidates: impl IntoIterator<Item = &'a str>,
) -> Vec<(String, NameMatch)> {
    let rank = |m: &NameMatch| match m {
        NameMatch::CaseOnly => 0,
        NameMatch::Spelling { distance } => 1 + distance,
        NameMatch::Abbreviation => 100,
    };
    let mut out: Vec<(String, NameMatch)> = Vec::new();
    for c in candidates {
        if out.iter().any(|(n, _)| n == c) {
            continue;
        }
        if let Some(m) = name_match(typed, c) {
            out.push((c.to_string(), m));
        }
    }
    out.sort_by(|a, b| rank(&a.1).cmp(&rank(&b.1)).then_with(|| a.0.cmp(&b.0)));
    out.truncate(MAX_NAME_SUGGESTIONS);
    out
}

fn offset_of(text: &str, (line, col): (usize, usize)) -> Option<usize> {
    let mut start = 0;
    for (i, l) in text.split('\n').enumerate() {
        if i + 1 == line {
            let off = l
                .char_indices()
                .nth(col)
                .map_or(l.trim_end_matches('\r').len(), |(o, _)| o);
            return Some(start + off);
        }
        start += l.len() + 1;
    }
    None
}

/// Occurrences of `name` as an identifier or bracketed name (not after a
/// dot, other than that of `$left.` and `$right.`): `(token index, byte
/// range)`.
fn occurrences(
    text: &str,
    toks: &[Token],
    name: &str,
    call_only: bool,
) -> Vec<(usize, (usize, usize))> {
    let mut out = Vec::new();
    for (i, t) in toks.iter().enumerate() {
        let after_dot = i > 0 && toks[i - 1].kind == TokenKind::Dot;
        if after_dot && !(i > 1 && matches!(toks[i - 2].text(text), "$left" | "$right")) {
            continue;
        }
        let hit = match t.kind {
            TokenKind::Ident if t.text(text) == name => Some((t.start, t.end)),
            TokenKind::LBracket
                if toks.get(i + 1).is_some_and(|n| {
                    n.kind == TokenKind::String && unquote(n.text(text)) == name
                }) && toks
                    .get(i + 2)
                    .is_some_and(|n| n.kind == TokenKind::RBracket) =>
            {
                Some((t.start, toks[i + 2].end))
            }
            _ => None,
        };
        let Some(range) = hit else { continue };
        let next = if t.kind == TokenKind::Ident {
            i + 1
        } else {
            i + 3
        };
        let is_call = toks.get(next).is_some_and(|n| n.kind == TokenKind::LParen);
        if call_only && !is_call {
            continue;
        }
        out.push((i, range));
    }
    out
}

struct StageAt {
    operator: String,
    index: usize,
    columns: Vec<(String, KqlType)>,
    region: (usize, usize),
}

fn stages(text: &str, schema: &KqlSchema) -> Vec<StageAt> {
    let mut out = Vec::new();
    for p in &all_pipelines(text, schema).pipelines {
        for st in &p.stages {
            let columns = p
                .scopes
                .get(st.index)
                .map(|s| s.columns.iter().map(|c| (c.name.clone(), c.ty)).collect())
                .unwrap_or_default();
            out.push(StageAt {
                operator: st.operator.clone(),
                index: st.index,
                columns,
                region: (st.region_start, st.region_end),
            });
        }
    }
    out
}

fn stage_at(stages: &[StageAt], offset: usize) -> Option<&StageAt> {
    // Innermost: the smallest region containing the offset.
    stages
        .iter()
        .filter(|s| s.region.0 <= offset && offset <= s.region.1)
        .min_by_key(|s| s.region.1 - s.region.0)
}

fn pick(
    hits: &[(usize, (usize, usize))],
    stages: &[StageAt],
    at: Option<usize>,
    operator: Option<&str>,
) -> Option<(usize, (usize, usize))> {
    if let Some(at) = at {
        return hits
            .iter()
            .min_by_key(|(_, (s, e))| {
                if at < *s {
                    s - at
                } else {
                    at.saturating_sub(*e)
                }
            })
            .copied();
    }
    if let Some(op) = operator
        && let Some(h) = hits.iter().find(|(_, (s, _))| {
            stage_at(stages, *s).is_some_and(|st| same_operator(&st.operator, op))
        })
    {
        return Some(*h);
    }
    hits.first().copied()
}

fn literal_type(text: &str, toks: &[Token], i: usize) -> Option<(KqlType, usize)> {
    let t = toks.get(i)?;
    match t.kind {
        TokenKind::String => Some((KqlType::String, i + 1)),
        TokenKind::Number => Some((super::analysis::number_literal_type(t.text(text)), i + 1)),
        TokenKind::Ident if matches!(t.text(text), "true" | "false") => {
            Some((KqlType::Bool, i + 1))
        }
        TokenKind::Ident
            if matches!(t.text(text), "datetime" | "timespan" | "guid")
                && toks.get(i + 1).is_some_and(|n| n.kind == TokenKind::LParen) =>
        {
            let close = (i + 2..toks.len()).find(|&k| toks[k].kind == TokenKind::RParen)?;
            Some((KqlType::parse(t.text(text)), close + 1))
        }
        _ => None,
    }
}

/// Comparisons a cast can repair. The service compares any two types with
/// `==` and `!=`, so an error about types is never about those; `=~` and `!~`
/// only compare strings.
fn is_castable_comparison(op: &str) -> bool {
    matches!(op, "<" | ">" | "<=" | ">=")
}

fn cast_fixes(
    text: &str,
    toks: &[Token],
    stages: &[StageAt],
    error: &KustoError,
    at: Option<usize>,
    types: &[KqlType],
) -> Option<((usize, usize), Vec<ErrorFix>)> {
    let mut best: Option<((usize, usize), Vec<ErrorFix>, usize)> = None;
    for (i, op) in toks.iter().enumerate() {
        if op.kind != TokenKind::Op || !is_castable_comparison(op.text(text)) || i == 0 {
            continue;
        }
        let Some(stage) = stage_at(stages, op.start) else {
            continue;
        };
        if at.is_none()
            && let Some(blamed) = &error.operator
            && !same_operator(&stage.operator, blamed)
        {
            continue;
        }
        let col_tok = &toks[i - 1];
        let col_start = if i >= 3
            && col_tok.kind == TokenKind::RBracket
            && toks[i - 2].kind == TokenKind::String
            && toks[i - 3].kind == TokenKind::LBracket
        {
            i - 3
        } else {
            i - 1
        };
        let col_name = match toks[col_start].kind {
            TokenKind::Ident => col_tok.text(text).to_string(),
            TokenKind::LBracket => unquote(toks[i - 2].text(text)),
            _ => continue,
        };
        if col_start > 0 && toks[col_start - 1].kind == TokenKind::Dot {
            continue;
        }
        let Some(&(_, col_ty)) = stage.columns.iter().find(|(n, _)| *n == col_name) else {
            continue;
        };
        let Some((lit_ty, lit_end)) = literal_type(text, toks, i + 1) else {
            continue;
        };
        let compatible = col_ty == lit_ty
            || (col_ty.is_numeric() && lit_ty.is_numeric())
            || col_ty == KqlType::Unknown
            || col_ty == KqlType::Dynamic;
        if compatible {
            continue;
        }
        let named = usize::from(types.contains(&col_ty)) + usize::from(types.contains(&lit_ty));
        if named < types.len().min(2) {
            continue;
        }
        let col_range = (toks[col_start].start, col_tok.end);
        let lit_range = (toks[i + 1].start, toks[lit_end - 1].end);
        let (target, ty, range) = if lit_ty == KqlType::String {
            (CastTarget::Literal, col_ty, lit_range)
        } else {
            (CastTarget::Column, lit_ty, col_range)
        };
        let Some(function) = CastFunction::for_type(ty) else {
            continue;
        };
        let fix = ErrorFix {
            kind: ErrorFixKind::Cast { function, target },
            edits: vec![KqlEdit {
                start: range.0,
                end: range.1,
                text: format!("{}({})", function.function(), &text[range.0..range.1]),
            }],
            changes_semantics: target == CastTarget::Column,
        };
        let whole = (col_range.0, lit_range.1);
        let distance = at.map_or(0, |a| {
            if a < whole.0 {
                whole.0 - a
            } else {
                a.saturating_sub(whole.1)
            }
        });
        if best.as_ref().is_none_or(|b| distance < b.2) {
            best = Some((whole, vec![fix], distance));
        }
        if at.is_none() {
            break;
        }
    }
    best.map(|(r, f, _)| (r, f))
}

fn token_at(toks: &[Token], offset: usize) -> Option<(usize, usize)> {
    toks.iter()
        .find(|t| t.end > offset)
        .or_else(|| toks.last())
        .map(|t| (t.start, t.end))
}

/// Maps a Kusto error to `text` (the query that was sent) and offers fixes
/// from the schema in scope at the blamed stage.
pub fn map_kusto_error(text: &str, raw_error: &str, schema: &KqlSchema) -> MappedKustoError {
    let error = parse_kusto_error(raw_error);
    let p = parsed(text);
    let toks = &p.toks;
    let at = error.position.and_then(|pos| offset_of(text, pos));
    let stage_list = stages(text, schema);
    let mut range = at.and_then(|a| token_at(toks, a));
    let mut fixes = Vec::new();
    match &error.kind {
        KustoErrorKind::UnresolvedName { name, category } => {
            let call_only = *category == NameCategory::Function;
            let hits = occurrences(text, toks, name, call_only);
            if let Some((i, r)) = pick(&hits, &stage_list, at, error.operator.as_deref()) {
                range = Some(r);
                // The columns known here are those of the left side.
                if i < 2 || toks[i - 2].text(text) != "$right" {
                    fixes = name_fixes(text, schema, &stage_list, &p, r, name, *category);
                }
            }
        }
        KustoErrorKind::TypeMismatch { types } => {
            if let Some((r, f)) = cast_fixes(text, toks, &stage_list, &error, at, types) {
                range = Some(r);
                fixes = f;
            }
        }
        KustoErrorKind::MissingArgument {
            function: Some(name),
        } => {
            let hits = occurrences(text, toks, name, true);
            if let Some((_, r)) = pick(&hits, &stage_list, at, error.operator.as_deref()) {
                range = Some(r);
            }
        }
        KustoErrorKind::Syntax { token: Some(tok) } if range.is_none() => {
            range = toks
                .iter()
                .find(|t| t.text(text) == tok)
                .map(|t| (t.start, t.end));
        }
        _ => {}
    }
    if range.is_none()
        && let Some(op) = &error.operator
    {
        range = stage_list
            .iter()
            .find(|s| same_operator(&s.operator, op) && s.index > 0)
            .and_then(|s| {
                toks.iter()
                    .find(|t| t.start >= s.region.0 && t.end <= s.region.1)
                    .map(|t| (t.start, t.end))
            });
    }
    MappedKustoError {
        error,
        range,
        fixes,
    }
}

fn name_fixes(
    text: &str,
    schema: &KqlSchema,
    stage_list: &[StageAt],
    p: &super::analysis::Parsed,
    range: (usize, usize),
    name: &str,
    category: NameCategory,
) -> Vec<ErrorFix> {
    let mut env = Env::new(text, p, schema);
    bind_lets(&mut env, p, range.0);
    let stage = stage_at(stage_list, range.0);
    let at_source = stage.is_none_or(|s| s.index == 0);
    let columns: Vec<&str> = stage
        .map(|s| s.columns.iter().map(|(n, _)| n.as_str()).collect())
        .unwrap_or_default();
    let lets = |want: fn(&LetBinding) -> bool| -> Vec<&str> {
        env.lets
            .iter()
            .filter(|(_, b)| want(b))
            .map(|(n, _)| n.as_str())
            .collect()
    };
    let tables = || schema.tables.iter().map(|t| t.name.as_str());
    let mut candidates: Vec<&str> = Vec::new();
    match category {
        NameCategory::Scalar => {
            candidates.extend(&columns);
            candidates.extend(lets(|b| matches!(b, LetBinding::Scalar(_))));
        }
        NameCategory::TableOrColumn => {
            candidates.extend(&columns);
            if at_source || columns.is_empty() {
                candidates.extend(tables());
            }
            candidates.extend(lets(|b| !matches!(b, LetBinding::Function)));
        }
        NameCategory::Table => {
            candidates.extend(tables());
            candidates.extend(lets(|b| matches!(b, LetBinding::Tabular(_))));
        }
        NameCategory::Function => {
            candidates.extend(vocabulary().functions.iter().map(|f| f.name.as_str()));
            candidates.extend(
                schema
                    .tables
                    .iter()
                    .filter(|t| t.kind == KqlEntityKind::Function)
                    .map(|t| t.name.as_str()),
            );
            candidates.extend(lets(|b| matches!(b, LetBinding::Function)));
        }
    }
    // Deterministic order before ranking (let names come from a map).
    candidates.sort_unstable();
    candidates.dedup();
    let mut fixes = Vec::new();
    // `my-col` lexes as `my - col`: quote the whole special-character name.
    for c in &columns {
        let plain = quote_name(c) == *c;
        if !plain && c.len() > name.len() && text[range.0..].starts_with(c) {
            fixes.push(ErrorFix {
                kind: ErrorFixKind::QuoteName {
                    name: c.to_string(),
                },
                edits: vec![KqlEdit {
                    start: range.0,
                    end: range.0 + c.len(),
                    text: quote_name(c),
                }],
                changes_semantics: false,
            });
        }
    }
    for (candidate, matched_by) in closest_names(name, candidates) {
        let replacement = if category == NameCategory::Function {
            candidate.clone()
        } else {
            quote_name(&candidate)
        };
        fixes.push(ErrorFix {
            kind: ErrorFixKind::ReplaceName {
                name: candidate,
                matched_by,
            },
            edits: vec![KqlEdit {
                start: range.0,
                end: range.1,
                text: replacement,
            }],
            changes_semantics: false,
        });
    }
    fixes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kql::schema::{KqlColumn, KqlTable};

    fn schema() -> KqlSchema {
        let mut fun = KqlTable::new("GetErrors", vec![]);
        fun.kind = KqlEntityKind::Function;
        KqlSchema::new(
            "Samples",
            vec![
                KqlTable::new(
                    "StormEvents",
                    vec![
                        KqlColumn::new("StartTime", KqlType::DateTime),
                        KqlColumn::new("State", KqlType::String),
                        KqlColumn::new("Severity", KqlType::String),
                        KqlColumn::new("DamageProperty", KqlType::Long),
                        KqlColumn::new("event-id", KqlType::String),
                        KqlColumn::new("TimeGenerated", KqlType::DateTime),
                    ],
                ),
                KqlTable::new("Logs", vec![KqlColumn::new("Message", KqlType::String)]),
                fun,
            ],
        )
    }

    /// (message, expected kind)
    fn corpus() -> Vec<(&'static str, KustoErrorKind)> {
        use KustoErrorKind as K;
        use NameCategory as C;
        let name = |n: &str, c| K::UnresolvedName {
            name: n.into(),
            category: c,
        };
        vec![
            (
                "Semantic error: 'where' operator: Failed to resolve scalar expression named 'Sevrity'",
                name("Sevrity", C::Scalar),
            ),
            (
                "SEM0100: 'project' operator: Failed to resolve scalar expression named 'state'",
                name("state", C::Scalar),
            ),
            (
                "Semantic error: SEM0100: Failed to resolve table or column expression named 'StormEvent'",
                name("StormEvent", C::TableOrColumn),
            ),
            (
                "Failed to resolve table or column or scalar expression named 'Logz'",
                name("Logz", C::TableOrColumn),
            ),
            (
                "SEM0260: Unknown function: 'contans'.",
                name("contans", C::Function),
            ),
            (
                "'summarize' operator: Failed to resolve function named 'cnt'",
                name("cnt", C::Function),
            ),
            (
                "KS142: The name 'Stat' does not refer to any known column, table, variable or function.",
                name("Stat", C::TableOrColumn),
            ),
            (
                "The name 'tolowr' does not refer to any known function.",
                name("tolowr", C::Function),
            ),
            (
                "Semantic error: 'where' operator: Cannot compare values of types datetime and string. Try adding explicit casts",
                K::TypeMismatch {
                    types: vec![KqlType::DateTime, KqlType::String],
                },
            ),
            (
                "The operator '>' cannot be applied to operands of type 'string' and 'long'",
                K::TypeMismatch {
                    types: vec![KqlType::String, KqlType::Long],
                },
            ),
            (
                "SEM0001: Arithmetic expression cannot be carried-out between StringBuffer and Int64 type mismatch",
                K::TypeMismatch { types: vec![] },
            ),
            (
                "SEM0219: Function 'ago' expects 1 argument(s).",
                K::MissingArgument {
                    function: Some("ago".into()),
                },
            ),
            (
                "arg_max(): function expects at least 2 arguments",
                K::MissingArgument {
                    function: Some("arg_max".into()),
                },
            ),
            (
                "Syntax error: SYN0002: Query could not be parsed at '|' on line [2,0]",
                K::Syntax {
                    token: Some("|".into()),
                },
            ),
            (
                "Request is invalid and cannot be processed: Syntax error: A recognition error occurred. [line:position=1:9]",
                K::Syntax { token: None },
            ),
            (
                "Partial query failure: Low memory condition (E_LOW_MEMORY_CONDITION)",
                K::Other,
            ),
            (
                r#"{"error":{"code":"General_BadRequest","message":"Request is invalid and cannot be executed.","@type":"Kusto.Data.Exceptions.SemanticException","@message":"Semantic error: 'where' operator: Failed to resolve scalar expression named 'Sevrity'","@errorCode":"SEM0100","@errorMessage":"'where' operator: Failed to resolve scalar expression named 'Sevrity'","@permanent":true}}"#,
                name("Sevrity", C::Scalar),
            ),
            (
                r#"{"error":{"code":"BadRequest_SyntaxError","message":"Request is invalid and cannot be executed.","@type":"Kusto.Data.Exceptions.SyntaxException","@message":"Syntax error: Query could not be parsed","@errorCode":"SYN0002","@line":"2","@pos":"9","@token":"=="}}"#,
                K::Syntax {
                    token: Some("==".into()),
                },
            ),
        ]
    }

    #[test]
    fn message_corpus_parses() {
        let corpus = corpus();
        assert!(corpus.len() >= 15);
        for (msg, kind) in corpus {
            assert_eq!(parse_kusto_error(msg).kind, kind, "{msg}");
        }
        let e = parse_kusto_error(
            "Semantic error: SEM0100: 'project-away' operator: Failed to resolve scalar expression named 'x'",
        );
        assert_eq!(e.code.as_deref(), Some("SEM0100"));
        assert_eq!(e.operator.as_deref(), Some("project-away"));
        let e = parse_kusto_error("Query could not be parsed at '|' on line [2,4]");
        assert_eq!(e.position, Some((2, 4)));
        let e = parse_kusto_error(&corpus_json_syntax());
        assert_eq!(e.code.as_deref(), Some("SYN0002"));
        assert_eq!(e.position, Some((2, 8)));
        assert_eq!(parse_kusto_error("").kind, KustoErrorKind::Other);
        assert_eq!(parse_kusto_error("{not json").kind, KustoErrorKind::Other);
    }

    fn corpus_json_syntax() -> String {
        r#"{"error":{"@message":"Syntax error","@errorCode":"SYN0002","@line":2,"@pos":9}}"#.into()
    }

    fn fix_texts(m: &MappedKustoError) -> Vec<(String, bool)> {
        m.fixes
            .iter()
            .map(|f| (f.edits[0].text.clone(), f.changes_semantics))
            .collect()
    }

    #[test]
    fn unresolved_column_maps_to_range_with_suggestions() {
        let q = "StormEvents\n| where Sevrity == 'High'\n| project State";
        let m = map_kusto_error(
            q,
            "Semantic error: 'where' operator: Failed to resolve scalar expression named 'Sevrity'",
            &schema(),
        );
        let (s, e) = m.range.unwrap();
        assert_eq!(&q[s..e], "Sevrity");
        assert_eq!(fix_texts(&m), vec![("Severity".to_string(), false)]);
        assert_eq!(
            m.fixes[0].kind,
            ErrorFixKind::ReplaceName {
                name: "Severity".into(),
                matched_by: NameMatch::Spelling { distance: 1 }
            }
        );
        // Case-only first, abbreviation last.
        let q = "StormEvents | project state, TG";
        let m = map_kusto_error(
            q,
            "'project' operator: Failed to resolve scalar expression named 'state'",
            &schema(),
        );
        assert_eq!(m.fixes[0].edits[0].text, "State");
        assert_eq!(
            m.fixes[0].kind,
            ErrorFixKind::ReplaceName {
                name: "State".into(),
                matched_by: NameMatch::CaseOnly
            }
        );
        let m = map_kusto_error(
            q,
            "'project' operator: Failed to resolve scalar expression named 'TG'",
            &schema(),
        );
        assert_eq!(
            m.fixes[0].kind,
            ErrorFixKind::ReplaceName {
                name: "TimeGenerated".into(),
                matched_by: NameMatch::Abbreviation
            }
        );
    }

    #[test]
    fn special_character_names_are_quoted() {
        let q = "StormEvents | where event-id == 'x'";
        let m = map_kusto_error(
            q,
            "Failed to resolve scalar expression named 'event'",
            &schema(),
        );
        let quote = &m.fixes[0];
        assert_eq!(
            quote.kind,
            ErrorFixKind::QuoteName {
                name: "event-id".into()
            }
        );
        assert_eq!(&q[quote.edits[0].start..quote.edits[0].end], "event-id");
        assert_eq!(quote.edits[0].text, "['event-id']");
        assert!(!quote.changes_semantics);
        // A suggestion with special characters is inserted quoted.
        let q = "StormEvents | project eventid";
        let m = map_kusto_error(
            q,
            "Failed to resolve scalar expression named 'eventid'",
            &schema(),
        );
        assert_eq!(m.fixes[0].edits[0].text, "['event-id']");
    }

    #[test]
    fn unresolved_table_and_function() {
        let q = "StormEvent | take 10";
        let m = map_kusto_error(
            q,
            "Failed to resolve table or column expression named 'StormEvent'",
            &schema(),
        );
        assert_eq!(m.range, Some((0, 10)));
        assert_eq!(m.fixes[0].edits[0].text, "StormEvents");
        let q = "let Recent = StormEvents | take 5;\nRecnt | count";
        let m = map_kusto_error(
            q,
            "Failed to resolve table expression named 'Recnt'",
            &schema(),
        );
        assert_eq!(m.fixes[0].edits[0].text, "Recent");
        let q = "StormEvents | where State contains 'x' | extend l = tolowr(State)";
        let m = map_kusto_error(q, "SEM0260: Unknown function: 'tolowr'.", &schema());
        let (s, e) = m.range.unwrap();
        assert_eq!(&q[s..e], "tolowr");
        assert_eq!(m.fixes[0].edits[0].text, "tolower");
        let q = "GetErorrs() | take 1";
        let m = map_kusto_error(
            q,
            "The name 'GetErorrs' does not refer to any known function.",
            &schema(),
        );
        assert_eq!(m.fixes[0].edits[0].text, "GetErrors");
    }

    #[test]
    fn type_mismatch_offers_casts() {
        let q = "StormEvents | where StartTime > '2024-01-01' | take 5";
        let m = map_kusto_error(
            q,
            "'where' operator: Cannot compare values of types datetime and string. Try adding explicit casts",
            &schema(),
        );
        let (s, e) = m.range.unwrap();
        assert_eq!(&q[s..e], "StartTime > '2024-01-01'");
        assert_eq!(
            m.fixes[0].kind,
            ErrorFixKind::Cast {
                function: CastFunction::ToDateTime,
                target: CastTarget::Literal
            }
        );
        assert_eq!(
            fix_texts(&m),
            vec![("todatetime('2024-01-01')".into(), false)]
        );
        let q = "StormEvents | where State > 5";
        let m = map_kusto_error(
            q,
            "Cannot compare values of types string and long",
            &schema(),
        );
        assert_eq!(fix_texts(&m), vec![("tolong(State)".into(), true)]);
        // `==` between two types is no error, so the other comparison is.
        let q = "StormEvents | where DamageProperty == '5' and StartTime > '2024-01-01'";
        let m = map_kusto_error(
            q,
            "Cannot compare values of types datetime and string. Try adding explicit casts",
            &schema(),
        );
        assert_eq!(
            fix_texts(&m),
            vec![("todatetime('2024-01-01')".into(), false)]
        );
        // Compatible comparisons are skipped in favor of the broken one.
        let q = "StormEvents | where DamageProperty > 1 | where Severity > 2";
        let m = map_kusto_error(
            q,
            "Cannot compare values of types string and long",
            &schema(),
        );
        assert_eq!(fix_texts(&m), vec![("tolong(Severity)".into(), true)]);
    }

    #[test]
    fn positions_and_fallbacks() {
        let q = "StormEvents\n| where State = 'x'";
        let m = map_kusto_error(
            q,
            "Syntax error: SYN0002: Query could not be parsed at '=' on line [2,14]",
            &schema(),
        );
        let (s, e) = m.range.unwrap();
        assert_eq!(&q[s..e], "=");
        assert!(m.fixes.is_empty());
        // Two occurrences: the position picks the second.
        let q = "StormEvents | where Sevrity == 'a'\n| where Sevrity == 'b'";
        let raw = r#"{"error":{"@message":"Failed to resolve scalar expression named 'Sevrity'","@line":2,"@pos":9}}"#;
        let m = map_kusto_error(q, raw, &schema());
        assert_eq!(m.range.unwrap().0, q.rfind("Sevrity").unwrap());
        let m = map_kusto_error(
            "StormEvents | summarize arg_max(StartTime) by State",
            "arg_max(): function expects at least 2 arguments",
            &schema(),
        );
        assert_eq!(m.range, Some((24, 31)));
        assert!(m.fixes.is_empty());
        let m = map_kusto_error("T | take 1", "Something unexpected", &schema());
        assert_eq!(m.range, None);
        assert!(m.fixes.is_empty());
        // Positions past the end clamp to the last token instead of panicking.
        let m = map_kusto_error("T", "Query could not be parsed on line [9,99]", &schema());
        assert_eq!(m.range, None);
        let m = map_kusto_error("T", "Query could not be parsed on line [1,99]", &schema());
        assert_eq!(m.range, Some((0, 1)));
    }

    /// Messages as an Azure Data Explorer cluster returned them.
    #[test]
    fn messages_of_a_live_cluster_find_their_name() {
        let lead = "General_BadRequest: Request is invalid and cannot be processed: ";
        for (q, message, start, fix) in [
            (
                "StormEvents | project-away Stat",
                "Semantic error: SEM0719: project-away operator: Failed to resolve attribute as column entity: Stat",
                27,
                "State",
            ),
            (
                "StormEvents | project-rename a=Stat",
                "Semantic error: SEM0001: project-rename: Failed to resolve column reference 'Stat'",
                31,
                "State",
            ),
            (
                "StormEvents | lookup Logs on $left.Stat==$right.Message",
                "Semantic error: SEM0100: 'lookup' operator: Failed to resolve column named 'Stat'",
                35,
                "State",
            ),
            (
                "StormEvents | project ['event id']",
                "Semantic error: SEM0100: 'project' operator: Failed to resolve scalar expression named '[\"event id\"]'",
                22,
                "['event-id']",
            ),
            (
                "StormEvents | extend Stat = 1 | project-away Stat | sort by Stat",
                "Semantic error: SEM0100: 'order' operator: Failed to resolve scalar expression named 'Stat'",
                60,
                "State",
            ),
            (
                "StormEvents | join Logz on State",
                "Semantic error: SEM0100: 'join' operator: Failed to resolve table or column or scalar or graph expression named 'Logz'",
                19,
                "Logs",
            ),
        ] {
            let m = map_kusto_error(q, &format!("{lead}{message}"), &schema());
            assert_eq!(m.range.map(|r| r.0), Some(start), "{q}");
            assert_eq!(m.fixes[0].edits[0].text, fix, "{q}");
        }
        assert_eq!(
            parse_kusto_error("'mvexpand' operator: Failed to resolve scalar expression named 'x'")
                .operator
                .as_deref(),
            Some("mv-expand")
        );
        // A column missing on the right gets no names from the left.
        let m = map_kusto_error(
            "StormEvents | lookup Logs on $left.State==$right.Stat",
            "'lookup' operator: Failed to resolve column named 'Stat'",
            &schema(),
        );
        assert_eq!(m.range, Some((49, 53)));
        assert!(m.fixes.is_empty());
    }

    /// `Events || take 1` came back with 1:9, the second bar.
    #[test]
    fn positions_of_the_service_count_from_one() {
        let q = "Events || take 1";
        let m = map_kusto_error(
            q,
            "Syntax error: SYN0002: Query operator expected. [line:position=1:9]",
            &schema(),
        );
        assert_eq!(m.range, Some((8, 9)));
    }

    #[test]
    fn random_slices_never_panic() {
        let queries = [
            "StormEvents\n| where Sevrity == 'High' and StartTime > '2024'\n| project ['event-id'], State",
            "let f = (n:int) { StormEvents | take n };\nf(3) | join (Logs | where Message has 'x') on $left.State == $right.Message",
            "é🎉 | where x == 5 // c\n| summarize arg_max(StartTime) by State",
        ];
        let messages: Vec<String> = corpus().into_iter().map(|(m, _)| m.to_string()).collect();
        let schema = schema();
        let mut seed: u64 = 0x2545_F491_4F6C_DD1D;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let cut = |s: &str, n: u64| {
            let mut i = (n % (s.len() as u64 + 1)) as usize;
            while !s.is_char_boundary(i) {
                i -= 1;
            }
            i
        };
        for _ in 0..600 {
            let q = queries[(next() % queries.len() as u64) as usize];
            let m = &messages[(next() % messages.len() as u64) as usize];
            let (a, b) = (cut(q, next()), cut(q, next()));
            let q = &q[a.min(b)..a.max(b)];
            let m = &m[..cut(m, next())];
            let mapped = map_kusto_error(q, m, &schema);
            if let Some((s, e)) = mapped.range {
                assert!(s <= e && e <= q.len());
            }
            for f in &mapped.fixes {
                for edit in &f.edits {
                    assert!(edit.start <= edit.end && edit.end <= q.len());
                }
            }
        }
    }

    #[test]
    fn closest_names_rank_and_limits() {
        assert_eq!(edit_distance("Sevrity", "Severity"), 1);
        assert_eq!(edit_distance("ab", "ba"), 1);
        assert_eq!(edit_distance("", "abc"), 3);
        let got = closest_names(
            "stat",
            ["State", "STAT", "Status", "StartTime", "Other"]
                .iter()
                .copied(),
        );
        assert_eq!(got[0], ("STAT".to_string(), NameMatch::CaseOnly));
        assert_eq!(got[1].0, "State");
        assert_eq!(got.len(), 3);
        assert!(closest_names("x", ["y", "xylophone"].iter().copied()).is_empty());
        assert!(closest_names("Same", ["Same"].iter().copied()).is_empty());
    }
}
