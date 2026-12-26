//! SQL into and out of program source: Toad's Make Code and Strip Code.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum CodeLanguage {
    #[default]
    PlSql,
    Java,
    CSharp,
    VisualBasic,
    JavaScript,
    Python,
}

impl CodeLanguage {
    pub const ALL: [Self; 6] = [
        Self::PlSql,
        Self::Java,
        Self::CSharp,
        Self::VisualBasic,
        Self::JavaScript,
        Self::Python,
    ];

    /// Product names: the same in every language.
    pub fn label(self) -> &'static str {
        match self {
            Self::PlSql => "PL/SQL",
            Self::Java => "Java",
            Self::CSharp => "C#",
            Self::VisualBasic => "Visual Basic",
            Self::JavaScript => "JavaScript",
            Self::Python => "Python",
        }
    }
}

/// `sql` as an assignment to a string variable. Line breaks are kept.
pub fn make_code(sql: &str, language: CodeLanguage) -> String {
    let sql = sql.replace("\r\n", "\n");
    let sql = sql.trim_matches('\n');
    match language {
        CodeLanguage::PlSql => format!("l_sql := {};", oracle_literal(sql)),
        CodeLanguage::Java => {
            let lines: Vec<&str> = sql.split('\n').collect();
            let last = lines.len() - 1;
            let parts: Vec<String> = lines
                .iter()
                .enumerate()
                .map(|(idx, line)| {
                    let newline = if idx == last { "" } else { "\\n" };
                    format!("\"{}{newline}\"", backslash_escape(line, '"'))
                })
                .collect();
            format!("String sql = {};", parts.join("\n    + "))
        }
        CodeLanguage::CSharp => format!("string sql = @\"{}\";", sql.replace('"', "\"\"")),
        CodeLanguage::VisualBasic => {
            let parts: Vec<String> = sql
                .split('\n')
                .map(|line| format!("\"{}\"", line.replace('"', "\"\"")))
                .collect();
            format!("Dim sql As String = {}", parts.join(" & vbLf & _\n    "))
        }
        CodeLanguage::JavaScript => format!(
            "const sql = `{}`;",
            backslash_escape(sql, '`').replace("${", "\\${")
        ),
        CodeLanguage::Python => format!("sql = \"\"\"{}\"\"\"", backslash_escape(sql, '"')),
    }
}

fn backslash_escape(text: &str, quote: char) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c == '\\' || c == quote {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// A q-quoted literal with a delimiter the text does not close early.
fn oracle_literal(sql: &str) -> String {
    for (open, close) in [
        ('[', ']'),
        ('{', '}'),
        ('<', '>'),
        ('(', ')'),
        ('!', '!'),
        ('~', '~'),
    ] {
        // The text's own last character must not pair with the final quote.
        if !sql.contains(&format!("{close}'")) && !sql.ends_with(close) {
            return format!("q'{open}{sql}{close}'");
        }
    }
    format!("'{}'", sql.replace('\'', "''"))
}

#[derive(Clone, Copy, PartialEq)]
enum Quoting {
    /// `\n`, `\"` and friends.
    Backslash,
    /// A doubled quote is one quote; nothing else is special.
    Doubled,
    /// Ends only at its closing text.
    Raw,
    /// Python's `r"…"`: a backslash stays, and so does a quote after it.
    RawBackslash,
    /// `"""` in code of an unknown language: a backslash may or may not be an
    /// escape.
    Unclear,
    /// `"""` in code that only looks like Java or Python: read like
    /// [`Self::Backslash`], unless C# would give other SQL.
    Inferred,
}

/// Why [`strip_code`] left the text alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StripRefusal {
    /// There is no string literal in it.
    NoString,
    /// It does not read as code that builds a string: plain SQL, or a string
    /// that never ends.
    NotCode,
    /// A `"""` string has a backslash, and nothing shows whether the language
    /// is one that reads it as an escape.
    UnclearEscapes,
}

#[derive(Debug, PartialEq)]
enum Piece {
    Text(String),
    Literal(String),
    Comment(String),
}

