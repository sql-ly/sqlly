//! The plan of a ranked statement, and an honest name for what it is: the
//! plan the server used, or one made now that may differ from it.

use serde::{Deserialize, Serialize};
use sqlly_core::DatabaseType;
use sqlly_intel::plans::{
    ExecutionPlan, ExplainOptions, PlanDialect, explain_sql_with_options, parse_captured_plan,
};
use sqlly_intel::query::safety::{classify_select_only_for, is_single_statement_for};
use tokio_util::sync::CancellationToken;

use super::snapshot::Ranked;
use super::stats::{PlanRef, pg_facts, stored_plan_sql};
use super::{Engine, Target};
use crate::QueryEvent;
use crate::plan_capture::collect_plan_documents;
use crate::tool_read::{ReadError, ToolTable};

/// Where a plan came from. Saved with plan history.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// Held by the server: the plan it used.
    Stored,
    /// Made now without parameter values. The one that ran may differ.
    Generic,
    /// Made now for one recorded run. Other values may get another plan.
    Sample,
    /// Made now for this exact text, not run.
    Estimated,
    /// The statement was run just now to measure it.
    Measured,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CaptureError {
    #[error("this login may not see the statement's text")]
    TextHidden,
    #[error("the statement has parameters and the server kept no values to plan it with")]
    NeedsValues,
    #[error("the server cut the recorded statement short")]
    SampleCutOff,
    #[error("the server has no plan for this kind of statement")]
    NotPlannable,
    #[error("the server no longer holds this statement's plan")]
    Gone,
    #[error("only a statement that reads can be measured")]
    NotARead,
    #[error("this engine cannot measure a statement")]
    CannotMeasure,
    #[error("the plan could not be read: {0}")]
    Unreadable(String),
    #[error(transparent)]
    Read(#[from] ReadError),
}

#[derive(Clone, Debug)]
pub struct Captured {
    pub origin: Origin,
    /// Text the plans belong to.
    pub sql: String,
    /// One entry per plan of the statement, the one used last first.
    pub plans: Vec<Vec<ExecutionPlan>>,
}

/// Get the statement's plan without running it.
pub async fn capture(
    target: &Target,
    statement: &Ranked,
    cancel: &CancellationToken,
) -> Result<Captured, CaptureError> {
    if let Some(plan) = &statement.plan {
        return stored(target, statement, plan, cancel).await;
    }
    let db = target.profile.database_type;
    let (origin, sql) = match target.engine {
        Engine::Postgres => {
            let sql = statement.text.clone().ok_or(CaptureError::TextHidden)?;
            if has_dollar_parameters(&sql) {
                if pg_facts(target, cancel).await?.version < 160_000 {
                    return Err(CaptureError::NeedsValues);
                }
                (Origin::Generic, sql)
            } else {
                (Origin::Estimated, sql)
            }
        }
        _ => recorded(target.engine, statement)?,
    };
    let sql = plannable(db, &sql)?;
    let mut options = ExplainOptions::estimated_defaults();
    options.pg.generic_plan = origin == Origin::Generic;
    // Names the schema of each table; two schemas can hold the same name.
    options.pg.verbose = true;
    let plans = explain(target, statement, &sql, &options, false, cancel).await?;
    Ok(Captured {
        origin,
        sql,
        plans: vec![plans],
    })
}

/// The text [`measure`] would run, or why it cannot. Ask the user with this
/// text before calling [`measure`].
pub fn measurable(
    engine: Engine,
    db: DatabaseType,
    statement: &Ranked,
) -> Result<String, CaptureError> {
    let sql = match engine {
        Engine::ClickHouse => return Err(CaptureError::CannotMeasure),
        Engine::MySql | Engine::MariaDb => recorded(engine, statement)?.1,
        Engine::Postgres | Engine::SqlServer | Engine::Oracle => {
            let sql = statement.text.clone().ok_or(CaptureError::TextHidden)?;
            let parameters = match engine {
                Engine::Postgres => has_dollar_parameters(&sql),
                Engine::SqlServer => sql.contains('@'),
                // A colon outside a literal is a bind; inside one it only
                // costs an offer that could have been made.
                _ => sql.contains(':'),
            };
            if parameters {
                return Err(CaptureError::NeedsValues);
            }
            sql
        }
    };
    let sql = plannable(db, &sql)?;
    if !classify_select_only_for(db, &sql).select_only {
        return Err(CaptureError::NotARead);
    }
    Ok(sql)
}

/// Run a read once to get its measured plan. `sql` comes from
/// [`measurable`], after the user agreed; it is checked again here.
pub async fn measure(
    target: &Target,
    statement: &Ranked,
    sql: &str,
    cancel: &CancellationToken,
) -> Result<Captured, CaptureError> {
    let db = target.profile.database_type;
    if !is_single_statement_for(db, sql) || !classify_select_only_for(db, sql).select_only {
        return Err(CaptureError::NotARead);
    }
    let options = ExplainOptions::actual_defaults();
    // SET STATISTICS XML OFF follows on the next line.
    let text = match target.engine {
        Engine::SqlServer => format!("{sql}\n;"),
        _ => sql.to_string(),
    };
    let plans = explain(target, statement, &text, &options, true, cancel).await?;
    Ok(Captured {
        origin: Origin::Measured,
        sql: sql.to_string(),
        plans: vec![plans],
    })
}

/// A recorded run with real values, or normalised text that has none.
fn recorded(engine: Engine, statement: &Ranked) -> Result<(Origin, String), CaptureError> {
    if let Some(sample) = &statement.sample {
        // MySQL ends a cut sample with dots; ClickHouse cuts at 100,000
        // bytes unless told otherwise.
        let cut = match engine {
            Engine::ClickHouse => sample.len() >= 100_000,
            _ => sample.ends_with("..."),
        };
        return if cut {
            Err(CaptureError::SampleCutOff)
        } else {
            Ok((Origin::Sample, sample.clone()))
        };
    }
    let text = statement.text.clone().ok_or(CaptureError::TextHidden)?;
    if text.contains('?') || text.contains("...") {
        return Err(CaptureError::NeedsValues);
    }
    Ok((Origin::Estimated, text))
}

/// One statement of a kind that has a plan. Anything else would let a second
/// statement run behind the word EXPLAIN.
fn plannable(db: DatabaseType, sql: &str) -> Result<String, CaptureError> {
    let sql = sql.trim().trim_end_matches(';').trim_end();
    let known = matches!(
        leading_keyword(sql).as_str(),
        "select" | "with" | "insert" | "update" | "delete" | "merge" | "replace" | "values"
    );
    if known && is_single_statement_for(db, sql) {
        Ok(sql.to_string())
    } else {
        Err(CaptureError::NotPlannable)
    }
}

/// The first word, lower case, past comments and opening brackets.
fn leading_keyword(sql: &str) -> String {
    let mut rest = sql;
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '(');
        let after = if let Some(comment) = rest.strip_prefix("--") {
            comment.split_once('\n').map(|(_, after)| after)
        } else if let Some(comment) = rest.strip_prefix("/*") {
            comment.split_once("*/").map(|(_, after)| after)
        } else {
            break;
        };
        rest = after.unwrap_or_default();
    }
    rest.chars()
        .take_while(char::is_ascii_alphabetic)
        .collect::<String>()
        .to_ascii_lowercase()
}

