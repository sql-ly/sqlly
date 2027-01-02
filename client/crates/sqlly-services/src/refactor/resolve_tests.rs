use super::*;

const PG: DatabaseType = DatabaseType::Postgres;
const TDS: DatabaseType = DatabaseType::SqlServer;

fn catalog(db: DatabaseType) -> Catalog {
    let schema = db.default_schema().unwrap_or("shop");
    let rows = [
        ("customers", "id"),
        ("customers", "email"),
        ("customers", "name"),
        ("orders", "id"),
        ("orders", "customer_id"),
        ("orders", "contact"),
        ("suppliers", "id"),
        ("suppliers", "email"),
    ];
    Catalog::new(
        db,
        Some(schema),
        rows.map(|(t, c)| (schema.to_string(), t.to_string(), c.to_string())),
    )
}

fn target(db: DatabaseType, column: Option<&str>, new: &str) -> Target {
    Target {
        db,
        database: "app".into(),
        schema: db.default_schema().unwrap_or("shop").into(),
        table: "customers".into(),
        column: column.map(Into::into),
        new_name: new.into(),
    }
}

fn apply(text: &str, found: &[Found]) -> String {
    let mut out = text.to_string();
    for f in found.iter().rev() {
        if let (Certainty::Proven, Some(new)) = (f.certainty, &f.replacement) {
            out.replace_range(f.span.clone(), new);
        }
    }
    out
}

/// The text after the proven edits, and why the rest was left.
fn column(db: DatabaseType, sql: &str) -> (String, Vec<Why>) {
    run(db, sql, Some("email"), "contact", Reading::default())
}

fn run(
    db: DatabaseType,
    sql: &str,
    col: Option<&str>,
    new: &str,
    reading: Reading<'_>,
) -> (String, Vec<Why>) {
    let found = find(sql, &target(db, col, new), &catalog(db), reading);
    let whys = found
        .iter()
        .filter_map(|f| match f.certainty {
            Certainty::Unproven(why) => Some(why),
            Certainty::Proven => None,
        })
        .collect();
    (apply(sql, &found), whys)
}

fn proven(db: DatabaseType, sql: &str, expected: &str) {
    let (text, whys) = column(db, sql);
    assert_eq!(text, expected);
    assert_eq!(whys, Vec::<Why>::new(), "{sql}");
}

#[test]
fn an_alias_decides_which_email_is_meant() {
    proven(
        PG,
        "select c.email, s.email from customers c join suppliers s on s.email = c.email",
        "select c.contact, s.email from customers c join suppliers s on s.email = c.contact",
    );
}

#[test]
fn a_bare_name_in_one_known_table_is_proven_and_another_tables_is_not_listed() {
    proven(
        PG,
        "select id from customers where email = 'x'",
        "select id from customers where contact = 'x'",
    );
    proven(
        PG,
        "select email from suppliers",
        "select email from suppliers",
    );
}

#[test]
fn a_bare_name_two_tables_own_is_not_touched() {
    let sql = "select 1 from customers, suppliers where email = 'x'";
    let (text, whys) = column(PG, sql);
    assert_eq!(text, sql);
    assert_eq!(whys, [Why::Ambiguous]);
}

#[test]
fn an_unknown_table_leaves_a_bare_name_unproven() {
    let sql = "select 1 from customers c join staging x on x.id = c.id where email = 'x'";
    let (text, whys) = column(PG, sql);
    assert_eq!(text, sql);
    assert_eq!(whys, [Why::Ambiguous]);
    let (_, whys) = column(PG, "select email from staging");
    assert_eq!(whys, [Why::UnknownSource]);
}

#[test]
fn a_nested_query_keeps_its_output_name() {
    proven(
        PG,
        "with c as (select id, email from customers) select c.email from c order by email",
        "with c as (select id, contact AS email from customers) select c.email from c order by email",
    );
}

#[test]
fn a_star_carries_the_rename_through_a_cte() {
    let (text, whys) = column(
        PG,
        "with c as (select * from customers) select c.email from c",
    );
    assert_eq!(
        text,
        "with c as (select * from customers) select c.contact from c"
    );
    assert_eq!(whys, [Why::Star]);
}

#[test]
fn a_column_alias_with_the_old_name_is_left_alone() {
    proven(
        PG,
        "select lower(c.email) as email, name email from customers c",
        "select lower(c.contact) as email, name email from customers c",
    );
}

