//! Pure state for the Ingestion & Chunking Lab: the editable pipeline draft
//! and its conversion to a `PipelineConfig`, the per-stage status of the
//! pipeline graph, error-to-catalog mapping and run-history decisions.
//! Nothing here touches the UI or the filesystem.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use sqlly_core::ConnectionProfile;
use sqlly_lance::{DistanceMetric, IndexBuildSpec};
use sqlly_services::embedding_profiles::EmbeddingProfile;
use sqlly_services::ingestion::config::{
    BudgetConfig, CostConfig, DEFAULT_COMMIT_EVERY_RECORDS, DEFAULT_MAX_RECORDS,
    DEFAULT_PARQUET_BATCH_SIZE, PIPELINE_CONFIG_SCHEMA_VERSION, RetryConfig,
};
use sqlly_services::ingestion::{
    ChunkingConfig, ConnectionRef, CostEstimate, DeletePolicy, EmbeddingConfig, FieldMapping,
    FileFormat, IndexStep, IngestionError, IngestionRun, PipelineConfig, ProviderKind, RunStatus,
    SourceConfig, TargetConfig, TargetIsolation, TokenizerConfig, check_budget,
};

/// Records read for a source preview; the run itself uses the draft's limit.
pub(crate) const PREVIEW_RECORDS: usize = 200;
/// Fills a blank chunk size for a source preview only, which never chunks.
const PREVIEW_ONLY_CHUNK_SIZE: &str = "512";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SourceKind {
    Relational,
    File,
    Parquet,
    Documents,
    /// Listed so the user sees it is not available, never selectable.
    Pdf,
}

impl SourceKind {
    pub const ALL: [Self; 5] = [
        Self::Relational,
        Self::File,
        Self::Parquet,
        Self::Documents,
        Self::Pdf,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Self::Relational => "lance.ingestion.source_relational",
            Self::File => "lance.ingestion.source_file",
            Self::Parquet => "lance.ingestion.source_parquet",
            Self::Documents => "lance.ingestion.source_documents",
            Self::Pdf => "lance.ingestion.source_pdf",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StrategyKind {
    FixedChars,
    FixedTokens,
    HeadingAware,
}

impl StrategyKind {
    pub const ALL: [Self; 3] = [Self::FixedChars, Self::FixedTokens, Self::HeadingAware];

    pub fn key(self) -> &'static str {
        match self {
            Self::FixedChars => "lance.ingestion.strategy_fixed_chars",
            Self::FixedTokens => "lance.ingestion.strategy_fixed_tokens",
            Self::HeadingAware => "lance.ingestion.strategy_heading_aware",
        }
    }

    pub fn config(self, size: usize, overlap: usize) -> ChunkingConfig {
        match self {
            Self::FixedChars => ChunkingConfig::FixedChars {
                max_chars: size,
                overlap_chars: overlap,
            },
            Self::FixedTokens => ChunkingConfig::FixedTokens {
                max_tokens: size,
                overlap_tokens: overlap,
            },
            Self::HeadingAware => ChunkingConfig::HeadingAware {
                max_tokens: size,
                overlap_tokens: overlap,
            },
        }
    }
}

pub(crate) const PROVIDERS: [ProviderKind; 4] = [
    ProviderKind::Fixture,
    ProviderKind::Ollama,
    ProviderKind::Mlx,
    ProviderKind::OpenAi,
];
pub(crate) const FORMATS: [FileFormat; 3] =
    [FileFormat::Csv, FileFormat::JsonLines, FileFormat::Parquet];

/// The index the run builds on the chunk table. Each choice names the chunk
/// column it fits; the embedded LanceDB target supports all of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IndexChoice {
    None,
    VectorIvfFlat,
    FullText,
    SourceIdBTree,
}

impl IndexChoice {
    pub const ALL: [Self; 4] = [
        Self::None,
        Self::VectorIvfFlat,
        Self::FullText,
        Self::SourceIdBTree,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Self::None => "lance.ingestion.index_none",
            Self::VectorIvfFlat => "lance.ingestion.index_vector",
            Self::FullText => "lance.ingestion.index_full_text",
            Self::SourceIdBTree => "lance.ingestion.index_source_id",
        }
    }

    pub fn column(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::VectorIvfFlat => Some("vector"),
            Self::FullText => Some("text"),
            Self::SourceIdBTree => Some("source_id"),
        }
    }
}

