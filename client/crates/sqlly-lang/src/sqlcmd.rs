//! SQLCMD mode: the client-side commands `sqlcmd`, SSMS and DacFx deployment
//! scripts use around T-SQL.
//!
//! None of this is T-SQL, and none of it can be sent to SQL Server: the server
//! would reject `:setvar` and `$(Name)` as syntax errors. So the script is
//! expanded on the client first, into plain T-SQL batches separated by `GO`,
//! and only that text is checked by the safety gates and run.
//!
//! Supported: `:setvar` (and removing a variable with a bare `:setvar Name`),
//! `$(Name)` everywhere outside comments, `:r` includes, `GO` with a repeat
//! count, `:on error exit|ignore`, and `:exit` / `:quit`. Refused with a clear
//! error: shell commands (`!!`), `:connect`, `:out`, `:error`, `:perftrace` and
//! the interactive commands, which only make sense in the `sqlcmd` program.
//!
//! Differences from `sqlcmd`, on purpose: a relative `:r` path is read from
//! the folder of the file that names it, not the current directory; operating
//! system environment variables are not script variables (callers pass values
//! explicitly, and set `SQLCMDSERVER` / `SQLCMDDBNAME`); `$(Name)` inside a
//! comment is left alone; and `:exit(query)` is refused rather than run.

use std::collections::{BTreeMap, HashSet};

use crate::DisplayMessage;

/// First line of a batch that must stop the run when it fails
/// (`:on error exit`). The engines look for it; it is a comment, so the server
/// ignores it.
pub const STOP_ON_ERROR_MARK: &str = "-- SQLLY: on error exit";

/// What the engine says when a marked batch failed and the rest of the run
/// was skipped. Engines speak plain text, so the app recognises this exact
/// sentence and shows its own translation in its place.
pub const STOPPED_ON_ERROR_TEXT: &str = "Stopped after the error: the script sets :on error exit, so the batches after it were not run.";

const MAX_INCLUDE_DEPTH: usize = 32;
const MAX_REPEAT: u64 = 10_000;
/// The expanded text is held in memory and sent batch by batch.
pub const DEFAULT_MAX_BYTES: usize = 256 * 1024 * 1024;

/// Reads the files named by `:r`.
pub trait IncludeSource {
    /// Reads `path` as named in a script; `from` is the identity of the file
    /// that names it (`None` for the main script). Returns the included file's
    /// identity (a canonical path, used to find include cycles) and its text.
    /// The error says why, to be placed in "… could not be included: {reason}".
    fn read(&mut self, from: Option<&str>, path: &str) -> Result<(String, String), DisplayMessage>;
}

/// For callers that cannot read files (the browser build).
pub struct NoIncludes;

