//! The open lake workspace: attach sources, pull extracts, run local SQL.
//!
//! Everything that leaves here for a grid has been through the masking
//! rules. An extract is masked before it is stored, so the values never reach
//! this machine's disk.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sqlly_ai::outbound::{Feature, NotSent, Verdict, admit};
use sqlly_core::{
    CellValue, ConnectionProfile, DatabaseType, DisplayMessage, MaskingOverrides, ResultColumn,
};
use sqlly_engines::duckdb::local_store::{
    CancelToken, LocalWorkspace, MaterializeRequest, SourceBatch, SourceInfo, WorkspaceQuota,
    WriteMode, validate_relation_name,
};
use tokio_util::sync::CancellationToken;

use super::browse::{self, Listing};
use super::extensions::{self, Extension, ExtensionStore};
use super::location::{Format, Location, scan};
use super::sign_in::{self, Credential, SignIn};
use super::translate::{Origin, Relation};
use super::{Extract, LakeError, Source, State};
use crate::audit_trail::rules::Rules;
use crate::audit_trail::store::Trail;
use crate::audit_trail::{AuditAction, AuditEntry};
use crate::masking::{
    MASKED, MaskingRules, columns_for_ai, columns_for_ai_of, identifiers, mask_error_values_on,
    should_mask_result,
};
use crate::notebook_security::workspace_keys::{KeyringWorkspaceKeys, WorkspaceKeyStore};
use crate::query::{QueryEvent, QueryExecutor};
use crate::tool_read::ToolTable;

const WORKSPACE_ID: &str = "workspace";
/// Rows of a result that are shown.
pub const SHOWN_ROWS: usize = 5_000;
const PREVIEW_ROWS: usize = 200;
/// Tokens live about an hour; a source is signed in again well before.
const SIGN_IN_AGE: Duration = Duration::from_secs(20 * 60);

/// The credential-store entry of a source's key.
pub fn secret_entry(source_id: &str) -> String {
    format!("lakehouse-{source_id}")
}

/// Rows ready to show.
#[derive(Debug, Clone, Default)]
pub struct Shown {
    pub table: ToolTable,
    /// Bytes read from files; `None` when DuckDB gave no figure.
    pub bytes_read: Option<u64>,
    /// Columns whose values were hidden.
    pub masked: Vec<String>,
}

pub struct PullRequest {
    pub profile: ConnectionProfile,
    /// The production rules apply: the pull is recorded before it runs and
    /// held to their row limit.
    pub production: bool,
    pub name: String,
    pub sql: String,
    pub max_rows: u64,
}

#[derive(Debug, Clone)]
pub struct Pulled {
    pub extract: Extract,
    /// Bytes the warehouse says it scanned; `None` when it did not say.
    pub bytes_scanned: Option<u64>,
}

#[derive(Clone)]
pub struct Session {
    workspace: Arc<LocalWorkspace>,
    extensions: ExtensionStore,
    keys: Arc<dyn WorkspaceKeyStore>,
    /// Off in the Mac App Store edition, which may not load downloaded code.
    extensions_allowed: bool,
    signed_in: Arc<Mutex<HashMap<String, Instant>>>,
    trail: Trail,
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, LakeError> + Send + 'static,
) -> Result<T, LakeError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(LakeError::other)?
}

/// Pass a cancel on to DuckDB until the guard drops.
struct Forward(tokio::task::JoinHandle<()>);

impl Forward {
    fn new(from: &CancellationToken) -> (CancelToken, Self) {
        let to = CancelToken::new();
        let (from, other) = (from.clone(), to.clone());
        let task = tokio::spawn(async move {
            from.cancelled().await;
            other.cancel();
        });
        (to, Self(task))
    }
}

