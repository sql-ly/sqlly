//! Database-to-AI bridge (WOW-11) inside the lab: "find source columns by
//! meaning" over a locally embedded metadata index, and a local join of
//! sampled hits from the written table with approved operational fields.
//! Every join reports what moved and when the source was read; a different
//! connection than the one the dataset came from needs explicit approval.

use crate::lance::view_support::DisabledEdge as _;
use crate::lance::view_support::beside_inputs;
use std::sync::Arc;

use futures::StreamExt as _;
use sqlly_engines::lance::arrow;
use sqlly_lance::{LanceAdapter, ScanRequest, SearchRequest};
use sqlly_services::ingestion::embed::{EmbedStats, embed_texts};
use sqlly_services::ingestion::{
    ConnectionRef, JoinRequest, MetadataEntry, SemanticMetadataIndex, join_with_operational,
    resolve_embedder,
};

use super::super::op_host;
use super::model::{Approvals, SourceKind, lab_error};
use super::text::read_only_mode_key;
use super::*;

/// Hits sampled from the written table for the join.
const JOIN_SAMPLE: usize = 50;
/// Operational rows the join may read.
const JOIN_MAX_ROWS: usize = 10_000;
/// Joined rows kept for the grid.
const JOIN_GRID_ROWS: usize = 500;
const METADATA_RESULTS: usize = 10;

impl IngestionLabView {
    /// Embeds one description per previewed source column with the
    /// configured provider (offline fixture or a local runtime).
    pub(super) fn build_metadata_index(&mut self, cx: &mut Context<Self>) {
        let Some(snapshot) = &self.snapshot else {
            return;
        };
        let embedding = match self.draft.embedding() {
            Ok(embedding) => embedding,
            Err(error) => {
                self.report_draft_error(error);
                cx.notify();
                return;
            }
        };
        let table = self.draft.get(DraftField::Name).trim().to_owned();
        let entries: Vec<MetadataEntry> = snapshot
            .columns
            .iter()
            .map(|column| MetadataEntry {
                table: table.clone(),
                column: Some(column.name.clone()),
                data_type: None,
                description: column.name.replace(['_', '.'], " "),
            })
            .collect();
        let approved: Vec<String> = self.draft.approved_secret_columns.iter().cloned().collect();
        let approve_network = self.draft.approvals.network;
        self.error = None;
        op_host::spawn_operation(
            self,
            cx,
            |this| &mut this.ops.metadata,
            move |cancel| async move {
                let embedder = resolve_embedder(&embedding, approve_network)
                    .await
                    .map_err(|error| lab_error(&error))?;
                SemanticMetadataIndex::build(entries, embedder, embedding, approved, &cancel)
                    .await
                    .map(Arc::new)
                    .map_err(|error| lab_error(&error))
            },
            |this, generation, result, cx| {
                match result {
                    Ok(index) => {
                        if this.ops.metadata.succeed(generation) {
                            this.status = Some((
                                "lance.ingestion.metadata_built",
                                crate::localization::count(index.len()),
                            ));
                            this.metadata_index = Some(index);
                            this.metadata_hits.clear();
                            this.grids.metadata = None;
                        }
                    }
                    Err(error) => this.fail_metadata(generation, error),
                }
                cx.notify();
            },
        );
    }

    fn fail_metadata(&mut self, generation: u64, error: LabError) {
        let kind = if error.is_cancelled() {
            super::super::view_model::LanceErrorKind::Cancelled
        } else {
            super::super::view_model::LanceErrorKind::Failed
        };
        if self.ops.metadata.fail(generation, kind) && !error.is_cancelled() {
            self.error = Some(error);
        }
    }

