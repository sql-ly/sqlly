//! Inputs, selects and their subscriptions. Each control writes straight
//! into the draft and invalidates whatever was derived from the old value.

use sqlly_services::ingestion::{DeletePolicy, TargetIsolation};

use super::model::{FORMATS, IndexChoice, PROVIDERS, SourceKind};
use super::text::{format_key, provider_key};
use super::*;

/// Fields whose change makes the source preview stale (everything else only
/// invalidates the plan).
fn affects_source(field: DraftField) -> bool {
    matches!(
        field,
        DraftField::FilePath
            | DraftField::ParquetUri
            | DraftField::ParquetBatchSize
            | DraftField::DocsRoot
            | DraftField::MaxRecords
            | DraftField::IdColumn
            | DraftField::TextColumns
            | DraftField::MetadataColumns
            | DraftField::TimestampColumn
            | DraftField::RedactColumns
    )
}

fn affects_chunks(field: DraftField) -> bool {
    matches!(
        field,
        DraftField::ChunkSize
            | DraftField::ChunkOverlap
            | DraftField::CharsPerToken
            | DraftField::MaxInputTokens
    )
}

/// Saved connections a relational source can read (not Lance, not
/// command engines such as Redis).
pub(super) fn relational_profiles() -> Vec<ConnectionProfile> {
    crate::connection::ConnectionStore::global()
        .list()
        .into_iter()
        .filter(|profile| {
            !profile.database_type.is_lance()
                && !profile.database_type.is_command_engine()
                && !profile.database_type.is_document_store()
        })
        .collect()
}

/// Saved embedding provider profiles from the OS-keyring-backed store.
pub(super) fn embedding_profiles() -> Vec<sqlly_services::embedding_profiles::EmbeddingProfile> {
    sqlly_services::embedding_profiles::EmbeddingProfileStore::open_default()
        .map(|store| store.list())
        .unwrap_or_default()
}

pub(super) fn build_inputs(
    draft: &IngestionDraft,
    window: &mut Window,
    cx: &mut Context<IngestionLabView>,
    subscriptions: &mut Vec<Subscription>,
) -> BTreeMap<DraftField, Entity<InputState>> {
    let mut inputs = BTreeMap::new();
    for field in DraftField::ALL {
        if field == DraftField::Query {
            continue;
        }
        let value = draft.get(field).to_owned();
        let placeholder = match field {
            DraftField::ParquetUri => Some("lance.ingestion.parquet_uri_placeholder"),
            DraftField::TimestampColumn => Some("lance.ingestion.timestamp_column_placeholder"),
            DraftField::RedactColumns => Some("lance.ingestion.redact_columns_placeholder"),
            DraftField::CheckpointPath => Some("lance.ingestion.checkpoint_path_placeholder"),
            DraftField::BatchFlushRows => Some("lance.ingestion.batch_flush_rows_placeholder"),
            _ => None,
        };
        let input = cx.new(|cx| {
            let state = InputState::new(window, cx).default_value(value);
            match placeholder {
                Some(key) => {
                    state.placeholder(crate::localization::input_placeholder(window, cx, key))
                }
                None => state,
            }
        });
        subscriptions.push(cx.subscribe_in(
            &input,
            window,
            move |this, input, event: &InputEvent, _window, cx| {
                if !matches!(event, InputEvent::Change) || this.syncing_controls {
                    return;
                }
                let value = input.read(cx).value().to_string();
                if !this.draft.set(field, &value) {
                    return;
                }
                if field.identifies_source() {
                    this.source_columns.clear();
                }
                if affects_source(field) {
                    this.invalidate_source();
                } else {
                    this.invalidate_plan();
                }
                if affects_chunks(field) {
                    this.invalidate_previews();
                }
                cx.notify();
            },
        ));
        inputs.insert(field, input);
    }
    inputs
}

pub(super) fn build_textarea(
    placeholder: &'static str,
    window: &mut Window,
    cx: &mut Context<IngestionLabView>,
    subscriptions: &mut Vec<Subscription>,
    apply: impl Fn(&mut IngestionLabView, &str) + 'static,
) -> Entity<TextareaState> {
    let input = cx.new(|cx| {
        TextareaState::new(window, cx).auto_grow(3, 10).placeholder(
            crate::localization::input_placeholder(window, cx, placeholder),
        )
    });
    subscriptions.push(cx.subscribe_in(
        &input,
        window,
        move |this, input, event: &InputEvent, _window, cx| {
            if matches!(event, InputEvent::Change) && !this.syncing_controls {
                let value = input.read(cx).value().to_string();
                apply(this, &value);
                cx.notify();
            }
        },
    ));
    input
}