impl IncludeSource for NoIncludes {
    fn read(
        &mut self,
        _from: Option<&str>,
        _path: &str,
    ) -> Result<(String, String), DisplayMessage> {
        Err(DisplayMessage::new(
            "services.sqlcmd.include_unavailable",
            "files cannot be included here",
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlcmdOptions {
    /// Values set before the script starts (`-v`, a profile, the built-ins).
    /// Names are matched without case, as `sqlcmd` does.
    pub variables: BTreeMap<String, String>,
    pub max_bytes: usize,
}

impl Default for SqlcmdOptions {
    fn default() -> Self {
        Self {
            variables: BTreeMap::new(),
            max_bytes: DEFAULT_MAX_BYTES,
        }
    }
}

/// Where a line of the expanded script came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineOrigin {
    /// Index into [`SqlcmdScript::files`]; 0 is the main script.
    pub file: usize,
    /// Zero-based line in that file.
    pub line: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlcmdBatch {
    pub sql: String,
    /// Runs this many times (`GO 5`).
    pub repeat: u64,
    /// `:on error exit` was in force: a failure stops the run.
    pub stop_on_error: bool,
    /// The origin of each line of `sql`.
    pub lines: Vec<LineOrigin>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlcmdScript {
    pub batches: Vec<SqlcmdBatch>,
    /// `files[0]` is the main script (its identity, or empty); the rest are
    /// the included files in the order they were first read.
    pub files: Vec<String>,
    /// The variables as they stood at the end.
    pub variables: BTreeMap<String, String>,
    /// The script ended at `:exit` or `:quit`.
    pub exited: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlcmdError {
    /// The file it was found in: empty for the main script.
    pub file: String,
    /// Zero-based line.
    pub line: usize,
    pub message: DisplayMessage,
}

impl std::fmt::Display for SqlcmdError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.file.is_empty() {
            write!(f, "line {}: {}", self.line + 1, self.message.fallback())
        } else {
            write!(
                f,
                "{} line {}: {}",
                self.file,
                self.line + 1,
                self.message.fallback()
            )
        }
    }
}

impl std::error::Error for SqlcmdError {}

impl SqlcmdScript {
    /// The T-SQL to send: every batch (repeated as asked) followed by `GO`,
    /// with [`STOP_ON_ERROR_MARK`] heading the batches that must stop the run.
    /// Also returns where each of its lines came from (`None` for the lines
    /// SQLLY added).
    pub fn to_sql(&self) -> (String, Vec<Option<LineOrigin>>) {
        let mut sql = String::new();
        let mut origins = Vec::new();
        for batch in &self.batches {
            for _ in 0..batch.repeat {
                if batch.stop_on_error {
                    sql.push_str(STOP_ON_ERROR_MARK);
                    sql.push('\n');
                    origins.push(None);
                }
                // Every line of a batch ends in a newline, one per origin.
                sql.push_str(&batch.sql);
                origins.extend(batch.lines.iter().copied().map(Some));
                sql.push_str("GO\n");
                origins.push(None);
            }
        }
        (sql, origins)
    }

    pub fn stops_on_error(&self) -> bool {
        self.batches.iter().any(|batch| batch.stop_on_error)
    }
}

/// Expands a SQLCMD-mode script. `main` names the script for includes (its
/// path, or `None` when it has not been saved).
pub fn expand(
    text: &str,
    main: Option<&str>,
    options: &SqlcmdOptions,
    includes: &mut dyn IncludeSource,
) -> Result<SqlcmdScript, SqlcmdError> {
    let mut expander = Expander {
        variables: options
            .variables
            .iter()
            .map(|(name, value)| (name.to_ascii_uppercase(), (name.clone(), value.clone())))
            .collect(),
        includes,
        files: vec![main.unwrap_or_default().to_string()],
        open: HashSet::new(),
        batches: Vec::new(),
        current: Pending::default(),
        stop_on_error: false,
        exited: false,
        bytes: 0,
        max_bytes: options.max_bytes,
    };
    if let Some(main) = main {
        expander.open.insert(main.to_string());
    }
    expander.file(text, 0, 0)?;
    if !expander.exited {
        expander.finish_batch(1);
    }
    Ok(SqlcmdScript {
        batches: expander.batches,
        files: expander.files,
        variables: expander.variables.into_values().collect(),
        exited: expander.exited,
    })
}

#[derive(Default)]
struct Pending {
    sql: String,
    lines: Vec<LineOrigin>,
}

struct Expander<'a> {
    /// Upper-cased name → (name as set, value).
    variables: BTreeMap<String, (String, String)>,
    includes: &'a mut dyn IncludeSource,
    files: Vec<String>,
    /// Files being read right now, to stop an include cycle.
    open: HashSet<String>,
    batches: Vec<SqlcmdBatch>,
    current: Pending,
    stop_on_error: bool,
    exited: bool,
    bytes: usize,
    max_bytes: usize,
}

/// What the lexer was inside of at the end of a line.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Inside {
    Code,
    /// Depth of nested `/* */` comments.
    Comment(u32),
    String,
    Bracket,
    Quoted,
}

impl Expander<'_> {
    fn error(&self, file: usize, line: usize, message: DisplayMessage) -> SqlcmdError {
        SqlcmdError {
            file: if file == 0 {
                String::new()
            } else {
                self.files[file].clone()
            },
            line,
            message,
        }
    }

    fn file(&mut self, text: &str, file: usize, depth: usize) -> Result<(), SqlcmdError> {
        let mut inside = Inside::Code;
        for (index, raw) in text.split_inclusive('\n').enumerate() {
            if self.exited {
                return Ok(());
            }
            let line = raw.trim_end_matches(['\n', '\r']);
            if inside == Inside::Code
                && let Some(command) = command(line)
            {
                self.command(command, file, index, depth)?;
                continue;
            }
            let (expanded, after) = self.substitute(line, inside, file, index)?;
            inside = after;
            self.push_line(&expanded, LineOrigin { file, line: index }, file, index)?;
        }
        Ok(())
    }

    fn push_line(
        &mut self,
        line: &str,
        origin: LineOrigin,
        file: usize,
        index: usize,
    ) -> Result<(), SqlcmdError> {
        self.count_bytes(line.len() + 1, file, index)?;
        self.current.sql.push_str(line);
        self.current.sql.push('\n');
        self.current.lines.push(origin);
        Ok(())
    }

    /// Counts text toward the expanded size limit.
    fn count_bytes(&mut self, more: usize, file: usize, line: usize) -> Result<(), SqlcmdError> {
        self.bytes = self.bytes.saturating_add(more);
        if self.bytes > self.max_bytes {
            return Err(self.error(
                file,
                line,
                DisplayMessage::new(
                    "services.sqlcmd.too_large",
                    format!(
                        "The expanded script is larger than {} MB.",
                        self.max_bytes / (1024 * 1024)
                    ),
                )
                .with_arg("megabytes", (self.max_bytes / (1024 * 1024)).to_string()),
            ));
        }
        Ok(())
    }

    fn finish_batch(&mut self, repeat: u64) {
        let pending = std::mem::take(&mut self.current);
        if pending.sql.trim().is_empty() {
            return;
        }
        self.batches.push(SqlcmdBatch {
            sql: pending.sql,
            repeat,
            stop_on_error: self.stop_on_error,
            lines: pending.lines,
        });
    }

    fn command(
        &mut self,
        command: Command<'_>,
        file: usize,
        line: usize,
        depth: usize,
    ) -> Result<(), SqlcmdError> {
        match command {
            Command::Go(count) => {
                let repeat = match count {
                    None => 1,
                    Some(text) => {
                        match text.parse::<u64>() {
                            Ok(n) if (1..=MAX_REPEAT).contains(&n) => n,
                            _ => {
                                return Err(self.error(
                                file,
                                line,
                                DisplayMessage::new(
                                    "services.sqlcmd.go_count",
                                    format!("GO can repeat a batch 1 to {MAX_REPEAT} times, not {text}."),
                                )
                                .with_arg("count", text)
                                .with_arg("max", MAX_REPEAT.to_string()),
                            ));
                            }
                        }
                    }
                };
                // `GO n` sends the batch n times: count every copy.
                let copies = usize::try_from(repeat.saturating_sub(1)).unwrap_or(usize::MAX);
                self.count_bytes(self.current.sql.len().saturating_mul(copies), file, line)?;
                self.finish_batch(repeat);
            }
            Command::SetVar(rest) => self.setvar(rest, file, line)?,
            Command::Include(rest) => {
                let (path, _) = self.substitute(rest, Inside::Code, file, line)?;
                let path = unquote(path.trim());
                if path.is_empty() {
                    return Err(self.error(
                        file,
                        line,
                        DisplayMessage::new(
                            "services.sqlcmd.include_path",
                            ":r needs a file name.",
                        ),
                    ));
                }
                self.include(&path, file, line, depth)?;
            }
            Command::OnError(mode) => match mode.to_ascii_lowercase().as_str() {
                "exit" => self.stop_on_error = true,
                "ignore" => self.stop_on_error = false,
                _ => {
                    return Err(self.error(
                        file,
                        line,
                        DisplayMessage::new(
                            "services.sqlcmd.on_error",
                            format!(":on error takes exit or ignore, not {mode}."),
                        )
                        .with_arg("mode", mode),
                    ));
                }
            },
            Command::Exit { run_batch } => {
                if run_batch {
                    self.finish_batch(1);
                } else {
                    self.current = Pending::default();
                }
                self.exited = true;
            }
            Command::Refused(name) => {
                return Err(self.error(
                    file,
                    line,
                    DisplayMessage::new(
                        "services.sqlcmd.shell_refused",
                        format!("{name} runs a command on this computer; SQLLY does not run operating system commands from scripts."),
                    )
                    .with_arg("command", name),
                ));
            }
            Command::Unsupported(name) => {
                return Err(self.error(
                    file,
                    line,
                    DisplayMessage::new(
                        "services.sqlcmd.unsupported",
                        format!("{name} works only in the sqlcmd program and is not supported in SQLCMD mode."),
                    )
                    .with_arg("command", name),
                ));
            }
            Command::Unknown(name) => {
                return Err(self.error(
                    file,
                    line,
                    DisplayMessage::new(
                        "services.sqlcmd.unknown",
                        format!("{name} is not a SQLCMD command."),
                    )
                    .with_arg("command", name),
                ));
            }
        }
        Ok(())
    }

    fn setvar(&mut self, rest: &str, file: usize, line: usize) -> Result<(), SqlcmdError> {
        let rest = rest.trim();
        let name_end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let (name, value) = (&rest[..name_end], rest[name_end..].trim());
        if !is_variable_name(name) {
            return Err(self.error(
                file,
                line,
                DisplayMessage::new(
                    "services.sqlcmd.variable_name",
                    format!(
                        ":setvar needs a variable name made of letters, digits and _, not {name:?}."
                    ),
                )
                .with_arg("name", name),
            ));
        }
        let key = name.to_ascii_uppercase();
        if value.is_empty() {
            self.variables.remove(&key);
            return Ok(());
        }
        let value = if let Some(quoted) = value.strip_prefix('"') {
            match parse_quoted(quoted) {
                Some(value) => value,
                None => {
                    return Err(self.error(
                        file,
                        line,
                        DisplayMessage::new(
                            "services.sqlcmd.variable_value",
                            format!("The value of {name} has an unclosed quote."),
                        )
                        .with_arg("name", name),
                    ));
                }
            }
        } else if value.contains(char::is_whitespace) {
            return Err(self.error(
                file,
                line,
                DisplayMessage::new(
                    "services.sqlcmd.variable_spaces",
                    format!("Put the value of {name} in double quotes: it contains spaces."),
                )
                .with_arg("name", name),
            ));
        } else {
            value.to_string()
        };
        self.variables.insert(key, (name.to_string(), value));
        Ok(())
    }

    fn include(
        &mut self,
        path: &str,
        file: usize,
        line: usize,
        depth: usize,
    ) -> Result<(), SqlcmdError> {
        if depth >= MAX_INCLUDE_DEPTH {
            return Err(self.error(
                file,
                line,
                DisplayMessage::new(
                    "services.sqlcmd.include_depth",
                    format!("Includes are nested more than {MAX_INCLUDE_DEPTH} deep."),
                )
                .with_arg("depth", MAX_INCLUDE_DEPTH.to_string()),
            ));
        }
        let from = (!self.files[file].is_empty()).then(|| self.files[file].clone());
        let (identity, text) = self
            .includes
            .read(from.as_deref(), path)
            .map_err(|reason| {
                self.error(
                    file,
                    line,
                    DisplayMessage::new(
                        "services.sqlcmd.include_failed",
                        format!("{path} could not be included: {reason}"),
                    )
                    .with_arg("path", path)
                    .with_message_arg("reason", reason),
                )
            })?;
        if !self.open.insert(identity.clone()) {
            return Err(self.error(
                file,
                line,
                DisplayMessage::new(
                    "services.sqlcmd.include_cycle",
                    format!("{path} includes itself, directly or through other files."),
                )
                .with_arg("path", path),
            ));
        }
        let index = match self.files.iter().position(|known| *known == identity) {
            Some(index) => index,
            None => {
                self.files.push(identity.clone());
                self.files.len() - 1
            }
        };
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text).to_string();
        let result = self.file(&text, index, depth + 1);
        self.open.remove(&identity);
        result
    }

