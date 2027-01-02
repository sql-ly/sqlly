//! What the server remembers between requests: running queries, results that
//! still have pages to give, and schemas for completion.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use parking_lot::Mutex;
use serde_json::{Value, json};
use sqlly_services::mcp::host::McpHost;
use sqlly_services::mcp::local_api::{EditorSchema, EditorScope, ReadRows};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::error::ApiError;
use super::gate::Gate;

const MAX_RUNNING: usize = 8;
const MAX_KEPT_RESULTS: usize = 20;
const MAX_KEPT_BYTES: usize = 128 * 1024 * 1024;
const RESULT_LIFE: Duration = Duration::from_secs(15 * 60);
const SCHEMA_LIFE: Duration = Duration::from_secs(10 * 60);
/// A failed load is not repeated on every keystroke: with a wrong password
/// that would lock the login.
const FAILED_SCHEMA_LIFE: Duration = Duration::from_secs(30);

pub struct Api {
    pub host: Arc<McpHost>,
    pub gate: Gate,
    pub port: u16,
    running: Mutex<HashMap<Uuid, CancellationToken>>,
    pub results: Mutex<Results>,
    schemas: Mutex<HashMap<(Uuid, String), SchemaSlot>>,
}

type SchemaSlot = Arc<AsyncMutex<Option<LoadedSchema>>>;

struct LoadedSchema {
    scope: EditorScope,
    at: Instant,
    outcome: Result<Arc<EditorSchema>, String>,
}

impl LoadedSchema {
    fn fresh(&self, now: Instant) -> bool {
        let life = match self.outcome {
            Ok(_) => SCHEMA_LIFE,
            Err(_) => FAILED_SCHEMA_LIFE,
        };
        now.saturating_duration_since(self.at) < life
    }

    fn serves(&self, scope: &EditorScope) -> bool {
        self.scope == *scope && self.fresh(Instant::now())
    }
}

/// Drops schemas nobody may be given any more. One in use has a second owner.
fn forget_stale(schemas: &mut HashMap<(Uuid, String), SchemaSlot>, now: Instant) {
    schemas.retain(|_, slot| {
        Arc::strong_count(slot) > 1
            || slot
                .try_lock()
                .is_ok_and(|loaded| loaded.as_ref().is_some_and(|known| known.fresh(now)))
    });
}

/// A query in the running list, for as long as this value lives.
pub struct Running {
    api: Arc<Api>,
    id: Uuid,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.api.running.lock().remove(&self.id);
    }
}

impl Api {
    pub fn new(host: Arc<McpHost>, token: String, port: u16) -> Arc<Self> {
        Arc::new(Self {
            host,
            gate: Gate::new(token, port),
            port,
            running: Mutex::default(),
            results: Mutex::default(),
            schemas: Mutex::default(),
        })
    }

    pub fn start(self: &Arc<Self>, id: Uuid) -> Result<(Running, CancellationToken), ApiError> {
        let kept = self.results.lock().get(id, Instant::now()).is_some();
        let mut running = self.running.lock();
        if kept || running.contains_key(&id) {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "duplicate_query",
                "This `query_id` is already in use.",
            ));
        }
        if running.len() >= MAX_RUNNING {
            return Err(ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "busy",
                format!("{MAX_RUNNING} queries are already running."),
            ));
        }
        let cancel = CancellationToken::new();
        running.insert(id, cancel.clone());
        let guard = Running {
            api: self.clone(),
            id,
        };
        Ok((guard, cancel))
    }

    /// Whether a running query was told to stop.
    pub fn cancel(&self, id: Uuid) -> bool {
        match self.running.lock().get(&id) {
            Some(cancel) => {
                cancel.cancel();
                true
            }
            None => false,
        }
    }

    /// Free results that are too old, also when nobody asks for anything.
    pub fn sweep(&self) {
        self.results.lock().expire(Instant::now());
        forget_stale(&mut self.schemas.lock(), Instant::now());
    }

    pub fn cancel_all(&self) {
        for cancel in self.running.lock().values() {
            cancel.cancel();
        }
    }

    /// The schema behind `scope`, loaded once and kept for a while. The load
    /// goes on when the caller leaves, so a slow one still ends.
    pub async fn schema(
        self: &Arc<Self>,
        scope: EditorScope,
        refresh: bool,
    ) -> Result<Arc<EditorSchema>, String> {
        let key = (scope.connection_id, scope.database.clone());
        let slot = {
            let mut schemas = self.schemas.lock();
            forget_stale(&mut schemas, Instant::now());
            schemas.entry(key).or_default().clone()
        };
        let api = self.clone();
        let load = tokio::spawn(async move {
            let mut loaded = slot.lock().await;
            if let Some(known) = loaded.as_ref()
                && !refresh
                && known.serves(&scope)
            {
                return known.outcome.clone();
            }
            let connection = scope.connection_id.to_string();
            let database = Some(scope.database.as_str()).filter(|name| !name.is_empty());
            let outcome = api
                .host
                .editor_schema(&connection, database)
                .await
                .map(Arc::new);
            let waits = matches!(&outcome, Err(error) if error.starts_with("rate_limited:"));
            if !waits {
                *loaded = Some(LoadedSchema {
                    scope,
                    at: Instant::now(),
                    outcome: outcome.clone(),
                });
            }
            outcome
        });
        load.await
            .unwrap_or_else(|error| Err(format!("the schema could not be loaded: {error}")))
    }
}

