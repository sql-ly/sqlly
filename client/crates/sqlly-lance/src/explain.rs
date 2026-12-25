//! First-class plan evidence (spec §8.2 `explain`).
//!
//! `ExplainMode::Plan` asks the engine for the plan of exactly the call the matching
//! execution method would make, without executing it: Lance's
//! `Scanner::explain_plan`, LanceDB's `ExecutableQuery::explain_plan`, or DataFusion's
//! `DataFrame::explain(verbose, false)`. `ExplainMode::Analyze` runs the query once
//! through the same SDK's analyze API and is reported with `analyze: true`. The plan text
//! is kept exactly as the engine printed it.

use arrow::array::{Array, StringArray};
use arrow::compute::cast;
use arrow_schema::DataType;
use chrono::Utc;
use lancedb::query::ExecutableQuery;
use tokio_util::sync::CancellationToken;

use crate::adapter::{
    LanceAdapter, ResolvedTable, configure_embedded_search, configure_raw_scan,
    configure_raw_search, embedded_scan_query, validate_scan, validate_search,
};
use crate::error::{LanceError, Result};
use crate::model::*;
use crate::sql;
use crate::stream::cancellable;

impl LanceAdapter {
    /// Plan evidence for a scan, an exact or ANN vector search, or one SELECT query.
    ///
    /// Capabilities are enforced here, not only in the UI: `Explain` must be supported, and
    /// so must the read capability of the target (scan, exact/approximate search, SQL),
    /// because `Analyze` executes it. A plan-only request never runs the query.
    pub async fn explain(
        &self,
        request: ExplainRequest,
        cancellation: &CancellationToken,
    ) -> Result<PlanEvidence> {
        self.capabilities
            .require_read(CapabilityKind::Explain, "explain query plan")?;
        let analyze = request.mode == ExplainMode::Analyze;
        let verbose = request.verbose;
        match request.target {
            ExplainTarget::Scan(scan) => {
                self.explain_scan(scan, analyze, verbose, cancellation)
                    .await
            }
            ExplainTarget::Search(search) => {
                self.explain_search(search, analyze, verbose, cancellation)
                    .await
            }
            ExplainTarget::Sql(sql) => self.explain_sql(sql, analyze, verbose, cancellation).await,
        }
    }

    async fn explain_scan(
        &self,
        request: ScanRequest,
        analyze: bool,
        verbose: bool,
        cancellation: &CancellationToken,
    ) -> Result<PlanEvidence> {
        validate_scan(&request)?;
        self.capabilities
            .require_read(CapabilityKind::BoundedScan, "explain scan")?;
        let resolved = self
            .resolve_table(&request.table, request.version, cancellation)
            .await?;
        let run = self.run_provenance(&resolved, &request.table);
        let (source, plan) = match &resolved {
            ResolvedTable::Raw { dataset, .. } => {
                let mut scanner = dataset.scan();
                configure_raw_scan(&mut scanner, &request)?;
                let plan = cancellable(
                    async {
                        let plan = if analyze {
                            scanner.analyze_plan().await
                        } else {
                            scanner.explain_plan(verbose).await
                        };
                        plan.map_err(LanceError::lance("explain scan"))
                    },
                    cancellation,
                )
                .await?;
                (PlanSource::LanceScanner, plan)
            }
            ResolvedTable::Embedded { table, .. } => {
                let query = embedded_scan_query(table, &request);
                let plan = cancellable(
                    async {
                        let plan = if analyze {
                            query.analyze_plan().await
                        } else {
                            query.explain_plan(verbose).await
                        };
                        plan.map_err(LanceError::lancedb("explain scan"))
                    },
                    cancellation,
                )
                .await?;
                (PlanSource::LanceDbQuery, plan)
            }
        };
        Ok(engine_evidence(
            ExplainTargetKind::Scan,
            source,
            analyze,
            verbose,
            plan,
            run,
        ))
    }

