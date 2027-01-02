//! Typed DACPAC operations over a saved connection.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::de::DeserializeOwned;
use sqlly_core::DisplayMessage;
use sqlly_core::connection::{
    AuthenticationType, ConnectionProfile, ConnectionProvenance, ConnectionRoute,
};
use sqlly_lang::sqlmodel::ConnectionKind;

use super::error::{DacpacError, DacpacErrorKind, describe};
use super::host::{CancelFlag, DacHost, HostProcess};
use super::protocol::{
    BacpacExport, BacpacExportResult, BacpacImport, BacpacImportResult, ComparisonResult,
    DeployOptions, Endpoint, Event, Extract, ExtractResult, MessageSeverity, Operation,
    PackageInfo, PlanResult, PublishResult, Request,
};

/// How long a cancelled helper gets before it is killed. A publish has a
/// transaction to roll back; everything else only reads.
const READ_GRACE: Duration = Duration::from_secs(15);
const PUBLISH_GRACE: Duration = Duration::from_secs(120);

/// SQL Server's limit for an identifier.
const MAX_DATABASE_NAME: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DacpacProgress {
    /// What DacFx is doing now, in its own words.
    Phase(String),
    Log {
        severity: MessageSeverity,
        text: String,
    },
}

/// A database on a saved connection.
#[derive(Clone, Copy)]
pub struct DatabaseRef<'a> {
    pub profile: &'a ConnectionProfile,
    pub database: &'a str,
}

/// Refuses a deployment to a connection that allows SELECT only or needs
/// approved change requests.
fn ensure_direct_writes(profile: &ConnectionProfile) -> Result<(), DacpacError> {
    match crate::approved_changes::direct_write_refusal(profile) {
        Some(message) => Err(DacpacError::new(DacpacErrorKind::Permission, message)),
        None => Ok(()),
    }
}

/// What a package is compared with.
pub enum ComparisonTarget<'a> {
    Database(DatabaseRef<'a>),
    Package(&'a Path),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetMode {
    /// The database must not exist yet.
    CreateNew,
    /// The database must exist.
    UpdateExisting,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractOptions {
    pub output: PathBuf,
    /// The user agreed to replace an existing file.
    pub overwrite: bool,
    /// Empty uses the database name.
    pub application_name: String,
    pub application_version: String,
    pub description: String,
    pub include_permissions: bool,
    pub include_login_mappings: bool,
    pub include_extended_properties: bool,
    /// Also take the logins, linked servers and other server objects the
    /// database refers to.
    pub include_server_objects: bool,
    pub verify: bool,
    /// Which tables' rows the package stores, if any. Meant for small
    /// reference tables; a whole database with its rows is a BACPAC.
    pub table_rows: TableRows,
}

/// The rows a package carries along with the schema.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum TableRows {
    #[default]
    None,
    All,
    /// `schema.table` names; a bracketed part keeps its dots and commas.
    Only(Vec<String>),
}

impl ExtractOptions {
    pub fn to_file(output: PathBuf) -> Self {
        Self {
            output,
            overwrite: false,
            application_name: String::new(),
            application_version: "1.0.0.0".into(),
            description: String::new(),
            include_permissions: false,
            include_login_mappings: false,
            include_extended_properties: true,
            include_server_objects: false,
            verify: true,
            table_rows: TableRows::None,
        }
    }
}

/// What goes into a BACPAC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BacpacExportOptions {
    pub output: PathBuf,
    /// The user agreed to replace an existing file.
    pub overwrite: bool,
    /// `schema.table` names whose rows are exported; empty means every table.
    /// The schema of every object is exported either way.
    pub tables: Vec<String>,
    /// Check the schema can be read back before the file is kept.
    pub verify: bool,
}

impl BacpacExportOptions {
    pub fn to_file(output: PathBuf) -> Self {
        Self {
            output,
            overwrite: false,
            tables: Vec::new(),
            verify: true,
        }
    }
}

/// How a BACPAC is loaded into its new database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BacpacImportOptions {
    /// Disable nonclustered indexes while rows load, rebuilding them after:
    /// faster for large tables, and DacFx's default.
    pub disable_indexes_while_loading: bool,
}

