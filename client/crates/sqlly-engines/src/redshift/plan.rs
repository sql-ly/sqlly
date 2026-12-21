//! What a text means to the driver before any of it is sent: whether it is
//! SQLly's own catalog read, which statements only change the session, and
//! where a statement sits in the text the user typed.

use sqlly_intel::metadata::redshift_dialect::{CATALOG_MARKER, IF_EMPTY, IF_FAILED};

/// When a statement of a catalog text runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Always,
    /// Only after the statement before it failed on the server.
    IfFailed,
    /// Only after the statement before it returned no row.
    IfEmpty,
}

/// Whether `sql` claims to be one of SQLly's catalog reads. A user can type
/// the marker too, so the caller still checks that the text is a pure read.
pub fn is_catalog(sql: &str) -> bool {
    after_verb(sql).is_some_and(|rest| rest.starts_with(CATALOG_MARKER))
}

pub fn role(statement: &str) -> Role {
    match after_verb(statement) {
        Some(rest) if rest.starts_with(IF_FAILED) => Role::IfFailed,
        Some(rest) if rest.starts_with(IF_EMPTY) => Role::IfEmpty,
        _ => Role::Always,
    }
}

fn after_verb(sql: &str) -> Option<&str> {
    let trimmed = sql.trim_start();
    trimmed
        .strip_prefix("SELECT ")
        .or_else(|| trimmed.strip_prefix("SHOW "))
}

/// The first word of a statement, uppercased. Units arrive without leading
/// whitespace and comments.
fn first_word(statement: &str) -> String {
    statement
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect::<String>()
        .to_ascii_uppercase()
}

/// Statements that run no query worth measuring. Asking the monitoring views
/// about them would cost more than they did.
pub fn only_changes_session(statement: &str) -> bool {
    matches!(
        first_word(statement).as_str(),
        "ABORT"
            | "BEGIN"
            | "CANCEL"
            | "CLOSE"
            | "COMMIT"
            | "DEALLOCATE"
            | "DECLARE"
            | "END"
            | "EXPLAIN"
            | "PREPARE"
            | "RESET"
            | "ROLLBACK"
            | "SET"
            | "SHOW"
            | "START"
            | "USE"
    )
}

/// The database a `USE` statement selects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UseTarget {
    Database(String),
    /// `RESET USE`: back to the database the session signed in to.
    Reset,
}

pub fn use_target(statement: &str) -> Option<UseTarget> {
    let statement = statement.trim().trim_end_matches(';').trim_end();
    let mut words = statement.split_whitespace();
    let first = words.next()?;
    if first.eq_ignore_ascii_case("reset") {
        let only_use = words.next()?.eq_ignore_ascii_case("use") && words.next().is_none();
        return only_use.then_some(UseTarget::Reset);
    }
    if !first.eq_ignore_ascii_case("use") {
        return None;
    }
    let name = statement[first.len()..].trim();
    if let Some(inner) = name.strip_prefix('"') {
        let inner = inner.strip_suffix('"')?;
        return Some(UseTarget::Database(inner.replace("\"\"", "\"")));
    }
    let plain = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '$'));
    // The server folds an unquoted name to lower case.
    plain.then(|| UseTarget::Database(name.to_lowercase()))
}

/// Where one sent statement came from in the user's text. The connection
/// policy may have put a wrapper around that text.
#[derive(Debug, Clone, Copy)]
pub struct Origin<'a> {
    /// The text as typed.
    pub source: &'a str,
    /// The text after the connection policy.
    pub policed: &'a str,
    /// Byte offset of the statement in `policed`.
    pub start: usize,
    pub statement: &'a str,
}

impl Origin<'_> {
    /// A server position (1-based, in characters of the statement) as a
    /// 1-based character position in the user's text. `None` when it points
    /// at something SQLly added.
    pub fn source_position(&self, position: u32) -> Option<usize> {
        let characters = usize::try_from(position).ok()?.checked_sub(1)?;
        let in_statement = self
            .statement
            .char_indices()
            .map(|(at, _)| at)
            .chain([self.statement.len()])
            .nth(characters)?;
        let body = self.source.trim();
        let body_in_policed = self.policed.find(body)?;
        let lead = self.source.len() - self.source.trim_start().len();
        let at = (self.start + in_statement).checked_sub(body_in_policed)? + lead;
        let before = self.source.get(..at)?;
        Some(before.chars().count() + 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_are_read_from_the_markers() {
        let text = format!("SELECT {CATALOG_MARKER} 1");
        assert!(is_catalog(&text));
        assert_eq!(role(&text), Role::Always);
        assert_eq!(role(&format!("SELECT {IF_FAILED} 1")), Role::IfFailed);
        assert_eq!(role(&format!("SELECT {IF_EMPTY} 1")), Role::IfEmpty);
        assert!(!is_catalog("select 1"));
        assert!(!is_catalog(&format!("select '{CATALOG_MARKER}'")));
    }

    #[test]
    fn use_names_the_database() {
        let db = |name: &str| Some(UseTarget::Database(name.to_string()));
        assert_eq!(use_target("USE Dev;"), db("dev"));
        assert_eq!(use_target("use \"My \"\"Db\""), db("My \"Db"));
        assert_eq!(use_target("reset use"), Some(UseTarget::Reset));
        assert_eq!(use_target("reset all"), None);
        assert_eq!(use_target("used"), None);
        assert_eq!(use_target("use a b"), None);
    }

    #[test]
    fn session_statements_are_not_measured() {
        assert!(only_changes_session("set x to 1"));
        assert!(only_changes_session("SHOW TABLES"));
        assert!(!only_changes_session("select 1"));
        assert!(!only_changes_session("setting_table"));
    }

    #[test]
    fn positions_point_into_the_typed_text() {
        let source = "  select 'é';\nselect x";
        let policed = format!("BEGIN;\n{};\nROLLBACK;", source.trim());
        let statement = "select x";
        let origin = Origin {
            source,
            policed: &policed,
            start: policed.find(statement).unwrap(),
            statement,
        };
        let position = origin.source_position(8).unwrap();
        assert_eq!(source.chars().nth(position - 1), Some('x'));
        // One past the end is where the server puts "at end of input".
        assert_eq!(origin.source_position(9), Some(source.chars().count() + 1));
        assert_eq!(origin.source_position(0), None);
        assert_eq!(origin.source_position(50), None);

        let wrapper = Origin {
            statement: "BEGIN",
            start: 0,
            ..origin
        };
        assert_eq!(wrapper.source_position(1), None);
    }
}
