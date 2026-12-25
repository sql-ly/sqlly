//! Bounded reads: scans, vector searches and scoped DataFusion SQL.

use super::*;

impl LanceAdapter {
    pub async fn scan(
        &self,
        request: ScanRequest,
        cancellation: CancellationToken,
    ) -> Result<ScanResult> {
        validate_scan(&request)?;
        self.capabilities
            .require_read(CapabilityKind::BoundedScan, "scan table")?;
        let resolved = self
            .resolve_table(&request.table, request.version, &cancellation)
            .await?;
        let provenance = self.run_provenance(&resolved, &request.table);
        match resolved {
            ResolvedTable::Raw { dataset, .. } => {
                let mut scanner = dataset.scan();
                configure_raw_scan(&mut scanner, &request)?;
                let stream = cancellable(
                    async {
                        scanner
                            .try_into_stream()
                            .await
                            .map_err(LanceError::lance("start scan"))
                    },
                    &cancellation,
                )
                .await?;
                let schema = stream.schema();
                let stream = stream.map_err(LanceError::lance("read scan batch"));
                Ok(ScanResult {
                    schema,
                    provenance,
                    stream: BatchStream::cancellable(stream, cancellation),
                })
            }
            ResolvedTable::Embedded { table, .. } => {
                let query = embedded_scan_query(&table, &request);
                let stream = cancellable(
                    async {
                        query
                            .execute()
                            .await
                            .map_err(LanceError::lancedb("start table scan"))
                    },
                    &cancellation,
                )
                .await?;
                let schema = stream.schema();
                let stream = stream.map_err(LanceError::lancedb("read table scan batch"));
                Ok(ScanResult {
                    schema,
                    provenance,
                    stream: BatchStream::cancellable(stream, cancellation),
                })
            }
        }
    }

    pub async fn search(
        &self,
        request: SearchRequest,
        cancellation: CancellationToken,
    ) -> Result<SearchResult> {
        self.search_impl(request, cancellation, false).await
    }

    pub(crate) async fn search_impl(
        &self,
        request: SearchRequest,
        cancellation: CancellationToken,
        include_row_id: bool,
    ) -> Result<SearchResult> {
        validate_search(&request)?;
        self.require_search(request.mode)?;
        let resolved = self
            .resolve_table(&request.table, request.version, &cancellation)
            .await?;
        let schema = match &resolved {
            ResolvedTable::Raw { dataset, .. } => Arc::new(ArrowSchema::from(dataset.schema())),
            ResolvedTable::Embedded { table, .. } => {
                cancellable(
                    async {
                        table
                            .schema()
                            .await
                            .map_err(LanceError::lancedb("read vector schema"))
                    },
                    &cancellation,
                )
                .await?
            }
        };
        let target = inspect_vector_column(&schema, &request)?;
        if target.kind == VectorColumnKind::MultiVector && target.is_large_list {
            return self
                .exact_large_list_multivector_search(
                    resolved,
                    schema,
                    request,
                    cancellation,
                    include_row_id,
                )
                .await;
        }

        let execution_plan = if !self.can_explain() {
            None
        } else {
            match (&resolved, request.mode) {
                (ResolvedTable::Raw { dataset, .. }, SearchMode::Approximate) => {
                    let mut scanner = dataset.scan();
                    configure_raw_search_for_target(
                        &mut scanner,
                        &target,
                        &request,
                        include_row_id,
                    )?;
                    Some(
                        cancellable(
                            async {
                                scanner
                                    .explain_plan(false)
                                    .await
                                    .map_err(LanceError::lance("explain vector search"))
                            },
                            &cancellation,
                        )
                        .await?,
                    )
                }
                (ResolvedTable::Embedded { table, .. }, SearchMode::Approximate) => {
                    let query = configure_embedded_search(table, &request, include_row_id)?;
                    match cancellable(
                        async {
                            query
                                .explain_plan(false)
                                .await
                                .map_err(LanceError::lancedb("explain vector search"))
                        },
                        &cancellation,
                    )
                    .await
                    {
                        Ok(plan) => Some(plan),
                        Err(LanceError::Cancelled) => return Err(LanceError::Cancelled),
                        Err(_) if self.is_managed() => None,
                        Err(error) => return Err(error),
                    }
                }
                _ => None,
            }
        };
        let execution = search_execution(request.mode, execution_plan.as_deref());
        let run = self.run_provenance(&resolved, &request.table);
        let provenance = SearchProvenance {
            run,
            execution,
            execution_plan,
            score: ScoreSemantics {
                column: "_distance".to_owned(),
                kind: ScoreKind::NativeDistance,
                metric: request.metric,
                smaller_is_better: true,
            },
            filter: match (&request.filter, request.prefilter) {
                (None, _) => FilterSemantics::NotRequested,
                (Some(_), true) => FilterSemantics::Prefilter,
                (Some(_), false) => FilterSemantics::Postfilter,
            },
        };

        match resolved {
            ResolvedTable::Raw { dataset, .. } => {
                let mut scanner = dataset.scan();
                configure_raw_search_for_target(&mut scanner, &target, &request, include_row_id)?;
                let stream = cancellable(
                    async {
                        scanner
                            .try_into_stream()
                            .await
                            .map_err(LanceError::lance("start vector search"))
                    },
                    &cancellation,
                )
                .await?;
                let schema = stream.schema();
                let stream = stream.map_err(LanceError::lance("read vector search batch"));
                Ok(SearchResult {
                    schema,
                    provenance,
                    stream: BatchStream::cancellable(stream, cancellation),
                })
            }
            ResolvedTable::Embedded { table, .. } => {
                let query = configure_embedded_search(&table, &request, include_row_id)?;
                let stream = cancellable(
                    async {
                        query
                            .execute()
                            .await
                            .map_err(LanceError::lancedb("start vector search"))
                    },
                    &cancellation,
                )
                .await?;
                let schema = stream.schema();
                let stream = stream.map_err(LanceError::lancedb("read vector search batch"));
                Ok(SearchResult {
                    schema,
                    provenance,
                    stream: BatchStream::cancellable(stream, cancellation),
                })
            }
        }
    }