impl Default for BacpacImportOptions {
    fn default() -> Self {
        Self {
            disable_indexes_while_loading: true,
        }
    }
}

pub struct PublishRequest<'a> {
    pub package: &'a Path,
    pub target: DatabaseRef<'a>,
    pub mode: TargetMode,
    pub options: &'a DeployOptions,
    /// Publish only the changes left after leaving these out (difference keys
    /// from [`DacpacService::compare`]); `None` publishes every change. Must
    /// match what the reviewed plan was made with.
    pub excluded: Option<&'a [String]>,
    /// The plan the user reviewed; required to change an existing database.
    pub reviewed: Option<&'a PlanResult>,
    /// The user explicitly accepted the plan's destructive changes.
    pub destructive_confirmed: bool,
}

#[derive(Clone)]
pub struct DacpacService {
    host: Arc<dyn DacHost>,
    /// How long a cancelled publish or import may take to stop (Settings ▸ DACPAC).
    publish_grace: Duration,
}

impl DacpacService {
    /// Uses the helper shipped with the app, as Settings ▸ DACPAC configures it.
    /// Fails with `ComponentsNotInstalled` until Microsoft's parts are downloaded.
    pub fn bundled() -> Result<Self, DacpacError> {
        Self::configured(&super::components::DacpacSettings::load())
    }

    pub fn configured(settings: &super::components::DacpacSettings) -> Result<Self, DacpacError> {
        let mut service = Self::with_host(Arc::new(HostProcess::configured(settings)?));
        service.publish_grace = settings.publish_grace();
        Ok(service)
    }

    pub fn with_host(host: Arc<dyn DacHost>) -> Self {
        Self {
            host,
            publish_grace: PUBLISH_GRACE,
        }
    }

    /// Checks that a file is a sound DACPAC or BACPAC and lists what is in it.
    pub async fn inspect(
        &self,
        package: &Path,
        cancel: &CancelFlag,
    ) -> Result<PackageInfo, DacpacError> {
        let mut request = Request::new(Operation::Inspect);
        request.package = Some(existing_package(package)?);
        self.run(request, cancel, READ_GRACE, &mut |_| {}).await
    }

    /// Writes a database's schema to a new DACPAC. Table rows are not included.
    pub async fn extract(
        &self,
        source: DatabaseRef<'_>,
        options: &ExtractOptions,
        cancel: &CancelFlag,
        progress: &mut (dyn FnMut(DacpacProgress) + Send),
    ) -> Result<ExtractResult, DacpacError> {
        let output = check_output(&options.output, "dacpac", options.overwrite)?;
        check_version(&options.application_version)?;
        let working_file = output.with_file_name(format!(
            ".sqlly-{}.partial.dacpac",
            uuid::Uuid::new_v4().simple()
        ));
        let mut request = Request::new(Operation::Extract);
        request.database = Some(endpoint(source).await?);
        request.extract = Some(Extract {
            output,
            working_file: working_file.clone(),
            overwrite: options.overwrite,
            application_name: options.application_name.trim().to_string(),
            application_version: options.application_version.trim().to_string(),
            description: Some(options.description.trim().to_string()).filter(|d| !d.is_empty()),
            ignore_permissions: !options.include_permissions,
            ignore_user_login_mappings: !options.include_login_mappings,
            ignore_extended_properties: !options.include_extended_properties,
            application_scoped_objects_only: !options.include_server_objects,
            verify: options.verify,
            all_table_data: options.table_rows == TableRows::All,
            tables: match &options.table_rows {
                TableRows::Only(tables) => trimmed_names(tables),
                TableRows::None | TableRows::All => Vec::new(),
            },
        });
        let result = self.run(request, cancel, READ_GRACE, progress).await;
        // Only a killed helper leaves it behind.
        let _ = tokio::fs::remove_file(&working_file).await;
        result
    }

