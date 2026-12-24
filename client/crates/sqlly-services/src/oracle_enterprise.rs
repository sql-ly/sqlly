//! Enterprise Oracle Database DBA & Developer Studio queries and script
//! generators (Toad-grade workflows, script-first safety).
//!
//! Every view in [`OracleStudioTab`] provides:
//! - Live dictionary / `V$` / `DBA_*` / `ALL_*` telemetry SQL queries (with
//!   graceful non-DBA `ALL_*` / `USER_*` fallbacks where applicable)
//! - Clean, reviewed SQL / PL/SQL / `expdp` / `impdp` / SQL*Loader `.ctl`
//!   script generators for mutating DBA workflows.

/// Top-level workspace tabs in the Oracle Enterprise Studio.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OracleStudioTab {
    HealthCheck,
    Sessions,
    Storage,
    PerformanceAwr,
    InvalidObjects,
    PlsqlSource,
    SchedulerJobs,
    DataPumpLoader,
    ParametersMemory,
    DatabaseObjects,
    BackupRecovery,
    DataGuardRac,
    SecurityAudit,
    PartitioningMviews,
    PlsqlProfiler,
    AqResourceFlashback,
}

impl OracleStudioTab {
    pub const ALL: &'static [Self] = &[
        Self::HealthCheck,
        Self::Sessions,
        Self::Storage,
        Self::PerformanceAwr,
        Self::InvalidObjects,
        Self::PlsqlSource,
        Self::SchedulerJobs,
        Self::DataPumpLoader,
        Self::ParametersMemory,
        Self::DatabaseObjects,
        Self::BackupRecovery,
        Self::DataGuardRac,
        Self::SecurityAudit,
        Self::PartitioningMviews,
        Self::PlsqlProfiler,
        Self::AqResourceFlashback,
    ];

    pub const fn i18n_key(self) -> &'static str {
        match self {
            Self::HealthCheck => "oracle_studio.tabs.health_check",
            Self::Sessions => "oracle_studio.tabs.sessions",
            Self::Storage => "oracle_studio.tabs.storage",
            Self::PerformanceAwr => "oracle_studio.tabs.performance_awr",
            Self::InvalidObjects => "oracle_studio.tabs.invalid_objects",
            Self::PlsqlSource => "oracle_studio.tabs.plsql_source",
            Self::SchedulerJobs => "oracle_studio.tabs.scheduler_jobs",
            Self::DataPumpLoader => "oracle_studio.tabs.data_pump_loader",
            Self::ParametersMemory => "oracle_studio.tabs.parameters_memory",
            Self::DatabaseObjects => "oracle_studio.tabs.database_objects",
            Self::BackupRecovery => "oracle_studio.tabs.backup_recovery",
            Self::DataGuardRac => "oracle_studio.tabs.dataguard_rac",
            Self::SecurityAudit => "oracle_studio.tabs.security_audit",
            Self::PartitioningMviews => "oracle_studio.tabs.partitioning_mviews",
            Self::PlsqlProfiler => "oracle_studio.tabs.plsql_profiler",
            Self::AqResourceFlashback => "oracle_studio.tabs.aq_resource_flashback",
        }
    }

    /// Sub-views available inside each workspace tab.
    pub const fn subviews(self) -> &'static [OracleStudioSubView] {
        match self {
            Self::HealthCheck => &[
                OracleStudioSubView::HealthSummary,
                OracleStudioSubView::AlertLog,
                OracleStudioSubView::UnindexedForeignKeys,
                OracleStudioSubView::SequenceExhaustion,
            ],
            Self::Sessions => &[
                OracleStudioSubView::ActiveSessions,
                OracleStudioSubView::BlockingLocks,
                OracleStudioSubView::LongOperations,
                OracleStudioSubView::OpenCursors,
            ],
            Self::Storage => &[
                OracleStudioSubView::TablespaceUsage,
                OracleStudioSubView::Datafiles,
                OracleStudioSubView::FastRecoveryArea,
                OracleStudioSubView::UndoExtents,
                OracleStudioSubView::TopSegments,
                OracleStudioSubView::TablespaceHwmMap,
            ],
            Self::PerformanceAwr => &[
                OracleStudioSubView::ActiveSessionHistory,
                OracleStudioSubView::AwrSnapshots,
                OracleStudioSubView::AddmFindings,
                OracleStudioSubView::SqlPlanBaselines,
                OracleStudioSubView::TopSqlArea,
                OracleStudioSubView::TraceFiles,
                OracleStudioSubView::TraceAnalyzer,
                OracleStudioSubView::SharedPoolPinned,
            ],
            Self::InvalidObjects => &[
                OracleStudioSubView::InvalidObjectList,
                OracleStudioSubView::CompilationErrors,
            ],
            Self::PlsqlSource => &[OracleStudioSubView::PlsqlOutline],
            Self::SchedulerJobs => &[
                OracleStudioSubView::SchedulerJobList,
                OracleStudioSubView::SchedulerRunHistory,
            ],
            Self::DataPumpLoader => &[
                OracleStudioSubView::DataPumpJobs,
                OracleStudioSubView::OracleDirectories,
            ],
            Self::ParametersMemory => &[
                OracleStudioSubView::NonDefaultParameters,
                OracleStudioSubView::AllParameters,
                OracleStudioSubView::SgaInfo,
                OracleStudioSubView::PgaStat,
                OracleStudioSubView::RedoLogs,
            ],
            Self::DatabaseObjects => &[
                OracleStudioSubView::PluggableDatabases,
                OracleStudioSubView::DatabaseLinks,
                OracleStudioSubView::Synonyms,
                OracleStudioSubView::RecycleBin,
            ],
            Self::BackupRecovery => &[
                OracleStudioSubView::RmanBackups,
                OracleStudioSubView::ArchiveLogRate,
                OracleStudioSubView::RestorePoints,
                OracleStudioSubView::FraBreakdown,
            ],
            Self::DataGuardRac => &[
                OracleStudioSubView::DataGuardStats,
                OracleStudioSubView::ManagedStandby,
                OracleStudioSubView::RacInstances,
                OracleStudioSubView::RacGlobalCacheWaits,
            ],
            Self::SecurityAudit => &[
                OracleStudioSubView::UnifiedAuditTrail,
                OracleStudioSubView::UserProfilesSecurity,
                OracleStudioSubView::VpdPolicies,
                OracleStudioSubView::TdeEncryption,
            ],
            Self::PartitioningMviews => &[
                OracleStudioSubView::TablePartitions,
                OracleStudioSubView::IndexPartitions,
                OracleStudioSubView::MaterializedViews,
                OracleStudioSubView::MaterializedViewLogs,
            ],
            Self::PlsqlProfiler => &[
                OracleStudioSubView::HprofRuns,
                OracleStudioSubView::HprofHotFunctions,
                OracleStudioSubView::UtplsqlSuites,
                OracleStudioSubView::PlsqlCompileSettings,
            ],
            Self::AqResourceFlashback => &[
                OracleStudioSubView::AqQueues,
                OracleStudioSubView::ResourcePlans,
                OracleStudioSubView::FlashbackUndoStats,
                OracleStudioSubView::RedoLogHistory,
            ],
        }
    }
}

/// Specific telemetry query view within a studio tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OracleStudioSubView {
    HealthSummary,
    ActiveSessions,
    BlockingLocks,
    LongOperations,
    OpenCursors,
    TablespaceUsage,
    Datafiles,
    FastRecoveryArea,
    UndoExtents,
    TopSegments,
    ActiveSessionHistory,
    AwrSnapshots,
    AddmFindings,
    SqlPlanBaselines,
    TopSqlArea,
    InvalidObjectList,
    CompilationErrors,
    SchedulerJobList,
    SchedulerRunHistory,
    DataPumpJobs,
    OracleDirectories,
    NonDefaultParameters,
    AllParameters,
    SgaInfo,
    PgaStat,
    RedoLogs,
    PluggableDatabases,
    DatabaseLinks,
    Synonyms,
    RecycleBin,
    RmanBackups,
    ArchiveLogRate,
    RestorePoints,
    FraBreakdown,
    DataGuardStats,
    ManagedStandby,
    RacInstances,
    RacGlobalCacheWaits,
    UnifiedAuditTrail,
    UserProfilesSecurity,
    VpdPolicies,
    TdeEncryption,
    TablePartitions,
    IndexPartitions,
    MaterializedViews,
    MaterializedViewLogs,
    HprofRuns,
    HprofHotFunctions,
    UtplsqlSuites,
    PlsqlCompileSettings,
    AqQueues,
    ResourcePlans,
    FlashbackUndoStats,
    RedoLogHistory,
    AlertLog,
    UnindexedForeignKeys,
    SequenceExhaustion,
    TablespaceHwmMap,
    TraceFiles,
    SharedPoolPinned,
    PlsqlOutline,
    TraceAnalyzer,
}

