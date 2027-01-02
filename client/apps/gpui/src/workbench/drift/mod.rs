//! Drift Guard: save a schema baseline, compare a database with it, open the
//! script that settles the difference, and check migrations before they run.

mod view;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{AnyView, App, Context, Entity, PathPromptOptions, Subscription, Window};
use gpui_component::IndexPath;
use gpui_component::input::InputState;
use gpui_component::select::{SearchableVec, SelectEvent, SelectState};
use sqlly_core::{CellValue, ConnectionProfile, DisplayMessage, ResultColumn};
use sqlly_datatable::SqllyDataTable;
use sqlly_lang::sqlmodel::DatabaseType;
use sqlly_services::QueryExecutor;
use sqlly_services::drift::baseline::{self, Baseline};
use sqlly_services::drift::check::engine::Version;
use sqlly_services::drift::check::folders;
use sqlly_services::drift::check::{self as preflight, Options, Report, Severity};
use sqlly_services::drift::collect::{self, CollectError, Scope};
use sqlly_services::drift::compare::{Comparison, Drift, DriftKind, compare};
use sqlly_services::drift::reason;
use sqlly_services::drift::reconcile::{Basis, Direction, script};
use sqlly_services::tool_read::{ReadError, ToolTable};
use tokio_util::sync::CancellationToken;

use super::WorkbenchContext;
use super::kit::{self, CancelOnDrop, Load};
use crate::localization::{format, message, text};
use crate::schema_compare_risk::RiskLabel as _;

type Choice = SelectState<SearchableVec<String>>;

#[derive(Clone, Copy, PartialEq)]
enum Part {
    Drift,
    Preflight,
}

struct DriftGuard {
    ctx: WorkbenchContext,
    part: Part,

    connections: Vec<ConnectionProfile>,
    connection_select: Entity<Choice>,
    profile: Option<ConnectionProfile>,
    baseline: Option<PathBuf>,
    comparison: Load<Comparison>,
    drift_grid: Option<Entity<SqllyDataTable>>,
    include_drops: bool,
    /// The schema and the file are read again for a script.
    script_read: Load<()>,
    /// That read found something else than was on screen.
    changed_since: bool,
    /// What a baseline is saved with. Empty keeps what the replaced one has.
    schemas_input: Entity<InputState>,
    ignore_input: Entity<InputState>,
    /// What the last save did.
    saved: Load<Saved>,
    drift_work: Option<CancelOnDrop>,

    engines: Vec<DatabaseType>,
    engine_select: Entity<Choice>,
    engine: DatabaseType,
    version_input: Entity<InputState>,
    migrations: Option<PathBuf>,
    report: Load<Checked>,
    report_grid: Option<Entity<SqllyDataTable>>,
    /// The page behind each row of the grid.
    pages: Vec<&'static str>,
    preflight_work: Option<CancelOnDrop>,

    _subscriptions: Vec<Subscription>,
}

struct Saved {
    path: PathBuf,
    objects: usize,
    /// Why the file may lack objects: the kind, empty for all, and the reason.
    lacks: Vec<(String, DisplayMessage)>,
}

/// A migration check, and what it did not use.
struct Checked {
    report: Report,
    /// The engine of the chosen baseline, when it was left out because the
    /// migrations are for another one.
    left_out: Option<DatabaseType>,
    /// The version is the one the baseline names.
    version_from_baseline: bool,
}

pub fn build(ctx: WorkbenchContext, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| DriftGuard::new(ctx, window, cx)).into()
}

/// Names that two connections share get their server too.
fn labels(connections: &[ConnectionProfile]) -> Vec<String> {
    connections
        .iter()
        .enumerate()
        .map(|(at, profile)| {
            let twins = connections.iter().filter(|p| p.name == profile.name);
            if twins.count() == 1 {
                profile.name.clone()
            } else {
                format!("{} ({}, {})", profile.name, profile.server, at + 1)
            }
        })
        .collect()
}

fn failed(error: impl std::fmt::Display) -> ReadError {
    ReadError::Failed(error.to_string())
}

fn read_baseline(path: &Path) -> Result<Baseline, ReadError> {
    let size = std::fs::metadata(path).map_err(failed)?.len();
    if size > baseline::MAX_BYTES {
        return Err(failed(std::io::Error::from(
            std::io::ErrorKind::FileTooLarge,
        )));
    }
    let text = std::fs::read_to_string(path).map_err(failed)?;
    Baseline::parse(&text).map_err(failed)
}

