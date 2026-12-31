//! Reading a model's definition, with whichever documented source the
//! account may use, and answering the explorer's requests from it.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use sqlly_core::{CellValue, MaterializedResultSet, StudioError, StudioResult};
use sqlly_intel::semantic_model::answer::{self, CatalogRequest, ModelSection};
use sqlly_intel::semantic_model::{ColumnStorage, ModelCatalog, build};

use super::{SemanticModelClient, Service};

/// How long a definition answers explorer requests before it is read again.
/// Opening a connection asks a dozen questions at once; one read answers
/// them all.
const FRESH_FOR: Duration = Duration::from_secs(60);
/// Definitions kept at a time.
const MAX_KEPT: usize = 8;

type Slot = Arc<tokio::sync::Mutex<Option<(Instant, Arc<ModelCatalog>)>>>;

/// Definitions by [`SemanticModelClient::cache_key`], which covers the
/// account, so one user's view never answers another's request.
fn slots() -> &'static parking_lot::Mutex<HashMap<String, Slot>> {
    static SLOTS: OnceLock<parking_lot::Mutex<HashMap<String, Slot>>> = OnceLock::new();
    SLOTS.get_or_init(Default::default)
}

fn slot(key: String) -> Slot {
    let mut slots = slots().lock();
    if slots.len() >= MAX_KEPT && !slots.contains_key(&key) {
        slots.clear();
    }
    slots.entry(key).or_default().clone()
}

/// The model's definition, read at most once at a time.
pub(super) async fn definition(
    client: &SemanticModelClient,
    refresh: bool,
) -> StudioResult<Arc<ModelCatalog>> {
    let slot = slot(client.cache_key().await?);
    let asked = Instant::now();
    let mut kept = slot.lock().await;
    if let Some((read, catalog)) = kept.as_ref()
        // A refresh is satisfied by a read that began after it was asked for.
        && (if refresh { *read > asked } else { read.elapsed() < FRESH_FOR })
    {
        return Ok(Arc::clone(catalog));
    }
    let catalog = Arc::new(read_definition(client).await?);
    *kept = Some((Instant::now(), Arc::clone(&catalog)));
    Ok(catalog)
}

/// Whether another, less demanding source is worth trying after `error`.
/// A lost connection, a refused sign-in or a cancel fails them all.
fn may_try_another(error: &StudioError) -> bool {
    !matches!(
        error,
        StudioError::Connection(_)
            | StudioError::ConnectionMessage(_)
            | StudioError::Authentication(_)
            | StudioError::AuthenticationMessage(_)
            | StudioError::QueryCancelled
            | StudioError::QueryTimeout(_)
            | StudioError::InvalidProfile(_)
            | StudioError::InvalidProfileMessage(_)
    )
}

