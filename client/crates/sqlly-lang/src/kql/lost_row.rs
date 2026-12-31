//! Lost Row Detective: follows one key (column + value) through the stages
//! of a debugger plan. Each compatible stage gets a bounded probe (the stage
//! prefix plus `| where key == value | take 1` or `| count`); stages after
//! which the key column no longer means the same thing (projected out,
//! aggregated, overwritten) are marked ambiguous instead of probed, so the
//! detective never claims a row vanished when only its key did. For the
//! first stage where the key is gone, [`explain_filter_failure`] evaluates a
//! simple `where` predicate against the last row that was still present.

use super::debug_plan::{DebugPlan, Refusal, RequestOptions, build_custom_request};
use super::json_path::{Literal, quote_identifier};
use super::lexer::{Token, TokenKind, lex};
use super::tokens::{
    find_depth0, matching_close, name_at, significant_in, split_commas, unquote_string,
};

/// The key to follow: a column of the source and the value it holds.
#[derive(Debug, Clone, PartialEq)]
pub struct KeySpec {
    pub column: String,
    pub value: Literal,
}

/// What each probe appends after the key filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KeyProbeMode {
    /// `| take 1`: cheapest, answers present / gone.
    #[default]
    TakeOne,
    /// `| count`: exact number of matching rows; may scan the whole prefix.
    Count,
}

/// Why the key's lineage cannot be followed at (and after) a stage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AmbiguityReason {
    /// `project` without the key column.
    ProjectedOut,
    /// `project-away` / `project-keep` removed the key column.
    ProjectedAway,
    /// `extend`, `project`, `project-rename`, `mv-expand` or an aggregate
    /// assigned a new value to the key's name.
    Overwritten,
    /// `summarize` / `count` / `distinct` grouped rows without the key.
    Aggregated,
    /// `summarize … by` groups on an expression of the key (`bin(key, 1h)`).
    Transformed,
    /// An earlier stage already made the lineage ambiguous.
    AfterEarlierAmbiguity { stage: usize },
}

/// Why a stage gets no probe at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotApplicableReason {
    /// The debugger's rules refuse the stage or it needs approval first.
    Refused(Refusal),
    /// `render`: presentation only; its rows are the previous stage's.
    Presentation,
    /// `consume` returns no rows.
    NoOutput,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StageProbeStatus {
    /// Run `request`; `column` is the key's name at this stage (it follows
    /// `project-rename` and `summarize by x = key`).
    Probe {
        column: String,
        request: String,
    },
    Ambiguous(AmbiguityReason),
    NotApplicable(NotApplicableReason),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageProbe {
    pub stage: usize,
    pub status: StageProbeStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LostRowPlan {
    /// Set when the whole plan is refused (management command, no query).
    pub refusal: Option<Refusal>,
    pub stages: Vec<StageProbe>,
}

impl LostRowPlan {
    /// Requests the plan would send (each counts against the budget).
    pub fn probe_count(&self) -> usize {
        self.stages
            .iter()
            .filter(|s| matches!(s.status, StageProbeStatus::Probe { .. }))
            .count()
    }
}

/// What a probe found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeOutcome {
    Present,
    Gone,
    /// The probe failed (often: the key column does not exist there).
    Failed,
    NotRun,
}

impl ProbeOutcome {
    /// From the number of rows a `take 1` or `count` probe reported.
    pub fn from_rows(rows: u64) -> Self {
        if rows > 0 {
            ProbeOutcome::Present
        } else {
            ProbeOutcome::Gone
        }
    }
}

/// The first stage whose probe found the key gone. Results are indexed by
/// stage; failed and unrun probes neither confirm nor deny.
pub fn first_missing(results: &[ProbeOutcome]) -> Option<usize> {
    results.iter().position(|r| *r == ProbeOutcome::Gone)
}

fn is_word(src: &str, t: &Token, word: &str) -> bool {
    t.kind == TokenKind::Ident && t.text(src).eq_ignore_ascii_case(word)
}

fn is_op(src: &str, t: &Token, op: &str) -> bool {
    t.kind == TokenKind::Op && t.text(src) == op
}

/// An item that is exactly one name.
fn item_name(src: &str, toks: &[Token], (a, b): (usize, usize)) -> Option<String> {
    name_at(src, toks, a)
        .filter(|(_, next)| *next == b)
        .map(|(n, _)| n)
}

/// `lhs = rhs` item: the names on the left (one, or a parenthesized tuple)
/// and the right-hand token range.
fn assignment(
    src: &str,
    toks: &[Token],
    (a, b): (usize, usize),
) -> Option<(Vec<String>, (usize, usize))> {
    let eq = find_depth0(toks, a, b, |t| is_op(src, t, "="))?;
    let mut names = Vec::new();
    if toks[a].kind == TokenKind::LParen {
        for range in split_commas(toks, a + 1, eq.saturating_sub(1)) {
            names.extend(item_name(src, toks, range));
        }
    } else {
        names.extend(item_name(src, toks, (a, eq)));
    }
    Some((names, (eq + 1, b)))
}

fn mentions(src: &str, toks: &[Token], (a, b): (usize, usize), name: &str) -> bool {
    let mut i = a;
    while i < b {
        if let Some((n, next)) = name_at(src, toks, i) {
            let after_dot = i > 0 && toks[i - 1].kind == TokenKind::Dot;
            if n == name && !after_dot {
                return true;
            }
            i = next;
        } else {
            i += 1;
        }
    }
    false
}

/// `Col*`-style wildcard items of `project-away` / `project-keep`.
fn wildcard_matches(pattern: &str, name: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == name;
    }
    let mut rest = name;
    for (i, part) in parts.iter().enumerate() {
        if i == 0 {
            let Some(r) = rest.strip_prefix(part) else {
                return false;
            };
            rest = r;
        } else if i == parts.len() - 1 {
            return rest.ends_with(part);
        } else if let Some(pos) = rest.find(part) {
            rest = &rest[pos + part.len()..];
        } else {
            return false;
        }
    }
    true
}

fn item_matches_pattern(src: &str, toks: &[Token], range: (usize, usize), name: &str) -> bool {
    if let Some(n) = item_name(src, toks, range) {
        return n == name;
    }
    let pattern: String = toks[range.0..range.1].iter().map(|t| t.text(src)).collect();
    pattern.contains('*') && wildcard_matches(&pattern, name)
}

enum Track {
    Keep,
    Rename(String),
    Lost(AmbiguityReason),
}

