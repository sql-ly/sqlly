//! Version-gated EXPLAIN capture options.
//!
//! PostgreSQL `EXPLAIN` flags are listed only when they differ from the
//! server's defaults so today's capture strings stay byte-identical:
//! `COSTS` defaults true (emit `COSTS OFF` when false); `TIMING` and
//! `SUMMARY` follow `ANALYZE` (emit `TIMING OFF` / `SUMMARY OFF` only when
//! ANALYZE is on and the flag is off). `FORMAT JSON` is always last.

use crate::plans::dialects::PlanDialect;

/// Major.minor of the connected server, parsed leniently from
/// `current_setting('server_version')` ("16.2 (Debian…)"), `VERSION()`
/// ("8.0.36-log", "10.11.6-MariaDB"), or `sqlite_version()`. Unknown = None.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub struct ServerVersion {
    pub major: u32,
    pub minor: u32,
}

impl ServerVersion {
    pub fn parse(raw: &str) -> Option<Self> {
        let start = raw.find(|c: char| c.is_ascii_digit())?;
        let rest = &raw[start..];
        let mut nums = Vec::new();
        let mut current = String::new();
        for ch in rest.chars() {
            if ch.is_ascii_digit() {
                current.push(ch);
            } else if !current.is_empty() {
                nums.push(current.parse::<u32>().ok()?);
                current.clear();
                if !ch.is_ascii_punctuation() && !ch.is_whitespace() && ch != '.' && ch != '-' {
                    break;
                }
            } else if ch != '.' && ch != '-' && !ch.is_whitespace() && !ch.is_ascii_punctuation() {
                break;
            }
        }
        if !current.is_empty() {
            nums.push(current.parse::<u32>().ok()?);
        }
        let major = *nums.first()?;
        let minor = nums.get(1).copied().unwrap_or(0);
        Some(Self { major, minor })
    }
}

const PG12: ServerVersion = ServerVersion {
    major: 12,
    minor: 0,
};
const PG13: ServerVersion = ServerVersion {
    major: 13,
    minor: 0,
};
const PG16: ServerVersion = ServerVersion {
    major: 16,
    minor: 0,
};
const PG17: ServerVersion = ServerVersion {
    major: 17,
    minor: 0,
};

fn effective_pg_version(version: Option<ServerVersion>) -> ServerVersion {
    version.unwrap_or(PG12)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct PgExplainOptions {
    pub analyze: bool,
    pub verbose: bool,
    pub costs: bool,
    pub buffers: bool,
    pub timing: bool,
    pub summary: bool,
    pub settings: bool,
    pub wal: bool,
    pub generic_plan: bool,
    pub memory: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct MySqlExplainOptions {
    pub analyze: bool,
}

/// Which ClickHouse `EXPLAIN` subcommand to capture.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize, Default,
)]
#[serde(rename_all = "camelCase")]
pub enum ClickHouseExplainMode {
    #[default]
    #[serde(alias = "PLAN")]
    Plan,
    #[serde(alias = "ESTIMATE")]
    Estimate,
    #[serde(alias = "PIPELINE")]
    Pipeline,
    #[serde(alias = "SYNTAX")]
    Syntax,
    #[serde(alias = "AST")]
    Ast,
    #[serde(alias = "query_tree", alias = "QUERY_TREE")]
    QueryTree,
}

impl ClickHouseExplainMode {
    pub const ALL: [Self; 6] = [
        Self::Plan,
        Self::Estimate,
        Self::Pipeline,
        Self::Syntax,
        Self::Ast,
        Self::QueryTree,
    ];

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Plan => "Plan",
            Self::Estimate => "Estimate",
            Self::Pipeline => "Pipeline",
            Self::Syntax => "Syntax",
            Self::Ast => "AST",
            Self::QueryTree => "Query Tree",
        }
    }
}

const fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ClickHouseExplainOptions {
    /// Which ClickHouse `EXPLAIN` mode to run (`Plan` by default).
    pub mode: ClickHouseExplainMode,
    /// Legacy alias for `mode == Estimate`: when `true` and `mode == Plan`,
    /// captures `EXPLAIN ESTIMATE {sql}`.
    pub estimate: bool,
    /// Include `indexes = 1` on `EXPLAIN [PLAN]` (default `true`).
    #[serde(default = "default_true")]
    pub indexes: bool,
    /// Include `actions = 1` on `EXPLAIN [PLAN]` (default `true`).
    #[serde(default = "default_true")]
    pub actions: bool,
    /// Include `projections = 1` on `EXPLAIN [PLAN]` (default `true`).
    #[serde(default = "default_true")]
    pub projections: bool,
}

impl Default for ClickHouseExplainOptions {
    fn default() -> Self {
        Self {
            mode: ClickHouseExplainMode::Plan,
            estimate: false,
            indexes: true,
            actions: true,
            projections: true,
        }
    }
}

impl ClickHouseExplainOptions {
    pub fn effective_mode(&self) -> ClickHouseExplainMode {
        if self.estimate && self.mode == ClickHouseExplainMode::Plan {
            ClickHouseExplainMode::Estimate
        } else {
            self.mode
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct ExplainOptions {
    pub pg: PgExplainOptions,
    pub mysql: MySqlExplainOptions,
    pub clickhouse: ClickHouseExplainOptions,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExplainPreset {
    Actual,
    Estimated,
    Profile,
}

impl ExplainOptions {
    /// Today's fixed strings, expressed as options: PG analyze=true, costs=true, timing=true, summary=true (PG defaults when ANALYZE is on); MySQL analyze=true.
    pub fn actual_defaults() -> Self {
        Self {
            pg: PgExplainOptions {
                analyze: true,
                costs: true,
                timing: true,
                summary: true,
                ..PgExplainOptions::default()
            },
            mysql: MySqlExplainOptions { analyze: true },
            clickhouse: ClickHouseExplainOptions::default(),
        }
    }

    pub fn estimated_defaults() -> Self {
        Self {
            pg: PgExplainOptions {
                costs: true,
                ..PgExplainOptions::default()
            },
            mysql: MySqlExplainOptions { analyze: false },
            clickhouse: ClickHouseExplainOptions::default(),
        }
    }

    /// Profile: actual + buffers + verbose (+ wal/settings when the server allows them).
    pub fn profile_defaults(version: Option<ServerVersion>, dialect: PlanDialect) -> Self {
        let mut opts = Self::actual_defaults();
        opts.pg.buffers = true;
        opts.pg.verbose = true;
        opts.pg.settings = true;
        opts.pg.wal = true;
        opts.clamped(dialect, version)
    }

    /// Drop flags the server version cannot accept: PG SETTINGS < 12, WAL < 13, GENERIC_PLAN < 16, MEMORY < 17; `generic_plan` also forces `analyze=false` (PG rejects the pair). None version = keep only flags valid on PG 12 (the oldest supported).
    pub fn clamped(mut self, dialect: PlanDialect, version: Option<ServerVersion>) -> Self {
        if dialect != PlanDialect::Postgres {
            return self;
        }
        let v = effective_pg_version(version);
        if v < PG12 {
            self.pg.settings = false;
        }
        if v < PG13 {
            self.pg.wal = false;
        }
        if v < PG16 {
            self.pg.generic_plan = false;
        }
        if v < PG17 {
            self.pg.memory = false;
        }
        if self.pg.generic_plan {
            self.pg.analyze = false;
        }
        // Older servers take BUFFERS only together with ANALYZE.
        if v < PG13 && !self.pg.analyze {
            self.pg.buffers = false;
        }
        self
    }

    /// The options as they count for one kind of plan. An estimated plan only
    /// asks the optimizer, whatever is chosen for actual ones: without
    /// `ANALYZE`, and without what belongs to it.
    pub fn for_kind(mut self, kind_is_actual: bool) -> Self {
        if !kind_is_actual {
            self.pg.analyze = false;
            // It follows `ANALYZE`, so it is on by default for actual plans.
            self.pg.summary = false;
            self.mysql.analyze = false;
        }
        if !self.pg.analyze {
            // PostgreSQL refuses these without `ANALYZE`.
            self.pg.timing = false;
            self.pg.wal = false;
        }
        self
    }

    /// Which PG flags are selectable for `version`, for the popover to disable rows with a reason.
    pub fn pg_flag_availability(
        version: Option<ServerVersion>,
    ) -> Vec<(&'static str, bool, &'static str)> {
        let v = effective_pg_version(version);
        vec![
            ("analyze", true, ""),
            ("verbose", true, ""),
            ("costs", true, ""),
            ("buffers", true, ""),
            ("timing", true, ""),
            ("summary", true, ""),
            ("settings", v >= PG12, "Requires PostgreSQL 12+"),
            ("wal", v >= PG13, "Requires PostgreSQL 13+"),
            ("generic_plan", v >= PG16, "Requires PostgreSQL 16+"),
            ("memory", v >= PG17, "Requires PostgreSQL 17+"),
        ]
    }

    /// Does this capture execute the statement? Never for an estimated plan. PG: pg.analyze; MySQL: mysql.analyze; MariaDB: analyze (ANALYZE FORMAT=JSON); SQL Server: actual (kind); SQLite: never.
    pub fn executes_statement(&self, dialect: PlanDialect, kind_is_actual: bool) -> bool {
        let opts = self.for_kind(kind_is_actual);
        match dialect {
            PlanDialect::Postgres => opts.pg.analyze,
            PlanDialect::MySql | PlanDialect::MariaDb => opts.mysql.analyze,
            PlanDialect::SqlServer => kind_is_actual,
            PlanDialect::Sqlite => false,
            // `EXPLAIN ANALYZE` runs the statement; plain `EXPLAIN` does not.
            PlanDialect::DuckDb => kind_is_actual,
            // ClickHouse has no EXPLAIN ANALYZE: every capture is estimated.
            PlanDialect::ClickHouse => false,
            // Estimated: EXPLAIN PLAN only asks the optimizer. Actual: the
            // statement runs (with row-source statistics) and the cursor's
            // plan is read back from V$SQL_PLAN_STATISTICS_ALL.
            PlanDialect::Oracle => kind_is_actual,
            // Snowflake, Databricks, and Redshift EXPLAIN captures are estimated only.
            PlanDialect::Snowflake | PlanDialect::Databricks | PlanDialect::Redshift => false,
            // BigQuery queryPlan comes from an executed job; estimated mode is a dry-run.
            PlanDialect::BigQuery => kind_is_actual,
        }
    }
}

/// Build the capture SQL. PG: `EXPLAIN (FLAG [, FLAG]…, FORMAT JSON) {sql}` with only true flags listed (`ANALYZE, VERBOSE, COSTS, BUFFERS, TIMING, SUMMARY, SETTINGS, WAL, GENERIC_PLAN, MEMORY` in that order; `FORMAT JSON` always last). MySQL: analyze → `EXPLAIN ANALYZE {sql}`, else `EXPLAIN FORMAT=JSON {sql}`. MariaDB: analyze → `ANALYZE FORMAT=JSON {sql}`, else `EXPLAIN FORMAT=JSON {sql}`. SQL Server: `kind_is_actual` → `crate::plans::include_actual_plan_sql`, else `crate::plans::estimated_plan_sql`. SQLite: `EXPLAIN QUERY PLAN {sql}`. ClickHouse: `clickhouse.estimate` → `EXPLAIN ESTIMATE {sql}`, else `EXPLAIN json = 1, indexes = 1 {sql}`.
///
/// PostgreSQL emits `COSTS`/`TIMING`/`SUMMARY` only when they differ from the
/// server default (`COSTS` default true → `COSTS OFF` when false; `TIMING` and
/// `SUMMARY` follow ANALYZE → `TIMING OFF`/`SUMMARY OFF` only when analyze is
/// on and the flag is off). Actual defaults therefore serialize to
/// `EXPLAIN (ANALYZE, FORMAT JSON)`. An estimated plan never gets ANALYZE, see
/// [`ExplainOptions::for_kind`].
pub fn explain_sql_with_options(
    dialect: PlanDialect,
    opts: &ExplainOptions,
    kind_is_actual: bool,
    sql: &str,
) -> String {
    let opts = opts.for_kind(kind_is_actual);
    match dialect {
        PlanDialect::SqlServer => {
            if kind_is_actual {
                crate::plans::include_actual_plan_sql(sql)
            } else {
                crate::plans::estimated_plan_sql(sql)
            }
        }
        PlanDialect::Postgres => pg_explain_sql(&opts.pg, sql),
        PlanDialect::MySql => {
            if opts.mysql.analyze {
                format!("EXPLAIN ANALYZE {sql}")
            } else {
                format!("EXPLAIN FORMAT=JSON {sql}")
            }
        }
        PlanDialect::MariaDb => {
            if opts.mysql.analyze {
                format!("ANALYZE FORMAT=JSON {sql}")
            } else {
                format!("EXPLAIN FORMAT=JSON {sql}")
            }
        }
        PlanDialect::Sqlite => format!("EXPLAIN QUERY PLAN {sql}"),
        // DuckDB spells the option list PostgreSQL-style: `EXPLAIN (ANALYZE,
        // FORMAT JSON)`; `EXPLAIN ANALYZE (FORMAT JSON)` is a syntax error.
        PlanDialect::DuckDb => {
            if kind_is_actual {
                format!("EXPLAIN (ANALYZE, FORMAT JSON) {sql}")
            } else {
                format!("EXPLAIN (FORMAT JSON) {sql}")
            }
        }
        PlanDialect::ClickHouse => clickhouse_explain_sql(&opts.clickhouse, sql),
        // Estimated: EXPLAIN PLAN into PLAN_TABLE, read back as lines.
        // Actual: run the statement with STATISTICS_LEVEL = ALL and read
        // the cursor's row-source statistics back in the same line format.
        PlanDialect::Oracle => {
            if kind_is_actual {
                super::dialects::oracle_actual_capture_sql(sql)
            } else {
                super::dialects::oracle_capture_sql(sql)
            }
        }
        PlanDialect::Snowflake => format!("EXPLAIN USING JSON {sql}"),
        PlanDialect::BigQuery => sql.to_string(),
        PlanDialect::Databricks => format!("EXPLAIN FORMATTED {sql}"),
        PlanDialect::Redshift => format!("EXPLAIN {sql}"),
    }
}

fn clickhouse_explain_sql(ch: &ClickHouseExplainOptions, sql: &str) -> String {
    match ch.effective_mode() {
        ClickHouseExplainMode::Plan => {
            let mut settings = vec!["json = 1"];
            if ch.indexes {
                settings.push("indexes = 1");
            }
            if ch.actions {
                settings.push("actions = 1");
            }
            if ch.projections {
                settings.push("projections = 1");
            }
            format!("EXPLAIN {} {sql}", settings.join(", "))
        }
        ClickHouseExplainMode::Estimate => format!("EXPLAIN ESTIMATE {sql}"),
        ClickHouseExplainMode::Pipeline => format!("EXPLAIN PIPELINE {sql}"),
        ClickHouseExplainMode::Syntax => format!("EXPLAIN SYNTAX {sql}"),
        ClickHouseExplainMode::Ast => format!("EXPLAIN AST {sql}"),
        ClickHouseExplainMode::QueryTree => format!("EXPLAIN QUERY TREE {sql}"),
    }
}

fn pg_explain_sql(pg: &PgExplainOptions, sql: &str) -> String {
    let mut flags: Vec<String> = Vec::new();
    if pg.analyze {
        flags.push("ANALYZE".to_string());
    }
    if pg.verbose {
        flags.push("VERBOSE".to_string());
    }
    if !pg.costs {
        flags.push("COSTS OFF".to_string());
    }
    if pg.buffers {
        flags.push("BUFFERS".to_string());
    }
    if pg.analyze && !pg.timing {
        flags.push("TIMING OFF".to_string());
    }
    if pg.analyze && !pg.summary {
        flags.push("SUMMARY OFF".to_string());
    } else if !pg.analyze && pg.summary {
        flags.push("SUMMARY".to_string());
    }
    if pg.settings {
        flags.push("SETTINGS".to_string());
    }
    if pg.wal {
        flags.push("WAL".to_string());
    }
    if pg.generic_plan {
        flags.push("GENERIC_PLAN".to_string());
    }
    if pg.memory {
        flags.push("MEMORY".to_string());
    }
    flags.push("FORMAT JSON".to_string());
    format!("EXPLAIN ({}) {sql}", flags.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_parse_pg_debian() {
        assert_eq!(
            ServerVersion::parse("16.2 (Debian 16.2-1.pgdg120+1)"),
            Some(ServerVersion {
                major: 16,
                minor: 2
            })
        );
        assert_eq!(
            ServerVersion::parse("14.11"),
            Some(ServerVersion {
                major: 14,
                minor: 11
            })
        );
    }

    // https://github.com/pgadmin-org/pgadmin4/issues/10783 — pgAdmin could
    // not parse the PostgreSQL 19 RC2 version string and refused to connect.
    #[test]
    fn version_parse_reads_prerelease_postgres_as_its_major() {
        let pg19 = Some(ServerVersion {
            major: 19,
            minor: 0,
        });
        for raw in ["19rc2", "19beta1", "19devel", "19rc2 (Debian 19~rc2-1)"] {
            assert_eq!(ServerVersion::parse(raw), pg19, "{raw}");
        }
        // Unparseable text falls back to PG 12 defaults rather than failing.
        assert_eq!(ServerVersion::parse("unknown"), None);
        assert_eq!(effective_pg_version(None), PG12);
    }

    #[test]
    fn version_parse_mysql_and_mariadb() {
        assert_eq!(
            ServerVersion::parse("8.0.36-log"),
            Some(ServerVersion { major: 8, minor: 0 })
        );
        assert_eq!(
            ServerVersion::parse("10.11.6-MariaDB"),
            Some(ServerVersion {
                major: 10,
                minor: 11
            })
        );
        assert_eq!(
            ServerVersion::parse("3.45.1"),
            Some(ServerVersion {
                major: 3,
                minor: 45
            })
        );
        assert_eq!(ServerVersion::parse("not a version"), None);
    }

    #[test]
    fn actual_defaults_match_legacy_strings() {
        let sql = "SELECT 1";
        let actual = ExplainOptions::actual_defaults();
        let estimated = ExplainOptions::estimated_defaults();
        assert_eq!(
            explain_sql_with_options(PlanDialect::SqlServer, &actual, true, sql),
            "SET STATISTICS XML ON;\nSELECT 1\nSET STATISTICS XML OFF;"
        );
        assert_eq!(
            explain_sql_with_options(PlanDialect::SqlServer, &estimated, false, sql),
            "SET SHOWPLAN_XML ON;\nGO\nSELECT 1\nGO\nSET SHOWPLAN_XML OFF;"
        );
        assert_eq!(
            explain_sql_with_options(PlanDialect::Postgres, &actual, true, sql),
            "EXPLAIN (ANALYZE, FORMAT JSON) SELECT 1"
        );
        assert_eq!(
            explain_sql_with_options(PlanDialect::Postgres, &estimated, false, sql),
            "EXPLAIN (FORMAT JSON) SELECT 1"
        );
        assert_eq!(
            explain_sql_with_options(PlanDialect::MySql, &actual, true, sql),
            "EXPLAIN ANALYZE SELECT 1"
        );
        assert_eq!(
            explain_sql_with_options(PlanDialect::MySql, &estimated, false, sql),
            "EXPLAIN FORMAT=JSON SELECT 1"
        );
        assert_eq!(
            explain_sql_with_options(PlanDialect::MariaDb, &actual, true, sql),
            "ANALYZE FORMAT=JSON SELECT 1"
        );
        assert_eq!(
            explain_sql_with_options(PlanDialect::MariaDb, &estimated, false, sql),
            "EXPLAIN FORMAT=JSON SELECT 1"
        );
        assert_eq!(
            explain_sql_with_options(PlanDialect::Sqlite, &actual, true, sql),
            "EXPLAIN QUERY PLAN SELECT 1"
        );
        assert_eq!(
            explain_sql_with_options(PlanDialect::Sqlite, &estimated, false, sql),
            "EXPLAIN QUERY PLAN SELECT 1"
        );
        assert_eq!(
            explain_sql_with_options(PlanDialect::ClickHouse, &actual, true, sql),
            "EXPLAIN json = 1, indexes = 1, actions = 1, projections = 1 SELECT 1"
        );
        assert_eq!(
            explain_sql_with_options(PlanDialect::ClickHouse, &estimated, false, sql),
            "EXPLAIN json = 1, indexes = 1, actions = 1, projections = 1 SELECT 1"
        );
        assert_eq!(
            crate::plans::explain_capture_sql(PlanDialect::Postgres, sql),
            "EXPLAIN (ANALYZE, FORMAT JSON) SELECT 1"
        );
        assert_eq!(
            crate::plans::estimated_capture_sql(PlanDialect::Postgres, sql),
            "EXPLAIN (FORMAT JSON) SELECT 1"
        );
    }

    #[test]
    fn clickhouse_explain_modes_and_flags_emit_expected_sql() {
        let mut opts = ExplainOptions::default();
        assert!(opts.clickhouse.indexes);
        assert!(opts.clickhouse.actions);
        assert!(opts.clickhouse.projections);
        opts.clickhouse.estimate = true;
        assert_eq!(
            explain_sql_with_options(PlanDialect::ClickHouse, &opts, false, "SELECT 1"),
            "EXPLAIN ESTIMATE SELECT 1"
        );
        for (mode, expected) in [
            (
                ClickHouseExplainMode::Plan,
                "EXPLAIN json = 1, indexes = 1, actions = 1, projections = 1 SELECT 1",
            ),
            (ClickHouseExplainMode::Estimate, "EXPLAIN ESTIMATE SELECT 1"),
            (ClickHouseExplainMode::Pipeline, "EXPLAIN PIPELINE SELECT 1"),
            (ClickHouseExplainMode::Syntax, "EXPLAIN SYNTAX SELECT 1"),
            (ClickHouseExplainMode::Ast, "EXPLAIN AST SELECT 1"),
            (
                ClickHouseExplainMode::QueryTree,
                "EXPLAIN QUERY TREE SELECT 1",
            ),
        ] {
            let mut mopts = ExplainOptions::default();
            mopts.clickhouse.mode = mode;
            assert_eq!(
                explain_sql_with_options(PlanDialect::ClickHouse, &mopts, false, "SELECT 1"),
                expected
            );
        }
        let mut minimal = ExplainOptions::default();
        minimal.clickhouse.indexes = false;
        minimal.clickhouse.actions = false;
        minimal.clickhouse.projections = false;
        assert_eq!(
            explain_sql_with_options(PlanDialect::ClickHouse, &minimal, false, "SELECT 1"),
            "EXPLAIN json = 1 SELECT 1"
        );
        for opts in [
            ExplainOptions::default(),
            ExplainOptions::actual_defaults(),
            ExplainOptions::estimated_defaults(),
            ExplainOptions::profile_defaults(None, PlanDialect::ClickHouse),
        ] {
            assert_eq!(
                explain_sql_with_options(PlanDialect::ClickHouse, &opts, true, "SELECT 1"),
                "EXPLAIN json = 1, indexes = 1, actions = 1, projections = 1 SELECT 1"
            );
        }
    }

    #[test]
    fn pg_flags_ordered_and_format_last() {
        let mut opts = ExplainOptions::actual_defaults();
        opts.pg.verbose = true;
        opts.pg.buffers = true;
        opts.pg.settings = true;
        opts.pg.wal = true;
        opts.pg.memory = true;
        let sql = explain_sql_with_options(PlanDialect::Postgres, &opts, true, "SELECT 1");
        assert_eq!(
            sql,
            "EXPLAIN (ANALYZE, VERBOSE, BUFFERS, SETTINGS, WAL, MEMORY, FORMAT JSON) SELECT 1"
        );
        assert!(sql.ends_with("FORMAT JSON) SELECT 1"));
        assert!(sql.find("ANALYZE").unwrap() < sql.find("VERBOSE").unwrap());
        assert!(sql.find("VERBOSE").unwrap() < sql.find("BUFFERS").unwrap());
        assert!(sql.find("FORMAT JSON").unwrap() > sql.find("MEMORY").unwrap());
    }

    #[test]
    fn clamp_drops_wal_on_pg12() {
        let mut opts = ExplainOptions::actual_defaults();
        opts.pg.wal = true;
        opts.pg.settings = true;
        opts.pg.memory = true;
        opts.pg.generic_plan = true;
        let clamped = opts.clamped(
            PlanDialect::Postgres,
            Some(ServerVersion {
                major: 12,
                minor: 0,
            }),
        );
        assert!(!clamped.pg.wal);
        assert!(clamped.pg.settings);
        assert!(!clamped.pg.memory);
        assert!(!clamped.pg.generic_plan);
        let none_clamped = opts.clamped(PlanDialect::Postgres, None);
        assert!(!none_clamped.pg.wal);
        assert!(none_clamped.pg.settings);
    }

    #[test]
    fn clamp_generic_plan_disables_analyze() {
        let mut opts = ExplainOptions::actual_defaults();
        opts.pg.generic_plan = true;
        let clamped = opts.clamped(
            PlanDialect::Postgres,
            Some(ServerVersion {
                major: 16,
                minor: 0,
            }),
        );
        assert!(clamped.pg.generic_plan);
        assert!(!clamped.pg.analyze);
    }

    #[test]
    fn profile_on_pg16_has_buffers_wal_settings_not_memory() {
        let opts = ExplainOptions::profile_defaults(
            Some(ServerVersion {
                major: 16,
                minor: 2,
            }),
            PlanDialect::Postgres,
        );
        assert!(opts.pg.analyze);
        assert!(opts.pg.buffers);
        assert!(opts.pg.verbose);
        assert!(opts.pg.wal);
        assert!(opts.pg.settings);
        assert!(!opts.pg.memory);
        assert!(!opts.pg.generic_plan);
    }

    #[test]
    fn mariadb_analyze_vs_explain() {
        let actual = ExplainOptions::actual_defaults();
        let estimated = ExplainOptions::estimated_defaults();
        assert_eq!(
            explain_sql_with_options(PlanDialect::MariaDb, &actual, true, "SELECT 1"),
            "ANALYZE FORMAT=JSON SELECT 1"
        );
        assert_eq!(
            explain_sql_with_options(PlanDialect::MariaDb, &estimated, false, "SELECT 1"),
            "EXPLAIN FORMAT=JSON SELECT 1"
        );
    }

    #[test]
    fn executes_statement_matrix() {
        let actual = ExplainOptions::actual_defaults();
        let estimated = ExplainOptions::estimated_defaults();
        assert!(actual.executes_statement(PlanDialect::Postgres, true));
        assert!(!estimated.executes_statement(PlanDialect::Postgres, true));
        assert!(actual.executes_statement(PlanDialect::MySql, true));
        assert!(!estimated.executes_statement(PlanDialect::MySql, true));
        assert!(actual.executes_statement(PlanDialect::MariaDb, true));
        assert!(!estimated.executes_statement(PlanDialect::MariaDb, true));
        assert!(actual.executes_statement(PlanDialect::SqlServer, true));
        assert!(!actual.executes_statement(PlanDialect::SqlServer, false));
        assert!(!actual.executes_statement(PlanDialect::Sqlite, true));
        assert!(!estimated.executes_statement(PlanDialect::Sqlite, false));
        assert!(!actual.executes_statement(PlanDialect::ClickHouse, true));
        assert!(!estimated.executes_statement(PlanDialect::ClickHouse, false));
        assert!(actual.executes_statement(PlanDialect::Oracle, true));
        assert!(!estimated.executes_statement(PlanDialect::Oracle, false));
    }

    /// Whatever is saved, also from before.
    #[test]
    fn an_estimated_plan_only_asks_the_optimizer() {
        let mut saved = ExplainOptions::profile_defaults(
            Some(ServerVersion {
                major: 17,
                minor: 0,
            }),
            PlanDialect::Postgres,
        );
        saved.pg.memory = true;
        for (dialect, estimated, actual) in [
            (
                PlanDialect::Postgres,
                "EXPLAIN (VERBOSE, BUFFERS, SETTINGS, MEMORY, FORMAT JSON) SELECT 1",
                "EXPLAIN (ANALYZE, VERBOSE, BUFFERS, SETTINGS, WAL, MEMORY, FORMAT JSON) SELECT 1",
            ),
            (
                PlanDialect::MySql,
                "EXPLAIN FORMAT=JSON SELECT 1",
                "EXPLAIN ANALYZE SELECT 1",
            ),
            (
                PlanDialect::MariaDb,
                "EXPLAIN FORMAT=JSON SELECT 1",
                "ANALYZE FORMAT=JSON SELECT 1",
            ),
            (
                PlanDialect::DuckDb,
                "EXPLAIN (FORMAT JSON) SELECT 1",
                "EXPLAIN (ANALYZE, FORMAT JSON) SELECT 1",
            ),
            (
                PlanDialect::Redshift,
                "EXPLAIN SELECT 1",
                "EXPLAIN SELECT 1",
            ),
        ] {
            let text = |actual| explain_sql_with_options(dialect, &saved, actual, "SELECT 1");
            assert_eq!(text(false), estimated, "{dialect:?}");
            assert_eq!(text(true), actual, "{dialect:?}");
            assert!(!saved.executes_statement(dialect, false), "{dialect:?}");
            let runs = dialect != PlanDialect::Redshift;
            assert_eq!(saved.executes_statement(dialect, true), runs, "{dialect:?}");
        }
    }

    #[test]
    fn flags_that_need_analyze_go_with_it() {
        let mut opts = ExplainOptions::profile_defaults(None, PlanDialect::Postgres);
        opts.pg.analyze = false;
        opts.pg.wal = true;
        let text = |opts: ExplainOptions, major| {
            let version = Some(ServerVersion { major, minor: 0 });
            let opts = opts.clamped(PlanDialect::Postgres, version);
            explain_sql_with_options(PlanDialect::Postgres, &opts, true, "SELECT 1")
        };
        for (major, flag) in [(12, "TIMING"), (17, "TIMING"), (17, "WAL"), (12, "BUFFERS")] {
            let text = text(opts, major);
            assert!(!text.contains(flag), "{major}: {text}");
        }
        assert!(text(opts, 13).contains("BUFFERS"));
        opts.pg.analyze = true;
        assert!(text(opts, 12).contains("BUFFERS"));
    }
}
