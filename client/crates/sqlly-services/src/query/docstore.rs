//! Document, wide-column and vector stores behind the ordinary query path:
//! opens the store a profile names, runs a script one statement at a time,
//! and lays documents out as rows.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{Map, Value};
use sqlly_core::{
    AuthenticationType, CellValue, ConnectionId, ConnectionProfile, DatabaseSummary, DatabaseType,
    DisplayMessage, EventBus, ResultColumn, RowSender, SecretRef, StudioError, StudioResult,
};
use sqlly_docstore::{Container, DocStore, Effect, Page, StoreError};
use sqlly_engines::driver::{QueryStreamer, SqlTransport};
use sqlly_lang::docstore::{CatalogRequest, mongo, statement_spans};
use tokio_util::sync::CancellationToken;

use super::producer::CancelSlot;

/// Documents one statement brings into a tab. Several stores bill what they
/// read, so a statement without a limit does not run to the end by itself.
pub const MAX_DOCUMENTS: usize = 10_000;
const PAGE: usize = 500;
/// Text of the documents of one statement, about, before paging stops.
const MAX_BYTES: usize = 64 * 1024 * 1024;
/// Pages one run asks for. A page can come back empty while the store reads
/// on, so counting documents alone could read, and bill, a whole table.
const MAX_PAGES: usize = 20;
/// Reads that stopped early and can be continued, over all connections.
const MAX_HELD: usize = 32;
/// How long MongoDB keeps a cursor nobody reads from. A read held longer
/// could not go on, and would keep its connections open for nothing.
const CURSOR_LIFE: std::time::Duration = std::time::Duration::from_secs(600);
/// Fields that get a column. Documents keyed by an id have no end of them.
pub const MAX_COLUMNS: usize = 400;
/// Fields times elements of one array up to which every list of a field has
/// an entry per element.
const MAX_ALIGNED: usize = 1_000_000;

/// The store a connection names, signed in with its stored credential.
pub async fn open(profile: &ConnectionProfile) -> StudioResult<Box<dyn DocStore>> {
    let password = password(profile)?;
    let password = password.as_deref();
    match profile.database_type {
        // Only this driver looks names up while it opens.
        DatabaseType::MongoDb => sqlly_docstore::mongo::open(profile, password).await,
        _ => open_unconnected(profile, password),
    }
    .map_err(studio_error)
}

/// The stores that connect with their first request.
fn open_unconnected(
    profile: &ConnectionProfile,
    password: Option<&str>,
) -> Result<Box<dyn DocStore>, StoreError> {
    match profile.database_type {
        DatabaseType::DynamoDb => sqlly_docstore::dynamodb::open(profile, password),
        DatabaseType::Firestore => sqlly_docstore::firestore::open(profile, password),
        DatabaseType::CosmosDb => sqlly_docstore::cosmos::open(profile, password),
        DatabaseType::Cassandra => sqlly_docstore::cassandra::open(profile, password),
        DatabaseType::Qdrant => sqlly_docstore::vector::qdrant::open(profile, password),
        DatabaseType::Pinecone => sqlly_docstore::vector::pinecone::open(profile, password),
        other => Err(StoreError::Failed(format!(
            "{} is not a document store that opens here",
            other.display_name()
        ))),
    }
}

/// Let the connection policy and the change review ask the stores' own
/// clients what reads.
pub fn install_reader() {
    sqlly_intel::query::safety::docstore::set_reader(only_reads);
}

/// Judged by a client that is opened for nothing else: it has a local address
/// and no credential, and judging sends nothing.
fn only_reads(db: DatabaseType, statement: &str) -> bool {
    let mut nowhere =
        ConnectionProfile::sql_login("", "127.0.0.1", "", SecretRef::empty_in_memory());
    nowhere.database_type = db;
    if db == DatabaseType::Firestore {
        nowhere.database = Some("none".to_string());
    }
    open_unconnected(&nowhere, None).is_ok_and(|store| store.effect(statement) == Effect::Read)
}

fn password(profile: &ConnectionProfile) -> StudioResult<Option<String>> {
    match &profile.authentication {
        AuthenticationType::SqlLogin { secret_ref, .. } => {
            if secret_ref.is_empty_in_memory() {
                return Ok(None);
            }
            Ok(Some(secret_ref.resolve()?).filter(|p| !p.is_empty()))
        }
        _ => Ok(None),
    }
}

/// Whether the connection's policy lets a statement change anything. There is
/// no transaction to roll back on these stores, so the rollback wrap refuses
/// changes as well.
pub fn allows_writes(profile: &ConnectionProfile) -> bool {
    !(profile.selects_only() || profile.enforces_read_only() || profile.auto_wrap_rollback)
}

