use sqlly_intel::intellisense::{CompletionCatalog, CompletionObject};
use sqlly_lang::sqlmodel::DatabaseType;

use super::lex::sql_equivalent;
use super::parse::{parse_select, split_view_definition};
use super::*;
use crate::grid_filter_builder::BuilderOp;
use crate::query_builder_model::{
    Aggregate, EXPRESSION_TABLE, JoinKind, QueryBuilderState, SortDir,
};

const ENGINES: [DatabaseType; 4] = [
    DatabaseType::SqlServer,
    DatabaseType::Postgres,
    DatabaseType::MySql,
    DatabaseType::Sqlite,
];

/// The sample schema, spelled the way each engine's catalog reports it.
fn catalog(db: DatabaseType) -> CompletionCatalog {
    let (schema, lower) = match db {
        DatabaseType::SqlServer => ("dbo", false),
        DatabaseType::Postgres => ("public", true),
        DatabaseType::MySql => ("shop", false),
        _ => ("main", false),
    };
    let name = |n: &str| {
        if lower {
            n.to_lowercase()
        } else {
            n.to_string()
        }
    };
    let cols = |c: &[&str]| c.iter().map(|c| name(c)).collect::<Vec<_>>();
    CompletionCatalog {
        objects: vec![
            CompletionObject::table(schema, name("Customers"), cols(&["Id", "Name", "City"])),
            CompletionObject::table(
                schema,
                name("Orders"),
                cols(&["Id", "CustomerId", "Total", "Status", "Region"]),
            ),
            CompletionObject::table(schema, name("Products"), cols(&["Id", "Sku", "Price"])),
        ],
        ..Default::default()
    }
}

/// Quote a name the way the engine does (so one test body serves all four).
fn q(db: DatabaseType, name: &str) -> String {
    db.quote_identifier(name)
}

/// Read `sql`, regenerate it, and check the regenerated SQL reads back to
/// the same model (a fixed point). Returns the regenerated SQL.
fn round_trip(db: DatabaseType, sql: &str) -> (QueryBuilderState, String) {
    let catalog = catalog(db);
    let parsed = parse_select(sql, db, &catalog)
        .unwrap_or_else(|e| panic!("{db:?}: {sql}\nunsupported: {e:?}"));
    let out = parsed
        .state
        .to_sql(db)
        .unwrap_or_else(|e| panic!("{db:?}: {sql}\nbuild error: {e:?}"));
    let again = parse_select(&out, db, &catalog)
        .unwrap_or_else(|e| panic!("{db:?}: reparse {out}\nunsupported: {e:?}"));
    assert_eq!(
        again.state.to_sql(db).as_deref(),
        Ok(out.as_str()),
        "{db:?}: not a fixed point"
    );
    (parsed.state, out)
}

fn assert_equivalent(db: DatabaseType, actual: &str, expected: &str) {
    assert!(
        sql_equivalent(db, actual, expected),
        "{db:?}\nactual:   {actual}\nexpected: {expected}"
    );
}

fn unsupported(db: DatabaseType, sql: &str) -> Unsupported {
    match parse_select(sql, db, &catalog(db)) {
        Err(e) => e,
        Ok(parsed) => panic!("{db:?}: expected unsupported, read {:?}", parsed.state),
    }
}

/// `Customers` / `Orders` / … in each engine's catalog spelling.
fn t(db: DatabaseType, name: &str) -> String {
    if db == DatabaseType::Postgres {
        name.to_lowercase()
    } else {
        name.to_string()
    }
}

// ── Round trips per construct and dialect ──────────────────────────────

#[test]
fn tables_aliases_and_columns_round_trip() {
    for db in ENGINES {
        let (c, n, id) = (t(db, "Customers"), t(db, "Name"), t(db, "Id"));
        let sql = format!(
            "SELECT c.{id}, c.{n} AS {cn} FROM {cust} AS c",
            cn = q(db, "CustomerName"),
            cust = q(db, &c),
        );
        let (state, out) = round_trip(db, &sql);
        assert_eq!(state.tables.len(), 1);
        assert_eq!(state.tables[0].alias, "c");
        assert_eq!(
            state.tables[0].columns.len(),
            3,
            "catalog columns on the card"
        );
        assert_eq!(state.columns.len(), 2);
        assert!(state.columns.iter().all(|c| c.expression.is_none()));
        assert_eq!(state.columns[1].alias.as_deref(), Some("CustomerName"));
        assert_equivalent(
            db,
            &out,
            &format!(
                "SELECT {c_}.{id_}, {c_}.{n_} AS {cn} FROM {cust} AS {c_}",
                c_ = q(db, "c"),
                id_ = q(db, &id),
                n_ = q(db, &n),
                cn = q(db, "CustomerName"),
                cust = q(db, &c),
            ),
        );
    }
}

#[test]
fn schema_qualified_and_unaliased_tables_round_trip() {
    for db in ENGINES {
        let schema = match db {
            DatabaseType::SqlServer => "dbo",
            DatabaseType::Postgres => "public",
            DatabaseType::MySql => "shop",
            _ => "main",
        };
        let (c, n) = (t(db, "Customers"), t(db, "Name"));
        let sql = format!("SELECT {c}.{n} FROM {schema}.{c}");
        let (state, out) = round_trip(db, &sql);
        assert_eq!(state.tables[0].schema, schema);
        assert_eq!(
            state.tables[0].alias, c,
            "an unaliased table is named by itself"
        );
        assert_eq!(state.columns[0].table, 0);
        assert_equivalent(
            db,
            &out,
            &format!(
                "SELECT {a}.{n_} FROM {s}.{a} AS {a}",
                a = q(db, &c),
                n_ = q(db, &n),
                s = q(db, schema)
            ),
        );
    }
}