impl OracleStudioSubView {
    pub const fn i18n_key(self) -> &'static str {
        match self {
            Self::HealthSummary => "oracle_studio.views.health_summary",
            Self::ActiveSessions => "oracle_studio.views.active_sessions",
            Self::BlockingLocks => "oracle_studio.views.blocking_locks",
            Self::LongOperations => "oracle_studio.views.long_operations",
            Self::OpenCursors => "oracle_studio.views.open_cursors",
            Self::TablespaceUsage => "oracle_studio.views.tablespace_usage",
            Self::Datafiles => "oracle_studio.views.datafiles",
            Self::FastRecoveryArea => "oracle_studio.views.fast_recovery_area",
            Self::UndoExtents => "oracle_studio.views.undo_extents",
            Self::TopSegments => "oracle_studio.views.top_segments",
            Self::ActiveSessionHistory => "oracle_studio.views.active_session_history",
            Self::AwrSnapshots => "oracle_studio.views.awr_snapshots",
            Self::AddmFindings => "oracle_studio.views.addm_findings",
            Self::SqlPlanBaselines => "oracle_studio.views.sql_plan_baselines",
            Self::TopSqlArea => "oracle_studio.views.top_sql_area",
            Self::InvalidObjectList => "oracle_studio.views.invalid_object_list",
            Self::CompilationErrors => "oracle_studio.views.compilation_errors",
            Self::SchedulerJobList => "oracle_studio.views.scheduler_job_list",
            Self::SchedulerRunHistory => "oracle_studio.views.scheduler_run_history",
            Self::DataPumpJobs => "oracle_studio.views.data_pump_jobs",
            Self::OracleDirectories => "oracle_studio.views.oracle_directories",
            Self::NonDefaultParameters => "oracle_studio.views.non_default_parameters",
            Self::AllParameters => "oracle_studio.views.all_parameters",
            Self::SgaInfo => "oracle_studio.views.sga_info",
            Self::PgaStat => "oracle_studio.views.pga_stat",
            Self::RedoLogs => "oracle_studio.views.redo_logs",
            Self::PluggableDatabases => "oracle_studio.views.pluggable_databases",
            Self::DatabaseLinks => "oracle_studio.views.database_links",
            Self::Synonyms => "oracle_studio.views.synonyms",
            Self::RecycleBin => "oracle_studio.views.recycle_bin",
            Self::RmanBackups => "oracle_studio.views.rman_backups",
            Self::ArchiveLogRate => "oracle_studio.views.archive_log_rate",
            Self::RestorePoints => "oracle_studio.views.restore_points",
            Self::FraBreakdown => "oracle_studio.views.fra_breakdown",
            Self::DataGuardStats => "oracle_studio.views.dataguard_stats",
            Self::ManagedStandby => "oracle_studio.views.managed_standby",
            Self::RacInstances => "oracle_studio.views.rac_instances",
            Self::RacGlobalCacheWaits => "oracle_studio.views.rac_global_cache_waits",
            Self::UnifiedAuditTrail => "oracle_studio.views.unified_audit_trail",
            Self::UserProfilesSecurity => "oracle_studio.views.user_profiles_security",
            Self::VpdPolicies => "oracle_studio.views.vpd_policies",
            Self::TdeEncryption => "oracle_studio.views.tde_encryption",
            Self::TablePartitions => "oracle_studio.views.table_partitions",
            Self::IndexPartitions => "oracle_studio.views.index_partitions",
            Self::MaterializedViews => "oracle_studio.views.materialized_views",
            Self::MaterializedViewLogs => "oracle_studio.views.materialized_view_logs",
            Self::HprofRuns => "oracle_studio.views.hprof_runs",
            Self::HprofHotFunctions => "oracle_studio.views.hprof_hot_functions",
            Self::UtplsqlSuites => "oracle_studio.views.utplsql_suites",
            Self::PlsqlCompileSettings => "oracle_studio.views.plsql_compile_settings",
            Self::AqQueues => "oracle_studio.views.aq_queues",
            Self::ResourcePlans => "oracle_studio.views.resource_plans",
            Self::FlashbackUndoStats => "oracle_studio.views.flashback_undo_stats",
            Self::RedoLogHistory => "oracle_studio.views.redo_log_history",
            Self::AlertLog => "oracle_studio.views.alert_log",
            Self::UnindexedForeignKeys => "oracle_studio.views.unindexed_foreign_keys",
            Self::SequenceExhaustion => "oracle_studio.views.sequence_exhaustion",
            Self::TablespaceHwmMap => "oracle_studio.views.tablespace_hwm_map",
            Self::TraceFiles => "oracle_studio.views.trace_files",
            Self::SharedPoolPinned => "oracle_studio.views.shared_pool_pinned",
            Self::PlsqlOutline => "oracle_studio.views.plsql_outline",
            Self::TraceAnalyzer => "oracle_studio.views.trace_analyzer",
        }
    }

    /// Live Oracle SQL query backing this view; `None` for the trace
    /// analyzer, which reads a local file.
    pub const fn query_sql(self) -> Option<&'static str> {
        Some(match self {
            Self::HealthSummary => ORACLE_HEALTH_CHECK_SQL,
            Self::ActiveSessions => ORACLE_ACTIVE_SESSIONS_SQL,
            Self::BlockingLocks => ORACLE_BLOCKING_LOCKS_SQL,
            Self::LongOperations => ORACLE_LONGOPS_SQL,
            Self::OpenCursors => ORACLE_OPEN_CURSORS_SQL,
            Self::TablespaceUsage => ORACLE_TABLESPACE_USAGE_SQL,
            Self::Datafiles => ORACLE_DATAFILES_SQL,
            Self::FastRecoveryArea => ORACLE_FRA_USAGE_SQL,
            Self::UndoExtents => ORACLE_UNDO_EXTENTS_SQL,
            Self::TopSegments => ORACLE_TOP_SEGMENTS_SQL,
            Self::ActiveSessionHistory => ORACLE_ASH_SQL,
            Self::AwrSnapshots => ORACLE_AWR_SNAPSHOTS_SQL,
            Self::AddmFindings => ORACLE_ADDM_FINDINGS_SQL,
            Self::SqlPlanBaselines => ORACLE_SQL_PLAN_BASELINES_SQL,
            Self::TopSqlArea => ORACLE_TOP_SQL_AREA_SQL,
            Self::InvalidObjectList => ORACLE_INVALID_OBJECTS_SQL,
            Self::CompilationErrors => ORACLE_COMPILATION_ERRORS_SQL,
            Self::SchedulerJobList => ORACLE_SCHEDULER_JOBS_SQL,
            Self::SchedulerRunHistory => ORACLE_SCHEDULER_RUN_HISTORY_SQL,
            Self::DataPumpJobs => ORACLE_DATAPUMP_JOBS_SQL,
            Self::OracleDirectories => ORACLE_DIRECTORIES_SQL,
            Self::NonDefaultParameters => ORACLE_NON_DEFAULT_PARAMS_SQL,
            Self::AllParameters => ORACLE_ALL_PARAMS_SQL,
            Self::SgaInfo => ORACLE_SGA_INFO_SQL,
            Self::PgaStat => ORACLE_PGA_STAT_SQL,
            Self::RedoLogs => ORACLE_REDO_LOGS_SQL,
            Self::PluggableDatabases => ORACLE_PDBS_SQL,
            Self::DatabaseLinks => ORACLE_DB_LINKS_SQL,
            Self::Synonyms => ORACLE_SYNONYMS_SQL,
            Self::RecycleBin => ORACLE_RECYCLEBIN_SQL,
            Self::RmanBackups => ORACLE_RMAN_BACKUPS_SQL,
            Self::ArchiveLogRate => ORACLE_ARCHIVE_LOG_RATE_SQL,
            Self::RestorePoints => ORACLE_RESTORE_POINTS_SQL,
            Self::FraBreakdown => ORACLE_FRA_BREAKDOWN_SQL,
            Self::DataGuardStats => ORACLE_DATAGUARD_STATS_SQL,
            Self::ManagedStandby => ORACLE_MANAGED_STANDBY_SQL,
            Self::RacInstances => ORACLE_RAC_INSTANCES_SQL,
            Self::RacGlobalCacheWaits => ORACLE_RAC_GC_WAITS_SQL,
            Self::UnifiedAuditTrail => ORACLE_UNIFIED_AUDIT_SQL,
            Self::UserProfilesSecurity => ORACLE_USER_PROFILES_SQL,
            Self::VpdPolicies => ORACLE_VPD_POLICIES_SQL,
            Self::TdeEncryption => ORACLE_TDE_ENCRYPTION_SQL,
            Self::TablePartitions => ORACLE_TABLE_PARTITIONS_SQL,
            Self::IndexPartitions => ORACLE_INDEX_PARTITIONS_SQL,
            Self::MaterializedViews => ORACLE_MVIEWS_SQL,
            Self::MaterializedViewLogs => ORACLE_MVIEW_LOGS_SQL,
            Self::HprofRuns => ORACLE_HPROF_RUNS_SQL,
            Self::HprofHotFunctions => ORACLE_HPROF_HOT_FUNCTIONS_SQL,
            Self::UtplsqlSuites => ORACLE_UTPLSQL_SUITES_SQL,
            Self::PlsqlCompileSettings => ORACLE_PLSQL_SETTINGS_SQL,
            Self::AqQueues => ORACLE_AQ_QUEUES_SQL,
            Self::ResourcePlans => ORACLE_RESOURCE_PLANS_SQL,
            Self::FlashbackUndoStats => ORACLE_FLASHBACK_UNDO_SQL,
            Self::RedoLogHistory => ORACLE_REDO_LOG_HISTORY_SQL,
            Self::AlertLog => ORACLE_ALERT_LOG_SQL,
            Self::UnindexedForeignKeys => ORACLE_UNINDEXED_FKS_SQL,
            Self::SequenceExhaustion => ORACLE_SEQUENCE_EXHAUSTION_SQL,
            Self::TablespaceHwmMap => ORACLE_TABLESPACE_HWM_SQL,
            Self::TraceFiles => ORACLE_TRACE_FILES_SQL,
            Self::SharedPoolPinned => ORACLE_SHARED_POOL_PINNED_SQL,
            Self::PlsqlOutline => ORACLE_PLSQL_OBJECTS_SQL,
            Self::TraceAnalyzer => return None,
        })
    }
}

/// Automated multi-check enterprise Oracle Health Check query.
/// Uses `ALL_*` and `USER_*` views plus standard instance context so it works
/// even for non-SYSDBA developer connections, and escalates cleanly when DBA
/// privileges are present.
pub const ORACLE_HEALTH_CHECK_SQL: &str = "\
SELECT 'Instance & Container' AS check_name, \
       'INFO' AS status, \
       SYS_CONTEXT('USERENV', 'DB_NAME') || ' / Container: ' || SYS_CONTEXT('USERENV', 'CON_NAME') || ' / User: ' || USER AS detail \
FROM DUAL \
UNION ALL \
SELECT 'Invalid Objects (Accessible)', \
       CASE WHEN COUNT(*) = 0 THEN 'PASS' WHEN COUNT(*) < 10 THEN 'WARN' ELSE 'FAIL' END, \
       TO_CHAR(COUNT(*)) || ' invalid objects in accessible schemas' \
FROM all_objects WHERE status = 'INVALID' \
UNION ALL \
SELECT 'PL/SQL Compilation Errors', \
       CASE WHEN COUNT(*) = 0 THEN 'PASS' ELSE 'FAIL' END, \
       TO_CHAR(COUNT(*)) || ' error rows in ALL_ERRORS' \
FROM all_errors \
UNION ALL \
SELECT 'Unusable Indexes', \
       CASE WHEN COUNT(*) = 0 THEN 'PASS' ELSE 'FAIL' END, \
       TO_CHAR(COUNT(*)) || ' unusable indexes in accessible schemas' \
FROM all_indexes WHERE status = 'UNUSABLE' \
UNION ALL \
SELECT 'Stale Table Statistics', \
       CASE WHEN COUNT(*) = 0 THEN 'PASS' WHEN COUNT(*) < 20 THEN 'WARN' ELSE 'FAIL' END, \
       TO_CHAR(COUNT(*)) || ' tables with STALE_STATS = YES' \
FROM all_tab_statistics WHERE stale_stats = 'YES' AND owner NOT IN ('SYS','SYSTEM') \
UNION ALL \
SELECT 'Disabled Constraints', \
       CASE WHEN COUNT(*) = 0 THEN 'PASS' ELSE 'WARN' END, \
       TO_CHAR(COUNT(*)) || ' disabled constraints in accessible schemas' \
FROM all_constraints WHERE status = 'DISABLED' AND owner NOT IN ('SYS','SYSTEM') \
UNION ALL \
SELECT 'Disabled Triggers', \
       CASE WHEN COUNT(*) = 0 THEN 'PASS' ELSE 'WARN' END, \
       TO_CHAR(COUNT(*)) || ' disabled triggers in accessible schemas' \
FROM all_triggers WHERE status = 'DISABLED' AND owner NOT IN ('SYS','SYSTEM') \
UNION ALL \
SELECT 'Failed Scheduler Jobs', \
       CASE WHEN COUNT(*) = 0 THEN 'PASS' ELSE 'WARN' END, \
       TO_CHAR(COUNT(*)) || ' scheduler jobs with failure_count > 0' \
FROM all_scheduler_jobs WHERE failure_count > 0 \
UNION ALL \
SELECT 'Recycle Bin Objects', \
       CASE WHEN COUNT(*) = 0 THEN 'PASS' ELSE 'INFO' END, \
       TO_CHAR(COUNT(*)) || ' dropped objects in USER_RECYCLEBIN' \
FROM user_recyclebin";

