//! Expression translation: SQL scalar and aggregate expressions to KQL
//! text, collecting caveats on the way.

use super::ast::*;
use super::types::{Caveat, CaveatKind, Span, UnsupportedKind};
use crate::kql::json_path::{quote_identifier, string_literal};

pub(super) fn strip_parens(e: &Expr) -> &Expr {
    let mut e = e;
    while let ExprKind::Paren(inner) = &e.kind {
        e = inner;
    }
    e
}

pub(super) fn is_aggregate_name(name: &str) -> bool {
    matches!(name, "COUNT" | "COUNT_BIG" | "SUM" | "AVG" | "MIN" | "MAX")
}

pub(super) fn contains_aggregate(e: &Expr) -> bool {
    let mut found = false;
    visit(e, &mut |x| {
        if let ExprKind::Func { name, .. } = &x.kind {
            found |= is_aggregate_name(name);
        }
    });
    found
}

pub(super) fn visit(e: &Expr, f: &mut dyn FnMut(&Expr)) {
    f(e);
    match &e.kind {
        ExprKind::Column { .. } | ExprKind::Number(_) | ExprKind::Str(_) | ExprKind::Null => {}
        ExprKind::Neg(x) | ExprKind::Not(x) | ExprKind::Paren(x) => visit(x, f),
        ExprKind::IsNull { e, .. } | ExprKind::Cast { e, .. } => visit(e, f),
        ExprKind::And(v) | ExprKind::Or(v) => v.iter().for_each(|a| visit(a, f)),
        ExprKind::Bin(_, a, b) | ExprKind::Cmp(_, a, b) => {
            visit(a, f);
            visit(b, f);
        }
        ExprKind::Like { e, pat, .. } => {
            visit(e, f);
            visit(pat, f);
        }
        ExprKind::Func { args, .. } => args.iter().for_each(|a| visit(a, f)),
        ExprKind::Case {
            operand,
            whens,
            els,
        } => {
            if let Some(o) = operand {
                visit(o, f);
            }
            for (c, v) in whens {
                visit(c, f);
                visit(v, f);
            }
            if let Some(x) = els {
                visit(x, f);
            }
        }
        ExprKind::In { e, list, .. } => {
            visit(e, f);
            list.iter().for_each(|a| visit(a, f));
        }
        ExprKind::Between { e, lo, hi, .. } => {
            visit(e, f);
            visit(lo, f);
            visit(hi, f);
        }
    }
}

const STRING_FUNCS: &[&str] = &["UPPER", "LOWER", "SUBSTRING", "CONCAT", "LEFT", "REPLACE"];

fn is_stringy(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Str(_) => true,
        ExprKind::Paren(x) => is_stringy(x),
        ExprKind::Func { name, .. } => STRING_FUNCS.contains(&name.as_str()),
        ExprKind::Cast { ty, .. } => matches!(cast_function(ty), Some(("tostring", _))),
        ExprKind::Bin(BinOp::Add, a, b) => is_stringy(a) || is_stringy(b),
        ExprKind::Case { whens, els, .. } => {
            whens.iter().any(|(_, v)| is_stringy(v)) || els.as_deref().is_some_and(is_stringy)
        }
        _ => false,
    }
}

pub(super) fn is_column(e: &Expr) -> bool {
    matches!(strip_parens(e).kind, ExprKind::Column { .. })
}

/// `e` is a date-shaped string literal and `other` is not visibly a string.
fn is_date_literal_against(e: &Expr, other: &Expr) -> bool {
    matches!(&strip_parens(e).kind, ExprKind::Str(s) if is_date_like(s)) && !is_stringy(other)
}

fn is_date_like(s: &str) -> bool {
    let b = s.as_bytes();
    let digits =
        |r: std::ops::Range<usize>| b.get(r).is_some_and(|x| x.iter().all(u8::is_ascii_digit));
    if b.len() < 10
        || !digits(0..4)
        || b[4] != b'-'
        || !digits(5..7)
        || b[7] != b'-'
        || !digits(8..10)
    {
        return false;
    }
    let rest = &s[10..];
    rest.is_empty()
        || ((rest.starts_with('T') || rest.starts_with(' '))
            && rest.len() >= 6
            && rest[1..]
                .chars()
                .all(|c| c.is_ascii_digit() || matches!(c, ':' | '.' | 'Z')))
}

