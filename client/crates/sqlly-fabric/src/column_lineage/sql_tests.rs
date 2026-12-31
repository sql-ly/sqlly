//! T-SQL lineage, case by case. Most cases are complaints about wrong or
//! missing lineage in other tools (see `plans/niches/fabric-lineage`).

use super::testkit::{Lab, into, links, unknowns};

fn wh() -> Lab {
    Lab::new()
        .warehouse("Wh")
        .lakehouse("Silver")
        .table("Wh.dbo.t", "id a b amt")
        .table("Wh.dbo.u", "id c d")
        .table("Wh.dbo.out", "x y")
}

fn view(sql: &str) -> Vec<String> {
    let g = wh()
        .sql("Wh", &[&format!("CREATE VIEW dbo.v AS {sql}")])
        .build();
    assert_eq!(unknowns(&g), Vec::<String>::new(), "{sql}");
    into(&g, "Wh.dbo.v")
}

fn proc(sql: &str) -> (Vec<String>, Vec<String>) {
    let g = wh()
        .sql(
            "Wh",
            &[&format!("CREATE PROCEDURE dbo.p AS\nBEGIN\n{sql}\nEND")],
        )
        .build();
    (into(&g, "Wh.dbo.out"), unknowns(&g))
}

#[test]
fn a_view_links_each_output_to_its_column() {
    assert_eq!(
        view(
            "SELECT t.a, UPPER(t.b) AS big, SUM(amt) AS total FROM dbo.t AS t WHERE id > 1 GROUP BY t.a, t.b"
        ),
        [
            "Wh.dbo.t.a > (rows) group_by",
            "Wh.dbo.t.a > a identity",
            "Wh.dbo.t.amt > total aggregation",
            "Wh.dbo.t.b > (rows) group_by",
            "Wh.dbo.t.b > big transformation",
            "Wh.dbo.t.id > (rows) filter",
        ]
    );
}

#[test]
fn star_through_a_cte_and_a_subquery_reaches_the_table() {
    assert_eq!(
        view(
            "WITH s AS (SELECT * FROM dbo.t), r AS (SELECT * FROM s) SELECT a FROM (SELECT * FROM r) q"
        ),
        ["Wh.dbo.t.a > a identity"]
    );
}

#[test]
fn star_over_unknown_columns_is_one_pass_not_a_guess() {
    let g = wh()
        .sql("Wh", &["CREATE VIEW dbo.v AS SELECT * FROM Silver.dbo.raw"])
        .build();
    assert_eq!(links(&g), ["Silver.dbo.raw.* > Wh.dbo.v parsed"]);
}

#[test]
fn a_cte_hides_a_table_only_by_its_bare_name() {
    assert_eq!(
        view("WITH t AS (SELECT c AS a FROM dbo.u) SELECT t.a, r.b FROM t CROSS JOIN dbo.t AS r"),
        ["Wh.dbo.t.b > b identity", "Wh.dbo.u.c > a identity"]
    );
}

#[test]
fn an_ambiguous_column_is_unknown_with_its_candidates() {
    let g = wh()
        .sql(
            "Wh",
            &["CREATE VIEW dbo.v AS SELECT note FROM Silver.dbo.r1 JOIN Silver.dbo.r2 ON r1.k = r2.k"],
        )
        .build();
    assert_eq!(unknowns(&g), ["ambiguous: note"]);
    assert_eq!(g.unknowns[0].candidates.len(), 2);
    assert!(into(&g, "Wh.dbo.v").iter().all(|l| l.contains("(rows)")));
}

#[test]
fn one_known_table_that_lists_the_name_wins_over_an_unknown_one_that_might() {
    let g = wh()
        .sql(
            "Wh",
            &["CREATE VIEW dbo.v AS SELECT amt FROM dbo.t JOIN Silver.dbo.r ON t.id = r.k"],
        )
        .build();
    assert!(into(&g, "Wh.dbo.v").contains(&"Wh.dbo.t.amt > amt identity".to_string()));
}

