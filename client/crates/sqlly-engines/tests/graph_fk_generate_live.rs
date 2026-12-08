//! Live checks for the generate-from-foreign-keys scripts (graph features 6
//! and 7): the draft each engine gets must actually run, copy the rows
//! into a working graph, and read back through the engine's graph catalog
//! (what the schema tree's Property Graphs folder shows).
//!
//! Opt-in, like the other `graph_*_live` suites: every test returns early
//! unless its variable is set, so a plain `cargo test` never touches a
//! server. The VM stage runs them against the `sqlly-graph-*` containers:
//!
//! ```text
//! SQLLY_GRAPH_PG_URL=postgres://postgres:pw@host:5432/postgres \
//! SQLLY_GRAPH_PG19_URL=postgres://postgres:pw@host:5433/postgres \
//! SQLLY_GRAPH_SQLSERVER_URL=sqlserver://sa:pw@host:1433/master?encrypt=false \
//!   cargo test -p sqlly-engines --test graph_fk_generate_live -- --nocapture
//! ```
//!
//! `SQLLY_GRAPH_PG_URL` should be an Apache AGE server (the AGE checks skip
//! when the extension cannot be created); `SQLLY_GRAPH_PG19_URL` a
//! PostgreSQL 19 server for the SQL/PGQ check (falls back to
//! `SQLLY_GRAPH_PG_URL` when that one is 19+). Each test creates and drops
//! its own `fkg` schemas / `sqlly_graph_fk` database.

#![cfg(not(target_arch = "wasm32"))]

use sqlly_core::provisioning::profile_from_parsed_url;
use sqlly_core::{CellValue, ConnectionProfile, MaterializedResultSet, parse_connection_url};
use sqlly_intel::graph::catalog::CatalogResult;
use sqlly_intel::graph::fk_generate::{
    FkColumnRow, FkForeignKeyRow, FkGenerateOptions, FkPrimaryKeyRow, FkSchema, ScriptOptions,
    draft_script, infer_graph,
};
use sqlly_intel::graph::{GraphTarget, graph_engine};
use sqlly_lang::graph::GraphDialect;

fn profile(var: &str) -> Option<ConnectionProfile> {
    let url = std::env::var(var).ok().filter(|v| !v.is_empty())?;
    let parsed = parse_connection_url(&url).unwrap_or_else(|e| panic!("{var}: {e:?}"));
    Some(profile_from_parsed_url("graph-fk-live", &parsed).expect("profile from URL"))
}

/// customers ← orders → employees, products, order_items (orders × products).
fn shop(schema: &str, int: &str, text: &str) -> FkSchema {
    let col = |table: &str, column: &str, ty: &str| FkColumnRow {
        schema: schema.into(),
        table: table.into(),
        column: column.into(),
        data_type: Some(ty.into()),
        nullable: Some(false),
    };
    let columns = vec![
        col("customers", "id", int),
        col("customers", "name", text),
        col("orders", "id", int),
        col("orders", "customer_id", int),
        col("products", "id", int),
        col("products", "title", text),
        col("order_items", "order_id", int),
        col("order_items", "product_id", int),
        col("order_items", "qty", int),
    ];
    let pk = |table: &str, column: &str, ordinal: i64| FkPrimaryKeyRow {
        schema: schema.into(),
        table: table.into(),
        column: column.into(),
        ordinal,
    };
    let pks = vec![
        pk("customers", "id", 1),
        pk("orders", "id", 1),
        pk("products", "id", 1),
        pk("order_items", "order_id", 1),
        pk("order_items", "product_id", 2),
    ];
    let fk = |name: &str, from: (&str, &str), to: &str| FkForeignKeyRow {
        constraint: name.into(),
        from_schema: schema.into(),
        from_table: from.0.into(),
        from_column: from.1.into(),
        to_schema: schema.into(),
        to_table: to.into(),
        to_column: "id".into(),
    };
    let fks = vec![
        fk("fk_order_customer", ("orders", "customer_id"), "customers"),
        fk("fk_item_order", ("order_items", "order_id"), "orders"),
        fk("fk_item_product", ("order_items", "product_id"), "products"),
    ];
    FkSchema::from_rows(&columns, &pks, &fks)
}