pub const ORACLE_ACTIVE_SESSIONS_SQL: &str = "\
SELECT s.sid, s.serial#, s.username, s.status, s.osuser, s.machine, s.program, \
       s.module, s.action, s.sql_id, s.event, s.wait_class, s.seconds_in_wait, \
       s.blocking_session, TO_CHAR(s.logon_time, 'YYYY-MM-DD HH24:MI:SS') AS logon_time \
FROM v$session s \
WHERE s.type = 'USER' \
ORDER BY CASE s.status WHEN 'ACTIVE' THEN 0 ELSE 1 END, s.seconds_in_wait DESC \
FETCH FIRST 200 ROWS ONLY";

pub const ORACLE_BLOCKING_LOCKS_SQL: &str = "\
SELECT blocker.sid AS blocker_sid, blocker.serial# AS blocker_serial, \
       blocker.username AS blocker_user, blocker.machine AS blocker_machine, \
       blocker.sql_id AS blocker_sql_id, \
       waiter.sid AS waiter_sid, waiter.serial# AS waiter_serial, \
       waiter.username AS waiter_user, waiter.event AS wait_event, \
       waiter.seconds_in_wait, waiter.sql_id AS waiter_sql_id \
FROM v$session waiter \
JOIN v$session blocker ON blocker.sid = waiter.blocking_session \
WHERE waiter.blocking_session IS NOT NULL \
ORDER BY waiter.seconds_in_wait DESC";

pub const ORACLE_LONGOPS_SQL: &str = "\
SELECT sid, serial#, username, opname, target, sofar, totalwork, units, \
       ROUND(CASE WHEN totalwork > 0 THEN (sofar / totalwork) * 100 ELSE 0 END, 1) AS pct_done, \
       elapsed_seconds, time_remaining, sql_id, message \
FROM v$session_longops \
WHERE totalwork > 0 \
ORDER BY start_time DESC \
FETCH FIRST 100 ROWS ONLY";

pub const ORACLE_OPEN_CURSORS_SQL: &str = "\
SELECT s.sid, s.serial#, s.username, s.machine, s.program, \
       COUNT(c.sql_id) AS open_cursors \
FROM v$open_cursor c \
JOIN v$session s ON s.sid = c.sid \
WHERE s.type = 'USER' \
GROUP BY s.sid, s.serial#, s.username, s.machine, s.program \
ORDER BY open_cursors DESC \
FETCH FIRST 100 ROWS ONLY";

pub const ORACLE_TABLESPACE_USAGE_SQL: &str = "\
SELECT m.tablespace_name, t.contents, t.status, t.bigfile, \
       ROUND(m.used_space * t.block_size / 1048576, 1) AS used_mb, \
       ROUND(m.tablespace_size * t.block_size / 1048576, 1) AS max_mb, \
       ROUND(m.used_percent, 2) AS used_pct \
FROM dba_tablespace_usage_metrics m \
JOIN dba_tablespaces t ON t.tablespace_name = m.tablespace_name \
ORDER BY m.used_percent DESC";

pub const ORACLE_DATAFILES_SQL: &str = "\
SELECT tablespace_name, file_id, file_name, status, \
       ROUND(bytes / 1048576, 1) AS size_mb, \
       ROUND(maxbytes / 1048576, 1) AS max_mb, \
       autoextensible, 'DATAFILE' AS file_kind \
FROM dba_data_files \
UNION ALL \
SELECT tablespace_name, file_id, file_name, status, \
       ROUND(bytes / 1048576, 1) AS size_mb, \
       ROUND(maxbytes / 1048576, 1) AS max_mb, \
       autoextensible, 'TEMPFILE' AS file_kind \
FROM dba_temp_files \
ORDER BY 1, 2";

pub const ORACLE_FRA_USAGE_SQL: &str = "\
SELECT name, \
       ROUND(space_limit / 1048576, 1) AS limit_mb, \
       ROUND(space_used / 1048576, 1) AS used_mb, \
       ROUND(space_reclaimable / 1048576, 1) AS reclaimable_mb, \
       ROUND(CASE WHEN space_limit > 0 THEN (space_used / space_limit) * 100 ELSE 0 END, 2) AS used_pct, \
       number_of_files \
FROM v$recovery_file_dest";

pub const ORACLE_UNDO_EXTENTS_SQL: &str = "\
SELECT tablespace_name, status, COUNT(*) AS extent_count, \
       ROUND(SUM(bytes) / 1048576, 2) AS size_mb \
FROM dba_undo_extents \
GROUP BY tablespace_name, status \
ORDER BY tablespace_name, status";

pub const ORACLE_TOP_SEGMENTS_SQL: &str = "\
SELECT owner, segment_name, segment_type, tablespace_name, \
       ROUND(bytes / 1048576, 2) AS size_mb, extents, blocks \
FROM dba_segments \
WHERE owner NOT IN ('SYS', 'SYSTEM') \
ORDER BY bytes DESC \
FETCH FIRST 100 ROWS ONLY";

pub const ORACLE_ASH_SQL: &str = "\
SELECT sql_id, session_state, wait_class, event, \
       COUNT(*) AS sample_count, \
       ROUND(COUNT(*) * 100 / NULLIF(SUM(COUNT(*)) OVER (), 0), 1) AS pct_activity \
FROM v$active_session_history \
WHERE sample_time >= SYSDATE - INTERVAL '15' MINUTE \
GROUP BY sql_id, session_state, wait_class, event \
ORDER BY sample_count DESC \
FETCH FIRST 100 ROWS ONLY";

pub const ORACLE_AWR_SNAPSHOTS_SQL: &str = "\
SELECT snap_id, instance_number, \
       TO_CHAR(begin_interval_time, 'YYYY-MM-DD HH24:MI:SS') AS begin_time, \
       TO_CHAR(end_interval_time, 'YYYY-MM-DD HH24:MI:SS') AS end_time, \
       snap_level \
FROM dba_hist_snapshot \
ORDER BY snap_id DESC \
FETCH FIRST 100 ROWS ONLY";

pub const ORACLE_ADDM_FINDINGS_SQL: &str = "\
SELECT f.task_name, f.finding_id, f.type, f.finding_name, \
       ROUND(f.impact / 1000000, 2) AS impact_sec, f.message \
FROM dba_advisor_findings f \
WHERE f.type = 'PROBLEM' \
ORDER BY f.task_id DESC, f.impact DESC \
FETCH FIRST 100 ROWS ONLY";

pub const ORACLE_SQL_PLAN_BASELINES_SQL: &str = "\
SELECT sql_handle, plan_name, origin, enabled, accepted, fixed, reproduced, \
       autopurge, executions, ROUND(elapsed_time / 1000, 2) AS elapsed_ms, \
       TO_CHAR(created, 'YYYY-MM-DD HH24:MI:SS') AS created, \
       SUBSTR(sql_text, 1, 160) AS sql_preview \
FROM dba_sql_plan_baselines \
ORDER BY created DESC \
FETCH FIRST 100 ROWS ONLY";

pub const ORACLE_TOP_SQL_AREA_SQL: &str = "\
SELECT sql_id, parsing_schema_name, executions, \
       ROUND(elapsed_time / 1000, 1) AS total_elapsed_ms, \
       ROUND(elapsed_time / GREATEST(executions, 1) / 1000, 2) AS avg_elapsed_ms, \
       ROUND(cpu_time / 1000, 1) AS cpu_ms, \
       buffer_gets, disk_reads, rows_processed, \
       SUBSTR(sql_text, 1, 160) AS sql_preview \
FROM v$sqlarea \
ORDER BY elapsed_time DESC \
FETCH FIRST 100 ROWS ONLY";

pub const ORACLE_INVALID_OBJECTS_SQL: &str = "\
SELECT o.owner, o.object_type, o.object_name, o.status, \
       TO_CHAR(o.last_ddl_time, 'YYYY-MM-DD HH24:MI:SS') AS last_ddl_time, \
       (SELECT COUNT(*) FROM all_errors e \
        WHERE e.owner = o.owner AND e.name = o.object_name AND e.type = o.object_type) AS error_count \
FROM all_objects o \
WHERE o.status = 'INVALID' \
ORDER BY o.owner, o.object_type, o.object_name";

pub const ORACLE_COMPILATION_ERRORS_SQL: &str = "\
SELECT owner, type, name, line, position, attribute, text \
FROM all_errors \
ORDER BY owner, name, type, sequence";

/// Every package, procedure and function the login can see, its own schema
/// first and Oracle's own schemas last.
pub const ORACLE_PLSQL_OBJECTS_SQL: &str = "\
SELECT owner, object_name, object_type, status,
       TO_CHAR(last_ddl_time, 'YYYY-MM-DD HH24:MI:SS') AS last_ddl_time
  FROM all_objects
 WHERE object_type IN ('PACKAGE', 'PROCEDURE', 'FUNCTION')
 ORDER BY CASE
            WHEN owner = SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA') THEN 0
            WHEN owner IN ('SYS','SYSTEM','PUBLIC','XDB','MDSYS','CTXSYS','ORDSYS','ORDPLUGINS',
                           'WMSYS','DVSYS','DVF','LBACSYS','OLAPSYS','OUTLN','DBSNMP','AUDSYS',
                           'APPQOSSYS','GSMADMIN_INTERNAL','OJVMSYS','DBSFWUSER') THEN 2
            ELSE 1
          END, owner, object_name";