#[test]
fn correlated_queries_reach_the_outer_table() {
    proven(
        PG,
        "select 1 from customers c where exists (select 1 from orders o where o.id = c.id and email <> '')",
        // `orders` has a `contact` of its own, so the new name needs a prefix.
        "select 1 from customers c where exists (select 1 from orders o where o.id = c.id and c.contact <> '')",
    );
}

#[test]
fn quoted_and_folded_names_follow_the_engine() {
    // PostgreSQL: "Email" is another column, EMAIL is this one.
    let (text, _) = column(PG, "select 1 from customers where EMAIL = \"Email\"");
    assert_eq!(text, "select 1 from customers where contact = \"Email\"");
    let (text, _) = run(
        TDS,
        "SELECT 1 FROM [Customers] WHERE [EMAIL] = email",
        Some("email"),
        "e]mail",
        Reading::default(),
    );
    assert_eq!(
        text,
        "SELECT 1 FROM [Customers] WHERE [e]]mail] = [e]]mail]"
    );
}

#[test]
fn mysql_reads_double_quotes_as_text() {
    let sql = "select 1 from customers where name = \"email\"";
    let (text, whys) = column(DatabaseType::MySql, sql);
    assert_eq!(text, sql);
    assert_eq!(whys, [Why::Text]);
}

#[test]
fn writes_name_the_changed_table() {
    proven(
        PG,
        "insert into customers (id, email) select id, email from suppliers on conflict (email) do update set email = excluded.email",
        "insert into customers (id, contact) select id, email from suppliers on conflict (contact) do update set contact = excluded.contact",
    );
    proven(
        PG,
        "update customers set email = s.email from suppliers s where s.id = customers.id",
        "update customers set contact = s.email from suppliers s where s.id = customers.id",
    );
    proven(
        TDS,
        "UPDATE c SET email = s.email FROM customers c JOIN suppliers s ON s.id = c.id",
        "UPDATE c SET contact = s.email FROM customers c JOIN suppliers s ON s.id = c.id",
    );
    proven(
        TDS,
        "MERGE INTO customers t USING suppliers s ON t.id = s.id WHEN MATCHED THEN UPDATE SET email = s.email WHEN NOT MATCHED THEN INSERT (id, email) VALUES (s.id, s.email);",
        "MERGE INTO customers t USING suppliers s ON t.id = s.id WHEN MATCHED THEN UPDATE SET contact = s.email WHEN NOT MATCHED THEN INSERT (id, contact) VALUES (s.id, s.email);",
    );
}

#[test]
fn tsql_statements_without_semicolons_are_separate() {
    proven(
        TDS,
        "SELECT 1 FROM customers WHERE email = 'a' SELECT email FROM suppliers",
        "SELECT 1 FROM customers WHERE contact = 'a' SELECT email FROM suppliers",
    );
}

#[test]
fn trigger_rows_and_events_belong_to_the_table() {
    proven(
        TDS,
        "CREATE TRIGGER t ON customers AFTER UPDATE AS IF UPDATE(email) INSERT INTO suppliers (email) SELECT i.email FROM suppliers i",
        "CREATE TRIGGER t ON customers AFTER UPDATE AS IF UPDATE(contact) INSERT INTO suppliers (email) SELECT i.email FROM suppliers i",
    );
    proven(
        DatabaseType::Sqlite,
        "create trigger t after update of email on customers begin update orders set contact = new.email; end",
        "create trigger t after update of contact on customers begin update orders set contact = new.contact; end",
    );
}

#[test]
fn a_dollar_quoted_body_is_read_as_sql() {
    let reading = Reading {
        trigger_table: Some(("public", "customers")),
        ..Reading::default()
    };
    let (text, whys) = run(
        PG,
        "create function f() returns trigger as $$ begin if new.email is null then update customers set email = '' where id = new.id; end if; return new; end $$ language plpgsql",
        Some("email"),
        "contact",
        reading,
    );
    assert_eq!(
        text,
        "create function f() returns trigger as $$ begin if new.contact is null then update customers set contact = '' where id = new.id; end if; return new; end $$ language plpgsql"
    );
    assert_eq!(whys, []);
}

#[test]
fn a_parameter_with_the_same_name_makes_bare_names_uncertain() {
    let sql = "create function f(email text) returns int as $$ select id from customers where email = 'x' $$ language sql";
    let (text, whys) = column(PG, sql);
    assert_eq!(text, sql);
    assert!(whys.contains(&Why::VariableWithSameName), "{whys:?}");
}

#[test]
fn dynamic_sql_and_comments_are_listed_but_never_proven() {
    let sql =
        "-- email of customers\nEXEC sp_executesql N'SELECT email FROM customers WHERE email = 1'";
    let (text, whys) = column(TDS, sql);
    assert_eq!(text, sql);
    assert_eq!(whys, [Why::Comment, Why::Text, Why::Text]);
}