    /// Replaces `$(Name)` outside comments; reports what the line ends inside.
    fn substitute(
        &self,
        line: &str,
        mut inside: Inside,
        file: usize,
        index: usize,
    ) -> Result<(String, Inside), SqlcmdError> {
        let bytes = line.as_bytes();
        let mut out = String::with_capacity(line.len());
        let mut i = 0;
        while i < bytes.len() {
            let c = bytes[i];
            let next = bytes.get(i + 1).copied();
            match inside {
                Inside::Comment(depth) => {
                    if c == b'*' && next == Some(b'/') {
                        inside = if depth == 1 {
                            Inside::Code
                        } else {
                            Inside::Comment(depth - 1)
                        };
                        out.push_str("*/");
                        i += 2;
                        continue;
                    }
                    if c == b'/' && next == Some(b'*') {
                        inside = Inside::Comment(depth + 1);
                        out.push_str("/*");
                        i += 2;
                        continue;
                    }
                }
                Inside::Code => {
                    if c == b'-' && next == Some(b'-') {
                        out.push_str(&line[i..]);
                        return Ok((out, Inside::Code));
                    }
                    if c == b'/' && next == Some(b'*') {
                        inside = Inside::Comment(1);
                        out.push_str("/*");
                        i += 2;
                        continue;
                    }
                    match c {
                        b'\'' => inside = Inside::String,
                        b'[' => inside = Inside::Bracket,
                        b'"' => inside = Inside::Quoted,
                        _ => {}
                    }
                }
                // A doubled closing character stays inside; one alone ends it.
                Inside::String | Inside::Bracket | Inside::Quoted => {
                    let close = match inside {
                        Inside::String => b'\'',
                        Inside::Bracket => b']',
                        _ => b'"',
                    };
                    if c == close {
                        if next == Some(close) {
                            out.push(c as char);
                            out.push(c as char);
                            i += 2;
                            continue;
                        }
                        inside = Inside::Code;
                    }
                }
            }
            if !matches!(inside, Inside::Comment(_))
                && c == b'$'
                && next == Some(b'(')
                && let Some(close) = line[i + 2..].find(')')
            {
                let name = &line[i + 2..i + 2 + close];
                if is_variable_name(name) {
                    let Some((_, value)) = self.variables.get(&name.to_ascii_uppercase()) else {
                        return Err(self.error(
                            file,
                            index,
                            DisplayMessage::new(
                                "services.sqlcmd.variable_missing",
                                format!("The variable {name} has no value. Set it with :setvar {name} \"value\"."),
                            )
                            .with_arg("name", name),
                        ));
                    };
                    out.push_str(value);
                    i += close + 3;
                    continue;
                }
            }
            // Copy one whole character.
            let width = line[i..].chars().next().map_or(1, char::len_utf8);
            out.push_str(&line[i..i + width]);
            i += width;
        }
        Ok((out, inside))
    }
}

