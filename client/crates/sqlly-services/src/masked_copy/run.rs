//! The whole run: check, select, mask, write, look for leaks, commit.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use sqlly_core::{
    CellValue, ConnectionEnvironment, ConnectionProfile, ConnectionRoute, DisplayMessage,
    StudioError, StudioResult,
};
use tokio::sync::mpsc::UnboundedSender;

use crate::Services;
use crate::dump_render::{DumpContent, DumpLayout, DumpOptions};

use super::engine::CopyEngine;
use super::leak::{LeakReport, LeakWatch, long_number, whole_digits};
use super::mask::{
    MaskKey, Masked, Masker, comparable, each_field, left_by_redact, plain_text, redact,
};
use super::messages::{display, failure, failure_from, message, own, table_failure, with_detail};
use super::parts::{Part, missing, missing_constraints, read_parts, unwritten};
use super::plan::{AcceptedPoint, CopyPlan, Groups, MaskKind, Problem, RowMode, Severity};
use super::schema::{Column, DatabaseSchema, Table, TableId, TypeClass};
use super::select::{Cut, Selection, batch_size, matches_any, select_rows};
use super::session::Session;
use super::suggest::{SAMPLE_ROWS, Suggestion, fill_plan, name_kind, written_by_people};
use super::write::{
    Boundary, Load, MYSQL_MODE, MySqlCode, Output, Script, Structure, create_all, inserts,
    kept_mode,
};

#[derive(Clone, Default)]
pub struct CopyCancel(Arc<AtomicBool>);