#[test]
fn a_using_list_is_left_to_the_reader() {
    let sql = "select 1 from customers join suppliers using (email)";
    let (text, whys) = column(PG, sql);
    assert_eq!(text, sql);
    assert_eq!(whys, [Why::JoinUsing]);
}

#[test]
fn definitions_are_not_edited() {
    let sql = "ALTER TABLE customers ADD email text; SELECT 1";
    let (text, whys) = column(PG, sql);
    assert_eq!(text, sql);
    assert_eq!(whys, [Why::Definition]);
}

#[test]
fn text_that_does_not_parse_proves_nothing() {
    let sql = "select c.email from customers c where (c.id = 1";
    let (text, whys) = column(PG, sql);
    assert_eq!(text, sql);
    assert_eq!(whys, [Why::NotParsed]);
}

#[test]
fn renaming_a_table_changes_names_and_prefixes_but_not_ctes_or_other_schemas() {
    let (text, whys) = run(
        PG,
        "select customers.id, x.customers from public.customers join audit.customers x on true",
        None,
        "clients",
        Reading::default(),
    );
    assert_eq!(
        text,
        "select clients.id, x.customers from public.clients join audit.customers x on true"
    );
    assert_eq!(whys, []);
    let cte = "with customers as (select 1 as id) select customers.id from customers";
    let (text, whys) = run(PG, cte, None, "clients", Reading::default());
    assert_eq!((text.as_str(), whys), (cte, vec![]));
}

#[test]
fn an_unqualified_table_in_another_schema_is_unproven() {
    let mut target = target(PG, None, "clients");
    target.schema = "sales".into();
    let catalog = Catalog::new(
        PG,
        Some("public"),
        [("sales".into(), "customers".into(), "id".into())],
    );
    let found = find(
        "select id from customers",
        &target,
        &catalog,
        Reading::default(),
    );
    assert_eq!(found.len(), 1);
    assert_eq!(
        found[0].certainty,
        Certainty::Unproven(Why::SchemaNotStated)
    );
}

#[test]
fn a_new_name_that_is_a_cte_here_is_a_conflict() {
    let sql = "with clients as (select 1 as id) select 1 from customers join clients on true";
    let (text, whys) = run(PG, sql, None, "clients", Reading::default());
    assert_eq!(text, sql);
    assert_eq!(whys, [Why::NewNameTaken]);
}

/// Nothing is edited, and every reason is `why`.
#[track_caller]
fn left(db: DatabaseType, sql: &str, why: &[Why]) {
    let (text, whys) = column(db, sql);
    assert_eq!(text, sql);
    assert_eq!(whys, why, "{sql}");
}

/// The same for renaming `customers` to `clients`.
#[track_caller]
fn table_left(db: DatabaseType, sql: &str, why: &[Why]) {
    let (text, whys) = run(db, sql, None, "clients", Reading::default());
    assert_eq!(text, sql);
    assert_eq!(whys, why, "{sql}");
}

#[test]
fn order_by_reads_output_names_first() {
    proven(
        PG,
        "select lower(email) as email from customers order by email",
        "select lower(contact) as email from customers order by email",
    );
    proven(
        PG,
        "select lower(email) as email from customers order by upper(email) desc",
        "select lower(contact) as email from customers order by upper(contact) desc",
    );
    let (_, whys) = column(
        DatabaseType::Sqlite,
        "select lower(email) as email from customers order by upper(email)",
    );
    assert_eq!(whys, [Why::Ambiguous]);
    // After a union only the first query's names count.
    left(
        PG,
        "select email from suppliers union select name from customers order by email",
        &[],
    );
    proven(
        PG,
        "select email from customers union select email from suppliers order by email",
        "select contact from customers union select email from suppliers order by contact",
    );
    let (text, whys) = column(
        PG,
        "select id, lower(name) as contact from customers order by email",
    );
    assert_eq!(
        text,
        "select id, lower(name) as contact from customers order by email"
    );
    assert_eq!(whys, [Why::NewNameTaken]);
}

#[test]
fn an_alias_with_the_old_name_does_not_reach_the_outer_table() {
    left(
        PG,
        "select (select lower(contact) as email from orders group by email limit 1) from customers c",
        &[Why::Ambiguous],
    );
    let (text, whys) = column(
        DatabaseType::MySql,
        "select lower(email) as email from customers having email = ''",
    );
    assert_eq!(
        text,
        "select lower(contact) as email from customers having email = ''"
    );
    assert_eq!(whys, [Why::Ambiguous]);
}

