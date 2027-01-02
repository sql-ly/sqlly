//! Lake workspaces: a [`LocalWorkspace`] whose queries may read files, on
//! this machine or in object storage.
//!
//! A notebook workspace turns DuckDB's external access off for good. A lake
//! workspace cannot, so it holds these lines instead:
//!
//! - extension autoinstall, autoload and community extensions stay off, and
//!   only a file named in [`EXTENSIONS`] is loaded, from a path the caller
//!   checked; DuckDB verifies its signature on every load;
//! - while offline mode is on, no extension is loaded, and nothing runs once
//!   one that can contact a host was;
//! - persistent secrets are off, so a credential lives in this process only.
//!   It reaches DuckDB in one `CREATE TEMPORARY SECRET` statement, which is
//!   never logged, and is cut out of any error DuckDB reports;
//! - user SQL still runs through a read-only transaction that is rolled back,
//!   and may not name a function that writes files or changes the engine from
//!   inside a `SELECT`.

use super::*;

/// The extensions a lake workspace may load, by DuckDB's own names.
pub const EXTENSIONS: [&str; 5] = ["httpfs", "azure", "delta", "avro", "iceberg"];

/// DuckDB functions that write a file or change the running engine although
/// they are called from a `SELECT`, which a read-only transaction allows.
const ACTING_FUNCTIONS: [&str; 10] = [
    "enable_logging",
    "disable_logging",
    "truncate_duckdb_logs",
    "enable_profiling",
    "disable_profiling",
    "create_external_resource",
    "register_external_resource",
    "destroy_external_resource",
    "add_grammar_extension",
    "remove_grammar_extension",
];

/// `httpfs` fills these settings from the AWS variables of the environment
/// when it loads, and uses them wherever a secret leaves a field out: a public
/// bucket would get the user's key, another server their session token.
const S3_SETTINGS: &str = "SET GLOBAL s3_region = ''; \
     SET GLOBAL s3_access_key_id = ''; \
     SET GLOBAL s3_secret_access_key = ''; \
     SET GLOBAL s3_session_token = ''; \
     SET GLOBAL s3_endpoint = ''; \
     SET GLOBAL s3_kms_key_id = ''; \
     SET GLOBAL s3_use_ssl = true; \
     SET GLOBAL s3_requester_pays = false;";

fn load_statement(name: &str, path: &Path) -> String {
    let load = format!("LOAD {};", quote_literal(&path_text(path)));
    if name == "httpfs" {
        format!("{load} {S3_SETTINGS}")
    } else {
        load
    }
}

/// One temporary DuckDB secret. `Debug` never prints a value.
#[derive(Clone, PartialEq, Eq)]
pub struct LakeSecret {
    pub name: String,
    /// DuckDB's secret type: `s3`, `gcs` or `azure`.
    pub kind: &'static str,
    /// The path prefix it is used for.
    pub scope: String,
    pub fields: Vec<(&'static str, String)>,
}

impl std::fmt::Debug for LakeSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LakeSecret")
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("scope", &self.scope)
            .finish_non_exhaustive()
    }
}

impl LakeSecret {
    fn statement(&self) -> String {
        let mut sql = format!(
            "CREATE OR REPLACE TEMPORARY SECRET {} (TYPE {}, SCOPE {}",
            quote_ident(&self.name),
            self.kind,
            quote_literal(&self.scope)
        );
        for (field, value) in &self.fields {
            sql.push_str(&format!(", {field} {}", quote_literal(value)));
        }
        sql.push(')');
        sql
    }

    /// `text` with every value of this secret cut out.
    fn scrub(&self, text: &str) -> String {
        let mut out = text.lines().next().unwrap_or_default().to_string();
        for (_, value) in &self.fields {
            if !value.is_empty() {
                out = out.replace(&quote_literal(value), "'***'");
                out = out.replace(value.as_str(), "***");
            }
        }
        out
    }
}

/// The same hold as on a DuckDB connection: while offline mode is on, nothing
/// runs beside an extension that can contact a host, and none is fetched.
fn hold_offline(conn: &::duckdb::Connection) -> LocalResult<()> {
    if !sqlly_lang::outbound::offline() {
        return Ok(());
    }
    super::super::hold_instance_offline(conn).map_err(LocalStoreError::Engine)
}

/// How the engine names itself, for choosing an extension build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineBuild {
    /// `v2.0.1`
    pub version: String,
    /// `osx_arm64`
    pub platform: String,
}

/// The result of a query and what it read.
#[derive(Debug, Clone, PartialEq)]
pub struct LakeResult {
    pub sets: Vec<LocalResultSet>,
    /// Bytes read from files, when DuckDB reported them for every statement.
    pub bytes_read: Option<u64>,
}