/// Every free-text field of the draft, edited through one input each.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum DraftField {
    Name,
    Query,
    FilePath,
    ParquetUri,
    ParquetBatchSize,
    DocsRoot,
    MaxRecords,
    IdColumn,
    TextColumns,
    MetadataColumns,
    TimestampColumn,
    RedactColumns,
    ChunkSize,
    ChunkOverlap,
    CharsPerToken,
    Model,
    Dimensions,
    BatchSize,
    MaxInputTokens,
    PricePerMillion,
    BudgetCost,
    BudgetTokens,
    TargetPath,
    TargetTable,
    CheckpointPath,
    BatchFlushRows,
    JoinFields,
    IndexPartitions,
    SuitePath,
    JoinSearchText,
}

impl DraftField {
    /// Column fields a source-column picker can fill: `Some(true)` for a
    /// comma-separated list, `Some(false)` for a single column.
    pub fn column_picker(self) -> Option<bool> {
        match self {
            Self::TextColumns | Self::MetadataColumns | Self::RedactColumns => Some(true),
            Self::IdColumn | Self::TimestampColumn => Some(false),
            _ => None,
        }
    }

    /// Fields that name the source itself (not how its columns map): a
    /// change makes the previewed column list stale.
    pub fn identifies_source(self) -> bool {
        matches!(
            self,
            Self::Query | Self::FilePath | Self::ParquetUri | Self::DocsRoot
        )
    }

    pub const ALL: [Self; 30] = [
        Self::Name,
        Self::Query,
        Self::FilePath,
        Self::ParquetUri,
        Self::ParquetBatchSize,
        Self::DocsRoot,
        Self::MaxRecords,
        Self::IdColumn,
        Self::TextColumns,
        Self::MetadataColumns,
        Self::TimestampColumn,
        Self::RedactColumns,
        Self::ChunkSize,
        Self::ChunkOverlap,
        Self::CharsPerToken,
        Self::Model,
        Self::Dimensions,
        Self::BatchSize,
        Self::MaxInputTokens,
        Self::PricePerMillion,
        Self::BudgetCost,
        Self::BudgetTokens,
        Self::TargetPath,
        Self::TargetTable,
        Self::CheckpointPath,
        Self::BatchFlushRows,
        Self::JoinFields,
        Self::IndexPartitions,
        Self::SuitePath,
        Self::JoinSearchText,
    ];
}

/// Explicit, per-run permissions. All default to off.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Approvals {
    pub paid_calls: bool,
    pub network: bool,
    pub target_write: bool,
    pub production_write: bool,
    pub cross_connection: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct IngestionDraft {
    pub source: SourceKind,
    /// Saved connection id (a UUID string) for relational sources.
    pub connection_id: Option<String>,
    pub file_format: FileFormat,
    pub strategy: StrategyKind,
    pub chars_per_token: bool,
    pub provider: ProviderKind,
    /// Optional saved embedding provider profile ID selected in the Embedding step.
    pub selected_embedding_profile_id: Option<String>,
    pub isolation: TargetIsolation,
    pub delete_policy: DeletePolicy,
    pub approved_secret_columns: BTreeSet<String>,
    pub approvals: Approvals,
    /// Resume from the checkpoint file if present without duplicating rows.
    pub resume_checkpoint: bool,
    /// Incremental sync mode: skip already-committed unchanged source records.
    pub incremental: bool,
    pub index: IndexChoice,
    /// Judged record IDs in the suite name chunks (`chunk_id`) rather than
    /// source records (`source_id`).
    pub judge_chunks: bool,
    values: BTreeMap<DraftField, String>,
}

impl IngestionDraft {
    /// Starts from honest blanks: no chunk size is assumed. The offline
    /// fixture provider is preselected so nothing leaves the machine.
    pub fn new(target_path: Option<&Path>) -> Self {
        let mut values = BTreeMap::new();
        for (field, value) in [
            (DraftField::Name, "ingestion".to_owned()),
            (DraftField::MaxRecords, DEFAULT_MAX_RECORDS.to_string()),
            (
                DraftField::ParquetBatchSize,
                DEFAULT_PARQUET_BATCH_SIZE.to_string(),
            ),
            (DraftField::ChunkOverlap, "0".to_owned()),
            (DraftField::CharsPerToken, "4".to_owned()),
            (DraftField::Model, "fixture".to_owned()),
            (DraftField::Dimensions, "32".to_owned()),
            (DraftField::BatchSize, "32".to_owned()),
            (DraftField::PricePerMillion, "0".to_owned()),
            (DraftField::TargetTable, "chunks".to_owned()),
            (DraftField::IndexPartitions, "16".to_owned()),
        ] {
            values.insert(field, value);
        }
        if let Some(path) = target_path {
            values.insert(DraftField::TargetPath, path.display().to_string());
        }
        Self {
            source: SourceKind::Relational,
            connection_id: None,
            file_format: FileFormat::Csv,
            strategy: StrategyKind::FixedTokens,
            chars_per_token: false,
            provider: ProviderKind::Fixture,
            selected_embedding_profile_id: None,
            isolation: TargetIsolation::TestDataset,
            delete_policy: DeletePolicy::Retain,
            approved_secret_columns: BTreeSet::new(),
            approvals: Approvals::default(),
            resume_checkpoint: false,
            incremental: false,
            index: IndexChoice::None,
            judge_chunks: false,
            values,
        }
    }