#[test]
fn a_case_or_a_function_in_a_join_does_not_end_the_from_clause() {
    for condition in [
        "case when o.id = 1 then o.id end = s.id",
        "format(o.id, 'x') = s.id",
    ] {
        let sql = format!(
            "select (select email from orders o join orders t on {condition} join suppliers s on s.id = o.id) from customers c"
        );
        left(PG, &sql, &[]);
    }
}

#[test]
fn a_temporary_table_hides_the_real_one() {
    left(
        PG,
        "create temp table customers as select 1 as id; select email from customers",
        &[Why::UnknownSource],
    );
    table_left(
        PG,
        "create temp table customers as select 1 as id; select id from customers",
        &[Why::Definition, Why::Ambiguous],
    );
}

#[test]
fn a_changed_default_schema_or_database_proves_nothing() {
    left(
        TDS,
        "USE archive; SELECT email FROM dbo.customers",
        &[Why::UnknownSource],
    );
    proven(
        TDS,
        "USE app; SELECT email FROM dbo.customers",
        "USE app; SELECT contact FROM dbo.customers",
    );
    table_left(
        PG,
        "set search_path to archive, public; select id from customers",
        &[Why::SchemaNotStated],
    );
    proven(
        PG,
        "set search_path = public; select email from customers",
        "set search_path = public; select contact from customers",
    );
    table_left(
        PG,
        "create function f() returns int set search_path = archive as $$ select id from customers $$ language sql",
        &[Why::SchemaNotStated],
    );
}

#[test]
fn another_server_is_not_this_table() {
    left(
        TDS,
        "SELECT email FROM srv.app.dbo.customers",
        &[Why::UnknownSource],
    );
    table_left(
        TDS,
        "SELECT id FROM srv.app..customers",
        &[Why::UnknownSource],
    );
    table_left(
        DatabaseType::Oracle,
        "select id from \"customers\"@remote",
        &[Why::UnknownSource],
    );
}

#[test]
fn a_cte_cannot_see_itself_without_recursive() {
    let sql = "with customers as (select * from customers) select id from customers";
    let (text, whys) = run(PG, sql, None, "clients", Reading::default());
    assert_eq!(
        text,
        "with customers as (select * from clients) select id from customers"
    );
    assert_eq!(whys, []);
    table_left(TDS, sql, &[Why::Ambiguous]);
}

#[test]
fn a_prefix_of_an_unproven_table_is_listed() {
    table_left(
        PG,
        "set search_path to archive; select customers.id from customers",
        &[Why::SchemaNotStated, Why::SchemaNotStated],
    );
}

#[test]
fn an_alias_that_is_the_new_table_name_is_a_conflict() {
    table_left(
        PG,
        "select 1 from customers where exists (select 1 from orders clients where clients.id = customers.id)",
        &[Why::NewNameTaken, Why::NewNameTaken],
    );
    let (text, _) = run(
        PG,
        "select clients.id from customers clients",
        None,
        "clients",
        Reading::default(),
    );
    assert_eq!(text, "select clients.id from clients clients");
}

#[test]
fn types_fields_and_date_parts_are_not_columns() {
    let check = |db, col: &str, sql: &str| {
        let catalog = Catalog::new(
            db,
            Some("public"),
            [
                ("public".into(), "customers".into(), "id".into()),
                ("public".into(), "customers".into(), col.into()),
            ],
        );
        let mut target = target(db, Some(col), "contact");
        target.schema = "public".into();
        let found = find(sql, &target, &catalog, Reading::default());
        assert!(!found.is_empty(), "{sql}");
        for f in found {
            assert_eq!(f.certainty, Certainty::Unproven(Why::Unresolved), "{sql}");
        }
    };
    check(PG, "date", "select id::date from customers");
    check(PG, "email", "select (addr).email from customers");
    check(PG, "email", "select f(email := 1) from customers");
    check(
        PG,
        "day",
        "select 1 from customers where id > now() - interval '1' day",
    );
    check(
        PG,
        "first",
        "select 1 from customers order by id nulls first",
    );
    check(
        DatabaseType::BigQuery,
        "month",
        "select 1 from customers where date_trunc(id, month) = 1",
    );
}

#[test]
fn a_function_argument_that_is_a_column_is_kept() {
    proven(
        DatabaseType::MySql,
        "select 1 from customers where datediff(email, id) > 1",
        "select 1 from customers where datediff(contact, id) > 1",
    );
}

