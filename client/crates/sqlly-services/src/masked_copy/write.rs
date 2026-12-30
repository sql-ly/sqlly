//! Writing the copy: statement order and spelling per engine, sent to a
//! database or to a script file. Both get the same statements.

use std::collections::{BTreeSet, HashMap};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use sqlly_core::{CellValue, DisplayMessage, StudioError, StudioResult};
use sqlly_lang::sqllex::{ScriptUnit, StreamSplitter, strip_leading_comments};

use super::engine::CopyEngine;
use super::mask::MaskKey;
use super::messages::{display, failure, failure_from, message, with_detail};
use super::plan::AcceptedPoint;
use super::run::TableCount;
use super::schema::{Column, DatabaseSchema, Relationship, Table, TableId, text};
use super::session::Session;
use super::unfinished::Unfinished;

/// One statement stays below this, well under every server's packet limit.
const MAX_STATEMENT_BYTES: usize = 1024 * 1024;

pub(super) enum Output {
    Database(Box<Session>),
    Script(Script),
}

pub(super) struct Script {
    engine: CopyEngine,
    file: std::io::BufWriter<Unfinished>,
    /// Inside the transaction, where SQL Server needs help to stop.
    guarded: bool,
}

fn file_failure(error: impl std::fmt::Display) -> sqlly_core::StudioError {
    failure("errors.file_failed", &[("detail", &error.to_string())])
}

impl Script {
    /// Writes beside `path` and only takes its name when complete.
    pub fn create(engine: CopyEngine, path: &Path) -> StudioResult<Self> {
        let file = Unfinished::create(path).map_err(file_failure)?;
        let mut script = Self {
            engine,
            file: std::io::BufWriter::new(file),
            guarded: false,
        };
        script.line("-- Masked copy written by SQLly. Pseudonymised data: treat it with care.")?;
        script.line("-- Check which database you are connected to before you run it.")?;
        script.line(match engine {
            CopyEngine::MySql => {
                "-- In a database that is not empty it reports an error and changes nothing: the session is read-only by then, also for whatever you run in it afterwards."
            }
            _ => {
                "-- In a database that is not empty it reports an error and changes nothing, even if your client goes on after errors."
            }
        })?;
        script.line("-- In an empty database, let your client stop at the first error. If the connection breaks, start again: a new session has not been checked.")?;
        if let Some(line) = match engine {
            CopyEngine::Sqlite => Some("-- Run with: sqlite3 -bail target.db < this-file.sql"),
            CopyEngine::SqlServer => Some(
                "-- With sqlcmd, use -b: without it, sqlcmd reports success even when the copy failed. On Windows, also use -f 65001: this file is UTF-8.",
            ),
            CopyEngine::MySql => Some(
                "-- Never use --force: it keeps the rows that did fit. After an error the new tables stay behind, empty.",
            ),
            CopyEngine::Postgres => None,
        } {
            script.line(line)?;
        }
        Ok(script)
    }

    fn line(&mut self, text: &str) -> StudioResult<()> {
        writeln!(self.file, "{text}").map_err(file_failure)
    }

    fn statement(&mut self, sql: &str) -> StudioResult<()> {
        let sql = &*keep_line_ends(self.engine, sql.trim_end());
        match self.engine {
            CopyEngine::SqlServer => {
                // After an error the later batches of a script still run, by
                // then outside the transaction. This stops them.
                if self.guarded {
                    self.line("IF @@TRANCOUNT = 0 SET NOEXEC ON;")?;
                }
                self.line(&safe_for_sqlcmd(sql))?;
                self.line("GO")
            }
            CopyEngine::MySql if is_routine(sql) => {
                let mut end = "$$".to_string();
                while sql.contains(&end) {
                    end.insert(1, '/');
                }
                self.line(&format!("DELIMITER {end}"))?;
                self.line(sql.trim_end_matches(';'))?;
                self.line(&end)?;
                self.line("DELIMITER ;")
            }
            _ if sql.ends_with(';') => self.line(sql),
            _ => self.line(&format!("{sql};")),
        }
    }

    /// Gives the session back as it was, after the last statement that writes.
    pub fn release(&mut self) -> StudioResult<()> {
        match self.engine {
            CopyEngine::SqlServer => {
                self.line("SET NOEXEC OFF;")?;
                self.line("GO")?;
            }
            CopyEngine::Postgres => {
                self.line("RESET default_transaction_read_only;")?;
                self.line("RESET search_path;")?;
            }
            _ => {}
        }
        Ok(())
    }

    pub fn finish(self) -> StudioResult<PathBuf> {
        let file = self.file.into_inner().map_err(file_failure)?;
        file.finish().map_err(|error| {
            StudioError::QueryExecutionMessage(with_detail(
                "errors.file_failed",
                &[],
                error.message(),
            ))
        })
    }
}

/// Line ends as clients change them, and the end of a file on Windows.
const CHANGED: [char; 3] = ['\r', '\n', '\u{1a}'];

/// Comments, strings and quoted names. A string with a letter in front, such
/// as `x'00'`, has no line breaks that matter.
fn quotes(engine: CopyEngine) -> &'static Regex {
    static POSTGRES: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?s)--[^\n]*|/\*.*?\*/|\b(?:[bBnNxX]|[uU]&)'(?:[^']|'')*'|\b[uU]&"(?:[^"]|"")*"|(?P<escaped>\b[eE]'(?:[^'\\]|\\.|'')*')|(?P<text>'(?:[^']|'')*')|(?P<name>"(?:[^"]|"")*")"#,
        )
        .expect("built-in pattern")
    });
    static BRACKETS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?s)--[^\n]*|/\*.*?\*/|\b[xX]'[^']*'|(?P<text>'(?:[^']|'')*')|(?P<name>\[(?:[^\]]|\]\])*\]|"(?:[^"]|"")*"|`(?:[^`]|``)*`)"#,
        )
        .expect("built-in pattern")
    });
    match engine {
        CopyEngine::Postgres => &POSTGRES,
        _ => &BRACKETS,
    }
}

/// Command-line clients read a script line by line and give every line their
/// own end: `sqlite3` and `sqlcmd` drop a carriage return, and Windows does
/// that for `psql`. Values and names say it in words instead. Code keeps its
/// text. SQL Server has a way of its own, [`safe_for_sqlcmd`], and MySQL's
/// literals never hold a line break.
fn keep_line_ends(engine: CopyEngine, sql: &str) -> std::borrow::Cow<'_, str> {
    // A line feed alone gets through.
    let changed = ['\r', '\u{1a}'];
    if !matches!(engine, CopyEngine::Postgres | CopyEngine::Sqlite)
        || !sql.contains(changed)
        || is_code(sql)
    {
        return sql.into();
    }
    quotes(engine).replace_all(sql, |found: &regex::Captures<'_>| {
        let whole = &found[0];
        if !whole.contains(changed) {
            return whole.to_string();
        }
        let said = |text: &str, cr: &str, end: &str| text.replace('\r', cr).replace('\u{1a}', end);
        let kind = |name: &str| found.name(name).is_some();
        match engine {
            CopyEngine::Postgres if kind("escaped") => said(whole, "\\r", "\\x1A"),
            CopyEngine::Postgres if kind("text") => {
                format!("E{}", said(&whole.replace('\\', "\\\\"), "\\r", "\\x1A"))
            }
            CopyEngine::Postgres if kind("name") => {
                format!(
                    "U&{}",
                    said(&whole.replace('\\', "\\\\"), "\\000D", "\\001A")
                )
            }
            // One call for the whole text: SQLite allows no more than 1,000
            // parts joined with `||`.
            CopyEngine::Sqlite if kind("text") => {
                let mut out = whole.to_string();
                for (sign, name, code) in [('\r', "CR", 13), ('\u{1a}', "SUB", 26)] {
                    if !whole.contains(sign) {
                        continue;
                    }
                    let mut mark = format!("{{{name}}}");
                    let mut turn = 1;
                    while out.contains(&mark) {
                        turn += 1;
                        mark = format!("{{{name}{turn}}}");
                    }
                    out = format!(
                        "replace({}, '{mark}', char({code}))",
                        out.replace(sign, &mark)
                    );
                }
                format!("({out})")
            }
            _ => whole.to_string(),
        }
    })
}

/// sqlcmd looks at every line and at `$(name)` before it looks at quotes: a
/// line `GO` in a customer's note would end the batch, and the rest of the
/// note would run as SQL. It also gives every line its own end, `\r\n` on
/// Windows. Such statements travel without line breaks.
fn safe_for_sqlcmd(sql: &str) -> std::borrow::Cow<'_, str> {
    static COMMAND: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\$\(|(?:^|[\r\n])[^\S\r\n]*(?::|!!|(?:go|exit|quit|reset|ed)\b)")
            .expect("built-in pattern")
    });
    let breaks = || {
        sql.contains(CHANGED)
            && !is_code(sql)
            && quotes(CopyEngine::SqlServer)
                .captures_iter(sql)
                .filter_map(|found| found.name("text").or_else(|| found.name("name")))
                .any(|quoted| quoted.as_str().contains(CHANGED))
    };
    if !COMMAND.is_match(sql) && !breaks() {
        return sql.into();
    }
    // Stand-ins the text does not use itself.
    let mut free = ('\u{e000}'..='\u{f8ff}').filter(|c| !sql.contains(*c));
    let mut text = sql.replace('\'', "''");
    let mut call = String::from("N'{}'");
    for (from, to, code) in [
        ("\n", "", 10),
        ("\r", "", 13),
        ("\u{1a}", "", 26),
        ("$(", "(", 36),
    ] {
        let Some(mark) = free.next() else {
            // More than 6,400 private characters in one statement.
            return sql.into();
        };
        if text.contains(from) {
            text = text.replace(from, &format!("{mark}{to}"));
            call = format!(
                "REPLACE({call} COLLATE Latin1_General_BIN2, NCHAR({}), NCHAR({code}))",
                u32::from(mark)
            );
        }
    }
    let (before, after) = call.split_once("{}").unwrap_or((&call, ""));
    format!("DECLARE @sqlly nvarchar(max) = {before}{text}{after};\nEXEC (@sqlly);").into()
}

impl Output {
    /// What every row a script writes depends on, for the engine where an
    /// error can end the transaction while the client goes on.
    pub fn row_condition(&self) -> Option<&'static str> {
        match self {
            Self::Script(script) if script.engine == CopyEngine::Sqlite => {
                Some("(SELECT ok FROM temp.sqlly_check) = 1")
            }
            _ => None,
        }
    }

    pub async fn run(&mut self, sql: &str) -> StudioResult<()> {
        match self {
            Self::Database(session) => session.execute(sql).await,
            Self::Script(script) => script.statement(sql),
        }
    }

    pub async fn commit(&mut self, sql: &str) -> StudioResult<()> {
        match self {
            Self::Database(session) => session.commit(sql).await,
            Self::Script(script) => script.statement(sql),
        }
    }

    pub fn guard(&mut self, on: bool) {
        if let Self::Script(script) = self {
            script.guarded = on;
        }
    }
}

static TRIGGER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)^\s*create\s+(or\s+(replace|alter)\s+)?(definer\s*=\s*\S+\s+)?(constraint\s+|temp\w*\s+)?trigger\b")
        .expect("built-in pattern")
});
static ROUTINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)^\s*create\s+(or\s+replace\s+)?(definer\s*=\s*\S+\s+)?(aggregate\s+)?(trigger|procedure|function|event)\b")
        .expect("built-in pattern")
});
/// Comments and strings, which are left alone, and names with the dot after them.
/// Brackets quote on SQL Server and SQLite only: in PostgreSQL, `a[b[1]]` is
/// an array, and `]]` would hide the code after it.
fn token(engine: CopyEngine) -> &'static Regex {
    static BRACKETS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?s)--[^\n]*|/\*.*?\*/|'(?:[^'\\]|\\.|'')*'|(?:(?P<quoted>`(?:[^`]|``)*`|\[(?:[^\]]|\]\])*\]|"(?:[^"]|"")*")|(?P<plain>[\w$]+))(?P<dot>\s*\.)?"#,
        )
        .expect("built-in pattern")
    });
    static PLAIN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?s)--[^\n]*|/\*.*?\*/|'(?:[^'\\]|\\.|'')*'|(?:(?P<quoted>`(?:[^`]|``)*`|"(?:[^"]|"")*")|(?P<plain>[\w$]+))(?P<dot>\s*\.)?"#,
        )
        .expect("built-in pattern")
    });
    match engine {
        CopyEngine::SqlServer | CopyEngine::Sqlite => &BRACKETS,
        CopyEngine::Postgres | CopyEngine::MySql => &PLAIN,
    }
}

/// The mode Masked Copy works under. Routines and triggers have their own.
pub(super) const MYSQL_MODE: &str =
    "SET sql_mode = 'STRICT_ALL_TABLES,NO_AUTO_VALUE_ON_ZERO,ALLOW_INVALID_DATES'";

/// A mode without the parts that MySQL 8 no longer knows and refuses. They
/// concern `GRANT` and what `SHOW` prints, not how a body runs. MySQL 5.7 and
/// MariaDB set the first one by default. Any other part can change what a body
/// does, `ORACLE` even its language, so it stays, and a target that does not
/// know it refuses the object.
pub(super) fn kept_mode(mode: &str) -> String {
    const DROPPED: [&str; 4] = [
        "NO_AUTO_CREATE_USER",
        "NO_FIELD_OPTIONS",
        "NO_KEY_OPTIONS",
        "NO_TABLE_OPTIONS",
    ];
    mode.split(',')
        .map(str::trim)
        .filter(|part| {
            !DROPPED
                .iter()
                .any(|dropped| part.eq_ignore_ascii_case(dropped))
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// Whether a mode, as MySQL lists it, has this part.
pub(super) fn has_mode(mode: &str, part: &str) -> bool {
    mode.split(',')
        .any(|own| own.trim().eq_ignore_ascii_case(part))
}

/// The same for a body. `mode` is the one MySQL keeps with a routine or a
/// trigger: it decides what double quotes and backslashes do.
fn body_token(engine: CopyEngine, mode: Option<&str>) -> &'static Regex {
    static BY_MODE: LazyLock<[Regex; 4]> = LazyLock::new(|| {
        [(false, false), (false, true), (true, false), (true, true)].map(|(ansi, plain)| {
            let text = |quote: &str| {
                if plain {
                    format!("{quote}(?:[^{quote}]|{quote}{quote})*{quote}")
                } else {
                    format!(r"{quote}(?:[^{quote}\\]|\\.|{quote}{quote})*{quote}")
                }
            };
            let single = text("'");
            let (string, name) = if ansi {
                (single, r#"|"(?:[^"]|"")*""#)
            } else {
                (format!("{single}|{}", text("\"")), "")
            };
            Regex::new(&format!(
                r"(?s)--(?:[^\S\n][^\n]*|\n|\z)|\#[^\n]*|/\*.*?\*/|{string}|(?:(?P<quoted>`(?:[^`]|``)*`{name})|(?P<plain>[\w$]+))(?P<dot>\s*\.)?"
            ))
            .expect("built-in pattern")
        })
    });
    match mode {
        Some(mode) if engine == CopyEngine::MySql => {
            let ansi = usize::from(has_mode(mode, "ANSI_QUOTES"));
            let plain = usize::from(has_mode(mode, "NO_BACKSLASH_ESCAPES"));
            &BY_MODE[2 * ansi + plain]
        }
        _ => token(engine),
    }
}

/// `SHOW CREATE` text without the account, which the target does not have.
/// The quotes around it follow the object's own mode.
fn without_definer(sql: &str) -> String {
    static DEFINER: LazyLock<Regex> = LazyLock::new(|| {
        const NAME: &str = r#"(?:`(?:[^`]|``)*`|"(?:[^"]|"")*"|'(?:[^']|'')*'|[^\s@`"']+)"#;
        Regex::new(&format!(
            r"(?is)^(\s*CREATE\s+(?:OR\s+REPLACE\s+)?)DEFINER\s*=\s*{NAME}(?:\s*@\s*{NAME})?\s+"
        ))
        .expect("built-in pattern")
    });
    DEFINER.replace(sql, "$1").into_owned()
}

static NEXT_PART: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^\s*(?:\.|(?:\[(?:[^\]]|\]\])*\]|"(?:[^"]|"")*"|[\w$]+)\s*\.)"#)
        .expect("built-in pattern")
});
static UNREAD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^-- (?:SKIPPED|(?:Privileges|Indexes|Foreign Keys|Triggers) unavailable): .*$")
        .expect("built-in pattern")
});
static DATABASE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^\s*(?:use\s|(?:create|alter|drop)\s+database\b)").expect("built-in pattern")
});
static CREATE_TABLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^\s*CREATE TABLE\b").expect("built-in pattern"));
static INLINE_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^\s+(CONSTRAINT\s+"(?:[^"]|"")+"\s+)?FOREIGN KEY \("#).expect("built-in pattern")
});
static SESSION_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)^\s*(set\s+(session_replication_role|foreign_key_checks|names|nocount|client_encoding)\b[^;\n]*|begin(\s+transaction)?|commit|pragma\b[^;\n]*)\s*;?\s*$")
        .expect("built-in pattern")
});

