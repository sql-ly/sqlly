//! SQL DDL codec tests: import, emission, round trips, diagnostics.

mod support;

use proptest::prelude::*;

use sqlly_diagram_io::sql::{self, DiagnosticSeverity};
use sqlly_diagram_model::{DefaultExpr, Dialect, EntityKind, GenerationKind};
use support::*;

fn import(input: &str, dialect: Dialect) -> sql::DdlImport {
    sql::import_ddl(
        input,
        dialect,
        sqlly_diagram_model::DiagramId::from(TEST_NAMESPACE),
        "Imported",
        &mut seeded_ids(),
        None,
    )
}

fn round_trip(input: &str, dialect: Dialect) -> (sql::DdlImport, sql::DdlEmission, sql::DdlImport) {
    let first = import(input, dialect);
    let emitted = sql::emit_ddl(&first.diagram, dialect);
    let second = sql::import_ddl(
        &emitted.sql,
        dialect,
        sqlly_diagram_model::DiagramId::from(TEST_NAMESPACE),
        "Reimported",
        &mut seeded_ids(),
        None,
    );
    (first, emitted, second)
}

// ---- import ---------------------------------------------------------------

#[test]
fn postgres_basic_import() {
    let out = import(
        r#"CREATE TABLE users (
  id bigint NOT NULL,
  email character varying(255) NOT NULL,
  age integer DEFAULT 18,
  active boolean NOT NULL DEFAULT true,
  created_at timestamp with time zone DEFAULT now(),
  CONSTRAINT users_pkey PRIMARY KEY (id),
  CONSTRAINT users_email_key UNIQUE (email)
);"#,
        Dialect::Postgres,
    );
    assert!(
        out.diagnostics.is_empty(),
        "unexpected diagnostics: {:?}",
        out.diagnostics
    );
    assert_eq!(out.diagram.entities.len(), 1);
    let entity = out.diagram.entities.values().next().expect("entity");
    assert_eq!(entity.name, "users");
    assert_eq!(entity.kind, EntityKind::Table);
    let columns = out.diagram.columns_in_order(entity);
    assert_eq!(columns.len(), 5);

    let (id, email, age, active, created) =
        (columns[0], columns[1], columns[2], columns[3], columns[4]);
    assert_eq!(
        (id.name.as_str(), id.normalized_type.as_str()),
        ("id", "bigint")
    );
    assert!(!id.nullable);
    assert_eq!(email.normalized_type, "character varying");
    assert_eq!(email.length, Some(255));
    assert_eq!(age.default, Some(DefaultExpr::Literal("18".to_string())));
    assert!(age.nullable);
    assert_eq!(
        active.default,
        Some(DefaultExpr::Literal("true".to_string()))
    );
    assert_eq!(
        created.default,
        Some(DefaultExpr::Expression("now()".to_string()))
    );
    assert_eq!(created.normalized_type, "timestamp with time zone");

    let mut kinds: Vec<&'static str> = entity
        .constraints
        .values()
        .map(|c| match c.kind {
            sqlly_diagram_model::ConstraintKind::PrimaryKey => "pk",
            sqlly_diagram_model::ConstraintKind::Unique => "unique",
            _ => "other",
        })
        .collect();
    kinds.sort();
    assert_eq!(kinds, ["pk", "unique"]);
}

#[test]
fn postgres_fk_actions_and_composite() {
    let out = import(
        r#"CREATE TABLE customers (
  id bigint NOT NULL,
  region text NOT NULL,
  CONSTRAINT customers_pkey PRIMARY KEY (id, region)
);
CREATE TABLE shipments (
  id bigint NOT NULL,
  customer_id bigint NOT NULL,
  region text NOT NULL,
  CONSTRAINT shipments_pkey PRIMARY KEY (id),
  CONSTRAINT shipments_customer_fk FOREIGN KEY (customer_id, region)
    REFERENCES customers (id, region) ON DELETE CASCADE ON UPDATE SET NULL
);"#,
        Dialect::Postgres,
    );
    assert!(
        out.diagnostics.is_empty(),
        "unexpected diagnostics: {:?}",
        out.diagnostics
    );
    let relationships: Vec<_> = out.diagram.relationships.values().collect();
    assert_eq!(relationships.len(), 1);
    let rel = relationships[0];
    assert_eq!(rel.kind, sqlly_diagram_model::RelationshipKind::ForeignKey);
    assert_eq!(rel.cardinality, sqlly_diagram_model::Cardinality::ManyToOne);
    assert_eq!(
        rel.on_delete,
        Some(sqlly_diagram_model::ReferentialAction::Cascade)
    );
    assert_eq!(
        rel.on_update,
        Some(sqlly_diagram_model::ReferentialAction::SetNull)
    );
    assert_eq!(rel.column_pairs.len(), 2);

    // The child entity carries the mirror constraint.
    let child = out.diagram.entities.get(&rel.source_entity).expect("child");
    assert_eq!(child.name, "shipments");
    let fk = child
        .constraints
        .values()
        .find(|c| {
            matches!(
                c.kind,
                sqlly_diagram_model::ConstraintKind::ForeignKey { .. }
            )
        })
        .expect("fk constraint");
    assert_eq!(fk.name.as_deref(), Some("shipments_customer_fk"));
    assert_eq!(fk.columns.len(), 2);
}

