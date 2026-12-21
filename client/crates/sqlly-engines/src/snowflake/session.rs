//! What `USE` leaves behind.
//!
//! Every SQL API request starts a new session, so a `USE` ends with the
//! request that ran it, and the reply does not say where the session ended
//! up. Once the server has accepted such a statement its effect is read from
//! the statement itself and sent as the context of the tab's next run. A name
//! that only the server can resolve (`USE ROLE IDENTIFIER($r)`) cannot be
//! carried, and the user is told.

use std::collections::HashMap;
use std::sync::OnceLock;

use sqlly_core::{ConnectionId, ConnectionProfile};
use sqlly_lang::seclex::ExecUnit;

use super::request::{Context, SecondaryRoles};

/// Tabs remembered before all of them are dropped, so closed tabs cannot
/// accumulate.
const MAX_SESSIONS: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextChange {
    /// A new database; its schema is the server's default until one is named.
    Database(String),
    Schema {
        database: Option<String>,
        schema: String,
    },
    Warehouse(String),
    Role(String),
    SecondaryRoles(SecondaryRoles),
    /// A context statement whose result cannot be read from its text.
    Unreadable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Part {
    Word(String),
    Quoted(String),
    Dot,
    Comma,
    Other,
}

impl Part {
    fn is(&self, word: &str) -> bool {
        matches!(self, Part::Word(w) if w == word)
    }

    /// The stored name: folded unless it was quoted.
    fn name(&self) -> Option<String> {
        match self {
            Part::Word(name) | Part::Quoted(name) => Some(name.clone()),
            Part::Dot | Part::Comma | Part::Other => None,
        }
    }
}

/// The first few words of a statement, skipping `--` / `//` line comments and
/// `/* ... */` block comments while respecting quoted strings and identifiers.
fn parts(text: &str) -> Vec<Part> {
    let mut out = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if out.len() >= 64 {
            break;
        }
        if c.is_whitespace() {
            continue;
        }
        if c == '-' && chars.peek() == Some(&'-') {
            chars.next();
            for next in chars.by_ref() {
                if next == '\n' {
                    break;
                }
            }
            continue;
        }
        if c == '/' && chars.peek() == Some(&'/') {
            chars.next();
            for next in chars.by_ref() {
                if next == '\n' {
                    break;
                }
            }
            continue;
        }
        if c == '/' && chars.peek() == Some(&'*') {
            chars.next();
            let mut depth = 1usize;
            while depth > 0 {
                let Some(next) = chars.next() else {
                    // Unterminated block comment makes the statement unreadable.
                    out.push(Part::Other);
                    return out;
                };
                if next == '/' && chars.peek() == Some(&'*') {
                    chars.next();
                    depth += 1;
                } else if next == '*' && chars.peek() == Some(&'/') {
                    chars.next();
                    depth -= 1;
                }
            }
            continue;
        }
        if c == '\'' {
            if skip_single_quoted(&mut chars) {
                out.push(Part::Other);
            } else {
                out.push(Part::Other);
                return out;
            }
            continue;
        }
        if c.is_alphabetic() || c == '_' {
            let mut word = String::from(c);
            while let Some(n) = chars.next_if(|n| n.is_alphanumeric() || matches!(n, '_' | '$')) {
                word.push(n);
            }
            out.push(Part::Word(word.to_uppercase()));
        } else if c == '"' {
            out.push(quoted(&mut chars).map_or(Part::Other, Part::Quoted));
        } else if c == '.' {
            out.push(Part::Dot);
        } else if c == ',' {
            out.push(Part::Comma);
        } else {
            out.push(Part::Other);
        }
    }
    out
}

