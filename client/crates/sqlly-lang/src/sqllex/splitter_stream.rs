//! Incremental, chunk-fed statement splitting for streaming script execution.

use std::collections::VecDeque;

use crate::sqllex::body::BodyTracker;
use crate::sqlmodel::{DatabaseType, Dialect};

/// One executable unit from a script: a `;`-terminated statement, or for
/// SQL Server a whole `GO` batch (which may contain many `;` statements).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptUnit {
    pub text: String,
    pub start_line: u32,
    pub end_line: u32,
    pub ordinal: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum State {
    Code,
    SingleQuote,
    DoubleQuote,
    Bracket,
    Backtick,
    LineComment,
    BlockComment { depth: u32 },
    DollarQuote { tag: String },
}

pub struct StreamSplitter {
    dialect: Dialect,
    /// The engine the script is for, where the caller knows it.
    database: Option<DatabaseType>,
    state: State,
    delimiter: String,
    pending: String,
    unit_start_line: u32,
    current_line: u32,
    ordinal: usize,
    finished: bool,
    pause: bool,
    /// Characters read from the stream but not yet handed to the state machine.
    hold: VecDeque<char>,
    /// Keeps routine bodies whole on the dialects that have them.
    body: Option<BodyTracker>,
    /// The unquoted word being read, for `body` (cut at [`WORD_CAP`]).
    word: String,
    /// The open single-quoted string is a PostgreSQL `E'…'`, where a
    /// backslash escapes.
    escape_string: bool,
}

/// Longer than every word [`BodyTracker`] looks for.
const WORD_CAP: usize = 16;

impl StreamSplitter {
    pub fn new(dialect: Dialect) -> Self {
        Self {
            dialect,
            database: None,
            state: State::Code,
            delimiter: ";".to_string(),
            pending: String::new(),
            unit_start_line: 1,
            current_line: 1,
            ordinal: 0,
            finished: false,
            pause: false,
            hold: VecDeque::new(),
            body: BodyTracker::applies(dialect).then(|| BodyTracker::new(dialect)),
            word: String::new(),
            escape_string: false,
        }
    }

    /// Read `--` as this engine does. Without it every `--` is a comment.
    pub fn for_database(mut self, db: DatabaseType) -> Self {
        self.database = Some(db);
        self
    }

    /// Whether two dashes before `next` start a comment.
    fn dashes_open_comment(&self, next: Option<char>) -> bool {
        self.database.is_none_or(|db| db.dashes_open_comment(next))
    }

    pub fn push(&mut self, chunk: &str, out: &mut Vec<ScriptUnit>) {
        if self.finished {
            return;
        }
        if self.dialect == Dialect::Oracle {
            // Where a PL/SQL unit ends needs the lines after it, so Oracle
            // scripts are cut as a whole, by the splitter the driver uses.
            self.pending.push_str(chunk);
            return;
        }
        self.hold.extend(chunk.chars());
        self.drain_hold(out);
    }

    fn drain_hold(&mut self, out: &mut Vec<ScriptUnit>) {
        self.pause = false;
        while !self.hold.is_empty() {
            if self.defer_for_boundary() {
                break;
            }
            let ch = self.hold.pop_front().unwrap();
            self.consume_char(ch, out);
            if self.pause {
                break;
            }
        }
    }

    /// Wait for the next chunk when a multi-byte token might be split across boundaries.
    fn defer_for_boundary(&self) -> bool {
        if self.finished {
            return false;
        }
        let front = self.hold.front().copied();
        match self.state {
            State::Code => {
                if front == Some('/') && self.hold.len() == 1 {
                    return true;
                }
                if front == Some('-') && self.hold.len() == 1 {
                    return true;
                }
                if self.hold.len() == 2
                    && front == Some('-')
                    && self.hold[1] == '-'
                    && !self.dashes_open_comment(Some('x'))
                {
                    return true;
                }
                if front == Some('\r') && self.hold.len() == 1 {
                    return true;
                }
                self.dialect == Dialect::Postgres
                    && front == Some('$')
                    && self.word.is_empty()
                    && dollar_open_tag(&self.hold) == DollarTag::Incomplete
            }
            State::BlockComment { .. } => {
                self.hold.len() == 1
                    && (front == Some('*')
                        || (front == Some('/') && self.dialect == Dialect::Postgres))
            }
            State::SingleQuote => {
                self.hold.len() == 1
                    && (front == Some('\'') || (front == Some('\\') && self.backslash_escapes()))
            }
            State::DoubleQuote => {
                self.dialect == Dialect::MySql && front == Some('\\') && self.hold.len() == 1
            }
            State::Bracket => front == Some(']') && self.hold.len() == 1,
            _ => false,
        }
    }

    pub fn finish(&mut self, out: &mut Vec<ScriptUnit>) -> Result<(), String> {
        if self.finished {
            return Ok(());
        }
        if self.dialect == Dialect::Oracle {
            self.finished = true;
            return self.finish_oracle(out);
        }
        // Nothing more is coming, so what was held back for the next chunk
        // is read as it stands.
        self.finished = true;
        while !self.hold.is_empty() && self.hold.front() != Some(&'\r') {
            self.drain_hold(out);
        }
        self.flush_word();
        if let Some(reason) = self.body.as_ref().and_then(BodyTracker::unfinished)
            && matches!(self.state, State::Code | State::LineComment)
        {
            return Err(reason.into());
        }
        match self.state {
            State::Code => {
                self.strip_final_go_line();
                if self.on_delimiter_directive_line() {
                    self.strip_trailing_delimiter_line();
                }
                self.emit_unit(out);
                Ok(())
            }
            State::SingleQuote => Err("unterminated single-quoted string".into()),
            State::DoubleQuote => Err("unterminated double-quoted string".into()),
            State::Bracket => Err("unterminated bracket identifier".into()),
            State::Backtick => Err("unterminated backtick identifier".into()),
            State::LineComment => {
                self.state = State::Code;
                self.strip_final_go_line();
                self.emit_unit(out);
                Ok(())
            }
            State::BlockComment { .. } => Err("unterminated block comment".into()),
            State::DollarQuote { .. } => Err("unterminated dollar-quoted string".into()),
        }
    }

