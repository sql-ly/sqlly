//! Graph-aware formatting.
//!
//! Feature 1: lay out `GRAPH_TABLE ( … )` calls, SQL Server `MATCH ( … )`
//! predicates, `CREATE / ALTER / DROP PROPERTY GRAPH` statements, bare
//! Cypher statements and AGE `cypher()` bodies, around the ordinary SQL
//! formatter ([`sqlly_lang::sqlformat::format_sql`]). Owner: see
//! `docs/graph/ownership.md`.
//!
//! The SQL formatter does not know graph syntax: it would space `->` into
//! `- >` and reflow pattern text as arithmetic. So graph text is cut out
//! first (calls become placeholder identifiers, graph statements become
//! their own segments), the rest goes through the SQL formatter, and the
//! graph text comes back laid out here. Graph layout only ever changes
//! whitespace and keyword case, and every site is verified (same text with
//! whitespace removed, case-folded) before it is used; a site that holds a
//! comment or does not parse cleanly is kept exactly as written.

use sqlly_lang::graph::pattern::Span;
use sqlly_lang::sqlformat::{
    EditorIndent, FormatDecline, FormatLimits, FormatReport, IndentStyle, KeywordCase, SqlDialect,
    SqlFormattingPreferences, catch_format_panic, check_format_limits, format_sql_report,
    lex_dialect_for,
};
use sqlly_lang::sqlmodel::Dialect;

use super::ddl::{DdlKind, ElementKind, parse_graph_ddl};
use super::sites::{
    GraphSite, Host, SiteKind, find_graph_sites, is_word_byte, may_contain_any_sql_graph,
    may_contain_graph,
};

/// Format `input` like [`sqlly_lang::sqlformat::format_sql`], laying out
/// graph syntax as well. `dialect` is the connection's dialect family when
/// known; otherwise the formatter's own dialect setting decides.
pub fn format_sql_with_graphs(
    input: &str,
    prefs: &SqlFormattingPreferences,
    editor_indent: Option<EditorIndent>,
    dialect: Option<Dialect>,
) -> String {
    format_sql_with_graphs_report(input, prefs, editor_indent, dialect).output
}

/// [`format_sql_with_graphs`] with the reason the SQL came back unchanged
/// when it did (see [`FormatReport`]), for the editor's Format SQL command
/// to explain. The formatter's limits ([`FormatLimits`]) are checked before
/// any graph work, and a panic anywhere in here (always a bug) becomes
/// [`FormatDecline::Internal`] with the input unchanged.
///
/// In a script with graph syntax the SQL around it is formatted in pieces;
/// `declined` is the first piece the SQL formatter declined (offsets in
/// `input`), and the output may still differ from the input where the
/// graph syntax or other pieces were laid out.
pub fn format_sql_with_graphs_report(
    input: &str,
    prefs: &SqlFormattingPreferences,
    editor_indent: Option<EditorIndent>,
    dialect: Option<Dialect>,
) -> FormatReport {
    catch_format_panic(input, prefs, || {
        graphs_report(input, prefs, editor_indent, dialect)
    })
}

