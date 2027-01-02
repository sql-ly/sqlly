//! `sqlly-cli lint`: check, fix and format SQL files in a team's style.
//!
//! Exit codes: 0 when nothing reaches `--fail-on`; 1 when a file, the schema
//! or the database could not be read; 2 for wrong arguments or a style file
//! with a mistake in it; 4 when a finding does; 5 with `--require-complete`
//! when a part was not checked or there was no file to check.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use clap::ValueEnum;
use sqlly_intel::style_rules::output::{self, FileResult, Gap, Issue};
use sqlly_intel::style_rules::{
    Effective, FILE_NAME, FormatCheck, Lines, LintInput, LintSchema, Rule, Severity, StyleFile,
    check_format, discover, fix, glob_match, lint, sqlfluff,
};
use sqlly_lang::sqlformat::SqlDialect;

use crate::agent::{CliError, ExitCode, connections, emit, emit_incomplete, print_json};
use crate::fs_atomic::{read_to_string_bounded, write_bytes_atomic};

const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// Folders that hold copies or build results, never a team's own SQL.
const SKIPPED_FOLDERS: [&str; 4] = ["target", "node_modules", "dbt_packages", "dbt_modules"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Output {
    Text,
    Json,
    /// For code scanning.
    Sarif,
    /// GitHub Actions annotations.
    Github,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum FailOn {
    Info,
    Warning,
    Error,
    /// Report only.
    Never,
}

#[derive(Debug, clap::Args)]
#[command(after_help = "Exit codes:
  0  no finding reaches --fail-on
  1  a file, the schema or the database could not be read or written
  2  wrong arguments, or a mistake in the style file
  4  a finding reaches --fail-on
  5  a part was not checked or no file was found, with --require-complete")]
pub struct Args {
    /// Files and folders. Folders are searched for .sql files, except in
    /// hidden folders, target, node_modules, dbt_packages and dbt_modules.
    #[arg(value_name = "PATH", conflicts_with = "stdin")]
    paths: Vec<PathBuf>,
    /// Apply the fixes that cannot change results.
    #[arg(long)]
    fix: bool,
    /// Lay the files out in the team style.
    #[arg(long)]
    format: bool,
    /// How to report.
    #[arg(long, value_enum, default_value = "text")]
    output: Output,
    /// Read one script from standard input. With --fix or --format the
    /// result goes to standard output and the report to standard error.
    #[arg(long)]
    stdin: bool,
    /// The path to treat standard input as, to find its style file.
    #[arg(long, value_name = "PATH", requires = "stdin")]
    stdin_filename: Option<PathBuf>,
    /// Use this style file instead of the nearest .sqlly-style.yml.
    #[arg(long, value_name = "FILE")]
    config: Option<PathBuf>,
    /// The SQL dialect, such as postgresql, tsql or snowflake.
    #[arg(long)]
    dialect: Option<String>,
    /// Check table and column names against this saved connection.
    #[arg(long, value_name = "NAME")]
    connection: Option<String>,
    /// The database to read with --connection.
    #[arg(long, requires = "connection")]
    database: Option<String>,
    /// Leave out paths that match this pattern. May be repeated.
    #[arg(long, value_name = "PATTERN")]
    exclude: Vec<String>,
    /// The mildest finding that makes the command fail.
    #[arg(long, value_enum, default_value = "error")]
    fail_on: FailOn,
    /// Also fail when a part could not be checked, or no file was found.
    #[arg(long)]
    require_complete: bool,
    /// Turn a SQLFluff configuration into a style file, print it, and list
    /// the settings that could not be carried over.
    #[arg(
        long,
        value_name = "FILE",
        conflicts_with_all = ["paths", "stdin", "fix", "format", "connection"]
    )]
    import_sqlfluff: Option<PathBuf>,
}

pub async fn run(args: Args, json: bool) -> ExitCode {
    let json = json || args.output == Output::Json;
    if let Some(path) = &args.import_sqlfluff {
        return import(path, json);
    }
    match check(&args).await {
        Ok(done) => report(&args, json, done),
        Err(error) => emit(json, None, Err(error)),
    }
}

