//! What the Documents page asks a store, off the UI thread.

use std::sync::Arc;

use serde_json::Value;
use sqlly_core::{ConnectionProfile, StudioError};
use sqlly_docstore::{Container, DocStore, Page, StoreError};
use sqlly_services::local_analytics::{
    CancelToken, LocalAnalytics, LocalAnalyticsConfig, LocalStoreError, NotebookWorkspace,
    OpenOptions, SnapshotRows, SourceInfo, WriteMode, error_message, generate_encryption_key,
};
use sqlly_services::query::docstore::{open, studio_error, top_level};
use sqlly_services::tool_read::{ReadError, ToolTable};
use tokio_util::sync::CancellationToken;

use super::model::{Failure, Mask, reached};
use super::record::{End, Request};
use crate::query_history::HistoryOutcome;

pub type Store = Arc<dyn DocStore>;

/// Documents kept from one collection for local SQL.
pub const EXTRACT_CAP: usize = 10_000;
/// Text of the documents of one extract, about.
const EXTRACT_BYTES: usize = 64 * 1024 * 1024;
const PAGE: usize = 500;
/// Pages one extract or sample asks for. Pages can come back empty while the
/// store reads, and bills, on.
const MAX_PAGES: usize = 20;

fn studio(error: StudioError) -> ReadError {
    match error {
        StudioError::QueryCancelled => ReadError::Cancelled,
        other => ReadError::Failed(other.to_string()),
    }
}

fn store(error: StoreError) -> ReadError {
    studio(studio_error(error))
}

pub async fn connect(
    profile: ConnectionProfile,
    cancel: CancellationToken,
) -> Result<(Store, Vec<Container>), ReadError> {
    let opened = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(ReadError::Cancelled),
        opened = open(&profile) => opened.map_err(studio)?,
    };
    let found = top_level(opened.as_ref(), &profile, &cancel)
        .await
        .map_err(studio)?;
    Ok((Arc::from(opened), found))
}

pub async fn containers(
    from: Store,
    parent: String,
    cancel: CancellationToken,
) -> Result<Vec<Container>, ReadError> {
    from.containers(Some(&parent), &cancel).await.map_err(store)
}

/// One page of a read. Never sends a change, whatever the connection allows.
pub async fn page(
    from: Store,
    database: Option<String>,
    statement: String,
    next: Option<String>,
    limit: usize,
    cancel: CancellationToken,
) -> Result<Page, ReadError> {
    from.run(
        database.as_deref(),
        &statement,
        next.as_deref(),
        limit,
        false,
        &cancel,
    )
    .await
    .map_err(store)
}

/// Documents up to `cap`, and whether there may be more.
pub async fn many(
    from: Store,
    database: Option<String>,
    statement: String,
    cap: usize,
    cancel: CancellationToken,
) -> Result<(Vec<Value>, bool), ReadError> {
    let mut documents = Vec::new();
    let mut next = None;
    let mut bytes = 0;
    let mut pages = 0;
    loop {
        let limit = (cap - documents.len()).min(PAGE);
        let read = page(
            from.clone(),
            database.clone(),
            statement.clone(),
            next,
            limit,
            cancel.clone(),
        )
        .await?;
        bytes += read
            .documents
            .iter()
            .map(|document| document.to_string().len())
            .sum::<usize>();
        documents.extend(read.documents);
        next = read.next;
        pages += 1;
        let full = documents.len() >= cap || bytes >= EXTRACT_BYTES || pages >= MAX_PAGES;
        if next.is_none() || full {
            documents.truncate(cap);
            return Ok((documents, next.is_some()));
        }
    }
}

/// Documents on a page, for the audit trail.
pub fn on_page(page: &Page) -> usize {
    page.documents.len()
}

/// Documents [`many`] read, for the audit trail.
pub fn of_many(read: &(Vec<Value>, bool)) -> usize {
    read.0.len()
}

/// Do the `work` of `request` between the two lines the audit trail gets.
pub async fn recorded<T>(
    request: Request,
    count: impl FnOnce(&T) -> usize,
    work: impl Future<Output = Result<T, ReadError>>,
) -> Result<T, Failure> {
    request.admit().await.map_err(Failure::NotRecorded)?;
    let done = work.await;
    let end = End::of(done.as_ref().map(|found| Some(count(found) as u64)));
    if let Err(error) = request.ended(&end).await {
        tracing::error!(%error, "the end of a request is missing from the audit log");
    }
    done.map_err(Failure::from)
}

