//! Catalog actions on the adapter: previews, approvals and head-guarded commits
//! of table and index changes, plus the LanceDB index builders they use.

use super::*;

impl LanceAdapter {
    fn ensure_catalog_writable(
        &self,
        operation: &'static str,
    ) -> Result<&Arc<crate::mutation::MutationState>> {
        let supported = self
            .capabilities()
            .get(CapabilityKind::Mutations)
            .is_some_and(|cap| cap.state == CapabilityState::Supported);
        match self.mutations.as_ref() {
            Some(state) if supported => Ok(state),
            _ => Err(LanceError::MutationPermissionDenied { operation }),
        }
    }

    pub async fn preview_catalog_action(
        &self,
        intent: CatalogIntent,
        cancellation: &CancellationToken,
    ) -> Result<CatalogPreview> {
        self.ensure_catalog_writable("preview catalog action")?;
        validate_table_name(intent.table())?;
        require_catalog_capability(self, &intent, "preview catalog action")?;

        let connection = match &self.inner {
            Inner::Embedded { connection } => connection.clone(),
            Inner::Raw { .. } => {
                return Err(LanceError::unsupported(
                    "catalog_action",
                    "table and index catalog actions require an embedded LanceDB connection",
                ));
            }
        };

        let (observed_version, summary) = match &intent {
            CatalogIntent::CreateTable {
                table,
                columns,
                table_metadata,
            } => {
                let _schema = build_table_schema(columns, table_metadata)?;
                match open_embedded_table(&connection, table, cancellation).await {
                    Ok(_) => {
                        return Err(LanceError::invalid_input(
                            "table",
                            format!("table `{table}` already exists"),
                        ));
                    }
                    Err(LanceError::Cancelled) => return Err(LanceError::Cancelled),
                    Err(_) => {}
                }
                (
                    None,
                    format!(
                        "Create empty table `{table}` with {} columns",
                        columns.len()
                    ),
                )
            }
            CatalogIntent::DropTable { table } => {
                let handle = open_embedded_table(&connection, table, cancellation).await?;
                let version = table_version(&handle, cancellation).await?;
                (
                    Some(version),
                    format!("Drop table `{table}` observed at version {version}"),
                )
            }
            CatalogIntent::CreateIndex {
                table,
                column,
                name,
                spec,
            } => {
                if column.trim().is_empty() {
                    return Err(LanceError::invalid_input(
                        "column",
                        "index column must not be empty",
                    ));
                }
                let schema = self.schema(table, None, cancellation).await?;
                if schema.arrow_schema.field_with_name(column).is_err() {
                    return Err(LanceError::UnknownColumn {
                        table: table.clone(),
                        column: column.clone(),
                    });
                }
                validate_index_spec(spec)?;
                let label = name.as_deref().unwrap_or("<default>");
                (
                    Some(schema.resolved_version),
                    format!(
                        "Create index `{label}` ({spec:?}) on `{table}.{column}` at version {}",
                        schema.resolved_version
                    ),
                )
            }
            CatalogIntent::DropIndex { table, index_name } => {
                if index_name.trim().is_empty() {
                    return Err(LanceError::invalid_input(
                        "index_name",
                        "index name must not be empty",
                    ));
                }
                let indexes = self.indexes(table, None, cancellation).await?;
                if !indexes.indices.iter().any(|idx| idx.name == *index_name) {
                    return Err(LanceError::invalid_input(
                        "index_name",
                        format!("index `{index_name}` does not exist on `{table}`"),
                    ));
                }
                (
                    Some(indexes.resolved_version),
                    format!(
                        "Drop index `{index_name}` from `{table}` at version {}",
                        indexes.resolved_version
                    ),
                )
            }
            CatalogIntent::CompactTable { table } => {
                let handle = open_embedded_table(&connection, table, cancellation).await?;
                let version = table_version(&handle, cancellation).await?;
                (
                    Some(version),
                    format!(
                        "Compact fragments on `{table}` at version {version} without pruning retained versions"
                    ),
                )
            }
            CatalogIntent::OptimizeIndices {
                table,
                index_names,
                retrain,
            } => {
                let indexes = self.indexes(table, None, cancellation).await?;
                if indexes.indices.is_empty() {
                    return Err(LanceError::invalid_input(
                        "index_names",
                        format!("table `{table}` has no indices to refresh"),
                    ));
                }
                for name in index_names {
                    if !indexes.indices.iter().any(|index| &index.name == name) {
                        return Err(LanceError::invalid_input(
                            "index_names",
                            format!("index `{name}` does not exist on `{table}`"),
                        ));
                    }
                }
                let scope = if index_names.is_empty() {
                    "all indices".to_owned()
                } else {
                    index_names.join(", ")
                };
                let mode = if *retrain {
                    "Retrain vector indices (scalar and full-text indices are only refreshed)"
                } else {
                    "Refresh indices with unindexed rows"
                };
                (
                    Some(indexes.resolved_version),
                    format!(
                        "{mode} on `{table}` ({scope}) at version {}",
                        indexes.resolved_version
                    ),
                )
            }
            CatalogIntent::RenameTable { .. } => {
                return Err(LanceError::unsupported(
                    "rename_table",
                    "this backend has no supported table rename operation",
                ));
            }
        };

        let preview_id = NEXT_CATALOG_PREVIEW_ID.fetch_add(1, Ordering::Relaxed);
        let operation_hash = catalog_operation_hash(
            self.backend(),
            self.info().path.as_path(),
            observed_version,
            &intent,
        );
        let preview = CatalogPreview {
            preview_id,
            backend: self.backend(),
            table: intent.table().to_owned(),
            observed_version,
            operation_hash,
            summary,
            intent,
            created_at: Utc::now(),
        };
        self.catalog_previews.insert(preview.clone());
        Ok(preview)
    }