#[test]
fn json_columns_and_paths_are_not_the_column() {
    left(
        DatabaseType::MySql,
        "select 1 from customers c, json_table(c.name, '$' columns (email varchar(50) path '$.x')) j",
        &[Why::Unresolved],
    );
    let db = DatabaseType::Snowflake;
    let catalog = Catalog::new(
        db,
        Some("PUBLIC"),
        [("PUBLIC".into(), "CUSTOMERS".into(), "EMAIL".into())],
    );
    let target = Target {
        db,
        database: "APP".into(),
        schema: "PUBLIC".into(),
        table: "CUSTOMERS".into(),
        column: Some("EMAIL".into()),
        new_name: "CONTACT".into(),
    };
    let sql = "select src:customers.email from customers";
    let found = find(sql, &target, &catalog, Reading::default());
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].certainty, Certainty::Unproven(Why::Unresolved));
}

#[test]
fn double_quotes_are_text_on_databricks_and_spanner() {
    for db in [DatabaseType::Databricks, DatabaseType::Spanner] {
        left(
            db,
            "select 1 from customers where name = \"email\"",
            &[Why::Text],
        );
    }
}

#[test]
fn borrowed_grammars_keep_their_own_strings_comments_and_backticks() {
    for db in [
        DatabaseType::BigQuery,
        DatabaseType::Databricks,
        DatabaseType::Spanner,
    ] {
        proven(
            db,
            r#"select `email` from `customers` where name = 'it\'s' and email = "a'b""#,
            r#"select `contact` from `customers` where name = 'it\'s' and contact = "a'b""#,
        );
    }
    proven(
        DatabaseType::Spanner,
        "select id from customers # don't\nwhere email = 'x'",
        "select id from customers # don't\nwhere contact = 'x'",
    );
    proven(
        DatabaseType::Snowflake,
        "select \"id\" from \"customers\" where \"email\" = 'it\\'s'",
        "select \"id\" from \"customers\" where \"contact\" = 'it\\'s'",
    );
    // Snowflake does not say that `//` starts a comment, so nothing after
    // one is certain.
    let sql = "select \"id\" from \"customers\" // don't\nwhere \"email\" = 'x'";
    let (text, whys) = column(DatabaseType::Snowflake, sql);
    assert_eq!(text, sql);
    assert!(
        !whys.is_empty() && whys.iter().all(|why| *why == Why::NotParsed),
        "{whys:?}"
    );
    left(
        DatabaseType::BigQuery,
        "select email from customers where name = 'open",
        &[Why::NotParsed],
    );
}

#[test]
fn a_backtick_in_the_new_name_is_escaped_the_way_the_engine_reads_it() {
    let sql = "select 1 from customers where `email` = 1";
    for (db, name) in [
        (DatabaseType::BigQuery, r"`a\`b`"),
        (DatabaseType::Spanner, r"`a\`b`"),
        (DatabaseType::Databricks, "`a``b`"),
        (DatabaseType::MySql, "`a``b`"),
    ] {
        let (text, _) = run(db, sql, Some("email"), "a`b", Reading::default());
        assert_eq!(text, sql.replace("`email`", name));
    }
}

#[test]
fn tables_that_differ_only_in_case_are_never_proven() {
    let db = DatabaseType::BigQuery;
    let rows = [("customers", "email"), ("Customers", "email")];
    let catalog = Catalog::new(
        db,
        Some("shop"),
        rows.map(|(t, c)| ("shop".to_string(), t.to_string(), c.to_string())),
    );
    let sql = "select email from shop.customers";
    for (col, why) in [(Some("email"), Why::UnknownSource), (None, Why::Ambiguous)] {
        let mut target = target(db, col, "contact");
        target.schema = "shop".into();
        let found = find(sql, &target, &catalog, Reading::default());
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].certainty, Certainty::Unproven(why));
    }
}

#[test]
fn a_table_before_a_bracket_is_listed() {
    table_left(PG, "copy customers (id) from stdin", &[Why::Unresolved]);
    let (text, _) = column(
        DatabaseType::Sqlite,
        "insert or replace into customers (email) values (1)",
    );
    assert_eq!(
        text,
        "insert or replace into customers (contact) values (1)"
    );
}

#[test]
fn a_whole_quoted_path_is_listed() {
    table_left(
        DatabaseType::BigQuery,
        "select 1 from `proj.shop.customers`",
        &[Why::Text],
    );
}