fn graphs_report(
    input: &str,
    prefs: &SqlFormattingPreferences,
    editor_indent: Option<EditorIndent>,
    dialect: Option<Dialect>,
) -> FormatReport {
    // Size first: sniffing the dialect and finding graph sites both read
    // the whole input.
    let max_bytes = FormatLimits::DEFAULT.max_bytes;
    if input.len() > max_bytes {
        return FormatReport {
            output: input.to_string(),
            dialect: dialect.unwrap_or(Dialect::Postgres),
            declined: Some(FormatDecline::TooLarge {
                bytes: input.len(),
                limit: max_bytes,
            }),
        };
    }
    // Cheap graph pre-check BEFORE sniffing the dialect so ordinary SQL under
    // `AutoDetect` never runs `resolve_dialect` twice.
    let may_have_graph = match dialect {
        Some(d) => may_contain_graph(input, Host::Sql(d)),
        None => may_contain_any_sql_graph(input),
    };
    if !may_have_graph {
        return format_sql_report(input, prefs, editor_indent);
    }
    let dialect = dialect.unwrap_or_else(|| lex_dialect_for(input, prefs.dialect));
    let host = Host::Sql(dialect);
    let sites = find_graph_sites(input, host);
    if sites.is_empty() {
        return format_sql_report(input, prefs, editor_indent);
    }
    // The graph layout below walks the input on its own; refuse what the
    // SQL formatter would refuse before starting on it.
    if let Some(declined) = check_format_limits(input, dialect, FormatLimits::DEFAULT) {
        return FormatReport {
            output: input.to_string(),
            dialect,
            declined: Some(declined),
        };
    }
    // The SQL formatter must lex the way the connection does (`$$` bodies,
    // `[names]`), so pin its dialect when the caller knows it.
    let pinned;
    let prefs = if prefs.dialect == SqlDialect::AutoDetect {
        let mut p = prefs.clone();
        p.dialect = match dialect {
            Dialect::Postgres => SqlDialect::Postgresql,
            Dialect::SqlServer => SqlDialect::Tsql,
            Dialect::MySql => SqlDialect::Mysql,
            Dialect::Sqlite => SqlDialect::Sqlite,
            Dialect::Oracle => SqlDialect::Oracle,
        };
        pinned = p;
        &pinned
    } else {
        prefs
    };
    let style = Style::new(prefs, editor_indent);

    // Whole statements (DDL, bare Cypher) split the input into segments.
    let mut out = String::new();
    let mut cursor = 0;
    let mut first = true;
    // The first piece the SQL formatter declined, offsets in `input`.
    let mut declined: Option<FormatDecline> = None;
    let mut relational = |from: usize, to: usize, inner: &[&GraphSite]| {
        let (text, why) = format_relational(input, from, to, inner, prefs, editor_indent, &style);
        if declined.is_none() {
            declined = why;
        }
        text
    };
    let push_segment = |out: &mut String, text: String, first: &mut bool| {
        let t = text.trim();
        if t.is_empty() {
            return;
        }
        if !*first {
            out.push_str("\n\n");
        }
        out.push_str(t);
        *first = false;
    };
    for site in sites
        .iter()
        .filter(|s| matches!(s.kind, SiteKind::Ddl | SiteKind::BareCypher))
    {
        let start = site.span.start;
        if start < cursor {
            continue;
        }
        // Take the statement's `;` along.
        let mut end = site.span.end;
        let rest = &input[end..];
        let ws = rest.len() - rest.trim_start().len();
        let has_semi = rest.trim_start().starts_with(';');
        if has_semi {
            end += ws + 1;
        }
        let before = &input[cursor..start];
        if !before.trim().is_empty() {
            let inner: Vec<&GraphSite> = sites
                .iter()
                .filter(|s| s.span.start >= cursor && s.span.end <= start)
                .collect();
            push_segment(&mut out, relational(cursor, start, &inner), &mut first);
        }
        let raw = site.span.slice(input).trim_end();
        let formatted = match site.kind {
            SiteKind::Ddl => format_ddl(raw, &style),
            _ => format_cypher(raw, "", &style),
        }
        .filter(|f| same_text(raw, f))
        .unwrap_or_else(|| raw.to_string());
        push_segment(
            &mut out,
            if has_semi {
                format!("{formatted};")
            } else {
                formatted
            },
            &mut first,
        );
        cursor = end;
    }
    if cursor < input.len() {
        let inner: Vec<&GraphSite> = sites.iter().filter(|s| s.span.start >= cursor).collect();
        let tail = relational(cursor, input.len(), &inner);
        push_segment(&mut out, tail, &mut first);
    }
    if input.ends_with('\n') && !out.ends_with('\n') {
        out.push('\n');
    }
    FormatReport {
        output: out,
        dialect,
        declined,
    }
}

/// Keyword case and indentation for graph layout, from the SQL prefs.
struct Style {
    case: KeywordCase,
    indent: String,
}

impl Style {
    fn new(prefs: &SqlFormattingPreferences, editor: Option<EditorIndent>) -> Self {
        let (style, width) = match (prefs.use_editor_indentation, editor) {
            (true, Some(e)) => (e.style, e.width),
            _ => (prefs.indent_style, prefs.indent_width()),
        };
        let indent = match style {
            IndentStyle::Tabs => "\t".to_string(),
            _ => " ".repeat(width.clamp(1, 8) as usize),
        };
        Self {
            case: prefs.keyword_case,
            indent,
        }
    }

    fn kw(&self, word: &str) -> String {
        match self.case {
            KeywordCase::Lowercase => word.to_ascii_lowercase(),
            KeywordCase::TitleCase => {
                let mut c = word.to_ascii_lowercase();
                if let Some(f) = c.get_mut(0..1) {
                    f.make_ascii_uppercase();
                }
                c
            }
            KeywordCase::Preserve | KeywordCase::MatchSurroundingStyle => word.to_string(),
            KeywordCase::Uppercase => word.to_ascii_uppercase(),
        }
    }
}

/// Format ordinary SQL in `input[from..to]` whose graph calls (GRAPH_TABLE,
/// SQL Server MATCH, AGE cypher bodies) are protected by placeholders.
/// Also returns why the SQL formatter declined the piece, if it did, with
/// any offset translated back into `input`.
fn format_relational(
    input: &str,
    from: usize,
    to: usize,
    sites: &[&GraphSite],
    prefs: &SqlFormattingPreferences,
    editor_indent: Option<EditorIndent>,
    style: &Style,
) -> (String, Option<FormatDecline>) {
    let mut masked = String::new();
    let mut graphs: Vec<(String, String)> = Vec::new();
    // Each run of `input` copied into `masked`: (start in `masked`, start in
    // `input`, length).
    let mut runs: Vec<(usize, usize, usize)> = Vec::new();
    let mut at = from;
    for site in sites {
        let replace = matches!(site.kind, SiteKind::GraphTable | SiteKind::SqlServerMatch);
        if !replace || site.span.start < at || site.span.end > to {
            continue;
        }
        let raw = site.span.slice(input);
        let laid_out = match site.kind {
            SiteKind::GraphTable => format_graph_table(input, site, style),
            _ => format_match_call(raw, style),
        }
        .filter(|f| same_text(raw, f))
        .unwrap_or_else(|| raw.to_string());
        let token = format!("sqlly_graph_site_{}_", graphs.len());
        runs.push((masked.len(), at, site.span.start - at));
        masked.push_str(&input[at..site.span.start]);
        masked.push_str(&token);
        graphs.push((token, laid_out));
        at = site.span.end;
    }
    runs.push((masked.len(), at, to - at));
    masked.push_str(&input[at..to]);
    let report = format_sql_report(&masked, prefs, editor_indent);
    let declined = report
        .declined
        .map(|d| with_input_offset(d, |o| masked_to_input(&runs, o)));
    let out = replace_placeholders(report.output, &graphs);
    // AGE bodies are dollar-quoted strings the SQL formatter keeps as is.
    let out = if sites.iter().any(|s| s.kind == SiteKind::AgeCypher) {
        reflow_cypher_bodies(&out, style)
    } else {
        out
    };
    (out, declined)
}