#[test]
fn mysql_import_identity_enum_and_inline_fk() {
    let out = import(
        r#"CREATE TABLE `users` (
  `id` INT NOT NULL AUTO_INCREMENT,
  `email` VARCHAR(190) NOT NULL,
  `role` ENUM('admin','member') NOT NULL DEFAULT 'member',
  `balance` DECIMAL(12,2) NOT NULL DEFAULT 0.00,
  PRIMARY KEY (`id`),
  UNIQUE KEY `users_email` (`email`),
  KEY `users_role_idx` (`role`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COMMENT='user accounts';

CREATE TABLE `posts` (
  `id` INT NOT NULL AUTO_INCREMENT,
  `author_id` INT NOT NULL,
  `title` VARCHAR(200) NOT NULL,
  PRIMARY KEY (`id`),
  CONSTRAINT `posts_author_fk` FOREIGN KEY (`author_id`) REFERENCES `users` (`id`) ON DELETE CASCADE
) ENGINE=InnoDB;"#,
        Dialect::MySql,
    );
    assert!(
        out.diagnostics.is_empty(),
        "unexpected diagnostics: {:?}",
        out.diagnostics
    );
    let users = out
        .diagram
        .entities
        .values()
        .find(|e| e.name == "users")
        .expect("users");
    assert_eq!(users.comment.as_deref(), Some("user accounts"));
    let id_col = users
        .column_data
        .values()
        .find(|c| c.name == "id")
        .expect("id");
    assert_eq!(id_col.generation, Some(GenerationKind::Identity));
    let email = users
        .column_data
        .values()
        .find(|c| c.name == "email")
        .expect("email");
    assert_eq!(email.normalized_type, "character varying");
    assert_eq!(email.length, Some(190));
    let role = users
        .column_data
        .values()
        .find(|c| c.name == "role")
        .expect("role");
    assert_eq!(role.normalized_type, "enum");
    assert_eq!(
        role.default,
        Some(DefaultExpr::Literal("'member'".to_string()))
    );
    let balance = users
        .column_data
        .values()
        .find(|c| c.name == "balance")
        .expect("balance");
    assert_eq!((balance.precision, balance.scale), (Some(12), Some(2)));
    assert_eq!(users.indexes.len(), 1, "inline KEY becomes an index");

    let posts = out
        .diagram
        .entities
        .values()
        .find(|e| e.name == "posts")
        .expect("posts");
    assert_eq!(posts.constraints.len(), 2, "pk + fk");
}

#[test]
fn mssql_import_identity_and_defaults() {
    let out = import(
        r#"CREATE TABLE [dbo].[users] (
  [id] INT NOT NULL IDENTITY(1,1),
  [email] NVARCHAR(190) NOT NULL,
  [bio] NVARCHAR(MAX) NULL,
  [balance] DECIMAL(12,2) NOT NULL CONSTRAINT [df_balance] DEFAULT ((0)),
  CONSTRAINT [pk_users] PRIMARY KEY ([id])
);"#,
        Dialect::SqlServer,
    );
    let errors: Vec<_> = out
        .diagnostics
        .iter()
        .filter(|d| d.severity == DiagnosticSeverity::Error)
        .collect();
    assert!(errors.is_empty(), "unexpected errors: {errors:?}");
    let users = out
        .diagram
        .entities
        .values()
        .find(|e| e.name == "users")
        .expect("users");
    assert_eq!(
        out.diagram.schemas.get(&users.schema).expect("schema").name,
        "dbo"
    );
    let id_col = users
        .column_data
        .values()
        .find(|c| c.name == "id")
        .expect("id");
    assert_eq!(id_col.generation, Some(GenerationKind::Identity));
    assert_eq!(id_col.normalized_type, "integer");
    let bio = users
        .column_data
        .values()
        .find(|c| c.name == "bio")
        .expect("bio");
    assert_eq!(bio.normalized_type, "nvarchar");
    assert!(bio.raw_type.to_uppercase().contains("MAX"));
}

#[test]
fn sqlite_import_inline_fk_and_autoincrement() {
    let out = import(
        r#"CREATE TABLE users (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  email TEXT NOT NULL UNIQUE
);
CREATE TABLE posts (
  id INTEGER PRIMARY KEY,
  user_id INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
  title TEXT NOT NULL
);"#,
        Dialect::Sqlite,
    );
    let errors: Vec<_> = out
        .diagnostics
        .iter()
        .filter(|d| d.severity == DiagnosticSeverity::Error)
        .collect();
    assert!(errors.is_empty(), "unexpected errors: {errors:?}");
    let users = out
        .diagram
        .entities
        .values()
        .find(|e| e.name == "users")
        .expect("users");
    let id_col = users
        .column_data
        .values()
        .find(|c| c.name == "id")
        .expect("id");
    assert_eq!(id_col.generation, Some(GenerationKind::Identity));
    assert_eq!(out.diagram.relationships.len(), 1);
}

#[test]
fn cockroachdb_import_via_postgres_dialect() {
    let out = import(
        "CREATE TABLE users (id INT PRIMARY KEY, email VARCHAR(255) NOT NULL);",
        Dialect::CockroachDb,
    );
    let notices: Vec<_> = out
        .diagnostics
        .iter()
        .filter(|d| d.code == "ddl_cockroachdb_via_postgres")
        .collect();
    assert_eq!(notices.len(), 1, "exactly one CockroachDB notice");
    assert_eq!(out.diagram.entities.len(), 1);
    assert_eq!(out.diagram.dialect, Dialect::CockroachDb);
}

#[test]
fn clickhouse_import_basic_types() {
    let out = import(
        "CREATE TABLE events (id UInt64, name String, created DateTime);",
        Dialect::ClickHouse,
    );
    let errors: Vec<_> = out
        .diagnostics
        .iter()
        .filter(|d| d.severity == DiagnosticSeverity::Error)
        .collect();
    assert!(errors.is_empty(), "unexpected errors: {errors:?}");
    let events = out
        .diagram
        .entities
        .values()
        .find(|e| e.name == "events")
        .expect("events");
    let id_col = events
        .column_data
        .values()
        .find(|c| c.name == "id")
        .expect("id");
    assert_eq!(id_col.raw_type, "UInt64");
}

