//! `sqlly lance`: inspect, search, explain, and maintain Lance datasets and LanceDB directories.

use std::path::Path;

use anyhow::{Context, Result, bail};
use clap::{Subcommand, ValueEnum};
use comfy_table::{Cell, Table};
use futures::TryStreamExt;
use serde::Serialize;
use sqlly_lance::ddl::{ApprovedCatalogAction, CatalogIntent};
use sqlly_lance::search_modes::{
    DEFAULT_RRF_RANK_CONSTANT, FullTextSearchRequest, HybridSearchRequest,
};
use sqlly_lance::{
    CancellationToken, DataSize, DistanceMetric, ExplainMode, ExplainRequest, ExplainTarget,
    FusionStrategy, LanceAdapter, RecordBatch, RowCount, SchemaRef, SearchMode, SearchRequest,
    SqlRequest, SqlTable, StorageSummary, TableOverview, TablePageRequest, batches_to_json_rows,
    referenced_tables,
};
use sqlly_services::mcp::{LanceDiagnoseMissInput, LanceDiagnoseMissResult, diagnose_lance_miss};

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum FusionArg {
    Rrf,
    Linear,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum MetricArg {
    L2,
    Cosine,
    Dot,
    Hamming,
}

impl From<MetricArg> for DistanceMetric {
    fn from(value: MetricArg) -> Self {
        match value {
            MetricArg::L2 => DistanceMetric::L2,
            MetricArg::Cosine => DistanceMetric::Cosine,
            MetricArg::Dot => DistanceMetric::Dot,
            MetricArg::Hamming => DistanceMetric::Hamming,
        }
    }
}

#[derive(Subcommand)]
pub enum LanceAction {
    /// List tables in a LanceDB directory or raw .lance dataset.
    Tables {
        /// Path to a LanceDB directory or raw .lance dataset.
        uri: String,
    },
    /// Show table overview: row count, version, schema, indexes, fragments, and per-column storage stats.
    Overview {
        /// Path to a LanceDB directory or raw .lance dataset.
        uri: String,
        /// Table name (optional for raw .lance datasets or single-table databases).
        #[arg(long)]
        table: Option<String>,
        /// Optional table version to inspect.
        #[arg(long)]
        version: Option<u64>,
    },
    /// List version history for a table.
    Versions {
        uri: String,
        #[arg(long)]
        table: Option<String>,
        /// Maximum number of versions to show (newest first).
        #[arg(long, default_value_t = 30)]
        limit: usize,
    },
    /// List vector, scalar, and full-text indexes on a table (including unindexed row counts).
    Indexes {
        uri: String,
        #[arg(long)]
        table: Option<String>,
        #[arg(long)]
        version: Option<u64>,
    },
    /// List branches and tags on a table.
    Refs {
        uri: String,
        #[arg(long)]
        table: Option<String>,
    },
    /// Run a vector similarity search or inspect its execution plan (--explain / --analyze).
    Search {
        uri: String,
        #[arg(long)]
        table: Option<String>,
        /// Vector column name (supports dotted nested paths).
        #[arg(long)]
        column: String,
        /// Query vector as a JSON array of floats, e.g. "[0.1, 0.2, 0.3]".
        #[arg(long)]
        vector: String,
        #[arg(long, default_value_t = 10)]
        k: usize,
        #[arg(long, value_enum, default_value_t = MetricArg::L2)]
        metric: MetricArg,
        /// Bypass vector indexes and run an exact flat scan.
        #[arg(long)]
        exact: bool,
        /// Optional SQL filter expression.
        #[arg(long)]
        filter: Option<String>,
        /// Apply the filter after vector search instead of before.
        #[arg(long)]
        postfilter: bool,
        #[arg(long)]
        nprobes: Option<u32>,
        #[arg(long)]
        refine_factor: Option<u32>,
        /// HNSW ef search parameter.
        #[arg(long)]
        ef: Option<u32>,
        /// Skip searching unindexed delta rows for lower latency.
        #[arg(long)]
        fast_search: bool,
        /// Optional minimum distance threshold.
        #[arg(long)]
        distance_min: Option<f32>,
        /// Optional maximum distance threshold.
        #[arg(long)]
        distance_max: Option<f32>,
        /// Optional table version to search.
        #[arg(long)]
        version: Option<u64>,
        /// Print the query execution plan instead of running the search.
        #[arg(long, conflicts_with = "analyze")]
        explain: bool,
        /// Execute and print the analyzed execution plan with runtime metrics.
        #[arg(long, conflicts_with = "explain")]
        analyze: bool,
    },
    /// Run a full-text search against an FTS-indexed column.
    Fts {
        uri: String,
        #[arg(long)]
        table: Option<String>,
        /// FTS-indexed text column name.
        #[arg(long)]
        column: String,
        /// Search query text.
        #[arg(long)]
        query: String,
        #[arg(long, default_value_t = 10)]
        k: usize,
        #[arg(long)]
        filter: Option<String>,
        #[arg(long)]
        postfilter: bool,
        #[arg(long)]
        version: Option<u64>,
    },
    /// Run a hybrid vector + full-text search with RRF or weighted linear fusion.
    Hybrid {
        /// Path to a LanceDB directory or raw .lance dataset.
        uri: String,
        #[arg(long)]
        table: Option<String>,
        /// Vector column name (optional when the table has a single vector column).
        #[arg(long, alias = "column")]
        vector_column: Option<String>,
        /// Query vector as a JSON array of floats, e.g. "[0.1, 0.2, 0.3]".
        #[arg(long)]
        vector: String,
        /// FTS-indexed text column name (optional when the table has a single FTS index).
        #[arg(long)]
        text_column: Option<String>,
        /// Full-text search query text.
        #[arg(long, alias = "fts")]
        query: String,
        /// Maximum number of fused results to return.
        #[arg(long, alias = "limit", default_value_t = 10)]
        k: usize,
        #[arg(long, value_enum, default_value_t = MetricArg::L2)]
        metric: MetricArg,
        /// Fusion strategy: `rrf` (default) or `linear` (weighted linear fusion using --vector-weight).
        #[arg(long, value_enum)]
        fusion: Option<FusionArg>,
        /// Reciprocal Rank Fusion constant k (default 60). Used when fusion is RRF.
        #[arg(long, default_value_t = DEFAULT_RRF_RANK_CONSTANT)]
        rrf_k: u32,
        /// Vector weight in 0.0..=1.0 for weighted linear fusion (FTS weight = 1 - vector_weight; implies --fusion linear when --fusion is omitted).
        #[arg(long)]
        vector_weight: Option<f32>,
        /// Bypass vector indexes and run an exact flat scan for the vector leg.
        #[arg(long)]
        exact: bool,
        /// Optional SQL filter expression.
        #[arg(long)]
        filter: Option<String>,
        /// Apply the filter after search instead of before.
        #[arg(long)]
        postfilter: bool,
        #[arg(long)]
        nprobes: Option<u32>,
        #[arg(long)]
        refine_factor: Option<u32>,
        #[arg(long)]
        ef: Option<u32>,
        #[arg(long)]
        fast_search: bool,
        #[arg(long)]
        version: Option<u64>,
    },
    /// Run Retrieval Detective to diagnose why an expected record ID was missed or demoted in vector search.
    DiagnoseMiss {
        /// Path to a LanceDB directory or raw .lance dataset.
        uri: String,
        #[arg(long)]
        table: Option<String>,
        /// Query vector as a JSON array of floats, e.g. "[0.1, 0.2, 0.3]".
        #[arg(long, alias = "query-vector")]
        vector: String,
        /// Vector column name (optional when the table has a single vector column).
        #[arg(long, alias = "column")]
        vector_column: Option<String>,
        /// Column name holding stable record IDs.
        #[arg(long)]
        id_column: String,
        /// Expected record ID that was missing from (or demoted in) top-K results.
        #[arg(long)]
        expected_id: String,
        /// Optional text column name to inspect for null/empty text and duplicate crowding.
        #[arg(long)]
        text_column: Option<String>,
        /// Optional SQL filter expression.
        #[arg(long)]
        filter: Option<String>,
        /// Apply the filter after vector search instead of before.
        #[arg(long)]
        postfilter: bool,
        /// Top-K cutoff to diagnose.
        #[arg(long, alias = "k", default_value_t = 10)]
        limit: usize,
        #[arg(long, value_enum, default_value_t = MetricArg::L2)]
        metric: MetricArg,
        /// Diagnose an exact flat scan instead of ANN search.
        #[arg(long)]
        exact: bool,
        #[arg(long)]
        nprobes: Option<u32>,
        #[arg(long)]
        refine_factor: Option<u32>,
        #[arg(long)]
        ef: Option<u32>,
        #[arg(long)]
        version: Option<u64>,
    },
    /// Run a read-only DataFusion SQL query against a LanceDB directory or raw .lance dataset.
    Sql {
        /// Path to a LanceDB directory or raw .lance dataset.
        uri: String,
        /// Positional SQL query (alternative to --query).
        #[arg(value_name = "SQL", allow_hyphen_values = true)]
        sql_pos: Option<String>,
        /// SQL SELECT query (supports vector UDFs: cosine_distance, l2_distance, dot_product, hamming_distance).
        #[arg(long, conflicts_with = "sql_pos", allow_hyphen_values = true)]
        query: Option<String>,
        /// Maximum number of rows to return (0 = unlimited).
        #[arg(long, default_value_t = 500)]
        limit: usize,
        /// Optional dataset version applied to referenced tables.
        #[arg(long)]
        version: Option<u64>,
        /// Register an external Parquet file as a SQL table (`NAME=PATH`) for cross-engine joins. Repeatable.
        #[arg(long = "parquet", value_name = "NAME=PATH")]
        parquet: Vec<String>,
    },
    /// Compact fragments on a table.
    Compact {
        uri: String,
        #[arg(long)]
        table: Option<String>,
        /// Required explicit confirmation before writing to the dataset.
        #[arg(long)]
        yes: bool,
    },
}

fn is_raw_lance_path(uri: &str) -> bool {
    let path = Path::new(uri);
    uri.ends_with(".lance")
        || path.join("_versions").is_dir()
        || path.join("_latest.manifest").is_file()
}

async fn open_adapter(uri: &str, writable: bool) -> Result<LanceAdapter> {
    let path = Path::new(uri);
    if is_raw_lance_path(uri) {
        if writable {
            LanceAdapter::open_writable_raw(path, true)
                .await
                .with_context(|| format!("opening writable raw Lance dataset at `{uri}`"))
        } else {
            LanceAdapter::open_raw(path)
                .await
                .with_context(|| format!("opening raw Lance dataset at `{uri}`"))
        }
    } else if writable {
        LanceAdapter::open_writable_embedded(path, true)
            .await
            .with_context(|| format!("opening writable LanceDB directory at `{uri}`"))
    } else {
        LanceAdapter::open_embedded(path)
            .await
            .with_context(|| format!("opening LanceDB directory at `{uri}`"))
    }
}

async fn list_all_tables(
    adapter: &LanceAdapter,
    cancel: &CancellationToken,
) -> Result<Vec<String>> {
    let mut all = Vec::new();
    let mut start_after = None;
    loop {
        let page = adapter
            .list_tables(
                TablePageRequest {
                    start_after,
                    limit: 500,
                },
                cancel,
            )
            .await
            .context("listing Lance tables")?;
        all.extend(page.tables.into_iter().map(|t| t.name));
        if page.next_cursor.is_none() {
            break;
        }
        start_after = page.next_cursor;
    }
    Ok(all)
}

async fn resolve_table(adapter: &LanceAdapter, explicit: Option<String>) -> Result<String> {
    if let Some(table) = explicit {
        return Ok(table);
    }
    let cancel = CancellationToken::new();
    let tables = list_all_tables(adapter, &cancel).await?;
    match tables.as_slice() {
        [only] => Ok(only.clone()),
        [] => bail!("no tables found in this LanceDB database"),
        many => {
            let names = many.join(", ");
            bail!("multiple tables found ({names}); specify one with --table <name>")
        }
    }
}

async fn resolve_vector_column(
    adapter: &LanceAdapter,
    table: &str,
    version: Option<u64>,
    explicit: Option<String>,
    cancel: &CancellationToken,
) -> Result<String> {
    if let Some(col) = explicit.filter(|c| !c.trim().is_empty()) {
        return Ok(col);
    }
    let schema = adapter
        .schema(table, version, cancel)
        .await
        .with_context(|| format!("inspecting schema for `{table}`"))?;
    match schema.vector_candidates.as_slice() {
        [only] => Ok(only.path.clone()),
        [] => bail!("table `{table}` has no vector columns"),
        many => {
            let names = many
                .iter()
                .map(|v| v.path.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            bail!("table `{table}` has multiple vector columns ({names}); specify --vector-column")
        }
    }
}

async fn resolve_fts_column(
    adapter: &LanceAdapter,
    table: &str,
    version: Option<u64>,
    explicit: Option<String>,
    cancel: &CancellationToken,
) -> Result<String> {
    if let Some(col) = explicit.filter(|c| !c.trim().is_empty()) {
        return Ok(col);
    }
    let indexes = adapter
        .indexes(table, version, cancel)
        .await
        .with_context(|| format!("listing indexes for `{table}`"))?;
    let fts_cols: Vec<String> = indexes
        .indices
        .into_iter()
        .filter(|i| {
            let kind = i.index_type.to_ascii_lowercase();
            kind.contains("fts") || kind.contains("inverted")
        })
        .flat_map(|i| i.columns)
        .collect();
    match fts_cols.as_slice() {
        [only] => Ok(only.clone()),
        [] => bail!(
            "table `{table}` has no full-text index; specify --text-column after creating an FTS index"
        ),
        many => bail!(
            "table `{table}` has multiple FTS columns ({}); specify --text-column",
            many.join(", ")
        ),
    }
}

#[derive(Serialize)]
struct OverviewJson<'a> {
    table: &'a str,
    resolved_version: u64,
    rows: String,
    data_size: String,
    storage_location: &'a str,
    last_updated: Option<String>,
    format_version: Option<&'a str>,
    fragment_count: Option<u64>,
    index_count: Option<u64>,
    column_count: usize,
    storage_summary: Option<&'a StorageSummary>,
}

fn format_row_count(rows: &RowCount) -> String {
    match rows {
        RowCount::Exact(n) => n.to_string(),
        RowCount::Unknown { reason } => format!("unknown ({reason})"),
    }
}

fn format_data_size(size: &DataSize) -> String {
    match size {
        DataSize::CurrentVersionDataFiles(b) => format!("{b} bytes"),
        DataSize::Unknown { reason } => format!("unknown ({reason})"),
    }
}

pub async fn run(action: LanceAction, json: bool) -> Result<i32> {
    let cancel = CancellationToken::new();
    match action {
        LanceAction::Tables { uri } => {
            let adapter = open_adapter(&uri, false).await?;
            let tables = list_all_tables(&adapter, &cancel).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&tables)?);
            } else if tables.is_empty() {
                println!("No tables found.");
            } else {
                let mut tbl = Table::new();
                tbl.set_header(vec!["Table"]);
                for t in &tables {
                    tbl.add_row(vec![Cell::new(t)]);
                }
                println!("{tbl}");
            }
            Ok(0)
        }
        LanceAction::Overview {
            uri,
            table,
            version,
        } => {
            let adapter = open_adapter(&uri, false).await?;
            let table_name = resolve_table(&adapter, table).await?;
            let overview = adapter
                .describe_table(&table_name, version, &cancel)
                .await
                .with_context(|| format!("inspecting overview for `{table_name}`"))?;
            if json {
                let dto = OverviewJson {
                    table: &overview.table,
                    resolved_version: overview.resolved_version,
                    rows: format_row_count(&overview.rows),
                    data_size: format_data_size(&overview.data_size),
                    storage_location: &overview.storage_location,
                    last_updated: overview.last_updated.map(|t| t.to_rfc3339()),
                    format_version: overview.format_version.as_deref(),
                    fragment_count: overview.fragment_count,
                    index_count: overview.index_count,
                    column_count: overview.schema.arrow_schema.fields().len(),
                    storage_summary: overview.storage_summary.as_ref(),
                };
                println!("{}", serde_json::to_string_pretty(&dto)?);
            } else {
                print_overview(&overview);
            }
            Ok(0)
        }
        LanceAction::Versions { uri, table, limit } => {
            let adapter = open_adapter(&uri, false).await?;
            let table_name = resolve_table(&adapter, table).await?;
            let list = adapter
                .versions(&table_name, &cancel)
                .await
                .with_context(|| format!("listing versions for `{table_name}`"))?;
            let mut versions = list.versions;
            versions.sort_by_key(|a| std::cmp::Reverse(a.version));
            versions.truncate(limit);
            if json {
                let rows: Vec<_> = versions
                    .iter()
                    .map(|v| {
                        serde_json::json!({
                            "version": v.version,
                            "timestamp": v.timestamp.to_rfc3339(),
                            "manifest_size": v.manifest_size,
                        })
                    })
                    .collect();
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else if versions.is_empty() {
                println!("No versions found.");
            } else {
                let mut tbl = Table::new();
                tbl.set_header(vec!["Version", "Timestamp"]);
                for v in &versions {
                    tbl.add_row(vec![
                        Cell::new(v.version),
                        Cell::new(v.timestamp.to_rfc3339()),
                    ]);
                }
                println!("{tbl}");
            }
            Ok(0)
        }
        LanceAction::Indexes {
            uri,
            table,
            version,
        } => {
            let adapter = open_adapter(&uri, false).await?;
            let table_name = resolve_table(&adapter, table).await?;
            let list = adapter
                .indexes(&table_name, version, &cancel)
                .await
                .with_context(|| format!("listing indexes for `{table_name}`"))?;
            if json {
                let rows: Vec<_> = list
                    .indices
                    .iter()
                    .map(|idx| {
                        serde_json::json!({
                            "name": idx.name,
                            "index_type": format!("{:?}", idx.index_type),
                            "columns": idx.columns,
                            "indexed_rows": idx.indexed_rows,
                            "unindexed_rows": idx.unindexed_rows,
                        })
                    })
                    .collect();
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else if list.indices.is_empty() {
                println!("No indexes on `{table_name}`.");
            } else {
                let mut tbl = Table::new();
                tbl.set_header(vec![
                    "Name",
                    "Type",
                    "Columns",
                    "Indexed Rows",
                    "Unindexed Rows",
                ]);
                for idx in &list.indices {
                    tbl.add_row(vec![
                        Cell::new(&idx.name),
                        Cell::new(format!("{:?}", idx.index_type)),
                        Cell::new(idx.columns.join(", ")),
                        Cell::new(
                            idx.indexed_rows
                                .map_or_else(|| "-".into(), |r| r.to_string()),
                        ),
                        Cell::new(
                            idx.unindexed_rows
                                .map_or_else(|| "-".into(), |r| r.to_string()),
                        ),
                    ]);
                }
                println!("{tbl}");
            }
            Ok(0)
        }
        LanceAction::Refs { uri, table } => {
            let adapter = open_adapter(&uri, false).await?;
            let table_name = resolve_table(&adapter, table).await?;
            let refs = adapter
                .list_refs(&table_name, &cancel)
                .await
                .with_context(|| format!("listing refs for `{table_name}`"))?;
            if json {
                println!("{}", serde_json::to_string_pretty(&refs)?);
            } else {
                println!("Branches ({}):", refs.branches.len());
                for b in &refs.branches {
                    println!(
                        "  {} (parent={:?}, parent_version={:?})",
                        b.name, b.parent_branch, b.parent_version
                    );
                }
                println!("Tags ({}):", refs.tags.len());
                for t in &refs.tags {
                    println!("  {} -> v{} (branch={:?})", t.name, t.version, t.branch);
                }
            }
            Ok(0)
        }
        LanceAction::Search {
            uri,
            table,
            column,
            vector,
            k,
            metric,
            exact,
            filter,
            postfilter,
            nprobes,
            refine_factor,
            ef,
            fast_search,
            distance_min,
            distance_max,
            version,
            explain,
            analyze,
        } => {
            let query_vec: Vec<f32> = serde_json::from_str(&vector)
                .with_context(|| "parsing --vector as a JSON array of floats")?;
            let adapter = open_adapter(&uri, false).await?;
            let table_name = resolve_table(&adapter, table).await?;
            let mut req = SearchRequest::new(table_name, column, query_vec);
            req.k = k;
            req.metric = metric.into();
            req.mode = if exact {
                SearchMode::Exact
            } else {
                SearchMode::Approximate
            };
            req.filter = filter;
            req.prefilter = !postfilter;
            req.nprobes = nprobes;
            req.refine_factor = refine_factor;
            req.ef = ef;
            req.fast_search = fast_search;
            if distance_min.is_some() || distance_max.is_some() {
                req.distance_range = Some((distance_min, distance_max));
            }
            req.version = version;

            if explain || analyze {
                let mode = if analyze {
                    ExplainMode::Analyze
                } else {
                    ExplainMode::Plan
                };
                let explain_req = ExplainRequest {
                    target: ExplainTarget::Search(req),
                    mode,
                    verbose: false,
                };
                let plan = adapter
                    .explain(explain_req, &cancel)
                    .await
                    .context("explaining vector search")?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&plan)?);
                } else {
                    println!("{}", plan.raw_plan);
                }
                return Ok(0);
            }

            let exec = adapter
                .search(req, cancel)
                .await
                .context("executing vector search")?;
            let batches: Vec<_> = exec.stream.try_collect().await?;
            print_batches(&exec.schema, &batches, json)?;
            Ok(0)
        }
        LanceAction::Fts {
            uri,
            table,
            column,
            query,
            k,
            filter,
            postfilter,
            version,
        } => {
            let adapter = open_adapter(&uri, false).await?;
            let table_name = resolve_table(&adapter, table).await?;
            let mut req = FullTextSearchRequest::new(table_name, column, query);
            req.k = k;
            req.filter = filter;
            req.prefilter = !postfilter;
            req.version = version;
            let exec = adapter
                .search_full_text(req, cancel)
                .await
                .context("executing full-text search")?;
            let batches: Vec<_> = exec.stream.try_collect().await?;
            print_batches(&exec.schema, &batches, json)?;
            Ok(0)
        }
        LanceAction::Hybrid {
            uri,
            table,
            vector_column,
            vector,
            text_column,
            query,
            k,
            metric,
            fusion,
            rrf_k,
            vector_weight,
            exact,
            filter,
            postfilter,
            nprobes,
            refine_factor,
            ef,
            fast_search,
            version,
        } => {
            let query_vec: Vec<f32> = serde_json::from_str(&vector)
                .with_context(|| "parsing --vector as a JSON array of floats")?;
            let strategy = resolve_fusion_strategy(fusion, rrf_k, vector_weight)?;
            let adapter = open_adapter(&uri, false).await?;
            let table_name = resolve_table(&adapter, table).await?;
            let vec_col =
                resolve_vector_column(&adapter, &table_name, version, vector_column, &cancel)
                    .await?;
            let fts_col =
                resolve_fts_column(&adapter, &table_name, version, text_column, &cancel).await?;
            let mut vec_req = SearchRequest::new(table_name, vec_col, query_vec);
            vec_req.k = k;
            vec_req.metric = metric.into();
            vec_req.mode = if exact {
                SearchMode::Exact
            } else {
                SearchMode::Approximate
            };
            vec_req.filter = filter;
            vec_req.prefilter = !postfilter;
            vec_req.nprobes = nprobes;
            vec_req.refine_factor = refine_factor;
            vec_req.ef = ef;
            vec_req.fast_search = fast_search;
            vec_req.version = version;

            let mut hybrid_req = HybridSearchRequest::new(vec_req, fts_col, query);
            if let FusionStrategy::Rrf { k } = strategy {
                hybrid_req.rrf.rank_constant = k as u32;
            }
            hybrid_req.fusion = Some(strategy);

            let exec = adapter
                .search_hybrid(hybrid_req, cancel)
                .await
                .context("executing hybrid search")?;
            let batches: Vec<_> = exec.stream.try_collect().await?;
            print_batches(&exec.schema, &batches, json)?;
            Ok(0)
        }
        LanceAction::DiagnoseMiss {
            uri,
            table,
            vector,
            vector_column,
            id_column,
            expected_id,
            text_column,
            filter,
            postfilter,
            limit,
            metric,
            exact,
            nprobes,
            refine_factor,
            ef,
            version,
        } => {
            let query_vec: Vec<f32> = serde_json::from_str(&vector)
                .with_context(|| "parsing --vector as a JSON array of floats")?;
            let adapter = open_adapter(&uri, false).await?;
            let table_name = resolve_table(&adapter, table).await?;
            let input = LanceDiagnoseMissInput {
                connection_label: uri.clone(),
                table: table_name,
                vector: query_vec,
                vector_column,
                id_column,
                expected_id,
                text_column,
                limit,
                metric: metric.into(),
                filter,
                prefilter: !postfilter,
                exact,
                nprobes,
                refine_factor,
                ef,
                version,
            };
            let result = diagnose_lance_miss(&adapter, input, cancel)
                .await
                .map_err(|msg| anyhow::anyhow!(msg))?;
            if json {
                println!("{}", serde_json::to_string_pretty(&result)?);
            } else {
                print_diagnosis(&result);
            }
            Ok(0)
        }
        LanceAction::Sql {
            uri,
            sql_pos,
            query,
            limit,
            version,
            parquet,
        } => {
            let sql = query.or(sql_pos).ok_or_else(|| {
                anyhow::anyhow!("provide a SQL query via --query or as a positional argument")
            })?;
            let parquet_tables: Vec<(String, std::path::PathBuf)> = parquet
                .iter()
                .map(|spec| parse_parquet_binding(spec))
                .collect::<Result<_>>()?;
            if !parquet_tables.is_empty() && version.is_some() {
                bail!("--version cannot be combined with --parquet");
            }
            let adapter = open_adapter(&uri, false).await?;
            let exec = if parquet_tables.is_empty() {
                let table_names =
                    referenced_tables(&sql).context("parsing SQL table references")?;
                let tables: Vec<SqlTable> = table_names
                    .into_iter()
                    .map(|name| SqlTable {
                        table: name,
                        alias: None,
                        version,
                    })
                    .collect();
                let req = SqlRequest::new(sql, tables);
                adapter
                    .execute_sql(req, cancel.clone())
                    .await
                    .context("executing read-only Lance SQL query")?
            } else {
                let query_limit = if limit == 0 {
                    sqlly_lance::MAX_SCAN_LIMIT
                } else {
                    limit.saturating_add(1).min(sqlly_lance::MAX_SCAN_LIMIT)
                };
                adapter
                    .query_sql_with_external_tables(
                        &sql,
                        query_limit,
                        Vec::new(),
                        parquet_tables,
                        &cancel,
                    )
                    .await
                    .context("executing read-only Lance SQL query with external Parquet tables")?
            };
            let mut stream = exec.stream;
            let mut rows = Vec::new();
            let mut truncated = false;
            while let Some(batch) = futures::StreamExt::next(&mut stream).await {
                let batch = batch?;
                let batch_rows =
                    batches_to_json_rows(&[batch]).context("serializing Arrow batch")?;
                if limit > 0 && rows.len() + batch_rows.len() > limit {
                    let remaining = limit.saturating_sub(rows.len());
                    rows.extend(batch_rows.into_iter().take(remaining));
                    truncated = true;
                    cancel.cancel();
                    break;
                }
                rows.extend(batch_rows);
            }
            print_json_rows(&exec.schema, &rows, json, truncated)?;
            Ok(0)
        }
        LanceAction::Compact { uri, table, yes } => {
            if !yes {
                bail!("refusing to compact without --yes confirmation");
            }
            let adapter = open_adapter(&uri, true).await?;
            let table_name = resolve_table(&adapter, table).await?;
            let intent = CatalogIntent::CompactTable {
                table: table_name.clone(),
            };
            let preview = adapter.preview_catalog_action(intent, &cancel).await?;
            let approved = ApprovedCatalogAction {
                preview_id: preview.preview_id,
                operation_hash: preview.operation_hash,
            };
            let receipt = adapter
                .commit_catalog_action(approved, &cancel)
                .await
                .with_context(|| format!("compacting `{table_name}`"))?;
            if json {
                println!("{}", serde_json::to_string_pretty(&receipt)?);
            } else {
                println!(
                    "Compacted `{}` (version {:?} -> {:?})",
                    receipt.table, receipt.previous_version, receipt.new_version
                );
                if let Some(details) = &receipt.details {
                    println!("Details: {details}");
                }
            }
            Ok(0)
        }
    }
}

