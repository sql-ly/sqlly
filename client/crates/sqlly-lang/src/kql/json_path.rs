//! Dynamic JSON paths to KQL: turns a path picked in the JSON explorer
//! (`$.items[2].name`, `$["odd key"]`) into an escaped KQL access expression
//! (`Payload.items[2].name`, `Payload['odd key']`) and into the stages that
//! use it: `extend` with a cast, `where`, `mv-expand`, `bag_unpack` and
//! `bag_keys`.

use std::borrow::Cow;
use std::fmt::Write as _;

/// One step of a path into a dynamic value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Segment {
    /// Property of a property bag.
    Key(String),
    /// One array element.
    Index(usize),
    /// Every element of an array (`[*]`); needs `mv-expand` to address.
    AllElements,
}

/// Scalar conversion applied to a dynamic value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cast {
    ToString,
    ToInt,
    ToLong,
    ToReal,
    ToDateTime,
    ToBool,
    ToDynamic,
}

impl Cast {
    pub const ALL: [Cast; 7] = [
        Cast::ToString,
        Cast::ToInt,
        Cast::ToLong,
        Cast::ToReal,
        Cast::ToDateTime,
        Cast::ToBool,
        Cast::ToDynamic,
    ];

    /// The conversion function (`tostring`, `toint`, …).
    pub fn function(self) -> &'static str {
        match self {
            Cast::ToString => "tostring",
            Cast::ToInt => "toint",
            Cast::ToLong => "tolong",
            Cast::ToReal => "toreal",
            Cast::ToDateTime => "todatetime",
            Cast::ToBool => "tobool",
            Cast::ToDynamic => "todynamic",
        }
    }

    /// The scalar type name used by `mv-expand … to typeof(…)`.
    pub fn type_name(self) -> &'static str {
        match self {
            Cast::ToString => "string",
            Cast::ToInt => "int",
            Cast::ToLong => "long",
            Cast::ToReal => "real",
            Cast::ToDateTime => "datetime",
            Cast::ToBool => "bool",
            Cast::ToDynamic => "dynamic",
        }
    }
}

/// Comparison used by a generated `where`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WhereOp {
    Equal,
    NotEqual,
    EqualCaseInsensitive,
    NotEqualCaseInsensitive,
    Contains,
    NotContains,
    Has,
    StartsWith,
    EndsWith,
    Greater,
    GreaterOrEqual,
    Less,
    LessOrEqual,
    IsNull,
    IsNotNull,
    IsEmpty,
    IsNotEmpty,
}

impl WhereOp {
    fn infix(self) -> Option<&'static str> {
        Some(match self {
            WhereOp::Equal => "==",
            WhereOp::NotEqual => "!=",
            WhereOp::EqualCaseInsensitive => "=~",
            WhereOp::NotEqualCaseInsensitive => "!~",
            WhereOp::Contains => "contains",
            WhereOp::NotContains => "!contains",
            WhereOp::Has => "has",
            WhereOp::StartsWith => "startswith",
            WhereOp::EndsWith => "endswith",
            WhereOp::Greater => ">",
            WhereOp::GreaterOrEqual => ">=",
            WhereOp::Less => "<",
            WhereOp::LessOrEqual => "<=",
            _ => return None,
        })
    }

    fn is_string_op(self) -> bool {
        matches!(
            self,
            WhereOp::EqualCaseInsensitive
                | WhereOp::NotEqualCaseInsensitive
                | WhereOp::Contains
                | WhereOp::NotContains
                | WhereOp::Has
                | WhereOp::StartsWith
                | WhereOp::EndsWith
        )
    }
}

/// A literal compared against a path value.
#[derive(Debug, Clone, PartialEq)]
pub enum Literal {
    String(String),
    Long(i64),
    Real(f64),
    Bool(bool),
    /// ISO-8601 text; emitted as `datetime(…)` when it is plain, else as
    /// `todatetime('…')`.
    DateTime(String),
}