    /// Populate the embedding step from a saved [`EmbeddingProfile`] (API keys
    /// stay in the OS keyring and are never copied into the draft).
    pub fn apply_embedding_profile(&mut self, profile: &EmbeddingProfile) {
        self.selected_embedding_profile_id = Some(profile.id.clone());
        self.provider = profile.provider.ingestion_provider_kind();
        if !profile.model.trim().is_empty() {
            self.set(DraftField::Model, profile.model.trim());
        }
        if let Some(dimensions) = profile.dimensions {
            self.set(DraftField::Dimensions, &dimensions.to_string());
        }
    }

    pub fn clear_embedding_profile(&mut self) {
        self.selected_embedding_profile_id = None;
    }

    /// Whether the current Parquet source points at a remote `s3://` URI.
    #[allow(dead_code)]
    pub fn is_remote_parquet(&self) -> bool {
        self.source == SourceKind::Parquet
            && self
                .get(DraftField::ParquetUri)
                .trim()
                .to_ascii_lowercase()
                .starts_with("s3://")
    }

    pub fn get(&self, field: DraftField) -> &str {
        self.values.get(&field).map_or("", String::as_str)
    }

    /// Returns whether the value changed.
    pub fn set(&mut self, field: DraftField, value: &str) -> bool {
        if self.get(field) == value {
            return false;
        }
        self.values.insert(field, value.to_owned());
        true
    }

    fn required(&self, field: DraftField) -> Result<String, DraftError> {
        let value = self.get(field).trim();
        if value.is_empty() {
            Err(DraftError::Required(field))
        } else {
            Ok(value.to_owned())
        }
    }

    fn number(&self, field: DraftField) -> Result<usize, DraftError> {
        self.required(field)?
            .parse()
            .map_err(|_| DraftError::NotANumber(field))
    }

    fn optional_number<T: std::str::FromStr>(
        &self,
        field: DraftField,
    ) -> Result<Option<T>, DraftError> {
        let value = self.get(field).trim();
        if value.is_empty() {
            return Ok(None);
        }
        value
            .parse()
            .map(Some)
            .map_err(|_| DraftError::NotANumber(field))
    }

    pub fn list(&self, field: DraftField) -> Vec<String> {
        self.get(field)
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(ToOwned::to_owned)
            .collect()
    }

    pub fn tokenizer(&self) -> Result<TokenizerConfig, DraftError> {
        if !self.chars_per_token {
            return Ok(TokenizerConfig::Whitespace);
        }
        let ratio: f32 = self
            .required(DraftField::CharsPerToken)?
            .parse()
            .map_err(|_| DraftError::NotANumber(DraftField::CharsPerToken))?;
        Ok(TokenizerConfig::CharsPerToken {
            chars_per_token: ratio,
        })
    }

    pub fn chunk_size(&self) -> Result<(usize, usize), DraftError> {
        Ok((
            self.number(DraftField::ChunkSize)?,
            self.number(DraftField::ChunkOverlap)?,
        ))
    }

    pub fn embedding(&self) -> Result<EmbeddingConfig, DraftError> {
        Ok(EmbeddingConfig {
            provider: self.provider,
            model: self.required(DraftField::Model)?,
            revision: "unspecified".to_owned(),
            dimensions: self.number(DraftField::Dimensions)?,
            batch_size: self.number(DraftField::BatchSize)?,
            concurrency: 1,
            max_input_tokens: self.optional_number(DraftField::MaxInputTokens)?,
            retry: RetryConfig::default(),
            cost: CostConfig {
                per_million_tokens: self
                    .optional_number(DraftField::PricePerMillion)?
                    .unwrap_or(0.0),
                currency: CostConfig::default().currency,
            },
            budget: BudgetConfig {
                max_estimated_cost: self.optional_number(DraftField::BudgetCost)?,
                max_tokens: self.optional_number(DraftField::BudgetTokens)?,
            },
        })
    }

