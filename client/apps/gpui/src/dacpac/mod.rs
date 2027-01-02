//! The DACPAC window: extract, publish, compare and inspect SQL Server
//! data-tier packages, and export or import a database with its rows as a
//! BACPAC.
//!
//! The window only gathers choices and shows results. Every operation goes
//! through [`sqlly_services::dacpac::DacpacService`], off the UI thread, and
//! an existing database changes only from a reviewed plan ([`model::Reviewed`]).
//! Publish options can be kept as publish profiles
//! ([`sqlly_services::dacpac::profiles`]), shared with `sqlly-cli`.

mod model;
pub mod setup;
#[cfg(test)]
mod tests;
mod view;

use std::collections::HashSet;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Subscription, Window,
};
use gpui_component::input::{InputEvent, InputState};
use gpui_component::select::{SelectEvent, SelectState};
use sqlly_core::connection::{ConnectionProvenance, ConnectionRoute};
use sqlly_core::{CellValue, ConnectionProfile};
use sqlly_datatable::SqllyDataTable;
use sqlly_lang::sqlmodel::ConnectionKind;
use sqlly_services::dacpac::profiles::{ProfileLibrary, PublishProfile, TargetServer};
use sqlly_services::dacpac::{
    BacpacExportOptions, BacpacExportResult, BacpacImportOptions, BacpacImportResult, CancelFlag,
    ComparisonResult, ComparisonTarget, DacpacError, DacpacErrorKind, DacpacProgress,
    DacpacService, DatabaseRef, DeployOptions, ExtractOptions, ExtractResult, MessageSeverity,
    PackageInfo, PackageKind, PlanResult, PublishRequest, PublishResult, TableRows, TargetMode,
    validate_database_name,
};

pub use model::Mode;
use model::{ExtractSwitches, Reviewed, ReviewedTarget, RowChoice, TableEntry};

use crate::app::StatusLevel;
use crate::connection::ConnectionStore;
use crate::dialog::DialogFrame;
use crate::service_router::ServiceRouter;
use crate::theme::Theme;
use crate::tool_dialog::{ToolDialogContext, ToolDialogEvent};

/// Why a connection must not be written to right now, if it must not.
/// Answered by `AppView`, which owns the production unlock; call it only from
/// event handlers, never while `AppView` itself is being updated.
pub type WriteRefusal = Rc<dyn Fn(&ConnectionProfile, &App) -> Option<String>>;