/// `2026-12-25` for the date literal `20261225`.
fn compact_date(s: &str) -> Option<String> {
    let number = |r: std::ops::Range<usize>| s.get(r).and_then(|t| t.parse::<u32>().ok());
    let valid = s.len() == 8
        && s.bytes().all(|b| b.is_ascii_digit())
        && number(0..4).is_some_and(|year| year >= 1753)
        && number(4..6).is_some_and(|month| (1..=12).contains(&month))
        && number(6..8).is_some_and(|day| (1..=31).contains(&day));
    valid.then(|| format!("{}-{}-{}", &s[..4], &s[4..6], &s[6..]))
}

/// `e` is written like `20261225` and `other` is not visibly a string. Only
/// for an order: with `=` it is as likely a code.
fn compact_date_against(e: &Expr, other: &Expr) -> Option<String> {
    match &strip_parens(e).kind {
        ExprKind::Str(s) if !is_stringy(other) => compact_date(s),
        _ => None,
    }
}

fn is_date_order(e: &Expr, other: &Expr) -> bool {
    is_date_literal_against(e, other) || compact_date_against(e, other).is_some()
}

/// A SQL number as KQL reads it, which wants digits on both sides of the dot.
fn number_text(n: &str) -> String {
    if n.starts_with('.') {
        format!("0{n}")
    } else {
        n.to_string()
    }
}

/// A number written out, with its sign.
fn number_literal(e: &Expr) -> Option<String> {
    match &strip_parens(e).kind {
        ExprKind::Number(n) => Some(number_text(n)),
        ExprKind::Neg(x) => match &strip_parens(x).kind {
            ExprKind::Number(n) => Some(format!("-{}", number_text(n))),
            _ => None,
        },
        _ => None,
    }
}

fn is_real(number: &str) -> bool {
    number.contains(['.', 'e', 'E'])
}

/// The type of `e` is not on view: a column, or something made of one.
fn is_untyped(e: &Expr) -> bool {
    number_literal(e).is_none()
        && !matches!(strip_parens(e).kind, ExprKind::Null | ExprKind::Str(_))
}

/// KQL conversion for a SQL type: (function, wrap in startofday).
fn cast_function(ty: &str) -> Option<(&'static str, bool)> {
    Some(match ty {
        "varchar" | "nvarchar" | "char" | "nchar" | "text" | "ntext" | "sysname" => {
            ("tostring", false)
        }
        "int" | "smallint" | "tinyint" => ("toint", false),
        "bigint" => ("tolong", false),
        "float" | "real" => ("toreal", false),
        "decimal" | "numeric" | "money" | "smallmoney" => ("todecimal", false),
        "datetime" | "datetime2" | "smalldatetime" | "datetimeoffset" => ("todatetime", false),
        "date" => ("todatetime", true),
        "bit" => ("tobool", false),
        "uniqueidentifier" => ("toguid", false),
        _ => return None,
    })
}

fn date_part(part: &str) -> Option<&'static str> {
    Some(match part.to_ascii_lowercase().as_str() {
        "year" | "yy" | "yyyy" => "year",
        "quarter" | "qq" | "q" => "quarter",
        "month" | "mm" | "m" => "month",
        "week" | "wk" | "ww" => "week",
        "day" | "dd" | "d" => "day",
        "hour" | "hh" => "hour",
        "minute" | "mi" | "n" => "minute",
        "second" | "ss" | "s" => "second",
        "millisecond" | "ms" => "millisecond",
        "microsecond" | "mcs" => "microsecond",
        "nanosecond" | "ns" => "nanosecond",
        _ => return None,
    })
}

pub(super) type TResult<T> = Result<T, PErr>;

pub(super) struct TableInfo {
    pub(super) name: String,
    pub(super) alias: Option<String>,
    /// Right-side join columns renamed to `{alias}_{col}`: (original, new).
    pub(super) renames: Vec<(String, String)>,
}

pub(super) struct OutItem {
    pub(super) name: String,
    pub(super) text: String,
}

pub(super) struct Tx {
    pub(super) tables: Vec<TableInfo>,
    pub(super) caveats: Vec<Caveat>,
    /// Aggregates: (KQL text, output name).
    pub(super) aggs: Vec<(String, String)>,
    /// Group keys: (row KQL text, output name).
    pub(super) groups: Vec<(String, String)>,
    pub(super) used: Vec<String>,
}

pub(super) fn unsupported<T>(kind: UnsupportedKind, span: Span) -> TResult<T> {
    Err((kind, span))
}

