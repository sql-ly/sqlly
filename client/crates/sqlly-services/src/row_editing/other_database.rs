//! Whether the rows of a result live in the database an edit would be saved
//! in. SQL Server names the source database of every described column; the
//! statement's own text only counts where the server names none.

use async_trait::async_trait;
use sqlly_core::{CellValue, DisplayMessage, MaterializedResultSet, SqlParam, StudioResult};
use sqlly_engines::tds::{TdsClient, query_rows_on_client};
use sqlly_lang::sqllex::{StrictLexer, Token, TokenKind};
use sqlly_lang::sqlmodel::Dialect;
use sqlly_lang::sqlparse::{UseKind, parse};

use super::introspect::DescribeColumn;
use super::not_editable::{other_database, table_not_found};
use super::types::TableTarget;

/// The SQL Server session that describes a statement.
#[async_trait]
pub(super) trait Session: Send {
    async fn rows(
        &mut self,
        sql: &str,
        params: &[SqlParam],
    ) -> StudioResult<Vec<MaterializedResultSet>>;
}

#[async_trait]
impl Session for TdsClient {
    async fn rows(
        &mut self,
        sql: &str,
        params: &[SqlParam],
    ) -> StudioResult<Vec<MaterializedResultSet>> {
        query_rows_on_client(self, sql, params).await
    }
}

const CURRENT_DATABASE_SQL: &str = "SELECT DB_NAME()";

/// Compares a name the way the server compares database names.
const IS_CURRENT_DATABASE_SQL: &str = "SELECT CASE WHEN DB_ID(@P1) = DB_ID() THEN 1 ELSE 0 END";

/// `Err` unless every visible source of the result is in the session's own
/// database.
pub(super) async fn refuse_other_databases(
    session: &mut impl Session,
    described: &[DescribeColumn],
    sql: &str,
) -> Result<(), DisplayMessage> {
    let names = databases_to_check(described, sql)?;
    if names.is_empty() {
        return Ok(());
    }
    let first = |answer: StudioResult<Vec<MaterializedResultSet>>| {
        let set = answer.ok()?.into_iter().next()?;
        set.rows.into_iter().next()?.into_iter().next()
    };
    let current = first(session.rows(CURRENT_DATABASE_SQL, &[]).await);
    for name in names {
        let name_cell = CellValue::String(name.clone());
        if current.as_ref() == Some(&name_cell) {
            continue;
        }
        // Another spelling of the same name; no answer is a no.
        let param = [SqlParam::String(name.clone())];
        let same = first(session.rows(IS_CURRENT_DATABASE_SQL, &param).await);
        if !matches!(same, Some(CellValue::I64(1))) {
            return Err(refusal(described, &name));
        }
    }
    Ok(())
}

/// Whether the server says that `name` is not the session's own database.
pub(super) async fn is_another_database(
    session: &mut impl Session,
    name: &str,
) -> StudioResult<bool> {
    let current = session.rows(CURRENT_DATABASE_SQL, &[]).await?;
    let is = |sets: &[MaterializedResultSet], cell: CellValue| {
        let row = sets.first().and_then(|set| set.rows.first());
        row.and_then(|row| row.first()) == Some(&cell)
    };
    if is(&current, CellValue::String(name.into())) {
        return Ok(false);
    }
    let param = [SqlParam::String(name.into())];
    let same = session.rows(IS_CURRENT_DATABASE_SQL, &param).await?;
    Ok(is(&same, CellValue::I64(0)))
}

/// The databases the session has to recognize as its own before a row of this
/// result can be edited. `Err` when a source is on another server.
fn databases_to_check(
    described: &[DescribeColumn],
    sql: &str,
) -> Result<Vec<String>, DisplayMessage> {
    let mut names: Vec<String> = Vec::new();
    let mut unnamed = false;
    let sourced = described
        .iter()
        .filter(|column| !column.is_hidden && column.source_table.is_some());
    for column in sourced {
        match (&column.source_server, &column.source_database) {
            (Some(server), Some(database)) => {
                return Err(other_database(&format!("{server}.{database}")));
            }
            (Some(server), None) => return Err(other_database(server)),
            (None, Some(database)) => names.push(database.clone()),
            (None, None) => unnamed = true,
        }
    }
    // A server in front of a name is not trusted to be this one.
    let sourced = unnamed || !names.is_empty();
    for mut parts in names_in_full(sql).into_iter().filter(|_| sourced) {
        if parts.len() > 3 {
            parts.truncate(2);
            parts.retain(|part| !part.is_empty());
            return Err(other_database(&parts.join(".")));
        }
        if unnamed {
            names.push(parts.swap_remove(0));
        }
    }
    let mut distinct: Vec<String> = Vec::new();
    for name in names {
        if !distinct.contains(&name) {
            distinct.push(name);
        }
    }
    Ok(distinct)
}

