//! The tables and columns the schema-aware rules look names up in, from a
//! connected database or from schema scripts in the repository.

use std::collections::{HashMap, HashSet};

use sqlly_lang::sqlformat::{SqlDialect, lex_dialect_for};
use sqlly_lang::sqllex::TokenKind;
use sqlly_lang::sqlmodel::{ModelSnapshot, ObjectBody, ObjectKind, ObjectRef};
use sqlly_lang::sqlparse::{StatementNode, parse};

use super::rules::created;
use super::script::Script;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Table {
    /// Lower case; empty when it is not known.
    namespace: String,
    /// Empty when the columns are not known.
    pub columns: Vec<String>,
}

impl Table {
    pub fn has(&self, column: &str) -> bool {
        self.columns
            .iter()
            .any(|c| c.to_lowercase() == column.to_lowercase())
    }
}

/// Names compare without regard to case, on every database: a rule that
/// misses a wrong case is better than one that flags a right name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LintSchema {
    tables: HashMap<String, Vec<Table>>,
    /// Every schema a table is in, lower case.
    namespaces: HashSet<String>,
    /// The list is not the whole schema, so a missing name proves nothing.
    partial: bool,
}

/// What looking a table up came to.
pub(super) enum Found<'s> {
    Table(&'s Table),
    Missing,
    /// Several schemas have one, or the schema is not fully known.
    Unsure,
}

impl LintSchema {
    /// `None` when the snapshot holds no table at all: a failed or empty
    /// read must not turn every table into an error.
    pub fn from_snapshot(snapshot: &ModelSnapshot) -> Option<Self> {
        let mut out = Self {
            partial: !snapshot.incomplete.is_empty(),
            ..Self::default()
        };
        for entry in snapshot.objects() {
            let columns = match &entry.body {
                ObjectBody::Table(body) => &body.columns,
                ObjectBody::View(body) => &body.columns,
                _ if matches!(
                    entry.kind,
                    ObjectKind::Table
                        | ObjectKind::View
                        | ObjectKind::MaterializedView
                        | ObjectKind::Synonym
                ) =>
                {
                    out.add(&entry.reference, Vec::new());
                    continue;
                }
                _ => continue,
            };
            let names = columns
                .iter()
                .map(|c| c.name.spelling().to_string())
                .collect();
            out.add(&entry.reference, names);
        }
        (!out.tables.is_empty()).then_some(out)
    }

    /// Adds the tables and views a schema script creates. Returns how many.
    pub fn add_script(&mut self, text: &str, dialect: SqlDialect) -> usize {
        let mut count = 0;
        for statement in parse(text, lex_dialect_for(text, dialect)).statements {
            match statement {
                StatementNode::CreateTable(table) => {
                    let written = text.get(table.span.start..table.span.end).unwrap_or("");
                    let more = borrows_columns(&Script::read(written, dialect));
                    let names = table
                        .body
                        .columns
                        .iter()
                        .filter(|_| !more)
                        .map(|c| c.name.spelling().to_string())
                        .collect();
                    self.add(&table.reference, names);
                }
                StatementNode::CreateView(view) => self.add(&view.reference, Vec::new()),
                _ => continue,
            }
            count += 1;
        }
        count + self.add_from_words(&Script::read(text, dialect))
    }