    fn consume_char(&mut self, ch: char, out: &mut Vec<ScriptUnit>) {
        if ch == '\r' {
            if self.hold.front() == Some(&'\n') {
                self.hold.pop_front();
            } else if self.hold.is_empty() {
                self.hold.push_front('\r');
                self.pause = true;
                return;
            }
            self.on_newline(out);
            return;
        }
        if ch == '\n' {
            self.on_newline(out);
            return;
        }

        match self.state.clone() {
            State::Code => self.code_char(ch, out),
            State::SingleQuote => self.single_quote_char(ch),
            State::DoubleQuote => self.double_quote_char(ch),
            State::Bracket => self.bracket_char(ch),
            State::Backtick => self.backtick_char(ch),
            State::LineComment => self.pending.push(ch),
            State::BlockComment { depth } => self.block_comment_char(ch, depth),
            State::DollarQuote { tag } => self.dollar_quote_char(ch, &tag),
        }
    }

    fn on_newline(&mut self, out: &mut Vec<ScriptUnit>) {
        self.flush_word();
        // Inside a string, quoted name or block comment these are text.
        let in_code = matches!(self.state, State::Code | State::LineComment);
        if self.dialect == Dialect::MySql
            && in_code
            && let Some(line) = self.current_line_text()
            && let Some(new_delim) = parse_delimiter_directive(&line)
        {
            self.state = State::Code;
            self.strip_trailing_delimiter_line();
            self.emit_unit(out);
            self.delimiter = new_delim;
            self.current_line += 1;
            return;
        }
        if self.dialect == Dialect::SqlServer
            && in_code
            && let Some(line) = self.current_line_text()
            && is_go_separator_line(&line)
        {
            self.state = State::Code;
            self.strip_trailing_go_line();
            self.emit_unit(out);
            self.current_line += 1;
            return;
        }
        if matches!(self.state, State::LineComment) {
            self.state = State::Code;
        }
        self.note_pending_char('\n');
        self.current_line += 1;
    }

    /// MySQL: the current line is a `DELIMITER xx` directive (it may contain
    /// the active delimiter, as mysqldump's `DELIMITER ;;` does), which the
    /// newline handler applies instead of cutting a statement at it.
    fn on_delimiter_directive_line(&self) -> bool {
        self.dialect == Dialect::MySql
            && self
                .current_line_text()
                .is_some_and(|line| parse_delimiter_directive(&line).is_some())
    }

    fn current_line_text(&self) -> Option<String> {
        Some(self.pending.rsplit('\n').next()?.to_string())
    }

    /// A last `GO` with no newline after it still ends the batch; left in,
    /// the server would read it as a column alias of the last statement.
    fn strip_final_go_line(&mut self) {
        if self.dialect == Dialect::SqlServer
            && self
                .current_line_text()
                .is_some_and(|line| is_go_separator_line(&line))
        {
            self.strip_trailing_go_line();
        }
    }

    fn strip_trailing_delimiter_line(&mut self) {
        self.strip_trailing_go_line();
    }

    fn strip_trailing_go_line(&mut self) {
        if let Some(pos) = self.pending.rfind('\n') {
            self.pending.truncate(pos + 1);
        } else {
            self.pending.clear();
        }
        while self.pending.ends_with('\n') {
            self.pending.pop();
        }
    }

    /// Hand the word just read to the body tracker.
    fn flush_word(&mut self) {
        if !self.word.is_empty() {
            if let Some(body) = &mut self.body {
                body.word(&self.word);
            }
            self.word.clear();
        }
    }

    fn backslash_escapes(&self) -> bool {
        self.dialect == Dialect::MySql || self.escape_string
    }

    fn code_char(&mut self, ch: char, out: &mut Vec<ScriptUnit>) {
        if ch == '\'' {
            self.escape_string =
                self.dialect == Dialect::Postgres && self.word.eq_ignore_ascii_case("e");
        }
        if self.body.is_some() {
            if ch.is_alphanumeric() || ch == '_' || (ch == '$' && !self.word.is_empty()) {
                if self.word.len() < WORD_CAP {
                    self.word.push(ch);
                }
                self.note_pending_char(ch);
                return;
            }
            self.flush_word();
        }
        if ch == '-'
            && self.hold.front() == Some(&'-')
            && self.dashes_open_comment(self.hold.get(1).copied())
        {
            self.hold.pop_front();
            self.note_pending_str("--");
            self.state = State::LineComment;
            return;
        }
        if ch == '#' && self.dialect == Dialect::MySql {
            self.note_pending_char(ch);
            self.state = State::LineComment;
            return;
        }
        if ch == '/' && self.hold.front() == Some(&'*') {
            self.hold.pop_front();
            self.note_pending_str("/*");
            self.state = State::BlockComment { depth: 1 };
            return;
        }
        if let Some(body) = &mut self.body
            && ch != ';'
            && !ch.is_whitespace()
        {
            body.other(ch);
        }
        if ch == '\'' {
            self.note_pending_char(ch);
            self.state = State::SingleQuote;
            return;
        }
        if ch == '"' {
            self.note_pending_char(ch);
            self.state = State::DoubleQuote;
            return;
        }
        if ch == '[' && matches!(self.dialect, Dialect::SqlServer | Dialect::Sqlite) {
            self.note_pending_char(ch);
            self.state = State::Bracket;
            return;
        }
        if ch == '`' && matches!(self.dialect, Dialect::MySql | Dialect::Sqlite) {
            self.note_pending_char(ch);
            self.state = State::Backtick;
            return;
        }
        if ch == '$' && self.dialect == Dialect::Postgres {
            if let Some(tag) = self.read_dollar_tag_from_hold() {
                self.note_pending_str(&tag);
                self.state = State::DollarQuote { tag };
            } else {
                // `$1`: a parameter, or a lone dollar sign.
                self.note_pending_char(ch);
            }
            return;
        }

        self.note_pending_char(ch);
        if self.dialect != Dialect::SqlServer
            && self.pending.ends_with(&self.delimiter)
            && !self.on_delimiter_directive_line()
            && self.body.as_mut().is_none_or(BodyTracker::semicolon)
        {
            self.pending
                .truncate(self.pending.len() - self.delimiter.len());
            self.emit_unit(out);
        }
    }

