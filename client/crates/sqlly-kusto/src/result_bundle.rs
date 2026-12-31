//! Taking a Kusto result out of the app: as a `datatable` literal, a KQL
//! script, a file that reopens with its query and chart, a link, and a Power
//! Query expression. Nothing here may carry a secret; queries go through
//! [`mask_query`] first.

use serde::{Deserialize, Serialize};
use sqlly_core::kusto_endpoint::KustoEndpoint;
use sqlly_core::{CellValue, ResultColumn};

use crate::text::{entity, string_literal, unique_names};
use crate::time_views::{RenderSpec, time_ms};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Bool,
    Int,
    Long,
    Real,
    Decimal,
    DateTime,
    TimeSpan,
    Guid,
    Dynamic,
    Text,
}

impl Kind {
    fn of(data_type: &str) -> Self {
        let name = data_type.trim().to_ascii_lowercase();
        // `decimal(18, 2)` and the like, when the rows came from SQL.
        match name.split('(').next().unwrap_or("").trim() {
            "bool" | "boolean" | "bit" => Self::Bool,
            "int" | "int32" | "integer" | "smallint" | "tinyint" => Self::Int,
            "long" | "int64" | "bigint" => Self::Long,
            "real" | "double" | "float" => Self::Real,
            "decimal" | "numeric" => Self::Decimal,
            "datetime" | "datetime2" | "date" | "timestamp" => Self::DateTime,
            "timespan" | "time" => Self::TimeSpan,
            "guid" | "uuid" | "uniqueid" | "uniqueidentifier" => Self::Guid,
            "dynamic" | "json" | "jsonb" => Self::Dynamic,
            _ => Self::Text,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Bool => "bool",
            Self::Int => "int",
            Self::Long => "long",
            Self::Real => "real",
            Self::Decimal => "decimal",
            Self::DateTime => "datetime",
            Self::TimeSpan => "timespan",
            Self::Guid => "guid",
            Self::Dynamic => "dynamic",
            Self::Text => "string",
        }
    }
}

/// `cell` as a scalar literal of `kind`, or `None` when it is not a value of
/// that type. Text is checked before it goes between parentheses, so a cell
/// can never end its own literal.
fn literal(kind: Kind, cell: &CellValue) -> Option<String> {
    let name = kind.name();
    if matches!(cell, CellValue::Null) {
        // Kusto strings have no null.
        return Some(match kind {
            Kind::Text => "''".to_string(),
            _ => format!("{name}(null)"),
        });
    }
    match (kind, cell) {
        (Kind::Text, cell) => Some(string_literal(&plain(cell))),
        (Kind::Bool, CellValue::Bool(b)) => Some(b.to_string()),
        (Kind::Bool, CellValue::I64(n @ (0 | 1))) => Some((*n == 1).to_string()),
        (Kind::Int, CellValue::I64(n)) => i32::try_from(*n).ok().map(|n| format!("int({n})")),
        (Kind::Long, CellValue::I64(n)) => Some(format!("long({n})")),
        (Kind::Real, CellValue::F64(f)) if f.is_finite() => Some(format!("real({f:?})")),
        (Kind::Real, CellValue::F64(f)) => Some(not_finite(*f).to_string()),
        (Kind::Real, CellValue::I64(n)) => Some(format!("real({n})")),
        (Kind::Real, CellValue::String(s)) => match s.as_str() {
            "NaN" => Some("real(nan)".to_string()),
            "Infinity" => Some("real(+inf)".to_string()),
            "-Infinity" => Some("real(-inf)".to_string()),
            _ => is_number(s).then(|| format!("real({s})")),
        },
        (Kind::Decimal, CellValue::I64(n)) => Some(format!("decimal({n})")),
        (Kind::Decimal, CellValue::F64(f)) if f.is_finite() => Some(format!("decimal({f:?})")),
        (Kind::Decimal, CellValue::String(s)) => is_number(s).then(|| format!("decimal({s})")),
        (Kind::DateTime, CellValue::String(s)) => {
            let safe = s.chars().all(|c| {
                c.is_ascii_digit() || matches!(c, 'T' | 'Z' | ':' | '.' | '-' | '+' | ' ')
            });
            (safe && time_ms(s).is_some()).then(|| format!("datetime({s})"))
        }
        (Kind::TimeSpan, CellValue::String(s)) => is_timespan(s).then(|| format!("timespan({s})")),
        (Kind::Guid, CellValue::String(s)) => uuid::Uuid::parse_str(s)
            .ok()
            .map(|id| format!("guid({id})")),
        (Kind::Dynamic, CellValue::Bool(_) | CellValue::I64(_)) => {
            Some(format!("dynamic({})", plain(cell)))
        }
        (Kind::Dynamic, CellValue::F64(f)) if f.is_finite() => Some(format!("dynamic({f:?})")),
        (Kind::Dynamic, CellValue::String(s)) => {
            if serde_json::from_str::<serde::de::IgnoredAny>(s).is_ok() {
                return Some(format!("dynamic({})", s.trim()));
            }
            // A bare string. Text that starts like an object but does not
            // parse was cut short, and must not pass for a string value.
            if s.trim_start().starts_with(['{', '[']) {
                return None;
            }
            let quoted = serde_json::to_string(s).ok()?;
            Some(format!("dynamic({quoted})"))
        }
        _ => None,
    }
}

