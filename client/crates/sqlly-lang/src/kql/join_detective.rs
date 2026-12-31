//! Join Detective: reads a `join` / `lookup` stage (kind as written and as
//! Kusto applies it, key pairs, the right-side expression) and generates the
//! bounded probe set that explains its row counts: key frequency per side,
//! unmatched samples, null/empty keys, case-variant collisions and exact row
//! counts. Candidate fixes are returned as rewritten statement text for a
//! preview; nothing here edits the user's query.

use super::debug_plan::{
    CountObservation, DebugPlan, Refusal, RequestOptions, build_custom_request,
};
use super::debug_plan::{Provenance, count_change};
use super::json_path::quote_identifier;
use super::lexer::{Token, TokenKind};
use super::tokens::{find_depth0, matching_close, name_at, significant_in, split_commas};

/// Rows returned by the frequency, sample and case-variant probes.
pub const PROBE_ROWS: u32 = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinOperator {
    Join,
    Lookup,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinKind {
    InnerUnique,
    Inner,
    LeftOuter,
    RightOuter,
    FullOuter,
    LeftAnti,
    RightAnti,
    LeftSemi,
    RightSemi,
}

impl JoinKind {
    pub fn parse(word: &str) -> Option<JoinKind> {
        Some(match word.to_ascii_lowercase().as_str() {
            "innerunique" => JoinKind::InnerUnique,
            "inner" => JoinKind::Inner,
            "leftouter" => JoinKind::LeftOuter,
            "rightouter" => JoinKind::RightOuter,
            "fullouter" => JoinKind::FullOuter,
            "leftanti" | "anti" | "leftantisemi" => JoinKind::LeftAnti,
            "rightanti" | "rightantisemi" => JoinKind::RightAnti,
            "leftsemi" => JoinKind::LeftSemi,
            "rightsemi" => JoinKind::RightSemi,
            _ => return None,
        })
    }

    /// The `kind=` keyword.
    pub fn keyword(self) -> &'static str {
        match self {
            JoinKind::InnerUnique => "innerunique",
            JoinKind::Inner => "inner",
            JoinKind::LeftOuter => "leftouter",
            JoinKind::RightOuter => "rightouter",
            JoinKind::FullOuter => "fullouter",
            JoinKind::LeftAnti => "leftanti",
            JoinKind::RightAnti => "rightanti",
            JoinKind::LeftSemi => "leftsemi",
            JoinKind::RightSemi => "rightsemi",
        }
    }
}

/// One equality the join matches on, by column name on each side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyPair {
    pub left: String,
    pub right: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinSpec {
    pub stage: usize,
    pub operator: JoinOperator,
    /// `kind=` as written, if any.
    pub written_kind: Option<JoinKind>,
    /// What Kusto applies: the written kind, else `innerunique` for `join`
    /// and `leftouter` for `lookup`.
    pub effective_kind: JoinKind,
    pub keys: Vec<KeyPair>,
    /// Byte range of the `join` / `lookup` word.
    pub operator_range: (usize, usize),
    /// Byte range of `kind=…` when written.
    pub kind_range: Option<(usize, usize)>,
    /// Byte range of the right side without its parentheses.
    pub right: (usize, usize),
    /// Byte range of the right side as written (with parentheses).
    pub right_outer: (usize, usize),
    /// Byte range of the key list after `on`.
    pub on_keys: (usize, usize),
}

