//! Saved embedding provider profiles and OS-keyring API key storage.
//!
//! Profile metadata (id, name, provider kind, endpoint, model, optional
//! dimensions, optional Azure deployment/API version, and a `has_api_key` flag)
//! is persisted as JSON in `embedding-profiles.json` inside the SQLLY data
//! directory. API keys are **never** stored on [`EmbeddingProfile`] or written
//! to JSON: they live exclusively in the OS credential store via `sqlly-keyring`
//! (`SQLLY.embedding-auth` / `embedding-profile.<id>`).

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use serde::{Deserialize, Serialize};
use sqlly_ai::catalog::DynEmbeddingProvider;
use sqlly_ai::mlx::{MlxSidecarConfig, MlxSidecarEmbeddingProvider};
use sqlly_ai::ollama::{OllamaConfig, OllamaEmbeddingProvider};
use sqlly_ai::openai_embed::{
    DEFAULT_AZURE_OPENAI_API_VERSION, DEFAULT_OPENAI_EMBED_BASE_URL, DEFAULT_VLLM_EMBED_BASE_URL,
    DEFAULT_VOYAGE_EMBED_BASE_URL, OpenAiEmbedConfig, OpenAiEmbeddingProvider,
};
use thiserror::Error;
use uuid::Uuid;

use crate::ingestion::config::{
    BudgetConfig, CostConfig, EmbeddingConfig, ProviderKind, RetryConfig,
};

/// Keychain / Credential Manager / Secret Service namespace for embedding
/// provider API keys. Distinct from `SQLLY.sql-auth` so embedding credentials
/// never collide with SQL connection passwords.
pub const KEYRING_SERVICE: &str = "SQLLY.embedding-auth";

/// Default JSON file name under the SQLLY data directory.
pub const PROFILES_FILE_NAME: &str = "embedding-profiles.json";

/// Schema version for `embedding-profiles.json`.
pub const STORE_SCHEMA_VERSION: u32 = 1;

/// Build the OS keyring account key for a profile id.
pub fn secret_account_key(profile_id: &str) -> String {
    format!("embedding-profile.{profile_id}")
}

/// Default location of `embedding-profiles.json`: `<data_dir>/SQLLY/embedding-profiles.json`.
pub fn default_path() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("SQLLY")
        .join(PROFILES_FILE_NAME)
}

#[derive(Debug, Error)]
pub enum EmbeddingProfileError {
    #[error("I/O error accessing embedding profiles: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid embedding profiles JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("OS credential store error: {0}")]
    Keyring(String),
    #[error("embedding profile '{0}' not found")]
    NotFound(String),
    #[error("invalid embedding profile: {0}")]
    Validation(String),
    #[error("embedding endpoint '{0}' is not local; pass network approval to send text there")]
    ApprovalRequired(String),
    #[error("API key is required for {0} profile '{1}'")]
    MissingApiKey(String, String),
    #[error("failed to connect embedding provider: {0}")]
    Provider(String),
}

/// Alias for [`EmbeddingProviderKind`].
pub type EmbeddingProfileKind = EmbeddingProviderKind;

/// Supported embedding provider presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EmbeddingProviderKind {
    OpenAi,
    AzureOpenAi,
    Voyage,
    Ollama,
    Mlx,
    Vllm,
    OpenAiCompatible,
}

