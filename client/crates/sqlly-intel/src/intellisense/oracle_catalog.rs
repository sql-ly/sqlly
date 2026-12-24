//! Built-in Oracle Database completion catalog:
//! - Standard PL/SQL packages (`DBMS_*`, `UTL_*`, `APEX_*`, `OWA_*`) and members
//! - Data dictionary & dynamic performance views (`V$*`, `GV$*`, `DBA_*`, `ALL_*`, `USER_*`, `CDB_*`)
//! - Optimizer hints inside `/*+ ... */` and `--+ ...` comments
//! - PL/SQL predefined exceptions and `%` attributes
//!
//! Pure static tables — zero I/O, zero allocations at lookup time.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OraclePackageMember {
    pub name: &'static str,
    pub signature: &'static str,
    pub summary: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OraclePackageSpec {
    pub name: &'static str,
    pub summary: &'static str,
    pub members: &'static [OraclePackageMember],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OracleDictView {
    pub name: &'static str,
    pub category: &'static str,
    pub summary: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OracleOptimizerHint {
    pub name: &'static str,
    pub syntax: &'static str,
    pub summary: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlsqlExceptionSpec {
    pub name: &'static str,
    pub ora_code: &'static str,
    pub summary: &'static str,
}

pub const ORACLE_PACKAGES: &[OraclePackageSpec] = &[
    OraclePackageSpec {
        name: "DBMS_OUTPUT",
        summary: "Send text messages from PL/SQL blocks, procedures, and triggers.",
        members: &[
            OraclePackageMember {
                name: "PUT_LINE",
                signature: "PUT_LINE(a IN VARCHAR2)",
                summary: "Append a line of text to the session output buffer.",
            },
            OraclePackageMember {
                name: "PUT",
                signature: "PUT(a IN VARCHAR2)",
                summary: "Append text without a newline to the output buffer.",
            },
            OraclePackageMember {
                name: "NEW_LINE",
                signature: "NEW_LINE",
                summary: "Terminate the current line in the output buffer.",
            },
            OraclePackageMember {
                name: "ENABLE",
                signature: "ENABLE(buffer_size IN INTEGER DEFAULT 20000)",
                summary: "Enable DBMS_OUTPUT buffering (NULL for unlimited).",
            },
            OraclePackageMember {
                name: "DISABLE",
                signature: "DISABLE",
                summary: "Disable DBMS_OUTPUT and purge buffered lines.",
            },
            OraclePackageMember {
                name: "GET_LINE",
                signature: "GET_LINE(line OUT VARCHAR2, status OUT INTEGER)",
                summary: "Retrieve one line from the output buffer.",
            },
            OraclePackageMember {
                name: "GET_LINES",
                signature: "GET_LINES(lines OUT CHARARR, numlines IN OUT INTEGER)",
                summary: "Retrieve an array of lines from the output buffer.",
            },
        ],
    },
    OraclePackageSpec {
        name: "DBMS_SQL",
        summary: "Dynamic SQL execution, describe, and implicit cursor results.",
        members: &[
            OraclePackageMember {
                name: "OPEN_CURSOR",
                signature: "OPEN_CURSOR RETURN INTEGER",
                summary: "Open a new dynamic SQL cursor handle.",
            },
            OraclePackageMember {
                name: "PARSE",
                signature: "PARSE(c IN INTEGER, statement IN VARCHAR2, language_flag IN INTEGER)",
                summary: "Parse a dynamic SQL or PL/SQL statement.",
            },
            OraclePackageMember {
                name: "BIND_VARIABLE",
                signature: "BIND_VARIABLE(c IN INTEGER, name IN VARCHAR2, value IN ...)",
                summary: "Bind a value to a placeholder in a dynamic cursor.",
            },
            OraclePackageMember {
                name: "EXECUTE",
                signature: "EXECUTE(c IN INTEGER) RETURN INTEGER",
                summary: "Execute a parsed dynamic SQL cursor.",
            },
            OraclePackageMember {
                name: "FETCH_ROWS",
                signature: "FETCH_ROWS(c IN INTEGER) RETURN INTEGER",
                summary: "Fetch the next row from a dynamic query cursor.",
            },
            OraclePackageMember {
                name: "CLOSE_CURSOR",
                signature: "CLOSE_CURSOR(c IN OUT INTEGER)",
                summary: "Close a dynamic SQL cursor and release resources.",
            },
            OraclePackageMember {
                name: "RETURN_RESULT",
                signature: "RETURN_RESULT(rc IN OUT SYS_REFCURSOR, to_client IN BOOLEAN DEFAULT TRUE)",
                summary: "Return an implicit REF CURSOR result set to the client.",
            },
            OraclePackageMember {
                name: "TO_REFCURSOR",
                signature: "TO_REFCURSOR(cursor_number IN OUT INTEGER) RETURN SYS_REFCURSOR",
                summary: "Convert a DBMS_SQL cursor number into a SYS_REFCURSOR.",
            },
        ],
    },
    OraclePackageSpec {
        name: "DBMS_METADATA",
        summary: "Extract complete DDL and XML definitions for database objects.",
        members: &[
            OraclePackageMember {
                name: "GET_DDL",
                signature: "GET_DDL(object_type IN VARCHAR2, name IN VARCHAR2, schema IN VARCHAR2 DEFAULT NULL) RETURN CLOB",
                summary: "Return the CREATE DDL for a database object.",
            },
            OraclePackageMember {
                name: "GET_DEPENDENT_DDL",
                signature: "GET_DEPENDENT_DDL(object_type IN VARCHAR2, base_object_name IN VARCHAR2, base_object_schema IN VARCHAR2 DEFAULT NULL) RETURN CLOB",
                summary: "Return DDL for dependent objects (indexes, grants, triggers).",
            },
            OraclePackageMember {
                name: "GET_GRANTED_DDL",
                signature: "GET_GRANTED_DDL(object_type IN VARCHAR2, grantee IN VARCHAR2 DEFAULT NULL) RETURN CLOB",
                summary: "Return GRANT DDL for a user or role.",
            },
            OraclePackageMember {
                name: "SET_TRANSFORM_PARAM",
                signature: "SET_TRANSFORM_PARAM(transform_handle IN NUMBER, name IN VARCHAR2, value IN BOOLEAN|VARCHAR2)",
                summary: "Configure DDL output options (STORAGE, SEGMENT_ATTRIBUTES, SQLTERMINATOR, PRETTY).",
            },
        ],
    },
    OraclePackageSpec {
        name: "DBMS_STATS",
        summary: "Gather, lock, export, and manage CBO optimizer statistics.",
        members: &[
            OraclePackageMember {
                name: "GATHER_TABLE_STATS",
                signature: "GATHER_TABLE_STATS(ownname IN VARCHAR2, tabname IN VARCHAR2, estimate_percent IN NUMBER DEFAULT AUTO_SAMPLE_SIZE, cascade IN BOOLEAN DEFAULT AUTO_CASCADE)",
                summary: "Gather optimizer statistics for a table and its indexes.",
            },
            OraclePackageMember {
                name: "GATHER_SCHEMA_STATS",
                signature: "GATHER_SCHEMA_STATS(ownname IN VARCHAR2, options IN VARCHAR2 DEFAULT 'GATHER')",
                summary: "Gather statistics for all objects in a schema.",
            },
            OraclePackageMember {
                name: "GATHER_INDEX_STATS",
                signature: "GATHER_INDEX_STATS(ownname IN VARCHAR2, indname IN VARCHAR2)",
                summary: "Gather optimizer statistics for an index.",
            },
            OraclePackageMember {
                name: "LOCK_TABLE_STATS",
                signature: "LOCK_TABLE_STATS(ownname IN VARCHAR2, tabname IN VARCHAR2)",
                summary: "Prevent statistics from being overwritten for a table.",
            },
            OraclePackageMember {
                name: "UNLOCK_TABLE_STATS",
                signature: "UNLOCK_TABLE_STATS(ownname IN VARCHAR2, tabname IN VARCHAR2)",
                summary: "Unlock optimizer statistics for a table.",
            },
            OraclePackageMember {
                name: "FLUSH_DATABASE_MONITORING_INFO",
                signature: "FLUSH_DATABASE_MONITORING_INFO",
                summary: "Flush in-memory DML modification counters to DBA_TAB_MODIFICATIONS.",
            },
        ],
    },
    OraclePackageSpec {
        name: "DBMS_SCHEDULER",
        summary: "Create, run, stop, and manage Oracle Scheduler jobs, schedules, and chains.",
        members: &[
            OraclePackageMember {
                name: "CREATE_JOB",
                signature: "CREATE_JOB(job_name IN VARCHAR2, job_type IN VARCHAR2, job_action IN VARCHAR2, start_date IN TIMESTAMP WITH TIME ZONE DEFAULT NULL, repeat_interval IN VARCHAR2 DEFAULT NULL, enabled IN BOOLEAN DEFAULT FALSE)",
                summary: "Define a new scheduled job.",
            },
            OraclePackageMember {
                name: "RUN_JOB",
                signature: "RUN_JOB(job_name IN VARCHAR2, use_current_session IN BOOLEAN DEFAULT TRUE)",
                summary: "Execute a scheduler job immediately.",
            },
            OraclePackageMember {
                name: "STOP_JOB",
                signature: "STOP_JOB(job_name IN VARCHAR2, force IN BOOLEAN DEFAULT FALSE)",
                summary: "Stop a currently running scheduler job.",
            },
            OraclePackageMember {
                name: "ENABLE",
                signature: "ENABLE(name IN VARCHAR2)",
                summary: "Enable a job, program, schedule, or window.",
            },
            OraclePackageMember {
                name: "DISABLE",
                signature: "DISABLE(name IN VARCHAR2, force IN BOOLEAN DEFAULT FALSE)",
                summary: "Disable a job, program, schedule, or window.",
            },
            OraclePackageMember {
                name: "DROP_JOB",
                signature: "DROP_JOB(job_name IN VARCHAR2, force IN BOOLEAN DEFAULT FALSE)",
                summary: "Drop an existing scheduler job.",
            },
            OraclePackageMember {
                name: "SET_ATTRIBUTE",
                signature: "SET_ATTRIBUTE(name IN VARCHAR2, attribute IN VARCHAR2, value IN ...)",
                summary: "Modify an attribute of an existing scheduler object.",
            },
        ],
    },
    OraclePackageSpec {
        name: "DBMS_XPLAN",
        summary: "Format and display execution plans from PLAN_TABLE, V$SQL_PLAN, AWR, and SPM.",
        members: &[
            OraclePackageMember {
                name: "DISPLAY",
                signature: "DISPLAY(table_name IN VARCHAR2 DEFAULT 'PLAN_TABLE', statement_id IN VARCHAR2 DEFAULT NULL, format IN VARCHAR2 DEFAULT 'TYPICAL')",
                summary: "Display an EXPLAIN PLAN from PLAN_TABLE.",
            },
            OraclePackageMember {
                name: "DISPLAY_CURSOR",
                signature: "DISPLAY_CURSOR(sql_id IN VARCHAR2 DEFAULT NULL, cursor_child_no IN INTEGER DEFAULT 0, format IN VARCHAR2 DEFAULT 'TYPICAL')",
                summary: "Display the execution plan of a cached cursor in V$SQL_PLAN.",
            },
            OraclePackageMember {
                name: "DISPLAY_AWR",
                signature: "DISPLAY_AWR(sql_id IN VARCHAR2, plan_hash_value IN INTEGER DEFAULT NULL, db_id IN INTEGER DEFAULT NULL, format IN VARCHAR2 DEFAULT 'TYPICAL')",
                summary: "Display historical execution plans stored in AWR.",
            },
            OraclePackageMember {
                name: "DISPLAY_SQL_PLAN_BASELINE",
                signature: "DISPLAY_SQL_PLAN_BASELINE(sql_handle IN VARCHAR2 DEFAULT NULL, plan_name IN VARCHAR2 DEFAULT NULL, format IN VARCHAR2 DEFAULT 'TYPICAL')",
                summary: "Display execution plans stored in SQL Plan Management baselines.",
            },
        ],
    },
    OraclePackageSpec {
        name: "DBMS_LOB",
        summary: "Read, write, compare, and manipulate BLOB, CLOB, NCLOB, and BFILE values.",
        members: &[
            OraclePackageMember {
                name: "GETLENGTH",
                signature: "GETLENGTH(lob_loc IN BLOB|CLOB) RETURN INTEGER",
                summary: "Return the length of a LOB in bytes (BLOB) or characters (CLOB).",
            },
            OraclePackageMember {
                name: "SUBSTR",
                signature: "SUBSTR(lob_loc IN CLOB|BLOB, amount IN INTEGER DEFAULT 32767, offset IN INTEGER DEFAULT 1) RETURN VARCHAR2|RAW",
                summary: "Extract a substring or byte slice from a LOB.",
            },
            OraclePackageMember {
                name: "INSTR",
                signature: "INSTR(lob_loc IN CLOB|BLOB, pattern IN VARCHAR2|RAW, offset IN INTEGER DEFAULT 1, nth IN INTEGER DEFAULT 1) RETURN INTEGER",
                summary: "Find the position of a pattern inside a LOB.",
            },
            OraclePackageMember {
                name: "APPEND",
                signature: "APPEND(dest_lob IN OUT NOCOPY CLOB|BLOB, src_lob IN CLOB|BLOB)",
                summary: "Append the contents of one LOB to another.",
            },
            OraclePackageMember {
                name: "COMPARE",
                signature: "COMPARE(lob_1 IN CLOB|BLOB, lob_2 IN CLOB|BLOB, amount IN INTEGER DEFAULT LOBMAXSIZE) RETURN INTEGER",
                summary: "Compare two LOBs (returns 0 if equal).",
            },
            OraclePackageMember {
                name: "CREATETEMPORARY",
                signature: "CREATETEMPORARY(lob_loc IN OUT NOCOPY CLOB|BLOB, cache IN BOOLEAN, dur IN PLS_INTEGER DEFAULT SESSION)",
                summary: "Create a temporary LOB in the session temporary tablespace.",
            },
            OraclePackageMember {
                name: "FREETEMPORARY",
                signature: "FREETEMPORARY(lob_loc IN OUT NOCOPY CLOB|BLOB)",
                summary: "Free a temporary LOB.",
            },
        ],
    },
    OraclePackageSpec {
        name: "DBMS_LOCK",
        summary: "User-defined locks and session sleep utility.",
        members: &[
            OraclePackageMember {
                name: "SLEEP",
                signature: "SLEEP(seconds IN NUMBER)",
                summary: "Suspend the current session for the given number of seconds (see also DBMS_SESSION.SLEEP).",
            },
            OraclePackageMember {
                name: "ALLOCATE_UNIQUE",
                signature: "ALLOCATE_UNIQUE(lockname IN VARCHAR2, lockhandle OUT VARCHAR2)",
                summary: "Allocate a unique handle for a named user lock.",
            },
            OraclePackageMember {
                name: "REQUEST",
                signature: "REQUEST(lockhandle IN VARCHAR2, lockmode IN INTEGER DEFAULT X_MODE, timeout IN INTEGER DEFAULT MAXWAIT) RETURN INTEGER",
                summary: "Acquire a user-defined lock.",
            },
            OraclePackageMember {
                name: "RELEASE",
                signature: "RELEASE(lockhandle IN VARCHAR2) RETURN INTEGER",
                summary: "Release a user-defined lock.",
            },
        ],
    },
    OraclePackageSpec {
        name: "DBMS_SESSION",
        summary: "Session-level settings, contexts, package state reset, and sleep.",
        members: &[
            OraclePackageMember {
                name: "SLEEP",
                signature: "SLEEP(seconds IN NUMBER)",
                summary: "Suspend the current session for the given number of seconds (18c+).",
            },
            OraclePackageMember {
                name: "SET_CONTEXT",
                signature: "SET_CONTEXT(namespace IN VARCHAR2, attribute IN VARCHAR2, value IN VARCHAR2)",
                summary: "Set an application context attribute.",
            },
            OraclePackageMember {
                name: "SET_IDENTIFIER",
                signature: "SET_IDENTIFIER(client_id IN VARCHAR2)",
                summary: "Set V$SESSION.CLIENT_IDENTIFIER.",
            },
            OraclePackageMember {
                name: "RESET_PACKAGE",
                signature: "RESET_PACKAGE",
                summary: "Deinstantiate all PL/SQL packages in the current session.",
            },
            OraclePackageMember {
                name: "MODIFY_PACKAGE_STATE",
                signature: "MODIFY_PACKAGE_STATE(action_flags IN PLS_INTEGER)",
                summary: "Free or reinitialize PL/SQL package memory.",
            },
        ],
    },
    OraclePackageSpec {
        name: "DBMS_APPLICATION_INFO",
        summary: "Instrument V$SESSION.MODULE, ACTION, CLIENT_INFO, and V$SESSION_LONGOPS.",
        members: &[
            OraclePackageMember {
                name: "SET_MODULE",
                signature: "SET_MODULE(module_name IN VARCHAR2, action_name IN VARCHAR2)",
                summary: "Set the current module and action in V$SESSION.",
            },
            OraclePackageMember {
                name: "SET_ACTION",
                signature: "SET_ACTION(action_name IN VARCHAR2)",
                summary: "Set the current action in V$SESSION.",
            },
            OraclePackageMember {
                name: "SET_CLIENT_INFO",
                signature: "SET_CLIENT_INFO(client_info IN VARCHAR2)",
                summary: "Set CLIENT_INFO in V$SESSION.",
            },
            OraclePackageMember {
                name: "SET_SESSION_LONGOPS",
                signature: "SET_SESSION_LONGOPS(rindex IN OUT PLS_INTEGER, slno IN OUT PLS_INTEGER, op_name IN VARCHAR2, sofar IN NUMBER, totalwork IN NUMBER)",
                summary: "Publish progress rows to V$SESSION_LONGOPS.",
            },
        ],
    },
    OraclePackageSpec {
        name: "DBMS_UTILITY",
        summary: "Call stack, error backtrace, compilation, and timing utilities.",
        members: &[
            OraclePackageMember {
                name: "FORMAT_ERROR_STACK",
                signature: "FORMAT_ERROR_STACK RETURN VARCHAR2",
                summary: "Return the full error stack of the current exception.",
            },
            OraclePackageMember {
                name: "FORMAT_ERROR_BACKTRACE",
                signature: "FORMAT_ERROR_BACKTRACE RETURN VARCHAR2",
                summary: "Return the exact line-number backtrace where the exception was raised.",
            },
            OraclePackageMember {
                name: "FORMAT_CALL_STACK",
                signature: "FORMAT_CALL_STACK RETURN VARCHAR2",
                summary: "Return the current PL/SQL call stack.",
            },
            OraclePackageMember {
                name: "COMPILE_SCHEMA",
                signature: "COMPILE_SCHEMA(schema IN VARCHAR2, compile_all IN BOOLEAN DEFAULT TRUE, reuse_settings IN BOOLEAN DEFAULT FALSE)",
                summary: "Recompile procedures, functions, packages, and triggers in a schema.",
            },
            OraclePackageMember {
                name: "GET_TIME",
                signature: "GET_TIME RETURN NUMBER",
                summary: "Return current time in hundredths of a second for benchmarking.",
            },
        ],
    },
    OraclePackageSpec {
        name: "DBMS_MONITOR",
        summary: "Enable and disable SQL Trace (10046) and statistics aggregation.",
        members: &[
            OraclePackageMember {
                name: "SESSION_TRACE_ENABLE",
                signature: "SESSION_TRACE_ENABLE(session_id IN BINARY_INTEGER DEFAULT NULL, serial_num IN BINARY_INTEGER DEFAULT NULL, waits IN BOOLEAN DEFAULT TRUE, binds IN BOOLEAN DEFAULT FALSE)",
                summary: "Enable SQL Trace for a session (waits and binds optional).",
            },
            OraclePackageMember {
                name: "SESSION_TRACE_DISABLE",
                signature: "SESSION_TRACE_DISABLE(session_id IN BINARY_INTEGER DEFAULT NULL, serial_num IN BINARY_INTEGER DEFAULT NULL)",
                summary: "Disable SQL Trace for a session.",
            },
            OraclePackageMember {
                name: "CLIENT_ID_TRACE_ENABLE",
                signature: "CLIENT_ID_TRACE_ENABLE(client_id IN VARCHAR2, waits IN BOOLEAN DEFAULT TRUE, binds IN BOOLEAN DEFAULT FALSE)",
                summary: "Enable tracing across sessions matching CLIENT_IDENTIFIER.",
            },
        ],
    },
    OraclePackageSpec {
        name: "DBMS_WORKLOAD_REPOSITORY",
        summary: "Create AWR snapshots and generate AWR text/HTML reports (Diagnostics Pack).",
        members: &[
            OraclePackageMember {
                name: "CREATE_SNAPSHOT",
                signature: "CREATE_SNAPSHOT(flush_level IN VARCHAR2 DEFAULT 'TYPICAL') RETURN NUMBER",
                summary: "Capture an immediate AWR snapshot.",
            },
            OraclePackageMember {
                name: "AWR_REPORT_TEXT",
                signature: "AWR_REPORT_TEXT(l_dbid IN NUMBER, l_inst_num IN NUMBER, l_bid IN NUMBER, l_eid IN NUMBER) RETURN awrrpt_text_type_table PIPELINED",
                summary: "Generate a plain-text AWR report between two snapshot IDs.",
            },
            OraclePackageMember {
                name: "AWR_REPORT_HTML",
                signature: "AWR_REPORT_HTML(l_dbid IN NUMBER, l_inst_num IN NUMBER, l_bid IN NUMBER, l_eid IN NUMBER) RETURN awrrpt_html_type_table PIPELINED",
                summary: "Generate an HTML AWR report between two snapshot IDs.",
            },
            OraclePackageMember {
                name: "AWR_SQL_REPORT_TEXT",
                signature: "AWR_SQL_REPORT_TEXT(l_dbid IN NUMBER, l_inst_num IN NUMBER, l_bid IN NUMBER, l_eid IN NUMBER, l_sqlid IN VARCHAR2)",
                summary: "Generate a single-SQL AWR report.",
            },
        ],
    },
    OraclePackageSpec {
        name: "DBMS_SQLTUNE",
        summary: "SQL Tuning Advisor tasks, reports, and SQL Profiles (Tuning Pack).",
        members: &[
            OraclePackageMember {
                name: "CREATE_TUNING_TASK",
                signature: "CREATE_TUNING_TASK(sql_id IN VARCHAR2, task_name IN VARCHAR2 DEFAULT NULL, time_limit IN NUMBER DEFAULT 60) RETURN VARCHAR2",
                summary: "Create a SQL Tuning Advisor task for a SQL_ID.",
            },
            OraclePackageMember {
                name: "EXECUTE_TUNING_TASK",
                signature: "EXECUTE_TUNING_TASK(task_name IN VARCHAR2)",
                summary: "Run a SQL Tuning Advisor task.",
            },
            OraclePackageMember {
                name: "REPORT_TUNING_TASK",
                signature: "REPORT_TUNING_TASK(task_name IN VARCHAR2, type IN VARCHAR2 DEFAULT 'TEXT', level IN VARCHAR2 DEFAULT 'TYPICAL') RETURN CLOB",
                summary: "Return the tuning recommendations report.",
            },
            OraclePackageMember {
                name: "ACCEPT_SQL_PROFILE",
                signature: "ACCEPT_SQL_PROFILE(task_name IN VARCHAR2, name IN VARCHAR2 DEFAULT NULL)",
                summary: "Accept a recommended SQL Profile.",
            },
        ],
    },
    OraclePackageSpec {
        name: "DBMS_DATAPUMP",
        summary: "Programmatic server-side Data Pump export and import jobs.",
        members: &[
            OraclePackageMember {
                name: "OPEN",
                signature: "OPEN(operation IN VARCHAR2, job_mode IN VARCHAR2, job_name IN VARCHAR2 DEFAULT NULL) RETURN NUMBER",
                summary: "Open a Data Pump EXPORT or IMPORT job handle.",
            },
            OraclePackageMember {
                name: "ADD_FILE",
                signature: "ADD_FILE(handle IN NUMBER, filename IN VARCHAR2, directory IN VARCHAR2, filetype IN NUMBER DEFAULT KU$_FILE_TYPE_DUMP_FILE)",
                summary: "Add a dump or log file to a Data Pump job.",
            },
            OraclePackageMember {
                name: "METADATA_FILTER",
                signature: "METADATA_FILTER(handle IN NUMBER, name IN VARCHAR2, value IN VARCHAR2)",
                summary: "Filter schemas or objects included in a Data Pump job.",
            },
            OraclePackageMember {
                name: "START_JOB",
                signature: "START_JOB(handle IN NUMBER)",
                summary: "Start a configured Data Pump job.",
            },
            OraclePackageMember {
                name: "DETACH",
                signature: "DETACH(handle IN NUMBER)",
                summary: "Detach from a Data Pump job handle.",
            },
        ],
    },
    OraclePackageSpec {
        name: "DBMS_RANDOM",
        summary: "Pseudo-random numbers, strings, and dates.",
        members: &[
            OraclePackageMember {
                name: "VALUE",
                signature: "VALUE(low IN NUMBER DEFAULT 0, high IN NUMBER DEFAULT 1) RETURN NUMBER",
                summary: "Return a random NUMBER in [low, high).",
            },
            OraclePackageMember {
                name: "STRING",
                signature: "STRING(opt IN CHAR, len IN NUMBER) RETURN VARCHAR2",
                summary: "Return a random string ('U' upper, 'L' lower, 'A' alpha, 'X' alphanumeric, 'P' printable).",
            },
            OraclePackageMember {
                name: "NORMAL",
                signature: "NORMAL RETURN NUMBER",
                summary: "Return a normally distributed random number.",
            },
        ],
    },
    OraclePackageSpec {
        name: "DBMS_CRYPTO",
        summary: "Cryptographic hashing, HMAC, and AES encryption/decryption.",
        members: &[
            OraclePackageMember {
                name: "HASH",
                signature: "HASH(src IN RAW|CLOB|BLOB, typ IN PLS_INTEGER) RETURN RAW",
                summary: "Compute SHA-256 / SHA-512 / MD5 hash.",
            },
            OraclePackageMember {
                name: "ENCRYPT",
                signature: "ENCRYPT(src IN RAW, typ IN PLS_INTEGER, key IN RAW, iv IN RAW DEFAULT NULL) RETURN RAW",
                summary: "Encrypt binary data with AES/3DES.",
            },
            OraclePackageMember {
                name: "DECRYPT",
                signature: "DECRYPT(src IN RAW, typ IN PLS_INTEGER, key IN RAW, iv IN RAW DEFAULT NULL) RETURN RAW",
                summary: "Decrypt binary data.",
            },
            OraclePackageMember {
                name: "RANDOMBYTES",
                signature: "RANDOMBYTES(number_bytes IN POSITIVE) RETURN RAW",
                summary: "Generate cryptographically strong random bytes.",
            },
        ],
    },
    OraclePackageSpec {
        name: "DBMS_PARALLEL_EXECUTE",
        summary: "Chunk large tables by ROWID or ID range and process in parallel.",
        members: &[
            OraclePackageMember {
                name: "CREATE_TASK",
                signature: "CREATE_TASK(task_name IN VARCHAR2)",
                summary: "Create a parallel execution task.",
            },
            OraclePackageMember {
                name: "CREATE_CHUNKS_BY_ROWID",
                signature: "CREATE_CHUNKS_BY_ROWID(task_name IN VARCHAR2, table_owner IN VARCHAR2, table_name IN VARCHAR2, by_row IN BOOLEAN, chunk_size IN NUMBER)",
                summary: "Split a table into ROWID chunks.",
            },
            OraclePackageMember {
                name: "RUN_TASK",
                signature: "RUN_TASK(task_name IN VARCHAR2, sql_stmt IN CLOB, language_flag IN INTEGER, parallel_level IN PLS_INTEGER DEFAULT 0)",
                summary: "Execute the chunked task across parallel workers.",
            },
            OraclePackageMember {
                name: "DROP_TASK",
                signature: "DROP_TASK(task_name IN VARCHAR2)",
                summary: "Drop a parallel execution task and its chunks.",
            },
        ],
    },
    OraclePackageSpec {
        name: "UTL_RECOMP",
        summary: "Parallel or serial recompilation of all invalid database objects.",
        members: &[
            OraclePackageMember {
                name: "RECOMP_SERIAL",
                signature: "RECOMP_SERIAL(schema IN VARCHAR2 DEFAULT NULL)",
                summary: "Recompile all invalid objects serially (whole DB or one schema).",
            },
            OraclePackageMember {
                name: "RECOMP_PARALLEL",
                signature: "RECOMP_PARALLEL(threads IN PLS_INTEGER DEFAULT NULL, schema IN VARCHAR2 DEFAULT NULL)",
                summary: "Recompile all invalid objects in parallel using worker threads.",
            },
        ],
    },
    OraclePackageSpec {
        name: "UTL_FILE",
        summary: "Read and write server-side OS text/binary files inside Oracle DIRECTORY objects.",
        members: &[
            OraclePackageMember {
                name: "FOPEN",
                signature: "FOPEN(location IN VARCHAR2, filename IN VARCHAR2, open_mode IN VARCHAR2) RETURN FILE_TYPE",
                summary: "Open a file inside an Oracle DIRECTORY object.",
            },
            OraclePackageMember {
                name: "GET_LINE",
                signature: "GET_LINE(file IN FILE_TYPE, buffer OUT VARCHAR2)",
                summary: "Read a line of text from an open file.",
            },
            OraclePackageMember {
                name: "PUT_LINE",
                signature: "PUT_LINE(file IN FILE_TYPE, buffer IN VARCHAR2)",
                summary: "Write a line of text to an open file.",
            },
            OraclePackageMember {
                name: "FCLOSE",
                signature: "FCLOSE(file IN OUT FILE_TYPE)",
                summary: "Close an open file handle.",
            },
        ],
    },
    OraclePackageSpec {
        name: "UTL_HTTP",
        summary: "Make outbound HTTP/HTTPS calls from PL/SQL.",
        members: &[
            OraclePackageMember {
                name: "REQUEST",
                signature: "REQUEST(url IN VARCHAR2, proxy IN VARCHAR2 DEFAULT NULL, wallet_path IN VARCHAR2 DEFAULT NULL) RETURN VARCHAR2",
                summary: "Fetch the first 2000 bytes of an HTTP(S) URL.",
            },
            OraclePackageMember {
                name: "BEGIN_REQUEST",
                signature: "BEGIN_REQUEST(url IN VARCHAR2, method IN VARCHAR2 DEFAULT 'GET') RETURN REQ",
                summary: "Begin a configurable HTTP request.",
            },
            OraclePackageMember {
                name: "GET_RESPONSE",
                signature: "GET_RESPONSE(r IN OUT NOCOPY REQ) RETURN RESP",
                summary: "Send the HTTP request and receive the response header.",
            },
            OraclePackageMember {
                name: "END_RESPONSE",
                signature: "END_RESPONSE(r IN OUT NOCOPY RESP)",
                summary: "Close an HTTP response handle.",
            },
        ],
    },
    OraclePackageSpec {
        name: "UTL_RAW",
        summary: "Convert and manipulate RAW binary data.",
        members: &[
            OraclePackageMember {
                name: "CAST_TO_RAW",
                signature: "CAST_TO_RAW(c IN VARCHAR2) RETURN RAW",
                summary: "Convert a VARCHAR2 string to RAW bytes.",
            },
            OraclePackageMember {
                name: "CAST_TO_VARCHAR2",
                signature: "CAST_TO_VARCHAR2(r IN RAW) RETURN VARCHAR2",
                summary: "Convert RAW bytes to VARCHAR2.",
            },
            OraclePackageMember {
                name: "CONCAT",
                signature: "CONCAT(r1 IN RAW, r2 IN RAW, ...) RETURN RAW",
                summary: "Concatenate RAW values.",
            },
            OraclePackageMember {
                name: "SUBSTR",
                signature: "SUBSTR(r IN RAW, pos IN BINARY_INTEGER, len IN BINARY_INTEGER DEFAULT NULL) RETURN RAW",
                summary: "Slice a RAW value.",
            },
        ],
    },
    OraclePackageSpec {
        name: "APEX_JSON",
        summary: "Parse and generate JSON documents in PL/SQL (when Oracle APEX is installed).",
        members: &[
            OraclePackageMember {
                name: "PARSE",
                signature: "PARSE(p_source IN VARCHAR2|CLOB)",
                summary: "Parse a JSON string into APEX_JSON's package state.",
            },
            OraclePackageMember {
                name: "GET_VARCHAR2",
                signature: "GET_VARCHAR2(p_path IN VARCHAR2) RETURN VARCHAR2",
                summary: "Read a string value at a JSON path.",
            },
            OraclePackageMember {
                name: "OPEN_OBJECT",
                signature: "OPEN_OBJECT(p_name IN VARCHAR2 DEFAULT NULL)",
                summary: "Start writing a JSON object.",
            },
            OraclePackageMember {
                name: "WRITE",
                signature: "WRITE(p_name IN VARCHAR2, p_value IN ...)",
                summary: "Write a JSON key/value property.",
            },
            OraclePackageMember {
                name: "CLOSE_OBJECT",
                signature: "CLOSE_OBJECT",
                summary: "Close the current JSON object.",
            },
        ],
    },
    OraclePackageSpec {
        name: "APEX_STRING",
        summary: "String splitting, joining, and formatting utilities in PL/SQL.",
        members: &[
            OraclePackageMember {
                name: "SPLIT",
                signature: "SPLIT(p_str IN VARCHAR2|CLOB, p_sep IN VARCHAR2 DEFAULT LF) RETURN apex_t_varchar2",
                summary: "Split a delimited string into a table of VARCHAR2.",
            },
            OraclePackageMember {
                name: "JOIN",
                signature: "JOIN(p_table IN apex_t_varchar2, p_sep IN VARCHAR2 DEFAULT LF) RETURN VARCHAR2",
                summary: "Join a table of strings with a separator.",
            },
            OraclePackageMember {
                name: "FORMAT",
                signature: "FORMAT(p_message IN VARCHAR2, p0 IN VARCHAR2 DEFAULT NULL, ...) RETURN VARCHAR2",
                summary: "Format a string with %s / %0 positional placeholders.",
            },
        ],
    },
    OraclePackageSpec {
        name: "DBMS_HPROF",
        summary: "Hierarchical PL/SQL profiler for measuring per-subprogram and SQL elapsed time.",
        members: &[
            OraclePackageMember {
                name: "START_PROFILING",
                signature: "START_PROFILING(location IN VARCHAR2, filename IN VARCHAR2, maxdepth IN PLS_INTEGER DEFAULT NULL)",
                summary: "Begin collecting hierarchical PL/SQL profiler trace data.",
            },
            OraclePackageMember {
                name: "STOP_PROFILING",
                signature: "STOP_PROFILING",
                summary: "Stop collecting hierarchical PL/SQL profiler trace data.",
            },
            OraclePackageMember {
                name: "ANALYZE",
                signature: "ANALYZE(location IN VARCHAR2, filename IN VARCHAR2, run_comment IN VARCHAR2 DEFAULT NULL) RETURN NUMBER",
                summary: "Load a profiler trace into DBMSHP_* tables and return the run ID.",
            },
        ],
    },
    OraclePackageSpec {
        name: "DBMS_RLS",
        summary: "Virtual Private Database (VPD) fine-grained row-level security policy administration.",
        members: &[
            OraclePackageMember {
                name: "ADD_POLICY",
                signature: "ADD_POLICY(object_schema IN VARCHAR2, object_name IN VARCHAR2, policy_name IN VARCHAR2, function_schema IN VARCHAR2, policy_function IN VARCHAR2, statement_types IN VARCHAR2 DEFAULT 'SELECT,INSERT,UPDATE,DELETE')",
                summary: "Attach a VPD row-level security policy to a table or view.",
            },
            OraclePackageMember {
                name: "DROP_POLICY",
                signature: "DROP_POLICY(object_schema IN VARCHAR2, object_name IN VARCHAR2, policy_name IN VARCHAR2)",
                summary: "Remove a VPD policy from a table or view.",
            },
            OraclePackageMember {
                name: "ENABLE_POLICY",
                signature: "ENABLE_POLICY(object_schema IN VARCHAR2, object_name IN VARCHAR2, policy_name IN VARCHAR2, enable IN BOOLEAN DEFAULT TRUE)",
                summary: "Enable or disable an existing VPD policy.",
            },
        ],
    },
    OraclePackageSpec {
        name: "DBMS_AQADM",
        summary: "Oracle Advanced Queuing (AQ) administrative operations for queues and queue tables.",
        members: &[
            OraclePackageMember {
                name: "CREATE_QUEUE_TABLE",
                signature: "CREATE_QUEUE_TABLE(queue_table IN VARCHAR2, queue_payload_type IN VARCHAR2, multiple_consumers IN BOOLEAN DEFAULT FALSE)",
                summary: "Create a queue table for storing AQ messages.",
            },
            OraclePackageMember {
                name: "CREATE_QUEUE",
                signature: "CREATE_QUEUE(queue_name IN VARCHAR2, queue_table IN VARCHAR2)",
                summary: "Create a new AQ queue in an existing queue table.",
            },
            OraclePackageMember {
                name: "START_QUEUE",
                signature: "START_QUEUE(queue_name IN VARCHAR2, enqueue IN BOOLEAN DEFAULT TRUE, dequeue IN BOOLEAN DEFAULT TRUE)",
                summary: "Enable enqueue and/or dequeue operations on an AQ queue.",
            },
            OraclePackageMember {
                name: "STOP_QUEUE",
                signature: "STOP_QUEUE(queue_name IN VARCHAR2, enqueue IN BOOLEAN DEFAULT TRUE, dequeue IN BOOLEAN DEFAULT TRUE, wait IN BOOLEAN DEFAULT TRUE)",
                summary: "Stop enqueue and/or dequeue operations on an AQ queue.",
            },
            OraclePackageMember {
                name: "PURGE_QUEUE_TABLE",
                signature: "PURGE_QUEUE_TABLE(queue_table IN VARCHAR2, purge_condition IN VARCHAR2, purge_options IN aq$_purge_options_t)",
                summary: "Purge messages matching a condition from an AQ queue table.",
            },
        ],
    },
    OraclePackageSpec {
        name: "DBMS_MVIEW",
        summary: "Materialized view refresh, explain, and rewrite capability analysis.",
        members: &[
            OraclePackageMember {
                name: "REFRESH",
                signature: "REFRESH(list IN VARCHAR2, method IN VARCHAR2 DEFAULT NULL, atomic_refresh IN BOOLEAN DEFAULT TRUE)",
                summary: "Refresh one or more materialized views (C=complete, F=fast, ?=force).",
            },
            OraclePackageMember {
                name: "EXPLAIN_MVIEW",
                signature: "EXPLAIN_MVIEW(mv IN VARCHAR2, stmt_id IN VARCHAR2 DEFAULT NULL)",
                summary: "Explain whether a materialized view supports fast refresh and query rewrite.",
            },
        ],
    },
    OraclePackageSpec {
        name: "DBMS_SPM",
        summary: "SQL Plan Management (SPM) for capturing, evolving, and fixing SQL plan baselines.",
        members: &[
            OraclePackageMember {
                name: "LOAD_PLANS_FROM_CURSOR_CACHE",
                signature: "LOAD_PLANS_FROM_CURSOR_CACHE(sql_id IN VARCHAR2, plan_hash_value IN NUMBER DEFAULT NULL, fixed IN VARCHAR2 DEFAULT 'NO') RETURN PLS_INTEGER",
                summary: "Capture execution plans from V$SQL into SQL Plan Baselines.",
            },
            OraclePackageMember {
                name: "EVOLVE_SQL_PLAN_BASELINE",
                signature: "EVOLVE_SQL_PLAN_BASELINE(sql_handle IN VARCHAR2 DEFAULT NULL, plan_name IN VARCHAR2 DEFAULT NULL, verify IN VARCHAR2 DEFAULT 'YES', commit IN VARCHAR2 DEFAULT 'YES') RETURN CLOB",
                summary: "Verify and evolve unaccepted SQL plan baselines.",
            },
            OraclePackageMember {
                name: "ALTER_SQL_PLAN_BASELINE",
                signature: "ALTER_SQL_PLAN_BASELINE(sql_handle IN VARCHAR2, plan_name IN VARCHAR2, attribute_name IN VARCHAR2, attribute_value IN VARCHAR2) RETURN PLS_INTEGER",
                summary: "Modify enabled, fixed, or autopurge attributes on a SQL plan baseline.",
            },
        ],
    },
    OraclePackageSpec {
        name: "DBMS_FLASHBACK",
        summary: "Session-level Flashback Query by SCN or timestamp and transaction backout.",
        members: &[
            OraclePackageMember {
                name: "ENABLE_AT_TIME",
                signature: "ENABLE_AT_TIME(query_time IN TIMESTAMP)",
                summary: "Pin the current session to read consistent data as of a past timestamp.",
            },
            OraclePackageMember {
                name: "ENABLE_AT_SYSTEM_CHANGE_NUMBER",
                signature: "ENABLE_AT_SYSTEM_CHANGE_NUMBER(query_scn IN NUMBER)",
                summary: "Pin the current session to read consistent data as of an exact SCN.",
            },
            OraclePackageMember {
                name: "DISABLE",
                signature: "DISABLE",
                summary: "Return the session from Flashback mode to current data.",
            },
            OraclePackageMember {
                name: "GET_SYSTEM_CHANGE_NUMBER",
                signature: "GET_SYSTEM_CHANGE_NUMBER RETURN NUMBER",
                summary: "Return the database's current System Change Number (SCN).",
            },
        ],
    },
    OraclePackageSpec {
        name: "DBMS_RESOURCE_MANAGER",
        summary: "Database Resource Manager plans, consumer groups, and CPU/I/O directives.",
        members: &[
            OraclePackageMember {
                name: "SWITCH_CONSUMER_GROUP_FOR_SESS",
                signature: "SWITCH_CONSUMER_GROUP_FOR_SESS(session_id IN NUMBER, session_serial IN NUMBER, consumer_group IN VARCHAR2)",
                summary: "Move an active session to a different Resource Manager consumer group.",
            },
            OraclePackageMember {
                name: "CREATE_SIMPLE_PLAN",
                signature: "CREATE_SIMPLE_PLAN(simple_plan IN VARCHAR2, consumer_group1 IN VARCHAR2, group1_percent IN NUMBER, ...)",
                summary: "Create a single-level CPU resource allocation plan.",
            },
        ],
    },
    OraclePackageSpec {
        name: "DBMS_REDEFINITION",
        summary: "Online table redefinition for zero-downtime partitioning, compression, and column changes.",
        members: &[
            OraclePackageMember {
                name: "CAN_REDEF_TABLE",
                signature: "CAN_REDEF_TABLE(uname IN VARCHAR2, tname IN VARCHAR2, options_flag IN PLS_INTEGER DEFAULT 1)",
                summary: "Check whether a table qualifies for online redefinition.",
            },
            OraclePackageMember {
                name: "START_REDEF_TABLE",
                signature: "START_REDEF_TABLE(uname IN VARCHAR2, orig_table IN VARCHAR2, int_table IN VARCHAR2, col_mapping IN VARCHAR2 DEFAULT NULL)",
                summary: "Begin online redefinition by copying data into the interim table.",
            },
            OraclePackageMember {
                name: "FINISH_REDEF_TABLE",
                signature: "FINISH_REDEF_TABLE(uname IN VARCHAR2, orig_table IN VARCHAR2, int_table IN VARCHAR2)",
                summary: "Atomically swap the interim table into place to complete online redefinition.",
            },
        ],
    },
    OraclePackageSpec {
        name: "DBMS_PARALLEL_EXECUTE",
        summary: "Chunked parallel DML execution by ROWID or numeric ranges without giant undo segments.",
        members: &[
            OraclePackageMember {
                name: "CREATE_TASK",
                signature: "CREATE_TASK(task_name IN VARCHAR2)",
                summary: "Create a parallel execute task.",
            },
            OraclePackageMember {
                name: "CREATE_CHUNKS_BY_ROWID",
                signature: "CREATE_CHUNKS_BY_ROWID(task_name IN VARCHAR2, table_owner IN VARCHAR2, table_name IN VARCHAR2, by_row IN BOOLEAN, chunk_size IN NUMBER)",
                summary: "Split a table into ROWID chunks for parallel processing.",
            },
            OraclePackageMember {
                name: "RUN_TASK",
                signature: "RUN_TASK(task_name IN VARCHAR2, sql_stmt IN CLOB, language_flag IN INTEGER, parallel_level IN PLS_INTEGER DEFAULT 0)",
                summary: "Execute a chunked DML statement across parallel scheduler slaves.",
            },
        ],
    },
    OraclePackageSpec {
        name: "DBMS_ASSERT",
        summary: "SQL injection defense helpers for validating dynamic SQL identifiers and schema names.",
        members: &[
            OraclePackageMember {
                name: "SIMPLE_SQL_NAME",
                signature: "SIMPLE_SQL_NAME(str IN VARCHAR2) RETURN VARCHAR2",
                summary: "Verify that a string is a valid simple SQL identifier.",
            },
            OraclePackageMember {
                name: "SQL_OBJECT_NAME",
                signature: "SQL_OBJECT_NAME(str IN VARCHAR2) RETURN VARCHAR2",
                summary: "Verify that a string names an existing database object.",
            },
            OraclePackageMember {
                name: "ENQUOTE_NAME",
                signature: "ENQUOTE_NAME(str IN VARCHAR2, capitalize IN BOOLEAN DEFAULT TRUE) RETURN VARCHAR2",
                summary: "Safely double-quote a SQL identifier.",
            },
            OraclePackageMember {
                name: "ENQUOTE_LITERAL",
                signature: "ENQUOTE_LITERAL(str IN VARCHAR2) RETURN VARCHAR2",
                summary: "Safely single-quote a string literal.",
            },
        ],
    },
    OraclePackageSpec {
        name: "DBMS_VECTOR",
        summary: "Oracle 23ai/26ai AI Vector Search utilities for embeddings, chunking, and vector indexes.",
        members: &[
            OraclePackageMember {
                name: "UTL_TO_EMBEDDING",
                signature: "UTL_TO_EMBEDDING(data IN CLOB, params IN JSON) RETURN VECTOR",
                summary: "Generate a VECTOR embedding using an in-database ONNX or REST model.",
            },
            OraclePackageMember {
                name: "UTL_TO_CHUNKS",
                signature: "UTL_TO_CHUNKS(data IN CLOB, params IN JSON) RETURN VECTOR_ARRAY_T",
                summary: "Split documents into overlapping text chunks for RAG pipelines.",
            },
            OraclePackageMember {
                name: "INDEX_ACCURACY_QUERY",
                signature: "INDEX_ACCURACY_QUERY(owner_name IN VARCHAR2, index_name IN VARCHAR2, qv IN VECTOR, top_k IN NUMBER, target_accuracy IN NUMBER) RETURN VARCHAR2",
                summary: "Measure HNSW / IVF vector index recall accuracy against exact search.",
            },
        ],
    },
    OraclePackageSpec {
        name: "UTL_RAW",
        summary: "Low-level RAW byte manipulation, hex conversion, and character set casting.",
        members: &[
            OraclePackageMember {
                name: "CAST_TO_RAW",
                signature: "CAST_TO_RAW(c IN VARCHAR2) RETURN RAW",
                summary: "Convert a VARCHAR2 string into its RAW byte representation.",
            },
            OraclePackageMember {
                name: "CAST_TO_VARCHAR2",
                signature: "CAST_TO_VARCHAR2(r IN RAW) RETURN VARCHAR2",
                summary: "Convert a RAW byte buffer back into VARCHAR2.",
            },
        ],
    },
];

pub const ORACLE_DICTIONARY_VIEWS: &[OracleDictView] = &[
    // Dynamic Performance Views (V$ / GV$)
    OracleDictView {
        name: "V$SESSION",
        category: "Performance",
        summary: "Active and inactive database sessions, current SQL_ID, waits, and blocking info.",
    },
    OracleDictView {
        name: "GV$SESSION",
        category: "Performance",
        summary: "RAC cluster-wide sessions across all instances.",
    },
    OracleDictView {
        name: "V$PROCESS",
        category: "Performance",
        summary: "OS processes attached to Oracle background and server sessions.",
    },
    OracleDictView {
        name: "V$SQL",
        category: "Performance",
        summary: "Child cursors in the shared pool with execution counts, elapsed time, and buffer gets.",
    },
    OracleDictView {
        name: "V$SQLAREA",
        category: "Performance",
        summary: "Parent SQL statements aggregated across child cursors in the shared pool.",
    },
    OracleDictView {
        name: "V$SQL_PLAN",
        category: "Performance",
        summary: "Cached execution plans for cursors in the library cache.",
    },
    OracleDictView {
        name: "V$SQL_PLAN_STATISTICS_ALL",
        category: "Performance",
        summary: "Execution plan row-source actuals (A-Rows, A-Time, Buffers) when STATISTICS_LEVEL=ALL.",
    },
    OracleDictView {
        name: "V$SQL_BIND_CAPTURE",
        category: "Performance",
        summary: "Captured bind variable values for cached SQL cursors.",
    },
    OracleDictView {
        name: "V$SESSION_WAIT",
        category: "Performance",
        summary: "Current or most recent wait event for each session.",
    },
    OracleDictView {
        name: "V$SESSION_LONGOPS",
        category: "Performance",
        summary: "Progress and ETA of long-running operations (>6s).",
    },
    OracleDictView {
        name: "V$ACTIVE_SESSION_HISTORY",
        category: "Performance",
        summary: "1-second sampled active session history (Diagnostics Pack).",
    },
    OracleDictView {
        name: "V$SYSTEM_EVENT",
        category: "Performance",
        summary: "Instance-wide cumulative wait events since startup.",
    },
    OracleDictView {
        name: "V$SYSSTAT",
        category: "Performance",
        summary: "Instance-wide cumulative statistics (commits, reads, parses).",
    },
    OracleDictView {
        name: "V$SESSTAT",
        category: "Performance",
        summary: "Per-session cumulative statistics (join with V$STATNAME).",
    },
    OracleDictView {
        name: "V$LOCK",
        category: "Locks",
        summary: "Active TX/TM/enqueue locks currently held or requested.",
    },
    OracleDictView {
        name: "V$LOCKED_OBJECT",
        category: "Locks",
        summary: "DML locks held on tables with session ID and lock mode.",
    },
    OracleDictView {
        name: "V$TRANSACTION",
        category: "Locks",
        summary: "Active uncommitted transactions and undo block usage.",
    },
    OracleDictView {
        name: "V$OPEN_CURSOR",
        category: "Performance",
        summary: "Open and cached cursors per session.",
    },
    OracleDictView {
        name: "V$SGA",
        category: "Memory",
        summary: "Summary sizes of the System Global Area components.",
    },
    OracleDictView {
        name: "V$SGAINFO",
        category: "Memory",
        summary: "Detailed SGA component sizes and granule size.",
    },
    OracleDictView {
        name: "V$PGASTAT",
        category: "Memory",
        summary: "PGA memory allocation, cache hit percentage, and over-allocation counts.",
    },
    OracleDictView {
        name: "V$PARAMETER",
        category: "Config",
        summary: "Initialization parameters in effect for the current session.",
    },
    OracleDictView {
        name: "V$SPPARAMETER",
        category: "Config",
        summary: "Initialization parameters stored in the server parameter file (SPFILE).",
    },
    OracleDictView {
        name: "V$INSTANCE",
        category: "Instance",
        summary: "Current Oracle instance name, host, version, status, and startup time.",
    },
    OracleDictView {
        name: "V$DATABASE",
        category: "Instance",
        summary: "Database name, open mode, log mode, flashback status, and CDB flag.",
    },
    OracleDictView {
        name: "V$PDBS",
        category: "Instance",
        summary: "Pluggable databases (PDBs) in a CDB with open mode and size.",
    },
    OracleDictView {
        name: "V$LOG",
        category: "Redo/FRA",
        summary: "Online redo log groups, sequence numbers, sizes, and status.",
    },
    OracleDictView {
        name: "V$LOGFILE",
        category: "Redo/FRA",
        summary: "Physical redo log member file paths.",
    },
    OracleDictView {
        name: "V$LOG_HISTORY",
        category: "Redo/FRA",
        summary: "Historical redo log switches for switch-rate analysis.",
    },
    OracleDictView {
        name: "V$RECOVERY_FILE_DEST",
        category: "Redo/FRA",
        summary: "Fast Recovery Area (FRA) space limit, used, and reclaimable bytes.",
    },
    OracleDictView {
        name: "V$FLASH_RECOVERY_AREA_USAGE",
        category: "Redo/FRA",
        summary: "Percentage of FRA used by each file type (archivelog, backup, flashback).",
    },
    OracleDictView {
        name: "V$TEMPSEG_USAGE",
        category: "Storage",
        summary: "Active temporary tablespace usage by session and SQL_ID.",
    },
    OracleDictView {
        name: "V$UNDOSTAT",
        category: "Storage",
        summary: "10-minute undo generation, longest query, and ORA-01555 counts.",
    },
    OracleDictView {
        name: "V$RESOURCE_LIMIT",
        category: "Instance",
        summary: "Current and high-water utilization of processes, sessions, and locks.",
    },
    OracleDictView {
        name: "V$VERSION",
        category: "Instance",
        summary: "Oracle Database banner and version components.",
    },
    // DBA_* / ALL_* / USER_* Dictionary Views
    OracleDictView {
        name: "DBA_OBJECTS",
        category: "Catalog",
        summary: "All database objects across every schema, including VALID/INVALID status.",
    },
    OracleDictView {
        name: "ALL_OBJECTS",
        category: "Catalog",
        summary: "Database objects accessible to the current user.",
    },
    OracleDictView {
        name: "USER_OBJECTS",
        category: "Catalog",
        summary: "Database objects owned by the current user.",
    },
    OracleDictView {
        name: "DBA_TABLES",
        category: "Catalog",
        summary: "All relational tables with tablespace, row counts, and last analyzed date.",
    },
    OracleDictView {
        name: "ALL_TABLES",
        category: "Catalog",
        summary: "Tables accessible to the current user.",
    },
    OracleDictView {
        name: "DBA_TAB_COLUMNS",
        category: "Catalog",
        summary: "Column definitions for all tables and views.",
    },
    OracleDictView {
        name: "ALL_TAB_COLUMNS",
        category: "Catalog",
        summary: "Column definitions for tables and views accessible to the current user.",
    },
    OracleDictView {
        name: "DBA_TAB_PARTITIONS",
        category: "Storage",
        summary: "Table partition boundaries, tablespaces, compression, and row counts.",
    },
    OracleDictView {
        name: "ALL_TAB_PARTITIONS",
        category: "Storage",
        summary: "Table partitions accessible to the current user.",
    },
    OracleDictView {
        name: "DBA_INDEXES",
        category: "Catalog",
        summary: "All indexes with uniqueness, status (VALID/UNUSABLE), and blevel.",
    },
    OracleDictView {
        name: "DBA_INDEX_USAGE",
        category: "Performance",
        summary: "Index access counts and last used timestamps (12.2+).",
    },
    OracleDictView {
        name: "DBA_CONSTRAINTS",
        category: "Catalog",
        summary: "PK, UK, FK, and CHECK constraints with ENABLED/DISABLED status.",
    },
    OracleDictView {
        name: "DBA_TRIGGERS",
        category: "Catalog",
        summary: "Database triggers with triggering event and ENABLED/DISABLED status.",
    },
    OracleDictView {
        name: "DBA_SOURCE",
        category: "PL/SQL",
        summary: "PL/SQL source lines for procedures, functions, packages, and types.",
    },
    OracleDictView {
        name: "ALL_SOURCE",
        category: "PL/SQL",
        summary: "PL/SQL source lines accessible to the current user.",
    },
    OracleDictView {
        name: "DBA_ERRORS",
        category: "PL/SQL",
        summary: "Current PL/SQL and view compilation errors across all schemas.",
    },
    OracleDictView {
        name: "ALL_ERRORS",
        category: "PL/SQL",
        summary: "Compilation errors on objects accessible to the current user.",
    },
    OracleDictView {
        name: "USER_ERRORS",
        category: "PL/SQL",
        summary: "Compilation errors on objects owned by the current user.",
    },
    OracleDictView {
        name: "DBA_DEPENDENCIES",
        category: "Catalog",
        summary: "Object dependency graph across all schemas.",
    },
    OracleDictView {
        name: "ALL_DEPENDENCIES",
        category: "Catalog",
        summary: "Object dependencies accessible to the current user.",
    },
    OracleDictView {
        name: "DBA_DB_LINKS",
        category: "Catalog",
        summary: "All database links with target host/connect string.",
    },
    OracleDictView {
        name: "ALL_DB_LINKS",
        category: "Catalog",
        summary: "Database links accessible to the current user.",
    },
    OracleDictView {
        name: "DBA_DIRECTORIES",
        category: "Catalog",
        summary: "Oracle DIRECTORY objects mapped to server filesystem paths.",
    },
    OracleDictView {
        name: "ALL_DIRECTORIES",
        category: "Catalog",
        summary: "Oracle DIRECTORY objects accessible to the current user.",
    },
    OracleDictView {
        name: "USER_RECYCLEBIN",
        category: "Storage",
        summary: "Dropped tables and indexes available for FLASHBACK TABLE ... TO BEFORE DROP.",
    },
    OracleDictView {
        name: "DBA_TABLESPACES",
        category: "Storage",
        summary: "Tablespace attributes (contents, status, extent management, bigfile).",
    },
    OracleDictView {
        name: "DBA_TABLESPACE_USAGE_METRICS",
        category: "Storage",
        summary: "Tablespace used space and max autoextend percentage.",
    },
    OracleDictView {
        name: "DBA_DATA_FILES",
        category: "Storage",
        summary: "Datafiles with allocated size, max autoextend bytes, and status.",
    },
    OracleDictView {
        name: "DBA_TEMP_FILES",
        category: "Storage",
        summary: "Temporary tablespace tempfiles and autoextend settings.",
    },
    OracleDictView {
        name: "DBA_FREE_SPACE",
        category: "Storage",
        summary: "Free extents in permanent tablespaces.",
    },
    OracleDictView {
        name: "DBA_SEGMENTS",
        category: "Storage",
        summary: "Storage bytes allocated to every table, index, LOB, and partition segment.",
    },
    OracleDictView {
        name: "DBA_UNDO_EXTENTS",
        category: "Storage",
        summary: "Active, unexpired, and expired undo segment extents.",
    },
    OracleDictView {
        name: "DBA_USERS",
        category: "Security",
        summary: "Database user accounts, status, expiry date, default tablespace, and profile.",
    },
    OracleDictView {
        name: "DBA_ROLES",
        category: "Security",
        summary: "All database roles.",
    },
    OracleDictView {
        name: "DBA_SYS_PRIVS",
        category: "Security",
        summary: "System privileges granted to users and roles.",
    },
    OracleDictView {
        name: "DBA_ROLE_PRIVS",
        category: "Security",
        summary: "Role memberships granted to users and roles.",
    },
    OracleDictView {
        name: "DBA_TAB_PRIVS",
        category: "Security",
        summary: "Object-level privileges across all schemas.",
    },
    OracleDictView {
        name: "DBA_PROFILES",
        category: "Security",
        summary: "Password and resource limit profiles.",
    },
    OracleDictView {
        name: "DBA_TAB_STATISTICS",
        category: "Performance",
        summary: "Optimizer statistics and STALE_STATS flags for tables.",
    },
    OracleDictView {
        name: "DBA_SCHEDULER_JOBS",
        category: "Scheduler",
        summary: "All DBMS_SCHEDULER jobs, schedules, state, and failure counts.",
    },
    OracleDictView {
        name: "DBA_SCHEDULER_JOB_RUN_DETAILS",
        category: "Scheduler",
        summary: "Execution history, duration, and error messages for scheduler jobs.",
    },
    OracleDictView {
        name: "DBA_DATAPUMP_JOBS",
        category: "Data Pump",
        summary: "Active and stopped Data Pump export/import jobs.",
    },
    OracleDictView {
        name: "DBA_HIST_SNAPSHOT",
        category: "AWR",
        summary: "AWR snapshot IDs and begin/end interval timestamps (Diagnostics Pack).",
    },
    OracleDictView {
        name: "DBA_HIST_SQLSTAT",
        category: "AWR",
        summary: "Historical SQL execution statistics per AWR snapshot (Diagnostics Pack).",
    },
    OracleDictView {
        name: "DBA_HIST_ACTIVE_SESS_HISTORY",
        category: "AWR",
        summary: "Persisted ASH samples in AWR (Diagnostics Pack).",
    },
    OracleDictView {
        name: "DBA_ADVISOR_FINDINGS",
        category: "AWR/ADDM",
        summary: "ADDM and SQL Advisor findings and impact percentages.",
    },
    OracleDictView {
        name: "DBA_SQL_PLAN_BASELINES",
        category: "Performance",
        summary: "SQL Plan Management (SPM) accepted and fixed execution plan baselines.",
    },
    OracleDictView {
        name: "DBA_OUTSTANDING_ALERTS",
        category: "Health",
        summary: "Open server-generated threshold alerts.",
    },
    OracleDictView {
        name: "V$RMAN_BACKUP_JOB_DETAILS",
        category: "Backup",
        summary: "History, status, throughput, and compression ratio of RMAN backup jobs.",
    },
    OracleDictView {
        name: "V$RECOVERY_FILE_DEST",
        category: "Backup",
        summary: "Fast Recovery Area (FRA) space limit, used bytes, and reclaimable bytes.",
    },
    OracleDictView {
        name: "V$FLASH_RECOVERY_AREA_USAGE",
        category: "Backup",
        summary: "Breakdown of Fast Recovery Area space usage by file type.",
    },
    OracleDictView {
        name: "V$ARCHIVED_LOG",
        category: "Backup",
        summary: "Archived redo log history, sequence numbers, and completion times.",
    },
    OracleDictView {
        name: "V$RESTORE_POINT",
        category: "Backup",
        summary: "Normal and guaranteed Flashback Database restore points.",
    },
    OracleDictView {
        name: "V$DATAGUARD_STATS",
        category: "Data Guard",
        summary: "Data Guard transport lag, apply lag, and estimated startup time.",
    },
    OracleDictView {
        name: "V$MANAGED_STANDBY",
        category: "Data Guard",
        summary: "Status of Data Guard MRP0, RFS, and LNS background processes.",
    },
    OracleDictView {
        name: "GV$INSTANCE",
        category: "RAC",
        summary: "Status and startup information for every instance in a RAC cluster.",
    },
    OracleDictView {
        name: "GV$ACTIVE_SESSION_HISTORY",
        category: "Performance",
        summary: "Cluster-wide 1-second Active Session History (ASH) samples.",
    },
    OracleDictView {
        name: "UNIFIED_AUDIT_TRAIL",
        category: "Security",
        summary: "Oracle 12c+ Unified Auditing trail records across all policies.",
    },
    OracleDictView {
        name: "DBA_POLICIES",
        category: "Security",
        summary: "Virtual Private Database (VPD / DBMS_RLS) row-level security policies.",
    },
    OracleDictView {
        name: "V$ENCRYPTION_WALLET",
        category: "Security",
        summary: "Transparent Data Encryption (TDE) keystore status and wallet type.",
    },
    OracleDictView {
        name: "V$ENCRYPTED_TABLESPACES",
        category: "Security",
        summary: "Tablespaces encrypted with Transparent Data Encryption (TDE).",
    },
    OracleDictView {
        name: "DBA_TAB_PARTITIONS",
        category: "Partitioning",
        summary: "Table partition bounds, tablespaces, compression, and row statistics.",
    },
    OracleDictView {
        name: "DBA_IND_PARTITIONS",
        category: "Partitioning",
        summary: "Local and global index partitions including UNUSABLE status.",
    },
    OracleDictView {
        name: "DBA_MVIEWS",
        category: "Materialized Views",
        summary: "Materialized views, refresh mode, staleness, and last refresh timestamp.",
    },
    OracleDictView {
        name: "DBA_MVIEW_LOGS",
        category: "Materialized Views",
        summary: "Materialized view logs supporting fast incremental refresh.",
    },
    OracleDictView {
        name: "DBA_QUEUES",
        category: "Advanced Queuing",
        summary: "Oracle Advanced Queuing (AQ) queues and enqueue/dequeue state.",
    },
    OracleDictView {
        name: "DBA_RSRC_PLANS",
        category: "Resource Manager",
        summary: "Database Resource Manager plans and status.",
    },
    OracleDictView {
        name: "V$UNDOSTAT",
        category: "Storage",
        summary: "10-minute undo generation, tuned retention, and ORA-01555 error counters.",
    },
    OracleDictView {
        name: "ALL_PLSQL_OBJECT_SETTINGS",
        category: "PL/SQL",
        summary: "PL/SQL optimization level, native/interpreted code type, and warning flags.",
    },
    OracleDictView {
        name: "USER_JSON_DUALITY_VIEWS",
        category: "23ai / JSON",
        summary: "Oracle 23ai/26ai JSON Relational Duality Views owned by the current user.",
    },
    OracleDictView {
        name: "ALL_VECTOR_INDEXES",
        category: "23ai / AI Vector",
        summary: "Oracle 23ai/26ai HNSW and IVF AI Vector Search indexes.",
    },
];

pub const ORACLE_OPTIMIZER_HINTS: &[OracleOptimizerHint] = &[
    OracleOptimizerHint {
        name: "FULL",
        syntax: "FULL(table_alias)",
        summary: "Force a full table scan on the specified table.",
    },
    OracleOptimizerHint {
        name: "INDEX",
        syntax: "INDEX(table_alias index_name)",
        summary: "Use an index scan on the specified table/index.",
    },
    OracleOptimizerHint {
        name: "INDEX_FFS",
        syntax: "INDEX_FFS(table_alias index_name)",
        summary: "Force an index fast full scan.",
    },
    OracleOptimizerHint {
        name: "INDEX_RS_ASC",
        syntax: "INDEX_RS_ASC(table_alias index_name)",
        summary: "Force an ascending index range scan.",
    },
    OracleOptimizerHint {
        name: "INDEX_RS_DESC",
        syntax: "INDEX_RS_DESC(table_alias index_name)",
        summary: "Force a descending index range scan.",
    },
    OracleOptimizerHint {
        name: "INDEX_SS",
        syntax: "INDEX_SS(table_alias index_name)",
        summary: "Force an index skip scan.",
    },
    OracleOptimizerHint {
        name: "NO_INDEX",
        syntax: "NO_INDEX(table_alias index_name)",
        summary: "Disallow using the specified index.",
    },
    OracleOptimizerHint {
        name: "LEADING",
        syntax: "LEADING(t1 t2 ...)",
        summary: "Force the join order starting with the listed tables.",
    },
    OracleOptimizerHint {
        name: "ORDERED",
        syntax: "ORDERED",
        summary: "Join tables in the exact order listed in the FROM clause.",
    },
    OracleOptimizerHint {
        name: "USE_NL",
        syntax: "USE_NL(table_alias)",
        summary: "Join each specified table as the inner side of a Nested Loops join.",
    },
    OracleOptimizerHint {
        name: "USE_HASH",
        syntax: "USE_HASH(table_alias)",
        summary: "Join each specified table using a Hash Join.",
    },
    OracleOptimizerHint {
        name: "USE_MERGE",
        syntax: "USE_MERGE(table_alias)",
        summary: "Join each specified table using a Sort-Merge Join.",
    },
    OracleOptimizerHint {
        name: "NO_USE_NL",
        syntax: "NO_USE_NL(table_alias)",
        summary: "Exclude Nested Loops join for the specified table.",
    },
    OracleOptimizerHint {
        name: "NO_USE_HASH",
        syntax: "NO_USE_HASH(table_alias)",
        summary: "Exclude Hash Join for the specified table.",
    },
    OracleOptimizerHint {
        name: "SWAP_JOIN_INPUTS",
        syntax: "SWAP_JOIN_INPUTS(table_alias)",
        summary: "Make the specified table the build input of a Hash Join.",
    },
    OracleOptimizerHint {
        name: "PARALLEL",
        syntax: "PARALLEL(table_alias degree)",
        summary: "Execute scans/DML in parallel with the given degree (or AUTO).",
    },
    OracleOptimizerHint {
        name: "NO_PARALLEL",
        syntax: "NO_PARALLEL(table_alias)",
        summary: "Override table/index parallel degree to serial execution.",
    },
    OracleOptimizerHint {
        name: "APPEND",
        syntax: "APPEND",
        summary: "Perform direct-path INSERT above the high-water mark.",
    },
    OracleOptimizerHint {
        name: "APPEND_VALUES",
        syntax: "APPEND_VALUES",
        summary: "Perform direct-path INSERT ... VALUES (bulk FORALL).",
    },
    OracleOptimizerHint {
        name: "ALL_ROWS",
        syntax: "ALL_ROWS",
        summary: "Optimize for best overall throughput (minimum total resource cost).",
    },
    OracleOptimizerHint {
        name: "FIRST_ROWS",
        syntax: "FIRST_ROWS(n)",
        summary: "Optimize for fastest response time to return the first n rows.",
    },
    OracleOptimizerHint {
        name: "GATHER_PLAN_STATISTICS",
        syntax: "GATHER_PLAN_STATISTICS",
        summary: "Capture row-source actuals (A-Rows, A-Time, Buffers) for DBMS_XPLAN.DISPLAY_CURSOR.",
    },
    OracleOptimizerHint {
        name: "MONITOR",
        syntax: "MONITOR",
        summary: "Force Real-Time SQL Monitoring (V$SQL_MONITOR) even for short queries.",
    },
    OracleOptimizerHint {
        name: "NO_MONITOR",
        syntax: "NO_MONITOR",
        summary: "Disable Real-Time SQL Monitoring for this statement.",
    },
    OracleOptimizerHint {
        name: "RESULT_CACHE",
        syntax: "RESULT_CACHE",
        summary: "Cache the query result set in the SGA server result cache.",
    },
    OracleOptimizerHint {
        name: "NO_RESULT_CACHE",
        syntax: "NO_RESULT_CACHE",
        summary: "Bypass the SGA server result cache.",
    },
    OracleOptimizerHint {
        name: "MATERIALIZE",
        syntax: "MATERIALIZE",
        summary: "Materialize a WITH-clause CTE into a temporary table.",
    },
    OracleOptimizerHint {
        name: "INLINE",
        syntax: "INLINE",
        summary: "Inline a WITH-clause CTE into the main query instead of materializing.",
    },
    OracleOptimizerHint {
        name: "MERGE",
        syntax: "MERGE(view_alias)",
        summary: "Merge a view or inline subquery into the outer query block.",
    },
    OracleOptimizerHint {
        name: "NO_MERGE",
        syntax: "NO_MERGE(view_alias)",
        summary: "Prevent merging a view or inline subquery.",
    },
    OracleOptimizerHint {
        name: "PUSH_PRED",
        syntax: "PUSH_PRED(view_alias)",
        summary: "Push a join predicate into a non-merged view.",
    },
    OracleOptimizerHint {
        name: "NO_PUSH_PRED",
        syntax: "NO_PUSH_PRED(view_alias)",
        summary: "Prevent pushing a join predicate into a view.",
    },
    OracleOptimizerHint {
        name: "UNNEST",
        syntax: "UNNEST",
        summary: "Unnest a subquery into a join in the outer query.",
    },
    OracleOptimizerHint {
        name: "NO_UNNEST",
        syntax: "NO_UNNEST",
        summary: "Keep a subquery as a filter instead of unnesting.",
    },
    OracleOptimizerHint {
        name: "DRIVING_SITE",
        syntax: "DRIVING_SITE(remote_table)",
        summary: "Execute a distributed query at the remote database site.",
    },
    OracleOptimizerHint {
        name: "DYNAMIC_SAMPLING",
        syntax: "DYNAMIC_SAMPLING(level)",
        summary: "Control optimizer dynamic statistics sampling level (0–11).",
    },
    OracleOptimizerHint {
        name: "CARDINALITY",
        syntax: "CARDINALITY(table_alias rows)",
        summary: "Override the optimizer's estimated row count for a table.",
    },
    OracleOptimizerHint {
        name: "QB_NAME",
        syntax: "QB_NAME(block_name)",
        summary: "Assign a name to a query block for targeting hints.",
    },
    OracleOptimizerHint {
        name: "OPT_PARAM",
        syntax: "OPT_PARAM('param_name' 'value')",
        summary: "Override an optimizer parameter for this single SQL statement.",
    },
    OracleOptimizerHint {
        name: "NO_QUERY_TRANSFORMATION",
        syntax: "NO_QUERY_TRANSFORMATION",
        summary: "Disable all CBO query transformations for debugging.",
    },
    OracleOptimizerHint {
        name: "NO_ADAPTIVE_PLAN",
        syntax: "NO_ADAPTIVE_PLAN",
        summary: "Disable adaptive join switching for this statement.",
    },
    OracleOptimizerHint {
        name: "ENABLE_PARALLEL_DML",
        syntax: "ENABLE_PARALLEL_DML",
        summary: "Enable parallel DML for this statement without ALTER SESSION (12c+).",
    },
    OracleOptimizerHint {
        name: "MONITOR",
        syntax: "MONITOR",
        summary: "Force Real-Time SQL Monitoring (V$SQL_MONITOR) even for short queries.",
    },
    OracleOptimizerHint {
        name: "NO_MONITOR",
        syntax: "NO_MONITOR",
        summary: "Suppress Real-Time SQL Monitoring for this statement.",
    },
    OracleOptimizerHint {
        name: "OPT_PARAM",
        syntax: "OPT_PARAM('param_name', 'value')",
        summary: "Override an optimizer initialization parameter for a single statement.",
    },
    OracleOptimizerHint {
        name: "STAR_TRANSFORMATION",
        syntax: "STAR_TRANSFORMATION",
        summary: "Encourage bitmap star transformation on data warehouse star schemas.",
    },
    OracleOptimizerHint {
        name: "PQ_DISTRIBUTE",
        syntax: "PQ_DISTRIBUTE(table, outer_dist, inner_dist)",
        summary: "Control how parallel execution servers distribute rows between join inputs.",
    },
    OracleOptimizerHint {
        name: "INMEMORY",
        syntax: "INMEMORY",
        summary: "Enable Oracle Database In-Memory column store scan for this statement.",
    },
    OracleOptimizerHint {
        name: "NO_INMEMORY",
        syntax: "NO_INMEMORY",
        summary: "Bypass the In-Memory column store and use row-store access paths.",
    },
];

pub const PLSQL_PREDEFINED_EXCEPTIONS: &[PlsqlExceptionSpec] = &[
    PlsqlExceptionSpec {
        name: "NO_DATA_FOUND",
        ora_code: "ORA-01403",
        summary: "SELECT INTO returned zero rows.",
    },
    PlsqlExceptionSpec {
        name: "TOO_MANY_ROWS",
        ora_code: "ORA-01422",
        summary: "SELECT INTO returned more than one row.",
    },
    PlsqlExceptionSpec {
        name: "DUP_VAL_ON_INDEX",
        ora_code: "ORA-00001",
        summary: "Unique constraint or unique index violation.",
    },
    PlsqlExceptionSpec {
        name: "ZERO_DIVIDE",
        ora_code: "ORA-01476",
        summary: "Division by zero.",
    },
    PlsqlExceptionSpec {
        name: "VALUE_ERROR",
        ora_code: "ORA-06502",
        summary: "Arithmetic, conversion, truncation, or size constraint error.",
    },
    PlsqlExceptionSpec {
        name: "INVALID_NUMBER",
        ora_code: "ORA-01722",
        summary: "Conversion of character string to NUMBER failed in SQL.",
    },
    PlsqlExceptionSpec {
        name: "CURSOR_ALREADY_OPEN",
        ora_code: "ORA-06511",
        summary: "Attempted to OPEN an already open explicit cursor.",
    },
    PlsqlExceptionSpec {
        name: "INVALID_CURSOR",
        ora_code: "ORA-01001",
        summary: "Illegal cursor operation (e.g., closing an unopened cursor).",
    },
    PlsqlExceptionSpec {
        name: "CASE_NOT_FOUND",
        ora_code: "ORA-06592",
        summary: "CASE statement matched no WHEN branch and had no ELSE.",
    },
    PlsqlExceptionSpec {
        name: "TIMEOUT_ON_RESOURCE",
        ora_code: "ORA-00051",
        summary: "Timeout waiting for a database resource.",
    },
    PlsqlExceptionSpec {
        name: "COLLECTION_IS_NULL",
        ora_code: "ORA-06531",
        summary: "Referenced an uninitialized nested table or VARRAY.",
    },
    PlsqlExceptionSpec {
        name: "SUBSCRIPT_OUTSIDE_LIMIT",
        ora_code: "ORA-06532",
        summary: "Collection index outside legal bounds.",
    },
    PlsqlExceptionSpec {
        name: "PROGRAM_ERROR",
        ora_code: "ORA-06501",
        summary: "Internal PL/SQL error.",
    },
    PlsqlExceptionSpec {
        name: "STORAGE_ERROR",
        ora_code: "ORA-06500",
        summary: "PL/SQL ran out of memory.",
    },
    PlsqlExceptionSpec {
        name: "OTHERS",
        ora_code: "ANY",
        summary: "Catch-all exception handler (always re-raise or log).",
    },
];

pub const PLSQL_ATTRIBUTES: &[(&str, &str)] = &[
    (
        "%TYPE",
        "Anchor a variable's data type to a table column or another variable.",
    ),
    (
        "%ROWTYPE",
        "Declare a record matching every column of a table, view, or cursor.",
    ),
    (
        "%FOUND",
        "TRUE if the most recent DML or FETCH affected or returned at least one row.",
    ),
    (
        "%NOTFOUND",
        "TRUE if the most recent DML or FETCH affected or returned zero rows.",
    ),
    (
        "%ROWCOUNT",
        "Number of rows affected by the most recent SQL statement or fetched so far.",
    ),
    ("%ISOPEN", "TRUE if the explicit cursor is currently open."),
    (
        "%BULK_ROWCOUNT",
        "Array of rows affected by each iteration of a FORALL statement.",
    ),
    (
        "%BULK_EXCEPTIONS",
        "Collection of errors raised during FORALL ... SAVE EXCEPTIONS.",
    ),
];

/// Look up a built-in Oracle package by name (case-insensitive).
pub fn find_oracle_package(name: &str) -> Option<&'static OraclePackageSpec> {
    ORACLE_PACKAGES
        .iter()
        .find(|p| p.name.eq_ignore_ascii_case(name))
}

/// Filter optimizer hints matching a prefix (case-insensitive).
pub fn matching_optimizer_hints(prefix: &str) -> Vec<&'static OracleOptimizerHint> {
    let p = prefix.trim().to_ascii_uppercase();
    ORACLE_OPTIMIZER_HINTS
        .iter()
        .filter(|h| p.is_empty() || h.name.starts_with(&p))
        .collect()
}