    fn source_config(&self, max_records: usize) -> Result<SourceConfig, DraftError> {
        match self.source {
            SourceKind::Pdf => Err(DraftError::PdfUnavailable),
            SourceKind::Relational => Ok(SourceConfig::Relational {
                connection: ConnectionRef::Saved {
                    connection_id: self.connection_id.clone().ok_or(DraftError::NoConnection)?,
                },
                query: self.required(DraftField::Query)?,
                max_records,
            }),
            SourceKind::File => {
                let path = PathBuf::from(self.required(DraftField::FilePath)?);
                let (Some(root), Some(name)) = (path.parent(), path.file_name()) else {
                    return Err(DraftError::Required(DraftField::FilePath));
                };
                Ok(SourceConfig::File {
                    root: root.to_path_buf(),
                    path: PathBuf::from(name),
                    format: self.file_format,
                    max_records,
                })
            }
            SourceKind::Parquet => Ok(SourceConfig::Parquet {
                uri: self.required(DraftField::ParquetUri)?,
                batch_size: self.number(DraftField::ParquetBatchSize)?,
                max_records,
            }),
            SourceKind::Documents => Ok(SourceConfig::Documents {
                root: PathBuf::from(self.required(DraftField::DocsRoot)?),
                extensions: vec!["md".into(), "markdown".into(), "txt".into(), "pdf".into()],
                max_records,
            }),
        }
    }

    fn batch_flush_rows(&self) -> Result<Option<usize>, DraftError> {
        match self.optional_number::<usize>(DraftField::BatchFlushRows)? {
            Some(0) => Err(DraftError::NotANumber(DraftField::BatchFlushRows)),
            other => Ok(other),
        }
    }

    /// The draft as a validated pipeline configuration. Paths come from
    /// file pickers and are absolute, so no base directory is implied.
    pub fn to_config(&self) -> Result<PipelineConfig, DraftError> {
        let max_records = self.number(DraftField::MaxRecords)?;
        let (size, overlap) = self.chunk_size()?;
        self.batch_flush_rows()?;
        let config = PipelineConfig {
            schema_version: PIPELINE_CONFIG_SCHEMA_VERSION,
            name: self.required(DraftField::Name)?,
            source: self.source_config(max_records)?,
            mapping: FieldMapping {
                id_column: self.get(DraftField::IdColumn).trim().to_owned(),
                text_columns: self.list(DraftField::TextColumns),
                metadata_columns: self.list(DraftField::MetadataColumns),
                timestamp_column: Some(self.get(DraftField::TimestampColumn).trim().to_owned())
                    .filter(|column| !column.is_empty()),
                approved_secret_columns: self.approved_secret_columns.iter().cloned().collect(),
                redact_columns: self.list(DraftField::RedactColumns),
            },
            chunking: self.strategy.config(size, overlap),
            tokenizer: self.tokenizer()?,
            embedding: self.embedding()?,
            target: TargetConfig {
                path: PathBuf::from(self.required(DraftField::TargetPath)?),
                table: self.required(DraftField::TargetTable)?,
                isolation: self.isolation,
            },
            delete_policy: self.delete_policy,
            indexes: self.index_steps()?,
            commit_every_records: DEFAULT_COMMIT_EVERY_RECORDS,
            state_dir: None,
        };
        config
            .validate()
            .map_err(|error| DraftError::Invalid(error.to_string()))?;
        Ok(config)
    }

    fn index_steps(&self) -> Result<Vec<IndexStep>, DraftError> {
        let spec = match self.index {
            IndexChoice::None => return Ok(Vec::new()),
            IndexChoice::VectorIvfFlat => IndexBuildSpec::IvfFlat {
                num_partitions: u32::try_from(self.number(DraftField::IndexPartitions)?)
                    .map_err(|_| DraftError::NotANumber(DraftField::IndexPartitions))?,
                metric: DistanceMetric::L2,
            },
            IndexChoice::FullText => IndexBuildSpec::FullText,
            IndexChoice::SourceIdBTree => IndexBuildSpec::BTree,
        };
        Ok(vec![IndexStep {
            column: self.index.column().unwrap_or_default().to_owned(),
            name: None,
            spec,
        }])
    }