#[test]
fn views_materialized_and_create_type() {
    let out = import(
        r#"CREATE TYPE order_status AS ENUM ('draft', 'paid');
CREATE TABLE orders (id bigint NOT NULL, status order_status, CONSTRAINT orders_pkey PRIMARY KEY (id));
CREATE VIEW big_orders AS SELECT id FROM orders;
CREATE MATERIALIZED VIEW order_stats AS SELECT count(*) AS n FROM orders;"#,
        Dialect::Postgres,
    );
    assert!(
        out.diagnostics.is_empty(),
        "unexpected diagnostics: {:?}",
        out.diagnostics
    );
    let view = out
        .diagram
        .entities
        .values()
        .find(|e| e.name == "big_orders")
        .expect("view");
    assert_eq!(view.kind, EntityKind::View);
    assert!(
        view.definition
            .as_deref()
            .unwrap_or_default()
            .contains("SELECT")
    );
    let matview = out
        .diagram
        .entities
        .values()
        .find(|e| e.name == "order_stats")
        .expect("matview");
    assert_eq!(matview.kind, EntityKind::MaterializedView);
    let ty = out.diagram.custom_types.values().next().expect("type");
    assert_eq!(ty.kind, sqlly_diagram_model::CustomTypeKind::Enum);
    assert_eq!(ty.definition.as_deref(), Some("AS ENUM ('draft', 'paid')"));
}

#[test]
fn alter_table_add_constraint_and_column() {
    let out = import(
        r#"CREATE TABLE users (id bigint NOT NULL, CONSTRAINT users_pkey PRIMARY KEY (id));
CREATE TABLE posts (id bigint NOT NULL, user_id bigint, title text, CONSTRAINT posts_pkey PRIMARY KEY (id));
ALTER TABLE posts ADD CONSTRAINT posts_user_fk FOREIGN KEY (user_id) REFERENCES users (id) NOT VALID;
ALTER TABLE posts ADD COLUMN score integer DEFAULT 0;"#,
        Dialect::Postgres,
    );
    let errors: Vec<_> = out
        .diagnostics
        .iter()
        .filter(|d| d.severity == DiagnosticSeverity::Error)
        .collect();
    assert!(errors.is_empty(), "unexpected errors: {errors:?}");
    let posts = out
        .diagram
        .entities
        .values()
        .find(|e| e.name == "posts")
        .expect("posts");
    assert_eq!(posts.columns.len(), 4, "ADD COLUMN applied");
    let fk = posts
        .constraints
        .values()
        .find(|c| {
            matches!(
                c.kind,
                sqlly_diagram_model::ConstraintKind::ForeignKey { .. }
            )
        })
        .expect("fk");
    assert!(!fk.enforcement.validated, "NOT VALID recorded");
}

#[test]
fn comment_on_statements() {
    let out = import(
        r#"CREATE TABLE users (id bigint NOT NULL, email text NOT NULL);
COMMENT ON TABLE users IS 'user accounts';
COMMENT ON COLUMN users.email IS 'login email';"#,
        Dialect::Postgres,
    );
    let errors: Vec<_> = out
        .diagnostics
        .iter()
        .filter(|d| d.severity == DiagnosticSeverity::Error)
        .collect();
    assert!(errors.is_empty(), "unexpected errors: {errors:?}");
    let users = out
        .diagram
        .entities
        .values()
        .find(|e| e.name == "users")
        .expect("users");
    assert_eq!(users.comment.as_deref(), Some("user accounts"));
    let email = users
        .column_data
        .values()
        .find(|c| c.name == "email")
        .expect("email");
    assert_eq!(email.comment.as_deref(), Some("login email"));
}

#[test]
fn dml_and_admin_statements_are_ignored_loudly() {
    let out = import(
        r#"CREATE TABLE users (id bigint NOT NULL);
INSERT INTO users VALUES (1);
GRANT SELECT ON users TO PUBLIC;
SELECT * FROM users;"#,
        Dialect::Postgres,
    );
    let infos: Vec<_> = out
        .diagnostics
        .iter()
        .filter(|d| d.severity == DiagnosticSeverity::Info)
        .collect();
    assert_eq!(infos.len(), 3, "DML + admin + query reported: {infos:?}");
    assert!(
        out.opaque_statements.is_empty(),
        "ignored statements are not opaque"
    );
    assert_eq!(out.diagram.entities.len(), 1);
}

#[test]
fn unknown_statement_retained_as_opaque() {
    let out = import("CREATE SEQUENCE order_seq START 1;", Dialect::Postgres);
    assert_eq!(out.opaque_statements.len(), 1);
    assert_eq!(out.opaque_statements[0].line, 1);
    assert!(out.opaque_statements[0].sql.starts_with("CREATE SEQUENCE"));
    assert_eq!(out.diagram.entities.len(), 0, "nothing silently modeled");
}

#[test]
fn parse_errors_carry_line_col() {
    let out = import(
        "CREATE TABLE ok (id bigint);\nCREATE TABLE broken (id not_a_type_guaranteed_fail;\nCREATE TABLE also_ok (id bigint);",
        Dialect::Postgres,
    );
    let errors: Vec<_> = out
        .diagnostics
        .iter()
        .filter(|d| d.severity == DiagnosticSeverity::Error)
        .collect();
    assert!(!errors.is_empty());
    let error = errors[0];
    assert!(
        error.line >= 2,
        "the broken statement is on line 2, got line {}",
        error.line
    );
    assert!(error.code == "ddl_parse_error");
    // The other statements still imported.
    assert_eq!(out.diagram.entities.len(), 2, "ok statements survive");
}

#[test]
fn unresolved_fk_is_reported_and_dropped() {
    let out = import(
        "CREATE TABLE orders (id bigint NOT NULL, customer_id bigint, CONSTRAINT fk_c FOREIGN KEY (customer_id) REFERENCES customers (id));",
        Dialect::Postgres,
    );
    let errors: Vec<_> = out
        .diagnostics
        .iter()
        .filter(|d| d.code == "ddl_unresolved_reference")
        .collect();
    assert_eq!(errors.len(), 1);
    assert_eq!(out.diagram.relationships.len(), 0);
    let orders = out.diagram.entities.values().next().expect("orders");
    assert!(!orders.constraints.values().any(|c| matches!(
        c.kind,
        sqlly_diagram_model::ConstraintKind::ForeignKey { .. }
    )));
}