#[test]
fn star_except_is_not_a_set_operation() {
    left(
        DatabaseType::BigQuery,
        "select (select x.email from (select * except (email) from suppliers) x) from customers",
        &[Why::UnknownSource],
    );
}

#[test]
fn a_variable_also_makes_a_prefixed_edit_uncertain() {
    let sql = "create function f(email text) returns int as $$ select 1 from customers c where exists (select 1 from orders o where email = '') $$ language sql";
    let (text, whys) = column(PG, sql);
    assert_eq!(text, sql);
    assert!(whys.contains(&Why::VariableWithSameName), "{whys:?}");
}

#[test]
fn a_whole_row_is_pointed_out() {
    left(PG, "select row_to_json(c) from customers c", &[Why::Star]);
}

#[test]
fn hostile_and_broken_text_never_panics_or_edits_out_of_place() {
    let deep = format!("select {}1{}", "(select ".repeat(3000), ")".repeat(3000));
    let brackets = format!(
        "select 1 from {}customers{}",
        "(".repeat(5000),
        ")".repeat(5000)
    );
    for sql in [
        "",
        "select",
        "select 'é",
        "with",
        "with x as",
        "insert into",
        "update set",
        "merge into x using",
        "select * from customers where émail = email -- é email",
        "create trigger",
        ")))(((",
        "delete from",
        "select top",
        "from",
        "$$",
        &deep,
        &brackets,
    ] {
        for db in [
            PG,
            TDS,
            DatabaseType::MySql,
            DatabaseType::Oracle,
            DatabaseType::Sqlite,
        ] {
            let found = find(
                sql,
                &target(db, Some("email"), "x"),
                &catalog(db),
                Reading::default(),
            );
            for f in found {
                assert!(sql.get(f.span.clone()).is_some());
            }
        }
    }
}

/// Reads `sql` as an object of `schema`; the login's own schema is `web`.
fn in_module(target: &Target, schema: &str, rows: &[(&str, &str)], sql: &str) -> Vec<Found> {
    let column = target.column.clone().unwrap_or_else(|| "id".into());
    let mut catalog = Catalog::new(
        target.db,
        Some("web"),
        rows.iter()
            .map(|(s, t)| (s.to_string(), t.to_string(), column.clone())),
    );
    catalog.mark_unclear(target.db, "syn", &target.table);
    let reading = Reading {
        module_schema: Some(schema),
        ..Reading::default()
    };
    find(sql, target, &catalog, reading)
}

#[test]
fn a_sql_server_module_looks_in_its_own_schema_and_then_in_dbo() {
    let target = target(TDS, Some("email"), "contact");
    let sql = "SELECT id FROM customers WHERE email = 'x'";
    let both = [("dbo", "customers"), ("sales", "customers")];
    assert_eq!(in_module(&target, "sales", &both, sql), []);
    for schema in ["dbo", "hr"] {
        let found = in_module(&target, schema, &both, sql);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].certainty, Certainty::Proven);
    }
    // A synonym of that name comes before `dbo`.
    let found = in_module(&target, "syn", &both, sql);
    assert_eq!(found[0].certainty, Certainty::Unproven(Why::UnknownSource));
}

#[test]
fn an_oracle_module_looks_in_the_schema_of_its_owner_only() {
    let mut target = target(DatabaseType::Oracle, Some("EMAIL"), "CONTACT");
    target.schema = "SHOP".into();
    target.table = "CUSTOMERS".into();
    let both = [("SHOP", "CUSTOMERS"), ("HR", "CUSTOMERS")];
    let sql = "create view v as select id from customers where email = 'x'";
    assert_eq!(in_module(&target, "HR", &both, sql), []);
    let own = in_module(&target, "SHOP", &both, sql);
    assert_eq!(own[0].certainty, Certainty::Proven);
    // Only a public synonym can explain it.
    let other = in_module(&target, "OPS", &both, sql);
    assert_eq!(other[0].certainty, Certainty::Unproven(Why::UnknownSource));
    // It runs in the schema of the caller.
    let caller = "create procedure p authid current_user as begin delete from customers where email = 'x'; end;";
    let found = in_module(&target, "SHOP", &both, caller);
    assert_eq!(found.len(), 1);
    assert_ne!(found[0].certainty, Certainty::Proven);
}