    /// Checks only the fields on one form step, cheaply and without the
    /// whole-config validation, so the step strip can follow edits.
    /// `None` for the optional steps, which hold no required field.
    pub fn check_step_fields(&self, step: super::steps::LabStep) -> Option<Result<(), DraftError>> {
        use super::steps::LabStep;
        let check = || -> Result<(), DraftError> {
            match step {
                LabStep::Source => {
                    let max_records = self.number(DraftField::MaxRecords)?;
                    self.source_config(max_records).map(|_| ())
                }
                LabStep::Chunking => {
                    self.chunk_size()?;
                    self.tokenizer().map(|_| ())
                }
                LabStep::Embedding => self.embedding().map(|_| ()),
                LabStep::Destination => {
                    self.required(DraftField::Name)?;
                    self.required(DraftField::TargetPath)?;
                    self.required(DraftField::TargetTable)?;
                    self.batch_flush_rows()?;
                    self.index_steps().map(|_| ())
                }
                LabStep::History | LabStep::Export | LabStep::Bridge => Ok(()),
            }
        };
        matches!(
            step,
            LabStep::Source | LabStep::Chunking | LabStep::Embedding | LabStep::Destination
        )
        .then(check)
    }

    /// The regression suite file the evaluate stage runs, if any.
    pub fn suite_path(&self) -> Option<PathBuf> {
        Some(self.get(DraftField::SuitePath).trim())
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
    }

    /// The same configuration bounded to a preview-sized read. Reading the
    /// source never chunks, so a chunk size that is still blank does not
    /// block the preview; the run itself still requires one.
    pub fn preview_config(&self) -> Result<PipelineConfig, DraftError> {
        let mut config = if self.get(DraftField::ChunkSize).trim().is_empty() {
            let mut draft = self.clone();
            draft.set(DraftField::ChunkSize, PREVIEW_ONLY_CHUNK_SIZE);
            draft.to_config()?
        } else {
            self.to_config()?
        };
        let limit = config.source.max_records().min(PREVIEW_RECORDS);
        match &mut config.source {
            SourceConfig::Relational { max_records, .. }
            | SourceConfig::File { max_records, .. }
            | SourceConfig::Documents { max_records, .. }
            | SourceConfig::Parquet { max_records, .. } => *max_records = limit,
        }
        Ok(config)
    }

    /// Every strategy at the draft's size and overlap, for the side-by-side
    /// comparison. Sizes are read in each strategy's own unit.
    pub fn comparison_strategies(&self) -> Result<Vec<(StrategyKind, ChunkingConfig)>, DraftError> {
        let (size, overlap) = self.chunk_size()?;
        Ok(StrategyKind::ALL
            .iter()
            .map(|kind| (*kind, kind.config(size, overlap)))
            .collect())
    }

    pub fn run_options(&self, write: bool) -> sqlly_services::ingestion::RunOptions {
        let checkpoint_path = Some(self.get(DraftField::CheckpointPath).trim())
            .filter(|path| !path.is_empty())
            .map(PathBuf::from);
        let batch_flush_rows = self.batch_flush_rows().ok().flatten();
        sqlly_services::ingestion::RunOptions {
            allow_target_write: write && self.approvals.target_write,
            allow_production_write: write && self.approvals.production_write,
            approve_paid_calls: self.approvals.paid_calls,
            approve_network: self.approvals.network,
            checkpoint_path,
            resume: self.resume_checkpoint,
            incremental: self.incremental,
            batch_flush_rows,
        }
    }
}

/// A source identity as people read it: a saved connection
/// (`saved:<id>`) shows its connection name; anything else, or a
/// connection that is no longer saved, is shown as recorded.
pub(crate) fn source_display_name(identity: &str, profiles: &[ConnectionProfile]) -> String {
    identity
        .strip_prefix("saved:")
        .and_then(|id| {
            profiles
                .iter()
                .find(|profile| profile.id.0.to_string().eq_ignore_ascii_case(id))
        })
        .map_or_else(|| identity.to_owned(), |profile| profile.name.clone())
}

/// A read time short enough for a caption: whole seconds, UTC.
pub(crate) fn snapshot_time_text(time: &chrono::DateTime<chrono::Utc>) -> String {
    time.format("%Y-%m-%d %H:%M:%S UTC").to_string()
}