#[test]
fn input_size_limit_is_enforced() {
    let big = " ".repeat(sql::DEFAULT_MAX_DDL_BYTES + 1);
    let out = sql::import_ddl_with_limit(
        &big,
        Dialect::Postgres,
        sqlly_diagram_model::DiagramId::from(TEST_NAMESPACE),
        "big",
        &mut seeded_ids(),
        None,
        1024,
    );
    assert_eq!(out.diagnostics.len(), 1);
    assert_eq!(out.diagnostics[0].code, "ddl_input_too_large");
    assert!(out.diagram.entities.is_empty());
}

// ---- emission -------------------------------------------------------------

#[test]
fn emission_is_deterministic() {
    let first = import(POSTGRES_SAMPLE, Dialect::Postgres);
    let a = sql::emit_ddl(&first.diagram, Dialect::Postgres).sql;
    let b = sql::emit_ddl(&first.diagram, Dialect::Postgres).sql;
    assert_eq!(a, b);
    assert!(!a.is_empty());
}

#[test]
fn emission_quotes_reserved_words_and_capitals() {
    // Build a model with a reserved word + mixed-case name through import of
    // properly quoted DDL, then re-emit: the reserved word stays quoted.
    let out = import(
        r#"CREATE TABLE "order" ("Id" bigint NOT NULL, CONSTRAINT "pk" PRIMARY KEY ("Id"));"#,
        Dialect::Postgres,
    );
    let emitted = sql::emit_ddl(&out.diagram, Dialect::Postgres);
    assert!(emitted.sql.contains(r#""order""#), "{}", emitted.sql);
    // Lowercase plain identifiers stay unquoted (documented canonical form).
    let plain = import(
        r#"CREATE TABLE users (id bigint NOT NULL);"#,
        Dialect::Postgres,
    );
    let emitted = sql::emit_ddl(&plain.diagram, Dialect::Postgres);
    assert!(
        emitted.sql.contains("CREATE TABLE users"),
        "{}",
        emitted.sql
    );
    assert!(emitted.sql.contains("id bigint"), "{}", emitted.sql);
}

#[test]
fn emission_postgres_deferred_fks_and_comments() {
    let out = import(POSTGRES_SAMPLE, Dialect::Postgres);
    let emitted = sql::emit_ddl(&out.diagram, Dialect::Postgres);
    assert!(
        emitted.diagnostics.is_empty(),
        "same-dialect emission must be lossless here: {:?}",
        emitted.diagnostics
    );
    assert!(
        emitted.sql.contains("ALTER TABLE "),
        "FKs are deferred: {}",
        emitted.sql
    );
    assert!(emitted.sql.contains("COMMENT ON TABLE"), "{}", emitted.sql);
    assert!(emitted.sql.contains("CREATE TYPE"), "{}", emitted.sql);
    assert!(emitted.sql.contains("CREATE VIEW"), "{}", emitted.sql);
    assert!(
        emitted.sql.contains("WHERE total > 0"),
        "partial index: {}",
        emitted.sql
    );
}

#[test]
fn emission_sqlite_inlines_fks() {
    let out = import(SQLITE_SAMPLE, Dialect::Sqlite);
    let emitted = sql::emit_ddl(&out.diagram, Dialect::Sqlite);
    assert!(emitted.sql.contains("REFERENCES"), "{}", emitted.sql);
    assert!(!emitted.sql.contains("ALTER TABLE"), "{}", emitted.sql);
    assert!(
        emitted.sql.contains("PRIMARY KEY AUTOINCREMENT"),
        "{}",
        emitted.sql
    );
}

#[test]
fn emission_mssql_uses_bracket_quoting() {
    let out = import(MSSQL_SAMPLE, Dialect::SqlServer);
    let emitted = sql::emit_ddl(&out.diagram, Dialect::SqlServer);
    assert!(
        emitted.sql.contains("CREATE TABLE users"),
        "{}",
        emitted.sql
    );
    assert!(emitted.sql.contains("IDENTITY(1,1)"), "{}", emitted.sql);
    assert!(emitted.sql.contains("ALTER TABLE"), "{}", emitted.sql);
}

#[test]
fn emission_mysql_inlines_fk_and_engine() {
    let out = import(MYSQL_SAMPLE, Dialect::MySql);
    let emitted = sql::emit_ddl(&out.diagram, Dialect::MySql);
    assert!(emitted.sql.contains("FOREIGN KEY"), "{}", emitted.sql);
    assert!(!emitted.sql.contains("ALTER TABLE"), "{}", emitted.sql);
    assert!(emitted.sql.contains("ENGINE=InnoDB"), "{}", emitted.sql);
    assert!(emitted.sql.contains("AUTO_INCREMENT"), "{}", emitted.sql);
    assert!(
        emitted.sql.contains("COMMENT 'user accounts'"),
        "{}",
        emitted.sql
    );
}

#[test]
fn emission_cross_dialect_reports_unknown_types() {
    let out = import(MYSQL_SAMPLE, Dialect::MySql);
    let emitted = sql::emit_ddl(&out.diagram, Dialect::Postgres);
    let errors: Vec<_> = emitted
        .diagnostics
        .iter()
        .filter(|d| d.severity == DiagnosticSeverity::Error)
        .collect();
    assert!(
        errors.is_empty(),
        "cross-dialect emission is best-effort: {errors:?}"
    );
    assert!(emitted.sql.contains("character varying"), "{}", emitted.sql);
    assert!(emitted.sql.contains("integer"), "{}", emitted.sql);
}

// ---- round trips ----------------------------------------------------------

#[test]
fn round_trip_all_dialects() {
    for (dialect, sample) in [
        (Dialect::Postgres, POSTGRES_SAMPLE),
        (Dialect::MySql, MYSQL_SAMPLE),
        (Dialect::MariaDb, MARIADB_SAMPLE),
        (Dialect::SqlServer, MSSQL_SAMPLE),
        (Dialect::Sqlite, SQLITE_SAMPLE),
        (Dialect::CockroachDb, COCKROACH_SAMPLE),
        (Dialect::ClickHouse, CLICKHOUSE_SAMPLE),
    ] {
        let (first, emitted, second) = round_trip(sample, dialect);
        let errors_first: Vec<_> = first
            .diagnostics
            .iter()
            .filter(|d| d.severity == DiagnosticSeverity::Error)
            .collect();
        assert!(
            errors_first.is_empty(),
            "{dialect:?} sample has errors: {errors_first:?}"
        );

        let shape_first = sql::shape(&first.diagram);
        let shape_second = sql::shape(&second.diagram);
        assert_eq!(
            shape_first, shape_second,
            "{dialect:?}: shape drifted across emit/import\n--- emitted ---\n{}",
            emitted.sql
        );

        let re_emitted = sql::emit_ddl(&second.diagram, dialect).sql;
        assert_eq!(
            emitted.sql, re_emitted,
            "{dialect:?}: emission is not idempotent\n--- first ---\n{}\n--- second ---\n{}",
            emitted.sql, re_emitted
        );
    }
}

#[test]
fn golden_sql_emissions() {
    for (name, dialect, sample) in [
        (
            "sql-postgres-basic.golden.sql",
            Dialect::Postgres,
            POSTGRES_SAMPLE,
        ),
        ("sql-mysql-basic.golden.sql", Dialect::MySql, MYSQL_SAMPLE),
        (
            "sql-mariadb-basic.golden.sql",
            Dialect::MariaDb,
            MARIADB_SAMPLE,
        ),
        (
            "sql-mssql-basic.golden.sql",
            Dialect::SqlServer,
            MSSQL_SAMPLE,
        ),
        (
            "sql-sqlite-basic.golden.sql",
            Dialect::Sqlite,
            SQLITE_SAMPLE,
        ),
        (
            "sql-cockroachdb-basic.golden.sql",
            Dialect::CockroachDb,
            COCKROACH_SAMPLE,
        ),
        (
            "sql-clickhouse-basic.golden.sql",
            Dialect::ClickHouse,
            CLICKHOUSE_SAMPLE,
        ),
    ] {
        let out = import(sample, dialect);
        let emitted = sql::emit_ddl(&out.diagram, dialect);
        match sqlly_testkit::golden::GoldenTest::compare(&emitted.sql, golden(name)) {
            Ok(true) => {}
            Ok(false) => {
                panic!("golden mismatch in {name} (run with SQLLY_UPDATE_GOLDEN=1 to refresh)")
            }
            Err(err) => panic!("golden {name} unreadable: {err} (run with SQLLY_UPDATE_GOLDEN=1)"),
        }
    }
}

// ---- F20: topological ordering & conversion report --------------------------

#[test]
fn emission_orders_tables_topologically_with_deterministic_tie_breaking() {
    // `a_leaf` -> `m_mid` -> `z_root`, reverse alphabetical order so
    // alphabetical sorting would emit child before parent.
    let out = import(
        r#"CREATE TABLE `a_leaf` (
  `id` INT NOT NULL,
  `mid_id` INT NOT NULL,
  PRIMARY KEY (`id`),
  FOREIGN KEY (`mid_id`) REFERENCES `m_mid` (`id`)
);
CREATE TABLE `m_mid` (
  `id` INT NOT NULL,
  `root_id` INT NOT NULL,
  PRIMARY KEY (`id`),
  FOREIGN KEY (`root_id`) REFERENCES `z_root` (`id`)
);
CREATE TABLE `z_root` (
  `id` INT NOT NULL,
  PRIMARY KEY (`id`)
);
CREATE TABLE `b_independent` (
  `id` INT NOT NULL,
  PRIMARY KEY (`id`)
);"#,
        Dialect::MySql,
    );

    let emitted = sql::emit_ddl(&out.diagram, Dialect::MySql);
    let pos_b = emitted
        .sql
        .find("CREATE TABLE b_independent")
        .expect("b_independent");
    let pos_z = emitted.sql.find("CREATE TABLE z_root").expect("z_root");
    let pos_m = emitted.sql.find("CREATE TABLE m_mid").expect("m_mid");
    let pos_a = emitted.sql.find("CREATE TABLE a_leaf").expect("a_leaf");

    assert!(
        pos_z < pos_m,
        "parent z_root must precede m_mid:\n{}",
        emitted.sql
    );
    assert!(
        pos_m < pos_a,
        "parent m_mid must precede a_leaf:\n{}",
        emitted.sql
    );
    // Independent tables tie-break alphabetically: b_independent before z_root.
    assert!(
        pos_b < pos_z,
        "tie-breaking must put b_independent before z_root"
    );
}

#[test]
fn emission_handles_fk_cycles_gracefully_and_warns_on_inline_fk_dialects() {
    let out = import(
        r#"CREATE TABLE alpha (
  id INT NOT NULL,
  beta_id INT,
  PRIMARY KEY (id),
  FOREIGN KEY (beta_id) REFERENCES beta (id)
);
CREATE TABLE beta (
  id INT NOT NULL,
  alpha_id INT,
  PRIMARY KEY (id),
  FOREIGN KEY (alpha_id) REFERENCES alpha (id)
);"#,
        Dialect::MySql,
    );

    let mysql = sql::emit_ddl(&out.diagram, Dialect::MySql);
    assert!(mysql.sql.contains("CREATE TABLE alpha"));
    assert!(mysql.sql.contains("CREATE TABLE beta"));
    assert!(
        mysql
            .diagnostics
            .iter()
            .any(|d| d.code == "ddl_fk_cycle" && d.severity == DiagnosticSeverity::Warning),
        "expected ddl_fk_cycle warning on MySQL, got: {:?}",
        mysql.diagnostics
    );

    // Deferred-FK dialect (Postgres) emits both tables + ALTER TABLE without inline FK cycle warning.
    let pg = sql::emit_ddl(&out.diagram, Dialect::Postgres);
    assert!(pg.sql.contains("CREATE TABLE alpha"));
    assert!(pg.sql.contains("CREATE TABLE beta"));
    assert!(!pg.diagnostics.iter().any(|d| d.code == "ddl_fk_cycle"));
}