/// Filter Oracle data dictionary views matching a prefix (case-insensitive).
pub fn matching_dictionary_views(prefix: &str) -> Vec<&'static OracleDictView> {
    let p = prefix.trim().to_ascii_uppercase();
    ORACLE_DICTIONARY_VIEWS
        .iter()
        .filter(|v| p.is_empty() || v.name.starts_with(&p))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_builtin_packages_and_members() {
        let pkg = find_oracle_package("dbms_output").expect("DBMS_OUTPUT");
        assert!(pkg.members.iter().any(|m| m.name == "PUT_LINE"));
        assert!(find_oracle_package("DBMS_SCHEDULER").is_some());
        assert!(find_oracle_package("UTL_RECOMP").is_some());
        assert!(find_oracle_package("DBMS_XPLAN").is_some());
    }

    #[test]
    fn filters_dictionary_views_and_hints() {
        let v_views = matching_dictionary_views("v$sql");
        assert!(v_views.iter().any(|v| v.name == "V$SQL"));
        assert!(v_views.iter().any(|v| v.name == "V$SQLAREA"));

        let hints = matching_optimizer_hints("use_");
        assert!(hints.iter().any(|h| h.name == "USE_HASH"));
        assert!(hints.iter().any(|h| h.name == "USE_NL"));
    }
}
