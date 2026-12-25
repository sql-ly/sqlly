use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use chrono::DateTime;
use sqlly_lance::{
    BackendKind, DataType, DistanceMetric, Field, FilterSemantics, IndexMetadata, RunProvenance,
    Schema, ScoreKind, ScoreSemantics, SdkVersions, SearchExecution, VersionMetadata,
};

use super::*;

struct FakeSlot<T> {
    state: Mutex<FakeSlotState<T>>,
    wake: Condvar,
    default: T,
}

struct FakeSlotState<T> {
    pending: bool,
    replies: VecDeque<BackendResult<T>>,
}

impl<T: Clone> FakeSlot<T> {
    fn new(default: T) -> Self {
        Self {
            state: Mutex::new(FakeSlotState {
                pending: false,
                replies: VecDeque::new(),
            }),
            wake: Condvar::new(),
            default,
        }
    }

    fn pend(&self) {
        self.state.lock().unwrap().pending = true;
    }

    fn complete(&self, reply: BackendResult<T>) {
        let mut state = self.state.lock().unwrap();
        state.replies.push_back(reply);
        self.wake.notify_all();
    }

    fn take(&self, cancellation: &CancellationToken) -> BackendResult<T> {
        let mut state = self.state.lock().unwrap();
        loop {
            if let Some(reply) = state.replies.pop_front() {
                return reply;
            }
            if cancellation.is_cancelled() {
                return Err(BackendError::cancelled());
            }
            if !state.pending {
                return Ok(self.default.clone());
            }
            let (next, _) = self
                .wake
                .wait_timeout(state, Duration::from_millis(2))
                .unwrap();
            state = next;
        }
    }
}

pub struct FakeBackend {
    schema: FakeSlot<SchemaMetadata>,
    indexes: FakeSlot<IndexList>,
    versions: FakeSlot<VersionList>,
    scan: FakeSlot<TableRows>,
    search: FakeSlot<SearchRows>,
    pub scan_requests: Mutex<Vec<ScanRequest>>,
    pub page_requests: Mutex<Vec<PageRequest>>,
    pub full_row_requests: Mutex<Vec<PageRequest>>,
    /// The rows `full_row` reads from (by key or by offset).
    pub full_rows: Mutex<TableRows>,
    pub summary_requests: Mutex<Vec<(Option<u64>, String)>>,
    pub summary_replies: Mutex<VecDeque<BackendResult<TableRows>>>,
    pub search_requests: Mutex<Vec<SearchRequest>>,
    /// Questions `embed_question` was asked to embed, with the model.
    pub question_requests: Mutex<Vec<(String, String)>>,
    pub question_vector: Mutex<Vec<f32>>,
    pub scan_calls: AtomicUsize,
    pub search_calls: AtomicUsize,
    pub cancellation_observed: AtomicBool,
}

impl Default for FakeBackend {
    fn default() -> Self {
        Self {
            schema: FakeSlot::new(schema_metadata()),
            indexes: FakeSlot::new(index_list()),
            versions: FakeSlot::new(version_list()),
            scan: FakeSlot::new(table_rows()),
            search: FakeSlot::new(search_rows()),
            scan_requests: Mutex::new(Vec::new()),
            page_requests: Mutex::new(Vec::new()),
            full_row_requests: Mutex::new(Vec::new()),
            full_rows: Mutex::new(table_rows()),
            summary_requests: Mutex::new(Vec::new()),
            summary_replies: Mutex::new(VecDeque::new()),
            search_requests: Mutex::new(Vec::new()),
            question_requests: Mutex::new(Vec::new()),
            question_vector: Mutex::new(vec![0.0, 0.0, 1.0]),
            scan_calls: AtomicUsize::new(0),
            search_calls: AtomicUsize::new(0),
            cancellation_observed: AtomicBool::new(false),
        }
    }
}

impl FakeBackend {
    pub fn pend_scan(&self) {
        self.scan.pend();
    }

    pub fn complete_scan(&self, reply: BackendResult<TableRows>) {
        self.scan.complete(reply);
    }

    pub fn pend_schema(&self) {
        self.schema.pend();
    }

    pub fn complete_schema(&self, reply: BackendResult<SchemaMetadata>) {
        self.schema.complete(reply);
    }

    pub fn fail_indexes(&self, error: BackendError) {
        self.indexes.complete(Err(error));
    }

    pub fn fail_versions(&self, error: BackendError) {
        self.versions.complete(Err(error));
    }

    pub fn empty_indexes(&self) {
        self.indexes.complete(Ok(IndexList {
            indices: Vec::new(),
            ..index_list()
        }));
    }

    pub fn empty_versions(&self) {
        self.versions.complete(Ok(VersionList {
            versions: Vec::new(),
            ..version_list()
        }));
    }

    fn observe(&self, cancellation: &CancellationToken) {
        if cancellation.is_cancelled() {
            self.cancellation_observed.store(true, Ordering::SeqCst);
        }
    }
}