pub fn studio_error(error: StoreError) -> StudioError {
    match error {
        StoreError::SignIn(text) => StudioError::Authentication(text),
        StoreError::NotAllowed(text) => StudioError::PermissionDenied(text),
        StoreError::NotFound(text) => StudioError::ObjectNotFound(text),
        StoreError::Cancelled => StudioError::QueryCancelled,
        StoreError::Throttled(text) => StudioError::QueryExecution(format!(
            "the service is limiting requests, try again later: {text}"
        )),
        StoreError::Lost(text) | StoreError::Unclear(text) | StoreError::Failed(text) => {
            StudioError::QueryExecution(text)
        }
    }
}

/// A change that was sent, or was being sent, and nobody said what became of
/// it. These stores have no transaction that would end with the connection.
/// `None` when the error says that the change was not made.
fn maybe_applied(error: &StoreError, place: &str) -> Option<StudioError> {
    let detail = format!("{place}{error}");
    let message = match error {
        StoreError::Lost(_) => DisplayMessage::new(
            "services.query.errors.change_unknown",
            format!(
                "The connection was lost after the statement was sent, so it is not known whether it was carried out. It was not run again automatically. If it changes data, check the data before you run it again. {detail}"
            ),
        )
        .with_arg("detail", detail),
        StoreError::Unclear(_) | StoreError::Cancelled => DisplayMessage::new(
            "services.query.errors.change_unknown_after_error",
            format!(
                "An error occurred after the statement was sent. If it changes data, the change may have been carried out or may still be running. Check the data before you run it again. {detail}"
            ),
        )
        .with_arg("detail", detail),
        _ => return None,
    };
    Some(StudioError::QueryExecutionMessage(message))
}

/// Whether a container holds others, as a database does, rather than
/// documents.
pub fn holds_containers(kind: &str) -> bool {
    matches!(
        kind.to_ascii_lowercase().as_str(),
        "database" | "keyspace" | "namespace group"
    )
}

#[derive(Default)]
pub struct DocStoreTransport;

#[async_trait]
impl SqlTransport for DocStoreTransport {
    async fn test_connection(&self, profile: &ConnectionProfile) -> StudioResult<()> {
        let store = open(profile).await?;
        let cancel = CancellationToken::new();
        // Any answer proves the sign-in. A login that may only use its own
        // database is refused the list of all of them.
        match store.containers(None, &cancel).await {
            Err(StoreError::NotAllowed(_)) if named_container(profile).is_some() => store
                .containers(named_database(profile), &cancel)
                .await
                .map(|_| ()),
            other => other.map(|_| ()),
        }
        .map_err(studio_error)
    }

    async fn list_databases(
        &self,
        profile: &ConnectionProfile,
    ) -> StudioResult<Vec<DatabaseSummary>> {
        let store = open(profile).await?;
        let found = top_level(store.as_ref(), profile, &CancellationToken::new()).await?;
        Ok(found
            .into_iter()
            .filter(|c| holds_containers(&c.kind))
            .map(|c| DatabaseSummary {
                name: c.name,
                state: "ONLINE".to_string(),
                compatibility_level: None,
            })
            .collect())
    }

    async fn execute_query(
        &self,
        profile: &ConnectionProfile,
        sql: &str,
        events: &EventBus,
        rows_tx: Option<&RowSender>,
    ) -> StudioResult<()> {
        execute(profile, sql, events, rows_tx, &CancellationToken::new()).await
    }
}

fn named_database(profile: &ConnectionProfile) -> Option<&str> {
    profile.database.as_deref().filter(|name| !name.is_empty())
}

/// The top-level container the connection's database field names. DynamoDB
/// keeps its region there, and Qdrant nothing.
fn named_container(profile: &ConnectionProfile) -> Option<Container> {
    let kind = match profile.database_type {
        DatabaseType::DynamoDb | DatabaseType::Qdrant => return None,
        DatabaseType::Cassandra => "keyspace",
        DatabaseType::Pinecone => "index",
        _ => "database",
    };
    Some(Container {
        name: named_database(profile)?.to_string(),
        parent: None,
        kind: kind.to_string(),
    })
}

/// The top-level containers. A login that may not list them still sees the
/// one its connection names.
///
/// Firestore has one, under the text of the connection's own field: whoever
/// picks it puts the name back there, and it needs the project as well.
pub async fn top_level(
    store: &dyn DocStore,
    profile: &ConnectionProfile,
    cancel: &CancellationToken,
) -> StudioResult<Vec<Container>> {
    match store.containers(None, cancel).await {
        Err(StoreError::NotAllowed(text)) => named_container(profile)
            .map(|named| vec![named])
            .ok_or(StudioError::PermissionDenied(text)),
        Ok(found) if profile.database_type == DatabaseType::Firestore => {
            Ok(named_container(profile).map_or(found, |named| vec![named]))
        }
        other => other.map_err(studio_error),
    }
}