fn not_finite(f: f64) -> &'static str {
    if f.is_nan() {
        "real(nan)"
    } else if f > 0.0 {
        "real(+inf)"
    } else {
        "real(-inf)"
    }
}

fn plain(cell: &CellValue) -> String {
    match cell {
        CellValue::Null => String::new(),
        CellValue::Bool(b) => b.to_string(),
        CellValue::I64(n) => n.to_string(),
        CellValue::F64(f) => format!("{f:?}"),
        CellValue::String(s) => s.clone(),
        CellValue::Bytes(bytes) => bytes.iter().fold("0x".to_string(), |mut out, b| {
            out.push_str(&format!("{b:02x}"));
            out
        }),
    }
}

/// Digits, at most one point, an optional sign and exponent.
fn is_number(text: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let text = text.strip_prefix('-').unwrap_or(text);
    let (mantissa, exponent) = match text.split_once(['e', 'E']) {
        Some((m, e)) => (m, Some(e)),
        None => (text, None),
    };
    let mantissa_ok = match mantissa.split_once('.') {
        Some((whole, fraction)) => digits(whole) && digits(fraction),
        None => digits(mantissa),
    };
    mantissa_ok && exponent.is_none_or(|e| digits(e.strip_prefix(['+', '-']).unwrap_or(e)))
}

/// `[-][d.]hh:mm:ss[.fffffff]`, the form the service sends.
fn is_timespan(text: &str) -> bool {
    let digits = |s: &str, most: usize| {
        !s.is_empty() && s.len() <= most && s.bytes().all(|b| b.is_ascii_digit())
    };
    let text = text.strip_prefix('-').unwrap_or(text);
    let parts: Vec<&str> = text.split(':').collect();
    let [head, minutes, seconds] = parts.as_slice() else {
        return false;
    };
    let head_ok = match head.split_once('.') {
        Some((days, hours)) => digits(days, 8) && digits(hours, 2),
        None => digits(head, 2),
    };
    let seconds_ok = match seconds.split_once('.') {
        Some((whole, ticks)) => digits(whole, 2) && digits(ticks, 7),
        None => digits(seconds, 2),
    };
    head_ok && digits(minutes, 2) && seconds_ok
}