impl LocalWorkspace {
    /// Open (creating if needed) the lake workspace `id` under `root`.
    pub fn open_lake(id: &str, root: &Path, quota: WorkspaceQuota) -> LocalResult<Self> {
        validate_notebook_id(id)?;
        if !super::super::external_access_allowed() {
            return Err(LocalStoreError::FileExchangeUnavailable);
        }
        let dir = root.join(id);
        create_private_dir(root)?;
        create_private_dir(&dir)?;
        let temp_dir = dir.join(TEMP_DIR);
        create_private_dir(&temp_dir)?;
        let db_path = dir.join(WORKSPACE_FILE);
        if std::fs::symlink_metadata(&db_path).is_ok_and(|m| !m.file_type().is_file()) {
            return Err(LocalStoreError::PathRejected(
                PathRejection::NotARegularFile,
            ));
        }
        let (shared, conn, fresh) = acquire_workspace(&db_path, None)?;
        if fresh {
            // Persistent secrets can only be turned off before the first
            // secret is touched, so this comes first.
            conn.execute_batch(
                "SET allow_persistent_secrets = false; \
                 SET autoinstall_known_extensions = false; \
                 SET autoload_known_extensions = false; \
                 SET allow_community_extensions = false;",
            )?;
            let mut limits = vec![
                format!(
                    "SET temp_directory = {}",
                    quote_literal(&path_text(&temp_dir))
                ),
                // DuckDB's own limit is 90% of the free disk.
                format!("SET max_temp_directory_size = '{}B'", quota.max_disk_bytes),
            ];
            if let Some(bytes) = quota.memory_limit_bytes {
                limits.push(format!("SET memory_limit = '{bytes}B'"));
            }
            for statement in limits {
                if let Err(error) = conn.execute_batch(&statement) {
                    tracing::warn!(%error, statement, "lake workspace setting not applied");
                }
            }
        } else if setting(&conn, "allow_persistent_secrets")? != "false"
            || setting(&conn, "autoinstall_known_extensions")? != "false"
            || setting(&conn, "autoload_known_extensions")? != "false"
        {
            return Err(LocalStoreError::UnprotectedInstance);
        }
        conn.execute_batch(&provenance_ddl())?;
        // Only figures for `query_lake`; a build without them still works.
        let _ = conn.execute_batch(
            "PRAGMA enable_profiling = 'no_output'; PRAGMA profiling_mode = 'standard';",
        );
        touch_last_used(&dir);
        let interrupt = conn.interrupt_handle();
        Ok(Self {
            notebook_id: id.to_string(),
            dir,
            db_path,
            exchange: None,
            catalog: None,
            quota,
            delete_on_close: false,
            interrupt,
            handle: Some(Handle {
                conn: parking_lot::Mutex::new(conn),
                _shared: shared,
            }),
        })
    }

    pub fn engine_build(&self) -> LocalResult<EngineBuild> {
        let conn = self.conn();
        let version =
            conn.query_row("SELECT library_version FROM pragma_version()", [], |row| {
                row.get::<_, String>(0)
            })?;
        let platform = conn.query_row("SELECT platform FROM pragma_platform()", [], |row| {
            row.get::<_, String>(0)
        })?;
        Ok(EngineBuild { version, platform })
    }

    /// Load the extension file at `path`, whose name must be one of
    /// [`EXTENSIONS`]. DuckDB refuses a file its core key did not sign.
    pub fn load_extension(&self, name: &str, path: &Path) -> LocalResult<()> {
        if !super::super::extension_downloads_allowed() {
            return Err(LocalStoreError::Engine(
                super::super::extension_refusal().to_string(),
            ));
        }
        let expected = format!("{name}.duckdb_extension");
        if !EXTENSIONS.contains(&name)
            || path.file_name().and_then(|f| f.to_str()) != Some(expected.as_str())
        {
            return Err(LocalStoreError::Engine(format!(
                "{name} is not an extension SQLLY loads"
            )));
        }
        self.conn().execute_batch(&load_statement(name, path))?;
        Ok(())
    }

    /// Hand DuckDB a credential for this process only.
    pub fn set_secret(&self, secret: &LakeSecret) -> LocalResult<()> {
        let conn = self.conn();
        hold_offline(&conn)?;
        conn.execute_batch(&secret.statement())
            .map_err(|error| LocalStoreError::Engine(secret.scrub(&error.to_string())))
    }

    /// Take a credential back. One that is not there is not an error.
    pub fn drop_secret(&self, name: &str) -> LocalResult<()> {
        self.conn().execute_batch(&format!(
            "DROP TEMPORARY SECRET IF EXISTS {}",
            quote_ident(name)
        ))?;
        Ok(())
    }