impl Literal {
    fn natural_cast(&self) -> Cast {
        match self {
            Literal::String(_) => Cast::ToString,
            Literal::Long(_) => Cast::ToLong,
            Literal::Real(_) => Cast::ToReal,
            Literal::Bool(_) => Cast::ToBool,
            Literal::DateTime(_) => Cast::ToDateTime,
        }
    }

    pub fn to_kql(&self) -> String {
        match self {
            Literal::String(s) => string_literal(s),
            // The service reads the digits first and only then the sign, and
            // the digits of the smallest value are out of range.
            Literal::Long(i64::MIN) => format!("long({})", i64::MIN),
            Literal::Long(n) => n.to_string(),
            Literal::Real(r) if r.is_nan() => "real(nan)".into(),
            Literal::Real(r) if r.is_infinite() => {
                if *r > 0.0 { "real(+inf)" } else { "real(-inf)" }.into()
            }
            Literal::Real(r) => {
                let s = r.to_string();
                if s.contains(['.', 'e', 'E']) {
                    s
                } else {
                    format!("{s}.0")
                }
            }
            Literal::Bool(b) => b.to_string(),
            Literal::DateTime(d) => {
                // A blank value is not a datetime literal: `datetime(  )`
                // does not parse, `todatetime('  ')` is a null.
                let plain = !d.trim().is_empty()
                    && d.chars().all(|c| {
                        c.is_ascii_digit() || matches!(c, '-' | ':' | '.' | 'T' | 'Z' | '+' | ' ')
                    });
                if plain {
                    format!("datetime({d})")
                } else {
                    format!("todatetime({})", string_literal(d))
                }
            }
        }
    }
}

/// What to generate for a picked path.
#[derive(Debug, Clone, PartialEq)]
pub enum PathAction {
    Extend {
        alias: Option<String>,
        cast: Option<Cast>,
    },
    Where {
        op: WhereOp,
        value: Option<Literal>,
        /// Defaults to the literal's natural type (string ops use `tostring`).
        cast: Option<Cast>,
    },
    MvExpand {
        alias: Option<String>,
        cast: Option<Cast>,
    },
    BagUnpack {
        prefix: Option<String>,
    },
    BagKeys {
        alias: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathError {
    /// The column name is empty.
    EmptyColumn,
    /// The path contains `[*]`; address it through `generate`, which expands it.
    AllElementsNeedsExpand,
    /// A comparison needs a value and none was given.
    MissingValue,
}

/// KQL words that are not emitted bare as a column or property name.
/// Quoting a name that did not need it is always valid, so operator words
/// are listed generously: a miss here is a generated query that fails to
/// parse. The service refuses names such as `title`, `flags`, `views` and
/// `card` too, which its list of reserved words does not mention.
const KQL_KEYWORDS: &[&str] = &[
    "accumulate",
    "alias",
    "and",
    "anomalychart",
    "areachart",
    "as",
    "asc",
    "bagexpansion",
    "barchart",
    "between",
    "bin_legacy",
    "bool",
    "boolean",
    "by",
    "card",
    "columnchart",
    "consume",
    "contains",
    "contains_cs",
    "count",
    "datatable",
    "date",
    "datetime",
    "decimal",
    "declare",
    "decodeblocks",
    "desc",
    "distinct",
    "double",
    "dynamic",
    "endswith",
    "endswith_cs",
    "evaluate",
    "expandoutput",
    "extend",
    "externaldata",
    "facet",
    "false",
    "filter",
    "find",
    "first",
    "flags",
    "float",
    "fork",
    "from",
    "getschema",
    "guid",
    "has",
    "has_all",
    "has_any",
    "has_cs",
    "hasprefix",
    "hasprefix_cs",
    "hassuffix",
    "hassuffix_cs",
    "hotcache",
    "in",
    "int",
    "int16",
    "int32",
    "int64",
    "invoke",
    "isfuzzy",
    "join",
    "kind",
    "ladderchart",
    "last",
    "let",
    "like",
    "limit",
    "linechart",
    "long",
    "lookup",
    "matches",
    "materialize",
    "nooptimization",
    "not",
    "null",
    "nulls",
    "of",
    "on",
    "or",
    "order",
    "others",
    "parse",
    "partition",
    "pathformat",
    "pattern",
    "piechart",
    "pivotchart",
    "print",
    "project",
    "range",
    "real",
    "reduce",
    "regex",
    "relaxed",
    "render",
    "restrict",
    "rowstore",
    "sample",
    "scan",
    "scatterchart",
    "search",
    "serialize",
    "set",
    "shards",
    "simple",
    "sort",
    "stackedareachart",
    "startswith",
    "startswith_cs",
    "step",
    "string",
    "summarize",
    "take",
    "time",
    "timechart",
    "timepivot",
    "timespan",
    "title",
    "to",
    "top",
    "toscalar",
    "totable",
    "treemap",
    "true",
    "typeof",
    "uint",
    "union",
    "uniqueid",
    "verbose",
    "viewers",
    "views",
    "where",
    "with",
    "with_itemindex",
    "with_source",
    "withsource",
];

/// True for a name KQL accepts bare: ASCII letter or `_`, then letters,
/// digits and `_`, and not a keyword.
pub fn is_plain_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    let ok_start = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
    ok_start
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !KQL_KEYWORDS.iter().any(|k| k.eq_ignore_ascii_case(name))
}

/// A single-quoted KQL string literal: the one escaper for every value and
/// bracketed name spliced into generated KQL. `\` and `'` are escaped, and
/// every control character and line or paragraph separator is written as an
/// escape, so the literal always stays on one line and nothing in the value
/// can end it early.
pub fn string_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') => {
                // Control characters are all below U+10000: four hex digits.
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

/// A column or table name, bracket-quoted (`['my col']`) when not plain.
pub fn quote_identifier(name: &str) -> Cow<'_, str> {
    if is_plain_identifier(name) {
        Cow::Borrowed(name)
    } else {
        Cow::Owned(format!("[{}]", string_literal(name)))
    }
}