/// `$1` and the like, which pg_stat_statements puts in place of values.
pub(crate) fn has_dollar_parameters(sql: &str) -> bool {
    let bytes = sql.as_bytes();
    bytes.windows(2).enumerate().any(|(at, pair)| {
        pair[0] == b'$'
            && pair[1].is_ascii_digit()
            && (at == 0 || !(bytes[at - 1].is_ascii_alphanumeric() || bytes[at - 1] == b'_'))
    })
}

async fn stored(
    target: &Target,
    statement: &Ranked,
    plan: &PlanRef,
    cancel: &CancellationToken,
) -> Result<Captured, CaptureError> {
    let sql = stored_plan_sql(plan).ok_or(CaptureError::Gone)?;
    let table = target.read(&sql, cancel).await?;
    let dialect =
        crate::plan_dialect(target.profile.database_type).ok_or(CaptureError::NotPlannable)?;
    Ok(Captured {
        origin: Origin::Stored,
        sql: statement.text.clone().unwrap_or_default(),
        plans: read_stored(dialect, &table)?,
    })
}

fn read_stored(
    dialect: PlanDialect,
    table: &ToolTable,
) -> Result<Vec<Vec<ExecutionPlan>>, CaptureError> {
    let rows = 0..table.rows.len();
    let documents: Vec<String> = if table.column(&["plan_line"]).is_some() {
        // One operation per row; the reader wants them as one text.
        let lines: Vec<String> = rows
            .filter_map(|row| match table.cell(row, &["plan_line"])? {
                sqlly_core::CellValue::String(line) => Some(line.clone()),
                _ => None,
            })
            .collect();
        if lines.is_empty() {
            Vec::new()
        } else {
            vec![lines.join("\n")]
        }
    } else {
        rows.filter_map(|row| table.text(row, &["plan_document"]))
            .collect()
    };
    if documents.is_empty() {
        return Err(CaptureError::Gone);
    }
    let mut plans = Vec::new();
    let mut unreadable = None;
    for document in &documents {
        match parse_captured_plan(dialect, document) {
            Ok(parsed) => plans.push(parsed),
            Err(error) => unreadable = Some(error.to_string()),
        }
    }
    match unreadable {
        Some(error) if plans.is_empty() => Err(CaptureError::Unreadable(error)),
        _ => Ok(plans),
    }
}

