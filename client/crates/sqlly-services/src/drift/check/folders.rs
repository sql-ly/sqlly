//! Migration files as their tools read them: which part runs forward, in
//! what order, and whether the tool puts a transaction around it.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::path::{Path, PathBuf};

use sqlly_lang::sqlmodel::DatabaseType;

use super::engine::engine_named;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tool {
    Flyway,
    Liquibase,
    GolangMigrate,
    Dbmate,
    Prisma,
    Rails,
    Supabase,
    Goose,
    SqlMigrate,
    /// SQL files without a tool SQLly knows.
    Plain,
}

impl Tool {
    pub const ALL: [Self; 10] = [
        Self::Flyway,
        Self::Liquibase,
        Self::GolangMigrate,
        Self::Dbmate,
        Self::Prisma,
        Self::Rails,
        Self::Supabase,
        Self::Goose,
        Self::SqlMigrate,
        Self::Plain,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Flyway => "flyway",
            Self::Liquibase => "liquibase",
            Self::GolangMigrate => "golang-migrate",
            Self::Dbmate => "dbmate",
            Self::Prisma => "prisma",
            Self::Rails => "rails",
            Self::Supabase => "supabase",
            Self::Goose => "goose",
            Self::SqlMigrate => "sql-migrate",
            Self::Plain => "plain",
        }
    }
}

/// When the tool runs a part inside a transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transaction {
    Always,
    Never,
    /// Several statements sent at once run as one transaction.
    WhenSeveral,
    /// Unless every statement is one that cannot run in a transaction.
    UnlessNoneCan,
    /// The tool's documentation does not say, or there is no tool.
    Unknown,
}

/// A part of a file that is SQL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Section {
    pub start: usize,
    pub end: usize,
    pub transaction: Transaction,
    /// Undoes the migration.
    pub down: bool,
    /// The engines it is for; empty for all.
    pub only: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Migration {
    /// As shown: relative to where the check runs, with `/`.
    pub path: String,
    pub text: String,
    pub tool: Tool,
    pub sections: Vec<Section>,
    /// Calls written in the tool's own language.
    pub not_sql: Vec<(usize, usize, String)>,
    /// Report on it; an unchecked one only tells what the schema was.
    pub checked: bool,
}

impl Migration {
    /// SQL that belongs to no tool.
    pub fn plain(path: impl Into<String>, text: impl Into<String>) -> Self {
        read(path.into(), text.into(), Tool::Plain)
    }
}

#[derive(Debug, Default)]
pub struct Loaded {
    /// In the order they run.
    pub migrations: Vec<Migration>,
    /// Files that could not be read, and why. They were not checked.
    pub unreadable: Vec<(String, String)>,
    /// The engine the files name themselves.
    pub engine: Option<DatabaseType>,
}

/// Larger files are data loads, not migrations.
const MAX_BYTES: u64 = 10 * 1024 * 1024;
const MAX_FILES: usize = 20_000;

/// Read the migrations of `paths`. A folder is read whole. A file brings the
/// ones before it in its folder, unchecked, so that the schema it changes is
/// known. With `after`, migrations up to and including that name are only
/// read for the schema.
pub fn load(
    base: &Path,
    paths: &[PathBuf],
    tool: Option<Tool>,
    after: Option<&str>,
) -> Result<Loaded, String> {
    let mut files: Vec<(PathBuf, bool)> = Vec::new();
    let mut loaded = Loaded::default();
    let up_to = |path: &Path, text: &str| {
        let order = Order::of(tool.unwrap_or_else(|| tool_of(path, text)), path);
        after.is_some_and(|after| order.is_up_to(after))
    };
    for path in paths {
        let path = base.join(path);
        let meta = std::fs::metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        if meta.is_dir() {
            let mut found = Found::default();
            walk(base, &path, &mut found)?;
            if found.files.is_empty() && found.skipped.is_empty() {
                return Err(format!("{}: no .sql or .rb files", path.display()));
            }
            files.extend(found.files.into_iter().map(|f| (f, true)));
            loaded.unreadable.extend(
                found
                    .skipped
                    .into_iter()
                    .filter(|(file, _)| !up_to(file, ""))
                    .map(|(file, why)| (shown_path(base, &file), why.to_string())),
            );
        } else {
            let folder = migration_folder(&path);
            let mut found = Found::default();
            if let Some(folder) = &folder {
                walk(base, folder, &mut found)?;
            }
            let earlier = found.files.into_iter().filter(|f| *f != path);
            files.extend(earlier.map(|f| (f, false)));
            if leads_out(base, &path) {
                loaded
                    .unreadable
                    .push((shown_path(base, &path), LEADS_OUT.into()));
            } else {
                files.push((path, true));
            }
        }
    }
    // Named twice is checked once; checked wins.
    files.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
    files.dedup_by(|later, kept| later.0 == kept.0);

    let mut after_is_there = false;
    let mut read_files: Vec<(Order, Migration)> = Vec::new();
    for (path, checked) in files {
        let shown = shown_path(base, &path);
        let text = match read_text(&path) {
            Ok(text) => text,
            Err(why) => {
                // History that cannot be read leaves the schema unknown,
                // which the rules say themselves.
                if checked && !up_to(&path, "") {
                    loaded.unreadable.push((shown, why));
                }
                continue;
            }
        };
        let tool = tool.unwrap_or_else(|| tool_of(&path, &text));
        if loaded.engine.is_none() {
            loaded.engine = engine_of(tool, &path);
        }
        let order = Order::of(tool, &path);
        after_is_there |= after.is_some_and(|after| order.is_named(after));
        let checked = checked && !after.is_some_and(|after| order.is_up_to(after));
        let mut migration = read(shown, text, tool);
        migration.checked = checked;
        apply_side_file(&mut migration, &path);
        read_files.push((order, migration));
    }
    read_files.sort_by(|a, b| a.0.cmp(&b.0));
    let Some(last) = read_files.iter().rposition(|(_, m)| m.checked) else {
        // Nothing newer than the migration `--after` names is a clean result;
        // a name no file has is a mistake.
        if loaded.unreadable.is_empty() && !after_is_there {
            return Err("no migration to check".into());
        }
        return Ok(loaded);
    };
    // What runs after the last checked one says nothing about it.
    read_files.truncate(last + 1);
    loaded.migrations = read_files.into_iter().map(|(_, m)| m).collect();
    Ok(loaded)
}