pub const ORACLE_SCHEDULER_JOBS_SQL: &str = "\
SELECT owner, job_name, job_type, enabled, state, run_count, failure_count, \
       repeat_interval, \
       TO_CHAR(last_start_date, 'YYYY-MM-DD HH24:MI:SS') AS last_start, \
       TO_CHAR(next_run_date, 'YYYY-MM-DD HH24:MI:SS') AS next_run, \
       comments \
FROM all_scheduler_jobs \
ORDER BY owner, job_name";

pub const ORACLE_SCHEDULER_RUN_HISTORY_SQL: &str = "\
SELECT owner, job_name, status, error#, \
       TO_CHAR(actual_start_date, 'YYYY-MM-DD HH24:MI:SS') AS started_at, \
       run_duration, additional_info \
FROM all_scheduler_job_run_details \
ORDER BY log_date DESC \
FETCH FIRST 150 ROWS ONLY";

pub const ORACLE_DATAPUMP_JOBS_SQL: &str = "\
SELECT owner_name, job_name, operation, job_mode, state, degree, \
       attached_sessions, datapump_sessions \
FROM dba_datapump_jobs \
ORDER BY owner_name, job_name";

pub const ORACLE_DIRECTORIES_SQL: &str = "\
SELECT owner, directory_name, directory_path \
FROM all_directories \
ORDER BY directory_name";

pub const ORACLE_NON_DEFAULT_PARAMS_SQL: &str = "\
SELECT name, value, display_value, issys_modifiable, isses_modifiable, \
       ismodified, description \
FROM v$parameter \
WHERE isdefault = 'FALSE' \
ORDER BY name";

pub const ORACLE_ALL_PARAMS_SQL: &str = "\
SELECT name, value, isdefault, issys_modifiable, isses_modifiable, description \
FROM v$parameter \
ORDER BY name";

pub const ORACLE_SGA_INFO_SQL: &str = "\
SELECT name, ROUND(bytes / 1048576, 2) AS size_mb, resizeable \
FROM v$sgainfo \
ORDER BY bytes DESC";

pub const ORACLE_PGA_STAT_SQL: &str = "\
SELECT name, value, unit \
FROM v$pgastat \
ORDER BY name";

pub const ORACLE_REDO_LOGS_SQL: &str = "\
SELECT l.group#, l.thread#, l.sequence#, ROUND(l.bytes / 1048576, 1) AS size_mb, \
       l.members, l.archived, l.status, f.member AS file_path \
FROM v$log l \
JOIN v$logfile f ON f.group# = l.group# \
ORDER BY l.group#, f.member";

pub const ORACLE_PDBS_SQL: &str = "\
SELECT con_id, name, open_mode, restricted, \
       ROUND(total_size / 1048576, 1) AS size_mb, \
       TO_CHAR(open_time, 'YYYY-MM-DD HH24:MI:SS') AS open_time \
FROM v$pdbs \
ORDER BY con_id";

pub const ORACLE_DB_LINKS_SQL: &str = "\
SELECT owner, db_link, username, host, \
       TO_CHAR(created, 'YYYY-MM-DD HH24:MI:SS') AS created \
FROM all_db_links \
ORDER BY owner, db_link";

pub const ORACLE_SYNONYMS_SQL: &str = "\
SELECT owner, synonym_name, table_owner, table_name, db_link \
FROM all_synonyms \
WHERE owner NOT IN ('SYS', 'SYSTEM', 'PUBLIC') \
ORDER BY owner, synonym_name \
FETCH FIRST 300 ROWS ONLY";

pub const ORACLE_RECYCLEBIN_SQL: &str = "\
SELECT object_name, original_name, operation, type, ts_name, \
       droptime, can_undrop, can_purge, space AS blocks \
FROM user_recyclebin \
ORDER BY droptime DESC";

// ---------------------------------------------------------------------------
// Script-first enterprise Oracle DBA action generators
// ---------------------------------------------------------------------------

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn quote_lit(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Generate `ALTER SYSTEM KILL SESSION` script.
pub fn script_kill_session(sid: i64, serial: i64, immediate: bool) -> String {
    let suffix = if immediate { " IMMEDIATE" } else { "" };
    format!(
        "-- Terminate Oracle session SID={sid}, SERIAL#={serial}\n\
         ALTER SYSTEM KILL SESSION '{sid},{serial}'{suffix};\n"
    )
}

/// Generate `DBMS_MONITOR.SESSION_TRACE_ENABLE` / `DISABLE` script.
pub fn script_session_trace(sid: i64, serial: i64, enable: bool) -> String {
    if enable {
        format!(
            "-- Enable SQL Trace (10046) with waits and binds for SID={sid}, SERIAL#={serial}\n\
             BEGIN\n\
               DBMS_MONITOR.SESSION_TRACE_ENABLE(\n\
                 session_id => {sid},\n\
                 serial_num => {serial},\n\
                 waits      => TRUE,\n\
                 binds      => TRUE\n\
               );\n\
             END;\n\
             /\n"
        )
    } else {
        format!(
            "-- Disable SQL Trace for SID={sid}, SERIAL#={serial}\n\
             BEGIN\n\
               DBMS_MONITOR.SESSION_TRACE_DISABLE(\n\
                 session_id => {sid},\n\
                 serial_num => {serial}\n\
               );\n\
             END;\n\
             /\n"
        )
    }
}

fn literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// The stored source of a package (specification and body) or of a
/// standalone procedure or function: `type`, `text`, and the session's
/// `current_schema`, in line order.
pub fn plsql_source_sql(owner: &str, object_type: &str, name: &str) -> String {
    let types = match object_type {
        "PACKAGE" => "'PACKAGE', 'PACKAGE BODY'".to_string(),
        other => literal(other),
    };
    format!(
        "SELECT type, text, SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA') AS current_schema\n  \
           FROM all_source\n \
          WHERE owner = {} AND name = {} AND type IN ({types})\n \
          ORDER BY type, line",
        literal(owner),
        literal(name),
    )
}

/// The resolved data types of one routine's arguments: `position` (0 is the
/// return value) and `data_type`. `overload` counts from 1 in declaration
/// order and is `None` for a name declared once.
pub fn plsql_arguments_sql(
    owner: &str,
    package: Option<&str>,
    name: &str,
    overload: Option<usize>,
) -> String {
    let package = package.map_or("IS NULL".to_string(), |p| format!("= {}", literal(p)));
    let overload = overload.map_or("IS NULL".to_string(), |n| format!("= '{n}'"));
    format!(
        "SELECT position, data_type\n  FROM all_arguments\n \
          WHERE owner = {} AND package_name {package} AND object_name = {}\n   \
            AND overload {overload} AND data_level = 0 AND data_type IS NOT NULL\n \
          ORDER BY position",
        literal(owner),
        literal(name),
    )
}

/// Generate `ALTER <object> COMPILE` DDL for a single invalid object.
pub fn script_compile_object(owner: &str, object_type: &str, object_name: &str) -> String {
    let qualified = format!("{}.{}", quote_ident(owner), quote_ident(object_name));
    let upper = object_type.trim().to_ascii_uppercase();
    match upper.as_str() {
        "PACKAGE BODY" => format!("ALTER PACKAGE {qualified} COMPILE BODY;\n"),
        "TYPE BODY" => format!("ALTER TYPE {qualified} COMPILE BODY;\n"),
        "MATERIALIZED VIEW" => format!("ALTER MATERIALIZED VIEW {qualified} COMPILE;\n"),
        _ => format!("ALTER {upper} {qualified} COMPILE;\n"),
    }
}

/// Generate parallel schema recompilation script using `UTL_RECOMP.RECOMP_PARALLEL`
/// (with `DBMS_UTILITY.COMPILE_SCHEMA` fallback comment).
pub fn script_compile_schema(schema: &str, threads: u32) -> String {
    let lit = quote_lit(schema);
    format!(
        "-- Recompile all invalid objects in schema {schema}\n\
         -- Option 1 (DBA, parallel): UTL_RECOMP\n\
         BEGIN\n\
           UTL_RECOMP.RECOMP_PARALLEL(threads => {threads}, schema => {lit});\n\
         END;\n\
         /\n\n\
         -- Option 2 (Schema owner, no SYSDBA required):\n\
         -- BEGIN\n\
         --   DBMS_UTILITY.COMPILE_SCHEMA(schema => {lit}, compile_all => FALSE);\n\
         -- END;\n\
         -- /\n"
    )
}

/// Generate `DBMS_STATS.GATHER_TABLE_STATS` script for a table.
pub fn script_gather_table_stats(owner: &str, table_name: &str) -> String {
    format!(
        "-- Gather fresh CBO optimizer statistics for {owner}.{table_name}\n\
         BEGIN\n\
           DBMS_STATS.GATHER_TABLE_STATS(\n\
             ownname          => {},\n\
             tabname          => {},\n\
             estimate_percent => DBMS_STATS.AUTO_SAMPLE_SIZE,\n\
             method_opt       => 'FOR ALL COLUMNS SIZE AUTO',\n\
             cascade          => TRUE\n\
           );\n\
         END;\n\
         /\n",
        quote_lit(owner),
        quote_lit(table_name)
    )
}

/// Generate `ALTER TABLESPACE ... ADD DATAFILE` script.
pub fn script_add_datafile(tablespace: &str, size_mb: u64, max_mb: u64) -> String {
    format!(
        "-- Add an autoextending datafile to tablespace {tablespace}\n\
         ALTER TABLESPACE {} ADD DATAFILE SIZE {size_mb}M AUTOEXTEND ON NEXT 100M MAXSIZE {max_mb}M;\n",
        quote_ident(tablespace)
    )
}

/// Generate `DBMS_WORKLOAD_REPOSITORY.CREATE_SNAPSHOT` + AWR report query script.
pub fn script_awr_snapshot_and_report() -> String {
    "\
-- 1. Capture an immediate AWR snapshot (requires Diagnostics Pack license)\n\
BEGIN\n\
  DBMS_WORKLOAD_REPOSITORY.CREATE_SNAPSHOT(flush_level => 'TYPICAL');\n\
END;\n\
/\n\n\
-- 2. Generate a text AWR report for the latest two snapshots\n\
SELECT output\n\
FROM TABLE(\n\
  DBMS_WORKLOAD_REPOSITORY.AWR_REPORT_TEXT(\n\
    l_dbid     => (SELECT dbid FROM v$database),\n\
    l_inst_num => (SELECT instance_number FROM v$instance),\n\
    l_bid      => (SELECT MAX(snap_id) - 1 FROM dba_hist_snapshot),\n\
    l_eid      => (SELECT MAX(snap_id) FROM dba_hist_snapshot)\n\
  )\n\
);\n"
        .to_string()
}

/// Generate SQL Tuning Advisor task script for a given `SQL_ID`.
pub fn script_sql_tuning_advisor(sql_id: &str) -> String {
    let task = format!("SQLLY_TUNE_{}", sql_id.replace('\'', ""));
    format!(
        "-- Run Oracle SQL Tuning Advisor for SQL_ID = {sql_id} (requires Tuning Pack)\n\
         DECLARE\n\
           l_task VARCHAR2(128);\n\
         BEGIN\n\
           l_task := DBMS_SQLTUNE.CREATE_TUNING_TASK(\n\
             sql_id     => {},\n\
             scope      => DBMS_SQLTUNE.SCOPE_COMPREHENSIVE,\n\
             time_limit => 60,\n\
             task_name  => {}\n\
           );\n\
           DBMS_SQLTUNE.EXECUTE_TUNING_TASK(task_name => l_task);\n\
         END;\n\
         /\n\n\
         SELECT DBMS_SQLTUNE.REPORT_TUNING_TASK({}) AS tuning_report FROM DUAL;\n",
        quote_lit(sql_id),
        quote_lit(&task),
        quote_lit(&task),
    )
}

/// Generate `DBMS_SCHEDULER` job action script (`RUN`, `STOP`, `ENABLE`, `DISABLE`).
pub fn script_scheduler_job_action(owner: &str, job_name: &str, action: &str) -> String {
    let full = format!("{owner}.{job_name}");
    let lit = quote_lit(&full);
    match action.to_ascii_uppercase().as_str() {
        "RUN" => format!(
            "BEGIN\n  DBMS_SCHEDULER.RUN_JOB(job_name => {lit}, use_current_session => FALSE);\nEND;\n/\n"
        ),
        "STOP" => format!(
            "BEGIN\n  DBMS_SCHEDULER.STOP_JOB(job_name => {lit}, force => FALSE);\nEND;\n/\n"
        ),
        "ENABLE" => format!("BEGIN\n  DBMS_SCHEDULER.ENABLE(name => {lit});\nEND;\n/\n"),
        "DISABLE" => {
            format!("BEGIN\n  DBMS_SCHEDULER.DISABLE(name => {lit}, force => FALSE);\nEND;\n/\n")
        }
        _ => format!(
            "-- Create a new DBMS_SCHEDULER job\n\
             BEGIN\n\
               DBMS_SCHEDULER.CREATE_JOB(\n\
                 job_name        => {lit},\n\
                 job_type        => 'PLSQL_BLOCK',\n\
                 job_action      => 'BEGIN NULL; END;',\n\
                 start_date      => SYSTIMESTAMP,\n\
                 repeat_interval => 'FREQ=DAILY;BYHOUR=2;BYMINUTE=0;BYSECOND=0',\n\
                 enabled         => TRUE,\n\
                 comments        => 'Created from SQLLY Oracle Enterprise Studio'\n\
               );\n\
             END;\n\
             /\n"
        ),
    }
}

/// Configuration for generating Data Pump (`expdp`/`impdp` + `DBMS_DATAPUMP`) scripts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataPumpSpec {
    pub export: bool,
    pub directory: String,
    pub dumpfile: String,
    pub logfile: String,
    pub schemas: Vec<String>,
    pub parallel: u32,
    pub compression: bool,
    pub flashback_time_systimestamp: bool,
    pub remap_schema: Option<(String, String)>,
}