    fn read_dollar_tag_from_hold(&mut self) -> Option<String> {
        // The `$` itself has already been taken off `hold`.
        let len = match dollar_tag_after_sign(self.hold.iter()) {
            DollarTag::Complete(len) => len,
            DollarTag::Incomplete | DollarTag::NotATag => return None,
        };
        let mut tag = String::from("$");
        tag.extend(self.hold.drain(..len));
        Some(tag)
    }

    fn single_quote_char(&mut self, ch: char) {
        self.note_pending_char(ch);
        if ch == '\'' {
            if self.hold.front() == Some(&'\'') {
                self.hold.pop_front();
                self.pending.push('\'');
            } else {
                self.state = State::Code;
            }
        } else if ch == '\\'
            && self.backslash_escapes()
            && let Some(next) = self.take_escaped()
        {
            self.pending.push(next);
        }
    }

    /// The character after a backslash. A line break is left where it is, so
    /// it is still counted.
    fn take_escaped(&mut self) -> Option<char> {
        match self.hold.front() {
            Some('\r' | '\n') | None => None,
            Some(_) => self.hold.pop_front(),
        }
    }

    /// A doubled quote closes the name and reopens it at once, so nothing
    /// has to look ahead.
    fn double_quote_char(&mut self, ch: char) {
        self.note_pending_char(ch);
        if ch == '"' {
            self.state = State::Code;
        } else if ch == '\\'
            && self.dialect == Dialect::MySql
            && let Some(next) = self.take_escaped()
        {
            self.pending.push(next);
        }
    }

    fn bracket_char(&mut self, ch: char) {
        self.note_pending_char(ch);
        if ch != ']' {
            return;
        }
        // SQLite has no doubled `]]`.
        if self.dialect == Dialect::SqlServer && self.hold.front() == Some(&']') {
            self.hold.pop_front();
            self.pending.push(']');
        } else {
            self.state = State::Code;
        }
    }

    fn backtick_char(&mut self, ch: char) {
        self.note_pending_char(ch);
        if ch == '`' {
            self.state = State::Code;
        }
    }

    fn block_comment_char(&mut self, ch: char, depth: u32) {
        self.note_pending_char(ch);
        if ch == '*' && self.hold.front() == Some(&'/') {
            self.hold.pop_front();
            self.pending.push('/');
            let new_depth = depth - 1;
            self.state = if new_depth == 0 {
                State::Code
            } else {
                State::BlockComment { depth: new_depth }
            };
        } else if ch == '/' && self.hold.front() == Some(&'*') && self.dialect == Dialect::Postgres
        {
            self.hold.pop_front();
            self.pending.push('*');
            self.state = State::BlockComment { depth: depth + 1 };
        }
    }

    fn dollar_quote_char(&mut self, ch: char, tag: &str) {
        self.note_pending_char(ch);
        if self.pending.ends_with(tag) {
            self.state = State::Code;
        }
    }

    /// The unit starts on the line of its first non-whitespace character,
    /// which may be a comment: comments above a statement travel with it.
    fn note_pending_char(&mut self, ch: char) {
        if !ch.is_whitespace() && self.pending.chars().all(char::is_whitespace) {
            self.unit_start_line = self.current_line;
        }
        self.pending.push(ch);
    }

    fn note_pending_str(&mut self, s: &str) {
        if self.pending.chars().all(char::is_whitespace) {
            self.unit_start_line = self.current_line;
        }
        self.pending.push_str(s);
    }

    /// Hand the pending text on as one unit. Comments above the statement
    /// stay in it (SQL Server stores a view's or procedure's source from the
    /// start of its batch, header comments included); a unit holding nothing
    /// but comments is dropped.
    fn emit_unit(&mut self, out: &mut Vec<ScriptUnit>) {
        let text = self.pending.trim().to_string();
        let start_line = self.unit_start_line;
        let end_line = self.current_line.max(1);
        self.pending.clear();
        self.unit_start_line = self.current_line;
        self.word.clear();
        if let Some(body) = &mut self.body {
            body.reset();
        }

        // Only what the server too would read as nothing is dropped. The rest
        // is sent: its error stops the run before what follows it.
        let dashes = |next| self.dashes_open_comment(next);
        if text.is_empty() || without_leading_comments(self.dialect, dashes, &text).is_empty() {
            return;
        }

        out.push(ScriptUnit {
            text,
            start_line,
            end_line,
            ordinal: self.ordinal,
        });
        self.ordinal += 1;
    }