#[test]
fn every_join_kind_round_trips() {
    for db in ENGINES {
        for (kw, kind) in [
            ("JOIN", JoinKind::Inner),
            ("INNER JOIN", JoinKind::Inner),
            ("LEFT JOIN", JoinKind::Left),
            ("LEFT OUTER JOIN", JoinKind::Left),
            ("RIGHT JOIN", JoinKind::Right),
            ("FULL OUTER JOIN", JoinKind::Full),
        ] {
            if kind == JoinKind::Full && db == DatabaseType::MySql {
                continue; // MySQL has no FULL JOIN to read.
            }
            let sql = format!(
                "SELECT c.{n}, o.{tot} FROM {cust} c {kw} {ord} o ON o.{cid} = c.{id}",
                n = t(db, "Name"),
                tot = t(db, "Total"),
                cust = t(db, "Customers"),
                ord = t(db, "Orders"),
                cid = t(db, "CustomerId"),
                id = t(db, "Id"),
            );
            let (state, out) = round_trip(db, &sql);
            assert_eq!(state.joins.len(), 1, "{db:?} {kw}");
            let j = &state.joins[0];
            assert_eq!(j.kind, kind, "{db:?} {kw}");
            assert!(j.on_sql.is_none(), "a single equality is a native join");
            assert_eq!((j.from, j.to), (1, 0));
            let keyword = match kind {
                JoinKind::Inner => "INNER JOIN",
                JoinKind::Left => "LEFT JOIN",
                JoinKind::Right => "RIGHT JOIN",
                JoinKind::Full => "FULL JOIN",
            };
            assert_equivalent(
                db,
                &out,
                &format!(
                    "SELECT {c}.{n}, {o}.{tot} FROM {cust} AS {c} {keyword} {ord} AS {o} ON {o}.{cid} = {c}.{id}",
                    c = q(db, "c"),
                    o = q(db, "o"),
                    n = q(db, &t(db, "Name")),
                    tot = q(db, &t(db, "Total")),
                    cust = q(db, &t(db, "Customers")),
                    ord = q(db, &t(db, "Orders")),
                    cid = q(db, &t(db, "CustomerId")),
                    id = q(db, &t(db, "Id")),
                ),
            );
        }
    }
}

#[test]
fn compound_join_condition_is_kept_as_written() {
    for db in ENGINES {
        let sql = format!(
            "SELECT c.{n} FROM {cust} c LEFT JOIN {ord} o ON o.{cid} = c.{id} AND o.{st} = 'open' JOIN {prod} p ON p.{id} = o.{id}",
            n = t(db, "Name"),
            cust = t(db, "Customers"),
            ord = t(db, "Orders"),
            prod = t(db, "Products"),
            cid = t(db, "CustomerId"),
            id = t(db, "Id"),
            st = t(db, "Status"),
        );
        let (state, out) = round_trip(db, &sql);
        assert_eq!(state.tables.len(), 3);
        assert_eq!(state.joins.len(), 2);
        let compound = &state.joins[0];
        assert_eq!((compound.from, compound.to), (0, 1));
        assert_eq!(compound.kind, JoinKind::Left);
        assert_eq!(
            compound.on_sql.as_deref(),
            Some(
                format!(
                    "o.{} = c.{} AND o.{} = 'open'",
                    t(db, "CustomerId"),
                    t(db, "Id"),
                    t(db, "Status")
                )
                .as_str()
            )
        );
        assert!(state.joins[1].on_sql.is_none());
        assert!(
            out.contains(&format!(
                "LEFT JOIN {} AS {} ON o.{} = c.{} AND o.{} = 'open' INNER JOIN",
                q(db, &t(db, "Orders")),
                q(db, "o"),
                t(db, "CustomerId"),
                t(db, "Id"),
                t(db, "Status")
            )),
            "{out}"
        );
    }
}

#[test]
fn calculated_columns_and_window_functions_are_kept() {
    for db in ENGINES {
        let sql = format!(
            "SELECT o.{tot} * 1.2 AS gross, CASE WHEN o.{tot} > 100 THEN 'big' ELSE 'small' END size_band, ROW_NUMBER() OVER (ORDER BY o.{tot} DESC) AS rn FROM {ord} o",
            tot = t(db, "Total"),
            ord = t(db, "Orders"),
        );
        let (state, out) = round_trip(db, &sql);
        assert_eq!(state.columns.len(), 3);
        for col in &state.columns {
            assert!(col.expression.is_some());
            assert_eq!(col.table, EXPRESSION_TABLE);
        }
        assert_eq!(state.columns[1].alias.as_deref(), Some("size_band"));
        assert_equivalent(
            db,
            &out,
            &format!(
                "SELECT o.{tot} * 1.2 AS {g}, CASE WHEN o.{tot} > 100 THEN 'big' ELSE 'small' END AS {sb}, ROW_NUMBER() OVER (ORDER BY o.{tot} DESC) AS {rn} FROM {ord} AS {o}",
                tot = t(db, "Total"),
                g = q(db, "gross"),
                sb = q(db, "size_band"),
                rn = q(db, "rn"),
                ord = q(db, &t(db, "Orders")),
                o = q(db, "o"),
            ),
        );
    }
}

#[test]
fn star_and_qualified_star_are_expressions() {
    for db in ENGINES {
        let sql = format!(
            "SELECT c.*, o.{tot} FROM {cust} c JOIN {ord} o ON o.{cid} = c.{id}",
            tot = t(db, "Total"),
            cust = t(db, "Customers"),
            ord = t(db, "Orders"),
            cid = t(db, "CustomerId"),
            id = t(db, "Id"),
        );
        let (state, out) = round_trip(db, &sql);
        assert_eq!(state.columns[0].expression.as_deref(), Some("c.*"));
        assert!(out.starts_with("SELECT c.*, "), "{out}");
    }
}

#[test]
fn where_conditions_become_filter_rows_when_exact() {
    for db in ENGINES {
        let sql = format!(
            "SELECT o.{id} FROM {ord} o WHERE o.{tot} >= 10 AND o.{st} IS NOT NULL AND o.{tot} BETWEEN 1 AND 500 AND o.{id} IN (1, 2, 3) AND o.{reg} <> -4",
            id = t(db, "Id"),
            tot = t(db, "Total"),
            st = t(db, "Status"),
            reg = t(db, "Region"),
            ord = t(db, "Orders"),
        );
        let (state, out) = round_trip(db, &sql);
        let ops: Vec<BuilderOp> = state.conditions.iter().map(|c| c.op).collect();
        assert_eq!(
            ops,
            vec![
                BuilderOp::Ge,
                BuilderOp::IsNotNull,
                BuilderOp::Between,
                BuilderOp::In,
                BuilderOp::Ne
            ],
            "{db:?}"
        );
        assert!(state.where_raw.is_empty(), "{:?}", state.where_raw);
        assert_eq!(state.conditions[3].a, "1, 2, 3");
        assert_eq!(state.conditions[4].a, "-4");
        let o = q(db, "o");
        assert_equivalent(
            db,
            &out,
            &format!(
                "SELECT {o}.{id} FROM {ord} AS {o} WHERE {o}.{tot} >= 10 AND {o}.{st} IS NOT NULL AND {o}.{tot} BETWEEN 1 AND 500 AND {o}.{id} IN (1, 2, 3) AND {o}.{reg} <> -4",
                id = q(db, &t(db, "Id")),
                tot = q(db, &t(db, "Total")),
                st = q(db, &t(db, "Status")),
                reg = q(db, &t(db, "Region")),
                ord = q(db, &t(db, "Orders")),
            ),
        );
    }
}

