//! What a Kusto request carries besides its text: the values of the
//! parameters a query declares, and whether the text is T-SQL.
//!
//! Values travel as the request's `Parameters` property bag, never spliced
//! into the query
//! (<https://learn.microsoft.com/en-us/kusto/query/query-parameters-statement>).
//! Between the app and the driver they ride in one `//` comment line ahead
//! of the text, so every reader in between still sees plain KQL.

use std::borrow::Cow;

use super::directives::is_directive_line;
use super::json_path::string_literal;
use super::lexer::{TokenKind, is_line_break, lex, line_len, lines_inclusive};
use super::pipeline::{StatementKind, is_management_command, parse_script};
use super::tokens::{matching_close, name_at, significant_in, split_commas};

/// One scalar parameter of `declare query_parameters(…)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclaredParameter {
    pub name: String,
    /// The type as written (`string`, `long`, `datetime`, …), lower case.
    pub ty: String,
    /// The default as written, a KQL literal.
    pub default: Option<String>,
    /// Byte range of the declaration of this parameter.
    pub start: usize,
    pub end: usize,
}

/// Every scalar parameter `src` declares, in order; the first declaration of
/// a name wins.
pub fn declared_parameters(src: &str) -> Vec<DeclaredParameter> {
    if !contains_ignore_case(src, "query_parameters") {
        return Vec::new();
    }
    let mut out: Vec<DeclaredParameter> = Vec::new();
    for statement in parse_script(src).statements {
        if statement.kind != StatementKind::Declare {
            continue;
        }
        let toks = significant_in(src, statement.start, statement.end);
        let is_parameters = toks.get(1).is_some_and(|t| {
            t.kind == TokenKind::Ident && t.text(src).eq_ignore_ascii_case("query_parameters")
        });
        if !is_parameters {
            continue;
        }
        let Some(close) = matching_close(&toks, 2) else {
            continue;
        };
        for (first, end) in split_commas(&toks, 3, close) {
            let Some((name, colon)) = name_at(src, &toks, first) else {
                continue;
            };
            let op = |i: usize, text: &str| {
                i < end
                    && toks
                        .get(i)
                        .is_some_and(|t| t.kind == TokenKind::Op && t.text(src) == text)
            };
            let Some(ty) = toks
                .get(colon + 1)
                .filter(|t| op(colon, ":") && colon + 1 < end && t.kind == TokenKind::Ident)
            else {
                continue;
            };
            if out.iter().any(|p| p.name == name) {
                continue;
            }
            let last = toks[end - 1].end;
            let default = (op(colon + 2, "=") && colon + 3 < end)
                .then(|| src[toks[colon + 3].start..last].to_string());
            out.push(DeclaredParameter {
                name,
                ty: ty.text(src).to_ascii_lowercase(),
                default,
                start: toks[first].start,
                end: last,
            });
        }
    }
    out
}

fn contains_ignore_case(haystack: &str, needle: &str) -> bool {
    haystack
        .as_bytes()
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle.as_bytes()))
}

/// The literal a parameter of type `ty` is sent as: the service parses each
/// value as a literal of the declared type. `None` when `raw` cannot be one.
pub fn parameter_literal(ty: &str, raw: &str) -> Option<String> {
    let value = raw.trim();
    let ty = ty.to_ascii_lowercase();
    // The string type has no null.
    if ty == "string" {
        return Some(string_literal(raw));
    }
    if value.is_empty() {
        return None;
    }
    if value.eq_ignore_ascii_case("null") {
        return Some(format!("{}(null)", canonical_type(&ty)?));
    }
    let made_of = |allowed: fn(char) -> bool| value.chars().all(allowed);
    match canonical_type(&ty)? {
        "bool" => match value.to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Some("true".into()),
            "false" | "0" | "no" => Some("false".into()),
            _ => None,
        },
        "int" => value.parse::<i32>().ok().map(|n| n.to_string()),
        "long" => value.parse::<i64>().ok().map(|n| n.to_string()),
        "real" => value
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite())
            .map(|_| format!("real({value})")),
        "decimal" => (value.parse::<f64>().is_ok_and(f64::is_finite)
            && made_of(|c| c.is_ascii_digit() || matches!(c, '.' | '-' | '+')))
        .then(|| format!("decimal({value})")),
        "datetime" => (value.starts_with(|c: char| c.is_ascii_digit())
            && made_of(|c| {
                c.is_ascii_digit() || matches!(c, '-' | ':' | '.' | '+' | ' ' | 'T' | 'Z')
            }))
        .then(|| format!("datetime({value})")),
        "timespan" => (value.contains(|c: char| c.is_ascii_digit())
            && made_of(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | ':' | '-')))
        .then(|| format!("timespan({value})")),
        "guid" => (value.chars().filter(char::is_ascii_hexdigit).count() == 32
            && made_of(|c| c.is_ascii_hexdigit() || c == '-'))
        .then(|| format!("guid({value})")),
        "dynamic" => serde_json::from_str::<serde_json::Value>(value)
            .ok()
            .map(|json| format!("dynamic({json})")),
        _ => None,
    }
}

