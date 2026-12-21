//! The formatter's reading of a script: [`StrictLexer`] plus the text real
//! scripts carry that is not SQL the server parses — client-tool commands
//! and templating. Each is one token the formatter keeps byte for byte, so a
//! script that uses them still formats instead of being refused whole:
//!
//! - dbt / Jinja, every dialect: `{{ … }}` is a [`StringShape::Verbatim`]
//!   value; `{% … %}` and `{# … #}` are [`CommentShape::Template`] tokens,
//!   laid out like block comments, and so is a `{{ … }}` alone on its line
//!   between statements (`{{ config(…) }}`). No dialect has `{{`, `{%` or
//!   `{#` outside a string or comment.
//! - sqlcmd, SQL Server: `$(var)` (with any name characters written against
//!   it, `db_$(env)`) is a verbatim value; a `:r`, `:setvar`, `:on error`,
//!   `:connect` … or `!!` line is a [`CommentShape::ClientLine`] kept on a
//!   line of its own.
//! - psql, PostgreSQL: a line starting with `\` is a client line, and so
//!   are the data rows after `COPY … FROM stdin;` (or a `\copy … from
//!   stdin` line) up to their `\.` line; `:'var'`, `:"var"` and `:{?var}`
//!   interpolations are verbatim values.
//! - Snowflake stages, PostgreSQL rules (which Snowflake is read with):
//!   `@stage`, `@~/path`, `@%table`, `@db.schema.stage/dir/file.csv` are
//!   verbatim values, and so is the unquoted `file:///tmp/x.csv` of a
//!   `PUT` / `GET`.
//!
//! Strings, quoted names and comments are read by the lexer first, so none
//! of this is ever looked for inside them.

use crate::sqllex::{
    CommentShape, ParamStyle, StrictLexer, StringShape, Token, TokenKind, is_ident_continue,
    is_ident_start,
};
use crate::sqlmodel::{Dialect, Span};

/// The sqlcmd commands a `:` line may start with.
const SQLCMD_COMMANDS: &[&str] = &[
    "r",
    "setvar",
    "on",
    "connect",
    "out",
    "error",
    "perftrace",
    "listvar",
    "serverlist",
    "list",
    "reset",
    "ed",
    "help",
    "quit",
    "exit",
    "xml",
];

/// Tokens of `src` read as `dialect`, the way the formatter (and its safety
/// check) reads a script. See the module docs for what it adds to
/// [`StrictLexer::tokenize`].
pub fn script_tokens(src: &str, dialect: Dialect) -> Vec<Token<'_>> {
    script_tokens_for(src, dialect, false)
}

/// [`script_tokens`] with Databricks SQL overrides when `is_databricks` is set:
/// `#` is not a line comment (unlike MySQL), `|>` is kept as a single pipe
/// operator token, and `r'…'`/`R'…'`/`r"…"`/`R"…"` raw strings do not treat
/// `\` as an escape.
pub fn script_tokens_for(src: &str, dialect: Dialect, is_databricks: bool) -> Vec<Token<'_>> {
    let bytes = src.as_bytes();
    let jinja = has_jinja(bytes);
    let sqlserver = dialect == Dialect::SqlServer;
    let postgres = dialect == Dialect::Postgres;
    let mysql = dialect == Dialect::MySql;
    let sqlcmd_vars = sqlserver && src.contains("$(");
    let ch_params = mysql && !is_databricks && src.contains('{');
    if !jinja && !sqlserver && !postgres && !ch_params && !is_databricks {
        return StrictLexer::tokenize(src, dialect);
    }
    let reader = Reader { src, bytes };
    StrictLexer::tokenize_with(src, dialect, |pos, out| {
        let c = bytes[pos];
        if jinja
            && c == b'{'
            && let Some(end) = reader.jinja(pos, out)
        {
            return Some(end);
        }
        if is_databricks {
            if c == b'#' {
                reader.push(out, TokenKind::Operator, pos, pos + 1);
                return Some(pos + 1);
            }
            if c == b'|' && bytes.get(pos + 1) == Some(&b'>') {
                reader.push(out, TokenKind::Operator, pos, pos + 2);
                return Some(pos + 2);
            }
            if matches!(c, b'r' | b'R')
                && (pos == 0 || !is_ident_continue(bytes[pos - 1]))
                && let Some(&quote) = bytes.get(pos + 1).filter(|&&q| q == b'\'' || q == b'"')
                && let Some(end) = reader.databricks_raw_string(pos, quote, out)
            {
                return Some(end);
            }
        }
        if ch_params && c == b'{' {
            return reader.clickhouse_param(pos, out);
        }
        if sqlserver {
            if matches!(c, b':' | b'!') && reader.at_line_start(pos) {
                return reader.sqlcmd_line(pos, out);
            }
            if sqlcmd_vars && (c == b'$' || c == b'@' || c == b'#' || is_ident_start(c)) {
                return reader.sqlcmd_name(pos, out);
            }
            return None;
        }
        if postgres {
            if out
                .last()
                .is_some_and(|t| t.kind == TokenKind::Semicolon && ends_copy_from_stdin(out))
                && let Some(end) = reader.copy_data_after_statement(pos, out)
            {
                return Some(end);
            }
            if c == b'\\' && reader.at_line_start(pos) {
                return reader.psql_line(pos, out);
            }
            if c == b'@' {
                return reader.stage(pos, out);
            }
            if c == b':' {
                return reader.psql_variable(pos, out);
            }
            if matches!(c, b'f' | b'F') {
                return reader.file_url(pos, out);
            }
        }
        None
    })
}