impl Drop for Forward {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Ask the offline switch before a credential is fetched for cloud storage.
/// DuckDB reads the files itself, so this is where its reads are stopped.
fn permit_storage(location: &Location) -> Result<(), LakeError> {
    let place = match location {
        Location::Local { .. } => return Ok(()),
        // Not a host: the source may name another store than AWS.
        Location::S3 { bucket, .. } => format!("s3://{bucket}"),
        Location::Gcs { .. } => "storage.googleapis.com".to_string(),
        Location::Azure { account, .. } => format!("{account}.blob.core.windows.net"),
    };
    match admit(Feature::CloudStorage, &place) {
        Verdict::Block => Err(LakeError::other(NotSent::Offline)),
        Verdict::Send | Verdict::SendLocal => Ok(()),
    }
}

impl Session {
    pub async fn open(root: PathBuf, extensions_allowed: bool) -> Result<Self, LakeError> {
        Self::open_with(
            root,
            extensions_allowed,
            Arc::new(KeyringWorkspaceKeys::default()),
        )
        .await
    }

    async fn open_with(
        root: PathBuf,
        extensions_allowed: bool,
        keys: Arc<dyn WorkspaceKeyStore>,
    ) -> Result<Self, LakeError> {
        blocking(move || {
            let workspace =
                LocalWorkspace::open_lake(WORKSPACE_ID, &root, WorkspaceQuota::default())?;
            let extensions = ExtensionStore::new(&root, workspace.engine_build()?)?;
            Ok(Self {
                workspace: Arc::new(workspace),
                extensions,
                keys,
                extensions_allowed,
                signed_in: Arc::default(),
                trail: Trail::default_location(),
            })
        })
        .await
    }

    pub fn extensions(&self) -> &ExtensionStore {
        &self.extensions
    }

    /// Bytes the workspace takes on disk.
    pub fn disk_usage(&self) -> u64 {
        self.workspace.disk_usage()
    }

    /// Keep a typed key in the OS credential store.
    pub async fn store_secret(&self, source_id: &str, secret: String) -> Result<(), LakeError> {
        let (keys, entry) = (self.keys.clone(), secret_entry(source_id));
        blocking(move || {
            keys.store(&entry, &secret)
                .map_err(|e| LakeError::Message(e.message()))
        })
        .await
    }

    pub async fn forget_secret(&self, source_id: &str) -> Result<(), LakeError> {
        let (keys, entry) = (self.keys.clone(), secret_entry(source_id));
        blocking(move || {
            keys.remove(&entry)
                .map_err(|e| LakeError::Message(e.message()))
        })
        .await
    }

    async fn credential(
        &self,
        source_id: &str,
        sign_in: &SignIn,
        azure_token: Option<String>,
    ) -> Result<Credential, LakeError> {
        sign_in::resolve(
            sign_in,
            &secret_entry(source_id),
            self.keys.as_ref(),
            azure_token,
        )
        .await
    }

    pub async fn browse(
        &self,
        folder: &Location,
        source_id: &str,
        sign_in: &SignIn,
        azure_token: Option<String>,
    ) -> Result<Listing, LakeError> {
        permit_storage(folder)?;
        let credential = self.credential(source_id, sign_in, azure_token).await?;
        browse::list(folder, &credential).await
    }

    /// The extensions `source` still needs, in the order to fetch them.
    fn check_extensions(&self, source: &Source) -> Result<Vec<Extension>, LakeError> {
        let needed = extensions::needed(&source.location, source.format);
        if needed.is_empty() {
            return Ok(needed);
        }
        if !self.extensions_allowed {
            return Err(LakeError::Message(DisplayMessage::new(
                "workbench.lakehouse.edition_local_only",
                "The Mac App Store edition reads Parquet, CSV and JSON files on this Mac only. Apple does not allow it to download the DuckDB extensions for cloud storage, Iceberg and Delta.",
            )));
        }
        let missing = self.extensions.missing(&needed);
        if missing.is_empty() {
            Ok(needed)
        } else {
            Err(LakeError::ExtensionsNeeded(missing))
        }
    }