    async fn explain_search(
        &self,
        request: SearchRequest,
        analyze: bool,
        verbose: bool,
        cancellation: &CancellationToken,
    ) -> Result<PlanEvidence> {
        validate_search(&request)?;
        self.require_search(request.mode)?;
        let resolved = self
            .resolve_table(&request.table, request.version, cancellation)
            .await?;
        let arrow_schema: std::sync::Arc<arrow_schema::Schema> = match &resolved {
            ResolvedTable::Raw { dataset, .. } => {
                std::sync::Arc::new(arrow_schema::Schema::from(dataset.schema()))
            }
            ResolvedTable::Embedded { table, .. } => {
                cancellable(
                    async {
                        table
                            .schema()
                            .await
                            .map_err(LanceError::lancedb("read table schema"))
                    },
                    cancellation,
                )
                .await?
            }
        };
        crate::adapter::validate_vector_column(&arrow_schema, &request)?;
        let run = self.run_provenance(&resolved, &request.table);
        let target = match request.mode {
            SearchMode::Exact => ExplainTargetKind::ExactSearch,
            SearchMode::Approximate => ExplainTargetKind::ApproximateSearch,
        };
        let (source, plan) = match &resolved {
            ResolvedTable::Raw { dataset, .. } => {
                let mut scanner = dataset.scan();
                configure_raw_search(&mut scanner, &request, false)?;
                let plan = cancellable(
                    async {
                        let plan = if analyze {
                            scanner.analyze_plan().await
                        } else {
                            scanner.explain_plan(verbose).await
                        };
                        plan.map_err(LanceError::lance("explain vector search"))
                    },
                    cancellation,
                )
                .await?;
                (PlanSource::LanceScanner, plan)
            }
            ResolvedTable::Embedded { table, .. } => {
                let query = configure_embedded_search(table, &request, false)?;
                let plan = cancellable(
                    async {
                        let plan = if analyze {
                            query.analyze_plan().await
                        } else {
                            query.explain_plan(verbose).await
                        };
                        plan.map_err(LanceError::lancedb("explain vector search"))
                    },
                    cancellation,
                )
                .await?;
                (PlanSource::LanceDbQuery, plan)
            }
        };
        Ok(engine_evidence(target, source, analyze, verbose, plan, run))
    }

    async fn explain_sql(
        &self,
        request: SqlRequest,
        analyze: bool,
        verbose: bool,
        cancellation: &CancellationToken,
    ) -> Result<PlanEvidence> {
        if sql::validate(&request)? != SqlOperation::Query {
            return Err(LanceError::invalid_input(
                "sql",
                "pass the SELECT query itself; explain adds EXPLAIN (or EXPLAIN ANALYZE) for you",
            ));
        }
        self.capabilities
            .require_read(CapabilityKind::SqlSelect, "explain SQL")?;
        let scoped = self.sql_context(&request, cancellation).await?;
        let context = scoped.context;
        let batches = cancellable(
            async {
                context
                    .sql(&request.sql)
                    .await
                    .map_err(LanceError::datafusion("plan SQL"))?
                    .explain(verbose, analyze)
                    .map_err(LanceError::datafusion("explain SQL"))?
                    .collect()
                    .await
                    .map_err(LanceError::datafusion("collect SQL plan"))
            },
            cancellation,
        )
        .await?;
        let mut sections = Vec::new();
        for batch in &batches {
            let plan_types = string_column(batch, "plan_type")?;
            let plans = string_column(batch, "plan")?;
            for row in 0..batch.num_rows() {
                sections.push(PlanSection {
                    plan_type: value_at(&plan_types, row),
                    plan: value_at(&plans, row),
                });
            }
        }
        Ok(evidence(
            ExplainTargetKind::Sql,
            PlanSource::DataFusion,
            analyze,
            verbose,
            sections,
            RunProvenance {
                backend: self.backend(),
                sdk: self.capabilities.sdk.clone(),
                tables: scoped.tables,
            },
        ))
    }
}

fn engine_evidence(
    target: ExplainTargetKind,
    source: PlanSource,
    analyze: bool,
    verbose: bool,
    plan: String,
    run: RunProvenance,
) -> PlanEvidence {
    let plan_type = if analyze {
        "analyzed_physical_plan"
    } else {
        "physical_plan"
    };
    // The Lance/LanceDB analyze APIs have no verbose form.
    let verbose = verbose && !analyze;
    evidence(
        target,
        source,
        analyze,
        verbose,
        vec![PlanSection {
            plan_type: plan_type.to_owned(),
            plan,
        }],
        run,
    )
}

fn evidence(
    target: ExplainTargetKind,
    source: PlanSource,
    analyze: bool,
    verbose: bool,
    sections: Vec<PlanSection>,
    run: RunProvenance,
) -> PlanEvidence {
    let raw_plan = sections
        .iter()
        .map(|section| format!("{}\n{}", section.plan_type, section.plan))
        .collect::<Vec<_>>()
        .join("\n\n");
    PlanEvidence {
        target,
        source,
        analyze,
        verbose,
        sections,
        raw_plan,
        run,
        captured_at: Utc::now(),
    }
}

fn string_column(batch: &arrow_array::RecordBatch, name: &'static str) -> Result<StringArray> {
    let column = batch.column_by_name(name).ok_or_else(|| {
        LanceError::invalid_input("explain output", format!("missing `{name}` column"))
    })?;
    let column = cast(column, &DataType::Utf8).map_err(LanceError::arrow("read plan text"))?;
    column
        .as_any()
        .downcast_ref::<StringArray>()
        .cloned()
        .ok_or_else(|| LanceError::invalid_input("explain output", format!("`{name}` is not text")))
}

fn value_at(column: &StringArray, row: usize) -> String {
    if column.is_null(row) {
        String::new()
    } else {
        column.value(row).to_owned()
    }
}