    /// Exact ColBERT MaxSim scan for `LargeList<FixedSizeList<Float*>>` columns,
    /// which Lance's native `Scanner::nearest` does not yet dispatch directly.
    async fn exact_large_list_multivector_search(
        &self,
        resolved: ResolvedTable,
        table_schema: Arc<ArrowSchema>,
        request: SearchRequest,
        cancellation: CancellationToken,
        include_row_id: bool,
    ) -> Result<SearchResult> {
        let retrieval_metric = match request.metric {
            DistanceMetric::L2 => sqlly_retrieval::VectorMetric::Euclidean,
            DistanceMetric::Cosine => sqlly_retrieval::VectorMetric::Cosine,
            DistanceMetric::Dot => sqlly_retrieval::VectorMetric::DotProduct,
            DistanceMetric::Hamming => sqlly_retrieval::VectorMetric::Hamming,
        };
        let query_vecs: Vec<Vec<f64>> = if let Some(vecs) = &request.multi_vector {
            vecs.iter()
                .map(|v| v.iter().map(|&x| f64::from(x)).collect())
                .collect()
        } else if let Some(vec64) = &request.vector_f64 {
            vec![vec64.clone()]
        } else {
            vec![request.vector.iter().map(|&x| f64::from(x)).collect()]
        };

        let run = self.run_provenance(&resolved, &request.table);
        let provenance = SearchProvenance {
            run,
            execution: SearchExecution::Exact,
            execution_plan: None,
            score: ScoreSemantics {
                column: "_distance".to_owned(),
                kind: ScoreKind::NativeDistance,
                metric: request.metric,
                smaller_is_better: true,
            },
            filter: match (&request.filter, request.prefilter) {
                (None, _) => FilterSemantics::NotRequested,
                (Some(_), true) => FilterSemantics::Prefilter,
                (Some(_), false) => FilterSemantics::Postfilter,
            },
        };

        // Determine columns to scan: requested projection (or all) + vector_column if not already included.
        let mut scan_cols: Vec<String> = if request.projection.is_empty() {
            table_schema
                .fields()
                .iter()
                .map(|f| f.name().clone())
                .collect()
        } else {
            request.projection.clone()
        };
        let vector_root = request
            .vector_column
            .split('.')
            .next()
            .unwrap_or(&request.vector_column)
            .to_owned();
        if !scan_cols.iter().any(|c| c == &vector_root) {
            scan_cols.push(vector_root.clone());
        }

        let batches: Vec<arrow_array::RecordBatch> = match resolved {
            ResolvedTable::Raw { dataset, .. } => {
                let mut scanner = dataset.scan();
                scanner
                    .project(&scan_cols)
                    .map_err(LanceError::lance("project large-list multivector scan"))?;
                if let Some(filter) = &request.filter {
                    scanner
                        .filter(filter)
                        .map_err(LanceError::lance("filter large-list multivector scan"))?;
                }
                if include_row_id {
                    scanner.with_row_id();
                }
                let stream = cancellable(
                    async {
                        scanner
                            .try_into_stream()
                            .await
                            .map_err(LanceError::lance("start large-list multivector scan"))
                    },
                    &cancellation,
                )
                .await?;
                cancellable(
                    async {
                        stream
                            .try_collect::<Vec<_>>()
                            .await
                            .map_err(LanceError::lance("read large-list multivector scan"))
                    },
                    &cancellation,
                )
                .await?
            }
            ResolvedTable::Embedded { table, .. } => {
                let mut query = table.query().select(Select::Columns(scan_cols.clone()));
                if let Some(filter) = &request.filter {
                    query = query.only_if(filter);
                }
                if include_row_id {
                    query = query.with_row_id();
                }
                let stream = cancellable(
                    async {
                        query
                            .execute()
                            .await
                            .map_err(LanceError::lancedb("start large-list multivector scan"))
                    },
                    &cancellation,
                )
                .await?;
                cancellable(
                    async {
                        stream
                            .try_collect::<Vec<_>>()
                            .await
                            .map_err(LanceError::lancedb("read large-list multivector scan"))
                    },
                    &cancellation,
                )
                .await?
            }
        };

        let mut scored: Vec<(usize, usize, f32)> = Vec::new();
        for (batch_idx, batch) in batches.iter().enumerate() {
            let multi_rows = extract_multi_vectors(batch, &request.vector_column)?;
            for (row_idx, doc_opt) in multi_rows.into_iter().enumerate() {
                let Some(doc_vecs) = doc_opt else {
                    continue;
                };
                if doc_vecs.is_empty() {
                    continue;
                }
                let dist =
                    sqlly_retrieval::maxsim_distance(&query_vecs, &doc_vecs, retrieval_metric)
                        .map_err(|err| LanceError::InvalidInput {
                            parameter: "multi_vector",
                            reason: err.to_string(),
                        })? as f32;
                if let Some((lower, upper)) = request.distance_range {
                    if let Some(lo) = lower
                        && dist < lo
                    {
                        continue;
                    }
                    if let Some(hi) = upper
                        && dist >= hi
                    {
                        continue;
                    }
                }
                scored.push((batch_idx, row_idx, dist));
            }
        }
        scored.sort_by(|a, b| a.2.total_cmp(&b.2));
        scored.truncate(request.k);

        let output_col_names: Vec<String> = if request.projection.is_empty() {
            let mut cols: Vec<String> = table_schema
                .fields()
                .iter()
                .map(|f| f.name().clone())
                .collect();
            if include_row_id && !cols.iter().any(|c| c == "_rowid") {
                cols.push("_rowid".to_owned());
            }
            cols
        } else {
            let mut cols = request.projection.clone();
            if include_row_id && !cols.iter().any(|c| c == "_rowid") {
                cols.push("_rowid".to_owned());
            }
            cols
        };

        let mut out_fields: Vec<FieldRef> = Vec::with_capacity(output_col_names.len() + 1);
        let source_schema = batches
            .first()
            .map(arrow_array::RecordBatch::schema)
            .unwrap_or_else(|| table_schema.clone());
        for name in &output_col_names {
            if let Ok(field) = source_schema.field_with_name(name) {
                out_fields.push(Arc::new(field.clone()));
            }
        }
        out_fields.push(Arc::new(arrow_schema::Field::new(
            "_distance",
            DataType::Float32,
            false,
        )));
        let out_schema = Arc::new(ArrowSchema::new(out_fields));

        let out_batches = if scored.is_empty() {
            Vec::new()
        } else {
            let indices: Vec<(usize, usize)> = scored.iter().map(|&(b, r, _)| (b, r)).collect();
            let mut columns: Vec<arrow_array::ArrayRef> =
                Vec::with_capacity(out_schema.fields().len());
            for name in &output_col_names {
                if source_schema.field_with_name(name).is_err() {
                    continue;
                }
                let arrays: Vec<&dyn arrow_array::Array> = batches
                    .iter()
                    .map(|b| {
                        b.column_by_name(name)
                            .expect("column present in scanned batch")
                            .as_ref()
                    })
                    .collect();
                let taken = arrow::compute::interleave(&arrays, &indices)
                    .map_err(LanceError::arrow("interleave large-list search rows"))?;
                columns.push(taken);
            }
            let distances: Vec<f32> = scored.iter().map(|&(_, _, d)| d).collect();
            columns.push(Arc::new(Float32Array::from(distances)));
            let batch = arrow_array::RecordBatch::try_new(out_schema.clone(), columns)
                .map_err(LanceError::arrow("build large-list search batch"))?;
            vec![batch]
        };

        let stream = futures::stream::iter(out_batches.into_iter().map(Ok));
        Ok(SearchResult {
            schema: out_schema,
            provenance,
            stream: BatchStream::cancellable(stream, cancellation),
        })
    }