#[test]
fn string_filters_only_become_rows_when_the_literal_matches_exactly() {
    // SQL Server's builder writes N'…'; a plain '…' in the view stays as
    // written so its meaning (varchar vs nvarchar comparison) can't drift.
    let db = DatabaseType::SqlServer;
    let (state, out) = round_trip(
        db,
        "SELECT c.Name FROM Customers c WHERE c.City = 'Oslo' AND c.Name LIKE N'%ann%'",
    );
    assert_eq!(state.where_raw, vec!["c.City = 'Oslo'".to_string()]);
    assert_eq!(state.conditions.len(), 1);
    assert_eq!(state.conditions[0].op, BuilderOp::Contains);
    assert_eq!(state.conditions[0].a, "ann");
    assert_equivalent(
        db,
        &out,
        "SELECT [c].[Name] FROM [Customers] AS [c] WHERE [c].[Name] LIKE N'%ann%' AND c.City = 'Oslo'",
    );

    for db in [
        DatabaseType::Postgres,
        DatabaseType::MySql,
        DatabaseType::Sqlite,
    ] {
        let sql = format!(
            "SELECT c.{n} FROM {cust} c WHERE c.{city} = 'Oslo' AND c.{n} LIKE 'Jo%' AND c.{n} NOT LIKE '%x%'",
            n = t(db, "Name"),
            city = t(db, "City"),
            cust = t(db, "Customers"),
        );
        let (state, _) = round_trip(db, &sql);
        let ops: Vec<BuilderOp> = state.conditions.iter().map(|c| c.op).collect();
        assert_eq!(
            ops,
            vec![BuilderOp::Is, BuilderOp::BeginsWith, BuilderOp::NotContains],
            "{db:?}"
        );
        assert!(state.where_raw.is_empty());
    }
}

#[test]
fn where_with_top_level_or_is_kept_whole_and_parenthesized_when_combined() {
    for db in ENGINES {
        let sql = format!(
            "SELECT c.{n} FROM {cust} c WHERE c.{city} = 'Oslo' OR c.{city} = 'Bergen'",
            n = t(db, "Name"),
            city = t(db, "City"),
            cust = t(db, "Customers"),
        );
        let (mut state, out) = round_trip(db, &sql);
        assert!(state.conditions.is_empty());
        assert_eq!(state.where_raw.len(), 1);
        assert!(
            out.ends_with(
                "WHERE c.City = 'Oslo' OR c.City = 'Bergen'"
                    .replace("City", &t(db, "City"))
                    .as_str()
            ),
            "{out}"
        );
        // Adding a filter row next to it must not change the OR's meaning.
        state
            .conditions
            .push(crate::query_builder_model::Condition {
                table: 0,
                column: t(db, "Name"),
                op: BuilderOp::IsNotNull,
                a: String::new(),
                b: String::new(),
            });
        let combined = state.to_sql(db).expect("sql");
        assert!(
            combined.contains(&format!(
                "IS NOT NULL AND (c.{city} = 'Oslo' OR c.{city} = 'Bergen')",
                city = t(db, "City")
            )),
            "{combined}"
        );
    }
}

#[test]
fn group_by_having_and_aggregates_round_trip() {
    for db in ENGINES {
        let sql = format!(
            "SELECT c.{city}, COUNT(*) AS n, SUM(o.{tot}) AS total, MAX(o.{tot}) FROM {cust} c JOIN {ord} o ON o.{cid} = c.{id} GROUP BY c.{city} HAVING SUM(o.{tot}) > 1000",
            city = t(db, "City"),
            tot = t(db, "Total"),
            cust = t(db, "Customers"),
            ord = t(db, "Orders"),
            cid = t(db, "CustomerId"),
            id = t(db, "Id"),
        );
        let (state, out) = round_trip(db, &sql);
        let aggs: Vec<Aggregate> = state.columns.iter().map(|c| c.aggregate).collect();
        assert_eq!(
            aggs,
            vec![
                Aggregate::None,
                Aggregate::Count,
                Aggregate::Sum,
                Aggregate::Max
            ]
        );
        assert_eq!(state.group_by, vec![(0, t(db, "City"))]);
        assert_eq!(
            state.having.as_deref(),
            Some(format!("SUM(o.{}) > 1000", t(db, "Total")).as_str())
        );
        assert!(
            out.ends_with(&format!(
                "GROUP BY {}.{} HAVING SUM(o.{}) > 1000",
                q(db, "c"),
                q(db, &t(db, "City")),
                t(db, "Total")
            )),
            "{out}"
        );
    }
}

#[test]
fn group_by_expression_is_kept() {
    for db in ENGINES {
        let sql = format!(
            "SELECT UPPER(c.{city}) AS city_upper, COUNT(*) AS n FROM {cust} c GROUP BY UPPER(c.{city})",
            city = t(db, "City"),
            cust = t(db, "Customers"),
        );
        let (state, out) = round_trip(db, &sql);
        assert!(state.group_by.is_empty());
        assert_eq!(
            state.group_by_raw,
            vec![format!("UPPER(c.{})", t(db, "City"))]
        );
        assert!(
            out.ends_with(&format!("GROUP BY UPPER(c.{})", t(db, "City"))),
            "{out}"
        );
    }
}

#[test]
fn order_by_columns_and_expressions_keep_their_order() {
    for db in ENGINES {
        let sql = format!(
            "SELECT c.{n}, c.{city} FROM {cust} c ORDER BY c.{city} DESC, LOWER(c.{n}), 1 ASC",
            n = t(db, "Name"),
            city = t(db, "City"),
            cust = t(db, "Customers"),
        );
        let (state, out) = round_trip(db, &sql);
        assert_eq!(state.order_by.len(), 3);
        assert!(state.order_by[0].expression.is_none());
        assert_eq!(state.order_by[0].dir, SortDir::Desc);
        assert_eq!(
            state.order_by[1].expression.as_deref(),
            Some(format!("LOWER(c.{})", t(db, "Name")).as_str())
        );
        assert_eq!(state.order_by[2].expression.as_deref(), Some("1"));
        assert!(
            out.ends_with(&format!(
                "ORDER BY {}.{} DESC, LOWER(c.{}) ASC, 1 ASC",
                q(db, "c"),
                q(db, &t(db, "City")),
                t(db, "Name")
            )),
            "{out}"
        );
    }
}

#[test]
fn order_by_an_aggregated_column_stays_an_expression() {
    // The builder sorts a selected column by its alias; for an aggregated
    // selection that alias means SUM(x), not x.
    let db = DatabaseType::Postgres;
    let (state, _) = round_trip(
        db,
        "SELECT o.region, SUM(o.total) AS total FROM orders o GROUP BY o.region ORDER BY o.region",
    );
    assert!(state.order_by[0].expression.is_none());
    let (state, out) = round_trip(
        db,
        "SELECT SUM(o.total) AS s, o.total FROM orders o GROUP BY o.total ORDER BY o.total",
    );
    assert_eq!(state.order_by[0].expression.as_deref(), Some("o.total"));
    assert!(out.ends_with("ORDER BY o.total ASC"), "{out}");
}