    pub(super) fn search_metadata(&mut self, cx: &mut Context<Self>) {
        let Some(index) = self.metadata_index.clone() else {
            return;
        };
        let query = self.metadata_query_input.read(cx).value().to_string();
        if query.trim().is_empty() {
            return;
        }
        op_host::spawn_operation(
            self,
            cx,
            |this| &mut this.ops.metadata,
            move |cancel| async move {
                index
                    .search(&query, METADATA_RESULTS, &cancel)
                    .await
                    .map_err(|error| lab_error(&error))
            },
            |this, generation, result, cx| {
                match result {
                    Ok(hits) => {
                        if this.ops.metadata.succeed(generation) {
                            this.metadata_hits = hits;
                            this.grids.metadata = grids::metadata_grid(&this.metadata_hits, cx);
                        }
                    }
                    Err(error) => this.fail_metadata(generation, error),
                }
                cx.notify();
            },
        );
    }

    /// The identity of the connection the target table was ingested from,
    /// from the newest successful run that wrote it.
    fn dataset_source_identity(&self, table: &str) -> Option<String> {
        self.run
            .iter()
            .chain(self.history.iter())
            .find(|run| run.target.table == table && run.status.is_terminal_success())
            .map(|run| run.source.identity.clone())
    }

    pub(super) fn join_ready(&self) -> bool {
        self.draft.source == SourceKind::Relational
            && self.draft.connection_id.is_some()
            && self.draft.to_config().is_ok()
    }