/// The log keeps the latest lines; a big publish writes thousands.
const MAX_LOG_LINES: usize = 2_000;
const REFRESH: Duration = Duration::from_millis(150);
/// Far more tables than anyone picks from; the catalog query is cheap.
const MAX_TABLES: usize = 50_000;
/// Servers with many databases list them all.
const MAX_DATABASES: usize = 10_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Page {
    Form,
    /// The result of an extract or an inspection.
    Package,
    Differences,
    Plan,
    Confirm,
    Published,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JobKind {
    Extract,
    Inspect,
    Compare,
    Plan,
    Publish,
    ExportBacpac,
    ImportBacpac,
}

#[derive(Default)]
struct JobLog {
    phase: String,
    /// A ring: a long publish or export logs many thousands of lines.
    lines: std::collections::VecDeque<(MessageSeverity, String)>,
    changed: bool,
}

struct Job {
    kind: JobKind,
    cancel: CancelFlag,
}

/// Something the user should read before going on.
struct Notice {
    text: String,
    details: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PathField {
    Output,
    Package,
    TargetPackage,
    /// A `.publish.xml` from anywhere, read into the form.
    PublishProfile,
}

/// The chosen database's tables, and which of them carry their rows.
struct TablePicker {
    tables: Vec<TableEntry>,
    loading: bool,
    error: Option<String>,
    generation: u64,
    /// The connection (index) and database the list was read from, or is
    /// being read from.
    loaded_for: Option<(usize, String)>,
    /// Keys are [`TableEntry::quoted`] names.
    chosen: HashSet<String>,
    filter_input: Entity<InputState>,
    /// An extract stores no rows unless asked to.
    extract_rows: RowChoice,
    /// A BACPAC stores every table's rows unless asked otherwise.
    export_rows: RowChoice,
}

/// The saved publish profiles and what the form is doing with them.
struct Profiles {
    library: ProfileLibrary,
    /// By name; a file that cannot be read keeps its error.
    saved: Vec<(String, Result<PublishProfile, DacpacError>)>,
    select: Entity<SelectState<Vec<String>>>,
    /// The profile the form was last filled from.
    chosen: Option<String>,
    name_input: Entity<InputState>,
    /// Properties SQLLY keeps but does not apply, from the chosen profile.
    unsupported: Vec<(String, String)>,
    /// What the user should know about the last load or save.
    notes: Vec<String>,
    /// Save was pressed on an existing name; pressing again replaces it.
    replace_armed: Option<String>,
    /// Delete was pressed once; pressing again deletes.
    delete_armed: Option<String>,
    /// The name input should show this name at the next render.
    pending_name: Option<String>,
    dirty: bool,
}

pub struct DacpacDialog {
    router: ServiceRouter,
    service: Result<DacpacService, DacpacError>,
    write_refusal: WriteRefusal,

    profiles: Vec<ConnectionProfile>,
    profile: Option<usize>,
    databases: Vec<String>,
    databases_loading: bool,
    databases_error: Option<String>,
    databases_generation: u64,
    database: Option<String>,
    profile_select: Entity<SelectState<Vec<String>>>,
    database_select: Entity<SelectState<Vec<String>>>,
    selects_dirty: bool,

    mode: Mode,
    page: Page,
    target_mode: TargetMode,
    compare_with_package: bool,

    output_input: Entity<InputState>,
    version_input: Entity<InputState>,
    description_input: Entity<InputState>,
    package_input: Entity<InputState>,
    target_package_input: Entity<InputState>,
    new_database_input: Entity<InputState>,
    confirm_input: Entity<InputState>,
    variable_inputs: Vec<(String, Entity<InputState>)>,
    /// Set outside a `Window`; the next render writes them into the inputs.
    pending_paths: Vec<(PathField, PathBuf)>,
    pending_variables: Option<Vec<String>>,

    extract: ExtractSwitches,
    deploy: DeployOptions,
    tables: TablePicker,
    /// The output path the window filled in, which it may change again when
    /// the database or the kind of file changes. A typed path is never touched.
    suggested_output: Option<PathBuf>,
    /// The same for the import's new database name, from the file's name.
    suggested_import_name: Option<String>,
    bacpac_verify: bool,
    import_options: BacpacImportOptions,
    publish_profiles: Profiles,
    /// A database to choose once the list has loaded (from a profile).
    wanted_database: Option<String>,
    /// The variable inputs must be refilled from `deploy.variables`.
    variables_dirty: bool,
    /// An existing file the user agreed to replace.
    replace_output: Option<PathBuf>,
    /// The existing file the confirmation page is asking about.
    output_in_question: PathBuf,

    job: Option<Job>,
    log: Arc<Mutex<JobLog>>,
    notice: Option<Notice>,
    /// Microsoft's components are not downloaded yet: the window asks first
    /// and shows what it would fetch instead of the form.
    setup_status: Option<sqlly_services::dacpac::components::ComponentStatus>,
    /// The download the user said yes to.
    install: Option<setup::InstallRun>,

    /// What `Page::Package` shows, and where the file is.
    package: Option<(PathBuf, PackageInfo, bool)>,
    comparison: Option<ComparisonResult>,
    /// The options the comparison ran with: its difference keys are only
    /// valid for a plan made with the same ones.
    compared_with: DeployOptions,
    /// Differences the user left out of the script.
    excluded: HashSet<String>,
    reviewed: Option<Reviewed>,
    published: Option<PublishResult>,
    imported: Option<BacpacImportResult>,
    grid: Option<Entity<SqllyDataTable>>,
    definition_grid: Option<Entity<SqllyDataTable>>,
    definition_row: Option<usize>,
    script_lines: Rc<Vec<gpui::SharedString>>,
    show_script: bool,
    /// A database was created or changed; the explorer should read it again.
    explorer_stale: bool,

    focus_handle: FocusHandle,
    frame: DialogFrame,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ToolDialogEvent> for DacpacDialog {}

impl DacpacDialog {
    pub fn new(
        context: ToolDialogContext,
        router: ServiceRouter,
        mode: Mode,
        write_refusal: WriteRefusal,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::with_service(
            context,
            router,
            mode,
            write_refusal,
            DacpacService::bundled(),
            window,
            cx,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn with_service(
        context: ToolDialogContext,
        router: ServiceRouter,
        mode: Mode,
        write_refusal: WriteRefusal,
        service: Result<DacpacService, DacpacError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let current = context.profile;
        let mut profiles: Vec<ConnectionProfile> = ConnectionStore::global()
            .list()
            .into_iter()
            .filter(|profile| profile.id != current.id && is_usable(profile))
            .collect();
        profiles.sort_by_key(|profile| profile.name.to_lowercase());
        // The connection the window was opened on stays first, with its
        // runtime sign-in; the store's copy has none.
        profiles.insert(0, current);

        let select = |window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx))
        };
        let profile_select = select(window, cx);
        let database_select = select(window, cx);
        let input = |placeholder: &str, window: &mut Window, cx: &mut Context<Self>| {
            let placeholder = placeholder.to_string();
            cx.new(|cx| InputState::new(window, cx).placeholder(placeholder))
        };
        let output_input = input("database.dacpac", window, cx);
        let version_input = input("1.0.0.0", window, cx);
        version_input.update(cx, |state, cx| state.set_value("1.0.0.0", window, cx));
        let description_input = input("", window, cx);
        let package_input = input("database.dacpac", window, cx);
        let target_package_input = input("database.dacpac", window, cx);
        let new_database_input = input("", window, cx);
        let confirm_input = input("", window, cx);
        let table_filter_input = input(
            &crate::localization::text("explorer.dacpac.tables_filter"),
            window,
            cx,
        );
        let profile_name_input = input("", window, cx);
        let publish_profile_select = select(window, cx);

        let mut subscriptions = vec![
            cx.subscribe_in(
                &profile_select,
                window,
                |this: &mut Self, select, event: &SelectEvent<Vec<String>>, _window, cx| {
                    let SelectEvent::Confirm(value) = event;
                    let row = value
                        .as_ref()
                        .and_then(|_| select.read(cx).selected_index(cx))
                        .map(|index| index.row);
                    if row.is_some() && row != this.profile {
                        this.profile = row;
                        this.load_databases(cx);
                    }
                },
            ),
            cx.subscribe_in(
                &database_select,
                window,
                |this: &mut Self, _, event: &SelectEvent<Vec<String>>, _window, cx| {
                    let SelectEvent::Confirm(value) = event;
                    this.database.clone_from(value);
                    this.database_chosen(cx);
                    cx.notify();
                },
            ),
            cx.subscribe_in(
                &publish_profile_select,
                window,
                |this: &mut Self, select, event: &SelectEvent<Vec<String>>, _window, cx| {
                    let SelectEvent::Confirm(value) = event;
                    let row = value
                        .as_ref()
                        .and_then(|_| select.read(cx).selected_index(cx))
                        .map(|index| index.row);
                    this.choose_publish_profile(row, cx);
                },
            ),
        ];
        // The footer's buttons depend on what is typed.
        for input in [
            &output_input,
            &package_input,
            &target_package_input,
            &new_database_input,
            &confirm_input,
            &profile_name_input,
            &table_filter_input,
        ] {
            subscriptions.push(cx.subscribe(input, |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }));
        }

        let mut this = Self {
            router,
            service,
            write_refusal,
            profiles,
            profile: Some(0),
            databases: Vec::new(),
            databases_loading: false,
            databases_error: None,
            databases_generation: 0,
            database: None,
            profile_select,
            database_select,
            selects_dirty: true,
            mode,
            page: Page::Form,
            target_mode: TargetMode::UpdateExisting,
            compare_with_package: false,
            output_input,
            version_input,
            description_input,
            package_input,
            target_package_input,
            new_database_input,
            confirm_input,
            variable_inputs: Vec::new(),
            pending_paths: Vec::new(),
            pending_variables: None,
            extract: ExtractSwitches::default(),
            deploy: DeployOptions::default(),
            tables: TablePicker {
                tables: Vec::new(),
                loading: false,
                error: None,
                generation: 0,
                loaded_for: None,
                chosen: HashSet::new(),
                filter_input: table_filter_input,
                extract_rows: RowChoice::None,
                export_rows: RowChoice::All,
            },
            suggested_output: None,
            suggested_import_name: None,
            bacpac_verify: true,
            import_options: BacpacImportOptions::default(),
            publish_profiles: Profiles {
                library: ProfileLibrary::standard(),
                saved: Vec::new(),
                select: publish_profile_select,
                chosen: None,
                name_input: profile_name_input,
                unsupported: Vec::new(),
                notes: Vec::new(),
                replace_armed: None,
                delete_armed: None,
                pending_name: None,
                dirty: true,
            },
            wanted_database: None,
            variables_dirty: false,
            replace_output: None,
            output_in_question: PathBuf::new(),
            job: None,
            log: Arc::default(),
            notice: None,
            package: None,
            comparison: None,
            compared_with: DeployOptions::default(),
            excluded: HashSet::new(),
            reviewed: None,
            published: None,
            imported: None,
            grid: None,
            definition_grid: None,
            definition_row: None,
            script_lines: Rc::default(),
            show_script: false,
            explorer_stale: false,
            focus_handle: cx.focus_handle(),
            setup_status: None,
            install: None,
            frame: DialogFrame::new(Theme::scaled(980.0), Theme::scaled(680.0)),
            _subscriptions: subscriptions,
        };
        this.service_changed();
        this.reload_publish_profiles();
        this.load_databases(cx);
        // Otherwise typing would land in the query behind the window.
        window.focus(&this.focus_handle, cx);
        this
    }

    /// Whether a publish changed a server since this was last asked.
    pub fn take_explorer_stale(&mut self) -> bool {
        std::mem::take(&mut self.explorer_stale)
    }

    fn selected_profile(&self) -> Option<&ConnectionProfile> {
        self.profile.and_then(|index| self.profiles.get(index))
    }

    pub fn is_busy(&self) -> bool {
        self.job.is_some() || self.install.is_some()
    }

    /// The window asks to download Microsoft's components before anything else.
    fn needs_setup(&self) -> bool {
        self.setup_status.is_some()
    }

    /// Reflects `self.service` in the notice or the first-run prompt.
    fn service_changed(&mut self) {
        self.setup_status = None;
        self.notice = None;
        if let Err(error) = &self.service {
            if error.kind == sqlly_services::dacpac::DacpacErrorKind::ComponentsNotInstalled {
                use sqlly_services::dacpac::components;
                self.setup_status = Some(components::status(&components::DacpacSettings::load()));
            } else {
                self.notice = Some(Notice::from_error(error));
            }
        }
    }

    /// "Yes, install them".
    fn install_components(&mut self, cx: &mut Context<Self>) {
        if self.is_busy() {
            return;
        }
        self.notice = None;
        self.install = Some(setup::start_install(cx, |this, result, cx| {
            this.install = None;
            match result {
                Ok(_) => {
                    this.service = DacpacService::bundled();
                    this.service_changed();
                    this.load_databases(cx);
                }
                Err(error) => {
                    this.service_changed();
                    if !error.is_cancelled() {
                        this.notice = Some(Notice::from_error(&error));
                    }
                }
            }
            cx.notify();
        }));
        cx.notify();
    }

    fn cancel_install(&mut self, cx: &mut Context<Self>) {
        if let Some(run) = &self.install {
            run.cancel();
        }
        cx.notify();
    }

    fn open_dacpac_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.dispatch_action(
            Box::new(crate::app::OpenSettingsAt {
                anchor: "Dacpac".to_string(),
            }),
            cx,
        );
    }

    fn set_mode(&mut self, mode: Mode, cx: &mut Context<Self>) {
        if self.is_busy() {
            return;
        }
        self.mode = mode;
        self.show_page(Page::Form);
        self.database_chosen(cx);
        cx.notify();
    }

    /// The database or the kind of file changed: propose a file name and
    /// read the tables, where the form needs them.
    fn database_chosen(&mut self, cx: &mut Context<Self>) {
        self.suggest_output(cx);
        self.ensure_tables(cx);
    }

    /// Fills "Save as" with `<export folder>/<database>.<extension>` while it
    /// is empty or still holds the window's own earlier proposal.
    fn suggest_output(&mut self, cx: &App) {
        if !matches!(self.mode, Mode::Extract | Mode::ExportBacpac) {
            return;
        }
        let Some(database) = self.database.as_deref().filter(|name| !name.is_empty()) else {
            return;
        };
        let current = Self::input_text(&self.output_input, cx);
        let ours = self
            .suggested_output
            .as_ref()
            .is_some_and(|path| path.display().to_string() == current);
        if !current.is_empty() && !ours {
            return;
        }
        let path = export_directory().join(std::format!(
            "{}.{}",
            model::safe_file_name(database),
            self.mode.output_extension()
        ));
        if path.display().to_string() != current {
            self.pending_paths.push((PathField::Output, path.clone()));
        }
        self.suggested_output = Some(path);
    }

    /// Whose rows the current form puts in the file.
    fn row_choice(&self) -> RowChoice {
        match self.mode {
            Mode::Extract => self.tables.extract_rows,
            Mode::ExportBacpac => self.tables.export_rows,
            _ => RowChoice::None,
        }
    }

    fn set_row_choice(&mut self, choice: RowChoice, cx: &mut Context<Self>) {
        if self.is_busy() {
            return;
        }
        match self.mode {
            Mode::Extract => self.tables.extract_rows = choice,
            Mode::ExportBacpac => self.tables.export_rows = choice,
            _ => return,
        }
        self.notice = None;
        self.ensure_tables(cx);
        cx.notify();
    }

    /// Reads the chosen database's tables once the form asks to pick some.
    fn ensure_tables(&mut self, cx: &mut Context<Self>) {
        if self.row_choice() != RowChoice::Chosen {
            return;
        }
        let (Some(index), Some(database)) = (
            self.profile,
            self.database.clone().filter(|name| !name.is_empty()),
        ) else {
            return;
        };
        let wanted = Some((index, database.clone()));
        if self.tables.loaded_for == wanted {
            return;
        }
        let Some(mut profile) = self.selected_profile().cloned() else {
            return;
        };
        profile.database = Some(database);
        self.tables.loaded_for = wanted;
        self.tables.generation += 1;
        let generation = self.tables.generation;
        self.tables.loading = true;
        self.tables.error = None;
        self.tables.tables.clear();
        let context = ToolDialogContext::new(profile.clone(), self.router.services_for(&profile));
        crate::tool_dialog::run_query_with_cap(
            &context,
            model::TABLES_SQL.to_string(),
            MAX_TABLES,
            cx,
            move |this, outcome, cx| {
                if this.tables.generation != generation {
                    return;
                }
                this.tables.loading = false;
                if outcome.error.is_some() {
                    // Asked again when the user retries or picks again.
                    this.tables.loaded_for = None;
                }
                this.tables.error = outcome.error;
                this.tables.tables = outcome
                    .sets
                    .first()
                    .map(model::tables_from)
                    .unwrap_or_default();
                // A name chosen in another database counts only if it is here too.
                let known: HashSet<String> =
                    this.tables.tables.iter().map(TableEntry::quoted).collect();
                this.tables.chosen.retain(|key| known.contains(key));
                cx.notify();
            },
        );
        cx.notify();
    }

    fn retry_tables(&mut self, cx: &mut Context<Self>) {
        self.tables.loaded_for = None;
        self.ensure_tables(cx);
    }

    fn toggle_table(&mut self, key: String, on: bool, cx: &mut Context<Self>) {
        if on {
            self.tables.chosen.insert(key);
        } else {
            self.tables.chosen.remove(&key);
        }
        self.notice = None;
        cx.notify();
    }

    /// Chooses every table the filter shows, or clears every choice.
    fn choose_shown_tables(&mut self, choose: bool, cx: &mut Context<Self>) {
        if choose {
            let filter = Self::input_text(&self.tables.filter_input, cx);
            for index in model::matching_tables(&self.tables.tables, &filter) {
                self.tables
                    .chosen
                    .insert(self.tables.tables[index].quoted());
            }
        } else {
            self.tables.chosen.clear();
        }
        self.notice = None;
        cx.notify();
    }

    /// The rows the form asks for, or a refusal when the choice is not done.
    fn chosen_rows(&mut self, cx: &mut Context<Self>) -> Option<TableRows> {
        match self.row_choice() {
            RowChoice::None => Some(TableRows::None),
            RowChoice::All => Some(TableRows::All),
            RowChoice::Chosen => {
                let current = self.profile.zip(self.database.clone());
                if self.tables.loading || self.tables.loaded_for != current {
                    self.refuse_key("explorer.dacpac.tables_still_loading", cx);
                    return None;
                }
                let names = model::chosen_names(&self.tables.tables, &self.tables.chosen);
                if names.is_empty() {
                    self.refuse_key("explorer.dacpac.choose_tables", cx);
                    return None;
                }
                Some(TableRows::Only(names))
            }
        }
    }

    /// Whether the chosen server already has a database by this name.
    fn database_name_taken(&self, name: &str) -> bool {
        self.databases
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(name.trim()))
    }

    fn show_page(&mut self, page: Page) {
        self.page = page;
        self.notice = None;
        self.grid = None;
        self.definition_grid = None;
        self.definition_row = None;
    }

    fn load_databases(&mut self, cx: &mut Context<Self>) {
        let Some(profile) = self.selected_profile().cloned() else {
            return;
        };
        let Some(sql) = crate::schema_compare::database_list_sql(profile.database_type) else {
            return;
        };
        self.databases_generation += 1;
        let generation = self.databases_generation;
        self.databases_loading = true;
        self.databases_error = None;
        self.databases.clear();
        self.database = None;
        self.selects_dirty = true;
        let context = ToolDialogContext::new(profile.clone(), self.router.services_for(&profile));
        crate::tool_dialog::run_query_with_cap(
            &context,
            sql.to_string(),
            MAX_DATABASES,
            cx,
            move |this: &mut Self, outcome, cx| {
                if this.databases_generation != generation {
                    return;
                }
                this.databases_loading = false;
                this.databases_error = outcome.error;
                this.databases = outcome
                    .sets
                    .first()
                    .map(|set| {
                        set.rows
                            .iter()
                            .filter_map(|row| match row.first() {
                                Some(CellValue::String(name)) => Some(name.clone()),
                                _ => None,
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                this.database = this
                    .wanted_database
                    .take()
                    .or_else(|| profile.database.clone())
                    .filter(|name| this.databases.contains(name));
                this.selects_dirty = true;
                this.database_chosen(cx);
                cx.notify();
            },
        );
        cx.notify();
    }

    fn refuse(&mut self, text: String, cx: &mut Context<Self>) {
        self.notice = Some(Notice {
            text,
            details: Vec::new(),
        });
        cx.notify();
    }

    fn refuse_key(&mut self, key: &str, cx: &mut Context<Self>) {
        self.refuse(crate::localization::text(key), cx);
    }

    /// Runs one service call off the UI thread. One at a time: the form is
    /// disabled meanwhile.
    fn start<T, Work, Fut>(
        &mut self,
        kind: JobKind,
        work: Work,
        done: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) where
        T: Send + 'static,
        Work: FnOnce(DacpacService, CancelFlag, Progress) -> Fut,
        Fut: Future<Output = Result<T, DacpacError>> + Send + 'static,
    {
        if self.is_busy() {
            return;
        }
        let service = match &self.service {
            Ok(service) => service.clone(),
            Err(error) => {
                self.notice = Some(Notice::from_error(error));
                cx.notify();
                return;
            }
        };
        let cancel = CancelFlag::default();
        self.notice = None;
        self.log = Arc::default();
        self.job = Some(Job {
            kind,
            cancel: cancel.clone(),
        });
        let running = matches!(kind, JobKind::Publish | JobKind::ImportBacpac)
            .then(|| crate::quit_question::begin_job("explorer.dacpac.title", cx));
        let job = work(service, cancel, Progress(self.log.clone()));
        let future = async move {
            let _running = running;
            job.await
        };
        crate::tool_dialog::run_async_service(cx, future, move |this, outcome, cx| {
            this.job = None;
            match outcome {
                Ok(value) => done(this, value, cx),
                Err(error) => this.fail(kind, error, cx),
            }
            cx.notify();
        });
        self.watch_log(cx);
        cx.notify();
    }

    /// Progress arrives on a worker thread; the window reads it on a timer.
    fn watch_log(&self, cx: &mut Context<Self>) {
        let log = self.log.clone();
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(REFRESH).await;
                let running = this.update(cx, |this, cx| {
                    let running = this.is_busy() && Arc::ptr_eq(&this.log, &log);
                    let changed = log
                        .lock()
                        .is_ok_and(|mut log| std::mem::take(&mut log.changed));
                    if running && changed {
                        cx.notify();
                    }
                    running
                });
                if !matches!(running, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    fn fail(&mut self, kind: JobKind, error: DacpacError, cx: &mut Context<Self>) {
        let mut notice = Notice::from_error(&error);
        if error.changes_started {
            notice.text = std::format!(
                "{} {}",
                notice.text,
                crate::localization::text("explorer.dacpac.target_may_have_changed")
            );
            self.explorer_stale = true;
        }
        if kind == JobKind::Publish {
            // The plan no longer describes the target.
            if error.changes_started || error.kind == DacpacErrorKind::PlanChanged {
                self.show_page(Page::Form);
            } else {
                self.go_back(Page::Plan, cx);
            }
        }
        cx.emit(ToolDialogEvent::Status {
            level: if error.is_cancelled() && !error.changes_started {
                StatusLevel::Info
            } else {
                StatusLevel::Error
            },
            message: notice.text.clone(),
        });
        self.notice = Some(notice);
    }

    /// Stops whatever is running: a DACPAC job or the components download.
    fn cancel(&mut self, cx: &mut Context<Self>) {
        if let Some(job) = &self.job {
            job.cancel.store(true, Ordering::Relaxed);
            cx.notify();
        }
        if self.install.is_some() {
            self.cancel_install(cx);
        }
    }

    fn is_cancelling(&self) -> bool {
        self.job
            .as_ref()
            .is_some_and(|job| job.cancel.load(Ordering::Relaxed))
            || self.install.as_ref().is_some_and(|run| run.is_cancelling())
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        // Closing would hide how a running operation ends.
        if !self.is_busy() {
            cx.emit(ToolDialogEvent::Close);
        }
    }

    fn input_text(input: &Entity<InputState>, cx: &App) -> String {
        input.read(cx).value().trim().to_string()
    }

    /// The typed package path, if it names something.
    fn package_path(&mut self, cx: &mut Context<Self>) -> Option<PathBuf> {
        let path = Self::input_text(&self.package_input, cx);
        if path.is_empty() {
            self.refuse_key("explorer.dacpac.choose_package", cx);
            return None;
        }
        Some(path.into())
    }

    fn target_package_path(&mut self, cx: &mut Context<Self>) -> Option<PathBuf> {
        let path = Self::input_text(&self.target_package_input, cx);
        if path.is_empty() {
            self.refuse_key("explorer.dacpac.choose_target_package", cx);
            return None;
        }
        Some(path.into())
    }

    fn existing_database(&mut self, cx: &mut Context<Self>) -> Option<(ConnectionProfile, String)> {
        let chosen = self
            .selected_profile()
            .cloned()
            .zip(self.database.clone().filter(|name| !name.is_empty()));
        if chosen.is_none() {
            self.refuse_key("explorer.dacpac.choose_database", cx);
        }
        chosen
    }

    fn run_extract(&mut self, cx: &mut Context<Self>) {
        let Some((profile, database)) = self.existing_database(cx) else {
            return;
        };
        let typed = Self::input_text(&self.output_input, cx);
        if typed.is_empty() {
            self.refuse_key("explorer.dacpac.choose_output", cx);
            return;
        }
        let output = model::with_extension(&typed, "dacpac");
        let mut options = ExtractOptions::to_file(output.clone());
        options.overwrite = self.replace_output.as_ref() == Some(&output);
        options.application_version = Self::input_text(&self.version_input, cx);
        options.description = Self::input_text(&self.description_input, cx);
        options.include_permissions = self.extract.include_permissions;
        options.include_login_mappings = self.extract.include_login_mappings;
        options.include_extended_properties = self.extract.include_extended_properties;
        options.include_server_objects = self.extract.include_server_objects;
        options.verify = self.extract.verify;
        let Some(rows) = self.chosen_rows(cx) else {
            return;
        };
        options.table_rows = rows;
        if output.is_file() && !options.overwrite {
            self.replace_output = None;
            self.output_in_question = output;
            self.page = Page::Confirm;
            self.notice = None;
            cx.notify();
            return;
        }
        self.page = Page::Form;
        self.start(
            JobKind::Extract,
            move |service, cancel, mut progress| async move {
                let source = DatabaseRef {
                    profile: &profile,
                    database: &database,
                };
                service
                    .extract(source, &options, &cancel, &mut |step| progress.push(step))
                    .await
            },
            |this, result: ExtractResult, cx| {
                this.replace_output = None;
                let message = crate::localization::format(
                    "explorer.dacpac.extracted",
                    &[
                        ("file", model::file_name(&result.output)),
                        ("count", result.package.objects.len().to_string()),
                    ],
                );
                this.show_package(result.output, result.package, true, cx);
                cx.emit(ToolDialogEvent::Status {
                    level: StatusLevel::Success,
                    message,
                });
            },
            cx,
        );
    }

    fn replace_and_extract(&mut self, cx: &mut Context<Self>) {
        self.replace_output = Some(self.output_in_question.clone());
        if self.mode == Mode::ExportBacpac {
            self.run_export_bacpac(cx);
        } else {
            self.run_extract(cx);
        }
    }

    fn run_export_bacpac(&mut self, cx: &mut Context<Self>) {
        let Some((profile, database)) = self.existing_database(cx) else {
            return;
        };
        let typed = Self::input_text(&self.output_input, cx);
        if typed.is_empty() {
            self.refuse_key("explorer.dacpac.choose_output", cx);
            return;
        }
        let output = model::with_extension(&typed, "bacpac");
        let mut options = BacpacExportOptions::to_file(output.clone());
        options.overwrite = self.replace_output.as_ref() == Some(&output);
        options.tables = match self.chosen_rows(cx) {
            Some(TableRows::Only(names)) => names,
            Some(_) => Vec::new(),
            None => return,
        };
        options.verify = self.bacpac_verify;
        if output.is_file() && !options.overwrite {
            self.replace_output = None;
            self.output_in_question = output;
            self.page = Page::Confirm;
            self.notice = None;
            cx.notify();
            return;
        }
        self.page = Page::Form;
        self.start(
            JobKind::ExportBacpac,
            move |service, cancel, mut progress| async move {
                let source = DatabaseRef {
                    profile: &profile,
                    database: &database,
                };
                service
                    .export_bacpac(source, &options, &cancel, &mut |step| progress.push(step))
                    .await
            },
            |this, result: BacpacExportResult, cx| {
                this.replace_output = None;
                let message = crate::localization::format(
                    "explorer.dacpac.exported",
                    &[
                        ("file", model::file_name(&result.output)),
                        ("count", result.package.data.len().to_string()),
                    ],
                );
                this.show_package(result.output, result.package, true, cx);
                cx.emit(ToolDialogEvent::Status {
                    level: StatusLevel::Success,
                    message,
                });
            },
            cx,
        );
    }

    /// Checks the file is a BACPAC, then loads it into a new database.
    fn run_import_bacpac(&mut self, cx: &mut Context<Self>) {
        let Some(package) = self.package_path(cx) else {
            return;
        };
        let database = Self::input_text(&self.new_database_input, cx);
        if let Err(error) = validate_database_name(&database) {
            self.refuse(crate::localization::message(&error.message), cx);
            return;
        }
        if self.database_name_taken(&database) {
            self.refuse(
                crate::localization::format(
                    "explorer.dacpac.import_name_taken",
                    &[("database", database)],
                ),
                cx,
            );
            return;
        }
        let Some(profile) = self.selected_profile().cloned() else {
            self.refuse_key("explorer.dacpac.choose_database", cx);
            return;
        };
        if let Some(reason) = (self.write_refusal)(&profile, cx) {
            self.refuse(reason, cx);
            return;
        }
        let options = self.import_options.clone();
        let done_name = database.clone();
        self.start(
            JobKind::ImportBacpac,
            move |service, cancel, mut progress| async move {
                let info = service.inspect(&package, &cancel).await?;
                if info.kind != PackageKind::Bacpac {
                    return Ok(None);
                }
                let target = DatabaseRef {
                    profile: &profile,
                    database: &database,
                };
                let what = format!("import of a BACPAC into {database}");
                admit(&profile, &what).await?;
                let done = service
                    .import_bacpac(&package, target, &options, &cancel, &mut |step| {
                        progress.push(step)
                    })
                    .await;
                if done.is_err() {
                    crate::app::production_rules::change_failed(&profile, None, &what).await;
                }
                done.map(Some)
            },
            move |this, result: Option<BacpacImportResult>, cx| {
                let Some(result) = result else {
                    this.refuse_key("explorer.dacpac.not_a_bacpac", cx);
                    return;
                };
                let message = crate::localization::format(
                    "explorer.dacpac.imported",
                    &[("database", done_name)],
                );
                this.show_page(Page::Published);
                this.published = None;
                this.imported = Some(result);
                this.explorer_stale = true;
                cx.emit(ToolDialogEvent::Status {
                    level: StatusLevel::Success,
                    message,
                });
            },
            cx,
        );
    }

    /// The values typed for the package's SQLCMD variables.
    fn read_variable_inputs(&mut self, cx: &App) {
        for (name, input) in &self.variable_inputs {
            let value = input.read(cx).value().to_string();
            self.deploy.variables.insert(name.clone(), value);
        }
    }

    /// The differences grid again, after the chosen changes moved. Keeps the
    /// rows that were selected.
    fn rebuild_differences(&mut self, keep: &[usize], cx: &mut Context<Self>) {
        let Some(result) = &self.comparison else {
            return;
        };
        let drops = self.compared_with.drop_objects_not_in_source;
        let set = model::differences_set(result, &self.excluded, drops);
        self.grid = crate::tool_dialog::build_result_grid(&set, cx);
        if let (Some(grid), Some(first), Some(last)) = (&self.grid, keep.first(), keep.last()) {
            let selection = if keep.len() == 1 {
                sqlly_datatable::Selection::Row(*first)
            } else if last - first + 1 == keep.len() {
                sqlly_datatable::Selection::RowRange(*first, *last)
            } else {
                sqlly_datatable::Selection::Rows(keep.to_vec())
            };
            let state = grid.read(cx).state.clone();
            state.update(cx, |state, cx| {
                state.selection = selection;
                cx.notify();
            });
        }
        cx.notify();
    }

    /// Leaves the selected differences out of the script, or puts them back
    /// when they are all left out already.
    fn toggle_selected_differences(&mut self, cx: &mut Context<Self>) {
        let Some(grid) = &self.grid else {
            return;
        };
        let rows = crate::tool_dialog::selected_source_rows(grid, cx);
        let Some(result) = &self.comparison else {
            return;
        };
        let keys: Vec<String> = rows
            .iter()
            .filter_map(|row| result.differences.get(*row))
            .map(|difference| difference.key.clone())
            .collect();
        if keys.is_empty() {
            self.refuse_key("explorer.dacpac.select_differences", cx);
            return;
        }
        if keys.iter().all(|key| self.excluded.contains(key)) {
            for key in &keys {
                self.excluded.remove(key);
            }
        } else {
            self.excluded.extend(keys);
        }
        self.notice = None;
        self.rebuild_differences(&rows, cx);
    }

    fn include_every_difference(&mut self, include: bool, cx: &mut Context<Self>) {
        let Some(result) = &self.comparison else {
            return;
        };
        self.excluded = if include {
            HashSet::new()
        } else {
            result.differences.iter().map(|d| d.key.clone()).collect()
        };
        self.rebuild_differences(&[], cx);
    }

    /// Puts back what the kept changes need, and makes the script again.
    fn keep_needed_changes(&mut self, cx: &mut Context<Self>) {
        let Some(reviewed) = &self.reviewed else {
            return;
        };
        for conflict in &reviewed.plan.conflicts {
            self.excluded.remove(&conflict.key);
        }
        self.rebuild_differences(&[], cx);
        self.run_plan(cx);
    }

    // ---- Publish profiles ----

    fn reload_publish_profiles(&mut self) {
        self.publish_profiles.saved = self.publish_profiles.library.list();
        self.publish_profiles.dirty = true;
    }

    /// The labels of the profile list: "No profile" first.
    fn publish_profile_labels(&self) -> Vec<String> {
        let current = self.selected_profile();
        std::iter::once(crate::localization::text("explorer.dacpac.profile_none"))
            .chain(
                self.publish_profiles
                    .saved
                    .iter()
                    .map(|(name, profile)| match profile {
                        Err(_) => crate::localization::format(
                            "explorer.dacpac.profile_unreadable",
                            &[("name", name.clone())],
                        ),
                        Ok(profile)
                            if current
                                .is_some_and(|connection| profile.applies_to(connection, None)) =>
                        {
                            crate::localization::format(
                                "explorer.dacpac.profile_for_server",
                                &[("name", name.clone())],
                            )
                        }
                        Ok(_) => name.clone(),
                    }),
            )
            .collect()
    }

    fn choose_publish_profile(&mut self, row: Option<usize>, cx: &mut Context<Self>) {
        self.publish_profiles.delete_armed = None;
        self.publish_profiles.replace_armed = None;
        let Some(row) = row else {
            return;
        };
        if row == 0 {
            self.publish_profiles.chosen = None;
            self.publish_profiles.unsupported.clear();
            self.publish_profiles.notes.clear();
            cx.notify();
            return;
        }
        let Some((name, loaded)) = self.publish_profiles.saved.get(row - 1) else {
            return;
        };
        match loaded.clone() {
            Ok(profile) => {
                let name = name.clone();
                self.apply_publish_profile(profile, cx);
                self.publish_profiles.chosen = Some(name);
            }
            Err(error) => {
                self.notice = Some(Notice::from_error(&error));
                cx.notify();
            }
        }
    }

    /// Fills the form from a `.publish.xml` anywhere on disk.
    fn open_publish_profile(&mut self, path: &std::path::Path, cx: &mut Context<Self>) {
        match self
            .publish_profiles
            .library
            .load(&path.display().to_string())
        {
            Ok(profile) => {
                self.publish_profiles.chosen = None;
                self.publish_profiles.dirty = true;
                self.apply_publish_profile(profile, cx);
            }
            Err(error) => {
                self.notice = Some(Notice::from_error(&error));
                cx.notify();
            }
        }
    }

    fn apply_publish_profile(&mut self, profile: PublishProfile, cx: &mut Context<Self>) {
        self.notice = None;
        self.deploy = profile.options.clone();
        self.variables_dirty = true;
        self.publish_profiles.pending_name = Some(profile.name.clone());
        self.publish_profiles.unsupported = profile.unsupported.clone();
        let mut notes = Vec::new();
        if profile.had_credentials {
            notes.push(crate::localization::text(
                "explorer.dacpac.profile_password_ignored",
            ));
        }
        if !profile.unsupported.is_empty() {
            notes.push(crate::localization::format(
                "explorer.dacpac.profile_unsupported",
                &[(
                    "names",
                    profile
                        .unsupported
                        .iter()
                        .map(|(name, _)| name.as_str())
                        .collect::<Vec<_>>()
                        .join(", "),
                )],
            ));
        }
        // The server and database it was saved for, when one is known here.
        let connection = profile.target_server.as_ref().and_then(|server| {
            self.profiles
                .iter()
                .position(|connection| server.matches(connection))
        });
        match connection {
            Some(index) if Some(index) != self.profile => {
                self.profile = Some(index);
                self.wanted_database = profile.target_database.clone();
                self.load_databases(cx);
            }
            _ => {
                if let Some(database) = profile
                    .target_database
                    .as_ref()
                    .filter(|name| self.databases.contains(name))
                {
                    self.database = Some(database.clone());
                    self.selects_dirty = true;
                }
            }
        }
        if profile.target_server.is_some() && connection.is_none() {
            notes.push(crate::localization::text(
                "explorer.dacpac.profile_server_unknown",
            ));
        }
        self.publish_profiles.notes = notes;
        cx.notify();
    }

    fn save_publish_profile(&mut self, cx: &mut Context<Self>) {
        let name = Self::input_text(&self.publish_profiles.name_input, cx);
        if let Err(error) = sqlly_services::dacpac::profiles::validate_profile_name(&name) {
            self.refuse(crate::localization::message(&error.message), cx);
            return;
        }
        self.read_variable_inputs(cx);
        let mut profile = PublishProfile::new(&name, self.deploy.clone());
        // Kept as they were, so SSDT still finds them.
        profile.unsupported = self.publish_profiles.unsupported.clone();
        if let Some(connection) = self.selected_profile() {
            profile.target_server = Some(TargetServer::of(connection));
        }
        profile.target_database = match (self.mode, self.target_mode) {
            (Mode::Publish, TargetMode::CreateNew) => {
                Some(Self::input_text(&self.new_database_input, cx)).filter(|n| !n.is_empty())
            }
            _ if self.mode == Mode::Compare && self.compare_with_package => None,
            _ => self.database.clone(),
        };
        let exists = self
            .publish_profiles
            .saved
            .iter()
            .any(|(saved, _)| saved.eq_ignore_ascii_case(&name));
        let replace = self.publish_profiles.replace_armed.as_deref() == Some(name.as_str());
        if exists && !replace {
            self.publish_profiles.replace_armed = Some(name.clone());
            self.refuse(
                crate::localization::format("explorer.dacpac.profile_exists", &[("name", name)]),
                cx,
            );
            return;
        }
        self.publish_profiles.replace_armed = None;
        match self.publish_profiles.library.save(&profile, exists) {
            Ok(report) => {
                let mut notes = Vec::new();
                if !report.withheld_variables.is_empty() {
                    notes.push(crate::localization::format(
                        "explorer.dacpac.profile_withheld",
                        &[("names", report.withheld_variables.join(", "))],
                    ));
                }
                self.publish_profiles.notes = notes;
                self.publish_profiles.chosen = Some(name.clone());
                self.reload_publish_profiles();
                self.notice = None;
                cx.emit(ToolDialogEvent::Status {
                    level: StatusLevel::Success,
                    message: crate::localization::format(
                        "explorer.dacpac.profile_saved",
                        &[("name", name)],
                    ),
                });
            }
            Err(error) => self.notice = Some(Notice::from_error(&error)),
        }
        cx.notify();
    }

    fn delete_publish_profile(&mut self, cx: &mut Context<Self>) {
        let Some(name) = self.publish_profiles.chosen.clone() else {
            return;
        };
        if self.publish_profiles.delete_armed.as_deref() != Some(name.as_str()) {
            self.publish_profiles.delete_armed = Some(name);
            cx.notify();
            return;
        }
        self.publish_profiles.delete_armed = None;
        match self.publish_profiles.library.delete(&name) {
            Ok(()) => {
                self.publish_profiles.chosen = None;
                self.publish_profiles.unsupported.clear();
                self.publish_profiles.notes.clear();
                self.reload_publish_profiles();
                cx.emit(ToolDialogEvent::Status {
                    level: StatusLevel::Success,
                    message: crate::localization::format(
                        "explorer.dacpac.profile_deleted",
                        &[("name", name)],
                    ),
                });
            }
            Err(error) => self.notice = Some(Notice::from_error(&error)),
        }
        cx.notify();
    }

    fn run_inspect(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.package_path(cx) else {
            return;
        };
        let shown = path.clone();
        self.start(
            JobKind::Inspect,
            move |service, cancel, _| async move { service.inspect(&path, &cancel).await },
            move |this, info, cx| this.show_package(shown, info, false, cx),
            cx,
        );
    }

    fn show_package(
        &mut self,
        path: PathBuf,
        info: PackageInfo,
        extracted: bool,
        cx: &mut Context<Self>,
    ) {
        self.show_page(Page::Package);
        // A BACPAC's tables and their rows say more than its object list.
        let set = match info.kind {
            PackageKind::Bacpac if !info.data.is_empty() => model::data_set(&info),
            _ => model::objects_set(&info),
        };
        self.grid = crate::tool_dialog::build_result_grid(&set, cx);
        self.package = Some((path, info, extracted));
    }

    fn run_compare(&mut self, cx: &mut Context<Self>) {
        let Some(source) = self.package_path(cx) else {
            return;
        };
        let target = if self.compare_with_package {
            let Some(path) = self.target_package_path(cx) else {
                return;
            };
            Err(path)
        } else {
            let Some(database) = self.existing_database(cx) else {
                return;
            };
            Ok(database)
        };
        let options = self.deploy.clone();
        let compared_with = options.clone();
        self.start(
            JobKind::Compare,
            move |service, cancel, mut progress| async move {
                let target = match &target {
                    Ok((profile, database)) => {
                        ComparisonTarget::Database(DatabaseRef { profile, database })
                    }
                    Err(path) => ComparisonTarget::Package(path),
                };
                service
                    .compare(&source, target, &options, &cancel, &mut |step| {
                        progress.push(step)
                    })
                    .await
            },
            move |this, result: ComparisonResult, cx| {
                this.show_page(Page::Differences);
                this.excluded.clear();
                this.compared_with = compared_with;
                this.comparison = Some(result);
                this.rebuild_differences(&[], cx);
            },
            cx,
        );
    }

    /// The publish form's target, or the compare form's.
    fn review_target(&mut self, cx: &mut Context<Self>) -> Option<ReviewedTarget> {
        if self.mode == Mode::Compare && self.compare_with_package {
            return self.target_package_path(cx).map(ReviewedTarget::Package);
        }
        if self.mode == Mode::Publish && self.target_mode == TargetMode::CreateNew {
            let database = Self::input_text(&self.new_database_input, cx);
            if let Err(error) = validate_database_name(&database) {
                self.refuse(crate::localization::message(&error.message), cx);
                return None;
            }
            let profile = self.selected_profile().cloned()?;
            return Some(ReviewedTarget::Database {
                profile: Box::new(profile),
                database,
                mode: TargetMode::CreateNew,
            });
        }
        let (profile, database) = self.existing_database(cx)?;
        Some(ReviewedTarget::Database {
            profile: Box::new(profile),
            database,
            mode: TargetMode::UpdateExisting,
        })
    }

    /// Checks the package, then works out the changes. Changes nothing.
    fn run_plan(&mut self, cx: &mut Context<Self>) {
        let Some(package) = self.package_path(cx) else {
            return;
        };
        let Some(target) = self.review_target(cx) else {
            return;
        };
        self.read_variable_inputs(cx);
        // From the differences page: the options the keys were made with,
        // and only the changes left chosen.
        let from_differences = self.page == Page::Differences
            || (self.page == Page::Plan && self.mode == Mode::Compare);
        let (options, excluded) = if from_differences {
            let mut options = self.compared_with.clone();
            options.variables = self.deploy.variables.clone();
            let excluded = (!self.excluded.is_empty()).then(|| {
                let mut keys: Vec<String> = self.excluded.iter().cloned().collect();
                keys.sort();
                keys
            });
            (options, excluded)
        } else {
            (self.deploy.clone(), None)
        };
        let reviewed = (
            package.clone(),
            target.clone(),
            options.clone(),
            excluded.clone(),
        );
        self.start(
            JobKind::Plan,
            move |service, cancel, mut progress| async move {
                let info = service.inspect(&package, &cancel).await?;
                let missing = model::missing_variables(&info, &options);
                if !missing.is_empty() {
                    return Ok(Err(info.variables));
                }
                let mut report = |step| progress.push(step);
                let plan = match &target {
                    ReviewedTarget::Database {
                        profile,
                        database,
                        mode,
                    } => {
                        let target = DatabaseRef { profile, database };
                        service
                            .plan(
                                &package,
                                target,
                                *mode,
                                &options,
                                excluded.as_deref(),
                                &cancel,
                                &mut report,
                            )
                            .await?
                    }
                    ReviewedTarget::Package(path) => {
                        let name =
                            model::safe_file_name(&info.name).replace(['\'', '[', ']', '$'], "_");
                        service
                            .plan_between_packages(
                                &package,
                                path,
                                &name,
                                &options,
                                excluded.as_deref(),
                                &cancel,
                                &mut report,
                            )
                            .await?
                    }
                };
                Ok(Ok(plan))
            },
            move |this, outcome: Result<PlanResult, Vec<String>>, cx| match outcome {
                Ok(plan) => {
                    let (package, target, options, excluded) = reviewed;
                    this.show_plan(
                        Reviewed {
                            package,
                            target,
                            options,
                            excluded,
                            plan,
                        },
                        cx,
                    );
                }
                Err(variables) => {
                    this.pending_variables = Some(variables);
                    this.refuse_key("explorer.dacpac.variables_needed", cx);
                }
            },
            cx,
        );
    }

    fn show_plan(&mut self, reviewed: Reviewed, cx: &mut Context<Self>) {
        self.show_page(Page::Plan);
        self.show_script = false;
        self.grid =
            crate::tool_dialog::build_result_grid(&model::operations_set(&reviewed.plan), cx);
        self.script_lines = Rc::new(
            model::full_script(&reviewed.plan)
                .lines()
                .map(|line| line.trim_end_matches('\r').replace('\t', "    ").into())
                .collect(),
        );
        self.reviewed = Some(reviewed);
    }

    /// Publish pressed on the plan: nothing runs before the confirmation page.
    fn ask_to_publish(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // A plan with conflicts, or with nothing to do, has nothing to publish.
        let Some(ReviewedTarget::Database { profile, .. }) = self
            .reviewed
            .as_ref()
            .filter(|reviewed| reviewed.can_publish())
            .map(|reviewed| &reviewed.target)
        else {
            return;
        };
        if let Some(reason) = (self.write_refusal)(profile, cx) {
            self.refuse(reason, cx);
            return;
        }
        self.confirm_input
            .update(cx, |state, cx| state.set_value("", window, cx));
        self.page = Page::Confirm;
        self.notice = None;
        cx.notify();
    }

    /// Whether the confirmation page has everything it asks for.
    fn is_publish_confirmed(&self, cx: &App) -> bool {
        self.reviewed.as_ref().is_some_and(|reviewed| {
            reviewed.can_publish()
                && reviewed
                    .name_to_type()
                    .is_none_or(|name| Self::input_text(&self.confirm_input, cx) == name)
        })
    }

    fn run_publish(&mut self, cx: &mut Context<Self>) {
        if !self.is_publish_confirmed(cx) {
            return;
        }
        let Some(reviewed) = self.reviewed.clone() else {
            return;
        };
        let ReviewedTarget::Database {
            profile,
            database,
            mode,
        } = reviewed.target
        else {
            return;
        };
        // The production unlock can run out while the plan is being read.
        if let Some(reason) = (self.write_refusal)(&profile, cx) {
            self.refuse(reason, cx);
            return;
        }
        let destructive_confirmed = reviewed.plan.is_destructive();
        let done_name = database.clone();
        self.start(
            JobKind::Publish,
            move |service, cancel, mut progress| async move {
                let request = PublishRequest {
                    package: &reviewed.package,
                    target: DatabaseRef {
                        profile: &profile,
                        database: &database,
                    },
                    mode,
                    options: &reviewed.options,
                    excluded: reviewed.excluded.as_deref(),
                    reviewed: Some(&reviewed.plan),
                    destructive_confirmed,
                };
                let what = format!("publish of a DACPAC to {database}");
                admit(&profile, &what).await?;
                let done = service
                    .publish(request, &cancel, &mut |step| progress.push(step))
                    .await;
                if done.is_err() {
                    crate::app::production_rules::change_failed(&profile, None, &what).await;
                }
                done
            },
            move |this, result: PublishResult, cx| {
                let message = crate::localization::format(
                    if result.created_database {
                        "explorer.dacpac.published_new"
                    } else {
                        "explorer.dacpac.published_update"
                    },
                    &[("database", done_name)],
                );
                this.show_page(Page::Published);
                this.reviewed = None;
                this.published = Some(result);
                this.explorer_stale = true;
                cx.emit(ToolDialogEvent::Status {
                    level: StatusLevel::Success,
                    message,
                });
            },
            cx,
        );
    }

    fn copy_script(&mut self, cx: &mut Context<Self>) {
        let Some(reviewed) = &self.reviewed else {
            return;
        };
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(model::full_script(
            &reviewed.plan,
        )));
        cx.emit(ToolDialogEvent::Status {
            level: StatusLevel::Success,
            message: crate::localization::text("explorer.dacpac.script_copied"),
        });
    }

    /// The system's save dialog asks before replacing a file.
    fn save_script(&mut self, cx: &mut Context<Self>) {
        let Some(reviewed) = &self.reviewed else {
            return;
        };
        let script = model::full_script(&reviewed.plan);
        let chosen =
            cx.prompt_for_new_path(&export_directory(), Some(&reviewed.script_file_name()));
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(path))) = chosen.await else {
                return;
            };
            let target = path.clone();
            let written = cx
                .background_spawn(async move { std::fs::write(&target, script) })
                .await;
            this.update(cx, |_, cx| {
                cx.emit(match written {
                    Ok(()) => ToolDialogEvent::Status {
                        level: StatusLevel::Success,
                        message: crate::localization::format(
                            "explorer.dacpac.script_saved",
                            &[("file", setup::display_path(&path))],
                        ),
                    },
                    Err(error) => ToolDialogEvent::Status {
                        level: StatusLevel::Error,
                        message: crate::localization::format(
                            "explorer.dacpac.script_save_failed",
                            &[("error", error)],
                        ),
                    },
                });
            })
            .ok();
        })
        .detach();
    }

    fn choose_path(&mut self, field: PathField, cx: &mut Context<Self>) {
        let chosen = if field == PathField::Output {
            let name = std::format!(
                "{}.{}",
                model::safe_file_name(self.database.as_deref().unwrap_or_default()),
                self.mode.output_extension()
            );
            let path = cx.prompt_for_new_path(&export_directory(), Some(&name));
            cx.background_spawn(async move { path.await.ok()?.ok()? })
        } else {
            let paths = cx.prompt_for_paths(gpui::PathPromptOptions {
                files: true,
                directories: false,
                multiple: false,
                prompt: None,
            });
            cx.background_spawn(async move { paths.await.ok()?.ok()??.into_iter().next() })
        };
        cx.spawn(async move |this, cx| {
            let Some(path) = chosen.await else {
                return;
            };
            this.update(cx, |this, cx| {
                match field {
                    PathField::Output => {
                        let extension = this.mode.output_extension();
                        let path = model::with_extension(&path.to_string_lossy(), extension);
                        this.pending_paths.push((field, path));
                    }
                    PathField::PublishProfile => this.open_publish_profile(&path, cx),
                    _ => this.pending_paths.push((field, path)),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn go_back(&mut self, to: Page, cx: &mut Context<Self>) {
        if to == Page::Plan
            && let Some(reviewed) = self.reviewed.clone()
        {
            self.show_plan(reviewed, cx);
        } else if to == Page::Differences && self.comparison.is_some() {
            self.show_page(to);
            self.rebuild_differences(&[], cx);
        } else {
            self.show_page(to);
        }
        cx.notify();
    }

    /// Moves a finished package on to another tab's form.
    fn use_package(&mut self, mode: Mode, cx: &mut Context<Self>) {
        if let Some((path, ..)) = &self.package {
            self.pending_paths.push((PathField::Package, path.clone()));
        }
        self.set_mode(mode, cx);
    }
}

impl gpui::Focusable for DacpacDialog {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// Where "Save as" starts: Settings ▸ DACPAC, else the app's export folder.
fn export_directory() -> PathBuf {
    sqlly_services::dacpac::components::DacpacSettings::load()
        .export_folder()
        .unwrap_or_else(crate::results::default_export_directory)
}

impl Notice {
    fn from_error(error: &DacpacError) -> Self {
        let text = crate::localization::message(&error.message);
        // Lines the sentence already quotes add nothing.
        let details = error
            .details
            .iter()
            .filter(|line| !text.contains(line.as_str()))
            .cloned()
            .collect();
        Self { text, details }
    }
}

/// Hands a worker's progress to the window.
struct Progress(Arc<Mutex<JobLog>>);

impl Progress {
    fn push(&mut self, step: DacpacProgress) {
        let Ok(mut log) = self.0.lock() else { return };
        log.changed = true;
        match step {
            DacpacProgress::Phase(phase) => log.phase = phase,
            DacpacProgress::Log { severity, text } => {
                if log.lines.len() == MAX_LOG_LINES {
                    log.lines.pop_front();
                }
                log.lines.push_back((severity, text));
            }
        }
    }
}

/// Before DacFx changes `profile`'s server, by a connection of its own.
async fn admit(profile: &ConnectionProfile, what: &str) -> Result<(), DacpacError> {
    crate::app::production_rules::admit_change(profile, None, what)
        .await
        .map_err(|message| DacpacError {
            kind: DacpacErrorKind::Failed,
            message,
            details: Vec::new(),
            changes_started: false,
        })
}

/// SQL Server connections this computer can reach by itself.
fn is_usable(profile: &ConnectionProfile) -> bool {
    profile.database_type.connection_kind() == ConnectionKind::Tds
        && !matches!(profile.route, ConnectionRoute::ViaRelay { .. })
        && profile.provenance != ConnectionProvenance::Proxied
}