/// `Col.a.b[2]` / `Col['we ird'][0]` for a path without `[*]`.
pub fn to_kql_access(column: &str, segments: &[Segment]) -> Result<String, PathError> {
    if column.is_empty() {
        return Err(PathError::EmptyColumn);
    }
    let mut out = quote_identifier(column).into_owned();
    append_access(&mut out, segments)?;
    Ok(out)
}

fn append_access(out: &mut String, segments: &[Segment]) -> Result<(), PathError> {
    for seg in segments {
        match seg {
            Segment::Key(k) if is_plain_identifier(k) => {
                out.push('.');
                out.push_str(k);
            }
            Segment::Key(k) => {
                out.push('[');
                out.push_str(&string_literal(k));
                out.push(']');
            }
            Segment::Index(i) => {
                let _ = write!(out, "[{i}]");
            }
            Segment::AllElements => return Err(PathError::AllElementsNeedsExpand),
        }
    }
    Ok(())
}

/// A safe column name for the value at `segments`: keys and indexes joined
/// with `_` (`items_2_name`), never a keyword, never empty.
pub fn alias_for(segments: &[Segment]) -> String {
    let mut out = String::new();
    for seg in segments {
        let part: Cow<'_, str> = match seg {
            Segment::Key(k) => Cow::Borrowed(k),
            Segment::Index(i) => Cow::Owned(i.to_string()),
            Segment::AllElements => continue,
        };
        let mut piece = String::new();
        for c in part.chars() {
            if c.is_ascii_alphanumeric() {
                piece.push(c);
            } else if !piece.ends_with('_') && !piece.is_empty() {
                piece.push('_');
            }
        }
        let piece = piece.trim_end_matches('_');
        if piece.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push('_');
        }
        out.push_str(piece);
    }
    if out.is_empty() {
        return "value".into();
    }
    if out.starts_with(|c: char| c.is_ascii_digit()) {
        out.insert(0, '_');
    }
    if !is_plain_identifier(&out) {
        out.push('_');
    }
    out
}

