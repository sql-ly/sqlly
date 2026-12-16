//! The open-source LanceDB REST server for managed (`db://`) tests: the
//! `RestAdapter` from `lance-namespace-impls` over a directory namespace in a
//! temp dir, on a loopback port the OS picks.
//!
//! One shim: the LanceDB 0.42.1 remote client's describe-table call does not
//! ask for detailed metadata, and the directory namespace then leaves out the
//! table version the client requires (LanceDB Cloud always returns it). The
//! wrapper below turns detailed metadata on for describe-table and forwards
//! every other call unchanged. The namespace also names some schema types
//! differently from the Lance JSON schema the client parses (`utf8` for
//! `string`, `float32` for `float`, ...); the wrapper renames them in the
//! describe-table response, as LanceDB Cloud's own responses use the Lance
//! names.
//!
//! And one wire difference the wrapper cannot reach: the client sends a
//! query's projection and query vector as JSON arrays (`"columns": ["id"]`,
//! `"vector": [0.1, ...]`), while the namespace REST adapter expects
//! `{"column_names": [...]}` and `{"single_vector": [...]}`, and the same
//! for a full-text query (`{"query": ...}` vs `{"string_query": {...}}`,
//! which the adapter otherwise silently ignores), and the statistics call
//! carries no JSON body while the adapter requires one. A small HTTP
//! proxy in front of the adapter rewrites that field and forwards everything
//! else byte for byte; the tests talk to the proxy.

#![allow(dead_code)]

use std::sync::Arc;

use arrow_array::types::Float32Type;
use arrow_array::{FixedSizeListArray, Int64Array, RecordBatch, StringArray};
use arrow_schema::{DataType, Field, Schema};
use async_trait::async_trait;
use bytes::Bytes;
use lance_namespace::LanceNamespace;
use lance_namespace::Result;
use lance_namespace::models::*;
use lance_namespace_impls::{
    DirectoryNamespaceBuilder, RestAdapter, RestAdapterConfig, RestAdapterHandle,
};

/// The API key the seeded server is reached with; the server ignores it, the
/// tests check it never appears in errors.
pub const API_KEY: &str = "sk_sqlly_rest_marker_key";
pub const DIM: i32 = 4;
/// Rows in the seeded `docs` table (half per version).
pub const ROWS: i64 = 40;

/// A running server; shuts down and deletes its data when dropped.
pub struct RestServer {
    _dir: tempfile::TempDir,
    handle: RestAdapterHandle,
    proxy: tokio::task::JoinHandle<()>,
    pub url: String,
}

impl RestServer {
    /// Start the server and its proxy; the proxy listens on `port` (0 lets
    /// the OS pick a free one), the adapter on a free port behind it.
    pub async fn start(port: u16) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let backend = DirectoryNamespaceBuilder::new(dir.path().to_str().unwrap())
            .build()
            .await
            .unwrap();
        let handle = RestAdapter::new(
            Arc::new(DetailedDescribe(Arc::new(backend))),
            RestAdapterConfig {
                host: "127.0.0.1".into(),
                port: 0,
            },
        )
        .start()
        .await
        .unwrap();
        let upstream = format!("http://127.0.0.1:{}", handle.port());
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
            .await
            .unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(Proxy {
            upstream,
            client: reqwest::Client::new(),
        });
        let app = axum::Router::new().fallback(proxy).with_state(state);
        let proxy = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            _dir: dir,
            handle,
            proxy,
            url,
        }
    }
}

struct Proxy {
    upstream: String,
    client: reqwest::Client,
}