/// What a baseline that is replaced was told to look at and to ignore. One
/// that cannot be read is an error: its choices would be lost in silence.
fn scope_of(path: &Path) -> Result<Scope, ReadError> {
    if !path.exists() {
        return Ok(Scope::default());
    }
    let old = read_baseline(path)?;
    Ok(Scope {
        // An older file can have a filter that never chose anything.
        schemas: if collect::has_schemas(old.engine) {
            old.schemas
        } else {
            Vec::new()
        },
        ignore: old.ignore,
    })
}

/// What was typed wins over what the replaced baseline has. Empty fields leave
/// the old choices.
fn chosen_scope(path: &Path, typed: Scope) -> Result<Scope, ReadError> {
    if !typed.schemas.is_empty() && !typed.ignore.is_empty() {
        return Ok(typed);
    }
    let old = scope_of(path)?;
    let or = |typed: Vec<String>, old| if typed.is_empty() { old } else { typed };
    Ok(Scope {
        schemas: or(typed.schemas, old.schemas),
        ignore: or(typed.ignore, old.ignore),
    })
}

/// The names of a field that takes several, divided by commas.
fn listed(field: &str) -> Vec<String> {
    field
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect()
}

/// Written beside the file and moved over it, so a full disk leaves the old
/// one whole.
fn write_whole(path: &Path, text: &str) -> std::io::Result<()> {
    let mut name = path.as_os_str().to_owned();
    name.push(".partial");
    let partial = PathBuf::from(name);
    std::fs::write(&partial, text)
        .and_then(|()| std::fs::rename(&partial, path))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&partial);
        })
}

fn collect_error(error: CollectError) -> ReadError {
    match error {
        CollectError::Read(error) => error,
        CollectError::NoDatabase => failed(text("workbench.drift.no_database")),
        CollectError::EmptySchema(name) => {
            failed(format("workbench.drift.schema_empty", &[("schema", name)]))
        }
        CollectError::NoSchemas { engine, schemas } => failed(format(
            "workbench.drift.no_schemas",
            &[("engine", engine.to_string()), ("schema", schemas)],
        )),
        other => failed(other),
    }
}

async fn compare_now(
    executor: Arc<dyn QueryExecutor>,
    profile: &ConnectionProfile,
    path: &Path,
    cancel: &CancellationToken,
) -> Result<Comparison, ReadError> {
    let baseline = read_baseline(path)?;
    let scope = Scope {
        schemas: baseline.schemas.clone(),
        ignore: baseline.ignore.clone(),
    };
    let live = collect::collect(executor, profile, &scope, cancel)
        .await
        .map_err(collect_error)?;
    compare(&baseline, &live).map_err(failed)
}

/// The script for `fresh`; `None` when the person has not seen that yet,
/// because `shown` is something else.
fn script_for(
    shown: &Comparison,
    fresh: &Comparison,
    direction: Direction,
    include_drops: bool,
    basis: &Basis,
) -> Option<String> {
    fresh
        .is_same(shown)
        .then(|| script(fresh, direction, include_drops, basis).sql)
}

/// A word in a shell command. Double quotes work in every shell for a path
/// or a name without the few characters that end or expand them.
fn shell_word(word: &str) -> Option<String> {
    let unsafe_in_quotes =
        |c: char| matches!(c, '"' | '$' | '`' | '\\' | '!' | '%') || c.is_control();
    let windows_path = cfg!(windows) && !word.contains(['"', '%', '$', '`']);
    (windows_path || !word.contains(unsafe_in_quotes)).then(|| format!("\"{word}\""))
}

/// The words after `sqlly-cli` that a schedule runs for this pair.
fn schedule_words(baseline: &Path, profile: &ConnectionProfile) -> Vec<String> {
    let mut words = vec![
        "drift".to_string(),
        "check".to_string(),
        baseline.to_string_lossy().into_owned(),
        "--connection".to_string(),
        profile.id.0.to_string(),
    ];
    if let Some(database) = profile.database.as_deref().filter(|d| !d.is_empty()) {
        words.extend(["--database".to_string(), database.to_string()]);
    }
    words.extend(["--notify".to_string(), "desktop".to_string()]);
    words
}