async fn explain(
    target: &Target,
    statement: &Ranked,
    sql: &str,
    options: &ExplainOptions,
    actual: bool,
    cancel: &CancellationToken,
) -> Result<Vec<ExecutionPlan>, CaptureError> {
    let dialect =
        crate::plan_dialect(target.profile.database_type).ok_or(CaptureError::NotPlannable)?;
    let mut profile = target.profile.clone();
    // Names in the text resolve in the database it ran in. PostgreSQL's is
    // already the connected one.
    if matches!(
        target.engine,
        Engine::MySql | Engine::MariaDb | Engine::ClickHouse
    ) && let Some(database) = &statement.database
    {
        profile.database = Some(database.clone());
    }
    profile.enforce_read_only |= runs_read_only(target.engine, profile.database_type, sql);
    let script = explain_sql_with_options(dialect, options, actual, sql);
    let handle = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(ReadError::Cancelled.into()),
        handle = target.executor.execute_full_values(&profile, None, &script, 64) => {
            handle.map_err(|e| target.failed(sql, &e.to_string()))?
        }
    };
    let task_id = handle.task_id.clone();
    let (documents, server_error) = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            let _ = target.executor.cancel(&task_id).await;
            return Err(ReadError::Cancelled.into());
        }
        done = collect_plan_documents(handle, dialect) => done,
    };
    // A plan that arrived before an error is not a whole answer.
    if let Some(message) = server_error {
        return Err(target.failed(sql, &message).into());
    }
    let mut plans = Vec::new();
    for document in &documents {
        plans.append(
            &mut parse_captured_plan(dialect, document)
                .map_err(|e| CaptureError::Unreadable(e.to_string()))?,
        );
    }
    if plans.is_empty() {
        return Err(CaptureError::Gone);
    }
    Ok(plans)
}

/// Whether the server itself should refuse writes while it plans or measures
/// `sql`. A read can call a function that writes, and no reading of the text
/// shows that. SQL Server's functions cannot write, and Oracle's setting for
/// this would refuse the plan script.
fn runs_read_only(engine: Engine, db: DatabaseType, sql: &str) -> bool {
    matches!(engine, Engine::Postgres | Engine::MySql | Engine::MariaDb)
        && classify_select_only_for(db, sql).select_only
}