#[test]
fn insert_maps_by_position_and_not_by_name() {
    assert_eq!(
        proc("INSERT INTO dbo.out (y, x) SELECT a, b FROM dbo.t"),
        (
            vec![
                "Wh.dbo.t.a > y identity".to_string(),
                "Wh.dbo.t.b > x identity".into()
            ],
            vec![]
        )
    );
    // No column list: the table's own order.
    assert_eq!(
        proc("INSERT INTO dbo.out SELECT a, b FROM dbo.t").0,
        ["Wh.dbo.t.a > x identity", "Wh.dbo.t.b > y identity"]
    );
}

#[test]
fn an_insert_into_a_table_of_unknown_columns_says_so() {
    let g = wh()
        .sql(
            "Wh",
            &["CREATE PROC dbo.p AS INSERT INTO dbo.other SELECT a FROM dbo.t"],
        )
        .build();
    assert_eq!(links(&g), Vec::<String>::new());
    assert_eq!(unknowns(&g), ["columns_not_known: INSERT INTO dbo.other"]);
}

#[test]
fn union_takes_names_from_the_first_branch() {
    assert_eq!(
        view("SELECT a AS n FROM dbo.t UNION ALL SELECT c FROM dbo.u"),
        ["Wh.dbo.t.a > n identity", "Wh.dbo.u.c > n identity"]
    );
}

#[test]
fn merge_keeps_every_branch_and_its_expressions() {
    let (found, open) = proc(
        "MERGE INTO dbo.out AS o
         USING (SELECT id, COALESCE(a, b) AS v, amt FROM dbo.t WHERE amt > 0) AS s
         ON o.x = s.id
         WHEN MATCHED AND s.amt > 5 THEN UPDATE SET y = CASE WHEN s.amt > 9 THEN s.v ELSE o.y END
         WHEN NOT MATCHED THEN INSERT (x, y) VALUES (s.id, CAST(s.v AS varchar(9)));",
    );
    assert_eq!(open, Vec::<String>::new());
    for want in [
        "Wh.dbo.t.a > y transformation",
        "Wh.dbo.t.b > y transformation",
        "Wh.dbo.t.amt > y conditional",
        "Wh.dbo.t.id > x identity",
        "Wh.dbo.t.id > (rows) join",
        "Wh.dbo.t.amt > (rows) filter",
    ] {
        assert!(found.iter().any(|l| l == want), "{want} in {found:#?}");
    }
}

#[test]
fn a_procedure_without_semicolons_is_read_statement_by_statement() {
    let (found, open) = proc(
        "SET NOCOUNT ON
         DECLARE @n int = 1, @s varchar(20)
         SELECT id, a INTO #w FROM dbo.t WHERE b = 'x'
         IF @n > 0
         BEGIN
             UPDATE #w SET a = u.c FROM #w JOIN dbo.u AS u ON u.id = #w.id
         END
         ELSE
             DELETE FROM #w WHERE a IS NULL
         WHILE @n < 3
         BEGIN
             SET @n = @n + 1
         END
         INSERT INTO dbo.out (x, y)
         SELECT w.id, CASE WHEN w.a = 'q' THEN 1 ELSE 2 END FROM #w AS w
         DROP TABLE #w",
    );
    assert_eq!(open, Vec::<String>::new());
    for want in [
        "Wh.dbo.t.id > x identity",
        "Wh.dbo.t.a > y conditional",
        "Wh.dbo.u.c > y conditional",
        "Wh.dbo.t.b > (rows) filter",
    ] {
        assert!(found.iter().any(|l| l == want), "{want} in {found:#?}");
    }
}

#[test]
fn a_reused_temp_table_name_starts_afresh() {
    let (found, _) = proc(
        "SELECT a AS k INTO #w FROM dbo.t
         DROP TABLE #w
         SELECT c AS k INTO #w FROM dbo.u
         INSERT INTO dbo.out (x) SELECT k FROM #w",
    );
    assert_eq!(found, ["Wh.dbo.u.c > x identity"]);
}

#[test]
fn a_target_the_script_also_reads_is_still_a_target() {
    let (found, _) = proc(
        "INSERT INTO dbo.out (x) SELECT a FROM dbo.t
         INSERT INTO dbo.out (y) SELECT x FROM dbo.out",
    );
    assert_eq!(
        found,
        ["Wh.dbo.out.x > y identity", "Wh.dbo.t.a > x identity"]
    );
}