impl EmbeddingProviderKind {
    /// All supported provider kinds in UI display order.
    pub const ALL: &'static [Self] = &[
        Self::OpenAi,
        Self::AzureOpenAi,
        Self::Voyage,
        Self::Ollama,
        Self::Mlx,
        Self::Vllm,
        Self::OpenAiCompatible,
    ];

    /// Human-readable provider label (proper name / technical identifier).
    pub fn display_name(self) -> &'static str {
        match self {
            Self::OpenAi => "OpenAI",
            Self::AzureOpenAi => "Azure OpenAI",
            Self::Voyage => "Voyage AI",
            Self::Ollama => "Ollama",
            Self::Mlx => "MLX",
            Self::Vllm => "vLLM",
            Self::OpenAiCompatible => "OpenAI-Compatible",
        }
    }

    /// Default base URL for this provider (`""` when the user must supply a
    /// deployment-specific endpoint).
    pub fn default_base_url(self) -> &'static str {
        match self {
            Self::OpenAi => DEFAULT_OPENAI_EMBED_BASE_URL,
            Self::AzureOpenAi => "",
            Self::Voyage => DEFAULT_VOYAGE_EMBED_BASE_URL,
            Self::Ollama => sqlly_ai::ollama::DEFAULT_BASE_URL,
            Self::Mlx => sqlly_ai::mlx::DEFAULT_BASE_URL,
            Self::Vllm => DEFAULT_VLLM_EMBED_BASE_URL,
            Self::OpenAiCompatible => "",
        }
    }

    /// Suggested default embedding model identifier for this provider.
    pub fn default_model_hint(self) -> &'static str {
        match self {
            Self::OpenAi => "text-embedding-3-small",
            Self::AzureOpenAi => "text-embedding-3-small",
            Self::Voyage => "voyage-3",
            Self::Ollama => "nomic-embed-text",
            Self::Mlx => "mlx-community/bge-small-en-v1.5-4bit",
            Self::Vllm => "BAAI/bge-small-en-v1.5",
            Self::OpenAiCompatible => "text-embedding-3-small",
        }
    }

    /// Typical default output dimensions for [`Self::default_model_hint`].
    pub fn default_dimensions_hint(self) -> Option<usize> {
        match self {
            Self::OpenAi | Self::AzureOpenAi => Some(1536),
            Self::Voyage => Some(1024),
            Self::Ollama => Some(768),
            Self::Mlx | Self::Vllm => Some(384),
            Self::OpenAiCompatible => None,
        }
    }

    /// Whether this provider typically requires an API key.
    pub fn requires_api_key(self) -> bool {
        matches!(self, Self::OpenAi | Self::AzureOpenAi | Self::Voyage)
    }

    /// Whether the default endpoint for this provider runs on loopback.
    pub fn is_local_default(self) -> bool {
        matches!(self, Self::Ollama | Self::Mlx | Self::Vllm)
    }

    /// Corresponding [`ProviderKind`] used by `ingestion::config::EmbeddingConfig`.
    pub fn ingestion_provider_kind(self) -> ProviderKind {
        match self {
            Self::Ollama => ProviderKind::Ollama,
            Self::Mlx => ProviderKind::Mlx,
            Self::OpenAi
            | Self::AzureOpenAi
            | Self::Voyage
            | Self::Vllm
            | Self::OpenAiCompatible => ProviderKind::OpenAi,
        }
    }
}

/// Persisted metadata for a saved embedding provider profile.
///
/// Intentionally contains **no** API key field; secrets live only in the OS
/// credential store under [`KEYRING_SERVICE`] keyed by [`secret_account_key`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmbeddingProfile {
    /// Stable UUID string identifying this profile and its keyring entry.
    pub id: String,
    pub name: String,
    pub provider: EmbeddingProviderKind,
    pub endpoint: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dimensions: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub azure_deployment: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub azure_api_version: Option<String>,
    #[serde(default)]
    pub has_api_key: bool,
}