    /// Sign `source` in and make its view, unless that was done just now. An
    /// Iceberg table is looked up each time: its newest metadata file moves
    /// with every commit.
    pub async fn connect(
        &self,
        source: &Source,
        azure_token: Option<String>,
        cancel: &CancellationToken,
    ) -> Result<(), LakeError> {
        permit_storage(&source.location)?;
        let recent = self
            .signed_in
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&source.id)
            .is_some_and(|at| at.elapsed() < SIGN_IN_AGE);
        if recent && source.format != Format::Iceberg {
            return Ok(());
        }
        let needed = self.check_extensions(source)?;
        let credential = self
            .credential(&source.id, &source.sign_in, azure_token)
            .await?;
        let secrets = sign_in::secrets(&source.name, &source.location, &credential);
        let start = if source.format == Format::Iceberg {
            browse::iceberg_metadata(&source.location, &credential).await?
        } else {
            None
        };
        let view = scan(&source.location, source.format, start.as_deref());
        let (workspace, store) = (self.workspace.clone(), self.extensions.clone());
        let name = source.name.clone();
        let (token, _forward) = Forward::new(cancel);
        blocking(move || {
            for extension in needed {
                let file = store.verified(extension)?;
                workspace.load_extension(extension.name(), &file)?;
            }
            for secret in &secrets {
                workspace.set_secret(secret)?;
            }
            Ok(workspace.set_view(&name, &view, &token)?)
        })
        .await?;
        self.signed_in
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(source.id.clone(), Instant::now());
        Ok(())
    }

    pub async fn preview(
        &self,
        name: &str,
        rules: MaskingRules,
        cancel: &CancellationToken,
    ) -> Result<Shown, LakeError> {
        validate_relation_name(name)?;
        self.query(
            format!("SELECT * FROM \"{name}\" LIMIT {PREVIEW_ROWS}"),
            rules,
            cancel,
        )
        .await
    }

    /// Run a read-only statement on the workspace. Call
    /// [`connect`](Self::connect) for every source it names first.
    pub async fn query(
        &self,
        sql: String,
        rules: MaskingRules,
        cancel: &CancellationToken,
    ) -> Result<Shown, LakeError> {
        let workspace = self.workspace.clone();
        let (token, _forward) = Forward::new(cancel);
        blocking(move || {
            // Unknown columns count as sensitive ones.
            let sensitive = reads_files_directly(&sql)
                || workspace.column_names().map_or(true, |names| {
                    names.iter().any(|name| {
                        should_mask_result(&rules, &MaskingOverrides::default(), name, None, None)
                    })
                });
            let mut result = workspace
                .query_lake(&sql, SHOWN_ROWS, &token)
                .map_err(|e| {
                    let own = MaskingOverrides::default();
                    without_values(e.into(), DatabaseType::DuckDb, &rules, &own, &sql)
                })?;
            let set = result
                .sets
                .pop()
                .ok_or_else(|| LakeError::other("DuckDB"))?;
            let mut table = ToolTable {
                columns: set.columns,
                rows: set.rows,
                truncated: set.truncated,
            };
            let names: Vec<String> = table.columns.iter().map(|c| c.name.clone()).collect();
            let traced = columns_for_ai(&rules, &MaskingOverrides::default(), &sql, &names);
            let hidden = if sensitive {
                traced.hide(true)
            } else {
                traced.named
            };
            for row in &mut table.rows {
                hide(row, &hidden);
            }
            Ok(Shown {
                masked: hidden_names(&names, &hidden),
                table,
                bytes_read: result.bytes_read,
            })
        })
        .await
    }