/// The relational tables the draft is built over: 3 customers, 4 orders,
/// 2 products, 5 order lines.
fn relational_ddl(schema: &str, text: &str) -> Vec<String> {
    vec![
        format!("CREATE TABLE {schema}.customers (id int PRIMARY KEY, name {text} NOT NULL)"),
        format!(
            "CREATE TABLE {schema}.orders (id int PRIMARY KEY, customer_id int NOT NULL REFERENCES {schema}.customers (id))"
        ),
        format!("CREATE TABLE {schema}.products (id int PRIMARY KEY, title {text} NOT NULL)"),
        format!(
            "CREATE TABLE {schema}.order_items (order_id int NOT NULL REFERENCES {schema}.orders (id), product_id int NOT NULL REFERENCES {schema}.products (id), qty int NOT NULL, PRIMARY KEY (order_id, product_id))"
        ),
        format!("INSERT INTO {schema}.customers VALUES (1, 'Ann'), (2, 'Bo'), (3, 'Cy')"),
        format!("INSERT INTO {schema}.orders VALUES (10, 1), (11, 1), (12, 2), (13, 3)"),
        format!("INSERT INTO {schema}.products VALUES (100, 'Pen'), (101, 'Ink')"),
        format!(
            "INSERT INTO {schema}.order_items VALUES (10, 100, 1), (10, 101, 2), (11, 100, 1), (12, 101, 5), (13, 100, 3)"
        ),
    ]
}

/// Split a draft script into statements (one per `;` line end), dropping the
/// header comment.
fn statements(script: &str) -> Vec<String> {
    let body: String = script
        .lines()
        .filter(|l| !l.trim_start().starts_with("--"))
        .collect::<Vec<_>>()
        .join("\n");
    body.split(";\n")
        .map(|s| s.trim().trim_end_matches(';').trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn scalar_i64(sets: &[MaterializedResultSet]) -> i64 {
    match sets
        .first()
        .and_then(|s| s.rows.first())
        .and_then(|r| r.first())
    {
        Some(CellValue::I64(n)) => *n,
        Some(CellValue::String(s)) => s.trim().parse().expect("numeric text"),
        Some(CellValue::F64(f)) => *f as i64,
        other => panic!("expected a count, got {other:?}"),
    }
}

fn catalog_results<'a>(
    ids: &'a [String],
    sets: &'a [MaterializedResultSet],
) -> Vec<CatalogResult<'a>> {
    ids.iter()
        .zip(sets)
        .map(|(id, set)| CatalogResult {
            id,
            columns: &set.columns,
            rows: &set.rows,
        })
        .collect()
}

fn draft(schema: &FkSchema, name: &str) -> sqlly_intel::graph::fk_generate::FkGraphDraft {
    let d = infer_graph(
        schema,
        &FkGenerateOptions {
            graph_name: name.into(),
            ..FkGenerateOptions::default()
        },
    );
    assert!(d.warnings.is_empty(), "{:?}", d.warnings);
    assert_eq!(d.graph.vertex_tables.len(), 3);
    assert_eq!(d.graph.edge_tables.len(), 2);
    d
}

// ---- PostgreSQL: Apache AGE and SQL/PGQ ------------------------------------------

async fn pg_setup(client: &sqlly_engines::pg::PgClient) {
    use sqlly_engines::pg::execute_batch_on_client;
    execute_batch_on_client(
        client,
        "DROP SCHEMA IF EXISTS fkg CASCADE; CREATE SCHEMA fkg",
    )
    .await
    .expect("fresh schema");
    for stmt in relational_ddl("fkg", "text") {
        execute_batch_on_client(client, &stmt)
            .await
            .unwrap_or_else(|e| panic!("{stmt}: {e}"));
    }
}

async fn pg_count(client: &sqlly_engines::pg::PgClient, sql: &str) -> i64 {
    let sets = sqlly_engines::pg::query_rows_on_client(client, sql, &[])
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
    scalar_i64(&sets)
}