impl EmbeddingProfile {
    /// Create a new profile populated with preset defaults for `provider`.
    pub fn from_preset(provider: EmbeddingProviderKind, name: impl Into<String>) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            name: name.into(),
            provider,
            endpoint: provider.default_base_url().to_owned(),
            model: provider.default_model_hint().to_owned(),
            dimensions: provider.default_dimensions_hint(),
            azure_deployment: None,
            azure_api_version: (provider == EmbeddingProviderKind::AzureOpenAi)
                .then(|| DEFAULT_AZURE_OPENAI_API_VERSION.to_owned()),
            has_api_key: false,
        }
    }

    /// Normalize whitespace on string fields before validation/persistence.
    fn normalize(&mut self) {
        self.id = self.id.trim().to_owned();
        if self.id.is_empty() {
            self.id = Uuid::new_v4().to_string();
        }
        self.name = self.name.trim().to_owned();
        self.endpoint = self.endpoint.trim().to_owned();
        self.model = self.model.trim().to_owned();
        self.azure_deployment = self
            .azure_deployment
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned);
        self.azure_api_version = self
            .azure_api_version
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned);
    }

    /// Validate required fields before saving or connecting.
    pub fn validate(&self) -> Result<(), EmbeddingProfileError> {
        if self.id.trim().is_empty() {
            return Err(EmbeddingProfileError::Validation(
                "profile id must not be empty".into(),
            ));
        }
        if self.name.trim().is_empty() {
            return Err(EmbeddingProfileError::Validation(
                "profile name must not be empty".into(),
            ));
        }
        if self.endpoint.trim().is_empty() {
            return Err(EmbeddingProfileError::Validation(
                "endpoint URL must not be empty".into(),
            ));
        }
        if self.model.trim().is_empty() {
            return Err(EmbeddingProfileError::Validation(
                "model name must not be empty".into(),
            ));
        }
        if self.provider == EmbeddingProviderKind::AzureOpenAi
            && self
                .azure_deployment
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .is_none()
            && !self.endpoint.contains("/openai/deployments/")
        {
            return Err(EmbeddingProfileError::Validation(
                "Azure OpenAI profiles require an azure_deployment name".into(),
            ));
        }
        if self.dimensions == Some(0) {
            return Err(EmbeddingProfileError::Validation(
                "dimensions must be at least 1 when specified".into(),
            ));
        }
        Ok(())
    }

    /// Whether the configured endpoint resolves to a loopback host.
    pub fn is_local_endpoint(&self) -> bool {
        let host = url::Url::parse(self.endpoint.trim())
            .ok()
            .and_then(|u| u.host_str().map(str::to_owned))
            .unwrap_or_default();
        matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1" | "[::1]")
    }

    /// Build an [`OpenAiEmbedConfig`] for this profile with the resolved secret.
    pub fn to_openai_embed_config(&self, api_key: Option<String>) -> OpenAiEmbedConfig {
        let mut config = match self.provider {
            EmbeddingProviderKind::AzureOpenAi => OpenAiEmbedConfig::azure_openai(
                &self.endpoint,
                self.azure_deployment.as_deref().unwrap_or(""),
                self.azure_api_version.as_deref(),
            ),
            EmbeddingProviderKind::Ollama | EmbeddingProviderKind::Mlx => {
                let base = self.endpoint.trim().trim_end_matches('/');
                let base_url = if base.ends_with("/v1") || base.ends_with("/embeddings") {
                    base.to_owned()
                } else {
                    format!("{base}/v1")
                };
                OpenAiEmbedConfig::default().with_base_url(base_url)
            }
            EmbeddingProviderKind::OpenAi
            | EmbeddingProviderKind::Voyage
            | EmbeddingProviderKind::Vllm
            | EmbeddingProviderKind::OpenAiCompatible => {
                OpenAiEmbedConfig::default().with_base_url(self.endpoint.trim())
            }
        };
        config = config.with_dimensions(self.dimensions);
        if let Some(key) = api_key {
            config = config.with_api_key(key);
        }
        config
    }

    /// Convert this profile + optional resolved API key into the concrete
    /// embedder configuration used to connect a native `sqlly-ai` provider.
    pub fn to_resolved_embedder_config(&self, api_key: Option<String>) -> ResolvedEmbedderConfig {
        match self.provider {
            EmbeddingProviderKind::Ollama => {
                let mut config = OllamaConfig::from_env();
                if !self.endpoint.trim().is_empty() {
                    config.base_url = self.endpoint.trim().trim_end_matches('/').to_owned();
                }
                ResolvedEmbedderConfig::Ollama {
                    config,
                    model: self.model.clone(),
                }
            }
            EmbeddingProviderKind::Mlx => {
                let mut config = MlxSidecarConfig::from_env();
                if !self.endpoint.trim().is_empty() {
                    config.base_url = self.endpoint.trim().trim_end_matches('/').to_owned();
                }
                config.embedding_model = Some(self.model.clone());
                ResolvedEmbedderConfig::Mlx {
                    config,
                    model: self.model.clone(),
                }
            }
            EmbeddingProviderKind::OpenAi
            | EmbeddingProviderKind::AzureOpenAi
            | EmbeddingProviderKind::Voyage
            | EmbeddingProviderKind::Vllm
            | EmbeddingProviderKind::OpenAiCompatible => {
                let config = self.to_openai_embed_config(api_key);
                ResolvedEmbedderConfig::OpenAiCompatible {
                    config,
                    model: self.model.clone(),
                }
            }
        }
    }

    /// Build an ingestion [`EmbeddingConfig`] matching `ingestion::embed`.
    pub fn to_ingestion_embedding_config(
        &self,
        fallback_dimensions: usize,
        batch_size: usize,
    ) -> EmbeddingConfig {
        EmbeddingConfig {
            provider: self.provider.ingestion_provider_kind(),
            model: self.model.clone(),
            revision: "unspecified".to_owned(),
            dimensions: self.dimensions.unwrap_or(fallback_dimensions),
            batch_size: batch_size.max(1),
            concurrency: 1,
            max_input_tokens: None,
            retry: RetryConfig::default(),
            cost: CostConfig::default(),
            budget: BudgetConfig::default(),
        }
    }
}

/// Concrete `sqlly-ai` provider configuration derived from an [`EmbeddingProfile`]
/// and its keyring secret.
#[derive(Debug, Clone)]
pub enum ResolvedEmbedderConfig {
    OpenAiCompatible {
        config: OpenAiEmbedConfig,
        model: String,
    },
    Ollama {
        config: OllamaConfig,
        model: String,
    },
    Mlx {
        config: MlxSidecarConfig,
        model: String,
    },
}

impl ResolvedEmbedderConfig {
    /// Endpoint base URL targeted by this resolved configuration.
    pub fn base_url(&self) -> &str {
        match self {
            Self::OpenAiCompatible { config, .. } => &config.base_url,
            Self::Ollama { config, .. } => &config.base_url,
            Self::Mlx { config, .. } => &config.base_url,
        }
    }