/// What a folder holds.
#[derive(Default)]
struct Found {
    files: Vec<PathBuf>,
    /// Migrations that were seen and are not read, and why.
    skipped: Vec<(PathBuf, &'static str)>,
}

const LEADS_OUT: &str = "a link to a file outside this folder";

/// Whether `path` is a link to something outside `base` and its own folder,
/// where a report must not quote from. A broken link says so when it is read.
fn leads_out(base: &Path, path: &Path) -> bool {
    let link = std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink());
    link && std::fs::canonicalize(path).is_ok_and(|target| {
        ![Some(base), path.parent()]
            .into_iter()
            .flatten()
            .filter_map(|folder| std::fs::canonicalize(folder).ok())
            .any(|folder| target.starts_with(folder))
    })
}

/// Migrations of Flyway, goose and Liquibase that are not SQL files.
fn other_language(path: &Path, name: &str) -> bool {
    let ends = |endings: &[&str]| {
        let name = name.to_ascii_lowercase();
        endings.iter().any(|ending| name.ends_with(ending))
    };
    if is_flyway_name(name) {
        return ends(&[
            ".java", ".kt", ".py", ".ps1", ".sh", ".bash", ".bat", ".cmd",
        ]);
    }
    if ends(&[".go"]) {
        return name.starts_with(|c: char| c.is_ascii_digit())
            && read_text(path).is_ok_and(|text| text.contains("goose."));
    }
    ends(&[".xml", ".yaml", ".yml", ".json"])
        && read_text(path).is_ok_and(|text| {
            // A changelog that only includes other files changes nothing itself.
            text.contains("databaseChangeLog") && text.contains("changeSet")
        })
}

fn walk(base: &Path, dir: &Path, out: &mut Found) -> Result<(), String> {
    let entries = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        // `file_type` does not follow links, so a loop cannot trap it.
        let kind = entry
            .file_type()
            .map_err(|e| format!("{}: {e}", entry.path().display()))?;
        let path = entry.path();
        let passed_over = name.starts_with('.') || name == "node_modules" || name == "target";
        if kind.is_dir() {
            if !passed_over {
                walk(base, &path, out)?;
            }
        } else if kind.is_symlink() && path.is_dir() {
            if !passed_over {
                out.skipped
                    .push((path, "a link to a folder; name that folder to check it"));
            }
        } else if other_language(&path, &name) {
            out.skipped.push((path, "a migration that is not SQL"));
        } else if name.to_ascii_lowercase().ends_with(".sql") || is_rails_name(&name) {
            if leads_out(base, &path) {
                out.skipped.push((path, LEADS_OUT));
                continue;
            }
            if out.files.len() >= MAX_FILES {
                return Err(format!(
                    "{}: more than {MAX_FILES} files. Name a smaller folder.",
                    dir.display()
                ));
            }
            out.files.push(path);
        }
    }
    Ok(())
}

/// The folder whose files come before `path`: its own, or Prisma's folder of
/// folders. `None` when nothing says the file is one of a series.
fn migration_folder(path: &Path) -> Option<PathBuf> {
    let parent = path.parent()?;
    let name = path.file_name()?.to_string_lossy();
    if name == "migration.sql" {
        return parent.parent().map(Path::to_path_buf);
    }
    let numbered = name.starts_with(|c: char| c.is_ascii_digit()) || is_flyway_name(&name);
    numbered.then(|| parent.to_path_buf())
}

fn shown_path(base: &Path, path: &Path) -> String {
    path.strip_prefix(base)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
        .trim_start_matches("./")
        .to_string()
}

fn read_text(path: &Path) -> Result<String, String> {
    use std::io::Read as _;
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err("larger than 10 MB".into());
    }
    let text = String::from_utf8(bytes).map_err(|_| "not UTF-8 text".to_string())?;
    Ok(match text.strip_prefix('\u{feff}') {
        Some(rest) => rest.to_string(),
        None => text,
    })
}

