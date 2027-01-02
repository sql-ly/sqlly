//! The HTTP routes. `openapi.json` describes every one of them; a test keeps
//! the two in step.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlly_core::DatabaseType;
use sqlly_lsp::{FormattingOptions, Position};
use sqlly_services::mcp::host::McpExecControl;
use sqlly_services::mcp::local_api::{EditorSchema, MAX_READ_ROWS, public_address};
use uuid::Uuid;

use super::OPENAPI;
use super::error::ApiError;
use super::language;
use super::state::{Api, KeptResult};
use crate::agent::Envelope;

const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
const DEFAULT_MAX_ROWS: usize = 1_000;
const DEFAULT_TIMEOUT_SECONDS: u64 = 60;
const MAX_TIMEOUT_SECONDS: u64 = 3_600;
const EXPLAIN_TIMEOUT: Duration = Duration::from_secs(60);
const DEFAULT_OBJECTS: usize = 500;
const MAX_OBJECTS: usize = 2_000;
/// How long a cancelled read gets to tell the database.
const CANCEL_GRACE: Duration = Duration::from_secs(5);

type Reply = Result<Json<Envelope<Value>>, ApiError>;
type Body<T> = Result<Json<T>, JsonRejection>;
type Params<T> = Result<Query<T>, QueryRejection>;

fn reply(data: Value) -> Reply {
    Ok(Json(Envelope {
        ok: true,
        data: Some(data),
        error: None,
    }))
}

fn body<T>(body: Body<T>) -> Result<T, ApiError> {
    match body {
        Ok(Json(value)) => Ok(value),
        Err(rejection) => {
            // 422 is for what the database refuses; see `ApiError::from_host`.
            let status = match rejection.status() {
                StatusCode::UNPROCESSABLE_ENTITY => StatusCode::BAD_REQUEST,
                other => other,
            };
            Err(ApiError::new(status, "bad_request", rejection.body_text()))
        }
    }
}

fn params<T>(params: Params<T>) -> Result<T, ApiError> {
    match params {
        Ok(Query(value)) => Ok(value),
        Err(rejection) => Err(ApiError::bad_request(rejection.body_text())),
    }
}

pub fn router(api: Arc<Api>) -> Router {
    Router::new()
        .route("/v1/health", get(health))
        .route("/v1/openapi.json", get(openapi))
        .route("/v1/dialects", get(dialects))
        .route("/v1/connections", get(connections))
        .route("/v1/connections/{connection}/databases", get(databases))
        .route("/v1/connections/{connection}/schemas", get(schemas))
        .route("/v1/connections/{connection}/objects", get(objects))
        .route("/v1/connections/{connection}/columns", get(columns))
        .route("/v1/connections/{connection}/query", post(query))
        .route("/v1/connections/{connection}/explain", post(explain))
        .route("/v1/queries/{query_id}", axum::routing::delete(end_query))
        .route("/v1/queries/{query_id}/rows", get(rows))
        .route("/v1/complete", post(complete))
        .route("/v1/diagnose", post(diagnose))
        .route("/v1/format", post(format))
        .fallback(no_route)
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .layer(from_fn_with_state(api.clone(), guard))
        .with_state(api)
}

/// Runs before everything else, also for addresses that do not exist. No CORS
/// header is ever sent, so a browser would not hand an answer to a page either.
async fn guard(State(api): State<Arc<Api>>, request: Request, next: Next) -> Response {
    let mut response = match api.gate.admit(request.uri(), request.headers()) {
        Ok(()) => next.run(request).await,
        Err(error) => error.into_response(),
    };
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
}

async fn no_route() -> ApiError {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "no_route",
        "No such address. GET /v1/openapi.json lists them.",
    )
}

async fn health(State(api): State<Arc<Api>>) -> Reply {
    reply(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "page_limit": api.host.page_limit(),
        "max_rows": MAX_READ_ROWS,
    }))
}

/// The bare document, not the envelope: generators expect it that way.
async fn openapi(State(api): State<Arc<Api>>) -> Result<Json<Value>, ApiError> {
    let mut document: Value = serde_json::from_str(OPENAPI).map_err(|error| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "failed",
            error.to_string(),
        )
    })?;
    document["servers"] = json!([{ "url": format!("http://127.0.0.1:{}", api.port) }]);
    Ok(Json(document))
}