enum Command<'a> {
    Go(Option<&'a str>),
    SetVar(&'a str),
    Include(&'a str),
    OnError(&'a str),
    Exit { run_batch: bool },
    Refused(&'a str),
    Unsupported(&'a str),
    Unknown(&'a str),
}

/// The SQLCMD command on a line, if the line is one. Only a whole line that
/// starts (after blanks) with a command counts; `GO` takes the same rule.
fn command(line: &str) -> Option<Command<'_>> {
    let text = line.trim();
    if let Some(rest) = text.strip_prefix("!!") {
        let _ = rest;
        return Some(Command::Refused("!!"));
    }
    let word_end = text
        .find(|c: char| c.is_whitespace() || c == '(')
        .unwrap_or(text.len());
    let (word, rest) = (&text[..word_end], text[word_end..].trim());
    if word.eq_ignore_ascii_case("go") {
        // `GO 5`; `GO` followed by anything else is not a separator (the same
        // rule the batch splitter uses), and `GO -- comment` is.
        let rest = rest.split("--").next().unwrap_or_default().trim();
        return match rest {
            "" => Some(Command::Go(None)),
            count if count.chars().all(|c| c.is_ascii_digit()) => Some(Command::Go(Some(count))),
            _ => None,
        };
    }
    // `::` starts an old T-SQL function call, not a command.
    let name = word
        .strip_prefix(':')
        .filter(|n| !n.is_empty() && !n.starts_with(':'))?;
    Some(match name.to_ascii_lowercase().as_str() {
        "setvar" => Command::SetVar(rest),
        "r" => Command::Include(rest),
        "on" => {
            let mut words = rest.split_whitespace();
            match (words.next(), words.next(), words.next()) {
                (Some(error), Some(mode), None) if error.eq_ignore_ascii_case("error") => {
                    Command::OnError(mode)
                }
                _ => Command::OnError(rest),
            }
        }
        "exit" | "quit" if rest.is_empty() => Command::Exit { run_batch: false },
        "exit" if rest == "()" => Command::Exit { run_batch: true },
        "!!" => Command::Refused(":!!"),
        "exit" => Command::Unsupported(":exit(query)"),
        "connect" | "out" | "error" | "perftrace" | "serverlist" | "list" | "listvar" | "reset"
        | "ed" | "help" | "xml" => Command::Unsupported(word),
        _ => Command::Unknown(word),
    })
}

fn is_variable_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
}

/// The text of a `"…"` value whose opening quote is already gone; `""` is a
/// quote. `None` when it never closes.
fn parse_quoted(text: &str) -> Option<String> {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '"' {
            if chars.peek() == Some(&'"') {
                chars.next();
                out.push('"');
                continue;
            }
            return chars.all(char::is_whitespace).then_some(out);
        }
        out.push(c);
    }
    None
}

fn unquote(text: &str) -> String {
    text.strip_prefix('"')
        .and_then(parse_quoted)
        .unwrap_or_else(|| text.to_string())
}

/// The script as the T-SQL analysers should see it, byte for byte the same
/// length: SQLCMD command lines become blanks and `$(Name)` becomes the
/// identifier-like `__Name_`, so validation, highlighting and completion keep
/// working and their positions still match the editor.
pub fn mask_for_analysis(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for raw in text.split_inclusive('\n') {
        let line = raw.trim_end_matches(['\n', '\r']);
        let ending = &raw[line.len()..];
        if let Some(command) = command(line)
            && !matches!(command, Command::Go(_))
        {
            out.extend(
                line.chars()
                    .map(|c| if c.is_whitespace() { c } else { ' ' }),
            );
            // Keep the byte length when a character is wider than one byte.
            let written: usize = line
                .chars()
                .map(|c| if c.is_whitespace() { c.len_utf8() } else { 1 })
                .sum();
            out.extend(std::iter::repeat_n(' ', line.len() - written));
        } else if let Some(Command::Go(Some(_))) = command(line) {
            let go = line
                .find(|c: char| c.eq_ignore_ascii_case(&'g'))
                .unwrap_or(0);
            out.push_str(&line[..go + 2]);
            out.extend(std::iter::repeat_n(' ', line.len() - go - 2));
        } else {
            let mut rest = line;
            while let Some(start) = rest.find("$(") {
                out.push_str(&rest[..start]);
                let tail = &rest[start + 2..];
                match tail.find(')') {
                    Some(close) if is_variable_name(&tail[..close]) => {
                        out.push_str("__");
                        out.push_str(&tail[..close]);
                        out.push('_');
                        rest = &tail[close + 1..];
                    }
                    _ => {
                        out.push_str("$(");
                        rest = tail;
                    }
                }
            }
            out.push_str(rest);
        }
        out.push_str(ending);
    }
    out
}

/// Whether a script has SQLCMD command lines (`:setvar`, `:r`, `:on error`,
/// `:connect`, `!!` …), which SQL Server can never run as T-SQL. `$(Name)`
/// alone does not count: it can be ordinary text inside a string.
pub fn looks_like_sqlcmd(text: &str) -> bool {
    let mut state = LexState::default();
    text.lines().any(|line| {
        let in_code = state.in_code();
        state.advance(line);
        in_code
            && matches!(
                command(line),
                Some(
                    Command::SetVar(_)
                        | Command::Include(_)
                        | Command::OnError(_)
                        | Command::Exit { .. }
                        | Command::Refused(_)
                        | Command::Unsupported(_)
                )
            )
    })
}

/// Whether a line starts inside a block comment, string or bracketed name
/// that an earlier line opened, so a `:setvar` there is text, not a command.
#[derive(Default)]
struct LexState {
    comment_depth: usize,
    quote: Option<u8>,
}

impl LexState {
    fn in_code(&self) -> bool {
        self.comment_depth == 0 && self.quote.is_none()
    }

    fn advance(&mut self, line: &str) {
        let bytes = line.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let c = bytes[i];
            let next = bytes.get(i + 1).copied();
            if let Some(quote) = self.quote {
                if c == quote {
                    if next == Some(quote) {
                        i += 1;
                    } else {
                        self.quote = None;
                    }
                }
            } else if self.comment_depth > 0 {
                if c == b'*' && next == Some(b'/') {
                    self.comment_depth -= 1;
                    i += 1;
                } else if c == b'/' && next == Some(b'*') {
                    self.comment_depth += 1;
                    i += 1;
                }
            } else {
                match (c, next) {
                    (b'-', Some(b'-')) => return,
                    (b'/', Some(b'*')) => {
                        self.comment_depth = 1;
                        i += 1;
                    }
                    (b'\'', _) | (b'"', _) => self.quote = Some(c),
                    (b'[', _) => self.quote = Some(b']'),
                    _ => {}
                }
            }
            i += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Files(Vec<(&'static str, &'static str)>);

    impl IncludeSource for Files {
        fn read(
            &mut self,
            _from: Option<&str>,
            path: &str,
        ) -> Result<(String, String), DisplayMessage> {
            self.0
                .iter()
                .find(|(name, _)| *name == path)
                .map(|(name, text)| (name.to_string(), text.to_string()))
                .ok_or_else(|| DisplayMessage::raw("not found"))
        }
    }

    fn run(text: &str) -> Result<SqlcmdScript, SqlcmdError> {
        expand(text, None, &SqlcmdOptions::default(), &mut NoIncludes)
    }

    fn sql(text: &str) -> String {
        run(text).expect("expands").to_sql().0
    }

    #[test]
    fn variables_are_set_used_and_removed() {
        let script = run(":setvar Db \"Shop\"\n:setvar Tag v1\nUSE [$(db)];\nSELECT '$(Tag)' AS t; -- $(Gone) in a comment\n:setvar Tag\nGO\n")
            .expect("expands");
        assert_eq!(script.batches.len(), 1);
        assert_eq!(
            script.batches[0].sql,
            "USE [Shop];\nSELECT 'v1' AS t; -- $(Gone) in a comment\n"
        );
        assert_eq!(script.variables.get("Tag"), None);
        assert_eq!(script.variables["Db"], "Shop");
        assert_eq!(
            script.batches[0].lines,
            [
                LineOrigin { file: 0, line: 2 },
                LineOrigin { file: 0, line: 3 }
            ]
        );
    }

    #[test]
    fn a_missing_variable_names_itself_and_its_line() {
        let error = run("SELECT 1\nGO\nSELECT $(Nope)").expect_err("missing");
        assert_eq!(error.line, 2);
        assert!(error.message.fallback().contains("Nope"));
    }

    #[test]
    fn comments_and_strings_hide_commands_and_variables() {
        let text = "/* :setvar X 1\n$(X) */\nSELECT ':r nothing', N'it''s $(Y)'\n";
        let error = run(text).expect_err("Y is still a variable inside a string");
        assert!(error.message.fallback().contains('Y'));
        let mut options = SqlcmdOptions::default();
        options.variables.insert("y".into(), "ok".into());
        let script = expand(text, None, &options, &mut NoIncludes).expect("expands");
        assert_eq!(
            script.batches[0].sql,
            "/* :setvar X 1\n$(X) */\nSELECT ':r nothing', N'it''s ok'\n"
        );
    }

    #[test]
    fn go_repeats_and_separates() {
        let (text, origins) = run("INSERT t DEFAULT VALUES\nGO 3\nSELECT 1\ngo -- done\nGO x\n")
            .expect("expands")
            .to_sql();
        assert_eq!(text.matches("INSERT t").count(), 3);
        // `GO x` is not a separator, so it is sent as SQL (and fails there).
        assert!(text.contains("SELECT 1\nGO\nGO x\nGO\n"), "{text}");
        assert_eq!(text.lines().count(), origins.len());
        assert!(run("SELECT 1\nGO 0").is_err());
        assert!(run("SELECT 1\nGO 99999999").is_err());
    }

    #[test]
    fn on_error_exit_marks_the_batches_it_covers() {
        let script = run("SELECT 1\nGO\n:on error exit\nSELECT 2\nGO\n:on error ignore\nSELECT 3")
            .expect("expands");
        assert_eq!(
            script
                .batches
                .iter()
                .map(|b| b.stop_on_error)
                .collect::<Vec<_>>(),
            [false, true, false]
        );
        let (text, origins) = script.to_sql();
        assert!(text.contains(&format!("{STOP_ON_ERROR_MARK}\nSELECT 2\n")));
        assert_eq!(
            origins[text.lines().position(|l| l == "SELECT 2").expect("line")],
            Some(LineOrigin { file: 0, line: 3 })
        );
        assert!(run(":on error maybe").is_err());
    }

    #[test]
    fn exit_and_quit_end_the_script() {
        let script = run("SELECT 1\nGO\nSELECT 2\n:quit\nSELECT 3").expect("expands");
        assert!(script.exited);
        assert_eq!(script.batches.len(), 1);
        let script = run("SELECT 2\n:exit()\nSELECT 3").expect("expands");
        assert_eq!(script.batches.len(), 1);
        assert_eq!(script.batches[0].sql, "SELECT 2\n");
    }

    #[test]
    fn includes_are_read_with_their_own_lines_and_cycles_stop() {
        let mut files = Files(vec![
            ("a.sql", ":setvar T Orders\nSELECT * FROM $(T)\n"),
            ("loop.sql", ":r loop.sql\n"),
        ]);
        let script = expand(
            "SELECT 0\n:r \"a.sql\"\nGO\nSELECT '$(T)'",
            Some("main.sql"),
            &SqlcmdOptions::default(),
            &mut files,
        )
        .expect("expands");
        assert_eq!(script.batches[0].sql, "SELECT 0\nSELECT * FROM Orders\n");
        assert_eq!(script.batches[0].lines[1], LineOrigin { file: 1, line: 1 });
        assert_eq!(script.files, ["main.sql", "a.sql"]);
        assert_eq!(script.batches[1].sql, "SELECT 'Orders'\n");

        let error = expand(
            ":r loop.sql",
            Some("main.sql"),
            &SqlcmdOptions::default(),
            &mut files,
        )
        .expect_err("cycle");
        assert!(error.message.fallback().contains("includes itself"));
        let error = expand(":r gone.sql", None, &SqlcmdOptions::default(), &mut files)
            .expect_err("missing");
        assert!(error.message.fallback().contains("not found"));
        assert!(run(":r x.sql").is_err());
    }

    #[test]
    fn shell_and_interactive_commands_are_refused_by_name() {
        for (line, expected) in [
            ("!! rm -rf /", "!!"),
            (":!! dir", ":!!"),
            (":connect other", ":connect"),
            (":out file.txt", ":out"),
            (":exit(SELECT 1)", ":exit(query)"),
            (":frobnicate", ":frobnicate"),
        ] {
            let error = run(line).expect_err(line);
            assert!(
                error.message.fallback().contains(expected),
                "{line}: {}",
                error.message.fallback()
            );
        }
        // `::` is old T-SQL, not a command.
        assert_eq!(sql("SELECT *\n::fn_x()"), "SELECT *\n::fn_x()\nGO\n");
    }

    #[test]
    fn setvar_values_follow_sqlcmd_quoting() {
        let script = run(":setvar A \"say \"\"hi\"\"\"\n:setvar B plain\nSELECT '$(A)', '$(B)'")
            .expect("expands");
        assert_eq!(script.batches[0].sql, "SELECT 'say \"hi\"', 'plain'\n");
        assert!(run(":setvar A two words").is_err());
        assert!(run(":setvar A \"open").is_err());
        assert!(run(":setvar 1bad x").is_err());
    }

    #[test]
    fn a_dacfx_deployment_script_expands() {
        let text = ":setvar DatabaseName \"Shop\"\n:setvar __IsSqlCmdEnabled \"True\"\nGO\n:on error exit\nGO\nIF N'$(__IsSqlCmdEnabled)' NOT LIKE N'True'\n    BEGIN\n        PRINT N'SQLCMD mode must be enabled to successfully execute this script.';\n        SET NOEXEC ON;\n    END\nGO\nUSE [$(DatabaseName)];\nGO\n";
        let (text, _) = run(text).expect("expands").to_sql();
        assert!(text.contains("IF N'True' NOT LIKE N'True'"));
        assert!(text.contains("USE [Shop];"));
        assert!(!text.contains(":setvar"));
    }

    #[test]
    fn the_size_limit_holds_through_repeats_and_includes() {
        let options = SqlcmdOptions {
            max_bytes: 100,
            ..SqlcmdOptions::default()
        };
        let long = "x".repeat(200);
        assert!(expand(&format!("SELECT '{long}'"), None, &options, &mut NoIncludes).is_err());
    }

    #[test]
    fn masking_keeps_every_position() {
        let text = ":setvar Db \"Shop\"\nUSE [$(Db)]; -- é\nGO 2\n:r x.sql\nSELECT 'ñ $(Db)'\n";
        let masked = mask_for_analysis(text);
        assert_eq!(masked.len(), text.len());
        assert_eq!(masked.lines().count(), text.lines().count());
        assert!(masked.contains("USE [__Db_];"));
        assert!(masked.contains("\nGO  \n"));
        assert!(!masked.contains("setvar") && !masked.contains(":r"));
        assert!(looks_like_sqlcmd(text));
        assert!(!looks_like_sqlcmd("SELECT 1\nGO\n"));
        assert!(!looks_like_sqlcmd("SELECT '$(not a command)'\n"));
        assert!(looks_like_sqlcmd("SELECT 1\n!! dir\n"));
    }

    #[test]
    fn go_repeats_count_toward_the_size_limit() {
        let options = SqlcmdOptions {
            max_bytes: 1000,
            ..SqlcmdOptions::default()
        };
        let text = format!("SELECT '{}'\nGO 100\n", "x".repeat(50));
        let error = expand(&text, None, &options, &mut NoIncludes).expect_err("too large");
        assert_eq!(error.message.key(), Some("services.sqlcmd.too_large"));
        let small = format!("SELECT '{}'\nGO 5\n", "x".repeat(50));
        assert!(expand(&small, None, &options, &mut NoIncludes).is_ok());
    }

    #[test]
    fn command_lines_inside_comments_or_strings_are_not_sqlcmd() {
        assert!(!looks_like_sqlcmd("/* notes\n:setvar X 1\n*/\nSELECT 1"));
        assert!(!looks_like_sqlcmd(
            "/* a /* nested */\n:r other.sql\n*/ SELECT 1"
        ));
        assert!(!looks_like_sqlcmd("SELECT 'first\n:setvar X 1\nlast'"));
        assert!(!looks_like_sqlcmd("SELECT 'it''s\n:r x.sql'"));
        assert!(looks_like_sqlcmd("/* done */\n:setvar X 1\nSELECT $(X)"));
        assert!(looks_like_sqlcmd("-- 'not a string\n:setvar X 1"));
    }

    /// Timing, not a check: `cargo test -p sqlly-lang --release --lib -- --ignored sqlcmd_timing --nocapture`.
    #[test]
    #[ignore = "timing only"]
    fn sqlcmd_timing() {
        let mut text = String::from(":setvar T Orders\n:on error exit\n");
        for i in 0..100_000 {
            text.push_str(&format!(
                "INSERT INTO dbo.$(T) (Id, Name) VALUES ({i}, N'name {i} with some padding to make the line longer')\nGO\n"
            ));
        }
        let megabytes = text.len() as f64 / 1_048_576.0;
        let started = std::time::Instant::now();
        let script =
            expand(&text, None, &SqlcmdOptions::default(), &mut NoIncludes).expect("expands");
        let expanded = started.elapsed();
        let started = std::time::Instant::now();
        let (sql, _) = script.to_sql();
        let joined = started.elapsed();
        let started = std::time::Instant::now();
        let masked = mask_for_analysis(&text);
        let masking = started.elapsed();
        let started = std::time::Instant::now();
        let detected = looks_like_sqlcmd(&text);
        let detecting = started.elapsed();
        assert_eq!(masked.len(), text.len());
        assert!(detected);
        eprintln!(
            "{megabytes:.1} MB, {} batches: expand {expanded:?}, to_sql {joined:?} ({:.1} MB), mask {masking:?}, detect {detecting:?}",
            script.batches.len(),
            sql.len() as f64 / 1_048_576.0
        );
    }
}