impl JoinSpec {
    pub fn uses_default_kind(&self) -> bool {
        self.written_kind.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JoinParseError {
    StageOutOfRange,
    NotAJoin,
    UnknownKind(String),
    MissingRightSide,
    MissingOn,
    /// `on` holds something other than names and `$left.a == $right.b` pairs.
    UnsupportedKeys,
}

fn side_column(src: &str, toks: &[Token], i: usize) -> Option<(bool, String, usize)> {
    let t = toks.get(i)?;
    if t.kind != TokenKind::Ident || toks.get(i + 1)?.kind != TokenKind::Dot {
        return None;
    }
    let left = match t.text(src) {
        "$left" => true,
        "$right" => false,
        _ => return None,
    };
    let (name, next) = name_at(src, toks, i + 2)?;
    Some((left, name, next))
}

fn parse_key(src: &str, toks: &[Token], (a, b): (usize, usize)) -> Option<KeyPair> {
    if let Some((name, next)) = name_at(src, toks, a)
        && next == b
        && !name.starts_with('$')
    {
        return Some(KeyPair {
            left: name.clone(),
            right: name,
        });
    }
    let (first_left, first, next) = side_column(src, toks, a)?;
    let eq = toks.get(next)?;
    if eq.kind != TokenKind::Op || eq.text(src) != "==" {
        return None;
    }
    let (second_left, second, end) = side_column(src, toks, next + 1)?;
    if end != b || first_left == second_left {
        return None;
    }
    Some(if first_left {
        KeyPair {
            left: first,
            right: second,
        }
    } else {
        KeyPair {
            left: second,
            right: first,
        }
    })
}

/// Reads the `join` / `lookup` stage `stage_index` of `plan`.
pub fn parse_join(
    plan: &DebugPlan,
    src: &str,
    stage_index: usize,
) -> Result<JoinSpec, JoinParseError> {
    let stage = plan
        .stages
        .get(stage_index)
        .ok_or(JoinParseError::StageOutOfRange)?;
    let operator = match stage.operator.as_str() {
        "join" if stage_index > 0 => JoinOperator::Join,
        "lookup" if stage_index > 0 => JoinOperator::Lookup,
        _ => return Err(JoinParseError::NotAJoin),
    };
    let toks = significant_in(src, stage.start, stage.end);
    let mut i = 1;
    let mut written_kind = None;
    let mut kind_range = None;
    // `name[.name…] = value` parameters: kind=, hint.strategy=, withsource=.
    loop {
        let mut j = i;
        while toks.get(j).is_some_and(|t| t.kind == TokenKind::Ident)
            && toks.get(j + 1).is_some_and(|t| t.kind == TokenKind::Dot)
        {
            j += 2;
        }
        let is_param = toks.get(j).is_some_and(|t| t.kind == TokenKind::Ident)
            && toks
                .get(j + 1)
                .is_some_and(|t| t.kind == TokenKind::Op && t.text(src) == "=")
            && toks.get(j + 2).is_some_and(|t| {
                matches!(
                    t.kind,
                    TokenKind::Ident | TokenKind::String | TokenKind::Number
                )
            });
        if !is_param {
            break;
        }
        if j == i && toks[j].text(src).eq_ignore_ascii_case("kind") {
            let word = toks[j + 2].text(src);
            written_kind = Some(
                JoinKind::parse(word).ok_or_else(|| JoinParseError::UnknownKind(word.into()))?,
            );
            kind_range = Some((toks[j].start, toks[j + 2].end));
        }
        i = j + 3;
    }
    let first = toks.get(i).ok_or(JoinParseError::MissingRightSide)?;
    let (right, right_outer, after) = if first.kind == TokenKind::LParen {
        let close = matching_close(&toks, i).ok_or(JoinParseError::MissingRightSide)?;
        if close == i + 1 {
            return Err(JoinParseError::MissingRightSide);
        }
        (
            (toks[i + 1].start, toks[close - 1].end),
            (first.start, toks[close].end),
            close + 1,
        )
    } else {
        let on = find_depth0(&toks, i, toks.len(), |t| {
            t.kind == TokenKind::Ident && t.text(src) == "on"
        })
        .ok_or(JoinParseError::MissingOn)?;
        if on == i {
            return Err(JoinParseError::MissingRightSide);
        }
        let r = (first.start, toks[on - 1].end);
        (r, r, on)
    };
    toks.get(after)
        .filter(|t| t.kind == TokenKind::Ident && t.text(src) == "on")
        .ok_or(JoinParseError::MissingOn)?;
    let key_ranges = split_commas(&toks, after + 1, toks.len());
    if key_ranges.is_empty() {
        return Err(JoinParseError::UnsupportedKeys);
    }
    let keys = key_ranges
        .iter()
        .map(|&r| parse_key(src, &toks, r))
        .collect::<Option<Vec<_>>>()
        .ok_or(JoinParseError::UnsupportedKeys)?;
    let effective_kind = written_kind.unwrap_or(match operator {
        JoinOperator::Join => JoinKind::InnerUnique,
        JoinOperator::Lookup => JoinKind::LeftOuter,
    });
    Ok(JoinSpec {
        stage: stage_index,
        operator,
        written_kind,
        effective_kind,
        keys,
        operator_range: (toks[0].start, toks[0].end),
        kind_range,
        right,
        right_outer,
        on_keys: (toks[after + 1].start, toks[toks.len() - 1].end),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinSide {
    Left,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinProbeKind {
    /// `| count` of the join's left input.
    RowCount(JoinSide),
    /// `| count` of the join's output.
    JoinedRowCount,
    /// Top keys by rows: `summarize n = count() by keys | top 20 by n desc`.
    KeyFrequency(JoinSide),
    /// Rows of one side with no match on the other (`leftanti` / `rightanti`).
    UnmatchedSample(JoinSide),
    /// Rows whose key is null or empty, out of all rows.
    NullOrEmptyKeys(JoinSide),
    /// Keys that differ only by letter case.
    CaseVariants(JoinSide),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinProbe {
    pub kind: JoinProbeKind,
    pub request: Result<String, Refusal>,
}

fn key_names(spec: &JoinSpec, side: JoinSide) -> Vec<&str> {
    spec.keys
        .iter()
        .map(|k| match side {
            JoinSide::Left => k.left.as_str(),
            JoinSide::Right => k.right.as_str(),
        })
        .collect()
}

fn quoted_list(names: &[&str]) -> String {
    names
        .iter()
        .map(|n| quote_identifier(n).into_owned())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Tail operators for one side's probe of `kind`.
fn side_tail(kind: JoinProbeKind, names: &[&str]) -> Vec<String> {
    let keys = quoted_list(names);
    match kind {
        JoinProbeKind::RowCount(_) | JoinProbeKind::JoinedRowCount => vec!["count".into()],
        JoinProbeKind::KeyFrequency(_) => {
            let n = if names.contains(&"n") { "n_" } else { "n" };
            vec![
                format!("summarize {n} = count() by {keys}"),
                format!("top {PROBE_ROWS} by {n} desc"),
            ]
        }
        JoinProbeKind::UnmatchedSample(_) => vec![format!("take {PROBE_ROWS}")],
        JoinProbeKind::NullOrEmptyKeys(_) => {
            let test = names
                .iter()
                .map(|n| format!("isempty({})", quote_identifier(n)))
                .collect::<Vec<_>>()
                .join(" or ");
            vec![format!(
                "summarize Rows = count(), NullOrEmptyKeys = countif({test})"
            )]
        }
        JoinProbeKind::CaseVariants(_) => {
            // Exact, not `dcount` (an estimate): first the distinct keys as
            // written, then how many of them share a lower-cased form.
            let by = names
                .iter()
                .enumerate()
                .map(|(i, n)| {
                    let alias = if names.len() == 1 {
                        "LowerKey".to_string()
                    } else {
                        format!("LowerKey{}", i + 1)
                    };
                    format!("{alias} = tolower(tostring({}))", quote_identifier(n))
                })
                .collect::<Vec<_>>()
                .join(", ");
            vec![
                format!("summarize by {keys}"),
                format!("summarize Variants = count() by {by}"),
                "where Variants > 1".into(),
                format!("top {PROBE_ROWS} by Variants desc"),
            ]
        }
    }
}

/// The bounded probe set for a join stage. Left-side probes run the raw
/// prefix before the join; right-side probes run the right expression on its
/// own; both go through the debugger's refusal and approval rules (the right
/// side and anything that reads it are governed by the join stage, so a
/// cross-cluster right side needs approval).
pub fn join_probes(
    plan: &DebugPlan,
    src: &str,
    spec: &JoinSpec,
    opts: &RequestOptions,
) -> Vec<JoinProbe> {
    let j = spec.stage;
    let (Some(before), Some(stage)) = (plan.stages.get(j.wrapping_sub(1)), plan.stages.get(j))
    else {
        return Vec::new();
    };
    // A plan or spec used with text edited since it was built has no valid
    // ranges here: no probes, rather than a slice out of range.
    let (Some(left_body), Some(joined_body), Some(right_body), Some(keys_text)) = (
        src.get(plan.statement_start..before.end),
        src.get(plan.statement_start..stage.end),
        src.get(spec.right.0..spec.right.1),
        src.get(spec.on_keys.0..spec.on_keys.1),
    ) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut push = |kind: JoinProbeKind, governing: usize, body: &str, names: &[&str]| {
        out.push(JoinProbe {
            kind,
            request: build_custom_request(plan, governing, body, &side_tail(kind, names), opts),
        });
    };
    let left = key_names(spec, JoinSide::Left);
    let right = key_names(spec, JoinSide::Right);
    push(
        JoinProbeKind::RowCount(JoinSide::Left),
        j - 1,
        left_body,
        &left,
    );
    push(
        JoinProbeKind::RowCount(JoinSide::Right),
        j,
        right_body,
        &right,
    );
    push(JoinProbeKind::JoinedRowCount, j, joined_body, &left);
    for (side, body, governing, names) in [
        (JoinSide::Left, left_body, j - 1, &left),
        (JoinSide::Right, right_body, j, &right),
    ] {
        push(JoinProbeKind::KeyFrequency(side), governing, body, names);
        push(JoinProbeKind::NullOrEmptyKeys(side), governing, body, names);
        push(JoinProbeKind::CaseVariants(side), governing, body, names);
    }
    for (side, kind) in [
        (JoinSide::Left, JoinKind::LeftAnti),
        (JoinSide::Right, JoinKind::RightAnti),
    ] {
        let body = format!(
            "{left_body}\n| join kind={} ({right_body}) on {keys_text}",
            kind.keyword()
        );
        push(JoinProbeKind::UnmatchedSample(side), j, &body, &left);
    }
    out
}

/// Observed row multiplication of a join.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum JoinMultiplication {
    /// All three counts are exact.
    Exact {
        left: u64,
        right: u64,
        joined: u64,
        /// `joined / left`, when `left` is non-zero.
        ratio_to_left: Option<f64>,
        /// The join returned more rows than its left input.
        multiplied: bool,
    },
    /// At least one count is not exact; no ratio is claimed.
    NotExact,
}

pub fn multiplication(
    left: CountObservation,
    right: CountObservation,
    joined: CountObservation,
) -> JoinMultiplication {
    if [left, right, joined]
        .iter()
        .any(|c| c.provenance != Provenance::Exact)
    {
        return JoinMultiplication::NotExact;
    }
    JoinMultiplication::Exact {
        left: left.rows,
        right: right.rows,
        joined: joined.rows,
        ratio_to_left: count_change(Some(left), Some(joined)),
        multiplied: joined.rows > left.rows,
    }
}

/// A candidate fix for a join, previewed and never applied automatically.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JoinFix {
    /// Write the kind explicitly (`innerunique` keeps today's results,
    /// `inner` keeps every left row per key).
    ExplicitKind(JoinKind),
    /// Keep one right row per key: `summarize arg_max(order, *) by keys`, or
    /// `take_any(*)` when no order column is given.
    DedupRight { order_column: Option<String> },
    /// Match keys ignoring case through `tolower()` key columns.
    LowercaseKeys,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinFixCandidate {
    pub fix: JoinFix,
    /// The whole target statement with the fix applied.
    pub statement: String,
    pub changes_semantics: bool,
}

/// The target statement with `edits` (absolute byte ranges) applied, or
/// `None` when a range does not lie inside the statement on character
/// boundaries (the plan no longer matches the text).
fn rewrite(src: &str, plan: &DebugPlan, mut edits: Vec<(usize, usize, String)>) -> Option<String> {
    let (start, end) = (plan.statement_start, plan.statement_end);
    edits.sort_by_key(|e| std::cmp::Reverse(e.0));
    let mut out = src.get(start..end)?.to_string();
    for (a, b, text) in edits {
        let range = a.checked_sub(start)?..b.checked_sub(start)?;
        out.get(range.clone())?;
        out.replace_range(range, &text);
    }
    Some(out)
}

/// Candidate fixes for `spec`, each as rewritten statement text.
pub fn candidate_fixes(
    plan: &DebugPlan,
    src: &str,
    spec: &JoinSpec,
    dedup_order_column: Option<&str>,
) -> Vec<JoinFixCandidate> {
    let Some(stage) = plan.stages.get(spec.stage) else {
        return Vec::new();
    };
    let Some(right) = src.get(spec.right.0..spec.right.1) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut push = |fix: JoinFix, statement: Option<String>, changes_semantics: bool| {
        if let Some(statement) = statement {
            out.push(JoinFixCandidate {
                fix,
                statement,
                changes_semantics,
            });
        }
    };
    if spec.operator == JoinOperator::Join {
        let kinds: &[(JoinKind, bool)] = match spec.written_kind {
            None => &[(JoinKind::InnerUnique, false), (JoinKind::Inner, true)],
            Some(JoinKind::InnerUnique) => &[(JoinKind::Inner, true)],
            Some(_) => &[],
        };
        for &(kind, changes_semantics) in kinds {
            let edit = match spec.kind_range {
                Some((a, b)) => (a, b, format!("kind={}", kind.keyword())),
                None => (
                    spec.operator_range.1,
                    spec.operator_range.1,
                    format!(" kind={}", kind.keyword()),
                ),
            };
            push(
                JoinFix::ExplicitKind(kind),
                rewrite(src, plan, vec![edit]),
                changes_semantics,
            );
        }
    }
    let right_keys = quoted_list(&key_names(spec, JoinSide::Right));
    // Ordering by a key says nothing within one key, and `arg_max(key, *) by
    // key` would return the key twice.
    let dedup_order_column =
        dedup_order_column.filter(|c| !key_names(spec, JoinSide::Right).contains(c));
    let agg = match dedup_order_column {
        Some(c) => format!("arg_max({}, *)", quote_identifier(c)),
        None => "take_any(*)".to_string(),
    };
    push(
        JoinFix::DedupRight {
            order_column: dedup_order_column.map(str::to_string),
        },
        rewrite(
            src,
            plan,
            vec![(
                spec.right_outer.0,
                spec.right_outer.1,
                format!("({right}\n    | summarize {agg} by {right_keys})"),
            )],
        ),
        true,
    );
    let alias = |i: usize| {
        if spec.keys.len() == 1 {
            "LowerKey".to_string()
        } else {
            format!("LowerKey{}", i + 1)
        }
    };
    let lowered = |side: JoinSide| {
        key_names(spec, side)
            .iter()
            .enumerate()
            .map(|(i, n)| format!("{} = tolower(tostring({}))", alias(i), quote_identifier(n)))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let aliases = (0..spec.keys.len())
        .map(alias)
        .collect::<Vec<_>>()
        .join(", ");
    push(
        JoinFix::LowercaseKeys,
        rewrite(
            src,
            plan,
            vec![
                (
                    stage.start,
                    stage.start,
                    format!("extend {}\n| ", lowered(JoinSide::Left)),
                ),
                (
                    spec.right_outer.0,
                    spec.right_outer.1,
                    format!("({right}\n    | extend {})", lowered(JoinSide::Right)),
                ),
                (spec.on_keys.0, spec.on_keys.1, aliases),
            ],
        ),
        true,
    );
    out
}

#[cfg(test)]
mod tests {
    use super::super::debug_plan::{ApprovalReason, plan_debug};
    use super::*;

    fn spec_of(src: &str, stage: usize) -> (DebugPlan, JoinSpec) {
        let plan = plan_debug(src, 0);
        let spec = parse_join(&plan, src, stage).unwrap();
        (plan, spec)
    }

    fn probe(probes: &[JoinProbe], kind: JoinProbeKind) -> &Result<String, Refusal> {
        &probes.iter().find(|p| p.kind == kind).unwrap().request
    }

    const SRC: &str = "Orders\n| where Day > ago(1d)\n| join (Customers | where Active) on CustomerId\n| project Name";

    #[test]
    fn default_innerunique_with_duplicate_right_keys() {
        let (plan, spec) = spec_of(SRC, 2);
        assert_eq!(spec.operator, JoinOperator::Join);
        assert_eq!(spec.written_kind, None);
        assert_eq!(spec.effective_kind, JoinKind::InnerUnique);
        assert!(spec.uses_default_kind());
        assert_eq!(
            spec.keys,
            vec![KeyPair {
                left: "CustomerId".into(),
                right: "CustomerId".into()
            }]
        );
        assert_eq!(&SRC[spec.right.0..spec.right.1], "Customers | where Active");
        let probes = join_probes(&plan, SRC, &spec, &RequestOptions::default());
        assert_eq!(probes.len(), 11);
        assert_eq!(
            probe(&probes, JoinProbeKind::RowCount(JoinSide::Left))
                .as_deref()
                .unwrap(),
            "Orders\n| where Day > ago(1d)\n| count"
        );
        assert_eq!(
            probe(&probes, JoinProbeKind::KeyFrequency(JoinSide::Right))
                .as_deref()
                .unwrap(),
            "Customers | where Active\n| summarize n = count() by CustomerId\n| top 20 by n desc"
        );
        assert_eq!(
            probe(&probes, JoinProbeKind::JoinedRowCount)
                .as_deref()
                .unwrap(),
            "Orders\n| where Day > ago(1d)\n| join (Customers | where Active) on CustomerId\n| count"
        );
        assert_eq!(
            probe(&probes, JoinProbeKind::UnmatchedSample(JoinSide::Left))
                .as_deref()
                .unwrap(),
            "Orders\n| where Day > ago(1d)\n| join kind=leftanti (Customers | where Active) on CustomerId\n| take 20"
        );
        assert_eq!(
            probe(&probes, JoinProbeKind::NullOrEmptyKeys(JoinSide::Left))
                .as_deref()
                .unwrap(),
            "Orders\n| where Day > ago(1d)\n| summarize Rows = count(), NullOrEmptyKeys = countif(isempty(CustomerId))"
        );
        assert_eq!(
            probe(&probes, JoinProbeKind::CaseVariants(JoinSide::Right))
                .as_deref()
                .unwrap(),
            "Customers | where Active\n| summarize by CustomerId\n| summarize Variants = count() by LowerKey = tolower(tostring(CustomerId))\n| where Variants > 1\n| top 20 by Variants desc"
        );
        // Duplicate right keys: 100 left rows became 180.
        let exact = |rows| CountObservation {
            rows,
            provenance: Provenance::Exact,
        };
        match multiplication(exact(100), exact(60), exact(180)) {
            JoinMultiplication::Exact {
                ratio_to_left,
                multiplied,
                ..
            } => {
                assert!(multiplied);
                assert!((ratio_to_left.unwrap() - 1.8).abs() < 1e-9);
            }
            other => panic!("{other:?}"),
        }
        let lower = CountObservation {
            rows: 200,
            provenance: Provenance::PreviewLowerBound,
        };
        assert_eq!(
            multiplication(exact(100), lower, exact(180)),
            JoinMultiplication::NotExact
        );
        let fixes = candidate_fixes(&plan, SRC, &spec, Some("Updated"));
        let kinds: Vec<_> = fixes
            .iter()
            .map(|f| (&f.fix, f.changes_semantics))
            .collect();
        assert_eq!(
            kinds,
            vec![
                (&JoinFix::ExplicitKind(JoinKind::InnerUnique), false),
                (&JoinFix::ExplicitKind(JoinKind::Inner), true),
                (
                    &JoinFix::DedupRight {
                        order_column: Some("Updated".into())
                    },
                    true
                ),
                (&JoinFix::LowercaseKeys, true),
            ]
        );
        assert_eq!(
            fixes[1].statement,
            "Orders\n| where Day > ago(1d)\n| join kind=inner (Customers | where Active) on CustomerId\n| project Name"
        );
        // A key orders nothing within one key.
        let by_key = candidate_fixes(&plan, SRC, &spec, Some("CustomerId"));
        assert_eq!(by_key[2].fix, JoinFix::DedupRight { order_column: None });
        assert!(
            by_key[2]
                .statement
                .contains("summarize take_any(*) by CustomerId)")
        );
        assert_eq!(
            fixes[2].statement,
            "Orders\n| where Day > ago(1d)\n| join (Customers | where Active\n    | summarize arg_max(Updated, *) by CustomerId) on CustomerId\n| project Name"
        );
        assert_eq!(
            fixes[3].statement,
            "Orders\n| where Day > ago(1d)\n| extend LowerKey = tolower(tostring(CustomerId))\n| join (Customers | where Active\n    | extend LowerKey = tolower(tostring(CustomerId))) on LowerKey\n| project Name"
        );
    }

    #[test]
    fn left_right_key_pairs_and_hints() {
        let src = "A | join kind = leftouter hint.strategy=shuffle (B) on $left.Id == $right.UserId, $right.['t x'] == $left.T, Region";
        let (plan, spec) = spec_of(src, 1);
        assert_eq!(spec.written_kind, Some(JoinKind::LeftOuter));
        assert_eq!(
            &src[spec.kind_range.unwrap().0..spec.kind_range.unwrap().1],
            "kind = leftouter"
        );
        assert_eq!(
            spec.keys,
            vec![
                KeyPair {
                    left: "Id".into(),
                    right: "UserId".into()
                },
                KeyPair {
                    left: "T".into(),
                    right: "t x".into()
                },
                KeyPair {
                    left: "Region".into(),
                    right: "Region".into()
                },
            ]
        );
        let probes = join_probes(&plan, src, &spec, &RequestOptions::default());
        assert_eq!(
            probe(&probes, JoinProbeKind::KeyFrequency(JoinSide::Right))
                .as_deref()
                .unwrap(),
            "B\n| summarize n = count() by UserId, ['t x'], Region\n| top 20 by n desc"
        );
        assert_eq!(
            probe(&probes, JoinProbeKind::UnmatchedSample(JoinSide::Right))
                .as_deref()
                .unwrap(),
            "A\n| join kind=rightanti (B) on $left.Id == $right.UserId, $right.['t x'] == $left.T, Region\n| take 20"
        );
        assert!(
            probe(&probes, JoinProbeKind::CaseVariants(JoinSide::Left))
                .as_deref()
                .unwrap()
                .contains("| summarize by Id, T, Region\n| summarize Variants = count() by LowerKey1 = tolower(tostring(Id)), LowerKey2")
        );
        let fixes = candidate_fixes(&plan, src, &spec, None);
        assert_eq!(fixes.len(), 2, "explicit kind is not offered for leftouter");
        assert!(
            fixes[0]
                .statement
                .contains("(B\n    | summarize take_any(*) by UserId, ['t x'], Region)")
        );
        // A key literally named n renames the frequency column.
        let src = "A | join kind=inner B on n";
        let (plan, spec) = spec_of(src, 1);
        assert_eq!(&src[spec.right.0..spec.right.1], "B");
        let probes = join_probes(&plan, src, &spec, &RequestOptions::default());
        assert_eq!(
            probe(&probes, JoinProbeKind::KeyFrequency(JoinSide::Left))
                .as_deref()
                .unwrap(),
            "A\n| summarize n_ = count() by n\n| top 20 by n_ desc"
        );
        let fixes = candidate_fixes(&plan, src, &spec, None);
        assert_eq!(fixes[0].fix, JoinFix::DedupRight { order_column: None });
        assert_eq!(
            fixes[0].statement,
            "A | join kind=inner (B\n    | summarize take_any(*) by n) on n"
        );
    }

    #[test]
    fn lookup_defaults_to_leftouter() {
        let src = "Events | lookup kind=inner Dim on Code";
        let (_, spec) = spec_of(src, 1);
        assert_eq!(spec.operator, JoinOperator::Lookup);
        assert_eq!(spec.effective_kind, JoinKind::Inner);
        let src = "Events | lookup (Dim | project Code, Name) on Code";
        let (plan, spec) = spec_of(src, 1);
        assert_eq!(spec.effective_kind, JoinKind::LeftOuter);
        let fixes = candidate_fixes(&plan, src, &spec, None);
        assert!(
            fixes
                .iter()
                .all(|f| !matches!(f.fix, JoinFix::ExplicitKind(_)))
        );
    }

    #[test]
    fn cross_cluster_right_side_needs_approval() {
        let src = "A | where x | join kind=inner (cluster('other').database('d').B) on k";
        let (plan, spec) = spec_of(src, 2);
        let probes = join_probes(&plan, src, &spec, &RequestOptions::default());
        assert_eq!(
            probe(&probes, JoinProbeKind::RowCount(JoinSide::Left)),
            &Ok("A | where x\n| count".to_string())
        );
        let approval = Err(Refusal::NeedsApproval(ApprovalReason::CrossCluster));
        for kind in [
            JoinProbeKind::RowCount(JoinSide::Right),
            JoinProbeKind::KeyFrequency(JoinSide::Right),
            JoinProbeKind::JoinedRowCount,
            JoinProbeKind::UnmatchedSample(JoinSide::Left),
        ] {
            assert_eq!(probe(&probes, kind), &approval, "{kind:?}");
        }
        let opts = RequestOptions {
            approved: true,
            ..RequestOptions::with_defaults()
        };
        let probes = join_probes(&plan, src, &spec, &opts);
        assert_eq!(
            probe(&probes, JoinProbeKind::RowCount(JoinSide::Right)),
            &Ok("set servertimeout = 30s;\ncluster('other').database('d').B\n| count".to_string())
        );
        // A side-effecting plugin on the right refuses everything that reads it.
        let src = "A | join (evaluate http_request('u')) on k";
        let (plan, spec) = spec_of(src, 1);
        let probes = join_probes(&plan, src, &spec, &opts);
        assert!(probe(&probes, JoinProbeKind::RowCount(JoinSide::Left)).is_ok());
        assert!(matches!(
            probe(&probes, JoinProbeKind::RowCount(JoinSide::Right)),
            Err(Refusal::Stage(_))
        ));
    }

    #[test]
    fn parse_errors() {
        let plan_err = |src: &str, i| parse_join(&plan_debug(src, 0), src, i);
        assert_eq!(plan_err("A | where x", 1), Err(JoinParseError::NotAJoin));
        assert_eq!(
            plan_err("A | where x", 7),
            Err(JoinParseError::StageOutOfRange)
        );
        assert_eq!(
            plan_err("A | join kind=sideways B on k", 1),
            Err(JoinParseError::UnknownKind("sideways".into()))
        );
        assert_eq!(plan_err("A | join (B)", 1), Err(JoinParseError::MissingOn));
        assert_eq!(
            plan_err("A | join on k", 1),
            Err(JoinParseError::MissingRightSide)
        );
        assert_eq!(
            plan_err("A | join () on k", 1),
            Err(JoinParseError::MissingRightSide)
        );
        assert_eq!(
            plan_err("A | join B on tolower(k)", 1),
            Err(JoinParseError::UnsupportedKeys)
        );
        assert_eq!(
            plan_err("A | join B on $left.a == $left.b", 1),
            Err(JoinParseError::UnsupportedKeys)
        );
    }

    #[test]
    fn nested_join_in_right_side() {
        let src =
            "A | join kind=inner (B | join kind=leftouter (C) on c) on $left.a == $right.b // tail";
        let (plan, spec) = spec_of(src, 1);
        assert_eq!(
            &src[spec.right.0..spec.right.1],
            "B | join kind=leftouter (C) on c"
        );
        assert_eq!(spec.keys[0].right, "b");
        let probes = join_probes(&plan, src, &spec, &RequestOptions::default());
        assert!(probes.iter().all(|p| p.request.is_ok()));
    }

    #[test]
    fn a_plan_used_with_other_text_yields_nothing_instead_of_panicking() {
        let src = "Orders\n| join kind=inner (Customers | where Active) on CustomerId\n| take 5";
        let (plan, spec) = spec_of(src, 1);
        assert!(!join_probes(&plan, src, &spec, &RequestOptions::default()).is_empty());
        assert!(!candidate_fixes(&plan, src, &spec, None).is_empty());
        for other in ["Orders", "é".repeat(40).as_str(), ""] {
            assert!(join_probes(&plan, other, &spec, &RequestOptions::default()).is_empty());
            assert!(candidate_fixes(&plan, other, &spec, None).is_empty());
        }
    }

    #[test]
    fn an_unclosed_right_side_is_a_parse_error() {
        let src = "A\n| join (B | where x";
        let plan = plan_debug(src, 0);
        assert_eq!(
            parse_join(&plan, src, 1),
            Err(JoinParseError::MissingRightSide)
        );
    }
}