    /// Model identifier targeted by this resolved configuration.
    pub fn model(&self) -> &str {
        match self {
            Self::OpenAiCompatible { model, .. }
            | Self::Ollama { model, .. }
            | Self::Mlx { model, .. } => model,
        }
    }

    /// Connect to the underlying `sqlly-ai` embedding provider and probe its
    /// output dimensionality.
    pub async fn connect(&self) -> Result<DynEmbeddingProvider, EmbeddingProfileError> {
        match self {
            Self::OpenAiCompatible { config, model } => {
                let provider = OpenAiEmbeddingProvider::connect(config, model.clone())
                    .await
                    .map_err(|e| {
                        EmbeddingProfileError::Provider(format!("OpenAI-compatible: {e}"))
                    })?;
                Ok(Arc::new(provider))
            }
            Self::Ollama { config, model } => {
                let provider = OllamaEmbeddingProvider::connect(config, model.clone())
                    .await
                    .map_err(|e| EmbeddingProfileError::Provider(format!("Ollama: {e}")))?;
                Ok(Arc::new(provider))
            }
            Self::Mlx { config, model } => {
                let provider = MlxSidecarEmbeddingProvider::connect(config, model.clone())
                    .await
                    .map_err(|e| EmbeddingProfileError::Provider(format!("MLX: {e}")))?;
                Ok(Arc::new(provider))
            }
        }
    }
}

/// Credential-storage abstraction so production uses the OS keyring
/// ([`KeyringSecretStore`]) and tests inject [`FakeSecretStore`].
pub trait SecretStore: Send + Sync {
    fn set_secret(&self, account: &str, secret: &str) -> Result<(), EmbeddingProfileError>;
    fn get_secret(&self, account: &str) -> Result<Option<String>, EmbeddingProfileError>;
    fn delete_secret(&self, account: &str) -> Result<(), EmbeddingProfileError>;
}

/// OS credential store backed by `sqlly-keyring` (macOS Keychain, Windows
/// Credential Manager, Linux Secret Service).
#[derive(Debug, Clone)]
pub struct KeyringSecretStore {
    service: String,
}

impl Default for KeyringSecretStore {
    fn default() -> Self {
        Self {
            service: KEYRING_SERVICE.to_owned(),
        }
    }
}

impl KeyringSecretStore {
    pub fn new(service: impl Into<String>) -> Self {
        Self {
            service: service.into(),
        }
    }

    fn entry(&self, account: &str) -> Result<keyring::Entry, EmbeddingProfileError> {
        keyring::Entry::new(&self.service, account)
            .map_err(|error| EmbeddingProfileError::Keyring(error.to_string()))
    }
}

impl SecretStore for KeyringSecretStore {
    fn set_secret(&self, account: &str, secret: &str) -> Result<(), EmbeddingProfileError> {
        self.entry(account)?
            .set_password(secret)
            .map_err(|error| EmbeddingProfileError::Keyring(error.to_string()))
    }

    fn get_secret(&self, account: &str) -> Result<Option<String>, EmbeddingProfileError> {
        match self.entry(account)?.get_password() {
            Ok(secret) => Ok(Some(secret)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(EmbeddingProfileError::Keyring(error.to_string())),
        }
    }

    fn delete_secret(&self, account: &str) -> Result<(), EmbeddingProfileError> {
        match self.entry(account)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(EmbeddingProfileError::Keyring(error.to_string())),
        }
    }
}

/// In-memory [`SecretStore`] for unit and integration tests.
#[derive(Debug, Default)]
pub struct FakeSecretStore {
    entries: Mutex<BTreeMap<String, String>>,
}