pub(super) async fn run(
    profile: &ConnectionProfile,
    text: &str,
    events: &EventBus,
    rows_tx: &RowSender,
    cancel_slot: &CancelSlot,
) -> StudioResult<Option<String>> {
    let cancel = CancellationToken::new();
    let hook = cancel.clone();
    *cancel_slot.lock().expect("cancel slot poisoned") = Some(Box::new(move || hook.cancel()));
    execute(profile, text, events, Some(rows_tx), &cancel)
        .await
        .map(|()| None)
}

async fn execute(
    profile: &ConnectionProfile,
    text: &str,
    events: &EventBus,
    rows_tx: Option<&RowSender>,
    cancel: &CancellationToken,
) -> StudioResult<()> {
    let request = CatalogRequest::parse(text);
    if let Some(CatalogRequest::Continue { handle, statement }) = &request {
        let source = held(profile, handle, statement)?;
        let mut streamer = QueryStreamer::begin(events, rows_tx)?;
        let read = collect(&source, profile.database_type, false, cancel)
            .await
            .map_err(studio_error)?;
        // Only now: a read that failed can be tried again.
        release(handle);
        show(&mut streamer, profile.database_type, source, read, cancel).await?;
        return streamer.finish().await;
    }
    let store: Arc<dyn DocStore> = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(StudioError::QueryCancelled),
        store = open(profile) => Arc::from(store?),
    };
    let mut streamer = QueryStreamer::begin(events, rows_tx)?;
    if let Some(request) = request {
        let (columns, rows) = answer(store.as_ref(), profile, &request, cancel).await?;
        streamer.begin_result_set(columns).await?;
        for row in rows {
            if !streamer.push_row(row).await? {
                break;
            }
        }
        return streamer.finish().await;
    }

    let writes = allows_writes(profile);
    let spans = statement_spans(profile.database_type, text);
    if spans.is_empty() {
        return Err(StudioError::InvalidInput("Empty query".to_string()));
    }
    let line = |start: usize| text[..start].matches('\n').count() + 1;
    // Refused as a whole, so that a script never stops half-way through its
    // changes because of the connection's policy.
    if !writes {
        for (start, end) in &spans {
            if store.effect(&text[*start..*end]) == Effect::Write {
                return Err(StudioError::PermissionDenied(format!(
                    "this connection is read-only, and the statement on line {} is not known to be a read",
                    line(*start)
                )));
            }
        }
    }
    let many = spans.len() > 1;
    let mut database = named_database(profile).map(str::to_string);
    for (start, end) in spans {
        let statement = &text[start..end];
        // The shell's `use` is ours to keep: a store has no session.
        if let Some(name) = use_database(profile.database_type, statement) {
            streamer.database_changed(name.clone())?;
            streamer.message(format!("Using database {name}"))?;
            database = Some(name);
            continue;
        }
        let source = Source {
            connection: profile.id,
            store: store.clone(),
            database: database.clone(),
            statement: statement.to_string(),
            next: None,
        };
        let read = match collect(&source, profile.database_type, writes, cancel).await {
            Ok(read) => read,
            Err(error) => {
                // What ran before this statement keeps its rows.
                streamer.close_result_set().await?;
                let place = if many {
                    format!("line {}: ", line(start))
                } else {
                    String::new()
                };
                let change = store.effect(statement) != Effect::Read;
                if let Some(unknown) = change.then(|| maybe_applied(&error, &place)).flatten() {
                    return Err(unknown);
                }
                return Err(match studio_error(error) {
                    StudioError::QueryExecution(text) => {
                        StudioError::QueryExecution(format!("{place}{text}"))
                    }
                    other => other,
                });
            }
        };
        if !show(&mut streamer, profile.database_type, source, read, cancel).await? {
            break;
        }
    }
    streamer.finish().await
}