    pub async fn execute_sql(
        &self,
        request: SqlRequest,
        cancellation: CancellationToken,
    ) -> Result<SqlResult> {
        let operation = sql::validate(&request)?;
        self.execute_validated_sql(request, operation, cancellation)
            .await
    }

    pub(crate) async fn execute_validated_sql(
        &self,
        request: SqlRequest,
        operation: SqlOperation,
        cancellation: CancellationToken,
    ) -> Result<SqlResult> {
        self.capabilities
            .require_read(CapabilityKind::SqlSelect, "run SQL")?;
        if operation == SqlOperation::Explain {
            self.capabilities
                .require_read(CapabilityKind::Explain, "explain SQL")?;
        }
        let context = self.sql_context(&request, &cancellation).await?;
        let resolved_tables = context.tables;
        let context = context.context;
        let dataframe = cancellable(
            async {
                context
                    .sql(&request.sql)
                    .await
                    .map_err(LanceError::datafusion("plan SQL"))
            },
            &cancellation,
        )
        .await?;
        let stream = cancellable(
            async {
                dataframe
                    .execute_stream()
                    .await
                    .map_err(LanceError::datafusion("execute SQL"))
            },
            &cancellation,
        )
        .await?;
        let schema = stream.schema();
        let stream = stream.map_err(LanceError::datafusion("read SQL batch"));
        Ok(SqlResult {
            schema,
            provenance: SqlProvenance {
                run: RunProvenance {
                    backend: self.backend(),
                    sdk: self.capabilities.sdk.clone(),
                    tables: resolved_tables,
                },
                operation,
            },
            stream: BatchStream::cancellable(stream, cancellation),
        })
    }