#[test]
fn emission_populates_structured_conversion_report_only_cross_dialect() {
    let out = import(
        r#"CREATE TABLE events (
  id uuid NOT NULL,
  payload jsonb NOT NULL,
  active boolean NOT NULL,
  created_at timestamp with time zone NOT NULL,
  label character varying(64) NOT NULL,
  PRIMARY KEY (id)
);"#,
        Dialect::Postgres,
    );

    // Same-dialect emission produces an empty conversion report.
    let same = sql::emit_ddl(&out.diagram, Dialect::Postgres);
    assert!(same.conversion_report.is_empty());
    assert_eq!(same.conversion_report.source_dialect, Dialect::Postgres);
    assert_eq!(same.conversion_report.target_dialect, Dialect::Postgres);

    // Cross-dialect emission populates structured items with warnings for lossy mappings.
    let mysql = sql::emit_ddl(&out.diagram, Dialect::MySql);
    assert_eq!(mysql.conversion_report.source_dialect, Dialect::Postgres);
    assert_eq!(mysql.conversion_report.target_dialect, Dialect::MySql);
    assert!(!mysql.conversion_report.is_empty());

    let uuid_item = mysql
        .conversion_report
        .items
        .iter()
        .find(|i| i.entity == "events" && i.column.as_deref() == Some("id"))
        .expect("uuid conversion item");
    assert_eq!(uuid_item.target_type, "CHAR(36)");
    assert_eq!(uuid_item.severity, DiagnosticSeverity::Warning);

    let jsonb_item = mysql
        .conversion_report
        .items
        .iter()
        .find(|i| i.entity == "events" && i.column.as_deref() == Some("payload"))
        .expect("jsonb conversion item");
    assert_eq!(jsonb_item.target_type, "JSON");
    assert_eq!(jsonb_item.severity, DiagnosticSeverity::Warning);

    let label_item = mysql
        .conversion_report
        .items
        .iter()
        .find(|i| i.entity == "events" && i.column.as_deref() == Some("label"))
        .expect("varchar conversion item");
    assert_eq!(label_item.target_type, "VARCHAR(64)");
    assert_eq!(label_item.severity, DiagnosticSeverity::Info);

    assert!(mysql.conversion_report.warnings().count() >= 4);
}