impl Tx {
    pub(super) fn for_query(q: &Query) -> Self {
        let table = |t: &TableRef| TableInfo {
            name: t.name.clone(),
            alias: t.alias.clone(),
            renames: Vec::new(),
        };
        Tx {
            tables: std::iter::once(&q.from)
                .chain(q.joins.iter().map(|j| &j.table))
                .map(table)
                .collect(),
            caveats: Vec::new(),
            aggs: Vec::new(),
            groups: Vec::new(),
            used: Vec::new(),
        }
    }

    pub(super) fn caveat(&mut self, kind: CaveatKind, span: Span) {
        self.caveats.push(Caveat {
            kind,
            severity: kind.severity(),
            sql_range: span,
        });
    }

    pub(super) fn resolve(&self, qual: &str) -> Option<usize> {
        self.tables
            .iter()
            .position(|t| {
                t.alias
                    .as_deref()
                    .is_some_and(|a| a.eq_ignore_ascii_case(qual))
            })
            .or_else(|| {
                self.tables
                    .iter()
                    .position(|t| t.name.eq_ignore_ascii_case(qual))
            })
    }

    /// The KQL column name (unquoted) for a SQL column reference.
    pub(super) fn column_name(
        &self,
        qual: Option<&str>,
        name: &str,
        span: Span,
    ) -> TResult<String> {
        let Some(q) = qual else {
            return Ok(name.to_string());
        };
        let Some(idx) = self.resolve(q) else {
            return unsupported(UnsupportedKind::UnknownTable, span);
        };
        Ok(self.tables[idx]
            .renames
            .iter()
            .find(|(o, _)| o.eq_ignore_ascii_case(name))
            .map_or_else(|| name.to_string(), |(_, n)| n.clone()))
    }

    pub(super) fn unique_name(&mut self, base: &str) -> String {
        let mut name = base.to_string();
        let mut n = 1;
        while self.used.iter().any(|u| u.eq_ignore_ascii_case(&name)) {
            name = format!("{base}{n}");
            n += 1;
        }
        self.used.push(name.clone());
        name
    }

    fn typed_null(&mut self, siblings: &[&Expr], span: Span) -> String {
        if siblings.iter().any(|s| is_stringy(s)) {
            self.caveat(CaveatKind::NullVsEmptyString, span);
            return "''".into();
        }
        // `dynamic(null)` takes the type of the values beside it.
        let untyped = siblings.iter().any(|s| is_untyped(s));
        let real = siblings
            .iter()
            .filter_map(|s| number_literal(s))
            .map(|n| is_real(&n))
            .reduce(|a, b| a || b);
        match real {
            Some(true) if !untyped => "real(null)".into(),
            Some(false) if !untyped => "long(null)".into(),
            _ => {
                self.caveat(CaveatKind::TypedNull, span);
                "dynamic(null)".into()
            }
        }
    }

    /// A value position where `NULL` and numbers take their type from
    /// `siblings`: the service refuses a `case`, `iff` or `coalesce` of a long
    /// and a real. A dynamic number becomes what the values beside it are.
    pub(super) fn value(&mut self, e: &Expr, siblings: &[&Expr], post: bool) -> TResult<String> {
        if matches!(strip_parens(e).kind, ExprKind::Null) {
            Ok(self.typed_null(siblings, e.span))
        } else if let Some(n) = number_literal(e)
            && !siblings.iter().any(|s| is_stringy(s))
        {
            let beside_real = siblings
                .iter()
                .filter_map(|s| number_literal(s))
                .any(|s| is_real(&s));
            Ok(if siblings.iter().any(|s| is_untyped(s)) {
                format!("dynamic({n})")
            } else if beside_real && !is_real(&n) {
                format!("{n}.0")
            } else {
                n
            })
        } else {
            self.expr(e, post)
        }
    }

    /// The (quoted) summarize column an aggregate call reads from.
    pub(super) fn agg(&mut self, e: &Expr) -> TResult<String> {
        Ok(quote_identifier(&self.agg_name(e)?).into_owned())
    }