fn canonical_type(ty: &str) -> Option<&'static str> {
    Some(match ty {
        "bool" | "boolean" => "bool",
        "int" => "int",
        "long" => "long",
        "real" | "double" => "real",
        "decimal" => "decimal",
        "datetime" | "date" => "datetime",
        "timespan" | "time" => "timespan",
        "guid" | "uuid" | "uniqueid" => "guid",
        "dynamic" => "dynamic",
        _ => return None,
    })
}

/// Opens the comment line that carries parameter values to the driver.
const PARAMETERS_PREFIX: &str = "// sqlly parameters: ";

/// `text` with `values` (name to literal) on a comment line ahead of it.
/// Values already carried by `text` are replaced.
pub fn attach_parameters(text: &str, values: &[(String, String)]) -> String {
    let (_, text) = detach_parameters(text);
    if values.is_empty() {
        return text.to_string();
    }
    let bag: serde_json::Map<String, serde_json::Value> = values
        .iter()
        .map(|(name, value)| (name.clone(), serde_json::Value::String(value.clone())))
        .collect();
    // JSON escapes `\n` and `\r`. The other two would end the comment, and
    // only stand inside the strings of the JSON.
    let bag = serde_json::Value::Object(bag)
        .to_string()
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    format!("{PARAMETERS_PREFIX}{bag}\n{text}")
}

/// The values [`attach_parameters`] put on the first line, and the text
/// after it. A line that does not parse is left in place as the comment it is.
pub fn detach_parameters(text: &str) -> (Vec<(String, String)>, &str) {
    let trimmed = text.trim_start();
    let Some(rest) = trimmed.strip_prefix(PARAMETERS_PREFIX) else {
        return (Vec::new(), text);
    };
    let (line, body) = rest.split_at(line_len(rest));
    let body = body
        .strip_prefix("\r\n")
        .or_else(|| body.strip_prefix(is_line_break))
        .unwrap_or(body);
    let Ok(serde_json::Value::Object(bag)) = serde_json::from_str(line.trim()) else {
        return (Vec::new(), text);
    };
    let values = bag
        .into_iter()
        .filter_map(|(name, value)| match value {
            serde_json::Value::String(value) => Some((name, value)),
            _ => None,
        })
        .collect();
    (values, body)
}

/// Whether `text` is T-SQL for the cluster: its first line, after blank
/// lines, `//` comments and SQLLY's own lines, is an empty `--` comment, the mark Microsoft's
/// query editors use
/// (<https://learn.microsoft.com/en-us/kusto/query/t-sql>). Text that reads
/// as a management command never is, so the command rules still apply to it.
pub fn is_tsql(text: &str) -> bool {
    lines_inclusive(text)
        .map(str::trim)
        .find(|line| !line.is_empty() && !is_directive_line(line) && !line.starts_with("//"))
        .is_some_and(|line| line == "--")
        && !is_management_command(text)
}

/// `text` as the cluster should receive it. KQL has no `--` comment, so
/// SQLLY's directive lines are rewritten for it; T-SQL takes them as written
/// but has no `//` comment, so those above its mark are rewritten.
pub fn wire_text(text: &str) -> Cow<'_, str> {
    if is_tsql(text) {
        let mark = lines_inclusive(text)
            .take_while(|line| line.trim() != "--")
            .map(str::len)
            .sum::<usize>();
        let (above, sql) = text.split_at(mark);
        if !above.contains("//") {
            return Cow::Borrowed(text);
        }
        let above: String = lines_inclusive(above)
            .map(|line| match line.trim_start().strip_prefix("//") {
                Some(rest) => format!("--{rest}"),
                None => line.to_string(),
            })
            .collect();
        Cow::Owned(above + sql)
    } else {
        super::directives::normalize(text)
    }
}

