//! PostgreSQL reads `p.contact_of` as `contact_of(p)` when the row `p` has no
//! column of that name. Such a call names no function anywhere in the text, so
//! neither the check of functions nor the masks would see it.

use sqlly_core::{DatabaseType, SqlParam};
use sqlly_lang::tokenizer::{Token, TokenKind};

use super::catalog::{flag, string};
use super::session::ChangeSession;
use super::statement::brackets;
use super::{ChangeResult, refuse};

/// A name written after a dot, and not called with parentheses.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Field {
    pub name: String,
    /// The tables whose row may stand before the dot. Empty when that is not
    /// known: the row of a subquery, a function or an expression.
    pub tables: Vec<String>,
}

struct Word {
    /// The name as PostgreSQL reads it, or the symbol.
    text: String,
    is_name: bool,
    quoted: bool,
    start: usize,
    end: usize,
}

impl Word {
    fn is(&self, word: &str) -> bool {
        !self.quoted && self.text == word
    }
}

fn in_a_name(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '$' || !c.is_ascii()
}

/// `tokens` with names outside ASCII, which the tokenizer takes apart, whole.
fn words(sql: &str, tokens: &[Token<'_>]) -> Vec<Word> {
    let mut words: Vec<Word> = Vec::new();
    for token in tokens {
        let text = &sql[token.start..token.end];
        if let Some(inner) = text.strip_prefix('"').and_then(|t| t.strip_suffix('"')) {
            words.push(Word {
                text: inner.replace("\"\"", "\""),
                is_name: true,
                quoted: true,
                start: token.start,
                end: token.end,
            });
            continue;
        }
        let part = text.chars().all(in_a_name) && token.kind != TokenKind::StringLiteral;
        if part
            && let Some(last) = words.last_mut()
            && last.is_name
            && !last.quoted
            && last.end == token.start
        {
            last.text.push_str(&text.to_ascii_lowercase());
            last.end = token.end;
            continue;
        }
        words.push(Word {
            text: text.to_ascii_lowercase(),
            is_name: part && token.kind != TokenKind::Number,
            quoted: false,
            start: token.start,
            end: token.end,
        });
    }
    words
}

/// Whether the FROM at `at` names tables: not the one in `a IS DISTINCT FROM b`
/// or `extract(year FROM b)`.
fn starts_tables(words: &[Word], at: usize) -> bool {
    if at.checked_sub(1).is_some_and(|i| words[i].is("distinct")) {
        return false;
    }
    let mut depth = 0usize;
    for i in (0..at).rev() {
        let word = &words[i];
        if word.is(")") {
            depth += 1;
        } else if word.is("(") {
            let Some(outside) = depth.checked_sub(1) else {
                return false;
            };
            depth = outside;
        } else if depth == 0 && (word.is("select") || word.is("delete")) {
            // Not a field that is called so.
            if i == 0 || !words[i - 1].is(".") {
                return true;
            }
        }
    }
    false
}

/// Whether word `i` is the table of `UPDATE app.rank`, `FROM app.rank` or
/// `JOIN app.rank`.
fn names_table(words: &[Word], i: usize) -> bool {
    let Some(mut at) = i.checked_sub(3).filter(|_| words[i - 2].is_name) else {
        return false;
    };
    if at > 0 && words[at].is("only") {
        at -= 1;
    }
    if at > 0 && words[at - 1].is(".") {
        return false;
    }
    at == 0 && words[at].is("update")
        || words[at].is("join")
        || words[at].is("from") && starts_tables(words, at)
}

/// Every [`Field`] of a statement.
pub(super) fn fields(sql: &str, tokens: &[Token<'_>], cr_ends_line: bool) -> Vec<Field> {
    let words = words(sql, tokens);
    // The tokens leave square brackets out: `p.x[(1)]` is no call, and in
    // `a[p].x` the row is not `p`.
    let touch = |i: usize| {
        words
            .get(i + 1)
            .is_some_and(|next| brackets(&sql[words[i].end..next.start], cr_ends_line).is_empty())
    };
    let mut fields: Vec<Field> = Vec::new();
    for (i, word) in words.iter().enumerate() {
        let after_dot = i > 0 && words[i - 1].is(".");
        let called = words.get(i + 1).is_some_and(|w| w.is("(")) && touch(i);
        if !after_dot || !word.is_name || called || names_table(&words, i) {
            continue;
        }
        let row = i
            .checked_sub(2)
            .filter(|i| touch(*i))
            .map(|i| &words[i])
            .filter(|w| w.is_name);
        fields.push(Field {
            name: word.text.clone(),
            tables: row
                .and_then(|row| tables_behind(&words, &row.text))
                .unwrap_or_default(),
        });
    }
    fields.sort();
    fields.dedup();
    fields
}

/// The tables that `row` stands for anywhere in the statement, itself or as an
/// alias. `None` when it may stand for something else, or stands anywhere this
/// does not know.
fn tables_behind(words: &[Word], row: &str) -> Option<Vec<String>> {
    // `x (…)` renames columns or calls a function, `x AS (…)` is a query.
    let is_table = |name: &str| {
        !words.iter().enumerate().any(|(i, word)| {
            let next = |n: usize, text: &str| words.get(i + n).is_some_and(|w| w.is(text));
            word.is_name
                && word.text == name
                && (next(1, "(")
                    || next(1, "as") && (next(2, "(") || next(2, "materialized") || next(2, "not")))
        })
    };
    const ROW_ITSELF: &[&str] = &[".", ",", "(", "from", "join", "update", "only", "lateral"];
    // Written without quotes, none of these is a table.
    const NO_TABLE: &[&str] = &[
        "all",
        "and",
        "between",
        "by",
        "case",
        "distinct",
        "else",
        "except",
        "having",
        "ilike",
        "in",
        "intersect",
        "is",
        "like",
        "limit",
        "not",
        "offset",
        "on",
        "or",
        "returning",
        "select",
        "set",
        "then",
        "union",
        "using",
        "when",
        "where",
        "with",
    ];
    let mut tables = Vec::new();
    for (i, word) in words.iter().enumerate() {
        let is_row = word.is_name && word.text == row;
        // `p.x` uses it, and `p = 1` sets or compares a column.
        let used = |w: &Word| w.is(".") || w.is("=");
        if !is_row || words.get(i + 1).is_some_and(used) {
            continue;
        }
        if words.get(i + 1).is_some_and(|w| w.is("(")) {
            return None;
        }
        let before = i.checked_sub(1).map(|i| &words[i])?;
        let before = if before.is("as") {
            i.checked_sub(2).map(|i| &words[i])?
        } else {
            before
        };
        if ROW_ITSELF.iter().any(|w| before.is(w)) {
            tables.push(row.to_string());
        } else if before.is_name && !NO_TABLE.iter().any(|w| before.is(w)) {
            tables.push(before.text.clone());
        } else {
            return None;
        }
    }
    tables.sort();
    tables.dedup();
    tables.iter().all(|t| is_table(t)).then_some(tables)
}

/// Refuses a field that may be a call: a function of that name takes a row,
/// and not every table the row may come from has such a column.
pub(super) async fn check(session: &mut dyn ChangeSession, fields: &[Field]) -> ChangeResult<()> {
    // Its catalog may not say what a function takes, so there every function
    // of that name counts.
    let takes_a_row = if session.database_type() == DatabaseType::CockroachDb {
        ""
    } else {
        "AND EXISTS (SELECT 1 FROM pg_catalog.pg_type t \
         WHERE t.oid = ANY (p.proargtypes) AND t.typtype::text IN ('c', 'p', 'd')) "
    };
    // A longer name is cut like the server cuts it.
    let functions = format!(
        "SELECT 1::int8 FROM pg_catalog.pg_proc p \
         WHERE lower(p.proname::text) = lower($1::text::name::text) {takes_a_row}LIMIT 1"
    );
    for field in fields {
        let name = SqlParam::String(field.name.clone());
        let found = session
            .query(&functions, std::slice::from_ref(&name))
            .await?;
        if found.is_empty() {
            continue;
        }
        let mut is_column = false;
        if !field.tables.is_empty() {
            let marks: Vec<String> = (2..field.tables.len() + 2)
                .map(|n| format!("${n}::text::name::text"))
                .collect();
            let sql = format!(
                "SELECT c.relname::text, CASE WHEN EXISTS (SELECT 1 FROM pg_catalog.pg_attribute a \
                 WHERE a.attrelid = c.oid AND NOT a.attisdropped \
                 AND a.attname::text = $1::text::name::text) THEN 1::int8 ELSE 0::int8 END \
                 FROM pg_catalog.pg_class c \
                 WHERE c.relkind::text IN ('r', 'p', 'v', 'm', 'f') AND c.relname::text IN ({})",
                marks.join(", ")
            );
            let mut params = vec![name];
            params.extend(field.tables.iter().cloned().map(SqlParam::String));
            let found = session.query(&sql, &params).await?;
            // Each of them has to be there, and to have the column.
            is_column = found.iter().all(|row| flag(row, 1))
                && field
                    .tables
                    .iter()
                    .all(|table| found.iter().any(|row| string(row, 0) == *table));
        }
        if !is_column {
            let name = &field.name;
            return Err(refuse(
                "services.data_change.errors.row_function",
                format!(
                    "SQLLY cannot tell whether {name} is a column here or a call of the function {name}(). If it is a column of a subquery, rename the column in the subquery. If you mean the function, write {name}(…)"
                ),
            )
            .with_arg("name", name.clone()));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use sqlly_core::{CellValue, StudioResult};

    use super::super::parse_change;
    use super::*;

    fn tables_of(value: &str, name: &str) -> Vec<Vec<String>> {
        let sql = format!("UPDATE customers SET note = {value} WHERE id = 1");
        let change = parse_change(DatabaseType::Postgres, &sql).unwrap_or_else(|e| panic!("{e}"));
        let fields = change.fields.into_iter().filter(|f| f.name == name);
        fields.map(|f| f.tables).collect()
    }

    #[test]
    fn a_field_knows_the_tables_its_row_may_come_from() {
        let none: &[&str] = &[];
        for (value, name, tables) in [
            ("(SELECT p.x FROM people p)", "x", &["people"][..]),
            ("(SELECT p.x FROM public.people AS p)", "x", &["people"]),
            (
                "(SELECT p . /*c*/ \"X\" FROM ONLY people p)",
                "X",
                &["people"],
            ),
            ("(SELECT people.x FROM people)", "x", &["people"]),
            ("(SELECT people.x FROM public.people)", "x", &["people"]),
            ("customers.x", "x", &["customers"]),
            (
                "(SELECT p.x FROM (people p JOIN q ON true))",
                "x",
                &["people"],
            ),
            (
                "(SELECT p.x FROM people p WHERE EXISTS (SELECT 1 FROM orders p))",
                "x",
                &["orders", "people"],
            ),
            ("(SELECT p.año FROM niños p)", "año", &["niños"]),
            ("(SELECT ñ.x FROM people ñ)", "x", &["people"]),
            ("(SELECT p.x[(1)] FROM people p)", "x", &["people"]),
            ("(SELECT p.x/*c*/ [ (1) ] FROM people p)", "x", &["people"]),
            // Not known.
            (
                "(SELECT (ARRAY(SELECT q FROM people q))[p].x FROM people p)",
                "x",
                none,
            ),
            ("(SELECT p.x FROM people * p)", "x", none),
            ("(SELECT p.x, 1 + p FROM people p)", "x", none),
            ("(SELECT p.x FROM (SELECT * FROM people) p)", "x", none),
            ("(SELECT p.x FROM f(1) p)", "x", none),
            ("(SELECT p.x FROM people AS p(a, b))", "x", none),
            ("(SELECT (p).x FROM people p)", "x", none),
            (
                "(WITH people AS (SELECT 1) SELECT p.x FROM people p)",
                "x",
                none,
            ),
        ] {
            assert_eq!(tables_of(value, name), [tables], "{value}");
        }
        for call in ["p.x(1)", "p.x /*c*/ (1)", "p.x -- c\n (1)"] {
            let value = format!("(SELECT {call} FROM people p)");
            assert!(tables_of(&value, "x").is_empty(), "{call}");
        }
    }

    #[test]
    fn a_table_with_its_schema_is_no_field() {
        for (sql, is_field) in [
            ("UPDATE app.rank SET a = 1 WHERE id = 1", false),
            ("UPDATE app.rank r SET a = r.b WHERE id = 1", false),
            ("DELETE FROM app.rank WHERE id = 1", false),
            ("DELETE FROM t WHERE id IN (SELECT id FROM app.rank)", false),
            (
                "DELETE FROM t WHERE id IN (SELECT q.id FROM q JOIN ONLY app.rank ON true)",
                false,
            ),
            // No tables follow this FROM.
            ("DELETE FROM t WHERE a IS DISTINCT FROM p.rank", true),
            ("DELETE FROM t WHERE extract(year FROM p.rank) = 1", true),
            (
                "DELETE FROM t WHERE id IN (SELECT substring(a.select FROM p.rank) FROM p)",
                true,
            ),
        ] {
            let change =
                parse_change(DatabaseType::Postgres, sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
            let found = change.fields.iter().any(|f| f.name == "rank");
            assert_eq!(found, is_field, "{sql}: {:?}", change.fields);
        }
    }

    /// A database with a function `total` that takes a row, and these tables.
    struct Catalog(&'static [(&'static str, bool)]);

    #[async_trait::async_trait]
    impl ChangeSession for Catalog {
        fn database_type(&self) -> DatabaseType {
            DatabaseType::Postgres
        }
        async fn query(
            &mut self,
            sql: &str,
            params: &[SqlParam],
        ) -> StudioResult<Vec<Vec<CellValue>>> {
            let asked = |name: &str| {
                let is = |p: &SqlParam| matches!(p, SqlParam::String(p) if p == name);
                params.iter().any(is)
            };
            let text = |t: &str| CellValue::String(t.to_string());
            if sql.contains("pg_proc") {
                return Ok(asked("total")
                    .then(|| vec![text("1")])
                    .into_iter()
                    .collect());
            }
            let tables = self.0.iter().filter(|(table, _)| asked(table));
            Ok(tables
                .map(|(table, has)| vec![text(table), text(if *has { "1" } else { "0" })])
                .collect())
        }
        async fn execute(&mut self, _: &str) -> StudioResult<u64> {
            unreachable!("only reads")
        }
        async fn batch(&mut self, _: &str) -> StudioResult<()> {
            unreachable!("only reads")
        }
    }

    #[tokio::test]
    async fn a_field_has_to_be_a_column_of_every_table() {
        for (tables, known, accepted) in [
            (&["a"][..], &[("a", true)][..], true),
            (&["a"], &[("a", false)], false),
            (&["a", "b"], &[("a", true), ("b", true)], true),
            (&["a", "b"], &[("a", true), ("b", false)], false),
            // One in another schema.
            (&["a"], &[("a", true), ("a", false)], false),
            // Not in the catalog, although the other one is.
            (&["a", "b"], &[("a", true)], false),
            (&[], &[], false),
        ] {
            let field = |name: &str| Field {
                name: name.into(),
                tables: tables.iter().map(|t| t.to_string()).collect(),
            };
            let done = check(&mut Catalog(known), &[field("total")]).await;
            assert_eq!(done.is_ok(), accepted, "{tables:?} {known:?}");
            if let Err(error) = done {
                assert_eq!(
                    error.key(),
                    Some("services.data_change.errors.row_function")
                );
                assert!(error.to_string().contains("rename the column"), "{error}");
            }
            // No function is called so.
            assert!(check(&mut Catalog(known), &[field("other")]).await.is_ok());
        }
    }
}