#[test]
fn distinct_and_row_limits_round_trip() {
    let (state, out) = round_trip(
        DatabaseType::SqlServer,
        "SELECT DISTINCT TOP 25 c.Name FROM dbo.Customers c ORDER BY c.Name",
    );
    assert!(state.distinct);
    assert_eq!(state.limit, Some(25));
    assert_equivalent(
        DatabaseType::SqlServer,
        &out,
        "SELECT DISTINCT TOP (25) [c].[Name] FROM [dbo].[Customers] AS [c] ORDER BY [c].[Name] ASC",
    );
    let (state, _) = round_trip(
        DatabaseType::SqlServer,
        "SELECT TOP (5) c.Name FROM Customers c",
    );
    assert_eq!(state.limit, Some(5));
    for db in [
        DatabaseType::Postgres,
        DatabaseType::MySql,
        DatabaseType::Sqlite,
    ] {
        let sql = format!(
            "SELECT DISTINCT c.{n} FROM {cust} c LIMIT 10",
            n = t(db, "Name"),
            cust = t(db, "Customers")
        );
        let (state, out) = round_trip(db, &sql);
        assert!(state.distinct);
        assert_eq!(state.limit, Some(10));
        assert!(out.ends_with(" LIMIT 10"), "{out}");
    }
    let (state, out) = round_trip(
        DatabaseType::Postgres,
        "SELECT c.name FROM customers c FETCH FIRST 3 ROWS ONLY",
    );
    assert_eq!(state.limit, Some(3));
    assert!(out.ends_with(" LIMIT 3"), "{out}");
}

#[test]
fn bare_columns_resolve_through_the_catalog() {
    for db in ENGINES {
        let sql = format!(
            "SELECT {n}, {tot} FROM {cust} c JOIN {ord} o ON o.{cid} = c.{id}",
            n = t(db, "Name"),
            tot = t(db, "Total"),
            cust = t(db, "Customers"),
            ord = t(db, "Orders"),
            cid = t(db, "CustomerId"),
            id = t(db, "Id"),
        );
        let (state, _) = round_trip(db, &sql);
        assert_eq!((state.columns[0].table, state.columns[1].table), (0, 1));
    }
    // Without a catalog the same names stay as written rather than guessed.
    let parsed = parse_select(
        "SELECT Name FROM Customers c JOIN Orders o ON o.CustomerId = c.Id",
        DatabaseType::SqlServer,
        &CompletionCatalog::default(),
    )
    .expect("read");
    assert_eq!(parsed.state.columns[0].expression.as_deref(), Some("Name"));
    // An ambiguous bare name (Id is on both tables) also stays as written.
    let (state, _) = round_trip(
        DatabaseType::SqlServer,
        "SELECT Id FROM Customers c JOIN Orders o ON o.CustomerId = c.Id",
    );
    assert_eq!(state.columns[0].expression.as_deref(), Some("Id"));
}

#[test]
fn postgres_unquoted_names_fold_and_quoted_names_keep_case() {
    let db = DatabaseType::Postgres;
    let catalog = CompletionCatalog::default();
    let parsed = parse_select(
        "SELECT C.Name, \"C\".\"Mixed\" FROM Customers C, x",
        db,
        &catalog,
    );
    assert_eq!(parsed, Err(Unsupported::Construct("FROM a, b".into())));
    let parsed =
        parse_select("SELECT C.Name, C.\"Mixed\" FROM Customers C", db, &catalog).expect("read");
    assert_eq!(parsed.state.tables[0].name, "customers");
    assert_eq!(parsed.state.tables[0].alias, "c");
    assert_eq!(parsed.state.columns[0].column, "name");
    assert_eq!(parsed.state.columns[1].column, "Mixed");
    assert_eq!(
        parsed.state.to_sql(db).expect("sql"),
        "SELECT \"c\".\"name\", \"c\".\"Mixed\" FROM \"customers\" AS \"c\""
    );
}

#[test]
fn tsql_alias_equals_expression_reads_as_an_alias() {
    let (state, out) = round_trip(
        DatabaseType::SqlServer,
        "SELECT Total = SUM(o.Total), o.Region FROM dbo.Orders o GROUP BY o.Region",
    );
    assert_eq!(state.columns[0].aggregate, Aggregate::Sum);
    assert_eq!(state.columns[0].alias.as_deref(), Some("Total"));
    assert!(
        out.starts_with("SELECT SUM([o].[Total]) AS [Total]"),
        "{out}"
    );
}

// ── Engines' stored definitions ─────────────────────────────────────────

#[test]
fn mysql_stored_view_definition_reads() {
    // information_schema.VIEWS: db-qualified names, joins in parentheses,
    // doubled parentheses around ON and WHERE.
    let db = DatabaseType::MySql;
    let def = "CREATE OR REPLACE VIEW `shop`.`big_orders` AS\nselect `c`.`Name` AS `Name`,`o`.`Total` AS `Total` from ((`shop`.`Customers` `c` join `shop`.`Orders` `o` on((`o`.`CustomerId` = `c`.`Id`))) left join `shop`.`Products` `p` on((`p`.`Id` = `o`.`Id`))) where (`o`.`Total` > 100) order by `o`.`Total` desc limit 50";
    let (parts, parsed) = parse_view_definition(def, db, &catalog(db)).expect("read");
    assert_eq!(parts.schema.as_deref(), Some("shop"));
    assert_eq!(parts.name.as_deref(), Some("big_orders"));
    let state = &parsed.state;
    assert_eq!(state.tables.len(), 3);
    assert_eq!(state.joins.len(), 2);
    assert!(state.joins.iter().all(|j| j.on_sql.is_none()));
    assert_eq!(state.joins[1].kind, JoinKind::Left);
    assert_eq!(state.conditions.len(), 1);
    assert_eq!(state.limit, Some(50));
    let out = state.to_sql(db).expect("sql");
    assert_eq!(
        out,
        "SELECT `c`.`Name` AS `Name`, `o`.`Total` AS `Total` FROM `shop`.`Customers` AS `c` INNER JOIN `shop`.`Orders` AS `o` ON `o`.`CustomerId` = `c`.`Id` LEFT JOIN `shop`.`Products` AS `p` ON `p`.`Id` = `o`.`Id` WHERE `o`.`Total` > 100 ORDER BY `Total` DESC LIMIT 50"
    );
}

#[test]
fn mysql_db_qualified_columns_resolve_to_unaliased_tables() {
    let db = DatabaseType::MySql;
    let def = "select `shop`.`Customers`.`Name` AS `Name` from `shop`.`Customers`";
    let (_, parsed) = parse_view_definition(def, db, &catalog(db)).expect("read");
    assert_eq!(parsed.state.columns[0].table, 0);
    assert!(parsed.state.columns[0].expression.is_none());
}

