//! `sqlly-cli check`: Migration Preflight for a pipeline.

use std::path::{Path, PathBuf};

use sqlly_services::drift::baseline::{self, Baseline};
use sqlly_services::drift::check::engine::{Version, engine_named};
use sqlly_services::drift::check::folders::{self, Loaded, Tool};
use sqlly_services::drift::check::render::{self, Verdict};
use sqlly_services::drift::check::rules::RULES;
use sqlly_services::drift::check::{self as preflight, Report, Severity};

use crate::agent::{CliError, ExitCode, emit, print_json};
use crate::fs_atomic::{
    read_to_string_bounded, write_bytes_atomic, write_stdout_ignoring_broken_pipe,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Format {
    Text,
    Json,
    /// SARIF 2.1.0, for code scanning.
    Sarif,
    /// Markdown for a pull or merge request comment.
    Comment,
    /// GitHub Actions annotations.
    Github,
    /// GitLab code quality report.
    Gitlab,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum FailOn {
    Error,
    Warning,
    Info,
    None,
}

impl FailOn {
    fn threshold(self) -> Option<Severity> {
        match self {
            Self::Error => Some(Severity::Error),
            Self::Warning => Some(Severity::Warning),
            Self::Info => Some(Severity::Info),
            Self::None => None,
        }
    }
}

/// Check migration files for statements that lock, rewrite or lose data. Runs nothing and connects to nothing. Exit code: 0 passed, 4 findings, 5 something was not checked, 2 wrong use, 1 failed.
#[derive(Debug, clap::Args)]
pub struct Args {
    /// Migration files or folders. A file is read with the ones before it in its folder, so that the schema it changes is known. Default: the current folder.
    paths: Vec<PathBuf>,
    /// Database engine, such as postgres, mysql, mariadb, sqlserver, oracle, sqlite or clickhouse. Not needed when the files or the baseline name it.
    #[arg(long, value_name = "ENGINE")]
    engine: Option<String>,
    /// Version of the database server, such as 16 or 8.0.36. Without it the rules of the newest version are used.
    #[arg(long, value_name = "VERSION")]
    engine_version: Option<String>,
    /// Migration tool: flyway, liquibase, golang-migrate, dbmate, prisma, rails, supabase, goose, sql-migrate or plain. Recognised from the files when absent.
    #[arg(long, value_name = "TOOL")]
    tool: Option<String>,
    /// Check only the migrations after this one, such as V41 or 20240131120000.
    #[arg(long, value_name = "NAME")]
    after: Option<String>,
    /// Schema baseline from `drift baseline`: tells column types and which code uses what is dropped.
    #[arg(long, value_name = "FILE")]
    baseline: Option<PathBuf>,
    /// Least severity that fails the check.
    #[arg(long, value_enum, default_value_t = FailOn::Warning)]
    fail_on: FailOn,
    /// Pass even when a statement could not be checked.
    #[arg(long)]
    allow_unchecked: bool,
    /// Check the parts that undo a migration too.
    #[arg(long)]
    include_down: bool,
    #[arg(long, value_enum, default_value_t = Format::Text)]
    format: Format,
    /// Also write the report to a file, such as sarif=check.sarif. Repeat for more.
    #[arg(long, value_name = "FORMAT=FILE")]
    write: Vec<String>,
    /// List the rules and stop.
    #[arg(long)]
    list_rules: bool,
}

pub async fn run(args: Args, json: bool) -> ExitCode {
    if args.list_rules {
        return list_rules(json);
    }
    let report = match check(&args) {
        Ok(report) => report,
        Err(error) => return emit(json, None, Err(error)),
    };
    if let Err(error) = write_files(&args.write, &report) {
        return emit(json, None, Err(error));
    }
    let verdict = render::verdict(&report, args.fail_on.threshold(), args.allow_unchecked);
    if json {
        print_json(&serde_json::json!({
            "ok": verdict == Verdict::Passed,
            "data": render::json(&report),
        }));
    } else if let Err(error) =
        write_stdout_ignoring_broken_pipe(rendered(args.format, &report).as_bytes())
    {
        return emit(json, None, Err(CliError::io(error.to_string())));
    }
    match verdict {
        Verdict::Passed => ExitCode::Ok,
        Verdict::Failed => ExitCode::AssertionFailed,
        Verdict::NotProven => ExitCode::NotProven,
    }
}

fn list_rules(json: bool) -> ExitCode {
    let text = RULES
        .iter()
        .map(|r| format!("{:<28} {:<8} {}", r.id, r.severity.id(), r.summary))
        .collect::<Vec<_>>()
        .join("\n");
    let data = RULES
        .iter()
        .map(|r| serde_json::json!({"id": r.id, "severity": r.severity.id(), "summary": r.summary}))
        .collect::<Vec<_>>();
    emit(json, Some(text), Ok(data.into()))
}

fn rendered(format: Format, report: &Report) -> String {
    let pretty = |value: serde_json::Value| format!("{value:#}\n");
    match format {
        Format::Text => render::text(report),
        Format::Json => pretty(render::json(report)),
        Format::Sarif => pretty(render::sarif(report)),
        Format::Comment => render::comment(report),
        Format::Github => render::github(report),
        Format::Gitlab => pretty(render::gitlab(report)),
    }
}

fn write_target(text: &str) -> Result<(Format, &Path), CliError> {
    let wrong = || {
        CliError::usage(format!(
            "--write takes FORMAT=FILE with text, json, sarif, comment, github or gitlab, not \"{text}\""
        ))
    };
    let (format, file) = text.split_once('=').ok_or_else(wrong)?;
    let format = <Format as clap::ValueEnum>::from_str(format, true).map_err(|_| wrong())?;
    if file.is_empty() {
        return Err(wrong());
    }
    Ok((format, Path::new(file)))
}

fn write_files(targets: &[String], report: &Report) -> Result<(), CliError> {
    for target in targets {
        let (format, file) = write_target(target)?;
        write_bytes_atomic(file, rendered(format, report).as_bytes())
            .map_err(|e| CliError::io(format!("{}: {e:#}", file.display())))?;
    }
    Ok(())
}

pub(super) fn read_baseline(path: &Path) -> Result<Baseline, CliError> {
    let text = read_to_string_bounded(path, baseline::MAX_BYTES)
        .map_err(|e| CliError::io(format!("{}: {e:#}", path.display())))?;
    Baseline::parse(&text).map_err(|e| CliError::usage(format!("{}: {e}", path.display())))
}

fn check(args: &Args) -> Result<Report, CliError> {
    // Said before the work instead of after it.
    for target in &args.write {
        write_target(target)?;
    }
    let tool = match &args.tool {
        None => None,
        Some(name) => Some(
            Tool::ALL
                .into_iter()
                .find(|t| t.id().eq_ignore_ascii_case(name))
                .ok_or_else(|| {
                    CliError::usage(format!(
                        "unknown migration tool \"{name}\"; known are {}",
                        Tool::ALL.map(Tool::id).join(", ")
                    ))
                })?,
        ),
    };
    let baseline = args.baseline.as_deref().map(read_baseline).transpose()?;
    let base = std::env::current_dir().map_err(|e| CliError::io(e.to_string()))?;
    let here = [PathBuf::from(".")];
    let paths = if args.paths.is_empty() {
        &here[..]
    } else {
        &args.paths[..]
    };
    let Loaded {
        migrations,
        unreadable,
        engine,
    } = folders::load(&base, paths, tool, args.after.as_deref()).map_err(CliError::usage)?;
    let db = match &args.engine {
        Some(name) => engine_named(name)
            .ok_or_else(|| CliError::usage(format!("unknown database engine \"{name}\"")))?,
        None => engine
            .or(baseline.as_ref().map(|b| b.engine))
            .ok_or_else(|| {
                CliError::usage("name the database with --engine, such as --engine postgres")
            })?,
    };
    if !preflight::is_supported(db) {
        return Err(CliError::usage(format!(
            "SQLly cannot check migrations for {}",
            db.display_name()
        )));
    }
    if let Some(baseline) = &baseline
        && !preflight::baseline_fits(baseline, db)
    {
        return Err(CliError::usage(format!(
            "the baseline is from {} and the migrations are for {}",
            baseline.engine.display_name(),
            db.display_name()
        )));
    }
    let version = match &args.engine_version {
        Some(text) => Some(Version::parse(text).ok_or_else(|| {
            CliError::usage(format!(
                "\"{text}\" is not a server version, such as 16 or 8.0.36"
            ))
        })?),
        None => baseline
            .as_ref()
            .and_then(|b| Version::parse(b.server_version.as_deref()?)),
    };
    let options = preflight::Options {
        db,
        version,
        baseline: baseline.as_ref(),
        include_down: args.include_down,
    };
    let mut report = preflight::check(&options, &migrations);
    report.unreadable = unreadable;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;
    use sqlly_lang::sqlmodel::DatabaseType;

    #[derive(clap::Parser)]
    struct Cli {
        #[command(flatten)]
        args: Args,
    }

    fn args(list: &[&str]) -> Args {
        Cli::try_parse_from([&["check"][..], list].concat())
            .unwrap_or_else(|e| panic!("{e}"))
            .args
    }

    #[tokio::test]
    async fn exit_codes_are_the_documented_ones() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str, text: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, text).unwrap();
            path.to_string_lossy().into_owned()
        };
        let clean = file("clean.sql", "SELECT 1;");
        let bad = file("bad.sql", "DROP TABLE t;");
        let unread = file("unread.sql", "FROB t;");
        let pg = ["--engine", "postgres"];
        for (list, expected) in [
            (vec![clean.as_str()], ExitCode::Ok),
            (vec![bad.as_str()], ExitCode::AssertionFailed),
            (vec![bad.as_str(), "--fail-on", "none"], ExitCode::Ok),
            (vec![unread.as_str()], ExitCode::NotProven),
            (vec![unread.as_str(), "--allow-unchecked"], ExitCode::Ok),
            (vec![clean.as_str(), "--write", "nonsense"], ExitCode::Usage),
            (vec![clean.as_str(), "--tool", "make"], ExitCode::Usage),
        ] {
            let all = [&pg[..], &list[..]].concat();
            assert_eq!(run(args(&all), true).await, expected, "{list:?}");
        }
        let unnamed = run(args(&[&clean]), true).await;
        assert_eq!(unnamed, ExitCode::Usage);
    }

    /// Its types and names would clear or accuse the wrong statements.
    #[test]
    fn a_baseline_of_another_engine_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let sql = dir.path().join("1.sql");
        std::fs::write(&sql, "SELECT 1;").unwrap();
        let file = dir.path().join("baseline.json");
        let sql = sql.to_string_lossy().into_owned();
        for (engine, fits) in [(DatabaseType::Neon, true), (DatabaseType::SqlServer, false)] {
            std::fs::write(&file, Baseline::empty(engine).to_text()).unwrap();
            let baseline = file.to_string_lossy();
            let args = args(&["--engine", "postgres", "--baseline", &baseline, &sql]);
            assert_eq!(check(&args).is_ok(), fits, "{engine:?}");
        }
    }

    #[test]
    fn a_report_is_written_beside_the_output() {
        let dir = tempfile::tempdir().unwrap();
        let sql = dir.path().join("1.sql");
        std::fs::write(&sql, "DROP TABLE t;").unwrap();
        let out = dir.path().join("out.sarif");
        let write = format!("sarif={}", out.display());
        let args = args(&[
            "--engine",
            "postgres",
            "--write",
            &write,
            &sql.to_string_lossy(),
        ]);
        write_files(&args.write, &check(&args).unwrap()).unwrap();
        let log: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
        assert_eq!(log["version"], "2.1.0");
        assert_eq!(log["runs"][0]["results"][0]["ruleId"], "drop-table");
    }

    #[tokio::test]
    async fn what_no_rule_looked_at_does_not_exit_zero() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("1.sql");
        let file = path.to_string_lossy().into_owned();
        let mut passed = Vec::new();
        for (engine, sql) in [
            ("postgres", "EXPLAIN ANALYZE DELETE FROM t;"),
            ("postgres", "SELECT app.purge_orders(30);"),
            (
                "postgres",
                "ALTER TABLE t ADD c int DEFAULT 1 REFERENCES u (id);",
            ),
            ("mysql", "ALTER TABLE t ADD CONSTRAINT c CHECK (a > 0);"),
            (
                "mariadb",
                "ALTER TABLE t ADD CONSTRAINT f FOREIGN KEY (a) REFERENCES u (id);",
            ),
        ] {
            std::fs::write(&path, sql).unwrap();
            if run(args(&["--engine", engine, &file]), true).await == ExitCode::Ok {
                passed.push(sql);
            }
        }
        assert!(passed.is_empty(), "{passed:?}");
    }
}