fn is_rails_name(name: &str) -> bool {
    let digits = name.chars().take_while(char::is_ascii_digit).count();
    digits >= 3 && name[digits..].starts_with('_') && name.ends_with(".rb")
}

fn is_flyway_name(name: &str) -> bool {
    let mut letters = name.chars();
    match letters.next() {
        Some('R') => name.starts_with("R__"),
        Some('V' | 'U' | 'B') => {
            letters.next().is_some_and(|c| c.is_ascii_digit()) && name.contains("__")
        }
        _ => false,
    }
}

pub fn tool_of(path: &Path, text: &str) -> Tool {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let shown = path.to_string_lossy().replace('\\', "/");
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    if lines
        .next()
        .is_some_and(|l| comment_body(l).is_some_and(|b| b.starts_with("liquibase formatted sql")))
    {
        Tool::Liquibase
    } else if text
        .lines()
        .any(|l| comment_body(l).is_some_and(|b| b.starts_with("migrate:up")))
    {
        Tool::Dbmate
    } else if text.lines().any(|l| mark(l, "+goose").is_some()) {
        Tool::Goose
    } else if text.lines().any(|l| mark(l, "+migrate").is_some()) {
        Tool::SqlMigrate
    } else if name.ends_with(".rb") {
        Tool::Rails
    } else if name.ends_with(".up.sql") || name.ends_with(".down.sql") {
        Tool::GolangMigrate
    } else if name == "migration.sql" {
        Tool::Prisma
    } else if is_flyway_name(&name) {
        Tool::Flyway
    } else if shown.contains("supabase/migrations/") {
        Tool::Supabase
    } else {
        Tool::Plain
    }
}

/// The text of a `--` comment line.
fn comment_body(line: &str) -> Option<&str> {
    line.trim().strip_prefix("--").map(str::trim_start)
}

/// What follows `-- +goose` or `-- +migrate`, in lower case.
fn mark(line: &str, tool: &str) -> Option<String> {
    let rest = comment_body(line)?.strip_prefix(tool)?;
    rest.starts_with(char::is_whitespace)
        .then(|| rest.trim().to_ascii_lowercase())
}

fn engine_of(tool: Tool, path: &Path) -> Option<DatabaseType> {
    match tool {
        Tool::Supabase => Some(DatabaseType::Supabase),
        Tool::Prisma => {
            let lock = path.parent()?.parent()?.join("migration_lock.toml");
            let text = read_text(&lock).ok()?;
            let provider = text
                .lines()
                .find_map(|l| l.trim().strip_prefix("provider"))?
                .trim_start()
                .strip_prefix('=')?
                .trim()
                .trim_matches('"');
            engine_named(provider)
        }
        _ => None,
    }
}

/// Flyway: `V1__x.sql.conf` next to the migration.
fn apply_side_file(migration: &mut Migration, path: &Path) {
    if migration.tool != Tool::Flyway {
        return;
    }
    let mut side = path.as_os_str().to_owned();
    side.push(".conf");
    let Ok(text) = read_text(Path::new(&side)) else {
        return;
    };
    for line in text.lines() {
        if let Some((key, value)) = line.split_once('=')
            && key.trim() == "executeInTransaction"
        {
            let transaction = if value.trim().eq_ignore_ascii_case("false") {
                Transaction::Never
            } else {
                Transaction::Always
            };
            for section in &mut migration.sections {
                section.transaction = transaction;
            }
        }
    }
}

/// Where a migration stands among the others.
#[derive(Debug, PartialEq, Eq)]
struct Order {
    /// Flyway runs repeatable migrations after all others.
    repeatable: bool,
    /// The version part, or the whole name.
    name: String,
    path: String,
}

impl Order {
    fn of(tool: Tool, path: &Path) -> Self {
        let named = if tool == Tool::Prisma {
            path.parent().unwrap_or(path)
        } else {
            path
        };
        let name = named
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let repeatable = tool == Tool::Flyway && name.starts_with("R__");
        let name = match tool {
            // `V1_2` and `V1.2` are one version.
            Tool::Flyway if !repeatable => {
                // `--tool flyway` can name files Flyway would not take.
                let version = name.strip_prefix(['V', 'U', 'B']).unwrap_or(&name);
                let (version, rest) = version.split_once("__").unwrap_or((version, ""));
                // The mark sorts before every character, so 1 is before 1.1.
                format!("{}\u{1}{rest}", version.replace('_', "."))
            }
            _ => name,
        };
        Self {
            repeatable,
            name,
            path: path.to_string_lossy().into_owned(),
        }
    }

    /// Whether `after` names this very migration.
    fn is_named(&self, after: &str) -> bool {
        let after = Self::version_of(after);
        !self.repeatable
            && behind(&self.name, &after).is_some_and(|rest| {
                !rest.starts_with(|c: char| c.is_ascii_digit() || c == '.')
                    || rest.starts_with(".sql")
                    || rest.starts_with(".up")
            })
    }