#[test]
fn postgres_viewdef_output_reads() {
    let db = DatabaseType::Postgres;
    let def = "CREATE OR REPLACE VIEW public.customer_totals AS\n SELECT c.name,\n    sum(o.total) AS total\n   FROM (customers c\n     JOIN orders o ON ((o.customerid = c.id)))\n  WHERE ((c.city)::text = 'Oslo'::text)\n  GROUP BY c.name;";
    let (parts, parsed) = parse_view_definition(def, db, &catalog(db)).expect("read");
    assert_eq!(parts.schema.as_deref(), Some("public"));
    let state = &parsed.state;
    assert_eq!(
        state.tables[0].schema, "",
        "search-path tables stay unqualified"
    );
    assert_eq!(state.columns[1].aggregate, Aggregate::Sum);
    assert_eq!(
        state.where_raw,
        vec!["(c.city)::text = 'Oslo'::text".to_string()]
    );
    let out = state.to_sql(db).expect("sql");
    assert_eq!(
        out,
        "SELECT \"c\".\"name\", SUM(\"o\".\"total\") AS \"total\" FROM \"customers\" AS \"c\" INNER JOIN \"orders\" AS \"o\" ON \"o\".\"customerid\" = \"c\".\"id\" WHERE (c.city)::text = 'Oslo'::text GROUP BY \"c\".\"name\""
    );
}

#[test]
fn sqlserver_definition_keeps_options_for_alter() {
    let db = DatabaseType::SqlServer;
    let def = "-- Active customers\nCREATE VIEW [dbo].[ActiveCustomers] (CustomerName, CityName)\nWITH SCHEMABINDING\nAS\nSELECT c.Name, c.City FROM dbo.Customers c WHERE c.Id > 0\nWITH CHECK OPTION\nGO\n";
    let (parts, parsed) = parse_view_definition(def, db, &catalog(db)).expect("read");
    assert_eq!(parts.schema.as_deref(), Some("dbo"));
    assert_eq!(parts.name.as_deref(), Some("ActiveCustomers"));
    assert_eq!(parts.with_options, "WITH SCHEMABINDING");
    assert_eq!(parts.check_option.as_deref(), Some("WITH CHECK OPTION"));
    assert_eq!(parts.column_list, vec!["CustomerName", "CityName"]);
    assert!(parsed.comments_dropped);
    let aliases: Vec<_> = parsed
        .state
        .columns
        .iter()
        .map(|c| c.alias.clone().unwrap_or_default())
        .collect();
    assert_eq!(aliases, vec!["CustomerName", "CityName"]);
    let select = parsed.state.to_sql(db).expect("sql");
    let ddl = view_ddl(
        db,
        ViewSaveMode::Alter,
        "dbo",
        "ActiveCustomers",
        &select,
        Some(&parts),
    );
    assert_eq!(
        ddl,
        format!(
            "ALTER VIEW [dbo].[ActiveCustomers] WITH SCHEMABINDING AS\n{select}\nWITH CHECK OPTION;"
        )
    );
}

#[test]
fn view_column_list_must_match_the_select() {
    let db = DatabaseType::SqlServer;
    let def = "CREATE VIEW v (a, b, c) AS SELECT c.Name FROM Customers c";
    assert_eq!(
        parse_view_definition(def, db, &catalog(db)).map(|_| ()),
        Err(Unsupported::ColumnListMismatch)
    );
}

#[test]
fn sqlite_definition_reads() {
    let db = DatabaseType::Sqlite;
    let def = "CREATE VIEW IF NOT EXISTS \"recent\" AS SELECT o.Id, o.Total FROM Orders AS o WHERE o.Total > 5 ORDER BY o.Id DESC LIMIT 20";
    let (parts, parsed) = parse_view_definition(def, db, &catalog(db)).expect("read");
    assert_eq!(parts.name.as_deref(), Some("recent"));
    assert_eq!(parts.schema, None);
    assert_eq!(parsed.state.limit, Some(20));
    assert_eq!(parsed.state.order_by[0].dir, SortDir::Desc);
}

#[test]
fn comments_never_leak_into_one_line_sql() {
    let db = DatabaseType::SqlServer;
    let sql = "SELECT c.Name, -- the name\n c.City /* where */ FROM Customers c -- trailing\nWHERE c.Id > 0";
    let parsed = parse_select(sql, db, &catalog(db)).expect("read");
    assert!(parsed.comments_dropped);
    let out = parsed.state.to_sql(db).expect("sql");
    assert!(!out.contains("--") && !out.contains("/*"), "{out}");
    assert_eq!(parsed.state.conditions.len(), 1);
}

// ── Unsupported constructs ──────────────────────────────────────────────