/// The pipeline stages (one per line, each starting with `| `) for `action`
/// on `column` at `segments`. Each `[*]` becomes an `mv-expand` of the array
/// before it; the rest of the path then reads from the expanded column.
pub fn generate(
    column: &str,
    segments: &[Segment],
    action: &PathAction,
) -> Result<String, PathError> {
    if column.is_empty() {
        return Err(PathError::EmptyColumn);
    }
    let mut lines: Vec<String> = Vec::new();
    let mut base = quote_identifier(column).into_owned();
    let mut rest = segments;
    let mut consumed = 0usize;
    while let Some(pos) = rest.iter().position(|s| *s == Segment::AllElements) {
        let mut array = base.clone();
        append_access(&mut array, &rest[..pos])?;
        let prefix = &segments[..consumed + pos];
        let tmp = if prefix.iter().any(|s| *s != Segment::AllElements) {
            format!("{}_item", alias_for(prefix))
        } else {
            "item".to_string()
        };
        lines.push(format!("| mv-expand {tmp} = {array}"));
        base = tmp;
        consumed += pos + 1;
        rest = &rest[pos + 1..];
    }
    let mut access = base;
    append_access(&mut access, rest)?;
    let default_alias = alias_for(segments);
    let pick = |alias: &Option<String>| -> String {
        match alias {
            Some(a) if !a.trim().is_empty() => quote_identifier(a.trim()).into_owned(),
            _ => default_alias.clone(),
        }
    };
    let cast_expr = |cast: Option<Cast>, e: &str| match cast {
        Some(c) => format!("{}({e})", c.function()),
        None => e.to_string(),
    };
    let stage = match action {
        PathAction::Extend { alias, cast } => {
            format!("| extend {} = {}", pick(alias), cast_expr(*cast, &access))
        }
        PathAction::Where { op, value, cast } => match op {
            WhereOp::IsNull => format!("| where isnull({access})"),
            WhereOp::IsNotNull => format!("| where isnotnull({access})"),
            WhereOp::IsEmpty => format!("| where isempty({access})"),
            WhereOp::IsNotEmpty => format!("| where isnotempty({access})"),
            _ => {
                let value = value.as_ref().ok_or(PathError::MissingValue)?;
                let cast = cast.unwrap_or(if op.is_string_op() {
                    Cast::ToString
                } else {
                    value.natural_cast()
                });
                format!(
                    "| where {} {} {}",
                    cast_expr(Some(cast), &access),
                    op.infix().unwrap_or("=="),
                    value.to_kql()
                )
            }
        },
        PathAction::MvExpand { alias, cast } => {
            let mut s = format!("| mv-expand {} = {access}", pick(alias));
            if let Some(c) = cast {
                let _ = write!(s, " to typeof({})", c.type_name());
            }
            s
        }
        PathAction::BagUnpack { prefix } => {
            let target = if segments.is_empty() {
                quote_identifier(column).into_owned()
            } else if rest.is_empty() && consumed > 0 {
                access.clone()
            } else {
                lines.push(format!("| extend {default_alias} = {access}"));
                default_alias.clone()
            };
            match prefix {
                Some(p) if !p.is_empty() => {
                    format!("| evaluate bag_unpack({target}, {})", string_literal(p))
                }
                _ => format!("| evaluate bag_unpack({target})"),
            }
        }
        PathAction::BagKeys { alias } => {
            let alias = match alias {
                Some(_) => pick(alias),
                None => format!("{default_alias}_keys"),
            };
            format!("| extend {alias} = bag_keys({access})")
        }
    };
    lines.push(stage);
    Ok(lines.join("\n"))
}