impl CopyCancel {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    fn check(&self) -> StudioResult<()> {
        if self.is_cancelled() {
            Err(StudioError::QueryCancelled)
        } else {
            Ok(())
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CopyEvent {
    Selecting {
        table: String,
        rows: u64,
    },
    CreatingStructure,
    Writing {
        table: String,
        done: u64,
        total: u64,
    },
    Checking {
        table: String,
    },
}

pub enum CopyTarget {
    Database {
        profile: Box<ConnectionProfile>,
        /// Set by the caller, which knows the environments' own settings. The
        /// profile's own tag counts either way.
        production: bool,
    },
    Script {
        path: PathBuf,
        overwrite: bool,
    },
}

pub struct CopyRequest {
    pub source: ConnectionProfile,
    pub plan: CopyPlan,
    pub key: MaskKey,
    pub target: CopyTarget,
    /// Create tables and everything else in an empty target.
    pub create_structure: bool,
    /// Delete the rows of the planned tables in the target first.
    pub replace_rows: bool,
    /// Undo the copy when the leak check finds something.
    pub undo_on_leak: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableCount {
    pub table: String,
    pub rows: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CopyOutcome {
    pub tables: Vec<TableCount>,
    pub rows: u64,
    pub warnings: Vec<DisplayMessage>,
    pub leaks: LeakReport,
    /// False when the leak check undid the copy.
    pub kept: bool,
    pub script: Option<PathBuf>,
    pub elapsed: Duration,
    /// JSON field names that were copied and that nobody approved.
    pub fields: Vec<FieldNames>,
    /// Definitions with masked values, personal text or a password in them,
    /// and parts of tables that the copy lacks or has in another form, which
    /// nobody has accepted.
    pub definitions: u64,
    /// What to add to the plan to accept each of those.
    pub acceptable: Vec<AcceptedPoint>,
    /// The ones the plan accepts.
    pub accepted: Vec<DisplayMessage>,
    /// What no check can settle, one message for each column or definition.
    /// They are not in `warnings`.
    pub points: Vec<DisplayMessage>,
    /// Columns kept on SQLly's suggestion that have such a point, and that
    /// nobody has checked.
    pub unreviewed: Vec<String>,
    /// Points that nobody can accept, because it is not known what the copy
    /// lacks.
    pub gaps: u64,
}

impl CopyOutcome {
    /// Whether the copy holds something nobody has agreed to.
    pub fn unapproved(&self) -> bool {
        !self.fields.is_empty()
            || self.definitions > 0
            || !self.unreviewed.is_empty()
            || self.gaps > 0
    }

    /// Whether there is nothing left to look at. Text that people wrote can
    /// always hold a name that is in no other column.
    pub fn is_clean(&self) -> bool {
        self.kept && self.leaks.findings.is_empty() && self.points.is_empty() && !self.unapproved()
    }
}

/// The JSON field names of one column, most used first.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FieldNames {
    pub table: String,
    pub column: String,
    /// At most [`LISTED_FIELDS`] names, with how often each is used.
    pub names: Vec<(String, u64)>,
    /// How many different names there are, up to [`MAX_FIELDS`].
    pub distinct: u64,
}

impl FieldNames {
    fn message(&self) -> DisplayMessage {
        const SHOWN: usize = 20;
        let mut names: Vec<String> = self
            .names
            .iter()
            .take(SHOWN)
            .map(|(name, count)| format!("{name} ({count})"))
            .collect();
        if self.distinct > names.len() as u64 {
            names.push("…".to_string());
        }
        message(
            "warnings.fields_unapproved",
            &[
                ("table_name", &self.table),
                ("column_name", &self.column),
                ("count", &self.count_text()),
                ("field_names", &names.join(", ")),
            ],
        )
    }

    /// Counting stops at [`MAX_FIELDS`].
    pub fn count_text(&self) -> String {
        let more = if self.distinct >= MAX_FIELDS as u64 {
            "≥ "
        } else {
            ""
        };
        format!("{more}{}", self.distinct)
    }

    /// Adds what an earlier look found, without counting it twice.
    pub fn include(&mut self, earlier: &Self) {
        for (name, count) in &earlier.names {
            if !self.names.iter().any(|(known, _)| known == name) {
                self.names.push((name.clone(), *count));
                self.distinct += 1;
            }
        }
        self.distinct = self.distinct.max(earlier.distinct);
    }
}

pub const LISTED_FIELDS: usize = 200;
/// Different names counted per column. More than that is data, not structure.
pub const MAX_FIELDS: usize = 20_000;

#[derive(Default)]
struct FieldCounts(HashMap<String, u64>);

impl FieldCounts {
    fn add(&mut self, name: &str) {
        if let Some(count) = self.0.get_mut(name) {
            *count += 1;
        } else if self.0.len() < MAX_FIELDS {
            self.0.insert(name.to_string(), 1);
        }
    }

    fn named(self, table: &TableId, column: &str) -> Option<FieldNames> {
        let distinct = self.0.len() as u64;
        let mut names: Vec<(String, u64)> = self.0.into_iter().collect();
        names.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        names.truncate(LISTED_FIELDS);
        (distinct > 0).then(|| FieldNames {
            table: table.to_string(),
            column: column.to_string(),
            names,
            distinct,
        })
    }
}

/// One row before and after masking, as text. `None` is NULL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewRow {
    pub before: Vec<Option<String>>,
    pub after: Vec<Option<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TablePreview {
    pub table: String,
    pub columns: Vec<String>,
    pub masked: Vec<bool>,
    pub rows: Vec<PreviewRow>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CountReport {
    pub tables: Vec<TableCount>,
    pub rows: u64,
    pub warnings: Vec<DisplayMessage>,
}

/// A source database read for planning.
pub struct Inspection {
    pub schema: DatabaseSchema,
    samples: BTreeMap<TableId, Vec<Vec<CellValue>>>,
}

impl Inspection {
    /// The JSON field names in the sample, for every column that has any.
    pub fn field_names(&self) -> Vec<FieldNames> {
        let mut out = Vec::new();
        for (id, rows) in &self.samples {
            let columns = self.schema.tables.get(id).map(|table| &table.columns);
            for (at, column) in columns.into_iter().flatten().enumerate() {
                if !matches!(column.class, TypeClass::Json | TypeClass::Text) {
                    continue;
                }
                let mut counts = FieldCounts::default();
                for row in rows {
                    if let Some(CellValue::String(text)) = row.get(at)
                        && text.trim_start().starts_with(['{', '['])
                        && let Ok(document) = serde_json::from_str(text)
                    {
                        each_field(&document, &mut |name| counts.add(name));
                    }
                }
                out.extend(counts.named(id, &column.name));
            }
        }
        out
    }

    /// Completes `plan` with suggestions, keeping decisions already made.
    pub fn fill(&self, plan: &mut CopyPlan) -> BTreeMap<(String, String), Suggestion> {
        fill_plan(plan, &self.schema, &|table, at| {
            self.samples
                .get(table)
                .into_iter()
                .flatten()
                .filter_map(|row| row.get(at).cloned())
                .collect()
        })
    }
}

/// Refuses engines and routes a run cannot use, before connecting.
pub fn check_connection(profile: &ConnectionProfile) -> StudioResult<CopyEngine> {
    if !matches!(profile.route, ConnectionRoute::Direct) {
        return Err(failure(
            "errors.relay_connection",
            &[("profile_name", &profile.name)],
        ));
    }
    CopyEngine::for_database(profile.database_type).ok_or_else(|| {
        failure(
            "errors.unsupported_engine",
            &[("engine_name", profile.database_type.display_name())],
        )
    })
}

/// Refuses targets that must not be written to.
pub fn check_target(profile: &ConnectionProfile, production: bool) -> StudioResult<CopyEngine> {
    let engine = check_connection(profile)?;
    let tagged = match profile.production_override {
        Some(production) => production,
        None => profile.environment == ConnectionEnvironment::Production,
    };
    if production || tagged {
        return Err(failure(
            "errors.production_target",
            &[("profile_name", &profile.name)],
        ));
    }
    if profile.require_approved_changes {
        return Err(failure(
            "errors.approved_target",
            &[("profile_name", &profile.name)],
        ));
    }
    if profile.block_all_but_select || profile.enforce_read_only {
        return Err(failure(
            "errors.read_only_target",
            &[("profile_name", &profile.name)],
        ));
    }
    if profile.auto_wrap_rollback {
        return Err(failure(
            "errors.rollback_target",
            &[("profile_name", &profile.name)],
        ));
    }
    Ok(engine)
}

pub async fn load_schema(profile: &ConnectionProfile) -> StudioResult<DatabaseSchema> {
    quietly(load_schema_aloud(profile)).await
}

async fn load_schema_aloud(profile: &ConnectionProfile) -> StudioResult<DatabaseSchema> {
    check_connection(profile)?;
    let mut session = Session::open(profile).await?;
    DatabaseSchema::load_source(&mut session, profile).await
}

/// Drivers log what the server says, and some log the statement too. Both can
/// hold values from the source, so nothing below a run reaches a log.
/// Boxed, so a caller's own future stays small.
fn quietly<'a, T: 'a>(
    work: impl Future<Output = T> + Send + 'a,
) -> tracing::instrument::WithDispatch<Pin<Box<dyn Future<Output = T> + Send + 'a>>> {
    use tracing::instrument::WithSubscriber;
    let work: Pin<Box<dyn Future<Output = T> + Send + 'a>> = Box::pin(work);
    work.with_subscriber(tracing::subscriber::NoSubscriber::default())
}

fn argument(warning: &DisplayMessage, wanted: &str) -> Option<String> {
    warning
        .arguments()
        .find(|(name, _)| *name == wanted)
        .map(|(_, value)| value.to_string())
}

/// A warning of the dump without the server's words.
fn unread(warning: DisplayMessage) -> DisplayMessage {
    if argument(&warning, "detail").is_none() {
        return warning;
    }
    match argument(&warning, "object_name").or_else(|| argument(&warning, "table_name")) {
        Some(name) => message("warnings.definition_unread", &[("object_name", &name)]),
        None => message("warnings.structure_incomplete", &[]),
    }
}

/// Reads the structure and a few rows of every table.
pub async fn inspect(profile: &ConnectionProfile, cancel: &CopyCancel) -> StudioResult<Inspection> {
    quietly(inspect_aloud(profile, cancel)).await
}

async fn inspect_aloud(
    profile: &ConnectionProfile,
    cancel: &CopyCancel,
) -> StudioResult<Inspection> {
    check_connection(profile)?;
    let mut session = Session::open(profile).await?;
    let schema = DatabaseSchema::load_source(&mut session, profile).await?;
    session.begin_reading().await?;
    let mut samples = BTreeMap::new();
    let mut result = Ok(());
    // The server refuses to read a table whose rows it hides.
    for table in schema.tables.values().filter(|table| !table.rows_hidden) {
        if let Err(error) = cancel.check() {
            result = Err(error);
            break;
        }
        // Every column keeps its place; ones that cannot be read are NULL.
        let list: Vec<String> = table
            .columns
            .iter()
            .map(|column| {
                if column.server_managed || column.value_hidden || !schema.engine.can_read(column) {
                    "NULL".to_string()
                } else {
                    schema.engine.read_expression(column)
                }
            })
            .collect();
        match session
            .query(&first_rows(&schema, table, &list, None, SAMPLE_ROWS))
            .await
        {
            Ok(rows) => {
                samples.insert(table.id.clone(), rows);
            }
            Err(error) => {
                result = Err(table_failure(&table.id, None, &error));
                break;
            }
        }
    }
    session.end_reading().await;
    result.map(|()| Inspection { schema, samples })
}

fn first_rows(
    schema: &DatabaseSchema,
    table: &Table,
    list: &[String],
    condition: Option<&str>,
    count: usize,
) -> String {
    let filter = condition.map_or(String::new(), |condition| format!(" WHERE ({condition})"));
    let from = schema.engine.table(&table.id);
    let list = list.join(", ");
    match schema.engine {
        CopyEngine::SqlServer => format!("SELECT TOP ({count}) {list} FROM {from}{filter}"),
        _ => format!("SELECT {list} FROM {from}{filter} LIMIT {count}"),
    }
}

/// Names what the server hides, where a plan is otherwise only said to have
/// problems.
fn refuse_hidden(
    plan: &CopyPlan,
    schema: &DatabaseSchema,
    only: Option<&TableId>,
) -> StudioResult<()> {
    match plan.hidden(schema, only).into_iter().next() {
        Some(hidden) => Err(StudioError::QueryExecutionMessage(hidden)),
        None => Ok(()),
    }
}

fn refuse_blocked(problems: &[Problem]) -> StudioResult<()> {
    let blocking = problems
        .iter()
        .filter(|problem| problem.severity == Severity::Block)
        .count();
    if blocking > 0 {
        return Err(failure(
            "errors.plan_blocked",
            &[("count", &blocking.to_string())],
        ));
    }
    Ok(())
}

fn counts(selection: &Selection) -> Vec<TableCount> {
    selection
        .tables
        .iter()
        .map(|(table, rows)| TableCount {
            table: table.to_string(),
            rows: rows.len() as u64,
        })
        .collect()
}

async fn select(
    schema: &DatabaseSchema,
    plan: &CopyPlan,
    session: &mut Session,
    cancel: &CopyCancel,
    events: &UnboundedSender<CopyEvent>,
) -> StudioResult<Selection> {
    select_rows(
        schema,
        plan,
        session,
        &|| cancel.is_cancelled(),
        &mut |table, rows| {
            let _ = events.send(CopyEvent::Selecting {
                table: table.to_string(),
                rows,
            });
        },
    )
    .await
}

/// Selects the rows without writing anything: the counts are what a run
/// would copy. Only the parts of the plan about rows have to be right.
pub async fn count_rows(
    source: &ConnectionProfile,
    plan: &CopyPlan,
    cancel: &CopyCancel,
    events: &UnboundedSender<CopyEvent>,
) -> StudioResult<CountReport> {
    quietly(count_rows_aloud(source, plan, cancel, events)).await
}

async fn count_rows_aloud(
    source: &ConnectionProfile,
    plan: &CopyPlan,
    cancel: &CopyCancel,
    events: &UnboundedSender<CopyEvent>,
) -> StudioResult<CountReport> {
    check_connection(source)?;
    let mut session = Session::open(source).await?;
    let schema = DatabaseSchema::load_source(&mut session, source).await?;
    refuse_hidden(plan, &schema, None)?;
    let about_rows: Vec<Problem> = plan
        .check(&schema, None)
        .into_iter()
        .filter(|problem| problem.column.is_none())
        .collect();
    refuse_blocked(&about_rows)?;
    let warning = session.begin_reading().await?;
    let selected = select(&schema, plan, &mut session, cancel, events).await;
    session.end_reading().await;
    let selection = selected?;
    let noted = about_rows.into_iter().map(|problem| problem.message);
    Ok(CountReport {
        tables: counts(&selection),
        rows: selection.total(),
        warnings: warning
            .into_iter()
            .chain(noted)
            .chain(selection.warnings)
            .collect(),
    })
}

/// Masks the first rows of one table, for looking at.
pub async fn preview(
    source: &ConnectionProfile,
    plan: &CopyPlan,
    key: &MaskKey,
    table: &str,
    rows: usize,
) -> StudioResult<TablePreview> {
    quietly(preview_aloud(source, plan, key, table, rows)).await
}

async fn preview_aloud(
    source: &ConnectionProfile,
    plan: &CopyPlan,
    key: &MaskKey,
    table: &str,
    rows: usize,
) -> StudioResult<TablePreview> {
    check_connection(source)?;
    let mut session = Session::open(source).await?;
    let schema = DatabaseSchema::load_source(&mut session, source).await?;
    let Some(table) = schema.table_named(table) else {
        return Err(failure("problems.unknown_table", &[("table_name", table)]));
    };
    refuse_hidden(plan, &schema, Some(&table.id))?;
    let wrong: Vec<Problem> = plan
        .check(&schema, None)
        .into_iter()
        .filter(|problem| problem.table.as_deref() == Some(&table.id.to_string()))
        .collect();
    refuse_blocked(&wrong)?;
    let mut work = Work::new(&schema, plan, table, None)?;
    let list: Vec<String> = work
        .columns
        .iter()
        .map(|column| schema.engine.read_expression(column.column))
        .collect();
    session.begin_reading().await?;
    let condition = plan
        .table(&table.id)
        .and_then(|table| table.condition.as_deref());
    let found = session
        .query(&first_rows(&schema, table, &list, condition, rows))
        .await;
    session.end_reading().await;
    let written = plan
        .table(&table.id)
        .and_then(|table| table.condition.as_deref())
        .map(super::plan::shortened);
    let found = found.map_err(|error| table_failure(&table.id, written.as_deref(), &error))?;
    let shown = |row: &[CellValue]| -> Vec<Option<String>> {
        row.iter()
            .map(|value| match value {
                CellValue::Null => None,
                other => Some(plain_text(other)),
            })
            .collect()
    };
    let mut out = Vec::with_capacity(found.len());
    for row in found {
        let before = shown(&row);
        let after = shown(&work.mask(key, row, &[], None)?);
        out.push(PreviewRow { before, after });
    }
    Ok(TablePreview {
        table: table.id.to_string(),
        columns: work
            .columns
            .iter()
            .map(|column| column.column.name.clone())
            .collect(),
        masked: work
            .columns
            .iter()
            .map(|column| column.masker.is_some())
            .collect(),
        rows: out,
    })
}

struct ColumnWork<'a> {
    column: &'a Column,
    /// `None` copies the value as it is.
    masker: Option<Masker>,
    /// Where the `by` column of a date shift is in the row.
    link: Option<usize>,
    /// The leak check watches for this column's originals.
    origin: Option<u32>,
    mask: MaskKind,
    /// The column it refers to is the one that is reported.
    follows: bool,
    kept: u64,
    unchanged: u64,
    /// Copied unmasked by the plan, and shaped like personal data.
    personal: u64,
    /// Copied unmasked, and as long as a phone or account number.
    long_numbers: u64,
    /// Redacted, with other text left around it.
    left: u64,
    /// JSON field names that were masked, and those copied without anybody's
    /// approval.
    fields_masked: u64,
    fields: FieldCounts,
    /// Text in a number column, which SQLite allows.
    text_in_numbers: u64,
    /// Values with text left in them that people may have written.
    written: u64,
}

/// One unique index of the target, and the masked values it has been given.
struct UniqueWatch {
    /// Position in the row, and how the target compares the column.
    columns: Vec<(usize, bool, bool)>,
    /// Masked values to originals, both hashed.
    seen: HashMap<[u8; 16], [u8; 16]>,
}

impl UniqueWatch {
    /// `None` with a NULL in it, which no other row equals.
    fn hash(&self, key: &MaskKey, row: &[CellValue]) -> Option<[u8; 16]> {
        let mut text = String::new();
        for (at, case_sensitive, pads) in &self.columns {
            let value = &row[*at];
            if matches!(value, CellValue::Null) {
                return None;
            }
            let part = comparable(&plain_text(value), *case_sensitive, *pads);
            text.push_str(&format!("{}:{part}", part.len()));
        }
        Some(key.remember(&text))
    }
}

struct Work<'a> {
    table: &'a Table,
    columns: Vec<ColumnWork<'a>>,
    unique: Vec<UniqueWatch>,
}

impl<'a> Work<'a> {
    fn new(
        schema: &'a DatabaseSchema,
        plan: &CopyPlan,
        table: &'a Table,
        mut watch: Option<&mut LeakWatch>,
    ) -> StudioResult<Self> {
        let groups = Groups::new(plan, schema);
        let names: Vec<&Column> = table.copied_columns().collect();
        let mut columns = Vec::with_capacity(names.len());
        for column in &names {
            let place = (table.id.clone(), column.name.clone());
            let rule = plan.rule(&table.id, &column.name);
            let effective = match rule {
                Some(rule) if rule.mask == MaskKind::Follow => groups.rule(plan, &place),
                other => other,
            };
            let undecided = || {
                failure(
                    "problems.undecided_column",
                    &[
                        ("table_name", &table.id.to_string()),
                        ("column_name", &column.name),
                    ],
                )
            };
            // Never fall back to copying: no rule is an error here too.
            let effective = effective
                .filter(|rule| !matches!(rule.mask, MaskKind::Undecided | MaskKind::Follow))
                .ok_or_else(undecided)?;
            let masker = effective
                .mask
                .hides()
                .then(|| Masker::new(effective, groups.shape(schema, &place)))
                .transpose()
                .map_err(|_| undecided())?;
            let watched = matches!(
                column.class,
                TypeClass::Text
                    | TypeClass::Json
                    | TypeClass::Xml
                    | TypeClass::Uuid
                    | TypeClass::Integer
                    | TypeClass::Decimal
                    | TypeClass::Float
                    | TypeClass::Other
            );
            let is_name = |kind| {
                matches!(
                    kind,
                    MaskKind::FullName | MaskKind::FirstName | MaskKind::LastName
                )
            };
            let origin = match (&masker, watch.as_deref_mut()) {
                (Some(_), Some(watch)) if watched => {
                    let origin = watch.origin(&table.id, &column.name);
                    if is_name(effective.mask) || name_kind(&column.name).is_some_and(is_name) {
                        watch.names(origin);
                    }
                    Some(origin)
                }
                _ => None,
            };
            columns.push(ColumnWork {
                column,
                link: effective
                    .by
                    .as_ref()
                    .and_then(|by| names.iter().position(|other| other.name == *by)),
                masker,
                origin,
                mask: effective.mask,
                follows: rule.is_some_and(|rule| rule.mask == MaskKind::Follow),
                kept: 0,
                unchanged: 0,
                personal: 0,
                long_numbers: 0,
                left: 0,
                fields_masked: 0,
                fields: FieldCounts::default(),
                text_in_numbers: 0,
                written: 0,
            });
        }
        let mut work = Self {
            table,
            columns,
            unique: Vec::new(),
        };
        work.compare_like(table);
        Ok(work)
    }