/// Why the draft is not a valid configuration yet.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum DraftError {
    Required(DraftField),
    NotANumber(DraftField),
    NoConnection,
    PdfUnavailable,
    /// The backend's own validation message.
    Invalid(String),
}

impl DraftError {
    /// The form field this error is about, so it can be shown beside it.
    pub fn field(&self) -> Option<DraftField> {
        match self {
            Self::Required(field) | Self::NotANumber(field) => Some(*field),
            Self::NoConnection | Self::PdfUnavailable | Self::Invalid(_) => None,
        }
    }
}

/// The nine stages of the pipeline graph, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PipelineStage {
    Source,
    Parse,
    Normalize,
    Chunk,
    Embed,
    Validate,
    Write,
    Index,
    Evaluate,
}

impl PipelineStage {
    pub const ALL: [Self; 9] = [
        Self::Source,
        Self::Parse,
        Self::Normalize,
        Self::Chunk,
        Self::Embed,
        Self::Validate,
        Self::Write,
        Self::Index,
        Self::Evaluate,
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StageStatus {
    Waiting,
    Running,
    Previewed,
    /// Covered by a dry run; nothing written.
    Planned,
    Done,
    Skipped,
    NotConfigured,
    NotApplicable,
    Failed,
}

impl StageStatus {
    /// The statuses a configured stage moves through as the user previews,
    /// plans and runs. A stage chip reserves room for the widest of them, so
    /// "waiting" turning into "previewed" never pushes the chips after it.
    const PROGRESS: [StageStatus; 7] = [
        StageStatus::Waiting,
        StageStatus::Running,
        StageStatus::Previewed,
        StageStatus::Planned,
        StageStatus::Done,
        StageStatus::Skipped,
        StageStatus::Failed,
    ];
}

/// The status labels a stage chip showing `current` sizes itself for: every
/// progress status, plus `current` when it is a configuration state ("not
/// configured", "not applicable") that only changes when the form does.
pub(crate) fn reserved_stage_statuses(current: StageStatus) -> Vec<StageStatus> {
    let mut statuses = StageStatus::PROGRESS.to_vec();
    if !statuses.contains(&current) {
        statuses.push(current);
    }
    statuses
}

/// What the graph knows about the latest preview, plan and run.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct StageInputs<'a> {
    pub relational: bool,
    pub source_previewed: bool,
    pub chunks_previewed: bool,
    pub plan: Option<&'a IngestionRun>,
    pub run: Option<&'a IngestionRun>,
    pub running: bool,
    pub index_configured: bool,
    pub evaluation_configured: bool,
    /// The stage a start-up error (no run saved) belongs to.
    pub failed_at: Option<PipelineStage>,
}

pub(crate) fn stage_statuses(inputs: StageInputs<'_>) -> Vec<(PipelineStage, StageStatus)> {
    use StageStatus::*;
    let run = inputs.run;
    let wrote = run.is_some_and(|run| !run.destination_commits.is_empty());
    let noop = run.is_some_and(|run| run.status == RunStatus::NoOp);
    let run_failed =
        run.is_some_and(|run| matches!(run.status, RunStatus::Failed | RunStatus::Cancelled));
    let read = inputs.source_previewed || inputs.plan.is_some() || run.is_some();
    PipelineStage::ALL
        .iter()
        .map(|stage| {
            let status = if inputs.failed_at == Some(*stage) {
                Failed
            } else {
                match stage {
                    PipelineStage::Parse if inputs.relational => NotApplicable,
                    PipelineStage::Source | PipelineStage::Parse => {
                        if run.is_some() || inputs.plan.is_some() {
                            Done
                        } else if inputs.running {
                            Running
                        } else if read {
                            Previewed
                        } else {
                            Waiting
                        }
                    }
                    PipelineStage::Normalize | PipelineStage::Chunk => {
                        if run.is_some() {
                            Done
                        } else if inputs.plan.is_some() {
                            Planned
                        } else if inputs.chunks_previewed {
                            Previewed
                        } else {
                            Waiting
                        }
                    }
                    PipelineStage::Embed => match run {
                        Some(run) if run.counts.texts_embedded > 0 => Done,
                        Some(_) if noop => Skipped,
                        Some(_) if run_failed => Failed,
                        Some(_) => Skipped,
                        None if inputs.running => Running,
                        None if inputs.plan.is_some() => Planned,
                        None => Waiting,
                    },
                    PipelineStage::Validate => match run {
                        Some(run) if run.counts.chunks_written > 0 => Done,
                        Some(_) if noop => Skipped,
                        Some(_) if run_failed => Failed,
                        Some(_) => Skipped,
                        None if inputs.plan.is_some() => Planned,
                        None => Waiting,
                    },
                    PipelineStage::Write => match run.map(|run| run.status) {
                        Some(RunStatus::Completed | RunStatus::CompletedWithWarnings) => Done,
                        Some(RunStatus::NoOp) => Skipped,
                        Some(RunStatus::Failed | RunStatus::Cancelled) => Failed,
                        Some(RunStatus::Running) => Running,
                        Some(RunStatus::Planned) | None if inputs.plan.is_some() => Planned,
                        _ if inputs.running => Running,
                        _ => Waiting,
                    },
                    PipelineStage::Index => match run {
                        Some(run) if run.indexes.iter().any(|i| i.status == "failed") => Failed,
                        Some(run) if !run.indexes.is_empty() => Done,
                        _ if !inputs.index_configured => NotConfigured,
                        Some(_) if run_failed => Failed,
                        // The index already existed and no data changed.
                        Some(_) => Skipped,
                        None if inputs.plan.is_some() => Planned,
                        None => Waiting,
                    },
                    PipelineStage::Evaluate => match run.and_then(|run| run.evaluation.as_ref()) {
                        Some(outcome) if outcome.passed => Done,
                        Some(_) => Failed,
                        None if !inputs.evaluation_configured => NotConfigured,
                        None if run_failed => Failed,
                        None if inputs.plan.is_some() => Planned,
                        None => Waiting,
                    },
                }
            };
            // A failed write still read and chunked the source.
            let status = if wrote && *stage == PipelineStage::Validate && status == Failed {
                Done
            } else {
                status
            };
            (*stage, status)
        })
        .collect()
}

/// A failure shown in the lab: a catalog message and the backend detail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LabError {
    pub key: &'static str,
    pub detail: String,
    pub stage: Option<PipelineStage>,
}