/// Generate both `expdp`/`impdp` CLI command and server-side `DBMS_DATAPUMP` PL/SQL script.
pub fn script_datapump(spec: &DataPumpSpec) -> String {
    let tool = if spec.export { "expdp" } else { "impdp" };
    let op = if spec.export { "EXPORT" } else { "IMPORT" };
    let schema_list = if spec.schemas.is_empty() {
        "HR".to_string()
    } else {
        spec.schemas.join(",")
    };
    let mut cli = format!(
        "{tool} user/password@service \\\n  DIRECTORY={} \\\n  DUMPFILE={} \\\n  LOGFILE={} \\\n  SCHEMAS={schema_list} \\\n  PARALLEL={}",
        spec.directory,
        spec.dumpfile,
        spec.logfile,
        spec.parallel.max(1)
    );
    if spec.export && spec.compression {
        cli.push_str(" \\\n  COMPRESSION=ALL");
    }
    if spec.export && spec.flashback_time_systimestamp {
        cli.push_str(" \\\n  FLASHBACK_TIME=SYSTIMESTAMP");
    }
    if !spec.export
        && let Some((from, to)) = &spec.remap_schema
    {
        cli.push_str(&format!(" \\\n  REMAP_SCHEMA={from}:{to}"));
    }

    let in_clause = schema_list
        .split(',')
        .map(|s| quote_lit(s.trim()))
        .collect::<Vec<_>>()
        .join(", ");

    format!(
        "-- =====================================================================\n\
         -- Oracle Data Pump ({op}) CLI Command\n\
         -- =====================================================================\n\
         /*\n{cli}\n*/\n\n\
         -- =====================================================================\n\
         -- Server-Side DBMS_DATAPUMP PL/SQL Block\n\
         -- =====================================================================\n\
         DECLARE\n\
           l_handle NUMBER;\n\
         BEGIN\n\
           l_handle := DBMS_DATAPUMP.OPEN(\n\
             operation => {op_lit},\n\
             job_mode  => 'SCHEMA',\n\
             job_name  => 'SQLLY_DP_' || TO_CHAR(SYSDATE, 'YYYYMMDD_HH24MISS')\n\
           );\n\
           DBMS_DATAPUMP.ADD_FILE(\n\
             handle    => l_handle,\n\
             filename  => {dump_lit},\n\
             directory => {dir_lit},\n\
             filetype  => DBMS_DATAPUMP.KU$_FILE_TYPE_DUMP_FILE\n\
           );\n\
           DBMS_DATAPUMP.ADD_FILE(\n\
             handle    => l_handle,\n\
             filename  => {log_lit},\n\
             directory => {dir_lit},\n\
             filetype  => DBMS_DATAPUMP.KU$_FILE_TYPE_LOG_FILE\n\
           );\n\
           DBMS_DATAPUMP.METADATA_FILTER(\n\
             handle => l_handle,\n\
             name   => 'SCHEMA_EXPR',\n\
             value  => 'IN ({in_clause})'\n\
           );\n\
           DBMS_DATAPUMP.SET_PARALLEL(handle => l_handle, degree => {par});\n\
           DBMS_DATAPUMP.START_JOB(handle => l_handle);\n\
           DBMS_DATAPUMP.DETACH(handle => l_handle);\n\
         END;\n\
         /\n",
        op_lit = quote_lit(op),
        dump_lit = quote_lit(&spec.dumpfile),
        log_lit = quote_lit(&spec.logfile),
        dir_lit = quote_lit(&spec.directory),
        par = spec.parallel.max(1),
    )
}

/// Generate a SQL*Loader `.ctl` control file template for loading CSV data into an Oracle table.
pub fn script_sqlldr_control_file(
    owner: &str,
    table_name: &str,
    columns: &[&str],
    direct_path: bool,
) -> String {
    let cols = if columns.is_empty() {
        "  COL1,\n  COL2,\n  COL3".to_string()
    } else {
        columns
            .iter()
            .map(|c| format!("  {c}"))
            .collect::<Vec<_>>()
            .join(",\n")
    };
    let direct_note = if direct_path { " DIRECT=TRUE" } else { "" };
    format!(
        "-- Oracle SQL*Loader Control File (.ctl) for {owner}.{table_name}\n\
         -- Run with: sqlldr userid=user/password@service control={table_name}.ctl log={table_name}.log{direct_note}\n\
         OPTIONS (SKIP=1, ERRORS=1000, ROWS=5000)\n\
         LOAD DATA\n\
         CHARACTERSET UTF8\n\
         INFILE '{table_name}.csv'\n\
         BADFILE '{table_name}.bad'\n\
         DISCARDFILE '{table_name}.dsc'\n\
         APPEND INTO TABLE {owner}.{table_name}\n\
         FIELDS TERMINATED BY ',' OPTIONALLY ENCLOSED BY '\"'\n\
         TRAILING NULLCOLS\n\
         (\n\
         {cols}\n\
         )\n"
    )
}

/// Generate `FLASHBACK TABLE ... TO BEFORE DROP` or `PURGE RECYCLEBIN` script.
pub fn script_flashback_drop(original_name: &str) -> String {
    format!(
        "-- Restore dropped table from Oracle Recycle Bin\n\
         FLASHBACK TABLE {} TO BEFORE DROP;\n",
        quote_ident(original_name)
    )
}

/// Generate `ALTER PLUGGABLE DATABASE` lifecycle script.
pub fn script_pdb_lifecycle(pdb_name: &str, open: bool) -> String {
    let ident = quote_ident(pdb_name);
    if open {
        format!(
            "-- Open Pluggable Database {pdb_name} and persist state across CDB restarts\n\
             ALTER PLUGGABLE DATABASE {ident} OPEN READ WRITE;\n\
             ALTER PLUGGABLE DATABASE {ident} SAVE STATE;\n"
        )
    } else {
        format!(
            "-- Close Pluggable Database {pdb_name}\n\
             ALTER PLUGGABLE DATABASE {ident} CLOSE IMMEDIATE;\n"
        )
    }
}

/// Generate `ALTER SYSTEM SET` parameter script.
pub fn script_alter_system_parameter(name: &str, value: &str, scope: &str) -> String {
    format!(
        "-- Modify Oracle initialization parameter {name}\n\
         ALTER SYSTEM SET {name} = {value} SCOPE = {scope};\n"
    )
}

// ---------------------------------------------------------------------------
// Enterprise Wave-2 Telemetry SQL Queries (Tabs 10-15)
// ---------------------------------------------------------------------------

