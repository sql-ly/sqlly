//! CREATE DATABASE / DROP DATABASE text per engine, plus the catalog queries
//! that fill the dialog's pickers and typed fallbacks for when they cannot run.

use sqlly_core::{ConnectionKind, DatabaseType};

use crate::metadata::escape_literal;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CreateDatabaseSpec {
    pub name: String,
    /// PostgreSQL OWNER; ignored elsewhere.
    pub owner: Option<String>,
    /// PostgreSQL ENCODING (e.g. UTF8); MySQL CHARACTER SET; ignored on SQL Server.
    pub encoding: Option<String>,
    /// PostgreSQL LC_COLLATE/LC_CTYPE (both set to this), MySQL COLLATE, SQL Server COLLATE.
    pub collation: Option<String>,
    /// PostgreSQL TEMPLATE; `template0` is required when LC_* differ from the cluster default.
    pub template: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DropDatabaseSpec {
    pub name: String,
    /// PostgreSQL 13+: `WITH (FORCE)`.
    pub force: bool,
    /// SQL Server: prepend `ALTER DATABASE .. SET SINGLE_USER WITH ROLLBACK IMMEDIATE;`.
    pub single_user: bool,
    /// Emit `IF EXISTS` where the engine supports it (PG, MySQL, SQL Server 2016+).
    pub if_exists: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RenameDatabaseSpec {
    pub name: String,
    pub new_name: String,
    /// End the other sessions on the database first: PostgreSQL
    /// `pg_terminate_backend` over `pg_stat_activity`; SQL Server
    /// `SET SINGLE_USER WITH ROLLBACK IMMEDIATE` (and back to MULTI_USER).
    pub disconnect_others: bool,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum DatabaseDdlError {
    #[error("SQLite databases are files — create one from New Connection")]
    Unsupported,
    #[error("Enter a database name")]
    EmptyName,
    #[error("{0}")]
    InvalidOption(String),
    #[error("Enter a different name")]
    SameName,
}

impl DatabaseDdlError {
    pub fn message(&self) -> sqlly_core::DisplayMessage {
        match self {
            Self::Unsupported => sqlly_core::DisplayMessage::new(
                "services.database_ddl.errors.unsupported",
                self.to_string(),
            ),
            Self::EmptyName => sqlly_core::DisplayMessage::new(
                "services.database_ddl.errors.empty_name",
                self.to_string(),
            ),
            Self::InvalidOption(detail) => sqlly_core::DisplayMessage::new(
                "services.database_ddl.errors.invalid_option",
                self.to_string(),
            )
            .with_arg(
                "option",
                detail.strip_prefix("Invalid option: ").unwrap_or(detail),
            ),
            Self::SameName => sqlly_core::DisplayMessage::new(
                "services.database_ddl.errors.same_name",
                self.to_string(),
            ),
        }
    }
}

pub fn create_database_sql(
    db: DatabaseType,
    spec: &CreateDatabaseSpec,
) -> Result<String, DatabaseDdlError> {
    match db.connection_kind() {
        ConnectionKind::PostgresWire => create_postgres(db, spec),
        ConnectionKind::MySqlWire => create_mysql(db, spec),
        ConnectionKind::Tds => create_tds(db, spec),
        ConnectionKind::SqliteFile => Err(DatabaseDdlError::Unsupported),
        _ => Err(DatabaseDdlError::Unsupported),
    }
}

pub fn drop_database_sql(
    db: DatabaseType,
    spec: &DropDatabaseSpec,
) -> Result<String, DatabaseDdlError> {
    match db.connection_kind() {
        ConnectionKind::PostgresWire => drop_postgres(db, spec),
        ConnectionKind::MySqlWire => drop_mysql(db, spec),
        ConnectionKind::Tds => drop_tds(db, spec),
        ConnectionKind::SqliteFile => Err(DatabaseDdlError::Unsupported),
        _ => Err(DatabaseDdlError::Unsupported),
    }
}

/// Whether [`rename_database_sql`] can rename a database on this engine.
/// MySQL/MariaDB have no RENAME DATABASE.
pub fn supports_rename_database(db: DatabaseType) -> bool {
    matches!(
        db.connection_kind(),
        ConnectionKind::PostgresWire | ConnectionKind::Tds
    )
}

/// `ALTER DATABASE … RENAME TO …` (PostgreSQL) / `ALTER DATABASE … MODIFY
/// NAME = …` (SQL Server). Both refuse while other sessions use the database,
/// so `disconnect_others` ends them first. Run it from another database
/// ([`rename_maintenance_database`]): PostgreSQL never renames the database
/// the session is connected to.
pub fn rename_database_sql(
    db: DatabaseType,
    spec: &RenameDatabaseSpec,
) -> Result<String, DatabaseDdlError> {
    if !supports_rename_database(db) {
        return Err(DatabaseDdlError::Unsupported);
    }
    let old = validate_name(&spec.name)?;
    let new = validate_name(&spec.new_name)?;
    if old == new {
        return Err(DatabaseDdlError::SameName);
    }
    let (old_q, new_q) = (db.quote_identifier(old), db.quote_identifier(new));
    let mut sql = String::new();
    match db.connection_kind() {
        ConnectionKind::Tds => {
            if spec.disconnect_others {
                sql.push_str(&format!(
                    "ALTER DATABASE {old_q} SET SINGLE_USER WITH ROLLBACK IMMEDIATE;\n"
                ));
            }
            sql.push_str(&format!("ALTER DATABASE {old_q} MODIFY NAME = {new_q};\n"));
            if spec.disconnect_others {
                sql.push_str(&format!("ALTER DATABASE {new_q} SET MULTI_USER;\n"));
            }
        }
        _ => {
            if spec.disconnect_others {
                sql.push_str(&format!(
                    "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = '{}' AND pid <> pg_backend_pid();\n",
                    escape_literal(old)
                ));
            }
            sql.push_str(&format!("ALTER DATABASE {old_q} RENAME TO {new_q};\n"));
        }
    }
    Ok(sql)
}

/// Whether a failed rename was refused only because other sessions are using
/// the database: PostgreSQL SQLSTATE 55006 ("is being accessed by other
/// users"), SQL Server 5030 ("could not be exclusively locked") or 5070
/// ("while other users are using the database"). Retrying with
/// `disconnect_others` fixes exactly these.
pub fn is_database_in_use_error(db: DatabaseType, message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    match db.connection_kind() {
        ConnectionKind::PostgresWire => {
            contains_code(&lower, "55006") || lower.contains("is being accessed by other users")
        }
        ConnectionKind::Tds => {
            contains_code(&lower, "5030")
                || contains_code(&lower, "5070")
                || lower.contains("could not be exclusively locked")
                || lower.contains("while other users are using the database")
        }
        _ => false,
    }
}

/// `code` appears in `text` as a whole number, not inside a longer one.
fn contains_code(text: &str, code: &str) -> bool {
    text.match_indices(code).any(|(start, _)| {
        let before = text[..start].chars().next_back();
        let after = text[start + code.len()..].chars().next();
        !before.is_some_and(|c| c.is_ascii_digit()) && !after.is_some_and(|c| c.is_ascii_digit())
    })
}

/// The same rename with the other sessions ended first: what "Retry and
/// disconnect other sessions" runs after an in-use refusal.
pub fn rename_retry_disconnecting(
    db: DatabaseType,
    spec: &RenameDatabaseSpec,
) -> Result<String, DatabaseDdlError> {
    rename_database_sql(
        db,
        &RenameDatabaseSpec {
            disconnect_others: true,
            ..spec.clone()
        },
    )
}

/// The database a rename runs from: the engine's maintenance database, or
/// PostgreSQL's `template1` when the maintenance database is the one being
/// renamed.
pub fn rename_maintenance_database(db: DatabaseType, renaming: &str) -> Option<&'static str> {
    let maintenance = maintenance_database(db)?;
    if maintenance == renaming.trim() {
        match db.connection_kind() {
            ConnectionKind::PostgresWire => Some("template1"),
            _ => None,
        }
    } else {
        Some(maintenance)
    }
}

pub fn collations_sql(db: DatabaseType) -> Option<String> {
    match db.connection_kind() {
        ConnectionKind::PostgresWire => Some(
            "SELECT collname FROM pg_collation WHERE collnamespace = 'pg_catalog'::regnamespace ORDER BY 1"
                .to_string(),
        ),
        ConnectionKind::MySqlWire => Some("SHOW COLLATION".to_string()),
        ConnectionKind::Tds => {
            Some("SELECT name FROM fn_helpcollations() ORDER BY name".to_string())
        }
        _ => None,
    }
}

pub fn encodings_sql(db: DatabaseType) -> Option<String> {
    match db.connection_kind() {
        ConnectionKind::PostgresWire => Some(
            "SELECT pg_encoding_to_char(n) FROM generate_series(0, 41) n WHERE pg_encoding_to_char(n) <> '' ORDER BY 1"
                .to_string(),
        ),
        ConnectionKind::MySqlWire => Some("SHOW CHARACTER SET".to_string()),
        _ => None,
    }
}

pub fn owners_sql(db: DatabaseType) -> Option<String> {
    match db.connection_kind() {
        ConnectionKind::PostgresWire => {
            Some("SELECT rolname FROM pg_roles WHERE rolcanlogin ORDER BY 1".to_string())
        }
        _ => None,
    }
}

pub fn templates_sql(db: DatabaseType) -> Option<String> {
    match db.connection_kind() {
        ConnectionKind::PostgresWire => {
            Some("SELECT datname FROM pg_database WHERE datistemplate ORDER BY 1".to_string())
        }
        _ => None,
    }
}

pub fn fallback_collations(db: DatabaseType) -> &'static [&'static str] {
    match db.connection_kind() {
        ConnectionKind::PostgresWire => &["C", "C.UTF-8", "en_US.utf8", "POSIX"],
        ConnectionKind::MySqlWire => &[
            "utf8mb4_0900_ai_ci",
            "utf8mb4_general_ci",
            "utf8mb4_unicode_ci",
            "utf8mb4_bin",
            "latin1_swedish_ci",
        ],
        ConnectionKind::Tds => &[
            "SQL_Latin1_General_CP1_CI_AS",
            "Latin1_General_CI_AS",
            "Latin1_General_100_CI_AS_SC_UTF8",
            "Latin1_General_BIN2",
        ],
        _ => &[],
    }
}

pub fn fallback_encodings(db: DatabaseType) -> &'static [&'static str] {
    match db.connection_kind() {
        ConnectionKind::PostgresWire => &["UTF8", "LATIN1", "SQL_ASCII", "WIN1252"],
        ConnectionKind::MySqlWire => &["utf8mb4", "utf8mb3", "latin1", "ascii", "binary"],
        _ => &[],
    }
}