fn has_jinja(bytes: &[u8]) -> bool {
    bytes
        .windows(2)
        .any(|w| w[0] == b'{' && matches!(w[1], b'{' | b'%' | b'#'))
}

struct Reader<'a> {
    src: &'a str,
    bytes: &'a [u8],
}

impl<'a> Reader<'a> {
    fn push(&self, out: &mut Vec<Token<'a>>, kind: TokenKind, start: usize, end: usize) {
        out.push(Token {
            kind,
            span: Span::new(start, end),
            text: &self.src[start..end],
        });
    }

    /// Databricks raw string literal `r'…'` / `R'…'` / `r"…"` / `R"…"`:
    /// backslashes do not escape the closing quote.
    fn databricks_raw_string(
        &self,
        pos: usize,
        quote: u8,
        out: &mut Vec<Token<'a>>,
    ) -> Option<usize> {
        let mut i = pos + 2;
        while i < self.bytes.len() {
            if self.bytes[i] == quote {
                let end = i + 1;
                self.push(out, TokenKind::StringLit(StringShape::Plain), pos, end);
                return Some(end);
            }
            i += 1;
        }
        None
    }

    /// Only spaces and tabs between the start of `pos`'s line and `pos`.
    fn at_line_start(&self, pos: usize) -> bool {
        self.bytes[..pos]
            .iter()
            .rev()
            .take_while(|&&b| b != b'\n')
            .all(|&b| b == b' ' || b == b'\t')
    }