#[test]
fn unsupported_constructs_are_reported_not_dropped() {
    let construct = |s: &str| Unsupported::Construct(s.to_string());
    let cases: &[(DatabaseType, &str, Unsupported)] = &[
        (
            DatabaseType::SqlServer,
            "SELECT Id FROM Customers UNION SELECT Id FROM Orders",
            construct("UNION"),
        ),
        (
            DatabaseType::Postgres,
            "SELECT id FROM customers EXCEPT SELECT id FROM orders",
            construct("EXCEPT"),
        ),
        (
            DatabaseType::Postgres,
            "WITH t AS (SELECT 1 AS x) SELECT x FROM t",
            construct("WITH … AS (…)"),
        ),
        (
            DatabaseType::SqlServer,
            "SELECT d.n FROM (SELECT COUNT(*) AS n FROM Orders) d",
            construct("FROM (SELECT …)"),
        ),
        (
            DatabaseType::SqlServer,
            "SELECT c.Name FROM Customers c JOIN (SELECT CustomerId FROM Orders) o ON o.CustomerId = c.Id",
            construct("JOIN (SELECT …)"),
        ),
        (
            DatabaseType::SqlServer,
            "SELECT c.Name FROM Customers c CROSS APPLY dbo.fn(c.Id) f",
            construct("CROSS APPLY"),
        ),
        (
            DatabaseType::SqlServer,
            "SELECT c.Name FROM Customers c OUTER APPLY dbo.fn(c.Id) f",
            construct("OUTER APPLY"),
        ),
        (
            DatabaseType::MySql,
            "SELECT c.Name FROM Customers c CROSS JOIN Orders o",
            construct("CROSS JOIN"),
        ),
        (
            DatabaseType::Sqlite,
            "SELECT c.Name FROM Customers c, Orders o WHERE o.CustomerId = c.Id",
            construct("FROM a, b"),
        ),
        (
            DatabaseType::Postgres,
            "SELECT c.name FROM customers c JOIN orders o USING (id)",
            construct("JOIN … USING (…)"),
        ),
        (
            DatabaseType::Postgres,
            "SELECT c.name FROM customers c NATURAL JOIN orders o",
            construct("NATURAL JOIN"),
        ),
        (
            DatabaseType::SqlServer,
            "SELECT c.Name FROM Customers c WITH (NOLOCK)",
            construct("WITH (table hint)"),
        ),
        (
            DatabaseType::SqlServer,
            "SELECT c.Name FROM Customers c JOIN (Orders o JOIN Products p ON p.Id = o.Id) ON o.CustomerId = c.Id",
            construct("a JOIN (b JOIN c)"),
        ),
        (
            DatabaseType::SqlServer,
            "SELECT TOP 10 PERCENT c.Name FROM Customers c",
            construct("TOP … PERCENT"),
        ),
        (
            DatabaseType::SqlServer,
            "SELECT TOP 10 WITH TIES c.Name FROM Customers c ORDER BY c.Name",
            construct("TOP … WITH TIES"),
        ),
        (
            DatabaseType::SqlServer,
            "SELECT c.Name FROM Customers c ORDER BY c.Name OFFSET 5 ROWS FETCH NEXT 5 ROWS ONLY",
            construct("OFFSET"),
        ),
        (
            DatabaseType::Postgres,
            "SELECT c.name FROM customers c LIMIT 5 OFFSET 10",
            construct("OFFSET"),
        ),
        (
            DatabaseType::MySql,
            "SELECT c.Name FROM Customers c LIMIT 10, 5",
            construct("OFFSET"),
        ),
        (
            DatabaseType::Postgres,
            "SELECT DISTINCT ON (c.city) c.name FROM customers c",
            construct("DISTINCT ON (…)"),
        ),
        (
            DatabaseType::Postgres,
            "SELECT c.name FROM customers c ORDER BY c.name NULLS LAST",
            construct("NULLS FIRST / NULLS LAST"),
        ),
        (
            DatabaseType::SqlServer,
            "SELECT c.City, COUNT(*) FROM Customers c GROUP BY ROLLUP (c.City)",
            construct("ROLLUP"),
        ),
        (
            DatabaseType::MySql,
            "SELECT c.City, COUNT(*) FROM Customers c GROUP BY c.City WITH ROLLUP",
            construct("WITH ROLLUP"),
        ),
        (
            DatabaseType::SqlServer,
            "SELECT c.Name FROM Customers c FOR XML AUTO",
            construct("FOR XML"),
        ),
        (
            DatabaseType::SqlServer,
            "SELECT c.Name FROM OtherDb.dbo.Customers c",
            construct("database.schema.table"),
        ),
        (
            DatabaseType::SqlServer,
            "SELECT c.Name FROM Customers c OPTION (RECOMPILE)",
            construct("OPTION (…)"),
        ),
        (
            DatabaseType::Postgres,
            "SELECT x.n FROM generate_series(1, 3) x",
            construct("table function"),
        ),
        (
            DatabaseType::SqlServer,
            "SELECT 1 AS one",
            Unsupported::NoFrom,
        ),
        (
            DatabaseType::SqlServer,
            "UPDATE Customers SET Name = 'x'",
            Unsupported::NotASelect,
        ),
        (
            DatabaseType::SqlServer,
            "SELECT c.Name FROM Customers c; SELECT 1",
            Unsupported::Unreadable,
        ),
        (
            DatabaseType::SqlServer,
            "SELECT c.Name FROM Customers c WHERE c.Name = 'unterminated",
            Unsupported::Unreadable,
        ),
        (
            DatabaseType::SqlServer,
            "SELECT a.Name FROM dbo.Customers JOIN sales.Customers ON 1 = 1",
            Unsupported::DuplicateAlias("Customers".into()),
        ),
    ];
    for (db, sql, want) in cases {
        assert_eq!(&unsupported(*db, sql), want, "{db:?}: {sql}");
    }
}

#[test]
fn split_definition_rejects_materialized_and_recursive_views() {
    assert_eq!(
        split_view_definition(
            "CREATE MATERIALIZED VIEW mv AS SELECT 1",
            DatabaseType::Postgres
        ),
        Err(Unsupported::Construct("MATERIALIZED VIEW".into()))
    );
    assert_eq!(
        split_view_definition(
            "CREATE RECURSIVE VIEW r (n) AS VALUES (1)",
            DatabaseType::Postgres
        ),
        Err(Unsupported::Construct("RECURSIVE VIEW".into()))
    );
}

#[test]
fn split_definition_keeps_mysql_create_options() {
    let def = "CREATE ALGORITHM=UNDEFINED DEFINER=`root`@`%` SQL SECURITY DEFINER VIEW `shop`.`v` AS select `c`.`Name` AS `Name` from `shop`.`Customers` `c` WITH CASCADED CHECK OPTION";
    let parts = split_view_definition(def, DatabaseType::MySql).expect("split");
    assert_eq!(
        parts.create_options,
        "ALGORITHM=UNDEFINED DEFINER=`root`@`%` SQL SECURITY DEFINER"
    );
    assert_eq!(
        parts.check_option.as_deref(),
        Some("WITH CASCADED CHECK OPTION")
    );
    assert_eq!(
        parts.select_sql,
        "select `c`.`Name` AS `Name` from `shop`.`Customers` `c`"
    );
    let ddl = view_ddl(
        DatabaseType::MySql,
        ViewSaveMode::Alter,
        "shop",
        "v",
        "SELECT 1",
        Some(&parts),
    );
    assert_eq!(
        ddl,
        "CREATE OR REPLACE ALGORITHM=UNDEFINED DEFINER=`root`@`%` SQL SECURITY DEFINER VIEW `shop`.`v` AS\nSELECT 1\nWITH CASCADED CHECK OPTION;"
    );
}

#[test]
fn bare_select_definition_splits() {
    let parts = split_view_definition("SELECT c.Name FROM Customers c;", DatabaseType::Sqlite)
        .expect("split");
    assert_eq!(parts.select_sql, "SELECT c.Name FROM Customers c");
    assert_eq!(parts.name, None);
}

// ── DDL per engine ──────────────────────────────────────────────────────