/// A dump may name the source database: MySQL spells every view and trigger
/// that way. Run as it is, the statement would change the source.
fn without_database(engine: CopyEngine, database: &str, mode: Option<&str>, sql: &str) -> String {
    if database.is_empty() || !matches!(engine, CopyEngine::MySql | CopyEngine::SqlServer) {
        return sql.to_string();
    }
    let mut out = String::with_capacity(sql.len());
    let mut at = 0;
    let wanted = database.to_lowercase();
    for found in body_token(engine, mode).captures_iter(sql) {
        let Some(whole) = found.get(0) else { continue };
        if whole.start() < at {
            continue;
        }
        let name = found
            .name("quoted")
            .or_else(|| found.name("plain"))
            .map(|name| bare_name(name.as_str()));
        let before = sql[..whole.start()].trim_end().chars().next_back();
        let after = &sql[whole.end()..];
        let qualifies = name.is_some_and(|name| name == wanted)
            && found.name("dot").is_some()
            && !matches!(before, Some('.' | '@'))
            // On SQL Server the first of two names is a schema.
            && (engine == CopyEngine::MySql || NEXT_PART.is_match(after));
        out.push_str(&sql[at..whole.start()]);
        at = whole.end();
        if qualifies {
            // `database..table` leaves the schema out.
            at += after.len() - after.trim_start_matches('.').len();
        } else {
            out.push_str(whole.as_str());
        }
    }
    out.push_str(&sql[at..]);
    out
}

/// A name as code can hold it: as it is, or with a quote character doubled.
fn spellings(name: &str) -> [String; 4] {
    [
        name.to_string(),
        name.replace(']', "]]"),
        name.replace('"', "\"\""),
        name.replace('`', "``"),
    ]
}

/// Whether the text still names the source database, also inside strings.
fn names_database(engine: CopyEngine, database: &str, sql: &str) -> bool {
    if database.is_empty() {
        return false;
    }
    let name = spellings(database)
        .map(|name| regex::escape(&name))
        .join("|");
    let name = format!("(?:{name})");
    let part = r#"(?:\[(?:[^\]]|\]\])*\]|"(?:[^"]|"")*"|[\w$]+)"#;
    let pattern = match engine {
        CopyEngine::MySql => {
            format!(r"(?i)(?:^|[^\w$@]){name}[`\x22\\]*\s*\.|\buse\s+[`\x22\\]*{name}(?:$|[^\w$])")
        }
        CopyEngine::SqlServer => format!(
            r"(?i)(?:^|[^\w$@#]){name}[\]\x22]?\s*\.\s*(?:\.|{part}\s*\.)|\buse\s+[\[\x22]?{name}(?:$|[^\w$])"
        ),
        _ => return false,
    };
    // A name too long for a pattern is treated as found.
    Regex::new(&pattern).map_or(true, |pattern| pattern.is_match(sql))
}

/// Takes the foreign keys out of a dumped `CREATE TABLE`. Tables that refer to
/// each other in a circle could not be created with them inside.
fn split_inline_keys(sql: &str) -> Option<(String, Vec<String>)> {
    let name = sql
        .lines()
        .next()?
        .strip_prefix("CREATE TABLE ")?
        .strip_suffix(" (")?;
    let (links, mut rest): (Vec<&str>, Vec<&str>) =
        sql.split('\n').partition(|line| INLINE_KEY.is_match(line));
    if links.is_empty() {
        return None;
    }
    let end = rest.iter().rposition(|line| line.starts_with(')'))?;
    let last = rest.get_mut(end.checked_sub(1)?)?;
    *last = last.trim_end().trim_end_matches(',');
    let links = links
        .into_iter()
        .map(|line| {
            let key = line.trim().trim_end_matches(',');
            format!("ALTER TABLE {name} ADD {key};")
        })
        .collect();
    Some((rest.join("\n"), links))
}

fn is_routine(sql: &str) -> bool {
    ROUTINE.is_match(strip_leading_comments(sql))
}

/// Why a view or a piece of code is not copied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LeftOut {
    /// Run in the copy, it could change the source.
    NamesSource,
    /// It reaches another database or server, which may be live.
    Elsewhere,
    Password,
    /// It holds what looks like personal data.
    Personal,
    /// It uses something else that is left out.
    Depends,
}

impl LeftOut {
    pub fn message(self, name: &str) -> DisplayMessage {
        let key = match self {
            Self::NamesSource => "warnings.names_source",
            Self::Elsewhere => "warnings.names_elsewhere",
            Self::Password => "warnings.holds_password",
            Self::Personal => "warnings.holds_personal",
            Self::Depends => "warnings.depends_left_out",
        };
        message(key, &[("object_name", name)])
    }
}

static ELSEWHERE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?isx)\b(?:openquery|openrowset|opendatasource|xp_cmdshell|xp_sendmail|sp_send_dbmail
            |sp_invoke_external_rest_endpoint|dblink\w*|postgres_fdw|http_(?:get|post|put|delete))\b
        |\bmsdb\s*\.
        |\bexec(?:ute)?\s*\(.*?\)\s*at\s+[\[\w]
        |\bcreate\s+(?:server|subscription|foreign\s+table|user\s+mapping)\b
        |\b(?:from|to)\s+program\b
        |\bengine\s*=\s*federated\b",
    )
    .expect("built-in pattern")
});
static PASSWORD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?ix)(?:password|passwd|pwd|secret|api_?key|access_?key|auth_?token)\w*[\]`\x22]?(?:\s+\w+(?:\s*\(\s*\w+\s*\))?\s*=|\s*(?::?=|,|\bby\b)?)\s*N?'(?P<literal>[^']{4,})'
        |'[^']*(?:password|pwd)\s*=[^']+'
        |\bidentified\s+by\s+'
        |\bbearer\s+[\w.~+/=-]{16,}
        |\bAKIA[0-9A-Z]{16}\b
        |(?-i:\b[spr]k_(?:live|test)_[A-Za-z0-9]{16,}
            |\bsk-[\w-]{20,}
            |\bgh[pousr]_[A-Za-z0-9]{20,}
            |\bgithub_pat_\w{20,}
            |\bxox[abeoprs]-[\w-]{10,})
        |-----BEGIN",
    )
    .expect("built-in pattern")
});
/// Stricter than the patterns for values: code is full of dates and numbers.
static PERSONAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?x)[\w.%+-]+@[\w-]+\.[\w.-]*\w
        |\b\d{3}-\d{2}-\d{4}\b
        |(?:\b|\()\d{3}\)?[-.\ ]\d{3}[-.\ ]\d{4}\b
        |\+\d{9,}\b",
    )
    .expect("built-in pattern")
});
/// SQL's word for what a value in a definition belongs to.
static CLAUSE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(CHECK|DEFAULT|COMMENT|GENERATED|ENUM|PARTITION|WHERE|EXCLUDE)\b|\bAS\s*\(")
        .expect("built-in pattern")
});

/// The clause of a table's definition that `at` is in.
fn clause(sql: &str, at: usize) -> Option<&str> {
    CLAUSE
        .find_iter(sql)
        .take_while(|part| part.start() < at)
        .last()
        .map(|part| part.as_str())
}

/// Passwords and keys in the code. A check often compares a column such as
/// `password_state` with a plain word, which is none. `check` is for the text
/// of a check alone.
fn passwords(code: &str, check: bool) -> impl Iterator<Item = regex::Match<'_>> {
    let check = check || is_check(code);
    let table = CREATE_TABLE.is_match(code);
    PASSWORD.captures_iter(code).filter_map(move |found| {
        let whole = found.get(0)?;
        let word = found
            .name("literal")
            .is_some_and(|literal| !password_like(literal.as_str()));
        let in_check = || {
            check
                || (table
                    && clause(code, whole.end())
                        .is_some_and(|clause| clause.eq_ignore_ascii_case("check")))
        };
        (!(word && in_check())).then_some(whole)
    })
}

/// Holds a digit or a sign, or a capital after a small letter.
fn password_like(literal: &str) -> bool {
    literal
        .chars()
        .any(|c| !c.is_alphabetic() && !matches!(c, ' ' | '-' | '_' | '.' | '/' | ':'))
        || literal
            .chars()
            .zip(literal.chars().skip(1))
            .any(|(a, b)| a.is_lowercase() && b.is_uppercase())
}

/// Strings, so that a comment clause is not looked for inside one, and
/// MySQL's comments on columns and tables.
static TABLE_COMMENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)\sCOMMENT\s*=?\s*'(?:[^'\\]|\\.|'')*'|'(?:[^'\\]|\\.|'')*'|`(?:[^`]|``)*`")
        .expect("built-in pattern")
});

/// What a definition may not mention.
#[derive(Debug, Default)]
pub(super) struct Boundary {
    pub engine: Option<CopyEngine>,
    pub source: String,
    /// Other databases and linked servers the source's server knows.
    pub others: Vec<String>,
}

impl Boundary {
    pub fn new(engine: CopyEngine, source: &str, others: Vec<String>) -> Self {
        Self {
            engine: Some(engine),
            source: source.to_string(),
            others,
        }
    }

    /// Whether to leave a statement out, and why.
    pub fn refuses(&self, code: &str) -> Option<LeftOut> {
        let engine = self.engine?;
        if ELSEWHERE.is_match(code) {
            return Some(LeftOut::Elsewhere);
        }
        if CREATE_TABLE.is_match(code) {
            return None;
        }
        // Dynamic SQL keeps its text, so it could still reach the source.
        if names_database(engine, &self.source, code) {
            return Some(LeftOut::NamesSource);
        }
        let lower = code.to_lowercase();
        if self.others.iter().any(|other| {
            spellings(other)
                .iter()
                .any(|other| lower.contains(&other.to_lowercase()))
                && names_database(engine, other, code)
        }) {
            return Some(LeftOut::Elsewhere);
        }
        passwords(code, false).next().map(|_| LeftOut::Password)
    }
}

/// A database's structure, in the order a load needs it.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Structure {
    pub objects: Vec<String>,
    /// Foreign keys, once every table exists: that is what lets tables refer
    /// to each other in a circle.
    pub foreign_keys: Vec<String>,
    /// Unique, check and exclusion constraints the dump does not write. A
    /// foreign key can point at one.
    pub constraints: Vec<String>,
    /// SQL Server's checks that call a function or that old rows may break.
    /// They wait for the rows. Each is also in `late`, by its statement.
    pub late_checks: Vec<String>,
    late: HashMap<String, LateCheck>,
    /// The mode of each MySQL routine and trigger, by its statement.
    pub modes: HashMap<String, String>,
    /// After the rows, so they do not fire during the load.
    pub triggers: Vec<String>,
    /// Statements for views and code that are not copied.
    pub left_out: Vec<(String, LeftOut)>,
    /// Constraints, indexes and triggers that are not copied. Nothing fails
    /// without them, so wrong data can get in unnoticed.
    pub left_out_parts: Vec<(String, LeftOut)>,
    /// What those would have created.
    gone: Vec<Made>,
    engine: Option<CopyEngine>,
}