fn print_overview(overview: &TableOverview) {
    println!("Table: {}", overview.table);
    println!("Version: {}", overview.resolved_version);
    println!("Rows: {}", format_row_count(&overview.rows));
    println!("Data size: {}", format_data_size(&overview.data_size));
    println!("Columns: {}", overview.schema.arrow_schema.fields().len());
    if let Some(indexes) = overview.index_count {
        println!("Indexes: {indexes}");
    }
    if let Some(fragments) = overview.fragment_count {
        println!("Fragments: {fragments}");
    }
    if let Some(storage) = &overview.storage_summary {
        println!(
            "Storage: {} data files, {} deletion files, {} physical rows, {} deleted rows",
            storage.data_file_count,
            storage.deletion_file_count,
            storage.physical_rows,
            storage.deleted_rows
        );
        if !storage.columns.is_empty() {
            let mut tbl = Table::new();
            tbl.set_header(vec!["Column", "Bytes", "Share %"]);
            for col in &storage.columns {
                tbl.add_row(vec![
                    Cell::new(&col.column),
                    Cell::new(col.bytes_on_disk),
                    Cell::new(format!("{:.1}%", col.share_pct)),
                ]);
            }
            println!("{tbl}");
        }
    }
}

fn print_batches(schema: &SchemaRef, batches: &[RecordBatch], json: bool) -> Result<()> {
    let rows = batches_to_json_rows(batches).context("serializing Arrow batches")?;
    print_json_rows(schema, &rows, json, false)
}