#[tokio::test]
async fn age_draft_loads_rows_and_reads_back_through_the_catalog() {
    let Some(profile) = profile("SQLLY_GRAPH_PG_URL") else {
        return;
    };
    use sqlly_engines::pg::{execute_batch_on_client, open_client, query_rows_on_client};
    let client = open_client(&profile).await.expect("connect");
    if execute_batch_on_client(&client, "CREATE EXTENSION IF NOT EXISTS age")
        .await
        .is_err()
    {
        eprintln!("skipping: Apache AGE is not installable on this server");
        return;
    }
    pg_setup(&client).await;
    execute_batch_on_client(
        &client,
        "LOAD 'age'; SET search_path = ag_catalog, \"$user\", public; \
         DO $$ BEGIN PERFORM ag_catalog.drop_graph('fkg_shop', true); \
         EXCEPTION WHEN others THEN NULL; END $$",
    )
    .await
    .expect("drop old graph");

    let d = draft(&shop("fkg", "integer", "text"), "fkg_shop");
    let script = draft_script(
        GraphTarget::Native(GraphDialect::PgAge),
        &d.graph,
        &ScriptOptions::default(),
    )
    .expect("AGE script");
    for stmt in statements(&script) {
        execute_batch_on_client(&client, &stmt)
            .await
            .unwrap_or_else(|e| panic!("{stmt}: {e}"));
    }

    assert_eq!(
        pg_count(&client, "SELECT count(*) FROM fkg_shop.\"Customer\"").await,
        3
    );
    assert_eq!(
        pg_count(&client, "SELECT count(*) FROM fkg_shop.\"Order\"").await,
        4
    );
    assert_eq!(
        pg_count(&client, "SELECT count(*) FROM fkg_shop.\"OrderItem\"").await,
        5
    );
    // Every HasCustomer edge joins an order vertex to its customer vertex.
    assert_eq!(
        pg_count(
            &client,
            "SELECT count(*) FROM fkg_shop.\"HasCustomer\" e \
             JOIN fkg_shop.\"Order\" o ON o.id = e.start_id \
             JOIN fkg_shop.\"Customer\" c ON c.id = e.end_id",
        )
        .await,
        4
    );

    // The schema tree reads the graph back through the AGE catalog.
    let engine = graph_engine(GraphTarget::Native(GraphDialect::PgAge));
    let queries = engine.list_graphs_queries();
    let mut sets = Vec::new();
    for q in &queries {
        let mut s = query_rows_on_client(&client, &q.text, &[])
            .await
            .unwrap_or_else(|e| panic!("{}: {e}", q.text));
        sets.push(s.remove(0));
    }
    let ids: Vec<String> = queries.iter().map(|q| q.id.clone()).collect();
    let graphs = engine
        .parse_graphs(&catalog_results(&ids, &sets))
        .expect("parse AGE catalog");
    let g = graphs
        .iter()
        .find(|g| g.name == "fkg_shop")
        .expect("fkg_shop listed");
    assert_eq!(g.vertex_labels().len(), 3, "{:?}", g.vertex_labels());
    assert!(g.edge_labels().contains(&"HasCustomer"));
    assert!(g.edge_labels().contains(&"OrderItem"));

    execute_batch_on_client(
        &client,
        "SELECT ag_catalog.drop_graph('fkg_shop', true); DROP SCHEMA fkg CASCADE",
    )
    .await
    .expect("cleanup");
}

#[tokio::test]
async fn sql_pgq_draft_creates_a_queryable_property_graph() {
    let Some(profile) = profile("SQLLY_GRAPH_PG19_URL").or_else(|| profile("SQLLY_GRAPH_PG_URL"))
    else {
        return;
    };
    use sqlly_engines::pg::{execute_batch_on_client, open_client};
    let client = open_client(&profile).await.expect("connect");
    let version = pg_count(&client, "SELECT current_setting('server_version_num')::int").await;
    if version < 190000 {
        eprintln!("skipping: SQL/PGQ needs PostgreSQL 19 (server is {version})");
        return;
    }
    pg_setup(&client).await;
    let d = draft(&shop("fkg", "integer", "text"), "fkg_pgq");
    let mut graph = d.graph.clone();
    graph.schema = Some("fkg".into());
    let script = draft_script(
        GraphTarget::Native(GraphDialect::PgPgq),
        &graph,
        &ScriptOptions::default(),
    )
    .expect("PGQ script");
    for stmt in statements(&script) {
        execute_batch_on_client(&client, &stmt)
            .await
            .unwrap_or_else(|e| panic!("{stmt}: {e}"));
    }
    assert_eq!(
        pg_count(
            &client,
            "SELECT count(*) FROM GRAPH_TABLE (fkg.fkg_pgq \
             MATCH (o IS \"Order\")-[IS \"HasCustomer\"]->(c IS \"Customer\") \
             COLUMNS (o.id AS order_id, c.name AS customer))",
        )
        .await,
        4
    );
    assert_eq!(
        pg_count(
            &client,
            "SELECT count(*) FROM GRAPH_TABLE (fkg.fkg_pgq \
             MATCH (o IS \"Order\")-[i IS \"OrderItem\"]->(p IS \"Product\") \
             WHERE p.title = 'Pen' COLUMNS (i.qty AS qty))",
        )
        .await,
        3
    );
    execute_batch_on_client(&client, "DROP SCHEMA fkg CASCADE")
        .await
        .expect("cleanup");
}