impl Structure {
    /// The dump writes a user-defined type without its schema and with a
    /// collation, which SQL Server does not take. `types` is name and full name.
    pub fn spell_types(&mut self, types: &[Vec<CellValue>]) {
        for row in types {
            let (name, full) = (text(row.first()), text(row.get(1)));
            let Ok(column) = Regex::new(&format!(
                r"(?m)^(\s+\[(?:[^\]]|\]\])+\] ){}(?: COLLATE \w+)?( |,|$)",
                regex::escape(&name)
            )) else {
                continue;
            };
            for object in &mut self.objects {
                if CREATE_TABLE.is_match(object) {
                    *object = column
                        .replace_all(object, |found: &regex::Captures<'_>| {
                            format!("{}{full}{}", &found[1], &found[2])
                        })
                        .into_owned();
                }
            }
        }
    }

    /// The dump leaves `PERSISTED` out. `columns` is schema, table, column and
    /// whether it is `NOT NULL`. What cannot be placed is found by the
    /// comparison afterwards.
    pub fn keep_persisted(&mut self, columns: &[Vec<CellValue>]) {
        let engine = self.engine.unwrap_or(CopyEngine::SqlServer);
        for row in columns {
            let table = engine.table(&TableId::new(text(row.first()), text(row.get(1))));
            let start = format!("CREATE TABLE {table} (");
            let line = format!("    {} AS ", engine.quote(&text(row.get(2))));
            let words = if text(row.get(3)) == "1" {
                " PERSISTED NOT NULL"
            } else {
                " PERSISTED"
            };
            for object in self
                .objects
                .iter_mut()
                .filter(|sql| sql.starts_with(&start))
            {
                let lines: Vec<String> = object
                    .split('\n')
                    .map(|text| {
                        let bare = text.trim_end_matches(',');
                        if text.starts_with(&line) && bare.ends_with(')') {
                            format!("{bare}{words}{}", &text[bare.len()..])
                        } else {
                            text.to_string()
                        }
                    })
                    .collect();
                *object = lines.join("\n");
            }
        }
    }

    /// What somebody has to agree to: definitions that are copied with what
    /// looks like personal data or a password in them, and constraints left
    /// out for that. The object and SQL's word for the part, never the text.
    pub fn points(&self, key: &MaskKey) -> Vec<(AcceptedPoint, DisplayMessage)> {
        let mut out: Vec<(AcceptedPoint, DisplayMessage)> = Vec::new();
        for (sql, reason) in &self.left_out_parts {
            let name = headline(sql);
            let words = reason.message(&name);
            let point = AcceptedPoint::new(key, name, "LEFT OUT".into(), sql);
            out.push((point, words));
        }
        for sql in self.statements() {
            for found in PERSONAL.find_iter(sql).chain(passwords(sql, false)) {
                let name = headline(sql);
                let part = clause(sql, found.end())
                    .filter(|_| !is_code(sql))
                    .map_or_else(|| "DEFINITION".into(), str::to_uppercase);
                let part = if part.starts_with("AS") {
                    "GENERATED".into()
                } else {
                    part
                };
                let words = if is_code(sql) {
                    message("warnings.structure_personal", &[("object_name", &name)])
                } else {
                    message(
                        "warnings.table_personal",
                        &[("object_name", &name), ("kind", &part)],
                    )
                };
                let point = AcceptedPoint::new(key, name, part, sql);
                if !out.iter().any(|(other, _)| *other == point) {
                    out.push((point, words));
                }
            }
        }
        out
    }

    fn leave_out(&mut self, sql: &str, reason: LeftOut) {
        let engine = self.engine.unwrap_or(CopyEngine::SqlServer);
        // What belongs to a table that is left out goes with it.
        let part = Named::by(engine, sql).filter(|part| {
            part.kind != OFF
                && !self
                    .gone
                    .iter()
                    .any(|made| made.table && made.is(&part.table))
        });
        // The SQL Server dump lists a trigger with its table and on its own.
        match part {
            Some(part) => {
                let known = self
                    .left_out_parts
                    .iter()
                    .any(|(other, _)| Named::by(engine, other).as_ref() == Some(&part));
                if !known {
                    self.left_out_parts.push((sql.to_string(), reason));
                }
            }
            None => self.left_out.push((sql.to_string(), reason)),
        }
        self.gone.extend(Made::by(sql));
    }

    /// Whether the source's own table is among what is left out.
    pub fn lacks(&self, table: &TableId) -> bool {
        self.gone.iter().any(|made| {
            made.table
                && made.name == table.name.to_lowercase()
                && made
                    .schema
                    .as_ref()
                    .is_none_or(|schema| *schema == table.schema.to_lowercase())
        })
    }

    /// Whether a statement creates this table. Without one, a script would
    /// come out incomplete, and only fail when somebody runs it.
    pub fn creates(&self, table: &TableId) -> bool {
        self.objects
            .iter()
            .filter_map(|sql| Made::by(sql))
            .any(|made| {
                made.table
                    && made.name == table.name.to_lowercase()
                    && made.schema.is_none_or(|schema| {
                        table.schema.is_empty() || schema == table.schema.to_lowercase()
                    })
            })
    }

    /// Every statement, for looking through.
    pub fn statements(&self) -> impl Iterator<Item = &String> {
        [
            &self.objects,
            &self.constraints,
            &self.foreign_keys,
            &self.late_checks,
            &self.triggers,
        ]
        .into_iter()
        .flatten()
    }

    /// The names of what is created, in lower case.
    pub fn names(&self) -> impl Iterator<Item = String> {
        let engine = self.engine.unwrap_or(CopyEngine::SqlServer);
        self.statements().flat_map(move |sql| {
            let made = Made::by(sql);
            let part = Named::by(engine, sql).map(|part| part.name);
            made.into_iter()
                .flat_map(|made| made.schema.into_iter().chain([made.name]))
                .chain(part)
        })
    }

    /// Leaves out what uses something left out, and puts everything after
    /// what it uses: a script gets no second try.
    pub fn arrange(&mut self) {
        let engine = self.engine.unwrap_or(CopyEngine::SqlServer);
        loop {
            let gone = std::mem::take(&mut self.gone);
            let mut more = Vec::new();
            for list in [
                &mut self.objects,
                &mut self.constraints,
                &mut self.foreign_keys,
                &mut self.late_checks,
                &mut self.triggers,
            ] {
                list.retain(|sql| {
                    let made = Made::by(sql);
                    let table = made.as_ref().is_some_and(|made| made.table);
                    let mode = self.modes.get(sql).map(String::as_str);
                    let names = mentions(engine, mode, sql);
                    let uses = !table
                        && gone.iter().any(|gone| {
                            // An index or a key only depends on its tables.
                            // A check can call a function.
                            (made.is_some() || gone.table || is_check(sql))
                                && made.as_ref() != Some(gone)
                                && names.iter().any(|name| gone.is(name))
                        });
                    if uses {
                        more.push(sql.clone());
                    }
                    !uses
                });
            }
            self.gone = gone;
            if more.is_empty() {
                break;
            }
            for sql in &more {
                self.leave_out(sql, LeftOut::Depends);
            }
        }
        // Nothing is left to switch off.
        let without: Vec<Named> = self
            .left_out_parts
            .iter()
            .filter_map(|(sql, _)| Named::by(engine, sql))
            .collect();
        for list in [&mut self.constraints, &mut self.triggers] {
            list.retain(|sql| {
                Named::by(engine, sql)
                    .filter(|part| part.kind == OFF)
                    .is_none_or(|off| {
                        !without
                            .iter()
                            .any(|part| part.name == off.name && part.table == off.table)
                    })
            });
        }
        let mut waiting: Vec<(Option<Made>, Vec<Mention>, String)> = self
            .objects
            .drain(..)
            .map(|sql| {
                let mode = self.modes.get(&sql).map(String::as_str);
                (Made::by(&sql), mentions(engine, mode, &sql), sql)
            })
            .collect();
        let mut makers: HashMap<String, Vec<Made>> = HashMap::new();
        for made in waiting.iter().filter_map(|(made, ..)| made.as_ref()) {
            makers
                .entry(made.name.clone())
                .or_default()
                .push(made.clone());
        }
        while !waiting.is_empty() {
            let ready = waiting.iter().position(|(own, names, _)| {
                !names.iter().any(|name| {
                    makers.get(&name.1).is_some_and(|makers| {
                        makers
                            .iter()
                            .any(|made| made.is(name) && own.as_ref() != Some(made))
                    })
                })
            });
            // In a circle, the order of the dump.
            let (made, _, sql) = waiting.remove(ready.unwrap_or(0));
            if let Some(made) = made
                && let Some(makers) = makers.get_mut(&made.name)
                && let Some(at) = makers.iter().position(|other| *other == made)
            {
                makers.remove(at);
            }
            self.objects.push(sql);
        }
    }

    /// Constraints read from the catalog, as [`missing_constraints`] lists
    /// them. One the dump wrote already is not written again, and one with
    /// personal data or a password is left out.
    ///
    /// [`missing_constraints`]: super::parts::missing_constraints
    pub fn add_constraints(&mut self, boundary: &Boundary, rows: &[Vec<CellValue>]) {
        let engine = self.engine.unwrap_or(CopyEngine::SqlServer);
        if engine == CopyEngine::Postgres {
            // The dump leaves `DEFERRABLE` out. The catalog has every key.
            self.foreign_keys.clear();
        }
        let written: Vec<Written> = self
            .statements()
            .filter_map(|sql| Written::by(engine, sql))
            .collect();
        for row in rows {
            let table = TableId::new(text(row.first()), text(row.get(1)));
            let sql = text(row.get(3));
            let kind = Named::by(engine, &sql).map_or("", |part| part.kind);
            let name = text(row.get(2)).to_lowercase();
            if written.iter().any(|sql| sql.has(kind, &table, &name)) {
                continue;
            }
            if kind != "FOREIGN KEY" {
                // The dump writes the index behind it, under the same name.
                self.objects.retain(|sql| {
                    !Named::by(engine, sql).is_some_and(|part| part.is("INDEX", &table, &name))
                });
            }
            if sql.is_empty() {
                // The one on the partitioned table makes it.
                continue;
            }
            let reason = boundary
                .refuses(&sql)
                .or_else(|| PERSONAL.is_match(&sql).then_some(LeftOut::Personal));
            if let Some(reason) = reason {
                self.leave_out(&sql, reason);
                continue;
            }
            if kind == "FOREIGN KEY" {
                self.foreign_keys.push(sql);
                continue;
            }
            if text(row.get(6)) == "1" {
                let late = LateCheck {
                    table: engine.table(&table),
                    definition: text(row.get(7)),
                };
                self.late.insert(sql.clone(), late);
                self.late_checks.push(sql);
                continue;
            }
            self.constraints.push(sql);
            let off = text(row.get(4));
            if !off.is_empty() {
                self.constraints.push(off);
            }
        }
    }

    /// Adds the checks that waited for the rows, inside the load's
    /// transaction. One that rows break is added for new rows only. Returns
    /// the statement and the number of those rows.
    pub async fn add_late_checks(&self, output: &mut Output) -> StudioResult<Vec<(&str, u64)>> {
        let mut broken = Vec::new();
        for sql in &self.late_checks {
            let Some(late) = self.late.get(sql) else {
                continue;
            };
            let start = format!("ALTER TABLE {} ", late.table);
            let rest = sql.strip_prefix(&start).unwrap_or(sql);
            let checked = format!("{start}WITH CHECK {rest}");
            let unchecked = format!("{start}WITH NOCHECK {rest}");
            // A failed ALTER TABLE would end the transaction, so the rows are
            // looked at first.
            let breaks = format!("FROM {} WHERE NOT ({})", late.table, late.definition);
            if let Output::Database(session) = output {
                let count = session
                    .count(&format!("SELECT COUNT_BIG(*) {breaks}"))
                    .await?;
                session
                    .execute(if count == 0 { &checked } else { &unchecked })
                    .await?;
                if count > 0 {
                    broken.push((sql.as_str(), count));
                }
            } else {
                let words = format!(
                    "{} was added WITH NOCHECK, because rows of this copy break it.",
                    headline(sql)
                );
                let words = CopyEngine::SqlServer.literal(&CellValue::String(words));
                output
                    .run(&format!(
                        "IF EXISTS (SELECT 1 {breaks})\nBEGIN\n{unchecked};\nPRINT {words};\nEND\nELSE {checked};"
                    ))
                    .await?;
            }
        }
        Ok(broken)
    }

    /// Whether this part of a table is already reported as left out.
    pub fn reports(&self, kind: &str, table: &TableId, name: &str) -> bool {
        let engine = self.engine.unwrap_or(CopyEngine::SqlServer);
        self.left_out_parts
            .iter()
            .filter_map(|(sql, _)| Named::by(engine, sql))
            .any(|part| part.is(kind, table, &name.to_lowercase()))
    }

    /// PostgreSQL's dump creates a partition twice: with its parent, and on its
    /// own with everything that is only the partition's, to be attached.
    fn keep_one_of_each_partition(&mut self) {
        let made: Vec<Made> = self
            .objects
            .iter()
            .filter(|sql| !PARTITION_OF.is_match(sql))
            .filter_map(|sql| Made::by(sql))
            .filter(|made| made.table)
            .collect();
        self.objects.retain(|sql| {
            !PARTITION_OF.is_match(sql) || Made::by(sql).is_none_or(|part| !made.contains(&part))
        });
    }

    /// MySQL's own text of its routines and triggers. The dump's comes from a
    /// view of the catalog that has lost the backslashes.
    pub fn add_mysql_code(&mut self, boundary: &Boundary, code: Vec<MySqlCode>) {
        for MySqlCode { mode, sql } in code {
            let sql = without_definer(&sql);
            let sql = without_database(CopyEngine::MySql, &boundary.source, Some(&mode), &sql);
            self.modes.insert(sql.clone(), mode);
            match boundary.refuses(&sql) {
                Some(reason) => self.leave_out(&sql, reason),
                None if TRIGGER.is_match(&sql) => self.triggers.push(sql),
                None => self.objects.push(sql),
            }
        }
    }

    /// Triggers read from the catalog, for engines whose dump has none.
    pub fn add_triggers(&mut self, boundary: &Boundary, triggers: Vec<String>) {
        for sql in triggers {
            match boundary.refuses(&sql) {
                Some(reason) => self.leave_out(&sql, reason),
                None => self.triggers.push(sql),
            }
        }
    }

    pub fn from_dump(boundary: &Boundary, engine: CopyEngine, script: &str) -> Self {
        let database = boundary.source.as_str();
        // A part the dump could not read is a comment with the server's words.
        let script = UNREAD.replace_all(script, "");
        let script = script.as_ref();
        let script = if engine == CopyEngine::MySql {
            // The accounts of the source server do not exist on the target.
            crate::mysql_definer::rewrite_definers(script, crate::mysql_definer::DefinerMode::Strip)
                .0
        } else {
            script.to_string()
        };
        let mut structure = Self {
            engine: Some(engine),
            ..Self::default()
        };
        for mut unit in units(engine, &script) {
            unit.text = without_database(engine, database, None, &unit.text);
            if engine == CopyEngine::SqlServer && !is_routine(&unit.text) {
                // The first batch of the dump starts with its session
                // settings, which would hide what the batch is.
                let rest: Vec<&str> = unit
                    .text
                    .split('\n')
                    .filter(|line| !SESSION_LINE.is_match(line))
                    .collect();
                unit.text = rest.join("\n");
            }
            if engine == CopyEngine::MySql
                && CREATE_TABLE.is_match(strip_leading_comments(&unit.text))
            {
                unit.text = without_comments(&unit.text);
            }
            let code = strip_leading_comments(&unit.text);
            if code.trim().is_empty() || SESSION_LINE.is_match(code) || DATABASE.is_match(code) {
                continue;
            }
            if let Some(reason) = boundary.refuses(code) {
                structure.leave_out(&unit.text, reason);
                continue;
            }
            if TRIGGER.is_match(code) {
                // The SQL Server dump lists a trigger with its table and again
                // on its own.
                if !structure.triggers.contains(&unit.text) {
                    structure.triggers.push(unit.text);
                }
                continue;
            }
            if engine == CopyEngine::SqlServer && !is_routine(&unit.text) {
                // A SQL Server batch holds the table and its foreign keys, and
                // the first one also the session settings.
                let (links, rest): (Vec<&str>, Vec<&str>) =
                    unit.text.split('\n').partition(|line| is_foreign_key(line));
                structure
                    .foreign_keys
                    .extend(links.into_iter().map(str::to_string));
                let rest = rest.join("\n");
                let bare = strip_leading_comments(&rest);
                if CREATE_TABLE.is_match(bare) {
                    // Without the dump's own header.
                    structure.objects.push(bare.to_string());
                } else if !bare.trim().is_empty() {
                    structure.objects.push(rest);
                }
            } else if is_foreign_key(code) {
                structure.foreign_keys.push(unit.text);
            } else if engine == CopyEngine::Postgres
                && let Some((table, links)) = split_inline_keys(code)
            {
                structure.objects.push(table);
                structure.foreign_keys.extend(links);
            } else {
                structure.objects.push(unit.text);
            }
        }
        if engine == CopyEngine::Postgres {
            structure.keep_one_of_each_partition();
        }
        structure
    }
}

/// The statements of a script, each with the line ends it has there. The
/// splitter gives every line one kind of end, also inside a name or a default,
/// so it only says where to cut. It must not see anything in place of a `\r`:
/// whatever is not blank would come between a `;` and the `END` that closes a
/// trigger, or between `BEGIN` and `ATOMIC`.
fn units(engine: CopyEngine, script: &str) -> Vec<ScriptUnit> {
    let mut units = Vec::new();
    let mut splitter = StreamSplitter::new(engine.database_type().family());
    splitter.push(script, &mut units);
    // An unterminated tail fails when it runs, with the server's words.
    let _ = splitter.finish(&mut units);
    if !script.contains('\r') {
        return units;
    }
    let plain = script.replace("\r\n", "\n").replace('\r', "\n");
    // Where `plain` has a line feed for the two characters `\r\n`.
    let pairs: Vec<usize> = script
        .match_indices("\r\n")
        .enumerate()
        .map(|(before, (at, _))| at - before)
        .collect();
    let original = |at: usize| at + pairs.partition_point(|pair| *pair < at);
    let mut read = 0;
    for unit in &mut units {
        // Text the splitter put together itself stays as it is.
        if let Some(found) = plain[read..].find(&unit.text) {
            let start = read + found;
            read = start + unit.text.len();
            unit.text = script[original(start)..original(read)].to_string();
        }
    }
    units
}

/// A MySQL routine or trigger, as the server shows it.
pub(super) struct MySqlCode {
    pub mode: String,
    pub sql: String,
}

/// A check that waits for the rows.
#[derive(Debug, PartialEq)]
struct LateCheck {
    /// Quoted for the target.
    table: String,
    definition: String,
}

/// The dump without MySQL's routines and triggers, and without the settings
/// it makes for each of them. A body has lost its
/// backslashes there, so a quote in it can hide where it ends.
pub(super) fn without_mysql_code(script: &str) -> String {
    static BLOCK: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?msx)(?:^SET\ (?:@sqlly_\w+|sql_mode|collation_connection)\ =\ [^\n]*;\n)*
            ^DELIMITER\ \S+\nCREATE\ (?:PROCEDURE|FUNCTION|TRIGGER)\ .*?^DELIMITER\ ;$
            (?:\nSET\ (?:sql_mode|collation_connection)\ =\ @sqlly_\w+;)*",
        )
        .expect("built-in pattern")
    });
    BLOCK.replace_all(script, "").into_owned()
}

static PARTITION_OF: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"^\s*CREATE TABLE (?:"(?:[^"]|"")*"|\w+)(?:\."(?:[^"]|"")*"|\.\w+)? PARTITION OF "#,
    )
    .expect("built-in pattern")
});

/// The [`Named::kind`] of a statement that switches a check or trigger off.
const OFF: &str = "OFF";

/// The part of a table that a statement of its own makes or switches off.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Named {
    /// SQL's own word for it, as in [`Part::kind`](super::parts::Part).
    kind: &'static str,
    table: Mention,
    name: String,
}