fn print_json_rows(
    schema: &SchemaRef,
    rows: &[serde_json::Value],
    json: bool,
    truncated: bool,
) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(rows)?);
        return Ok(());
    }
    if rows.is_empty() {
        println!("0 rows returned.");
        return Ok(());
    }
    let columns: Vec<String> = schema.fields().iter().map(|f| f.name().clone()).collect();
    let mut tbl = Table::new();
    tbl.set_header(columns.clone());
    for row in rows {
        let cells: Vec<Cell> = columns
            .iter()
            .map(|col| {
                let val = row
                    .get(col)
                    .map(|v| match v {
                        serde_json::Value::String(s) => s.clone(),
                        serde_json::Value::Null => "NULL".into(),
                        other => other.to_string(),
                    })
                    .unwrap_or_else(|| "NULL".into());
                Cell::new(val)
            })
            .collect();
        tbl.add_row(cells);
    }
    println!("{tbl}");
    if truncated {
        println!("(output truncated to {} rows)", rows.len());
    }
    Ok(())
}

fn print_diagnosis(result: &LanceDiagnoseMissResult) {
    println!(
        "Table: {} (version {})",
        result.table, result.resolved_version
    );
    println!(
        "Expected ID: {} (id_column={}, vector_column={})",
        result.expected_id, result.id_column, result.vector_column
    );
    println!("Verdict: {}", result.verdict);
    if !result.suspected_blockers.is_empty() {
        println!(
            "Suspected blockers: {}",
            result.suspected_blockers.join(", ")
        );
    }
    if !result.checks.is_empty() {
        let mut tbl = Table::new();
        tbl.set_header(vec!["Check", "Status", "Details"]);
        for check in &result.checks {
            let detail = check
                .caveat
                .as_deref()
                .map(ToOwned::to_owned)
                .or_else(|| check.actual.as_ref().map(|v| v.to_string()))
                .unwrap_or_else(|| "-".to_owned());
            tbl.add_row(vec![
                Cell::new(check.check_id.as_str()),
                Cell::new(check.status.label()),
                Cell::new(detail),
            ]);
        }
        println!("{tbl}");
    }
    if result.returned_hits.is_empty() {
        println!("Returned hits: 0");
    } else {
        println!("Returned hits ({}):", result.returned_hits.len());
        let mut tbl = Table::new();
        tbl.set_header(vec!["Rank", "ID", "Distance"]);
        for hit in &result.returned_hits {
            tbl.add_row(vec![
                Cell::new(hit.rank),
                Cell::new(&hit.id),
                Cell::new(
                    hit.distance
                        .map_or_else(|| "-".to_owned(), |d| format!("{d:.6}")),
                ),
            ]);
        }
        println!("{tbl}");
    }
}