#[test]
fn postgres_expressions_named_after_the_column_keep_that_name() {
    for (old, new) in [
        ("email::text", "contact::text AS email"),
        (
            "email::double precision",
            "contact::double precision AS email",
        ),
        ("email::text[]", "contact::text[] AS email"),
        ("cast(email as text)", "cast(contact as text) AS email"),
        ("(email)", "(contact) AS email"),
        ("email collate \"C\"", "contact collate \"C\" AS email"),
        (
            "case when id = 1 then '' else email end",
            "case when id = 1 then '' else contact end AS email",
        ),
        (
            "(select email from customers limit 1)",
            "(select contact AS email from customers limit 1)",
        ),
        ("email::text || 'x'", "contact::text || 'x'"),
        ("email::text is null", "contact::text is null"),
        ("email::text mail", "contact::text mail"),
    ] {
        proven(
            PG,
            &format!("with c as (select id, {old} from customers) select id from c"),
            &format!("with c as (select id, {new} from customers) select id from c"),
        );
    }
    proven(
        PG,
        "with c as (select email::text from customers) select c.email from c",
        "with c as (select contact::text AS email from customers) select c.email from c",
    );
    // Nothing reads the name here.
    proven(
        PG,
        "select email::text from customers",
        "select contact::text from customers",
    );
}

#[test]
fn an_oracle_returning_list_takes_no_alias() {
    proven(
        DatabaseType::Oracle,
        r#"create procedure p as v varchar2(10); begin delete from "customers" where "id" = 1 returning "email" into v; end;"#,
        r#"create procedure p as v varchar2(10); begin delete from "customers" where "id" = 1 returning "contact" into v; end;"#,
    );
}

#[test]
fn a_relation_that_may_take_the_new_column_name_is_listed() {
    let mut catalog = catalog(PG);
    catalog.mark_unclear(PG, "public", "suppliers");
    let target = target(PG, Some("email"), "contact");
    for sql in [
        "select email from suppliers",
        "select s.email from public.suppliers s",
    ] {
        let found = find(sql, &target, &catalog, Reading::default());
        assert_eq!(found.len(), 1, "{sql}");
        assert_eq!(found[0].certainty, Certainty::Unproven(Why::UnknownSource));
    }
}

#[test]
fn words_between_select_and_the_first_column_do_not_make_it_an_alias() {
    proven(
        DatabaseType::MySql,
        "select SQL_NO_CACHE SQL_CALC_FOUND_ROWS email from customers",
        "select SQL_NO_CACHE SQL_CALC_FOUND_ROWS contact from customers",
    );
    proven(
        DatabaseType::Oracle,
        r#"select unique "email" from "customers""#,
        r#"select unique "contact" from "customers""#,
    );
    proven(
        DatabaseType::BigQuery,
        "select as struct email from customers",
        "select as struct contact AS email from customers",
    );
    proven(
        DatabaseType::BigQuery,
        "select distinct as value email from customers",
        "select distinct as value contact from customers",
    );
}

#[test]
fn every_name_in_a_mysql_declare_list_is_a_variable() {
    for list in ["email, phone", "phone, email, fax"] {
        let sql = format!(
            "create procedure p() begin declare {list} varchar(50); select id from customers where email = 'x'; end"
        );
        let (text, whys) = column(DatabaseType::MySql, &sql);
        assert_eq!(text, sql);
        assert!(whys.contains(&Why::VariableWithSameName), "{whys:?}");
    }
}

/// Renames `dbo.customers` or its `email` where `archive` has the same table.
fn two_schemas(sql: &str, col: Option<&str>) -> (String, Vec<Why>) {
    let rows = ["dbo", "archive"]
        .iter()
        .flat_map(|s| ["id", "email"].map(|c| (s.to_string(), "customers".into(), c.to_string())));
    let catalog = Catalog::new(TDS, Some("dbo"), rows);
    let found = find(
        sql,
        &target(TDS, col, "contact"),
        &catalog,
        Reading::default(),
    );
    let whys = found.iter().filter_map(|f| match f.certainty {
        Certainty::Unproven(why) => Some(why),
        Certainty::Proven => None,
    });
    (apply(sql, &found), whys.collect())
}