impl Named {
    /// Reads no further than the names, so nothing in a body counts.
    fn by(engine: CopyEngine, sql: &str) -> Option<Self> {
        /// The table of a trigger comes after the columns it watches.
        const MAX_WORDS: usize = 2000;
        let code = strip_leading_comments(sql);
        let mut words = token(engine)
            .captures_iter(code)
            .filter_map(|found| {
                let dot = found.name("dot").is_some();
                match (found.name("plain"), found.name("quoted")) {
                    (Some(plain), _) => Some((plain.as_str().to_lowercase(), false, dot)),
                    (_, Some(quoted)) => Some((bare_name(quoted.as_str()), true, dot)),
                    _ => None,
                }
            })
            .take(MAX_WORDS)
            .collect::<Vec<_>>()
            .into_iter()
            .peekable();
        type Words = std::iter::Peekable<std::vec::IntoIter<(String, bool, bool)>>;
        fn skip(words: &mut Words, what: &[&str]) {
            while words
                .next_if(|(word, quoted, dot)| !quoted && !dot && what.contains(&word.as_str()))
                .is_some()
            {}
        }
        fn word(words: &mut Words) -> Option<String> {
            words
                .next()
                .map(|(word, quoted, _)| if quoted { String::new() } else { word })
        }
        fn name(words: &mut Words) -> Option<Mention> {
            let (mut last, _, mut dot) = words.next()?;
            let mut before = None;
            while dot {
                let (next, _, more) = words.next()?;
                before = Some(std::mem::replace(&mut last, next));
                dot = more;
            }
            Some((before, last))
        }
        let words = &mut words;
        let named = |kind, table, name: Mention| {
            Some(Self {
                kind,
                table,
                name: name.1,
            })
        };
        match word(words)?.as_str() {
            "alter" => {
                if word(words)? != "table" {
                    return None;
                }
                skip(words, &["if", "exists", "only"]);
                let table = name(words)?;
                let mut verb = word(words)?;
                if verb == "with" {
                    word(words)?;
                    verb = word(words)?;
                }
                let what = word(words)?;
                match (verb.as_str(), what.as_str()) {
                    ("nocheck", "constraint") | ("disable", "trigger") => {
                        named(OFF, table, name(words)?)
                    }
                    ("attach", "partition") => named("PARTITION", name(words)?, table),
                    ("add", what) => {
                        let (own, kind) = if what == "constraint" {
                            (name(words)?, word(words)?)
                        } else {
                            ((None, String::new()), what.to_string())
                        };
                        let kind = match kind.as_str() {
                            "unique" => "UNIQUE",
                            "check" => "CHECK",
                            "exclude" => "EXCLUDE",
                            "primary" => "PRIMARY KEY",
                            "foreign" => "FOREIGN KEY",
                            _ => return None,
                        };
                        named(kind, table, own)
                    }
                    _ => None,
                }
            }
            "disable" => {
                if word(words)? != "trigger" {
                    return None;
                }
                let own = name(words)?;
                if word(words)? != "on" {
                    return None;
                }
                named(OFF, name(words)?, own)
            }
            "create" => {
                let kind = loop {
                    match word(words)?.as_str() {
                        "index" => break "INDEX",
                        "trigger" => break "TRIGGER",
                        "table" | "view" | "function" | "procedure" | "proc" | "event" | "type"
                        | "domain" | "sequence" | "schema" | "aggregate" | "extension" => {
                            return None;
                        }
                        _ => {}
                    }
                };
                skip(words, &["concurrently", "if", "not", "exists"]);
                let own = name(words)?;
                while word(words)? != "on" {}
                skip(words, &["only"]);
                let database = words.peek().is_some_and(|(word, quoted, _)| {
                    !quoted && (word == "database" || word == "all")
                });
                if kind == "TRIGGER" && engine == CopyEngine::SqlServer && database {
                    return None;
                }
                named(kind, name(words)?, own)
            }
            _ => None,
        }
    }

    /// `name` in lower case.
    fn is(&self, kind: &str, table: &TableId, name: &str) -> bool {
        self.kind == kind && self.name == name && is_table(&self.table, table)
    }
}

fn is_table((schema, name): &Mention, table: &TableId) -> bool {
    *name == table.name.to_lowercase()
        && (table.schema.is_empty()
            || schema
                .as_ref()
                .is_none_or(|schema| *schema == table.schema.to_lowercase()))
}

/// What a statement says about one table. Code says nothing: a procedure can
/// hold the text of any statement.
#[derive(Debug)]
pub(super) enum Written {
    Table {
        table: Mention,
        /// Every name, and those that follow `CONSTRAINT`, `INDEX` or `KEY`.
        names: BTreeSet<String>,
        parts: BTreeSet<String>,
    },
    Part(Named),
}

impl Written {
    pub fn by(engine: CopyEngine, sql: &str) -> Option<Self> {
        let code = strip_leading_comments(sql);
        if !CREATE_TABLE.is_match(code) {
            return Named::by(engine, code)
                .filter(|part| part.kind != OFF)
                .map(Self::Part);
        }
        let made = Made::by(code)?;
        let (mut names, mut parts) = (BTreeSet::new(), BTreeSet::new());
        let mut introduced = None;
        for found in token(engine).captures_iter(code) {
            let Some(whole) = found.get(0) else { continue };
            let plain = found.name("plain").map(|name| name.as_str());
            let Some(name) = found.name("quoted").map(|name| name.as_str()).or(plain) else {
                introduced = None;
                continue;
            };
            let name = bare_name(name);
            if let Some(end) = introduced.take()
                && code[end..whole.start()].trim().is_empty()
            {
                parts.insert(name.clone());
            }
            if plain.is_some() && matches!(name.as_str(), "constraint" | "index" | "key") {
                introduced = Some(whole.end());
            }
            names.insert(name);
        }
        Some(Self::Table {
            table: (made.schema, made.name),
            names,
            parts,
        })
    }

    /// `name` in lower case.
    pub fn has(&self, kind: &str, table: &TableId, name: &str) -> bool {
        match self {
            Self::Part(part) if kind == "PRIMARY KEY" => {
                part.kind == kind && is_table(&part.table, table)
            }
            Self::Part(part) => part.is(kind, table, name),
            Self::Table {
                table: own,
                names,
                parts,
            } => {
                is_table(own, table)
                    && match kind {
                        // PostgreSQL's is written without its name.
                        "PRIMARY KEY" => names.contains("primary"),
                        "COLUMN" | "COMPUTED" | "TABLE" => names.contains(name),
                        _ => parts.contains(name),
                    }
            }
        }
    }
}

/// A name in code with the name before its dot, both in lower case.
type Mention = (Option<String>, String);

fn bare_name(part: &str) -> String {
    let Some(open) = part.chars().next().filter(|c| "`[\"'".contains(*c)) else {
        return part.to_lowercase();
    };
    let close = if open == '[' { ']' } else { open };
    let inner = part[1..].strip_suffix(close).unwrap_or(&part[1..]);
    inner
        .replace(&format!("{close}{close}"), &close.to_string())
        .to_lowercase()
}

/// Whether a check or default holds something the copy leaves out.
pub(super) fn is_screened(definition: &str) -> bool {
    PERSONAL.is_match(definition) || passwords(definition, true).next().is_some()
}

/// Views and routines, whose text is code rather than a table's definition.
fn is_code(statement: &str) -> bool {
    is_routine(statement) || headline(statement).starts_with("VIEW ")
}

fn is_check(statement: &str) -> bool {
    statement.starts_with("ALTER TABLE")
        && statement.contains(" ADD CONSTRAINT ")
        && !is_foreign_key(statement)
}

/// Without MySQL's comments on columns and tables.
pub(super) fn without_comments(sql: &str) -> String {
    TABLE_COMMENT
        .replace_all(sql, |found: &regex::Captures<'_>| {
            if found[0].starts_with(['\'', '`']) {
                found[0].to_string()
            } else {
                String::new()
            }
        })
        .into_owned()
}

/// Every name in the code outside comments and strings.
fn mentions(engine: CopyEngine, mode: Option<&str>, sql: &str) -> Vec<Mention> {
    let mut out: Vec<Mention> = Vec::new();
    let mut before = None;
    for token in body_token(engine, mode).captures_iter(sql) {
        let Some(name) = token.name("quoted").or_else(|| token.name("plain")) else {
            before = None;
            continue;
        };
        let name = bare_name(name.as_str());
        let next = token.name("dot").map(|_| name.clone());
        out.push((before.take(), name));
        before = next;
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// What a statement creates.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Made {
    schema: Option<String>,
    name: String,
    table: bool,
}

impl Made {
    fn by(sql: &str) -> Option<Self> {
        static CREATE: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(
                r#"(?isx)^\s*create\s+(?:or\s+(?:replace|alter)\s+)?(?:algorithm\s*=\s*\w+\s+)?
                (?:definer\s*=\s*\S+\s+)?(?:sql\s+security\s+\w+\s+)?
                (?:materialized\s+|aggregate\s+|unlogged\s+|foreign\s+|virtual\s+|constraint\s+)?
                (?P<kind>table|view|function|procedure|proc|trigger|event|type|domain|sequence)\s+
                (?:if\s+not\s+exists\s+)?
                (?P<first>'(?:[^']|'')*'|`(?:[^`]|``)*`|\[(?:[^\]]|\]\])*\]|"(?:[^"]|"")*"|[\w$@\x23]+)
                (?:\s*\.\s*(?P<second>`(?:[^`]|``)*`|\[(?:[^\]]|\]\])*\]|"(?:[^"]|"")*"|[\w$@\x23]+))?"#,
            )
            .expect("built-in pattern")
        });
        let found = CREATE.captures(strip_leading_comments(sql))?;
        let first = bare_name(&found["first"]);
        let (schema, name) = match found.name("second") {
            Some(second) => (Some(first), bare_name(second.as_str())),
            None => (None, first),
        };
        Some(Self {
            schema,
            name,
            table: found["kind"].eq_ignore_ascii_case("table"),
        })
    }

    fn is(&self, (schema, name): &Mention) -> bool {
        self.name == *name
            && match (&self.schema, schema) {
                (Some(own), Some(other)) => own == other,
                _ => true,
            }
    }
}

fn is_foreign_key(statement: &str) -> bool {
    let upper = statement.trim_start().to_ascii_uppercase();
    upper.starts_with("ALTER TABLE") && upper.contains(" FOREIGN KEY")
}

/// Runs a statement under its own MySQL mode, and gives the session its mode
/// back whether that worked or not.
async fn create(output: &mut Output, statement: &str, mode: Option<&String>) -> StudioResult<()> {
    let Some(mode) = mode else {
        return output.run(statement).await;
    };
    let value = CopyEngine::MySql.literal(&CellValue::String(mode.clone()));
    if let Output::Script(script) = output {
        script.line("-- The next object keeps its own sql_mode. A server that does not know the mode refuses it, and the script stops here.")?;
    }
    output
        .run("SET @sqlly_sql_mode = @@SESSION.sql_mode")
        .await?;
    let made = match output.run(&format!("SET SESSION sql_mode = {value}")).await {
        Ok(()) => output.run(statement).await,
        Err(error) => Err(failure_from(
            "errors.mode_refused",
            &[("sql_mode", mode)],
            &error,
        )),
    };
    let restored = output.run("SET SESSION sql_mode = @sqlly_sql_mode").await;
    made.and(restored)
}

/// Runs statements that may depend on each other in any order: whatever
/// fails is tried again as long as something else succeeded. What still fails
/// is returned as warnings.
pub(super) async fn create_all(
    output: &mut Output,
    statements: &[String],
    modes: &HashMap<String, String>,
) -> StudioResult<Vec<DisplayMessage>> {
    let mut waiting: Vec<&String> = statements.iter().collect();
    loop {
        let mut failed = Vec::new();
        for statement in &waiting {
            if let Err(error) = create(output, statement, modes.get(*statement)).await {
                if matches!(output, Output::Script(_)) {
                    return Err(error);
                }
                failed.push((*statement, display(&error)));
            }
        }
        if failed.is_empty() || failed.len() == waiting.len() {
            return Ok(failed
                .into_iter()
                .map(|(statement, error)| {
                    with_detail(
                        "warnings.object_skipped",
                        &[("object_name", &headline(statement))],
                        error,
                    )
                })
                .collect());
        }
        waiting = failed.into_iter().map(|(statement, _)| statement).collect();
    }
}

/// The kind and name of what a statement makes. Nothing after the name: a
/// default, a check or a body can hold values from the data.
pub(super) fn headline(statement: &str) -> String {
    const NAME: &str = r#"(?:`(?:[^`]|``)*`|\[(?:[^\]]|\]\])*\]|"(?:[^"]|"")*"|[\w$@\x23]+)"#;
    static OBJECT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(&format!(
            r"(?isx)^\s*(?:create|alter|drop|comment\s+on)\s+
            (?:(?:definer\s*=\s*\S+|algorithm\s*=\s*\w+|\w+)\s+)*?
            (?P<kind>table|view|index|function|procedure|proc|trigger|event|type|domain|sequence
                |schema|extension|aggregate|statistics|synonym|rule|policy|column|constraint)\s+
            (?:concurrently\s+)?(?:if\s+not\s+exists\s+)?(?:only\s+)?
            (?P<name>{NAME}(?:\s*\.\s*{NAME}){{0,3}})
            (?:\s+(?:with\s+(?:no)?check\s+)?(?:add|check|nocheck)\s+constraint\s+(?P<part>{NAME}))?"
        ))
        .expect("built-in pattern")
    });
    static WORD: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^\s*([A-Za-z]+)").expect("built-in pattern"));
    let code = strip_leading_comments(statement);
    if let Some(found) = OBJECT.captures(code) {
        let kind = found["kind"].to_uppercase();
        return match found.name("part") {
            Some(part) => format!("{kind} {}, CONSTRAINT {}", &found["name"], part.as_str()),
            None => format!("{kind} {}", &found["name"]),
        };
    }
    WORD.captures(code)
        .map(|found| found[1].to_uppercase())
        .unwrap_or_default()
}

