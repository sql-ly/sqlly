//! MySQL / MariaDB definitions for a database dump, written so that they
//! restore into a database of any name.
//!
//! `information_schema` stores view and routine bodies with every name
//! qualified by the database, so a dump built from it reads from, and writes
//! to, the source database wherever it is restored. `SHOW CREATE`, asked with
//! that database as the default one, leaves the qualifier out, which is what
//! `mysqldump` relies on too.

use std::collections::BTreeSet;

use sqlly_core::{
    CellValue, ConnectionProfile, DatabaseType, DisplayMessage, ObjectKind, StudioError,
    StudioResult,
};
use sqlly_lang::sqllex::{StrictLexer, Token, TokenKind};
use sqlly_lang::sqlmodel::Dialect;

use crate::dump_catalog::dependency_order;
use crate::dump_render::script_definition;
use crate::mysql_definer::{DefinerMode, rewrite_definers};
use crate::query::QueryExecutor;

/// What a definition's meaning and names depend on, asked once per dump.
pub(crate) struct ServerRules {
    /// The server compares database names without case.
    fold_case: bool,
    /// The collation a connection gets from the dump's `SET NAMES utf8mb4`.
    collation: Option<String>,
}

pub(crate) async fn load_server_rules(
    queries: &dyn QueryExecutor,
    profile: &ConnectionProfile,
) -> ServerRules {
    const SQL: &str = "SELECT @@lower_case_table_names, (SELECT collation_name \
        FROM information_schema.collations \
        WHERE character_set_name = 'utf8mb4' AND is_default = 'Yes' LIMIT 1)";
    let rows = crate::ddl::collect_rows(queries, profile.clone(), SQL)
        .await
        .unwrap_or_default();
    let cell = |at: usize| rows.first().and_then(|row| cell_text(row.get(at)));
    ServerRules {
        // Unknown: better one warning too many.
        fold_case: cell(0).as_deref() != Some("0"),
        collation: cell(1),
    }
}

fn cell_text(cell: Option<&CellValue>) -> Option<String> {
    match cell? {
        CellValue::String(text) => Some(text.clone()),
        CellValue::I64(n) => Some(n.to_string()),
        _ => None,
    }
}

/// A view, routine or trigger as the dump writes it.
pub(crate) struct Definition {
    text: String,
    /// The settings a routine or trigger was created with, and keeps.
    sql_mode: Option<String>,
    collation: Option<String>,
}

/// The definition of a view, routine or trigger of `profile`'s database.
/// `None` when the server has none to show: dropped meanwhile, or not
/// readable for this user.
pub(crate) async fn load_definition(
    queries: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    kind: &ObjectKind,
    name: &str,
    rules: &ServerRules,
) -> Result<Option<Definition>, String> {
    let (what, column) = match kind {
        ObjectKind::View => ("VIEW", 1),
        ObjectKind::StoredProcedure => ("PROCEDURE", 2),
        ObjectKind::Trigger => ("TRIGGER", 2),
        _ => ("FUNCTION", 2),
    };
    let sql = format!(
        "SHOW CREATE {what} {}",
        DatabaseType::MySql.quote_identifier(name)
    );
    let rows = crate::ddl::collect_rows(queries, profile.clone(), &sql)
        .await
        .map_err(|error| error.to_string())?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let text = match row.get(column) {
        Some(CellValue::String(text)) if !text.trim().is_empty() => text,
        _ => return Ok(None),
    };
    // Dumps carry no DEFINER: the account may not exist on the target.
    let (text, _) = rewrite_definers(text, DefinerMode::Strip);
    if *kind == ObjectKind::View {
        let database = profile.database.as_deref().unwrap_or_default();
        let mut text = if has_namesake(&text, database, rules.fold_case) {
            qualified_view(queries, profile, database, name).await?
        } else {
            unqualify_view(&text, database, rules.fold_case)
        };
        if let Some(rest) = text.strip_prefix("CREATE ") {
            text = format!("CREATE OR REPLACE {}", rest.trim_start());
        }
        text.push(';');
        return Ok(Some(Definition {
            text,
            sql_mode: None,
            collation: None,
        }));
    }
    let sql_mode = cell_text(row.get(1));
    let ansi = has_ansi_quotes(sql_mode.as_deref());
    Ok(Some(Definition {
        text: unqualify_header(&text, what, ansi),
        sql_mode,
        collation: cell_text(row.get(4)).filter(|c| rules.collation.as_ref() != Some(c)),
    }))
}

