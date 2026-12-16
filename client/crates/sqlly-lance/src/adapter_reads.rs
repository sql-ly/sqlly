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
        validate_vector_column(&schema, &request)?;

        let execution_plan = if !self.can_explain() {
            None
        } else {
            match (&resolved, request.mode) {
                (ResolvedTable::Raw { dataset, .. }, SearchMode::Approximate) => {
                    let mut scanner = dataset.scan();
                    configure_raw_search(&mut scanner, &request, include_row_id)?;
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
                configure_raw_search(&mut scanner, &request, include_row_id)?;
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
