//! ClickHouse tables that show the rows of other tables under their own name,
//! for the table lists ([`super::table_catalog`]): which tables those are, as
//! far as the server says it.

use std::collections::HashMap;

use regex::Regex;
use sqlly_core::CellValue;

/// Every table that the login can see. Its answer is read by [`Tables::read`].
pub(super) const LIST: &str = "SELECT database, name, engine, \
    if(engine IN ('Alias', 'Buffer', 'Dictionary', 'Distributed', 'Merge'), engine_full, '') \
    AS engine_full FROM system.tables";

/// Database and name.
pub(super) type Object = (String, String);

struct Table {
    database: String,
    name: String,
    engine: String,
    full: String,
}

/// A table that shows the rows of others.
pub(super) struct Window {
    pub own: Object,
    pub engine: String,
    /// `None`: it is not known which. The database is empty if only that is
    /// not known.
    pub reads: Option<Vec<Object>>,
}

pub(super) struct Tables {
    all: Vec<Table>,
    /// By the name in small letters.
    by_name: HashMap<String, Vec<usize>>,
}

impl Tables {
    /// `None` if the answer is not the one that was asked for.
    pub fn read(rows: Vec<Vec<CellValue>>) -> Option<Self> {
        let mut all = Vec::with_capacity(rows.len());
        let mut by_name: HashMap<String, Vec<usize>> = HashMap::new();
        for row in rows {
            let cells: Option<Vec<String>> = row
                .into_iter()
                .map(|cell| match cell {
                    CellValue::String(text) => Some(text),
                    _ => None,
                })
                .collect();
            let [database, name, engine, full] = <[String; 4]>::try_from(cells?).ok()?;
            let at = by_name.entry(name.to_lowercase()).or_default();
            at.push(all.len());
            all.push(Table {
                database,
                name,
                engine,
                full,
            });
        }
        Some(Self { all, by_name })
    }

    /// The tables called `name` that show others. In any database if it is not
    /// known in which one.
    pub fn windows(&self, database: Option<&str>, name: &str) -> Vec<Window> {
        let same = self.by_name.get(&name.to_lowercase());
        same.into_iter()
            .flatten()
            .map(|at| &self.all[*at])
            .filter(|own| database.is_none_or(|db| own.database.eq_ignore_ascii_case(db)))
            .filter(|own| {
                matches!(
                    own.engine.as_str(),
                    "Alias" | "Buffer" | "Dictionary" | "Distributed" | "Merge"
                )
            })
            .map(|own| Window {
                own: (own.database.clone(), own.name.clone()),
                engine: own.engine.clone(),
                reads: self.behind(own),
            })
            .collect()
    }

    fn behind(&self, own: &Table) -> Option<Vec<Object>> {
        let args = arguments(&own.full)?;
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let here = |database: String| {
            if database.is_empty() {
                own.database.clone()
            } else {
                database
            }
        };
        let one = match (own.engine.as_str(), args.as_slice()) {
            ("Alias", [table]) => {
                // `Alias(hr.salaries)` is kept as one text, which can also be
                // the name of a table with a dot in it. Every one that is
                // there counts, and all of them if none is to be seen.
                let table = plain(table)?;
                let dots = table.match_indices('.');
                let mut ways: Vec<Object> = dots
                    .map(|(at, _)| (table[..at].to_string(), table[at + 1..].to_string()))
                    .collect();
                ways.push((own.database.clone(), table));
                if ways.iter().any(|one| self.has(one)) {
                    ways.retain(|one| self.has(one));
                }
                return Some(ways);
            }
            ("Alias", [database, table]) => (here(plain(database)?), plain(table)?),
            ("Buffer", [database, table, ..]) => {
                let table = plain(table)?;
                if table.is_empty() {
                    // It keeps its rows for itself.
                    return Some(Vec::new());
                }
                (here(plain(database)?), table)
            }
            // Without a database it is the one of the other server.
            ("Distributed", [_, database, table, ..]) => (plain(database)?, plain(table)?),
            ("Merge", [databases, tables]) => {
                let tables = Regex::new(&plain(tables)?).ok()?;
                let pattern = databases
                    .strip_prefix("REGEXP(")
                    .and_then(|rest| rest.strip_suffix(')'));
                let pattern = match pattern {
                    Some(pattern) => Some(Regex::new(&plain(pattern)?).ok()?),
                    None => None,
                };
                let database = match pattern {
                    Some(_) => String::new(),
                    None => here(plain(databases)?),
                };
                let fits = |table: &&Table| {
                    let is_there = match &pattern {
                        Some(pattern) => pattern.is_match(&table.database),
                        None => table.database == database,
                    };
                    let is_own = table.database == own.database && table.name == own.name;
                    is_there && !is_own && tables.is_match(&table.name)
                };
                let found = self.all.iter().filter(fits);
                return Some(
                    found
                        .map(|table| (table.database.clone(), table.name.clone()))
                        .collect(),
                );
            }
            // What a dictionary is filled from can be anywhere.
            _ => return None,
        };
        Some(vec![one])
    }

    /// Whether this login sees it on this server.
    pub fn has(&self, (database, name): &Object) -> bool {
        let same = self.by_name.get(&name.to_lowercase());
        same.is_some_and(|same| same.iter().any(|at| self.all[*at].database == *database))
    }
}