/// The SQL inside `code`: its string literals joined together. A variable
/// joined in becomes a bind (`:name`); comments and any other code become SQL
/// comments, so nothing disappears unseen. Only the name the string is
/// assigned to, or the call it is passed to, is left out.
pub fn strip_code(code: &str) -> Result<String, StripRefusal> {
    let code = code.replace("\r\n", "\n");
    let upper = code.to_ascii_uppercase();
    let basic = upper
        .lines()
        .any(|line| line.trim_start().starts_with("DIM "))
        || ["VBCRLF", "VBLF", "VBNEWLINE", "& _"]
            .iter()
            .any(|mark| upper.contains(mark));
    let first = first_quote(&code, basic).ok_or(StripRefusal::NoString)?;
    let before = upper[..first].replace("=>", "");
    let quote = code[first..].chars().next();
    let oracle = quote == Some('\'')
        && (before.contains(":=")
            || ["IMMEDIATE", "FOR", "FOR Q", "IMMEDIATE Q"]
                .iter()
                .any(|end| before.trim_end().ends_with(end))
            || (!before.contains('=') && code.contains("||")));
    let language = if oracle {
        Reading::Oracle
    } else if basic && quote == Some('"') {
        Reading::VisualBasic
    } else {
        Reading::CLike {
            triple: triple_owner(&code),
        }
    };
    let pieces = pieces(&code, language)?;
    let at = pieces
        .iter()
        .position(|piece| matches!(piece, Piece::Literal(_)))
        .ok_or(StripRefusal::NoString)?;
    let (head, body) = pieces.split_at(at);
    let mut out = String::new();
    let name = open_with(head, &mut out)?;
    let mut gap: Vec<&Piece> = Vec::new();
    for piece in body {
        let Piece::Literal(text) = piece else {
            gap.push(piece);
            continue;
        };
        if !joins(&gap) {
            return Err(StripRefusal::NotCode);
        }
        write_gap(&gap, &name, &mut out);
        gap.clear();
        out.push_str(text);
    }
    write_gap(&gap, &name, &mut out);
    let mut parts = out.split(BIND_END);
    let mut sql = parts.next().unwrap_or_default().to_string();
    for part in parts {
        // `:year` and `_sales` must not read as one name.
        if part.starts_with(is_word) {
            sql.push(' ');
        }
        sql.push_str(part);
    }
    Ok(sql)
}

/// Marks where a bind ends until the whole text is known.
const BIND_END: char = '\0';

/// How string literals and comments are read.
#[derive(Clone, Copy, PartialEq)]
enum Reading {
    Oracle,
    VisualBasic,
    /// Java, C#, JavaScript and Python. `triple` is the one whose `"""` it is.
    CLike {
        triple: Option<TripleOwner>,
    },
}

/// The languages with `"""` strings. C# reads a backslash in one as itself,
/// the others as an escape.
#[derive(Clone, Copy, PartialEq, Debug)]
enum TripleOwner {
    CSharp,
    /// Goes by `String x =`, which C# allows too.
    Java,
    Python,
    /// Goes by a bare `x =` without `;`, which can be cut out of C#.
    LikelyPython,
}

/// Which language `code` is, going by its code alone: words in comments and
/// strings prove nothing. `None` when it does not show.
fn triple_owner(code: &str) -> Option<TripleOwner> {
    // Where a string ends can depend on the answer, so both ways must agree.
    let owners: Vec<_> = [TripleOwner::CSharp, TripleOwner::Python]
        .into_iter()
        .filter_map(|triple| {
            let language = Reading::CLike {
                triple: Some(triple),
            };
            Some(owner_by_code(&pieces(code, language).ok()?))
        })
        .collect();
    let first = *owners.first()?;
    owners
        .iter()
        .all(|owner| *owner == first)
        .then_some(first)?
}

fn owner_by_code(pieces: &[Piece]) -> Option<TripleOwner> {
    let texts = || {
        pieces.iter().enumerate().filter_map(|(at, piece)| {
            let Piece::Text(text) = piece else {
                return None;
            };
            Some((text, matches!(pieces.get(at + 1), Some(Piece::Literal(_)))))
        })
    };
    // `string sql =` declares in C#, `String sql =` in Java.
    let declares = |kind: &str| {
        texts().any(|(text, _)| {
            text.split([';', '\n', '{', '(']).any(|statement| {
                let Some((left, _)) = statement.split_once('=') else {
                    return false;
                };
                let mut words = left.split_whitespace().rev();
                words.next().is_some_and(|name| name.chars().all(is_word))
                    && words.next().map(|word| word.trim_end_matches('?')) == Some(kind)
            })
        })
    };
    if declares("string") {
        return Some(TripleOwner::CSharp);
    }
    if declares("String") {
        return Some(TripleOwner::Java);
    }
    // C# and Java end statements with `;`. Python assigns to a bare name, and
    // only Python has `def name():` lines.
    let assigns = texts().any(|(text, before_string)| {
        let line = text.rsplit('\n').next().unwrap_or_default().trim();
        before_string
            && line
                .strip_suffix('=')
                .map(|name| name.trim_end_matches('+').trim_end())
                .is_some_and(|name| !name.is_empty() && name.chars().all(is_word))
    });
    let defines = texts().any(|(text, _)| {
        text.lines().any(|line| {
            let line = line.trim();
            line.starts_with("def ") && line.ends_with(':')
        })
    });
    let ends = texts().any(|(text, _)| text.contains(';'));
    match (ends, defines, assigns) {
        (false, true, _) => Some(TripleOwner::Python),
        (false, false, true) => Some(TripleOwner::LikelyPython),
        _ => None,
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '$' | '#')
}