#[test]
fn create_view_ddl_per_engine() {
    let select = "SELECT 1 AS x FROM t;";
    assert_eq!(
        view_ddl(
            DatabaseType::SqlServer,
            ViewSaveMode::Create,
            "dbo",
            "v",
            select,
            None
        ),
        "CREATE VIEW [dbo].[v] AS\nSELECT 1 AS x FROM t;"
    );
    assert_eq!(
        view_ddl(
            DatabaseType::Postgres,
            ViewSaveMode::Create,
            "public",
            "v",
            select,
            None
        ),
        "CREATE VIEW \"public\".\"v\" AS\nSELECT 1 AS x FROM t;"
    );
    assert_eq!(
        view_ddl(
            DatabaseType::MySql,
            ViewSaveMode::Create,
            "shop",
            "v",
            select,
            None
        ),
        "CREATE VIEW `shop`.`v` AS\nSELECT 1 AS x FROM t;"
    );
    assert_eq!(
        view_ddl(
            DatabaseType::MariaDb,
            ViewSaveMode::Create,
            "",
            "v",
            select,
            None
        ),
        "CREATE VIEW `v` AS\nSELECT 1 AS x FROM t;"
    );
    assert_eq!(
        view_ddl(
            DatabaseType::Sqlite,
            ViewSaveMode::Create,
            "",
            "v",
            select,
            None
        ),
        "CREATE VIEW \"v\" AS\nSELECT 1 AS x FROM t;"
    );
}

#[test]
fn alter_view_ddl_per_engine() {
    let select = "SELECT 1 AS x FROM t";
    assert_eq!(
        view_ddl(
            DatabaseType::SqlServer,
            ViewSaveMode::Alter,
            "dbo",
            "v",
            select,
            None
        ),
        "ALTER VIEW [dbo].[v] AS\nSELECT 1 AS x FROM t;"
    );
    assert_eq!(
        view_ddl(
            DatabaseType::AzureSqlDatabase,
            ViewSaveMode::Alter,
            "dbo",
            "v",
            select,
            None
        ),
        "ALTER VIEW [dbo].[v] AS\nSELECT 1 AS x FROM t;"
    );
    assert_eq!(
        view_ddl(
            DatabaseType::Postgres,
            ViewSaveMode::Alter,
            "public",
            "v",
            select,
            None
        ),
        "CREATE OR REPLACE VIEW \"public\".\"v\" AS\nSELECT 1 AS x FROM t;"
    );
    assert_eq!(
        view_ddl(
            DatabaseType::MySql,
            ViewSaveMode::Alter,
            "shop",
            "v",
            select,
            None
        ),
        "CREATE OR REPLACE VIEW `shop`.`v` AS\nSELECT 1 AS x FROM t;"
    );
    assert_eq!(
        view_ddl(
            DatabaseType::Sqlite,
            ViewSaveMode::Alter,
            "main",
            "v",
            select,
            None
        ),
        "SAVEPOINT sqlly_view_designer;\nDROP VIEW IF EXISTS \"main\".\"v\";\nCREATE VIEW \"main\".\"v\" AS\nSELECT 1 AS x FROM t;\nRELEASE sqlly_view_designer;"
    );
}

#[test]
fn postgres_drop_and_recreate_keeps_the_view_options() {
    let parts = split_view_definition(
        "CREATE OR REPLACE VIEW public.v WITH (security_barrier='true') AS SELECT c.name FROM customers c WITH LOCAL CHECK OPTION",
        DatabaseType::Postgres,
    )
    .expect("split");
    assert_eq!(
        view_recreate_ddl(
            DatabaseType::Postgres,
            "public",
            "v",
            "SELECT 1 AS x FROM t",
            Some(&parts),
            false
        ),
        "BEGIN;\nDROP VIEW \"public\".\"v\";\nCREATE VIEW \"public\".\"v\" WITH (security_barrier='true') AS\nSELECT 1 AS x FROM t\nWITH LOCAL CHECK OPTION;\nCOMMIT;"
    );
    // Only PostgreSQL-family engines get it; elsewhere it is the plain alter.
    assert!(recreate_offered(DatabaseType::Postgres));
    assert!(recreate_offered(DatabaseType::Supabase));
    for db in [
        DatabaseType::SqlServer,
        DatabaseType::MySql,
        DatabaseType::Sqlite,
    ] {
        assert!(!recreate_offered(db), "{db:?}");
        assert_eq!(
            view_recreate_ddl(db, "s", "v", "SELECT 1", None, false),
            view_ddl(db, ViewSaveMode::Alter, "s", "v", "SELECT 1", None),
            "{db:?}"
        );
        assert_eq!(
            view_recreate_ddl(db, "s", "v", "SELECT 1", None, true),
            view_ddl(db, ViewSaveMode::Alter, "s", "v", "SELECT 1", None),
            "{db:?}"
        );
    }
}

/// PostgreSQL drop and recreate through the real connection safety policy.
/// Under the rollback wrap the script carries no BEGIN / COMMIT of its own
/// (the wrap refuses those, and SAVEPOINT is no way out: PostgreSQL only
/// accepts it inside a transaction block), so the policy accepts it and the
/// wrap's own transaction holds DROP and CREATE together. Without the wrap
/// the script keeps BEGIN … COMMIT and runs untouched.
#[test]
fn postgres_recreate_runs_inside_and_outside_the_rollback_wrap() {
    use sqlly_core::{ConnectionProfile, SecretProvider, SecretRef};
    use sqlly_intel::query::safety::apply_connection_policy_for;

    let mut plain = ConnectionProfile::sql_login(
        "pg",
        "localhost",
        "postgres",
        SecretRef {
            provider: SecretProvider::InMemory,
            key: String::new(),
        },
    );
    plain.database_type = DatabaseType::Postgres;
    plain.auto_wrap_rollback = false;
    let mut wrapped = plain.clone();
    wrapped.auto_wrap_rollback = true;

    let db = DatabaseType::Postgres;
    let select = "SELECT name FROM customers";
    let own_transaction = view_recreate_ddl(db, "public", "v", select, None, false);
    let bare = view_recreate_ddl(db, "public", "v", select, None, true);
    assert_eq!(
        bare,
        "DROP VIEW \"public\".\"v\";\nCREATE VIEW \"public\".\"v\" AS\nSELECT name FROM customers;"
    );

    // The old BEGIN / COMMIT form is refused under the wrap.
    assert!(apply_connection_policy_for(&wrapped, &own_transaction).is_err());

    // The wrap-aware form is accepted and wrapped whole.
    let effective = apply_connection_policy_for(&wrapped, &bare).expect("runs under the wrap");
    assert_eq!(effective, format!("BEGIN;\n{bare}\nROLLBACK;"));

    // Without the wrap the script keeps its own transaction and runs as is.
    assert_eq!(
        apply_connection_policy_for(&plain, &own_transaction).expect("runs without the wrap"),
        own_transaction
    );
}