#[test]
fn update_by_alias_writes_the_table_behind_it() {
    let (found, open) =
        proc("UPDATE o SET o.y = t.amt * 2 FROM dbo.out AS o INNER JOIN dbo.t AS t ON t.id = o.x");
    assert_eq!(open, Vec::<String>::new());
    assert!(
        found.contains(&"Wh.dbo.t.amt > y transformation".to_string()),
        "{found:?}"
    );
}

#[test]
fn a_variable_carries_its_column() {
    let (found, _) = proc(
        "DECLARE @m int
         SELECT @m = MAX(amt) FROM dbo.t
         INSERT INTO dbo.out (x) SELECT @m",
    );
    assert_eq!(found, ["Wh.dbo.t.amt > x aggregation"]);
}

#[test]
fn dynamic_sql_is_unknown_and_remembers_what_it_mentions() {
    let g = wh()
        .sql(
            "Wh",
            &["CREATE PROC dbo.p @s sysname AS BEGIN DECLARE @q nvarchar(max) = 'SELECT amt FROM ' + @s EXEC(@q) EXEC sp_executesql @q END"],
        )
        .build();
    assert_eq!(links(&g), Vec::<String>::new());
    assert_eq!(g.unknowns.len(), 2, "{:?}", unknowns(&g));
    for u in &g.unknowns {
        assert_eq!(u.reason.id(), "dynamic");
        assert!(u.mentions.contains("amt"), "{:?}", u.mentions);
    }
}

#[test]
fn create_table_as_and_views_on_views_chain() {
    let g = wh()
        .sql(
            "Wh",
            &[
                // Later in name and in file order than what it reads.
                "CREATE VIEW dbo.a_top AS SELECT total FROM dbo.z_base",
                "CREATE VIEW dbo.z_base AS SELECT id, SUM(amt) AS total FROM dbo.t GROUP BY id",
                "CREATE PROC dbo.p AS CREATE TABLE dbo.copy AS SELECT * FROM dbo.a_top",
            ],
        )
        .build();
    assert_eq!(unknowns(&g), Vec::<String>::new());
    assert_eq!(
        into(&g, "Wh.dbo.a_top"),
        ["Wh.dbo.z_base.total > total identity"]
    );
    assert_eq!(
        into(&g, "Wh.dbo.copy"),
        ["Wh.dbo.a_top.total > total identity"]
    );
}

#[test]
fn fabric_only_syntax_is_read() {
    assert_eq!(
        view("SELECT a, ROW_NUMBER() OVER (PARTITION BY b ORDER BY id) AS rn FROM dbo.t QUALIFY ROW_NUMBER() OVER (PARTITION BY b ORDER BY id) = 1")
            .iter()
            .filter(|l| l.contains("> a ") || l.contains("> rn "))
            .cloned()
            .collect::<Vec<_>>(),
        [
            "Wh.dbo.t.a > a identity",
            "Wh.dbo.t.b > rn window",
            "Wh.dbo.t.id > rn window"
        ]
    );
    assert_eq!(
        view("SELECT a, SUM(amt) AS s FROM dbo.t GROUP BY ALL"),
        [
            "Wh.dbo.t.a > (rows) group_by",
            "Wh.dbo.t.a > a identity",
            "Wh.dbo.t.amt > s aggregation"
        ]
    );
}

#[test]
fn a_view_with_a_column_list_uses_it() {
    let g = wh()
        .sql(
            "Wh",
            &["CREATE OR ALTER VIEW [dbo].[v] ([First One], n) AS SELECT a, b FROM t"],
        )
        .build();
    assert_eq!(
        into(&g, "Wh.dbo.v"),
        ["Wh.dbo.t.a > First One identity", "Wh.dbo.t.b > n identity"]
    );
}

#[test]
fn comments_and_strings_do_not_hide_code() {
    assert_eq!(
        view("SELECT a -- , b\n , '--' AS dash /* , id */ FROM dbo.t"),
        ["Wh.dbo.t.a > a identity"]
    );
}

