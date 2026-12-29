//! What a MySQL or MariaDB login may certainly see of its database.
//!
//! These servers list only what a login has a right to: tables, triggers and
//! routines without one are left out, and nothing says so. Rights through a
//! role do not show here and count as unknown.

use std::collections::BTreeSet;

use sqlly_core::{CellValue, StudioResult};

use super::schema::{number, text};
use super::session::Session;
use crate::datacompare::proof::catalog::{
    MYSQL_GRANTEE, MYSQL_GRANTS, MYSQL_REVOKES, MYSQL_VERSION,
};

const EVERY: &str = "ALL PRIVILEGES";

#[derive(Debug, Default)]
pub(super) struct Rights {
    pub database: String,
    /// The server does not tell upper from lower case in names.
    pub folds: bool,
    /// `_` and `%` in the database of a right stand for other characters.
    patterns: bool,
    server: BTreeSet<String>,
    databases: Vec<(String, BTreeSet<String>)>,
    /// May read `mysql.proc`, which MySQL 8 no longer uses.
    routine_table: bool,
    version: String,
    /// Rights to this database that a right to all may lack.
    taken_back: BTreeSet<String>,
}

impl Rights {
    #[cfg(test)]
    pub fn none(database: &str, folds: bool) -> Self {
        Self {
            database: database.into(),
            folds,
            ..Self::default()
        }
    }

    pub async fn load(session: &mut Session) -> StudioResult<Self> {
        let settings = session
            .query("SELECT DATABASE(), @@lower_case_table_names")
            .await?;
        let settings = settings.first().map(Vec::as_slice).unwrap_or_default();
        let mut rights = Self {
            database: text(settings.first()),
            folds: number(settings.get(1)) != Some(0),
            ..Self::default()
        };
        let version = session.query(MYSQL_VERSION).await?;
        rights.version = text(version.first().and_then(|row| row.first()));
        rights.patterns = match session.query(MYSQL_REVOKES).await {
            Ok(rows) => rows.first().and_then(|row| number(row.first())) == Some(0),
            Err(_) => rights.before_mysql_8(),
        };
        let own = |view: &str, columns: &str| {
            format!(
                "SELECT {columns} FROM information_schema.{view} p WHERE CAST(p.GRANTEE AS BINARY) = CAST({MYSQL_GRANTEE} AS BINARY)"
            )
        };
        let one = |row: &Vec<CellValue>, at: usize| text(row.get(at)).to_uppercase();
        for row in session
            .query(&own("USER_PRIVILEGES", "p.PRIVILEGE_TYPE"))
            .await?
        {
            rights.server.insert(one(&row, 0));
        }
        for row in session
            .query(&own(
                "SCHEMA_PRIVILEGES",
                "p.PRIVILEGE_TYPE, p.TABLE_SCHEMA",
            ))
            .await?
        {
            rights.add(&text(row.get(1)), one(&row, 0));
        }
        let table = own("TABLE_PRIVILEGES", "COUNT(*)")
            + " AND p.TABLE_SCHEMA = 'mysql' AND p.TABLE_NAME = 'proc' AND p.PRIVILEGE_TYPE = 'SELECT'";
        rights.routine_table = session.count(&table).await? > 0;
        rights.taken_back = match session.query(MYSQL_GRANTS).await {
            Ok(rows) => rows
                .iter()
                .flat_map(|row| rights.takes_back(&text(row.first())))
                .collect(),
            Err(_) if rights.patterns => BTreeSet::new(),
            Err(_) => [EVERY.to_string()].into(),
        };
        Ok(rights)
    }

    fn add(&mut self, database: &str, right: String) {
        match self.databases.iter_mut().find(|(name, _)| name == database) {
            Some((_, held)) => {
                held.insert(right);
            }
            None => self.databases.push((database.to_string(), [right].into())),
        }
    }

    pub fn all_tables(&self) -> bool {
        self.whole(&["SELECT"])
    }

    /// Newer MariaDB versions list triggers for fewer rights. The definition
    /// still takes this one.
    pub fn all_triggers(&self) -> bool {
        self.whole(&["TRIGGER"])
    }

    pub fn all_routines(&self) -> bool {
        let read = self.has(&self.server, &["SELECT"]);
        read || self.routine_table && self.before_mysql_8()
            || self.whole(&["SHOW_ROUTINE", "EXECUTE", "ALTER ROUTINE", "CREATE ROUTINE"])
    }