fn import(path: &Path, json: bool) -> ExitCode {
    let result = read_to_string_bounded(path, MAX_FILE_BYTES)
        .map_err(|e| CliError::io(format!("{e:#}")))
        .and_then(|text| {
            sqlfluff::import(&text).ok_or_else(|| {
                CliError::usage(format!(
                    "{} has no SQLFluff section ([sqlfluff] or [tool.sqlfluff.core])",
                    path.display()
                ))
            })
        });
    let import = match result {
        Ok(import) => import,
        Err(error) => return emit(json, None, Err(error)),
    };
    if !json {
        eprintln!("Save this as {FILE_NAME}.");
        for left in &import.left_out {
            eprintln!(
                "Not carried over: {}: {}.",
                left.setting,
                left.reason.summary()
            );
        }
    }
    let data = serde_json::json!({
        "style": import.style,
        "notCarriedOver": import.left_out.iter().map(|l| serde_json::json!({
            "setting": l.setting,
            "reason": l.reason.summary(),
        })).collect::<Vec<_>>(),
    });
    emit(json, Some(import.style), Ok(data))
}

/// A style file, and the schema its scripts describe.
struct Style {
    path: PathBuf,
    file: StyleFile,
    schema: Option<LintSchema>,
}

struct Done {
    files: Vec<FileResult>,
    /// Standard input after --fix or --format.
    rewritten: Option<String>,
    /// How many of the files checked have a style file, and how many ran on
    /// the default rules because they have none.
    styled: usize,
    unstyled: usize,
}

struct Checker<'a> {
    args: &'a Args,
    dialect: Option<SqlDialect>,
    connected: Option<LintSchema>,
    cwd: PathBuf,
    /// Style files by their path, so each is read once.
    styles: Vec<Style>,
    /// The style of each folder seen, as an index into `styles`.
    folders: HashMap<PathBuf, Option<usize>>,
}

async fn check(args: &Args) -> Result<Done, CliError> {
    let dialect = match &args.dialect {
        None => None,
        Some(name) => Some(SqlDialect::parse(name).ok_or_else(|| {
            let known: Vec<&str> = SqlDialect::all().iter().map(|d| d.as_str()).collect();
            CliError::usage(format!(
                "unknown dialect `{name}`; use one of {}",
                known.join(", ")
            ))
        })?),
    };
    let cwd = std::env::current_dir().map_err(|e| CliError::io(e.to_string()))?;
    let connected = match &args.connection {
        Some(name) => Some(connected_schema(name, args.database.clone()).await?),
        None => None,
    };
    let mut checker = Checker {
        args,
        dialect,
        connected,
        cwd,
        styles: Vec::new(),
        folders: HashMap::new(),
    };
    if args.stdin {
        let raw = read_script(std::io::stdin(), MAX_FILE_BYTES)?;
        return checker.piped(raw);
    }
    let here = [PathBuf::from(".")];
    let roots = if args.paths.is_empty() {
        &here[..]
    } else {
        &args.paths[..]
    };
    let mut paths = Vec::new();
    let mut files = Vec::new();
    for root in roots {
        if !root.exists() {
            return Err(CliError::usage(format!(
                "{} does not exist",
                root.display()
            )));
        }
        if root.is_dir() {
            let mut left_out = LeftOut::default();
            sql_files(root, &mut paths, &mut left_out);
            // A folder that cannot be opened must not pass as clean.
            for (folder, why) in left_out.unread {
                let mut result = FileResult::new(checker.shown(&folder));
                result.error = Some(why);
                files.push(result);
            }
            for link in left_out.links {
                let shown = checker.shown(&link);
                if args.exclude.iter().any(|p| glob_match(p, &shown)) {
                    continue;
                }
                let mut result = FileResult::new(shown);
                result.gaps.push(Gap {
                    line: 1,
                    end_line: 1,
                    reason: "link",
                    message: "links are not followed; name the path to check it".into(),
                });
                files.push(result);
            }
        } else {
            paths.push(root.clone());
        }
    }
    paths.sort();
    paths.dedup();
    let (mut styled, mut unstyled) = (0, 0);
    // Every style file is read before the first SQL file is written, so a
    // mistake in one does not leave half of the files changed.
    let mut wanted = Vec::new();
    for path in paths {
        let shown = checker.shown(&path);
        let Some(style) = checker.wanted(&path, &shown)? else {
            continue;
        };
        match style {
            Some(_) => styled += 1,
            None => unstyled += 1,
        }
        wanted.push((path, style, shown));
    }
    for (path, style, shown) in wanted {
        files.push(checker.file(&path, style, shown));
    }
    Ok(Done {
        files,
        styled,
        unstyled,
        rewritten: None,
    })
}