fn resolve_fusion_strategy(
    fusion: Option<FusionArg>,
    rrf_k: u32,
    vector_weight: Option<f32>,
) -> Result<FusionStrategy> {
    match fusion {
        Some(FusionArg::Linear) => {
            let weight = vector_weight.unwrap_or(0.5);
            if !weight.is_finite() || !(0.0..=1.0).contains(&weight) {
                bail!("--vector-weight must be a finite float in 0.0..=1.0");
            }
            Ok(FusionStrategy::Linear {
                vector_weight: weight,
            })
        }
        Some(FusionArg::Rrf) => {
            if vector_weight.is_some() {
                bail!("--vector-weight cannot be combined with --fusion rrf");
            }
            if rrf_k == 0 {
                bail!("--rrf-k must be greater than zero");
            }
            Ok(FusionStrategy::Rrf { k: rrf_k as f32 })
        }
        None => {
            if let Some(weight) = vector_weight {
                if !weight.is_finite() || !(0.0..=1.0).contains(&weight) {
                    bail!("--vector-weight must be a finite float in 0.0..=1.0");
                }
                Ok(FusionStrategy::Linear {
                    vector_weight: weight,
                })
            } else {
                if rrf_k == 0 {
                    bail!("--rrf-k must be greater than zero");
                }
                Ok(FusionStrategy::Rrf { k: rrf_k as f32 })
            }
        }
    }
}