/// Why rows of the foreign database `name` cannot be edited. A temporary table
/// is always in `tempdb`, where opening that database would not help.
fn refusal(described: &[DescribeColumn], name: &str) -> DisplayMessage {
    let temporary = described.iter().find_map(|column| {
        let table = column.source_table.as_ref()?;
        let here = !column.is_hidden && column.source_database.as_deref() == Some(name);
        (here && table.starts_with('#')).then(|| TableTarget {
            schema: column.source_schema.clone().unwrap_or_default(),
            table: table.clone(),
        })
    });
    match temporary {
        Some(table) => table_not_found(&table.quoted()),
        None => other_database(name),
    }
}

/// The tables a T-SQL statement names with a database (`db.schema.table`,
/// `db..table`) or a server in front, part by part, and the database of a
/// `USE`.
fn names_in_full(sql: &str) -> Vec<Vec<String>> {
    let tokens: Vec<Token<'_>> = StrictLexer::tokenize(sql, Dialect::SqlServer)
        .into_iter()
        .filter(|token| !token.is_trivia())
        .collect();
    let mut names: Vec<Vec<String>> = parse(sql, Dialect::SqlServer)
        .references
        .iter()
        .filter(|name| name.use_kind == UseKind::TableSource)
        .filter_map(|name| {
            let first = tokens
                .iter()
                .position(|token| token.span.start == name.span.start)?;
            Some(name_parts(&tokens[first..]))
        })
        .filter(|parts| parts.len() > 2)
        .collect();
    for (at, pair) in tokens.windows(2).enumerate() {
        // `OPTION (USE HINT (…))` is not a change of database.
        let in_a_list = at.checked_sub(1).is_some_and(|before| {
            matches!(tokens[before].kind, TokenKind::LParen | TokenKind::Comma)
        });
        if pair[0].text.eq_ignore_ascii_case("use") && pair[1].is_word() && !in_a_list {
            names.push(vec![pair[1].ident_text().into_owned()]);
        }
    }
    names
}