/// `rows` as a `datatable` literal that gives back the same values and types
/// when it runs. A column holding a value that is not of its declared type
/// (a cell cut short, or text in a number column) is written as `string`
/// with the text unchanged. Repeated column names get `_2`, `_3`, because a
/// `datatable` needs unique names. Empty when there are no columns.
pub fn datatable_literal(columns: &[ResultColumn], rows: &[Vec<CellValue>]) -> String {
    if columns.is_empty() {
        return String::new();
    }
    let null = CellValue::Null;
    let kinds: Vec<Kind> = columns
        .iter()
        .enumerate()
        .map(|(i, column)| {
            let kind = Kind::of(&column.data_type);
            let fits = rows
                .iter()
                .all(|row| literal(kind, row.get(i).unwrap_or(&null)).is_some());
            if fits { kind } else { Kind::Text }
        })
        .collect();
    let schema = unique_names(columns.iter().map(|c| c.name.as_str()))
        .iter()
        .zip(&kinds)
        .map(|(name, kind)| format!("{}: {}", entity(name), kind.name()))
        .collect::<Vec<_>>()
        .join(", ");
    let body = rows
        .iter()
        .map(|row| {
            let cells = kinds
                .iter()
                .enumerate()
                .map(|(i, kind)| {
                    let cell = row.get(i).unwrap_or(&null);
                    literal(*kind, cell).unwrap_or_else(|| string_literal(&plain(cell)))
                })
                .collect::<Vec<_>>()
                .join(", ");
            format!("    {cells}")
        })
        .collect::<Vec<_>>()
        .join(",\n");
    if body.is_empty() {
        format!("datatable({schema}) []")
    } else {
        format!("datatable({schema})\n[\n{body}\n]")
    }
}

/// The query, then its rows as a `datatable` under a comment line, separated
/// by a blank line so each runs on its own.
pub fn kql_script(
    query: &str,
    comment: &str,
    columns: &[ResultColumn],
    rows: &[Vec<CellValue>],
) -> String {
    let comment = comment.replace(['\r', '\n'], " ");
    format!(
        "{}\n\n// {comment}\n{}\n",
        mask_query(query).trim_end(),
        datatable_literal(columns, rows)
    )
}

/// `query` with its secrets replaced by `***`: whatever the audit log hides
/// (keys after `;` in a storage address, passwords) and every obfuscated
/// string literal (`h'…'`), which is how KQL marks a secret.
pub fn mask_query(query: &str) -> String {
    let masked =
        sqlly_core::mask_statement_secrets(query, sqlly_lang::sqlmodel::DatabaseType::Kusto);
    mask_obfuscated(&masked)
}

/// Whether [`mask_query`] would change the query. Such a query must not be
/// put in a link: it would not run, and with the secret it must not leave.
pub fn holds_secret(query: &str) -> bool {
    mask_query(query) != query
}

fn mask_obfuscated(query: &str) -> String {
    let chars: Vec<char> = query.chars().collect();
    let mut out = String::with_capacity(query.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '/' && chars.get(i + 1) == Some(&'/') {
            while i < chars.len() && !sqlly_lang::kql::lexer::is_line_break(chars[i]) {
                out.push(chars[i]);
                i += 1;
            }
            continue;
        }
        let named_h = |at: usize| {
            matches!(chars[at], 'h' | 'H')
                && (at == 0 || !(chars[at - 1].is_alphanumeric() || chars[at - 1] == '_'))
        };
        if let Some(fence) = [['`'; 3], ['~'; 3]]
            .into_iter()
            .find(|fence| chars[i..].starts_with(fence))
        {
            let body = i + 3;
            let close = (body..chars.len())
                .find(|at| chars[*at..].starts_with(&fence))
                .unwrap_or(chars.len());
            out.extend(&fence);
            if i > 0 && named_h(i - 1) {
                out.push_str("***");
            } else {
                out.extend(&chars[body..close]);
            }
            let end = (close + 3).min(chars.len());
            out.extend(&chars[close..end]);
            i = end;
            continue;
        }
        if c != '\'' && c != '"' {
            out.push(c);
            i += 1;
            continue;
        }
        let verbatim = i > 0 && chars[i - 1] == '@';
        let marker = i.checked_sub(if verbatim { 2 } else { 1 });
        let hidden = marker.is_some_and(named_h);
        let mut end = i + 1;
        while end < chars.len() {
            if chars[end] == '\\' && !verbatim {
                end += 2;
                continue;
            }
            if chars[end] == c {
                if verbatim && chars.get(end + 1) == Some(&c) {
                    end += 2;
                    continue;
                }
                break;
            }
            // An open string ends with its line.
            if matches!(chars[end], '\n' | '\r') {
                break;
            }
            end += 1;
        }
        let end = end.min(chars.len());
        out.push(c);
        if hidden && end > i + 1 {
            out.push_str("***");
        } else {
            out.extend(&chars[i + 1..end]);
        }
        if end < chars.len() {
            out.push(chars[end]);
        }
        i = end + 1;
    }
    out
}