    /// Checks unique values the way `target`, the table being filled, does.
    fn compare_like(&mut self, target: &Table) {
        self.unique = target
            .unique_keys
            .iter()
            .filter_map(|key| {
                let columns: Vec<(usize, bool, bool)> = key
                    .columns
                    .iter()
                    .map(|name| {
                        let at = self.columns.iter().position(|c| c.column.name == *name)?;
                        let column = target.column(name)?;
                        Some((at, column.case_sensitive, column.pads))
                    })
                    .collect::<Option<_>>()?;
                // Values nobody changes are as unique as they were.
                columns
                    .iter()
                    .any(|(at, ..)| self.columns[*at].masker.is_some())
                    .then(|| UniqueWatch {
                        columns,
                        seen: HashMap::new(),
                    })
            })
            .collect();
    }

    fn mask(
        &mut self,
        key: &MaskKey,
        mut row: Vec<CellValue>,
        cuts: &[(&Cut, Vec<usize>, Vec<usize>)],
        mut watch: Option<&mut LeakWatch>,
    ) -> StudioResult<Vec<CellValue>> {
        for (cut, reference, cleared) in cuts {
            let values: Vec<CellValue> = reference.iter().map(|at| row[*at].clone()).collect();
            if cut.is_missing(&values) {
                for at in cleared {
                    row[*at] = CellValue::Null;
                }
            }
        }
        let mut out = Vec::with_capacity(row.len());
        for (at, work) in self.columns.iter_mut().enumerate() {
            let value = &row[at];
            let Some(masker) = &work.masker else {
                let numeric = is_numeric(work.column);
                if numeric && !work.column.identity && !work.follows {
                    work.long_numbers += u64::from(long_number(value));
                    let text = matches!(value, CellValue::String(text)
                        if text.trim().parse::<f64>().is_err() && !text.trim().is_empty());
                    work.text_in_numbers += u64::from(text);
                } else if let CellValue::String(text) = value
                    && matches!(
                        work.column.class,
                        TypeClass::Text | TypeClass::Json | TypeClass::Xml | TypeClass::Other
                    )
                    && redact(text) != *text
                {
                    work.personal += 1;
                }
                if matches!(value, CellValue::String(text) if written_by_people(work.column, text))
                {
                    work.written += 1;
                }
                out.push(value.clone());
                continue;
            };
            let masked = match masker.apply(key, value, work.link.map(|link| &row[link])) {
                Masked::Nothing => value.clone(),
                Masked::Kept => {
                    work.kept += 1;
                    value.clone()
                }
                Masked::Changed(masked) => {
                    match work.mask {
                        MaskKind::Redact => {
                            let left = u64::from(left_by_redact(&plain_text(&masked)));
                            work.left += left;
                            work.written += left;
                        }
                        MaskKind::Json => {
                            if let Ok(document) = serde_json::from_str(&plain_text(value)) {
                                each_field(&document, &mut |name| {
                                    if masker.masks_field(name) {
                                        work.fields_masked += 1;
                                    } else if !masker.approves_field(name) {
                                        work.fields.add(name);
                                    }
                                });
                            }
                        }
                        _ => {}
                    }
                    if masked == *value && work.mask != MaskKind::Redact {
                        work.unchanged += 1;
                    }
                    if let Some(watch) = watch.as_deref_mut() {
                        match work.origin {
                            Some(origin) if work.mask == MaskKind::Json => {
                                watch
                                    .original_json(origin, value, &|name| masker.masks_field(name));
                                watch.generated_json(&masked);
                            }
                            Some(origin) if is_numeric(work.column) => {
                                match (whole_digits(value), whole_digits(&masked)) {
                                    (Some(digits), Some(masked)) if long_number(value) => {
                                        watch.original(origin, &CellValue::String(digits));
                                        watch.generated(&CellValue::String(masked));
                                    }
                                    _ => watch.not_compared(value),
                                }
                            }
                            Some(origin) => {
                                watch.original(origin, value);
                                watch.generated(&masked);
                            }
                            None => watch.not_compared(value),
                        }
                    }
                    masked
                }
            };
            out.push(masked);
        }
        for watch in &mut self.unique {
            let (Some(result), Some(original)) = (watch.hash(key, &out), watch.hash(key, &row))
            else {
                continue;
            };
            if *watch.seen.entry(result).or_insert(original) != original {
                let names: Vec<&str> = watch
                    .columns
                    .iter()
                    .map(|(at, ..)| self.columns[*at].column.name.as_str())
                    .collect();
                return Err(failure(
                    "errors.collision",
                    &[
                        ("table_name", &self.table.id.to_string()),
                        ("column_name", &names.join(", ")),
                    ],
                ));
            }
        }
        Ok(out)
    }

    /// What was copied that somebody has to look at.
    fn unseen(&mut self, plan: &CopyPlan, seen: &mut Unseen) {
        let table = self.table.id.to_string();
        for work in &mut self.columns {
            let column = &work.column.name;
            let before = seen.points.len();
            if let Some(fields) = std::mem::take(&mut work.fields).named(&self.table.id, column) {
                seen.points.push(fields.message());
                seen.fields.push(fields);
            }
            if work.written > 0 {
                let name = format!("{table}.{column}");
                seen.points
                    .push(message("warnings.kept_text", &[("column_name", &name)]));
            }
            for (count, key) in [
                (work.personal, "warnings.looks_personal"),
                (work.long_numbers, "warnings.long_numbers"),
                (work.text_in_numbers, "warnings.text_in_numbers"),
            ] {
                if count > 0 {
                    seen.points.push(counted(key, &table, column, count));
                }
            }
            if seen.points.len() > before {
                seen.note_unreviewed(plan, &self.table.id, column);
            }
        }
    }

    fn warnings(&self) -> Vec<DisplayMessage> {
        let table = self.table.id.to_string();
        let mut out = Vec::new();
        for work in &self.columns {
            for (count, key) in [
                (work.kept, "warnings.kept_values"),
                (work.unchanged, "warnings.unchanged_values"),
                (work.left, "warnings.not_redacted"),
                (work.fields_masked, "warnings.field_names"),
            ] {
                if count > 0 {
                    out.push(counted(key, &table, &work.column.name, count));
                }
            }
        }
        out
    }
}

fn is_numeric(column: &Column) -> bool {
    matches!(
        column.class,
        TypeClass::Integer | TypeClass::Decimal | TypeClass::Float
    )
}

fn counted(key: &str, table: &str, column: &str, count: u64) -> DisplayMessage {
    message(
        key,
        &[
            ("table_name", table),
            ("column_name", column),
            ("count", &count.to_string()),
        ],
    )
}

/// What the result asks somebody to look at.
#[derive(Default)]
struct Unseen {
    points: Vec<DisplayMessage>,
    gaps: u64,
    fields: Vec<FieldNames>,
    unreviewed: Vec<String>,
    acceptable: Vec<AcceptedPoint>,
    accepted: Vec<DisplayMessage>,
}

impl Unseen {
    /// A point the plan cannot accept.
    fn gap(&mut self, words: DisplayMessage) {
        self.gaps += 1;
        self.points.push(words);
    }

    /// What could not be read, without a name that anybody could look up.
    fn take_unknown(&mut self, warnings: &mut Vec<DisplayMessage>) {
        const STRUCTURE_INCOMPLETE: &str = "services.masked_copy.warnings.structure_incomplete";
        let mut at = 0;
        while at < warnings.len() {
            if warnings[at].key() == Some(STRUCTURE_INCOMPLETE) {
                self.gap(warnings.remove(at));
            } else {
                at += 1;
            }
        }
    }