/// Where a comment at the start of `text` ends, and what it says.
fn comment(text: &str, line_marks: &[&str]) -> Option<(usize, String)> {
    if let Some(rest) = text.strip_prefix("/*") {
        let end = rest.find("*/")?;
        return Some((end + 4, rest[..end].trim().to_string()));
    }
    let mark = line_marks.iter().find(|mark| text.starts_with(**mark))?;
    let end = text.find('\n').unwrap_or(text.len());
    Some((end, text[mark.len()..end].trim().to_string()))
}

/// The first quote that is not inside a comment of any of the languages.
fn first_quote(code: &str, basic: bool) -> Option<usize> {
    let marks: &[&str] = if basic { &["'"] } else { &["--", "//", "#"] };
    let mut at = 0;
    while let Some(c) = code[at..].chars().next() {
        if let Some((used, _)) = comment(&code[at..], marks) {
            at += used;
        } else if matches!(c, '"' | '\'' | '`') {
            return Some(at);
        } else {
            at += c.len_utf8();
        }
    }
    None
}

/// Fails when a literal never ends (the text was misread) or cannot be read
/// for certain.
fn pieces(code: &str, language: Reading) -> Result<Vec<Piece>, StripRefusal> {
    let marks: &[&str] = match language {
        Reading::Oracle => &["--"],
        Reading::VisualBasic => &["'"],
        Reading::CLike { .. } => &["//", "#"],
    };
    let (mut out, mut text, mut rest) = (Vec::new(), String::new(), code);
    let end_text = |text: &mut String, out: &mut Vec<Piece>| {
        if !text.is_empty() {
            out.push(Piece::Text(std::mem::take(text)));
        }
    };
    while let Some(c) = rest.chars().next() {
        if let Some((used, words)) = comment(rest, marks) {
            end_text(&mut text, &mut out);
            out.push(Piece::Comment(words));
            rest = &rest[used..];
            continue;
        }
        // The `q` of a name such as `seq` opens no literal.
        let in_word = is_word(c) && text.ends_with(is_word);
        let Some((skip, close, quoting)) = opening(rest, language).filter(|_| !in_word) else {
            text.push(c);
            rest = &rest[c.len_utf8()..];
            continue;
        };
        let (value, used) = literal(&rest[skip..], &close, quoting).ok_or(StripRefusal::NotCode)?;
        let doubtful = match quoting {
            Quoting::Unclear => value.contains('\\'),
            Quoting::Inferred => has_doubtful_escape(&rest[skip..skip + used]),
            _ => false,
        };
        if doubtful {
            return Err(StripRefusal::UnclearEscapes);
        }
        end_text(&mut text, &mut out);
        out.push(Piece::Literal(value));
        rest = &rest[skip + used..];
    }
    end_text(&mut text, &mut out);
    Ok(out)
}

/// Whether text has a backslash that is likely to be meant as one, as in
/// `C:\reports\`: before a letter, a digit or a single quote. `\\`, `\"` and
/// one at the end of a line are what Java and Python code needs.
fn has_doubtful_escape(text: &str) -> bool {
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\\'
            && chars
                .next()
                .is_some_and(|next| next.is_alphanumeric() || matches!(next, '\'' | '`'))
        {
            return true;
        }
    }
    false
}