    /// Run `request.sql` on its connection and keep the rows here, masked.
    pub async fn pull(
        &self,
        executor: Arc<dyn QueryExecutor>,
        request: PullRequest,
        rules: MaskingRules,
        cancel: &CancellationToken,
    ) -> Result<Pulled, LakeError> {
        let PullRequest {
            profile,
            production,
            name,
            sql,
            max_rows,
        } = request;
        validate_relation_name(&name)?;
        let verdict =
            sqlly_intel::query::safety::classify_select_only_for(profile.database_type, &sql);
        if !verdict.select_only {
            let reason = verdict.reason.unwrap_or_default();
            return Err(LakeError::Message(
                DisplayMessage::new(
                    "workbench.lakehouse.pull_not_read",
                    format!("A pull only reads. {reason}"),
                )
                .with_arg("reason", reason),
            ));
        }
        if !sqlly_intel::query::safety::is_single_statement_for(profile.database_type, &sql) {
            return Err(LakeError::Message(DisplayMessage::new(
                "workbench.lakehouse.pull_one_query",
                "A pull takes one query at a time.",
            )));
        }
        let max_rows = self
            .admit(&profile, production, &name, &sql)
            .await?
            .map_or(max_rows, |most| max_rows.min(most));
        let engine = profile.database_type;
        let plain =
            |error: LakeError| without_values(error, engine, &rules, &profile.masking, &sql);
        // Exact: a value the driver cannot read ends the pull instead of being
        // kept as a text that says so.
        let mut handle = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(LakeError::Cancelled),
            handle = executor.execute_exact_values(&profile, None, &sql, 1_000) => {
                handle.map_err(|e| plain(LakeError::Message(e.message())))?
            }
        };

        // The columns come first; the table is made from them.
        let mut bytes_scanned = None;
        let mut columns = loop {
            match next_event(&mut handle.events, cancel).await {
                Step::Event(QueryEvent::ResultSet { index: 0, columns }) => break columns,
                Step::Event(QueryEvent::Error { message }) => {
                    return Err(plain(LakeError::other(message)));
                }
                Step::Event(QueryEvent::Completed { .. }) => {
                    return Err(LakeError::Message(DisplayMessage::new(
                        "workbench.lakehouse.pull_no_rows",
                        "This SQL returned no table to keep.",
                    )));
                }
                Step::Event(QueryEvent::Cancelled) | Step::Stopped => {
                    let _ = executor.cancel(&handle.task_id).await;
                    return Err(LakeError::Cancelled);
                }
                Step::Event(QueryEvent::ServerStatistics { statistics }) => {
                    bytes_scanned = statistics.bytes_scanned.or(bytes_scanned);
                }
                Step::Event(_) => {}
                Step::Closed => return Err(ended_early()),
            }
        };
        let names: Vec<String> = columns.iter().map(|c| c.name.clone()).collect();
        let hidden =
            columns_for_ai_of(Some(engine), &rules, &profile.masking, &sql, &names).hide(true);
        for (column, hide) in columns.iter_mut().zip(&hidden) {
            if *hide {
                *column = ResultColumn {
                    name: column.name.clone(),
                    data_type: "varchar".to_string(),
                    nullable: true,
                };
            }
        }