const ORACLE_RMAN_BACKUPS_SQL: &str = "\
SELECT session_key, input_type, status,
       TO_CHAR(start_time, 'YYYY-MM-DD HH24:MI:SS') AS start_time,
       TO_CHAR(end_time, 'YYYY-MM-DD HH24:MI:SS') AS end_time,
       time_taken_display,
       ROUND(input_bytes / 1048576, 1) AS input_mb,
       ROUND(output_bytes / 1048576, 1) AS output_mb,
       ROUND(compression_ratio, 2) AS comp_ratio,
       output_device_type
  FROM v$rman_backup_job_details
 ORDER BY start_time DESC
 FETCH FIRST 100 ROWS ONLY";

const ORACLE_ARCHIVE_LOG_RATE_SQL: &str = "\
SELECT TO_CHAR(TRUNC(first_time, 'HH24'), 'YYYY-MM-DD HH24:00') AS hour_bucket,
       COUNT(*) AS log_switches,
       ROUND(SUM(blocks * block_size) / 1048576, 1) AS archive_mb
  FROM v$archived_log
 WHERE first_time >= SYSDATE - 2
   AND dest_id = 1
 GROUP BY TRUNC(first_time, 'HH24')
 ORDER BY TRUNC(first_time, 'HH24') DESC";

const ORACLE_RESTORE_POINTS_SQL: &str = "\
SELECT name, scn, guarantee_flashback_database AS guaranteed,
       TO_CHAR(time, 'YYYY-MM-DD HH24:MI:SS') AS created_at,
       ROUND(storage_size / 1048576, 1) AS storage_mb,
       pdb_incarnation#
  FROM v$restore_point
 ORDER BY scn DESC";

const ORACLE_FRA_BREAKDOWN_SQL: &str = "\
SELECT file_type,
       percent_space_used,
       percent_space_reclaimable,
       number_of_files
  FROM v$flash_recovery_area_usage
 ORDER BY percent_space_used DESC";

const ORACLE_DATAGUARD_STATS_SQL: &str = "\
SELECT name, value, unit, time_computed, datum_time
  FROM v$dataguard_stats
 ORDER BY name";

const ORACLE_MANAGED_STANDBY_SQL: &str = "\
SELECT process, pid, status, client_process, thread#, sequence#, block#, blocks
  FROM v$managed_standby
 ORDER BY process, thread#";

const ORACLE_RAC_INSTANCES_SQL: &str = "\
SELECT inst_id, instance_name, host_name, version, status,
       database_status, instance_role,
       TO_CHAR(startup_time, 'YYYY-MM-DD HH24:MI:SS') AS startup_time
  FROM gv$instance
 ORDER BY inst_id";

const ORACLE_RAC_GC_WAITS_SQL: &str = "\
SELECT inst_id, event, total_waits,
       ROUND(time_waited_micro / 1000, 1) AS time_waited_ms,
       ROUND(average_wait * 10, 2) AS avg_wait_ms
  FROM gv$system_event
 WHERE event LIKE 'gc %'
 ORDER BY time_waited_micro DESC
 FETCH FIRST 100 ROWS ONLY";

const ORACLE_UNIFIED_AUDIT_SQL: &str = "\
SELECT TO_CHAR(event_timestamp, 'YYYY-MM-DD HH24:MI:SS') AS event_time,
       dbusername, os_username, userhost, action_name,
       object_schema, object_name, return_code, unified_audit_policies
  FROM unified_audit_trail
 ORDER BY event_timestamp DESC
 FETCH FIRST 200 ROWS ONLY";

const ORACLE_USER_PROFILES_SQL: &str = "\
SELECT username, account_status, profile, default_tablespace,
       TO_CHAR(expiry_date, 'YYYY-MM-DD') AS expiry_date,
       TO_CHAR(lock_date, 'YYYY-MM-DD') AS lock_date,
       TO_CHAR(last_login, 'YYYY-MM-DD HH24:MI') AS last_login,
       oracle_maintained
  FROM dba_users
 ORDER BY CASE WHEN account_status = 'OPEN' THEN 0 ELSE 1 END, username";

const ORACLE_VPD_POLICIES_SQL: &str = "\
SELECT object_owner, object_name, policy_group, policy_name,
       pf_owner, package, function, enable,
       sel, ins, upd, del, policy_type
  FROM dba_policies
 ORDER BY object_owner, object_name, policy_name";

const ORACLE_TDE_ENCRYPTION_SQL: &str = "\
SELECT wrl_type, wrl_parameter, status, wallet_type, wallet_order, keystore_mode
  FROM v$encryption_wallet
 ORDER BY con_id, wrl_type";

const ORACLE_TABLE_PARTITIONS_SQL: &str = "\
SELECT table_owner, table_name, partition_name, tablespace_name,
       num_rows, blocks, compression, compress_for,
       TO_CHAR(last_analyzed, 'YYYY-MM-DD HH24:MI') AS last_analyzed
  FROM dba_tab_partitions
 WHERE table_owner NOT IN ('SYS','SYSTEM','AUDSYS','XDB','MDSYS','CTXSYS')
 ORDER BY table_owner, table_name, partition_position
 FETCH FIRST 300 ROWS ONLY";

const ORACLE_INDEX_PARTITIONS_SQL: &str = "\
SELECT index_owner, index_name, partition_name, status, tablespace_name,
       leaf_blocks, distinct_keys,
       TO_CHAR(last_analyzed, 'YYYY-MM-DD HH24:MI') AS last_analyzed
  FROM dba_ind_partitions
 WHERE index_owner NOT IN ('SYS','SYSTEM','AUDSYS','XDB','MDSYS','CTXSYS')
 ORDER BY CASE WHEN status = 'UNUSABLE' THEN 0 ELSE 1 END, index_owner, index_name
 FETCH FIRST 300 ROWS ONLY";

const ORACLE_MVIEWS_SQL: &str = "\
SELECT owner, mview_name, refresh_mode, refresh_method, build_mode,
       staleness, compile_state,
       TO_CHAR(last_refresh_date, 'YYYY-MM-DD HH24:MI:SS') AS last_refresh_date
  FROM dba_mviews
 ORDER BY CASE WHEN staleness <> 'FRESH' THEN 0 ELSE 1 END, owner, mview_name";

const ORACLE_MVIEW_LOGS_SQL: &str = "\
SELECT log_owner, master, log_table, rowids, primary_key,
       filter_columns, include_new_values, purge_asynchronous
  FROM dba_mview_logs
 ORDER BY log_owner, master";

const ORACLE_HPROF_RUNS_SQL: &str = "\
SELECT runid,
       TO_CHAR(run_timestamp, 'YYYY-MM-DD HH24:MI:SS') AS run_timestamp,
       total_elapsed_time,
       run_comment
  FROM dbmshp_runs
 ORDER BY runid DESC
 FETCH FIRST 50 ROWS ONLY";

const ORACLE_HPROF_HOT_FUNCTIONS_SQL: &str = "\
SELECT runid, owner, module, function, line#,
       calls, subtree_elapsed_time, function_elapsed_time
  FROM dbmshp_function_info
 ORDER BY function_elapsed_time DESC
 FETCH FIRST 100 ROWS ONLY";

const ORACLE_UTPLSQL_SUITES_SQL: &str = "\
SELECT owner, name AS package_name, line, TRIM(text) AS suite_annotation
  FROM all_source
 WHERE type = 'PACKAGE'
   AND UPPER(text) LIKE '%--%SUITE%'
 ORDER BY owner, name, line";

const ORACLE_PLSQL_SETTINGS_SQL: &str = "\
SELECT owner, name, type, plsql_optimize_level, plsql_code_type,
       plsql_debug, plsql_warnings, nls_length_semantics
  FROM all_plsql_object_settings
 WHERE owner NOT IN ('SYS','SYSTEM','PUBLIC','XDB','MDSYS','CTXSYS','ORDSYS')
 ORDER BY owner, type, name
 FETCH FIRST 300 ROWS ONLY";

const ORACLE_AQ_QUEUES_SQL: &str = "\
SELECT owner, name AS queue_name, queue_table, queue_type,
       enqueue_enabled, dequeue_enabled, max_retries, retry_delay, retention
  FROM dba_queues
 WHERE owner NOT IN ('SYS','SYSTEM','GSMADMIN_INTERNAL')
 ORDER BY owner, name";

const ORACLE_RESOURCE_PLANS_SQL: &str = "\
SELECT plan, num_plan_directives, cpu_method, status, mandatory, comments
  FROM dba_rsrc_plans
 ORDER BY plan";

const ORACLE_FLASHBACK_UNDO_SQL: &str = "\
SELECT TO_CHAR(begin_time, 'YYYY-MM-DD HH24:MI') AS begin_time,
       TO_CHAR(end_time, 'YYYY-MM-DD HH24:MI') AS end_time,
       undoblks, txncount, maxquerylen,
       ssolderrcnt AS ora_01555_errors,
       nospaceerrcnt AS no_space_errors,
       tuned_undoretention
  FROM v$undostat
 ORDER BY begin_time DESC
 FETCH FIRST 72 ROWS ONLY";

const ORACLE_REDO_LOG_HISTORY_SQL: &str = "\
SELECT thread#, sequence#, first_change#,
       TO_CHAR(first_time, 'YYYY-MM-DD HH24:MI:SS') AS first_time,
       next_change#
  FROM v$log_history
 ORDER BY first_time DESC
 FETCH FIRST 150 ROWS ONLY";

const ORACLE_ALERT_LOG_SQL: &str = "\
SELECT TO_CHAR(originating_timestamp, 'YYYY-MM-DD HH24:MI:SS') AS alert_time,
       message_level,
       message_type,
       TRIM(message_text) AS message_text
  FROM v$diag_alert_ext
 WHERE originating_timestamp >= SYSTIMESTAMP - INTERVAL '3' DAY
   AND (message_text LIKE 'ORA-%' OR message_level <= 8)
 ORDER BY originating_timestamp DESC
 FETCH FIRST 200 ROWS ONLY";

const ORACLE_UNINDEXED_FKS_SQL: &str = "\
SELECT c.owner, c.table_name, c.constraint_name,
       LISTAGG(cc.column_name, ', ') WITHIN GROUP (ORDER BY cc.position) AS fk_columns
  FROM dba_constraints c
  JOIN dba_cons_columns cc
    ON cc.owner = c.owner AND cc.constraint_name = c.constraint_name
 WHERE c.constraint_type = 'R'
   AND c.owner NOT IN ('SYS','SYSTEM','AUDSYS','XDB','MDSYS','CTXSYS','ORDSYS','WMSYS')
   AND NOT EXISTS (
       SELECT 1
         FROM dba_ind_columns ic
        WHERE ic.table_owner = c.owner
          AND ic.table_name = c.table_name
          AND ic.column_name = cc.column_name
          AND ic.column_position = cc.position
   )
 GROUP BY c.owner, c.table_name, c.constraint_name
 ORDER BY c.owner, c.table_name
 FETCH FIRST 200 ROWS ONLY";