/// The text of a view with every table qualified, as the server writes it for
/// a session in another database. Only its own name stays bare.
async fn qualified_view(
    queries: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    database: &str,
    name: &str,
) -> Result<String, String> {
    let mut elsewhere = profile.clone();
    elsewhere.database = Some("information_schema".into());
    let sql = format!(
        "SHOW CREATE VIEW {}.{}",
        DatabaseType::MySql.quote_identifier(database),
        DatabaseType::MySql.quote_identifier(name)
    );
    let rows = crate::ddl::collect_rows(queries, elsewhere, &sql)
        .await
        .map_err(|error| error.to_string())?;
    let text = rows
        .first()
        .and_then(|row| cell_text(row.get(1)))
        .unwrap_or_default();
    let (text, _) = rewrite_definers(&text, DefinerMode::Strip);
    Ok(unqualify_header(&text, "VIEW", false))
}

impl Definition {
    /// Whether no script can hold the text safely: under
    /// NO_BACKSLASH_ESCAPES a backslash is an ordinary character, and what
    /// reads the script takes it for an escape.
    pub(crate) fn has_plain_backslash(&self) -> bool {
        self.text.contains('\\')
            && self
                .sql_mode
                .as_deref()
                .is_some_and(|mode| mode.split(',').any(|m| m == "NO_BACKSLASH_ESCAPES"))
    }

    /// Whether the text still names the database it comes from: its author
    /// wrote the qualifier, and it is part of the text the server keeps.
    pub(crate) fn names_database(&self, database: &str, rules: &ServerRules) -> bool {
        let ansi = has_ansi_quotes(self.sql_mode.as_deref());
        names_database(&self.text, database, ansi, rules.fold_case)
    }

    /// The statements that create the object with the settings it had, and
    /// put the session's own back.
    pub(crate) fn script(&self, db: DatabaseType, kind: &ObjectKind) -> String {
        let body = script_definition(db, kind, &self.text);
        let mut set = String::new();
        let mut reset = String::new();
        if let Some(mode) = &self.sql_mode {
            set.push_str(&format!(
                "SET @sqlly_sql_mode = @@sql_mode;\nSET sql_mode = '{}';\n",
                portable_sql_mode(mode)
            ));
            reset.push_str("SET sql_mode = @sqlly_sql_mode;\n");
        }
        if let Some(collation) = &self.collation {
            set.push_str(&format!(
                "SET @sqlly_collation = @@collation_connection;\nSET collation_connection = '{collation}';\n"
            ));
            reset.push_str("SET collation_connection = @sqlly_collation;\n");
        }
        if set.is_empty() {
            return body;
        }
        let gap = if body.ends_with('\n') { "" } else { "\n" };
        format!("{set}{body}{gap}{reset}")
    }
}

/// Without the modes MySQL 8 no longer knows and refuses. None of them
/// changes what a routine does.
fn portable_sql_mode(mode: &str) -> String {
    mode.split(',')
        .filter(|m| {
            ![
                "NO_AUTO_CREATE_USER",
                "NO_FIELD_OPTIONS",
                "NO_KEY_OPTIONS",
                "NO_TABLE_OPTIONS",
            ]
            .contains(m)
        })
        .collect::<Vec<_>>()
        .join(",")
}

fn has_ansi_quotes(sql_mode: Option<&str>) -> bool {
    sql_mode.is_some_and(|mode| mode.split(',').any(|m| m == "ANSI_QUOTES"))
}

fn significant(text: &str) -> Vec<Token<'_>> {
    StrictLexer::tokenize(text, Dialect::MySql)
        .into_iter()
        .filter(|t| !t.is_trivia())
        .collect()
}

/// The name an identifier token stands for; `None` for any other token.
/// With `ansi`, double quotes quote names too.
fn identifier(token: &Token<'_>, ansi: bool) -> Option<String> {
    let unquote = |quote: char| {
        token
            .text
            .strip_prefix(quote)
            .and_then(|t| t.strip_suffix(quote))
            .map(|inner| inner.replace(&format!("{quote}{quote}"), &quote.to_string()))
    };
    if ansi && let Some(name) = unquote('"') {
        return Some(name);
    }
    match token.kind {
        TokenKind::Ident(_) | TokenKind::Keyword => {
            Some(unquote('`').unwrap_or_else(|| token.text.to_string()))
        }
        _ => None,
    }
}