#[test]
fn a_correlated_subquery_reads_the_outer_row() {
    let got =
        view("SELECT (SELECT MAX(u.d) FROM dbo.u AS u WHERE u.id = t.id) AS m FROM dbo.t AS t");
    assert!(
        got.contains(&"Wh.dbo.u.d > m aggregation".to_string()),
        "{got:?}"
    );
    assert!(
        got.contains(&"Wh.dbo.t.id > m filter".to_string()),
        "{got:?}"
    );
}

#[test]
fn an_inline_table_function_is_read_like_a_view() {
    let g = wh()
        .sql(
            "Wh",
            &[
                "CREATE FUNCTION dbo.f(@d int) RETURNS TABLE AS RETURN (SELECT id AS k, amt FROM dbo.t WHERE id = @d)",
                "CREATE VIEW dbo.v AS SELECT f.amt FROM dbo.f(1) AS f",
            ],
        )
        .build();
    assert_eq!(unknowns(&g), Vec::<String>::new());
    assert_eq!(into(&g, "Wh.dbo.v"), ["Wh.dbo.f.amt > amt identity"]);
    assert!(into(&g, "Wh.dbo.f").contains(&"Wh.dbo.t.id > k identity".to_string()));
}

#[test]
fn another_database_is_found_by_name_in_the_same_workspace() {
    let g = wh()
        .table("Silver.dbo.orders", "OrderId Total")
        .sql(
            "Wh",
            &["CREATE VIEW dbo.v AS SELECT Total FROM Silver.dbo.orders"],
        )
        .build();
    assert_eq!(
        into(&g, "Wh.dbo.v"),
        ["Silver.dbo.orders.Total > Total identity"]
    );
}

#[test]
fn a_column_nobody_has_is_reported() {
    let g = wh()
        .sql("Wh", &["CREATE VIEW dbo.v AS SELECT gone FROM dbo.t"])
        .build();
    assert_eq!(unknowns(&g), ["column_not_found: gone"]);
}

#[test]
fn a_definition_that_may_not_be_read_is_not_an_empty_one() {
    let g = wh().module("Wh", "secret", None).build();
    assert_eq!(unknowns(&g), ["not_readable: dbo.secret"]);
}

#[test]
fn sql_that_does_not_parse_is_kept_with_its_names() {
    let g = wh()
        .sql(
            "Wh",
            &["CREATE VIEW dbo.v AS SELECT a FROM dbo.t WHERE )( amt"],
        )
        .build();
    assert!(
        unknowns(&g)[0].starts_with("not_parsed"),
        "{:?}",
        unknowns(&g)
    );
    assert!(g.unknowns[0].mentions.contains("amt"));
}

#[test]
fn odd_sql_never_panics() {
    for s in [
        "",
        "CREATE VIEW",
        "CREATE VIEW dbo.",
        "CREATE PROC p AS",
        "CREATE PROC p AS BEGIN IF",
        "CREATE PROC p AS MERGE",
        "CREATE FUNCTION f() RETURNS TABLE AS RETURN",
        "GO\nGO",
        "'",
        "/*",
        "CREATE PROC p AS WITH a AS (",
        "CREATE PROC p AS DECLARE @t TABLE (",
        "é ü [",
    ] {
        wh().sql("Wh", &[s]).build();
    }
    let deep = format!(
        "CREATE VIEW v AS SELECT {}1{}",
        "(".repeat(3000),
        ")".repeat(3000)
    );
    wh().sql("Wh", &[&deep]).build();
}

#[test]
fn a_whole_procedure_on_one_line_is_still_split() {
    let g = wh()
        .sql(
            "Wh",
            &[
                "CREATE PROC dbo.q AS SELECT 1 AS one",
                "CREATE PROC dbo.p AS BEGIN IF 1 = 1 BEGIN PRINT CASE WHEN 1 = 1 THEN 'a' END EXEC dbo.q END INSERT INTO dbo.out (x) SELECT a FROM dbo.t END",
            ],
        )
        .build();
    assert_eq!(unknowns(&g), Vec::<String>::new());
    assert_eq!(g.calls.len(), 1);
    assert_eq!(into(&g, "Wh.dbo.out"), ["Wh.dbo.t.a > x identity"]);
}