/// What a saved result carries beside its columns and rows. Written as the
/// `kusto` member of a `.sqllyexport` file, so versions that do not know it
/// still open the rows.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct BundleInfo {
    pub query: String,
    /// The connection's name in the app, never its address or sign-in.
    pub connection: Option<String>,
    pub database: Option<String>,
    pub chart: Option<RenderSpec>,
    /// The file holds only the first rows of the result.
    pub truncated: bool,
}

impl BundleInfo {
    pub fn from_value(value: serde_json::Value) -> Option<Self> {
        serde_json::from_value(value).ok()
    }
}

/// `envelope` (a `.sqllyexport` document) with `info` added. The query is
/// masked here, so no caller can forget it.
pub fn with_bundle_info(envelope: &str, info: &BundleInfo) -> String {
    let info = BundleInfo {
        query: mask_query(&info.query),
        ..info.clone()
    };
    let Ok(json) = serde_json::to_string(&info) else {
        return envelope.to_string();
    };
    match envelope.split_once('{') {
        Some((before, rest)) => format!("{before}{{\n  \"kusto\": {json},{rest}"),
        None => envelope.to_string(),
    }
}

/// Longest query put in a link as plain text.
const PLAIN_LINK_QUERY: usize = 1_500;

/// A link that opens `query` in the Azure Data Explorer web UI, in the form
/// the cluster itself redirects (`https://cluster/database?query=…`). `pack`
/// turns a long query into base64 of its gzip form, which the service also
/// reads. `None` for a local emulator, an address that is not a Kusto one,
/// or a query that holds a secret.
///
/// <https://learn.microsoft.com/kusto/api/rest/deeplink>
pub fn deep_link(
    cluster: &str,
    database: Option<&str>,
    query: &str,
    pack: impl FnOnce(&str) -> Option<String>,
) -> Option<String> {
    if holds_secret(query) {
        return None;
    }
    let packed = (query.len() > PLAIN_LINK_QUERY)
        .then(|| pack(query))
        .flatten();
    let query = packed.as_deref().unwrap_or(query);
    let endpoint = KustoEndpoint::parse(cluster).ok()?;
    if endpoint.local {
        return None;
    }
    let mut url = url::Url::parse(&endpoint.base_url).ok()?;
    let database = database
        .filter(|d| !d.trim().is_empty())
        .or(endpoint.database_from_path.as_deref());
    if let Some(database) = database {
        url.path_segments_mut().ok()?.clear().push(database);
    }
    url.query_pairs_mut().append_pair("query", query);
    // A literal plus is already %2B; only spaces are written as "+", which
    // not every reader turns back.
    let query = url.query().unwrap_or("").replace('+', "%20");
    url.set_query(Some(&query));
    Some(url.to_string())
}

/// Text to paste into a message: the link, the query, the rows.
pub fn share_text(link: Option<&str>, query: &str, table: &str) -> String {
    [
        link.unwrap_or("").to_string(),
        mask_query(query),
        table.to_string(),
    ]
    .iter()
    .map(|part| part.trim())
    .filter(|part| !part.is_empty())
    .collect::<Vec<_>>()
    .join("\n\n")
        + "\n"
}

/// A Power Query (M) expression that runs `query` from Excel or Power BI
/// with the reader's own sign-in. `None` when the query holds a secret or
/// the address is not a cluster's.
///
/// <https://learn.microsoft.com/power-query/connectors/azure-data-explorer>
pub fn power_query(cluster: &str, database: &str, query: &str) -> Option<String> {
    if holds_secret(query) {
        return None;
    }
    let endpoint = KustoEndpoint::parse(cluster).ok()?;
    Some(format!(
        "let\n    Source = AzureDataExplorer.Contents({}, {}, {}, [])\nin\n    Source\n",
        m_text(&endpoint.base_url),
        m_text(database),
        m_text(query.trim())
    ))
}