        let mut source = SourceInfo::from_profile(&profile);
        source.sql_hash = Some(crate::local_analytics::source_sql_hash(&sql));
        let (tx, mut rx) = tokio::sync::mpsc::channel::<SourceBatch>(8);
        let (token, _forward) = Forward::new(cancel);
        let workspace = self.workspace.clone();
        let relation = name.clone();
        let store = blocking(move || {
            let request = MaterializeRequest {
                relation: &relation,
                columns: &columns,
                source: &source,
                mode: WriteMode::Replace,
            };
            let batches = std::iter::from_fn(move || rx.blocking_recv());
            Ok(workspace.materialize(&request, batches, &token)?)
        });
        let pump = async {
            let mut left = usize::try_from(max_rows).unwrap_or(usize::MAX);
            let mut limited = false;
            let failure = loop {
                match next_event(&mut handle.events, cancel).await {
                    Step::Event(QueryEvent::Rows { index: 0, mut rows }) => {
                        let over = rows.len() > left;
                        rows.truncate(left);
                        left -= rows.len();
                        for row in &mut rows {
                            hide(row, &hidden);
                        }
                        // A closed channel means the store reached its size limit.
                        let full = tx.send(Ok(rows)).await.is_err();
                        if over || full {
                            limited = true;
                            let _ = executor.cancel(&handle.task_id).await;
                            break None;
                        }
                    }
                    // A driver that kept rows in a file instead of sending them.
                    Step::Event(
                        QueryEvent::SpillWindow { index: 0, .. }
                        | QueryEvent::RowsProgress { index: 0, .. },
                    ) => limited = true,
                    Step::Event(QueryEvent::ServerStatistics { statistics }) => {
                        bytes_scanned = statistics.bytes_scanned.or(bytes_scanned);
                    }
                    Step::Event(QueryEvent::Error { message }) => {
                        break Some(plain(LakeError::other(message)));
                    }
                    Step::Event(QueryEvent::TruncatedCells { index: 0, cells })
                        if !cells.is_empty() =>
                    {
                        let _ = executor.cancel(&handle.task_id).await;
                        break Some(LakeError::Message(DisplayMessage::new(
                            "workbench.lakehouse.pull_cut_value",
                            "The connection sent only the start of a long value. Nothing was kept.",
                        )));
                    }
                    Step::Event(QueryEvent::Completed { .. }) => break None,
                    Step::Event(QueryEvent::Cancelled) | Step::Stopped => {
                        let _ = executor.cancel(&handle.task_id).await;
                        break Some(LakeError::Cancelled);
                    }
                    Step::Event(_) => {}
                    Step::Closed => break Some(ended_early()),
                }
            };
            if failure.is_some() {
                // Makes the store roll back, so a broken pull leaves nothing.
                let _ = tx.send(Err(String::new())).await;
            }
            drop(tx);
            (failure, limited, bytes_scanned)
        };
        let (outcome, (failure, limited, bytes_scanned)) = tokio::join!(store, pump);
        if let Some(failure) = failure {
            return Err(failure);
        }
        let outcome = outcome?;
        Ok(Pulled {
            extract: Extract {
                name,
                profile_id: profile.id.0.to_string(),
                connection: profile.name.clone(),
                engine: profile.database_type,
                sql,
                rows: outcome.row_count,
                limited: limited || outcome.partial.is_some(),
                masked: hidden_names(&names, &hidden),
                pulled_at: chrono::Utc::now().to_rfc3339(),
            },
            bytes_scanned,
        })
    }

    /// Put a pull on record where the production rules ask for it, and give
    /// their row limit. A pull that cannot be recorded is not run.
    async fn admit(
        &self,
        profile: &ConnectionProfile,
        production: bool,
        name: &str,
        sql: &str,
    ) -> Result<Option<u64>, LakeError> {
        let trail = self.trail.clone();
        let entry = AuditEntry::new(AuditAction::Query)
            .on(profile)
            .sql(sql, profile.database_type)
            .subject(format!("pulled into the local extract {name}"));
        blocking(move || {
            let rules = Rules::load_from(&trail);
            if rules.records_statements(production) {
                trail.append(entry).map_err(|error| {
                    LakeError::Message(
                        DisplayMessage::new(
                            "workbench.audit_trail.not_run",
                            format!(
                                "Not run, because this statement could not be added to the audit log: {error}"
                            ),
                        )
                        .with_arg("error", error.to_string()),
                    )
                })?;
            }
            Ok(rules.row_limit_for(production))
        })
        .await
    }

    /// Drop the table or view `name` from the workspace, and the credential
    /// DuckDB was given for it.
    pub async fn remove(&self, name: &str) -> Result<(), LakeError> {
        let (workspace, name) = (self.workspace.clone(), name.to_string());
        blocking(move || {
            workspace.drop_relation(&name)?;
            for at in 0..sign_in::MAX_SECRETS {
                workspace.drop_secret(&sign_in::secret_name(&name, at))?;
            }
            Ok(())
        })
        .await?;
        // The others sign in again at their next query.
        self.signed_in
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        Ok(())
    }
}