    /// Commits an approved catalog action and appends it to the write audit
    /// trail when one is attached.
    pub async fn commit_catalog_action(
        &self,
        approval: ApprovedCatalogAction,
        cancellation: &CancellationToken,
    ) -> Result<CatalogReceipt> {
        let state = self.ensure_catalog_writable("commit catalog action")?;
        let _commit_guard = state.commit_lock().lock().await;
        let preview = self.catalog_previews.consume(&approval)?;
        let intent = preview.intent.clone();
        let receipt = self.commit_catalog_preview(preview, cancellation).await?;
        self.audit_catalog(&intent, &receipt).await;
        Ok(receipt)
    }

    async fn commit_catalog_preview(
        &self,
        preview: CatalogPreview,
        cancellation: &CancellationToken,
    ) -> Result<CatalogReceipt> {
        require_catalog_capability(self, &preview.intent, "commit catalog action")?;

        let connection = match &self.inner {
            Inner::Embedded { connection } => connection.clone(),
            Inner::Raw { .. } => {
                return Err(LanceError::unsupported(
                    "catalog_action",
                    "table and index catalog actions require an embedded LanceDB connection",
                ));
            }
        };

        let new_version = match &preview.intent {
            CatalogIntent::CreateTable {
                table,
                columns,
                table_metadata,
            } => {
                let schema = build_table_schema(columns, table_metadata)?;
                let created = cancellable(
                    {
                        let connection = connection.clone();
                        let table = table.clone();
                        async move {
                            connection
                                .create_empty_table(table, schema)
                                .execute()
                                .await
                                .map_err(LanceError::lancedb("create empty table"))
                        }
                    },
                    cancellation,
                )
                .await?;
                Some(table_version(&created, cancellation).await?)
            }
            CatalogIntent::DropTable { table } => {
                let expected = preview.observed_version.unwrap_or(0);
                let handle = open_embedded_table(&connection, table, cancellation).await?;
                let actual = table_version(&handle, cancellation).await?;
                if actual != expected {
                    return Err(LanceError::StaleHead { expected, actual });
                }
                cancellable(
                    {
                        let connection = connection.clone();
                        let table = table.clone();
                        async move {
                            connection
                                .drop_table(&table, &[])
                                .await
                                .map_err(LanceError::lancedb("drop table"))
                        }
                    },
                    cancellation,
                )
                .await?;
                None
            }
            CatalogIntent::CreateIndex {
                table,
                column,
                name,
                spec,
            } => {
                let expected = preview.observed_version.unwrap_or(0);
                let handle = open_embedded_table(&connection, table, cancellation).await?;
                let actual = table_version(&handle, cancellation).await?;
                if actual != expected {
                    return Err(LanceError::StaleHead { expected, actual });
                }
                let index = build_lancedb_index(spec)?;
                let custom_name = name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                cancellable(
                    {
                        let handle = handle.clone();
                        let column = column.clone();
                        async move {
                            let mut builder = handle.create_index(&[column.as_str()], index);
                            if let Some(index_name) = custom_name {
                                builder = builder.name(index_name);
                            }
                            builder
                                .execute()
                                .await
                                .map_err(LanceError::lancedb("create index"))
                        }
                    },
                    cancellation,
                )
                .await?;
                let refreshed = open_embedded_table(&connection, table, cancellation).await?;
                Some(table_version(&refreshed, cancellation).await?)
            }
            CatalogIntent::DropIndex { table, index_name } => {
                let expected = preview.observed_version.unwrap_or(0);
                let handle = open_embedded_table(&connection, table, cancellation).await?;
                let actual = table_version(&handle, cancellation).await?;
                if actual != expected {
                    return Err(LanceError::StaleHead { expected, actual });
                }
                cancellable(
                    {
                        let handle = handle.clone();
                        let index_name = index_name.clone();
                        async move {
                            handle
                                .drop_index(&index_name)
                                .await
                                .map_err(LanceError::lancedb("drop index"))
                        }
                    },
                    cancellation,
                )
                .await?;
                let refreshed = open_embedded_table(&connection, table, cancellation).await?;
                Some(table_version(&refreshed, cancellation).await?)
            }
            CatalogIntent::CompactTable { table } => {
                let expected = preview.observed_version.unwrap_or(0);
                let handle = open_embedded_table(&connection, table, cancellation).await?;
                let actual = table_version(&handle, cancellation).await?;
                if actual != expected {
                    return Err(LanceError::StaleHead { expected, actual });
                }
                cancellable(
                    {
                        let handle = handle.clone();
                        async move {
                            handle
                                .optimize(OptimizeAction::Compact {
                                    options: Default::default(),
                                    remap_options: None,
                                })
                                .await
                                .map_err(LanceError::lancedb("compact table"))
                        }
                    },
                    cancellation,
                )
                .await?;
                let refreshed = open_embedded_table(&connection, table, cancellation).await?;
                Some(table_version(&refreshed, cancellation).await?)
            }
            CatalogIntent::OptimizeIndices {
                table,
                index_names,
                retrain,
            } => {
                let expected = preview.observed_version.unwrap_or(0);
                let handle = open_embedded_table(&connection, table, cancellation).await?;
                let actual = table_version(&handle, cancellation).await?;
                if actual != expected {
                    return Err(LanceError::StaleHead { expected, actual });
                }
                let mut options = lancedb::table::OptimizeOptions::default();
                options.index_names = (!index_names.is_empty()).then(|| index_names.clone());
                options.retrain = *retrain;
                cancellable(
                    {
                        let handle = handle.clone();
                        async move {
                            handle
                                .optimize(OptimizeAction::Index(options))
                                .await
                                .map_err(LanceError::lancedb("optimize indices"))
                        }
                    },
                    cancellation,
                )
                .await?;
                let refreshed = open_embedded_table(&connection, table, cancellation).await?;
                Some(table_version(&refreshed, cancellation).await?)
            }
            CatalogIntent::RenameTable { .. } => {
                return Err(LanceError::unsupported(
                    "rename_table",
                    "this backend has no supported table rename operation",
                ));
            }
        };

        Ok(CatalogReceipt {
            table: preview.table,
            previous_version: preview.observed_version,
            new_version,
            operation_hash: preview.operation_hash,
            summary: preview.summary,
            committed_at: Utc::now(),
        })
    }
}