/// A statement around the rows, and what to say when it fails. The names come
/// from the catalog, never from the server's message.
#[derive(Debug)]
pub(super) struct Step {
    pub sql: String,
    key: &'static str,
    args: Vec<(&'static str, String)>,
}

impl Step {
    fn new(
        sql: impl Into<String>,
        key: &'static str,
        args: impl IntoIterator<Item = (&'static str, String)>,
    ) -> Self {
        Self {
            sql: sql.into(),
            key,
            args: args.into_iter().collect(),
        }
    }

    /// Setting a foreign key or a trigger aside, or putting it back.
    fn object(sql: String, key: &'static str, table: &TableId, name: &str) -> Self {
        Self::new(
            sql,
            key,
            [
                ("table_name", table.to_string()),
                ("object_name", name.to_string()),
            ],
        )
    }

    fn foreign_key(sql: String, link: &Relationship) -> Self {
        Self::new(
            sql,
            "errors.foreign_key_failed",
            [
                ("table_name", link.child.to_string()),
                ("constraint_name", link.name.clone()),
                ("parent_name", link.parent.to_string()),
            ],
        )
    }

    pub async fn run(&self, output: &mut Output) -> StudioResult<()> {
        output
            .run(&self.sql)
            .await
            .map_err(|error| step_failure(self.key, &self.args, &error))
    }
}

pub(super) fn step_failure(
    key: &str,
    args: &[(&'static str, String)],
    error: &StudioError,
) -> StudioError {
    let args: Vec<(&'static str, &str)> = args
        .iter()
        .map(|(name, value)| (*name, value.as_str()))
        .collect();
    failure_from(key, &args, error)
}

/// The tables being loaded, with what surrounds the load.
pub(super) struct Load<'a> {
    pub engine: CopyEngine,
    pub tables: Vec<&'a Table>,
    /// Foreign keys of those tables, as the target has them.
    pub foreign_keys: Vec<&'a Relationship>,
    /// The transaction is already open: a PostgreSQL or SQLite script is one,
    /// from the first check to the last trigger.
    pub begun: bool,
}

impl<'a> Load<'a> {
    pub fn new(target: &'a DatabaseSchema, tables: &[TableId]) -> Self {
        Self {
            engine: target.engine,
            tables: tables
                .iter()
                .filter_map(|id| target.tables.get(id))
                .collect(),
            foreign_keys: target
                .relationships
                .iter()
                .filter(|relationship| {
                    relationship.enforced && tables.contains(&relationship.child)
                })
                .collect(),
            begun: false,
        }
    }

    fn alter(&self, relationship: &Relationship) -> String {
        format!("ALTER TABLE {}", self.engine.table(&relationship.child))
    }

    /// Settings a script has to make itself. A database session has them.
    pub fn script_settings(&self) -> Vec<String> {
        let list: &[&str] = match self.engine {
            CopyEngine::SqlServer => &[
                "SET NOCOUNT ON; SET XACT_ABORT ON; SET ANSI_NULLS, QUOTED_IDENTIFIER, ANSI_PADDING, ANSI_WARNINGS, ARITHABORT, CONCAT_NULL_YIELDS_NULL ON; SET NUMERIC_ROUNDABORT OFF; SET DATEFORMAT ymd;",
            ],
            CopyEngine::Postgres => &[
                "SET client_encoding = 'UTF8'",
                "SET datestyle = 'ISO, YMD'",
                "SET timezone = 'UTC'",
                "SET intervalstyle = 'postgres'",
                "SET standard_conforming_strings = on",
                "SET row_security = off",
            ],
            CopyEngine::MySql => &["SET NAMES utf8mb4", "SET time_zone = '+00:00'", MYSQL_MODE],
            CopyEngine::Sqlite => &[],
        };
        list.iter().map(|sql| (*sql).to_string()).collect()
    }

    pub fn opening(&self) -> Vec<Step> {
        let engine = self.engine;
        let mut out = Vec::new();
        let begin = |sql: &str| Step::new(sql, "errors.prepare_failed", []);
        match engine {
            CopyEngine::SqlServer => {
                out.push(begin("BEGIN TRANSACTION"));
                for link in self.foreign_keys.iter().filter(|link| link.enabled) {
                    let sql = format!(
                        "{} NOCHECK CONSTRAINT {}",
                        self.alter(link),
                        engine.quote(&link.name)
                    );
                    out.push(Step::object(
                        sql,
                        "errors.pause_failed",
                        &link.child,
                        &link.name,
                    ));
                }
                self.each_trigger(&mut out, "errors.pause_failed", |table, name| {
                    format!("DISABLE TRIGGER {name} ON {table}")
                });
            }
            CopyEngine::Postgres => {
                if !self.begun {
                    out.push(begin("BEGIN"));
                }
                for link in self.foreign_keys.iter().filter(|link| !link.deferrable) {
                    let sql = format!(
                        "{} ALTER CONSTRAINT {} DEFERRABLE INITIALLY DEFERRED",
                        self.alter(link),
                        engine.quote(&link.name)
                    );
                    out.push(Step::object(
                        sql,
                        "errors.pause_failed",
                        &link.child,
                        &link.name,
                    ));
                }
                self.each_trigger(&mut out, "errors.pause_failed", |table, name| {
                    format!("ALTER TABLE {table} DISABLE TRIGGER {name}")
                });
                out.push(begin("SET CONSTRAINTS ALL DEFERRED"));
            }
            CopyEngine::MySql => {
                out.push(begin("SET FOREIGN_KEY_CHECKS = 0"));
                out.push(begin("START TRANSACTION"));
            }
            CopyEngine::Sqlite => {
                if !self.begun {
                    out.push(begin("BEGIN IMMEDIATE"));
                }
                out.push(begin("PRAGMA defer_foreign_keys = ON"));
            }
        }
        out
    }

    fn each_trigger(
        &self,
        out: &mut Vec<Step>,
        key: &'static str,
        render: impl Fn(&str, &str) -> String,
    ) {
        for table in &self.tables {
            let name = self.engine.table(&table.id);
            for trigger in table.triggers.iter().filter(|trigger| trigger.enabled) {
                let sql = render(&name, &self.engine.quote(&trigger.name));
                out.push(Step::object(sql, key, &table.id, &trigger.name));
            }
        }
    }

    /// Stops a script that is run in the wrong database, the source above all.
    /// Clients can be told to go on after errors, so the error alone is not
    /// enough: whatever follows also cannot write. A check that fails itself
    /// counts as "not empty".
    pub fn script_guard(&self, creates: bool) -> Vec<String> {
        // MySQL shows it as a column name, which has at most 64 characters.
        const WORDS: &str = "Stopped: this database is not empty, or could not be checked";
        const FEWER: &str = "Stopped: rows are missing from the copy";
        let engine = self.engine;
        let filled = if creates {
            match engine {
                CopyEngine::SqlServer => {
                    "EXISTS (SELECT 1 FROM sys.tables WHERE is_ms_shipped = 0)"
                }
                CopyEngine::Postgres => {
                    "EXISTS (SELECT 1 FROM pg_catalog.pg_tables WHERE schemaname <> 'information_schema' AND schemaname !~ '^pg_')"
                }
                CopyEngine::MySql => {
                    "DATABASE() IS NULL OR EXISTS (SELECT 1 FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE())"
                }
                CopyEngine::Sqlite => {
                    "EXISTS (SELECT 1 FROM main.sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite%')"
                }
            }
            .to_string()
        } else {
            let each: Vec<String> = self
                .tables
                .iter()
                .map(|table| format!("EXISTS (SELECT 1 FROM {})", engine.table(&table.id)))
                .collect();
            each.join(" OR ")
        };
        match engine {
            // Without a byte-order mark, sqlcmd reads a file in the code page
            // of the machine, which would change every accented letter.
            CopyEngine::SqlServer => vec!["IF UNICODE(N'é') <> 233\nBEGIN\n    RAISERROR(N'Stopped: this file is UTF-8 but was read in another code page. With sqlcmd, use -f 65001', 16, 1);\n    SET NOEXEC ON;\nEND".to_string(), format!(
                "DECLARE @filled bit = 1;\nBEGIN TRY\n    EXEC sys.sp_executesql N'SET @found = CASE WHEN {} THEN 1 ELSE 0 END', N'@found bit OUTPUT', @found = @filled OUTPUT;\nEND TRY\nBEGIN CATCH\n    SET @filled = 1;\nEND CATCH;\nIF ISNULL(@filled, 1) = 1\nBEGIN\n    RAISERROR(N'{WORDS}', 16, 1);\n    SET NOEXEC ON;\nEND",
                filled.replace('\'', "''")
            )],
            // Read-only until the check has passed, and set before the
            // transaction begins: a savepoint, which psql can put around every
            // statement, takes back what is set inside it. The last check
            // asks again, in case a pooler changed the session in between.
            CopyEngine::Postgres => vec![
                "BEGIN".to_string(),
                "SET SESSION default_transaction_read_only = on".to_string(),
                "COMMIT".to_string(),
                "BEGIN".to_string(),
                format!(
                    "DO $sqlly$ BEGIN IF NOT ({filled}) THEN PERFORM set_config('default_transaction_read_only', 'off', false); END IF; END $sqlly$"
                ),
                "COMMIT".to_string(),
                "BEGIN".to_string(),
                format!(
                    "DO $sqlly$ DECLARE filled boolean := true; BEGIN BEGIN filled := ({filled}); EXCEPTION WHEN OTHERS THEN filled := true; END; IF filled IS DISTINCT FROM false OR current_setting('transaction_read_only') <> 'off' THEN RAISE EXCEPTION '{WORDS}'; END IF; END $sqlly$"
                ),
                // Runs at COMMIT and always fails there, unless the last check
                // closes it. An error in that check would not be enough: psql
                // can take back one statement and still commit the rest.
                format!(
                    "-- This cursor makes COMMIT fail. The last check closes it when every row is there.\nDECLARE sqlly_rows CURSOR WITH HOLD FOR SELECT CAST(concat('{FEWER}', left(current_database()::text, 0)) AS integer)"
                ),
            ],
            // Read-only until the check has passed. Plain MySQL statements
            // cannot raise an error, but naming a column that does not exist
            // shows the words.
            CopyEngine::MySql => vec![
                "SET SESSION TRANSACTION READ ONLY".to_string(),
                "SET @sqlly_filled = 1".to_string(),
                format!("SET @sqlly_filled = ({filled})"),
                format!(
                    "SET @sqlly_check = IF(@sqlly_filled = 0, 'SET SESSION TRANSACTION READ WRITE', 'SELECT `{WORDS}`')"
                ),
                "PREPARE sqlly_check FROM @sqlly_check".to_string(),
                "EXECUTE sqlly_check".to_string(),
                "DEALLOCATE PREPARE sqlly_check".to_string(),
            ],
            // Everything is in one transaction that ends in a second check,
            // which rolls it back. The rows ask as well: an error such as a
            // full disk ends a transaction early. No triggers here: not every
            // client reads their bodies as one statement.
            CopyEngine::Sqlite => vec![
                "DROP TABLE IF EXISTS temp.sqlly_check".to_string(),
                format!(
                    "CREATE TEMP TABLE sqlly_check (ok INTEGER, step INTEGER, filled INTEGER, wanted INTEGER, CONSTRAINT \"{WORDS}\" CHECK (ok = 1 OR step = 0), CONSTRAINT \"{FEWER}\" CHECK (step < 2 OR filled = wanted))"
                ),
                "INSERT INTO temp.sqlly_check VALUES (0, 0, 0, 0)".to_string(),
                format!("UPDATE temp.sqlly_check SET ok = 1 WHERE NOT ({filled})"),
                "BEGIN".to_string(),
                "UPDATE temp.sqlly_check SET step = 1".to_string(),
            ],
        }
    }

    /// Goes right before each `COMMIT` of a script, and undoes everything when
    /// a table has fewer rows than were written to it: a client can go on after
    /// an `INSERT` failed. The guard only lets a script write to empty tables,
    /// so older rows cannot make up for missing ones.
    pub fn last_check(&self, written: &[TableCount]) -> Vec<String> {
        let filled: Vec<(String, u64)> = self
            .tables
            .iter()
            .filter_map(|table| {
                let name = table.id.to_string();
                let count = written.iter().find(|count| count.table == name);
                debug_assert!(count.is_some(), "no row count for {name}");
                // Without a count the script undoes itself.
                let rows = count.map_or(i64::MAX as u64, |count| count.rows);
                (rows > 0).then(|| (self.engine.table(&table.id), rows))
            })
            .collect();
        match self.engine {
            CopyEngine::Sqlite => {
                let mut out = vec!["UPDATE temp.sqlly_check SET step = 1, filled = 0".to_string()];
                // A table that is not there is an error and is not counted.
                out.extend(filled.iter().map(|(table, rows)| {
                    format!(
                        "UPDATE temp.sqlly_check SET filled = filled + 1 WHERE (SELECT count(*) FROM {table}) >= {rows}"
                    )
                }));
                out.push(format!(
                    "UPDATE OR ROLLBACK temp.sqlly_check SET step = 2, wanted = {}",
                    filled.len()
                ));
                out
            }
            CopyEngine::Postgres => {
                let checks: String = filled
                    .iter()
                    .map(|(table, rows)| {
                        format!(
                            "IF (SELECT count(*) FROM {table}) < {rows} THEN RAISE EXCEPTION 'Stopped: rows are missing from the copy'; END IF; "
                        )
                    })
                    .collect();
                let mut tag = "$sqlly$".to_string();
                while checks.contains(&tag) {
                    tag.insert(1, '_');
                }
                vec![format!(
                    "DO {tag} DECLARE held refcursor := 'sqlly_rows'; BEGIN {checks}CLOSE held; END {tag}"
                )]
            }
            CopyEngine::SqlServer | CopyEngine::MySql => Vec::new(),
        }
    }

    /// Children before the parents they hold in place. `Err` names the tables
    /// for which no order works.
    pub fn delete_rows(&self) -> Result<Vec<Step>, Vec<String>> {
        let mut left: Vec<&TableId> = self.tables.iter().map(|table| &table.id).collect();
        let mut out = Vec::with_capacity(left.len());
        while !left.is_empty() {
            let held = |id: &TableId| {
                self.foreign_keys.iter().any(|link| {
                    link.restrict
                        && link.parent == *id
                        && left.contains(&&link.child)
                        // One statement removes every row of a table that
                        // refers to itself; only SQLite checks row by row.
                        && (link.child != *id || self.engine == CopyEngine::Sqlite)
                })
            };
            let Some(at) = left.iter().position(|id| !held(id)) else {
                return Err(left.iter().map(ToString::to_string).collect());
            };
            let id = left.remove(at);
            out.push(Step::new(
                format!("DELETE FROM {}", self.engine.table(id)),
                "errors.delete_failed",
                [("table_name", id.to_string())],
            ));
        }
        Ok(out)
    }

    pub fn before_table(&self, table: &Table) -> Option<Step> {
        self.identity_insert(table, "ON")
    }

    pub fn after_table(&self, table: &Table) -> Option<Step> {
        self.identity_insert(table, "OFF")
    }

    fn identity_insert(&self, table: &Table, state: &str) -> Option<Step> {
        (self.engine == CopyEngine::SqlServer && table.columns.iter().any(|column| column.identity))
            .then(|| {
                Step::new(
                    format!(
                        "SET IDENTITY_INSERT {} {state}",
                        self.engine.table(&table.id)
                    ),
                    "errors.identity_failed",
                    [("table_name", table.id.to_string())],
                )
            })
    }

    /// Everything between the last row and the commit. Constraints are
    /// checked here, so a commit has nothing left to refuse.
    pub fn closing(&self) -> Vec<Step> {
        let engine = self.engine;
        let mut out = Vec::new();
        match engine {
            CopyEngine::SqlServer => {
                for link in self.foreign_keys.iter().filter(|link| link.enabled) {
                    let sql = format!(
                        "{} {}CHECK CONSTRAINT {}",
                        self.alter(link),
                        if link.trusted { "WITH CHECK " } else { "" },
                        engine.quote(&link.name)
                    );
                    out.push(Step::foreign_key(sql, link));
                }
                self.each_trigger(&mut out, "errors.resume_failed", |table, name| {
                    format!("ENABLE TRIGGER {name} ON {table}")
                });
            }
            CopyEngine::Postgres => {
                // One by one first, so an error can name the key.
                for link in &self.foreign_keys {
                    let sql = format!(
                        "SET CONSTRAINTS {}.{} IMMEDIATE",
                        engine.quote(&link.child.schema),
                        engine.quote(&link.name)
                    );
                    out.push(Step::foreign_key(sql, link));
                }
                out.push(Step::new(
                    "SET CONSTRAINTS ALL IMMEDIATE",
                    "errors.constraints_failed",
                    [],
                ));
                for link in self.foreign_keys.iter().filter(|link| !link.deferrable) {
                    let sql = format!(
                        "{} ALTER CONSTRAINT {} NOT DEFERRABLE",
                        self.alter(link),
                        engine.quote(&link.name)
                    );
                    out.push(Step::object(
                        sql,
                        "errors.resume_failed",
                        &link.child,
                        &link.name,
                    ));
                }
                self.each_trigger(&mut out, "errors.resume_failed", |table, name| {
                    format!("ALTER TABLE {table} ENABLE TRIGGER {name}")
                });
                for table in &self.tables {
                    let name = engine.table(&table.id);
                    for column in table.columns.iter().filter(|column| column.identity) {
                        let sql = format!(
                            "SELECT setval(s.seq::regclass, s.top) FROM (SELECT pg_get_serial_sequence({}, {}) AS seq, max({}) AS top FROM {name}) s WHERE s.seq IS NOT NULL AND s.top > 0",
                            engine.literal(&CellValue::String(name.clone())),
                            engine.literal(&CellValue::String(column.name.clone())),
                            engine.quote(&column.name)
                        );
                        out.push(Step::new(
                            sql,
                            "errors.sequence_failed",
                            [
                                ("table_name", table.id.to_string()),
                                ("column_name", column.name.clone()),
                            ],
                        ));
                    }
                }
            }
            CopyEngine::MySql | CopyEngine::Sqlite => {}
        }
        out
    }

    pub fn commit(&self) -> &'static str {
        match self.engine {
            CopyEngine::SqlServer => "COMMIT TRANSACTION",
            _ => "COMMIT",
        }
    }

    pub fn rollback(&self) -> &'static str {
        match self.engine {
            CopyEngine::SqlServer => "IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION",
            _ => "ROLLBACK",
        }
    }

    pub fn after_commit(&self) -> Option<&'static str> {
        match self.engine {
            CopyEngine::MySql => Some("SET FOREIGN_KEY_CHECKS = 1"),
            _ => None,
        }
    }