    /// Whether the login has one of these rights to everything in its database.
    fn whole(&self, any: &[&str]) -> bool {
        if self.has(&self.server, any) {
            return true;
        }
        // Of several rights that fit, the server uses one and not their sum.
        // Which one differs between servers, so each of them has to do.
        let mut fitting = self
            .databases
            .iter()
            .filter(|(name, _)| self.fits(name))
            .peekable();
        fitting.peek().is_some() && fitting.all(|(_, held)| self.has(held, any))
    }

    fn has(&self, held: &BTreeSet<String>, any: &[&str]) -> bool {
        !self.taken_back.contains(EVERY)
            && any
                .iter()
                .any(|right| held.contains(*right) && !self.taken_back.contains(*right))
    }

    /// MariaDB, or MySQL up to 5.7.
    fn before_mysql_8(&self) -> bool {
        self.version.contains("MariaDB") || self.version.starts_with("5.")
    }

    fn fits(&self, name: &str) -> bool {
        let own: Vec<char> = self.fold(&self.database).chars().collect();
        if self.patterns {
            let name: Vec<char> = self.fold(name).chars().collect();
            return could_match(&name, &own);
        }
        // A name may still be written with the escapes.
        let name = name.replace("\\_", "_").replace("\\%", "%");
        self.same(&name, &self.database)
    }

    fn fold(&self, name: &str) -> String {
        if self.folds {
            name.to_lowercase()
        } else {
            name.to_string()
        }
    }

    pub fn same(&self, one: &str, other: &str) -> bool {
        self.fold(one) == self.fold(other)
    }

    /// The rights to this database that a line of `SHOW GRANTS` takes out of a
    /// right to every database. One that cannot be read may take them all.
    fn takes_back(&self, line: &str) -> Vec<String> {
        let Some(line) = line.strip_prefix("REVOKE") else {
            return Vec::new();
        };
        let Some((list, rest)) = line.split_once(" ON ") else {
            return vec![EVERY.to_string()];
        };
        let database = Some(rest).and_then(|rest| {
            // In quotes, which are doubled inside the name.
            let quote = rest.chars().next().filter(|c| matches!(c, '`' | '"'))?;
            let mut name = String::new();
            let mut rest = rest[1..].chars();
            loop {
                match rest.next()? {
                    c if c == quote => match rest.next()? {
                        '.' => return Some(name),
                        c if c == quote => name.push(quote),
                        _ => return None,
                    },
                    c => name.push(c),
                }
            }
        });
        let here = database.is_none_or(|name| {
            let name: Vec<char> = self.fold(&name).chars().collect();
            let own: Vec<char> = self.fold(&self.database).chars().collect();
            name == own || could_match(&name, &own)
        });
        if !here {
            return Vec::new();
        }
        list.split(',')
            .map(|right| right.trim().to_uppercase())
            .collect()
    }
}