impl Checker<'_> {
    /// Checks one script from standard input.
    fn piped(&mut self, raw: String) -> Result<Done, CliError> {
        let (mark, text) = split_mark(&raw);
        let path = self
            .args
            .stdin_filename
            .clone()
            .unwrap_or_else(|| PathBuf::from("stdin.sql"));
        let shown = self.shown(&path);
        let Some(style) = self.wanted(&path, &shown)? else {
            return Ok(Done {
                files: Vec::new(),
                rewritten: (self.args.fix || self.args.format).then_some(raw),
                styled: 0,
                unstyled: 0,
            });
        };
        let mut result = FileResult::new(shown);
        let after = self.script(&path, text, style, &mut result);
        Ok(Done {
            files: vec![result],
            rewritten: (self.args.fix || self.args.format).then(|| format!("{mark}{after}")),
            styled: usize::from(style.is_some()),
            unstyled: usize::from(style.is_none()),
        })
    }

    fn absolute(&self, path: &Path) -> PathBuf {
        let joined = self.cwd.join(path);
        // Resolves `..` and links, so a style file is found where the file
        // really is.
        dunce(joined.canonicalize().unwrap_or(joined))
    }

    /// `path` from the folder the command runs in, as reports name it.
    fn shown(&self, path: &Path) -> String {
        let joined = self.cwd.join(path);
        let rest = joined.strip_prefix(&self.cwd).unwrap_or(&joined);
        let parts: Vec<String> = rest
            .components()
            .filter(|c| !matches!(c, std::path::Component::CurDir))
            .map(|c| match c {
                // Joining puts the slash back, after a drive too.
                std::path::Component::RootDir => String::new(),
                c => c.as_os_str().to_string_lossy().into_owned(),
            })
            .collect();
        parts.join("/").replace("//", "/")
    }

    /// `path` as the patterns of the style file `style` name it. With
    /// `--config` the style file may lie elsewhere; its patterns then start
    /// where the command runs.
    fn pattern_path(&self, style: &Path, path: &Path) -> String {
        let absolute = self.absolute(path);
        match style.parent() {
            Some(folder) if absolute.starts_with(folder) => discover::relative(style, &absolute),
            _ => self.shown(path),
        }
    }

    /// The style of `path` (`Some(None)` when it has none), or `None` when
    /// `--exclude` or the style file leaves it out.
    fn wanted(&mut self, path: &Path, shown: &str) -> Result<Option<Option<usize>>, CliError> {
        if self.args.exclude.iter().any(|p| glob_match(p, shown)) {
            return Ok(None);
        }
        let style = self.style_of(path)?;
        let left_out = style.is_some_and(|i| {
            let style = &self.styles[i];
            style.file.excludes(&self.pattern_path(&style.path, path))
        });
        Ok((!left_out).then_some(style))
    }

    /// Finds and reads the style file for `path` once a folder.
    fn style_of(&mut self, path: &Path) -> Result<Option<usize>, CliError> {
        let absolute = self.absolute(path);
        let folder = absolute.parent().map(Path::to_path_buf).unwrap_or_default();
        if let Some(known) = self.folders.get(&folder) {
            return Ok(*known);
        }
        let found = match &self.args.config {
            Some(config) => Some(self.absolute(config)),
            None => discover::find(&folder.join("any.sql")),
        };
        let index = match found {
            None => None,
            Some(path) => Some(match self.styles.iter().position(|s| s.path == path) {
                Some(index) => index,
                None => {
                    let style = self.load(path)?;
                    self.styles.push(style);
                    self.styles.len() - 1
                }
            }),
        };
        self.folders.insert(folder, index);
        Ok(index)
    }

    fn load(&self, path: PathBuf) -> Result<Style, CliError> {
        let file = discover::load(&path)
            .map_err(|e| CliError::usage(format!("{}: {e}", path.display())))?;
        let schema = if file.schema.is_empty() || self.connected.is_some() {
            None
        } else {
            Some(scripted_schema(&path, &file)?)
        };
        Ok(Style { path, file, schema })
    }

    fn file(&self, path: &Path, style: Option<usize>, shown: String) -> FileResult {
        let mut result = FileResult::new(shown);
        let raw = match read_to_string_bounded(path, MAX_FILE_BYTES) {
            Ok(raw) => raw,
            Err(e) => {
                result.error = Some(format!("{e:#}"));
                return result;
            }
        };
        let (mark, text) = split_mark(&raw);
        let after = self.script(path, text, style, &mut result);
        if after != text
            && let Err(e) = replace(path, &raw, &format!("{mark}{after}"))
        {
            result.error = Some(format!("not written: {e:#}"));
            result.fixed = 0;
            result.formatted = false;
        }
        result
    }

    /// Checks one script and returns it as --fix and --format leave it.
    fn script(
        &self,
        path: &Path,
        text: &str,
        style: Option<usize>,
        result: &mut FileResult,
    ) -> String {
        let style = style.map(|i| &self.styles[i]);
        let mut own = match style {
            Some(style) => style.file.for_path(&self.pattern_path(&style.path, path)),
            None => StyleFile::default().for_path(""),
        };
        if let Some(dialect) = self.dialect {
            own.dialect = dialect;
            if let Some(format) = &mut own.format {
                format.dialect = dialect;
            }
        }
        let schema = self
            .connected
            .as_ref()
            .or_else(|| style.and_then(|s| s.schema.as_ref()));
        let mut text = text.to_string();
        if self.args.fix {
            let fixed = fix(input(&text, &own, schema));
            result.fixed = fixed.count;
            text = fixed.text;
        }
        let layout = self.layout(&mut text, &own, result);
        result.take(lint(input(&text, &own, schema)), &text);
        result.issues.splice(0..0, layout);
        text
    }

    /// Formats `text`, or reports that it is not formatted.
    fn layout(&self, text: &mut String, own: &Effective, result: &mut FileResult) -> Option<Issue> {
        let level = own.rules.level(Rule::Format);
        if !self.args.format && level.is_none() {
            return None;
        }
        let Some(prefs) = &own.format else {
            if self.args.format {
                result.error = Some(format!(
                    "not formatted: there is no {FILE_NAME} with a `format` section for this file"
                ));
            }
            return None;
        };
        match check_format(text, prefs) {
            FormatCheck::Same | FormatCheck::Ignored => None,
            FormatCheck::Declined(message) => {
                result.gaps.push(Gap {
                    line: 1,
                    end_line: 1,
                    reason: "not-formatted",
                    message,
                });
                None
            }
            FormatCheck::Differs(formatted) if self.args.format => {
                *text = formatted;
                result.formatted = true;
                None
            }
            FormatCheck::Differs(formatted) => {
                let line = first_difference(text, &formatted);
                let width = Lines::new(text).text_of(line - 1).chars().count();
                Some(Issue {
                    rule: Rule::Format,
                    severity: level?,
                    line,
                    column: 1,
                    end_line: line,
                    end_column: width + 1,
                    message: Rule::Format.summary().to_string(),
                    fix: None,
                })
            }
        }
    }
}