/// The arguments of `Engine(a, 'b', f(c))`, as they are written.
fn arguments(full: &str) -> Option<Vec<String>> {
    let (_, rest) = full.split_once('(')?;
    let mut args = vec![String::new()];
    let mut depth = 1_usize;
    let mut quote = None;
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        let last = args.last_mut()?;
        match (quote, c) {
            (Some(_), '\\') => {
                last.push(c);
                last.push(chars.next()?);
                continue;
            }
            (Some(own), _) if c == own => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '`' | '"') => quote = Some(c),
            (None, '(') => depth += 1,
            (None, ')') => {
                depth -= 1;
                if depth == 0 {
                    return Some(args.iter().map(|arg| arg.trim().to_string()).collect());
                }
            }
            (None, ',') if depth == 1 => {
                args.push(String::new());
                continue;
            }
            (None, _) => {}
        }
        last.push(c);
    }
    None
}

/// The text of an argument that is one name or one text in quotes.
fn plain(arg: &str) -> Option<String> {
    let quote = arg.chars().next().filter(|c| matches!(c, '\'' | '`' | '"'));
    let Some(quote) = quote else {
        let is_name = |c: char| c.is_alphanumeric() || c == '_';
        return (!arg.is_empty() && arg.chars().all(is_name)).then(|| arg.to_string());
    };
    let inner = arg.strip_prefix(quote)?.strip_suffix(quote)?;
    let mut text = String::new();
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next()? {
                own @ ('\\' | '\'' | '`' | '"') => text.push(own),
                _ => return None,
            },
            // The end of one text and the start of another.
            _ if c == quote => return None,
            _ => text.push(c),
        }
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tables(rows: &[[&str; 4]]) -> Tables {
        let row = |own: &[&str; 4]| own.map(|cell| CellValue::String(cell.into())).to_vec();
        Tables::read(rows.iter().map(row).collect()).unwrap()
    }

    #[test]
    fn a_window_names_the_tables_behind_it() {
        for (engine, full, wanted) in [
            ("Alias", "Alias('salaries')", Some(vec!["app.salaries"])),
            (
                "Alias",
                "Alias(`hr`, `salaries`)",
                Some(vec!["hr.salaries"]),
            ),
            ("Alias", "Alias('hr.salaries')", Some(vec!["hr.salaries"])),
            ("Alias", "Alias('hr.sal.x')", Some(vec!["hr.sal.x"])),
            (
                "Alias",
                "Alias('hr.not_here')",
                Some(vec!["hr.not_here", "app.hr.not_here"]),
            ),
            (
                "Buffer",
                "Buffer('hr', 'salaries', 16, 10, 100, 1, 2, 3, 4)",
                Some(vec!["hr.salaries"]),
            ),
            (
                "Buffer",
                "Buffer('', 'salaries', 16)",
                Some(vec!["app.salaries"]),
            ),
            ("Buffer", "Buffer('', '', 16)", Some(vec![])),
            (
                "Distributed",
                "Distributed('c, (d', 'hr', 'salaries', cityHash64(a, b)) SETTINGS x = 1",
                Some(vec!["hr.salaries"]),
            ),
            (
                "Distributed",
                "Distributed('c', '', 'salaries')",
                Some(vec![".salaries"]),
            ),
            (
                "Distributed",
                "Distributed('c', 'hr', 'not_here')",
                Some(vec!["hr.not_here"]),
            ),
            ("Distributed", "Distributed('c', remote('h', 'a.b'))", None),
            (
                "Merge",
                "Merge('hr', '^sal')",
                Some(vec!["hr.salaries", "hr.sal.x"]),
            ),
            ("Merge", "Merge('hr', '^sal\\\\.')", Some(vec!["hr.sal.x"])),
            (
                "Merge",
                "Merge(REGEXP('^(hr|app)$'), '^salaries$')",
                Some(vec!["hr.salaries", "app.salaries"]),
            ),
            ("Merge", "Merge(currentDatabase(), 'x')", None),
            ("Merge", "Merge('hr', '(')", None),
            ("Dictionary", "Dictionary(`hr.pay`)", None),
            ("Dictionary", "", None),
        ] {
            let all = tables(&[
                ["app", "w", engine, full],
                ["hr", "salaries", "MergeTree", ""],
                ["hr", "sal.x", "MergeTree", ""],
                ["app", "salaries", "MergeTree", ""],
            ]);
            let own = all.windows(Some("app"), "W");
            assert_eq!(own.len(), 1, "{full}");
            let reads = own[0].reads.as_ref().map(|reads| {
                let text = |(database, name): &Object| format!("{database}.{name}");
                reads.iter().map(text).collect::<Vec<_>>()
            });
            let wanted = wanted.map(|own| own.iter().map(ToString::to_string).collect::<Vec<_>>());
            assert_eq!(reads, wanted, "{full}");
            assert!(all.windows(None, "salaries").is_empty());
            assert!(all.windows(Some("hr"), "w").is_empty());
            assert_eq!(all.windows(None, "w").len(), 1);
        }
        assert!(Tables::read(vec![vec![CellValue::I64(1)]]).is_none());
    }
}