/// One finished query. Its rows were masked before they got here.
pub struct KeptResult {
    pub id: Uuid,
    pub at: Instant,
    pub elapsed_ms: u64,
    pub read: ReadRows,
}

impl KeptResult {
    pub fn page(&self, offset: usize, limit: usize) -> Value {
        let rows = &self.read.rows;
        let start = offset.min(rows.len());
        let end = start.saturating_add(limit).min(rows.len());
        json!({
            "query_id": self.id,
            "columns": self.read.columns,
            "rows": rows[start..end],
            "offset": start,
            "next_offset": (end < rows.len()).then_some(end),
            "row_count": rows.len(),
            "truncated": self.read.truncated,
            "shortened_values": self.read.shortened_values,
            "elapsed_ms": self.elapsed_ms,
            "notes": self.read.notes,
        })
    }
}

/// The latest results, oldest first.
#[derive(Default)]
pub struct Results(VecDeque<Arc<KeptResult>>);

impl Results {
    pub fn keep(&mut self, result: Arc<KeptResult>) {
        self.expire(result.at);
        self.0.push_back(result);
        while self.0.len() > 1
            && (self.0.len() > MAX_KEPT_RESULTS
                || self.0.iter().map(|kept| kept.read.bytes).sum::<usize>() > MAX_KEPT_BYTES)
        {
            self.0.pop_front();
        }
    }

    pub fn get(&mut self, id: Uuid, now: Instant) -> Option<Arc<KeptResult>> {
        self.expire(now);
        self.0.iter().find(|kept| kept.id == id).cloned()
    }

    pub fn remove(&mut self, id: Uuid) -> bool {
        let before = self.0.len();
        self.0.retain(|kept| kept.id != id);
        self.0.len() < before
    }

    fn expire(&mut self, now: Instant) {
        self.0
            .retain(|kept| now.saturating_duration_since(kept.at) < RESULT_LIFE);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(at: Instant, rows: usize, bytes: usize) -> Arc<KeptResult> {
        Arc::new(KeptResult {
            id: Uuid::new_v4(),
            at,
            elapsed_ms: 1,
            read: ReadRows {
                connection_id: Uuid::nil(),
                columns: Vec::new(),
                rows: vec![vec![Value::Null]; rows],
                truncated: None,
                shortened_values: 0,
                bytes,
                notes: Vec::new(),
            },
        })
    }

    #[test]
    fn pages_cover_every_row_once() {
        let kept = result(Instant::now(), 250, 0);
        let (mut offset, mut seen, mut pages) = (0, 0, 0);
        loop {
            let page = kept.page(offset, 100);
            seen += page["rows"].as_array().unwrap().len();
            pages += 1;
            match page["next_offset"].as_u64() {
                Some(next) => offset = next as usize,
                None => break,
            }
        }
        assert_eq!((seen, pages), (250, 3));
        assert_eq!(kept.page(usize::MAX, 100)["rows"], json!([]));
    }

    #[test]
    fn stale_schemas_are_dropped_unless_in_use() {
        let at = Instant::now();
        let slot = || -> SchemaSlot {
            Arc::new(AsyncMutex::new(Some(LoadedSchema {
                scope: EditorScope {
                    connection_id: Uuid::nil(),
                    database: String::new(),
                    engine: sqlly_core::DatabaseType::Postgres,
                    tables: Default::default(),
                },
                at,
                outcome: Err("no such database".into()),
            })))
        };
        let used = slot();
        let mut schemas = HashMap::from([
            ((Uuid::nil(), "used".to_string()), used.clone()),
            ((Uuid::nil(), "idle".to_string()), slot()),
        ]);
        forget_stale(&mut schemas, at);
        assert_eq!(schemas.len(), 2);
        forget_stale(&mut schemas, at + FAILED_SCHEMA_LIFE);
        assert_eq!(schemas.len(), 1);
        drop(used);
        forget_stale(&mut schemas, at + FAILED_SCHEMA_LIFE);
        assert!(schemas.is_empty());
    }

    #[test]
    fn old_and_oversized_results_are_dropped() {
        let start = Instant::now();
        let mut results = Results::default();
        let first = result(start, 1, 10);
        results.keep(first.clone());
        assert!(results.get(first.id, start).is_some());
        assert!(results.get(first.id, start + RESULT_LIFE).is_none());

        let big = result(start, 1, MAX_KEPT_BYTES);
        let next = result(start, 1, 1);
        results.keep(big.clone());
        assert!(results.get(big.id, start).is_some(), "the latest stays");
        results.keep(next.clone());
        assert!(results.get(big.id, start).is_none());
        assert!(results.remove(next.id));
        assert!(!results.remove(next.id));
    }
}