fn input<'a>(text: &'a str, own: &'a Effective, schema: Option<&'a LintSchema>) -> LintInput<'a> {
    LintInput {
        text,
        dialect: own.dialect,
        rules: &own.rules,
        schema,
    }
}

/// The first line (1-based) of `before` that formatting changes.
fn first_difference(before: &str, after: &str) -> usize {
    let same = before
        .lines()
        .zip(after.lines())
        .take_while(|(a, b)| a == b)
        .count();
    (same + 1).min(before.lines().count().max(1))
}

/// Windows' long form (`\\?\C:\…`) does not compare with the short one.
fn dunce(path: PathBuf) -> PathBuf {
    match path.to_str().and_then(|p| p.strip_prefix(r"\\?\")) {
        Some(short) if !short.starts_with("UNC") => PathBuf::from(short),
        _ => path,
    }
}

/// The byte order mark, when there is one, and the text after it.
fn split_mark(raw: &str) -> (&str, &str) {
    match raw.strip_prefix('\u{feff}') {
        Some(text) => ("\u{feff}", text),
        None => ("", raw),
    }
}

/// Reads a whole script. One over the limit is an error: a part of it would
/// be written back as if it were all.
fn read_script(from: impl Read, limit: u64) -> Result<String, CliError> {
    let mut bytes = Vec::new();
    from.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| CliError::io(format!("standard input: {e}")))?;
    if bytes.len() as u64 > limit {
        return Err(CliError::io(format!(
            "standard input is larger than {limit} bytes"
        )));
    }
    String::from_utf8(bytes).map_err(|e| CliError::io(format!("standard input: {e}")))
}

/// What a search of folders did not look into.
#[derive(Default)]
struct LeftOut {
    unread: Vec<(PathBuf, String)>,
    /// Links to folders and .sql files.
    links: Vec<PathBuf>,
}

fn is_sql(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("sql"))
}

fn sql_files(folder: &Path, out: &mut Vec<PathBuf>, left_out: &mut LeftOut) {
    let entries = match std::fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(e) => {
            left_out.unread.push((folder.to_path_buf(), e.to_string()));
            return;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                left_out.unread.push((folder.to_path_buf(), e.to_string()));
                continue;
            }
        };
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        // `file_type` does not follow links, so a link cannot lead in a
        // circle or out of the folder.
        let kind = match entry.file_type() {
            Ok(kind) => kind,
            Err(e) => {
                left_out.unread.push((path, e.to_string()));
                continue;
            }
        };
        let skipped = name.starts_with('.') || SKIPPED_FOLDERS.contains(&name.as_str());
        if kind.is_dir() {
            if !skipped {
                sql_files(&path, out, left_out);
            }
        } else if kind.is_symlink() {
            let wanted = if path.is_dir() {
                !skipped
            } else {
                is_sql(&path)
            };
            if wanted {
                left_out.links.push(path);
            }
        } else if kind.is_file() && is_sql(&path) {
            out.push(path);
        }
    }
}