const ORACLE_SEQUENCE_EXHAUSTION_SQL: &str = "\
SELECT sequence_owner, sequence_name, min_value, max_value, increment_by,
       last_number, cycle_flag,
       ROUND((last_number / NULLIF(max_value, 0)) * 100, 2) AS pct_used
  FROM dba_sequences
 WHERE sequence_owner NOT IN ('SYS','SYSTEM','AUDSYS','XDB','MDSYS','CTXSYS','ORDSYS')
   AND cycle_flag = 'N'
   AND max_value > 0
 ORDER BY (last_number / NULLIF(max_value, 0)) DESC
 FETCH FIRST 100 ROWS ONLY";

const ORACLE_TABLESPACE_HWM_SQL: &str = "\
SELECT f.tablespace_name, f.file_id, f.file_name,
       ROUND(f.bytes / 1048576, 1) AS current_mb,
       ROUND(NVL(e.hwm_bytes, 0) / 1048576, 1) AS hwm_mb,
       ROUND((f.bytes - NVL(e.hwm_bytes, 0)) / 1048576, 1) AS reclaimable_mb
  FROM dba_data_files f
  LEFT JOIN (
       SELECT file_id, MAX((block_id + blocks) * 8192) AS hwm_bytes
         FROM dba_extents
        GROUP BY file_id
  ) e ON e.file_id = f.file_id
 ORDER BY (f.bytes - NVL(e.hwm_bytes, 0)) DESC
 FETCH FIRST 100 ROWS ONLY";

const ORACLE_TRACE_FILES_SQL: &str = "\
SELECT trace_filename,
       TO_CHAR(change_time, 'YYYY-MM-DD HH24:MI:SS') AS modified_at,
       con_id
  FROM v$diag_trace_file
 ORDER BY change_time DESC
 FETCH FIRST 100 ROWS ONLY";

const ORACLE_SHARED_POOL_PINNED_SQL: &str = "\
SELECT owner, name, type, sharable_mem, loads, executions, kept
  FROM v$db_object_cache
 WHERE type IN ('PACKAGE','PACKAGE BODY','PROCEDURE','FUNCTION','TRIGGER')
   AND owner NOT IN ('SYS','SYSTEM')
 ORDER BY CASE WHEN kept = 'YES' THEN 0 ELSE 1 END, sharable_mem DESC
 FETCH FIRST 150 ROWS ONLY";

// ---------------------------------------------------------------------------
// Enterprise Wave-2 Script-First Action Generators
// ---------------------------------------------------------------------------

/// Generate an RMAN Level 0/1 incremental backup & crosscheck script.
pub fn script_rman_backup(level: u8) -> String {
    format!(
        "-- Run in RMAN (rman target /)\n\
         RUN {{\n\
           ALLOCATE CHANNEL c1 DEVICE TYPE DISK;\n\
           BACKUP AS COMPRESSED BACKUPSET INCREMENTAL LEVEL {level} DATABASE PLUS ARCHIVELOG DELETE INPUT;\n\
           CROSSCHECK BACKUP;\n\
           CROSSCHECK ARCHIVELOG ALL;\n\
           DELETE NOPROMPT OBSOLETE;\n\
           RELEASE CHANNEL c1;\n\
         }}\n"
    )
}

/// Generate a Guaranteed Restore Point creation & rollback script.
pub fn script_restore_point(name: &str) -> String {
    let ident = quote_ident(name);
    format!(
        "-- Create Guaranteed Restore Point before risky deployment / upgrade\n\
         CREATE RESTORE POINT {ident} GUARANTEE FLASHBACK DATABASE;\n\n\
         -- Inspect active restore points:\n\
         SELECT name, scn, guarantee_flashback_database, time FROM v$restore_point;\n\n\
         -- Drop when deployment is verified (frees FRA space):\n\
         -- DROP RESTORE POINT {ident};\n"
    )
}

/// Generate a Data Guard DGMGRL health check & switchover runbook.
pub fn script_dataguard_switchover(standby_db: &str) -> String {
    format!(
        "-- Data Guard Broker (dgmgrl sys@primary) switchover runbook\n\
         -- SHOW CONFIGURATION VERBOSE;\n\
         -- VALIDATE DATABASE VERBOSE '{standby_db}';\n\
         -- SWITCHOVER TO '{standby_db}';\n\n\
         -- SQL*Plus Managed Recovery commands (run on standby):\n\
         -- ALTER DATABASE RECOVER MANAGED STANDBY DATABASE USING CURRENT LOGFILE DISCONNECT FROM SESSION;\n\
         -- ALTER DATABASE RECOVER MANAGED STANDBY DATABASE CANCEL;\n\
         SELECT name, value, unit, time_computed FROM v$dataguard_stats;\n"
    )
}

/// Generate a Unified Audit Policy & TDE Keystore inspection script.
pub fn script_unified_audit_policy(policy_name: &str, schema: &str) -> String {
    let pol = quote_ident(policy_name);
    let sch = quote_ident(schema);
    format!(
        "-- Create & enable Oracle Unified Audit Policy for privileged / DDL activity\n\
         CREATE AUDIT POLICY {pol}\n\
           ACTIONS CREATE TABLE, ALTER TABLE, DROP TABLE, GRANT, REVOKE;\n\
         AUDIT POLICY {pol} BY {sch};\n\n\
         -- Inspect active unified audit policies:\n\
         SELECT * FROM audit_unified_enabled_policies WHERE policy_name = UPPER('{policy_name}');\n"
    )
}

/// Generate a VPD (`DBMS_RLS.ADD_POLICY`) row-level security script.
pub fn script_vpd_policy(owner: &str, table: &str, policy_name: &str) -> String {
    format!(
        "-- Attach Virtual Private Database (VPD) row-level security policy\n\
         BEGIN\n\
           DBMS_RLS.ADD_POLICY(\n\
             object_schema   => '{owner}',\n\
             object_name     => '{table}',\n\
             policy_name     => '{policy_name}',\n\
             function_schema => '{owner}',\n\
             policy_function => 'TENANT_PREDICATE_FN',\n\
             statement_types => 'SELECT,INSERT,UPDATE,DELETE'\n\
           );\n\
         END;\n\
         /\n"
    )
}

/// Generate partition maintenance & online index partition rebuild script.
pub fn script_partition_maintenance(owner: &str, table: &str, partition: &str) -> String {
    let q_owner = quote_ident(owner);
    let q_table = quote_ident(table);
    let q_part = quote_ident(partition);
    format!(
        "-- Partition maintenance template for {owner}.{table} ({partition})\n\
         -- 1. Move / compress partition online (12.2+):\n\
         -- ALTER TABLE {q_owner}.{q_table} MOVE PARTITION {q_part} ROW STORE COMPRESS ADVANCED ONLINE UPDATE INDEXES;\n\n\
         -- 2. Truncate or drop old partition while keeping global indexes usable:\n\
         -- ALTER TABLE {q_owner}.{q_table} TRUNCATE PARTITION {q_part} UPDATE GLOBAL INDEXES;\n\n\
         -- 3. Rebuild any UNUSABLE index partitions online:\n\
         SELECT 'ALTER INDEX ' || index_owner || '.' || index_name || ' REBUILD PARTITION ' || partition_name || ' ONLINE;' AS rebuild_ddl\n\
           FROM dba_ind_partitions\n\
          WHERE status = 'UNUSABLE';\n"
    )
}

/// Generate a Materialized View refresh (`DBMS_MVIEW.REFRESH`) script.
pub fn script_refresh_mview(owner: &str, mview_name: &str) -> String {
    format!(
        "-- Refresh Materialized View {owner}.{mview_name}\n\
         BEGIN\n\
           DBMS_MVIEW.REFRESH(\n\
             list           => '{owner}.{mview_name}',\n\
             method         => '?', -- '?' = Force (Fast if possible, else Complete)\n\
             atomic_refresh => FALSE\n\
           );\n\
         END;\n\
         /\n"
    )
}

/// Generate a `DBMS_HPROF` Hierarchical PL/SQL Profiler run & analysis script.
pub fn script_hprof_profile(directory: &str, trace_file: &str) -> String {
    format!(
        "-- Profile PL/SQL execution with Oracle Hierarchical Profiler (DBMS_HPROF)\n\
         DECLARE\n\
           l_runid NUMBER;\n\
         BEGIN\n\
           DBMS_HPROF.START_PROFILING(location => '{directory}', filename => '{trace_file}');\n\
           -- TODO: Call your PL/SQL procedure/package here:\n\
           NULL;\n\
           DBMS_HPROF.STOP_PROFILING;\n\
           l_runid := DBMS_HPROF.ANALYZE(\n\
             location    => '{directory}',\n\
             filename    => '{trace_file}',\n\
             run_comment => 'SQLly Enterprise Profiler Run'\n\
           );\n\
           DBMS_OUTPUT.PUT_LINE('DBMS_HPROF run_id = ' || l_runid);\n\
         END;\n\
         /\n"
    )
}

/// Generate a `utPLSQL` unit test runner & starter suite package.
pub fn script_utplsql_run_and_scaffold(schema: &str) -> String {
    format!(
        "-- Run utPLSQL test suites for schema {schema}\n\
         SET SERVEROUTPUT ON;\n\
         EXEC ut.run('{schema}');\n\n\
         -- Starter utPLSQL test package template:\n\
         /*\n\
         CREATE OR REPLACE PACKAGE {schema}.ut_sample_suite AS\n\
           --%suite(Sample Business Logic Suite)\n\
           --%test(Verify calculation returns expected result)\n\
           PROCEDURE test_calculation;\n\
         END ut_sample_suite;\n\
         /\n\
         CREATE OR REPLACE PACKAGE BODY {schema}.ut_sample_suite AS\n\
           PROCEDURE test_calculation IS\n\
           BEGIN\n\
             ut.expect(2 + 2).to_equal(4);\n\
           END;\n\
         END ut_sample_suite;\n\
         /\n\
         */\n"
    )
}