    /// Cut the whole Oracle script at once.
    fn finish_oracle(&mut self, out: &mut Vec<ScriptUnit>) -> Result<(), String> {
        let text = std::mem::take(&mut self.pending)
            .replace("\r\n", "\n")
            .replace('\r', "\n");
        let mut line = 1u32;
        let mut read = 0;
        let mut line_at = |pos: usize| {
            line += text[read..pos].matches('\n').count() as u32;
            read = pos;
            line
        };
        for (start, end) in crate::sqllex::oracle_script::file_units(&text)? {
            let raw = &text[start..end];
            let unit = raw.trim();
            if unit.is_empty() || strip_leading_comments_in(self.dialect, unit).is_empty() {
                continue;
            }
            let start = start + (raw.len() - raw.trim_start().len());
            let start_line = line_at(start);
            let end_line = line_at(start + unit.len());
            out.push(ScriptUnit {
                text: unit.to_string(),
                start_line,
                end_line,
                ordinal: self.ordinal,
            });
            self.ordinal += 1;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DollarTag {
    /// `tag$` in full, with its length in characters.
    Complete(usize),
    /// Could still become one with more input.
    Incomplete,
    NotATag,
}

/// Whether `hold`, which starts at a `$`, opens a dollar-quoted string.
fn dollar_open_tag(hold: &VecDeque<char>) -> DollarTag {
    dollar_tag_after_sign(hold.iter().skip(1))
}

fn dollar_tag_after_sign<'a>(chars: impl Iterator<Item = &'a char>) -> DollarTag {
    for (i, &ch) in chars.enumerate() {
        match ch {
            '$' => return DollarTag::Complete(i + 1),
            '_' => {}
            c if c.is_alphabetic() || (i > 0 && c.is_numeric()) => {}
            _ => return DollarTag::NotATag,
        }
    }
    DollarTag::Incomplete
}

fn parse_delimiter_directive(line: &str) -> Option<String> {
    let trimmed = line.trim_start();
    if trimmed.len() >= 9
        && trimmed.is_char_boundary(9)
        && trimmed[..9].eq_ignore_ascii_case("delimiter")
        && trimmed[9..].chars().next().is_none_or(char::is_whitespace)
    {
        // One word, as the mysql client reads it: a comment may follow.
        let new_delim = trimmed[9..].split_whitespace().next();
        Some(new_delim.unwrap_or(";").to_string())
    } else {
        None
    }
}

fn is_go_separator_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.eq_ignore_ascii_case("go") {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("go ") && lower[2..].trim_start().starts_with("--")
}

/// `text` without the whitespace, `--` line comments, and `/* */` block
/// comments in front of its first statement token. For callers that look at
/// how a statement begins (an `INSERT INTO … VALUES` prefix, a leading
/// keyword) now that units keep the comments written above them. Dialect
/// neutral: a MySQL `#` comment is code here; see
/// [`strip_leading_comments_in`].
pub fn strip_leading_comments(text: &str) -> &str {
    strip_leading_comments_in(Dialect::Postgres, text)
}

/// [`strip_leading_comments`] for one dialect: on MySQL/MariaDB a `#` line
/// comment is skipped too, matching what the splitter itself lexes as a
/// comment, so a trailing `# …` block is not sent to the server as an empty
/// statement and INSERTs below one still batch.
pub fn strip_leading_comments_in(dialect: Dialect, text: &str) -> &str {
    without_leading_comments(dialect, |_| true, text)
}

/// [`strip_leading_comments_in`] for one engine: on MySQL, `--x` is code.
pub fn strip_leading_comments_for(db: DatabaseType, text: &str) -> &str {
    without_leading_comments(db.family(), |next| db.dashes_open_comment(next), text)
}

fn without_leading_comments(
    dialect: Dialect,
    dashes_open_comment: impl Fn(Option<char>) -> bool,
    text: &str,
) -> &str {
    let mut rest = text;
    loop {
        rest = rest.trim_start();
        if dialect == Dialect::MySql && (rest.starts_with("/*!") || rest.starts_with("/*M!")) {
            // A versioned comment is code to MySQL / MariaDB (mysqldump
            // writes whole CREATE VIEW / TRIGGER statements inside them).
            return rest;
        }
        if let Some(after) = rest
            .strip_prefix("--")
            .filter(|after| dashes_open_comment(after.chars().next()))
        {
            rest = after.find('\n').map_or("", |at| &after[at + 1..]);
        } else if let Some(after) = rest.strip_prefix("/*") {
            rest = after.find("*/").map_or("", |at| &after[at + 2..]);
        } else if let Some(after) = rest.strip_prefix('#').filter(|_| dialect == Dialect::MySql) {
            rest = after.find('\n').map_or("", |at| &after[at + 1..]);
        } else {
            return rest;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split_all(src: &str, dialect: Dialect, chunk: usize) -> Vec<ScriptUnit> {
        let mut splitter = StreamSplitter::new(dialect);
        let mut out = Vec::new();
        let mut pos = 0;
        while pos < src.len() {
            let mut end = (pos + chunk).min(src.len());
            while end < src.len() && !src.is_char_boundary(end) {
                end += 1;
            }
            splitter.push(&src[pos..end], &mut out);
            pos = end;
        }
        splitter.finish(&mut out).expect("finish");
        out
    }

    fn assert_chunks_agree(src: &str, dialect: Dialect) {
        let a = split_all(src, dialect, 1);
        let b = split_all(src, dialect, 7);
        let c = split_all(src, dialect, 4096);
        assert_eq!(a, b, "chunk 1 vs 7");
        assert_eq!(b, c, "chunk 7 vs 4096");
    }

    #[test]
    fn semicolon_inside_string_does_not_split() {
        let src = "insert into t values ('a;b'); select 1";
        assert_chunks_agree(src, Dialect::Postgres);
        let units = split_all(src, Dialect::Postgres, 7);
        assert_eq!(units.len(), 2);
        assert!(units[0].text.contains("'a;b'"));
        assert_eq!(units[1].text, "select 1");
    }

    #[test]
    fn dollar_quoted_body_postgres() {
        let src = "create function f() returns int as $$ begin return 1; end $$ language plpgsql; select 2;";
        assert_chunks_agree(src, Dialect::Postgres);
        let units = split_all(src, Dialect::Postgres, 4096);
        assert_eq!(units.len(), 2);
        assert!(units[0].text.contains("return 1;"));
        assert_eq!(units[1].text.trim_end_matches(';'), "select 2");
    }

    #[test]
    fn tagged_dollar_quote() {
        let src = "$body$ foo ; bar $body$; select 1;";
        assert_chunks_agree(src, Dialect::Postgres);
        let units = split_all(src, Dialect::Postgres, 1);
        assert_eq!(units.len(), 2);
        assert!(units[0].text.contains(';'));
    }

    #[test]
    fn go_inside_block_comment_ignored() {
        let src = "/* GO */ select 1\nGO\nselect 2";
        assert_chunks_agree(src, Dialect::SqlServer);
        let units = split_all(src, Dialect::SqlServer, 4096);
        assert_eq!(units.len(), 2);
        assert!(units[0].text.contains("select 1"));
        assert_eq!(units[1].text, "select 2");
    }

    #[test]
    fn go_inside_string_ignored() {
        let src = "select 'GO'\nGO\nselect 2";
        assert_chunks_agree(src, Dialect::SqlServer);
        let units = split_all(src, Dialect::SqlServer, 7);
        assert_eq!(units.len(), 2);
    }

    #[test]
    fn go_case_insensitive_with_trailing_comment() {
        let src = "select 1\ngo -- next\nselect 2";
        assert_chunks_agree(src, Dialect::SqlServer);
        let units = split_all(src, Dialect::SqlServer, 4096);
        assert_eq!(units.len(), 2);
    }

    #[test]
    fn semicolon_never_splits_sqlserver() {
        let src = "select 1; select 2\nGO\nselect 3";
        assert_chunks_agree(src, Dialect::SqlServer);
        let units = split_all(src, Dialect::SqlServer, 4096);
        assert_eq!(units.len(), 2);
        assert!(units[0].text.contains("select 1;"));
        assert_eq!(units[1].text, "select 3");
    }

    #[test]
    fn dashes_are_read_as_the_engine_reads_them() {
        let split = |db: DatabaseType, src: &str| {
            let cut = |size: usize| {
                let mut splitter = StreamSplitter::new(db.family()).for_database(db);
                let mut out = Vec::new();
                for chunk in src.as_bytes().chunks(size) {
                    splitter.push(std::str::from_utf8(chunk).unwrap(), &mut out);
                }
                let texts: Result<Vec<String>, String> = splitter
                    .finish(&mut out)
                    .map(|()| out.into_iter().map(|unit| unit.text).collect());
                texts
            };
            let whole = cut(4096);
            for size in 1..4 {
                assert_eq!(cut(size), whole, "{db:?} {src:?} by {size}");
            }
            whole
        };
        let ok = |texts: &[&str]| Ok(texts.iter().map(|t| t.to_string()).collect::<Vec<_>>());
        use DatabaseType::{BigQuery, ClickHouse, MariaDb, MySql, PlanetScale, TiDb};
        for db in [MySql, MariaDb, TiDb, PlanetScale] {
            assert_eq!(
                split(db, "--DELETE FROM a; DELETE FROM b;"),
                ok(&["--DELETE FROM a", "DELETE FROM b"])
            );
            assert!(split(db, "--don't\nSELECT 1;").is_err());
            assert_eq!(
                split(db, "SELECT 5--1; SELECT 2;"),
                ok(&["SELECT 5--1", "SELECT 2"])
            );
        }
        for db in [ClickHouse, BigQuery] {
            assert_eq!(split(db, "--DELETE FROM a; DELETE FROM b;"), ok(&[]));
            assert_eq!(split(db, "--don't\nSELECT 1;"), ok(&["--don't\nSELECT 1"]));
            assert_eq!(
                split(db, "SELECT 5--1; SELECT 2;"),
                ok(&["SELECT 5--1; SELECT 2;"])
            );
        }
        for db in [MySql, MariaDb, TiDb, PlanetScale, ClickHouse, BigQuery] {
            assert_eq!(
                split(db, "-- x; y\nSELECT 1; -- z\n--\n--"),
                ok(&["-- x; y\nSELECT 1"]),
                "{db:?}"
            );
        }
        assert_eq!(strip_leading_comments_for(MySql, "-- a\n--b\nx"), "--b\nx");
        assert_eq!(strip_leading_comments_for(ClickHouse, "-- a\n--b\nx"), "x");
    }

    #[test]
    fn mysql_delimiter_block() {
        let src =
            "DELIMITER //\ncreate procedure p() begin select 1; end//\nDELIMITER ;\nselect 2;";
        assert_chunks_agree(src, Dialect::MySql);
        let units = split_all(src, Dialect::MySql, 7);
        assert_eq!(units.len(), 2);
        assert!(units[0].text.contains("create procedure"));
        assert!(units[1].text.starts_with("select 2"));
    }

    #[test]
    fn mysql_delimiter_directive_that_contains_the_current_delimiter() {
        // mysqldump writes `DELIMITER ;;` around routines and triggers: the
        // directive line must not be cut at its own `;`.
        let src = "DELIMITER ;;\nCREATE PROCEDURE p() BEGIN SELECT 1; END ;;\nDELIMITER ;\nselect 2;\nDELIMITER ;";
        assert_chunks_agree(src, Dialect::MySql);
        let units = split_all(src, Dialect::MySql, 7);
        let texts: Vec<&str> = units.iter().map(|u| u.text.trim()).collect();
        assert_eq!(
            texts,
            vec!["CREATE PROCEDURE p() BEGIN SELECT 1; END", "select 2"]
        );
    }

    #[test]
    fn mysql_versioned_comment_statements_are_kept() {
        // mysqldump's view and trigger statements live entirely inside
        // `/*!NNNNN … */` comments, which MySQL executes.
        let src = "/*!50001 DROP VIEW IF EXISTS `v`*/;\n/*!50001 CREATE ALGORITHM=UNDEFINED */\n/*!50013 SQL SECURITY DEFINER */\n/*!50001 VIEW `v` AS select 1 AS `1` */;\n/* plain comment */;\nselect 2;";
        assert_chunks_agree(src, Dialect::MySql);
        let units = split_all(src, Dialect::MySql, 7);
        assert_eq!(units.len(), 3, "{units:#?}");
        assert!(units[0].text.starts_with("/*!50001 DROP VIEW"));
        assert!(units[1].text.contains("/*!50001 VIEW `v`"));
        assert_eq!(units[2].text.trim(), "select 2");
        // Other engines still treat them as comments.
        assert_eq!(
            strip_leading_comments_in(Dialect::Postgres, "/*!50001 x */"),
            ""
        );
    }

    #[test]
    fn mysql_hash_comment_and_backticks() {
        let src = "# note\nselect `a;b` from t;";
        assert_chunks_agree(src, Dialect::MySql);
        let units = split_all(src, Dialect::MySql, 1);
        assert_eq!(units.len(), 1);
        assert!(units[0].text.contains("`a;b`"));
    }

    #[test]
    fn postgres_nested_block_comment() {
        let src = "select 1 /* outer /* inner ; */ still */ ; select 2;";
        assert_chunks_agree(src, Dialect::Postgres);
        let units = split_all(src, Dialect::Postgres, 4096);
        assert_eq!(units.len(), 2);
    }

    #[test]
    fn bracket_identifier_with_semicolon_sqlserver() {
        let src = "select [a;b] from t\nGO\nselect 2";
        assert_chunks_agree(src, Dialect::SqlServer);
        let units = split_all(src, Dialect::SqlServer, 7);
        assert_eq!(units.len(), 2);
        assert!(units[0].text.contains("[a;b]"));
    }

    #[test]
    fn line_numbers_across_chunks() {
        let src = "select 1;\n\nselect 2;\nselect 3";
        let units = split_all(src, Dialect::Postgres, 3);
        assert_eq!(units[0].start_line, 1);
        assert_eq!(units[1].start_line, 3);
        assert_eq!(units[2].start_line, 4);
    }

    #[test]
    fn trailing_unit_without_terminator_flushed_on_finish() {
        let src = "select 1;\nselect 2";
        let units = split_all(src, Dialect::Postgres, 4096);
        assert_eq!(units.len(), 2);
    }

    #[test]
    fn comment_only_unit_dropped() {
        let src = "-- just a comment\nselect 1;\n-- nothing after this\n/* or this */\n";
        assert_chunks_agree(src, Dialect::Postgres);
        let units = split_all(src, Dialect::Postgres, 4096);
        assert_eq!(units.len(), 1);
        // The comment above a statement belongs to it; only units with
        // nothing but comments are dropped.
        assert_eq!(units[0].text, "-- just a comment\nselect 1");
    }

    #[test]
    fn mysql_hash_comment_only_unit_dropped() {
        // `#` is a line comment on MySQL/MariaDB (the splitter lexes it as
        // one); a trailing `# …` block used to become a unit of its own that
        // Run SQL File sent to the server, which answered ER_EMPTY_QUERY.
        let src = "# header\nselect 1;\n# nothing after this\n# or this\n";
        assert_chunks_agree(src, Dialect::MySql);
        let units = split_all(src, Dialect::MySql, 4096);
        assert_eq!(units.len(), 1, "{units:#?}");
        assert_eq!(units[0].text, "# header\nselect 1");
        // Elsewhere `#` is code and the unit stays.
        let units = split_all("select 1;\n# not a comment\n", Dialect::Postgres, 4096);
        assert_eq!(units.len(), 2, "{units:#?}");
    }

    #[test]
    fn tsql_header_comment_stays_with_batch() {
        // SQL Server stores a view's or procedure's text from the start of
        // its batch, so a header comment must reach the server with it.
        let src = "-- Orders view\n/* author: me\n   multi-line */\nCREATE VIEW dbo.vOrders AS SELECT 1 AS x\nGO\n-- only a comment\nGO\n\n-- second header\nCREATE PROCEDURE dbo.p AS SELECT 2\nGO";
        assert_chunks_agree(src, Dialect::SqlServer);
        let units = split_all(src, Dialect::SqlServer, 4096);
        assert_eq!(units.len(), 2, "{units:#?}");
        assert_eq!(
            units[0].text,
            "-- Orders view\n/* author: me\n   multi-line */\nCREATE VIEW dbo.vOrders AS SELECT 1 AS x"
        );
        assert_eq!(units[0].start_line, 1);
        assert_eq!(
            units[1].text,
            "-- second header\nCREATE PROCEDURE dbo.p AS SELECT 2"
        );
        assert_eq!(units[1].start_line, 9);
        // Same with a trailing comment on the last GO.
        let units = split_all("SELECT 1\nGO -- end", Dialect::SqlServer, 3);
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].text, "SELECT 1");
    }

    #[test]
    fn strip_leading_comments_skips_line_and_block_comments() {
        assert_eq!(
            strip_leading_comments("  -- a\n/* b\n c */ -- d\n  INSERT INTO t VALUES (1)"),
            "INSERT INTO t VALUES (1)"
        );
        assert_eq!(strip_leading_comments("select 1 -- x"), "select 1 -- x");
        assert_eq!(strip_leading_comments("-- only"), "");
        // `#` only opens a comment on MySQL/MariaDB.
        assert_eq!(
            strip_leading_comments_in(Dialect::MySql, "# a\n  -- b\n# c\nINSERT INTO t VALUES (1)"),
            "INSERT INTO t VALUES (1)"
        );
        assert_eq!(strip_leading_comments_in(Dialect::MySql, "# only\n"), "");
        assert_eq!(strip_leading_comments("# only\n"), "# only\n");
        assert_eq!(
            strip_leading_comments_in(Dialect::Postgres, "# x\nselect 1"),
            "# x\nselect 1"
        );
    }

    #[test]
    fn unterminated_string_reports_error_on_finish() {
        let mut splitter = StreamSplitter::new(Dialect::Postgres);
        let mut out = Vec::new();
        splitter.push("select 'x", &mut out);
        assert!(splitter.finish(&mut out).is_err());
    }

    #[test]
    fn crlf_line_endings() {
        let src = "select 1;\r\nselect 2;";
        assert_chunks_agree(src, Dialect::Postgres);
        let units = split_all(src, Dialect::Postgres, 5);
        assert_eq!(units.len(), 2);
    }

    fn texts(src: &str, dialect: Dialect) -> Vec<String> {
        assert_chunks_agree(src, dialect);
        assert_chunks_agree(&src.replace('\n', "\r\n"), dialect);
        split_all(src, dialect, 4096)
            .into_iter()
            .map(|u| u.text)
            .collect()
    }

    fn finish_error(src: &str, dialect: Dialect) -> String {
        let mut errors = Vec::new();
        for chunk in [1, 5, 4096] {
            let mut splitter = StreamSplitter::new(dialect);
            let mut out = Vec::new();
            for piece in src.as_bytes().chunks(chunk) {
                splitter.push(std::str::from_utf8(piece).expect("ascii"), &mut out);
            }
            errors.push(splitter.finish(&mut out).expect_err(src));
        }
        errors.dedup();
        assert_eq!(errors.len(), 1, "{errors:?}");
        errors.remove(0)
    }

    #[test]
    fn sqlite_trigger_bodies_stay_whole() {
        let src = "CREATE TABLE t(id INTEGER PRIMARY KEY, \"end\" INT);\n\
            CREATE TRIGGER trg AFTER INSERT ON t WHEN CASE new.id WHEN 1 THEN 1 ELSE 0 END BEGIN\n\
              -- the END; of it\n\
              INSERT INTO log VALUES (new.id, 'END;');\n\
              UPDATE t SET \"end\" = CASE WHEN id > 1 THEN CASE id WHEN 2 THEN 0 END ELSE 1 END;\n\
              /* ; END; */\n\
              INSERT INTO log SELECT new.end, [a;b] FROM t;\n\
            end /* done */ ;\n\
            create temp trigger if not exists t2 after delete on t begin delete from log; END;\n\
            CREATE TEMPORARY TRIGGER t3 AFTER DELETE ON t BEGIN SELECT 1; END;\n\
            INSERT INTO t VALUES (5, 1);";
        let parts = texts(src, Dialect::Sqlite);
        assert_eq!(parts.len(), 5, "{parts:#?}");
        assert!(parts[1].starts_with("CREATE TRIGGER trg"));
        assert!(parts[1].ends_with("end /* done */"), "{}", parts[1]);
        assert!(parts[2].ends_with("END") && parts[3].ends_with("END"));
        assert_eq!(parts[4], "INSERT INTO t VALUES (5, 1)");
        // The last END may go without its semicolon.
        let parts = texts(
            "CREATE TRIGGER a AFTER INSERT ON t BEGIN SELECT 1; END",
            Dialect::Sqlite,
        );
        assert_eq!(parts.len(), 1);
    }

    #[test]
    fn sqlite_transactions_and_tables_still_split() {
        let src = "BEGIN;\nINSERT INTO t VALUES (1);\nEND;\nBEGIN IMMEDIATE; CREATE TABLE \"trigger\" (a); CREATE TEMP TABLE x (a); COMMIT;";
        assert_eq!(texts(src, Dialect::Sqlite).len(), 7);
    }

    #[test]
    fn postgres_atomic_bodies_stay_whole() {
        let src = "CREATE TABLE t(a int);\n\
            CREATE OR REPLACE FUNCTION addt(x int) RETURNS int LANGUAGE sql BEGIN ATOMIC\n\
              INSERT INTO t VALUES (CASE WHEN x > 0 THEN CASE x WHEN 1 THEN 2 END ELSE 0 END); -- END;\n\
              SELECT 'END;' AS \"end;\", x AS end /* ; */;\n\
            END;\n\
            CREATE PROCEDURE p() BEGIN ATOMIC DELETE FROM t; END;\n\
            CREATE FUNCTION one() RETURNS int RETURN 1;\n\
            CREATE FUNCTION f() RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN 1; END $$;\n\
            BEGIN; INSERT INTO t VALUES (1); COMMIT;";
        let parts = texts(src, Dialect::Postgres);
        assert_eq!(parts.len(), 8, "{parts:#?}");
        assert!(parts[1].starts_with("CREATE OR REPLACE FUNCTION") && parts[1].ends_with("END"));
        assert_eq!(
            parts[2],
            "CREATE PROCEDURE p() BEGIN ATOMIC DELETE FROM t; END"
        );
        assert_eq!(parts[5], "BEGIN");
    }

    #[test]
    fn postgres_rule_actions_stay_whole() {
        let src = "CREATE OR REPLACE RULE r AS ON INSERT TO t DO ALSO (INSERT INTO a VALUES (1); DELETE FROM b);\nSELECT 1;";
        assert_eq!(texts(src, Dialect::Postgres).len(), 2);
    }

    #[test]
    fn postgres_dollar_signs_that_open_no_string_are_kept() {
        let src = "PREPARE q AS SELECT $1, a$b FROM t; SELECT 2; SELECT cost$ab$c; SELECT $1";
        assert_eq!(
            texts(src, Dialect::Postgres),
            [
                "PREPARE q AS SELECT $1, a$b FROM t",
                "SELECT 2",
                "SELECT cost$ab$c",
                "SELECT $1"
            ]
        );
    }

    #[test]
    fn postgres_escape_strings_hide_their_quotes() {
        let src = "SELECT E'it\\'s; ''x\\\\'; SELECT 'C:\\'; SELECT 3;";
        assert_eq!(texts(src, Dialect::Postgres).len(), 3);
    }

    #[test]
    fn empty_and_escaped_double_quotes_close() {
        for dialect in [Dialect::MySql, Dialect::Sqlite, Dialect::Postgres] {
            let parts = texts("INSERT INTO t VALUES (\"\"); SELECT \"a\"\";b\";", dialect);
            assert_eq!(parts.len(), 2, "{dialect:?} {parts:?}");
        }
        let parts = texts(
            "INSERT INTO t VALUES (\"a\\\";b\"); SELECT 1;",
            Dialect::MySql,
        );
        assert_eq!(parts.len(), 2, "{parts:?}");
    }

    #[test]
    fn separators_inside_multi_line_text_are_text() {
        let parts = texts(
            "/*\nGO\n*/\nSELECT 'a\nGO\nb', [x]]'y]\nGO\nSELECT 2",
            Dialect::SqlServer,
        );
        assert_eq!(parts.len(), 2, "{parts:#?}");
        let parts = texts(
            "INSERT INTO t VALUES ('a\ndelimiter x\nb');\nDELIMITER // -- body\nCREATE PROCEDURE p() BEGIN SELECT 1; END//\nDELIMITER ;\nSELECT 2;",
            Dialect::MySql,
        );
        assert_eq!(parts.len(), 3, "{parts:#?}");
        assert!(parts[1].ends_with("END"));
    }

    #[test]
    fn oracle_blocks_end_at_their_slash_or_their_own_end() {
        let src = "PROMPT don't stop\nSET SERVEROUTPUT ON\nBEGIN\n  NULL; -- a;\nEND;\n/\n\
            CREATE TABLE t (a NUMBER);\n\
            -- header\n\
            CREATE OR REPLACE PROCEDURE p IS\n\
              n NUMBER := CASE WHEN 1 = 1 THEN 2 ELSE 3 END;\n\
              PROCEDURE later;\n\
              PROCEDURE later IS BEGIN NULL; END;\n\
              FUNCTION g RETURN NUMBER IS BEGIN RETURN 1; END g;\n\
            BEGIN\n  later;\nEND p;\n\
            BEGIN p; END;\n/\n\
            CREATE OR REPLACE TRIGGER tr BEFORE INSERT ON t BEGIN IF 1 = 1 THEN NULL; END IF; END;\n/\n\
            SHOW ERRORS\n\
            SELECT 10\n/ 2 FROM dual;\nINSERT INTO t VALUES (1)\n/\nCOMMIT";
        let units = split_all(src, Dialect::Oracle, 4096);
        let parts = texts(src, Dialect::Oracle);
        assert_eq!(parts.len(), 8, "{parts:#?}");
        assert!(parts[0].starts_with("PROMPT don't stop") && parts[0].ends_with("END;"));
        assert_eq!((units[0].start_line, units[0].end_line), (1, 5));
        assert_eq!(parts[1], "CREATE TABLE t (a NUMBER)");
        assert!(parts[2].starts_with("-- header") && parts[2].ends_with("END p;"));
        assert_eq!(units[2].start_line, 8);
        assert_eq!(parts[3], "BEGIN p; END;");
        assert!(parts[5].starts_with("SHOW ERRORS"), "{}", parts[5]);
        assert_eq!(parts[6], "INSERT INTO t VALUES (1)");
        assert_eq!(parts[7], "COMMIT");
    }

    #[test]
    fn an_unfinished_body_is_an_error() {
        for (src, dialect, expect) in [
            (
                "SELECT 1; CREATE TRIGGER a AFTER INSERT ON t BEGIN SELECT 1;",
                Dialect::Sqlite,
                "CREATE TRIGGER",
            ),
            (
                "CREATE TRIGGER a AFTER INSERT ON t BEGIN SELECT CASE WHEN 1 THEN 2 END; -- END;",
                Dialect::Sqlite,
                "CREATE TRIGGER",
            ),
            (
                "CREATE FUNCTION f() RETURNS int BEGIN ATOMIC SELECT CASE WHEN true THEN 1 END;",
                Dialect::Postgres,
                "BEGIN ATOMIC",
            ),
            (
                "SELECT 1 FROM dual;\nBEGIN\n IF 1 = 1 THEN NULL; END IF;",
                Dialect::Oracle,
                "PL/SQL",
            ),
            (
                "CREATE PROCEDURE p IS PROCEDURE q IS BEGIN NULL; END;",
                Dialect::Oracle,
                "PL/SQL",
            ),
            ("SELECT 'x FROM dual;", Dialect::Oracle, "single-quoted"),
            (
                "SELECT 1; SELECT $a$ x;",
                Dialect::Postgres,
                "dollar-quoted",
            ),
        ] {
            assert!(finish_error(src, dialect).contains(expect), "{src}");
        }
    }

    /// Ten times the script takes about ten times as long, not a hundred.
    #[test]
    fn large_scripts_split_in_linear_time() {
        for (dialect, statement) in [
            (
                Dialect::Sqlite,
                "CREATE TRIGGER a AFTER INSERT ON t BEGIN SELECT 1; SELECT 2; END;\n",
            ),
            (
                Dialect::Postgres,
                "CREATE FUNCTION f() RETURNS int BEGIN ATOMIC SELECT 1; SELECT $1; END;\n",
            ),
            (Dialect::Oracle, "-- x\nBEGIN\n NULL;\nEND;\n/\n"),
            (Dialect::MySql, "INSERT INTO t VALUES (\"\", 'x;');\n"),
        ] {
            let time = |count: usize| {
                let src = statement.repeat(count);
                let started = std::time::Instant::now();
                assert_eq!(split_all(&src, dialect, 65536).len(), count);
                started.elapsed().as_secs_f64()
            };
            time(500);
            let (small, large) = (time(2_000), time(20_000));
            assert!(
                large < small * 40.0 + 0.5,
                "{dialect:?}: {small:.3}s then {large:.3}s"
            );
        }
        // One body that never ends its statement, and one long line.
        let body = format!(
            "CREATE TRIGGER a AFTER INSERT ON t BEGIN {} END;",
            "SELECT 1; ".repeat(200_000)
        );
        let started = std::time::Instant::now();
        assert_eq!(split_all(&body, Dialect::Sqlite, 65536).len(), 1);
        assert!(started.elapsed().as_secs() < 20);
    }

    /// The editor and Run SQL File cut a script in the same places.
    #[test]
    fn the_editor_splitter_agrees() {
        for (src, dialect) in [
            (
                "CREATE TRIGGER a AFTER INSERT ON t BEGIN SELECT CASE WHEN 1 THEN 2 END; DELETE FROM x; END;\nBEGIN; SELECT 1; END;",
                Dialect::Sqlite,
            ),
            (
                "CREATE FUNCTION f() RETURNS int BEGIN ATOMIC SELECT 1; SELECT CASE WHEN true THEN 1 END; END;\nBEGIN; SELECT 1; COMMIT;",
                Dialect::Postgres,
            ),
        ] {
            let editor: Vec<String> = crate::sqllex::split_statements(src, dialect)
                .iter()
                .map(|s| s.text.to_string())
                .collect();
            assert_eq!(texts(src, dialect), editor);
            assert_eq!(editor.len(), 4);
        }
    }
}