async fn proxy(
    axum::extract::State(state): axum::extract::State<Arc<Proxy>>,
    request: axum::extract::Request,
) -> axum::response::Response {
    use axum::http::header::{CONNECTION, CONTENT_LENGTH, HOST, TRANSFER_ENCODING};
    let (parts, body) = request.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    let body = rewrite_projection(parts.uri.path(), body);
    let target = format!(
        "{}{}",
        state.upstream,
        parts
            .uri
            .path_and_query()
            .map(|value| value.as_str())
            .unwrap_or("/")
    );
    // Body-less POSTs (the statistics call) get the empty JSON object the
    // adapter insists on.
    let (body, empty_json) = if parts.method == axum::http::Method::POST && body.is_empty() {
        (Bytes::from_static(b"{}"), true)
    } else {
        (body, false)
    };
    let mut forward = state.client.request(parts.method, target);
    if empty_json {
        forward = forward.header("content-type", "application/json");
    }
    for (name, value) in &parts.headers {
        if name != HOST && name != CONTENT_LENGTH && name != CONNECTION {
            forward = forward.header(name, value);
        }
    }
    let upstream = forward.body(body).send().await.unwrap();
    let mut response = axum::response::Response::builder().status(upstream.status());
    for (name, value) in upstream.headers() {
        if name != TRANSFER_ENCODING && name != CONTENT_LENGTH && name != CONNECTION {
            response = response.header(name, value);
        }
    }
    let bytes = upstream.bytes().await.unwrap();
    response.body(axum::body::Body::from(bytes)).unwrap()
}

/// `"columns": [..]` / `{alias: expr}` → the namespace's `column_names` /
/// `column_aliases` object, `"vector": [..]` → `single_vector` /
/// `multi_vector`, and a plain-string `full_text_query` → `string_query`,
/// at the top level or under `query`.
fn rewrite_projection(path: &str, body: Bytes) -> Bytes {
    let is_query = ["/query", "/explain_plan", "/analyze_plan"]
        .iter()
        .any(|suffix| path.trim_end_matches('/').ends_with(suffix));
    if !is_query {
        return body;
    }
    let Ok(mut json) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return body;
    };
    fn fix(object: &mut serde_json::Value) {
        if let Some(vector) = object.get_mut("vector") {
            let wrapped = match vector.take() {
                serde_json::Value::Array(values) if values.is_empty() => serde_json::json!({}),
                serde_json::Value::Array(values) if values.iter().all(|v| v.is_array()) => {
                    serde_json::json!({ "multi_vector": values })
                }
                serde_json::Value::Array(values) => serde_json::json!({ "single_vector": values }),
                other => other,
            };
            *vector = wrapped;
        }
        if let Some(text) = object.get_mut("full_text_query")
            && text.get("query").is_some_and(serde_json::Value::is_string)
        {
            *text = serde_json::json!({ "string_query": text.take() });
        }
        let Some(columns) = object.get_mut("columns") else {
            return;
        };
        let wrapped = match columns.take() {
            serde_json::Value::Array(names) => serde_json::json!({ "column_names": names }),
            serde_json::Value::Object(aliases)
                if !aliases.contains_key("column_names")
                    && !aliases.contains_key("column_aliases") =>
            {
                serde_json::json!({ "column_aliases": aliases })
            }
            other => other,
        };
        *columns = wrapped;
    }
    fix(&mut json);
    if let Some(query) = json.get_mut("query") {
        fix(query);
    }
    Bytes::from(serde_json::to_vec(&json).unwrap())
}

impl Drop for RestServer {
    fn drop(&mut self) {
        self.proxy.abort();
        self.handle.shutdown();
    }
}

pub fn docs_batch(start: i64, count: i64) -> RecordBatch {
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("category", DataType::Utf8, false),
        Field::new("body", DataType::Utf8, false),
        Field::new(
            "vector",
            DataType::FixedSizeList(Arc::new(Field::new("item", DataType::Float32, true)), DIM),
            false,
        ),
    ]));
    let ids: Vec<i64> = (start..start + count).collect();
    let categories: Vec<&str> = ids
        .iter()
        .map(|id| if id % 2 == 0 { "even" } else { "odd" })
        .collect();
    let bodies: Vec<String> = ids
        .iter()
        .map(|id| {
            if id % 10 == 7 {
                format!("row {id} mentions the pelican keyword")
            } else {
                format!("row {id} is ordinary filler text")
            }
        })
        .collect();
    let vectors = FixedSizeListArray::from_iter_primitive::<Float32Type, _, _>(
        ids.iter().map(|id| {
            let x = *id as f32;
            Some(vec![Some(x), Some(0.0), Some(0.0), Some(1.0)])
        }),
        DIM,
    );
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(ids)),
            Arc::new(StringArray::from(categories)),
            Arc::new(StringArray::from(bodies)),
            Arc::new(vectors),
        ],
    )
    .unwrap()
}