    fn is_up_to(&self, after: &str) -> bool {
        !self.repeatable
            && (self.is_named(after)
                || natural(&self.name, &Self::version_of(after)) != Ordering::Greater)
    }

    /// A name as given to `--after`, as `name` has it.
    fn version_of(after: &str) -> Cow<'_, str> {
        let after = after.trim_end_matches(".sql");
        // Flyway names may be given as in the file: `V1_2`.
        let version = after
            .strip_prefix('V')
            .filter(|v| v.starts_with(|c: char| c.is_ascii_digit()))
            .map(|v| v.split_once("__").map_or(v, |(v, _)| v).replace('_', "."));
        version.map_or(Cow::Borrowed(after), Cow::Owned)
    }
}

impl PartialOrd for Order {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Order {
    fn cmp(&self, other: &Self) -> Ordering {
        self.repeatable
            .cmp(&other.repeatable)
            .then_with(|| natural(&self.name, &other.name))
            .then_with(|| self.path.cmp(&other.path))
    }
}

/// What follows `prefix` in `name`, where `41` is also `000041`.
fn behind<'a>(name: &'a str, prefix: &str) -> Option<&'a str> {
    let digits = |s: &str| s.bytes().take_while(u8::is_ascii_digit).count();
    let (mut name, mut prefix) = (name, prefix);
    while let Some(next) = prefix.chars().next() {
        let (n, p) = (digits(name), digits(prefix));
        if n > 0 && p > 0 {
            if name[..n].trim_start_matches('0') != prefix[..p].trim_start_matches('0') {
                return None;
            }
            (name, prefix) = (&name[n..], &prefix[p..]);
        } else {
            name = name.strip_prefix(next)?;
            prefix = &prefix[next.len_utf8()..];
        }
    }
    Some(name)
}

/// Compare names with their numbers as numbers: `V9` before `V10`.
fn natural(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a, b);
    loop {
        let digits = |s: &str| s.bytes().take_while(u8::is_ascii_digit).count();
        let (na, nb) = (digits(a), digits(b));
        if na > 0 && nb > 0 {
            let (x, y) = (
                a[..na].trim_start_matches('0'),
                b[..nb].trim_start_matches('0'),
            );
            let order = x.len().cmp(&y.len()).then_with(|| x.cmp(y));
            if order != Ordering::Equal {
                return order;
            }
            (a, b) = (&a[na..], &b[nb..]);
            continue;
        }
        match (a.chars().next(), b.chars().next()) {
            (None, None) => return Ordering::Equal,
            (None, _) => return Ordering::Less,
            (_, None) => return Ordering::Greater,
            (Some(x), Some(y)) if x == y => {
                (a, b) = (&a[x.len_utf8()..], &b[y.len_utf8()..]);
            }
            (Some(x), Some(y)) => return x.cmp(&y),
        }
    }
}

/// Lines of `text` with their byte offsets, line ends included.
fn lines(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut at = 0;
    text.split_inclusive('\n').map(move |line| {
        let start = at;
        at += line.len();
        (start, line)
    })
}

pub fn read(path: String, text: String, tool: Tool) -> Migration {
    let whole = |transaction, down| {
        vec![Section {
            start: 0,
            end: text.len(),
            transaction,
            down,
            only: Vec::new(),
        }]
    };
    let name = path.rsplit('/').next().unwrap_or(&path);
    let mut not_sql = Vec::new();
    let sections = match tool {
        Tool::Flyway => whole(Transaction::UnlessNoneCan, name.starts_with('U')),
        Tool::GolangMigrate => whole(Transaction::WhenSeveral, name.ends_with(".down.sql")),
        Tool::Prisma | Tool::Supabase | Tool::Plain => whole(Transaction::Unknown, false),
        Tool::Liquibase => marked(&text, |body| {
            let (word, rest) = body.split_once(char::is_whitespace)?;
            if word != "changeset" {
                return None;
            }
            let attribute = |name: &str| {
                rest.split_whitespace()
                    .find_map(|w| w.strip_prefix(name)?.strip_prefix(':'))
            };
            Some(Section {
                start: 0,
                end: 0,
                transaction: if attribute("runInTransaction") == Some("false") {
                    Transaction::Never
                } else {
                    Transaction::Always
                },
                down: false,
                only: attribute("dbms")
                    .map(|list| list.split(',').map(str::to_string).collect())
                    .unwrap_or_default(),
            })
        }),
        Tool::Dbmate => marked(&text, |body| {
            let down = body.starts_with("migrate:down");
            (down || body.starts_with("migrate:up")).then(|| Section {
                start: 0,
                end: 0,
                transaction: if body.contains("transaction:false") {
                    Transaction::Never
                } else {
                    Transaction::Always
                },
                down,
                only: Vec::new(),
            })
        }),
        Tool::Goose => {
            let whole_file = |l| mark(l, "+goose").is_some_and(|m| m == "no transaction");
            let transaction = if text.lines().any(whole_file) {
                Transaction::Never
            } else {
                Transaction::Always
            };
            up_and_down(&text, "+goose", |_| transaction)
        }
        Tool::SqlMigrate => up_and_down(&text, "+migrate", |rest| {
            if rest.contains("notransaction") {
                Transaction::Never
            } else {
                Transaction::Always
            }
        }),
        Tool::Rails => {
            let (sections, calls) = rails(&text);
            not_sql = calls;
            sections
        }
    };
    Migration {
        path,
        text,
        tool,
        sections,
        not_sql,
        checked: true,
    }
}