pub(super) fn require_catalog_capability(
    adapter: &LanceAdapter,
    intent: &CatalogIntent,
    operation: &'static str,
) -> Result<()> {
    let kind = match intent {
        CatalogIntent::OptimizeIndices { .. } => CapabilityKind::IndexMaintenance,
        CatalogIntent::RenameTable { .. } => CapabilityKind::RenameTable,
        _ => return Ok(()),
    };
    adapter.capabilities().require(kind, operation)
}

pub(crate) fn validate_index_spec(spec: &IndexBuildSpec) -> Result<()> {
    if let IndexBuildSpec::IvfFlat { num_partitions, .. } = spec
        && (*num_partitions == 0 || *num_partitions > 4_096)
    {
        return Err(LanceError::invalid_input(
            "num_partitions",
            "IVF_FLAT partition count must be in 1..=4096",
        ));
    }
    Ok(())
}

pub(crate) fn build_lancedb_index(spec: &IndexBuildSpec) -> Result<Index> {
    validate_index_spec(spec)?;
    Ok(match spec {
        IndexBuildSpec::IvfFlat {
            num_partitions,
            metric,
        } => {
            let distance = match metric {
                DistanceMetric::L2 => LanceDbDistanceType::L2,
                DistanceMetric::Cosine => LanceDbDistanceType::Cosine,
                DistanceMetric::Dot => LanceDbDistanceType::Dot,
            };
            Index::IvfFlat(
                IvfFlatIndexBuilder::default()
                    .num_partitions(*num_partitions)
                    .distance_type(distance),
            )
        }
        IndexBuildSpec::BTree => Index::BTree(BTreeIndexBuilder::default()),
        IndexBuildSpec::Bitmap => Index::Bitmap(BitmapIndexBuilder::default()),
        IndexBuildSpec::FullText => Index::FTS(FtsIndexBuilder::default()),
    })
}

pub(super) async fn open_embedded_table(
    connection: &lancedb::Connection,
    table: &str,
    cancellation: &CancellationToken,
) -> Result<lancedb::Table> {
    let connection = connection.clone();
    let table_name = table.to_owned();
    cancellable(
        async move {
            connection
                .open_table(&table_name)
                .execute()
                .await
                .map_err(|source| match source {
                    lancedb::Error::TableNotFound { .. } => LanceError::UnknownTable {
                        backend: BackendKind::EmbeddedLanceDb,
                        table: table_name,
                    },
                    other => LanceError::LanceDb {
                        operation: "open embedded table",
                        source: other,
                    },
                })
        },
        cancellation,
    )
    .await
}

pub(super) async fn table_version(
    table: &lancedb::Table,
    cancellation: &CancellationToken,
) -> Result<u64> {
    let table = table.clone();
    cancellable(
        async move {
            table
                .version()
                .await
                .map_err(LanceError::lancedb("read table version"))
        },
        cancellation,
    )
    .await
}