impl LabError {
    pub fn new(key: &'static str, detail: impl Into<String>) -> Self {
        Self {
            key,
            detail: detail.into(),
            stage: None,
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.key == CANCELLED_KEY
    }
}

pub(crate) const CANCELLED_KEY: &str = "lance.ingestion.error_cancelled";

/// Maps each backend error to its own catalog entry and the graph stage it
/// belongs to; the backend message travels as the `{detail}` placeholder.
pub(crate) fn lab_error(error: &IngestionError) -> LabError {
    let (key, stage, detail) = match error {
        IngestionError::InvalidConfig(detail) => {
            ("lance.ingestion.error_invalid_config", None, detail.clone())
        }
        IngestionError::Unavailable(detail) => (
            "lance.ingestion.error_unavailable",
            Some(PipelineStage::Parse),
            detail.clone(),
        ),
        IngestionError::SecretColumnNotApproved(column) => (
            "lance.ingestion.error_secret_column",
            Some(PipelineStage::Source),
            column.clone(),
        ),
        IngestionError::ApprovalRequired(detail) => (
            "lance.ingestion.error_approval_required",
            Some(PipelineStage::Embed),
            detail.clone(),
        ),
        IngestionError::BudgetExceeded(detail) => (
            "lance.ingestion.error_budget_exceeded",
            Some(PipelineStage::Embed),
            detail.clone(),
        ),
        IngestionError::Source(detail) => (
            "lance.ingestion.error_source",
            Some(PipelineStage::Source),
            detail.clone(),
        ),
        IngestionError::Provider(detail) => (
            "lance.ingestion.error_provider",
            Some(PipelineStage::Embed),
            detail.clone(),
        ),
        IngestionError::Validation(detail) => (
            "lance.ingestion.error_validation",
            Some(PipelineStage::Validate),
            detail.clone(),
        ),
        IngestionError::Destination(detail) => (
            "lance.ingestion.error_destination",
            Some(PipelineStage::Write),
            detail.clone(),
        ),
        IngestionError::Checkpoint(detail) => (
            "lance.ingestion.error_checkpoint",
            Some(PipelineStage::Write),
            detail.clone(),
        ),
        IngestionError::Cancelled => (CANCELLED_KEY, None, String::new()),
        IngestionError::Lance(error) => (
            "lance.ingestion.error_lance",
            Some(PipelineStage::Write),
            error.to_string(),
        ),
    };
    LabError { key, detail, stage }
}

/// The budget gate as the cost panel shows it before any provider call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BudgetState {
    Free,
    WithinBudget,
    NeedsApproval,
    OverBudget(String),
}