/// Send what one statement read. `false` when the reader wants no more rows.
async fn show(
    streamer: &mut QueryStreamer<'_>,
    db: DatabaseType,
    source: Source,
    read: Read,
    cancel: &CancellationToken,
) -> StudioResult<bool> {
    if let Some((cost, unit)) = &read.cost {
        streamer.message(format!("Cost: {cost} {unit}"))?;
    }
    if read.more {
        let mut text = format!(
            "This is not the whole result: SQLly stopped after reading {} documents, and there may be more.",
            read.documents.len()
        );
        if let Some(next) = read.next {
            let statement = source.statement.clone();
            let handle = hold(Source {
                next: Some(next),
                ..source
            });
            if db == DatabaseType::MongoDb {
                let handle = handle.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(CURSOR_LIFE).await;
                    release(&handle);
                });
            }
            let request = CatalogRequest::Continue { handle, statement }.text();
            text.push_str(&format!(" To read on, run:\n{request}"));
        }
        streamer.message(text)?;
    }
    let table = tabulate(&read.documents);
    if table.left_out > 0 {
        streamer.message(format!(
            "{} more fields have no column here. Choose fields in the statement to see them.",
            table.left_out
        ))?;
    }
    if table.columns.is_empty() {
        streamer.statement_completed(0)?;
        return Ok(true);
    }
    streamer.begin_result_set(table.columns).await?;
    for row in table.rows {
        if cancel.is_cancelled() {
            return Err(StudioError::QueryCancelled);
        }
        if !streamer.push_row(row).await? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// A statement and how far it has been read.
#[derive(Clone)]
struct Source {
    connection: ConnectionId,
    store: Arc<dyn DocStore>,
    database: Option<String>,
    statement: String,
    next: Option<String>,
}

/// Oldest first. In memory only: a cursor can hold key values, so the user is
/// given a random name for it instead.
static HELD: Mutex<VecDeque<(String, Source)>> = Mutex::new(VecDeque::new());

fn hold(source: Source) -> String {
    let handle = uuid::Uuid::new_v4().simple().to_string();
    let mut held = HELD.lock().expect("held reads poisoned");
    if held.len() >= MAX_HELD {
        held.pop_front();
    }
    held.push_back((handle.clone(), source));
    handle
}

fn held(profile: &ConnectionProfile, handle: &str, statement: &str) -> StudioResult<Source> {
    let held = HELD.lock().expect("held reads poisoned");
    held.iter()
        .find(|(name, source)| {
            name == handle && source.connection == profile.id && source.statement == statement
        })
        .map(|(_, source)| source.clone())
        .ok_or_else(|| {
            StudioError::InvalidInput(
                "this read can no longer be continued. Run the statement again.".to_string(),
            )
        })
}

fn release(handle: &str) {
    HELD.lock()
        .expect("held reads poisoned")
        .retain(|(name, _)| name != handle);
}

/// Pages one run reads. Where every page is billed, the user asks for each.
fn page_budget(db: DatabaseType) -> usize {
    match db {
        DatabaseType::DynamoDb
        | DatabaseType::Firestore
        | DatabaseType::CosmosDb
        | DatabaseType::Pinecone => 1,
        _ => MAX_PAGES,
    }
}

/// `use <name>`, on a store whose shell has it.
/// Read by the parser the client uses: a `use` that only one of them knew
/// would leave the next statements in the wrong database.
fn use_database(db: DatabaseType, statement: &str) -> Option<String> {
    if db != DatabaseType::MongoDb {
        return None;
    }
    match mongo::parse(statement, None) {
        Ok(mongo::Statement::Use(name)) => Some(name),
        _ => None,
    }
}

struct Read {
    documents: Vec<Value>,
    more: bool,
    /// Where a read goes on. `None` for a change, which is never sent twice.
    next: Option<String>,
    cost: Option<(f64, String)>,
}

async fn collect(
    source: &Source,
    db: DatabaseType,
    allow_writes: bool,
    cancel: &CancellationToken,
) -> Result<Read, StoreError> {
    let mut read = Read {
        documents: Vec::new(),
        more: false,
        next: None,
        cost: None,
    };
    let store = source.store.as_ref();
    // A change runs once: only a read may be asked for its next page.
    let reads = store.effect(&source.statement) == Effect::Read;
    let budget = if reads { page_budget(db) } else { 1 };
    let mut next = source.next.clone();
    let mut bytes = 0;
    let mut pages = 0;
    loop {
        let room = (MAX_DOCUMENTS - read.documents.len()).min(PAGE);
        let page: Page = store
            .run(
                source.database.as_deref(),
                &source.statement,
                next.as_deref(),
                room,
                allow_writes,
                cancel,
            )
            .await?;
        if let Some((cost, unit)) = page.cost {
            match &mut read.cost {
                Some((total, _)) => *total += cost,
                none => *none = Some((cost, unit)),
            }
        }
        bytes += page.documents.iter().map(size).sum::<usize>();
        read.documents.extend(page.documents);
        next = page.next;
        pages += 1;
        if next.is_none()
            || pages >= budget
            || read.documents.len() >= MAX_DOCUMENTS
            || bytes >= MAX_BYTES
        {
            read.more = next.is_some();
            read.next = next.filter(|_| reads);
            return Ok(read);
        }
    }
}

/// About how much memory a value takes.
fn size(value: &Value) -> usize {
    16 + match value {
        Value::String(s) => s.len(),
        Value::Array(items) => items.iter().map(size).sum(),
        Value::Object(map) => map.iter().map(|(k, v)| k.len() + size(v)).sum(),
        _ => 0,
    }
}

async fn answer(
    store: &dyn DocStore,
    profile: &ConnectionProfile,
    request: &CatalogRequest,
    cancel: &CancellationToken,
) -> StudioResult<(Vec<ResultColumn>, Vec<Vec<CellValue>>)> {
    match request {
        CatalogRequest::Continue { .. } => Err(StudioError::InvalidInput(
            "a continued read is not a catalog question".to_string(),
        )),
        CatalogRequest::Containers { parent } => {
            let found = match parent.as_deref() {
                None => top_level(store, profile, cancel).await?,
                parent => store
                    .containers(parent, cancel)
                    .await
                    .map_err(studio_error)?,
            };
            Ok((
                vec![column("name", "string"), column("kind", "string")],
                found
                    .into_iter()
                    .map(|c| vec![CellValue::String(c.name), CellValue::String(c.kind)])
                    .collect(),
            ))
        }
        CatalogRequest::ServerInfo => {
            // The sign-in is proved by listing; only MongoDB tells a version.
            top_level(store, profile, cancel).await?;
            let version = if profile.database_type == DatabaseType::MongoDb {
                store
                    .run(Some("admin"), "db.version()", None, 1, false, cancel)
                    .await
                    .ok()
                    .and_then(|page| page.documents.into_iter().next())
                    .and_then(|v| v.as_str().map(str::to_string))
            } else {
                None
            };
            let user = match &profile.authentication {
                AuthenticationType::SqlLogin { username, .. } => username.clone(),
                _ => String::new(),
            };
            let text = |value: &str| CellValue::String(value.to_string());
            Ok((
                [
                    "product",
                    "version",
                    "charset",
                    "collation",
                    "case_flag",
                    "current_user_name",
                    "database_name",
                    "tls",
                ]
                .map(|name| column(name, "string"))
                .to_vec(),
                vec![vec![
                    text(profile.database_type.display_name()),
                    text(version.as_deref().unwrap_or("")),
                    CellValue::Null,
                    CellValue::Null,
                    CellValue::I64(1),
                    text(&user),
                    text(named_database(profile).unwrap_or("")),
                    CellValue::Null,
                ]],
            ))
        }
    }
}

fn column(name: &str, data_type: &str) -> ResultColumn {
    ResultColumn {
        name: name.to_string(),
        data_type: data_type.to_string(),
        nullable: true,
    }
}

/// Documents as rows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DocumentTable {
    pub columns: Vec<ResultColumn>,
    pub rows: Vec<Vec<CellValue>>,
    /// Fields past [`MAX_COLUMNS`], which have no column.
    pub left_out: usize,
}