    /// Rows that `schema`'s server may keep from this login, in the target or
    /// in the source. Another login may see fewer, so whoever accepts this
    /// accepts it for this one only.
    fn ask_about_hidden_rows(
        &mut self,
        request: &CopyRequest,
        schema: &DatabaseSchema,
        planned: &[TableId],
        target: bool,
    ) {
        let (policy, unknown, part, whole) = if target {
            (
                "warnings.target_row_policy",
                "warnings.target_hiding_unknown",
                "TARGET SECURITY POLICY",
                "TARGET",
            )
        } else {
            (
                "problems.row_policy",
                "problems.hiding_unknown",
                "SECURITY POLICY",
                "SOURCE",
            )
        };
        for id in planned {
            let table = schema.tables.get(id);
            if let Some(filters) = table.and_then(|table| table.row_policy.as_deref()) {
                let name = id.to_string();
                let words = message(policy, &[("table_name", &name)]);
                let seen = serde_json::json!([filters, schema.login]).to_string();
                let point = AcceptedPoint::new(&request.key, name, part.into(), &seen);
                self.ask(&request.plan, point, words);
            }
        }
        // No policy can be on tables that the copy has just made.
        if schema.unknowns.hiding && !(target && request.create_structure) {
            let part = "HIDDEN ROWS".into();
            let point = AcceptedPoint::new(&request.key, whole.into(), part, &schema.login);
            self.ask(&request.plan, point, message(unknown, &[]));
        }
    }

    /// Triggers and routines that the source may keep from this login. They
    /// only matter to a copy that would create them.
    fn ask_about_hidden_code(&mut self, request: &CopyRequest, schema: &DatabaseSchema) {
        let (triggers, routines) = (schema.unknowns.triggers, schema.unknowns.routines);
        if request.create_structure && (triggers || routines) {
            let seen = serde_json::json!([schema.login, triggers, routines]).to_string();
            let part = "HIDDEN CODE".into();
            let point = AcceptedPoint::new(&request.key, "SOURCE".into(), part, &seen);
            self.ask(&request.plan, point, message("warnings.code_unseen", &[]));
        }
    }

    /// A point the plan can accept, for exactly this definition.
    fn ask(&mut self, plan: &CopyPlan, point: AcceptedPoint, words: DisplayMessage) {
        if plan.accepted.contains(&point) {
            self.accepted.push(words);
        } else {
            self.points.push(words);
            self.acceptable.push(point);
        }
    }