    /// Samples hits from the written table and joins them, in memory, with
    /// the approved operational fields read read-only from the source.
    pub(super) fn join_operational(&mut self, cx: &mut Context<Self>) {
        let config = match self.draft.to_config() {
            Ok(config) => config,
            Err(error) => {
                self.report_draft_error(error);
                cx.notify();
                return;
            }
        };
        let Some(connection_id) = self.draft.connection_id.clone() else {
            return;
        };
        let env = self.source_environment_for_join();
        let target_path = config.target.path.clone();
        let table = config.target.resolved_table();
        let query = self.draft.get(DraftField::Query).to_owned();
        let id_column = config.mapping.id_column.clone();
        let mut approved_fields = self.draft.list(DraftField::JoinFields);
        if approved_fields.is_empty() {
            approved_fields = config.mapping.metadata_columns.clone();
        }
        let approved_secret_columns = config.mapping.approved_secret_columns.clone();
        let dataset_source_identity = self.dataset_source_identity(&table);
        let Approvals {
            cross_connection, ..
        } = self.draft.approvals;
        let search_text = Some(self.draft.get(DraftField::JoinSearchText).trim().to_owned())
            .filter(|text| !text.is_empty());
        let embedding = config.embedding.clone();
        let approve_network = self.draft.approvals.network;
        self.error = None;
        op_host::spawn_operation(
            self,
            cx,
            |this| &mut this.ops.join,
            move |cancel| async move {
                let adapter = LanceAdapter::open_embedded(&target_path)
                    .await
                    .map_err(|error| {
                        LabError::new("lance.ingestion.join_no_table", error.to_string())
                    })?;
                // Real retrieval hits when a search text is given (embedded
                // with the pipeline's provider, exact search on `vector`);
                // otherwise the first rows of the table, labeled as a scan.
                let mut stream = match &search_text {
                    Some(text) => {
                        let embedder = resolve_embedder(&embedding, approve_network)
                            .await
                            .map_err(|error| lab_error(&error))?;
                        let vector = embed_texts(
                            &embedder,
                            &embedding,
                            vec![text.clone()],
                            &EmbedStats::default(),
                            &cancel,
                        )
                        .await
                        .map_err(|error| lab_error(&error))?
                        .pop()
                        .unwrap_or_default();
                        let mut request = SearchRequest::new(table.clone(), "vector", vector);
                        request.k = JOIN_SAMPLE;
                        request.projection = vec!["source_id".to_owned()];
                        adapter
                            .search(request, cancel.clone())
                            .await
                            .map_err(|error| {
                                LabError::new(
                                    "lance.ingestion.join_search_failed",
                                    error.to_string(),
                                )
                            })?
                            .stream
                    }
                    None => {
                        let mut request = ScanRequest::new(table.clone());
                        request.projection = vec!["source_id".to_owned()];
                        request.limit = JOIN_SAMPLE;
                        adapter
                            .scan(request, cancel.clone())
                            .await
                            .map_err(|error| {
                                LabError::new("lance.ingestion.join_no_table", error.to_string())
                            })?
                            .stream
                    }
                };
                let mut hits = None;
                while let Some(batch) = stream.next().await {
                    let batch = batch.map_err(|error| {
                        LabError::new("lance.ingestion.join_no_table", error.to_string())
                    })?;
                    if batch.num_rows() > 0 {
                        hits = Some(batch.slice(0, batch.num_rows().min(JOIN_SAMPLE)));
                        break;
                    }
                }
                let hits = hits
                    .ok_or_else(|| LabError::new("lance.ingestion.join_no_hits", table.clone()))?;
                let queries = env.0;
                let joined = join_with_operational(
                    queries.as_ref(),
                    JoinRequest {
                        hits,
                        hit_id_column: "source_id".to_owned(),
                        connection: ConnectionRef::Saved { connection_id },
                        saved_profile: env.1,
                        base_dir: &target_path,
                        query,
                        id_column,
                        approved_fields,
                        approved_secret_columns,
                        max_rows_read: JOIN_MAX_ROWS,
                        dataset_source_identity,
                        approve_cross_connection: cross_connection,
                    },
                    &cancel,
                )
                .await
                .map_err(|error| lab_error(&error))?;
                let columns = joined
                    .batches
                    .first()
                    .map(|batch| {
                        batch
                            .schema()
                            .fields()
                            .iter()
                            .map(|field| arrow::result_column(field))
                            .collect()
                    })
                    .unwrap_or_default();
                let mut rows = Vec::new();
                'batches: for batch in &joined.batches {
                    for row in 0..batch.num_rows() {
                        if rows.len() == JOIN_GRID_ROWS {
                            break 'batches;
                        }
                        rows.push(arrow::row_values(batch, row));
                    }
                }
                Ok::<_, LabError>(JoinOutcome {
                    hits_query: search_text,
                    movement: joined.movement,
                    columns,
                    rows,
                })
            },
            |this, generation, result, cx| {
                match result {
                    Ok(outcome) => {
                        if this.ops.join.succeed(generation) {
                            this.join = Some(outcome);
                            this.rebuild_grids(cx);
                        }
                    }
                    Err(error) => {
                        let kind = if error.is_cancelled() {
                            super::super::view_model::LanceErrorKind::Cancelled
                        } else {
                            super::super::view_model::LanceErrorKind::Failed
                        };
                        if this.ops.join.fail(generation, kind) && !error.is_cancelled() {
                            this.error = Some(error);
                        }
                    }
                }
                cx.notify();
            },
        );
    }

    fn source_environment_for_join(
        &self,
    ) -> (
        Arc<dyn sqlly_services::QueryExecutor>,
        Option<ConnectionProfile>,
    ) {
        let profile = self.draft.connection_id.as_ref().and_then(|id| {
            self.relational_profiles
                .iter()
                .find(|profile| profile.id.0.to_string() == *id)
                .cloned()
        });
        (
            Arc::new(sqlly_services::DefaultQueryExecutor::new()),
            profile,
        )
    }

    pub(super) fn render_bridge(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.ops.metadata.is_active() || self.ops.join.is_active();
        let mut pane = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(8.0)))
            .child(note_text("lance.ingestion.metadata_note"))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_end()
                    .gap(px(Theme::scaled(8.0)))
                    .child(beside_inputs(
                        Button::new("ingest-build-metadata")
                            .disabled_edged(busy || self.snapshot.is_none())
                            .label(crate::localization::text(
                                "lance.ingestion.metadata_build_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.build_metadata_index(cx))),
                    ))
                    .child(
                        div()
                            .min_w(px(Theme::scaled(260.0)))
                            .child(Input::new(&self.metadata_query_input).disabled(busy)),
                    )
                    .child(beside_inputs(
                        Button::new("ingest-search-metadata")
                            .disabled_edged(busy || self.metadata_index.is_none())
                            .label(crate::localization::text(
                                "lance.ingestion.metadata_search_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.search_metadata(cx))),
                    )),
            );
        if self.snapshot.is_none() {
            pane = pane.child(note_text("lance.ingestion.metadata_needs_preview"));
        }
        if !self.metadata_hits.is_empty() {
            pane = pane
                .child(note_text("lance.ingestion.metadata_score_note"))
                .child(resizable_pane(
                    "lance.ingestion.metadata_results_label",
                    self.grids.metadata.as_ref(),
                    "lance.ingestion.metadata_no_results",
                    160.0,
                    cx,
                ));
        }
        pane = pane
            .child(section_label("lance.ingestion.join_label"))
            .child(note_text("lance.ingestion.join_note"))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_end()
                    .gap(px(Theme::scaled(8.0)))
                    .child(self.input_field(DraftField::JoinSearchText))
                    .child(self.input_field(DraftField::JoinFields))
                    .child(super::render::slotted(
                        Checkbox::new("ingest-approve-cross")
                            .label(crate::localization::text(
                                "lance.ingestion.approve_cross_label",
                            ))
                            .checked(self.draft.approvals.cross_connection)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.draft.approvals.cross_connection = *checked;
                                cx.notify();
                            })),
                    ))
                    .child(super::render::slotted(beside_inputs(
                        Button::new("ingest-join")
                            .disabled_edged(busy || !self.join_ready())
                            .label(crate::localization::text("lance.ingestion.join_button"))
                            .on_click(cx.listener(|this, _, _, cx| this.join_operational(cx))),
                    ))),
            );
        if !self.join_ready() {
            pane = pane.child(note_text("lance.ingestion.join_needs_relational"));
        }
        if let Some(join) = &self.join {
            let movement = &join.movement;
            pane = pane.child(match &join.hits_query {
                Some(query) => note(crate::localization::format(
                    "lance.ingestion.hits_from_search",
                    &[("query", query)],
                )),
                None => warning_text(crate::localization::text("lance.ingestion.hits_from_scan")),
            });
            pane = pane
                .child(note(crate::localization::format(
                    "lance.ingestion.movement",
                    &[
                        (
                            "source",
                            super::model::source_display_name(
                                &movement.source_identity,
                                &self.relational_profiles,
                            ),
                        ),
                        (
                            "time",
                            super::model::snapshot_time_text(&movement.source_snapshot_time),
                        ),
                        ("rows_read", crate::localization::count(movement.rows_read)),
                        (
                            "rows_kept",
                            crate::localization::count(movement.rows_retained),
                        ),
                        ("fields", movement.fields_read.join(", ")),
                        ("hits", crate::localization::count(movement.hits)),
                        ("matched", crate::localization::count(movement.hits_matched)),
                        ("destination", movement.destination.clone()),
                    ],
                )))
                .child(note(crate::localization::format(
                    "lance.ingestion.movement_read_only",
                    &[(
                        "mode",
                        crate::localization::text(read_only_mode_key(
                            movement.read_only.database_mode,
                        )),
                    )],
                )))
                .child(note_text("lance.ingestion.snapshot_time_note"));
            if movement.truncated {
                pane = pane.child(warning_text(crate::localization::text(
                    "lance.ingestion.join_truncated",
                )));
            }
            pane = pane.child(resizable_pane(
                "lance.ingestion.join_results_label",
                self.grids.join.as_ref(),
                "lance.ingestion.join_no_rows",
                200.0,
                cx,
            ));
        }
        pane.into_any_element()
    }
}