/// One row per document and one column per field, in the order the fields
/// first appear. A field of a nested document is `address.city`, and one of
/// documents in an array is `items[].sku` with a value per element, so that a
/// masking rule finds a field by its own name wherever it is. A field a
/// document does not have reads as null.
pub fn tabulate(documents: &[Value]) -> DocumentTable {
    let mut order: HashMap<String, usize> = HashMap::new();
    let mut names: Vec<String> = Vec::new();
    let mut types: Vec<Option<&'static str>> = Vec::new();
    let mut left_out = std::collections::HashSet::new();
    let mut rows = Vec::with_capacity(documents.len());
    for document in documents {
        let mut fields = Vec::new();
        match document {
            Value::Object(map) if scalar(document).is_none() => {
                flatten("", map, &mut fields);
                if map.is_empty() {
                    fields.push(("value".to_string(), document.clone()));
                }
            }
            other => fields.push(("value".to_string(), other.clone())),
        }
        let mut row = vec![CellValue::Null; names.len()];
        for (name, value) in fields {
            let at = match order.get(&name) {
                Some(at) => *at,
                None if names.len() >= MAX_COLUMNS => {
                    left_out.insert(name);
                    continue;
                }
                None => {
                    order.insert(name.clone(), names.len());
                    names.push(name);
                    types.push(None);
                    row.push(CellValue::Null);
                    names.len() - 1
                }
            };
            let (cell, kind) = cell(&value);
            if let Some(kind) = kind {
                types[at] = Some(match types[at] {
                    Some(seen) if seen != kind => "mixed",
                    _ => kind,
                });
            }
            row[at] = cell;
        }
        rows.push(row);
    }
    for row in &mut rows {
        row.resize(names.len(), CellValue::Null);
    }
    DocumentTable {
        columns: names
            .iter()
            .zip(types)
            .map(|(name, kind)| column(name, kind.unwrap_or("null")))
            .collect(),
        rows,
        left_out: left_out.len(),
    }
}

fn flatten(prefix: &str, map: &Map<String, Value>, out: &mut Vec<(String, Value)>) {
    for (key, value) in map {
        let name = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        flatten_value(name, value, out);
    }
}