/// The parts behind `Up` and `Down` marks. `transaction` sees the rest of the
/// line.
fn up_and_down(text: &str, tool: &str, transaction: impl Fn(&str) -> Transaction) -> Vec<Section> {
    marked(text, |body| {
        let body = mark(&format!("--{body}"), tool)?;
        let (word, rest) = body
            .split_once(char::is_whitespace)
            .unwrap_or((body.as_str(), ""));
        matches!(word, "up" | "down").then(|| Section {
            start: 0,
            end: 0,
            transaction: transaction(rest),
            down: word == "down",
            only: Vec::new(),
        })
    })
}

/// Sections that begin after a comment line `head` recognises and end at the
/// next one. SQL before the first is kept: a tool may skip it, a reader
/// should not.
fn marked(text: &str, head: impl Fn(&str) -> Option<Section>) -> Vec<Section> {
    let mut out: Vec<Section> = vec![Section {
        start: 0,
        end: text.len(),
        transaction: Transaction::Unknown,
        down: false,
        only: Vec::new(),
    }];
    for (start, line) in lines(text) {
        if let Some(mut section) = comment_body(line).and_then(&head) {
            if let Some(open) = out.last_mut() {
                open.end = start;
            }
            section.start = start + line.len();
            section.end = text.len();
            out.push(section);
        }
    }
    out.retain(|s| !text[s.start..s.end].trim().is_empty());
    out
}

/// Schema calls of Active Record that can stand at any depth.
const RAILS_CALLS: [&str; 26] = [
    "create_table",
    "create_join_table",
    "drop_table",
    "drop_join_table",
    "rename_table",
    "change_table",
    "add_column",
    "add_columns",
    "add_timestamps",
    "remove_column",
    "remove_columns",
    "remove_timestamps",
    "rename_column",
    "change_column",
    "change_column_null",
    "change_column_default",
    "add_index",
    "remove_index",
    "add_reference",
    "add_belongs_to",
    "remove_reference",
    "add_foreign_key",
    "remove_foreign_key",
    "add_check_constraint",
    "remove_check_constraint",
    "validate_foreign_key",
];

/// Words that only give a Ruby migration its shape.
const RAILS_SHAPE: [&str; 15] = [
    "end",
    "class",
    "def",
    "disable_ddl_transaction!",
    "reversible",
    "private",
    "safety_assured",
    "say_with_time",
    "say",
    "dir.up",
    "dir.down",
    "up_only",
    "begin",
    "frozen_string_literal",
    "SQL",
];

/// The SQL of `execute` calls, and the calls that are not SQL.
#[allow(clippy::type_complexity)]
fn rails(text: &str) -> (Vec<Section>, Vec<(usize, usize, String)>) {
    let transaction = if text.contains("disable_ddl_transaction!") {
        Transaction::Never
    } else {
        Transaction::Always
    };
    let (mut sections, mut calls) = (Vec::new(), Vec::new());
    // The indentation of the open method, and of a `down` block in it.
    let mut method: Option<(usize, bool)> = None;
    let mut down_block: Option<usize> = None;
    // The indentation of the open blocks that only give shape.
    let mut blocks: Vec<usize> = Vec::new();
    let mut heredoc_end = 0;
    for (start, line) in lines(text) {
        if start < heredoc_end {
            continue;
        }
        let body = line.trim();
        let indent = line.len() - line.trim_start().len();
        if body.is_empty() || body.starts_with('#') {
            continue;
        }
        let at = start + indent;
        let word = first_word(body);
        if word == "def" {
            let name = body[3..].split('#').next().unwrap_or_default().trim();
            let down = name.starts_with("down");
            (down_block, method) = (None, Some((indent, down)));
            blocks.clear();
            // `def up; drop_table :a; end` and `def up = drop_table(:a)`.
            let inline = name
                .find([';', '='])
                .map(|i| name[i + 1..].trim())
                .filter(|call| !call.is_empty());
            if let Some(call) = inline {
                if !down {
                    calls.push((at, at + body.len(), first_word(call).to_string()));
                }
                if !opens_block(call) {
                    method = None;
                }
            }
            continue;
        }
        if word == "end" || body == "}" {
            if down_block == Some(indent) {
                down_block = None;
            }
            if blocks.last() == Some(&indent) {
                blocks.pop();
            }
            if word == "end" && method.is_some_and(|(depth, _)| depth == indent) {
                method = None;
            }
            continue;
        }
        let Some((depth, down_method)) = method else {
            continue;
        };
        let shape = RAILS_SHAPE.contains(&word);
        let opens = opens_block(body);
        if word == "dir.down" && opens {
            down_block = Some(indent);
        }
        if shape && opens {
            blocks.push(indent);
        }
        let down = down_method || down_block.is_some() || word == "dir.down";
        if let Some(found) = body.find("execute")
            && !body[..found].ends_with(|c: char| c.is_alphanumeric() || c == '_')
        {
            match ruby_sql(text, at + found + "execute".len(), start + line.len()) {
                Some((from, to, after)) => {
                    sections.push(Section {
                        start: from,
                        end: to,
                        transaction,
                        down,
                        only: Vec::new(),
                    });
                    heredoc_end = after;
                }
                None if !down => calls.push((at, at + body.len(), "execute".into())),
                None => {}
            }
            // `safety_assured { drop_table :a; execute "…" }`.
            if !down && let Some(call) = RAILS_CALLS.iter().find(|call| body.contains(**call)) {
                calls.push((at, at + body.len(), call.to_string()));
            }
            continue;
        }
        if shape && !opens {
            // `say "#{count} rows"` has braces and no block.
            let block = if word.starts_with("say") {
                body.splitn(3, ['"', '\'']).nth(2).unwrap_or_default()
            } else {
                body
            };
            if !down && let Some(call) = in_braces(block) {
                calls.push((at, at + body.len(), call.to_string()));
            }
            continue;
        }
        let bare = word.rsplit('.').next().unwrap_or(word);
        let schema_call = RAILS_CALLS.contains(&bare);
        // A deeper line belongs to the call above it.
        let top = indent <= blocks.last().copied().unwrap_or(depth) + 2;
        if !down && (schema_call || top && !shape && !word.is_empty()) {
            calls.push((at, at + body.len(), word.to_string()));
        }
    }
    (sections, calls)
}