/// The same as one line for a shell; `None` when a name in it has no spelling
/// every shell reads the same, or when options stand behind the database: they
/// can hold a key.
fn schedule_command(baseline: &Path, profile: &ConnectionProfile) -> Option<String> {
    if profile.database.as_deref().is_some_and(|d| d.contains('?')) {
        return None;
    }
    let words: Option<Vec<String>> = schedule_words(baseline, profile)
        .iter()
        .map(|word| shell_word(word))
        .collect();
    Some(format!("sqlly-cli {}", words?.join(" ")))
}

fn table(headers: [String; 5], rows: Vec<[String; 5]>) -> ToolTable {
    ToolTable {
        columns: headers
            .into_iter()
            .map(|name| ResultColumn {
                name,
                data_type: "text".into(),
                nullable: true,
            })
            .collect(),
        rows: rows
            .into_iter()
            .map(|row| row.into_iter().map(CellValue::String).collect())
            .collect(),
        truncated: false,
    }
}

fn drift_label(kind: DriftKind) -> String {
    match kind {
        DriftKind::Missing => text("workbench.drift.status_missing"),
        DriftKind::Extra => text("workbench.drift.status_extra"),
        DriftKind::Changed => text("workbench.drift.status_changed"),
        DriftKind::Unproven => text("workbench.drift.status_unproven"),
    }
}

fn severity_label(severity: Severity) -> String {
    match severity {
        Severity::Error => text("workbench.drift.severity_error"),
        Severity::Warning => text("workbench.drift.severity_warning"),
        Severity::Info => text("workbench.drift.severity_info"),
    }
}

/// What differs. SQLly's own reasons are translated; types and definitions
/// are the database's.
fn detail(drift: &Drift) -> String {
    if drift.reason.is_empty() {
        drift.detail()
    } else {
        message(&drift.reason)
    }
}

/// Reads files: not for the UI thread.
fn check_files(
    path: &Path,
    db: DatabaseType,
    version: Option<Version>,
    baseline: Option<&Path>,
) -> Result<Checked, ReadError> {
    let base = path.parent().unwrap_or(path);
    let (baseline, left_out) = match baseline.map(read_baseline).transpose()? {
        Some(other) if !preflight::baseline_fits(&other, db) => (None, Some(other.engine)),
        fitting => (fitting, None),
    };
    let typed = version.is_some();
    let version = version.or_else(|| {
        let saved = baseline.as_ref()?.server_version.as_deref()?;
        Version::parse(saved)
    });
    let version_from_baseline = !typed && version.is_some();
    let paths = [path.to_path_buf()];
    let loaded = folders::load(base, &paths, None, None).map_err(failed)?;
    let options = Options {
        db,
        version,
        baseline: baseline.as_ref(),
        include_down: false,
    };
    let mut report = preflight::check(&options, &loaded.migrations);
    report.unreadable = loaded.unreadable;
    Ok(Checked {
        report,
        left_out,
        version_from_baseline,
    })
}

fn drift_table(comparison: &Comparison) -> ToolTable {
    table(
        [
            text("workbench.drift.column_status"),
            text("workbench.drift.column_kind"),
            text("workbench.drift.column_object"),
            text("workbench.drift.column_risk"),
            text("workbench.drift.column_detail"),
        ],
        comparison
            .drifts
            .iter()
            .map(|drift| {
                let object = drift.object();
                [
                    drift_label(drift.kind),
                    object.kind.clone(),
                    object.full_name(),
                    drift.risk.label(),
                    detail(drift),
                ]
            })
            .collect(),
    )
}

/// The rows and, for each, the page that explains it. What was not checked
/// comes first: it is the part a person has to read.
fn report_table(report: &Report) -> (ToolTable, Vec<&'static str>) {
    let mut rows = Vec::new();
    let mut pages = Vec::new();
    for (file, why) in &report.unreadable {
        rows.push([
            text("workbench.drift.severity_unchecked"),
            file.clone(),
            String::new(),
            why.clone(),
            String::new(),
        ]);
        pages.push("");
    }
    for item in report.not_checked.iter().filter(|n| n.allowed.is_none()) {
        rows.push([
            text("workbench.drift.severity_unchecked"),
            format!("{}:{}", item.place.file, item.place.line),
            preflight::rules::NOT_CHECKED.into(),
            message(item.why.message()),
            String::new(),
        ]);
        pages.push("");
    }
    let mut findings: Vec<_> = report.open().collect();
    // Stable: findings of one severity keep the order of the files.
    findings.sort_by_key(|f| std::cmp::Reverse(f.severity));
    for finding in findings {
        rows.push([
            severity_label(finding.severity),
            format!("{}:{}", finding.place.file, finding.place.line),
            finding.rule.into(),
            message(&finding.message),
            message(&finding.advice),
        ]);
        pages.push(finding.doc);
    }
    let headers = [
        text("workbench.drift.column_severity"),
        text("workbench.drift.column_place"),
        text("workbench.drift.column_rule"),
        text("workbench.drift.column_message"),
        text("workbench.drift.column_advice"),
    ];
    (table(headers, rows), pages)
}