/// Replaces the file, keeping its permissions; a link keeps pointing at it.
/// Refuses when the file no longer holds `before`, the text the new one was
/// made from.
fn replace(path: &Path, before: &str, text: &str) -> anyhow::Result<()> {
    let target = path.canonicalize()?;
    if std::fs::read(&target)? != before.as_bytes() {
        anyhow::bail!("the file changed while it was being checked");
    }
    let permissions = std::fs::metadata(&target)?.permissions();
    write_bytes_atomic(&target, text.as_bytes())?;
    std::fs::set_permissions(&target, permissions)?;
    Ok(())
}

fn scripted_schema(style: &Path, file: &StyleFile) -> Result<LintSchema, CliError> {
    let folder = style.parent().unwrap_or(Path::new("."));
    let mut paths = Vec::new();
    let mut left_out = LeftOut::default();
    sql_files(folder, &mut paths, &mut left_out);
    let mut schema = LintSchema::default();
    let listed = |relative: &str| file.schema.iter().any(|p| glob_match(p, relative));
    // What a linked folder holds is not known.
    let linked = |path: &PathBuf| path.is_dir() || listed(&discover::relative(style, path));
    let unread = left_out.unread.iter().map(|(path, _)| path);
    let mut unseen = unread.chain(left_out.links.iter().filter(|path| linked(path)));
    if let Some(first) = unseen.next() {
        schema.mark_partial();
        eprintln!(
            "{} was not read and may hold schema scripts{}, so unknown tables are not reported.",
            first.display(),
            match unseen.count() {
                0 => String::new(),
                more => format!(" (and {more} more)"),
            }
        );
    }
    for path in paths {
        let relative = discover::relative(style, &path);
        if !listed(&relative) {
            continue;
        }
        let text = read_to_string_bounded(&path, MAX_FILE_BYTES)
            .map_err(|e| CliError::io(format!("schema script: {e:#}")))?;
        schema.add_script(&text, file.for_path(&relative).dialect);
    }
    if schema.is_empty() {
        return Err(CliError::usage(format!(
            "{}: the `schema` scripts ({}) create no table or view",
            style.display(),
            file.schema.join(", ")
        )));
    }
    Ok(schema)
}

async fn connected_schema(name: &str, database: Option<String>) -> Result<LintSchema, CliError> {
    let store = connections::load_store(&connections::store_path())?;
    let profile = connections::apply_database_override(
        connections::resolve_connection(&store, name)?,
        database,
    )?;
    let database = connections::effective_database(&profile)?;
    sqlly_services::cloud_auth::warehouse::refuse_to_wake(&profile)
        .await
        .map_err(CliError::from)?;
    let services = sqlly_services::Services::new();
    let failed = |e: &dyn std::fmt::Display| {
        CliError::connection(format!("could not read the schema of `{name}`: {e}"))
    };
    let snapshot = sqlly_services::build_model_snapshot(
        services.metadata.as_ref(),
        &profile,
        &database,
        false,
    )
    .await
    .map_err(|e| failed(&e))?;
    let mut schema =
        LintSchema::from_snapshot(&snapshot).ok_or_else(|| failed(&"it lists no tables"))?;
    // The snapshot leaves out a list it could not read, and everything on
    // that list would look like a mistake.
    let metadata = &services.metadata;
    let external = match metadata
        .list_external_tables(&profile, &database, None)
        .await
    {
        // Listed with the other tables, or the database has none.
        Err(sqlly_core::StudioError::NotImplemented(_)) => true,
        // Only SQL Server and Oracle list them apart.
        read => {
            read.is_ok()
                || !matches!(
                    profile.database_type,
                    sqlly_core::DatabaseType::SqlServer | sqlly_core::DatabaseType::Oracle
                )
        }
    };
    let complete = external
        && metadata
            .list_tables(&profile, &database, None)
            .await
            .is_ok()
        && metadata.list_views(&profile, &database, None).await.is_ok();
    if !complete {
        schema.mark_partial();
        eprintln!(
            "Some tables or views of `{name}` could not be listed, so unknown tables are not reported."
        );
    }
    Ok(schema)
}