    /// Registers each requested table version in a fresh, scoped DataFusion context.
    pub(crate) async fn sql_context(
        &self,
        request: &SqlRequest,
        cancellation: &CancellationToken,
    ) -> Result<ScopedSql> {
        let context = sql::scoped_context();
        let mut resolved_tables = Vec::with_capacity(request.tables.len());
        for registration in &request.tables {
            let resolved = self
                .resolve_table(&registration.table, registration.version, cancellation)
                .await?;
            let registration_name = registration.registration_name();
            let provenance = resolved.provenance(registration_name);
            let provider: Arc<dyn TableProvider> = match resolved {
                ResolvedTable::Raw { dataset, .. } => {
                    Arc::new(LanceTableProvider::new(dataset, false, false))
                }
                ResolvedTable::Embedded { table, .. } => Arc::new(
                    cancellable(
                        async {
                            BaseTableAdapter::try_new(table.base_table().clone())
                                .await
                                .map_err(LanceError::lancedb("create DataFusion table adapter"))
                        },
                        cancellation,
                    )
                    .await?,
                ),
            };
            context
                .register_table(registration_name, provider)
                .map_err(LanceError::datafusion("register scoped table"))?;
            resolved_tables.push(provenance);
        }
        Ok(ScopedSql {
            context,
            tables: resolved_tables,
        })
    }
}