    /// Register an aggregate call and return its summarize column name.
    pub(super) fn agg_name(&mut self, e: &Expr) -> TResult<String> {
        let ExprKind::Func {
            name,
            args,
            distinct,
            star,
        } = &e.kind
        else {
            return unsupported(UnsupportedKind::Syntax, e.span);
        };
        if args.iter().any(contains_aggregate) {
            return unsupported(UnsupportedKind::Syntax, e.span);
        }
        let col = match args.first().map(|a| &strip_parens(a).kind) {
            Some(ExprKind::Column { name, .. }) => alias_part(name),
            _ => String::new(),
        };
        let (text, base) = match (name.as_str(), *star, *distinct, args.len()) {
            ("COUNT" | "COUNT_BIG", true, _, _) => ("count()".to_string(), "count_".to_string()),
            ("COUNT" | "COUNT_BIG", false, true, 1) => {
                self.caveat(CaveatKind::CountDistinctExact, e.span);
                (
                    format!("count_distinct({})", self.expr(&args[0], false)?),
                    format!("count_distinct_{col}"),
                )
            }
            ("COUNT" | "COUNT_BIG", false, false, 1) => {
                // `isnotnull` is always true on a KQL string column, which
                // would turn COUNT(col) into COUNT(*); `isnotempty` skips
                // nulls of every type (and empty strings, KQL's string null).
                self.caveat(CaveatKind::NullVsEmptyString, e.span);
                (
                    format!("countif(isnotempty({}))", self.expr(&args[0], false)?),
                    format!("count_{col}"),
                )
            }
            ("SUM" | "AVG" | "MIN" | "MAX", false, false, 1) => {
                let f = name.to_ascii_lowercase();
                if f == "avg" {
                    self.caveat(CaveatKind::AvgReturnsReal, e.span);
                }
                (
                    format!("{f}({})", self.expr(&args[0], false)?),
                    format!("{f}_{col}"),
                )
            }
            _ => return unsupported(UnsupportedKind::Function, e.span),
        };
        if let Some((_, n)) = self.aggs.iter().find(|(t, _)| *t == text) {
            return Ok(n.clone());
        }
        let name = self.unique_name(&base);
        self.aggs.push((text, name.clone()));
        Ok(name)
    }

    /// One side of a comparison. A date-shaped string literal compared
    /// with something that is not visibly a string becomes `datetime(…)`:
    /// left as a string it would be a type error (or never match) against a
    /// datetime column, for `=`/`IN` as much as for `<`/`>`.
    fn cmp_operand(&mut self, e: &Expr, other: &Expr, post: bool) -> TResult<String> {
        if is_date_literal_against(e, other) {
            let ExprKind::Str(s) = &strip_parens(e).kind else {
                return self.expr(e, post);
            };
            self.caveat(CaveatKind::DateLiteral, e.span);
            return Ok(format!("datetime({s})"));
        }
        self.expr(e, post)
    }

    pub(super) fn cmp(
        &mut self,
        op: CmpOp,
        l: &Expr,
        r: &Expr,
        span: Span,
        post: bool,
    ) -> TResult<String> {
        for side in [l, r] {
            if matches!(strip_parens(side).kind, ExprKind::Null) {
                return unsupported(UnsupportedKind::NullComparison, span);
            }
        }
        let ordering = !matches!(op, CmpOp::Eq | CmpOp::Ne);
        let (a, b, dated) = if ordering {
            (
                self.order_operand(l, r, post)?,
                self.order_operand(r, l, post)?,
                is_date_order(l, r) || is_date_order(r, l),
            )
        } else {
            (
                self.cmp_operand(l, r, post)?,
                self.cmp_operand(r, l, post)?,
                is_date_literal_against(l, r) || is_date_literal_against(r, l),
            )
        };
        let stringy = !dated && (is_stringy(l) || is_stringy(r));
        let kop = match op {
            CmpOp::Eq if stringy => "=~",
            CmpOp::Ne if stringy => "!~",
            CmpOp::Eq => "==",
            CmpOp::Ne => "!=",
            CmpOp::Lt => "<",
            CmpOp::Le => "<=",
            CmpOp::Gt => ">",
            CmpOp::Ge => ">=",
        };
        if stringy && !ordering {
            self.caveat(CaveatKind::CaseInsensitiveComparison, span);
        }
        if stringy && ordering {
            self.caveat(CaveatKind::StringOrderingCaseSensitive, span);
        }
        if !stringy && !ordering && is_column(l) && is_column(r) {
            self.caveat(CaveatKind::CaseSensitiveColumnMatch, span);
        }
        if op == CmpOp::Ne {
            self.caveat(CaveatKind::ThreeValuedLogic, span);
        }
        if stringy && ordering {
            // The service orders strings with `strcmp` only.
            return Ok(format!("strcmp({a}, {b}) {kop} 0"));
        }
        Ok(format!("{a} {kop} {b}"))
    }