/// Two tables written through the REST client: `docs` (two versions and a
/// full-text index on `body`) and `notes`.
pub async fn seed(url: &str) {
    let connection = lancedb::connect("db://sqlly-test")
        .api_key(API_KEY)
        .region("us-east-1")
        .host_override(url)
        .execute()
        .await
        .unwrap();
    let docs = connection
        .create_table("docs", docs_batch(0, ROWS / 2))
        .execute()
        .await
        .unwrap();
    docs.add(docs_batch(ROWS / 2, ROWS / 2))
        .execute()
        .await
        .unwrap();
    docs.create_index(
        &["body"],
        lancedb::index::Index::FTS(lancedb::index::scalar::FtsIndexBuilder::default()),
    )
    .execute()
    .await
    .unwrap();
    connection
        .create_table("notes", docs_batch(100, 3))
        .execute()
        .await
        .unwrap();
}

/// Rename namespace JSON type names to the Lance JSON schema names.
fn lance_type_names(field: &mut JsonArrowField) {
    let data_type = field.r#type.as_mut();
    let renamed = match data_type.r#type.as_str() {
        "utf8" => Some("string"),
        "large_utf8" => Some("large_string"),
        "float16" => Some("halffloat"),
        "float32" => Some("float"),
        "float64" => Some("double"),
        "date32" => Some("date32:day"),
        "date64" => Some("date64:ms"),
        _ => None,
    };
    if let Some(renamed) = renamed {
        data_type.r#type = renamed.to_owned();
    }
    for child in data_type.fields.iter_mut().flatten() {
        lance_type_names(child);
    }
}

struct DetailedDescribe(Arc<dyn LanceNamespace>);

impl std::fmt::Debug for DetailedDescribe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DetailedDescribe")
    }
}

#[async_trait]
impl LanceNamespace for DetailedDescribe {
    fn namespace_id(&self) -> String {
        self.0.namespace_id()
    }

    async fn list_namespaces(
        &self,
        request: ListNamespacesRequest,
    ) -> Result<ListNamespacesResponse> {
        self.0.list_namespaces(request).await
    }

    async fn describe_namespace(
        &self,
        request: DescribeNamespaceRequest,
    ) -> Result<DescribeNamespaceResponse> {
        self.0.describe_namespace(request).await
    }

    async fn create_namespace(
        &self,
        request: CreateNamespaceRequest,
    ) -> Result<CreateNamespaceResponse> {
        self.0.create_namespace(request).await
    }

    async fn drop_namespace(&self, request: DropNamespaceRequest) -> Result<DropNamespaceResponse> {
        self.0.drop_namespace(request).await
    }

    async fn namespace_exists(&self, request: NamespaceExistsRequest) -> Result<()> {
        self.0.namespace_exists(request).await
    }

    async fn list_tables(&self, request: ListTablesRequest) -> Result<ListTablesResponse> {
        self.0.list_tables(request).await
    }

    async fn describe_table(&self, request: DescribeTableRequest) -> Result<DescribeTableResponse> {
        let mut request = request;
        request.load_detailed_metadata.get_or_insert(true);
        let mut response = self.0.describe_table(request).await?;
        if let Some(schema) = response.schema.as_mut() {
            for field in &mut schema.fields {
                lance_type_names(field);
            }
        }
        Ok(response)
    }

    async fn register_table(&self, request: RegisterTableRequest) -> Result<RegisterTableResponse> {
        self.0.register_table(request).await
    }

    async fn table_exists(&self, request: TableExistsRequest) -> Result<()> {
        self.0.table_exists(request).await
    }

    async fn drop_table(&self, request: DropTableRequest) -> Result<DropTableResponse> {
        self.0.drop_table(request).await
    }

    async fn deregister_table(
        &self,
        request: DeregisterTableRequest,
    ) -> Result<DeregisterTableResponse> {
        self.0.deregister_table(request).await
    }