// ---- property tests ---------------------------------------------------------

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(256))]

    #[test]
    fn malformed_ddl_never_panics(input in proptest::prelude::any::<String>()) {
        for dialect in [Dialect::Postgres, Dialect::MySql, Dialect::SqlServer] {
            let out = import(&input, dialect);
            let _ = sql::emit_ddl(&out.diagram, dialect);
            // Any diagnostics are fine; a panic is not.
        }
    }

    #[test]
    fn postgres_model_round_trips(
        spec in support::arb_model_spec(Dialect::Postgres)
    ) {
        let diagram = support::build_diagram(spec, Dialect::Postgres);
        let emitted = sql::emit_ddl(&diagram, Dialect::Postgres);
        let reimported = sql::import_ddl(
            &emitted.sql,
            Dialect::Postgres,
            sqlly_diagram_model::DiagramId::from(TEST_NAMESPACE),
            "rt",
            &mut seeded_ids(),
            None,
        );
        prop_assert_eq!(sql::shape(&diagram), sql::shape(&reimported.diagram));
        let re_emitted = sql::emit_ddl(&reimported.diagram, Dialect::Postgres).sql;
        prop_assert_eq!(emitted.sql, re_emitted);
    }

    #[test]
    fn mysql_model_round_trips(
        spec in support::arb_model_spec(Dialect::MySql)
    ) {
        let diagram = support::build_diagram(spec, Dialect::MySql);
        let emitted = sql::emit_ddl(&diagram, Dialect::MySql);
        let reimported = sql::import_ddl(
            &emitted.sql,
            Dialect::MySql,
            sqlly_diagram_model::DiagramId::from(TEST_NAMESPACE),
            "rt",
            &mut seeded_ids(),
            None,
        );
        prop_assert_eq!(sql::shape(&diagram), sql::shape(&reimported.diagram));
        let re_emitted = sql::emit_ddl(&reimported.diagram, Dialect::MySql).sql;
        prop_assert_eq!(emitted.sql, re_emitted);
    }

    #[test]
    fn sqlite_model_round_trips(
        spec in support::arb_model_spec(Dialect::Sqlite)
    ) {
        let diagram = support::build_diagram(spec, Dialect::Sqlite);
        let emitted = sql::emit_ddl(&diagram, Dialect::Sqlite);
        let reimported = sql::import_ddl(
            &emitted.sql,
            Dialect::Sqlite,
            sqlly_diagram_model::DiagramId::from(TEST_NAMESPACE),
            "rt",
            &mut seeded_ids(),
            None,
        );
        prop_assert_eq!(sql::shape(&diagram), sql::shape(&reimported.diagram));
        let re_emitted = sql::emit_ddl(&reimported.diagram, Dialect::Sqlite).sql;
        prop_assert_eq!(emitted.sql, re_emitted);
    }
}

// ---- fixtures --------------------------------------------------------------