    /// Remembers a column that is only kept because SQLly suggested it.
    fn note_unreviewed(&mut self, plan: &CopyPlan, table: &TableId, column: &str) {
        let name = format!("{table}.{column}");
        if plan.rule(table, column).is_some_and(|rule| rule.suggested)
            && !self.unreviewed.contains(&name)
        {
            self.unreviewed.push(name);
        }
    }
}

/// Runs the plan. Nothing is written until the plan, the target and the row
/// selection are all fine, and the rows go in as one transaction.
pub async fn run_copy(
    services: &Services,
    request: &CopyRequest,
    cancel: &CopyCancel,
    events: &UnboundedSender<CopyEvent>,
) -> StudioResult<CopyOutcome> {
    quietly(run_copy_aloud(services, request, cancel, events)).await
}

async fn run_copy_aloud(
    services: &Services,
    request: &CopyRequest,
    cancel: &CopyCancel,
    events: &UnboundedSender<CopyEvent>,
) -> StudioResult<CopyOutcome> {
    let started = Instant::now();
    let engine = check_connection(&request.source)?;
    match &request.target {
        CopyTarget::Database {
            profile,
            production,
        } => {
            if check_target(profile, *production)? != engine {
                return Err(failure("errors.different_engines", &[]));
            }
        }
        CopyTarget::Script { path, overwrite } => {
            if path.exists() && !overwrite {
                let name = path
                    .file_name()
                    .unwrap_or(path.as_os_str())
                    .to_string_lossy()
                    .into_owned();
                return Err(failure("errors.file_exists", &[("file_name", &name)]));
            }
            if request.replace_rows {
                return Err(failure("errors.script_replace", &[]));
            }
        }
    }
    let mut source = Session::open(&request.source).await?;
    let schema = DatabaseSchema::load_source(&mut source, &request.source).await?;
    refuse_hidden(&request.plan, &schema, None)?;
    let problems = request.plan.check(&schema, Some(&request.key));
    refuse_blocked(&problems)?;
    // Whatever the check let through that a run would stumble over, before
    // anything exists in the target.
    for id in planned_tables(&schema, &request.plan) {
        Work::new(&schema, &request.plan, &schema.tables[&id], None)?;
    }

    let target = match &request.target {
        CopyTarget::Database { profile, .. } => {
            let mut session = Session::open(profile).await?;
            refuse_same(
                &request.source,
                &mut source,
                profile,
                &mut session,
                request.replace_rows,
            )
            .await?;
            let found = DatabaseSchema::load(&mut session).await?;
            check_target_state(&schema, &found, request, &mut source, &mut session).await?;
            Some(session)
        }
        CopyTarget::Script { path, .. } => {
            if engine == CopyEngine::Sqlite
                && let Ok(path) = std::fs::canonicalize(path)
                && source.identity().await == Some(path.to_string_lossy().into_owned())
            {
                return Err(failure("errors.script_is_source", &[]));
            }
            None
        }
    };

    let snapshot = source.begin_reading().await?;
    let result = copy(
        services,
        request,
        &schema,
        &mut source,
        target,
        cancel,
        events,
    )
    .await;
    source.end_reading().await;
    let mut outcome = result?;
    // Some of them have become points by now.
    let noted: Vec<DisplayMessage> = problems
        .into_iter()
        .map(|problem| problem.message)
        .filter(|words| !outcome.points.contains(words) && !outcome.accepted.contains(words))
        .collect();
    outcome
        .warnings
        .splice(0..0, snapshot.into_iter().chain(noted));
    outcome.elapsed = started.elapsed();
    Ok(outcome)
}

/// One address, reached the same way. `localhost:1433` behind two tunnels is
/// two servers; what the servers say about themselves decides then.
fn same_address(source: &ConnectionProfile, target: &ConnectionProfile) -> bool {
    use sqlly_core::saved_tunnel::way_to_server;
    source.server.eq_ignore_ascii_case(&target.server)
        && source.port == target.port
        && source.database == target.database
        && way_to_server(source) == way_to_server(target)
}

async fn refuse_same(
    source_profile: &ConnectionProfile,
    source: &mut Session,
    target_profile: &ConnectionProfile,
    target: &mut Session,
    replace_rows: bool,
) -> StudioResult<()> {
    let shared = source.shares_database(target).await;
    let same_identity = match (source.identity().await, target.identity().await) {
        (Some(source), Some(target)) => source == target,
        _ => false,
    };
    if shared == Some(true) || same_identity || same_address(source_profile, target_profile) {
        return Err(failure("errors.same_database", &[]));
    }
    // Without a clear answer, an empty target cannot be the source, but
    // deleting rows could hit it.
    if shared.is_none() && replace_rows {
        return Err(failure("errors.same_unknown", &[]));
    }
    Ok(())
}

fn planned_tables(schema: &DatabaseSchema, plan: &CopyPlan) -> Vec<TableId> {
    schema
        .tables
        .keys()
        .filter(|id| plan.row_mode(id) != RowMode::None)
        .cloned()
        .collect()
}

fn delete_circle(tables: &[String]) -> StudioError {
    failure(
        "errors.delete_circle",
        &[("table_names", &tables.join(", "))],
    )
}

pub(super) async fn has_rows(session: &mut Session, table: &TableId) -> StudioResult<bool> {
    let name = session.engine().table(table);
    Ok(session
        .count(&format!(
            "SELECT CASE WHEN EXISTS (SELECT 1 FROM {name}) THEN 1 ELSE 0 END"
        ))
        .await?
        == 1)
}

async fn check_target_state(
    schema: &DatabaseSchema,
    target: &DatabaseSchema,
    request: &CopyRequest,
    source: &mut Session,
    session: &mut Session,
) -> StudioResult<()> {
    if request.create_structure {
        return if target.tables.is_empty() {
            // The new tables get the storage engines of the source.
            check_transactions(source, &planned_tables(schema, &request.plan)).await
        } else {
            Err(failure("errors.target_has_tables", &[]))
        };
    }
    let planned = planned_tables(schema, &request.plan);
    check_target_shape(schema, target, &planned)?;
    if target.unknowns.triggers {
        return Err(failure("errors.target_triggers_unseen", &[]));
    }
    check_transactions(session, &planned).await?;
    let mut filled = Vec::new();
    for id in &planned {
        if has_rows(session, id).await? {
            filled.push(id.clone());
        }
    }
    if filled.is_empty() {
        return Ok(());
    }
    if !request.replace_rows {
        let names: Vec<String> = filled.iter().map(ToString::to_string).collect();
        return Err(failure(
            "errors.target_has_rows",
            &[("table_names", &names.join(", "))],
        ));
    }
    super::referring::check(target, &planned, &filled, session).await?;
    Load::new(target, &planned)
        .delete_rows()
        .map(|_| ())
        .map_err(|tables| delete_circle(&tables))
}

/// Rows and values of the target that this login does not see. An existing
/// table could look empty, and the leak check would miss what it cannot read.
fn check_target_sight(
    schema: &DatabaseSchema,
    target: &DatabaseSchema,
    planned: &[TableId],
) -> StudioResult<()> {
    let tables = || planned.iter().filter_map(|id| target.tables.get(id));
    let rows: Vec<String> = tables()
        .filter(|table| table.rows_hidden)
        .map(|table| table.id.to_string())
        .collect();
    if !rows.is_empty() {
        return Err(failure(
            "errors.target_rows_hidden",
            &[("table_names", &rows.join(", "))],
        ));
    }
    let values: Vec<String> = tables()
        .flat_map(|table| {
            let copied = &schema.tables[&table.id];
            table
                .columns
                .iter()
                .filter(move |column| column.value_hidden && copied.column(&column.name).is_some())
                .map(move |column| format!("{}.{}", table.id, column.name))
        })
        .collect();
    if !values.is_empty() {
        return Err(failure(
            "errors.target_values_hidden",
            &[("column_names", &values.join(", "))],
        ));
    }
    Ok(())
}

/// MySQL storage engines such as MyISAM ignore a rollback, so a failed or
/// leaking copy could not be undone.
async fn check_transactions(session: &mut Session, planned: &[TableId]) -> StudioResult<()> {
    if session.engine() != CopyEngine::MySql {
        return Ok(());
    }
    let rows = session
        .query(
            "SELECT t.TABLE_NAME FROM information_schema.TABLES t \
             JOIN information_schema.ENGINES e ON e.ENGINE = t.ENGINE \
             WHERE t.TABLE_SCHEMA = DATABASE() AND COALESCE(e.TRANSACTIONS, 'NO') <> 'YES'",
        )
        .await?;
    let unsafe_table = rows
        .iter()
        .map(|row| super::schema::text(row.first()))
        .find(|name| planned.iter().any(|id| id.name == *name));
    match unsafe_table {
        Some(name) => Err(failure("errors.no_transactions", &[("table_name", &name)])),
        None => Ok(()),
    }
}

/// The target has every table and column the copy writes, and nothing it
/// cannot fill.
fn check_target_shape(
    schema: &DatabaseSchema,
    target: &DatabaseSchema,
    planned: &[TableId],
) -> StudioResult<()> {
    check_target_sight(schema, target, planned)?;
    for id in planned {
        let name = id.to_string();
        let Some(table) = target.tables.get(id) else {
            return Err(failure(
                "errors.target_missing_table",
                &[("table_name", &name)],
            ));
        };
        if table.inherited {
            return Err(failure("problems.inherited", &[("table_name", &name)]));
        }
        for column in schema.tables[id].copied_columns() {
            if !table
                .copied_columns()
                .any(|other| other.name == column.name)
            {
                return Err(failure(
                    "errors.target_missing_column",
                    &[("table_name", &name), ("column_name", &column.name)],
                ));
            }
        }
        for column in table.copied_columns() {
            if !column.nullable
                && !column.has_default
                && !column.identity
                && !schema.tables[id]
                    .copied_columns()
                    .any(|other| other.name == column.name)
            {
                return Err(failure(
                    "errors.target_required_column",
                    &[("table_name", &name), ("column_name", &column.name)],
                ));
            }
        }
        if matches!(target.engine, CopyEngine::MySql | CopyEngine::Sqlite)
            && table.triggers.iter().any(|trigger| trigger.enabled)
        {
            return Err(failure("errors.target_triggers", &[("table_name", &name)]));
        }
    }
    Ok(())
}

async fn copy(
    services: &Services,
    request: &CopyRequest,
    schema: &DatabaseSchema,
    source: &mut Session,
    target: Option<Session>,
    cancel: &CopyCancel,
    events: &UnboundedSender<CopyEvent>,
) -> StudioResult<CopyOutcome> {
    let selection = select(schema, &request.plan, source, cancel, events).await?;
    let mut warnings = Vec::new();
    let structure = if request.create_structure {
        let _ = events.send(CopyEvent::CreatingStructure);
        let structure =
            read_structure(services, &request.source, source, cancel, &mut warnings).await?;
        if let Some(id) = planned_tables(schema, &request.plan)
            .iter()
            .find(|id| structure.lacks(id))
        {
            return Err(failure(
                "errors.table_left_out",
                &[("table_name", &id.to_string())],
            ));
        }
        if let Some(id) = planned_tables(schema, &request.plan)
            .iter()
            .find(|id| !structure.creates(id))
        {
            // What the scripting said about it, or that it is not there.
            let missing = message(
                "errors.target_missing_table",
                &[("table_name", &id.to_string())],
            );
            let why = warnings
                .iter()
                .find(|warning| warning.fallback().contains(&id.name))
                .unwrap_or(&missing);
            return Err(StudioError::QueryExecutionMessage(with_detail(
                "errors.structure_failed",
                &[],
                why.clone(),
            )));
        }
        Some(structure)
    } else {
        None
    };
    cancel.check()?;
    let mut output = match (target, &request.target) {
        (Some(session), _) => Output::Database(Box::new(session)),
        (None, CopyTarget::Script { path, .. }) => {
            Output::Script(Script::create(schema.engine, path)?)
        }
        (None, CopyTarget::Database { .. }) => {
            return Err(failure("errors.target_has_tables", &[]));
        }
    };
    let planned = planned_tables(schema, &request.plan);

    // A script is written for a target that looks like the source.
    let mut shape = schema.clone();
    if matches!(output, Output::Script(_)) {
        let load = Load::new(&shape, &planned);
        for sql in load
            .script_settings()
            .into_iter()
            .chain(load.script_guard(request.create_structure))
        {
            output.run(&sql).await?;
        }
        let stuck = matches!(schema.engine, CopyEngine::MySql | CopyEngine::Sqlite)
            && !request.create_structure
            && planned
                .iter()
                .any(|id| schema.tables[id].triggers.iter().any(|t| t.enabled));
        if stuck {
            warnings.push(message("warnings.script_triggers", &[]));
        } else if schema.unknowns.triggers && !request.create_structure {
            warnings.push(message("warnings.script_triggers_unseen", &[]));
        }
    }
    if let Some(structure) = &structure {
        if schema.engine == CopyEngine::MySql {
            output.run("SET FOREIGN_KEY_CHECKS = 0").await?;
        }
        if schema.engine == CopyEngine::Postgres {
            // Definitions leave out the schemas on the source's path.
            output.run(&search_path(source).await?).await?;
        }
        for statements in [
            &structure.objects,
            &structure.constraints,
            &structure.foreign_keys,
        ] {
            warnings.extend(
                create_all(&mut output, statements, &structure.modes)
                    .await
                    .map_err(|error| failure_from("errors.structure_failed", &[], &error))?,
            );
        }
        if !structure.modes.is_empty() {
            // Nothing but those objects is made under another mode.
            output.run(MYSQL_MODE).await?;
        }
        for table in shape.tables.values_mut() {
            table.triggers.clear();
        }
    }
    if let Output::Database(session) = &mut output {
        let left_behind = |error: StudioError| {
            if structure.is_none() {
                return error;
            }
            failure_from("errors.structure_failed", &[], &error)
        };
        shape = DatabaseSchema::load(session).await.map_err(left_behind)?;
        if structure.is_some()
            && planned.iter().any(|id| !shape.tables.contains_key(id))
            && let Some(skipped) = warnings.iter().find(|warning| {
                warning.key() == Some("services.masked_copy.warnings.object_skipped")
            })
        {
            // This says more than a missing table.
            return Err(StudioError::QueryExecutionMessage(with_detail(
                "errors.structure_failed",
                &[],
                skipped.clone(),
            )));
        }
        check_target_shape(schema, &shape, &planned).map_err(left_behind)?;
    }

    let mut load = Load::new(&shape, &planned);
    // The guard has opened it.
    load.begun = matches!(schema.engine, CopyEngine::Postgres | CopyEngine::Sqlite)
        && matches!(output, Output::Script(_));
    let mut watch = LeakWatch::new(&request.key);
    let mut unseen = Unseen::default();
    unseen.take_unknown(&mut warnings);
    unseen.ask_about_hidden_rows(request, schema, &planned, false);
    unseen.ask_about_hidden_code(request, schema);
    if matches!(output, Output::Database(_)) {
        unseen.ask_about_hidden_rows(request, &shape, &planned, true);
    }
    let written = write_rows(
        request,
        schema,
        source,
        &selection,
        &load,
        &mut output,
        &mut watch,
        &mut unseen,
        cancel,
        events,
    )
    .await;
    let tables = match written {
        Ok((tables, more)) => {
            warnings.extend(more);
            tables
        }
        Err(error) => {
            // A dropped script takes its unfinished file with it.
            if let Output::Database(session) = &mut output {
                let _ = session.execute(load.rollback()).await;
                if matches!(error, StudioError::QueryCancelled) {
                    return Err(if request.create_structure {
                        failure("errors.stopped_structure", &[])
                    } else {
                        error
                    });
                }
                let key = if request.create_structure {
                    "errors.rolled_back_structure"
                } else {
                    "errors.rolled_back"
                };
                return Err(failure_from(key, &[], &error));
            }
            return Err(error);
        }
    };

    let names: HashSet<String> = schema
        .tables
        .values()
        .flat_map(|table| {
            let columns = table.columns.iter().map(|column| &column.name);
            [&table.id.schema, &table.id.name]
                .into_iter()
                .chain(columns)
        })
        .map(|name| name.to_lowercase())
        .chain(structure.iter().flat_map(Structure::names))
        .collect();
    for sql in structure.iter().flat_map(Structure::statements) {
        let mode = structure
            .as_ref()
            .and_then(|structure| structure.modes.get(sql))
            .map(String::as_str);
        let (whole, words) = watch.origins_in(schema.engine, mode, sql, &names);
        let name = super::write::headline(sql);
        for (origins, key) in [
            (&whole, "warnings.structure_original"),
            (&words, "warnings.structure_words"),
        ] {
            if origins.is_empty() {
                continue;
            }
            let origins = origins.join(", ");
            let words = message(key, &[("object_name", &name), ("column_names", &origins)]);
            if whole.is_empty() {
                unseen.points.push(words);
            } else {
                let point = AcceptedPoint::new(&request.key, name.clone(), origins, sql);
                unseen.ask(&request.plan, point, words);
            }
        }
    }
    let leaks = watch.finish();
    for word in &leaks.words {
        unseen.points.push(message(
            "warnings.name_words",
            &[
                ("table_name", &word.table),
                ("column_name", &word.column),
                ("count", &word.cells.to_string()),
                ("origin", &word.origin),
            ],
        ));
        if let Some(id) = planned.iter().find(|id| id.to_string() == word.table) {
            unseen.note_unreviewed(&request.plan, id, &word.column);
        }
    }
    // Personal text in the code itself, which nothing masks.
    if let Some(structure) = &structure {
        for (point, words) in structure.points(&request.key) {
            unseen.ask(&request.plan, point, words);
        }
    }
    let kept = !(request.undo_on_leak && !leaks.findings.is_empty());
    if !kept {
        if let Output::Database(session) = &mut output {
            session.execute(load.rollback()).await?;
            if request.create_structure {
                warnings.push(message("warnings.undone_structure", &[]));
            }
        }
    } else {
        if let Some(structure) = &structure {
            if !structure.late_checks.is_empty() && matches!(output, Output::Script(_)) {
                warnings.push(message("warnings.checks_in_script", &[]));
            }
            let broken = match structure.add_late_checks(&mut output).await {
                Ok(broken) => broken,
                Err(error) => {
                    if let Output::Database(session) = &mut output {
                        let _ = session.execute(load.rollback()).await;
                        return Err(failure_from("errors.rolled_back_structure", &[], &error));
                    }
                    return Err(error);
                }
            };
            for (sql, count) in broken {
                let name = super::write::headline(sql);
                let words = message(
                    "warnings.check_broken",
                    &[("object_name", &name), ("count", &count.to_string())],
                );
                let point = AcceptedPoint::new(&request.key, name, "NOT CHECKED".into(), sql);
                unseen.ask(&request.plan, point, words);
            }
        }
        let modes = structure
            .as_ref()
            .map(|structure| structure.modes.clone())
            .unwrap_or_default();
        let mut triggers = structure
            .as_ref()
            .map(|structure| structure.triggers.as_slice());
        if load.begun {
            // Still inside a guarded transaction, so a script that was stopped
            // does not add them to the wrong database.
            let triggers = triggers.take().unwrap_or_default();
            if load.engine == CopyEngine::Sqlite && !triggers.is_empty() {
                // SQLite reads `END` as `COMMIT`, which a client that splits
                // trigger bodies sends on its own. The rows are checked before.
                for sql in load.last_check(&tables) {
                    output.run(&sql).await?;
                }
                for sql in [load.commit(), "BEGIN"] {
                    output.run(sql).await?;
                }
            }
            warnings.extend(create_all(&mut output, triggers, &modes).await?);
        }
        if matches!(output, Output::Script(_)) {
            for sql in load.last_check(&tables) {
                output.run(&sql).await?;
            }
        }
        output.commit(load.commit()).await.map_err(|error| {
            if crate::own_tds::is_not_saved(&error) {
                error
            } else {
                failure_from("errors.commit_unknown", &[], &error)
            }
        })?;
        output.guard(false);
        if let Some(sql) = load.after_commit() {
            let reset = output.run(sql).await;
            // The rows are in by now, and a session setting ends with it.
            if matches!(output, Output::Script(_)) {
                reset?;
            }
        }
        warnings.extend(create_all(&mut output, triggers.unwrap_or_default(), &modes).await?);
    }
    if kept && let Some(structure) = &structure {
        if matches!(output, Output::Script(_)) {
            warnings.push(message("warnings.structure_names_only", &[]));
        }
        match structure_gaps(schema, &planned, source, &mut output, structure).await {
            Ok(found) => {
                for part in found {
                    let words = message(
                        "warnings.structure_missing",
                        &[("object_name", &part.label())],
                    );
                    let name = format!("{} {}", part.kind, part.name);
                    let object = part.table.to_string();
                    let point = AcceptedPoint::new(&request.key, object, name, &part.definition);
                    unseen.ask(&request.plan, point, words);
                }
            }
            // Nobody can agree to what is not known.
            Err(error) => {
                unseen.gap(with_detail(
                    "warnings.structure_uncompared",
                    &[],
                    display(&error),
                ));
            }
        }
        if let (CopyEngine::Postgres, Output::Database(session)) = (schema.engine, &mut output) {
            // The rows are in by now, and a session setting ends with it.
            let _ = session.execute("RESET search_path").await;
        }
    }
    let mut script = None;
    if kept && let Output::Script(mut file) = output {
        file.release()?;
        script = Some(file.finish()?);
    }
    Ok(CopyOutcome {
        rows: tables.iter().map(|table| table.rows).sum(),
        tables,
        warnings: selection.warnings.into_iter().chain(warnings).collect(),
        leaks,
        kept,
        script,
        elapsed: Duration::ZERO,
        fields: unseen.fields,
        definitions: unseen.acceptable.len() as u64,
        acceptable: unseen.acceptable,
        accepted: unseen.accepted,
        points: unseen.points,
        unreviewed: unseen.unreviewed,
        gaps: unseen.gaps,
    })
}

/// Compares what the copied tables are made of. A script has no catalog to
/// read, so there only the names are looked for.
async fn structure_gaps(
    schema: &DatabaseSchema,
    planned: &[TableId],
    source: &mut Session,
    output: &mut Output,
    structure: &Structure,
) -> StudioResult<Vec<Part>> {
    let wanted = read_parts(source, planned).await?;
    let found: Vec<Part> = match output {
        Output::Database(session) => {
            let copy = read_parts(session, planned).await?;
            missing(&wanted, &copy).into_iter().cloned().collect()
        }
        Output::Script(_) => {
            let written: Vec<&String> = structure.statements().collect();
            unwritten(schema.engine, &wanted, &written)
                .into_iter()
                .cloned()
                .collect()
        }
    };
    Ok(found
        .into_iter()
        .filter(|part| !structure.reports(&part.kind, &part.table, &part.name))
        .collect())
}

async fn read_structure(
    services: &Services,
    source: &ConnectionProfile,
    session: &mut Session,
    cancel: &CopyCancel,
    warnings: &mut Vec<DisplayMessage>,
) -> StudioResult<Structure> {
    let engine = session.engine();
    let folder = tempfile::tempdir()
        .map_err(|error| failure("errors.structure_failed", &[("detail", &error.to_string())]))?;
    let path = folder.path().join("structure.sql");
    let options = DumpOptions {
        content: DumpContent::StructureOnly,
        layout: DumpLayout::SingleFile,
        ..DumpOptions::default()
    };
    // The open connection knows which database it is in; the profile may not
    // name one. Without the name, code that reaches the source is not seen.
    let name = session.database().await?;
    let database = match engine {
        CopyEngine::Sqlite => source.database.clone().unwrap_or_default(),
        _ => name,
    };
    let source = &ConnectionProfile {
        database: Some(database.clone()),
        ..source.clone()
    };
    let report = crate::dump::run_database_dump(
        services,
        source,
        &database,
        &path,
        &options,
        cancel.0.clone(),
        &mut |_| {},
    )
    .await
    .map_err(|error| own(error, "errors.structure_unread"))?;
    cancel.check()?;
    // Asked for without rows, so nothing can be in here. If ever something
    // is, the structure is not the whole one.
    if !report.incomplete.is_empty() {
        return Err(failure("errors.structure_unread", &[]));
    }
    let unread_reasons: Vec<String> = report
        .warnings
        .iter()
        .filter_map(|warning| argument(warning, "detail"))
        .collect();
    // Load order is worked out here, so circular keys are no reason to warn.
    warnings.extend(
        report
            .warnings
            .into_iter()
            .filter(|warning| {
                warning
                    .key()
                    .is_none_or(|key| !key.contains("circular") && !key.contains("cycl"))
            })
            .map(unread),
    );
    let mut text = String::new();
    for file in &report.files {
        text.push_str(&std::fs::read_to_string(file).map_err(|error| {
            failure("errors.structure_failed", &[("detail", &error.to_string())])
        })?);
        text.push('\n');
    }
    for reason in unread_reasons {
        // As the export writes it: on one line.
        let reason = crate::script_set::comment_safe(&reason);
        text = text.replace(&format!("-- SKIPPED: {reason}\n"), "");
    }
    let boundary = Boundary::new(engine, &database, other_databases(session).await?);
    let mut code = Vec::new();
    if engine == CopyEngine::MySql {
        text = super::write::without_mysql_code(&text);
        code = mysql_code(session, warnings).await?;
    }
    let mut structure = Structure::from_dump(&boundary, engine, &text);
    structure.add_mysql_code(&boundary, code);
    // What the dump leaves out.
    match engine {
        CopyEngine::SqlServer => {
            let mut first = Vec::new();
            for sql in [TDS_SCHEMAS, TDS_TYPES, TDS_SEQUENCES] {
                first.extend(statements(session, sql).await?);
            }
            structure.spell_types(&session.query(TDS_TYPE_NAMES).await?);
            structure.keep_persisted(&session.query(TDS_PERSISTED).await?);
            structure.objects.splice(0..0, first);
        }
        CopyEngine::Sqlite if structure.triggers.is_empty() => {
            structure.add_triggers(&boundary, statements(session, SQLITE_TRIGGERS).await?);
        }
        CopyEngine::Postgres if structure.triggers.is_empty() => {
            structure.add_triggers(&boundary, statements(session, PG_TRIGGERS).await?);
        }
        _ => {}
    }
    if let Some(sql) = missing_constraints(engine) {
        structure.add_constraints(&boundary, &session.query(&sql).await?);
    }
    structure.arrange();
    warnings.extend(
        structure
            .left_out
            .iter()
            .map(|(sql, reason)| reason.message(&super::write::headline(sql))),
    );
    Ok(structure)
}

/// Sets a session's search path to the one `source` has.
async fn search_path(source: &mut Session) -> StudioResult<String> {
    let path = statements(source, "SELECT current_setting('search_path')").await?;
    let path = CellValue::String(path.into_iter().next().unwrap_or_default());
    Ok(format!(
        "DO $sqlly$ BEGIN PERFORM pg_catalog.set_config('search_path', {}, false); END $sqlly$",
        CopyEngine::Postgres.literal(&path)
    ))
}

/// The server's own text of every routine and trigger.
async fn mysql_code(
    session: &mut Session,
    warnings: &mut Vec<DisplayMessage>,
) -> StudioResult<Vec<MySqlCode>> {
    let mut code = Vec::new();
    for row in session.query(MYSQL_CODE).await? {
        let (kind, name) = (
            super::schema::text(row.first()),
            super::schema::text(row.get(1)),
        );
        let quoted = CopyEngine::MySql.quote(&name);
        let found = session
            .query(&format!("SHOW CREATE {kind} {quoted}"))
            .await?;
        // Empty for an account that may not see it.
        let sql = super::schema::text(found.first().and_then(|row| row.get(2)));
        if !sql.is_empty() {
            let mode = kept_mode(&super::schema::text(
                found.first().and_then(|row| row.get(1)),
            ));
            code.push(MySqlCode { mode, sql });
            continue;
        }
        let hidden = message(
            "warnings.definition_unread",
            &[("object_name", &format!("{kind} {name}"))],
        );
        if !warnings
            .iter()
            .any(|warning| argument(warning, "object_name").is_some_and(|n| n.contains(&name)))
        {
            warnings.push(hidden);
        }
    }
    Ok(code)
}

/// Triggers of one table in the order they fire.
const MYSQL_CODE: &str = "SELECT kind, name FROM (SELECT 1 AS step, ROUTINE_TYPE AS kind, ROUTINE_NAME AS name, '' AS t, '' AS timing, '' AS event, 0 AS place \
     FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = DATABASE() AND ROUTINE_TYPE IN ('PROCEDURE', 'FUNCTION') \
     UNION ALL SELECT 2, 'TRIGGER', TRIGGER_NAME, EVENT_OBJECT_TABLE, ACTION_TIMING, EVENT_MANIPULATION, ACTION_ORDER \
     FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = DATABASE()) code ORDER BY step, t, timing, event, place, name";

/// Databases and linked servers that code in the source could reach.
async fn other_databases(session: &mut Session) -> StudioResult<Vec<String>> {
    match session.engine() {
        CopyEngine::SqlServer => {
            statements(
                session,
                "SELECT name FROM sys.databases WHERE database_id > 4 AND database_id <> DB_ID() UNION SELECT name FROM sys.servers WHERE is_linked = 1",
            )
            .await
        }
        CopyEngine::MySql => {
            statements(
                session,
                "SELECT SCHEMA_NAME FROM information_schema.SCHEMATA WHERE SCHEMA_NAME <> DATABASE() AND SCHEMA_NAME NOT IN ('information_schema', 'performance_schema', 'sys')",
            )
            .await
        }
        CopyEngine::Postgres | CopyEngine::Sqlite => Ok(Vec::new()),
    }
}

async fn statements(session: &mut Session, sql: &str) -> StudioResult<Vec<String>> {
    let rows = session.query(sql).await?;
    Ok(rows
        .iter()
        .map(|row| super::schema::text(row.first()))
        .collect())
}

const SQLITE_TRIGGERS: &str =
    "SELECT sql FROM sqlite_master WHERE type = 'trigger' AND sql IS NOT NULL ORDER BY rowid";

const TDS_TYPE_NAMES: &str = "SELECT name, QUOTENAME(SCHEMA_NAME(schema_id)) + '.' + QUOTENAME(name) FROM sys.types \
     WHERE is_user_defined = 1 AND is_table_type = 0 AND is_assembly_type = 0 ORDER BY name";

const TDS_PERSISTED: &str = "SELECT s.name, t.name, c.name, CASE WHEN c.is_nullable = 0 THEN 1 ELSE 0 END \
     FROM sys.computed_columns c JOIN sys.tables t ON t.object_id = c.object_id \
     JOIN sys.schemas s ON s.schema_id = t.schema_id WHERE c.is_persisted = 1";

const TDS_SCHEMAS: &str = "SELECT 'IF SCHEMA_ID(N''' + REPLACE(name, '''', '''''') + ''') IS NULL \
     EXEC(N''CREATE SCHEMA ' + REPLACE(QUOTENAME(name), '''', '''''') + ''')' \
     FROM sys.schemas WHERE schema_id BETWEEN 5 AND 16383 ORDER BY name";

const TDS_TYPES: &str = "SELECT 'CREATE TYPE ' + QUOTENAME(SCHEMA_NAME(t.schema_id)) + '.' + QUOTENAME(t.name) + ' FROM ' + b.name \
     + CASE WHEN b.name IN ('varchar', 'char', 'varbinary', 'binary') THEN '(' + CASE WHEN t.max_length = -1 THEN 'max' ELSE CAST(t.max_length AS varchar(10)) END + ')' \
            WHEN b.name IN ('nvarchar', 'nchar') THEN '(' + CASE WHEN t.max_length = -1 THEN 'max' ELSE CAST(t.max_length / 2 AS varchar(10)) END + ')' \
            WHEN b.name IN ('decimal', 'numeric') THEN '(' + CAST(t.precision AS varchar(10)) + ',' + CAST(t.scale AS varchar(10)) + ')' \
            WHEN b.name IN ('datetime2', 'time', 'datetimeoffset') THEN '(' + CAST(t.scale AS varchar(10)) + ')' \
            ELSE '' END \
     + CASE WHEN t.is_nullable = 1 THEN ' NULL' ELSE ' NOT NULL' END \
     FROM sys.types t JOIN sys.types b ON b.user_type_id = t.system_type_id \
     WHERE t.is_user_defined = 1 AND t.is_table_type = 0 AND t.is_assembly_type = 0 ORDER BY t.name";

/// Each goes on after the last value the source handed out.
const TDS_SEQUENCES: &str = "SELECT 'CREATE SEQUENCE ' + QUOTENAME(SCHEMA_NAME(schema_id)) + '.' + QUOTENAME(name) + ' AS ' + TYPE_NAME(system_type_id) \
     + ' START WITH ' + CAST(CAST(current_value AS decimal(38, 0)) + CAST(increment AS decimal(38, 0)) AS varchar(50)) \
     + ' INCREMENT BY ' + CAST(CAST(increment AS decimal(38, 0)) AS varchar(50)) \
     FROM sys.sequences ORDER BY name";

const PG_TRIGGERS: &str = "SELECT s.sql FROM pg_catalog.pg_trigger t \
     JOIN pg_catalog.pg_class c ON c.oid = t.tgrelid \
     JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
     CROSS JOIN LATERAL (VALUES (1, pg_get_triggerdef(t.oid)), \
         (2, CASE WHEN t.tgenabled = 'D' THEN format('ALTER TABLE %I.%I DISABLE TRIGGER %I', n.nspname, c.relname, t.tgname) END)) s (step, sql) \
     WHERE NOT t.tgisinternal AND t.tgparentid = 0 AND s.sql IS NOT NULL \
     AND n.nspname !~ '^pg_' AND n.nspname <> 'information_schema' \
     ORDER BY n.nspname, c.relname, t.tgname, s.step";

#[allow(clippy::too_many_arguments)]
async fn write_rows(
    request: &CopyRequest,
    schema: &DatabaseSchema,
    source: &mut Session,
    selection: &Selection,
    load: &Load<'_>,
    output: &mut Output,
    watch: &mut LeakWatch,
    unseen: &mut Unseen,
    cancel: &CopyCancel,
    events: &UnboundedSender<CopyEvent>,
) -> StudioResult<(Vec<TableCount>, Vec<DisplayMessage>)> {
    let engine = schema.engine;
    let mut warnings = Vec::new();
    // Rows written, which without a snapshot can be fewer than were selected.
    let mut written = Vec::new();
    for (at, step) in load.opening().iter().enumerate() {
        step.run(output).await?;
        if at == 0 {
            output.guard(true);
        }
    }
    if request.replace_rows {
        for step in load
            .delete_rows()
            .map_err(|tables| delete_circle(&tables))?
        {
            step.run(output).await?;
        }
    }
    let to_script = matches!(output, Output::Script(_));
    let condition = output.row_condition();
    // Kept for the leak check: a script cannot be read back.
    let mut masked_columns: BTreeMap<TableId, Vec<Hidden>> = BTreeMap::new();
    let mut script_rows: Vec<(TableId, usize, CellValue)> = Vec::new();
    for shaped in &load.tables {
        let table = &schema.tables[&shaped.id];
        let rows = &selection.tables[&table.id];
        let mut work = Work::new(schema, &request.plan, table, Some(watch))?;
        work.compare_like(shaped);
        masked_columns.insert(
            table.id.clone(),
            work.columns
                .iter()
                .map(|c| Hidden {
                    masked: c.masker.is_some(),
                    free: c.masker.is_none() || c.mask == MaskKind::Redact,
                })
                .collect(),
        );
        let columns: Vec<&Column> = table.copied_columns().collect();
        // After the copied columns come the computed ones of a foreign key:
        // without them its value cannot be compared.
        let mut read: Vec<&str> = columns.iter().map(|column| column.name.as_str()).collect();
        if table.key.is_empty() {
            read = rows.columns().iter().map(String::as_str).collect();
        } else {
            for cut in selection.cut.get(&table.id).into_iter().flatten() {
                for name in &cut.relationship.child_columns {
                    if !read.contains(&name.as_str()) {
                        read.push(name);
                    }
                }
            }
        }
        let place = |names: &[String]| -> StudioResult<Vec<usize>> {
            names
                .iter()
                .map(|name| {
                    read.iter().position(|other| other == name).ok_or_else(|| {
                        failure(
                            "problems.unknown_column",
                            &[("table_name", &table.id.to_string()), ("column_name", name)],
                        )
                    })
                })
                .collect()
        };
        let cuts: Vec<(&Cut, Vec<usize>, Vec<usize>)> = selection
            .cut
            .get(&table.id)
            .into_iter()
            .flatten()
            .map(|cut| {
                Ok((
                    cut,
                    place(&cut.relationship.child_columns)?,
                    place(&cut.columns)?,
                ))
            })
            .collect::<StudioResult<_>>()?;
        // The target's own column says whether a value may be given.
        let shaped_columns: Vec<&Column> = columns
            .iter()
            .filter_map(|column| shaped.column(&column.name))
            .collect();
        let total = rows.len() as u64;
        let mut done = 0u64;
        if let Some(step) = load.before_table(shaped).filter(|_| total > 0) {
            step.run(output).await?;
        }
        let list: Vec<String> = read
            .iter()
            .filter_map(|name| table.column(name))
            .map(|column| engine.read_expression(column))
            .collect();
        let keys: Vec<Vec<&CellValue>> = if table.key.is_empty() {
            Vec::new()
        } else {
            rows.keys().collect()
        };
        let whole: Vec<&[CellValue]> = if table.key.is_empty() {
            rows.whole_rows().collect()
        } else {
            Vec::new()
        };
        let size = batch_size(table.key.len().max(1));
        let batches = keys.len().max(whole.len()).div_ceil(size);
        for batch in 0..batches {
            cancel.check()?;
            let range = batch * size..((batch + 1) * size).min(keys.len().max(whole.len()));
            let found = if table.key.is_empty() {
                whole[range].iter().map(|row| row.to_vec()).collect()
            } else {
                let sql = format!(
                    "SELECT {} FROM {} WHERE {}",
                    list.join(", "),
                    engine.table(&table.id),
                    matches_any(engine, table, &table.key, &keys[range])
                );
                source
                    .query(&sql)
                    .await
                    .map_err(|error| table_failure(&table.id, None, &error))?
            };
            let mut masked = Vec::with_capacity(found.len());
            for row in found {
                masked.push(work.mask(&request.key, row, &cuts, Some(watch))?);
            }
            for sql in inserts(engine, &table.id, &shaped_columns, &masked, condition) {
                output.run(&sql).await.map_err(|error| {
                    failure_from(
                        "errors.write_failed",
                        &[("table_name", &table.id.to_string())],
                        &error,
                    )
                })?;
            }
            done += masked.len() as u64;
            if to_script {
                for row in masked {
                    for (at, value) in row.into_iter().enumerate() {
                        if is_searched(columns[at], &value) {
                            script_rows.push((table.id.clone(), at, value));
                        }
                    }
                }
            }
            let _ = events.send(CopyEvent::Writing {
                table: table.id.to_string(),
                done,
                total,
            });
        }
        if let Some(step) = load.after_table(shaped).filter(|_| total > 0) {
            step.run(output).await?;
        }
        for cut in selection.cut.get(&table.id).into_iter().flatten() {
            let missing = rows
                .references(&cut.relationship.child_columns)
                .filter(|values| cut.is_missing(values))
                .count();
            if missing > 0 {
                warnings.push(message(
                    "warnings.orphans_nulled",
                    &[
                        ("relationship_name", &cut.relationship.key()),
                        ("count", &missing.to_string()),
                    ],
                ));
            }
        }
        warnings.extend(work.warnings());
        work.unseen(&request.plan, unseen);
        let gone = total.saturating_sub(done);
        if gone > 0 {
            unseen.gap(message(
                "warnings.rows_gone",
                &[
                    ("table_name", &table.id.to_string()),
                    ("count", &gone.to_string()),
                ],
            ));
        }
        written.push(TableCount {
            table: table.id.to_string(),
            rows: done,
        });
    }
    for step in load.closing() {
        step.run(output).await?;
    }
    if let Output::Database(session) = output {
        for (name, sql) in load.orphan_counts() {
            let count = session.count(&sql).await.map_err(|error| {
                failure_from(
                    "errors.reference_check_failed",
                    &[("relationship_name", &name)],
                    &error,
                )
            })?;
            if count > 0 {
                return Err(failure(
                    "errors.orphans_after",
                    &[("relationship_name", &name), ("count", &count.to_string())],
                ));
            }
        }
        for table in &load.tables {
            let _ = events.send(CopyEvent::Checking {
                table: table.id.to_string(),
            });
            let source_table = &schema.tables[&table.id];
            read_back(
                session,
                source_table,
                &masked_columns[&table.id],
                watch,
                cancel,
            )
            .await?;
        }
    } else {
        for (id, at, value) in script_rows {
            let column = schema.tables[&id].copied_columns().nth(at);
            if let Some(column) = column {
                check_cell(watch, &id, column, masked_columns[&id][at], &value);
            }
        }
    }
    Ok((written, warnings))
}

/// What the plan does to a column, for the leak check.
#[derive(Clone, Copy)]
struct Hidden {
    masked: bool,
    /// Text that people wrote is still in it.
    free: bool,
}

fn is_searched(column: &Column, value: &CellValue) -> bool {
    !matches!(
        column.class,
        TypeClass::Date | TypeClass::DateTime | TypeClass::Time
    ) && matches!(
        value,
        CellValue::String(_) | CellValue::I64(_) | CellValue::F64(_)
    )
}

fn check_cell(
    watch: &mut LeakWatch,
    table: &TableId,
    column: &Column,
    hidden: Hidden,
    value: &CellValue,
) {
    let Hidden { masked, free } = hidden;
    if !is_numeric(column) {
        watch.check(table, &column.name, masked, free, value);
    } else if long_number(value)
        && let Some(digits) = whole_digits(value)
    {
        let digits = CellValue::String(digits);
        watch.check(table, &column.name, masked, false, &digits);
    }
}

/// Reads the copy as the target now holds it, page by page.
async fn read_back(
    session: &mut Session,
    table: &Table,
    masked: &[Hidden],
    watch: &mut LeakWatch,
    cancel: &CopyCancel,
) -> StudioResult<()> {
    const PAGE: u64 = 5_000;
    let engine = session.engine();
    let columns: Vec<(usize, &Column)> = table
        .copied_columns()
        .enumerate()
        .filter(|(_, column)| {
            matches!(
                column.class,
                TypeClass::Text
                    | TypeClass::Json
                    | TypeClass::Xml
                    | TypeClass::Uuid
                    | TypeClass::Integer
                    | TypeClass::Decimal
                    | TypeClass::Float
                    | TypeClass::Other
            )
        })
        .collect();
    if columns.is_empty() {
        return Ok(());
    }
    let list: Vec<String> = columns
        .iter()
        .map(|(_, column)| engine.read_expression(column))
        .collect();
    let order = if table.key.is_empty() {
        match engine {
            CopyEngine::SqlServer => " ORDER BY (SELECT NULL)".to_string(),
            _ => String::new(),
        }
    } else {
        let keys: Vec<String> = table.key.iter().map(|name| engine.quote(name)).collect();
        format!(" ORDER BY {}", keys.join(", "))
    };
    let mut offset = 0u64;
    loop {
        cancel.check()?;
        let page = match engine {
            CopyEngine::SqlServer => {
                format!(" OFFSET {offset} ROWS FETCH NEXT {PAGE} ROWS ONLY")
            }
            _ => format!(" LIMIT {PAGE} OFFSET {offset}"),
        };
        let rows = session
            .query(&format!(
                "SELECT {} FROM {}{order}{page}",
                list.join(", "),
                engine.table(&table.id)
            ))
            .await
            .map_err(|error| {
                failure_from(
                    "errors.read_back_failed",
                    &[("table_name", &table.id.to_string())],
                    &error,
                )
            })?;
        let count = rows.len() as u64;
        for row in rows {
            for ((at, column), value) in columns.iter().zip(&row) {
                check_cell(watch, &table.id, column, masked[*at], value);
            }
        }
        if count < PAGE {
            return Ok(());
        }
        offset += PAGE;
    }
}

#[cfg(test)]
mod tests {
    use super::super::schema::{Relationship, Unknowns};
    use super::*;