/// `text` as an M text literal.
fn m_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => out.push_str("\"\""),
            '#' if chars.peek() == Some(&'(') => out.push_str("#(#)"),
            '\r' => out.push_str("#(cr)"),
            '\n' => out.push_str("#(lf)"),
            '\t' => out.push_str("#(tab)"),
            c if c.is_control() => out.push_str(&format!("#({:04X})", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time_views::RenderKind;

    fn col(name: &str, data_type: &str) -> ResultColumn {
        ResultColumn {
            name: name.to_string(),
            data_type: data_type.to_string(),
            nullable: true,
        }
    }

    fn s(text: &str) -> CellValue {
        CellValue::String(text.to_string())
    }

    #[test]
    fn a_secret_after_an_unusual_line_break_is_still_one() {
        for end in ["\n", "\r", "\u{2028}", "\u{2029}"] {
            let masked = mask_obfuscated(&format!("T // it's{end}| where a == h'hunter2'"));
            assert!(!masked.contains("hunter2"), "{end:?}: {masked}");
        }
    }

    #[test]
    fn every_type_keeps_its_exact_value() {
        let columns = [
            col("l", "long"),
            col("i", "int"),
            col("r", "real"),
            col("m", "decimal"),
            col("t", "datetime"),
            col("d", "timespan"),
            col("j", "dynamic"),
            col("g", "guid"),
            col("b", "bool"),
            col("s", "string"),
        ];
        let rows = [
            vec![
                CellValue::I64(i64::MIN),
                CellValue::I64(-7),
                CellValue::F64(0.1),
                s("12345678901234567890.123456789012"),
                s("2024-02-29T23:59:59.1234567Z"),
                s("-1.02:03:04.0000001"),
                s(r#"{"a":[1,null,"x"]}"#),
                s("74be27de-1e4e-49d9-b579-fe0b331d3642"),
                CellValue::Bool(false),
                s("it's\n"),
            ],
            vec![CellValue::Null; 10],
        ];
        let text = datatable_literal(&columns, &rows);
        for expected in [
            "datatable(['l']: long, ['i']: int, ['r']: real, ['m']: decimal, ['t']: datetime, ['d']: timespan, ['j']: dynamic, ['g']: guid, ['b']: bool, ['s']: string)",
            "long(-9223372036854775808), int(-7), real(0.1), decimal(12345678901234567890.123456789012), datetime(2024-02-29T23:59:59.1234567Z), timespan(-1.02:03:04.0000001)",
            r#"dynamic({"a":[1,null,"x"]}), guid(74be27de-1e4e-49d9-b579-fe0b331d3642), false, 'it\'s\n'"#,
            "long(null), int(null), real(null), decimal(null), datetime(null), timespan(null), dynamic(null), guid(null), bool(null), ''",
        ] {
            assert!(text.contains(expected), "{expected}\nnot in\n{text}");
        }
    }

    #[test]
    fn numbers_that_are_not_finite_and_bare_dynamic_strings_survive() {
        let columns = [col("r", "real"), col("j", "dynamic")];
        let rows = [
            vec![s("NaN"), s("plain \"text\"")],
            vec![s("-Infinity"), s("42")],
        ];
        let text = datatable_literal(&columns, &rows);
        assert!(
            text.contains(r#"real(nan), dynamic("plain \"text\"")"#),
            "{text}"
        );
        assert!(text.contains("real(-inf), dynamic(42)"), "{text}");
    }

    #[test]
    fn a_hostile_cell_or_name_cannot_leave_its_literal() {
        let columns = [
            col("a'] | .drop table T", "string"),
            col("t", "datetime"),
            col("n", "long"),
            col("j", "dynamic"),
        ];
        let attack = "2024-01-01)]; .drop table T";
        let rows = [vec![s(attack), s(attack), s(attack), s("{\"cut\": 1")]];
        let text = datatable_literal(&columns, &rows);
        assert!(text.contains(r"['a\'] | .drop table T']: string"), "{text}");
        for name in ["t", "n", "j"] {
            assert!(text.contains(&format!("['{name}']: string")), "{text}");
        }
        assert!(!text.contains("datetime("), "{text}");
        assert!(text.contains("'{\"cut\": 1'"), "{text}");
    }

    #[test]
    fn empty_results_and_repeated_names_still_make_a_table() {
        let columns = [col("a", "long"), col("a", "long"), col("", "string")];
        assert_eq!(
            datatable_literal(&columns, &[]),
            "datatable(['a']: long, ['a_2']: long, ['Column3']: string) []"
        );
        assert_eq!(datatable_literal(&[], &[]), "");
    }

    #[test]
    fn obfuscated_strings_never_leave() {
        let query = "let k = h'hunter2'; let v = H@\"a\"\"hunter2\";\n// h'note'\nT | where x == 'h' and match == \"plain\"";
        let masked = mask_query(query);
        assert!(!masked.contains("hunter2"), "{masked}");
        assert!(masked.contains("x == 'h'"), "{masked}");
        assert!(masked.contains("\"plain\""), "{masked}");
        assert!(holds_secret(query));
        assert!(!mask_query("print h```\nhunter2\n```").contains("hunter2"));
        assert!(!holds_secret("T | where State == 'TEXAS' | take 5"));
        assert_eq!(
            power_query("https://help.kusto.windows.net", "Samples", query),
            None
        );
        let info = BundleInfo {
            query: query.to_string(),
            ..BundleInfo::default()
        };
        assert!(!with_bundle_info("{}", &info).contains("hunter2"));
        assert!(!share_text(None, query, "").contains("hunter2"));
        assert!(!kql_script(query, "rows", &[], &[]).contains("hunter2"));
    }

    #[test]
    fn a_bundle_reads_back_what_was_written() {
        let info = BundleInfo {
            query: "T | render timechart".into(),
            connection: Some("Prod \"EU\"".into()),
            database: Some("Samples".into()),
            chart: Some(RenderSpec::new(RenderKind::Time)),
            truncated: true,
        };
        let text = with_bundle_info(
            "{\n  \"format\": \"sqlly-export\",\n  \"rows\": []\n}\n",
            &info,
        );
        let mut value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["format"], "sqlly-export");
        assert_eq!(BundleInfo::from_value(value["kusto"].take()), Some(info));
    }

    #[test]
    fn links_carry_the_whole_query_and_only_go_to_kusto() {
        let link = deep_link(
            "https://help.kusto.windows.net",
            Some("My DB"),
            "T | where a == 'x+y & z'\n| take 5",
            |_| panic!("short enough to send as it is"),
        )
        .unwrap();
        assert!(
            link.starts_with("https://help.kusto.windows.net/My%20DB?query=T%20"),
            "{link}"
        );
        let read = url::Url::parse(&link).unwrap();
        let query = read.query_pairs().next().unwrap().1.into_owned();
        assert_eq!(query, "T | where a == 'x+y & z'\n| take 5");
        let help = "https://help.kusto.windows.net";
        let long = format!("T | where a == '{}'", "x".repeat(2_000));
        let packed = deep_link(help, None, &long, |_| Some("H4sI+/=".into())).unwrap();
        assert_eq!(packed, format!("{help}/?query=H4sI%2B%2F%3D"));
        for (cluster, query) in [
            ("https://evil.example.com", "T"),
            ("http://localhost:8080", "T"),
            (help, "print h'hunter2'"),
        ] {
            assert_eq!(deep_link(cluster, None, query, |_| None), None);
        }
    }

    #[test]
    fn m_text_escapes_quotes_newlines_and_hash() {
        assert_eq!(m_text("a\"b\n#(c) #d"), "\"a\"\"b#(lf)#(#)(c) #d\"");
        let m = power_query("help.kusto.windows.net", "Samples", "T\n| take 5").unwrap();
        assert!(m.contains(
            "AzureDataExplorer.Contents(\"https://help.kusto.windows.net\", \"Samples\", \"T#(lf)| take 5\", [])"
        ));
    }

    #[test]
    fn a_script_keeps_the_query_and_its_rows_apart() {
        let script = kql_script(
            "T | take 1\n",
            "Results\n.drop table T",
            &[col("n", "long")],
            &[vec![CellValue::I64(1)]],
        );
        assert_eq!(
            script,
            "T | take 1\n\n// Results .drop table T\ndatatable(['n']: long)\n[\n    long(1)\n]\n"
        );
    }
}