/// What a line means that ends where a string starts: the variable it is
/// assigned to. Writes the code before that line, and anything joined in
/// front of the string.
fn open_with(head: &[Piece], out: &mut String) -> Result<String, StripRefusal> {
    const SQL: [&str; 28] = [
        "SELECT", "INSERT", "UPDATE", "DELETE", "MERGE", "WITH", "CREATE", "ALTER", "DROP",
        "TRUNCATE", "GRANT", "REVOKE", "EXEC", "CALL", "EXPLAIN", "COMMENT", "FROM", "WHERE",
        "AND", "OR", "SET", "VALUES", "ON", "HAVING", "ORDER", "GROUP", "JOIN", "WHEN",
    ];
    let mut lines: Vec<String> = Vec::new();
    for piece in head {
        match piece {
            Piece::Comment(words) => lines.push(sql_comment(words)),
            Piece::Text(text) => lines.extend(
                text.split_inclusive([';', '\n'])
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                    .map(str::to_string),
            ),
            Piece::Literal(_) => {}
        }
    }
    let at = lines.iter().rposition(|line| !line.starts_with("/*"));
    let opening = at.map(|at| lines.remove(at)).unwrap_or_default();
    let assigned = |line: &str| line.trim_end().ends_with('=');
    for line in lines.iter().chain([&opening]) {
        let first: String = line
            .trim_start_matches(|c: char| !is_word(c))
            .chars()
            .take_while(|c| is_word(*c))
            .collect();
        // `update = "…"` assigns to a variable of that name.
        let named = line.split_whitespace().count() == 2 && assigned(line);
        if SQL.contains(&first.to_ascii_uppercase().as_str()) && !named && !line.starts_with("/*") {
            return Err(StripRefusal::NotCode);
        }
    }
    for line in lines {
        let line = if line.starts_with("/*") {
            line
        } else {
            sql_comment(&line)
        };
        out.push_str(&line);
        out.push('\n');
    }
    // What the string is given to ends at the last `=`, `(` or keyword.
    let start = opening.rfind(['=', '(']).map_or(0, |at| at + 1);
    let (target, joined) = opening.split_at(start);
    let upper = joined.to_ascii_uppercase();
    let words: Vec<&str> = upper.split_whitespace().collect();
    if words
        .last()
        .is_some_and(|last| matches!(*last, "RETURN" | "IMMEDIATE" | "FOR"))
    {
        let plain = target.is_empty()
            && matches!(
                words[..],
                ["RETURN"] | ["EXECUTE", "IMMEDIATE"] | ["OPEN", _, "FOR"]
            );
        if !plain {
            out.push_str(&sql_comment(&opening));
            out.push('\n');
        }
        return Ok(String::new());
    }
    if let Some(before) = beside_target(target) {
        out.push_str(&sql_comment(before));
        out.push('\n');
    }
    if words.is_empty() {
        // Nothing stands between it and the string.
    } else if joined.trim_end().ends_with(['+', '&', '|']) {
        out.push_str(&between(joined));
    } else {
        return Err(StripRefusal::NotCode);
    }
    Ok(target
        .trim_end_matches(|c: char| !is_word(c))
        .rsplit(|c: char| !is_word(c))
        .next()
        .unwrap_or_default()
        .to_string())
}

/// What stands in front of the variable or call a string goes to, when it is
/// more than a declaration: `if (active)` in `if (active) sql =`.
fn beside_target(target: &str) -> Option<&str> {
    const FLOW: [&str; 20] = [
        "IF", "ELSE", "ELIF", "ELSIF", "ELSEIF", "FOR", "FOREACH", "WHILE", "WHEN", "THEN", "CASE",
        "DEFAULT", "SWITCH", "DO", "TRY", "LOOP", "BEGIN", "UNLESS", "UNTIL", "RETURN",
    ];
    let name_end = target.trim_end_matches(|c: char| !is_word(c)).len();
    let before = target[..name_end].trim_end_matches(is_word).trim();
    let declares = before
        .chars()
        .all(|c| is_word(c) || c.is_whitespace() || ".:<>[]@?&*".contains(c))
        && !before
            .split(|c: char| !is_word(c))
            .any(|word| FLOW.contains(&word.to_ascii_uppercase().as_str()));
    (!declares && before.contains(is_word)).then_some(before)
}

/// Whether code between two strings can join them: an operator, a new
/// statement, or nothing at all.
fn joins(gap: &[&Piece]) -> bool {
    let text: String = gap
        .iter()
        .map(|piece| match piece {
            Piece::Text(text) => text.as_str(),
            _ => " ",
        })
        .collect();
    text.trim().is_empty() || text.contains(['+', '&', '|', ';', ',', '\n'])
}

fn write_gap(gap: &[&Piece], name: &str, out: &mut String) {
    for piece in gap {
        match piece {
            Piece::Comment(words) => out.push_str(&sql_comment(words)),
            Piece::Text(text) => {
                for line in text.split([';', '\n']) {
                    out.push_str(&if adds_to(line, name) {
                        String::new()
                    } else if line.contains('=') {
                        // Another assignment.
                        sql_comment(line)
                    } else {
                        between(line)
                    });
                }
            }
            Piece::Literal(_) => {}
        }
    }
}

/// `sql += `, or `sql := sql ||`: more of the same string.
fn adds_to(line: &str, name: &str) -> bool {
    let is_name = |text: &str| !name.is_empty() && text.trim().eq_ignore_ascii_case(name);
    let line = line.trim();
    if let Some(left) = line.strip_suffix("+=").or_else(|| line.strip_suffix("&=")) {
        return is_name(left);
    }
    let Some((left, right)) = line.split_once('=') else {
        return false;
    };
    let right = right.trim_end_matches(['+', '&', '|']);
    is_name(left.trim_end_matches(':')) && (is_name(right) || right.trim().is_empty())
}

fn sql_comment(words: &str) -> String {
    format!("/* {} */", words.trim().replace("*/", "* /"))
}