fn parse_parquet_binding(spec: &str) -> Result<(String, std::path::PathBuf)> {
    let Some((name, path)) = spec.split_once('=') else {
        bail!("invalid --parquet `{spec}`: expected NAME=PATH");
    };
    let name = name.trim();
    let path = path.trim();
    if name.is_empty() || path.is_empty() {
        bail!("invalid --parquet `{spec}`: both NAME and PATH must be non-empty");
    }
    Ok((name.to_owned(), std::path::PathBuf::from(path)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct TestCli {
        #[command(subcommand)]
        action: LanceAction,
    }

    #[test]
    fn resolve_fusion_strategy_supports_rrf_and_linear_forms() {
        assert_eq!(
            resolve_fusion_strategy(None, 60, None).unwrap(),
            FusionStrategy::Rrf { k: 60.0 }
        );
        assert_eq!(
            resolve_fusion_strategy(Some(FusionArg::Rrf), 42, None).unwrap(),
            FusionStrategy::Rrf { k: 42.0 }
        );
        assert_eq!(
            resolve_fusion_strategy(None, 60, Some(0.75)).unwrap(),
            FusionStrategy::Linear {
                vector_weight: 0.75
            }
        );
        assert_eq!(
            resolve_fusion_strategy(Some(FusionArg::Linear), 60, Some(0.3)).unwrap(),
            FusionStrategy::Linear { vector_weight: 0.3 }
        );
        assert_eq!(
            resolve_fusion_strategy(Some(FusionArg::Linear), 60, None).unwrap(),
            FusionStrategy::Linear { vector_weight: 0.5 }
        );
    }

    #[test]
    fn resolve_fusion_strategy_rejects_invalid_combinations() {
        assert!(resolve_fusion_strategy(None, 0, None).is_err());
        assert!(resolve_fusion_strategy(Some(FusionArg::Rrf), 60, Some(0.5)).is_err());
        assert!(resolve_fusion_strategy(Some(FusionArg::Linear), 60, Some(1.5)).is_err());
        assert!(resolve_fusion_strategy(None, 60, Some(-0.1)).is_err());
        assert!(resolve_fusion_strategy(None, 60, Some(f32::NAN)).is_err());
    }

    #[test]
    fn parse_parquet_binding_validates_name_equals_path() {
        let (name, path) = parse_parquet_binding("orders=/tmp/orders.parquet").unwrap();
        assert_eq!(name, "orders");
        assert_eq!(path, std::path::PathBuf::from("/tmp/orders.parquet"));

        let (name, path) = parse_parquet_binding("ext=dir/a=b.parquet").unwrap();
        assert_eq!(name, "ext");
        assert_eq!(path, std::path::PathBuf::from("dir/a=b.parquet"));

        assert!(parse_parquet_binding("no_equals").is_err());
        assert!(parse_parquet_binding("=missing_name.parquet").is_err());
        assert!(parse_parquet_binding("missing_path=").is_err());
    }

    #[test]
    fn clap_parses_hybrid_diagnose_miss_and_sql_flags() {
        let parsed = TestCli::try_parse_from([
            "lance",
            "hybrid",
            "/tmp/db",
            "--table",
            "docs",
            "--vector",
            "[1.0, 0.0]",
            "--query",
            "rust",
            "--vector-column",
            "embedding",
            "--text-column",
            "body",
            "--k",
            "5",
            "--fusion",
            "linear",
            "--vector-weight",
            "0.7",
            "--metric",
            "cosine",
            "--filter",
            "id > 0",
        ])
        .unwrap();
        assert!(matches!(
            parsed.action,
            LanceAction::Hybrid {
                fusion: Some(FusionArg::Linear),
                vector_weight: Some(_),
                k: 5,
                ..
            }
        ));

        let parsed = TestCli::try_parse_from([
            "lance",
            "diagnose-miss",
            "/tmp/db",
            "--table",
            "docs",
            "--vector",
            "[1.0, 0.0]",
            "--vector-column",
            "embedding",
            "--id-column",
            "id",
            "--expected-id",
            "doc-42",
            "--k",
            "3",
            "--metric",
            "cosine",
            "--filter",
            "active = true",
        ])
        .unwrap();
        assert!(matches!(
            parsed.action,
            LanceAction::DiagnoseMiss {
                limit: 3,
                ref expected_id,
                ..
            } if expected_id == "doc-42"
        ));

        let parsed = TestCli::try_parse_from([
            "lance",
            "sql",
            "/tmp/db",
            "--query",
            "SELECT a.id, b.label FROM docs a JOIN ext b ON a.id = b.id",
            "--limit",
            "25",
            "--parquet",
            "ext=/tmp/ext.parquet",
            "--parquet",
            "meta=/tmp/meta.parquet",
        ])
        .unwrap();
        assert!(matches!(
            parsed.action,
            LanceAction::Sql {
                limit: 25,
                ref parquet,
                ..
            } if parquet.len() == 2
        ));
    }
}