pub(crate) fn budget_state(
    config: &EmbeddingConfig,
    estimate: &CostEstimate,
    approve_paid_calls: bool,
) -> BudgetState {
    match check_budget(config, estimate, approve_paid_calls) {
        Err(IngestionError::ApprovalRequired(_)) => BudgetState::NeedsApproval,
        Err(error) => BudgetState::OverBudget(error.to_string()),
        Ok(()) if estimate.estimated_cost == 0.0 => BudgetState::Free,
        Ok(()) => BudgetState::WithinBudget,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResumeState {
    Resumable,
    /// The pipeline (config hash) changed since this run; resuming would be
    /// a different run.
    ConfigChanged,
    NotResumable,
}

pub(crate) fn resume_state(run: &IngestionRun, current_config_hash: Option<&str>) -> ResumeState {
    if !run.status.is_resumable() {
        return ResumeState::NotResumable;
    }
    if current_config_hash == Some(run.config_hash.as_str()) {
        ResumeState::Resumable
    } else {
        ResumeState::ConfigChanged
    }
}

/// The field's new text after picking `column` from the source-column
/// picker: a list field adds the column (or removes it when already
/// listed), a single-column field takes it.
pub(crate) fn pick_column(current: &str, column: &str, list: bool) -> String {
    if !list {
        return column.to_owned();
    }
    let mut items: Vec<&str> = current
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .collect();
    if let Some(at) = items.iter().position(|item| *item == column) {
        items.remove(at);
    } else {
        items.push(column);
    }
    items.join(", ")
}

/// Column fields whose listed column a source error names, with that
/// column: the form marks those fields so the error points at what to fix
/// ("query result is missing mapped columns: body_missing" marks Text
/// columns). Only whole identifier tokens match.
pub(crate) fn fields_named_by_error(
    draft: &IngestionDraft,
    detail: &str,
) -> Vec<(DraftField, String)> {
    let tokens: BTreeSet<&str> = detail
        .split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.'))
        .map(|token| token.trim_end_matches('.'))
        .filter(|token| !token.is_empty())
        .collect();
    DraftField::ALL
        .into_iter()
        .filter(|field| field.column_picker().is_some())
        .flat_map(|field| {
            draft
                .list(field)
                .into_iter()
                .filter(|column| tokens.contains(column.as_str()))
                .map(move |column| (field, column))
        })
        .collect()
}

/// What a plan or a run did, reduced to what the verdict says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RunFacts {
    pub status: RunStatus,
    pub table: String,
    pub new_records: u64,
    pub changed_records: u64,
    pub unchanged: u64,
    pub chunks_written: u64,
    pub version: Option<u64>,
}

impl From<&IngestionRun> for RunFacts {
    fn from(run: &IngestionRun) -> Self {
        Self {
            status: run.status,
            table: run.target.table.clone(),
            new_records: run.counts.new_records,
            changed_records: run.counts.changed_records,
            unchanged: run.counts.unchanged,
            chunks_written: run.counts.chunks_written,
            version: run.destination_version,
        }
    }
}

/// The lab's opening sentence: the furthest step reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum IngestVerdict {
    NotPreviewed,
    Previewed {
        records: usize,
        rejected: u64,
        mapped: usize,
    },
    Planned(RunFacts),
    Written(RunFacts),
    NoChange(RunFacts),
    Failed(RunFacts),
}

/// `preview` is (records, rejected, mapped columns) of the source preview.
pub(crate) fn ingest_verdict(
    preview: Option<(usize, u64, usize)>,
    plan: Option<RunFacts>,
    run: Option<RunFacts>,
) -> IngestVerdict {
    if let Some(run) = run.filter(|run| run.status != RunStatus::Planned) {
        return match run.status {
            RunStatus::NoOp => IngestVerdict::NoChange(run),
            RunStatus::Failed | RunStatus::Cancelled | RunStatus::Running => {
                IngestVerdict::Failed(run)
            }
            _ => IngestVerdict::Written(run),
        };
    }
    if let Some(plan) = plan {
        return IngestVerdict::Planned(plan);
    }
    match preview {
        Some((records, rejected, mapped)) => IngestVerdict::Previewed {
            records,
            rejected,
            mapped,
        },
        None => IngestVerdict::NotPreviewed,
    }
}

#[cfg(test)]
#[path = "model_tests.rs"]
mod tests;