/// Chinook's clashes in miniature: `first_name` and `title` with different
/// varchar lengths on two tables, `name` on four. All inside a transaction
/// that is rolled back, so nothing is left on the server.
#[tokio::test]
async fn sql_pgq_draft_renames_properties_whose_types_differ() {
    let Some(profile) = profile("SQLLY_GRAPH_PG19_URL").or_else(|| profile("SQLLY_GRAPH_PG_URL"))
    else {
        return;
    };
    use sqlly_engines::pg::{execute_batch_on_client, open_client, query_rows_on_client};
    use sqlly_intel::graph::fk_generate::exact_column_type_queries;
    use sqlly_lang::sqlmodel::DatabaseType;
    let client = open_client(&profile).await.expect("connect");
    let version = pg_count(&client, "SELECT current_setting('server_version_num')::int").await;
    if version < 190000 {
        eprintln!("skipping: SQL/PGQ needs PostgreSQL 19 (server is {version})");
        return;
    }
    execute_batch_on_client(&client, "BEGIN")
        .await
        .expect("begin");
    for stmt in [
        "CREATE SCHEMA fkg_types",
        "CREATE TABLE fkg_types.artist (artist_id int PRIMARY KEY, name varchar(120))",
        "CREATE TABLE fkg_types.genre (genre_id int PRIMARY KEY, name varchar(120))",
        "CREATE TABLE fkg_types.media_type (media_type_id int PRIMARY KEY, name varchar(120))",
        "CREATE TABLE fkg_types.album (album_id int PRIMARY KEY, title varchar(160) NOT NULL, artist_id int NOT NULL REFERENCES fkg_types.artist)",
        "CREATE TABLE fkg_types.track (track_id int PRIMARY KEY, name varchar(200) NOT NULL, album_id int REFERENCES fkg_types.album, genre_id int REFERENCES fkg_types.genre, media_type_id int NOT NULL REFERENCES fkg_types.media_type)",
        "CREATE TABLE fkg_types.employee (employee_id int PRIMARY KEY, first_name varchar(20) NOT NULL, title varchar(30))",
        "CREATE TABLE fkg_types.customer (customer_id int PRIMARY KEY, first_name varchar(40) NOT NULL, support_rep_id int REFERENCES fkg_types.employee)",
        "INSERT INTO fkg_types.artist VALUES (1, 'Iron Maiden')",
        "INSERT INTO fkg_types.genre VALUES (1, 'Metal')",
        "INSERT INTO fkg_types.album VALUES (1, 'Killers', 1)",
        "INSERT INTO fkg_types.media_type VALUES (1, 'MPEG audio file')",
        "INSERT INTO fkg_types.track VALUES (1, 'Wrathchild', 1, 1, 1)",
        "INSERT INTO fkg_types.employee VALUES (1, 'Jane', 'Sales Support Agent')",
        "INSERT INTO fkg_types.customer VALUES (1, 'Luís', 1)",
    ] {
        execute_batch_on_client(&client, stmt)
            .await
            .unwrap_or_else(|e| panic!("{stmt}: {e}"));
    }
    // What the bulk column listing gives: bare types, no lengths.
    let bare = |t: &str, c: &str, ty: &str| FkColumnRow {
        schema: "fkg_types".into(),
        table: t.into(),
        column: c.into(),
        data_type: Some(ty.into()),
        nullable: Some(true),
    };
    let (vc, int) = ("character varying", "integer");
    let columns = vec![
        bare("artist", "artist_id", int),
        bare("artist", "name", vc),
        bare("genre", "genre_id", int),
        bare("genre", "name", vc),
        bare("media_type", "media_type_id", int),
        bare("media_type", "name", vc),
        bare("album", "album_id", int),
        bare("album", "title", vc),
        bare("album", "artist_id", int),
        bare("track", "track_id", int),
        bare("track", "name", vc),
        bare("track", "album_id", int),
        bare("track", "genre_id", int),
        bare("track", "media_type_id", int),
        // Catalog order (by table name): customer before employee, so on
        // the first_name tie customer keeps the plain name.
        bare("customer", "customer_id", int),
        bare("customer", "first_name", vc),
        bare("customer", "support_rep_id", int),
        bare("employee", "employee_id", int),
        bare("employee", "first_name", vc),
        bare("employee", "title", vc),
    ];
    let pk = |t: &str, c: &str| FkPrimaryKeyRow {
        schema: "fkg_types".into(),
        table: t.into(),
        column: c.into(),
        ordinal: 1,
    };
    let pks = vec![
        pk("artist", "artist_id"),
        pk("genre", "genre_id"),
        pk("media_type", "media_type_id"),
        pk("album", "album_id"),
        pk("track", "track_id"),
        pk("employee", "employee_id"),
        pk("customer", "customer_id"),
    ];
    let fk = |from: (&str, &str), to: (&str, &str)| FkForeignKeyRow {
        constraint: format!("{}_{}_fkey", from.0, from.1),
        from_schema: "fkg_types".into(),
        from_table: from.0.into(),
        from_column: from.1.into(),
        to_schema: "fkg_types".into(),
        to_table: to.0.into(),
        to_column: to.1.into(),
    };
    let fks = vec![
        fk(("album", "artist_id"), ("artist", "artist_id")),
        fk(("track", "album_id"), ("album", "album_id")),
        fk(("track", "genre_id"), ("genre", "genre_id")),
        fk(("track", "media_type_id"), ("media_type", "media_type_id")),
        fk(("customer", "support_rep_id"), ("employee", "employee_id")),
    ];
    let mut schema = FkSchema::from_rows(&columns, &pks, &fks);
    // The dialog's exact-type pass restores the lengths from the server.
    let queries = exact_column_type_queries(DatabaseType::Postgres);
    let mut sets = Vec::new();
    for q in &queries {
        let mut s = query_rows_on_client(&client, &q.text, &[])
            .await
            .unwrap_or_else(|e| panic!("{}: {e}", q.text));
        sets.push(s.remove(0));
    }
    let ids: Vec<String> = queries.iter().map(|q| q.id.clone()).collect();
    schema.apply_exact_types(&catalog_results(&ids, &sets));
    let d = infer_graph(
        &schema,
        &FkGenerateOptions {
            graph_name: "fkg_types_graph".into(),
            graph_schema: Some("fkg_types".into()),
            ..FkGenerateOptions::default()
        },
    );
    let script = draft_script(
        GraphTarget::Native(GraphDialect::PgPgq),
        &d.graph,
        &ScriptOptions::default(),
    )
    .expect("PGQ script");
    for name in ["employee_first_name", "employee_title", "track_name"] {
        assert!(script.contains(&format!(" AS {name}")), "{name}: {script}");
    }
    for stmt in statements(&script) {
        execute_batch_on_client(&client, &stmt)
            .await
            .unwrap_or_else(|e| panic!("{stmt}: {e}"));
    }
    assert_eq!(
        pg_count(
            &client,
            "SELECT count(*) FROM GRAPH_TABLE (fkg_types.fkg_types_graph \
             MATCH (c IS \"Customer\")-[IS \"SupportRep\"]->(e IS \"Employee\") \
             WHERE c.first_name = 'Luís' AND e.employee_first_name = 'Jane' \
             COLUMNS (e.employee_title AS title))",
        )
        .await,
        1
    );
    assert_eq!(
        pg_count(
            &client,
            "SELECT count(*) FROM GRAPH_TABLE (fkg_types.fkg_types_graph \
             MATCH (t IS \"Track\")-[IS \"HasAlbum\"]->(a IS \"Album\")-[IS \"HasArtist\"]->(r IS \"Artist\") \
             WHERE t.track_name = 'Wrathchild' AND a.title = 'Killers' COLUMNS (r.name AS artist))",
        )
        .await,
        1
    );
    execute_batch_on_client(&client, "ROLLBACK")
        .await
        .expect("rollback");
}