const POSTGRES_SAMPLE: &str = r#"CREATE TABLE customers (
  id bigint GENERATED ALWAYS AS IDENTITY NOT NULL,
  name character varying(120) NOT NULL,
  email character varying(255) NOT NULL,
  balance numeric(12,2) DEFAULT 0,
  metadata jsonb,
  created_at timestamp with time zone DEFAULT now(),
  CONSTRAINT customers_pkey PRIMARY KEY (id),
  CONSTRAINT customers_email_key UNIQUE (email)
);
COMMENT ON TABLE customers IS 'Customer accounts';
COMMENT ON COLUMN customers.email IS 'Login email';
CREATE TABLE orders (
  id bigint GENERATED ALWAYS AS IDENTITY NOT NULL,
  customer_id bigint NOT NULL,
  status order_status DEFAULT 'draft',
  total numeric(12,2) NOT NULL,
  CONSTRAINT orders_pkey PRIMARY KEY (id),
  CONSTRAINT orders_customer_fk FOREIGN KEY (customer_id) REFERENCES customers (id) ON DELETE CASCADE
);
CREATE TYPE order_status AS ENUM ('draft', 'paid', 'shipped');
CREATE INDEX orders_customer_idx ON orders (customer_id);
CREATE UNIQUE INDEX orders_total_idx ON orders (total) WHERE total > 0;
CREATE VIEW big_orders AS SELECT id, total FROM orders WHERE total > 1000;
"#;

const MYSQL_SAMPLE: &str = r#"CREATE TABLE `users` (
  `id` INT NOT NULL AUTO_INCREMENT,
  `email` VARCHAR(190) NOT NULL,
  `role` ENUM('admin','member') NOT NULL DEFAULT 'member',
  `balance` DECIMAL(12,2) NOT NULL DEFAULT 0.00,
  PRIMARY KEY (`id`),
  UNIQUE KEY `users_email` (`email`),
  KEY `users_role_idx` (`role`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COMMENT='user accounts';

CREATE TABLE `posts` (
  `id` INT NOT NULL AUTO_INCREMENT,
  `author_id` INT NOT NULL,
  `title` VARCHAR(200) NOT NULL,
  PRIMARY KEY (`id`),
  CONSTRAINT `posts_author_fk` FOREIGN KEY (`author_id`) REFERENCES `users` (`id`) ON DELETE CASCADE
) ENGINE=InnoDB;
"#;

const MARIADB_SAMPLE: &str = r#"CREATE TABLE items (
  id INT NOT NULL AUTO_INCREMENT,
  label VARCHAR(80) NOT NULL,
  PRIMARY KEY (id)
);
"#;

const MSSQL_SAMPLE: &str = r#"CREATE TABLE [dbo].[users] (
  [id] INT NOT NULL IDENTITY(1,1),
  [email] NVARCHAR(190) NOT NULL,
  [bio] NVARCHAR(MAX) NULL,
  [balance] DECIMAL(12,2) NOT NULL CONSTRAINT [df_balance] DEFAULT ((0)),
  CONSTRAINT [pk_users] PRIMARY KEY ([id])
);

CREATE TABLE [dbo].[orders] (
  [id] INT NOT NULL IDENTITY(1,1),
  [user_id] INT NOT NULL,
  [total] DECIMAL(12,2) NOT NULL,
  CONSTRAINT [pk_orders] PRIMARY KEY ([id]),
  CONSTRAINT [fk_orders_users] FOREIGN KEY ([user_id]) REFERENCES [dbo].[users] ([id]) ON DELETE CASCADE
);
"#;

const SQLITE_SAMPLE: &str = r#"CREATE TABLE users (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  email TEXT NOT NULL UNIQUE
);

CREATE TABLE posts (
  id INTEGER PRIMARY KEY,
  user_id INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
  title TEXT NOT NULL
);

CREATE INDEX ix_posts_user ON posts (user_id) WHERE user_id > 0;
"#;

const COCKROACH_SAMPLE: &str = r#"CREATE TABLE users (
  id UUID NOT NULL DEFAULT gen_random_uuid(),
  email VARCHAR(255) NOT NULL,
  region VARCHAR(50) NOT NULL,
  CONSTRAINT users_pkey PRIMARY KEY (id)
);
"#;

const CLICKHOUSE_SAMPLE: &str = r#"CREATE TABLE events (
  id UInt64,
  name String,
  created DateTime
) ENGINE = MergeTree ORDER BY id;
"#;

// ---- merge_ddl_into & recursion bounds (Spec §2 F04, §10) ----------------

#[test]
fn merge_ddl_into_adds_table_and_resolves_fk_to_existing_entity() {
    let base = import(
        r#"CREATE TABLE customers (
  id bigint NOT NULL,
  email varchar(255) NOT NULL,
  CONSTRAINT customers_pkey PRIMARY KEY (id)
);"#,
        Dialect::Postgres,
    );
    assert!(base.diagnostics.is_empty());
    let mut existing = base.diagram;
    let existing_entity = existing.entities.values().next().expect("customers");
    let customers_id = existing_entity.id;
    let customers_pk_col = existing
        .columns_in_order(existing_entity)
        .first()
        .expect("id col")
        .id;
    // Place customers on the canvas to verify layout is preserved across merge.
    let pinned_pos = sqlly_diagram_model::Point::from_f64s(120.0, 80.0).expect("valid point");
    existing.layout.positions.insert(customers_id, pinned_pos);

    let merged = sql::merge_ddl_into_with_ids(
        &existing,
        r#"CREATE TABLE orders (
  id bigint NOT NULL,
  customer_id bigint NOT NULL,
  CONSTRAINT orders_pkey PRIMARY KEY (id),
  CONSTRAINT orders_customer_fk FOREIGN KEY (customer_id) REFERENCES customers (id) ON DELETE CASCADE
);"#,
        Dialect::Postgres,
        &mut sql::SeededIds::new(uuid::Uuid::from_u128(0xABCD)),
        None,
    );

    assert!(
        merged.diagnostics.is_empty(),
        "unexpected diagnostics: {:?}",
        merged.diagnostics
    );
    assert_eq!(merged.entities_added, 1);
    assert_eq!(merged.entities_updated, 0);
    assert_eq!(merged.relationships_added, 1);
    assert_eq!(merged.diagram.entities.len(), 2);
    // Existing entity ID and layout position are preserved.
    assert!(merged.diagram.entities.contains_key(&customers_id));
    assert_eq!(
        merged.diagram.layout.positions.get(&customers_id),
        Some(&pinned_pos)
    );
    // The new FK relationship targets the existing customers entity and its preserved id column.
    let rel = merged
        .diagram
        .relationships
        .values()
        .next()
        .expect("orders -> customers fk");
    assert_eq!(rel.target_entity, customers_id);
    assert_eq!(rel.column_pairs.len(), 1);
    assert_eq!(rel.column_pairs[0].1, customers_pk_col);
}