/// Parse the JSON viewer's path format: `$`, then `.key` for plain keys,
/// `[2]` for indexes and `["odd key"]` for other keys, whose content uses
/// Rust `{:?}` escaping (`\"`, `\\`, `\n`, `\u{1f}`). Also accepts `['…']`
/// and `[*]`. `None` when the text is not such a path.
pub fn parse_viewer_path(path: &str) -> Option<Vec<Segment>> {
    let rest = path.trim().strip_prefix('$')?;
    let mut segs = Vec::new();
    let mut chars = rest.char_indices().peekable();
    while let Some((_, c)) = chars.next() {
        match c {
            '.' => {
                let mut key = String::new();
                while let Some(&(_, ch)) = chars.peek() {
                    if !(ch.is_ascii_alphanumeric() || ch == '_') {
                        break;
                    }
                    key.push(ch);
                    chars.next();
                }
                if key.is_empty() {
                    return None;
                }
                segs.push(Segment::Key(key));
            }
            '[' => {
                let &(_, first) = chars.peek()?;
                if first == '"' || first == '\'' {
                    chars.next();
                    let mut key = String::new();
                    loop {
                        let (_, ch) = chars.next()?;
                        if ch == first {
                            break;
                        }
                        if ch != '\\' {
                            key.push(ch);
                            continue;
                        }
                        let (_, esc) = chars.next()?;
                        match esc {
                            'n' => key.push('\n'),
                            'r' => key.push('\r'),
                            't' => key.push('\t'),
                            '0' => key.push('\0'),
                            'u' => {
                                if chars.next()?.1 != '{' {
                                    return None;
                                }
                                let mut hex = String::new();
                                loop {
                                    let (_, h) = chars.next()?;
                                    if h == '}' {
                                        break;
                                    }
                                    if hex.len() >= 6 {
                                        return None;
                                    }
                                    hex.push(h);
                                }
                                let code = u32::from_str_radix(&hex, 16).ok()?;
                                key.push(char::from_u32(code)?);
                            }
                            other => key.push(other),
                        }
                    }
                    if chars.next()?.1 != ']' {
                        return None;
                    }
                    segs.push(Segment::Key(key));
                } else {
                    let mut inner = String::new();
                    loop {
                        let (_, ch) = chars.next()?;
                        if ch == ']' {
                            break;
                        }
                        inner.push(ch);
                    }
                    let inner = inner.trim();
                    if inner == "*" {
                        segs.push(Segment::AllElements);
                    } else {
                        segs.push(Segment::Index(inner.parse().ok()?));
                    }
                }
            }
            _ => return None,
        }
    }
    Some(segs)
}