    /// Counts rows whose parent is missing, for the engines that do not check
    /// existing rows when foreign keys come back on.
    pub fn orphan_counts(&self) -> Vec<(String, String)> {
        if !matches!(self.engine, CopyEngine::MySql | CopyEngine::Sqlite) {
            return Vec::new();
        }
        let engine = self.engine;
        self.foreign_keys
            .iter()
            .map(|link| {
                let pairs: Vec<String> = link
                    .child_columns
                    .iter()
                    .zip(&link.parent_columns)
                    .map(|(child, parent)| {
                        format!("p.{} = c.{}", engine.quote(parent), engine.quote(child))
                    })
                    .collect();
                let set: Vec<String> = link
                    .child_columns
                    .iter()
                    .map(|child| format!("c.{} IS NOT NULL", engine.quote(child)))
                    .collect();
                (
                    link.key(),
                    format!(
                        "SELECT COUNT(*) FROM {} c WHERE {} AND NOT EXISTS (SELECT 1 FROM {} p WHERE {})",
                        engine.table(&link.child),
                        set.join(" AND "),
                        engine.table(&link.parent),
                        pairs.join(" AND ")
                    ),
                )
            })
            .collect()
    }
}

fn value_literal(engine: CopyEngine, column: &Column, value: &CellValue) -> String {
    let literal = engine.literal(value);
    if engine != CopyEngine::SqlServer || matches!(value, CellValue::Null) {
        return literal;
    }
    match column.base_type() {
        kind @ ("geography" | "geometry") => format!("{kind}::Deserialize({literal})"),
        "hierarchyid" => format!("CAST({literal} AS hierarchyid)"),
        _ => literal,
    }
}

/// `INSERT` statements for `rows`, split by row count and size.
pub(super) fn inserts(
    engine: CopyEngine,
    table: &TableId,
    columns: &[&Column],
    rows: &[Vec<CellValue>],
    condition: Option<&str>,
) -> Vec<String> {
    let names: Vec<String> = columns
        .iter()
        .map(|column| engine.quote(&column.name))
        .collect();
    let overriding = if engine == CopyEngine::Postgres && columns.iter().any(|c| c.identity) {
        " OVERRIDING SYSTEM VALUE"
    } else {
        ""
    };
    let prefix = format!(
        "INSERT INTO {} ({}){overriding} {}VALUES ",
        engine.table(table),
        names.join(", "),
        if condition.is_some() {
            "SELECT * FROM ("
        } else {
            ""
        }
    );
    let end = condition.map_or(String::new(), |condition| format!(") WHERE {condition}"));
    let mut out = Vec::new();
    let mut current = String::new();
    let mut held = 0;
    for row in rows {
        let values: Vec<String> = columns
            .iter()
            .zip(row)
            .map(|(column, value)| value_literal(engine, column, value))
            .collect();
        let tuple = format!("({})", values.join(", "));
        if held > 0
            && (held >= engine.insert_rows() || current.len() + tuple.len() > MAX_STATEMENT_BYTES)
        {
            out.push(std::mem::take(&mut current) + &end);
            held = 0;
        }
        if held == 0 {
            current.push_str(&prefix);
        } else {
            current.push_str(",\n");
        }
        current.push_str(&tuple);
        held += 1;
    }
    if held > 0 {
        out.push(current + &end);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::schema::{Trigger, TypeClass};
    use super::*;

    fn target(engine: CopyEngine) -> DatabaseSchema {
        let id = TableId::new("app", "nodes");
        let mut key = Column::new("id", "int", TypeClass::Integer);
        key.identity = true;
        let table = Table {
            id: id.clone(),
            columns: vec![key, Column::new("parent_id", "int", TypeClass::Integer)],
            key: vec!["id".into()],
            triggers: vec![Trigger {
                name: "stamp".into(),
                enabled: true,
            }],
            ..Table::default()
        };
        DatabaseSchema {
            engine,
            functions: Default::default(),
            unknowns: Default::default(),
            login: Default::default(),
            tables: [(id.clone(), table)].into(),
            relationships: vec![Relationship {
                name: "fk_parent".into(),
                child: id.clone(),
                child_columns: vec!["parent_id".into()],
                parent: id,
                parent_columns: vec!["id".into()],
                enforced: true,
                condition: None,
                deferrable: false,
                deferred: false,
                enabled: true,
                trusted: true,
                restrict: false,
            }],
        }
    }

    fn load(schema: &DatabaseSchema) -> Load<'_> {
        Load::new(schema, &[TableId::new("app", "nodes")])
    }

    fn key() -> MaskKey {
        MaskKey::new("a secret for these tests").expect("key")
    }

    fn dump(engine: CopyEngine, database: &str, script: &str) -> Structure {
        let others = vec!["billing".to_string(), "LIVE-SQL".to_string()];
        let boundary = Boundary::new(engine, database, others);
        Structure::from_dump(&boundary, engine, script)
    }

    #[test]
    fn code_that_reaches_elsewhere_or_holds_a_password_is_left_out() {
        use CopyEngine::{MySql, Postgres, SqlServer};
        use LeftOut::{Elsewhere, Password};
        for (engine, sql, reason) in [
            (
                SqlServer,
                "CREATE VIEW v AS SELECT * FROM billing.dbo.cards",
                Elsewhere,
            ),
            (
                SqlServer,
                "CREATE VIEW v AS SELECT * FROM [LIVE-SQL].[app].[dbo].[t]",
                Elsewhere,
            ),
            (
                SqlServer,
                "CREATE VIEW v AS SELECT * FROM OPENQUERY(x, 'SELECT 1')",
                Elsewhere,
            ),
            (
                SqlServer,
                "CREATE PROCEDURE p AS EXEC msdb.dbo.sp_send_dbmail @body = 'hi'",
                Elsewhere,
            ),
            (
                SqlServer,
                "CREATE PROCEDURE p AS EXEC ('DELETE FROM t') AT live",
                Elsewhere,
            ),
            (
                MySql,
                "CREATE VIEW v AS SELECT * FROM `billing`.`cards`",
                Elsewhere,
            ),
            (
                MySql,
                "CREATE TABLE `t` (\n  `id` int\n) ENGINE=FEDERATED CONNECTION='mysql://app:pw123@live/shop/t'",
                Elsewhere,
            ),
            (
                Postgres,
                "CREATE FUNCTION f() RETURNS int LANGUAGE sql AS $$ SELECT * FROM dblink('host=live', 'SELECT 1') AS t(x int) $$",
                Elsewhere,
            ),
            (
                Postgres,
                "CREATE FUNCTION f() RETURNS text LANGUAGE sql AS $$ SELECT crypt('x', 'password=hunter22') $$",
                Password,
            ),
            (
                SqlServer,
                "CREATE PROCEDURE p AS EXEC call_api N'Authorization: Bearer abcdefghij1234567890'",
                Password,
            ),
            (
                SqlServer,
                "CREATE PROCEDURE p AS SELECT 'AKIAIOSFODNN7EXAMPLE'",
                Password,
            ),
            (
                SqlServer,
                "CREATE PROCEDURE p AS DECLARE @api_key varchar(50) = 'abcd1234'",
                Password,
            ),
        ] {
            let structure = dump(engine, "shop", sql);
            let reasons: Vec<LeftOut> = structure.left_out.iter().map(|left| left.1).collect();
            assert_eq!(reasons, [reason], "{sql}");
            assert!(structure.objects.is_empty(), "{sql}");
        }
        for (engine, sql) in [
            (
                SqlServer,
                "CREATE VIEW [dbo].[v] AS SELECT [billing].[id] FROM [dbo].[billing]",
            ),
            (
                Postgres,
                "CREATE VIEW v AS SELECT password_hash, created_at AT TIME ZONE 'UTC' FROM users",
            ),
        ] {
            assert_eq!(dump(engine, "shop", sql).left_out, [], "{sql}");
        }
    }

    #[test]
    fn the_first_batch_of_a_sql_server_dump_is_still_a_table() {
        let sql = "-- Database: billing\nSET ANSI_NULLS ON;\nSET QUOTED_IDENTIFIER ON;\n-- billing.dbo, exported\nCREATE TABLE [dbo].[audit] (\n    [id] int NOT NULL\n);\nGO\n";
        let structure = dump(CopyEngine::SqlServer, "shop", sql);
        assert_eq!(structure.left_out, []);
        assert_eq!(structure.objects.len(), 1);
    }

    #[test]
    fn lines_that_sqlcmd_would_obey_travel_without_breaks() {
        for text in [
            "a\nGO\nDROP TABLE t",
            "a\r\n  go 5\r\nb",
            "x\n:r other.sql",
            "x\n!!dir",
            "x\nexit\n",
            "costs $(PATH)",
            // sqlcmd ends every line its own way, whatever the file has.
            "two\nlines, going on",
            "two\r\nlines",
            "end of file \u{1a} on Windows",
        ] {
            let sql = format!("INSERT INTO t VALUES (N'it''s {text}')");
            let safe = safe_for_sqlcmd(&sql);
            assert_eq!(safe.lines().count(), 2, "{safe}");
            assert!(safe.ends_with("EXEC (@sqlly);"), "{safe}");
            assert!(!safe.contains("$("), "{safe}");
            assert!(!safe.contains(['\r', '\u{1a}']), "{safe}");
        }
        for plain in ["CREATE TABLE t (\n    id int\n)", "SELECT 1"] {
            assert_eq!(safe_for_sqlcmd(plain), plain);
        }
    }

    #[test]
    fn the_structure_keeps_its_line_ends() {
        let table = "CREATE TABLE \"a\r\nb\" (\n    c text DEFAULT 'x\r\ny\rz'\n)";
        for engine in [CopyEngine::Postgres, CopyEngine::Sqlite] {
            let structure = dump(engine, "shop", &format!("{table};\n"));
            assert_eq!(structure.objects.len(), 1, "{structure:?}");
            assert!(structure.objects[0].starts_with(table), "{structure:?}");
        }
        let sql =
            "SET ANSI_NULLS ON;\nCREATE TABLE [a\r\nb] (\n    [c] int DEFAULT N'x\r\ny'\n);\nGO\n";
        let structure = dump(CopyEngine::SqlServer, "shop", sql);
        assert!(
            structure.objects[0].contains("[a\r\nb]") && structure.objects[0].contains("N'x\r\ny'"),
            "{structure:?}"
        );
    }

    #[test]
    fn line_ends_do_not_move_a_cut() {
        let cases = [
            (
                CopyEngine::SqlServer,
                "CREATE TABLE [t] (\n    [a] int\n);\nGO\n-- header\nCREATE PROCEDURE p AS\n--\n-- before begin\nBEGIN\n    SELECT 'a\n;';\n    SELECT 2;\n-- before end\nEND;\nGO\nCREATE VIEW v AS SELECT 1 AS a\nGO\n",
                3,
            ),
            (
                CopyEngine::Postgres,
                "CREATE FUNCTION one() RETURNS int LANGUAGE sql\nBEGIN\nATOMIC\n--\n SELECT 1;\n SELECT CASE\nWHEN true THEN 2 END;\n-- before end\nEND;\nCREATE OR REPLACE\nFUNCTION two() RETURNS trigger LANGUAGE plpgsql AS $body$\n--\n-- before begin\nBEGIN\n  NEW.a := 'x;\n';\n  RETURN NEW;\nEND;\n$body$;\nCREATE VIEW v AS SELECT 1 AS a;\n",
                3,
            ),
            (
                CopyEngine::Sqlite,
                "CREATE TABLE t (a TEXT);\nCREATE\nTRIGGER tr AFTER INSERT ON t\n--\n-- before begin\nBEGIN\n  INSERT INTO log VALUES ('a;\n');\n  DELETE FROM log WHERE 0;\n-- before end\nEND;\nCREATE VIEW v AS SELECT 1 AS a;\n",
                3,
            ),
            (
                CopyEngine::MySql,
                "CREATE TABLE t (a int);\nDELIMITER $$\nCREATE PROCEDURE p()\n--\n-- before begin\nBEGIN\n  SELECT 'a;\n';\n  SELECT 2;\n-- before end\nEND$$\nDELIMITER ;\nCREATE VIEW v AS SELECT 1 AS a;\n",
                3,
            ),
        ];
        for (engine, script, count) in cases {
            let texts = |script: &str| -> Vec<String> {
                let units = units(engine, script);
                units.into_iter().map(|unit| unit.text).collect()
            };
            let plain = texts(script);
            assert_eq!(plain.len(), count, "{engine:?} {plain:#?}");
            let windows: Vec<String> = plain.iter().map(|t| t.replace('\n', "\r\n")).collect();
            assert_eq!(texts(&script.replace('\n', "\r\n")), windows);
            // Both kinds in one script.
            let halfway = script.find("--\n").expect("comment");
            let mixed = script[..halfway].to_string() + &script[halfway..].replace('\n', "\r\n");
            let found = texts(&mixed);
            assert_eq!(found.len(), count);
            assert!(found.iter().all(|text| mixed.contains(text.as_str())));
        }
    }

    #[test]
    fn a_mysql_dump_loses_its_code_with_the_settings_around_it() {
        let dump = "SET NAMES utf8mb4;\nCREATE TABLE t (a int);\nSET @sqlly_sql_mode = @@sql_mode;\nSET sql_mode = 'ANSI_QUOTES';\nSET @sqlly_collation = @@collation_connection;\nSET collation_connection = 'latin1_swedish_ci';\nDELIMITER $$\nCREATE PROCEDURE \"p\"() BEGIN SELECT 1; END$$\nDELIMITER ;\nSET sql_mode = @sqlly_sql_mode;\nSET collation_connection = @sqlly_collation;\nCREATE VIEW v AS SELECT 1 AS a;\n";
        assert_eq!(
            without_mysql_code(dump),
            "SET NAMES utf8mb4;\nCREATE TABLE t (a int);\n\nCREATE VIEW v AS SELECT 1 AS a;\n"
        );
    }

    #[test]
    fn line_ends_in_a_script_are_said_in_words() {
        let kept = |engine, sql: &str| keep_line_ends(engine, sql).into_owned();
        let row = "INSERT INTO \"a\rb\" VALUES (1, 'it''s\r\na\\b\u{1a}', 'c\nd\\')";
        assert_eq!(
            kept(CopyEngine::Postgres, row),
            "INSERT INTO U&\"a\\000Db\" VALUES (1, E'it''s\\r\na\\\\b\\x1A', 'c\nd\\')"
        );
        assert_eq!(
            kept(CopyEngine::Postgres, "SELECT E'a\\'\r', x'00'"),
            "SELECT E'a\\'\\r', x'00'"
        );
        assert_eq!(
            kept(
                CopyEngine::Sqlite,
                "INSERT INTO t VALUES ('it''s\r\nb', 'c\nd')"
            ),
            "INSERT INTO t VALUES ((replace('it''s{CR}\nb', '{CR}', char(13))), 'c\nd')"
        );
        assert_eq!(
            kept(CopyEngine::Sqlite, "SELECT '{CR}{CR2}\r'"),
            "SELECT (replace('{CR}{CR2}{CR3}', '{CR3}', char(13)))"
        );
        for engine in [CopyEngine::Postgres, CopyEngine::Sqlite] {
            for same in [
                "INSERT INTO t VALUES ('two\nlines', 'a\\b')",
                "CREATE TABLE t (\r\n    id int -- it's\r\n)",
                "CREATE VIEW v AS SELECT 'a\r\nb'",
            ] {
                assert_eq!(kept(engine, same), same);
            }
        }
        for same in [
            "CREATE TABLE t (\r\n    [id] int, -- it's\r\n    b int\r\n)",
            "CREATE VIEW v AS SELECT 'a\r\nb' AS b",
        ] {
            assert_eq!(safe_for_sqlcmd(same), same);
        }
        let named = "ALTER TABLE t ADD CONSTRAINT [a\r\nb] DEFAULT 'c' FOR d";
        assert!(!safe_for_sqlcmd(named).contains('\r'));
    }

    fn texts(steps: Vec<Step>) -> Vec<String> {
        steps.into_iter().map(|step| step.sql).collect()
    }

    #[test]
    fn every_step_names_what_it_is_about() {
        let refused = failure("errors.server_refused", &[("code", "547")]);
        let said = |step: &Step| step_failure(step.key, &step.args, &refused).to_string();
        for engine in [CopyEngine::SqlServer, CopyEngine::Postgres] {
            let schema = target(engine);
            let load = load(&schema);
            let steps = load
                .opening()
                .into_iter()
                .chain(load.delete_rows().expect("an order"))
                .chain(load.before_table(load.tables[0]))
                .chain(load.closing());
            for step in steps {
                let text = said(&step);
                assert!(text.contains("547"), "{text}");
                for (part, name) in [
                    ("nodes", "nodes"),
                    ("fk_parent", "fk_parent"),
                    ("TRIGGER", "stamp"),
                    ("DELETE", "existing rows"),
                ] {
                    assert!(
                        !step.sql.contains(part) || text.contains(name),
                        "{}: {text}",
                        step.sql
                    );
                }
            }
        }
    }

    #[test]
    fn a_headline_holds_only_kind_and_name() {
        for (sql, expected) in [
            (
                "CREATE VIEW [dbo].[big ones] AS SELECT 7731 AS n",
                "VIEW [dbo].[big ones]",
            ),
            (
                "CREATE DEFINER=`a`@`b` VIEW `v` AS SELECT \"MARKER\" AS n",
                "VIEW `v`",
            ),
            (
                "CREATE OR REPLACE FUNCTION \"public\".\"f\"() RETURNS text AS $$MARKER$$",
                "FUNCTION \"public\".\"f\"",
            ),
            (
                "CREATE UNIQUE NONCLUSTERED INDEX [ix] ON [t] ([n]) WHERE [n] > 7731",
                "INDEX [ix]",
            ),
            (
                "ALTER TABLE [dbo].[t] WITH CHECK ADD CONSTRAINT [ck] CHECK ([n] <> 7731)",
                "TABLE [dbo].[t], CONSTRAINT [ck]",
            ),
            (
                "ALTER TABLE ONLY public.t ADD CONSTRAINT ck CHECK (n <> 7731)",
                "TABLE public.t, CONSTRAINT ck",
            ),
            ("ALTER TABLE t ALTER COLUMN n SET DEFAULT 7731", "TABLE t"),
            (
                "/* MARKER */ CREATE TRIGGER tr AFTER INSERT ON t",
                "TRIGGER tr",
            ),
            ("COMMENT ON TABLE t IS 'MARKER'", "TABLE t"),
            ("EXEC sp_addextendedproperty 'x', N'MARKER'", "EXEC"),
            ("7731", ""),
        ] {
            assert_eq!(headline(sql), expected, "{sql}");
        }
    }

    #[test]
    fn a_source_with_quote_characters_in_its_name_is_recognised() {
        let tds = |sql: &str| without_database(CopyEngine::SqlServer, "shop]a\"b", None, sql);
        assert_eq!(
            tds("INSERT INTO [shop]]a\"b].dbo.audit SELECT 1"),
            "INSERT INTO dbo.audit SELECT 1"
        );
        assert_eq!(
            tds("INSERT INTO \"shop]a\"\"b\"..audit SELECT 1"),
            "INSERT INTO audit SELECT 1"
        );
        let mysql = |sql: &str| without_database(CopyEngine::MySql, "shop`x", None, sql);
        assert_eq!(
            mysql("INSERT INTO `shop``x`.`audit`"),
            "INSERT INTO `audit`"
        );
        for (engine, name, sql) in [
            (
                CopyEngine::SqlServer,
                "shop]a",
                "EXEC('DELETE FROM [shop]]a].dbo.audit')",
            ),
            (
                CopyEngine::SqlServer,
                "shop\"a",
                "EXEC('DELETE FROM \"shop\"\"a\".dbo.audit')",
            ),
            (CopyEngine::SqlServer, "shop]a", "EXEC('USE [shop]]a]')"),
            (
                CopyEngine::MySql,
                "shop`a",
                "PREPARE s FROM 'DELETE FROM `shop``a`.audit'",
            ),
        ] {
            assert!(names_database(engine, name, sql), "{sql}");
            let other = Boundary::new(engine, "source", vec![name.to_string()]);
            assert_eq!(other.refuses(sql), Some(LeftOut::Elsewhere), "{sql}");
        }
    }

    #[test]
    fn brackets_hide_nothing_in_postgres() {
        let sql = "CREATE VIEW \"public\".\"a\" AS SELECT (n)[(i)[1]] AS x, z.id FROM z, t WHERE t.k = (n)[1];\nCREATE VIEW \"public\".\"b\" AS SELECT (n)[(i)[1]], id FROM far WHERE k = 1;\nCREATE VIEW \"public\".\"far\" AS SELECT * FROM dblink('x', 'SELECT 1') AS d(id int, n int[], i int[], k int);\nCREATE VIEW \"public\".\"z\" AS SELECT 1 AS id;\n";
        let mut structure = dump(CopyEngine::Postgres, "shop", sql);
        structure.arrange();
        let made: Vec<String> = structure
            .objects
            .iter()
            .filter_map(|sql| Made::by(sql).map(|made| made.name))
            .collect();
        assert_eq!(made, ["z", "a"]);
        assert_eq!(structure.left_out.len(), 2, "{:?}", structure.left_out);
    }

    #[test]
    fn what_is_used_comes_first_and_what_misses_something_stays_behind() {
        let sql = "CREATE VIEW [dbo].[a] AS SELECT * FROM [dbo].[z];\nGO\nCREATE VIEW [dbo].[m] AS SELECT * FROM [dbo].[far];\nGO\nCREATE VIEW [dbo].[far] AS SELECT * FROM OPENQUERY(x, 'SELECT 1');\nGO\nCREATE VIEW [dbo].[n] AS SELECT m.id AS far FROM dbo.m AS m;\nGO\nCREATE VIEW [dbo].[z] AS SELECT 1 AS id;\nGO\nCREATE TABLE [dbo].[t] (\n    [far] int\n);\nGO\n";
        let mut structure = dump(CopyEngine::SqlServer, "shop", sql);
        structure.arrange();
        let reasons: Vec<LeftOut> = structure.left_out.iter().map(|left| left.1).collect();
        assert_eq!(
            reasons,
            [LeftOut::Elsewhere, LeftOut::Depends, LeftOut::Depends]
        );
        let names: Vec<String> = structure
            .objects
            .iter()
            .filter_map(|sql| Made::by(sql))
            .map(|made| made.name)
            .collect();
        assert_eq!(names, ["z", "a", "t"]);
    }

    #[test]
    fn mysql_comments_stay_behind_and_defaults_do_not_suffer() {
        let sql = "CREATE TABLE `t` (\n  `a` varchar(40) DEFAULT 'x COMMENT ''y''' COMMENT 'ask Maria''s desk, 212-867-5309',\n  `b` int\n) ENGINE=InnoDB COMMENT='by jo@corp.com'";
        let structure = dump(CopyEngine::MySql, "shop", sql);
        assert_eq!(
            structure.objects,
            [
                "CREATE TABLE `t` (\n  `a` varchar(40) DEFAULT 'x COMMENT ''y''',\n  `b` int\n) ENGINE=InnoDB"
            ]
        );
        assert!(structure.points(&key()).is_empty());
        let default = "CREATE TABLE \"t\" (\n  \"a\" text DEFAULT 'jo@corp.com'\n);";
        assert_eq!(
            dump(CopyEngine::Postgres, "", default).points(&key()).len(),
            1
        );
    }

    /// `PK__` starts the names SQL Server gives to primary keys.
    #[test]
    fn names_of_keys_are_not_taken_for_secrets() {
        let random = "Ab1".repeat(8);
        // In parts, so that no scanner takes them for real ones.
        for start in [
            ["sk", "_live_"],
            ["pk", "_test_"],
            ["rk", "_live_"],
            ["sk", "-"],
            ["sk", "-proj-x_"],
            ["sk", "-ant-api03-"],
            ["gh", "p_"],
            ["gh", "o_"],
            ["github", "_pat_"],
            ["xox", "b-"],
        ] {
            let sql = format!("CREATE VIEW v AS SELECT '{}{random}' AS a", start.concat());
            let structure = dump(CopyEngine::SqlServer, "", &sql);
            assert_eq!(structure.left_out.len(), 1, "{sql}");
        }
        for name in [
            "PK__customer__3213E83F781BF696",
            "pk_order_line_items",
            "sk_customer_dimension",
            "SK_CUSTOMER_DIMENSION_2026",
            "pk_test_results_of_the_whole_year",
        ] {
            let table = format!("CREATE TABLE t (id int, CONSTRAINT [{name}] PRIMARY KEY (id))");
            let structure = dump(CopyEngine::SqlServer, "", &table);
            assert_eq!(structure.objects.len(), 1, "{name}");
            assert!(structure.points(&key()).is_empty(), "{name}");
            let view = format!("CREATE VIEW v AS SELECT 1 AS a -- uses {name}");
            let structure = dump(CopyEngine::SqlServer, "", &view);
            assert_eq!(structure.objects.len(), 1, "{name}");
            assert!(structure.left_out.is_empty(), "{name}");
        }
    }

    #[test]
    fn code_that_could_reach_the_source_is_left_out() {
        for (engine, sql) in [
            (
                CopyEngine::MySql,
                "DELIMITER $$\nCREATE PROCEDURE p() BEGIN SET @q = 'DELETE FROM shop.t'; PREPARE x FROM @q; EXECUTE x; END$$\nDELIMITER ;\n",
            ),
            (
                CopyEngine::MySql,
                "CREATE TRIGGER x AFTER INSERT ON t FOR EACH ROW CALL run('insert into `shop`.log')",
            ),
            (
                CopyEngine::MySql,
                "CREATE EVENT e ON SCHEDULE EVERY 1 DAY DO CALL run('delete from Shop . t')",
            ),
            (
                CopyEngine::SqlServer,
                "CREATE PROCEDURE p AS EXEC('DELETE FROM shop.dbo.t')",
            ),
            (
                CopyEngine::SqlServer,
                "CREATE PROCEDURE p AS EXEC('DELETE FROM [shop]..t')",
            ),
            (
                CopyEngine::SqlServer,
                "CREATE PROCEDURE p AS EXEC('USE shop; DELETE FROM t')",
            ),
            (
                CopyEngine::SqlServer,
                "CREATE VIEW v AS SELECT * FROM [here].[shop].[dbo].[t]",
            ),
        ] {
            let structure = dump(engine, "shop", sql);
            assert_eq!(
                structure.left_out.len() + structure.left_out_parts.len(),
                1,
                "{sql}"
            );
            assert!(
                structure.objects.is_empty() && structure.triggers.is_empty(),
                "{sql}"
            );
        }
        for sql in [
            "CREATE VIEW v AS SELECT 'help@shop.com' AS mail, workshop.id FROM workshop",
            "CREATE PROCEDURE p() DELETE FROM `shop`.`t`",
        ] {
            let structure = dump(CopyEngine::MySql, "shop", sql);
            assert_eq!(structure.left_out, []);
            assert_eq!(structure.objects.len(), 1);
        }
        let own = "CREATE VIEW [shop].[v] AS SELECT * FROM [shop].[t]";
        assert_eq!(dump(CopyEngine::SqlServer, "shop", own).objects, [own]);
        assert_eq!(
            dump(
                CopyEngine::MySql,
                "shop",
                "USE `shop`;\nCREATE DATABASE shop;\n"
            ),
            Structure {
                engine: Some(CopyEngine::MySql),
                ..Structure::default()
            }
        );
    }

    #[test]
    fn user_defined_types_get_their_schema() {
        let mut structure = dump(
            CopyEngine::SqlServer,
            "shop",
            "-- SQLLY database dump\n-- Database: shop\nSET NOCOUNT ON;\nCREATE TABLE [s].[t] (\n    [what] word COLLATE Latin1_General_CI_AS NOT NULL,\n    [word] int NULL\n);\nGO\n",
        );
        structure.spell_types(&[vec![
            CellValue::String("word".into()),
            CellValue::String("[s].[word]".into()),
        ]]);
        assert_eq!(
            structure.objects,
            ["CREATE TABLE [s].[t] (\n    [what] [s].[word] NOT NULL,\n    [word] int NULL\n);"]
        );
    }

    #[test]
    fn nothing_in_the_structure_names_the_source_database() {
        let mysql = |sql: &str| without_database(CopyEngine::MySql, "shop", None, sql);
        assert_eq!(
            mysql(
                "CREATE OR REPLACE VIEW `shop`.`v` AS select `shop`.`t`.`id` AS `id` from `shop`.`t`"
            ),
            "CREATE OR REPLACE VIEW `v` AS select `t`.`id` AS `id` from `t`"
        );
        assert_eq!(
            mysql(
                "CREATE TRIGGER `Shop`.`x` AFTER INSERT ON `t` FOR EACH ROW INSERT INTO shop.log VALUES ('shop.log', @shop.x) -- shop.log isn't"
            ),
            "CREATE TRIGGER `x` AFTER INSERT ON `t` FOR EACH ROW INSERT INTO log VALUES ('shop.log', @shop.x) -- shop.log isn't"
        );
        assert_eq!(
            mysql("SELECT a.shop, workshop.t, `shop`"),
            "SELECT a.shop, workshop.t, `shop`"
        );
        let tds = |sql: &str| without_database(CopyEngine::SqlServer, "shop", None, sql);
        assert_eq!(
            tds(
                "SELECT * FROM [shop].[dbo].[t] JOIN shop..u ON shop.id = u.id JOIN shop.v x ON 1=1"
            ),
            "SELECT * FROM [dbo].[t] JOIN u ON shop.id = u.id JOIN shop.v x ON 1=1"
        );
    }

    #[test]
    fn keys_inside_a_dumped_table_are_added_afterwards() {
        let structure = dump(
            CopyEngine::Postgres,
            "shop",
            "CREATE TABLE \"a\" (\n    \"id\" integer NOT NULL,\n    PRIMARY KEY (\"id\"),\n    CONSTRAINT \"to_b\" FOREIGN KEY (\"b\") REFERENCES \"b\" (\"id\") ON DELETE CASCADE,\n    CONSTRAINT \"to_c\" FOREIGN KEY (\"c\") REFERENCES \"c\" (\"id\")\n);\n",
        );
        assert_eq!(
            structure.objects,
            ["CREATE TABLE \"a\" (\n    \"id\" integer NOT NULL,\n    PRIMARY KEY (\"id\")\n)"]
        );
        assert_eq!(
            structure.foreign_keys,
            [
                "ALTER TABLE \"a\" ADD CONSTRAINT \"to_b\" FOREIGN KEY (\"b\") REFERENCES \"b\" (\"id\") ON DELETE CASCADE;",
                "ALTER TABLE \"a\" ADD CONSTRAINT \"to_c\" FOREIGN KEY (\"c\") REFERENCES \"c\" (\"id\");",
            ]
        );
    }

    #[test]
    fn a_table_behind_session_settings_is_kept() {
        let structure = dump(
            CopyEngine::SqlServer,
            "shop",
            "-- dump\nSET NOCOUNT ON;\nCREATE TABLE [dbo].[Countries] (\n    [Code] char(2) NOT NULL\n);\nGO\nCREATE TABLE [dbo].[B] ([a] int);\nGO\n",
        );
        assert_eq!(structure.objects.len(), 2, "{:?}", structure.objects);
        assert!(structure.objects[0].contains("[Countries]"));
        assert!(!structure.objects[0].contains("NOCOUNT"));
    }

    #[test]
    fn sql_server_puts_back_what_it_switched_off() {
        let schema = target(CopyEngine::SqlServer);
        let load = load(&schema);
        assert_eq!(
            texts(load.opening())[1..],
            [
                "ALTER TABLE [app].[nodes] NOCHECK CONSTRAINT [fk_parent]",
                "DISABLE TRIGGER [stamp] ON [app].[nodes]"
            ]
        );
        assert_eq!(
            texts(load.closing()),
            [
                "ALTER TABLE [app].[nodes] WITH CHECK CHECK CONSTRAINT [fk_parent]",
                "ENABLE TRIGGER [stamp] ON [app].[nodes]"
            ]
        );
        assert_eq!(
            load.before_table(load.tables[0])
                .map(|step| step.sql)
                .as_deref(),
            Some("SET IDENTITY_INSERT [app].[nodes] ON")
        );
    }

    #[test]
    fn postgres_checks_constraints_before_putting_them_back() {
        let schema = target(CopyEngine::Postgres);
        let closing = texts(load(&schema).closing());
        assert_eq!(
            closing[0],
            "SET CONSTRAINTS \"app\".\"fk_parent\" IMMEDIATE"
        );
        assert_eq!(closing[1], "SET CONSTRAINTS ALL IMMEDIATE");
        assert!(closing[2].ends_with("NOT DEFERRABLE"));
        assert!(closing[4].contains("pg_get_serial_sequence('\"app\".\"nodes\"', 'id')"));
    }

    #[test]
    fn inserts_are_split_by_rows_and_size() {
        let column = Column::new("v", "text", TypeClass::Text);
        let id = TableId::new("", "t");
        let small: Vec<Vec<CellValue>> = (0..450).map(|n| vec![CellValue::I64(n)]).collect();
        assert_eq!(
            inserts(CopyEngine::Sqlite, &id, &[&column], &small, None).len(),
            3
        );
        let big: Vec<Vec<CellValue>> = (0..3)
            .map(|_| vec![CellValue::String("x".repeat(700_000))])
            .collect();
        assert_eq!(
            inserts(CopyEngine::Sqlite, &id, &[&column], &big, None).len(),
            3
        );
        assert!(inserts(CopyEngine::Sqlite, &id, &[&column], &[], None).is_empty());
    }

    #[test]
    fn structure_is_sorted_for_loading() {
        let postgres = dump(
            CopyEngine::Postgres,
            "shop",
            "SET session_replication_role = replica;\nCREATE TABLE a (id int);\n-- Foreign Keys\nALTER TABLE a ADD CONSTRAINT f FOREIGN KEY (id) REFERENCES b (id);\nCREATE TABLE b (id int);\nCREATE TRIGGER t BEFORE INSERT ON a EXECUTE FUNCTION f();\n",
        );
        assert_eq!(postgres.objects.len(), 2, "{postgres:?}");
        assert_eq!(postgres.foreign_keys.len(), 1);
        assert_eq!(postgres.triggers.len(), 1);
        let server = dump(
            CopyEngine::SqlServer,
            "shop",
            "SET NOCOUNT ON;\nGO\nCREATE TABLE [a] ([id] int);\n\n-- Foreign Keys\nALTER TABLE [a] ADD CONSTRAINT [f] FOREIGN KEY ([id]) REFERENCES [b] ([id]);\nGO\nCREATE TABLE [b] ([id] int);\nGO\n",
        );
        assert_eq!(server.objects.len(), 2, "{server:?}");
        assert_eq!(server.foreign_keys.len(), 1);
    }

    #[test]
    fn a_script_only_appears_when_finished() {
        let folder = tempfile::tempdir().expect("folder");
        let path = folder.path().join("copy.sql");
        let mut script = Script::create(CopyEngine::SqlServer, &path).expect("create");
        script.guarded = true;
        script.statement("SELECT 1").expect("write");
        assert!(!path.exists());
        script.finish().expect("finish");
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(
            text.contains("IF @@TRANCOUNT = 0 SET NOEXEC ON;\nSELECT 1\nGO\n"),
            "{text}"
        );
        drop(Script::create(CopyEngine::MySql, &folder.path().join("no.sql")).expect("create"));
        assert_eq!(std::fs::read_dir(folder.path()).expect("list").count(), 1);
    }

    #[test]
    fn names_with_doubled_quotes_are_read_whole() {
        for (sql, schema, name) in [
            (
                "CREATE TABLE [odd.one].[my [x]] t] (id int)",
                Some("odd.one"),
                "my [x] t",
            ),
            (
                "CREATE TABLE \"odd.one\".\"my \"\"q\"\"\" (id int)",
                Some("odd.one"),
                "my \"q\"",
            ),
            ("CREATE TABLE `a``b` (id int)", None, "a`b"),
            ("CREATE TABLE 'it''s' (id int)", None, "it's"),
            ("CREATE TABLE plain (id int)", None, "plain"),
        ] {
            let made = Made::by(sql).expect(sql);
            assert_eq!(
                (made.schema.as_deref(), made.name.as_str()),
                (schema, name),
                "{sql}"
            );
            let structure = Structure {
                objects: vec![sql.to_string()],
                ..Structure::default()
            };
            assert!(
                structure.creates(&TableId::new(schema.unwrap_or(""), name)),
                "{sql}"
            );
            assert!(
                !structure.creates(&TableId::new(schema.unwrap_or(""), "other")),
                "{sql}"
            );
        }
    }

    #[test]
    fn a_plain_word_in_a_check_is_no_password() {
        let check = |check: &str| format!("ALTER TABLE t ADD CONSTRAINT c CHECK ({check})");
        for (sql, found) in [
            (
                check("[password_state]='active' OR [password_state]='locked_out'"),
                false,
            ),
            (check("password_state = 'hunter2'"), true),
            (check("[password]='SuperSecret'"), true),
            (
                "CREATE TABLE t (password_state text CHECK (password_state = 'active'))".into(),
                false,
            ),
            (
                "CREATE TABLE t (a int CHECK (a > 0), dsn text DEFAULT 'pwd=changeme')".into(),
                true,
            ),
            (
                "CREATE VIEW v AS SELECT 1 WHERE password = 'changeme'".into(),
                true,
            ),
        ] {
            assert_eq!(passwords(&sql, false).next().is_some(), found, "{sql}");
        }
        assert!(!is_screened("([password_state]='active')"));
        assert!(is_screened("([password_state]='hunter2')"));
    }

    #[test]
    fn a_part_is_reported_by_kind_table_and_name() {
        let dump = dump(
            CopyEngine::SqlServer,
            "shop",
            "CREATE VIEW [dbo].[cs] AS SELECT 1 AS a FROM msdb.dbo.sysjobs\nGO\n\
             CREATE TRIGGER [dbo].[tr] ON [dbo].[ord] AFTER INSERT AS EXEC msdb.dbo.sp_send_dbmail\nGO\n\
             -- again\nCREATE TRIGGER [dbo].[tr] ON [dbo].[ord] AFTER INSERT AS EXEC msdb.dbo.sp_send_dbmail\nGO\n",
        );
        let ord = TableId::new("dbo", "ord");
        assert_eq!((dump.left_out.len(), dump.left_out_parts.len()), (1, 1));
        assert!(dump.reports("TRIGGER", &ord, "TR"));
        assert!(!dump.reports("INDEX", &ord, "cs"));
        assert!(!dump.reports("INDEX", &ord, "tr"));
        assert!(!dump.reports("TRIGGER", &TableId::new("sales", "ord"), "tr"));
    }

    #[test]
    fn what_a_constraint_leaves_behind_goes_with_it() {
        let boundary = Boundary::new(CopyEngine::SqlServer, "shop", Vec::new());
        let mut structure = Structure {
            engine: Some(CopyEngine::SqlServer),
            ..Structure::default()
        };
        structure.leave_out(
            "CREATE FUNCTION [dbo].[f]() RETURNS int AS BEGIN RETURN 1 END",
            LeftOut::Elsewhere,
        );
        let row = |name: &str, check: &str, late: &str| {
            [
                "dbo",
                "t",
                name,
                &format!("ALTER TABLE [dbo].[t] ADD CONSTRAINT [{name}] CHECK {check}"),
                &format!("ALTER TABLE [dbo].[t] NOCHECK CONSTRAINT [{name}]"),
                "1",
                late,
                check,
            ]
            .map(|text| CellValue::String(text.into()))
            .to_vec()
        };
        structure.add_constraints(
            &boundary,
            &[
                row("a", "([dbo].[f]()=(1))", "0"),
                row("b", "([x]>(1))", "0"),
                row("c", "([dbo].[f]()=(1))", "1"),
            ],
        );
        structure.arrange();
        assert_eq!(structure.constraints.len(), 2, "{structure:?}");
        assert!(structure.constraints.iter().all(|sql| sql.contains("[b]")));
        assert!(structure.late_checks.is_empty());
        assert_eq!(structure.left_out_parts.len(), 2);
    }

    #[test]
    fn statements_are_read_for_the_part_they_make() {
        use CopyEngine::{MySql, Postgres, SqlServer, Sqlite};
        for (engine, sql, expected) in [
            (
                SqlServer,
                "ALTER TABLE [dbo].[t] WITH NOCHECK ADD CONSTRAINT [c] CHECK (1=1)",
                Some(("CHECK", "t", "c")),
            ),
            (
                SqlServer,
                "ALTER TABLE [dbo].[t] WITH CHECK ADD CONSTRAINT [c] FOREIGN KEY (a) REFERENCES [p] (a)",
                Some(("FOREIGN KEY", "t", "c")),
            ),
            (
                SqlServer,
                "ALTER TABLE [dbo].[t] NOCHECK CONSTRAINT [c]",
                Some((OFF, "t", "c")),
            ),
            (
                SqlServer,
                "CREATE UNIQUE NONCLUSTERED INDEX [i] ON [dbo].[t] ([a]) WHERE [a] > 1",
                Some(("INDEX", "t", "i")),
            ),
            (
                SqlServer,
                "CREATE TRIGGER [tr] ON DATABASE FOR DROP_TABLE AS SELECT 1",
                None,
            ),
            (
                SqlServer,
                "CREATE PROCEDURE p AS CREATE INDEX [i] ON [dbo].[t] ([a])",
                None,
            ),
            (
                Postgres,
                "CREATE TRIGGER tr AFTER INSERT OR UPDATE OF a, b ON app.t FOR EACH ROW EXECUTE FUNCTION f()",
                Some(("TRIGGER", "t", "tr")),
            ),
            (
                Postgres,
                "ALTER TABLE ONLY app.t ADD CONSTRAINT c EXCLUDE USING gist (r WITH &&)",
                Some(("EXCLUDE", "t", "c")),
            ),
            (
                Postgres,
                "ALTER TABLE app.p ATTACH PARTITION app.t DEFAULT",
                Some(("PARTITION", "t", "p")),
            ),
            (
                MySql,
                "CREATE TRIGGER `tr` BEFORE INSERT ON `t` FOR EACH ROW SET NEW.a = 'on `x`'",
                Some(("TRIGGER", "t", "tr")),
            ),
            (
                Sqlite,
                "CREATE INDEX IF NOT EXISTS i ON t (a)",
                Some(("INDEX", "t", "i")),
            ),
            (Sqlite, "CREATE VIEW v AS SELECT 1", None),
        ] {
            let found = Named::by(engine, sql);
            let found = found
                .as_ref()
                .map(|part| (part.kind, part.table.1.as_str(), part.name.as_str()));
            assert_eq!(found, expected, "{sql}");
        }
        let created = "CREATE TABLE `t` (\n  `a` int,\n  PRIMARY KEY (`a`),\n  KEY `k` (`b`)\n)";
        let written = Written::by(MySql, created).expect("table");
        let table = TableId::new("", "t");
        assert!(written.has("INDEX", &table, "k") && written.has("PRIMARY KEY", &table, "primary"));
        assert!(!written.has("INDEX", &table, "a") && written.has("COLUMN", &table, "a"));
    }

    #[test]
    fn mysql_code_is_read_under_its_own_mode() {
        let boundary = Boundary::new(CopyEngine::MySql, "shop", vec!["billing".into()]);
        let read = |mode: &str, sql: &str| {
            let mut structure = Structure {
                engine: Some(CopyEngine::MySql),
                ..Structure::default()
            };
            let (mode, sql) = (mode.to_string(), sql.to_string());
            structure.add_mysql_code(&boundary, vec![MySqlCode { mode, sql }]);
            structure
        };
        let ansi = "ANSI_QUOTES,PIPES_AS_CONCAT";
        for (mode, sql, expected) in [
            (
                ansi,
                r#"CREATE DEFINER="ro""ot"@"%" PROCEDURE "p"() SELECT "a" FROM "shop"."t""#,
                r#"CREATE PROCEDURE "p"() SELECT "a" FROM "t""#,
            ),
            (
                "",
                r#"CREATE DEFINER=`root`@`local host` FUNCTION `f`() RETURNS int RETURN "it\"s 'x" = shop.g()"#,
                r#"CREATE FUNCTION `f`() RETURNS int RETURN "it\"s 'x" = g()"#,
            ),
            (
                "NO_BACKSLASH_ESCAPES",
                r"CREATE PROCEDURE `p`() SELECT 'C:\', a FROM `shop`.`t` WHERE b = 'C:\'",
                r"CREATE PROCEDURE `p`() SELECT 'C:\', a FROM `t` WHERE b = 'C:\'",
            ),
            (
                "",
                "CREATE PROCEDURE `p`() SELECT 1 # it's\n FROM shop.t",
                "CREATE PROCEDURE `p`() SELECT 1 # it's\n FROM t",
            ),
        ] {
            let structure = read(mode, sql);
            assert_eq!(structure.objects, [expected], "{mode}");
            assert_eq!(
                structure.modes.get(expected).map(String::as_str),
                Some(mode)
            );
        }
        // Built at run time, it would still reach the source or another one.
        for sql in [
            r#"CREATE PROCEDURE "p"() BEGIN SET @s = 'DELETE FROM "shop"."t"'; PREPARE x FROM @s; END"#,
            r#"CREATE PROCEDURE "p"() DELETE FROM "billing"."t""#,
        ] {
            let structure = read(ansi, sql);
            assert_eq!(
                (structure.objects.len(), structure.left_out.len()),
                (0, 1),
                "{sql}"
            );
        }
        let sql = r#"CREATE DEFINER="root"@"%" TRIGGER "tr" BEFORE INSERT ON "t" FOR EACH ROW SET NEW."a" = 1"#;
        let structure = read(ansi, sql);
        assert_eq!(headline(&structure.triggers[0]), r#"TRIGGER "tr""#);
        let part = Named::by(CopyEngine::MySql, &structure.triggers[0]).expect("part");
        assert!(part.is("TRIGGER", &TableId::new("", "t"), "tr"));
    }

    #[test]
    fn only_harmless_parts_of_a_mode_are_dropped() {
        for (mode, kept) in [
            // The defaults of MariaDB and of MySQL 5.7.
            (
                "STRICT_TRANS_TABLES,ERROR_FOR_DIVISION_BY_ZERO,NO_AUTO_CREATE_USER,NO_ENGINE_SUBSTITUTION",
                "STRICT_TRANS_TABLES,ERROR_FOR_DIVISION_BY_ZERO,NO_ENGINE_SUBSTITUTION",
            ),
            (
                "ONLY_FULL_GROUP_BY,STRICT_TRANS_TABLES,NO_ZERO_IN_DATE,NO_ZERO_DATE,ERROR_FOR_DIVISION_BY_ZERO,NO_AUTO_CREATE_USER,NO_ENGINE_SUBSTITUTION",
                "ONLY_FULL_GROUP_BY,STRICT_TRANS_TABLES,NO_ZERO_IN_DATE,NO_ZERO_DATE,ERROR_FOR_DIVISION_BY_ZERO,NO_ENGINE_SUBSTITUTION",
            ),
            (
                "PIPES_AS_CONCAT,ANSI_QUOTES,IGNORE_SPACE,ORACLE,NO_KEY_OPTIONS,NO_TABLE_OPTIONS,NO_FIELD_OPTIONS,NO_AUTO_CREATE_USER,SIMULTANEOUS_ASSIGNMENT",
                "PIPES_AS_CONCAT,ANSI_QUOTES,IGNORE_SPACE,ORACLE,SIMULTANEOUS_ASSIGNMENT",
            ),
            (
                "PIPES_AS_CONCAT,MAXDB,NO_KEY_OPTIONS",
                "PIPES_AS_CONCAT,MAXDB",
            ),
            ("MYSQL40,HIGH_NOT_PRECEDENCE", "MYSQL40,HIGH_NOT_PRECEDENCE"),
            ("NO_AUTO_CREATE_USER", ""),
            ("", ""),
        ] {
            assert_eq!(kept_mode(mode), kept);
        }
    }

    #[tokio::test]
    async fn a_script_sets_the_mode_for_one_object_only() {
        let folder = tempfile::tempdir().expect("folder");
        let path = folder.path().join("copy.sql");
        let script = Script::create(CopyEngine::MySql, &path).expect("create");
        let mut output = Output::Script(script);
        let sql = "CREATE PROCEDURE `p`() SELECT 1".to_string();
        let modes = HashMap::from([(sql.clone(), String::new())]);
        let all = [sql, "CREATE TABLE `t` (`a` int)".to_string()];
        create_all(&mut output, &all, &modes).await.expect("write");
        let Output::Script(script) = output else {
            unreachable!()
        };
        script.finish().expect("finish");
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(
            text.contains("and the script stops here.\nSET @sqlly_sql_mode = @@SESSION.sql_mode;\nSET SESSION sql_mode = '';\nDELIMITER $$\nCREATE PROCEDURE `p`() SELECT 1\n$$\nDELIMITER ;\nSET SESSION sql_mode = @sqlly_sql_mode;\nCREATE TABLE `t` (`a` int);\n"),
            "{text}"
        );
    }
}