#[test]
fn the_schema_before_a_table_decides_whose_column_it_is() {
    for from in [
        "FROM dbo.customers JOIN archive.customers ON 1 = 1",
        "FROM archive.customers JOIN dbo.customers ON 1 = 1",
        "FROM customers JOIN app.archive.customers ON 1 = 1",
    ] {
        let list = "SELECT dbo.customers.email, archive.customers.email";
        assert_eq!(
            two_schemas(&format!("{list} {from}"), Some("email")),
            (
                format!("SELECT dbo.customers.contact, archive.customers.email {from}"),
                vec![]
            )
        );
        let renamed = from
            .replace("dbo.customers", "dbo.contact")
            .replace("FROM customers", "FROM contact");
        assert_eq!(
            two_schemas(&format!("{list} {from}"), None),
            (
                format!("SELECT dbo.contact.email, archive.customers.email {renamed}"),
                vec![]
            )
        );
    }
    for (prefix, why) in [
        ("customers", Why::Ambiguous),
        ("app..customers", Why::SchemaNotStated),
        ("srv.app.dbo.customers", Why::SchemaNotStated),
    ] {
        let sql =
            format!("SELECT {prefix}.email FROM dbo.customers JOIN archive.customers ON 1 = 1");
        let (text, whys) = two_schemas(&sql, Some("email"));
        assert_eq!((text, whys), (sql.clone(), vec![why]), "{sql}");
        assert_eq!(two_schemas(&sql, None).1, [why], "{sql}");
    }
}

#[test]
fn an_update_from_a_table_of_the_same_name_is_left_alone() {
    let sql = "UPDATE customers SET email = 'x' FROM archive.customers";
    assert_eq!(
        two_schemas(sql, Some("email")),
        (sql.to_string(), vec![Why::UnknownSource])
    );
    assert_eq!(
        two_schemas(sql, None),
        (sql.to_string(), vec![Why::Ambiguous])
    );
    assert_eq!(
        two_schemas(
            "UPDATE customers SET email = 'x' FROM dbo.customers",
            Some("email")
        ),
        (
            "UPDATE customers SET contact = 'x' FROM dbo.customers".to_string(),
            vec![]
        )
    );
}

#[test]
fn nothing_is_certain_where_the_new_name_already_means_something_else() {
    // `contact` is a column of the outer `orders` until the rename.
    left(
        PG,
        "select 1 from orders o where exists (select 1 from customers where email = contact)",
        &[Why::NewNameTaken, Why::NewNameTaken],
    );
    left(
        PG,
        "select c.email from customers c natural join orders",
        &[Why::NewNameTaken, Why::JoinUsing],
    );
    left(
        PG,
        "select c.email from (select *, name as contact from customers) c",
        &[Why::NewNameTaken, Why::Star],
    );
    // An output name stays what `ORDER BY` reads first.
    proven(
        PG,
        "select lower(email) as contact from customers order by contact",
        "select lower(contact) as contact from customers order by contact",
    );
}

#[test]
fn a_parameter_with_the_new_name_makes_every_edit_of_the_routine_uncertain() {
    for (db, sql) in [
        (
            DatabaseType::MySql,
            "create procedure p(in contact varchar(50)) begin insert into customers (email) values (contact); end",
        ),
        (
            DatabaseType::MySql,
            "create procedure p() begin declare id, contact varchar(50); insert into customers (email) values (contact); end",
        ),
        (
            PG,
            "create function f(contact text) returns void as $$ insert into customers (email) values (contact) $$ language sql",
        ),
    ] {
        left(db, sql, &[Why::VariableWithSameName]);
    }
}

#[test]
fn the_new_name_in_another_role_does_not_untick_the_edits() {
    // A column of a temporary table is no variable.
    proven(
        TDS,
        "create procedure p as begin create table #t (contact varchar(50)); select id from customers where email = 'x'; end",
        "create procedure p as begin create table #t (contact varchar(50)); select id from customers where contact = 'x'; end",
    );
    let sql = "create procedure p() begin select 1 from orders where contact in ('a'); select id from customers where email = 'x'; end";
    let (text, _) = column(DatabaseType::MySql, sql);
    assert_eq!(text, sql.replace("email", "contact"));
    // The type of a cast.
    let (text, whys) = run(
        PG,
        "select id from customers where email::citext = 'x'",
        Some("email"),
        "citext",
        Reading::default(),
    );
    assert_eq!(text, "select id from customers where citext::citext = 'x'");
    assert_eq!(whys, []);
}

#[test]
fn a_path_with_a_database_is_listed_when_the_connection_names_none() {
    for (db, table) in [
        (TDS, "Shop.dbo.customers"),
        (TDS, "Shop..customers"),
        (DatabaseType::BigQuery, "proj.shop.customers"),
    ] {
        let sql = format!("SELECT id FROM {table} WHERE email = 'x'");
        for (col, why) in [
            (None, Why::DatabaseNotStated),
            (Some("email"), Why::UnknownSource),
        ] {
            let mut target = target(db, col, "contact");
            target.database = String::new();
            let found = find(&sql, &target, &catalog(db), Reading::default());
            assert_eq!(found.len(), 1, "{sql}");
            assert_eq!(found[0].certainty, Certainty::Unproven(why));
        }
    }
}