fn first_word(text: &str) -> &str {
    let end = text
        .find(|c: char| !(c.is_alphanumeric() || "_.!?".contains(c)))
        .unwrap_or(text.len());
    &text[..end]
}

/// Whether the lines below stand in a block this line opens.
fn opens_block(line: &str) -> bool {
    line == "begin" || line.ends_with(" do") || line.ends_with(['{', '|'])
}

/// The first call in a block that ends on its own line, such as
/// `safety_assured { drop_table :a }`.
fn in_braces(line: &str) -> Option<&str> {
    let (_, body) = line.split_once('{').or_else(|| line.split_once(" do "))?;
    let mut body = body.trim_start();
    if let Some(named) = body.strip_prefix('|') {
        body = named.split_once('|')?.1.trim_start();
    }
    let word = first_word(body);
    if RAILS_SHAPE.contains(&word)
        && let Some(deeper) = in_braces(body)
    {
        return Some(deeper);
    }
    (!word.is_empty()).then_some(word)
}

/// The SQL given to an `execute` that ends at `at`: where it starts and ends,
/// and where Ruby goes on. `None` for a string Ruby builds as it runs.
fn ruby_sql(text: &str, at: usize, line_end: usize) -> Option<(usize, usize, usize)> {
    let rest = &text[at..];
    let argument = rest.trim_start_matches([' ', '(']);
    let from = at + (rest.len() - argument.len());
    if let Some(tag) = argument.strip_prefix("<<") {
        let tag = tag.trim_start_matches(['~', '-']);
        let tag: String = tag
            .trim_start_matches(['"', '\''])
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        if tag.is_empty() {
            return None;
        }
        let (start, end) = lines(&text[line_end..])
            .find(|(_, line)| line.trim() == tag)
            .map(|(found, line)| (line_end + found, line_end + found + line.len()))?;
        return (!text[line_end..start].contains("#{")).then_some((line_end, start, end));
    }
    let quote = argument
        .chars()
        .next()
        .filter(|c| matches!(c, '"' | '\''))?;
    let body = &argument[1..];
    let close = body.find(quote)?;
    let sql = &body[..close];
    // Another string or a method after it changes the text.
    let tail = body[close + 1..].lines().next().unwrap_or("").trim();
    if sql.contains("#{") || sql.contains('\\') || !(tail.is_empty() || tail.starts_with(')')) {
        return None;
    }
    let end = from + 1 + close;
    Some((from + 1, end, line_end.max(end)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sql(migration: &Migration, down: bool) -> Vec<&str> {
        migration
            .sections
            .iter()
            .filter(|s| s.down == down)
            .map(|s| migration.text[s.start..s.end].trim())
            .collect()
    }

    fn tool(path: &str, text: &str) -> Tool {
        tool_of(Path::new(path), text)
    }

    #[test]
    fn every_tool_is_recognised() {
        assert_eq!(tool("db/V1.2__add.sql", ""), Tool::Flyway);
        assert_eq!(tool("db/R__views.sql", ""), Tool::Flyway);
        assert_eq!(
            tool("a.sql", "\n--liquibase formatted sql\r\n"),
            Tool::Liquibase
        );
        assert_eq!(tool("0001_a.up.sql", ""), Tool::GolangMigrate);
        assert_eq!(tool("1_a.sql", "-- migrate:up\n"), Tool::Dbmate);
        assert_eq!(
            tool("prisma/migrations/20240101_a/migration.sql", ""),
            Tool::Prisma
        );
        assert_eq!(tool("db/migrate/20240101000000_a.rb", ""), Tool::Rails);
        assert_eq!(tool("supabase/migrations/2024_a.sql", ""), Tool::Supabase);
        assert_eq!(tool("1_a.sql", "-- +goose Up\n"), Tool::Goose);
        assert_eq!(tool("1_a.sql", "-- +migrate Up\n"), Tool::SqlMigrate);
        assert_eq!(tool("notes.sql", ""), Tool::Plain);
    }

    #[test]
    fn dbmate_and_liquibase_parts_are_told_apart() {
        let text =
            "-- migrate:up transaction:false\nCREATE INDEX a;\n-- migrate:down\nDROP INDEX a;\n";
        let m = read("1.sql".into(), text.into(), Tool::Dbmate);
        assert_eq!(sql(&m, false), ["CREATE INDEX a;"]);
        assert_eq!(sql(&m, true), ["DROP INDEX a;"]);
        assert_eq!(m.sections[0].transaction, Transaction::Never);

        let text = "--liquibase formatted sql\n--changeset me:1 runInTransaction:false dbms:postgresql,mysql\nA;\n--rollback B;\n--changeset me:2\nC;";
        let m = read("1.sql".into(), text.into(), Tool::Liquibase);
        // The first line stands before any changeset and holds no SQL.
        let last = &m.sections[m.sections.len() - 2..];
        assert_eq!(last[0].transaction, Transaction::Never);
        assert_eq!(last[0].only, ["postgresql", "mysql"]);
        assert_eq!(last[1].transaction, Transaction::Always);
    }

    #[test]
    fn goose_and_sql_migrate_parts_are_told_apart() {
        let text = "-- +goose Up\n-- +goose StatementBegin\nA;\n-- +goose StatementEnd\n-- +goose Down\nB;\n";
        let m = read("1.sql".into(), text.into(), Tool::Goose);
        assert!(sql(&m, false)[0].contains("A;"));
        assert_eq!(sql(&m, true), ["B;"]);
        assert_eq!(m.sections[0].transaction, Transaction::Always);
        let text = format!("-- +goose NO TRANSACTION\n{text}");
        let m = read("1.sql".into(), text, Tool::Goose);
        let up = m
            .sections
            .iter()
            .find(|s| m.text[s.start..].starts_with("-- +goose S"));
        assert_eq!(up.unwrap().transaction, Transaction::Never);

        let text = "-- +migrate Up notransaction\nA;\n-- +migrate Down\nB;\n";
        let m = read("1.sql".into(), text.into(), Tool::SqlMigrate);
        assert_eq!((sql(&m, false), sql(&m, true)), (vec!["A;"], vec!["B;"]));
        let kinds: Vec<Transaction> = m.sections.iter().map(|s| s.transaction).collect();
        assert_eq!(kinds, [Transaction::Never, Transaction::Always]);
    }

    #[test]
    fn rails_gives_its_sql_and_names_the_rest() {
        let text = "class A < ActiveRecord::Migration[7.1]\n  disable_ddl_transaction!\n  def up\n    add_column :t, :a, :string\n    create_table :b do |t|\n      t.string :c\n    end\n    execute <<~SQL\n      DROP TABLE x;\n    SQL\n    execute(\"DROP TABLE y\")\n    execute \"DROP TABLE #{z}\"\n  end\n  def down\n    execute 'CREATE TABLE x (a int)'\n    drop_table :b\n  end\nend\n";
        let m = read("1_a.rb".into(), text.into(), Tool::Rails);
        assert_eq!(sql(&m, false), ["DROP TABLE x;", "DROP TABLE y"]);
        assert_eq!(sql(&m, true), ["CREATE TABLE x (a int)"]);
        assert!(
            m.sections
                .iter()
                .all(|s| s.transaction == Transaction::Never)
        );
        let calls: Vec<&str> = m.not_sql.iter().map(|c| c.2.as_str()).collect();
        assert_eq!(calls, ["add_column", "create_table", "execute"]);
    }

    #[test]
    fn rails_blocks_do_not_hide_what_is_in_them() {
        let calls = |body: &str| -> Vec<String> {
            let text = format!("class A < ActiveRecord::Migration[7.1]\n{body}\nend\n");
            let m = read("1_a.rb".into(), text, Tool::Rails);
            m.not_sql.into_iter().map(|c| c.2).collect()
        };
        for (body, expected) in [
            (
                "  def change\n    safety_assured { remove_column :t, :a }\n  end",
                vec!["remove_column"],
            ),
            (
                "  def change\n    reversible do |dir|\n      dir.down { add_column :t, :a, :string }\n      dir.up { drop_table :t }\n    end\n    User.delete_all\n  end",
                vec!["drop_table", "User.delete_all"],
            ),
            (
                "  def change\n    safety_assured do\n      User.delete_all\n      create_table :b do |t|\n        t.string :c\n      end\n    end\n  end",
                vec!["User.delete_all", "create_table"],
            ),
            (
                "  def change\n    safety_assured { drop_table :t; execute \"SELECT 1\" }\n  end",
                vec!["execute", "drop_table"],
            ),
            (
                "  def change # all; of it\n    say \"#{count} rows\"\n    say_with_time(\"x\") { drop_table :t }\n  end",
                vec!["drop_table"],
            ),
            ("  def change = drop_table(:t)", vec!["drop_table"]),
            (
                "  def up; drop_table :t; end\n  def down; drop_table :u; end",
                vec!["drop_table"],
            ),
        ] {
            assert_eq!(calls(body), expected, "{body}");
        }
    }

    #[test]
    fn versions_are_ordered_as_numbers() {
        let mut names = ["V10__c.sql", "R__z.sql", "V1_9__b.sql", "V1.2__a.sql"]
            .map(|n| Order::of(Tool::Flyway, Path::new(n)));
        names.sort();
        let sorted: Vec<&str> = names.iter().map(|o| o.path.as_str()).collect();
        assert_eq!(
            sorted,
            ["V1.2__a.sql", "V1_9__b.sql", "V10__c.sql", "R__z.sql"]
        );
        let v2 = Order::of(Tool::Flyway, Path::new("V2__x.sql"));
        assert!(v2.is_up_to("V2"));
        assert!(!v2.is_up_to("V1"));
        let plain = Order::of(Tool::Plain, Path::new("0042_x.sql"));
        assert!(plain.is_up_to("0042"));
        assert!(plain.is_up_to("0042_x.sql"));
        assert!(!plain.is_up_to("0041"));
        assert!(plain.is_up_to("42"));
        // A name of another kind, given with `--tool flyway`.
        assert_eq!(
            Order::of(Tool::Flyway, Path::new("ärger.sql")).name,
            "ärger.sql\u{1}"
        );
        // Flyway compares versions, not names: 1 comes before 1.1.
        let of = |name: &str| Order::of(Tool::Flyway, Path::new(name));
        assert!(of("V1__z.sql") < of("V1.1__a.sql"));
        assert!(of("V1__z.sql").is_up_to("V1"));
        assert!(!of("V1.1__a.sql").is_up_to("V1"));
    }

    #[test]
    fn nothing_newer_is_clean_and_a_wrong_name_is_not() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("000041_a.up.sql"), "SELECT 1;").unwrap();
        let after = |name| load(dir.path(), &[".".into()], None, Some(name));
        assert!(after("41").unwrap().migrations.is_empty());
        assert!(after("99").is_err());
    }

    #[test]
    fn a_migration_in_another_language_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in [
            ("V1__a.sql", "SELECT 1;"),
            ("V2__b.java", "class V2__b {}"),
            ("3_c.go", "goose.AddMigrationContext(up, down)"),
            ("changelog.yaml", "databaseChangeLog:\n- changeSet:\n"),
            ("master.yaml", "databaseChangeLog:\n- include:\n"),
        ] {
            std::fs::write(dir.path().join(name), text).unwrap();
        }
        let mut found = load(dir.path(), &[".".into()], None, None).unwrap();
        found.unreadable.sort();
        let names: Vec<&str> = found.unreadable.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["3_c.go", "V2__b.java", "changelog.yaml"]);
    }

    #[cfg(unix)]
    #[test]
    fn links_are_followed_only_inside_and_never_passed_over() {
        use std::os::unix::fs::symlink;
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.sql"), "DROP TABLE t;").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        std::fs::write(at("1.sql"), "SELECT 1;").unwrap();
        symlink(at("1.sql"), at("2.sql")).unwrap();
        symlink(outside.path().join("secret.sql"), at("3.sql")).unwrap();
        symlink(outside.path(), at("more")).unwrap();
        let found = load(dir.path(), &[".".into()], None, None).unwrap();
        assert_eq!(found.migrations.len(), 2);
        let mut names: Vec<&str> = found.unreadable.iter().map(|(n, _)| n.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, ["3.sql", "more"]);
        let named = load(dir.path(), &["3.sql".into()], None, None).unwrap();
        assert_eq!(named.unreadable.len(), 1);
    }

    #[test]
    fn a_file_brings_the_ones_before_it_for_the_schema() {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in [
            ("001_a.sql", "CREATE TABLE t (a text);"),
            ("002_b.sql", "DROP TABLE t;"),
            ("003_c.sql", "SELECT 1;"),
        ] {
            std::fs::write(dir.path().join(name), text).unwrap();
        }
        let found = load(dir.path(), &["002_b.sql".into()], None, None).unwrap();
        let shown: Vec<(&str, bool)> = found
            .migrations
            .iter()
            .map(|m| (m.path.as_str(), m.checked))
            .collect();
        assert_eq!(shown, [("001_a.sql", false), ("002_b.sql", true)]);

        let found = load(dir.path(), &[".".into()], None, Some("002")).unwrap();
        let checked = found.migrations.iter().filter(|m| m.checked);
        assert_eq!(checked.count(), 1);
    }

    #[test]
    fn a_file_that_is_not_text_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("1.sql"), [0xff, 0xfe, 0x41, 0x00]).unwrap();
        let found = load(dir.path(), &["1.sql".into()], None, None).unwrap();
        assert_eq!(found.unreadable.len(), 1);
        assert!(load(dir.path(), &["missing.sql".into()], None, None).is_err());
    }
}