    async fn count_table_rows(&self, request: CountTableRowsRequest) -> Result<i64> {
        self.0.count_table_rows(request).await
    }

    async fn create_table(
        &self,
        request: CreateTableRequest,
        request_data: Bytes,
    ) -> Result<CreateTableResponse> {
        self.0.create_table(request, request_data).await
    }

    async fn declare_table(&self, request: DeclareTableRequest) -> Result<DeclareTableResponse> {
        self.0.declare_table(request).await
    }

    async fn insert_into_table(
        &self,
        request: InsertIntoTableRequest,
        request_data: Bytes,
    ) -> Result<InsertIntoTableResponse> {
        self.0.insert_into_table(request, request_data).await
    }

    async fn merge_insert_into_table(
        &self,
        request: MergeInsertIntoTableRequest,
        request_data: Bytes,
    ) -> Result<MergeInsertIntoTableResponse> {
        self.0.merge_insert_into_table(request, request_data).await
    }

    async fn update_table(&self, request: UpdateTableRequest) -> Result<UpdateTableResponse> {
        self.0.update_table(request).await
    }

    async fn delete_from_table(
        &self,
        request: DeleteFromTableRequest,
    ) -> Result<DeleteFromTableResponse> {
        self.0.delete_from_table(request).await
    }

    async fn query_table(&self, request: QueryTableRequest) -> Result<Bytes> {
        self.0.query_table(request).await
    }

    async fn create_table_index(
        &self,
        request: CreateTableIndexRequest,
    ) -> Result<CreateTableIndexResponse> {
        self.0.create_table_index(request).await
    }

    async fn list_table_indices(
        &self,
        request: ListTableIndicesRequest,
    ) -> Result<ListTableIndicesResponse> {
        self.0.list_table_indices(request).await
    }

    async fn describe_table_index_stats(
        &self,
        request: DescribeTableIndexStatsRequest,
    ) -> Result<DescribeTableIndexStatsResponse> {
        self.0.describe_table_index_stats(request).await
    }

    async fn describe_transaction(
        &self,
        request: DescribeTransactionRequest,
    ) -> Result<DescribeTransactionResponse> {
        self.0.describe_transaction(request).await
    }

    async fn alter_transaction(
        &self,
        request: AlterTransactionRequest,
    ) -> Result<AlterTransactionResponse> {
        self.0.alter_transaction(request).await
    }

    async fn create_table_scalar_index(
        &self,
        request: CreateTableIndexRequest,
    ) -> Result<CreateTableScalarIndexResponse> {
        self.0.create_table_scalar_index(request).await
    }

    async fn drop_table_index(
        &self,
        request: DropTableIndexRequest,
    ) -> Result<DropTableIndexResponse> {
        self.0.drop_table_index(request).await
    }

    async fn list_all_tables(&self, request: ListTablesRequest) -> Result<ListTablesResponse> {
        self.0.list_all_tables(request).await
    }

    async fn restore_table(&self, request: RestoreTableRequest) -> Result<RestoreTableResponse> {
        self.0.restore_table(request).await
    }

    async fn rename_table(&self, request: RenameTableRequest) -> Result<RenameTableResponse> {
        self.0.rename_table(request).await
    }

    async fn list_table_versions(
        &self,
        request: ListTableVersionsRequest,
    ) -> Result<ListTableVersionsResponse> {
        self.0.list_table_versions(request).await
    }

    async fn create_table_version(
        &self,
        request: CreateTableVersionRequest,
    ) -> Result<CreateTableVersionResponse> {
        self.0.create_table_version(request).await
    }

    async fn describe_table_version(
        &self,
        request: DescribeTableVersionRequest,
    ) -> Result<DescribeTableVersionResponse> {
        self.0.describe_table_version(request).await
    }

    async fn batch_delete_table_versions(
        &self,
        request: BatchDeleteTableVersionsRequest,
    ) -> Result<BatchDeleteTableVersionsResponse> {
        self.0.batch_delete_table_versions(request).await
    }

    async fn batch_create_table_versions(
        &self,
        request: BatchCreateTableVersionsRequest,
    ) -> Result<BatchCreateTableVersionsResponse> {
        self.0.batch_create_table_versions(request).await
    }