/// How a stage treats the key column `cur`. Unknown operators keep it: the
/// probe runs and an error marks the stage.
fn track(src: &str, toks: &[Token], operator: &str, cur: &str) -> Track {
    let end = toks.len();
    let items = || split_commas(toks, 1, end);
    match operator {
        "project" => {
            let mut renamed = None;
            for item in items() {
                if item_name(src, toks, item).as_deref() == Some(cur) {
                    return Track::Keep;
                }
                if let Some((names, rhs)) = assignment(src, toks, item) {
                    if names.iter().any(|n| n == cur) {
                        return Track::Lost(AmbiguityReason::Overwritten);
                    }
                    if item_name(src, toks, rhs).as_deref() == Some(cur) && names.len() == 1 {
                        renamed.get_or_insert(names[0].clone());
                    }
                }
            }
            match renamed {
                Some(n) => Track::Rename(n),
                None => Track::Lost(AmbiguityReason::ProjectedOut),
            }
        }
        "project-away" => {
            if items()
                .into_iter()
                .any(|r| item_matches_pattern(src, toks, r, cur))
            {
                Track::Lost(AmbiguityReason::ProjectedAway)
            } else {
                Track::Keep
            }
        }
        "project-keep" => {
            if items()
                .into_iter()
                .any(|r| item_matches_pattern(src, toks, r, cur))
            {
                Track::Keep
            } else {
                Track::Lost(AmbiguityReason::ProjectedAway)
            }
        }
        "project-rename" => {
            let mut out = Track::Keep;
            for item in items() {
                if let Some((names, rhs)) = assignment(src, toks, item) {
                    let from = item_name(src, toks, rhs);
                    if from.as_deref() == Some(cur) && names.len() == 1 {
                        out = Track::Rename(names[0].clone());
                    } else if names.iter().any(|n| n == cur) {
                        return Track::Lost(AmbiguityReason::Overwritten);
                    }
                }
            }
            out
        }
        "extend" | "serialize" => {
            for item in items() {
                if let Some((names, _)) = assignment(src, toks, item)
                    && names.iter().any(|n| n == cur)
                {
                    return Track::Lost(AmbiguityReason::Overwritten);
                }
            }
            Track::Keep
        }
        "mv-expand" => {
            if mentions(src, toks, (1, end), cur) {
                Track::Lost(AmbiguityReason::Overwritten)
            } else {
                Track::Keep
            }
        }
        "summarize" => {
            let by = find_depth0(toks, 1, end, |t| is_word(src, t, "by"));
            let aggs_end = by.unwrap_or(end);
            for item in split_commas(toks, 1, aggs_end) {
                if let Some((names, _)) = assignment(src, toks, item)
                    && names.iter().any(|n| n == cur)
                {
                    return Track::Lost(AmbiguityReason::Overwritten);
                }
            }
            let Some(by) = by else {
                return Track::Lost(AmbiguityReason::Aggregated);
            };
            let mut transformed = false;
            let mut renamed = None;
            for item in split_commas(toks, by + 1, end) {
                if item_name(src, toks, item).as_deref() == Some(cur) {
                    return Track::Keep;
                }
                if let Some((names, rhs)) = assignment(src, toks, item) {
                    if item_name(src, toks, rhs).as_deref() == Some(cur) && names.len() == 1 {
                        renamed.get_or_insert(names[0].clone());
                    } else if mentions(src, toks, rhs, cur) {
                        transformed = true;
                    }
                } else if mentions(src, toks, item, cur) {
                    transformed = true;
                }
            }
            match (renamed, transformed) {
                (Some(n), _) => Track::Rename(n),
                (None, true) => Track::Lost(AmbiguityReason::Transformed),
                (None, false) => Track::Lost(AmbiguityReason::Aggregated),
            }
        }
        "count" => Track::Lost(AmbiguityReason::Aggregated),
        "distinct" => {
            let list = items();
            let all = list.iter().any(|&(a, b)| {
                b == a + 1 && toks[a].kind == TokenKind::Op && toks[a].text(src) == "*"
            });
            if all
                || list
                    .iter()
                    .any(|&r| item_name(src, toks, r).as_deref() == Some(cur))
            {
                Track::Keep
            } else {
                Track::Lost(AmbiguityReason::Aggregated)
            }
        }
        _ => Track::Keep,
    }
}

/// Plans one probe per stage of `plan` for `key`. Requests go through the
/// debugger's refusal and approval rules and carry `opts`; each is the raw
/// prefix up to the stage plus the key filter, never anything upstream.
pub fn plan_lost_row(
    plan: &DebugPlan,
    src: &str,
    key: &KeySpec,
    mode: KeyProbeMode,
    opts: &RequestOptions,
) -> LostRowPlan {
    let mut out = LostRowPlan {
        refusal: plan.refusal.map(Refusal::Plan),
        stages: Vec::new(),
    };
    if out.refusal.is_some() {
        return out;
    }
    let mut current: Result<String, usize> = Ok(key.column.clone());
    for (i, stage) in plan.stages.iter().enumerate() {
        let Some(text_end) = src.get(stage.start..stage.end).map(|_| stage.end) else {
            break;
        };
        let toks = significant_in(src, stage.start, text_end);
        let lineage = match &current {
            Err(at) => Err(AmbiguityReason::AfterEarlierAmbiguity { stage: *at }),
            Ok(cur) if i == 0 => Ok(cur.clone()),
            Ok(cur) => match track(src, &toks, &stage.operator, cur) {
                Track::Keep => Ok(cur.clone()),
                Track::Rename(n) => Ok(n),
                Track::Lost(r) => Err(r),
            },
        };
        current = match &lineage {
            Ok(n) => Ok(n.clone()),
            Err(AmbiguityReason::AfterEarlierAmbiguity { stage }) => Err(*stage),
            Err(_) => Err(i),
        };
        let status = if stage.operator == "render" && i > 0 {
            StageProbeStatus::NotApplicable(NotApplicableReason::Presentation)
        } else if stage.operator == "consume" && i > 0 {
            StageProbeStatus::NotApplicable(NotApplicableReason::NoOutput)
        } else {
            match lineage {
                Err(r) => StageProbeStatus::Ambiguous(r),
                Ok(column) => {
                    let filter = format!(
                        "where {} == {}",
                        quote_identifier(&column),
                        key.value.to_kql()
                    );
                    let last = match mode {
                        KeyProbeMode::TakeOne => "take 1",
                        KeyProbeMode::Count => "count",
                    };
                    // A plan used with text edited since planning has no
                    // valid prefix here: refuse instead of slicing blind.
                    let request = src
                        .get(plan.statement_start..stage.end)
                        .ok_or(Refusal::StageOutOfRange)
                        .and_then(|body| {
                            build_custom_request(plan, i, body, &[filter, last.to_string()], opts)
                        });
                    match request {
                        Ok(request) => StageProbeStatus::Probe { column, request },
                        Err(r) => StageProbeStatus::NotApplicable(NotApplicableReason::Refused(r)),
                    }
                }
            }
        };
        out.stages.push(StageProbe { stage: i, status });
    }
    out
}

/// The predicate of a `where` / `filter` stage, for [`explain_filter_failure`].
pub fn filter_predicate<'a>(plan: &DebugPlan, src: &'a str, stage: usize) -> Option<&'a str> {
    let s = plan.stages.get(stage)?;
    if stage == 0 || !matches!(s.operator.as_str(), "where" | "filter") {
        return None;
    }
    let text = src.get(s.start..s.end)?;
    // The operator is the stage's first token, as the stage splitter read it.
    let operator = lex(text).into_iter().find(|t| !t.kind.is_trivia())?;
    Some(text[operator.end..].trim())
}

// ---------------------------------------------------------------------------
// Filter evidence
// ---------------------------------------------------------------------------

/// The type family of a value or literal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueKind {
    String,
    Number,
    Bool,
    DateTime,
}

fn kind_of(l: &Literal) -> ValueKind {
    match l {
        Literal::String(_) => ValueKind::String,
        Literal::Long(_) | Literal::Real(_) => ValueKind::Number,
        Literal::Bool(_) => ValueKind::Bool,
        Literal::DateTime(_) => ValueKind::DateTime,
    }
}

/// A predicate operator the explainer understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PredicateOp {
    Equal,
    NotEqual,
    EqualCi,
    NotEqualCi,
    Has,
    HasCs,
    Contains,
    ContainsCs,
    StartsWith,
    StartsWithCs,
    EndsWith,
    EndsWithCs,
    NotHas,
    NotContains,
    NotStartsWith,
    NotEndsWith,
    In,
    InCi,
    NotIn,
    NotInCi,
    Less,
    LessOrEqual,
    Greater,
    GreaterOrEqual,
    IsNull,
    IsNotNull,
    IsEmpty,
    IsNotEmpty,
    /// A bare Boolean column.
    IsTrue,
}