#[test]
fn mysql_options_from_information_schema_reach_the_alter() {
    let fetched = "CREATE OR REPLACE VIEW `shop`.`v` AS\nselect `c`.`Name` AS `Name` from `shop`.`Customers` `c`;";
    let definition = with_create_options(fetched, "DEFINER=`report`@`%` SQL SECURITY INVOKER");
    assert_eq!(
        definition,
        "CREATE OR REPLACE DEFINER=`report`@`%` SQL SECURITY INVOKER VIEW `shop`.`v` AS\nselect `c`.`Name` AS `Name` from `shop`.`Customers` `c`;"
    );
    let db = DatabaseType::MySql;
    let (parts, parsed) = parse_view_definition(&definition, db, &catalog(db)).expect("reads");
    assert_eq!(
        parts.create_options,
        "DEFINER=`report`@`%` SQL SECURITY INVOKER"
    );
    let select = parsed.state.to_sql(db).expect("sql");
    assert_eq!(
        view_ddl(db, ViewSaveMode::Alter, "shop", "v", &select, Some(&parts)),
        format!(
            "CREATE OR REPLACE DEFINER=`report`@`%` SQL SECURITY INVOKER VIEW `shop`.`v` AS\n{select};"
        )
    );
    // A new view never inherits them.
    assert!(
        view_ddl(
            db,
            ViewSaveMode::Create,
            "shop",
            "v2",
            &select,
            Some(&parts)
        )
        .starts_with("CREATE VIEW `shop`.`v2` AS")
    );
    // Nothing to add, or a header that already names options: unchanged.
    assert_eq!(with_create_options(fetched, "  "), fetched);
    let named = "CREATE ALGORITHM=MERGE VIEW `v` AS select 1";
    assert_eq!(with_create_options(named, "SQL SECURITY DEFINER"), named);
    assert_eq!(
        with_create_options(
            "\n create or replace view `v` AS select 1",
            "SQL SECURITY DEFINER"
        ),
        "\n CREATE OR REPLACE SQL SECURITY DEFINER VIEW `v` AS select 1"
    );
}

/// The SQLite alter runs through the real driver and the connection safety
/// policy: with the rollback wrap it must run (not be refused for its own
/// transaction control, and not trip SQLite's "cannot start a transaction
/// within a transaction") and leave the old view in place; without the
/// wrap it must replace the view.
#[cfg(not(target_arch = "wasm32"))]
#[test]
fn sqlite_alter_runs_inside_and_outside_the_rollback_wrap() {
    use sqlly_core::{CellValue, ConnectionProfile, SecretProvider, SecretRef};
    use sqlly_engines::sqlite::{execute_on_client, open_client, query_rows_on_client};

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let mut plain = ConnectionProfile::sql_login(
            "sqlite",
            ":memory:",
            "",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: String::new(),
            },
        );
        plain.database_type = DatabaseType::Sqlite;
        plain.auto_wrap_rollback = false;
        let mut wrapped = plain.clone();
        wrapped.auto_wrap_rollback = true;

        let client = open_client(&plain).await.expect("open");
        let events = sqlly_core::EventBus::new(256);
        let _sub = events.subscribe();
        execute_on_client(
            &client,
            &plain,
            "CREATE TABLE t (id INTEGER, name TEXT); INSERT INTO t VALUES (1, 'a'); CREATE VIEW v AS SELECT id FROM t;",
            &events,
            None,
        )
        .await
        .expect("setup");

        let script = view_ddl(
            DatabaseType::Sqlite,
            ViewSaveMode::Alter,
            "main",
            "v",
            "SELECT name FROM t",
            None,
        );
        let view_sql = || async {
            let sets = query_rows_on_client(
                &client,
                "SELECT sql FROM sqlite_master WHERE type = 'view' AND name = 'v'",
                &[],
            )
            .await
            .expect("read view");
            match &sets[0].rows[0][0] {
                CellValue::String(sql) => sql.clone(),
                other => panic!("{other:?}"),
            }
        };

        // The old BEGIN / COMMIT form is refused under the wrap.
        let old_form = "BEGIN;\nDROP VIEW IF EXISTS v;\nCREATE VIEW v AS SELECT name FROM t;\nCOMMIT;";
        assert!(
            execute_on_client(&client, &wrapped, old_form, &events, None)
                .await
                .is_err()
        );

        execute_on_client(&client, &wrapped, &script, &events, None)
            .await
            .expect("runs under the rollback wrap");
        assert!(view_sql().await.contains("SELECT id FROM t"), "rolled back");

        execute_on_client(&client, &plain, &script, &events, None)
            .await
            .expect("runs without the wrap");
        assert!(view_sql().await.contains("SELECT name FROM t"), "replaced");
        // The savepoint was released: the connection is back in autocommit.
        execute_on_client(&client, &plain, "BEGIN; COMMIT;", &events, None)
            .await
            .expect("no transaction left open");
    });
}

#[test]
fn save_as_new_view_never_inherits_the_original_options() {
    let parts = split_view_definition(
        "CREATE VIEW dbo.v WITH SCHEMABINDING AS SELECT c.Name FROM dbo.Customers c WITH CHECK OPTION",
        DatabaseType::SqlServer,
    )
    .expect("split");
    assert_eq!(
        view_ddl(
            DatabaseType::SqlServer,
            ViewSaveMode::Create,
            "dbo",
            "v2",
            "SELECT 1",
            Some(&parts)
        ),
        "CREATE VIEW [dbo].[v2] AS\nSELECT 1;"
    );
}

#[test]
fn designer_supports_the_four_engine_families_only() {
    for db in [
        DatabaseType::SqlServer,
        DatabaseType::AzureSqlDatabase,
        DatabaseType::Postgres,
        DatabaseType::MySql,
        DatabaseType::MariaDb,
        DatabaseType::Sqlite,
    ] {
        assert!(view_designer_supported(db), "{db:?}");
    }
    for db in [
        DatabaseType::Oracle,
        DatabaseType::Redis,
        DatabaseType::ClickHouse,
    ] {
        assert!(!view_designer_supported(db), "{db:?}");
    }
}

// ── The query builder model's new pieces ────────────────────────────────

#[test]
fn removing_a_table_keeps_calculated_columns_and_sort_expressions() {
    let db = DatabaseType::SqlServer;
    let (mut state, _) = round_trip(
        db,
        "SELECT c.Name, o.Total * 2 AS dbl FROM Customers c JOIN Orders o ON o.CustomerId = c.Id ORDER BY LEN(c.Name)",
    );
    state.remove_table(1);
    assert_eq!(state.columns.len(), 2);
    assert_eq!(state.columns[1].table, EXPRESSION_TABLE);
    assert_eq!(state.order_by[0].table, EXPRESSION_TABLE);
}

#[test]
fn calculated_columns_never_trip_the_group_by_check() {
    let db = DatabaseType::Postgres;
    let (state, _) = round_trip(
        db,
        "SELECT o.region, SUM(o.total) * 2 AS dbl FROM orders o GROUP BY o.region",
    );
    assert!(state.to_sql(db).is_ok());
}