    /// Make `relation` a view over `scan`, a table function call the caller
    /// built with quoted literals. A table of that name is never replaced.
    pub fn set_view(&self, relation: &str, scan: &str, cancel: &CancelToken) -> LocalResult<()> {
        validate_relation_name(relation)?;
        cancel.check()?;
        let conn = self.conn();
        if relation_kind(&conn, relation)? == Some(false) {
            return Err(LocalStoreError::RelationExists(relation.to_string()));
        }
        hold_offline(&conn)?;
        let _armed = cancel.arm(&self.interrupt);
        conn.execute_batch(&format!(
            "CREATE OR REPLACE VIEW {} AS SELECT * FROM {scan}",
            quote_ident(relation)
        ))
        .map_err(|error| cancel.classify(error.into()))
    }

    /// Names of the columns of every relation, lower case.
    pub fn column_names(&self) -> LocalResult<Vec<String>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT DISTINCT lower(column_name) FROM duckdb_columns() \
             WHERE database_name = current_database() AND NOT internal \
             AND table_name NOT LIKE '\\_sqlly%' ESCAPE '\\'",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.map(|row| row.map_err(LocalStoreError::from)).collect()
    }

    /// [`query`](LocalWorkspace::query), with the bytes DuckDB read from
    /// files. `EXPLAIN` is refused: with file access on, `EXPLAIN ANALYZE
    /// COPY` would write one.
    pub fn query_lake(
        &self,
        sql: &str,
        max_rows: usize,
        cancel: &CancelToken,
    ) -> LocalResult<LakeResult> {
        let units = read_only_units(sql)?;
        if units
            .iter()
            .any(|unit| super::super::leading_keyword(unit) == "EXPLAIN")
        {
            return Err(LocalStoreError::NotReadOnly(
                "EXPLAIN statements are not allowed".to_string(),
            ));
        }
        let lower = sql.to_ascii_lowercase();
        if let Some(name) = ACTING_FUNCTIONS.iter().find(|name| lower.contains(**name)) {
            return Err(LocalStoreError::NotReadOnly(format!(
                "{name} is not allowed"
            )));
        }
        cancel.check()?;
        let conn = self.conn();
        let _armed = cancel.arm(&self.interrupt);
        hold_offline(&conn)?;
        conn.execute_batch("BEGIN TRANSACTION READ ONLY")?;
        let result = run_measured(&conn, &units, max_rows);
        let _ = conn.execute_batch("ROLLBACK");
        result.map_err(|error| cancel.classify(error))
    }
}

fn run_measured(
    conn: &::duckdb::Connection,
    units: &[String],
    max_rows: usize,
) -> LocalResult<LakeResult> {
    let mut sets = Vec::new();
    let mut bytes_read = Some(0u64);
    let mut left = max_rows;
    for unit in units {
        let mut result = collect_result_sets(conn, std::slice::from_ref(unit), left)?;
        left = left.saturating_sub(result.iter().map(|set| set.rows.len()).sum());
        let cut = result.iter().any(|set| set.truncated);
        // A statement stopped at the cap has no final figures.
        let read = if cut {
            None
        } else {
            conn.get_profiling_info()
                .and_then(|info| total_bytes_read(&info.metrics))
        };
        bytes_read = bytes_read.zip(read).map(|(a, b)| a.saturating_add(b));
        sets.append(&mut result);
    }
    Ok(LakeResult { sets, bytes_read })
}