/// Replace every `sqlly_graph_site_{idx}_` placeholder in `out` in a single
/// O(N) pass, indenting continuation lines of each graph snippet to match the
/// line where its placeholder sits.
fn replace_placeholders(out: String, graphs: &[(String, String)]) -> String {
    if graphs.is_empty() {
        return out;
    }
    const PREFIX: &[u8] = b"sqlly_graph_site_";
    let extra: usize = graphs.iter().map(|(_, t)| t.len()).sum();
    let mut result = String::with_capacity(out.len() + extra);
    let mut used = vec![false; graphs.len()];
    let bytes = out.as_bytes();
    let mut cursor = 0usize;
    let mut i = 0usize;
    while i + PREFIX.len() < bytes.len() {
        if bytes[i..i + PREFIX.len()].eq_ignore_ascii_case(PREFIX) {
            let d_start = i + PREFIX.len();
            let mut d_end = d_start;
            while d_end < bytes.len() && bytes[d_end].is_ascii_digit() {
                d_end += 1;
            }
            if d_end > d_start
                && bytes.get(d_end) == Some(&b'_')
                && let Ok(idx) = out[d_start..d_end].parse::<usize>()
                && let Some((_, text)) = graphs.get(idx)
                && !used[idx]
            {
                used[idx] = true;
                result.push_str(&out[cursor..i]);
                let line_start = out[..i].rfind('\n').map_or(0, |nl| nl + 1);
                let indent_len: usize = out[line_start..i]
                    .chars()
                    .take_while(|c| c.is_whitespace())
                    .map(char::len_utf8)
                    .sum();
                let indent = &out[line_start..line_start + indent_len];
                for (li, line) in text.split('\n').enumerate() {
                    if li > 0 {
                        result.push('\n');
                        result.push_str(indent);
                    }
                    result.push_str(line);
                }
                cursor = d_end + 1;
                i = cursor;
                continue;
            }
        }
        i += 1;
    }
    result.push_str(&out[cursor..]);
    result
}

/// The `input` offset of byte `offset` of the masked text built from
/// `runs` (see [`format_relational`]). An offset inside a placeholder maps
/// to the end of the run before it, the start of the graph call.
fn masked_to_input(runs: &[(usize, usize, usize)], offset: usize) -> usize {
    let i = runs
        .partition_point(|&(m, _, _)| m <= offset)
        .saturating_sub(1);
    let (masked_start, input_start, len) = runs.get(i).copied().unwrap_or((0, 0, 0));
    input_start + offset.saturating_sub(masked_start).min(len)
}

/// `decline` with its byte offset (if it has one) passed through `map`.
fn with_input_offset(decline: FormatDecline, map: impl Fn(usize) -> usize) -> FormatDecline {
    match decline {
        FormatDecline::LexError { kind, offset } => FormatDecline::LexError {
            kind,
            offset: map(offset),
        },
        FormatDecline::TooDeep {
            depth,
            limit,
            offset,
        } => FormatDecline::TooDeep {
            depth,
            limit,
            offset: map(offset),
        },
        other => other,
    }
}

/// Same SQL modulo whitespace and ASCII case — the only things graph layout
/// may change. Zero-allocation streaming comparison.
fn same_text(a: &str, b: &str) -> bool {
    fn squash(s: &str) -> impl Iterator<Item = u8> + '_ {
        s.bytes()
            .filter(|b| !b.is_ascii_whitespace())
            .map(|b| b.to_ascii_lowercase())
    }
    squash(a).eq(squash(b))
}

fn has_comment(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\'' | b'"' => {
                let q = b[i];
                i += 1;
                while i < b.len() && b[i] != q {
                    i += 1;
                }
            }
            b'-' if b.get(i + 1) == Some(&b'-') && b.get(i + 2) != Some(&b'>') => {
                // `--` edge in Cypher is followed by `(`/`>`; a comment by
                // a space or text.
                if !matches!(b.get(i + 2), Some(b'(') | Some(b'[')) {
                    return true;
                }
            }
            b'/' if matches!(b.get(i + 1), Some(b'*') | Some(b'/')) => return true,
            _ => {}
        }
        i += 1;
    }
    false
}