    /// What the parser leaves out: tables of a kind it does not model
    /// (`CREATE TRANSIENT TABLE`), whose columns stay unknown, and changes to
    /// a table's columns after it was made. Returns how many tables it added.
    fn add_from_words(&mut self, s: &Script<'_>) -> usize {
        let mut count = 0;
        for i in 0..s.len() {
            if let Some((_, at)) = created(s, i) {
                let name = s.name(at).to_lowercase();
                if !self.tables.contains_key(&name) {
                    self.add_named(name, namespace_before(s, at), Vec::new());
                    count += 1;
                }
            }
            if !(s.is(i, "ALTER") && s.is(i + 1, "TABLE")) {
                continue;
            }
            let mut at = i + 2;
            if s.is(at, "IF") {
                at += 2;
            }
            if s.is(at, "ONLY") {
                at += 1;
            }
            while s.kind(at + 1) == Some(TokenKind::Dot) {
                at += 2;
            }
            let mut k = at + 1;
            while k < s.len()
                && s.kind(k) != Some(TokenKind::Semicolon)
                && !s.is_any(k, &["GO", "ALTER", "CREATE"])
            {
                let adds = s.is(k, "ADD") && {
                    let first = if s.kind(k + 1) == Some(TokenKind::LParen) {
                        k + 2
                    } else {
                        k + 1
                    };
                    !s.is_any(
                        first,
                        &[
                            "CONSTRAINT",
                            "PRIMARY",
                            "FOREIGN",
                            "UNIQUE",
                            "CHECK",
                            "DEFAULT",
                            "INDEX",
                            "KEY",
                            "PARTITION",
                        ],
                    )
                };
                if adds || s.is_any(k, &["RENAME", "CHANGE"]) {
                    let namespace = namespace_before(s, at);
                    if s.is(k, "RENAME") && s.is(k + 1, "TO") && k + 2 < s.len() {
                        let to = s.name(k + 2).to_lowercase();
                        self.add_named(to, namespace.clone(), Vec::new());
                    }
                    self.add_named(s.name(at).to_lowercase(), namespace, Vec::new());
                }
                k = s.next(k);
            }
        }
        count
    }

    fn add(&mut self, reference: &ObjectRef, columns: Vec<String>) {
        let namespace = reference
            .namespace
            .as_ref()
            .map_or_else(String::new, |n| n.spelling().to_lowercase());
        self.add_named(reference.name.spelling().to_lowercase(), namespace, columns);
    }

    /// `name` and `namespace` in lower case.
    fn add_named(&mut self, name: String, namespace: String, columns: Vec<String>) {
        self.namespaces.insert(namespace.clone());
        let tables = self.tables.entry(name).or_default();
        match tables.iter_mut().find(|t| t.namespace == namespace) {
            // Written twice (a table and a later version of it): the columns
            // cannot be told apart, so stop checking them.
            Some(known) if known.columns != columns => known.columns.clear(),
            Some(_) => {}
            None => tables.push(Table { namespace, columns }),
        }
    }

    /// Records that a part of the schema could not be read.
    pub fn mark_partial(&mut self) {
        self.partial = true;
    }

    pub fn is_empty(&self) -> bool {
        self.tables.is_empty()
    }

    /// Looks `parts` (`table` or `schema.table`) up.
    pub(super) fn find(&self, parts: &[String]) -> Found<'_> {
        let (Some(name), true) = (parts.last(), parts.len() <= 2) else {
            return Found::Unsure;
        };
        let tables = self
            .tables
            .get(&name.to_lowercase())
            .map_or(&[][..], Vec::as_slice);
        let wanted = match parts {
            [namespace, _] => Some(namespace.to_lowercase()),
            _ => None,
        };
        let mut fitting = tables.iter().filter(|t| {
            wanted
                .as_ref()
                .is_none_or(|w| t.namespace.is_empty() || t.namespace == *w)
        });
        match (fitting.next(), fitting.next()) {
            (Some(table), None) => Found::Table(table),
            (Some(_), Some(_)) => Found::Unsure,
            (None, _) if self.partial => Found::Unsure,
            // Another database's table, or one no script was given for.
            (None, _)
                if wanted
                    .as_ref()
                    .is_some_and(|w| !self.namespaces.contains(w)) =>
            {
                Found::Unsure
            }
            (None, _) => Found::Missing,
        }
    }
}

/// Whether a CREATE TABLE takes columns from another table: `INHERITS (…)`,
/// or `LIKE other` as an entry of its list. `CHECK (code LIKE 'a%')` has a
/// value before the word.
fn borrows_columns(s: &Script<'_>) -> bool {
    (0..s.len()).any(|i| {
        s.is(i, "INHERITS")
            || (s.is(i, "LIKE")
                && i > 0
                && matches!(s.kind(i - 1), Some(TokenKind::LParen | TokenKind::Comma)))
    })
}

/// The schema written before the name at `at`, in lower case.
fn namespace_before(s: &Script<'_>, at: usize) -> String {
    if at >= 2 && s.kind(at - 1) == Some(TokenKind::Dot) {
        s.name(at - 2).to_lowercase()
    } else {
        String::new()
    }
}