/// Why the run fails, or `None` when it passes.
fn verdict(args: &Args, files: &[FileResult]) -> Option<CliError> {
    let totals = output::totals(files);
    let reaches = |severity: Severity| match args.fail_on {
        FailOn::Info => true,
        FailOn::Warning => severity >= Severity::Warning,
        FailOn::Error => severity == Severity::Error,
        FailOn::Never => false,
    };
    let failing = files
        .iter()
        .flat_map(|f| &f.issues)
        .filter(|i| reaches(i.severity))
        .count();
    let gaps = totals.not_checked + totals.skipped_rules;
    if totals.failed_files > 0 {
        Some(CliError::io(format!(
            "{} could not be read or written",
            plural(totals.failed_files, "file")
        )))
    } else if failing > 0 {
        Some(coded(
            ExitCode::AssertionFailed,
            "lint_findings",
            format!(
                "{} at or above the --fail-on level",
                plural(failing, "finding")
            ),
        ))
    } else if args.require_complete && files.is_empty() {
        Some(coded(
            ExitCode::NotProven,
            "lint_no_files",
            "no SQL file was found".into(),
        ))
    } else if args.require_complete && gaps > 0 {
        Some(coded(
            ExitCode::NotProven,
            "lint_incomplete",
            format!(
                "{} and {} not checked",
                plural(totals.not_checked, "part"),
                plural(totals.skipped_rules, "rule")
            ),
        ))
    } else {
        None
    }
}

/// What to say about files that no style file covers.
fn unstyled_note(styled: usize, unstyled: usize) -> Option<String> {
    match (styled, unstyled) {
        (_, 0) => None,
        (0, _) => Some(format!(
            "No {FILE_NAME} found, so the default rules ran and layout was not checked."
        )),
        (_, n) => Some(format!(
            "No {FILE_NAME} found for {}, so the default rules ran there and layout was not checked.",
            plural(n, "file")
        )),
    }
}

fn report(args: &Args, json: bool, done: Done) -> ExitCode {
    let verdict = verdict(args, &done.files);
    if !json && let Some(note) = unstyled_note(done.styled, done.unstyled) {
        eprintln!("{note}");
    }
    if let Some(text) = done.rewritten {
        // Standard output is the script, so a pipe gets nothing else.
        if json {
            let mut data = output::json(&done.files);
            data["output"] = serde_json::Value::String(text);
            return finish_json(data, verdict);
        }
        say(&text);
        eprint!("{}", output::text(&done.files));
        return verdict.map_or(ExitCode::Ok, |v| v.exit);
    }
    if json {
        return finish_json(output::json(&done.files), verdict);
    }
    match args.output {
        Output::Sarif => print_json(&output::sarif(&done.files, env!("CARGO_PKG_VERSION"))),
        Output::Github => say(&output::github(&done.files)),
        Output::Text | Output::Json => say(&output::text(&done.files)),
    }
    verdict.map_or(ExitCode::Ok, |v| v.exit)
}

/// Writes to standard output; a reader that went away is not an error.
fn say(text: &str) {
    let _ = std::io::stdout().write_all(text.as_bytes());
}

fn finish_json(data: serde_json::Value, verdict: Option<CliError>) -> ExitCode {
    match verdict {
        None => emit(true, None, Ok(data)),
        Some(error) => emit_incomplete(true, "", data, error),
    }
}

fn coded(exit: ExitCode, code: &'static str, message: String) -> CliError {
    let mut error = CliError::usage(message);
    error.exit = exit;
    error.body.code = code;
    error
}