fn flatten_value(name: String, value: &Value, out: &mut Vec<(String, Value)>) {
    match value {
        Value::Object(inner) if scalar(value).is_none() && !inner.is_empty() => {
            flatten(&name, inner, out);
        }
        Value::Array(items)
            if items
                .iter()
                .any(|item| item.is_array() || (item.is_object() && scalar(item).is_none())) =>
        {
            // One list per inner field, null where an element lacks it.
            let mut lists: Vec<(String, Vec<(usize, Value)>)> = Vec::new();
            let mut known: HashMap<String, usize> = HashMap::new();
            for (at, item) in items.iter().enumerate() {
                let mut fields = Vec::new();
                flatten_value(format!("{name}[]"), item, &mut fields);
                for (field, value) in fields {
                    let list = *known.entry(field.clone()).or_insert_with(|| {
                        lists.push((field, Vec::new()));
                        lists.len() - 1
                    });
                    lists[list].1.push((at, value));
                }
            }
            // Elements keyed by an id would need a null for every pair of them.
            let aligned = lists.len().saturating_mul(items.len()) <= MAX_ALIGNED;
            for (name, present) in lists {
                let mut list = Vec::new();
                for (at, value) in present {
                    if aligned {
                        list.resize(at, Value::Null);
                    }
                    list.push(value);
                }
                if aligned {
                    list.resize(items.len(), Value::Null);
                }
                out.push((name, Value::Array(list)));
            }
        }
        other => out.push((name, other.clone())),
    }
}

/// The value inside an extended JSON wrapper (`{"$oid": "…"}`) and its type.
fn scalar(value: &Value) -> Option<(CellValue, &'static str)> {
    let map = value.as_object()?;
    if map.len() != 1 {
        return None;
    }
    let (key, inner) = map.iter().next()?;
    let text = |inner: &Value| match inner {
        Value::String(s) => CellValue::String(s.clone()),
        other => CellValue::String(other.to_string()),
    };
    Some(match key.as_str() {
        "$oid" => (text(inner), "objectId"),
        "$date" => (text(inner), "date"),
        // The other stores tag a number an ordinary reader would round.
        "$numberDecimal" | "$number" => (text(inner), "decimal"),
        "$numberLong" | "$numberInt" => (
            inner
                .as_str()
                .and_then(|n| n.parse().ok())
                .map_or_else(|| text(inner), CellValue::I64),
            "integer",
        ),
        "$numberDouble" => (text(inner), "double"),
        "$uuid" => (text(inner), "uuid"),
        "$binary" | "$timestamp" | "$regularExpression" | "$symbol" | "$minKey" | "$maxKey" => {
            (CellValue::String(value.to_string()), "json")
        }
        _ => return None,
    })
}