    /// End of the line `pos` is on, before its `\r\n` / `\n`.
    fn line_end(&self, pos: usize) -> usize {
        let nl = self.bytes[pos..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(self.bytes.len(), |i| pos + i);
        if nl > pos && self.bytes[nl - 1] == b'\r' {
            nl - 1
        } else {
            nl
        }
    }

    /// A Jinja tag at `pos`: `{{ … }}`, `{% … %}` or `{# … #}`. Quoted
    /// strings inside an expression or statement tag are skipped, so a
    /// `'}}'` there does not end it. An unclosed tag is left to the lexer,
    /// which reports the `{`.
    fn jinja(&self, pos: usize, out: &mut Vec<Token<'a>>) -> Option<usize> {
        let (close, kind) = match self.bytes.get(pos + 1)? {
            b'{' => (b'}', TokenKind::StringLit(StringShape::Verbatim)),
            b'%' => (b'%', TokenKind::Comment(CommentShape::Template)),
            b'#' => (b'#', TokenKind::Comment(CommentShape::Template)),
            _ => return None,
        };
        let skip_strings = close != b'#';
        let mut i = pos + 2;
        while i < self.bytes.len() {
            let b = self.bytes[i];
            if b == close && self.bytes.get(i + 1) == Some(&b'}') {
                let end = i + 2;
                let kind = if close == b'}' && self.stands_alone(pos, end, out) {
                    TokenKind::Comment(CommentShape::Template)
                } else {
                    kind
                };
                self.push(out, kind, pos, end);
                return Some(end);
            }
            if skip_strings && (b == b'\'' || b == b'"') {
                i += 1;
                while i < self.bytes.len() && self.bytes[i] != b {
                    if self.bytes[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
            }
            i += 1;
        }
        None
    }

    /// Whether the `{{ … }}` at `start..end` sits on a line of its own
    /// between statements (`{{ config(materialized='table') }}` heading a
    /// dbt model): it is laid out as a template tag then, not joined onto the
    /// statement after it as a value.
    fn stands_alone(&self, start: usize, end: usize, out: &[Token<'_>]) -> bool {
        let prev = out.iter().rev().find(|t| {
            !matches!(
                t.kind,
                TokenKind::Whitespace
                    | TokenKind::Comment(CommentShape::Line | CommentShape::Block)
            )
        });
        let after_statement = prev.is_none_or(|t| {
            matches!(
                t.kind,
                TokenKind::Semicolon
                    | TokenKind::Comment(CommentShape::Template | CommentShape::ClientLine)
            )
        });
        after_statement
            && self.at_line_start(start)
            && self.bytes[end..self.line_end(end)]
                .iter()
                .all(|&b| b == b' ' || b == b'\t')
    }

    /// A sqlcmd command line: `:` and a command name (`:r`, `:setvar`,
    /// `:on error exit`, …) or `!!` and a shell command. A `:name` that is
    /// not a sqlcmd command stays a placeholder.
    fn sqlcmd_line(&self, pos: usize, out: &mut Vec<Token<'a>>) -> Option<usize> {
        let end = self.line_end(pos);
        let line = &self.src[pos..end];
        let is_command = if line.starts_with("!!") {
            true
        } else if let Some(rest) = line.strip_prefix(':') {
            let word_len = rest.bytes().take_while(|b| b.is_ascii_alphabetic()).count();
            let after = rest.as_bytes().get(word_len);
            rest.starts_with("!!")
                || (word_len > 0
                    && SQLCMD_COMMANDS
                        .iter()
                        .any(|c| c.eq_ignore_ascii_case(&rest[..word_len]))
                    && after.is_none_or(|b| matches!(b, b' ' | b'\t')))
        } else {
            false
        };
        if !is_command {
            return None;
        }
        self.push(out, TokenKind::Comment(CommentShape::ClientLine), pos, end);
        Some(end)
    }

    /// A name holding sqlcmd `$(var)` references (`$(db)`, `db_$(env)`,
    /// `@p_$(n)`, `#t_$(n)`), as one verbatim token. `None` when the name at
    /// `pos` holds none.
    fn sqlcmd_name(&self, pos: usize, out: &mut Vec<Token<'a>>) -> Option<usize> {
        let mut i = pos;
        // The `@` / `@@` / `#` / `##` a T-SQL variable or temp table name
        // starts with.
        if matches!(self.bytes[i], b'@' | b'#') {
            let lead = self.bytes[i];
            i += 1;
            if self.bytes.get(i) == Some(&lead) {
                i += 1;
            }
        }
        let mut found = false;
        while i < self.bytes.len() {
            if let Some(end) = self.sqlcmd_var_end(i) {
                found = true;
                i = end;
            } else if is_ident_continue(self.bytes[i])
                || (i > pos && matches!(self.bytes[i], b'@' | b'#'))
            {
                i += 1;
            } else {
                break;
            }
        }
        if !found {
            return None;
        }
        self.push(out, TokenKind::StringLit(StringShape::Verbatim), pos, i);
        Some(i)
    }

    /// When `$(name)` starts at `i`, the offset just past its `)`.
    fn sqlcmd_var_end(&self, i: usize) -> Option<usize> {
        let rest = self.bytes.get(i..)?;
        if !rest.starts_with(b"$(") {
            return None;
        }
        let name_len = rest[2..]
            .iter()
            .take_while(|&&b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            .count();
        (name_len > 0 && rest.get(2 + name_len) == Some(&b')')).then_some(i + 3 + name_len)
    }

    /// A psql meta-command line (`\d users`, `\set x 1`, `\i file.sql`). A
    /// `\copy … from stdin` line brings its data rows with it.
    fn psql_line(&self, pos: usize, out: &mut Vec<Token<'a>>) -> Option<usize> {
        let end = self.line_end(pos);
        self.push(out, TokenKind::Comment(CommentShape::ClientLine), pos, end);
        let line = self.src[pos..end].to_ascii_lowercase();
        let copies_stdin = line.starts_with("\\copy")
            && line
                .split_whitespace()
                .collect::<Vec<_>>()
                .windows(2)
                .any(|w| w[0] == "from" && matches!(w[1], "stdin" | "pstdin"));
        if copies_stdin && let Some(data_end) = self.copy_data(end, out) {
            return Some(data_end);
        }
        Some(end)
    }

    /// A psql variable interpolated as a literal or a name: `:'var'`,
    /// `:"var"`, and the `:{?var}` defined-test. (`:var` is already a
    /// placeholder token.) Kept whole, since `: 'var'` is no longer one.
    fn psql_variable(&self, pos: usize, out: &mut Vec<Token<'a>>) -> Option<usize> {
        // Touching a name, it is a Snowflake path step: `v:"Key"` is one
        // step, like `v:key`, so it stays written against the name.
        if pos > 0 && {
            let b = self.bytes[pos - 1];
            is_ident_continue(b) || matches!(b, b')' | b']' | b'"' | b':')
        } {
            if self.bytes[pos - 1] == b':' || self.bytes.get(pos + 1) != Some(&b'"') {
                return None;
            }
            let mut i = pos + 2;
            loop {
                match self.bytes.get(i)? {
                    b'"' if self.bytes.get(i + 1) == Some(&b'"') => i += 2,
                    b'"' => break,
                    b'\n' => return None,
                    _ => i += 1,
                }
            }
            let end = i + 1;
            self.push(out, TokenKind::ParamMarker(ParamStyle::ColonName), pos, end);
            return Some(end);
        }
        let rest = &self.bytes[pos + 1..];
        let (open, close) = match rest.first()? {
            b'\'' => (1, b'\''),
            b'"' => (1, b'"'),
            b'{' if rest.get(1) == Some(&b'?') => (2, b'}'),
            _ => return None,
        };
        let name_len = rest[open..]
            .iter()
            .take_while(|&&b| is_ident_continue(b))
            .count();
        if name_len == 0 || rest.get(open + name_len) != Some(&close) {
            return None;
        }
        let end = pos + 1 + open + name_len + 1;
        self.push(out, TokenKind::StringLit(StringShape::Verbatim), pos, end);
        Some(end)
    }

    /// The data rows of a `COPY … FROM stdin;` statement whose `;` was the
    /// last token. The rows run from the next line to the `\.` line (or the
    /// end of the script). Anything after the `;` on its own line (a `--
    /// note`) joins the rows' token, so it stays on that line: moved to a
    /// line of its own, psql would read it as a row.
    fn copy_data_after_statement(&self, pos: usize, out: &mut Vec<Token<'a>>) -> Option<usize> {
        let end = self.line_end(pos);
        let blank = self.bytes[pos..end]
            .iter()
            .take_while(|&&b| b == b' ' || b == b'\t')
            .count();
        let rest = pos + blank;
        if rest == end {
            return self.copy_data(pos, out);
        }
        let mark = out.len();
        if blank > 0 {
            self.push(out, TokenKind::Whitespace, pos, rest);
        }
        match self.copy_data(end, out) {
            Some(data_end) => {
                out.truncate(mark + usize::from(blank > 0));
                self.push(
                    out,
                    TokenKind::Comment(CommentShape::ClientLine),
                    rest,
                    data_end,
                );
                Some(data_end)
            }
            None => {
                out.truncate(mark);
                None
            }
        }
    }

    /// The whitespace from `eol` (the end of a line's text) through its line
    /// break, then the data rows from the next line through the `\.` line.
    fn copy_data(&self, eol: usize, out: &mut Vec<Token<'a>>) -> Option<usize> {
        let nl = eol + self.bytes[eol..].iter().position(|&b| b == b'\n')?;
        let data_start = nl + 1;
        if data_start >= self.bytes.len() {
            return None;
        }
        let mut line_start = data_start;
        let data_end = loop {
            let end = self.line_end(line_start);
            if &self.src[line_start..end] == "\\." {
                break end;
            }
            match self.bytes[end..].iter().position(|&b| b == b'\n') {
                Some(i) if end + i + 1 < self.bytes.len() => line_start = end + i + 1,
                // No `\.`: psql reads rows to the end of the input.
                _ => break end,
            }
        };
        if eol < data_start {
            self.push(out, TokenKind::Whitespace, eol, data_start);
        }
        self.push(
            out,
            TokenKind::Comment(CommentShape::ClientLine),
            data_start,
            data_end,
        );
        Some(data_end)
    }

    /// The local file of a Snowflake `PUT file:///tmp/data.csv @stage` /
    /// `GET @stage file:///tmp/`, unquoted, up to the next blank.
    fn file_url(&self, pos: usize, out: &mut Vec<Token<'a>>) -> Option<usize> {
        let head = self.bytes.get(pos..pos + 7)?;
        if !head.eq_ignore_ascii_case(b"file://") {
            return None;
        }
        let end = self.bytes[pos..]
            .iter()
            .position(|&b| b.is_ascii_whitespace() || matches!(b, b';' | b'\'' | b'"'))
            .map_or(self.bytes.len(), |i| pos + i);
        self.push(out, TokenKind::StringLit(StringShape::Verbatim), pos, end);
        Some(end)
    }

    /// A Snowflake stage reference at `pos`: `@` then a name, `~` (the
    /// user stage) or `%` and a table name (a table stage), and the path
    /// written against it. PostgreSQL's own `@` operators (`@>`, `@@`,
    /// `@ -5`) never have a name, `~/` or `%name` straight after the `@`.
    fn stage(&self, pos: usize, out: &mut Vec<Token<'a>>) -> Option<usize> {
        let next = *self.bytes.get(pos + 1)?;
        let starts = is_ident_start(next)
            || next == b'"'
            || (next == b'%' && self.bytes.get(pos + 2).is_some_and(|&b| is_ident_start(b)))
            || (next == b'~'
                && self
                    .bytes
                    .get(pos + 2)
                    .is_none_or(|&b| matches!(b, b'/' | b';' | b')' | b',' | b'\n' | b'\r')));
        if !starts {
            return None;
        }
        let mut i = pos + 1;
        while i < self.bytes.len() {
            let b = self.bytes[i];
            if self.bytes[i..].starts_with(b"--") || self.bytes[i..].starts_with(b"/*") {
                break;
            }
            if b == b'"' {
                let close = self.bytes[i + 1..].iter().position(|&c| c == b'"')?;
                i += close + 2;
            } else if is_ident_continue(b) || matches!(b, b'.' | b'/' | b'-' | b'~' | b'%' | b'=') {
                i += 1;
            } else {
                break;
            }
        }
        self.push(out, TokenKind::StringLit(StringShape::Verbatim), pos, i);
        Some(i)
    }

    /// ClickHouse typed query parameter `{name:Type}` (for example
    /// `{user_id:UInt64}` or `{ts:DateTime64(3, 'UTC')}`), kept whole as a
    /// verbatim value token.
    fn clickhouse_param(&self, pos: usize, out: &mut Vec<Token<'a>>) -> Option<usize> {
        let mut i = pos + 1;
        if !self.bytes.get(i).is_some_and(|&b| is_ident_start(b)) {
            return None;
        }
        i += 1;
        while self.bytes.get(i).is_some_and(|&b| is_ident_continue(b)) {
            i += 1;
        }
        while self.bytes.get(i).is_some_and(|&b| b == b' ' || b == b'\t') {
            i += 1;
        }
        if self.bytes.get(i) != Some(&b':') {
            return None;
        }
        i += 1;
        let mut paren_depth = 0usize;
        let mut has_type = false;
        while i < self.bytes.len() {
            let b = self.bytes[i];
            if b == b'\n' || b == b'\r' {
                return None;
            }
            if b == b'\'' {
                has_type = true;
                i += 1;
                while i < self.bytes.len() && self.bytes[i] != b'\'' {
                    if self.bytes[i] == b'\\' {
                        i += 1;
                    }
                    if self.bytes.get(i) == Some(&b'\n') {
                        return None;
                    }
                    i += 1;
                }
                if self.bytes.get(i) != Some(&b'\'') {
                    return None;
                }
                i += 1;
                continue;
            }
            match b {
                b'(' => {
                    has_type = true;
                    paren_depth += 1;
                }
                b')' => {
                    if paren_depth == 0 {
                        return None;
                    }
                    paren_depth -= 1;
                }
                b'}' if paren_depth == 0 => {
                    if !has_type {
                        return None;
                    }
                    let end = i + 1;
                    self.push(out, TokenKind::StringLit(StringShape::Verbatim), pos, end);
                    return Some(end);
                }
                b'{' => return None,
                _ if !b.is_ascii_whitespace() => has_type = true,
                _ => {}
            }
            i += 1;
        }
        None
    }
}

/// Whether the statement the last token (a `;`) ends is
/// `COPY … FROM STDIN …`.
fn ends_copy_from_stdin(out: &[Token<'_>]) -> bool {
    let body = &out[..out.len() - 1];
    let start = body
        .iter()
        .rposition(|t| t.kind == TokenKind::Semicolon)
        .map_or(0, |i| i + 1);
    let mut words = body[start..]
        .iter()
        .filter(|t| !t.is_trivia())
        // Unquoted, so the check reads the formatter's own output the same
        // way when a quoting option put `"stdin"` in quotes.
        .map(|t| t.is_word().then(|| t.ident_text()));
    if !words
        .next()
        .flatten()
        .is_some_and(|w| w.eq_ignore_ascii_case("copy"))
    {
        return false;
    }
    let mut after_from = false;
    for w in words {
        let is = |s: &str| w.as_ref().is_some_and(|w| w.eq_ignore_ascii_case(s));
        if after_from && is("stdin") {
            return true;
        }
        after_from = is("from");
    }
    false
}