/// The string literal starting at `text`: length of its opening with any
/// prefix, its closing text and how quotes are escaped.
fn opening(text: &str, language: Reading) -> Option<(usize, String, Quoting)> {
    // A prefix has at most two letters.
    let (quote_at, _) = text
        .char_indices()
        .take(3)
        .find(|(_, c)| matches!(c, '"' | '\'' | '`'))?;
    let prefix = text[..quote_at].to_ascii_lowercase();
    let literal = &text[quote_at..];
    let quote = literal.chars().next()?;
    match language {
        Reading::Oracle if quote == '\'' => match prefix.as_str() {
            "q" | "nq" => {
                let open = literal[1..].chars().next()?;
                let close = match open {
                    '[' => ']',
                    '{' => '}',
                    '<' => '>',
                    '(' => ')',
                    other => other,
                };
                Some((
                    quote_at + 1 + open.len_utf8(),
                    format!("{close}'"),
                    Quoting::Raw,
                ))
            }
            "" | "n" => Some((quote_at + 1, "'".into(), Quoting::Doubled)),
            _ => None,
        },
        Reading::VisualBasic if quote == '"' && matches!(prefix.as_str(), "" | "$") => {
            Some((quote_at + 1, "\"".into(), Quoting::Doubled))
        }
        Reading::CLike { triple: owner } => {
            let verbatim = matches!(prefix.as_str(), "@" | "$@" | "@$") && quote == '"';
            let raw = matches!(prefix.as_str(), "r" | "rf" | "fr" | "rb" | "br");
            if !verbatim && !raw && !matches!(prefix.as_str(), "" | "f" | "b" | "u" | "$") {
                return None;
            }
            let triple = quote.to_string().repeat(3);
            if !verbatim && quote != '`' && literal.starts_with(&triple) {
                // Java's text starts on the line after the quotes.
                let own_line = literal[3..]
                    .split('\n')
                    .next()
                    .is_some_and(|rest| rest.trim().is_empty());
                let quoting = match (prefix.as_str(), owner) {
                    _ if raw => Quoting::RawBackslash,
                    ("$", _) => Quoting::Raw,
                    // Only Python has these prefixes, and `'''`.
                    ("f" | "b" | "u", _) => Quoting::Backslash,
                    _ if quote == '\'' => Quoting::Backslash,
                    (_, Some(TripleOwner::CSharp)) => Quoting::Raw,
                    (_, Some(TripleOwner::Python)) => Quoting::Backslash,
                    (_, Some(TripleOwner::LikelyPython)) => Quoting::Inferred,
                    (_, Some(TripleOwner::Java)) if own_line => Quoting::Inferred,
                    _ => Quoting::Unclear,
                };
                return Some((quote_at + 3, triple, quoting));
            }
            let quoting = if verbatim {
                Quoting::Doubled
            } else if raw {
                Quoting::RawBackslash
            } else {
                Quoting::Backslash
            };
            Some((quote_at + 1, quote.to_string(), quoting))
        }
        _ => None,
    }
}

/// The literal's text and how many bytes it used, closing included. `None`
/// when it is never closed.
fn literal(text: &str, close: &str, quoting: Quoting) -> Option<(String, usize)> {
    let mut out = String::new();
    let mut at = 0;
    while let Some(c) = text[at..].chars().next() {
        if quoting == Quoting::Doubled && text[at..].starts_with(&close.repeat(2)) {
            out.push_str(close);
            at += close.len() * 2;
            continue;
        }
        if text[at..].starts_with(close) {
            return Some((out, at + close.len()));
        }
        at += c.len_utf8();
        if quoting == Quoting::RawBackslash && c == '\\' {
            out.push(c);
            let escaped = text[at..].chars().next()?;
            out.push(escaped);
            at += escaped.len_utf8();
        } else if matches!(quoting, Quoting::Backslash | Quoting::Inferred) && c == '\\' {
            let Some(escaped) = text[at..].chars().next() else {
                break;
            };
            at += escaped.len_utf8();
            match escaped {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' | '\n' => {}
                '\\' | '"' | '\'' | '`' => out.push(escaped),
                '$' if close == "`" => out.push('$'),
                // Not an escape in every language: `'\d+'` is a pattern.
                other => out.extend(['\\', other]),
            }
        } else {
            out.push(c);
        }
    }
    None
}

