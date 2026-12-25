//! Versioned pipeline configuration (WOW-08). The file is data, never
//! instructions: it names sources, mappings, chunking, the embedding model and
//! the Lance target, and it never carries secrets. A relational source names a
//! saved SQLLY connection by id (the host resolves credentials from the OS
//! vault) or a local SQLite file; there is no password field to fill.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sqlly_lance::IndexBuildSpec;

use super::IngestionError;
use super::lineage::sha256_hex;

pub const PIPELINE_CONFIG_SCHEMA_VERSION: u32 = 1;
pub const DEFAULT_MAX_RECORDS: usize = 100_000;
pub const MAX_RECORDS_LIMIT: usize = 1_000_000;
pub const DEFAULT_COMMIT_EVERY_RECORDS: usize = 64;
pub const DEFAULT_PARQUET_BATCH_SIZE: usize = 1_024;
pub const MAX_PARQUET_BATCH_SIZE: usize = 65_536;
pub const MAX_EMBEDDING_BATCH: usize = 512;
pub const MAX_EMBEDDING_CONCURRENCY: usize = 16;
pub const MAX_CHUNK_TOKENS: usize = 65_536;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PipelineConfig {
    pub schema_version: u32,
    pub name: String,
    pub source: SourceConfig,
    #[serde(default)]
    pub mapping: FieldMapping,
    pub chunking: ChunkingConfig,
    pub tokenizer: TokenizerConfig,
    pub embedding: EmbeddingConfig,
    pub target: TargetConfig,
    #[serde(default)]
    pub delete_policy: DeletePolicy,
    #[serde(default)]
    pub indexes: Vec<IndexStep>,
    /// Records per destination commit; also the checkpoint granularity.
    #[serde(default = "default_commit_every")]
    pub commit_every_records: usize,
    /// Where run checkpoints live. Defaults to `<target.path>/_sqlly_ingestion`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_dir: Option<PathBuf>,
}