    /// Writes a database's schema and table rows to a new BACPAC. The rows are
    /// read table by table while the database stays online, so they are only
    /// consistent with each other if nobody writes meanwhile.
    pub async fn export_bacpac(
        &self,
        source: DatabaseRef<'_>,
        options: &BacpacExportOptions,
        cancel: &CancelFlag,
        progress: &mut (dyn FnMut(DacpacProgress) + Send),
    ) -> Result<BacpacExportResult, DacpacError> {
        let output = check_output(&options.output, "bacpac", options.overwrite)?;
        let stem = format!(".sqlly-{}", uuid::Uuid::new_v4().simple());
        let working_file = output.with_file_name(format!("{stem}.partial.bacpac"));
        let working_folder = output.with_file_name(format!("{stem}.rows"));
        let mut request = Request::new(Operation::ExportBacpac);
        request.database = Some(endpoint(source).await?);
        request.export = Some(BacpacExport {
            output,
            working_file: working_file.clone(),
            working_folder: working_folder.clone(),
            overwrite: options.overwrite,
            tables: trimmed_names(&options.tables),
            verify: options.verify,
        });
        let result = self.run(request, cancel, READ_GRACE, progress).await;
        // Only a killed helper leaves these behind.
        let _ = tokio::fs::remove_file(&working_file).await;
        let _ = tokio::fs::remove_dir_all(&working_folder).await;
        result
    }

    /// Creates `target` and loads a BACPAC's schema and rows into it. The
    /// database must not exist; if the import fails or is cancelled the
    /// helper removes the database it created.
    pub async fn import_bacpac(
        &self,
        package: &Path,
        target: DatabaseRef<'_>,
        options: &BacpacImportOptions,
        cancel: &CancelFlag,
        progress: &mut (dyn FnMut(DacpacProgress) + Send),
    ) -> Result<BacpacImportResult, DacpacError> {
        ensure_direct_writes(target.profile)?;
        validate_database_name(target.database)?;
        let mut request = Request::new(Operation::ImportBacpac);
        request.package = Some(existing_package(package)?);
        request.database = Some(endpoint(target).await?);
        request.create_database = true;
        request.import = Some(BacpacImport {
            disable_indexes_while_loading: options.disable_indexes_while_loading,
        });
        self.run(request, cancel, self.publish_grace, progress)
            .await
    }

    /// Lists every difference between a package and a database or package.
    pub async fn compare(
        &self,
        source: &Path,
        target: ComparisonTarget<'_>,
        options: &DeployOptions,
        cancel: &CancelFlag,
        progress: &mut (dyn FnMut(DacpacProgress) + Send),
    ) -> Result<ComparisonResult, DacpacError> {
        let mut request = Request::new(Operation::Compare);
        request.package = Some(existing_package(source)?);
        match target {
            ComparisonTarget::Database(target) => request.database = Some(endpoint(target).await?),
            ComparisonTarget::Package(path) => {
                request.target_package = Some(existing_package(path)?)
            }
        }
        request.deploy = Some(options.clone());
        self.run(request, cancel, READ_GRACE, progress).await
    }

    /// Works out the changes a publish would make, and their script, without
    /// making them. With `excluded`, only the changes left after leaving those
    /// differences out; the plan lists conflicts instead of a script when a
    /// kept change needs one of them.
    #[allow(clippy::too_many_arguments)]
    pub async fn plan(
        &self,
        package: &Path,
        target: DatabaseRef<'_>,
        mode: TargetMode,
        options: &DeployOptions,
        excluded: Option<&[String]>,
        cancel: &CancelFlag,
        progress: &mut (dyn FnMut(DacpacProgress) + Send),
    ) -> Result<PlanResult, DacpacError> {
        let mut request = self
            .deploy_request(Operation::Plan, package, target, mode, options)
            .await?;
        request.excluded = selection(excluded, mode)?;
        self.run(request, cancel, READ_GRACE, progress).await
    }

    /// The script that would turn the schema in `target` into the one in
    /// `package`, written for a database called `database`.
    #[allow(clippy::too_many_arguments)]
    pub async fn plan_between_packages(
        &self,
        package: &Path,
        target: &Path,
        database: &str,
        options: &DeployOptions,
        excluded: Option<&[String]>,
        cancel: &CancelFlag,
        progress: &mut (dyn FnMut(DacpacProgress) + Send),
    ) -> Result<PlanResult, DacpacError> {
        validate_database_name(database)?;
        let mut request = Request::new(Operation::Plan);
        request.excluded = selection(excluded, TargetMode::UpdateExisting)?;
        request.package = Some(existing_package(package)?);
        request.target_package = Some(existing_package(target)?);
        request.script_database_name = Some(database.trim().to_string());
        request.deploy = Some(options.clone());
        self.run(request, cancel, READ_GRACE, progress).await
    }