fn select(
    window: &mut Window,
    cx: &mut Context<IngestionLabView>,
    subscriptions: &mut Vec<Subscription>,
    apply: impl Fn(&mut IngestionLabView, usize) + 'static,
) -> Entity<SelectState<Vec<String>>> {
    let state = cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
    subscriptions.push(cx.subscribe_in(
        &state,
        window,
        move |this, select, event: &SelectEvent<Vec<String>>, _window, cx| {
            if this.syncing_controls || !matches!(event, SelectEvent::Confirm(Some(_))) {
                return;
            }
            if let Some(row) = select.read(cx).selected_index(cx).map(|index| index.row) {
                apply(this, row);
                cx.notify();
            }
        },
    ));
    state
}

pub(super) fn build_selects(
    window: &mut Window,
    cx: &mut Context<IngestionLabView>,
    subscriptions: &mut Vec<Subscription>,
) -> Selects {
    Selects {
        source: select(window, cx, subscriptions, |this, row| {
            if let Some(kind) = SourceKind::ALL.get(row)
                && this.draft.source != *kind
            {
                this.draft.source = *kind;
                this.source_columns.clear();
                this.invalidate_source();
            }
        }),
        connection: select(window, cx, subscriptions, |this, row| {
            let id = this
                .relational_profiles
                .get(row)
                .map(|profile| profile.id.0.to_string());
            if id.is_some() && this.draft.connection_id != id {
                this.draft.connection_id = id;
                this.source_columns.clear();
                this.invalidate_source();
            }
        }),
        format: select(window, cx, subscriptions, |this, row| {
            if let Some(format) = FORMATS.get(row)
                && this.draft.file_format != *format
            {
                this.draft.file_format = *format;
                this.source_columns.clear();
                this.invalidate_source();
            }
        }),
        strategy: select(window, cx, subscriptions, |this, row| {
            if let Some(strategy) = StrategyKind::ALL.get(row)
                && this.draft.strategy != *strategy
            {
                this.draft.strategy = *strategy;
                this.invalidate_plan();
            }
        }),
        tokenizer: select(window, cx, subscriptions, |this, row| {
            let chars = row == 1;
            if this.draft.chars_per_token != chars {
                this.draft.chars_per_token = chars;
                this.invalidate_plan();
                this.invalidate_previews();
            }
        }),
        embedding_profile: select(window, cx, subscriptions, |this, row| {
            if row == 0 {
                if this.draft.selected_embedding_profile_id.is_some() {
                    this.draft.clear_embedding_profile();
                    this.invalidate_plan();
                }
                return;
            }
            let Some(profile) = this.embedding_profiles.get(row - 1).cloned() else {
                return;
            };
            this.draft.apply_embedding_profile(&profile);
            this.pending_values.push((
                DraftField::Model,
                this.draft.get(DraftField::Model).to_owned(),
            ));
            this.pending_values.push((
                DraftField::Dimensions,
                this.draft.get(DraftField::Dimensions).to_owned(),
            ));
            this.controls_dirty = true;
            this.metadata_index = None;
            this.invalidate_plan();
        }),
        provider: select(window, cx, subscriptions, |this, row| {
            if let Some(provider) = PROVIDERS.get(row)
                && this.draft.provider != *provider
            {
                this.draft.provider = *provider;
                this.draft.clear_embedding_profile();
                this.controls_dirty = true;
                this.metadata_index = None;
                this.invalidate_plan();
            }
        }),
        isolation: select(window, cx, subscriptions, |this, row| {
            let isolation = if row == 1 {
                TargetIsolation::Production
            } else {
                TargetIsolation::TestDataset
            };
            if this.draft.isolation != isolation {
                this.draft.isolation = isolation;
                this.invalidate_plan();
            }
        }),
        index: select(window, cx, subscriptions, |this, row| {
            if let Some(choice) = IndexChoice::ALL.get(row)
                && this.draft.index != *choice
            {
                this.draft.index = *choice;
                this.invalidate_plan();
            }
        }),
        judgment: select(window, cx, subscriptions, |this, row| {
            let chunks = row == 1;
            if this.draft.judge_chunks != chunks {
                this.draft.judge_chunks = chunks;
                this.invalidate_plan();
            }
        }),
        delete_policy: select(window, cx, subscriptions, |this, row| {
            let policy = if row == 1 {
                DeletePolicy::Propagate
            } else {
                DeletePolicy::Retain
            };
            if this.draft.delete_policy != policy {
                this.draft.delete_policy = policy;
                this.invalidate_plan();
            }
        }),
    }
}

/// A select, its labels and the selected row, applied together.
type SelectSync<'a> = (
    &'a Entity<SelectState<Vec<String>>>,
    Vec<String>,
    Option<usize>,
);

fn labels(keys: impl IntoIterator<Item = &'static str>) -> Vec<String> {
    keys.into_iter().map(crate::localization::text).collect()
}