/// `error` without the values it quotes from a masked column.
fn without_values(
    error: LakeError,
    engine: DatabaseType,
    rules: &MaskingRules,
    overrides: &MaskingOverrides,
    sql: &str,
) -> LakeError {
    let LakeError::Message(message) = &error else {
        return error;
    };
    let text = message.fallback();
    let mut masked = mask_error_values_on(engine, rules, overrides, sql, text);
    // DuckDB's CSV reader quotes the whole line it could not read, and a text
    // in it can go on in the next lines.
    if rules.enabled
        && let Some((before, _)) = masked.split_once(CSV_LINE)
    {
        masked = before.trim_end().to_string();
    }
    if masked == text {
        error
    } else {
        LakeError::other(masked)
    }
}

const CSV_LINE: &str = "Original Line:";

fn ended_early() -> LakeError {
    LakeError::Message(DisplayMessage::new(
        "workbench.lakehouse.pull_ended_early",
        "The connection closed before the last row. Nothing was kept.",
    ))
}

enum Step {
    Event(QueryEvent),
    Stopped,
    Closed,
}

async fn next_event(
    events: &mut tokio::sync::mpsc::Receiver<QueryEvent>,
    cancel: &CancellationToken,
) -> Step {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Step::Stopped,
        event = events.recv() => event.map_or(Step::Closed, Step::Event),
    }
}

/// Replace the hidden values of `row`, nulls too: which rows have a value is
/// also information.
fn hide(row: &mut [CellValue], hidden: &[bool]) {
    for (cell, hide) in row.iter_mut().zip(hidden) {
        if *hide {
            *cell = CellValue::String(MASKED.to_string());
        }
    }
}

fn hidden_names(names: &[String], hidden: &[bool]) -> Vec<String> {
    names
        .iter()
        .zip(hidden)
        .filter(|(_, hide)| **hide)
        .map(|(name, _)| name.clone())
        .collect()
}

/// Whether `sql` may read files without going through a source, whose columns
/// are known.
fn reads_files_directly(sql: &str) -> bool {
    let lower = sql.to_ascii_lowercase();
    [
        "://",
        ".parquet",
        ".csv",
        ".tsv",
        ".json",
        ".ndjson",
        "_scan",
        "read_",
        "query_table",
        "sniff_",
    ]
    .iter()
    .any(|mark| lower.contains(mark))
}

/// The sources `sql` names, which have to be connected before it runs.
pub fn sources_in(state: &State, sql: &str) -> Vec<Source> {
    let words = identifiers(sql);
    state
        .sources
        .iter()
        .filter(|source| words.iter().any(|w| w.eq_ignore_ascii_case(&source.name)))
        .cloned()
        .collect()
}

/// What each relation is for a translation to the connection `profile_id`.
pub fn relations_for(state: &State, profile_id: &str) -> Vec<Relation> {
    let sources = state.sources.iter().map(|source| Relation {
        name: source.name.clone(),
        origin: Origin::Files(source.warehouse_table.trim().to_string()),
    });
    let extracts = state.extracts.iter().map(|extract| Relation {
        name: extract.name.clone(),
        origin: if extract.profile_id == profile_id {
            Origin::Pulled {
                sql: extract.sql.clone(),
                limited: extract.limited,
                masked: !extract.masked.is_empty(),
            }
        } else {
            Origin::Elsewhere(extract.connection.clone())
        },
    });
    sources.chain(extracts).collect()
}

/// A source at `location`, with a new id and a free name.
pub fn new_source(state: &State, location: Location, format: Format, sign_in: SignIn) -> Source {
    Source {
        id: uuid::Uuid::new_v4().to_string(),
        name: state.free_name(&location.leaf()),
        location,
        format,
        sign_in,
        warehouse_table: String::new(),
    }
}

/// The source that already reads this bucket or container with another
/// sign-in. DuckDB finds a credential by the bucket's address alone, so one of
/// the two would be read with the key, or from the server, of the other.
pub fn other_sign_in<'a>(
    state: &'a State,
    location: &Location,
    sign_in: &SignIn,
) -> Option<&'a Source> {
    let scopes = location.scopes();
    state.sources.iter().find(|source| {
        source.sign_in != *sign_in && source.location.scopes().iter().any(|s| scopes.contains(s))
    })
}

#[cfg(test)]
mod tests;