/// One line of a concatenation as SQL, without operators and `append(` calls.
fn between(line: &str) -> String {
    let mut out = String::new();
    for part in line.split(['+', '&', '|']) {
        let part = part.trim().trim_start_matches([')', ',']).trim();
        let lower = part.to_ascii_lowercase();
        // `_` and `\` continue the line; the rest closes a call.
        if part
            .chars()
            .all(|c| matches!(c, '_' | '\\' | '.' | ')' | '/'))
            || lower.ends_with("append(")
        {
            continue;
        }
        match lower.as_str() {
            "vbcrlf" | "vblf" | "vbnewline" | "chr(10)" | "environment.newline" => out.push('\n'),
            "chr(13)" => {}
            _ if lower.ends_with("appendline(") => out.push('\n'),
            _ if part.parse::<f64>().is_ok() => out.push_str(part),
            _ if part.chars().all(|c| c.is_alphanumeric() || c == '_') => {
                out.push(':');
                out.push_str(part);
                out.push(BIND_END);
            }
            _ => out.push_str(&sql_comment(part)),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const NASTY: &[&str] = &[
        "SELECT 1 FROM dual",
        "SELECT a,\n       b\nFROM t\nWHERE c = 'it''s' AND d = \"Mixed\"",
        "SELECT '\\' || q'[x]' || '`${y}`' FROM t",
        "SELECT ']'' }'' >'' )'' !'' ~''' FROM t",
        "SELECT 'end]'",
        "SELECT arr[1]",
        "SELECT 'zażółć 日本' FROM \"表\"\n\nWHERE x = 1",
        "SELECT \"\"\"\" FROM t WHERE a = 'C:\\new\\table'",
    ];

    #[test]
    fn every_language_gives_the_sql_back() {
        for sql in NASTY {
            for language in CodeLanguage::ALL {
                let code = make_code(sql, language);
                assert_eq!(
                    strip_code(&code).as_deref(),
                    Ok(*sql),
                    "{language:?}\n{code}"
                );
            }
        }
    }

    #[test]
    fn code_reads_like_the_language() {
        assert_eq!(
            make_code("SELECT a\nFROM t", CodeLanguage::Java),
            "String sql = \"SELECT a\\n\"\n    + \"FROM t\";"
        );
        assert_eq!(
            make_code("SELECT ']'", CodeLanguage::PlSql),
            "l_sql := q'{SELECT ']'}';"
        );
    }

    #[test]
    fn variables_become_binds_and_never_vanish() {
        assert_eq!(
            strip_code("String q = \"SELECT * FROM t WHERE id = \" + id + \" AND x = 1\";")
                .unwrap(),
            "SELECT * FROM t WHERE id = :id AND x = 1"
        );
        assert_eq!(
            strip_code("q = \"WHERE id = \" + order.getId();").unwrap(),
            "WHERE id = /* order.getId() */"
        );
        assert_eq!(
            strip_code("l_sql := 'SELECT ' || l_cols || ' FROM t';").unwrap(),
            "SELECT :l_cols FROM t"
        );
    }

    #[test]
    fn append_calls_are_joined() {
        let code = "sb.append(\"SELECT a \");\nsb.append(\"FROM t\");";
        assert_eq!(strip_code(code).unwrap(), "SELECT a FROM t");
    }

    #[test]
    fn text_without_a_literal_is_left_alone() {
        assert_eq!(strip_code("SELECT a FROM t"), Err(StripRefusal::NoString));
        for end in 0..60 {
            let code = "String s = \"a\\\" + b\" + c + @\"d\"\"e\"; q'[x";
            if let Some(cut) = code.get(..end) {
                let _ = strip_code(cut);
            }
        }
    }

    fn strip(code: &str) -> String {
        strip_code(code).unwrap_or_else(|refusal| panic!("{refusal:?}: {code}"))
    }

    #[test]
    fn what_stands_around_the_strings_is_kept() {
        for (code, sql) in [
            ("q = \"WHERE id = \" +\n    id;", "WHERE id = :id"),
            ("q = prefix + \"FROM t\";", ":prefix FROM t"),
            ("q = \"a \" + f + \" b\";", "a :f b"),
            ("q = f\"a {x}\"", "a {x}"),
            ("q = \"LIMIT \" + 5 + \" ROWS\";", "LIMIT 5 ROWS"),
            (
                "-- it's here\nl_sql := 'SELECT 1' -- isn't it\n || ' FROM dual';",
                "/* it's here */\nSELECT 1/* isn't it */ FROM dual",
            ),
            (
                "String s = \"SELECT a \" // the user's key\n + \"FROM t\";",
                "SELECT a /* the user's key */FROM t",
            ),
            (
                "' the user's list\nDim s As String = \"SELECT a\" & vbLf & _\n \"FROM t\"",
                "/* the user's list */\nSELECT a\nFROM t",
            ),
            ("s = \"a \";\ns += \"b \";\ns = s + \"c\";", "a b c"),
            ("l := 'a ';\nl := l || 'b';", "a b"),
            (
                "int n = 5;\nString s = \"a\";\nrun(s, n);",
                "/* int n = 5; */\na/* run(s, n) */",
            ),
            ("EXECUTE IMMEDIATE 'DROP TABLE t';", "DROP TABLE t"),
            ("cur.execute(\"SELECT 1\", args)", "SELECT 1/* args) */"),
        ] {
            assert_eq!(strip(code), sql, "{code}");
        }
    }

    #[test]
    fn backslashes_survive() {
        for (code, sql) in [
            (r#"sql = r"a \d+ \"b\" \n""#, r#"a \d+ \"b\" \n"#),
            (r"sql = rf'''x \w {y}'''", r"x \w {y}"),
            (r"sql = R'\s'", r"\s"),
            (r"sql = '\d+ \\w'", r"\d+ \w"),
            (r#"string s = @"C:\new ""x""";"#, r#"C:\new "x""#),
            (r#"string s = $@"C:\{n}";"#, r"C:\{n}"),
            (r#"string s = @$"C:\{n}";"#, r"C:\{n}"),
            (r#"string s = """a \n b""";"#, r"a \n b"),
            ("const s = `a \\${b}`;", "a ${b}"),
            ("l := nq'[it's]' || N'b';", "it'sb"),
        ] {
            assert_eq!(strip(code), sql, "{code}");
        }
    }

    /// Only code that shows its language decides what a backslash in `"""`
    /// means. Anything else is refused, never guessed.
    #[test]
    fn backslashes_in_triple_quotes_need_a_known_language() {
        let path = r"SELECT 'C:\reports\new'";
        let quoted = format!("\"\"\"{path}\"\"\"");
        for code in [
            format!("string sql = {quoted};"),
            format!("private const string Sql = {quoted};"),
            format!("string? sql = {quoted};"),
            format!("cmd.CommandText = ${quoted};"),
            format!("string a = \"x\";\ncmd.CommandText = {quoted};"),
        ] {
            let sql = strip(&code);
            assert!(sql.ends_with(path), "{code}\n{sql}");
        }
        for code in [
            format!("var sql = {quoted};"),
            format!("cmd.CommandText = {quoted};"),
            format!("sql = {quoted};"),
            format!("Run({quoted});"),
            format!("cur.execute({quoted})"),
            format!("val sql = {quoted}"),
            format!("// a string sql = x\nvar sql = {quoted};"),
            format!("log(\"string sql = \"); var sql = {quoted};"),
            format!("import string\ncur.execute({quoted})"),
            // Java's text cannot start on this line.
            format!("String sql = {quoted};"),
            quoted.clone(),
            // C# without its semicolon, and a line of an object initializer.
            format!("sql = {quoted}"),
            format!("CommandText = {quoted},"),
            "sql = \"\"\"SELECT 'C:\\' FROM t\"\"\"".to_string(),
            "import string\nsql = \"\"\"a\\tb\"\"\"".to_string(),
        ] {
            assert_eq!(
                strip_code(&code),
                Err(StripRefusal::UnclearEscapes),
                "{code}"
            );
        }
        for code in [
            "def q():\n    # a string sql = x\n    sql = \"\"\"a\\tb\"\"\"",
            "import string\nsql = u\"\"\"a\\tb\"\"\"",
            "def q(string):\n    return \"\"\"a\\tb\"\"\"",
            "cur.execute(f\"\"\"a\\tb\"\"\")",
        ] {
            let sql = strip(code);
            assert!(sql.contains("a\tb"), "{code}\n{sql}");
        }
        // Escapes that Java and Python code cannot do without.
        for (code, sql) in [
            (
                "// a string\nString s = \"\"\"\nSELECT '\\\\', \\\"a\\\" \\\nFROM t\"\"\";",
                "/* a string */\n\nSELECT '\\', \"a\" FROM t",
            ),
            (
                "sql = \"\"\"SELECT 'C:\\\\new', \\\"a\\\" \\\nFROM t\"\"\"",
                "SELECT 'C:\\new', \"a\" FROM t",
            ),
        ] {
            assert_eq!(strip(code), sql, "{code}");
        }
        // Without a backslash every language reads the same.
        assert_eq!(strip("var sql = \"\"\"SELECT 1\"\"\";"), "SELECT 1");
    }

    /// C# may write `String` as well.
    #[test]
    fn a_path_in_a_java_like_text_block_is_refused() {
        let code = "String sql = \"\"\"\n    SELECT 'C:\\reports\\new'\n    \"\"\";";
        assert_eq!(strip_code(code), Err(StripRefusal::UnclearEscapes));
    }

    #[test]
    fn code_in_front_of_the_variable_is_kept() {
        for (code, sql) in [
            (
                "if (active) sql = \"SELECT 1\";",
                "/* if (active) */\nSELECT 1",
            ),
            ("else sql = \"SELECT 1\";", "/* else */\nSELECT 1"),
            (
                "IF a = 1 THEN l_sql := 'SELECT 1';",
                "/* IF a = 1 THEN */\nSELECT 1",
            ),
            (
                "if x then execute immediate 'DROP TABLE t';",
                "/* if x then execute immediate */\nDROP TABLE t",
            ),
            (
                "if (a) return \"SELECT 1\";",
                "/* if (a) return */\nSELECT 1",
            ),
            ("return \"SELECT 1\";", "SELECT 1"),
            ("OPEN c FOR 'SELECT 1';", "SELECT 1"),
            (
                "private static final String SQL = \"SELECT 1\";",
                "SELECT 1",
            ),
            ("const sql: string = \"SELECT 1\";", "SELECT 1"),
        ] {
            assert_eq!(strip(code), sql, "{code}");
        }
    }

    #[test]
    fn a_bind_keeps_its_own_name() {
        assert_eq!(
            strip("sql = \"SELECT * FROM t_\" + year + \"_sales\";"),
            "SELECT * FROM t_:year _sales"
        );
        assert_eq!(strip("sql = \"SELECT a\" + \"b\";"), "SELECT ab");
    }

    #[test]
    fn plain_sql_is_refused() {
        for sql in [
            "SELECT a FROM t WHERE b = 'x'",
            "SELECT a, b FROM t;\n\nUPDATE t SET a = 'x' WHERE b = 2;",
            "-- list\nSELECT 'a' || b FROM t",
            "INSERT INTO t VALUES ('a', 'b')",
            "WHERE a = 'x' AND b = 'y'",
            "a = 'x' AND b = 'y'",
            "SELECT \"Mixed\" FROM t",
            "CREATE TABLE t (a VARCHAR2(9) DEFAULT 'x')",
            "l_x NUMBER;\nSELECT 'a' INTO l_y FROM dual;",
            "String s = \"never closed",
        ] {
            assert_eq!(strip_code(sql), Err(StripRefusal::NotCode), "{sql}");
        }
    }

    /// Whatever is put between and after the strings, each word of it is in
    /// the answer.
    #[test]
    fn nothing_disappears_without_being_reported() {
        let joins = [" + ", " +\n  ", "\n + ", " /* c1 */ + ", " + // c1's\n "];
        let parts = [
            "alpha",
            "f",
            "beta.gamma()",
            "delta[1]",
            "\"SELECT eps \"",
            "7",
            "(zeta == null ? eta : theta)",
        ];
        let words = |text: &str| -> Vec<String> {
            text.split(|c: char| !c.is_alphabetic())
                .filter(|word| !word.is_empty())
                .map(str::to_string)
                .collect()
        };
        for a in parts {
            for b in parts {
                for join in joins {
                    for end in ["", ";", ";\nrun(sql);", "\n\n"] {
                        for start in ["sql = \"SELECT x \"", "sql = first + \"SELECT x \""] {
                            let code = format!("{start}{join}{a}{join}{b}{end}");
                            let out = strip(&code);
                            // A number joins its neighbours, as in the program.
                            let sevens = |text: &str| text.matches('7').count();
                            assert_eq!(sevens(&out), sevens(&code), "{code}\n--\n{out}");
                            let mut have = words(&out);
                            for word in words(&code).into_iter().skip(1) {
                                let at = have.iter().position(|w| *w == word);
                                let at = at.unwrap_or_else(|| {
                                    panic!("{word} is missing\n{code}\n--\n{out}")
                                });
                                have.remove(at);
                            }
                        }
                    }
                }
            }
        }
    }

    /// SQL taken out of program code meets the same SELECT-only check as typed
    /// SQL, and the comments put around it hide nothing.
    #[test]
    fn stripped_sql_is_still_checked_on_a_select_only_connection() {
        use crate::query::safety::classify_select_only_for;
        use sqlly_core::DatabaseType::Oracle;
        for (sql, reads) in [
            ("SELECT id FROM t WHERE id = 1", true),
            ("DELETE FROM t WHERE id = 1", false),
            ("DROP TABLE t", false),
            ("BEGIN app.pkg.run; END;", false),
            ("BEGIN NULL; END;", false),
            ("ALTER PACKAGE app.pkg COMPILE DEBUG BODY", false),
            ("SELECT s.NEXTVAL FROM dual", false),
            ("SELECT UTL_HTTP.REQUEST('http://x') FROM dual", false),
        ] {
            for language in CodeLanguage::ALL {
                let code = make_code(sql, language);
                let out = strip(&code);
                let class = classify_select_only_for(Oracle, &out);
                assert_eq!(class.select_only, reads, "{language:?}\n{code}\n--\n{out}");
                let after = format!("{code}\nrun(sql); // SELECT */ 1");
                if let Ok(out) = strip_code(&after) {
                    let class = classify_select_only_for(Oracle, &out);
                    assert!(
                        reads || !class.select_only,
                        "{language:?}\n{after}\n--\n{out}"
                    );
                }
            }
        }
    }
}