impl FakeSecretStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn contains(&self, account: &str) -> bool {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(account)
    }

    pub fn len(&self) -> usize {
        self.entries.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl SecretStore for FakeSecretStore {
    fn set_secret(&self, account: &str, secret: &str) -> Result<(), EmbeddingProfileError> {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(account.to_owned(), secret.to_owned());
        Ok(())
    }

    fn get_secret(&self, account: &str) -> Result<Option<String>, EmbeddingProfileError> {
        Ok(self
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(account)
            .cloned())
    }

    fn delete_secret(&self, account: &str) -> Result<(), EmbeddingProfileError> {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(account);
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EmbeddingProfilesFile {
    version: u32,
    #[serde(default)]
    profiles: Vec<EmbeddingProfile>,
}

/// Persistent store for saved [`EmbeddingProfile`]s + keyring-backed API keys.
pub struct EmbeddingProfileStore {
    path: PathBuf,
    secrets: Arc<dyn SecretStore>,
    profiles: RwLock<Vec<EmbeddingProfile>>,
}

impl EmbeddingProfileStore {
    /// Open the default store at `<data_dir>/SQLLY/embedding-profiles.json`
    /// backed by the OS keyring (`SQLLY.embedding-auth`).
    pub fn open_default() -> Result<Self, EmbeddingProfileError> {
        Self::open(default_path(), Arc::new(KeyringSecretStore::default()))
    }

    /// Open a store at an explicit JSON file path with an injected [`SecretStore`].
    pub fn open(
        path: impl Into<PathBuf>,
        secrets: Arc<dyn SecretStore>,
    ) -> Result<Self, EmbeddingProfileError> {
        let path = path.into();
        let profiles = match std::fs::read_to_string(&path) {
            Ok(raw) => {
                let parsed: EmbeddingProfilesFile = serde_json::from_str(&raw)?;
                parsed.profiles
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error.into()),
        };
        Ok(Self {
            path,
            secrets,
            profiles: RwLock::new(profiles),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Return all saved embedding profiles.
    pub fn list(&self) -> Vec<EmbeddingProfile> {
        self.profiles
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Return a single profile by id, if present.
    pub fn get(&self, id: &str) -> Option<EmbeddingProfile> {
        self.profiles
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|p| p.id == id)
            .cloned()
    }

    /// Create or update a profile.
    ///
    /// Secret handling for `api_key`:
    /// - `Some(key)` with non-empty trimmed text: stores `key` in the keyring
    ///   and sets `has_api_key = true`.
    /// - `Some("")` (or whitespace-only): deletes any stored secret for this
    ///   profile and sets `has_api_key = false`.
    /// - `None`: leaves any existing keyring entry untouched and synchronizes
    ///   `has_api_key` with whether a secret exists in the keyring.
    pub fn save(
        &self,
        mut profile: EmbeddingProfile,
        api_key: Option<&str>,
    ) -> Result<EmbeddingProfile, EmbeddingProfileError> {
        profile.normalize();
        profile.validate()?;

        let account = secret_account_key(&profile.id);
        match api_key {
            Some(key) if !key.trim().is_empty() => {
                self.secrets.set_secret(&account, key.trim())?;
                profile.has_api_key = true;
            }
            Some(_) => {
                self.secrets.delete_secret(&account)?;
                profile.has_api_key = false;
            }
            None => {
                profile.has_api_key = self.secrets.get_secret(&account)?.is_some();
            }
        }

        let mut guard = self.profiles.write().unwrap_or_else(|e| e.into_inner());
        let mut updated = guard.clone();
        if let Some(existing) = updated.iter_mut().find(|p| p.id == profile.id) {
            *existing = profile.clone();
        } else {
            updated.push(profile.clone());
        }
        self.write_profiles_locked(&updated)?;
        *guard = updated;
        Ok(profile)
    }

    /// Delete a profile by id and remove its API key from the keyring.
    ///
    /// Returns `Ok(true)` if a profile with `id` existed and was removed, or
    /// `Ok(false)` if no such profile existed.
    pub fn delete(&self, id: &str) -> Result<bool, EmbeddingProfileError> {
        self.secrets.delete_secret(&secret_account_key(id))?;
        let mut guard = self.profiles.write().unwrap_or_else(|e| e.into_inner());
        let before = guard.len();
        let mut updated = guard.clone();
        updated.retain(|p| p.id != id);
        if updated.len() == before {
            return Ok(false);
        }
        self.write_profiles_locked(&updated)?;
        *guard = updated;
        Ok(true)
    }

    /// Retrieve the API key for `id` from the keyring.
    pub fn resolve_secret(&self, id: &str) -> Result<Option<String>, EmbeddingProfileError> {
        if self.get(id).is_none() {
            return Err(EmbeddingProfileError::NotFound(id.to_owned()));
        }
        self.secrets.get_secret(&secret_account_key(id))
    }

    /// Alias for [`Self::resolve_secret`].
    pub fn load_api_key(&self, id: &str) -> Result<Option<String>, EmbeddingProfileError> {
        self.resolve_secret(id)
    }

    /// Look up `id`, resolve its API key from the keyring, and build the
    /// concrete `sqlly-ai` provider configuration.
    pub fn resolve_embedder_config(
        &self,
        id: &str,
    ) -> Result<ResolvedEmbedderConfig, EmbeddingProfileError> {
        let profile = self
            .get(id)
            .ok_or_else(|| EmbeddingProfileError::NotFound(id.to_owned()))?;
        let secret = self.secrets.get_secret(&secret_account_key(&profile.id))?;
        Ok(profile.to_resolved_embedder_config(secret))
    }

    /// Resolve a saved profile into a connected [`DynEmbeddingProvider`],
    /// enforcing network approval for non-loopback endpoints and requiring an
    /// API key when the provider kind mandates one.
    pub async fn resolve_provider(
        &self,
        id: &str,
        approve_network: bool,
    ) -> Result<DynEmbeddingProvider, EmbeddingProfileError> {
        let profile = self
            .get(id)
            .ok_or_else(|| EmbeddingProfileError::NotFound(id.to_owned()))?;
        if !profile.is_local_endpoint() && !approve_network {
            return Err(EmbeddingProfileError::ApprovalRequired(
                profile.endpoint.clone(),
            ));
        }
        let secret = self.secrets.get_secret(&secret_account_key(&profile.id))?;
        if profile.provider.requires_api_key()
            && secret
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .is_none()
        {
            return Err(EmbeddingProfileError::MissingApiKey(
                profile.provider.display_name().to_owned(),
                profile.name.clone(),
            ));
        }
        profile.to_resolved_embedder_config(secret).connect().await
    }

    fn write_profiles_locked(
        &self,
        profiles: &[EmbeddingProfile],
    ) -> Result<(), EmbeddingProfileError> {
        let parent = self
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent)?;

        let payload = EmbeddingProfilesFile {
            version: STORE_SCHEMA_VERSION,
            profiles: profiles.to_vec(),
        };
        let body = serde_json::to_string_pretty(&payload)?;

        let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o600));
        }
        tmp.write_all(body.as_bytes())?;
        tmp.write_all(b"\n")?;
        tmp.as_file().sync_all()?;
        tmp.persist(&self.path).map_err(|err| err.error)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_store() -> (
        tempfile::TempDir,
        Arc<FakeSecretStore>,
        EmbeddingProfileStore,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(PROFILES_FILE_NAME);
        let secrets = Arc::new(FakeSecretStore::new());
        let store = EmbeddingProfileStore::open(path, secrets.clone()).expect("open store");
        (dir, secrets, store)
    }

    #[test]
    fn provider_presets_expose_defaults_and_api_key_requirements() {
        assert_eq!(EmbeddingProviderKind::ALL.len(), 7);

        assert_eq!(
            EmbeddingProviderKind::OpenAi.default_base_url(),
            "https://api.openai.com/v1"
        );
        assert!(EmbeddingProviderKind::OpenAi.requires_api_key());
        assert!(!EmbeddingProviderKind::OpenAi.is_local_default());

        assert_eq!(EmbeddingProviderKind::AzureOpenAi.default_base_url(), "");
        assert!(EmbeddingProviderKind::AzureOpenAi.requires_api_key());

        assert_eq!(
            EmbeddingProviderKind::Voyage.default_base_url(),
            "https://api.voyageai.com/v1"
        );
        assert_eq!(
            EmbeddingProviderKind::Voyage.default_model_hint(),
            "voyage-3"
        );
        assert!(EmbeddingProviderKind::Voyage.requires_api_key());

        assert_eq!(
            EmbeddingProviderKind::Ollama.default_base_url(),
            "http://127.0.0.1:11434"
        );
        assert!(!EmbeddingProviderKind::Ollama.requires_api_key());
        assert!(EmbeddingProviderKind::Ollama.is_local_default());
        assert_eq!(
            EmbeddingProviderKind::Ollama.ingestion_provider_kind(),
            ProviderKind::Ollama
        );

        assert_eq!(
            EmbeddingProviderKind::Mlx.default_base_url(),
            "http://127.0.0.1:18123"
        );
        assert!(!EmbeddingProviderKind::Mlx.requires_api_key());
        assert!(EmbeddingProviderKind::Mlx.is_local_default());
        assert_eq!(
            EmbeddingProviderKind::Mlx.ingestion_provider_kind(),
            ProviderKind::Mlx
        );

        assert_eq!(
            EmbeddingProviderKind::Vllm.default_base_url(),
            "http://127.0.0.1:8000/v1"
        );
        assert!(!EmbeddingProviderKind::Vllm.requires_api_key());
        assert!(EmbeddingProviderKind::Vllm.is_local_default());
        assert_eq!(
            EmbeddingProviderKind::Vllm.ingestion_provider_kind(),
            ProviderKind::OpenAi
        );

        assert_eq!(
            EmbeddingProviderKind::OpenAiCompatible.default_base_url(),
            ""
        );
        assert!(!EmbeddingProviderKind::OpenAiCompatible.requires_api_key());
    }

    #[test]
    fn crud_round_trip_and_json_never_contains_secret() {
        let (_dir, secrets, store) = test_store();
        assert!(store.list().is_empty());

        let api_key = "sk-live-super-secret-embedding-key-987654321";
        let profile = EmbeddingProfile::from_preset(EmbeddingProviderKind::OpenAi, "Work OpenAI");
        let saved = store.save(profile, Some(api_key)).expect("save profile");
        assert!(saved.has_api_key);
        assert_eq!(store.list().len(), 1);
        assert_eq!(store.get(&saved.id), Some(saved.clone()));

        // Secret round-trips via keyring store.
        assert_eq!(
            store.resolve_secret(&saved.id).expect("resolve secret"),
            Some(api_key.to_owned())
        );
        assert!(secrets.contains(&secret_account_key(&saved.id)));

        // JSON file on disk MUST NEVER contain the API key.
        let disk_json = std::fs::read_to_string(store.path()).expect("read json on disk");
        assert!(!disk_json.contains(api_key));
        assert!(disk_json.contains("Work OpenAI"));
        assert!(disk_json.contains("\"has_api_key\": true"));

        // Re-opening from disk preserves profile metadata and secret lookup.
        let reopened =
            EmbeddingProfileStore::open(store.path(), secrets.clone()).expect("reopen store");
        assert_eq!(reopened.get(&saved.id), Some(saved.clone()));
        assert_eq!(
            reopened
                .resolve_secret(&saved.id)
                .expect("resolve after reopen"),
            Some(api_key.to_owned())
        );

        // Updating metadata with api_key = None preserves the existing keyring secret.
        let mut renamed = saved.clone();
        renamed.name = "Work OpenAI (Renamed)".to_owned();
        let updated = reopened.save(renamed, None).expect("rename without secret");
        assert!(updated.has_api_key);
        assert_eq!(
            reopened
                .resolve_secret(&updated.id)
                .expect("secret preserved"),
            Some(api_key.to_owned())
        );

        // Explicitly clearing the key with Some("") removes the keyring entry.
        let cleared = reopened
            .save(updated.clone(), Some("   "))
            .expect("clear secret");
        assert!(!cleared.has_api_key);
        assert_eq!(
            reopened
                .resolve_secret(&cleared.id)
                .expect("secret cleared"),
            None
        );
        assert!(!secrets.contains(&secret_account_key(&cleared.id)));

        // Re-store key and verify delete removes both JSON record and keyring entry.
        let rekeyed = reopened
            .save(cleared, Some("sk-rotated-key"))
            .expect("re-store secret");
        assert!(rekeyed.has_api_key);
        assert!(secrets.contains(&secret_account_key(&rekeyed.id)));

        assert!(reopened.delete(&rekeyed.id).expect("delete profile"));
        assert!(!reopened.delete(&rekeyed.id).expect("delete idempotent"));
        assert!(reopened.list().is_empty());
        assert!(!secrets.contains(&secret_account_key(&rekeyed.id)));
        assert!(matches!(
            reopened.resolve_secret(&rekeyed.id),
            Err(EmbeddingProfileError::NotFound(_))
        ));
    }

    #[test]
    fn validation_rejects_incomplete_profiles() {
        let (_dir, _secrets, store) = test_store();

        let mut no_name = EmbeddingProfile::from_preset(EmbeddingProviderKind::OpenAi, "   ");
        assert!(matches!(
            store.save(no_name.clone(), None),
            Err(EmbeddingProfileError::Validation(_))
        ));
        no_name.name = "Valid".into();
        no_name.endpoint = " ".into();
        assert!(matches!(
            store.save(no_name.clone(), None),
            Err(EmbeddingProfileError::Validation(_))
        ));
        no_name.endpoint = "https://api.openai.com/v1".into();
        no_name.model = "".into();
        assert!(matches!(
            store.save(no_name.clone(), None),
            Err(EmbeddingProfileError::Validation(_))
        ));
        no_name.model = "text-embedding-3-small".into();
        no_name.dimensions = Some(0);
        assert!(matches!(
            store.save(no_name, None),
            Err(EmbeddingProfileError::Validation(_))
        ));

        // Azure OpenAI requires azure_deployment unless endpoint already includes /openai/deployments/.
        let mut azure =
            EmbeddingProfile::from_preset(EmbeddingProviderKind::AzureOpenAi, "Corp Azure");
        azure.endpoint = "https://corp.openai.azure.com".into();
        assert!(matches!(
            store.save(azure.clone(), Some("az-key")),
            Err(EmbeddingProfileError::Validation(_))
        ));
        azure.azure_deployment = Some("my-embed-deploy".into());
        let saved = store.save(azure, Some("az-key")).expect("valid azure");
        assert_eq!(
            saved.azure_api_version.as_deref(),
            Some(DEFAULT_AZURE_OPENAI_API_VERSION)
        );
    }

    #[test]
    fn conversion_helpers_match_openai_ollama_mlx_and_ingestion_configs() {
        let (_dir, _secrets, store) = test_store();

        // Azure OpenAI
        let mut azure =
            EmbeddingProfile::from_preset(EmbeddingProviderKind::AzureOpenAi, "Azure Prod");
        azure.endpoint = "https://acme.openai.azure.com".into();
        azure.azure_deployment = Some("embed-3-small".into());
        azure.azure_api_version = Some("2024-06-01".into());
        azure.dimensions = Some(512);
        let azure = store
            .save(azure, Some("az-secret-123"))
            .expect("save azure");

        match store
            .resolve_embedder_config(&azure.id)
            .expect("resolve azure")
        {
            ResolvedEmbedderConfig::OpenAiCompatible { config, model } => {
                assert_eq!(model, "text-embedding-3-small");
                assert!(config.use_azure_api_key_header);
                assert_eq!(config.api_key.as_deref(), Some("az-secret-123"));
                assert_eq!(config.dimensions, Some(512));
                assert_eq!(
                    config.embeddings_url(),
                    "https://acme.openai.azure.com/openai/deployments/embed-3-small/embeddings?api-version=2024-06-01"
                );
            }
            other => panic!("expected OpenAiCompatible, got {other:?}"),
        }

        let ingestion = azure.to_ingestion_embedding_config(1536, 32);
        assert_eq!(ingestion.provider, ProviderKind::OpenAi);
        assert_eq!(ingestion.dimensions, 512);
        assert_eq!(ingestion.batch_size, 32);

        // Ollama
        let ollama = EmbeddingProfile::from_preset(EmbeddingProviderKind::Ollama, "Local Ollama");
        assert!(ollama.is_local_endpoint());
        let ollama = store.save(ollama, None).expect("save ollama");
        assert!(!ollama.has_api_key);
        match store
            .resolve_embedder_config(&ollama.id)
            .expect("resolve ollama")
        {
            ResolvedEmbedderConfig::Ollama { config, model } => {
                assert_eq!(config.base_url, "http://127.0.0.1:11434");
                assert_eq!(model, "nomic-embed-text");
            }
            other => panic!("expected Ollama, got {other:?}"),
        }

        // MLX
        let mlx = EmbeddingProfile::from_preset(EmbeddingProviderKind::Mlx, "Local MLX");
        assert!(mlx.is_local_endpoint());
        let mlx = store.save(mlx, None).expect("save mlx");
        match store.resolve_embedder_config(&mlx.id).expect("resolve mlx") {
            ResolvedEmbedderConfig::Mlx { config, model } => {
                assert_eq!(config.base_url, "http://127.0.0.1:18123");
                assert_eq!(model, "mlx-community/bge-small-en-v1.5-4bit");
            }
            other => panic!("expected Mlx, got {other:?}"),
        }

        // Voyage AI
        let voyage = EmbeddingProfile::from_preset(EmbeddingProviderKind::Voyage, "Voyage");
        assert!(!voyage.is_local_endpoint());
        let voyage = store
            .save(voyage, Some("pa-voyage-secret"))
            .expect("save voyage");
        match store
            .resolve_embedder_config(&voyage.id)
            .expect("resolve voyage")
        {
            ResolvedEmbedderConfig::OpenAiCompatible { config, model } => {
                assert!(!config.use_azure_api_key_header);
                assert_eq!(config.api_key.as_deref(), Some("pa-voyage-secret"));
                assert_eq!(
                    config.embeddings_url(),
                    "https://api.voyageai.com/v1/embeddings"
                );
                assert_eq!(model, "voyage-3");
            }
            other => panic!("expected OpenAiCompatible, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn resolve_provider_enforces_network_approval_and_required_api_key() {
        let (_dir, _secrets, store) = test_store();

        let openai = store
            .save(
                EmbeddingProfile::from_preset(EmbeddingProviderKind::OpenAi, "Remote OpenAI"),
                Some("sk-test"),
            )
            .expect("save openai");
        let err = store
            .resolve_provider(&openai.id, false)
            .await
            .err()
            .expect("should require network approval");
        assert!(matches!(err, EmbeddingProfileError::ApprovalRequired(_)));

        let voyage_no_key = store
            .save(
                EmbeddingProfile::from_preset(EmbeddingProviderKind::Voyage, "Voyage No Key"),
                None,
            )
            .expect("save voyage");
        let err = store
            .resolve_provider(&voyage_no_key.id, true)
            .await
            .err()
            .expect("should require api key");
        assert!(matches!(err, EmbeddingProfileError::MissingApiKey(_, _)));
    }

    #[test]
    fn keyring_secret_store_round_trips_against_mock_keyring() {
        keyring::mock::install();
        let store = KeyringSecretStore::new("SQLLY.embedding-auth.test");
        let account = secret_account_key(&Uuid::new_v4().to_string());
        assert_eq!(store.get_secret(&account).expect("initial get"), None);
        store.set_secret(&account, "mock-secret").expect("set");
        assert_eq!(
            store
                .get_secret(&account)
                .expect("get after set")
                .as_deref(),
            Some("mock-secret")
        );
        store.delete_secret(&account).expect("delete");
        assert_eq!(store.get_secret(&account).expect("get after delete"), None);
        store.delete_secret(&account).expect("delete missing");
    }
}