pub fn maintenance_database(db: DatabaseType) -> Option<&'static str> {
    match db.connection_kind() {
        ConnectionKind::PostgresWire => Some("postgres"),
        ConnectionKind::Tds => Some("master"),
        ConnectionKind::MySqlWire => None,
        _ => None,
    }
}

fn validate_name(name: &str) -> Result<&str, DatabaseDdlError> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.len() > 128 || trimmed.chars().any(|c| c.is_control()) {
        return Err(DatabaseDdlError::EmptyName);
    }
    Ok(trimmed)
}

fn validate_word(value: &str) -> Result<&str, DatabaseDdlError> {
    if value.is_empty() || !value.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(DatabaseDdlError::InvalidOption(format!(
            "Invalid option: {value}"
        )));
    }
    Ok(value)
}

fn non_empty(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|s| !s.trim().is_empty())
}

fn create_postgres(
    db: DatabaseType,
    spec: &CreateDatabaseSpec,
) -> Result<String, DatabaseDdlError> {
    let name = validate_name(&spec.name)?;
    let mut sql = format!("CREATE DATABASE {}", db.quote_identifier(name));
    let mut options = Vec::new();

    if let Some(owner) = non_empty(&spec.owner) {
        options.push(format!(
            " OWNER = {}",
            db.quote_identifier(validate_name(owner)?)
        ));
    }
    if let Some(enc) = non_empty(&spec.encoding) {
        options.push(format!(" ENCODING = '{}'", escape_literal(enc)));
    }
    if let Some(coll) = non_empty(&spec.collation) {
        let lit = escape_literal(coll);
        options.push(format!(" LC_COLLATE = '{lit}' LC_CTYPE = '{lit}'"));
    }
    let template = non_empty(&spec.template).or_else(|| {
        if non_empty(&spec.collation).is_some() {
            Some("template0")
        } else {
            None
        }
    });
    if let Some(template) = template {
        options.push(format!(" TEMPLATE = {}", db.quote_identifier(template)));
    }
    if !options.is_empty() {
        sql.push_str(" WITH");
        sql.push_str(&options.concat());
    }
    sql.push_str(";\n");
    Ok(sql)
}