/// Collapse whitespace runs to one space (outside quotes), tighten
/// brackets and arrows, space commas, and re-case the given keywords where
/// they stand as words outside quotes.
fn tidy(text: &str, keywords: &[&str], style: &Style) -> String {
    let b = text.trim().as_bytes();
    let text = text.trim();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    let mut pending_space = false;
    let mut prev_word: String = String::new();
    let mut prev2_word: String = String::new();
    while i < b.len() {
        let c = b[i];
        if c.is_ascii_whitespace() {
            pending_space = true;
            i += 1;
            continue;
        }
        let last = out.as_bytes().last().copied();
        // Spaces that never survive: after an opener, before a closer or a
        // comma, and between brackets and arrow dashes.
        let tight_after = matches!(last, Some(b'(' | b'[' | b'{'))
            || (matches!(last, Some(b'-' | b'>' | b'<' | b'~'))
                && matches!(c, b'(' | b'[' | b'-' | b'>' | b'<'))
            || (matches!(last, Some(b')' | b']')) && matches!(c, b'-' | b'<' | b'~'))
            || (matches!(last, Some(b']')) && matches!(c, b'-' | b'>' | b'{' | b'*' | b'+' | b'?'))
            || (last == Some(b'-') && c == b'[');
        let tight_before = matches!(c, b')' | b']' | b'}' | b',');
        // `KEY (id)`, `REFERENCES person (id)`, `ANY SHORTEST (a)`: a
        // clause word before a list gets a space even when written tight.
        let spaced_list = c == b'('
            && last.is_some_and(is_word_byte)
            && (SPACED_BEFORE_PAREN
                .iter()
                .any(|k| prev_word.eq_ignore_ascii_case(k))
                || prev2_word.eq_ignore_ascii_case("references"));
        if (pending_space || spaced_list) && !out.is_empty() && !tight_after && !tight_before {
            out.push(' ');
        }
        pending_space = false;
        match c {
            b'\'' | b'"' | b'`' => {
                let q = c;
                let s = i;
                i += 1;
                while i < b.len() {
                    if b[i] == q {
                        if b.get(i + 1) == Some(&q) {
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    if b[i] == b'\\' && q != b'`' {
                        i += 1;
                    }
                    i += 1;
                }
                out.push_str(&text[s..i.min(b.len())]);
                prev_word.clear();
            }
            b',' => {
                out.push(',');
                pending_space = true;
                i += 1;
            }
            _ if is_word_byte(c) => {
                let s = i;
                while i < b.len() && is_word_byte(b[i]) {
                    i += 1;
                }
                let w = &text[s..i];
                // A name slot keeps its spelling even if it spells a keyword.
                let name_slot = ["is", "label", "as", "references"]
                    .iter()
                    .any(|k| prev_word.eq_ignore_ascii_case(k))
                    || matches!(
                        out.as_bytes().last(),
                        Some(b':' | b'|' | b'&' | b'!' | b'.')
                    );
                if !name_slot && keywords.iter().any(|k| k.eq_ignore_ascii_case(w)) {
                    out.push_str(&style.kw(w));
                } else {
                    out.push_str(w);
                }
                prev2_word = std::mem::replace(&mut prev_word, w.to_string());
            }
            _ => {
                let ch = text[i..].chars().next().unwrap_or(' ');
                out.push(ch);
                i += ch.len_utf8();
                if !matches!(c, b'.') {
                    prev_word.clear();
                }
            }
        }
    }
    out
}

/// Words after which a `(` is a clause's list, not a call.
const SPACED_BEFORE_PAREN: &[&str] = &[
    "key",
    "properties",
    "except",
    "columns",
    "tables",
    "options",
    "in",
    "any",
    "shortest",
    "all",
    "walk",
    "trail",
    "acyclic",
    "simple",
    "and",
    "or",
    "not",
    "where",
    "match",
];

const PATTERN_KEYWORDS: &[&str] = &[
    "is", "where", "and", "or", "not", "any", "all", "shortest", "walk", "trail", "acyclic",
    "simple", "path", "paths", "keep", "in", "null", "true", "false",
];

const COLUMN_KEYWORDS: &[&str] = &[
    "as", "and", "or", "not", "null", "case", "when", "then", "else", "end",
];

/// `GRAPH_TABLE (g\n    MATCH …\n    WHERE …\n    COLUMNS (…)\n)`.
fn format_graph_table(input: &str, site: &GraphSite, style: &Style) -> Option<String> {
    let raw = site.span.slice(input);
    if has_comment(raw) || site.patterns.iter().any(|p| !p.parse.is_ok()) {
        return None;
    }
    let name = site.graph_name_span?.slice(input);
    let pattern = site.patterns.first()?;
    let p = &pattern.parse.pattern;
    let ind = &style.indent;
    // Paths (comma-separated) and the graph-pattern WHERE.
    let pat_text = pattern.span().slice(input);
    let (paths_text, where_text) = match &p.where_clause {
        Some(w) => {
            let ws = w.span.start;
            // The snippet starts after WHERE; cut at the keyword.
            let head = &pat_text[..ws];
            let kw = head.to_ascii_lowercase().rfind("where")?;
            (&pat_text[..kw], Some(&pat_text[ws..]))
        }
        None => (pat_text, None),
    };
    let paths = split_top_level(paths_text, b',');
    let mut s = format!("{} ({name}\n", style.kw("GRAPH_TABLE"));
    for (i, path) in paths.iter().enumerate() {
        let lead = if i == 0 {
            format!("{ind}{} ", style.kw("MATCH"))
        } else {
            format!("{ind}{}", " ".repeat(6))
        };
        let comma = if i + 1 < paths.len() { "," } else { "" };
        s.push_str(&format!(
            "{lead}{}{comma}\n",
            tidy(path, PATTERN_KEYWORDS, style)
        ));
    }
    if let Some(w) = where_text {
        s.push_str(&format!(
            "{ind}{} {}\n",
            style.kw("WHERE"),
            tidy(w, PATTERN_KEYWORDS, style)
        ));
    }
    if let Some(cols) = site.columns {
        let items = split_top_level(cols.slice(input), b',');
        let items: Vec<String> = items
            .iter()
            .map(|c| tidy(c, COLUMN_KEYWORDS, style))
            .collect();
        let one_line = items.join(", ");
        if one_line.len() <= 72 {
            s.push_str(&format!("{ind}{} ({one_line})\n", style.kw("COLUMNS")));
        } else {
            s.push_str(&format!("{ind}{} (\n", style.kw("COLUMNS")));
            for (i, item) in items.iter().enumerate() {
                let comma = if i + 1 < items.len() { "," } else { "" };
                s.push_str(&format!("{ind}{ind}{item}{comma}\n"));
            }
            s.push_str(&format!("{ind})\n"));
        }
        // Anything between COLUMNS (…) and the closing paren (Oracle's
        // ONE ROW PER …) stays, tidied.
        let after_cols = &input[cols.end + 1..site.body.end];
        if !after_cols.trim().is_empty() {
            s.push_str(&format!("{ind}{}\n", tidy(after_cols, &[], style)));
        }
    } else {
        let rest = &input[pattern.span().end..site.body.end];
        if !rest.trim().is_empty() {
            return None;
        }
    }
    s.push(')');
    Some(s)
}

/// SQL Server `MATCH(…)`: tidy the body onto one line, chains split at
/// `AND`.
fn format_match_call(raw: &str, style: &Style) -> Option<String> {
    if has_comment(raw) {
        return None;
    }
    let open = raw.find('(')?;
    let close = raw.rfind(')')?;
    if close < open {
        return None;
    }
    let body = tidy(
        &raw[open + 1..close],
        &["and", "shortest_path", "last_node"],
        style,
    );
    Some(format!("{}({body})", style.kw("MATCH")))
}

/// Split at `sep` outside brackets and quotes.
fn split_top_level(text: &str, sep: u8) -> Vec<&str> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut start = 0;
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\'' | b'"' | b'`' => {
                let q = b[i];
                i += 1;
                while i < b.len() && b[i] != q {
                    i += 1;
                }
            }
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            c if c == sep && depth == 0 => {
                out.push(&text[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    out.push(&text[start..]);
    out.into_iter().filter(|s| !s.trim().is_empty()).collect()
}

const DDL_KEYWORDS: &[&str] = &[
    "create",
    "or",
    "replace",
    "temp",
    "temporary",
    "property",
    "graph",
    "if",
    "not",
    "exists",
    "vertex",
    "node",
    "edge",
    "relationship",
    "tables",
    "key",
    "source",
    "destination",
    "references",
    "label",
    "default",
    "properties",
    "no",
    "are",
    "all",
    "columns",
    "except",
    "as",
    "alter",
    "add",
    "drop",
    "cascade",
    "restrict",
    "owner",
    "to",
    "rename",
    "set",
    "schema",
    "options",
    "in",
];

/// `CREATE PROPERTY GRAPH` laid out one element per line, edge endpoints
/// and extra labels on continuation lines.
fn format_ddl(raw: &str, style: &Style) -> Option<String> {
    let parsed = parse_graph_ddl(raw);
    if parsed.has_comments || !parsed.errors.is_empty() {
        return None;
    }
    let ind = &style.indent;
    let t = |s: Span| tidy(s.slice(raw), DDL_KEYWORDS, style);
    if parsed.kind == DdlKind::Drop || (parsed.vertex_list.is_none() && parsed.edge_list.is_none())
    {
        return Some(tidy(raw, DDL_KEYWORDS, style));
    }
    let first_list = [parsed.vertex_list, parsed.edge_list]
        .into_iter()
        .flatten()
        .map(|s| s.start)
        .min()?;
    // Header: up to the list keyword (`VERTEX TABLES (`).
    let head_end = raw[..first_list].rfind('(')?;
    let header = &raw[..head_end];
    let words: Vec<&str> = header.split_whitespace().collect();
    // Split the list keywords (`ADD VERTEX TABLES`) off the header.
    let split = words
        .iter()
        .rposition(|w| {
            ["vertex", "node", "edge", "relationship", "add"]
                .iter()
                .any(|k| k.eq_ignore_ascii_case(w))
        })
        .map(|i| {
            if i > 0 && words[i - 1].eq_ignore_ascii_case("add") {
                i - 1
            } else {
                i
            }
        })?;
    let mut s = tidy(&words[..split].join(" "), DDL_KEYWORDS, style);
    let element_line = |el: &super::ddl::DdlElement| -> String {
        let head = t(el.head);
        let labels: Vec<String> = el.labels.iter().map(|l| t(l.span)).collect();
        match el.kind {
            ElementKind::Vertex if labels.len() <= 1 => {
                let one = std::iter::once(head.clone())
                    .chain(labels.clone())
                    .collect::<Vec<_>>()
                    .join(" ");
                if one.len() <= 100 {
                    return format!("{ind}{ind}{one}");
                }
                let mut l = format!("{ind}{ind}{head}");
                for x in labels {
                    l.push_str(&format!("\n{ind}{ind}{ind}{x}"));
                }
                l
            }
            _ => {
                let mut l = format!("{ind}{ind}{head}");
                for x in el.source.iter().chain(el.destination.iter()) {
                    l.push_str(&format!("\n{ind}{ind}{ind}{}", t(*x)));
                }
                for x in labels {
                    l.push_str(&format!("\n{ind}{ind}{ind}{x}"));
                }
                l
            }
        }
    };
    let lists = [
        (parsed.vertex_list, ElementKind::Vertex),
        (parsed.edge_list, ElementKind::Edge),
    ];
    let mut lists_sorted: Vec<(Span, ElementKind)> = lists
        .iter()
        .filter_map(|(s, k)| s.map(|s| (s, *k)))
        .collect();
    lists_sorted.sort_by_key(|(s, _)| s.start);
    let mut prev_end = head_end;
    for (i, (span, kind)) in lists_sorted.iter().enumerate() {
        // The keyword words between the previous list and this one.
        let kw_start = if i == 0 {
            header_kw_start(header, split)
        } else {
            prev_end + 1
        };
        let open = raw[..span.start].rfind('(')?;
        let kw = tidy(&raw[kw_start..open], DDL_KEYWORDS, style);
        s.push_str(&format!("\n{ind}{kw} (\n"));
        let els: Vec<String> = parsed
            .elements
            .iter()
            .filter(|e| e.kind == *kind && span.touches(e.span.start))
            .map(element_line)
            .collect();
        s.push_str(&els.join(",\n"));
        s.push_str(&format!("\n{ind})"));
        prev_end = span.end;
    }
    // Trailing clauses (Oracle OPTIONS (…)).
    let tail = raw[(prev_end + 1).min(raw.len())..].trim();
    if !tail.is_empty() {
        s.push_str(&format!("\n{ind}{}", tidy(tail, DDL_KEYWORDS, style)));
    }
    Some(s)
}

/// Byte offset in `header` where word number `split` starts.
fn header_kw_start(header: &str, split: usize) -> usize {
    let mut count = 0;
    let b = header.as_bytes();
    let mut i = 0;
    while i < b.len() {
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= b.len() {
            break;
        }
        if count == split {
            return i;
        }
        while i < b.len() && !b[i].is_ascii_whitespace() {
            i += 1;
        }
        count += 1;
    }
    header.len()
}

const CYPHER_CLAUSE_STARTS: &[&str] = &[
    "match", "optional", "where", "with", "return", "order", "skip", "limit", "unwind", "create",
    "merge", "set", "delete", "detach", "remove", "union", "call",
];

const CYPHER_KEYWORDS: &[&str] = &[
    "match",
    "optional",
    "where",
    "with",
    "return",
    "order",
    "by",
    "skip",
    "limit",
    "unwind",
    "create",
    "merge",
    "set",
    "delete",
    "detach",
    "remove",
    "union",
    "call",
    "yield",
    "as",
    "and",
    "or",
    "not",
    "xor",
    "distinct",
    "asc",
    "desc",
    "ascending",
    "descending",
    "in",
    "is",
    "null",
    "true",
    "false",
    "case",
    "when",
    "then",
    "else",
    "end",
    "exists",
    "contains",
    "starts",
    "ends",
];

/// One Cypher clause per line (`indent` before each continuation line).
fn format_cypher(raw: &str, indent: &str, style: &Style) -> Option<String> {
    if has_comment(raw) {
        return None;
    }
    let tidy_all = tidy(raw, CYPHER_KEYWORDS, style);
    // Break before clause keywords at depth 0.
    let b = tidy_all.as_bytes();
    let mut lines: Vec<String> = Vec::new();
    let mut start = 0;
    let mut depth = 0i32;
    let mut i = 0;
    let mut prev_word_end_lower = String::new();
    while i < b.len() {
        match b[i] {
            b'\'' | b'"' | b'`' => {
                let q = b[i];
                i += 1;
                while i < b.len() && b[i] != q {
                    if b[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
                i += 1;
                continue;
            }
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            c if is_word_byte(c) && (i == 0 || !is_word_byte(b[i - 1])) => {
                let s = i;
                while i < b.len() && is_word_byte(b[i]) {
                    i += 1;
                }
                let w = tidy_all[s..i].to_ascii_lowercase();
                // `OPTIONAL MATCH`, `DETACH DELETE` stay together.
                let glued = (w == "match" && prev_word_end_lower == "optional")
                    || (w == "delete" && prev_word_end_lower == "detach");
                if depth == 0 && s > start && CYPHER_CLAUSE_STARTS.contains(&w.as_str()) && !glued {
                    lines.push(tidy_all[start..s].trim().to_string());
                    start = s;
                }
                prev_word_end_lower = w;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    lines.push(tidy_all[start..].trim().to_string());
    Some(lines.join(&format!("\n{indent}")))
}

/// Re-lay the Cypher inside each AGE `cypher('g', $$ … $$)` body.
fn reflow_cypher_bodies(sql: &str, style: &Style) -> String {
    let sites = find_graph_sites(sql, Host::Sql(Dialect::Postgres));
    let mut out = String::with_capacity(sql.len());
    let mut at = 0;
    for site in sites.iter().filter(|s| s.kind == SiteKind::AgeCypher) {
        let body = site.body;
        if body.is_empty() || body.start < at {
            continue;
        }
        let raw = body.slice(sql);
        let line_start = sql[..site.span.start].rfind('\n').map_or(0, |i| i + 1);
        let base: String = sql[line_start..]
            .chars()
            .take_while(|c| c.is_whitespace())
            .collect();
        let inner = format!("{base}{}", style.indent);
        let Some(f) = format_cypher(raw, &inner, style).filter(|f| same_text(raw, f)) else {
            continue;
        };
        out.push_str(&sql[at..body.start]);
        out.push_str(&format!("\n{inner}{f}\n{base}"));
        at = body.end;
    }
    out.push_str(&sql[at..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_lang::sqlformat::format_sql;

    fn fmt(sql: &str, dialect: Dialect) -> String {
        format_sql_with_graphs(
            sql,
            &SqlFormattingPreferences::default(),
            None,
            Some(dialect),
        )
    }

    #[test]
    fn graph_table_is_laid_out_and_arrows_survive() {
        let sql = "select a_name,b_name from graph_table(social match (a is Person)  -[ e is Knows ]->  ( b is Person ) where a.id<b.id columns(a.name as a_name,b.name as b_name)) g where a_name like 'A%'";
        let out = fmt(sql, Dialect::Postgres);
        assert!(
            out.contains(
                "GRAPH_TABLE (social\n        MATCH (a IS Person)-[e IS Knows]->(b IS Person)\n        WHERE a.id<b.id\n        COLUMNS (a.name AS a_name, b.name AS b_name)\n    ) g"
            ) || out.contains("GRAPH_TABLE (social\n    MATCH (a IS Person)-[e IS Knows]->(b IS Person)"),
            "{out}"
        );
        assert!(out.contains("-[e IS Knows]->"), "{out}");
        assert!(out.to_ascii_uppercase().contains("SELECT"));
        assert!(same_text(sql, &out), "{out}");
        // Idempotent.
        assert_eq!(fmt(&out, Dialect::Postgres), out);
    }

    #[test]
    fn create_property_graph_layout() {
        let sql = "create property graph social vertex tables (person key (id) label Person properties (id,name), company key(id)) edge tables (knows key (id) source key (person_id) references person (id) destination key (other_id) references person (id) label Knows properties (since));";
        let out = fmt(sql, Dialect::Postgres);
        let expected = "CREATE PROPERTY GRAPH social
    VERTEX TABLES (
        person KEY (id) LABEL Person PROPERTIES (id, name),
        company KEY (id)
    )
    EDGE TABLES (
        knows KEY (id)
            SOURCE KEY (person_id) REFERENCES person (id)
            DESTINATION KEY (other_id) REFERENCES person (id)
            LABEL Knows PROPERTIES (since)
    );";
        assert_eq!(out, expected);
        assert_eq!(fmt(&out, Dialect::Postgres), out);
        // Mixed with ordinary SQL on both sides.
        let mixed = format!("select 1;\n{sql}\nselect 2");
        let out = fmt(&mixed, Dialect::Postgres);
        assert!(out.contains(expected), "{out}");
        assert!(out.starts_with("SELECT"), "{out}");
        assert!(out.trim_end().ends_with('2'), "{out}");
    }

    #[test]
    fn cypher_statement_one_clause_per_line() {
        let sql = "match (me:Person {name: 'Ana'})-[:FOLLOWS]->(f)-[:FOLLOWS]->(fof) where not (me)-[:FOLLOWS]->(fof) return fof.name, count(*) as n order by n desc limit 5";
        let out = fmt(sql, Dialect::Postgres);
        assert_eq!(
            out,
            "MATCH (me:Person {name: 'Ana'})-[:FOLLOWS]->(f)-[:FOLLOWS]->(fof)\nWHERE NOT (me)-[:FOLLOWS]->(fof)\nRETURN fof.name, count(*) AS n\nORDER BY n DESC\nLIMIT 5"
        );
    }

    #[test]
    fn age_body_and_sqlserver_match() {
        let sql = "select * from cypher('social', $$ match (a:Person)-[:KNOWS]->(b) return b.name $$) as (name agtype)";
        let out = fmt(sql, Dialect::Postgres);
        let lines: Vec<&str> = out.lines().map(str::trim).collect();
        let m = lines
            .iter()
            .position(|l| *l == "MATCH (a:Person)-[:KNOWS]->(b)")
            .expect(&out);
        assert_eq!(lines[m + 1], "RETURN b.name", "{out}");
        assert!(lines[m - 1].ends_with("$$"), "{out}");
        assert!(lines[m + 2].starts_with("$$)"), "{out}");
        assert!(out.starts_with("SELECT"), "{out}");
        assert!(same_text(sql, &out));
        let ms = "select p2.name from Person p1, friendOf f, Person p2 where match(p1-(f)->p2) and p1.name='Ana'";
        let out = fmt(ms, Dialect::SqlServer);
        assert!(out.contains("MATCH(p1-(f)->p2)"), "{out}");
        assert!(same_text(ms, &out), "{out}");
    }

    #[test]
    fn comments_and_broken_text_are_kept() {
        let sql = "select * from graph_table(g match (a) -- note\n -[e]->(b) columns (a.id)) x";
        let out = fmt(sql, Dialect::Postgres);
        assert!(
            out.contains("match (a) -- note\n -[e]->(b) columns (a.id))"),
            "{out}"
        );
        let broken = "create property graph g vertex tables (a, b";
        assert!(fmt(broken, Dialect::Postgres).contains("vertex tables (a, b"));
    }

    #[test]
    fn plain_sql_is_untouched_by_the_graph_layer() {
        let sql = "select a, b from t where x = 1";
        assert_eq!(
            fmt(sql, Dialect::Postgres),
            format_sql(sql, &SqlFormattingPreferences::default(), None)
        );
    }

    fn report(sql: &str, dialect: Dialect) -> FormatReport {
        format_sql_with_graphs_report(
            sql,
            &SqlFormattingPreferences::default(),
            None,
            Some(dialect),
        )
    }

    const GRAPH: &str = "select * from graph_table(g match (a)-[e]->(b) columns (a.id)) x";

    #[test]
    fn report_explains_a_decline_without_graph_syntax() {
        let r = report("select 'open", Dialect::Postgres);
        assert_eq!(r.output, "select 'open");
        assert!(matches!(
            r.declined,
            Some(FormatDecline::LexError { offset: 7, .. })
        ));
        let ok = report("select a from t", Dialect::Postgres);
        assert_eq!(ok.declined, None);
        assert_ne!(ok.output, "select a from t");
    }

    #[test]
    fn report_checks_the_limits_before_any_graph_work() {
        let limit = sqlly_lang::sqlformat::MAX_NESTING_DEPTH;
        let deep = format!(
            "{GRAPH};\nselect {}1{}",
            "(".repeat(limit + 1),
            ")".repeat(limit + 1)
        );
        let r = report(&deep, Dialect::Postgres);
        assert_eq!(r.output, deep);
        let Some(FormatDecline::TooDeep { depth, offset, .. }) = r.declined else {
            panic!("{:?}", r.declined);
        };
        assert_eq!(depth, limit + 1);
        assert_eq!(offset, deep.find("((").unwrap() + limit);

        let max = sqlly_lang::sqlformat::MAX_INPUT_BYTES;
        let big = format!("{GRAPH};\n{}", "select 1;\n".repeat(max / 10));
        let r = report(&big, Dialect::Postgres);
        assert_eq!(
            r.declined,
            Some(FormatDecline::TooLarge {
                bytes: big.len(),
                limit: max
            })
        );
        assert_eq!(r.output.len(), big.len());
    }

    #[test]
    fn a_declined_piece_is_reported_at_its_place_in_the_whole_script() {
        // The SQL formatter sees a placeholder where the GRAPH_TABLE call
        // was; the reported offset is still in the original text. The call
        // itself is still laid out.
        let sql = format!("{GRAPH} where y = 'open");
        let r = report(&sql, Dialect::Postgres);
        assert!(r.output.contains("MATCH (a)-[e]->(b)"), "{}", r.output);
        assert!(r.output.ends_with(") x where y = 'open"), "{}", r.output);
        assert_eq!(
            r.declined,
            Some(FormatDecline::LexError {
                kind: sqlly_lang::sqllex::LexErrorKind::UnterminatedString,
                offset: sql.find('\'').unwrap(),
            })
        );
    }

    #[test]
    fn a_partly_formatted_graph_script_still_reports_the_piece_it_kept() {
        // The DDL statement lays out; the broken SQL after it stays as is.
        let sql = "create property graph g vertex tables (person, city) edge tables (lives source key (pid) references person (id) destination key (cid) references city (id));\nselect 'open";
        let r = report(sql, Dialect::Postgres);
        assert_ne!(r.output, sql);
        assert!(r.output.ends_with("select 'open"), "{}", r.output);
        assert!(
            matches!(r.declined, Some(FormatDecline::LexError { offset, .. }) if offset == sql.find('\'').unwrap()),
            "{:?}",
            r.declined
        );
    }

    #[test]
    fn the_string_api_matches_the_report() {
        for sql in [GRAPH, "select 'open", "select a from t"] {
            assert_eq!(
                fmt(sql, Dialect::Postgres),
                report(sql, Dialect::Postgres).output
            );
        }
    }

    #[test]
    fn masked_offsets_map_back_around_placeholders() {
        // input: "ab" [graph 5 bytes] "cd"; masked: "ab" [token 3 bytes] "cd".
        let runs = [(0, 0, 2), (5, 7, 2)];
        assert_eq!(masked_to_input(&runs, 0), 0);
        assert_eq!(masked_to_input(&runs, 1), 1);
        // Inside the placeholder: the start of the graph call.
        assert_eq!(masked_to_input(&runs, 3), 2);
        assert_eq!(masked_to_input(&runs, 5), 7);
        assert_eq!(masked_to_input(&runs, 6), 8);
        let deep = FormatDecline::TooDeep {
            depth: 3,
            limit: 2,
            offset: 6,
        };
        assert_eq!(
            with_input_offset(deep, |o| masked_to_input(&runs, o)),
            FormatDecline::TooDeep {
                depth: 3,
                limit: 2,
                offset: 8
            }
        );
        assert_eq!(
            with_input_offset(FormatDecline::Empty, |_| 99),
            FormatDecline::Empty
        );
    }
}