/// Generate an Oracle Flashback Query (`AS OF TIMESTAMP` / `VERSIONS BETWEEN`) script.
pub fn script_flashback_query(owner: &str, table: &str, minutes_ago: u32) -> String {
    let q_owner = quote_ident(owner);
    let q_table = quote_ident(table);
    format!(
        "-- Oracle Flashback Query ({minutes_ago} minutes ago)\n\
         SELECT *\n\
           FROM {q_owner}.{q_table} AS OF TIMESTAMP (SYSTIMESTAMP - INTERVAL '{minutes_ago}' MINUTE)\n\
          FETCH FIRST 100 ROWS ONLY;\n\n\
         -- Flashback Version Query (audit row-level history):\n\
         SELECT versions_startscn, versions_endscn, versions_operation, t.*\n\
           FROM {q_owner}.{q_table}\n\
                VERSIONS BETWEEN TIMESTAMP (SYSTIMESTAMP - INTERVAL '{minutes_ago}' MINUTE) AND SYSTIMESTAMP t\n\
          FETCH FIRST 100 ROWS ONLY;\n\n\
         -- Flashback Table recovery (requires ALTER TABLE ... ENABLE ROW MOVEMENT):\n\
         -- FLASHBACK TABLE {q_owner}.{q_table} TO TIMESTAMP (SYSTIMESTAMP - INTERVAL '{minutes_ago}' MINUTE);\n"
    )
}

/// Generate a `DBMS_METADATA` Full Schema DDL Export script (Toad "Generate Schema Script" equivalent).
pub fn script_dbms_metadata_schema_export(schema: &str) -> String {
    format!(
        "-- Full Schema DDL Export via DBMS_METADATA for {schema}\n\
         BEGIN\n\
           DBMS_METADATA.SET_TRANSFORM_PARAM(DBMS_METADATA.SESSION_TRANSFORM, 'SQLTERMINATOR', TRUE);\n\
           DBMS_METADATA.SET_TRANSFORM_PARAM(DBMS_METADATA.SESSION_TRANSFORM, 'PRETTY', TRUE);\n\
           DBMS_METADATA.SET_TRANSFORM_PARAM(DBMS_METADATA.SESSION_TRANSFORM, 'STORAGE', FALSE);\n\
           DBMS_METADATA.SET_TRANSFORM_PARAM(DBMS_METADATA.SESSION_TRANSFORM, 'SEGMENT_ATTRIBUTES', FALSE);\n\
         END;\n\
         /\n\n\
         SELECT object_type, object_name,\n\
                DBMS_METADATA.GET_DDL(\n\
                  CASE object_type\n\
                    WHEN 'PACKAGE' THEN 'PACKAGE_SPEC'\n\
                    WHEN 'PACKAGE BODY' THEN 'PACKAGE_BODY'\n\
                    WHEN 'TYPE' THEN 'TYPE_SPEC'\n\
                    WHEN 'TYPE BODY' THEN 'TYPE_BODY'\n\
                    ELSE object_type\n\
                  END,\n\
                  object_name,\n\
                  owner\n\
                ) AS ddl_clob\n\
           FROM all_objects\n\
          WHERE owner = UPPER('{schema}')\n\
            AND object_type IN ('TABLE','VIEW','MATERIALIZED VIEW','INDEX','SEQUENCE','SYNONYM','TRIGGER','FUNCTION','PROCEDURE','PACKAGE','PACKAGE BODY','TYPE')\n\
          ORDER BY object_type, object_name;\n"
    )
}

/// Generate an AWR Diff Report + SQL Plan Management (SPM) Baseline Evolution script.
pub fn script_awr_diff_and_spm_evolve() -> String {
    "-- 1. AWR Period Comparison (Diff) Report (replace snapshot IDs from AWR Snapshots view)\n\
     SELECT output\n\
       FROM TABLE(DBMS_WORKLOAD_REPOSITORY.AWR_DIFF_REPORT_TEXT(\n\
         dbid1 => (SELECT dbid FROM v$database), inst_num1 => 1, bid1 => 100, eid1 => 101,\n\
         dbid2 => (SELECT dbid FROM v$database), inst_num2 => 1, bid2 => 102, eid2 => 103\n\
       ));\n\n\
     -- 2. Evolve unaccepted SQL Plan Baselines (DBMS_SPM)\n\
     SET SERVEROUTPUT ON;\n\
     DECLARE\n\
       l_report CLOB;\n\
     BEGIN\n\
       l_report := DBMS_SPM.EVOLVE_SQL_PLAN_BASELINE(verify => 'YES', commit => 'NO');\n\
       DBMS_OUTPUT.PUT_LINE(SUBSTR(l_report, 1, 32000));\n\
     END;\n\
     /\n"
    .to_string()
}

/// Generate a `DBMS_LOGMNR` LogMiner session script for mining redo / archive logs.
pub fn script_logminer_session(hours_back: u32) -> String {
    format!(
        "-- Mine Oracle redo / archive logs for the last {hours_back} hour(s) via DBMS_LOGMNR\n\
         BEGIN\n\
           DBMS_LOGMNR.START_LOGMNR(\n\
             starttime => SYSDATE - ({hours_back} / 24),\n\
             endtime   => SYSDATE,\n\
             options   => DBMS_LOGMNR.DICT_FROM_ONLINE_CATALOG\n\
                        + DBMS_LOGMNR.CONTINUOUS_MINE\n\
                        + DBMS_LOGMNR.COMMITTED_DATA_ONLY\n\
           );\n\
         END;\n\
         /\n\n\
         SELECT TO_CHAR(timestamp, 'YYYY-MM-DD HH24:MI:SS') AS change_time,\n\
                username, seg_owner, table_name, operation, sql_redo, sql_undo\n\
           FROM v$logmnr_contents\n\
          WHERE seg_owner NOT IN ('SYS','SYSTEM')\n\
          FETCH FIRST 200 ROWS ONLY;\n\n\
         -- Always end the LogMiner session when done:\n\
         -- EXEC DBMS_LOGMNR.END_LOGMNR;\n"
    )
}

/// Generate a `DBMS_SHARED_POOL.KEEP` script to pin a hot package in the SGA.
pub fn script_pin_shared_pool_object(owner: &str, name: &str) -> String {
    format!(
        "-- Pin hot PL/SQL package {owner}.{name} in Shared Pool (prevents ORA-04031 / reload churn)\n\
         BEGIN\n\
           DBMS_SHARED_POOL.KEEP('{owner}.{name}', 'P');\n\
         END;\n\
         /\n"
    )
}

/// Generate a Segment Advisor (`DBMS_ADVISOR`) shrink-space analysis script.
pub fn script_segment_advisor(owner: &str, table: &str) -> String {
    format!(
        "-- Run Oracle Segment Advisor on {owner}.{table} to estimate reclaimable space\n\
         DECLARE\n\
           l_obj_id NUMBER;\n\
         BEGIN\n\
           DBMS_ADVISOR.CREATE_TASK(advisor_name => 'Segment Advisor', task_name => 'SQLLY_SEG_ADV');\n\
           DBMS_ADVISOR.CREATE_OBJECT(\n\
             task_name   => 'SQLLY_SEG_ADV',\n\
             object_type => 'TABLE',\n\
             attr1       => '{owner}',\n\
             attr2       => '{table}',\n\
             attr3       => NULL, attr4 => NULL, attr5 => NULL,\n\
             object_id   => l_obj_id\n\
           );\n\
           DBMS_ADVISOR.EXECUTE_TASK('SQLLY_SEG_ADV');\n\
         END;\n\
         /\n\
         SELECT segment_owner, segment_name, allocated_space, used_space, reclaimable_space, recommendations\n\
           FROM TABLE(DBMS_SPACE.ASA_RECOMMENDATIONS('FALSE', 'FALSE', 'FALSE'))\n\
          WHERE segment_owner = UPPER('{owner}');\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_tab_has_nonempty_subviews_and_queries() {
        for tab in OracleStudioTab::ALL {
            let subviews = tab.subviews();
            assert!(!subviews.is_empty(), "{tab:?} has no subviews");
            for sv in subviews {
                match sv.query_sql() {
                    Some(sql) => assert!(!sql.trim().is_empty(), "{sv:?} query is empty"),
                    None => assert_eq!(*sv, OracleStudioSubView::TraceAnalyzer),
                }
                assert!(!sv.i18n_key().is_empty());
            }
        }
    }

    #[test]
    fn source_queries_escape_names_and_pick_the_right_units() {
        let package = plsql_source_sql("O'NEIL", "PACKAGE", "P");
        assert!(package.contains("owner = 'O''NEIL'"));
        assert!(package.contains("type IN ('PACKAGE', 'PACKAGE BODY')"));
        assert!(plsql_source_sql("A", "FUNCTION", "F").contains("type IN ('FUNCTION')"));
        let packaged = plsql_arguments_sql("A", Some("P"), "F", Some(2));
        assert!(packaged.contains("package_name = 'P'") && packaged.contains("overload = '2'"));
        let standalone = plsql_arguments_sql("A", None, "F", None);
        assert!(standalone.contains("package_name IS NULL"));
        assert!(standalone.contains("overload IS NULL"));
    }

    #[test]
    fn generates_valid_dba_scripts() {
        let kill = script_kill_session(42, 9912, true);
        assert!(kill.contains("ALTER SYSTEM KILL SESSION '42,9912' IMMEDIATE;"));

        let trace = script_session_trace(42, 9912, true);
        assert!(trace.contains("DBMS_MONITOR.SESSION_TRACE_ENABLE"));

        let compile = script_compile_object("HR", "PACKAGE BODY", "EMP_PKG");
        assert_eq!(compile, "ALTER PACKAGE \"HR\".\"EMP_PKG\" COMPILE BODY;\n");

        let stats = script_gather_table_stats("HR", "EMPLOYEES");
        assert!(stats.contains("DBMS_STATS.GATHER_TABLE_STATS"));

        let dp = script_datapump(&DataPumpSpec {
            export: true,
            directory: "DATA_PUMP_DIR".into(),
            dumpfile: "hr_%U.dmp".into(),
            logfile: "hr_exp.log".into(),
            schemas: vec!["HR".into()],
            parallel: 4,
            compression: true,
            flashback_time_systimestamp: true,
            remap_schema: None,
        });
        assert!(dp.contains("expdp"));
        assert!(dp.contains("DBMS_DATAPUMP.OPEN"));
        assert!(dp.contains("COMPRESSION=ALL"));

        let ctl = script_sqlldr_control_file("HR", "EMPLOYEES", &["EMP_ID", "NAME"], true);
        assert!(ctl.contains("LOAD DATA"));
        assert!(ctl.contains("DIRECT=TRUE"));
        assert!(ctl.contains("EMP_ID"));
    }
}