/// A management command without the comments above it. The service refuses a
/// command whose first character other than white space is not its dot. The
/// line breaks stay, so line numbers in its errors still count from the top.
pub fn command_text(command: &str) -> Cow<'_, str> {
    let start = lex(command)
        .iter()
        .find(|t| !t.kind.is_trivia())
        .map_or(0, |t| t.start);
    let above = &command[..start];
    if above.trim().is_empty() {
        return Cow::Borrowed(command);
    }
    let lines = above.bytes().filter(|b| *b == b'\n').count();
    Cow::Owned(format!("{}{}", "\n".repeat(lines), &command[start..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_is_sent_without_the_comments_above_it() {
        assert_eq!(
            command_text("// review\r\n\n  // .drop table T\n .show tables // all\n| count"),
            "\n\n\n.show tables // all\n| count"
        );
        assert_eq!(command_text("\n.show tables"), "\n.show tables");
        assert_eq!(command_text("// only this"), "// only this");
    }

    #[test]
    fn declared_parameters_carry_name_type_and_default() {
        let src = "declare query_parameters(state:string = \"TEXAS, US\", ['min hurt']:long, since:datetime = datetime(2007-01-01), T:(x:long));\nStormEvents | where State == state";
        let found = declared_parameters(src);
        let brief: Vec<_> = found
            .iter()
            .map(|p| (p.name.as_str(), p.ty.as_str(), p.default.as_deref()))
            .collect();
        assert_eq!(
            brief,
            [
                ("state", "string", Some("\"TEXAS, US\"")),
                ("min hurt", "long", None),
                ("since", "datetime", Some("datetime(2007-01-01)")),
            ]
        );
        assert_eq!(
            &src[found[0].start..found[0].end],
            "state:string = \"TEXAS, US\""
        );
        for quiet in [
            "print 'declare query_parameters(a:string)'",
            "// declare query_parameters(a:string);\nT",
            "declare query_parameters(",
            "declare query_parameters",
            "declare query_parameters();",
        ] {
            assert!(declared_parameters(quiet).is_empty(), "{quiet}");
        }
    }

    #[test]
    fn values_become_literals_of_the_declared_type() {
        let lit = |ty: &str, raw: &str| parameter_literal(ty, raw);
        assert_eq!(
            lit("string", "x\"); .drop table T; '").as_deref(),
            Some("'x\"); .drop table T; \\''")
        );
        assert_eq!(lit("string", "").as_deref(), Some("''"));
        assert_eq!(lit("long", " 90 ").as_deref(), Some("90"));
        assert_eq!(lit("long", "9 or true"), None);
        assert_eq!(lit("int", "3000000000"), None);
        assert_eq!(
            lit("datetime", "2024-01-02 03:04").as_deref(),
            Some("datetime(2024-01-02 03:04)")
        );
        assert_eq!(lit("datetime", "now()) or true"), None);
        assert_eq!(lit("timespan", "1h").as_deref(), Some("timespan(1h)"));
        assert_eq!(lit("bool", "TRUE").as_deref(), Some("true"));
        assert_eq!(lit("long", "null").as_deref(), Some("long(null)"));
        assert_eq!(lit("dynamic", "[1, 2]").as_deref(), Some("dynamic([1,2])"));
        assert_eq!(lit("dynamic", "[1"), None);
        assert_eq!(lit("guid", "1"), None);
        assert_eq!(lit("madeup", "1"), None);
    }

    #[test]
    fn parameters_round_trip_and_never_leave_their_comment() {
        let query = "declare query_parameters(s:string);\nprint s";
        let values = vec![("s".to_string(), "'a\n.drop table T'".to_string())];
        let sent = attach_parameters(query, &values);
        assert_eq!(sent.lines().count(), 3);
        assert!(!is_management_command(&sent));
        assert_eq!(detach_parameters(&sent), (values.clone(), query));
        // A second run replaces the values instead of stacking them.
        assert_eq!(attach_parameters(&sent, &values), sent);
        assert_eq!(attach_parameters(&sent, &[]), query);
        let values = vec![("s".to_string(), "'a\u{2028}b\u{2029}c'".to_string())];
        let sent = attach_parameters(query, &values);
        assert!(!sent.contains(['\u{2028}', '\u{2029}']));
        assert_eq!(detach_parameters(&sent), (values, query));
        let broken = "// sqlly parameters: {oops\nT";
        assert_eq!(detach_parameters(broken), (Vec::new(), broken));
    }

    #[test]
    fn tsql_needs_the_empty_comment_line_and_never_hides_a_command() {
        assert!(is_tsql("--\nSELECT 1"));
        assert!(is_tsql("\n  -- \r\nselect 1"));
        assert!(is_tsql("// a\u{2028}--\rselect 1"));
        assert!(is_tsql("-- sqlly grid: lock\n--\nselect 1"));
        for kql in [
            "-- note\nSELECT 1",
            "SELECT 1",
            "T | take 1\n--",
            "--\n.drop table T",
            "",
        ] {
            assert!(!is_tsql(kql), "{kql:?}");
        }
        let sql = "-- sqlly grid: lock\n--\nselect 1";
        assert_eq!(wire_text(sql), sql);
        assert_eq!(
            wire_text("// sqlly timespan: P1D\n--\nselect '//x'"),
            "-- sqlly timespan: P1D\n--\nselect '//x'"
        );
        assert_eq!(
            wire_text("-- sqlly grid: lock\nT"),
            "// sqlly grid: lock\nT"
        );
    }
}