fn plural(n: usize, one: &str) -> String {
    format!("{n} {one}{}", if n == 1 { "" } else { "s" })
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        args: Args,
    }

    async fn lint_in(folder: &Path, extra: &[&str]) -> Result<Done, CliError> {
        let mut words = vec!["lint".to_string(), folder.to_string_lossy().into_owned()];
        words.extend(extra.iter().map(|w| w.to_string()));
        check(&Cli::parse_from(words).args).await
    }

    fn repo(style: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        std::fs::write(dir.path().join(FILE_NAME), style).unwrap();
        dir
    }

    #[tokio::test]
    async fn checking_writes_nothing_and_fixing_keeps_the_mark_and_line_breaks() {
        let dir = repo("dialect: postgresql\nrules:\n  column-alias-as: error\n");
        let file = dir.path().join("a.sql");
        let before = "\u{feff}SELECT a b\r\nFROM t\r\n";
        std::fs::write(&file, before).unwrap();
        let done = lint_in(dir.path(), &[]).await.unwrap();
        assert_eq!(done.files[0].issues[0].rule, Rule::ColumnAliasAs);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), before);

        let done = lint_in(dir.path(), &["--fix"]).await.unwrap();
        assert_eq!(done.files[0].fixed, 1);
        assert!(done.files[0].issues.is_empty());
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "\u{feff}SELECT a AS b\r\nFROM t\r\n"
        );
    }

    #[tokio::test]
    async fn formatting_makes_the_check_pass() {
        let dir = repo("dialect: postgresql\nformat:\n  indentWidth: 2\n");
        std::fs::write(dir.path().join("a.sql"), "select a,b from t where a=1\n").unwrap();
        let formats = |done: &Done| done.files[0].issues.iter().any(|i| i.rule == Rule::Format);
        assert!(formats(&lint_in(dir.path(), &[]).await.unwrap()));
        assert!(lint_in(dir.path(), &["--format"]).await.unwrap().files[0].formatted);
        assert!(!formats(&lint_in(dir.path(), &[]).await.unwrap()));
    }

    #[tokio::test]
    async fn schema_scripts_stand_in_for_a_database() {
        let dir = repo("dialect: postgresql\nschema: [ddl/*.sql]\n");
        std::fs::create_dir(dir.path().join("ddl")).unwrap();
        std::fs::write(
            dir.path().join("ddl/t.sql"),
            "CREATE TABLE orders (id INT);",
        )
        .unwrap();
        std::fs::write(dir.path().join("q.sql"), "SELECT id FROM orderz").unwrap();
        let done = lint_in(dir.path(), &[]).await.unwrap();
        let query = done
            .files
            .iter()
            .find(|f| f.path.ends_with("q.sql"))
            .unwrap();
        assert!(query.issues.iter().any(|i| i.rule == Rule::UnknownTable));
        assert!(query.skipped.is_empty());
    }

    #[test]
    fn patterns_of_a_style_file_elsewhere_start_where_the_command_runs() {
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let config = other.path().join("team.yml");
        std::fs::write(&config, "exclude: [db/old/*.sql]\n").unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let args = Cli::parse_from(["lint"]).args;
        let checker = Checker {
            args: &args,
            dialect: None,
            connected: None,
            cwd: cwd.clone(),
            styles: Vec::new(),
            folders: HashMap::new(),
        };
        let file = Path::new("db/old/a.sql");
        assert_eq!(checker.pattern_path(&config, file), "db/old/a.sql");
        let own = dunce(cwd).join("db/.sqlly-style.yml");
        std::fs::create_dir_all(dir.path().join("db/old")).unwrap();
        std::fs::write(dir.path().join(file), "SELECT 1").unwrap();
        assert_eq!(checker.pattern_path(&own, file), "old/a.sql");
    }

    #[tokio::test]
    async fn a_folder_without_sql_is_not_a_complete_check() {
        let dir = repo("version: 1\n");
        let done = lint_in(dir.path(), &[]).await.unwrap();
        assert!(done.files.is_empty());
        let args = |extra: &[&str]| Cli::parse_from([&["lint"][..], extra].concat()).args;
        assert!(verdict(&args(&[]), &done.files).is_none());
        let failed = verdict(&args(&["--require-complete"]), &done.files).unwrap();
        assert_eq!(failed.exit, ExitCode::NotProven);
    }

    #[tokio::test]
    async fn a_broken_style_file_stops_the_run_before_anything_is_written() {
        let dir = repo("version: 1\n");
        let good = dir.path().join("a");
        let bad = dir.path().join("b");
        for (folder, style) in [
            (
                &good,
                "dialect: postgresql\nrules:\n  column-alias-as: error\n",
            ),
            (&bad, "rules:\n  selct-star: error\n"),
        ] {
            std::fs::create_dir(folder).unwrap();
            std::fs::write(folder.join(FILE_NAME), style).unwrap();
            std::fs::write(folder.join("q.sql"), "SELECT a b FROM t").unwrap();
        }
        assert!(lint_in(dir.path(), &["--fix"]).await.is_err());
        assert_eq!(
            std::fs::read_to_string(good.join("q.sql")).unwrap(),
            "SELECT a b FROM t"
        );
    }

    #[test]
    fn standard_input_that_is_left_out_comes_back_as_it_was() {
        let dir =
            repo("dialect: postgresql\nrules:\n  column-alias-as: error\nexclude: [vendor/]\n");
        std::fs::create_dir(dir.path().join("vendor")).unwrap();
        let piped = |file: &str, extra: &[&str]| {
            let path = dir.path().join(file).to_string_lossy().into_owned();
            let words = ["lint", "--stdin", "--fix", "--stdin-filename", &path];
            let args = Cli::parse_from([&words[..], extra].concat()).args;
            let mut checker = Checker {
                args: &args,
                dialect: None,
                connected: None,
                cwd: dir.path().to_path_buf(),
                styles: Vec::new(),
                folders: HashMap::new(),
            };
            checker.piped("\u{feff}SELECT a b FROM t".into()).unwrap()
        };
        for done in [
            piped("vendor/a.sql", &[]),
            piped("own/a.sql", &["--exclude", "own/"]),
        ] {
            assert!(done.files.is_empty());
            assert_eq!(done.rewritten.unwrap(), "\u{feff}SELECT a b FROM t");
        }
        std::fs::create_dir(dir.path().join("own")).unwrap();
        let done = piped("own/a.sql", &[]);
        assert_eq!(done.rewritten.unwrap(), "\u{feff}SELECT a AS b FROM t");
    }

    #[test]
    fn files_without_a_style_file_are_counted() {
        assert_eq!(unstyled_note(3, 0), None);
        assert!(
            unstyled_note(0, 3)
                .unwrap()
                .starts_with("No .sqlly-style.yml found, so")
        );
        assert!(unstyled_note(2, 1).unwrap().contains("for 1 file,"));
    }

    #[tokio::test]
    async fn a_broken_style_file_stops_the_run() {
        let dir = repo("rules:\n  selct-star: error\n");
        std::fs::write(dir.path().join("a.sql"), "SELECT 1").unwrap();
        let error = lint_in(dir.path(), &[]).await.err().unwrap();
        assert_eq!(error.exit, ExitCode::Usage);
        assert!(error.body.message.contains("line 2"));
    }

    #[tokio::test]
    async fn an_unreadable_file_is_an_error_not_a_pass() {
        let dir = repo("version: 1\n");
        std::fs::write(dir.path().join("a.sql"), [0xff, 0xfe, 0x00, 0x41]).unwrap();
        let done = lint_in(dir.path(), &["--fix"]).await.unwrap();
        assert!(done.files[0].error.is_some());
    }

    #[test]
    fn a_file_that_changed_since_it_was_read_is_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.sql");
        std::fs::write(&file, "SELECT 2").unwrap();
        let error = replace(&file, "SELECT 1", "SELECT 1;").unwrap_err();
        assert!(error.to_string().contains("changed"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "SELECT 2");
        replace(&file, "SELECT 2", "SELECT 2;").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "SELECT 2;");
    }

    #[test]
    fn standard_input_over_the_limit_is_refused_not_cut() {
        assert_eq!(read_script(&b"SELECT 1"[..], 8).unwrap(), "SELECT 1");
        assert!(read_script(&b"SELECT 1;"[..], 8).is_err());
        assert_eq!(split_mark("\u{feff}SELECT 1"), ("\u{feff}", "SELECT 1"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_linked_schema_script_leaves_the_schema_open() {
        let dir = repo("dialect: postgresql\nschema: [ddl/*.sql]\n");
        let ddl = dir.path().join("ddl");
        std::fs::create_dir(&ddl).unwrap();
        std::fs::write(ddl.join("t.sql"), "CREATE TABLE orders (id INT);").unwrap();
        std::fs::write(dir.path().join("q.sql"), "SELECT id FROM customers").unwrap();
        let other = tempfile::tempdir().unwrap();
        let target = other.path().join("c.sql");
        std::fs::write(&target, "CREATE TABLE customers (id INT);").unwrap();
        let unknown = |done: &Done| {
            done.files
                .iter()
                .flat_map(|f| &f.issues)
                .filter(|i| i.rule == Rule::UnknownTable)
                .count()
        };
        // A link that is no schema script changes nothing.
        std::os::unix::fs::symlink(&target, dir.path().join("other.sql")).unwrap();
        assert_eq!(unknown(&lint_in(dir.path(), &[]).await.unwrap()), 1);
        std::os::unix::fs::symlink(&target, ddl.join("c.sql")).unwrap();
        assert_eq!(unknown(&lint_in(dir.path(), &[]).await.unwrap()), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_linked_file_is_listed_as_not_checked() {
        let dir = repo("version: 1\n");
        let other = tempfile::tempdir().unwrap();
        let target = other.path().join("b.sql");
        std::fs::write(&target, "SELECT 1").unwrap();
        std::os::unix::fs::symlink(&target, dir.path().join("a.sql")).unwrap();
        let done = lint_in(dir.path(), &[]).await.unwrap();
        assert_eq!(done.files.len(), 1);
        assert_eq!(done.files[0].gaps[0].reason, "link");
        let done = lint_in(dir.path(), &["--exclude", "a.sql"]).await.unwrap();
        assert!(done.files.is_empty());
    }
}