    async fn batch_commit_tables(
        &self,
        request: BatchCommitTablesRequest,
    ) -> Result<BatchCommitTablesResponse> {
        self.0.batch_commit_tables(request).await
    }

    async fn update_table_schema_metadata(
        &self,
        request: UpdateTableSchemaMetadataRequest,
    ) -> Result<UpdateTableSchemaMetadataResponse> {
        self.0.update_table_schema_metadata(request).await
    }

    async fn update_field_metadata(
        &self,
        request: UpdateFieldMetadataRequest,
    ) -> Result<UpdateFieldMetadataResponse> {
        self.0.update_field_metadata(request).await
    }

    async fn get_table_stats(
        &self,
        request: GetTableStatsRequest,
    ) -> Result<GetTableStatsResponse> {
        self.0.get_table_stats(request).await
    }

    async fn explain_table_query_plan(
        &self,
        request: ExplainTableQueryPlanRequest,
    ) -> Result<String> {
        self.0.explain_table_query_plan(request).await
    }

    async fn analyze_table_query_plan(
        &self,
        request: AnalyzeTableQueryPlanRequest,
    ) -> Result<String> {
        self.0.analyze_table_query_plan(request).await
    }

    async fn alter_table_add_columns(
        &self,
        request: AlterTableAddColumnsRequest,
    ) -> Result<AlterTableAddColumnsResponse> {
        self.0.alter_table_add_columns(request).await
    }

    async fn alter_table_alter_columns(
        &self,
        request: AlterTableAlterColumnsRequest,
    ) -> Result<AlterTableAlterColumnsResponse> {
        self.0.alter_table_alter_columns(request).await
    }

    async fn alter_table_drop_columns(
        &self,
        request: AlterTableDropColumnsRequest,
    ) -> Result<AlterTableDropColumnsResponse> {
        self.0.alter_table_drop_columns(request).await
    }

    async fn alter_table_backfill_columns(
        &self,
        request: AlterTableBackfillColumnsRequest,
    ) -> Result<AlterTableBackfillColumnsResponse> {
        self.0.alter_table_backfill_columns(request).await
    }

    async fn refresh_materialized_view(
        &self,
        request: RefreshMaterializedViewRequest,
    ) -> Result<RefreshMaterializedViewResponse> {
        self.0.refresh_materialized_view(request).await
    }

    async fn create_materialized_view(
        &self,
        request: CreateMaterializedViewRequest,
    ) -> Result<CreateMaterializedViewResponse> {
        self.0.create_materialized_view(request).await
    }

    async fn list_table_tags(
        &self,
        request: ListTableTagsRequest,
    ) -> Result<ListTableTagsResponse> {
        self.0.list_table_tags(request).await
    }

    async fn get_table_tag_version(
        &self,
        request: GetTableTagVersionRequest,
    ) -> Result<GetTableTagVersionResponse> {
        self.0.get_table_tag_version(request).await
    }

    async fn create_table_tag(
        &self,
        request: CreateTableTagRequest,
    ) -> Result<CreateTableTagResponse> {
        self.0.create_table_tag(request).await
    }

    async fn delete_table_tag(
        &self,
        request: DeleteTableTagRequest,
    ) -> Result<DeleteTableTagResponse> {
        self.0.delete_table_tag(request).await
    }

    async fn update_table_tag(
        &self,
        request: UpdateTableTagRequest,
    ) -> Result<UpdateTableTagResponse> {
        self.0.update_table_tag(request).await
    }

    async fn create_table_branch(
        &self,
        request: CreateTableBranchRequest,
    ) -> Result<CreateTableBranchResponse> {
        self.0.create_table_branch(request).await
    }

    async fn list_table_branches(
        &self,
        request: ListTableBranchesRequest,
    ) -> Result<ListTableBranchesResponse> {
        self.0.list_table_branches(request).await
    }

    async fn delete_table_branch(
        &self,
        request: DeleteTableBranchRequest,
    ) -> Result<DeleteTableBranchResponse> {
        self.0.delete_table_branch(request).await
    }
}