    /// Applies a package. The helper plans again first and refuses if the
    /// result is not the reviewed plan, or is destructive and unconfirmed; the
    /// same two rules are checked here before anything starts.
    pub async fn publish(
        &self,
        publish: PublishRequest<'_>,
        cancel: &CancelFlag,
        progress: &mut (dyn FnMut(DacpacProgress) + Send),
    ) -> Result<PublishResult, DacpacError> {
        ensure_direct_writes(publish.target.profile)?;
        if publish.mode == TargetMode::UpdateExisting {
            let Some(plan) = publish.reviewed else {
                return Err(refuse(DacpacErrorKind::PlanChanged));
            };
            if plan.is_blocked() || plan.partial != publish.excluded.is_some() {
                return Err(refuse(DacpacErrorKind::PlanChanged));
            }
            if plan.is_destructive() && !publish.destructive_confirmed {
                return Err(refuse(DacpacErrorKind::DestructiveNotConfirmed));
            }
        }
        let mut request = self
            .deploy_request(
                Operation::Publish,
                publish.package,
                publish.target,
                publish.mode,
                publish.options,
            )
            .await?;
        request.reviewed_fingerprint = publish.reviewed.map(|plan| plan.fingerprint.clone());
        request.allow_destructive = publish.destructive_confirmed;
        request.excluded = selection(publish.excluded, publish.mode)?;
        self.run(request, cancel, self.publish_grace, progress)
            .await
    }

    async fn deploy_request(
        &self,
        operation: Operation,
        package: &Path,
        target: DatabaseRef<'_>,
        mode: TargetMode,
        options: &DeployOptions,
    ) -> Result<Request, DacpacError> {
        validate_database_name(target.database)?;
        let mut request = Request::new(operation);
        request.package = Some(existing_package(package)?);
        request.database = Some(endpoint(target).await?);
        request.deploy = Some(options.clone());
        request.create_database = mode == TargetMode::CreateNew;
        Ok(request)
    }

    async fn run<T: DeserializeOwned>(
        &self,
        request: Request,
        cancel: &CancelFlag,
        grace: Duration,
        progress: &mut (dyn FnMut(DacpacProgress) + Send),
    ) -> Result<T, DacpacError> {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(DacpacError::cancelled());
        }
        let operation = request.operation;
        let secrets = request
            .database
            .as_ref()
            .map(Endpoint::secrets)
            .unwrap_or_default();
        let line = serde_json::to_string(&request)
            .map_err(|_| DacpacError::component_failed("request"))?;
        drop(request);

        let mut outcome: Option<Result<serde_json::Value, DacpacError>> = None;
        let mut bad_line = false;
        let exit = self
            .host
            .run(
                &line,
                cancel,
                grace,
                &mut |line| match serde_json::from_str::<Event>(&line) {
                    Ok(Event::Progress { message }) => {
                        progress(DacpacProgress::Phase(redact(&message, &secrets)));
                    }
                    Ok(Event::Message { severity, text }) => progress(DacpacProgress::Log {
                        severity,
                        text: redact(&text, &secrets),
                    }),
                    Ok(Event::Result { result }) => outcome = Some(Ok(result)),
                    Ok(Event::Error {
                        kind,
                        message,
                        details,
                        changes_started,
                    }) => {
                        outcome = Some(Err(DacpacError {
                            kind,
                            message: describe(kind, &redact(&message, &secrets)),
                            details: details.iter().map(|d| redact(d, &secrets)).collect(),
                            changes_started,
                        }));
                    }
                    Err(_) => bad_line = true,
                },
            )
            .await?;