    /// `child` refers to `parent`.
    fn two_tables() -> (DatabaseSchema, TableId, TableId) {
        let [parent, child] = ["parent", "child"].map(|name| TableId::new("dbo", name));
        let table = |id: &TableId| {
            let table = Table {
                id: id.clone(),
                ..Table::default()
            };
            (id.clone(), table)
        };
        let schema = DatabaseSchema {
            engine: CopyEngine::SqlServer,
            tables: [table(&parent), table(&child)].into(),
            relationships: vec![Relationship {
                name: "fk".into(),
                child: child.clone(),
                child_columns: vec!["parent".into()],
                parent: parent.clone(),
                parent_columns: vec!["id".into()],
                enforced: true,
                condition: None,
                deferrable: false,
                deferred: false,
                enabled: true,
                trusted: true,
                restrict: false,
            }],
            functions: Default::default(),
            unknowns: Unknowns::default(),
            login: r#"["dbo","sa"]"#.into(),
        };
        (schema, parent, child)
    }

    #[test]
    fn one_address_behind_two_tunnels_is_not_one_server() {
        use sqlly_core::{ProxyHop, SecretProvider, SecretRef};
        let source = ConnectionProfile::sql_login(
            "a",
            "localhost",
            "me",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: "pw".into(),
            },
        );
        let mut target = source.clone();
        assert!(same_address(&source, &target));
        target.transport.proxy = Some(ProxyHop {
            kind: Default::default(),
            host: "bastion.example.com".into(),
            port: 1080,
            username: None,
            password: None,
        });
        assert!(!same_address(&source, &target));
        assert!(same_address(&target, &target.clone()));
    }