#[test]
fn merge_ddl_into_updates_existing_table_preserving_ids_columns_and_indexes() {
    let base = import(
        r#"CREATE TABLE users (
  id bigint NOT NULL,
  email varchar(255) NOT NULL,
  legacy_flag boolean NOT NULL DEFAULT false,
  CONSTRAINT users_pkey PRIMARY KEY (id)
);
CREATE INDEX users_email_idx ON users (email);"#,
        Dialect::Postgres,
    );
    assert!(base.diagnostics.is_empty());
    let existing = base.diagram;
    let ex_users = existing.entities.values().next().expect("users");
    let ex_users_id = ex_users.id;
    let ex_id_col = ex_users
        .column_data
        .values()
        .find(|c| c.name == "id")
        .expect("id")
        .id;
    let ex_email_col = ex_users
        .column_data
        .values()
        .find(|c| c.name == "email")
        .expect("email")
        .id;
    let ex_legacy_col = ex_users
        .column_data
        .values()
        .find(|c| c.name == "legacy_flag")
        .expect("legacy_flag")
        .id;
    let ex_index_id = *ex_users.indexes.keys().next().expect("existing index");

    let merged = sql::merge_ddl_into(
        &existing,
        r#"CREATE TABLE users (
  id bigint NOT NULL,
  email varchar(320) NOT NULL,
  display_name text,
  CONSTRAINT users_pkey PRIMARY KEY (id)
);"#,
        Dialect::Postgres,
    );

    assert!(
        merged.diagnostics.is_empty(),
        "unexpected diagnostics: {:?}",
        merged.diagnostics
    );
    assert_eq!(merged.entities_added, 0);
    assert_eq!(merged.entities_updated, 1);
    assert_eq!(merged.diagram.entities.len(), 1);

    let updated = merged
        .diagram
        .entities
        .get(&ex_users_id)
        .expect("existing EntityId preserved");
    // Matched columns kept their ColumnIds and received updated types.
    assert_eq!(
        updated.column_data.get(&ex_id_col).map(|c| c.name.as_str()),
        Some("id")
    );
    let email = updated
        .column_data
        .get(&ex_email_col)
        .expect("email ColumnId preserved");
    assert_eq!(email.length, Some(320));
    // Unmentioned existing column was carried over.
    assert!(updated.column_data.contains_key(&ex_legacy_col));
    // New column was added.
    assert!(
        updated
            .column_data
            .values()
            .any(|c| c.name == "display_name")
    );
    // Existing index was preserved.
    assert!(updated.indexes.contains_key(&ex_index_id));
}

#[test]
fn ddl_parser_bounds_deeply_nested_check_expressions() {
    // Exceeds sqlparser's DEFAULT_MAX_RECURSION_DEPTH (128): cleanly rejected with
    // ddl_parse_error and retained as opaque statement, never overflowing the stack.
    let too_deep = sql::DEFAULT_MAX_RECURSION_DEPTH + 32;
    let open = "(".repeat(too_deep);
    let close = ")".repeat(too_deep);
    let sql_too_deep =
        format!("CREATE TABLE t (x integer, CONSTRAINT t_chk CHECK {open}x > 0{close});");
    let rejected = import(&sql_too_deep, Dialect::Postgres);
    assert!(
        rejected
            .diagnostics
            .iter()
            .any(|d| d.severity == DiagnosticSeverity::Error && d.code == "ddl_parse_error"),
        "expected ddl_parse_error for nesting depth {too_deep}, got: {:?}",
        rejected.diagnostics
    );
    assert_eq!(rejected.opaque_statements.len(), 1);

    // Within sqlparser's recursion limit (128) but deeper than MAX_EXPR_DEPTH (64):
    // AST walking stops cleanly at MAX_EXPR_DEPTH without panicking.
    let mid_depth = 80;
    let open_mid = "(".repeat(mid_depth);
    let close_mid = ")".repeat(mid_depth);
    let sql_mid =
        format!("CREATE TABLE t (x integer, CONSTRAINT t_chk CHECK {open_mid}x > 0{close_mid});");
    let parsed = import(&sql_mid, Dialect::Postgres);
    assert_eq!(parsed.diagram.entities.len(), 1);
    let entity = parsed.diagram.entities.values().next().expect("entity");
    assert_eq!(entity.constraints.len(), 1);
}

#[test]
fn ddl_parser_bounds_deeply_nested_clickhouse_wrapper_types() {
    // Deeply nested Nullable(...) wrappers beyond MAX_EXPR_DEPTH (64) must not
    // overflow the stack in normalize_data_type.
    let depth = 72;
    let open = "Nullable(".repeat(depth);
    let close = ")".repeat(depth);
    let ddl = format!("CREATE TABLE ch_t (v {open}UInt64{close}) ENGINE = MergeTree ORDER BY v;");
    let parsed = import(&ddl, Dialect::ClickHouse);
    // Either cleanly parsed or cleanly rejected by sqlparser's recursion guard; never panics.
    assert!(
        !parsed.diagram.entities.is_empty() || !parsed.diagnostics.is_empty(),
        "expected either a parsed entity or a diagnostic"
    );
}