/// The parts of the dotted name `tokens` starts with; a left-out part
/// (`db..table`) is empty.
fn name_parts(tokens: &[Token<'_>]) -> Vec<String> {
    let mut parts = Vec::new();
    let mut part = String::new();
    let mut after_dot = true;
    for token in tokens {
        if token.kind == TokenKind::Dot {
            parts.push(std::mem::take(&mut part));
            after_dot = true;
        } else if token.is_word() && after_dot {
            part = token.ident_text().into_owned();
            after_dot = false;
        } else {
            break;
        }
    }
    parts.push(part);
    parts
}

#[cfg(test)]
mod tests {
    use super::super::service::resolve_provenance;
    use super::super::types::RowEditOpenRequest;
    use super::*;
    use sqlly_core::ResultColumn;

    fn from(server: Option<&str>, database: Option<&str>) -> DescribeColumn {
        DescribeColumn {
            name: "id".into(),
            source_server: server.map(Into::into),
            source_database: database.map(Into::into),
            source_schema: Some("dbo".into()),
            source_table: Some("T".into()),
            source_column: Some("id".into()),
            ..DescribeColumn::default()
        }
    }

    /// The server names the source, also where the statement does not: through
    /// a view, a synonym, or the second table of a join.
    #[test]
    fn every_database_the_server_names_is_checked() {
        let view = "SELECT * FROM dbo.sales_view";
        assert_eq!(
            databases_to_check(
                &[from(None, Some("sales")), from(None, Some("sales"))],
                view
            ),
            Ok(vec!["sales".to_string()])
        );
        assert_eq!(
            databases_to_check(
                &[from(None, Some("shop")), from(None, Some("sales"))],
                "SELECT a.id, b.id FROM shop.dbo.T a JOIN sales.dbo.T b ON a.id = b.id"
            ),
            Ok(vec!["shop".to_string(), "sales".to_string()])
        );
        let mut key_of_the_join = from(None, Some("sales"));
        key_of_the_join.is_hidden = true;
        assert_eq!(
            databases_to_check(&[from(None, Some("shop")), key_of_the_join], view),
            Ok(vec!["shop".to_string()])
        );
    }

    #[test]
    fn a_source_on_another_server_is_refused_by_name() {
        for (database, shown) in [(Some("sales"), "archive.sales"), (None, "archive")] {
            let refused =
                databases_to_check(&[from(Some("archive"), database)], "SELECT 1").unwrap_err();
            assert!(refused.contains(shown), "{refused}");
        }
    }

    /// The text of the statement only counts where the server names nothing.
    #[test]
    fn an_unnamed_source_is_checked_by_the_statement() {
        let unnamed = [from(None, None)];
        for (sql, expected) in [
            ("SELECT * FROM T", vec![]),
            ("SELECT dbo.T.id FROM dbo.T WHERE dbo.T.id = 1", vec![]),
            ("SELECT * FROM sales.dbo.T AS t", vec!["sales"]),
            ("SELECT * FROM [sales one]..[T] t", vec!["sales one"]),
            (
                "SELECT id FROM (SELECT id FROM \"sales\" . dbo . T) d",
                vec!["sales"],
            ),
            (
                "WITH c AS (SELECT id FROM sales.dbo.T) SELECT id FROM c",
                vec!["sales"],
            ),
            // Filters the rows, but gives none.
            (
                "SELECT * FROM dbo.T WHERE id IN (SELECT id FROM sales.dbo.U)",
                vec![],
            ),
            ("USE sales; SELECT * FROM dbo.T", vec!["sales"]),
            ("SELECT * FROM T OPTION (USE HINT ('X'))", vec![]),
            (
                "SELECT 'sales.dbo.T' AS x, id FROM T -- sales.dbo.T",
                vec![],
            ),
        ] {
            assert_eq!(
                databases_to_check(&unnamed, sql),
                Ok(expected.into_iter().map(String::from).collect()),
                "{sql}"
            );
        }
        for sql in [
            "SELECT * FROM archive.sales.dbo.T",
            "SELECT * FROM archive.sales..T",
        ] {
            for source in [None, Some("sales")] {
                let refused = databases_to_check(&[from(None, source)], sql).unwrap_err();
                assert!(refused.contains("archive.sales"), "{sql}: {refused}");
            }
        }
        assert_eq!(
            databases_to_check(
                &[from(None, Some("shop"))],
                "SELECT * FROM T WHERE id IN (SELECT id FROM sales.dbo.U)"
            ),
            Ok(vec!["shop".to_string()])
        );
    }

    #[test]
    fn a_temporary_table_is_not_sent_to_its_database() {
        let mut column = from(None, Some("tempdb"));
        let table = refusal(std::slice::from_ref(&column), "tempdb");
        assert!(table.contains("another database, tempdb;"), "{table}");
        column.source_table = Some("##report".into());
        let temporary = refusal(&[column], "tempdb");
        assert!(
            temporary.contains("[##report] was not found"),
            "{temporary}"
        );
    }

    /// A session in the database `shop`. It tells names apart by case unless
    /// `any_case`, and has no answer to the question for one if `None`.
    struct Shop {
        source: Vec<Option<&'static str>>,
        any_case: Option<bool>,
        asked: Vec<String>,
    }

    /// Name, type and text of the objects of `shop` that are not tables.
    const OBJECTS: [(&str, &str, &str); 6] = [
        (
            "view_here",
            "V",
            "CREATE VIEW dbo.view_here AS SELECT id FROM dbo.T",
        ),
        (
            "view_twice",
            "V",
            "CREATE VIEW dbo.view_twice AS SELECT a.id, b.id AS x FROM dbo.T a JOIN dbo.T b ON 1 = 1",
        ),
        ("view_encrypted", "V", ""),
        ("synonym_here", "SN", ""),
        (
            "above",
            "V",
            "CREATE VIEW dbo.above AS SELECT id, dbo.f(id) AS x FROM view_here JOIN dbo.U ON 1 = 1",
        ),
        (
            "inline_here",
            "IF",
            "CREATE FUNCTION dbo.inline_here(@a int) RETURNS TABLE AS RETURN (SELECT id FROM dbo.T WHERE id > @a)",
        ),
    ];

    fn one_row(cells: Vec<(&str, CellValue)>) -> MaterializedResultSet {
        let column = |name: &str| ResultColumn {
            name: name.into(),
            data_type: "nvarchar".into(),
            nullable: true,
        };
        MaterializedResultSet {
            columns: cells.iter().map(|(name, _)| column(name)).collect(),
            rows: vec![cells.into_iter().map(|(_, cell)| cell).collect()],
        }
    }

    #[async_trait]
    impl Session for Shop {
        async fn rows(
            &mut self,
            sql: &str,
            params: &[SqlParam],
        ) -> StudioResult<Vec<MaterializedResultSet>> {
            self.asked.push(sql.into());
            let text = |text: &str| CellValue::String(text.into());
            if sql.contains("sp_describe_first_result_set") {
                let mut described = MaterializedResultSet::default();
                for source in &self.source {
                    let row = one_row(vec![
                        ("name", text("id")),
                        ("source_database", source.map_or(CellValue::Null, text)),
                        ("source_schema", text("dbo")),
                        ("source_table", text("T")),
                        ("source_column", text("id")),
                    ]);
                    described.columns = row.columns;
                    described.rows.extend(row.rows);
                }
                return Ok(vec![described]);
            }
            if sql.contains("sys.objects") {
                let [SqlParam::String(name), _] = params else {
                    panic!("{params:?}");
                };
                let object = OBJECTS.iter().find(|(object, ..)| name.contains(object));
                return Ok(match object {
                    Some((_, kind, "")) => {
                        vec![one_row(vec![("", text(kind)), ("", CellValue::Null)])]
                    }
                    Some((_, kind, definition)) => {
                        vec![one_row(vec![("", text(kind)), ("", text(definition))])]
                    }
                    None => vec![MaterializedResultSet::default()],
                });
            }
            if sql.contains("sys.synonyms") {
                return Ok(vec![one_row(vec![("", text("[dbo].[T]"))])]);
            }
            let answer = match params {
                [] => text("shop"),
                [SqlParam::String(name)] => {
                    let any_case = self
                        .any_case
                        .ok_or_else(|| sqlly_core::StudioError::Other("no DB_ID".into()))?;
                    let same = name == "shop" || any_case && name.eq_ignore_ascii_case("shop");
                    CellValue::I64(same.into())
                }
                other => panic!("{other:?}"),
            };
            Ok(vec![one_row(vec![("", answer)])])
        }
    }

    /// What opening a row of `sql` comes to, and what the session was asked.
    async fn opened(
        source: &[Option<&'static str>],
        any_case: Option<bool>,
        sql: &str,
    ) -> (Result<TableTarget, DisplayMessage>, Vec<String>) {
        let mut session = Shop {
            source: source.to_vec(),
            any_case,
            asked: Vec::new(),
        };
        let cell = one_row(vec![("id", CellValue::I64(1))]);
        let request = RowEditOpenRequest {
            sql: sql.into(),
            result_set_index: 0,
            columns: vec![cell.columns[0].clone(); source.len()],
            row: vec![CellValue::I64(1); source.len()],
            chosen_keys: Vec::new(),
        };
        let found = resolve_provenance(&mut session, &request).await;
        (found.map(|found| found.target), session.asked)
    }

    /// Through the lookup every way of editing starts with.
    #[tokio::test]
    async fn only_rows_of_the_own_database_are_opened() {
        let there = Some("sales");
        for (what, source, sql) in [
            ("full name", vec![there], "SELECT id FROM sales.dbo.T"),
            ("view", vec![there], "SELECT id FROM dbo.view_there"),
            ("synonym", vec![there], "SELECT id FROM dbo.synonym_there"),
            (
                "join",
                vec![Some("shop"), there],
                "SELECT a.id, b.id FROM dbo.T a JOIN sales.dbo.T b ON a.id = b.id",
            ),
            ("no source named", vec![None], "SELECT id FROM sales.dbo.T"),
        ] {
            for any_case in [Some(true), Some(false), None] {
                let (found, _) = opened(&source, any_case, sql).await;
                let refused = found.expect_err(what);
                assert!(
                    refused.contains("another database, sales;"),
                    "{what}: {refused}"
                );
            }
        }
        let here = TableTarget {
            schema: "dbo".into(),
            table: "T".into(),
        };
        for (source, sql) in [
            (Some("shop"), "SELECT id FROM dbo.T"),
            (Some("shop"), "SELECT id FROM shop.dbo.T"),
            (Some("shop"), "SELECT id FROM dbo.view_here"),
            (None, "SELECT id FROM dbo.T"),
            (None, "SELECT id FROM shop.dbo.T"),
        ] {
            // Also on a server that cannot answer the second question.
            let (found, asked) = opened(&[source], None, sql).await;
            assert_eq!(found, Ok(here.clone()), "{sql}");
            assert!(!asked.iter().any(|sql| sql.contains("DB_ID")), "{asked:?}");
        }
        let shouted = "SELECT id FROM SHOP.dbo.T";
        for (any_case, editable) in [(Some(true), true), (Some(false), false), (None, false)] {
            let (found, _) = opened(&[None], any_case, shouted).await;
            assert_eq!(found.is_ok(), editable, "{any_case:?}");
        }
    }

    #[tokio::test]
    async fn rows_of_a_procedure_are_not_opened() {
        for sql in [
            "EXEC dbo.rows_of_t",
            "EXEC sp_executesql N'SELECT id FROM dbo.T'",
            "INSERT INTO #t EXEC dbo.rows_of_t; SELECT id FROM dbo.T",
        ] {
            let (found, _) = opened(&[Some("shop")], None, sql).await;
            let refused = found.unwrap_err();
            assert!(refused.contains("SELECT statement"), "{sql}: {refused}");
        }
    }

    /// The server names the table of both columns, but not that they are of
    /// two rows.
    #[tokio::test]
    async fn only_one_row_of_the_table_is_opened() {
        let here = Some("shop");
        for (sql, editable) in [
            (
                "SELECT a.id, b.id FROM dbo.T a JOIN dbo.T b ON b.id = a.x",
                false,
            ),
            ("SELECT a.id, b.id FROM T a, dbo.T b", false),
            (
                "SELECT a.id, b.id FROM dbo.T a JOIN dbo.view_here b ON 1 = 1",
                false,
            ),
            (
                "SELECT id, x FROM dbo.T UNION ALL SELECT id, x FROM dbo.U",
                false,
            ),
            ("SELECT * FROM dbo.view_twice", false),
            ("SELECT * FROM dbo.view_encrypted", false),
            (
                "SELECT TOP 5 t.id, t.x FROM dbo.T AS t WHERE id > 1 ORDER BY id",
                true,
            ),
            ("SELECT id, x FROM shop.dbo.T", true),
            ("SELECT id, x FROM shop..T", true),
            ("SELECT id, x FROM T WHERE id IN (SELECT x FROM T)", true),
            (
                "SELECT id, x FROM T WHERE id IN (SELECT x FROM T UNION SELECT 1)",
                true,
            ),
            (
                "SELECT id, x FROM T t WHERE EXISTS (SELECT 1 FROM T WHERE x = t.id)",
                true,
            ),
            (
                "SELECT t.id, t.x FROM dbo.T t JOIN dbo.U u ON u.id = t.id",
                true,
            ),
            ("SELECT * FROM dbo.view_here", true),
            (
                "SELECT t.id, t.x FROM dbo.T t JOIN archive.dbo.T a ON a.id = t.id",
                true,
            ),
            (
                "SELECT id, boss = (SELECT TOP (1) b.id FROM dbo.T b) FROM dbo.T",
                false,
            ),
            ("SELECT * FROM dbo.above", true),
            ("SELECT * FROM dbo.synonym_here", true),
            ("SELECT * FROM dbo.inline_here(1)", true),
        ] {
            let (found, _) = opened(&[here, here], Some(true), sql).await;
            match found {
                Ok(_) => assert!(editable, "{sql}"),
                Err(reason) => {
                    assert!(
                        !editable && reason.contains("for certain"),
                        "{sql}: {reason}"
                    );
                }
            }
        }
    }
}