fn create_mysql(db: DatabaseType, spec: &CreateDatabaseSpec) -> Result<String, DatabaseDdlError> {
    let name = validate_name(&spec.name)?;
    let mut sql = format!("CREATE DATABASE {}", db.quote_identifier(name));
    if let Some(enc) = non_empty(&spec.encoding) {
        sql.push_str(&format!(" CHARACTER SET {}", validate_word(enc)?));
    }
    if let Some(coll) = non_empty(&spec.collation) {
        sql.push_str(&format!(" COLLATE {}", validate_word(coll)?));
    }
    sql.push_str(";\n");
    Ok(sql)
}

fn create_tds(db: DatabaseType, spec: &CreateDatabaseSpec) -> Result<String, DatabaseDdlError> {
    let name = validate_name(&spec.name)?;
    let mut sql = format!("CREATE DATABASE {}", db.quote_identifier(name));
    if let Some(coll) = non_empty(&spec.collation) {
        sql.push_str(&format!(" COLLATE {}", validate_word(coll)?));
    }
    sql.push_str(";\n");
    Ok(sql)
}

fn drop_postgres(db: DatabaseType, spec: &DropDatabaseSpec) -> Result<String, DatabaseDdlError> {
    let name = validate_name(&spec.name)?;
    let mut sql = String::from("DROP DATABASE");
    if spec.if_exists {
        sql.push_str(" IF EXISTS");
    }
    sql.push_str(&format!(" {}", db.quote_identifier(name)));
    if spec.force {
        sql.push_str(" WITH (FORCE)");
    }
    sql.push_str(";\n");
    Ok(sql)
}