    #[test]
    fn hidden_rows_are_accepted_for_one_login_only() {
        let (mut schema, parent, _) = two_tables();
        schema.unknowns.hiding = true;
        schema.tables.get_mut(&parent).expect("parent").row_policy =
            Some("own (tenant = 1)".into());
        let profile =
            ConnectionProfile::sql_login("x", "x", "x", sqlly_core::SecretRef::empty_in_memory());
        let mut request = CopyRequest {
            source: profile.clone(),
            plan: CopyPlan::new(CopyEngine::SqlServer),
            key: MaskKey::new("a secret for this test").expect("key"),
            target: CopyTarget::Database {
                profile: Box::new(profile),
                production: false,
            },
            create_structure: false,
            replace_rows: false,
            undo_on_leak: true,
        };
        let planned = [parent];
        for target in [false, true] {
            let ask = |request: &CopyRequest, schema: &DatabaseSchema| {
                let mut unseen = Unseen::default();
                unseen.ask_about_hidden_rows(request, schema, &planned, target);
                unseen
            };
            request.plan.accepted.clear();
            let first = ask(&request, &schema);
            assert_eq!(first.points.len(), 2);
            for point in &first.acceptable {
                let text = point.plan_text();
                assert!(!text.contains("dbo\"") && !text.contains("sa\""), "{text}");
            }
            request.plan.accepted = first.acceptable;
            let again = ask(&request, &schema);
            assert_eq!((again.points.len(), again.accepted.len()), (0, 2));
            // One database user can belong to several logins, and the reverse.
            for login in [r#"["reader","sa"]"#, r#"["dbo","reader"]"#] {
                let mut other = schema.clone();
                other.login = login.into();
                let other = ask(&request, &other);
                assert_eq!((other.points.len(), other.accepted.len()), (2, 0));
            }
        }
    }

    #[test]
    fn an_unread_part_without_a_name_is_a_point_nobody_can_accept() {
        let warning = |key: &'static str, name: Option<&str>| {
            let warning = DisplayMessage::new(key, "words").with_arg("detail", "why");
            unread(match name {
                Some(name) => warning.with_arg("object_name", name),
                None => warning,
            })
        };
        let mut warnings = vec![
            warning("services.dump.warnings.sequences", None),
            warning("services.dump.warnings.object", Some("dbo.v")),
        ];
        let mut unseen = Unseen::default();
        unseen.take_unknown(&mut warnings);
        assert_eq!(unseen.gaps, 1);
        assert_eq!(
            unseen.points[0].key(),
            Some("services.masked_copy.warnings.structure_incomplete")
        );
        assert!(unseen.acceptable.is_empty());
        // This one has a name, and whoever uses it gets an error.
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].fallback().contains("dbo.v"));
    }
}