/// What came of one change.
pub struct Changed {
    pub reply: Result<Value, ReadError>,
    /// The connection broke or the page closed before the answer, so the
    /// change may have been made after all.
    pub lost: bool,
    /// Why the audit trail does not say how it ended.
    pub unrecorded: Option<String>,
}

/// Send one confirmed change, on record from its start and kept in the query
/// history.
pub async fn change(
    to: Store,
    request: Request,
    cancel: CancellationToken,
) -> Result<Changed, Failure> {
    // Closed before anything went out: nothing to send, nothing to record.
    if cancel.is_cancelled() {
        return Err(ReadError::Cancelled.into());
    }
    request.admit().await.map_err(Failure::NotRecorded)?;
    let begun = std::time::Instant::now();
    let reply = to
        .run(
            request.database.as_deref(),
            &request.statement,
            None,
            1,
            request.change,
            &cancel,
        )
        .await
        .map(|page| page.documents.into_iter().next().unwrap_or(Value::Null));
    let lost = matches!(
        reply,
        Err(StoreError::Lost(_) | StoreError::Unclear(_) | StoreError::Cancelled)
    );
    let reply = reply.map_err(store);
    let mut end = End::of(
        reply
            .as_ref()
            .map(|reply| reached(reply).and_then(|n| u64::try_from(n).ok())),
    );
    if lost {
        end.outcome = HistoryOutcome::Unknown;
    }
    request.remember(end, begun.elapsed()).await;
    let unrecorded = request.ended(&end).await.err();
    Ok(Changed {
        reply,
        lost,
        unrecorded,
    })
}

/// The tables the page's own SQL runs on: an encrypted file under the
/// system's temporary folder, deleted when the page closes.
pub async fn workspace() -> Result<NotebookWorkspace, Failure> {
    let root = std::env::temp_dir().join("sqlly-documents");
    LocalAnalytics::new(LocalAnalyticsConfig::new(root))
        .open(
            &uuid::Uuid::new_v4().simple().to_string(),
            OpenOptions {
                encryption_key: Some(generate_encryption_key()),
                delete_on_close: true,
            },
        )
        .await
        .map_err(local)
}

fn local(error: LocalStoreError) -> Failure {
    Failure::Local(error_message(&error))
}

/// Copy documents into `relation`, masked first: what the rules hide is
/// never written to the disk.
pub async fn extract(
    into: NotebookWorkspace,
    relation: String,
    profile: ConnectionProfile,
    documents: Vec<Value>,
    more: bool,
    mask: Mask,
    collection: String,
) -> Result<u64, Failure> {
    let table = tokio::task::spawn_blocking(move || mask.rows(&documents, Some(&collection)))
        .await
        .map_err(|error| ReadError::Failed(error.to_string()))?;
    let mut source = SourceInfo::from_profile(&profile);
    source.source_incomplete = more.then(|| "only the first documents were read".to_string());
    let outcome = into
        .materialize(
            relation,
            table.columns,
            SnapshotRows::new(Arc::new(table.rows)),
            source,
            WriteMode::Replace,
            CancelToken::new(),
        )
        .await
        .map_err(local)?;
    Ok(outcome.row_count)
}

pub async fn local_query(
    on: NotebookWorkspace,
    sql: String,
    cap: usize,
    cancel: CancellationToken,
) -> Result<ToolTable, Failure> {
    let stop = CancelToken::new();
    let running = on.query(sql, Some(cap), stop.clone());
    tokio::pin!(running);
    let sets = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            stop.cancel();
            return Err(ReadError::Cancelled.into());
        }
        sets = &mut running => sets.map_err(local)?,
    };
    // The last statement's rows are what the user is waiting for.
    Ok(sets
        .into_iter()
        .next_back()
        .map(|set| ToolTable {
            columns: set.columns,
            rows: set.rows,
            truncated: set.truncated,
        })
        .unwrap_or_default())
}