        let stderr = redact(&exit.stderr, &secrets);
        if !stderr.is_empty() {
            tracing::warn!(?operation, "dacfx helper: {stderr}");
        }
        match outcome {
            Some(Ok(value)) => serde_json::from_value(value)
                .map_err(|error| DacpacError::component_failed(error.to_string())),
            Some(Err(error)) => Err(error),
            // Killed while writing: how far it got is unknown.
            None if exit.killed => Err(DacpacError {
                changes_started: operation.writes_to_server(),
                ..DacpacError::cancelled()
            }),
            None => {
                let reason = if bad_line {
                    "unreadable output"
                } else {
                    crash_reason(&stderr).unwrap_or("it exited without a result")
                };
                Err(DacpacError {
                    changes_started: operation.writes_to_server(),
                    ..DacpacError::component_failed(reason)
                })
            }
        }
    }
}

/// The line that says why the helper died. When .NET itself gives up (on Linux
/// without the ICU libraries, for one) the reason follows a line that only
/// says it did.
fn crash_reason(stderr: &str) -> Option<&str> {
    stderr
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && *line != "Process terminated.")
}

/// The keys to leave out, for a plan or publish that may have chosen changes.
fn selection(
    excluded: Option<&[String]>,
    mode: TargetMode,
) -> Result<Option<Vec<String>>, DacpacError> {
    match excluded {
        None => Ok(None),
        Some(_) if mode == TargetMode::CreateNew => Err(DacpacError::new(
            DacpacErrorKind::InvalidRequest,
            DisplayMessage::new(
                "services.dacpac.selection_new_database",
                "A new database takes every object in the DACPAC; choosing changes applies to an existing database.",
            ),
        )),
        Some(keys) => Ok(Some(keys.to_vec())),
    }
}

fn refuse(kind: DacpacErrorKind) -> DacpacError {
    DacpacError::new(kind, describe(kind, ""))
}

/// Replaces secrets wherever they appear. Longest first, so a secret that
/// contains another is not left half visible.
pub(super) fn redact(text: &str, secrets: &[String]) -> String {
    let mut secrets: Vec<&String> = secrets.iter().collect();
    secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    secrets.into_iter().fold(text.to_string(), |text, secret| {
        text.replace(secret, "••••")
    })
}

/// Uses the same route, sign-in and TLS settings as the saved connection.
pub(super) async fn endpoint(target: DatabaseRef<'_>) -> Result<Endpoint, DacpacError> {
    let profile = target.profile;
    if target.database.trim().is_empty() {
        validate_database_name(target.database)?;
    }
    if profile.database_type.connection_kind() != ConnectionKind::Tds {
        return Err(unsupported(
            "services.dacpac.sql_server_only",
            "DACPAC files work only with SQL Server and Azure SQL connections.",
        ));
    }
    if matches!(profile.route, ConnectionRoute::ViaRelay { .. })
        || profile.provenance == ConnectionProvenance::Proxied
    {
        return Err(unsupported(
            "services.dacpac.relay_unsupported",
            "DACPAC operations need a direct connection; this one is reached through a relay.",
        ));
    }
    let ready = sqlly_core::external_secret::ready(profile).await?;
    let profile = ready.as_ref();
    let (user, password, access_token) = match &profile.authentication {
        AuthenticationType::SqlLogin {
            username,
            secret_ref,
        } => (
            Some(sqlly_engines::tds::azure_sql_login(
                profile.server.trim(),
                username,
            )),
            Some(secret_ref.resolve()?),
            None,
        ),
        AuthenticationType::EntraDeviceCode | AuthenticationType::EntraBrowser => {
            let token = profile.runtime_entra_access_token.clone().ok_or_else(|| {
                DacpacError::new(
                    DacpacErrorKind::Login,
                    DisplayMessage::new(
                        "services.dacpac.entra_token_missing",
                        "Connect to the server first, so SQLLY can use your Microsoft Entra sign-in.",
                    ),
                )
            })?;
            (None, None, Some(token))
        }
        _ => {
            return Err(unsupported(
                "services.dacpac.authentication_unsupported",
                "DACPAC operations need SQL Server or Microsoft Entra sign-in.",
            ));
        }
    };
    let (host, port) = sqlly_engines::ssh::TunnelManager::global()
        .endpoint_for(profile)
        .await?;
    let server = profile.server.trim();
    Ok(Endpoint {
        // Through a tunnel the certificate still names the real server.
        host_name_in_certificate: (host != server && !server.is_empty())
            .then(|| server.to_string()),
        host,
        port,
        database: target.database.trim().to_string(),
        user,
        password,
        access_token,
        encrypt: profile.encrypt,
        trust_server_certificate: profile.trust_server_certificate && !profile.uses_strict_tds(),
        strict: profile.uses_strict_tds(),
        connect_timeout_seconds: profile.timeout_seconds.clamp(5, 300),
        application_name: profile.application_name.clone(),
    })
}