/// `Ok(None)` when the source is closed to this account.
fn optional<T>(outcome: StudioResult<T>) -> StudioResult<Option<T>> {
    match outcome {
        Ok(value) => Ok(Some(value)),
        Err(error) if may_try_another(&error) => {
            tracing::debug!("semantic model metadata source refused: {error}");
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

async fn read_definition(client: &SemanticModelClient) -> StudioResult<ModelCatalog> {
    let found = match &client.service {
        Service::PowerBi(_) => from_dax(client).await?,
        Service::Xmla(_) => from_rowsets(client).await?,
    };
    if let Some(catalog) = found {
        return Ok(catalog);
    }
    // Last, so its error is the one worth showing.
    let sets = client.collect("EVALUATE COLUMNSTATISTICS()").await?;
    Ok(build::from_statistics(
        &sets.into_iter().next().unwrap_or_default(),
    ))
}

/// `INFO.*()` for those who may see the definition, `INFO.VIEW.*()` for
/// everyone else. Each group is one request with one result per function.
async fn from_dax(client: &SemanticModelClient) -> StudioResult<Option<ModelCatalog>> {
    let ask = |functions: &[String]| {
        functions
            .iter()
            .map(|f| format!("EVALUATE {f}\n"))
            .collect::<String>()
    };
    let functions: Vec<String> = build::METADATA_ROWSETS
        .iter()
        .map(|name| format!("INFO.{}()", name.replace('_', "")))
        .collect();
    if let Some(sets) = optional(client.collect(&ask(&functions)).await)?
        && sets.len() == functions.len()
    {
        let sets = build::METADATA_ROWSETS.iter().copied().zip(sets).collect();
        return Ok(Some(build::from_metadata(&sets)));
    }
    let views: Vec<String> = ["TABLES", "COLUMNS", "MEASURES", "RELATIONSHIPS"]
        .iter()
        .map(|name| format!("INFO.VIEW.{name}()"))
        .collect();
    if let Some(sets) = optional(client.collect(&ask(&views)).await)?
        && let [tables, columns, measures, relationships] = &sets[..]
    {
        return Ok(Some(build::from_views(
            tables,
            columns,
            measures,
            relationships,
        )));
    }
    Ok(None)
}

/// `TMSCHEMA_*` for administrators of a tabular model, `MDSCHEMA_*` for
/// readers and for multidimensional databases.
async fn from_rowsets(client: &SemanticModelClient) -> StudioResult<Option<ModelCatalog>> {
    let mut sets: HashMap<&str, MaterializedResultSet> = HashMap::new();
    let mut missing = Vec::new();
    for name in build::METADATA_ROWSETS {
        let query = format!("SELECT * FROM $SYSTEM.TMSCHEMA_{name}");
        match optional(client.collect(&query).await)? {
            Some(found) => {
                sets.insert(name, found.into_iter().next().unwrap_or_default());
            }
            None if sets.is_empty() => break,
            None => missing.push(name.to_lowercase().replace('_', " ")),
        }
    }
    if !sets.is_empty() {
        let mut catalog = build::from_metadata(&sets);
        if !missing.is_empty() {
            catalog.notes.push(format!(
                "The server would not list this model's {}.",
                missing.join(", ")
            ));
        }
        return Ok(Some(catalog));
    }
    let catalog_name = client.model_name().unwrap_or_default().to_string();
    let mut olap = Vec::new();
    for rowset in [
        "MDSCHEMA_MEASURES",
        "MDSCHEMA_HIERARCHIES",
        "MDSCHEMA_LEVELS",
    ] {
        let restrictions = [("CATALOG_NAME", catalog_name.clone())];
        match optional(client.discover(rowset, &restrictions).await)? {
            Some(set) => olap.push(set),
            None => return Ok(None),
        }
    }
    let [measures, hierarchies, levels] = &olap[..] else {
        return Ok(None);
    };
    let catalog = build::from_olap(measures, hierarchies, levels);
    Ok((!catalog.tables.is_empty()).then_some(catalog))
}

/// The memory each column uses, for the storage page and the VertiPaq
/// analyzer.
async fn storage(client: &SemanticModelClient) -> StudioResult<(Vec<ColumnStorage>, Vec<String>)> {
    let queries = match &client.service {
        Service::PowerBi(_) => [
            "EVALUATE INFO.STORAGETABLECOLUMNS()",
            "EVALUATE INFO.STORAGETABLECOLUMNSEGMENTS()",
        ],
        Service::Xmla(_) => [
            "SELECT * FROM $SYSTEM.DISCOVER_STORAGE_TABLE_COLUMNS",
            "SELECT * FROM $SYSTEM.DISCOVER_STORAGE_TABLE_COLUMN_SEGMENTS",
        ],
    };
    let mut sets = Vec::new();
    for query in queries {
        let found = client.collect(query).await.map_err(|error| match error {
            // These rowsets are for administrators; say so beside the
            // server's own words.
            StudioError::QueryExecution(text) | StudioError::PermissionDenied(text) => {
                StudioError::PermissionDeniedMessage(
                    sqlly_core::DisplayMessage::new(
                        "services.errors.semantic_model_storage_denied",
                        format!(
                            "The server did not return this model's memory use. Reading it needs admin permission on the model. The server said: {text}"
                        ),
                    )
                    .with_arg("details", text),
                )
            }
            other => other,
        })?;
        sets.push(found.into_iter().next().unwrap_or_default());
    }
    let mut notes = Vec::new();
    let statistics = optional(client.collect("EVALUATE COLUMNSTATISTICS()").await)?
        .and_then(|sets| sets.into_iter().next());
    if statistics.is_none() {
        notes.push(
            "Distinct counts are missing: the model did not answer COLUMNSTATISTICS().".into(),
        );
    }
    Ok((
        build::storage(&sets[0], &sets[1], statistics.as_ref()),
        notes,
    ))
}

/// The rows for `request`, and sentences to show beside them.
pub(super) async fn answer(
    client: &SemanticModelClient,
    request: &CatalogRequest,
) -> StudioResult<(MaterializedResultSet, Vec<String>)> {
    let done = |set| Ok((set, Vec::new()));
    match request {
        CatalogRequest::Databases => done(answer::databases(&client.models().await?)),
        CatalogRequest::ServerCapability => {
            let (product, version) = client.product().await?;
            done(answer::server_capability(&product, &version))
        }
        CatalogRequest::Section {
            section: ModelSection::Storage,
            ..
        } => {
            let (columns, notes) = storage(client).await?;
            Ok((answer::storage_table(&columns), notes))
        }
        // Expanding the server before a model is chosen shows nothing yet.
        _ if request.needs_catalog() && !client.names_a_model() => {
            done(answer::answer(request, &ModelCatalog::default()))
        }
        _ if request.needs_catalog() => {
            let refresh = matches!(request, CatalogRequest::Section { refresh: true, .. });
            let catalog = definition(client, refresh).await?;
            let notes = match request {
                CatalogRequest::Section { .. } => catalog.notes.clone(),
                _ => Vec::new(),
            };
            Ok((answer::answer(request, &catalog), notes))
        }
        _ => done(answer::answer(request, &ModelCatalog::default())),
    }
}

/// The text in `column` of each row.
pub(super) fn texts(set: &MaterializedResultSet, column: &str) -> Vec<String> {
    let Some(at) = set
        .columns
        .iter()
        .position(|c| c.name.eq_ignore_ascii_case(column))
    else {
        return Vec::new();
    };
    set.rows
        .iter()
        .filter_map(|row| match row.get(at) {
            Some(CellValue::String(text)) => Some(text.clone()),
            _ => None,
        })
        .collect()
}