impl DriftGuard {
    fn new(ctx: WorkbenchContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut connections: Vec<ConnectionProfile> = ctx
            .connections()
            .into_iter()
            .filter(|p| collect::is_supported(p.database_type))
            .collect();
        connections.sort_by_key(|p| p.name.to_lowercase());
        let chosen = ctx
            .profile
            .as_ref()
            .and_then(|active| connections.iter().position(|p| p.id == active.id));
        // The active connection may point at another database than the saved
        // one; that is the one the person is looking at.
        let profile = chosen.and_then(|_| ctx.profile.clone());
        let connection_select = Self::choice(labels(&connections), chosen, window, cx);

        let engines: Vec<DatabaseType> = DatabaseType::ALL
            .into_iter()
            .filter(|db| preflight::is_supported(*db))
            .collect();
        let engine = ctx
            .profile
            .as_ref()
            .map(|p| p.database_type)
            .filter(|db| engines.contains(db))
            .unwrap_or(DatabaseType::Postgres);
        let engine_select = Self::choice(
            engines
                .iter()
                .map(|db| db.display_name().to_string())
                .collect(),
            engines.iter().position(|db| *db == engine),
            window,
            cx,
        );
        let schemas_input = cx.new(|cx| InputState::new(window, cx).placeholder("public, app"));
        let ignore_input = cx.new(|cx| InputState::new(window, cx).placeholder("public.tmp_*"));
        let version_input = cx.new(|cx| InputState::new(window, cx).placeholder("16, 8.0.36"));

        let subscriptions = vec![
            cx.subscribe_in(
                &connection_select,
                window,
                |this, _, event: &SelectEvent<SearchableVec<String>>, _window, cx| {
                    let SelectEvent::Confirm(Some(label)) = event else {
                        return;
                    };
                    let at = labels(&this.connections).iter().position(|l| l == label);
                    this.profile = at.and_then(|at| this.connections.get(at).cloned());
                    this.forget_comparison();
                    cx.notify();
                },
            ),
            cx.subscribe_in(
                &engine_select,
                window,
                |this, _, event: &SelectEvent<SearchableVec<String>>, _window, cx| {
                    let SelectEvent::Confirm(Some(label)) = event else {
                        return;
                    };
                    if let Some(db) = this.engines.iter().find(|db| db.display_name() == label) {
                        this.engine = *db;
                        this.forget_report();
                        cx.notify();
                    }
                },
            ),
        ];
        Self {
            ctx,
            part: Part::Drift,
            connections,
            connection_select,
            profile,
            baseline: None,
            comparison: Load::Idle,
            drift_grid: None,
            include_drops: false,
            script_read: Load::Idle,
            changed_since: false,
            schemas_input,
            ignore_input,
            saved: Load::Idle,
            drift_work: None,
            engines,
            engine_select,
            engine,
            version_input,
            migrations: None,
            report: Load::Idle,
            report_grid: None,
            pages: Vec::new(),
            preflight_work: None,
            _subscriptions: subscriptions,
        }
    }