fn total_bytes_read(metrics: &std::collections::HashMap<String, String>) -> Option<u64> {
    metrics
        .iter()
        .find(|(name, _)| name.to_ascii_lowercase().ends_with("total_bytes_read"))
        .and_then(|(_, value)| value.parse::<f64>().ok())
        .filter(|bytes| bytes.is_finite() && *bytes >= 0.0)
        .map(|bytes| bytes as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(root: &Path) -> LocalWorkspace {
        LocalWorkspace::open_lake("lake", root, WorkspaceQuota::default()).unwrap()
    }

    fn secret() -> LakeSecret {
        LakeSecret {
            name: "a\"b".into(),
            kind: "s3",
            scope: "s3://bucket/it's".into(),
            fields: vec![("KEY_ID", "AKIA1".into()), ("SECRET", "top'secret".into())],
        }
    }

    #[test]
    fn a_secret_is_temporary_quoted_and_never_shown() {
        let secret = secret();
        assert_eq!(
            secret.statement(),
            "CREATE OR REPLACE TEMPORARY SECRET \"a\"\"b\" (TYPE s3, SCOPE 's3://bucket/it''s', \
             KEY_ID 'AKIA1', SECRET 'top''secret')"
        );
        let shown = format!("{secret:?}");
        assert!(!shown.contains("AKIA1") && !shown.contains("top"));
        let error = secret.scrub(&format!("bad\nLINE 1: {}", secret.statement()));
        assert_eq!(error, "bad");
        let same_line = secret.scrub("near KEY_ID 'AKIA1', SECRET 'top''secret'");
        assert_eq!(same_line, "near KEY_ID '***', SECRET '***'");
    }

    #[test]
    fn a_view_reads_a_local_file_and_user_sql_cannot_write() {
        let root = tempfile::tempdir().unwrap();
        let csv = root.path().join("it's.csv");
        std::fs::write(&csv, "id,name\n1,a\n2,b\n").unwrap();
        let lake = open(root.path());
        let cancel = CancelToken::new();
        let scan = format!("read_csv({})", quote_literal(&path_text(&csv)));
        lake.set_view("people", &scan, &cancel).unwrap();
        let result = lake
            .query_lake("SELECT count(*) FROM people", 10, &cancel)
            .unwrap();
        assert_eq!(result.sets[0].rows, vec![vec![CellValue::I64(2)]]);
        assert!(lake.column_names().unwrap().contains(&"name".to_string()));

        let target = root.path().join("out.csv");
        let copy = format!("COPY people TO {}", quote_literal(&path_text(&target)));
        for sql in [
            copy.clone(),
            format!("EXPLAIN ANALYZE {copy}"),
            "INSTALL httpfs".to_string(),
            "CREATE PERSISTENT SECRET s (TYPE s3)".to_string(),
            format!(
                "SELECT * FROM Enable_Logging(storage = 'file', storage_path = {})",
                quote_literal(&path_text(&target))
            ),
            "SELECT * FROM query('FROM enable_profiling()')".to_string(),
        ] {
            assert!(matches!(
                lake.query_lake(&sql, 10, &cancel),
                Err(LocalStoreError::NotReadOnly(_))
            ));
        }
        assert!(!target.exists());
    }

    #[test]
    fn keys_in_the_environment_are_cleared_when_httpfs_loads() {
        let sql = load_statement("httpfs", Path::new("/x/httpfs.duckdb_extension"));
        assert!(sql.starts_with("LOAD '/x/httpfs.duckdb_extension'; SET GLOBAL"));
        for setting in [
            "s3_access_key_id = ''",
            "s3_secret_access_key = ''",
            "s3_session_token = ''",
            "s3_endpoint = ''",
        ] {
            assert!(sql.contains(setting), "{setting}");
        }
        assert_eq!(
            load_statement("delta", Path::new("/x/delta.duckdb_extension")),
            "LOAD '/x/delta.duckdb_extension';"
        );
    }

    #[test]
    fn a_large_join_cannot_fill_the_disk() {
        let root = tempfile::tempdir().unwrap();
        let lake = open(root.path());
        let limit = setting(&lake.conn(), "max_temp_directory_size").unwrap();
        assert_eq!(limit, "4.0 GiB");
    }

    #[test]
    fn dropping_a_secret_that_is_not_there_is_fine() {
        let root = tempfile::tempdir().unwrap();
        open(root.path()).drop_secret("sqlly_a\"b_0").unwrap();
    }

    #[test]
    fn offline_no_extension_loads_and_local_files_still_read() {
        let root = tempfile::tempdir().unwrap();
        let csv = root.path().join("a.csv");
        std::fs::write(&csv, "id\n1\n").unwrap();
        let lake = open(root.path());
        let _offline = sqlly_lang::outbound::OfflineHere::start();
        let refused = lake.load_extension("httpfs", Path::new("/x/httpfs.duckdb_extension"));
        assert!(
            matches!(&refused, Err(LocalStoreError::Engine(why)) if why.contains("Offline mode is on")),
            "{refused:?}"
        );
        // Off again: an instance left open from before must be held too.
        lake.conn()
            .execute_batch("SET autoload_known_extensions = true")
            .unwrap();
        let cancel = CancelToken::new();
        let scan = format!("read_csv({})", quote_literal(&path_text(&csv)));
        lake.set_view("a", &scan, &cancel).unwrap();
        assert_eq!(
            setting(&lake.conn(), "autoload_known_extensions").unwrap(),
            "false"
        );
        let result = lake.query_lake("SELECT * FROM a", 10, &cancel).unwrap();
        assert_eq!(result.sets[0].rows.len(), 1);
    }

    #[test]
    fn only_known_extensions_load() {
        let root = tempfile::tempdir().unwrap();
        let lake = open(root.path());
        assert!(
            lake.load_extension("shellfs", Path::new("/x/shellfs.duckdb_extension"))
                .is_err()
        );
        assert!(
            lake.load_extension("httpfs", Path::new("/x/other.duckdb_extension"))
                .is_err()
        );
    }
}