// ---- SQL Server ----------------------------------------------------------------

#[tokio::test]
async fn sqlserver_draft_builds_node_and_edge_tables_and_reads_back() {
    let Some(profile) = profile("SQLLY_GRAPH_SQLSERVER_URL") else {
        return;
    };
    use sqlly_engines::tds::{execute_batch_on_client, open_client, query_rows_on_client};
    let mut client = open_client(&profile).await.expect("connect");
    for stmt in [
        "IF DB_ID(N'sqlly_graph_fk') IS NOT NULL BEGIN ALTER DATABASE sqlly_graph_fk SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE sqlly_graph_fk; END",
        "CREATE DATABASE sqlly_graph_fk",
        "USE sqlly_graph_fk",
        "EXEC(N'CREATE SCHEMA fkg')",
    ] {
        execute_batch_on_client(&mut client, stmt)
            .await
            .unwrap_or_else(|e| panic!("{stmt}: {e}"));
    }
    for stmt in relational_ddl("fkg", "nvarchar(100)") {
        execute_batch_on_client(&mut client, &stmt)
            .await
            .unwrap_or_else(|e| panic!("{stmt}: {e}"));
    }
    let d = draft(&shop("fkg", "int", "nvarchar"), "graph");
    let script = draft_script(
        GraphTarget::Native(GraphDialect::SqlServer),
        &d.graph,
        &ScriptOptions {
            sqlserver_schema: "fkg_graph".into(),
            copy_data: true,
        },
    )
    .expect("SQL Server script");
    for stmt in statements(&script) {
        execute_batch_on_client(&mut client, &stmt)
            .await
            .unwrap_or_else(|e| panic!("{stmt}: {e}"));
    }
    let count = |sets: Vec<MaterializedResultSet>| scalar_i64(&sets);
    let sets = query_rows_on_client(&mut client, "SELECT COUNT(*) FROM fkg_graph.customers", &[])
        .await
        .expect("count customers");
    assert_eq!(count(sets), 3);
    let sets = query_rows_on_client(
        &mut client,
        "SELECT COUNT(*) FROM fkg_graph.orders o, fkg_graph.orders_customer e, fkg_graph.customers c \
         WHERE MATCH(o-(e)->c)",
        &[],
    )
    .await
    .expect("MATCH orders to customers");
    assert_eq!(count(sets), 4);
    let sets = query_rows_on_client(
        &mut client,
        "SELECT SUM(i.qty) FROM fkg_graph.orders o, fkg_graph.order_items i, fkg_graph.products p \
         WHERE MATCH(o-(i)->p) AND p.title = N'Pen'",
        &[],
    )
    .await
    .expect("MATCH order lines");
    assert_eq!(count(sets), 5);

    // The schema tree reads the node/edge tables back as one graph.
    let engine = graph_engine(GraphTarget::Native(GraphDialect::SqlServer));
    let queries = engine.list_graphs_queries();
    let mut sets = Vec::new();
    for q in &queries {
        let mut s = query_rows_on_client(&mut client, &q.text, &[])
            .await
            .unwrap_or_else(|e| panic!("{}: {e}", q.text));
        sets.push(s.remove(0));
    }
    let ids: Vec<String> = queries.iter().map(|q| q.id.clone()).collect();
    let graphs = engine
        .parse_graphs(&catalog_results(&ids, &sets))
        .expect("parse SQL Server catalog");
    let g = &graphs[0];
    assert!(g.vertex("fkg_graph.customers").is_some(), "{g:?}");
    let e = g.edge("fkg_graph.orders_customer").expect("edge table");
    assert_eq!(e.connections.len(), 1);
    assert_eq!(e.connections[0].source.vertex, "fkg_graph.orders");
    assert_eq!(e.connections[0].destination.vertex, "fkg_graph.customers");

    for stmt in [
        "USE master",
        "ALTER DATABASE sqlly_graph_fk SET SINGLE_USER WITH ROLLBACK IMMEDIATE",
        "DROP DATABASE sqlly_graph_fk",
    ] {
        execute_batch_on_client(&mut client, stmt)
            .await
            .unwrap_or_else(|e| panic!("{stmt}: {e}"));
    }
}

#[test]
fn statements_split_on_line_ends_and_drop_the_header() {
    let s = statements("-- Draft\nCREATE X\n  (a);\nINSERT 1;\nINSERT 2;\n");
    assert_eq!(s, vec!["CREATE X\n  (a)", "INSERT 1", "INSERT 2"]);
}