    /// One side of `<`, `>` or `BETWEEN`: [`Self::cmp_operand`], and
    /// `20261225` is a date too.
    fn order_operand(&mut self, e: &Expr, other: &Expr, post: bool) -> TResult<String> {
        if let Some(date) = compact_date_against(e, other) {
            self.caveat(CaveatKind::DateLiteral, e.span);
            return Ok(format!("datetime({date})"));
        }
        self.cmp_operand(e, other, post)
    }

    /// An argument that has to be a datetime. SQL reads a string as one, and
    /// a number as days since 1900.
    fn date_argument(&mut self, e: &Expr, post: bool) -> TResult<String> {
        const DAY_ZERO: &str = "datetime(1900-01-01)";
        if let ExprKind::Str(s) = &strip_parens(e).kind {
            self.caveat(CaveatKind::DateLiteral, e.span);
            return Ok(if is_date_like(s) {
                format!("datetime({s})")
            } else if let Some(date) = compact_date(s) {
                format!("datetime({date})")
            } else {
                format!("todatetime({})", string_literal(s))
            });
        }
        match number_literal(e) {
            Some(n) if n == "0" => Ok(DAY_ZERO.into()),
            Some(n) if !is_real(&n) => Ok(format!("datetime_add('day', {n}, {DAY_ZERO})")),
            _ => self.expr(e, post),
        }
    }

