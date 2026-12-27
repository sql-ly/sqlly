//! Which `;` ends a statement, for the two routine bodies whose own
//! statements end in `;` with nothing around them to hide it: a SQLite
//! `CREATE TRIGGER … BEGIN …; END` and a PostgreSQL `CREATE FUNCTION …
//! BEGIN ATOMIC …; END`. Shared by the editor's splitter and the streaming
//! one, so both cut a script in the same places.
//!
//! The rules are the engines' own clients': `sqlite3` ends a trigger at `;
//! END ;`, `psql` counts `CASE` and `END` inside a `BEGIN ATOMIC` body.

use crate::sqlmodel::Dialect;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Head {
    /// No significant token yet.
    Start,
    /// `CREATE`, with any `OR REPLACE` / `TEMP` read so far.
    Create,
    SqliteTrigger,
    PgRoutine,
    /// `CREATE RULE`: its actions may be a parenthesized list.
    PgRule,
    /// Every `;` ends it.
    Plain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Prev {
    Semicolon,
    /// `END` right after a `;`.
    ClosingEnd,
    Begin,
    /// `.` or `AS`: the next word is a name, even if it reads `end`.
    NameFollows,
    Other,
}

/// Fed one statement's significant tokens in order; strings, quoted names
/// and comments never reach it as words.
#[derive(Debug, Clone)]
pub(crate) struct BodyTracker {
    dialect: Dialect,
    head: Head,
    prev: Prev,
    /// Open `BEGIN ATOMIC` / `CASE` in a PostgreSQL body, or open
    /// parentheses in a rule.
    depth: u32,
}

impl BodyTracker {
    pub fn new(dialect: Dialect) -> Self {
        Self {
            dialect,
            head: Head::Start,
            prev: Prev::Other,
            depth: 0,
        }
    }

    /// Whether this dialect has bodies to track at all.
    pub fn applies(dialect: Dialect) -> bool {
        matches!(dialect, Dialect::Sqlite | Dialect::Postgres)
    }

    /// The next statement starts.
    pub fn reset(&mut self) {
        *self = Self::new(self.dialect);
    }

    /// An unquoted word.
    pub fn word(&mut self, word: &str) {
        let is = |w: &str| word.eq_ignore_ascii_case(w);
        let sqlite = self.dialect == Dialect::Sqlite;
        match self.head {
            Head::Plain => return,
            Head::Start => {
                self.head = if is("create") && Self::applies(self.dialect) {
                    Head::Create
                } else {
                    Head::Plain
                };
            }
            Head::Create => {
                self.head = if sqlite && (is("temp") || is("temporary")) {
                    Head::Create
                } else if sqlite && is("trigger") {
                    Head::SqliteTrigger
                } else if !sqlite && (is("or") || is("replace")) {
                    Head::Create
                } else if !sqlite && (is("function") || is("procedure")) {
                    Head::PgRoutine
                } else if !sqlite && is("rule") {
                    Head::PgRule
                } else {
                    Head::Plain
                };
            }
            Head::PgRoutine if self.depth == 0 => {
                if self.prev == Prev::Begin && is("atomic") {
                    self.depth = 1;
                }
            }
            Head::PgRoutine if self.prev != Prev::NameFollows => {
                if is("case") {
                    self.depth += 1;
                } else if is("end") {
                    self.depth -= 1;
                }
            }
            Head::PgRoutine | Head::PgRule | Head::SqliteTrigger => {}
        }
        self.prev = if is("end") && self.prev == Prev::Semicolon {
            Prev::ClosingEnd
        } else if is("begin") {
            Prev::Begin
        } else if is("as") {
            Prev::NameFollows
        } else {
            Prev::Other
        };
    }

    /// Any other significant token but `;`: punctuation, a string, a quoted
    /// name (one character of it is enough).
    pub fn other(&mut self, ch: char) {
        match self.head {
            Head::Start | Head::Create => self.head = Head::Plain,
            Head::PgRule if ch == '(' => self.depth += 1,
            Head::PgRule if ch == ')' => self.depth = self.depth.saturating_sub(1),
            _ => {}
        }
        self.prev = if ch == '.' {
            Prev::NameFollows
        } else {
            Prev::Other
        };
    }

    /// A `;`. `true` when it ends the statement.
    pub fn semicolon(&mut self) -> bool {
        let ends = self.unfinished().is_none();
        self.prev = Prev::Semicolon;
        ends
    }

    /// What the statement read so far still needs, if its body is open.
    pub fn unfinished(&self) -> Option<&'static str> {
        match self.head {
            Head::SqliteTrigger if self.prev != Prev::ClosingEnd => {
                Some("unfinished CREATE TRIGGER: its body has no closing END")
            }
            Head::PgRoutine if self.depth > 0 => {
                Some("unfinished BEGIN ATOMIC body: it has no closing END")
            }
            Head::PgRule if self.depth > 0 => {
                Some("unfinished CREATE RULE: a parenthesis is never closed")
            }
            _ => None,
        }
    }
}