async fn dialects() -> Reply {
    reply(json!({ "dialects": language::dialects() }))
}

async fn connections(State(api): State<Arc<Api>>) -> Reply {
    let mut list = api
        .host
        .list_connections()
        .await
        .map_err(ApiError::from_host)?;
    for connection in &mut list {
        connection.server = public_address(&connection.server);
    }
    reply(json!({ "connections": list }))
}

/// The names in a listing that holds one per line.
fn names(listing: &str, when_empty: &str) -> Vec<String> {
    if listing == when_empty {
        return Vec::new();
    }
    listing.lines().map(str::to_string).collect()
}

async fn databases(State(api): State<Arc<Api>>, Path(connection): Path<String>) -> Reply {
    let listing = api
        .host
        .list_databases(&connection)
        .await
        .map_err(ApiError::from_host)?;
    reply(json!({ "databases": names(&listing, "(no databases)") }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SchemaParams {
    database: Option<String>,
}

async fn schemas(
    State(api): State<Arc<Api>>,
    given: Params<SchemaParams>,
    Path(connection): Path<String>,
) -> Reply {
    let given = params(given)?;
    let listing = api
        .host
        .list_schemas(&connection, given.database.as_deref())
        .await
        .map_err(ApiError::from_host)?;
    reply(json!({ "schemas": names(&listing, "(no schemas)") }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ObjectParams {
    database: Option<String>,
    schema: Option<String>,
    #[serde(default)]
    offset: usize,
    limit: Option<usize>,
}

async fn objects(
    State(api): State<Arc<Api>>,
    given: Params<ObjectParams>,
    Path(connection): Path<String>,
) -> Reply {
    let given = params(given)?;
    let limit = given.limit.unwrap_or(DEFAULT_OBJECTS).clamp(1, MAX_OBJECTS);
    let found = api
        .host
        .schema_objects(
            &connection,
            given.database.as_deref(),
            given.schema.as_deref(),
            given.offset,
            limit,
        )
        .await
        .map_err(ApiError::from_host)?;
    let end = given.offset.saturating_add(found.objects.len());
    reply(json!({
        "database": found.database,
        "objects": found.objects,
        "offset": given.offset,
        "total": found.total,
        "next_offset": (end < found.total).then_some(end),
        "notes": found.notes,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ColumnParams {
    database: Option<String>,
    schema: Option<String>,
    object: String,
}

async fn columns(
    State(api): State<Arc<Api>>,
    given: Params<ColumnParams>,
    Path(connection): Path<String>,
) -> Reply {
    let given = params(given)?;
    let found = api
        .host
        .schema_columns(
            &connection,
            given.database.as_deref(),
            given.schema.as_deref(),
            &given.object,
        )
        .await
        .map_err(ApiError::from_host)?;
    reply(json!({ "columns": found }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QueryBody {
    sql: String,
    database: Option<String>,
    query_id: Option<Uuid>,
    max_rows: Option<usize>,
    page_size: Option<usize>,
    timeout_seconds: Option<u64>,
}

async fn query(
    State(api): State<Arc<Api>>,
    Path(connection): Path<String>,
    given: Body<QueryBody>,
) -> Reply {
    let given = body(given)?;
    let id = given.query_id.unwrap_or_else(Uuid::new_v4);
    let max_rows = given
        .max_rows
        .unwrap_or(DEFAULT_MAX_ROWS)
        .clamp(1, MAX_READ_ROWS);
    let seconds = given
        .timeout_seconds
        .unwrap_or(DEFAULT_TIMEOUT_SECONDS)
        .clamp(1, MAX_TIMEOUT_SECONDS);
    let limit = api.host.page_limit();
    let page_size = given.page_size.unwrap_or(limit).clamp(1, limit);

    let (running, cancel) = api.start(id)?;
    // Dropped with this future when the client goes away, which ends the query.
    let _leaving = cancel.clone().drop_guard();
    let worker = api.clone();
    // A task of its own, so it can still tell the database after a disconnect.
    let task = tokio::spawn(async move {
        let _running = running;
        let started = Instant::now();
        let control = McpExecControl {
            cancel: cancel.clone(),
            progress: None,
        };
        let work = worker.host.read_rows(
            &connection,
            given.database.as_deref(),
            &given.sql,
            max_rows,
            &control,
        );
        tokio::pin!(work);
        let ended = tokio::select! {
            biased;
            outcome = &mut work => return outcome
                .map(|read| (read, started.elapsed()))
                .map_err(ApiError::from_host),
            _ = cancel.cancelled() => ApiError::cancelled(),
            _ = tokio::time::sleep(Duration::from_secs(seconds)) => ApiError::new(
                StatusCode::GATEWAY_TIMEOUT,
                "timeout",
                format!("The query was stopped after {seconds} s."),
            ),
        };
        cancel.cancel();
        let _ = tokio::time::timeout(CANCEL_GRACE, &mut work).await;
        Err(ended)
    });
    let (read, elapsed) = task.await.map_err(|error| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "failed",
            error.to_string(),
        )
    })??;
    let kept = Arc::new(KeptResult {
        id,
        at: Instant::now(),
        elapsed_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
        read,
    });
    api.results.lock().keep(kept.clone());
    reply(kept.page(0, page_size))
}

fn query_id(text: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(text).map_err(|_| ApiError::bad_request("The query id is not a UUID."))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RowParams {
    #[serde(default)]
    offset: usize,
    limit: Option<usize>,
}

async fn rows(
    State(api): State<Arc<Api>>,
    given: Params<RowParams>,
    Path(id): Path<String>,
) -> Reply {
    let given = params(given)?;
    let id = query_id(&id)?;
    let kept = api
        .results
        .lock()
        .get(id, Instant::now())
        .ok_or_else(ApiError::unknown_query)?;
    // The connection may have been locked since the query ran.
    api.host
        .editor_scope(&kept.read.connection_id.to_string(), None)
        .map_err(ApiError::from_host)?;
    let limit = api.host.page_limit();
    reply(kept.page(given.offset, given.limit.unwrap_or(limit).clamp(1, limit)))
}

async fn end_query(State(api): State<Arc<Api>>, Path(id): Path<String>) -> Reply {
    let id = query_id(&id)?;
    if api.cancel(id) {
        return reply(json!({ "query_id": id, "state": "cancelling" }));
    }
    if api.results.lock().remove(id) {
        return reply(json!({ "query_id": id, "state": "forgotten" }));
    }
    Err(ApiError::unknown_query())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExplainBody {
    sql: String,
    database: Option<String>,
    #[serde(default)]
    raw: bool,
}

async fn explain(
    State(api): State<Arc<Api>>,
    Path(connection): Path<String>,
    given: Body<ExplainBody>,
) -> Reply {
    let given = body(given)?;
    let work = api.host.explain_query(
        &connection,
        given.database.as_deref(),
        &given.sql,
        given.raw,
    );
    let plan = tokio::time::timeout(EXPLAIN_TIMEOUT, work)
        .await
        .map_err(|_| {
            ApiError::new(
                StatusCode::GATEWAY_TIMEOUT,
                "timeout",
                "The database did not return a plan in time.",
            )
        })?
        .map_err(ApiError::from_host)?;
    reply(json!({ "plan": plan }))
}

/// What the SQL is written for.
struct Target {
    engine: DatabaseType,
    schema: Option<Arc<EditorSchema>>,
    /// Whether names were looked up, for the answer.
    report: Value,
}

fn sql_engine(engine: DatabaseType) -> Result<DatabaseType, ApiError> {
    if language::speaks_sql(engine) {
        return Ok(engine);
    }
    Err(ApiError::new(
        StatusCode::BAD_REQUEST,
        "not_sql",
        format!("{} is not queried in SQL.", engine.display_name()),
    ))
}

fn dialect(name: &str) -> Result<DatabaseType, ApiError> {
    let engine = language::engine_named(name).ok_or_else(|| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "unknown_dialect",
            format!("`{name}` is not a known dialect. GET /v1/dialects lists them."),
        )
    })?;
    sql_engine(engine)
}

async fn target(
    api: &Arc<Api>,
    connection: Option<&str>,
    database: Option<&str>,
    dialect_name: Option<&str>,
    refresh: bool,
) -> Result<Target, ApiError> {
    let Some(connection) = connection else {
        let name =
            dialect_name.ok_or_else(|| ApiError::bad_request("Pass `connection` or `dialect`."))?;
        return Ok(Target {
            engine: dialect(name)?,
            schema: None,
            report: json!({ "state": "none" }),
        });
    };
    let scope = api
        .host
        .editor_scope(connection, database)
        .map_err(ApiError::from_host)?;
    let engine = sql_engine(scope.engine)?;
    Ok(match api.schema(scope, refresh).await {
        Ok(schema) => Target {
            engine,
            report: json!({ "state": "loaded", "objects": schema.state.catalog.objects.len() }),
            schema: Some(schema),
        },
        Err(reason) => Target {
            engine,
            schema: None,
            report: json!({ "state": "failed", "reason": ApiError::from_host(reason).message }),
        },
    })
}

/// Parsing a large script takes a while, so it stays off the async threads.
async fn compute<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(work).await.map_err(|error| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "failed",
            error.to_string(),
        )
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CompleteBody {
    sql: String,
    position: Position,
    connection: Option<String>,
    database: Option<String>,
    dialect: Option<String>,
    #[serde(default)]
    manual: bool,
    #[serde(default)]
    refresh_schema: bool,
}

async fn complete(State(api): State<Arc<Api>>, given: Body<CompleteBody>) -> Reply {
    let given = body(given)?;
    let target = target(
        &api,
        given.connection.as_deref(),
        given.database.as_deref(),
        given.dialect.as_deref(),
        given.refresh_schema,
    )
    .await?;
    let report = target.report;
    let items = compute(move || {
        language::complete(
            &given.sql,
            given.position,
            given.manual,
            target.engine,
            target.schema.as_deref(),
        )
    })
    .await?;
    reply(json!({ "items": items, "schema": report }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DiagnoseBody {
    sql: String,
    connection: Option<String>,
    database: Option<String>,
    dialect: Option<String>,
    file: Option<PathBuf>,
    #[serde(default)]
    refresh_schema: bool,
}

/// Where the SQL file is on disk, to find the team's style beside it.
fn absolute(file: Option<PathBuf>) -> Result<Option<PathBuf>, ApiError> {
    match file {
        Some(file) if !file.is_absolute() => {
            Err(ApiError::bad_request("`file` must be a full path."))
        }
        file => Ok(file),
    }
}

async fn diagnose(State(api): State<Arc<Api>>, given: Body<DiagnoseBody>) -> Reply {
    let given = body(given)?;
    let file = absolute(given.file)?;
    let target = target(
        &api,
        given.connection.as_deref(),
        given.database.as_deref(),
        given.dialect.as_deref(),
        given.refresh_schema,
    )
    .await?;
    let report = target.report;
    let mut found = compute(move || {
        language::diagnose_file(
            &given.sql,
            target.engine,
            target.schema.as_deref(),
            file.as_deref(),
        )
    })
    .await?;
    found["schema"] = report;
    reply(found)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FormatBody {
    sql: String,
    connection: Option<String>,
    dialect: Option<String>,
    file: Option<PathBuf>,
    tab_size: Option<u32>,
    insert_spaces: Option<bool>,
}

async fn format(State(api): State<Arc<Api>>, given: Body<FormatBody>) -> Reply {
    let given = body(given)?;
    let file = absolute(given.file)?;
    let engine = match (&given.connection, &given.dialect) {
        (Some(connection), _) => {
            let scope = api
                .host
                .editor_scope(connection, None)
                .map_err(ApiError::from_host)?;
            Some(sql_engine(scope.engine)?)
        }
        (None, Some(name)) => Some(dialect(name)?),
        (None, None) => None,
    };
    let options = FormattingOptions {
        tab_size: given.tab_size,
        insert_spaces: given.insert_spaces,
    };
    let formatted =
        compute(move || language::format(&given.sql, engine, &options, file.as_deref()))
            .await?
            .map_err(ApiError::bad_request)?;
    reply(formatted)
}