fn unsupported(key: &'static str, text: &str) -> DacpacError {
    DacpacError::new(
        DacpacErrorKind::UnsupportedConnection,
        DisplayMessage::new(key, text),
    )
}

/// A name SQL Server accepts, that cannot carry anything else into the
/// deployment script (DacFx substitutes it into `$(DatabaseName)` as text).
pub fn validate_database_name(name: &str) -> Result<(), DacpacError> {
    let name = name.trim();
    let problem = if name.is_empty() {
        DisplayMessage::new(
            "services.dacpac.database_name_missing",
            "Enter a database name.",
        )
    } else if name.encode_utf16().count() > MAX_DATABASE_NAME {
        DisplayMessage::new(
            "services.dacpac.database_name_too_long",
            "A database name can have at most 128 characters.",
        )
    } else if name
        .chars()
        .any(|c| c.is_control() || matches!(c, '"' | '\'' | '[' | ']' | '$' | '/' | '\\'))
    {
        DisplayMessage::new(
            "services.dacpac.database_name_characters",
            "A database name cannot contain quotes, brackets, slashes or $.",
        )
    } else {
        return Ok(());
    };
    Err(DacpacError::new(DacpacErrorKind::InvalidRequest, problem))
}

fn existing_package(path: &Path) -> Result<PathBuf, DacpacError> {
    let path = absolute(path)?;
    if !path.is_file() {
        let detail = path.display().to_string();
        return Err(DacpacError::new(
            DacpacErrorKind::FileNotFound,
            describe(DacpacErrorKind::FileNotFound, &detail),
        ));
    }
    Ok(path)
}

fn absolute(path: &Path) -> Result<PathBuf, DacpacError> {
    std::path::absolute(path).map_err(|error| {
        DacpacError::new(
            DacpacErrorKind::Io,
            describe(DacpacErrorKind::Io, &error.to_string()),
        )
    })
}

/// A new file to write, with the extension its kind needs.
fn check_output(output: &Path, extension: &str, overwrite: bool) -> Result<PathBuf, DacpacError> {
    let output = absolute(output)?;
    let detail = output.display().to_string();
    let named_right = output
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case(extension));
    if !named_right || output.is_dir() {
        return Err(DacpacError::new(
            DacpacErrorKind::InvalidRequest,
            DisplayMessage::new(
                "services.dacpac.output_extension",
                format!("Choose a file name that ends in .{extension}."),
            )
            .with_arg("extension", extension),
        ));
    }
    if !output.parent().is_some_and(Path::is_dir) {
        return Err(DacpacError::new(
            DacpacErrorKind::Io,
            DisplayMessage::new(
                "services.dacpac.output_folder_missing",
                format!("The folder for {detail} does not exist."),
            )
            .with_arg("path", detail),
        ));
    }
    if output.exists() && !overwrite {
        return Err(DacpacError::new(
            DacpacErrorKind::OutputExists,
            describe(DacpacErrorKind::OutputExists, &detail),
        ));
    }
    Ok(output)
}

fn check_version(version: &str) -> Result<(), DacpacError> {
    let version = version.trim();
    let parts: Vec<&str> = version.split('.').collect();
    if !(2..=4).contains(&parts.len()) || parts.iter().any(|part| part.parse::<u16>().is_err()) {
        return Err(DacpacError::new(
            DacpacErrorKind::InvalidRequest,
            DisplayMessage::new(
                "services.dacpac.version_invalid",
                "Enter a version such as 1.0.0.0.",
            ),
        ));
    }
    Ok(())
}

fn trimmed_names(names: &[String]) -> Vec<String> {
    names
        .iter()
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .collect()
}