fn drop_mysql(db: DatabaseType, spec: &DropDatabaseSpec) -> Result<String, DatabaseDdlError> {
    let name = validate_name(&spec.name)?;
    let mut sql = String::from("DROP DATABASE");
    if spec.if_exists {
        sql.push_str(" IF EXISTS");
    }
    sql.push_str(&format!(" {}", db.quote_identifier(name)));
    sql.push_str(";\n");
    Ok(sql)
}

fn drop_tds(db: DatabaseType, spec: &DropDatabaseSpec) -> Result<String, DatabaseDdlError> {
    let name = validate_name(&spec.name)?;
    let mut sql = String::new();
    if spec.single_user {
        sql.push_str(&format!(
            "ALTER DATABASE {} SET SINGLE_USER WITH ROLLBACK IMMEDIATE;\n",
            db.quote_identifier(name)
        ));
    }
    sql.push_str("DROP DATABASE");
    if spec.if_exists {
        sql.push_str(" IF EXISTS");
    }
    sql.push_str(&format!(" {};\n", db.quote_identifier(name)));
    Ok(sql)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::DatabaseType;

    #[test]
    fn empty_name_errors() {
        let err = create_database_sql(
            DatabaseType::Postgres,
            &CreateDatabaseSpec {
                name: "   ".into(),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert_eq!(err, DatabaseDdlError::EmptyName);
    }

    #[test]
    fn sqlite_is_unsupported() {
        let err = create_database_sql(
            DatabaseType::Sqlite,
            &CreateDatabaseSpec {
                name: "x".into(),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert_eq!(err, DatabaseDdlError::Unsupported);
    }

    #[test]
    fn pg_collation_implies_template0() {
        let sql = create_database_sql(
            DatabaseType::Postgres,
            &CreateDatabaseSpec {
                name: "app".into(),
                collation: Some("en_US.utf8".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(sql.contains("TEMPLATE = \"template0\""));
    }

    #[test]
    fn mysql_invalid_collation_rejected() {
        let err = create_database_sql(
            DatabaseType::MySql,
            &CreateDatabaseSpec {
                name: "app".into(),
                collation: Some("bad;drop".into()),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(matches!(err, DatabaseDdlError::InvalidOption(_)));
    }

    #[test]
    fn pg_drop_with_force() {
        let sql = drop_database_sql(
            DatabaseType::Postgres,
            &DropDatabaseSpec {
                name: "app".into(),
                force: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(sql, "DROP DATABASE \"app\" WITH (FORCE);\n");
    }

    fn rename(
        db: DatabaseType,
        old: &str,
        new: &str,
        disconnect: bool,
    ) -> Result<String, DatabaseDdlError> {
        rename_database_sql(
            db,
            &RenameDatabaseSpec {
                name: old.into(),
                new_name: new.into(),
                disconnect_others: disconnect,
            },
        )
    }

    #[test]
    fn pg_rename_quotes_both_names() {
        assert_eq!(
            rename(DatabaseType::Postgres, "old", "New \"Shop\"", false).unwrap(),
            "ALTER DATABASE \"old\" RENAME TO \"New \"\"Shop\"\"\";\n"
        );
    }

    #[test]
    fn pg_rename_can_end_other_sessions_first() {
        assert_eq!(
            rename(DatabaseType::Postgres, "o'ld", "new", true).unwrap(),
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = 'o''ld' AND pid <> pg_backend_pid();\nALTER DATABASE \"o'ld\" RENAME TO \"new\";\n"
        );
    }

    #[test]
    fn tds_rename_uses_modify_name_and_single_user_when_asked() {
        assert_eq!(
            rename(DatabaseType::SqlServer, "old", "ne]w", false).unwrap(),
            "ALTER DATABASE [old] MODIFY NAME = [ne]]w];\n"
        );
        assert_eq!(
            rename(DatabaseType::SqlServer, "old", "new", true).unwrap(),
            "ALTER DATABASE [old] SET SINGLE_USER WITH ROLLBACK IMMEDIATE;\nALTER DATABASE [old] MODIFY NAME = [new];\nALTER DATABASE [new] SET MULTI_USER;\n"
        );
    }

    #[test]
    fn rename_rejects_mysql_empty_and_unchanged_names() {
        assert!(!supports_rename_database(DatabaseType::MySql));
        assert!(!supports_rename_database(DatabaseType::MariaDb));
        assert_eq!(
            rename(DatabaseType::MySql, "a", "b", false).unwrap_err(),
            DatabaseDdlError::Unsupported
        );
        assert_eq!(
            rename(DatabaseType::Postgres, "a", "  ", false).unwrap_err(),
            DatabaseDdlError::EmptyName
        );
        assert_eq!(
            rename(DatabaseType::Postgres, "a", " a ", false).unwrap_err(),
            DatabaseDdlError::SameName
        );
    }

    #[test]
    fn in_use_rename_errors_are_recognised_per_engine() {
        let pg = DatabaseType::Postgres;
        let ms = DatabaseType::SqlServer;
        assert!(is_database_in_use_error(
            pg,
            "ERROR: database \"shop\" is being accessed by other users\nDETAIL: There is 1 other session using the database."
        ));
        assert!(is_database_in_use_error(pg, "db error: SQLSTATE 55006"));
        assert!(!is_database_in_use_error(
            pg,
            "ERROR: database \"shop_v2\" already exists (SQLSTATE 42P04)"
        ));
        assert!(!is_database_in_use_error(pg, "port 155006 refused"));
        assert!(is_database_in_use_error(
            ms,
            "Token error: 'The database could not be exclusively locked to perform the operation.' on server db executing  on line 1 (code: 5030, state: 2, class: 16)"
        ));
        assert!(is_database_in_use_error(ms, "Msg 5070, Level 16"));
        assert!(is_database_in_use_error(
            ms,
            "Database state cannot be changed while other users are using the database 'shop'"
        ));
        assert!(!is_database_in_use_error(
            ms,
            "The database 'shop_v2' already exists. (code: 1801)"
        ));
        assert!(!is_database_in_use_error(ms, "error 50301"));
        // MySQL has no rename to retry.
        assert!(!is_database_in_use_error(
            DatabaseType::MySql,
            "is being accessed by other users"
        ));
    }

    #[test]
    fn in_use_retry_adds_the_disconnect_prefix_and_keeps_the_names() {
        let spec = RenameDatabaseSpec {
            name: "shop".into(),
            new_name: "shop_v2".into(),
            disconnect_others: false,
        };
        assert_eq!(
            rename_retry_disconnecting(DatabaseType::Postgres, &spec).unwrap(),
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = 'shop' AND pid <> pg_backend_pid();\nALTER DATABASE \"shop\" RENAME TO \"shop_v2\";\n"
        );
        assert_eq!(
            rename_retry_disconnecting(DatabaseType::SqlServer, &spec).unwrap(),
            "ALTER DATABASE [shop] SET SINGLE_USER WITH ROLLBACK IMMEDIATE;\nALTER DATABASE [shop] MODIFY NAME = [shop_v2];\nALTER DATABASE [shop_v2] SET MULTI_USER;\n"
        );
        assert!(!spec.disconnect_others, "the original spec is untouched");
    }

    #[test]
    fn rename_runs_from_another_database() {
        assert_eq!(
            rename_maintenance_database(DatabaseType::Postgres, "shop"),
            Some("postgres")
        );
        assert_eq!(
            rename_maintenance_database(DatabaseType::Postgres, "postgres"),
            Some("template1")
        );
        assert_eq!(
            rename_maintenance_database(DatabaseType::SqlServer, "shop"),
            Some("master")
        );
    }

    #[test]
    fn tds_drop_single_user_prefix() {
        let sql = drop_database_sql(
            DatabaseType::SqlServer,
            &DropDatabaseSpec {
                name: "app".into(),
                single_user: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(sql.starts_with(
            "ALTER DATABASE [app] SET SINGLE_USER WITH ROLLBACK IMMEDIATE;\nDROP DATABASE [app];\n"
        ));
    }
}