/// Skip the rest of a single-quoted string literal (`''` and `\'` escapes).
fn skip_single_quoted(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> bool {
    loop {
        match chars.next() {
            None => return false,
            Some('\\') => {
                if chars.next().is_none() {
                    return false;
                }
            }
            Some('\'') if chars.next_if_eq(&'\'').is_some() => {}
            Some('\'') => return true,
            Some(_) => {}
        }
    }
}

/// The rest of a quoted name; `None` when it never closes.
fn quoted(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Option<String> {
    let mut name = String::new();
    loop {
        match chars.next()? {
            '"' if chars.next_if_eq(&'"').is_some() => name.push('"'),
            '"' => return Some(name),
            c => name.push(c),
        }
    }
}

/// The first word of a statement, upper-cased.
pub fn lead_word(text: &str) -> String {
    match parts(text).into_iter().next() {
        Some(Part::Word(word)) => word,
        _ => String::new(),
    }
}

/// Whether a statement's effect ends with the request that ran it.
pub fn is_session_only(text: &str) -> bool {
    let parts = parts(text);
    let word = |i: usize, w: &str| parts.get(i).is_some_and(|p| p.is(w));
    if ["SET", "UNSET", "BEGIN", "START", "COMMIT", "ROLLBACK"]
        .iter()
        .any(|w| word(0, w))
    {
        return true;
    }
    if word(0, "ALTER") && word(1, "SESSION") {
        return true;
    }
    word(0, "CREATE")
        && parts
            .iter()
            .take(6)
            .any(|p| p.is("TEMPORARY") || p.is("TEMP") || p.is("VOLATILE"))
}

/// How one statement moves the session, if it does.
pub fn context_change(text: &str) -> Option<ContextChange> {
    let parts = parts(text);
    match parts.as_slice() {
        [verb, rest @ ..] if verb.is("USE") => Some(use_change(rest)),
        [verb, rest @ ..] if verb.is("CREATE") => create_change(rest),
        _ => None,
    }
}

fn use_change(rest: &[Part]) -> ContextChange {
    let (kind, name) = match rest {
        [Part::Word(kind), name @ ..]
            if !name.is_empty()
                && name[0] != Part::Dot
                && matches!(
                    kind.as_str(),
                    "ROLE" | "WAREHOUSE" | "DATABASE" | "SCHEMA" | "SECONDARY"
                ) =>
        {
            (kind.as_str(), name)
        }
        name => ("", name),
    };
    let change = match (kind, name) {
        ("ROLE", [role]) => role.name().map(ContextChange::Role),
        ("WAREHOUSE", [warehouse]) => warehouse.name().map(ContextChange::Warehouse),
        ("DATABASE" | "", [database]) => database.name().map(ContextChange::Database),
        ("SCHEMA" | "", name) => schema_change(name),
        ("SECONDARY", [roles, rest @ ..]) if roles.is("ROLES") => secondary_roles_change(rest),
        _ => None,
    };
    change.unwrap_or(ContextChange::Unreadable)
}

fn secondary_roles_change(rest: &[Part]) -> Option<ContextChange> {
    match rest {
        [] => None,
        [mode] if mode.is("ALL") => Some(ContextChange::SecondaryRoles(SecondaryRoles::All)),
        [mode] if mode.is("NONE") => Some(ContextChange::SecondaryRoles(SecondaryRoles::None)),
        // `DEFAULT` resolves to the user's server-side DEFAULT_SECONDARY_ROLES property.
        [mode] if mode.is("DEFAULT") => None,
        list => {
            let mut names = Vec::new();
            for (index, part) in list.iter().enumerate() {
                if index % 2 == 0 {
                    // Reject unquoted reserved keywords inside a role list.
                    if part.is("ALL") || part.is("NONE") || part.is("DEFAULT") {
                        return None;
                    }
                    names.push(part.name()?);
                } else if *part != Part::Comma {
                    return None;
                }
            }
            // Reject trailing comma.
            if list.len() % 2 == 0 || names.is_empty() {
                return None;
            }
            Some(ContextChange::SecondaryRoles(SecondaryRoles::Named(names)))
        }
    }
}

fn schema_change(name: &[Part]) -> Option<ContextChange> {
    let (database, schema) = match name {
        [schema] => (None, schema),
        [database, Part::Dot, schema] => (Some(database.name()?), schema),
        _ => return None,
    };
    Some(ContextChange::Schema {
        database,
        schema: schema.name()?,
    })
}

/// `CREATE DATABASE` and `CREATE SCHEMA` also move the session into the new
/// object.
fn create_change(rest: &[Part]) -> Option<ContextChange> {
    let at = rest
        .iter()
        .take(4)
        .position(|p| !(p.is("OR") || p.is("REPLACE") || p.is("TRANSIENT")))?;
    let is_database = rest[at].is("DATABASE");
    if !is_database && !rest[at].is("SCHEMA") {
        return None;
    }
    let name = &rest[at + 1..];
    // Nothing says whether an object that already existed is entered.
    if let [a, b, c, ..] = name
        && a.is("IF")
        && b.is("NOT")
        && c.is("EXISTS")
    {
        return Some(ContextChange::Unreadable);
    }
    // `DATABASE ROLE` is another kind of object.
    if is_database && name.len() > 1 && name[0].is("ROLE") {
        return None;
    }
    let length = if matches!(name, [_, Part::Dot, _, ..]) {
        3
    } else {
        1
    };
    let name = name.get(..length)?;
    let change = match name {
        [database] if is_database => database.name().map(ContextChange::Database),
        _ if is_database => None,
        name => schema_change(name),
    };
    Some(change.unwrap_or(ContextChange::Unreadable))
}

impl Context {
    pub fn apply(&mut self, change: &ContextChange) {
        match change {
            ContextChange::Database(name) => {
                self.database = Some(name.clone());
                self.schema = None;
            }
            ContextChange::Schema { database, schema } => {
                if let Some(database) = database {
                    self.database = Some(database.clone());
                }
                self.schema = Some(schema.clone());
            }
            ContextChange::Warehouse(name) => self.warehouse = Some(name.clone()),
            ContextChange::Role(name) => self.role = Some(name.clone()),
            ContextChange::SecondaryRoles(roles) => self.secondary_roles = Some(roles.clone()),
            ContextChange::Unreadable => {}
        }
    }

    /// Apply every context statement of a finished run. Returns whether one
    /// of them could not be carried.
    pub fn apply_all(&mut self, units: &[ExecUnit]) -> bool {
        let mut unreadable = false;
        for change in units.iter().filter_map(|u| context_change(&u.text)) {
            unreadable |= change == ContextChange::Unreadable;
            self.apply(&change);
        }
        unreadable
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SessionKey {
    connection: ConnectionId,
    tab: String,
}

impl SessionKey {
    pub fn new(profile: &ConnectionProfile, tab: &str) -> Self {
        Self {
            connection: profile.id,
            tab: tab.to_string(),
        }
    }
}

struct Remembered {
    /// What the profile said when the tab moved away from it.
    origin: Context,
    context: Context,
}

type Store = parking_lot::Mutex<HashMap<SessionKey, Remembered>>;

fn store() -> &'static Store {
    static STORE: OnceLock<Store> = OnceLock::new();
    STORE.get_or_init(Store::default)
}

pub fn remember(key: &SessionKey, origin: Context, context: Context) {
    let mut store = store().lock();
    if store.len() >= MAX_SESSIONS && !store.contains_key(key) {
        store.clear();
    }
    let origin = store
        .remove(key)
        .filter(|r| r.origin.role == origin.role && r.origin.warehouse == origin.warehouse)
        .map_or(origin, |r| r.origin);
    store.insert(key.clone(), Remembered { origin, context });
}

/// `moved`, unless the user has since chosen something else.
fn carried(now: Option<String>, then: &Option<String>, moved: &Option<String>) -> Option<String> {
    if now == *then || now == *moved {
        moved.clone()
    } else {
        now
    }
}

/// Where the tab's next run starts: the remembered context, except for parts
/// the user has since chosen anew in the profile or the database picker.
pub fn recall(key: &SessionKey, profile: Context) -> Context {
    let store = store().lock();
    let Some(Remembered { origin, context }) = store.get(key) else {
        return profile;
    };
    // The picker follows a `USE DATABASE`, so either name means "unchanged".
    let same_database = profile.database == origin.database || profile.database == context.database;
    let (database, schema) = if same_database && profile.schema == origin.schema {
        (context.database.clone(), context.schema.clone())
    } else {
        (profile.database, profile.schema)
    };
    Context {
        database,
        schema,
        warehouse: carried(profile.warehouse, &origin.warehouse, &context.warehouse),
        role: carried(profile.role, &origin.role, &context.role),
        secondary_roles: context.secondary_roles.clone(),
        query_tag: profile.query_tag,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema(database: Option<&str>, name: &str) -> ContextChange {
        ContextChange::Schema {
            database: database.map(str::to_string),
            schema: name.to_string(),
        }
    }

    #[test]
    fn use_statements_are_read() {
        for (text, change) in [
            ("USE d", ContextChange::Database("D".into())),
            (
                "use database \"my Db\"",
                ContextChange::Database("my Db".into()),
            ),
            ("USE d.s", schema(Some("D"), "S")),
            ("USE SCHEMA s", schema(None, "S")),
            ("USE SCHEMA d.\"a\"\"b\"", schema(Some("D"), "a\"b")),
            ("USE ROLE analyst", ContextChange::Role("ANALYST".into())),
            ("USE WAREHOUSE wh", ContextChange::Warehouse("WH".into())),
            (
                "USE SECONDARY ROLES ALL",
                ContextChange::SecondaryRoles(SecondaryRoles::All),
            ),
            (
                "use secondary roles none",
                ContextChange::SecondaryRoles(SecondaryRoles::None),
            ),
            ("USE SECONDARY ROLES DEFAULT", ContextChange::Unreadable),
            (
                "USE SECONDARY ROLES analyst, data_eng",
                ContextChange::SecondaryRoles(SecondaryRoles::Named(vec![
                    "ANALYST".into(),
                    "DATA_ENG".into(),
                ])),
            ),
            (
                "use secondary roles \"My Role\", reader",
                ContextChange::SecondaryRoles(SecondaryRoles::Named(vec![
                    "My Role".into(),
                    "READER".into(),
                ])),
            ),
            ("USE SECONDARY ROLES analyst,", ContextChange::Unreadable),
            ("USE ROLE IDENTIFIER($r)", ContextChange::Unreadable),
            ("USE ROLE r -- note", ContextChange::Role("R".into())),
            (
                "-- switch role\nUSE /* inline */ ROLE analyst",
                ContextChange::Role("ANALYST".into()),
            ),
            (
                "/* outer /* nested */ comment */ USE WAREHOUSE wh",
                ContextChange::Warehouse("WH".into()),
            ),
            (
                "USE DATABASE \"my -- db\"",
                ContextChange::Database("my -- db".into()),
            ),
            ("USE", ContextChange::Unreadable),
            ("USE DATABASE \"open", ContextChange::Unreadable),
        ] {
            assert_eq!(context_change(text), Some(change), "{text}");
        }
        assert_eq!(context_change("SELECT 1"), None);
    }

    #[test]
    fn lead_word_skips_line_and_block_comments() {
        assert_eq!(lead_word("-- inspect\nSHOW TABLES"), "SHOW");
        assert_eq!(lead_word("/* header */ DESC TABLE t"), "DESC");
        assert_eq!(
            lead_word("// snowflake slash comment\n/* block */\nuse role analyst"),
            "USE"
        );
        assert_eq!(lead_word("-- only comment"), "");
    }

    #[test]
    fn creating_a_container_enters_it() {
        for (text, change) in [
            (
                "CREATE DATABASE d",
                Some(ContextChange::Database("D".into())),
            ),
            (
                "create or replace transient schema d.s comment = 'x'",
                Some(schema(Some("D"), "S")),
            ),
            (
                "CREATE SCHEMA IF NOT EXISTS s",
                Some(ContextChange::Unreadable),
            ),
            ("CREATE DATABASE ROLE r", None),
            ("CREATE TABLE t (a INT)", None),
        ] {
            assert_eq!(context_change(text), change, "{text}");
        }
    }

    #[test]
    fn settings_that_end_with_the_request_are_known() {
        for text in [
            "SET a = 1",
            "ALTER SESSION SET TIMEZONE = 'UTC'",
            "BEGIN",
            "CREATE OR REPLACE TEMPORARY TABLE t (a INT)",
        ] {
            assert!(is_session_only(text), "{text}");
        }
        for text in ["SELECT 1", "ALTER TABLE t ADD a INT", "USE ROLE r"] {
            assert!(!is_session_only(text), "{text}");
        }
    }

    fn context(database: &str, schema: Option<&str>, role: &str) -> Context {
        Context {
            database: Some(database.into()),
            schema: schema.map(str::to_string),
            warehouse: Some("WH".into()),
            role: Some(role.into()),
            secondary_roles: None,
            query_tag: None,
        }
    }

    fn key(tab: &str) -> SessionKey {
        SessionKey {
            connection: ConnectionId::new(),
            tab: tab.into(),
        }
    }

    #[test]
    fn a_tab_keeps_its_place_until_the_user_moves_it() {
        let key = key("a");
        let profile = context("D", None, "R");
        assert_eq!(recall(&key, profile.clone()), profile);

        let mut moved = profile.clone();
        moved.apply(&schema(Some("E"), "S"));
        moved.apply(&ContextChange::Role("ADMIN".into()));
        remember(&key, profile.clone(), moved.clone());
        assert_eq!(recall(&key, profile.clone()), moved);
        // The database picker followed the move.
        assert_eq!(recall(&key, context("E", None, "R")), moved);
        // The user then picked another database: its schema is not carried.
        assert_eq!(
            recall(&key, context("F", None, "R")),
            context("F", None, "ADMIN")
        );
        // A role chosen in the profile wins.
        assert_eq!(
            recall(&key, context("D", None, "OTHER")).role.as_deref(),
            Some("OTHER")
        );
    }

    #[test]
    fn tabs_do_not_share_a_place() {
        let first = key("a");
        let second = SessionKey {
            tab: "b".into(),
            ..first.clone()
        };
        let profile = context("D", None, "R");
        remember(&first, profile.clone(), context("E", None, "R"));
        assert_eq!(recall(&second, profile.clone()), profile);
    }

    #[test]
    fn a_new_database_forgets_the_old_schema() {
        let mut c = context("D", Some("S"), "R");
        c.apply(&ContextChange::Database("E".into()));
        assert_eq!(c, context("E", None, "R"));
    }

    #[test]
    fn secondary_roles_are_remembered_per_tab() {
        let key = key("sec");
        let profile = context("D", None, "R");
        let mut moved = profile.clone();
        moved.apply(&ContextChange::SecondaryRoles(SecondaryRoles::All));
        remember(&key, profile.clone(), moved.clone());
        assert_eq!(
            recall(&key, profile.clone()).secondary_roles,
            Some(SecondaryRoles::All)
        );
        moved.apply(&ContextChange::SecondaryRoles(SecondaryRoles::None));
        remember(&key, profile.clone(), moved);
        assert_eq!(
            recall(&key, profile).secondary_roles,
            Some(SecondaryRoles::None)
        );
    }
}