/// Run a script this module wrote and collect every result set. Unlike
/// [`Target::read`] it is not limited to reads: callers either only plan
/// statements or have the user's confirmation, and the connection's policy
/// still applies in the driver.
pub(crate) async fn run_script(
    target: &Target,
    session: Option<&str>,
    sql: &str,
    cancel: &CancellationToken,
) -> Result<Vec<ToolTable>, ReadError> {
    if cancel.is_cancelled() {
        return Err(ReadError::Cancelled);
    }
    let mut handle = target
        .executor
        .execute_full_values(&target.profile, session, sql, 64)
        .await
        .map_err(|e| target.failed(sql, &e.to_string()))?;
    let mut sets: Vec<ToolTable> = Vec::new();
    loop {
        let event = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                let _ = target.executor.cancel(&handle.task_id).await;
                return Err(ReadError::Cancelled);
            }
            event = handle.events.recv() => event,
        };
        match event {
            Some(QueryEvent::ResultSet { index, columns }) => {
                if sets.len() <= index {
                    sets.resize_with(index + 1, ToolTable::default);
                }
                sets[index].columns = columns;
            }
            Some(QueryEvent::Rows { index, rows }) => {
                if let Some(set) = sets.get_mut(index) {
                    set.rows.extend(rows);
                }
            }
            Some(QueryEvent::Error { message }) => return Err(target.failed(sql, &message)),
            Some(QueryEvent::Cancelled) => return Err(ReadError::Cancelled),
            Some(QueryEvent::Completed { .. }) => return Ok(sets),
            Some(_) => {}
            None => return Err(ReadError::EndedEarly),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::stats::Counters;
    use super::super::testing::table;
    use super::*;

    pub fn ranked(id: &str, text: &str) -> Ranked {
        Ranked {
            id: id.into(),
            text: Some(text.into()),
            sample: None,
            database: None,
            user: None,
            plan: None,
            plan_count: None,
            counters: Counters {
                calls: 10.0,
                total_ms: 1000.0,
                ..Counters::default()
            },
            share: 0.5,
            restarted: false,
            maybe_earlier: false,
        }
    }

    #[tokio::test]
    async fn an_error_shows_no_stored_value_of_a_masked_column() {
        use crate::tool_read::test_support::{Failing, mask_of, postgres};
        let said = "invalid input syntax for type integer: \"hunter2\"";
        let mut target = Target::new(
            Failing::new(Vec::new(), said),
            &postgres(),
            Default::default(),
        )
        .unwrap();
        target.mask = mask_of("tax_no");
        let sql = "SELECT tax_no::int FROM people";
        let stop = CancellationToken::new();
        let measured = measure(&target, &ranked("1", sql), sql, &stop).await;
        let scripted = run_script(&target, None, sql, &stop).await;
        let read = target.read(sql, &stop).await;
        for error in [
            measured.unwrap_err().to_string(),
            scripted.unwrap_err().to_string(),
            read.unwrap_err().to_string(),
        ] {
            assert!(error.contains("invalid input syntax"), "{error}");
            assert!(!error.contains("hunter2"), "{error}");
        }
    }

    #[test]
    fn a_second_statement_is_never_planned() {
        for sql in [
            "SELECT 1; DROP TABLE t",
            "DROP TABLE t",
            "/* SELECT */ TRUNCATE t",
            "",
        ] {
            assert_eq!(
                plannable(DatabaseType::Postgres, sql),
                Err(CaptureError::NotPlannable),
                "{sql}"
            );
        }
        assert_eq!(
            plannable(DatabaseType::Postgres, "/* app */ (SELECT 1) ;").as_deref(),
            Ok("/* app */ (SELECT 1)")
        );
    }

    #[test]
    fn a_write_or_a_statement_without_its_values_is_never_measured() {
        let pg =
            |sql: &str| measurable(Engine::Postgres, DatabaseType::Postgres, &ranked("1", sql));
        assert_eq!(pg("DELETE FROM t"), Err(CaptureError::NotARead));
        assert_eq!(
            pg("WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d"),
            Err(CaptureError::NotARead)
        );
        assert_eq!(
            pg("SELECT * FROM t WHERE id = $1"),
            Err(CaptureError::NeedsValues)
        );
        assert_eq!(pg("SELECT 1").as_deref(), Ok("SELECT 1"));
    }

    #[test]
    fn a_read_is_measured_where_a_function_cannot_write() {
        let pg = |sql| runs_read_only(Engine::Postgres, DatabaseType::Postgres, sql);
        assert!(pg("SELECT close_month(5)"));
        // Planning a write needs a transaction that would allow it.
        assert!(!pg("DELETE FROM t"));
        let sql = "SELECT close_month(5)";
        assert!(runs_read_only(Engine::MySql, DatabaseType::MySql, sql));
        assert!(!runs_read_only(Engine::Oracle, DatabaseType::Oracle, sql));
    }

    #[test]
    fn a_recorded_statement_that_was_cut_is_refused() {
        let mut statement = ranked("1", "SELECT ? FROM t");
        assert_eq!(
            recorded(Engine::MySql, &statement),
            Err(CaptureError::NeedsValues)
        );
        statement.sample = Some("SELECT 'abc...".into());
        assert_eq!(
            recorded(Engine::MySql, &statement),
            Err(CaptureError::SampleCutOff)
        );
        statement.sample = Some("SELECT 5 FROM t".into());
        assert_eq!(
            recorded(Engine::MySql, &statement),
            Ok((Origin::Sample, "SELECT 5 FROM t".into()))
        );
    }

    #[test]
    fn parameters_are_told_from_names_with_a_dollar() {
        assert!(has_dollar_parameters("SELECT $1"));
        assert!(has_dollar_parameters("a=$12"));
        assert!(!has_dollar_parameters("SELECT tab$1 FROM t"));
        assert!(!has_dollar_parameters("SELECT $"));
    }

    #[test]
    fn a_plan_the_server_dropped_is_reported_as_gone() {
        let empty = table(&["plan_document"], &[]);
        assert_eq!(
            read_stored(PlanDialect::SqlServer, &empty).unwrap_err(),
            CaptureError::Gone
        );
        let damaged = table(&["plan_document"], &[&["not a plan"]]);
        assert!(matches!(
            read_stored(PlanDialect::SqlServer, &damaged),
            Err(CaptureError::Unreadable(_))
        ));
    }
}