#[async_trait::async_trait]
impl LanceBackend for FakeBackend {
    async fn schema(
        &self,
        _table: &str,
        _version: Option<u64>,
        cancellation: CancellationToken,
    ) -> BackendResult<SchemaMetadata> {
        self.observe(&cancellation);
        self.schema.take(&cancellation)
    }

    async fn indexes(
        &self,
        _table: &str,
        _version: Option<u64>,
        cancellation: CancellationToken,
    ) -> BackendResult<IndexList> {
        self.observe(&cancellation);
        self.indexes.take(&cancellation)
    }

    async fn versions(
        &self,
        _table: &str,
        cancellation: CancellationToken,
    ) -> BackendResult<VersionList> {
        self.observe(&cancellation);
        self.versions.take(&cancellation)
    }

    async fn scan(
        &self,
        request: ScanRequest,
        cancellation: CancellationToken,
    ) -> BackendResult<TableRows> {
        self.scan_calls.fetch_add(1, Ordering::SeqCst);
        self.scan_requests.lock().unwrap().push(request);
        self.observe(&cancellation);
        let result = self.scan.take(&cancellation);
        self.observe(&cancellation);
        result
    }

    async fn search(
        &self,
        request: SearchRequest,
        cancellation: CancellationToken,
    ) -> BackendResult<SearchRows> {
        self.search_calls.fetch_add(1, Ordering::SeqCst);
        self.search_requests.lock().unwrap().push(request);
        self.observe(&cancellation);
        let result = self.search.take(&cancellation);
        self.observe(&cancellation);
        result
    }

    /// Pages share the scan slot so tests pend and complete them the
    /// same way; the projection is applied to the canned rows.
    async fn page(
        &self,
        request: PageRequest,
        cancellation: CancellationToken,
    ) -> BackendResult<PageRows> {
        self.scan_calls.fetch_add(1, Ordering::SeqCst);
        self.page_requests.lock().unwrap().push(request.clone());
        self.observe(&cancellation);
        let result = self.scan.take(&cancellation);
        self.observe(&cancellation);
        result.map(|table| PageRows {
            table: project(table, &request.projection),
            elapsed_ms: 3,
        })
    }

    async fn overview(
        &self,
        _table: &str,
        _version: Option<u64>,
        cancellation: CancellationToken,
    ) -> BackendResult<OverviewData> {
        self.observe(&cancellation);
        Ok(overview_data())
    }

    async fn embed_question(
        &self,
        settings: crate::lance::query_input_model::EmbedderSettings,
        text: String,
        cancellation: CancellationToken,
    ) -> BackendResult<Vec<f32>> {
        self.observe(&cancellation);
        self.question_requests
            .lock()
            .unwrap()
            .push((text, settings.model.provider.clone()));
        let vector = self.question_vector.lock().unwrap().clone();
        checked_question_vector(vector, settings.model.dimensions)
    }

    async fn full_row(
        &self,
        request: PageRequest,
        cancellation: CancellationToken,
    ) -> BackendResult<Vec<CellValue>> {
        self.full_row_requests.lock().unwrap().push(request.clone());
        self.observe(&cancellation);
        let source = self.full_rows.lock().unwrap().clone();
        let row = match &request.key {
            Some(key) => {
                let column = source
                    .columns
                    .iter()
                    .position(|column| column.name == key.column);
                let matches: Vec<usize> = (0..source.rows.len())
                    .filter(|row| {
                        column.is_some_and(|column| {
                            key_matches(&key.value, &source.rows[*row][column])
                        })
                    })
                    .collect();
                match matches.as_slice() {
                    [] => return Err(key_missing(key)),
                    [row] => *row,
                    _ => return Err(key_not_unique(key)),
                }
            }
            None => request.offset,
        };
        let table = project(source, &request.projection);
        Ok(table
            .rows
            .get(row)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .map(|cell| match cell {
                CellValue::String(text) => CellValue::String(text.replace("; 3]", "]")),
                other => other,
            })
            .collect())
    }

    async fn summary_query(
        &self,
        _table: &str,
        version: Option<u64>,
        sql: String,
        cancellation: CancellationToken,
    ) -> BackendResult<TableRows> {
        self.summary_requests.lock().unwrap().push((version, sql));
        self.observe(&cancellation);
        self.summary_replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err(BackendError::new(LanceErrorKind::Unsupported, "")))
    }
}

fn key_matches(key: &RowKeyValue, cell: &CellValue) -> bool {
    match (key, cell) {
        (RowKeyValue::Signed(key), CellValue::I64(value)) => key == value,
        (RowKeyValue::Unsigned(key), CellValue::I64(value)) => {
            u64::try_from(*value).is_ok_and(|value| value == *key)
        }
        (RowKeyValue::Text(key), CellValue::String(value)) => key == value,
        _ => false,
    }
}