fn predicate_op(text: &str) -> Option<PredicateOp> {
    Some(match text {
        "==" => PredicateOp::Equal,
        "!=" | "<>" => PredicateOp::NotEqual,
        "=~" => PredicateOp::EqualCi,
        "!~" => PredicateOp::NotEqualCi,
        "has" => PredicateOp::Has,
        "has_cs" => PredicateOp::HasCs,
        "contains" => PredicateOp::Contains,
        "contains_cs" => PredicateOp::ContainsCs,
        "startswith" => PredicateOp::StartsWith,
        "startswith_cs" => PredicateOp::StartsWithCs,
        "endswith" => PredicateOp::EndsWith,
        "endswith_cs" => PredicateOp::EndsWithCs,
        "!has" => PredicateOp::NotHas,
        "!contains" => PredicateOp::NotContains,
        "!startswith" => PredicateOp::NotStartsWith,
        "!endswith" => PredicateOp::NotEndsWith,
        "in" => PredicateOp::In,
        "in~" => PredicateOp::InCi,
        "!in" => PredicateOp::NotIn,
        "!in~" => PredicateOp::NotInCi,
        "<" => PredicateOp::Less,
        "<=" => PredicateOp::LessOrEqual,
        ">" => PredicateOp::Greater,
        ">=" => PredicateOp::GreaterOrEqual,
        _ => return None,
    })
}