fn cell(value: &Value) -> (CellValue, Option<&'static str>) {
    match value {
        Value::Null => (CellValue::Null, None),
        Value::Bool(b) => (CellValue::Bool(*b), Some("boolean")),
        Value::Number(n) => match (n.as_i64(), n.as_f64()) {
            (Some(n), _) => (CellValue::I64(n), Some("integer")),
            // Past i64: a float would round it.
            _ if n.is_u64() => (CellValue::String(n.to_string()), Some("integer")),
            (_, Some(f)) => (CellValue::F64(f), Some("double")),
            _ => (CellValue::String(n.to_string()), Some("double")),
        },
        Value::String(s) => (CellValue::String(s.clone()), Some("string")),
        Value::Array(_) | Value::Object(_) => match scalar(value) {
            Some((cell, kind)) => (cell, Some(kind)),
            None => (CellValue::String(value.to_string()), Some("json")),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn names(table: &DocumentTable) -> Vec<(&str, &str)> {
        table
            .columns
            .iter()
            .map(|c| (c.name.as_str(), c.data_type.as_str()))
            .collect()
    }

    #[test]
    fn documents_become_one_column_per_field() {
        let table = tabulate(&[
            json!({"_id": {"$oid": "65"}, "n": 1, "a": {"city": "Oslo"}, "tags": ["x"]}),
            json!({"_id": {"$oid": "66"}, "n": "2", "big": 18446744073709551615u64, "e": {}}),
        ]);
        assert_eq!(
            tabulate(&[json!({"p": {"$number": "0.12345678901234567890"}})]).rows,
            [[CellValue::String("0.12345678901234567890".into())]]
        );
        assert_eq!(
            names(&table),
            [
                ("_id", "objectId"),
                ("n", "mixed"),
                ("a.city", "string"),
                ("tags", "json"),
                ("big", "integer"),
                ("e", "json"),
            ]
        );
        assert_eq!(table.rows[0][2], CellValue::String("Oslo".into()));
        assert_eq!(table.rows[0][4], CellValue::Null);
        assert_eq!(
            table.rows[1][4],
            CellValue::String("18446744073709551615".into())
        );
        assert!(table.rows.iter().all(|r| r.len() == 6));
    }

    /// A secret inside a list of documents must be under its own name, or no
    /// masking rule could find it.
    #[test]
    fn fields_inside_arrays_keep_their_names() {
        let table = tabulate(&[json!({
            "logins": [{"user": "a", "password": "p"}, {"user": "b"}, 5]
        })]);
        assert_eq!(
            names(&table),
            [
                ("logins[].user", "json"),
                ("logins[].password", "json"),
                ("logins[]", "json"),
            ]
        );
        assert_eq!(
            table.rows[0][1],
            CellValue::String("[\"p\",null,null]".into())
        );
        let rules = crate::masking::MaskingRules::default();
        assert!(crate::masking::should_mask(
            &rules,
            &Default::default(),
            "logins[].password",
            None
        ));
    }

    /// What `distinct` returns for a plain field and for one with fields.
    #[test]
    fn distinct_values_are_masked_like_the_field() {
        let rules = crate::masking::MaskingRules::default();
        for (document, column) in [
            (json!({"ssn": "1"}), "ssn"),
            (json!({"ssn": {"number": "1"}}), "ssn.number"),
            (json!({"logins.ssn": "1"}), "logins.ssn"),
        ] {
            let table = tabulate(&[document]);
            assert_eq!(names(&table), [(column, "string")]);
            assert!(crate::masking::should_mask_field(
                &rules,
                &Default::default(),
                column,
                None,
                None
            ));
        }
    }

    #[test]
    fn plain_values_and_too_many_fields() {
        let table = tabulate(&[json!(42)]);
        assert_eq!(names(&table), [("value", "integer")]);
        let wide: Map<String, Value> = (0..MAX_COLUMNS + 3)
            .map(|i| (format!("f{i}"), json!(i)))
            .collect();
        let table = tabulate(&[Value::Object(wide)]);
        assert_eq!((table.columns.len(), table.left_out), (MAX_COLUMNS, 3));
        assert_eq!(tabulate(&[]), DocumentTable::default());
    }

    #[test]
    fn use_is_read_only_where_a_shell_has_it() {
        assert_eq!(
            use_database(DatabaseType::MongoDb, "use shop").as_deref(),
            Some("shop")
        );
        for text in ["user.find()", "use", "use a b", "use/*x*/shop"] {
            assert_eq!(use_database(DatabaseType::MongoDb, text), None, "{text}");
        }
        assert_eq!(use_database(DatabaseType::Cassandra, "use shop"), None);
    }

    /// Endless pages; counts the calls.
    struct Endless {
        /// Every page is without a match.
        empty: bool,
        effect: Effect,
        calls: Mutex<usize>,
    }

    #[async_trait]
    impl DocStore for Endless {
        async fn containers(
            &self,
            _parent: Option<&str>,
            _cancel: &CancellationToken,
        ) -> Result<Vec<Container>, StoreError> {
            Ok(Vec::new())
        }

        fn effect(&self, _statement: &str) -> Effect {
            self.effect
        }

        async fn run(
            &self,
            _database: Option<&str>,
            _statement: &str,
            _page: Option<&str>,
            limit: usize,
            _allow_writes: bool,
            _cancel: &CancellationToken,
        ) -> Result<Page, StoreError> {
            *self.calls.lock().unwrap() += 1;
            Ok(Page {
                documents: vec![json!({"a": 1}); if self.empty { 0 } else { limit }],
                next: Some("more".into()),
                cost: Some((0.5, "RU".into())),
            })
        }
    }

    fn endless(effect: Effect, empty: bool) -> (Arc<Endless>, Source) {
        let store = Arc::new(Endless {
            empty,
            effect,
            calls: Mutex::new(0),
        });
        let source = Source {
            connection: ConnectionId::new(),
            store: store.clone(),
            database: None,
            statement: "x".into(),
            next: None,
        };
        (store, source)
    }

    /// A server that takes each request and hangs up, or that is not there.
    #[tokio::test]
    async fn a_change_without_an_answer_may_have_been_made() {
        crate::cloud_auth::docstore::install();
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        use tokio::io::AsyncReadExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(AtomicUsize::new(0));
        let seen = requests.clone();
        let server = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                if socket.read(&mut [0u8; 4096]).await.is_ok_and(|n| n > 0) {
                    seen.fetch_add(1, SeqCst);
                }
            }
        });
        let mut profile = ConnectionProfile::sql_login(
            "t",
            format!("http://127.0.0.1:{port}"),
            "",
            SecretRef::empty_in_memory(),
        );
        profile.port = 0;
        profile.database_type = DatabaseType::DynamoDb;
        profile.auto_wrap_rollback = false;
        let says = async |statement: &str| {
            let (events, cancel) = (EventBus::new(64), CancellationToken::new());
            let _listener = events.subscribe();
            let done = execute(&profile, statement, &events, None, &cancel).await;
            done.unwrap_err().to_string()
        };
        let maybe = "If it changes data, check the data before you run it again.";
        let put = r#"PutItem {"TableName": "t", "Item": {"id": {"S": "1"}}}"#;
        let error = says(put).await;
        assert!(error.contains(maybe), "{error}");
        assert_eq!(requests.load(SeqCst), 1, "sent once");
        let error = says(r#"Scan {"TableName": "t"}"#).await;
        assert!(!error.contains(maybe), "a read changes nothing: {error}");

        server.abort();
        let _ = server.await;
        let error = says(put).await;
        assert!(!error.contains(maybe), "nothing was sent: {error}");
    }

    #[tokio::test]
    async fn paging_stops_at_the_cap_and_a_change_runs_once() {
        let cancel = CancellationToken::new();
        let (store, source) = endless(Effect::Read, false);
        let got = collect(&source, DatabaseType::MongoDb, false, &cancel)
            .await
            .unwrap();
        assert_eq!(got.documents.len(), MAX_DOCUMENTS);
        assert!(got.more && got.next.is_some());
        assert_eq!(got.cost, Some((10.0, "RU".into())));
        assert_eq!(*store.calls.lock().unwrap(), MAX_DOCUMENTS / PAGE);

        let (store, source) = endless(Effect::Write, false);
        let got = collect(&source, DatabaseType::MongoDb, true, &cancel)
            .await
            .unwrap();
        assert_eq!(*store.calls.lock().unwrap(), 1);
        assert!(got.more && got.next.is_none());
    }

    /// A filter that matches nothing must not read, and bill, a whole table.
    #[tokio::test]
    async fn pages_without_a_match_stop_too() {
        let cancel = CancellationToken::new();
        for (db, pages) in [
            (DatabaseType::DynamoDb, 1),
            (DatabaseType::Firestore, 1),
            (DatabaseType::CosmosDb, 1),
            (DatabaseType::Pinecone, 1),
            (DatabaseType::Cassandra, MAX_PAGES),
        ] {
            let (store, source) = endless(Effect::Read, true);
            let got = collect(&source, db, false, &cancel).await.unwrap();
            assert_eq!(*store.calls.lock().unwrap(), pages, "{db:?}");
            assert!(got.documents.is_empty() && got.more, "{db:?}");
            assert_eq!(got.next.as_deref(), Some("more"), "{db:?}");
        }
    }

    #[test]
    fn a_read_goes_on_only_for_its_connection_and_statement() {
        let mut profile =
            ConnectionProfile::sql_login("", "127.0.0.1", "", SecretRef::empty_in_memory());
        let (_, mut source) = endless(Effect::Read, true);
        source.connection = profile.id;
        source.next = Some("secret key".into());
        let handle = hold(source);
        assert_eq!(
            held(&profile, &handle, "x").unwrap().next.as_deref(),
            Some("secret key")
        );
        assert!(held(&profile, &handle, "y").is_err());
        assert!(held(&profile, "other", "x").is_err());
        let own = std::mem::replace(&mut profile.id, ConnectionId::new());
        assert!(held(&profile, &handle, "x").is_err());
        profile.id = own;
        release(&handle);
        assert!(held(&profile, &handle, "x").is_err());
    }

    /// The clients judge without a server or a credential.
    #[test]
    fn each_store_says_itself_what_reads() {
        use DatabaseType::*;
        for (db, read, write) in [
            (
                DynamoDb,
                "Scan {\"TableName\": \"t\"}",
                "DeleteItem {\"TableName\": \"t\"}",
            ),
            (Cassandra, "SELECT * FROM t", "TRUNCATE t"),
            (
                CosmosDb,
                "-- container: a\n-- cross partition\nSELECT * FROM c",
                "x",
            ),
            (Firestore, "{\"from\": [{\"collectionId\": \"a\"}]}", "x"),
            (Qdrant, "scroll {\"collection\": \"a\"}", "x"),
            (Pinecone, "records {\"index\": \"a\"}", "x"),
        ] {
            assert!(only_reads(db, read), "{db:?}");
            assert!(!only_reads(db, write), "{db:?}");
        }
        assert!(!only_reads(Postgres, "SELECT 1"));
    }

    #[test]
    fn a_database_field_that_is_not_a_database_is_never_shown_as_one() {
        let mut profile =
            ConnectionProfile::sql_login("", "127.0.0.1", "", SecretRef::empty_in_memory());
        profile.database = Some("us-east-1".into());
        for (db, kind) in [
            (DatabaseType::DynamoDb, None),
            (DatabaseType::Qdrant, None),
            (DatabaseType::Firestore, Some("database")),
            (DatabaseType::Cassandra, Some("keyspace")),
            (DatabaseType::Pinecone, Some("index")),
        ] {
            profile.database_type = db;
            assert_eq!(
                named_container(&profile).map(|c| c.kind).as_deref(),
                kind,
                "{db:?}"
            );
        }
    }

    /// The name goes back into the connection when it is picked, and the
    /// client reads its project from there.
    #[tokio::test]
    async fn firestore_keeps_the_text_of_the_connection_as_its_database() {
        let mut profile =
            ConnectionProfile::sql_login("", "127.0.0.1", "", SecretRef::empty_in_memory());
        profile.database_type = DatabaseType::Firestore;
        profile.database = Some("shop/eu".into());
        let (store, _) = endless(Effect::Read, true);
        let found = top_level(store.as_ref(), &profile, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "shop/eu");
    }
}