/// A local embedded overview with an exact count and capabilities parsed
/// the way they are serialized (their constructors are crate-private).
pub fn overview_data() -> OverviewData {
    let capabilities: Capabilities = serde_json::from_value(serde_json::json!({
        "backend": "embedded_lance_db",
        "sdk": {"arrow": "a", "datafusion": "d", "lance": "l", "lancedb": "ldb"},
        "entries": {
            "sql_select": {"state": "supported", "reason": null},
            "mutations": {"state": "permission_denied", "reason": "Open the table through the writable path with the profile's write opt-in."}
        }
    }))
    .expect("capabilities fixture");
    OverviewData {
        overview: TableOverview {
            table: "chunks".into(),
            backend: BackendKind::EmbeddedLanceDb,
            resolved_version: 7,
            rows: sqlly_lance::RowCount::Exact(2),
            data_size: sqlly_lance::DataSize::CurrentVersionDataFiles(4_096),
            storage_location: "/tmp/chunks.lance".into(),
            last_updated: DateTime::from_timestamp(1_700_000_000, 0),
            format_version: Some("2.0".into()),
            fragment_count: Some(1),
            index_count: Some(1),
            storage_summary: None,
            schema: schema_metadata(),
        },
        remote: None,
        capabilities,
    }
}

fn project(mut table: TableRows, projection: &[String]) -> TableRows {
    if projection.is_empty() {
        return table;
    }
    let indexes: Vec<usize> = projection
        .iter()
        .filter_map(|name| table.columns.iter().position(|column| &column.name == name))
        .collect();
    table.columns = indexes
        .iter()
        .map(|index| table.columns[*index].clone())
        .collect();
    table.rows = table
        .rows
        .into_iter()
        .map(|row| indexes.iter().map(|index| row[*index].clone()).collect())
        .collect();
    table
}

pub fn schema_metadata() -> SchemaMetadata {
    let vector = Field::new(
        "embedding",
        DataType::FixedSizeList(Arc::new(Field::new("item", DataType::Float32, true)), 3),
        false,
    );
    SchemaMetadata {
        table: "chunks".into(),
        resolved_version: 7,
        arrow_schema: Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("text", DataType::Utf8, true),
            vector.clone(),
        ])),
        vector_candidates: vec![sqlly_lance::VectorColumn {
            path: "embedding".into(),
            dimensions: 3,
            element_type: DataType::Float32,
            nullable: false,
            metadata: Default::default(),
        }],
    }
}

pub fn table_rows() -> TableRows {
    TableRows {
        columns: vec![
            ResultColumn {
                name: "id".into(),
                data_type: "Int64".into(),
                nullable: false,
            },
            ResultColumn {
                name: "text".into(),
                data_type: "Utf8".into(),
                nullable: true,
            },
            ResultColumn {
                name: "embedding".into(),
                data_type: "FixedSizeList(Float32, 3)".into(),
                nullable: false,
            },
        ],
        rows: vec![
            vec![
                CellValue::I64(1),
                CellValue::String("first record".into()),
                CellValue::String("[1.0, 0.0, 0.0; 3]".into()),
            ],
            vec![
                CellValue::I64(2),
                CellValue::Null,
                CellValue::String("[0.0, 1.0, 0.0; 3]".into()),
            ],
        ],
        resolved_version: 7,
    }
}

pub fn search_rows() -> SearchRows {
    let mut table = table_rows();
    table.columns.push(ResultColumn {
        name: "_distance".into(),
        data_type: "Float32".into(),
        nullable: true,
    });
    for (row, distance) in table.rows.iter_mut().zip([0.125, 0.5]) {
        row.push(CellValue::F64(distance));
    }
    SearchRows {
        table,
        provenance: SearchProvenance {
            run: RunProvenance {
                backend: BackendKind::EmbeddedLanceDb,
                sdk: SdkVersions {
                    arrow: "test".into(),
                    datafusion: "test".into(),
                    lance: "test".into(),
                    lancedb: Some("test".into()),
                },
                tables: vec![sqlly_lance::ResolvedTable {
                    table: "chunks".into(),
                    registration_name: "chunks".into(),
                    version: 7,
                }],
            },
            execution: SearchExecution::Exact,
            execution_plan: None,
            score: ScoreSemantics {
                column: "_distance".into(),
                kind: ScoreKind::NativeDistance,
                metric: DistanceMetric::L2,
                smaller_is_better: true,
            },
            filter: FilterSemantics::NotRequested,
        },
        elapsed_ms: 12,
    }
}

fn index_list() -> IndexList {
    IndexList {
        table: "chunks".into(),
        resolved_version: 7,
        indices: vec![IndexMetadata {
            id: Some("index-1".into()),
            name: "embedding_idx".into(),
            index_type: "IVF_PQ".into(),
            type_url: None,
            columns: vec!["embedding".into()],
            field_ids: Some(vec![2]),
            dataset_versions: Some(vec![7]),
            index_versions: Some(vec![1]),
            created_at: DateTime::from_timestamp(1_700_000_000, 0),
            indexed_rows: Some(2),
            unindexed_rows: Some(0),
            size_bytes: Some(4_096),
            segment_count: Some(1),
            details: Some(serde_json::json!({"metric": "l2"})),
        }],
    }
}

fn version_list() -> VersionList {
    VersionList {
        table: "chunks".into(),
        resolved_version: 7,
        versions: vec![VersionMetadata {
            version: 7,
            timestamp: DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
            metadata: Default::default(),
            manifest_size: Some(2_048),
        }],
    }
}