/// Why the row fails a conjunct. Values are KQL literal text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailureReason {
    /// A case-sensitive comparison failed only because of letter case.
    CaseMismatch {
        column: String,
        expected: String,
        actual: String,
    },
    /// The value is null, and null fails every test that is not a negated one.
    NullFailsComparison { column: String },
    /// The literal's type differs from the value's.
    TypeMismatch {
        column: String,
        expected: ValueKind,
        actual: ValueKind,
    },
    /// The value does not satisfy `op expected`.
    ValueDiffers {
        column: String,
        op: PredicateOp,
        expected: String,
        actual: String,
    },
    /// `has` matches whole terms; the text occurs only inside a longer term.
    NotAWholeTerm {
        column: String,
        term: String,
        actual: String,
    },
    /// A negated test (`!=`, `!in`, `!has`, …) matched the value.
    ExcludedValue {
        column: String,
        op: PredicateOp,
        actual: String,
    },
    /// `isnull` / `isempty` on a value that is neither.
    ExpectedNullOrEmpty { column: String, actual: String },
    /// `isnotempty` on an empty string.
    EmptyValue { column: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilterVerdict {
    /// Every conjunct holds for the row.
    Passes,
    /// The conjunct at byte range `conjunct` of the predicate fails.
    Fails {
        conjunct: (usize, usize),
        reason: FailureReason,
    },
    /// The predicate is outside what the explainer evaluates (`or`, function
    /// calls, columns missing from the row).
    Unknown,
}

enum Eval {
    Pass,
    Fail(FailureReason),
    Unknown,
}

fn literal_at(src: &str, toks: &[Token], i: usize) -> Option<(Literal, usize)> {
    let t = toks.get(i)?;
    let text = t.text(src);
    match t.kind {
        TokenKind::String => Some((Literal::String(unquote_string(text)?), i + 1)),
        TokenKind::Number => Some((parse_number(text)?, i + 1)),
        TokenKind::Ident if text == "true" || text == "false" => {
            Some((Literal::Bool(text == "true"), i + 1))
        }
        TokenKind::Ident
            if text.eq_ignore_ascii_case("datetime")
                && toks.get(i + 1).is_some_and(|n| n.kind == TokenKind::LParen) =>
        {
            let close = (i + 2..toks.len()).find(|&k| toks[k].kind == TokenKind::RParen)?;
            let inner = src.get(toks[i + 1].end..toks[close].start)?.trim();
            Some((Literal::DateTime(inner.to_string()), close + 1))
        }
        TokenKind::Op if text == "-" => {
            let n = toks.get(i + 1).filter(|n| n.kind == TokenKind::Number)?;
            match parse_number(n.text(src))? {
                Literal::Long(v) => Some((Literal::Long(-v), i + 2)),
                Literal::Real(v) => Some((Literal::Real(-v), i + 2)),
                _ => None,
            }
        }
        _ => None,
    }
}

fn parse_number(text: &str) -> Option<Literal> {
    if let Ok(v) = text.parse::<i64>() {
        return Some(Literal::Long(v));
    }
    if text
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E' | '+' | '-'))
    {
        return text.parse::<f64>().ok().map(Literal::Real);
    }
    None
}

fn as_text(l: &Literal) -> String {
    match l {
        Literal::String(s) | Literal::DateTime(s) => s.clone(),
        Literal::Long(n) => n.to_string(),
        Literal::Real(r) => r.to_string(),
        Literal::Bool(b) => b.to_string(),
    }
}

fn as_number(l: &Literal) -> Option<f64> {
    match l {
        Literal::Long(n) => Some(*n as f64),
        Literal::Real(r) => Some(*r),
        _ => None,
    }
}

/// A datetime's text as a comparable instant: `(date and time fields,
/// fraction in nanoseconds)`. Reads the UTC forms the service and KQL
/// literals share (`2026-01-01`, `2026-01-01 10:00`, `2026-01-01T10:00:00.5Z`);
/// anything else (offsets, month names) is `None`, never a guess.
fn datetime_instant(text: &str) -> Option<([u32; 6], u32)> {
    let text = text.trim();
    let text = text.strip_suffix(['Z', 'z']).unwrap_or(text);
    let (date, time) = match text.find(['T', 't', ' ']) {
        Some(i) => (&text[..i], text[i + 1..].trim_start()),
        None => (text, ""),
    };
    let number = |s: &str, digits: usize| -> Option<u32> {
        (s.len() == digits && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.parse().ok())?
    };
    let mut fields = [0u32; 6];
    let mut parts = date.split('-');
    fields[0] = number(parts.next()?, 4)?;
    fields[1] = number(parts.next()?, 2)?;
    fields[2] = number(parts.next()?, 2)?;
    if parts.next().is_some() || !(1..=12).contains(&fields[1]) || !(1..=31).contains(&fields[2]) {
        return None;
    }
    let mut nanos = 0;
    if !time.is_empty() {
        let (clock, fraction) = match time.split_once('.') {
            Some((c, f)) => (c, Some(f)),
            None => (time, None),
        };
        let mut parts = clock.split(':');
        fields[3] = number(parts.next()?, 2)?;
        fields[4] = number(parts.next()?, 2)?;
        fields[5] = match parts.next() {
            Some(seconds) => number(seconds, 2)?,
            None => 0,
        };
        if parts.next().is_some() || fields[3] > 23 || fields[4] > 59 || fields[5] > 59 {
            return None;
        }
        if let Some(f) = fraction {
            if f.is_empty() || f.len() > 9 || !f.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            nanos = format!("{f:0<9}").parse().ok()?;
        }
    }
    Some((fields, nanos))
}

/// Whether two values are equal, or `None` when that cannot be decided from
/// their text (two datetimes written in forms that are not both understood).
fn same_value(a: &Literal, b: &Literal) -> Option<bool> {
    match (a, b) {
        // Exact: an i64 does not survive a round trip through f64.
        (Literal::Long(x), Literal::Long(y)) => Some(x == y),
        (Literal::DateTime(x), Literal::DateTime(y)) => {
            match (datetime_instant(x), datetime_instant(y)) {
                (Some(x), Some(y)) => Some(x == y),
                _ if x == y => Some(true),
                _ => None,
            }
        }
        _ => match (as_number(a), as_number(b)) {
            (Some(x), Some(y)) => Some(x == y),
            _ => Some(a == b),
        },
    }
}

/// What the service's `==` says about two values of different types, or
/// `None` where that is not settled. It does not refuse them: `'5' == 5`,
/// `5 == '05'` and `true == 1` are true, `'05' == 5` is false.
fn mixed_equal(value: &Literal, literal: &Literal) -> Option<bool> {
    let as_bit = |b: &bool| if *b { 1.0 } else { 0.0 };
    match (value, literal) {
        (Literal::String(text), Literal::Long(n)) => Some(*text == n.to_string()),
        (Literal::String(text), Literal::Real(_)) if text.trim().parse::<f64>().is_err() => {
            Some(false)
        }
        (Literal::Long(_) | Literal::Real(_), Literal::String(text)) => {
            let number = text.trim().parse::<f64>().ok();
            Some(number.is_some() && number == as_number(value))
        }
        (Literal::Bool(b), Literal::Long(_) | Literal::Real(_)) => {
            Some(Some(as_bit(b)) == as_number(literal))
        }
        (Literal::Long(_) | Literal::Real(_), Literal::Bool(b)) => {
            Some(Some(as_bit(b)) == as_number(value))
        }
        (Literal::DateTime(at), Literal::String(text)) => {
            Some(datetime_instant(at)? == datetime_instant(text)?)
        }
        _ => None,
    }
}

/// Whether `haystack` holds `term` as a whole term, as `has` / `has_cs`
/// test it. Only decided for a purely alphanumeric term: how the service
/// tokenizes a term with separators in it is not modelled, so that is `None`.
fn has_term(haystack: &str, term: &str, case_sensitive: bool) -> Option<bool> {
    if term.is_empty() || !term.chars().all(char::is_alphanumeric) {
        return None;
    }
    let term_lower = term.to_lowercase();
    Some(haystack.split(|c: char| !c.is_alphanumeric()).any(|w| {
        if case_sensitive {
            w == term
        } else {
            w.to_lowercase() == term_lower
        }
    }))
}

fn eval_conjunct(src: &str, toks: &[Token], row: &[(&str, Option<&Literal>)]) -> Eval {
    let mut toks = toks;
    // Strip parentheses that wrap the whole conjunct: `(a == 1)`, but not
    // `(a) in (1, 2)`, whose first `(` closes before the end.
    while toks.len() >= 2
        && toks[0].kind == TokenKind::LParen
        && matching_close(toks, 0) == Some(toks.len() - 1)
    {
        toks = &toks[1..toks.len() - 1];
    }
    let lookup = |name: &str| row.iter().find(|(n, _)| *n == name).map(|(_, v)| *v);
    // isnull(col) and friends.
    if toks.len() >= 3
        && toks[0].kind == TokenKind::Ident
        && toks[1].kind == TokenKind::LParen
        && toks[toks.len() - 1].kind == TokenKind::RParen
    {
        let op = match toks[0].text(src) {
            "isnull" => PredicateOp::IsNull,
            "isnotnull" => PredicateOp::IsNotNull,
            "isempty" => PredicateOp::IsEmpty,
            "isnotempty" => PredicateOp::IsNotEmpty,
            _ => return Eval::Unknown,
        };
        let Some((col, next)) = name_at(src, toks, 2) else {
            return Eval::Unknown;
        };
        if next != toks.len() - 1 {
            return Eval::Unknown;
        }
        let Some(value) = lookup(&col) else {
            return Eval::Unknown;
        };
        let empty = match value {
            None => true,
            Some(Literal::String(s)) => s.is_empty(),
            Some(_) => false,
        };
        return match (op, value) {
            (PredicateOp::IsNull, None) | (PredicateOp::IsNotNull, Some(_)) => Eval::Pass,
            (PredicateOp::IsNull, Some(v)) => Eval::Fail(FailureReason::ExpectedNullOrEmpty {
                column: col,
                actual: v.to_kql(),
            }),
            (PredicateOp::IsNotNull, None) => {
                Eval::Fail(FailureReason::NullFailsComparison { column: col })
            }
            (PredicateOp::IsEmpty, _) if empty => Eval::Pass,
            (PredicateOp::IsEmpty, v) => Eval::Fail(FailureReason::ExpectedNullOrEmpty {
                column: col,
                actual: v.map_or_else(String::new, Literal::to_kql),
            }),
            (_, None) => Eval::Fail(FailureReason::NullFailsComparison { column: col }),
            (_, Some(_)) if empty => Eval::Fail(FailureReason::EmptyValue { column: col }),
            _ => Eval::Pass,
        };
    }
    let Some((col, next)) = name_at(src, toks, 0) else {
        return Eval::Unknown;
    };
    if toks.get(next).is_some_and(|t| t.kind == TokenKind::Dot) {
        return Eval::Unknown;
    }
    let Some(value) = lookup(&col) else {
        return Eval::Unknown;
    };
    if next == toks.len() {
        return match value {
            None => Eval::Fail(FailureReason::NullFailsComparison { column: col }),
            Some(Literal::Bool(true)) => Eval::Pass,
            Some(Literal::Bool(false)) => Eval::Fail(FailureReason::ValueDiffers {
                column: col,
                op: PredicateOp::IsTrue,
                expected: "true".into(),
                actual: "false".into(),
            }),
            Some(_) => Eval::Unknown,
        };
    }
    let Some(op) = predicate_op(toks[next].text(src)) else {
        return Eval::Unknown;
    };
    let mut literals = Vec::new();
    if matches!(
        op,
        PredicateOp::In | PredicateOp::InCi | PredicateOp::NotIn | PredicateOp::NotInCi
    ) {
        let open = next + 1;
        if toks.get(open).map(|t| t.kind) != Some(TokenKind::LParen)
            || toks[toks.len() - 1].kind != TokenKind::RParen
        {
            return Eval::Unknown;
        }
        for (a, b) in split_commas(toks, open + 1, toks.len() - 1) {
            match literal_at(src, toks, a) {
                Some((l, after)) if after == b => literals.push(l),
                _ => return Eval::Unknown,
            }
        }
    } else {
        match literal_at(src, toks, next + 1) {
            Some((l, after)) if after == toks.len() => literals.push(l),
            _ => return Eval::Unknown,
        }
    }
    let Some(value) = value else {
        // Null is unequal to every value, so it passes a negated test.
        return match op {
            PredicateOp::NotEqual
            | PredicateOp::NotEqualCi
            | PredicateOp::NotIn
            | PredicateOp::NotInCi
            | PredicateOp::NotHas
            | PredicateOp::NotContains
            | PredicateOp::NotStartsWith
            | PredicateOp::NotEndsWith => Eval::Pass,
            _ => Eval::Fail(FailureReason::NullFailsComparison { column: col }),
        };
    };
    compare(col, op, value, &literals)
}

fn compare(column: String, op: PredicateOp, value: &Literal, lits: &[Literal]) -> Eval {
    use PredicateOp as P;
    let actual = value.to_kql();
    let Some(first) = lits.first() else {
        return Eval::Unknown;
    };
    let string_op = matches!(
        op,
        P::Has
            | P::HasCs
            | P::Contains
            | P::ContainsCs
            | P::StartsWith
            | P::StartsWithCs
            | P::EndsWith
            | P::EndsWithCs
            | P::NotHas
            | P::NotContains
            | P::NotStartsWith
            | P::NotEndsWith
            | P::EqualCi
            | P::NotEqualCi
            | P::InCi
            | P::NotInCi
    );
    if !string_op && let Some(other) = lits.iter().find(|l| kind_of(l) != kind_of(value)) {
        let mismatch = FailureReason::TypeMismatch {
            column: column.clone(),
            expected: kind_of(other),
            actual: kind_of(value),
        };
        let negated = matches!(op, P::NotEqual | P::NotIn);
        if !negated && !matches!(op, P::Equal | P::In) {
            return Eval::Fail(mismatch);
        }
        let matches: Vec<Option<bool>> = lits
            .iter()
            .map(|l| {
                if kind_of(l) == kind_of(value) {
                    same_value(value, l)
                } else {
                    mixed_equal(value, l)
                }
            })
            .collect();
        let hit = matches.contains(&Some(true));
        if !hit && matches.contains(&None) {
            return Eval::Unknown;
        }
        return match (hit, negated) {
            (true, false) | (false, true) => Eval::Pass,
            (false, false) => Eval::Fail(mismatch),
            (true, true) => Eval::Fail(FailureReason::ExcludedValue { column, op, actual }),
        };
    }
    let differs = |column: String| {
        Eval::Fail(FailureReason::ValueDiffers {
            column,
            op,
            expected: first.to_kql(),
            actual: actual.clone(),
        })
    };
    let excluded = |column: String| {
        Eval::Fail(FailureReason::ExcludedValue {
            column,
            op,
            actual: actual.clone(),
        })
    };
    let hay = as_text(value);
    let needle = as_text(first);
    let ci = |f: fn(&str, &str) -> bool| f(&hay.to_lowercase(), &needle.to_lowercase());
    let cs = |f: fn(&str, &str) -> bool| f(&hay, &needle);
    let contains: fn(&str, &str) -> bool = |h, n| h.contains(n);
    let starts: fn(&str, &str) -> bool = |h, n| h.starts_with(n);
    let ends: fn(&str, &str) -> bool = |h, n| h.ends_with(n);
    let case_only = |column: String, passed_ci: bool| {
        if passed_ci {
            Eval::Fail(FailureReason::CaseMismatch {
                column,
                expected: first.to_kql(),
                actual: actual.clone(),
            })
        } else {
            differs(column)
        }
    };
    let pass_if = |ok: bool, column: String, fail: &dyn Fn(String) -> Eval| {
        if ok { Eval::Pass } else { fail(column) }
    };
    match op {
        P::Equal => match same_value(value, first) {
            None => Eval::Unknown,
            Some(true) => Eval::Pass,
            Some(false) if kind_of(value) == ValueKind::String => {
                case_only(column, hay.to_lowercase() == needle.to_lowercase())
            }
            Some(false) => differs(column),
        },
        P::NotEqual => match same_value(value, first) {
            None => Eval::Unknown,
            Some(same) => pass_if(!same, column, &excluded),
        },
        P::EqualCi => pass_if(
            hay.to_lowercase() == needle.to_lowercase(),
            column,
            &differs,
        ),
        P::NotEqualCi => pass_if(
            hay.to_lowercase() != needle.to_lowercase(),
            column,
            &excluded,
        ),
        P::Has | P::HasCs => {
            let (Some(ok), Some(ok_ci)) = (
                has_term(&hay, &needle, op == P::HasCs),
                has_term(&hay, &needle, false),
            ) else {
                return Eval::Unknown;
            };
            if ok {
                Eval::Pass
            } else if op == P::HasCs && ok_ci {
                case_only(column, true)
            } else if ci(contains) {
                Eval::Fail(FailureReason::NotAWholeTerm {
                    column,
                    term: needle.clone(),
                    actual: actual.clone(),
                })
            } else {
                differs(column)
            }
        }
        P::Contains => pass_if(ci(contains), column, &differs),
        P::StartsWith => pass_if(ci(starts), column, &differs),
        P::EndsWith => pass_if(ci(ends), column, &differs),
        P::ContainsCs if cs(contains) => Eval::Pass,
        P::StartsWithCs if cs(starts) => Eval::Pass,
        P::EndsWithCs if cs(ends) => Eval::Pass,
        P::ContainsCs => case_only(column, ci(contains)),
        P::StartsWithCs => case_only(column, ci(starts)),
        P::EndsWithCs => case_only(column, ci(ends)),
        P::NotHas => match has_term(&hay, &needle, false) {
            None => Eval::Unknown,
            Some(has) => pass_if(!has, column, &excluded),
        },
        P::NotContains => pass_if(!ci(contains), column, &excluded),
        P::NotStartsWith => pass_if(!ci(starts), column, &excluded),
        P::NotEndsWith => pass_if(!ci(ends), column, &excluded),
        P::In | P::NotIn => {
            let matches: Vec<Option<bool>> = lits.iter().map(|l| same_value(value, l)).collect();
            let hit = matches.contains(&Some(true));
            if !hit && matches.contains(&None) {
                return Eval::Unknown;
            }
            if op == P::NotIn {
                return pass_if(!hit, column, &excluded);
            }
            if hit {
                return Eval::Pass;
            }
            let lower = hay.to_lowercase();
            match lits
                .iter()
                .find(|l| matches!(l, Literal::String(s) if s.to_lowercase() == lower))
            {
                Some(l) if kind_of(value) == ValueKind::String => {
                    Eval::Fail(FailureReason::CaseMismatch {
                        column,
                        expected: l.to_kql(),
                        actual: actual.clone(),
                    })
                }
                _ => Eval::Fail(FailureReason::ValueDiffers {
                    column,
                    op,
                    expected: format!(
                        "({})",
                        lits.iter()
                            .map(Literal::to_kql)
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                    actual: actual.clone(),
                }),
            }
        }
        P::InCi | P::NotInCi => {
            let lower = hay.to_lowercase();
            let hit = lits.iter().any(|l| as_text(l).to_lowercase() == lower);
            if op == P::NotInCi {
                pass_if(!hit, column, &excluded)
            } else {
                pass_if(hit, column, &differs)
            }
        }
        P::Less | P::LessOrEqual | P::Greater | P::GreaterOrEqual => {
            let ord = match (value, first) {
                (Literal::String(a), Literal::String(b)) => Some(a.cmp(b)),
                (Literal::DateTime(a), Literal::DateTime(b)) => {
                    match (datetime_instant(a), datetime_instant(b)) {
                        (Some(a), Some(b)) => Some(a.cmp(&b)),
                        _ => None,
                    }
                }
                (Literal::DateTime(_), _) => None,
                (Literal::Long(a), Literal::Long(b)) => Some(a.cmp(b)),
                (Literal::Bool(_), _) => None,
                _ => match (as_number(value), as_number(first)) {
                    (Some(a), Some(b)) => a.partial_cmp(&b),
                    _ => None,
                },
            };
            let Some(ord) = ord else {
                return Eval::Unknown;
            };
            let ok = match op {
                P::Less => ord.is_lt(),
                P::LessOrEqual => ord.is_le(),
                P::Greater => ord.is_gt(),
                _ => ord.is_ge(),
            };
            pass_if(ok, column, &differs)
        }
        P::IsNull | P::IsNotNull | P::IsEmpty | P::IsNotEmpty | P::IsTrue => Eval::Unknown,
    }
}

/// Evaluates a simple `where` predicate (conjunctions of `==`, `!=`, `=~`,
/// `has`, `contains`, `startswith`, `in`, `isnull`/`isnotnull`, comparisons
/// and bare Boolean columns, each `column op literal`) against one row
/// (`None` = null). The first failing conjunct wins.
pub fn explain_filter_failure<S: AsRef<str>>(
    predicate: &str,
    row: &[(S, Option<Literal>)],
) -> FilterVerdict {
    let toks: Vec<Token> = lex(predicate)
        .into_iter()
        .filter(|t| !t.kind.is_trivia())
        .collect();
    if toks.is_empty() || toks.iter().any(|t| t.kind == TokenKind::Unknown) {
        return FilterVerdict::Unknown;
    }
    if find_depth0(&toks, 0, toks.len(), |t| is_word(predicate, t, "or")).is_some() {
        return FilterVerdict::Unknown;
    }
    let row: Vec<(&str, Option<&Literal>)> =
        row.iter().map(|(n, v)| (n.as_ref(), v.as_ref())).collect();
    let mut unknown = false;
    let mut begin = 0;
    loop {
        let and = find_depth0(&toks, begin, toks.len(), |t| is_word(predicate, t, "and"));
        let end = and.unwrap_or(toks.len());
        if begin >= end {
            return FilterVerdict::Unknown;
        }
        match eval_conjunct(predicate, &toks[begin..end], &row) {
            Eval::Pass => {}
            Eval::Unknown => unknown = true,
            Eval::Fail(reason) => {
                return FilterVerdict::Fails {
                    conjunct: (toks[begin].start, toks[end - 1].end),
                    reason,
                };
            }
        }
        match and {
            Some(i) => begin = i + 1,
            None => break,
        }
    }
    if unknown {
        FilterVerdict::Unknown
    } else {
        FilterVerdict::Passes
    }
}

#[cfg(test)]
mod tests {
    use super::super::debug_plan::{ApprovalReason, RefusalReason, plan_debug};
    use super::*;

    const SPEC: &str = "Events\n| where Timestamp > ago(7d)\n| where Severity == \"Error\"\n| summarize count() by Service\n| top 10 by count_";

    fn key(col: &str, v: &str) -> KeySpec {
        KeySpec {
            column: col.into(),
            value: Literal::String(v.into()),
        }
    }

    fn plan_for(src: &str, k: &KeySpec) -> LostRowPlan {
        plan_lost_row(
            &plan_debug(src, 0),
            src,
            k,
            KeyProbeMode::TakeOne,
            &RequestOptions::default(),
        )
    }

    fn statuses(p: &LostRowPlan) -> Vec<&StageProbeStatus> {
        p.stages.iter().map(|s| &s.status).collect()
    }

    #[test]
    fn spec_example_probes_until_summarize() {
        let p = plan_for(SPEC, &key("RequestId", "r-17"));
        assert_eq!(p.stages.len(), 5);
        let StageProbeStatus::Probe { request, column } = &p.stages[2].status else {
            panic!("{:?}", p.stages[2]);
        };
        assert_eq!(column, "RequestId");
        assert_eq!(
            request,
            "Events\n| where Timestamp > ago(7d)\n| where Severity == \"Error\"\n| where RequestId == 'r-17'\n| take 1"
        );
        assert_eq!(
            p.stages[3].status,
            StageProbeStatus::Ambiguous(AmbiguityReason::Aggregated)
        );
        assert_eq!(
            p.stages[4].status,
            StageProbeStatus::Ambiguous(AmbiguityReason::AfterEarlierAmbiguity { stage: 3 })
        );
        assert_eq!(p.probe_count(), 3);
        let outcomes = [
            ProbeOutcome::Present,
            ProbeOutcome::Present,
            ProbeOutcome::from_rows(0),
            ProbeOutcome::NotRun,
            ProbeOutcome::NotRun,
        ];
        assert_eq!(first_missing(&outcomes), Some(2));
        assert_eq!(first_missing(&[ProbeOutcome::Present]), None);
        assert_eq!(
            first_missing(&[ProbeOutcome::Failed, ProbeOutcome::Gone]),
            Some(1)
        );
    }

    #[test]
    fn key_in_summarize_by_is_followed() {
        let src = "T | summarize n = count() by Service | where n > 2";
        let p = plan_for(src, &key("Service", "api"));
        assert!(
            matches!(&p.stages[1].status, StageProbeStatus::Probe { request, .. } if request.ends_with("| summarize n = count() by Service\n| where Service == 'api'\n| take 1"))
        );
        let p = plan_for(
            "T | summarize count() by bin(Service, 10)",
            &key("Service", "x"),
        );
        assert_eq!(
            p.stages[1].status,
            StageProbeStatus::Ambiguous(AmbiguityReason::Transformed)
        );
        let p = plan_for(
            "T | summarize count() by S = Service | take 5",
            &key("Service", "x"),
        );
        assert!(
            matches!(&p.stages[1].status, StageProbeStatus::Probe { column, .. } if column == "S")
        );
        let p = plan_for("T | summarize Service = max(x) by k", &key("Service", "x"));
        assert_eq!(
            p.stages[1].status,
            StageProbeStatus::Ambiguous(AmbiguityReason::Overwritten)
        );
        let p = plan_for("T | count", &key("Service", "x"));
        assert_eq!(
            p.stages[1].status,
            StageProbeStatus::Ambiguous(AmbiguityReason::Aggregated)
        );
        let p = plan_for("T | distinct Service, b | distinct *", &key("Service", "x"));
        assert!(matches!(p.stages[1].status, StageProbeStatus::Probe { .. }));
        assert!(matches!(p.stages[2].status, StageProbeStatus::Probe { .. }));
        let p = plan_for("T | distinct b", &key("Service", "x"));
        assert_eq!(
            p.stages[1].status,
            StageProbeStatus::Ambiguous(AmbiguityReason::Aggregated)
        );
    }

    #[test]
    fn projections_and_renames() {
        let k = key("Id", "7");
        let p = plan_for(
            "T | project Id, a | project-rename Key = Id | where Key != '' | project-away Key",
            &k,
        );
        let st = statuses(&p);
        assert!(matches!(st[1], StageProbeStatus::Probe { column, .. } if column == "Id"));
        assert!(
            matches!(st[2], StageProbeStatus::Probe { column, request } if column == "Key" && request.contains("| where Key == '7'"))
        );
        assert!(matches!(st[3], StageProbeStatus::Probe { column, .. } if column == "Key"));
        assert_eq!(
            st[4],
            &StageProbeStatus::Ambiguous(AmbiguityReason::ProjectedAway)
        );
        let p = plan_for("T | project a, b", &k);
        assert_eq!(
            p.stages[1].status,
            StageProbeStatus::Ambiguous(AmbiguityReason::ProjectedOut)
        );
        let p = plan_for("T | project a, Id = tolower(Id)", &k);
        assert_eq!(
            p.stages[1].status,
            StageProbeStatus::Ambiguous(AmbiguityReason::Overwritten)
        );
        let p = plan_for("T | project-away I*", &k);
        assert_eq!(
            p.stages[1].status,
            StageProbeStatus::Ambiguous(AmbiguityReason::ProjectedAway)
        );
        let p = plan_for("T | project-away a*, ['b c'] | project-keep Id, x", &k);
        assert!(matches!(p.stages[1].status, StageProbeStatus::Probe { .. }));
        assert!(matches!(p.stages[2].status, StageProbeStatus::Probe { .. }));
        let p = plan_for("T | project-keep x*", &k);
        assert_eq!(
            p.stages[1].status,
            StageProbeStatus::Ambiguous(AmbiguityReason::ProjectedAway)
        );
        let p = plan_for("T | extend Id = strcat(Id, 'x') | where a", &k);
        assert_eq!(
            p.stages[1].status,
            StageProbeStatus::Ambiguous(AmbiguityReason::Overwritten)
        );
        let p = plan_for("T | extend x = Id | mv-expand Id", &k);
        assert!(matches!(p.stages[1].status, StageProbeStatus::Probe { .. }));
        assert_eq!(
            p.stages[2].status,
            StageProbeStatus::Ambiguous(AmbiguityReason::Overwritten)
        );
        let p = plan_for("T | project-rename Id = Other", &k);
        assert_eq!(
            p.stages[1].status,
            StageProbeStatus::Ambiguous(AmbiguityReason::Overwritten)
        );
        // Special-character key names are bracket-quoted in the probe.
        let p = plan_for("T | where x", &key("user id", "u"));
        assert!(
            matches!(&p.stages[1].status, StageProbeStatus::Probe { request, .. } if request.contains("| where ['user id'] == 'u'"))
        );
    }

    #[test]
    fn refusals_approvals_and_options() {
        let src = "cluster('c').database('d').T | where a == 1 | render table";
        let k = KeySpec {
            column: "a".into(),
            value: Literal::Long(1),
        };
        let p = plan_for(src, &k);
        assert_eq!(
            p.stages[0].status,
            StageProbeStatus::NotApplicable(NotApplicableReason::Refused(Refusal::NeedsApproval(
                ApprovalReason::CrossCluster
            )))
        );
        assert_eq!(
            p.stages[2].status,
            StageProbeStatus::NotApplicable(NotApplicableReason::Presentation)
        );
        let opts = RequestOptions {
            approved: true,
            query_now: Some("2026-01-02T03:04:05Z".into()),
            server_timeout_secs: Some(30),
        };
        let p = plan_lost_row(&plan_debug(src, 0), src, &k, KeyProbeMode::Count, &opts);
        let StageProbeStatus::Probe { request, .. } = &p.stages[1].status else {
            panic!()
        };
        assert_eq!(
            request,
            "set query_now = datetime(2026-01-02T03:04:05Z);\nset servertimeout = 30s;\ncluster('c').database('d').T | where a == 1\n| where a == 1\n| count"
        );
        let src = "T | fork (take 1) (count)";
        let p = plan_for(src, &k);
        assert_eq!(
            p.stages[1].status,
            StageProbeStatus::NotApplicable(NotApplicableReason::Refused(Refusal::Stage(
                RefusalReason::MultipleOutputs
            )))
        );
        let p = plan_for("T | take 1;\n.drop table T", &k);
        assert!(p.refusal.is_some() && p.stages.is_empty());
        let p = plan_for("T | consume", &k);
        assert_eq!(
            p.stages[1].status,
            StageProbeStatus::NotApplicable(NotApplicableReason::NoOutput)
        );
    }

    #[test]
    fn predicate_of_stage() {
        let plan = plan_debug(SPEC, 0);
        assert_eq!(
            filter_predicate(&plan, SPEC, 2),
            Some("Severity == \"Error\"")
        );
        assert_eq!(filter_predicate(&plan, SPEC, 3), None);
        assert_eq!(filter_predicate(&plan, SPEC, 0), None);
    }

    fn row(v: &[(&str, Option<Literal>)]) -> Vec<(String, Option<Literal>)> {
        v.iter().map(|(n, l)| (n.to_string(), l.clone())).collect()
    }

    fn s(v: &str) -> Option<Literal> {
        Some(Literal::String(v.into()))
    }

    #[test]
    fn case_mismatch_lost_row() {
        let r = row(&[("Severity", s("error"))]);
        assert_eq!(
            explain_filter_failure("Severity == \"Error\"", &r),
            FilterVerdict::Fails {
                conjunct: (0, 19),
                reason: FailureReason::CaseMismatch {
                    column: "Severity".into(),
                    expected: "'Error'".into(),
                    actual: "'error'".into()
                }
            }
        );
        assert_eq!(
            explain_filter_failure("Severity =~ 'ERROR'", &r),
            FilterVerdict::Passes
        );
        assert!(matches!(
            explain_filter_failure("Severity in ('Error', 'Warn')", &r),
            FilterVerdict::Fails {
                reason: FailureReason::CaseMismatch { .. },
                ..
            }
        ));
        assert_eq!(
            explain_filter_failure("Severity in~ ('Error', 'Warn')", &r),
            FilterVerdict::Passes
        );
        assert!(matches!(
            explain_filter_failure("Severity contains_cs 'Err'", &r),
            FilterVerdict::Fails {
                reason: FailureReason::CaseMismatch { .. },
                ..
            }
        ));
        assert!(matches!(
            explain_filter_failure("Severity == 'fatal'", &r),
            FilterVerdict::Fails {
                reason: FailureReason::ValueDiffers {
                    op: PredicateOp::Equal,
                    ..
                },
                ..
            }
        ));
    }

    #[test]
    fn null_filter() {
        let r = row(&[("Flag", None), ("n", None), ("s", s("x"))]);
        let null = |c: &str| FailureReason::NullFailsComparison { column: c.into() };
        assert!(
            matches!(explain_filter_failure("Flag", &r), FilterVerdict::Fails { reason, .. } if reason == null("Flag"))
        );
        assert!(
            matches!(explain_filter_failure("n > 5", &r), FilterVerdict::Fails { reason, .. } if reason == null("n"))
        );
        assert!(
            matches!(explain_filter_failure("isnotnull(n)", &r), FilterVerdict::Fails { reason, .. } if reason == null("n"))
        );
        assert_eq!(
            explain_filter_failure("isnull(n)", &r),
            FilterVerdict::Passes
        );
        assert_eq!(
            explain_filter_failure("isempty(n) and s == 'x'", &r),
            FilterVerdict::Passes
        );
        assert!(matches!(
            explain_filter_failure("isnull(s)", &r),
            FilterVerdict::Fails {
                reason: FailureReason::ExpectedNullOrEmpty { .. },
                ..
            }
        ));
        // On a live cluster a null is kept by `!=`, `!in` and `!has`.
        for kept in ["n != 5", "n !in (5, 6)", "Flag != true", "n !has 'x'"] {
            assert_eq!(
                explain_filter_failure(kept, &r),
                FilterVerdict::Passes,
                "{kept}"
            );
        }
        let r = row(&[("e", s(""))]);
        assert!(matches!(
            explain_filter_failure("isnotempty(e)", &r),
            FilterVerdict::Fails {
                reason: FailureReason::EmptyValue { .. },
                ..
            }
        ));
    }

    #[test]
    fn comparisons_types_and_terms() {
        let r = row(&[
            ("n", Some(Literal::Long(3))),
            ("r", Some(Literal::Real(2.5))),
            ("msg", s("disk-failure on node7")),
            ("ok", Some(Literal::Bool(false))),
            ("ts", Some(Literal::DateTime("2026-01-02T00:00:00Z".into()))),
        ]);
        assert_eq!(
            explain_filter_failure("n >= 3 and r < 3", &r),
            FilterVerdict::Passes
        );
        let v = explain_filter_failure("n >= 3 and r > 3", &r);
        assert!(
            matches!(v, FilterVerdict::Fails { conjunct: (11, 16), reason: FailureReason::ValueDiffers { ref column, op: PredicateOp::Greater, ref expected, ref actual } } if column == "r" && expected == "3" && actual == "2.5"),
            "{v:?}"
        );
        // A live cluster keeps `3 == '3'` and `3 == '03'`.
        for kept in [
            "n == '3'",
            "n == '03'",
            "n in ('3', 'x')",
            "n != 'x'",
            "ok == 0",
        ] {
            assert_eq!(
                explain_filter_failure(kept, &r),
                FilterVerdict::Passes,
                "{kept}"
            );
        }
        assert!(matches!(
            explain_filter_failure("n != '3'", &r),
            FilterVerdict::Fails {
                reason: FailureReason::ExcludedValue { .. },
                ..
            }
        ));
        assert_eq!(
            explain_filter_failure("ts == '2026-01-02'", &r),
            FilterVerdict::Passes
        );
        assert!(matches!(
            explain_filter_failure("n == 'x'", &r),
            FilterVerdict::Fails {
                reason: FailureReason::TypeMismatch {
                    expected: ValueKind::String,
                    actual: ValueKind::Number,
                    ..
                },
                ..
            }
        ));
        assert_eq!(
            explain_filter_failure("n == 3.0", &r),
            FilterVerdict::Passes
        );
        assert_eq!(explain_filter_failure("n != -3", &r), FilterVerdict::Passes);
        assert!(matches!(
            explain_filter_failure("n != 3", &r),
            FilterVerdict::Fails {
                reason: FailureReason::ExcludedValue { .. },
                ..
            }
        ));
        assert_eq!(
            explain_filter_failure("msg has 'failure'", &r),
            FilterVerdict::Passes
        );
        assert!(matches!(
            explain_filter_failure("msg has 'node'", &r),
            FilterVerdict::Fails {
                reason: FailureReason::NotAWholeTerm { .. },
                ..
            }
        ));
        assert_eq!(
            explain_filter_failure("msg contains 'NODE' and msg startswith 'Disk'", &r),
            FilterVerdict::Passes
        );
        assert!(matches!(
            explain_filter_failure("msg !has 'failure'", &r),
            FilterVerdict::Fails {
                reason: FailureReason::ExcludedValue {
                    op: PredicateOp::NotHas,
                    ..
                },
                ..
            }
        ));
        assert!(matches!(
            explain_filter_failure("ok", &r),
            FilterVerdict::Fails {
                reason: FailureReason::ValueDiffers {
                    op: PredicateOp::IsTrue,
                    ..
                },
                ..
            }
        ));
        assert_eq!(
            explain_filter_failure("ts > datetime(2026-01-01T00:00:00Z)", &r),
            FilterVerdict::Passes
        );
        assert_eq!(
            explain_filter_failure("n in (1, 2, 3)", &r),
            FilterVerdict::Passes
        );
        assert!(matches!(
            explain_filter_failure("n in (1, 2)", &r),
            FilterVerdict::Fails { reason: FailureReason::ValueDiffers { ref expected, .. }, .. } if expected == "(1, 2)"
        ));
        assert_eq!(
            explain_filter_failure("(n == 3)", &r),
            FilterVerdict::Passes
        );
    }

    #[test]
    fn unknown_shapes() {
        let r = row(&[("n", Some(Literal::Long(3)))]);
        for p in [
            "n > 1 or n < 0",
            "n > ago(1d)",
            "strlen(n) > 1",
            "missing == 1",
            "n.x == 1",
            "",
            "'open",
            "n == 3 and",
        ] {
            assert_eq!(explain_filter_failure(p, &r), FilterVerdict::Unknown, "{p}");
        }
        // A later failing conjunct still wins over an earlier unknown one.
        assert!(matches!(
            explain_filter_failure("x == 1 and n == 4", &r),
            FilterVerdict::Fails { .. }
        ));
    }

    fn dt(v: &str) -> Option<Literal> {
        Some(Literal::DateTime(v.into()))
    }

    #[test]
    fn datetime_equality_compares_instants_not_text() {
        // The service prints the full form; the query wrote the date only.
        let r = row(&[
            ("Timestamp", dt("2026-01-01T00:00:00Z")),
            ("Level", s("Info")),
        ]);
        assert_eq!(
            explain_filter_failure("Timestamp == datetime(2026-01-01)", &r),
            FilterVerdict::Passes
        );
        // `!=` on the same instant is the conjunct that dropped the row.
        assert!(matches!(
            explain_filter_failure("Level == 'Info' and Timestamp != datetime(2026-01-01)", &r),
            FilterVerdict::Fails {
                reason: FailureReason::ExcludedValue { .. },
                ..
            }
        ));
        assert_eq!(
            explain_filter_failure(
                "Timestamp in (datetime(2025-12-31), datetime(2026-01-01 00:00))",
                &r
            ),
            FilterVerdict::Passes
        );
        assert!(matches!(
            explain_filter_failure("Timestamp !in (datetime(2026-01-01T00:00:00.000))", &r),
            FilterVerdict::Fails { .. }
        ));
        assert!(matches!(
            explain_filter_failure("Timestamp == datetime(2026-01-02)", &r),
            FilterVerdict::Fails {
                reason: FailureReason::ValueDiffers { .. },
                ..
            }
        ));
        // Different fractions of the same second differ.
        let r = row(&[("Timestamp", dt("2026-01-01T00:00:00.5000000Z"))]);
        assert!(matches!(
            explain_filter_failure("Timestamp == datetime(2026-01-01)", &r),
            FilterVerdict::Fails { .. }
        ));
        assert_eq!(
            explain_filter_failure("Timestamp > datetime(2026-01-01)", &r),
            FilterVerdict::Passes
        );
    }

    #[test]
    fn datetimes_in_a_form_that_is_not_understood_are_unknown() {
        let r = row(&[("Timestamp", dt("2026-01-01T02:00:00+02:00"))]);
        for predicate in [
            "Timestamp == datetime(2026-01-01)",
            "Timestamp != datetime(2026-01-01)",
            "Timestamp in (datetime(2026-01-01))",
            "Timestamp !in (datetime(2026-01-01))",
            "Timestamp < datetime(2026-01-01)",
        ] {
            assert_eq!(
                explain_filter_failure(predicate, &r),
                FilterVerdict::Unknown,
                "{predicate}"
            );
        }
        assert_eq!(datetime_instant("2026-13-01"), None);
        assert_eq!(datetime_instant("2026-01-01 25:00"), None);
        assert_eq!(datetime_instant("Jan 1 2026"), None);
        assert_eq!(datetime_instant(""), None);
    }

    #[test]
    fn only_parentheses_around_the_whole_conjunct_are_stripped() {
        let r = row(&[("a", Some(Literal::Long(2)))]);
        assert_eq!(
            explain_filter_failure("(a) in (1, 2)", &r),
            FilterVerdict::Unknown
        );
        assert_eq!(
            explain_filter_failure("(a in (1, 2))", &r),
            FilterVerdict::Passes
        );
        assert_eq!(
            explain_filter_failure("((a == 2))", &r),
            FilterVerdict::Passes
        );
        assert!(matches!(
            explain_filter_failure("((a) == (1))", &r),
            FilterVerdict::Unknown
        ));
        assert!(matches!(
            explain_filter_failure("(a in (1, 3))", &r),
            FilterVerdict::Fails { .. }
        ));
    }

    #[test]
    fn has_with_separators_in_the_term_is_not_guessed() {
        let r = row(&[("Msg", s("xfoo-bary"))]);
        assert_eq!(
            explain_filter_failure("Msg has \"foo-bar\"", &r),
            FilterVerdict::Unknown
        );
        assert_eq!(
            explain_filter_failure("Msg !has 'foo-bar'", &r),
            FilterVerdict::Unknown
        );
        assert_eq!(
            explain_filter_failure("Msg has_cs 'foo bar'", &r),
            FilterVerdict::Unknown
        );
        // A plain term is still decided.
        assert!(matches!(
            explain_filter_failure("Msg has 'foo'", &r),
            FilterVerdict::Fails {
                reason: FailureReason::NotAWholeTerm { .. },
                ..
            }
        ));
    }

    #[test]
    fn long_values_compare_exactly() {
        let r = row(&[("Id", Some(Literal::Long(9_007_199_254_740_992)))]);
        assert!(matches!(
            explain_filter_failure("Id == 9007199254740993", &r),
            FilterVerdict::Fails { .. }
        ));
        assert_eq!(
            explain_filter_failure("Id < 9007199254740993", &r),
            FilterVerdict::Passes
        );
        assert!(matches!(
            explain_filter_failure("Id in (9007199254740993)", &r),
            FilterVerdict::Fails { .. }
        ));
        // Long against real still compares by value.
        assert_eq!(
            explain_filter_failure("Id > 1.5", &r),
            FilterVerdict::Passes
        );
    }

    #[test]
    fn a_plan_used_with_other_text_refuses_instead_of_panicking() {
        let plan = plan_debug(SPEC, 0);
        // Shorter text, and text whose stage ends fall inside a character.
        for src in [
            "Events",
            "Événements ééééééééééééééééééééééééééééééééééééééééé",
        ] {
            let p = plan_lost_row(
                &plan,
                src,
                &key("RequestId", "r-17"),
                KeyProbeMode::TakeOne,
                &RequestOptions::default(),
            );
            // Only a stage whose range is still a valid slice gets a probe.
            assert!(p.probe_count() <= 1, "{src}");
            for stage in &p.stages {
                if let StageProbeStatus::Probe { request, .. } = &stage.status {
                    assert!(request.starts_with(&src[..6]), "{request}");
                }
            }
        }
    }

    #[test]
    fn filter_predicate_follows_the_operator_token() {
        let src = "T\n| where\t(a == 1)\n| filter-x 1\n| filter b";
        let plan = plan_debug(src, 0);
        assert_eq!(filter_predicate(&plan, src, 1), Some("(a == 1)"));
        assert_eq!(filter_predicate(&plan, src, 2), None, "not a filter stage");
        assert_eq!(filter_predicate(&plan, src, 3), Some("b"));
    }
}