    fn like(&mut self, e: &Expr, pat: &Expr, neg: bool, span: Span, post: bool) -> TResult<String> {
        let ExprKind::Str(p) = &strip_parens(pat).kind else {
            return unsupported(UnsupportedKind::LikePattern, pat.span);
        };
        let x = self.expr(e, post)?;
        if neg {
            self.caveat(CaveatKind::ThreeValuedLogic, span);
        }
        if !p.is_empty() && p.chars().all(|c| c == '%') {
            self.caveat(CaveatKind::NullVsEmptyString, span);
            return Ok(format!(
                "{}({x})",
                if neg { "isempty" } else { "isnotempty" }
            ));
        }
        let lead = p.starts_with('%');
        let trail = p.len() > 1 && p.ends_with('%');
        let core = &p[usize::from(lead)..p.len() - usize::from(trail)];
        let simple = !core.contains(['%', '_', '[']);
        if simple {
            self.caveat(CaveatKind::CaseInsensitiveComparison, span);
            let op = match (lead, trail) {
                (false, false) => "=~",
                (false, true) => "startswith",
                (true, false) => "endswith",
                (true, true) => "contains",
            };
            let op = if neg {
                if op == "=~" {
                    "!~".to_string()
                } else {
                    format!("!{op}")
                }
            } else {
                op.to_string()
            };
            return Ok(format!("{x} {op} {}", string_literal(core)));
        }
        self.caveat(CaveatKind::LikeAsRegex, span);
        let mut re = String::from("(?is)^");
        let chars: Vec<char> = p.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            match chars[i] {
                '%' => re.push_str(".*"),
                '_' => re.push('.'),
                '[' => {
                    if let Some(close) = chars[i + 1..]
                        .iter()
                        .position(|&c| c == ']')
                        .map(|o| i + 1 + o)
                        && close > i + 1
                    {
                        re.push('[');
                        for &c in &chars[i + 1..close] {
                            if c == '\\' || c == '[' {
                                re.push('\\');
                            }
                            re.push(c);
                        }
                        re.push(']');
                        i = close + 1;
                        continue;
                    }
                    re.push_str("\\[");
                }
                c => {
                    if "\\.+*?()|{}^$[]".contains(c) {
                        re.push('\\');
                    }
                    re.push(c);
                }
            }
            i += 1;
        }
        re.push('$');
        let m = format!("{x} matches regex {}", string_literal(&re));
        Ok(if neg { format!("not({m})") } else { m })
    }

    fn func(&mut self, e: &Expr, post: bool) -> TResult<String> {
        let ExprKind::Func {
            name,
            args,
            distinct,
            star,
        } = &e.kind
        else {
            return unsupported(UnsupportedKind::Syntax, e.span);
        };
        if *distinct || *star {
            return unsupported(UnsupportedKind::Function, e.span);
        }
        let argc = args.len();
        let bad = || unsupported(UnsupportedKind::Function, e.span);
        let simple = |kql: &str, n: usize| (argc == n).then(|| kql.to_string());
        let mapped = match name.as_str() {
            "UPPER" => simple("toupper", 1),
            "LOWER" => simple("tolower", 1),
            "ABS" => simple("abs", 1),
            "CEILING" => simple("ceiling", 1),
            "ROUND" if argc == 1 || argc == 2 => Some("round".to_string()),
            "REPLACE" => simple("replace_string", 3),
            "IIF" if argc == 3 => {
                let (yes, no) = (&args[1], &args[2]);
                let test = self.expr(&args[0], post)?;
                let a = self.value(yes, &[no], post)?;
                let b = self.value(no, &[yes], post)?;
                return Ok(format!("iff({test}, {a}, {b})"));
            }
            "CONCAT" if argc >= 2 => Some("strcat".to_string()),
            "YEAR" => simple("getyear", 1),
            "MONTH" => simple("getmonth", 1),
            "DAY" => simple("dayofmonth", 1),
            "LEN" if argc == 1 => {
                self.caveat(CaveatKind::LenTrailingSpaces, e.span);
                Some("strlen".to_string())
            }
            "ISNULL" | "COALESCE" if argc >= 2 && (name.as_str() == "COALESCE" || argc == 2) => {
                self.caveat(CaveatKind::CoalesceSkipsEmptyStrings, e.span);
                let mut parts = Vec::with_capacity(argc);
                for (i, a) in args.iter().enumerate() {
                    let sib: Vec<&Expr> = args
                        .iter()
                        .enumerate()
                        .filter(|(j, _)| *j != i)
                        .map(|(_, x)| x)
                        .collect();
                    parts.push(self.value(a, &sib, post)?);
                }
                return Ok(format!("coalesce({})", parts.join(", ")));
            }
            "GETDATE" | "SYSDATETIME" | "SYSDATETIMEOFFSET" if argc == 0 => {
                self.caveat(CaveatKind::LocalTimeIsUtc, e.span);
                return Ok("now()".into());
            }
            "GETUTCDATE" | "SYSUTCDATETIME" if argc == 0 => return Ok("now()".into()),
            "FLOOR" if argc == 1 => return Ok(format!("floor({}, 1)", self.expr(&args[0], post)?)),
            "LEFT" if argc == 2 => {
                let s = self.expr(&args[0], post)?;
                let n = self.expr(&args[1], post)?;
                return Ok(format!("substring({s}, 0, {n})"));
            }
            "SUBSTRING" if argc == 3 => {
                // T-SQL counts from 1 and a start below 1 eats into the
                // length: SUBSTRING(s, 0, 3) is the first two characters.
                let s = self.expr(&args[0], post)?;
                let literal = |e: &Expr| match &strip_parens(e).kind {
                    ExprKind::Number(n) => n.parse::<i64>().ok(),
                    ExprKind::Neg(x) => match &strip_parens(x).kind {
                        ExprKind::Number(n) => n.parse::<i64>().ok().map(|v| -v),
                        _ => None,
                    },
                    _ => None,
                };
                let len = self.expr(&args[2], post)?;
                return Ok(match (literal(&args[1]), literal(&args[2])) {
                    (Some(start), _) if start >= 1 => {
                        format!("substring({s}, {}, {len})", start - 1)
                    }
                    (Some(start), Some(n)) => {
                        format!("substring({s}, 0, {})", (n + start - 1).max(0))
                    }
                    (Some(start), None) => {
                        format!("substring({s}, 0, max_of(({len}) - {}, 0))", 1 - start)
                    }
                    (None, _) => {
                        let start = self.expr(&args[1], post)?;
                        format!(
                            "substring({s}, max_of(({start}) - 1, 0), max_of(({len}) + min_of(({start}) - 1, 0), 0))"
                        )
                    }
                });
            }
            "DATEADD" | "DATEDIFF" if argc == 3 => {
                let part = match &strip_parens(&args[0]).kind {
                    ExprKind::Column { qual: None, name } => date_part(name),
                    ExprKind::Str(s) => date_part(s),
                    _ => None,
                };
                let Some(part) = part else {
                    return unsupported(UnsupportedKind::Function, args[0].span);
                };
                let b = self.date_argument(&args[2], post)?;
                return Ok(if name.as_str() == "DATEADD" {
                    let count = self.expr(&args[1], post)?;
                    format!("datetime_add('{part}', {count}, {b})")
                } else {
                    let a = self.date_argument(&args[1], post)?;
                    format!("datetime_diff('{part}', {b}, {a})")
                });
            }
            _ => None,
        };
        let Some(kql) = mapped else {
            return bad();
        };
        let mut parts = Vec::with_capacity(argc);
        for a in args {
            parts.push(self.expr(a, post)?);
        }
        Ok(format!("{kql}({})", parts.join(", ")))
    }

    fn concat_operands<'e>(e: &'e Expr, out: &mut Vec<&'e Expr>) {
        match &e.kind {
            ExprKind::Bin(BinOp::Add, a, b) => {
                Self::concat_operands(a, out);
                Self::concat_operands(b, out);
            }
            _ => out.push(e),
        }
    }

    fn group_lookup(&self, row_text: &str) -> Option<String> {
        self.groups
            .iter()
            .find(|(t, _)| t == row_text)
            .map(|(_, n)| quote_identifier(n).into_owned())
    }

    /// Translate an expression. `post` = after `summarize`: aggregates and
    /// group keys become their output columns and other columns are errors.
    pub(super) fn expr(&mut self, e: &Expr, post: bool) -> TResult<String> {
        if post {
            if let ExprKind::Func { name, .. } = &e.kind
                && is_aggregate_name(name)
            {
                return self.agg(e);
            }
            if !contains_aggregate(e) {
                let saved = self.caveats.len();
                let probe = self.expr(e, false);
                if let Some(n) = probe.as_ref().ok().and_then(|t| self.group_lookup(t)) {
                    return Ok(n);
                }
                self.caveats.truncate(saved);
                if matches!(e.kind, ExprKind::Column { .. }) {
                    return unsupported(UnsupportedKind::NonGroupedColumn, e.span);
                }
            }
        }
        Ok(match &e.kind {
            ExprKind::Column { qual, name } => {
                quote_identifier(&self.column_name(qual.as_deref(), name, e.span)?).into_owned()
            }
            ExprKind::Number(n) => number_text(n),
            ExprKind::Str(s) => string_literal(s),
            ExprKind::Null => self.typed_null(&[], e.span),
            ExprKind::Neg(x) => {
                let inner = self.expr(x, post)?;
                if inner.starts_with('-') {
                    format!("-({inner})")
                } else {
                    format!("-{inner}")
                }
            }
            ExprKind::Not(x) => {
                self.caveat(CaveatKind::ThreeValuedLogic, e.span);
                format!("not({})", self.expr(strip_parens(x), post)?)
            }
            ExprKind::Paren(x) => format!("({})", self.expr(x, post)?),
            ExprKind::Bin(BinOp::Add, ..) if is_stringy(e) => {
                let mut ops = Vec::new();
                Self::concat_operands(e, &mut ops);
                let mut parts = Vec::with_capacity(ops.len());
                for o in ops {
                    parts.push(self.expr(o, post)?);
                }
                format!("strcat({})", parts.join(", "))
            }
            ExprKind::Bin(op, a, b) => {
                let sym = match op {
                    BinOp::Add => "+",
                    BinOp::Sub => "-",
                    BinOp::Mul => "*",
                    BinOp::Div => "/",
                    BinOp::Mod => "%",
                };
                format!("{} {sym} {}", self.expr(a, post)?, self.expr(b, post)?)
            }
            ExprKind::Cmp(op, a, b) => self.cmp(*op, a, b, e.span, post)?,
            ExprKind::And(v) | ExprKind::Or(v) => {
                let sep = if matches!(e.kind, ExprKind::And(_)) {
                    " and "
                } else {
                    " or "
                };
                let mut parts = Vec::with_capacity(v.len());
                for x in v {
                    parts.push(self.expr(x, post)?);
                }
                parts.join(sep)
            }
            ExprKind::Func { name, .. } if is_aggregate_name(name) => {
                return unsupported(UnsupportedKind::Syntax, e.span);
            }
            ExprKind::Func { .. } => self.func(e, post)?,
            ExprKind::Case {
                operand,
                whens,
                els,
            } => {
                let results: Vec<&Expr> =
                    whens.iter().map(|(_, v)| v).chain(els.as_deref()).collect();
                let mut parts = Vec::new();
                for (c, v) in whens {
                    let cond = match operand {
                        Some(o) => self.cmp(CmpOp::Eq, o, c, c.span, post)?,
                        None => self.expr(c, post)?,
                    };
                    parts.push(cond);
                    parts.push(self.value(v, &results, post)?);
                }
                match els {
                    Some(x) => parts.push(self.value(x, &results, post)?),
                    None => parts.push(self.typed_null(&results, e.span)),
                }
                format!("case({})", parts.join(", "))
            }
            ExprKind::In { e: x, list, neg } => {
                if list
                    .iter()
                    .any(|v| matches!(strip_parens(v).kind, ExprKind::Null))
                {
                    return unsupported(UnsupportedKind::NullComparison, e.span);
                }
                // A list of nothing but date-shaped literals against a
                // non-string is a datetime list, as with `=`.
                let dated = !list.is_empty() && list.iter().all(|v| is_date_literal_against(v, x));
                let stringy = !dated && (is_stringy(x) || list.iter().any(is_stringy));
                let lhs = self.expr(x, post)?;
                let mut vals = Vec::with_capacity(list.len());
                for v in list {
                    vals.push(if dated {
                        self.cmp_operand(v, x, post)?
                    } else {
                        self.expr(v, post)?
                    });
                }
                if stringy {
                    self.caveat(CaveatKind::CaseInsensitiveComparison, e.span);
                } else if !dated && list.iter().any(is_column) {
                    self.caveat(CaveatKind::CaseSensitiveColumnMatch, e.span);
                }
                if *neg {
                    self.caveat(CaveatKind::ThreeValuedLogic, e.span);
                }
                let op = match (*neg, stringy) {
                    (false, false) => "in",
                    (false, true) => "in~",
                    (true, false) => "!in",
                    (true, true) => "!in~",
                };
                format!("{lhs} {op} ({})", vals.join(", "))
            }
            ExprKind::Between { e: x, lo, hi, neg } => {
                for b in [lo, hi] {
                    if matches!(strip_parens(b).kind, ExprKind::Null) {
                        return unsupported(UnsupportedKind::NullComparison, e.span);
                    }
                }
                if *neg {
                    self.caveat(CaveatKind::ThreeValuedLogic, e.span);
                }
                let v = self.expr(x, post)?;
                let a = self.order_operand(lo, x, post)?;
                let b = self.order_operand(hi, x, post)?;
                let is_date = |b: &Expr| is_date_order(b, x);
                let string_bounds = (is_stringy(lo) && !is_date(lo))
                    || (is_stringy(hi) && !is_date(hi))
                    || is_stringy(x);
                if string_bounds {
                    self.caveat(CaveatKind::StringOrderingCaseSensitive, e.span);
                    let range = format!("strcmp({v}, {a}) >= 0 and strcmp({v}, {b}) <= 0");
                    if *neg {
                        format!("not({range})")
                    } else {
                        format!("({range})")
                    }
                } else {
                    format!("{v} {}between ({a} .. {b})", if *neg { "!" } else { "" })
                }
            }
            ExprKind::Like { e: x, pat, neg } => self.like(x, pat, *neg, e.span, post)?,
            ExprKind::IsNull { e: x, neg } => {
                // `isnull` is always false on a KQL string column (strings
                // are empty, never null); `isempty` is true for a null of
                // any type and for the empty string.
                self.caveat(CaveatKind::NullVsEmptyString, e.span);
                format!(
                    "{}({})",
                    if *neg { "isnotempty" } else { "isempty" },
                    self.expr(x, post)?
                )
            }
            ExprKind::Cast {
                e: x,
                ty,
                ty_span,
                ty_args,
                style,
            } => {
                let Some((f, day)) = cast_function(ty) else {
                    return unsupported(UnsupportedKind::DataType, *ty_span);
                };
                if let Some(s) = style {
                    self.caveat(CaveatKind::ConvertStyleIgnored, *s);
                }
                if ty == "datetimeoffset" {
                    self.caveat(CaveatKind::TimeZoneOffsetDropped, *ty_span);
                }
                let inner = format!("{f}({})", self.expr(x, post)?);
                // SQL truncates to a declared string length and rounds to a
                // declared scale; the bare KQL conversion does neither.
                match (f, ty_args.as_slice()) {
                    ("tostring", [Some(n)]) => format!("substring({inner}, 0, {n})"),
                    ("todecimal", [_]) => format!("round({inner}, 0)"),
                    ("todecimal", [_, Some(scale)]) => format!("round({inner}, {scale})"),
                    _ if day => format!("startofday({inner})"),
                    _ => inner,
                }
            }
        })
    }
}

/// Lower-ASCII word fragment for generated names.
pub(super) fn alias_part(name: &str) -> String {
    let mut s: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    if s.is_empty() {
        s.push('_');
    }
    s
}