fn is_text(tokens: &[Token<'_>], at: usize, text: &str) -> bool {
    tokens
        .get(at)
        .is_some_and(|t| t.text.eq_ignore_ascii_case(text))
}

/// Where `tokens` name `database`, and whether as a `database.` qualifier.
fn mentions(
    tokens: &[Token<'_>],
    database: &str,
    ansi: bool,
    fold_case: bool,
) -> Vec<(usize, bool)> {
    let same = |name: String| {
        name == database || (fold_case && name.to_lowercase() == database.to_lowercase())
    };
    (0..tokens.len())
        .filter(|&i| identifier(&tokens[i], ansi).is_some_and(same))
        .map(|i| {
            let qualifies = is_text(tokens, i + 1, ".") && (i == 0 || !is_text(tokens, i - 1, "."));
            (i, qualifies)
        })
        .collect()
}

/// `text` without the parts `cuts` lists, which are in order.
fn without(text: &str, cuts: &[(usize, usize)]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut from = 0;
    for &(start, end) in cuts {
        out.push_str(&text[from..start]);
        from = end;
    }
    out.push_str(&text[from..]);
    out
}

/// `SHOW CREATE VIEW` leaves the database out of table names, but not out of
/// the stored functions a view calls, and on MySQL 5.7 and MariaDB not out
/// of anything once the view also reads another database.
fn unqualify_view(view: &str, database: &str, fold_case: bool) -> String {
    let tokens = significant(view);
    let mentions = mentions(&tokens, database, false, fold_case);
    // A table or alias of the same name: `name`.`x` may be its column.
    let ambiguous = mentions.iter().any(|&(_, qualifies)| !qualifies);
    let cuts: Vec<_> = mentions
        .into_iter()
        .filter(|&(i, qualifies)| {
            qualifies
                && (!ambiguous
                    // `database`.`table`.`column` or `database`.`function`(
                    || is_text(&tokens, i + 3, ".")
                    || is_text(&tokens, i + 3, "(")
                    || stands_for_table(&tokens, i)
                    || (i > 0 && is_text(&tokens, i - 1, "view")))
        })
        .filter_map(|(i, _)| Some((tokens[i].span.start, tokens.get(i + 2)?.span.start)))
        .collect();
    without(view, &cuts)
}

/// Whether a view reads a table of its own database and one that goes by the
/// same name from another: without its database, `t`.`a` would be ambiguous.
fn has_namesake(view: &str, database: &str, fold_case: bool) -> bool {
    let tokens = significant(view);
    let own = mentions(&tokens, database, false, fold_case);
    let (mut ours, mut theirs) = (BTreeSet::new(), BTreeSet::new());
    for at in (0..tokens.len()).filter(|&i| stands_for_table(&tokens, i)) {
        let qualified = is_text(&tokens, at + 1, ".");
        let name = at + if qualified { 2 } else { 0 };
        // The server puts every alias in backticks.
        let alias = tokens
            .get(name + 1)
            .filter(|t| t.text.starts_with('`'))
            .and_then(|t| identifier(t, false));
        let foreign = qualified && !own.contains(&(at, true));
        let known_as = match alias {
            Some(alias) if foreign => Some(alias),
            Some(_) => None,
            None => tokens.get(name).and_then(|t| identifier(t, false)),
        };
        if let Some(known_as) = known_as {
            let side = if foreign { &mut theirs } else { &mut ours };
            side.insert(known_as.to_lowercase());
        }
    }
    !ours.is_disjoint(&theirs)
}

/// Whether a table name starts at `at`: after FROM or JOIN, brackets aside.
fn stands_for_table(tokens: &[Token<'_>], at: usize) -> bool {
    tokens[..at]
        .iter()
        .rfind(|t| t.text != "(")
        .is_some_and(|t| {
            ["from", "join", "straight_join"]
                .iter()
                .any(|word| t.text.eq_ignore_ascii_case(word))
        })
}

/// Take the database off the name of a routine or trigger, and off the table
/// a trigger is on: MySQL 5.7 and MariaDB keep a trigger as it was typed, and
/// `shop.trg` cannot be created in any database but `shop`. A trigger's
/// FOLLOWS or PRECEDES goes too: the dump creates triggers in the order they
/// fire in, and the one named may not exist yet. The body is not touched.
fn unqualify_header(text: &str, what: &str, ansi: bool) -> String {
    let tokens = significant(text);
    let mut cuts = Vec::new();
    let mut cut_qualifier = |at: usize| {
        if is_text(&tokens, at + 1, ".")
            && let Some(name) = tokens.get(at + 2)
        {
            cuts.push((tokens[at].span.start, name.span.start));
            return at + 3;
        }
        at + 1
    };
    let Some(mut at) = (0..tokens.len()).find(|&i| is_text(&tokens, i, what)) else {
        return text.to_string();
    };
    at += 1;
    if is_text(&tokens, at, "if") && is_text(&tokens, at + 2, "exists") {
        at += 3;
    }
    at = cut_qualifier(at);
    if what == "TRIGGER" {
        let Some(on) = (at..tokens.len()).find(|&i| is_text(&tokens, i, "on")) else {
            return without(text, &cuts);
        };
        at = cut_qualifier(on + 1);
        // FOR EACH ROW
        at += 3;
        if (is_text(&tokens, at, "follows") || is_text(&tokens, at, "precedes"))
            && is_text(&tokens, at - 1, "row")
            && tokens
                .get(at + 1)
                .is_some_and(|t| identifier(t, ansi).is_some())
            && let Some(body) = tokens.get(at + 2)
        {
            cuts.push((tokens[at].span.start, body.span.start));
        }
    }
    without(text, &cuts)
}

fn names_database(definition: &str, database: &str, ansi: bool, fold_case: bool) -> bool {
    mentions(&significant(definition), database, ansi, fold_case)
        .iter()
        .any(|&(_, qualifies)| qualifies)
}

/// The tables and views of `database` that a view's text reads from.
fn tables_read(view: &str, database: &str) -> BTreeSet<String> {
    let tokens = significant(view);
    let own = mentions(&tokens, database, false, true);
    (0..tokens.len())
        .filter(|&i| stands_for_table(&tokens, i))
        .filter_map(|i| match is_text(&tokens, i + 1, ".") {
            false => Some(i),
            true => own.contains(&(i, true)).then_some(i + 2),
        })
        .filter_map(|i| identifier(tokens.get(i)?, false))
        .collect()
}

/// The order that restores: tables, then the routines views may call, then
/// every view after the views it reads, then triggers. Returns indexes.
pub(crate) fn creation_order(
    objects: &[(ObjectKind, &str, Option<&str>)],
    database: &str,
) -> Vec<usize> {
    let rank = |kind: &ObjectKind| match kind {
        ObjectKind::Table => 0,
        ObjectKind::View => 2,
        ObjectKind::Trigger => 3,
        _ => 1,
    };
    let of_rank = |wanted: u8| {
        objects
            .iter()
            .enumerate()
            .filter(move |(_, (kind, _, _))| rank(kind) == wanted)
            .map(|(i, _)| i)
    };
    let views: Vec<usize> = of_rank(2).collect();
    let names: Vec<String> = views.iter().map(|&i| objects[i].1.to_string()).collect();
    let known: BTreeSet<&String> = names.iter().collect();
    let edges: BTreeSet<(String, String)> = views
        .iter()
        .filter_map(|&i| {
            objects[i]
                .2
                .map(|text| (objects[i].1, tables_read(text, database)))
        })
        .flat_map(|(name, read)| {
            read.into_iter()
                .filter(|other| other != name && known.contains(other))
                .map(|other| (name.to_string(), other))
                .collect::<Vec<_>>()
        })
        .collect();
    let mut order: Vec<usize> = of_rank(0).chain(of_rank(1)).collect();
    order.extend(
        dependency_order(&names, &edges)
            .into_iter()
            .map(|at| views[at]),
    );
    order.extend(of_rank(3));
    order
}

pub(crate) fn names_source_warning(object: &str, database: &str) -> DisplayMessage {
    DisplayMessage::new(
        "services.dump.warnings.names_source_database",
        format!(
            "{object}: its definition names the database {database}, so after a restore into another database it still uses {database}"
        ),
    )
    .with_arg("object_name", object)
    .with_arg("database", database)
}

pub(crate) fn backslash_warning(object: &str) -> DisplayMessage {
    DisplayMessage::new(
        "services.dump.warnings.plain_backslash",
        format!(
            "{object}: it was created with the SQL mode NO_BACKSLASH_ESCAPES and contains a backslash, which Run SQL File reads as an escape. Check it after the restore, or restore the file with the mysql client."
        ),
    )
    .with_arg("object_name", object)
}

/// The scheduled events and MariaDB packages of the database, which a dump
/// does not contain, or that they could not be read.
pub(crate) async fn events_warning(
    queries: &dyn QueryExecutor,
    profile: &ConnectionProfile,
) -> Option<DisplayMessage> {
    let read = crate::ddl::collect_rows(
        queries,
        profile.clone(),
        "SELECT event_name AS name FROM information_schema.events WHERE event_schema = DATABASE() \
         UNION SELECT routine_name FROM information_schema.routines \
         WHERE routine_schema = DATABASE() AND routine_type LIKE 'PACKAGE%' ORDER BY name",
    )
    .await;
    let rows = match read {
        Ok(rows) => rows,
        // Some compatible servers have no events, and no list of them.
        Err(_) if has_no_events_list(queries, profile).await => return None,
        Err(error) => {
            return Some(
                DisplayMessage::new(
                    "services.dump.warnings.events_unavailable",
                    format!(
                        "Scheduled events and packages could not be read, and an export never contains them: {error}"
                    ),
                )
                .with_arg("detail", error.to_string()),
            );
        }
    };
    let names: Vec<String> = rows
        .iter()
        .filter_map(|row| match row.first() {
            Some(CellValue::String(name)) => Some(name.clone()),
            _ => None,
        })
        .collect();
    if names.is_empty() {
        return None;
    }
    let names = names.join(", ");
    Some(
        DisplayMessage::new(
            "services.dump.warnings.events_not_exported",
            format!("Scheduled events and packages are not exported: {names}"),
        )
        .with_arg("names", names),
    )
}

/// Whether the server says that it has no list of events. When that cannot be
/// read either, the answer is no.
async fn has_no_events_list(queries: &dyn QueryExecutor, profile: &ConnectionProfile) -> bool {
    crate::ddl::collect_rows(
        queries,
        profile.clone(),
        "SELECT table_name FROM information_schema.tables \
         WHERE LOWER(table_schema) = 'information_schema' AND LOWER(table_name) = 'events'",
    )
    .await
    .is_ok_and(|rows| rows.is_empty())
}

/// The system-versioned tables of a MariaDB database. An export holds their
/// current rows only.
pub(crate) async fn versioned_tables(
    queries: &dyn QueryExecutor,
    profile: &ConnectionProfile,
) -> StudioResult<BTreeSet<String>> {
    let rows = crate::ddl::collect_rows(
        queries,
        profile.clone(),
        "SELECT table_name FROM information_schema.tables \
         WHERE table_schema = DATABASE() AND table_type = 'SYSTEM VERSIONED'",
    )
    .await?;
    Ok(rows
        .iter()
        .filter_map(|row| cell_text(row.first()))
        .collect())
}

pub(crate) const ROW_HISTORY_UNREAD: &str = "System-versioned tables could not be read. If the database has any, the export has their current rows, but not their row history";

pub(crate) fn row_history_unread_warning(error: &StudioError) -> DisplayMessage {
    DisplayMessage::new(
        "services.dump.warnings.row_history_unavailable",
        format!("{ROW_HISTORY_UNREAD}: {error}"),
    )
    .with_arg("detail", error.to_string())
}

pub(crate) fn row_history_warning(object: &str) -> DisplayMessage {
    DisplayMessage::new(
        "services.dump.warnings.row_history",
        format!(
            "{object}: the export has the current rows of this system-versioned table, but not its row history"
        ),
    )
    .with_arg("object_name", object)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_view_loses_its_own_database_only() {
        // MySQL 8: only the function is qualified. `my`db` is an alias too.
        let view = "CREATE VIEW `v` AS select `my``db`.`f`(`t`.`id`) AS `n`,'`my``db`.`f`(' AS `s`,`my``db`.`id` AS `x` from `t` `my``db`";
        assert_eq!(
            unqualify_view(view, "my`db", false),
            "CREATE VIEW `v` AS select `f`(`t`.`id`) AS `n`,'`my``db`.`f`(' AS `s`,`my``db`.`id` AS `x` from `t` `my``db`"
        );
        // MariaDB, when the view also reads another database.
        let view = "CREATE VIEW `shop`.`v` AS select `shop`.`t`.`a` AS `a`,`o`.`e`.`a` AS `b` from (`shop`.`t` join `o`.`e` on(`o`.`e`.`a` = `shop`.`t`.`a`))";
        assert_eq!(
            unqualify_view(view, "shop", false),
            "CREATE VIEW `v` AS select `t`.`a` AS `a`,`o`.`e`.`a` AS `b` from (`t` join `o`.`e` on(`o`.`e`.`a` = `t`.`a`))"
        );
        // A table with the database's name.
        let view = "CREATE VIEW `v` AS select `shop`.`shop`.`a` AS `a`,`shop`.`b` AS `b` from (`shop`.`shop` join `o`.`e`)";
        assert_eq!(
            unqualify_view(view, "shop", false),
            "CREATE VIEW `v` AS select `shop`.`a` AS `a`,`shop`.`b` AS `b` from (`shop` join `o`.`e`)"
        );
        assert_eq!(
            unqualify_view("CREATE VIEW `v` AS select 1 from `shop`.`t`", "Shop", true),
            "CREATE VIEW `v` AS select 1 from `t`"
        );
    }

    #[test]
    fn tables_with_the_same_name_are_noticed() {
        for (tables, expected) in [
            ("`shop`.`t` join `o`.`t`", true),
            ("`t` join `o`.`T`", true),
            ("`shop`.`t` join `o`.`e` `t`", true),
            ("`shop`.`t` `x` join `o`.`t`", false),
            ("`shop`.`t` join `o`.`t` `x`", false),
            ("`shop`.`t` join `o`.`e`", false),
            ("`shop`.`t` join `t` `x`", false),
        ] {
            let view = format!("CREATE VIEW `v` AS select 1 AS `a` from ({tables} on((1 = 1)))");
            assert_eq!(has_namesake(&view, "shop", false), expected, "{tables}");
        }
        assert_eq!(
            unqualify_header(
                "CREATE VIEW `shop`.`v` AS select `shop`.`t`.`a`",
                "VIEW",
                false
            ),
            "CREATE VIEW `v` AS select `shop`.`t`.`a`"
        );
    }

    #[test]
    fn a_backslash_is_a_problem_only_in_its_mode() {
        for (mode, text, expected) in [
            ("ANSI,NO_BACKSLASH_ESCAPES", r"SELECT '\'", true),
            ("NO_BACKSLASH_ESCAPES", "SELECT 1", false),
            ("ANSI", r"SELECT '\\'", false),
        ] {
            let definition = Definition {
                text: text.into(),
                sql_mode: Some(mode.into()),
                collation: None,
            };
            assert_eq!(definition.has_plain_backslash(), expected, "{mode} {text}");
        }
    }

    #[test]
    fn headers_lose_the_database_and_the_body_keeps_it() {
        for (what, ansi, text, expected) in [
            (
                "TRIGGER",
                false,
                "CREATE TRIGGER `shop`.`t_BI` BEFORE INSERT ON `shop`.`t` FOR EACH ROW PRECEDES `b` INSERT INTO `shop`.`log` VALUES (1)",
                "CREATE TRIGGER `t_BI` BEFORE INSERT ON `t` FOR EACH ROW INSERT INTO `shop`.`log` VALUES (1)",
            ),
            (
                "TRIGGER",
                false,
                "CREATE TRIGGER IF NOT EXISTS shop . trg AFTER UPDATE ON shop.t\nFOR EACH ROW\nFOLLOWS a\nBEGIN END",
                "CREATE TRIGGER IF NOT EXISTS trg AFTER UPDATE ON t\nFOR EACH ROW\nBEGIN END",
            ),
            (
                "TRIGGER",
                true,
                "CREATE TRIGGER \"shop\".\"a\" AFTER INSERT ON \"shop\".\"t\" FOR EACH ROW SET @a = 1",
                "CREATE TRIGGER \"a\" AFTER INSERT ON \"t\" FOR EACH ROW SET @a = 1",
            ),
            (
                "PROCEDURE",
                false,
                "CREATE PROCEDURE `shop`.`p`() INSERT INTO shop.log VALUES (1)",
                "CREATE PROCEDURE `p`() INSERT INTO shop.log VALUES (1)",
            ),
            (
                "FUNCTION",
                false,
                "CREATE FUNCTION `f`() RETURNS int RETURN shop.g()",
                "CREATE FUNCTION `f`() RETURNS int RETURN shop.g()",
            ),
        ] {
            assert_eq!(unqualify_header(text, what, ansi), expected);
        }
    }

    #[test]
    fn a_routine_keeps_the_settings_it_was_created_with() {
        let definition = Definition {
            text: "CREATE PROCEDURE \"p\"() SELECT 'a' || 'b'".into(),
            sql_mode: Some("PIPES_AS_CONCAT,ANSI_QUOTES,NO_AUTO_CREATE_USER".into()),
            collation: Some("latin1_swedish_ci".into()),
        };
        assert_eq!(
            definition.script(DatabaseType::MySql, &ObjectKind::StoredProcedure),
            "SET @sqlly_sql_mode = @@sql_mode;\nSET sql_mode = 'PIPES_AS_CONCAT,ANSI_QUOTES';\n\
             SET @sqlly_collation = @@collation_connection;\nSET collation_connection = 'latin1_swedish_ci';\n\
             DELIMITER $$\nCREATE PROCEDURE \"p\"() SELECT 'a' || 'b'$$\nDELIMITER ;\n\
             SET sql_mode = @sqlly_sql_mode;\nSET collation_connection = @sqlly_collation;\n"
        );
    }

    #[test]
    fn a_definition_naming_its_database_is_noticed() {
        let names = |text| names_database(text, "shop", false, false);
        assert!(names("BEGIN INSERT INTO shop.log VALUES (1); END"));
        assert!(names("SELECT * FROM `shop` . `log`"));
        assert!(!names(
            "SELECT 'shop.log', t.shop.x, shop FROM shop -- shop.log"
        ));
        assert!(!names("SELECT * FROM Shop.log"));
        assert!(names_database(
            "SELECT * FROM Shop.log",
            "shop",
            false,
            true
        ));
        assert!(!names("SELECT \"shop\".\"log\""));
        assert!(names_database(
            "SELECT \"shop\".\"log\"",
            "shop",
            true,
            false
        ));
    }

    #[test]
    fn an_alias_is_not_a_view_that_is_read() {
        let view = "CREATE VIEW `a` AS select `b`.`id` AS `c`,`c`.`x` AS `x` from ((`t` `b` join (`u` `c`) on((`b`.`id` = `c`.`id`))) join `real` `z`) order by `d`,`e`";
        assert_eq!(
            tables_read(view, "db").into_iter().collect::<Vec<_>>(),
            ["real", "t", "u"]
        );
    }

    #[test]
    fn views_follow_what_they_read() {
        let a = "CREATE VIEW `a` AS select `b c`.`id` AS `id` from `b c`";
        let b = "CREATE VIEW `b c` AS select `f`(`t`.`id`) AS `id`,`t`.`a` AS `a` from (`t` join `z` on((1 = 1)))";
        let z = "CREATE VIEW `z` AS select 1 AS `a`";
        // Kept as it is, for `t` is in two databases.
        let kept = "CREATE VIEW `0` AS select `shop`.`t`.`a` AS `a` from ((`shop`.`t` join `other`.`t`) join `shop`.`a`)";
        let objects = [
            (ObjectKind::View, "a", Some(a)),
            (ObjectKind::View, "b c", Some(b)),
            (ObjectKind::View, "z", Some(z)),
            (ObjectKind::View, "0", Some(kept)),
            (ObjectKind::Trigger, "tr", None),
            (ObjectKind::ScalarFunction, "f", None),
            (ObjectKind::Table, "t", None),
        ];
        let names: Vec<&str> = creation_order(&objects, "shop")
            .into_iter()
            .map(|i| objects[i].1)
            .collect();
        assert_eq!(names, ["t", "f", "z", "b c", "a", "0", "tr"]);
    }
}