impl IngestionLabView {
    /// Applies dialog-chosen values and, after a language change or a
    /// connection refresh, rebuilds every select's labels and selection.
    pub(super) fn sync_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for (field, value) in std::mem::take(&mut self.pending_values) {
            if let Some(input) = self.inputs.get(&field) {
                input.update(cx, |input, cx| input.set_value(value.clone(), window, cx));
            }
            if self.draft.set(field, &value) {
                if field.identifies_source() {
                    self.source_columns.clear();
                }
                if affects_source(field) {
                    self.invalidate_source();
                } else {
                    self.invalidate_plan();
                }
            }
        }
        if !self.controls_dirty {
            return;
        }
        self.controls_dirty = false;
        self.syncing_controls = true;
        let draft = &self.draft;
        let entries: [SelectSync<'_>; 11] = [
            (
                &self.selects.source,
                labels(SourceKind::ALL.map(SourceKind::key)),
                SourceKind::ALL
                    .iter()
                    .position(|kind| *kind == draft.source),
            ),
            (
                &self.selects.connection,
                self.relational_profiles
                    .iter()
                    .map(|profile| profile.name.clone())
                    .collect(),
                draft.connection_id.as_ref().and_then(|id| {
                    self.relational_profiles
                        .iter()
                        .position(|profile| profile.id.0.to_string() == *id)
                }),
            ),
            (
                &self.selects.format,
                labels(FORMATS.map(format_key)),
                FORMATS
                    .iter()
                    .position(|format| *format == draft.file_format),
            ),
            (
                &self.selects.strategy,
                labels(StrategyKind::ALL.map(StrategyKind::key)),
                StrategyKind::ALL
                    .iter()
                    .position(|strategy| *strategy == draft.strategy),
            ),
            (
                &self.selects.tokenizer,
                labels([
                    "lance.ingestion.tokenizer_whitespace",
                    "lance.ingestion.tokenizer_chars",
                ]),
                Some(usize::from(draft.chars_per_token)),
            ),
            (
                &self.selects.embedding_profile,
                crate::lance::query_input_ui::saved_profile_labels(&self.embedding_profiles),
                Some(
                    draft
                        .selected_embedding_profile_id
                        .as_deref()
                        .and_then(|id| self.embedding_profiles.iter().position(|p| p.id == id))
                        .map(|index| index + 1)
                        .unwrap_or(0),
                ),
            ),
            (
                &self.selects.provider,
                labels(PROVIDERS.map(provider_key)),
                PROVIDERS
                    .iter()
                    .position(|provider| *provider == draft.provider),
            ),
            (
                &self.selects.isolation,
                labels([
                    "lance.ingestion.isolation_test",
                    "lance.ingestion.isolation_production",
                ]),
                Some(usize::from(draft.isolation == TargetIsolation::Production)),
            ),
            (
                &self.selects.index,
                labels(IndexChoice::ALL.map(IndexChoice::key)),
                IndexChoice::ALL
                    .iter()
                    .position(|choice| *choice == draft.index),
            ),
            (
                &self.selects.judgment,
                labels([
                    "lance.ingestion.judgment_source_id",
                    "lance.ingestion.judgment_chunk_id",
                ]),
                Some(usize::from(draft.judge_chunks)),
            ),
            (
                &self.selects.delete_policy,
                labels([
                    "lance.ingestion.delete_retain",
                    "lance.ingestion.delete_propagate",
                ]),
                Some(usize::from(draft.delete_policy == DeletePolicy::Propagate)),
            ),
        ];
        for (select, items, selected) in entries {
            select.update(cx, |select, cx| {
                select.set_items(items, window, cx);
                select.set_selected_index(selected.map(IndexPath::new), window, cx);
            });
        }
        self.syncing_controls = false;
    }

    /// Picks a file or folder for `field` with the native dialog.
    pub(super) fn browse(&mut self, field: DraftField, cx: &mut Context<Self>) {
        let directories = matches!(field, DraftField::DocsRoot | DraftField::TargetPath);
        let apply = move |this: &mut Self, path: PathBuf, cx: &mut Context<Self>| {
            this.path_prompt = None;
            this.pending_values
                .push((field, path.display().to_string()));
            cx.notify();
        };
        self.path_prompt = Some(if directories {
            super::super::op_host::pick_directory(cx, "lance.ingestion.browse_prompt", apply)
        } else {
            super::super::op_host::pick_file(cx, "lance.ingestion.browse_prompt", apply)
        });
    }

    pub(super) fn toggle_secret_approval(
        &mut self,
        column: String,
        approved: bool,
        cx: &mut Context<Self>,
    ) {
        let changed = if approved {
            self.draft.approved_secret_columns.insert(column)
        } else {
            self.draft.approved_secret_columns.remove(&column)
        };
        // The preview stays: its columns are still right, only the plan
        // built from the old approvals is stale.
        if changed {
            self.invalidate_plan();
        }
        cx.notify();
    }
}