fn default_commit_every() -> usize {
    DEFAULT_COMMIT_EVERY_RECORDS
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SourceConfig {
    /// Rows from any SQLLY relational connection through the streaming query
    /// path. The query always runs read-only (parser gate plus the database's
    /// own read-only mode where the engine has one).
    Relational {
        connection: ConnectionRef,
        query: String,
        #[serde(default = "default_max_records")]
        max_records: usize,
    },
    /// A CSV, JSON Lines or Parquet file under `root`.
    File {
        root: PathBuf,
        path: PathBuf,
        format: FileFormat,
        #[serde(default = "default_max_records")]
        max_records: usize,
    },
    /// Local text documents under `root`, one record per file, id = relative
    /// path. PDF extraction is not available in this build.
    Documents {
        root: PathBuf,
        #[serde(default = "default_document_extensions")]
        extensions: Vec<String>,
        #[serde(default = "default_max_records")]
        max_records: usize,
    },
    /// Local `.parquet` file/directory or `s3://bucket/prefix` Parquet dataset
    /// streamed in bounded `RecordBatch` chunks.
    Parquet {
        /// Local path (relative to the config's base directory or absolute) or
        /// an `s3://bucket/prefix` URI.
        uri: String,
        #[serde(default = "default_parquet_batch_size")]
        batch_size: usize,
        #[serde(default = "default_max_records")]
        max_records: usize,
    },
}

fn default_max_records() -> usize {
    DEFAULT_MAX_RECORDS
}

fn default_parquet_batch_size() -> usize {
    DEFAULT_PARQUET_BATCH_SIZE
}

fn default_document_extensions() -> Vec<String> {
    vec!["md".to_owned(), "markdown".to_owned(), "txt".to_owned()]
}

impl SourceConfig {
    pub fn max_records(&self) -> usize {
        match self {
            Self::Relational { max_records, .. }
            | Self::File { max_records, .. }
            | Self::Documents { max_records, .. }
            | Self::Parquet { max_records, .. } => *max_records,
        }
    }

    pub fn kind_label(&self) -> &'static str {
        match self {
            Self::Relational { .. } => "relational",
            Self::File { .. } => "file",
            Self::Documents { .. } => "documents",
            Self::Parquet { .. } => "parquet",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ConnectionRef {
    /// A saved SQLLY connection id; the host resolves it, credentials stay in
    /// the OS credential store.
    Saved { connection_id: String },
    /// A local SQLite database file (the offline Dataset D rehearsal path).
    SqliteFile { path: PathBuf },
}

impl ConnectionRef {
    /// Stable identity used for lineage and cross-connection checks.
    pub fn identity(&self, base_dir: &Path) -> String {
        match self {
            Self::Saved { connection_id } => format!("saved:{connection_id}"),
            Self::SqliteFile { path } => {
                format!("sqlite:{}", resolve(base_dir, path).display())
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileFormat {
    Csv,
    JsonLines,
    Parquet,
}

/// How source columns become chunk text, lineage and metadata. Documents
/// sources ignore the column fields.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FieldMapping {
    #[serde(default)]
    pub id_column: String,
    #[serde(default)]
    pub text_columns: Vec<String>,
    /// Approved fields copied into the chunk's metadata JSON.
    #[serde(default)]
    pub metadata_columns: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp_column: Option<String>,
    /// Columns that look secret (password, token, key, ssn, ...) are refused
    /// unless listed here by exact name.
    #[serde(default)]
    pub approved_secret_columns: Vec<String>,
    /// Columns never sent to the embedding provider nor stored; their values
    /// are replaced by `[REDACTED]` wherever they would appear.
    #[serde(default)]
    pub redact_columns: Vec<String>,
}

/// No default size: the right chunk size depends on the model, the corpus
/// and the questions, so the configuration must say what it wants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "strategy", rename_all = "snake_case", deny_unknown_fields)]
pub enum ChunkingConfig {
    FixedChars {
        max_chars: usize,
        overlap_chars: usize,
    },
    FixedTokens {
        max_tokens: usize,
        overlap_tokens: usize,
    },
    /// Splits at Markdown headings first, then by estimated tokens inside each
    /// section; a chunk never spans two sections.
    HeadingAware {
        max_tokens: usize,
        overlap_tokens: usize,
    },
}

/// Token counts are estimates from this configured rule, never the
/// provider's own tokenizer unless the provider reports it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum TokenizerConfig {
    /// One token per whitespace-separated word.
    Whitespace,
    /// `ceil(chars / chars_per_token)`.
    CharsPerToken { chars_per_token: f32 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    /// Deterministic offline token-hash vectors. Artificial, not semantic.
    Fixture,
    /// A local Ollama runtime (`SQLLY_OLLAMA_*` configuration).
    Ollama,
    /// The local MLX sidecar (`SQLLY_MLX_*` configuration).
    Mlx,
    /// An OpenAI-compatible `/v1/embeddings` HTTP endpoint
    /// (`SQLLY_OPENAI_EMBED_BASE_URL` / `OPENAI_BASE_URL` and
    /// `SQLLY_OPENAI_EMBED_API_KEY` / `OPENAI_API_KEY`).
    OpenAi,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmbeddingConfig {
    pub provider: ProviderKind,
    pub model: String,
    #[serde(default = "default_revision")]
    pub revision: String,
    pub dimensions: usize,
    pub batch_size: usize,
    #[serde(default = "default_concurrency")]
    pub concurrency: usize,
    /// Model input limit in (estimated) tokens; longer chunks are reported as
    /// truncation warnings before any call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_input_tokens: Option<usize>,
    #[serde(default)]
    pub retry: RetryConfig,
    #[serde(default)]
    pub cost: CostConfig,
    #[serde(default)]
    pub budget: BudgetConfig,
}

fn default_revision() -> String {
    "unspecified".to_owned()
}

fn default_concurrency() -> usize {
    1
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetryConfig {
    pub max_attempts: u32,
    pub initial_backoff_ms: u64,
    pub max_backoff_ms: u64,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            initial_backoff_ms: 200,
            max_backoff_ms: 5_000,
        }
    }
}

/// Price comes from the user's configuration; SQLLY knows no provider's
/// price list. Zero means the user declared the calls free (local models).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CostConfig {
    pub per_million_tokens: f64,
    pub currency: String,
}

impl Default for CostConfig {
    fn default() -> Self {
        Self {
            per_million_tokens: 0.0,
            currency: "USD".to_owned(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_estimated_cost: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TargetConfig {
    /// Embedded LanceDB directory.
    pub path: PathBuf,
    pub table: String,
    #[serde(default)]
    pub isolation: TargetIsolation,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetIsolation {
    /// Writes `<table>__test`, leaving the production table untouched.
    #[default]
    TestDataset,
    Production,
}

pub const TEST_TABLE_SUFFIX: &str = "__test";

impl TargetConfig {
    pub fn resolved_table(&self) -> String {
        match self.isolation {
            TargetIsolation::TestDataset => format!("{}{TEST_TABLE_SUFFIX}", self.table),
            TargetIsolation::Production => self.table.clone(),
        }
    }
}

/// What happens to destination chunks whose source record disappeared.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeletePolicy {
    /// Keep them and report them as orphaned.
    #[default]
    Retain,
    /// Delete them. Refused when the snapshot was cut off by `max_records`.
    Propagate,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexStep {
    pub column: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub spec: IndexBuildSpec,
}

pub(crate) fn resolve(base_dir: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base_dir.join(path)
    }
}

impl PipelineConfig {
    pub fn from_json(text: &str) -> Result<Self, IngestionError> {
        let config: Self = serde_json::from_str(text)
            .map_err(|error| IngestionError::InvalidConfig(error.to_string()))?;
        config.validate()?;
        Ok(config)
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("pipeline config serializes")
    }

    /// Hash of everything that changes what the pipeline writes. Name and
    /// state directory are bookkeeping and are excluded.
    pub fn config_hash(&self) -> String {
        let mut semantic = self.clone();
        semantic.name.clear();
        semantic.state_dir = None;
        sha256_hex(
            serde_json::to_string(&semantic)
                .expect("config serializes")
                .as_bytes(),
        )
    }

    /// Hash of the settings that decide chunk text, so a change re-chunks
    /// every record.
    pub fn chunking_config_hash(&self) -> String {
        let value = serde_json::json!({
            "chunking": self.chunking,
            "tokenizer": self.tokenizer,
            "text_columns": self.mapping.text_columns,
            "metadata_columns": self.mapping.metadata_columns,
            "redact_columns": self.mapping.redact_columns,
        });
        sha256_hex(value.to_string().as_bytes())
    }

    pub fn state_dir(&self, base_dir: &Path) -> PathBuf {
        match &self.state_dir {
            Some(dir) => resolve(base_dir, dir),
            None => resolve(base_dir, &self.target.path).join("_sqlly_ingestion"),
        }
    }

    pub fn validate(&self) -> Result<(), IngestionError> {
        let invalid = |message: &str| Err(IngestionError::InvalidConfig(message.to_owned()));
        if self.schema_version != PIPELINE_CONFIG_SCHEMA_VERSION {
            return Err(IngestionError::InvalidConfig(format!(
                "unsupported pipeline schema_version {}; this build reads {PIPELINE_CONFIG_SCHEMA_VERSION}",
                self.schema_version
            )));
        }
        let max_records = self.source.max_records();
        if max_records == 0 || max_records > MAX_RECORDS_LIMIT {
            return invalid("max_records must be in 1..=1000000");
        }
        match &self.source {
            SourceConfig::Relational { query, .. } if query.trim().is_empty() => {
                return invalid("relational sources need a query");
            }
            SourceConfig::Documents { extensions, .. }
                if extensions.iter().any(|e| e.eq_ignore_ascii_case("pdf")) =>
            {
                return Err(IngestionError::Unavailable(
                    "PDF extraction is not available: this build ships no PDF parser".into(),
                ));
            }
            SourceConfig::Parquet {
                uri, batch_size, ..
            } => {
                if uri.trim().is_empty() {
                    return invalid("parquet source uri must not be empty");
                }
                if *batch_size == 0 || *batch_size > MAX_PARQUET_BATCH_SIZE {
                    return invalid("parquet source batch_size must be in 1..=65536");
                }
                if super::source::S3ParquetUri::is_s3_uri(uri) {
                    super::source::S3ParquetUri::parse(uri)?;
                }
            }
            _ => {}
        }
        if !matches!(self.source, SourceConfig::Documents { .. }) {
            if self.mapping.id_column.trim().is_empty() {
                return invalid("mapping.id_column is required for relational and file sources");
            }
            if self.mapping.text_columns.is_empty() {
                return invalid("mapping.text_columns must name at least one column");
            }
        }
        match self.chunking {
            ChunkingConfig::FixedChars {
                max_chars,
                overlap_chars,
            } if max_chars == 0
                || overlap_chars >= max_chars
                || max_chars > MAX_CHUNK_TOKENS * 8 =>
            {
                return invalid("fixed_chars needs 0 <= overlap_chars < max_chars");
            }
            ChunkingConfig::FixedTokens {
                max_tokens,
                overlap_tokens,
            }
            | ChunkingConfig::HeadingAware {
                max_tokens,
                overlap_tokens,
            } if max_tokens == 0
                || overlap_tokens >= max_tokens
                || max_tokens > MAX_CHUNK_TOKENS =>
            {
                return invalid("token chunking needs overlap_tokens < max_tokens <= 65536");
            }
            _ => {}
        }
        if let TokenizerConfig::CharsPerToken { chars_per_token } = self.tokenizer
            && !(chars_per_token.is_finite() && (0.5..=64.0).contains(&chars_per_token))
        {
            return invalid("chars_per_token must be in 0.5..=64");
        }
        let embedding = &self.embedding;
        if embedding.model.trim().is_empty() {
            return invalid("embedding.model is required");
        }
        if embedding.dimensions == 0 || embedding.dimensions > 65_536 {
            return invalid("embedding.dimensions must be in 1..=65536");
        }
        if embedding.batch_size == 0 || embedding.batch_size > MAX_EMBEDDING_BATCH {
            return invalid("embedding.batch_size must be in 1..=512");
        }
        if embedding.concurrency == 0 || embedding.concurrency > MAX_EMBEDDING_CONCURRENCY {
            return invalid("embedding.concurrency must be in 1..=16");
        }
        if embedding.retry.max_attempts == 0 || embedding.retry.max_attempts > 10 {
            return invalid("embedding.retry.max_attempts must be in 1..=10");
        }
        if !(embedding.cost.per_million_tokens.is_finite()
            && embedding.cost.per_million_tokens >= 0.0)
        {
            return invalid("embedding.cost.per_million_tokens must be a non-negative number");
        }
        if let Some(max_cost) = embedding.budget.max_estimated_cost
            && !(max_cost.is_finite() && max_cost >= 0.0)
        {
            return invalid(
                "embedding.budget.max_estimated_cost must be a non-negative finite number",
            );
        }
        if self.target.table.trim().is_empty()
            || !self
                .target
                .table
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return invalid("target.table must use letters, digits, '_' or '-'");
        }
        if self.commit_every_records == 0 || self.commit_every_records > 10_000 {
            return invalid("commit_every_records must be in 1..=10000");
        }
        Ok(())
    }
}