    fn choice(
        items: Vec<String>,
        chosen: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<Choice> {
        cx.new(|cx| {
            SelectState::new(
                SearchableVec::new(items),
                chosen.map(|row| IndexPath::default().row(row)),
                window,
                cx,
            )
            .searchable(true)
        })
    }

    /// A result for another connection or file must not stay on screen.
    fn forget_comparison(&mut self) {
        self.drift_work = None;
        self.comparison = Load::Idle;
        self.drift_grid = None;
        self.script_read = Load::Idle;
        self.changed_since = false;
        self.saved = Load::Idle;
    }

    fn forget_report(&mut self) {
        self.preflight_work = None;
        self.report = Load::Idle;
        self.report_grid = None;
        self.pages.clear();
    }

    /// Ask for a file or folder and hand it to `done`.
    fn choose(
        &self,
        directories: bool,
        cx: &mut Context<Self>,
        done: impl FnOnce(&mut Self, PathBuf, &mut Context<Self>) + 'static,
    ) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: !directories,
            directories,
            multiple: false,
            prompt: None,
        });
        cx.spawn(async move |weak, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            weak.update(cx, |this, cx| {
                done(this, path, cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn save_baseline(&mut self, cx: &mut Context<Self>) {
        let Some(profile) = self.profile.clone() else {
            return;
        };
        let folder = crate::results::default_export_directory();
        let rx = cx.prompt_for_new_path(&folder, Some("schema-baseline.json"));
        cx.spawn(async move |weak, cx| {
            let Ok(Ok(Some(path))) = rx.await else {
                return;
            };
            weak.update(cx, |this, cx| {
                this.write_baseline(profile, path, cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn write_baseline(
        &mut self,
        profile: ConnectionProfile,
        path: PathBuf,
        cx: &mut Context<Self>,
    ) {
        self.forget_comparison();
        self.saved = Load::Loading;
        let typed = Scope {
            schemas: listed(&self.schemas_input.read(cx).value()),
            ignore: listed(&self.ignore_input.read(cx).value()),
        };
        let executor = self.ctx.services(&profile).queries.clone();
        self.drift_work = Some(kit::run_signed(
            &self.ctx,
            [profile],
            cx,
            move |[profile], cancel| async move {
                let scope = chosen_scope(&path, typed)?;
                let found = collect::collect(executor, &profile, &scope, &cancel)
                    .await
                    .map_err(collect_error)?;
                collect::refuse_empty_schemas(&found).map_err(collect_error)?;
                write_whole(&path, &found.to_text()).map_err(failed)?;
                let mut lacks: Vec<(String, DisplayMessage)> = found
                    .unseen
                    .iter()
                    .map(|u| (u.kind.clone(), reason::known(&u.reason)))
                    .collect();
                if !found.complete {
                    lacks.insert(0, (String::new(), reason::known(&found.incomplete_reason)));
                }
                Ok::<_, ReadError>(Saved {
                    path,
                    objects: found.objects.len(),
                    lacks,
                })
            },
            |this, result, _cx| {
                this.saved = match result {
                    Ok(saved) => {
                        this.baseline = Some(saved.path.clone());
                        Load::Ready(saved)
                    }
                    Err(error) => Load::Error(error),
                };
            },
        ));
    }

    fn compare(&mut self, cx: &mut Context<Self>) {
        let (Some(profile), Some(path)) = (self.profile.clone(), self.baseline.clone()) else {
            return;
        };
        self.forget_comparison();
        self.comparison = Load::Loading;
        let executor = self.ctx.services(&profile).queries.clone();
        self.drift_work = Some(kit::run_signed(
            &self.ctx,
            [profile],
            cx,
            move |[profile], cancel| async move {
                compare_now(executor, &profile, &path, &cancel).await
            },
            |this, result, cx| match result {
                Ok(comparison) => this.show(comparison, cx),
                Err(error) => this.comparison = Load::Error(error),
            },
        ));
    }

    fn show(&mut self, comparison: Comparison, cx: &mut Context<Self>) {
        self.drift_grid = if comparison.drifts.is_empty() {
            None
        } else {
            kit::grid(&drift_table(&comparison), cx)
        };
        self.comparison = Load::Ready(comparison);
    }

    /// The comparison on screen may be old, so the script is made from a new
    /// one, and only when that says the same.
    fn open_script(&mut self, direction: Direction, cx: &mut Context<Self>) {
        let (Some(profile), Some(path), Some(shown)) = (
            self.profile.clone(),
            self.baseline.clone(),
            self.comparison.ready().cloned(),
        ) else {
            return;
        };
        self.script_read = Load::Loading;
        self.changed_since = false;
        let include_drops = self.include_drops;
        let target = profile.clone();
        let executor = self.ctx.services(&profile).queries.clone();
        self.drift_work = Some(kit::run_signed(
            &self.ctx,
            [profile],
            cx,
            move |[profile], cancel| async move {
                let fresh = compare_now(executor, &profile, &path, &cancel).await?;
                Ok::<_, ReadError>((fresh, Basis::now(&path, &profile)))
            },
            move |this, result, cx| {
                let (fresh, basis) = match result {
                    Ok(read) => read,
                    Err(error) => {
                        this.script_read = Load::Error(error);
                        return;
                    }
                };
                this.script_read = Load::Idle;
                match script_for(&shown, &fresh, direction, include_drops, &basis) {
                    Some(sql) => {
                        let title = match direction {
                            Direction::Restore => text("workbench.drift.restore_tab"),
                            Direction::Adopt => text("workbench.drift.adopt_tab"),
                        };
                        this.ctx.open_query(&target, title, sql, cx);
                    }
                    None => {
                        this.changed_since = true;
                        this.show(fresh, cx);
                    }
                }
            },
        ));
    }

    fn check_migrations(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.migrations.clone() else {
            return;
        };
        self.forget_report();
        let typed = self.version_input.read(cx).value().trim().to_string();
        let version = Version::parse(&typed);
        if version.is_none() && !typed.is_empty() {
            self.report = Load::Error(ReadError::Failed(format(
                "workbench.drift.bad_version",
                &[("version", &typed)],
            )));
            return;
        }
        self.report = Load::Loading;
        let (db, baseline) = (self.engine, self.baseline.clone());
        self.preflight_work = Some(kit::run_task(
            cx,
            move |_: CancellationToken| async move {
                tokio::task::spawn_blocking(move || {
                    check_files(&path, db, version, baseline.as_deref())
                })
                .await
                .unwrap_or_else(|error| Err(failed(error)))
            },
            |this, result, cx| match result {
                Ok(checked) => {
                    let (table, pages) = report_table(&checked.report);
                    this.report_grid = if table.rows.is_empty() {
                        None
                    } else {
                        kit::grid(&table, cx)
                    };
                    this.pages = pages;
                    this.report = Load::Ready(checked);
                }
                Err(error) => this.report = Load::Error(error),
            },
        ));
    }

    fn open_page(&self, cx: &mut Context<Self>) {
        let page = self
            .report_grid
            .as_ref()
            .and_then(|grid| crate::tool_dialog::selected_source_row(grid, cx))
            .and_then(|row| self.pages.get(row))
            .filter(|page| !page.is_empty());
        if let Some(page) = page {
            self.ctx.open_url(*page, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_services::drift::check::folders::Migration;

    fn named(name: &str) -> ConnectionProfile {
        ConnectionProfile::azure_sql_entra_browser(name, "db.example.com", "master")
    }

    #[test]
    fn the_schedule_names_the_connection_by_id_and_refuses_odd_names() {
        let mut profile = named("a");
        profile.database = Some("shop".into());
        let command = schedule_command(Path::new("db/schema.json"), &profile).unwrap();
        assert!(
            command.starts_with(
                "sqlly-cli \"drift\" \"check\" \"db/schema.json\" \"--connection\" \""
            ),
            "{command}"
        );
        assert!(command.contains(&profile.id.0.to_string()));
        assert!(command.contains(" \"--database\" \"shop\""));
        for odd in ["a\"; rm -rf $HOME", "shop.db?key=hunter2"] {
            profile.database = Some(odd.into());
            assert!(schedule_command(Path::new("s.json"), &profile).is_none());
        }
    }

    #[test]
    fn a_script_is_only_made_from_what_was_shown() {
        use sqlly_services::drift::baseline::BaselineObject;
        let view = |text: &str| Baseline {
            kinds: vec!["VIEW".into()],
            objects: vec![BaselineObject {
                kind: "VIEW".into(),
                name: "v".into(),
                definition: vec![text.into()],
                ..BaselineObject::default()
            }],
            ..Baseline::empty(DatabaseType::Postgres)
        };
        let of = |wanted: &str, live: &str| compare(&view(wanted), &view(live)).unwrap();
        let shown = of("CREATE VIEW v AS SELECT 1", "CREATE VIEW v AS SELECT 2");
        let basis = Basis::now(Path::new("db/schema.json"), &named("Shop"));
        let made =
            |fresh: &Comparison| script_for(&shown, fresh, Direction::Restore, false, &basis);
        let sql = made(&shown.clone()).unwrap();
        assert!(sql.contains("-- Baseline: schema.json"), "{sql}");
        assert!(sql.contains("-- Connection: Shop"), "{sql}");
        assert!(!sql.contains("db.example.com"), "{sql}");
        for (wanted, live) in [
            ("CREATE VIEW v AS SELECT 1", "CREATE VIEW v AS SELECT 3"),
            ("CREATE VIEW v AS SELECT 3", "CREATE VIEW v AS SELECT 2"),
        ] {
            assert!(made(&of(wanted, live)).is_none(), "{wanted} / {live}");
        }
    }

    #[test]
    fn a_replaced_baseline_keeps_its_choices_or_says_why_not() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("baseline.json");
        assert!(scope_of(&path).unwrap().ignore.is_empty());
        let old = Baseline {
            ignore: vec!["tmp_*".into()],
            ..Baseline::empty(DatabaseType::Postgres)
        };
        write_whole(&path, &old.to_text()).unwrap();
        assert_eq!(scope_of(&path).unwrap().ignore, ["tmp_*"]);
        write_whole(&path, "<<<<<<< HEAD").unwrap();
        assert!(scope_of(&path).is_err());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn typed_choices_win_and_empty_fields_keep_the_old_ones() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("baseline.json");
        let old = Baseline {
            schemas: vec!["app".into()],
            ignore: vec!["tmp_*".into()],
            ..Baseline::empty(DatabaseType::Postgres)
        };
        write_whole(&path, &old.to_text()).unwrap();
        let typed = Scope {
            schemas: listed(" public , sales,"),
            ignore: listed(" "),
        };
        let scope = chosen_scope(&path, typed).unwrap();
        assert_eq!(scope.schemas, ["public", "sales"]);
        assert_eq!(scope.ignore, ["tmp_*"]);
        // MySQL objects have no schema, so an old filter is not carried on.
        let mysql = Baseline {
            engine: DatabaseType::MySql,
            ..old
        };
        write_whole(&path, &mysql.to_text()).unwrap();
        let scope = chosen_scope(&path, Scope::default()).unwrap();
        assert!(scope.schemas.is_empty());
        assert_eq!(scope.ignore, ["tmp_*"]);
    }

    #[test]
    fn the_version_of_the_baseline_is_used_when_none_is_typed() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("baseline.json");
        let sql = dir.path().join("1.sql");
        std::fs::write(&sql, "ALTER TABLE t ADD c int DEFAULT 1;").unwrap();
        let old = Baseline {
            server_version: Some("10.23".into()),
            ..Baseline::empty(DatabaseType::Postgres)
        };
        write_whole(&file, &old.to_text()).unwrap();
        for (typed, errors) in [(None, 1), (Version::parse("16"), 0)] {
            let checked = check_files(&sql, DatabaseType::Postgres, typed, Some(&file)).unwrap();
            assert_eq!(checked.version_from_baseline, typed.is_none());
            assert_eq!(checked.report.count(Severity::Error), errors);
        }
    }

    #[test]
    fn a_baseline_of_another_engine_is_left_out_and_named() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("baseline.json");
        let sql = dir.path().join("1.sql");
        std::fs::write(&sql, "SELECT 1;").unwrap();
        for (engine, left_out) in [
            (DatabaseType::Postgres, None),
            (DatabaseType::Neon, None),
            (DatabaseType::SqlServer, Some(DatabaseType::SqlServer)),
        ] {
            write_whole(&file, &Baseline::empty(engine).to_text()).unwrap();
            let checked = check_files(&sql, DatabaseType::Postgres, None, Some(&file)).unwrap();
            assert_eq!(checked.left_out, left_out, "{engine:?}");
            assert_eq!(checked.report.statements, 1);
        }
    }

    #[test]
    fn every_row_of_the_report_has_its_page() {
        let options = Options {
            db: DatabaseType::Postgres,
            version: None,
            baseline: None,
            include_down: false,
        };
        let sql = "CREATE INDEX i ON t (a);\nFROB x;\nDROP TABLE t;";
        let report = preflight::check(&options, &[Migration::plain("a.sql", sql)]);
        let (table, pages) = report_table(&report);
        assert_eq!(table.rows.len(), pages.len());
        // What was not checked comes first, then errors before warnings.
        let rules: Vec<&CellValue> = table.rows.iter().map(|r| &r[2]).collect();
        let expected =
            ["not-checked", "drop-table", "index-lock"].map(|r| CellValue::String(r.to_string()));
        assert_eq!(rules, expected.iter().collect::<Vec<_>>());
        assert!(pages[0].is_empty());
        assert!(pages[2].contains("createindex"));
    }

    #[test]
    fn connections_with_one_name_can_be_told_apart() {
        let found = labels(&[named("a"), named("b"), named("a")]);
        assert_eq!(found[1], "b");
        assert_ne!(found[0], found[2]);
    }
}