/// Whether `pattern` with the wildcards of `LIKE` fits `name`.
fn could_match(pattern: &[char], name: &[char]) -> bool {
    match pattern {
        [] => name.is_empty(),
        ['%', rest @ ..] => (0..=name.len()).any(|at| could_match(rest, &name[at..])),
        ['\\', next, rest @ ..] => name.first() == Some(next) && could_match(rest, &name[1..]),
        ['_', rest @ ..] => !name.is_empty() && could_match(rest, &name[1..]),
        [next, rest @ ..] => name.first() == Some(next) && could_match(rest, &name[1..]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rights(server: &[&str], databases: &[(&str, &[&str])]) -> Rights {
        let mut rights = Rights {
            database: "my_dev".into(),
            patterns: true,
            server: server.iter().map(ToString::to_string).collect(),
            ..Rights::default()
        };
        for (database, held) in databases {
            for right in *held {
                rights.add(database, right.to_string());
            }
        }
        rights
    }

    #[test]
    fn only_a_right_to_the_whole_database_shows_everything() {
        let seen = |rights: &Rights| {
            [
                rights.all_tables(),
                rights.all_triggers(),
                rights.all_routines(),
            ]
        };
        assert_eq!(seen(&rights(&["USAGE"], &[])), [false; 3]);
        let reader = rights(&["USAGE"], &[("my\\_dev", &["SELECT", "SHOW VIEW"])]);
        assert_eq!(seen(&reader), [true, false, false]);
        // A right to read everything also shows the routines.
        assert_eq!(seen(&rights(&["SELECT"], &[])), [true, false, true]);
        let found = rights(&["SHOW_ROUTINE"], &[("my_%", &["SELECT", "TRIGGER"])]);
        assert_eq!(seen(&found), [true, true, true]);
        for right in ["EXECUTE", "ALTER ROUTINE", "CREATE ROUTINE"] {
            assert!(rights(&[], &[("my_dev", &[right])]).all_routines());
        }
        assert!(!rights(&[], &[("other", &["TRIGGER"])]).all_triggers());
        // The server uses one of them, and not both together.
        let two = rights(&[], &[("my_dev", &["SELECT"]), ("%", &["TRIGGER"])]);
        assert_eq!(seen(&two), [false; 3]);
        let both = ["SELECT", "TRIGGER"];
        let two = rights(&[], &[("my\\_dev", &both), ("my%", &["TRIGGER"])]);
        assert_eq!(seen(&two), [false, true, false]);

        let mut less = rights(&["SELECT", "TRIGGER"], &[]);
        less.taken_back = ["SELECT".to_string()].into();
        assert_eq!(seen(&less), [false, true, false]);
        less.taken_back = ["INSERT".to_string()].into();
        assert_eq!(seen(&less), [true; 3]);
        less.taken_back = [EVERY.to_string()].into();
        assert_eq!(seen(&less), [false; 3]);
        let mut table = rights(&[], &[]);
        table.routine_table = true;
        for (version, wanted) in [
            ("5.7.44", true),
            ("10.11.14-MariaDB", true),
            // Left over from before an upgrade.
            ("8.0.36", false),
            ("8.4.7", false),
        ] {
            table.version = version.into();
            assert_eq!(seen(&table), [false, false, wanted], "{version}");
        }
    }

    #[test]
    fn a_database_is_a_pattern_only_where_the_server_says_so() {
        let mut found = rights(&[], &[("myxdev", &["SELECT"])]);
        assert!(!found.all_tables());
        found = rights(&[], &[("my_dev", &["SELECT"])]);
        found.database = "myxdev".into();
        assert!(found.all_tables());
        found.patterns = false;
        assert!(!found.all_tables());
        found.database = "My_Dev".into();
        assert!(!found.all_tables());
        found.folds = true;
        assert!(found.all_tables());
    }

    #[test]
    fn only_rights_to_the_target_taken_back_hide_its_tables() {
        for (line, folds, wanted) in [
            ("GRANT SELECT ON *.* TO `u`@`%`", false, false),
            ("REVOKE SELECT ON `mysql`.* FROM `u`@`%`", false, false),
            ("REVOKE SELECT, INSERT ON `dev`.* FROM `u`@`%`", false, true),
            ("REVOKE SELECT ON \"dev\".* FROM \"u\"@\"%\"", false, true),
            ("REVOKE SELECT ON `Dev`.* FROM `u`@`%`", false, false),
            ("REVOKE SELECT ON `Dev`.* FROM `u`@`%`", true, true),
            ("REVOKE SELECT ON `d%`.* FROM `u`@`%`", false, true),
            ("REVOKE SELECT ON `d_v`.* FROM `u`@`%`", false, true),
            ("REVOKE SELECT ON `d\\_v`.* FROM `u`@`%`", false, false),
            ("REVOKE SELECT ON `dev``.x`.* FROM `u`@`%`", false, false),
            ("REVOKE SELECT ON dev.* FROM `u`@`%`", false, true),
            ("REVOKE SELECT ON `dev", false, true),
            ("REVOKE `role`@`%` FROM `u`@`%`", false, true),
        ] {
            let rights = Rights::none("dev", folds);
            assert_eq!(!rights.takes_back(line).is_empty(), wanted, "{line}");
        }
        let rights = Rights::none("dev", false);
        let line = "REVOKE SELECT, INSERT ON `dev`.* FROM `u`@`%`";
        assert_eq!(rights.takes_back(line), ["SELECT", "INSERT"]);
        assert_eq!(rights.takes_back("REVOKE `r`@`%` FROM `u`@`%`"), [EVERY]);
    }
}