/// Inverse of [`parse_viewer_path`], in the viewer's own format.
pub fn to_viewer_path(segments: &[Segment]) -> String {
    let mut out = String::from("$");
    for seg in segments {
        match seg {
            Segment::Key(k) => {
                let plain = k
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                    && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
                if plain {
                    out.push('.');
                    out.push_str(k);
                } else {
                    let _ = write!(out, "[{k:?}]");
                }
            }
            Segment::Index(i) => {
                let _ = write!(out, "[{i}]");
            }
            Segment::AllElements => out.push_str("[*]"),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(k: &str) -> Segment {
        Segment::Key(k.into())
    }

    #[test]
    fn plain_paths_use_dots_and_indexes() {
        let segs = parse_viewer_path("$.items[2].name").unwrap();
        assert_eq!(segs, [key("items"), Segment::Index(2), key("name")]);
        assert_eq!(
            to_kql_access("Payload", &segs).unwrap(),
            "Payload.items[2].name"
        );
        assert_eq!(alias_for(&segs), "items_2_name");
    }

    #[test]
    fn escaped_and_odd_keys_are_bracket_quoted() {
        let segs = [key("we ird"), Segment::Index(0), key("it's\\x")];
        assert_eq!(
            to_kql_access("Payload", &segs).unwrap(),
            r"Payload['we ird'][0]['it\'s\\x']"
        );
        assert_eq!(
            to_kql_access("my col", &[key("a")]).unwrap(),
            "['my col'].a"
        );
        assert_eq!(alias_for(&segs), "we_ird_0_it_s_x");
    }

    #[test]
    fn keywords_as_keys_and_columns() {
        let segs = [key("where"), key("count"), key("ok")];
        assert_eq!(
            to_kql_access("project", &segs).unwrap(),
            "['project']['where']['count'].ok"
        );
        assert_eq!(alias_for(&[key("where")]), "where_");
        assert_eq!(alias_for(&[Segment::Index(3)]), "_3");
        assert_eq!(alias_for(&[]), "value");
        assert_eq!(alias_for(&[key("ünï")]), "n");
    }

    #[test]
    fn viewer_debug_quoting_round_trips() {
        for k in [
            "odd key",
            "quo\"te",
            "back\\slash",
            "line\nbreak",
            "tab\t",
            "ctl\u{1f}",
            "émoji 🎉",
            "it's",
            "",
        ] {
            let segs = vec![key("a"), key(k), Segment::Index(7)];
            let path = to_viewer_path(&segs);
            assert_eq!(parse_viewer_path(&path), Some(segs), "{path}");
        }
        // Exactly what structured_data.rs emits for a non-plain key.
        let viewer = format!("$[{:?}].x", "a \"b\"");
        assert_eq!(
            parse_viewer_path(&viewer).unwrap(),
            [key("a \"b\""), key("x")]
        );
        assert_eq!(
            parse_viewer_path("$['k'][*]").unwrap(),
            [key("k"), Segment::AllElements]
        );
        assert_eq!(parse_viewer_path("$").unwrap(), []);
        for bad in [
            "",
            "items",
            "$.",
            "$[",
            "$[x]",
            "$[\"open",
            "$.a]",
            "$[\"\\u{zz}\"]",
            "$[\"\\u{110000}\"]",
        ] {
            assert_eq!(parse_viewer_path(bad), None, "{bad}");
        }
    }

    #[test]
    fn extend_and_where() {
        let segs = parse_viewer_path("$.user.id").unwrap();
        let s = generate(
            "Props",
            &segs,
            &PathAction::Extend {
                alias: None,
                cast: Some(Cast::ToLong),
            },
        )
        .unwrap();
        assert_eq!(s, "| extend user_id = tolong(Props.user.id)");
        let s = generate(
            "Props",
            &segs,
            &PathAction::Extend {
                alias: Some("User Id".into()),
                cast: None,
            },
        )
        .unwrap();
        assert_eq!(s, "| extend ['User Id'] = Props.user.id");
        let w = |op, value| {
            generate(
                "Props",
                &segs,
                &PathAction::Where {
                    op,
                    value,
                    cast: None,
                },
            )
            .unwrap()
        };
        assert_eq!(
            w(WhereOp::Equal, Some(Literal::Long(5))),
            "| where tolong(Props.user.id) == 5"
        );
        assert_eq!(
            w(WhereOp::Contains, Some(Literal::String("o'k".into()))),
            r"| where tostring(Props.user.id) contains 'o\'k'"
        );
        assert_eq!(
            w(WhereOp::Greater, Some(Literal::Real(2.0))),
            "| where toreal(Props.user.id) > 2.0"
        );
        assert_eq!(
            w(
                WhereOp::Less,
                Some(Literal::DateTime("2024-01-01T00:00:00Z".into()))
            ),
            "| where todatetime(Props.user.id) < datetime(2024-01-01T00:00:00Z)"
        );
        assert_eq!(
            w(WhereOp::Less, Some(Literal::DateTime("x)".into()))),
            "| where todatetime(Props.user.id) < todatetime('x)')"
        );
        assert_eq!(w(WhereOp::IsNull, None), "| where isnull(Props.user.id)");
        assert_eq!(
            w(WhereOp::IsNotEmpty, None),
            "| where isnotempty(Props.user.id)"
        );
        assert_eq!(
            generate(
                "Props",
                &segs,
                &PathAction::Where {
                    op: WhereOp::Equal,
                    value: None,
                    cast: None
                }
            ),
            Err(PathError::MissingValue)
        );
        assert_eq!(Literal::Real(f64::NAN).to_kql(), "real(nan)");
        assert_eq!(Literal::Bool(true).to_kql(), "true");
    }

    #[test]
    fn expand_unpack_and_keys() {
        let segs = parse_viewer_path("$.items").unwrap();
        assert_eq!(
            generate(
                "D",
                &segs,
                &PathAction::MvExpand {
                    alias: None,
                    cast: Some(Cast::ToString)
                }
            )
            .unwrap(),
            "| mv-expand items = D.items to typeof(string)"
        );
        assert_eq!(
            generate("D", &[], &PathAction::BagUnpack { prefix: None }).unwrap(),
            "| evaluate bag_unpack(D)"
        );
        assert_eq!(
            generate(
                "D",
                &segs,
                &PathAction::BagUnpack {
                    prefix: Some("p_".into())
                }
            )
            .unwrap(),
            "| extend items = D.items\n| evaluate bag_unpack(items, 'p_')"
        );
        assert_eq!(
            generate("D", &segs, &PathAction::BagKeys { alias: None }).unwrap(),
            "| extend items_keys = bag_keys(D.items)"
        );
    }

    #[test]
    fn all_elements_expand_first() {
        let segs = parse_viewer_path("$.items[*].tags[*].name").unwrap();
        assert_eq!(
            to_kql_access("D", &segs),
            Err(PathError::AllElementsNeedsExpand)
        );
        let s = generate(
            "D",
            &segs,
            &PathAction::Extend {
                alias: None,
                cast: Some(Cast::ToString),
            },
        )
        .unwrap();
        assert_eq!(
            s,
            "| mv-expand items_item = D.items\n| mv-expand items_tags_item = items_item.tags\n| extend items_tags_name = tostring(items_tags_item.name)"
        );
        let s = generate(
            "D",
            &[Segment::AllElements],
            &PathAction::BagUnpack { prefix: None },
        )
        .unwrap();
        assert_eq!(s, "| mv-expand item = D\n| evaluate bag_unpack(item)");
        assert_eq!(
            generate("", &[], &PathAction::BagKeys { alias: None }),
            Err(PathError::EmptyColumn)
        );
    }

    #[test]
    fn string_literals_escape_every_line_and_control_character() {
        assert_eq!(
            string_literal("a\u{2028}b\u{2029}c\u{85}d\0e\u{1b}"),
            "'a\\u2028b\\u2029c\\u0085d\\u0000e\\u001b'"
        );
        assert_eq!(
            string_literal("it's \\ ok\n\r\t"),
            "'it\\'s \\\\ ok\\n\\r\\t'"
        );
        // Whatever the value, the literal is one line and one token.
        for value in [
            "x\u{2028}| take 1",
            "'; .drop table T //",
            "a\nb",
            "\u{b}\u{c}",
        ] {
            let literal = string_literal(value);
            assert!(!literal.contains(['\n', '\r', '\u{2028}', '\u{2029}', '\u{85}']));
            let tokens = super::super::lexer::lex(&literal);
            assert_eq!(tokens.len(), 1, "{literal}");
            assert_eq!(tokens[0].kind, super::super::lexer::TokenKind::String);
        }
        assert_eq!(quote_identifier("a\u{2028}b"), "['a\\u2028b']");
    }

    #[test]
    fn operator_words_are_quoted_as_names() {
        for word in [
            "filter",
            "lookup",
            "partition",
            "facet",
            "reduce",
            "getschema",
            "scan",
            "Filter",
            // Refused by the service although no operator has these names.
            "title",
            "card",
            "flags",
            "views",
            "viewers",
            "others",
            "simple",
            "verbose",
            "shards",
            "accumulate",
            "has_any",
        ] {
            assert_eq!(
                quote_identifier(word),
                format!("['{word}']"),
                "{word} must not be emitted bare"
            );
        }
        assert_eq!(quote_identifier("Filtered"), "Filtered");
    }

    #[test]
    fn the_smallest_long_is_written_in_a_form_the_service_reads() {
        assert_eq!(
            Literal::Long(i64::MIN).to_kql(),
            "long(-9223372036854775808)"
        );
        assert_eq!(Literal::Long(i64::MIN + 1).to_kql(), "-9223372036854775807");
    }

    #[test]
    fn a_blank_datetime_is_not_written_as_a_datetime_literal() {
        assert_eq!(
            Literal::DateTime("   ".into()).to_kql(),
            "todatetime('   ')"
        );
        assert_eq!(Literal::DateTime(String::new()).to_kql(), "todatetime('')");
        assert_eq!(
            Literal::DateTime("2026-01-01".into()).to_kql(),
            "datetime(2026-01-01)"
        );
    }
}
