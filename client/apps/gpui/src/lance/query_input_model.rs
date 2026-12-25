//! Query inputs shared by Search Lab and Retrieval Detective: how a text or
//! row query becomes a vector (spec 6.7), and the explicitly configured query
//! embedding provider that must match the frozen query model.

use sqlly_retrieval::{ModelRef, SearchMode};
use sqlly_services::embedding_profiles::{
    EmbeddingProfile, EmbeddingProfileStore, EmbeddingProviderKind, ResolvedEmbedderConfig,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryInputMode {
    TextToVector,
    SimilarToRow,
}

impl QueryInputMode {
    pub const ALL: [Self; 2] = [Self::TextToVector, Self::SimilarToRow];

    pub fn from_index(index: usize) -> Option<Self> {
        Self::ALL.get(index).copied()
    }

    pub fn search_mode(self) -> SearchMode {
        match self {
            Self::TextToVector => SearchMode::TextToVector,
            Self::SimilarToRow => SearchMode::SimilarToRow,
        }
    }

    pub fn id_prefix(self) -> &'static str {
        match self {
            Self::TextToVector => "text",
            Self::SimilarToRow => "row",
        }
    }
}

/// A configured query embedding provider: local runtimes (Ollama, MLX, vLLM)
/// or opt-in remote HTTP embedding endpoints (OpenAI, Azure OpenAI, Voyage AI).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbedderKind {
    None,
    Ollama,
    Mlx,
    OpenAi,
    AzureOpenAi,
    Voyage,
    Vllm,
}

impl EmbedderKind {
    pub const ALL: [Self; 7] = [
        Self::None,
        Self::Ollama,
        Self::Mlx,
        Self::OpenAi,
        Self::AzureOpenAi,
        Self::Voyage,
        Self::Vllm,
    ];

    pub fn from_index(index: usize) -> Option<Self> {
        Self::ALL.get(index).copied()
    }

    pub fn index(self) -> usize {
        match self {
            Self::None => 0,
            Self::Ollama => 1,
            Self::Mlx => 2,
            Self::OpenAi => 3,
            Self::AzureOpenAi => 4,
            Self::Voyage => 5,
            Self::Vllm => 6,
        }
    }

    /// The prefix `sqlly_ai` providers put in front of the model name in
    /// their provider ID (`ollama:<model>`, `openai:<model>`).
    pub fn provider_prefix(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Ollama => Some("ollama"),
            Self::Mlx => Some("mlx"),
            Self::OpenAi => Some("openai"),
            Self::AzureOpenAi => Some("azure_openai"),
            Self::Voyage => Some("voyage"),
            Self::Vllm => Some("vllm"),
        }
    }

    pub fn to_provider_kind(self) -> Option<EmbeddingProviderKind> {
        match self {
            Self::None => None,
            Self::Ollama => Some(EmbeddingProviderKind::Ollama),
            Self::Mlx => Some(EmbeddingProviderKind::Mlx),
            Self::OpenAi => Some(EmbeddingProviderKind::OpenAi),
            Self::AzureOpenAi => Some(EmbeddingProviderKind::AzureOpenAi),
            Self::Voyage => Some(EmbeddingProviderKind::Voyage),
            Self::Vllm => Some(EmbeddingProviderKind::Vllm),
        }
    }

    pub fn from_provider_kind(kind: EmbeddingProviderKind) -> Self {
        match kind {
            EmbeddingProviderKind::Ollama => Self::Ollama,
            EmbeddingProviderKind::Mlx => Self::Mlx,
            EmbeddingProviderKind::OpenAi | EmbeddingProviderKind::OpenAiCompatible => Self::OpenAi,
            EmbeddingProviderKind::AzureOpenAi => Self::AzureOpenAi,
            EmbeddingProviderKind::Voyage => Self::Voyage,
            EmbeddingProviderKind::Vllm => Self::Vllm,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbedderDraft {
    pub kind: EmbedderKind,
    pub model_name: String,
    pub network_opt_in: bool,
}

impl Default for EmbedderDraft {
    fn default() -> Self {
        Self {
            kind: EmbedderKind::None,
            model_name: String::new(),
            network_opt_in: false,
        }
    }
}

/// What the backend needs to attach a query embedder to a run.
#[derive(Debug, Clone, PartialEq)]
pub struct EmbedderSettings {
    pub kind: EmbedderKind,
    /// The frozen query model; the provider must produce exactly this model.
    pub model: ModelRef,
    pub network_opt_in: bool,
    /// Optional saved embedding profile ID (resolved via OS keyring).
    pub profile_id: Option<String>,
    /// Optional custom endpoint override when not using a saved profile.
    pub endpoint_override: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmbedderIssue {
    NotConfigured,
    NoFrozenModel,
    ModelNameRequired,
    /// The dataset declares a different provider for its vectors.
    ProviderMismatch {
        expected: String,
        configured: String,
    },
    ModelMismatch {
        expected: String,
        configured: String,
    },
}

impl EmbedderDraft {
    /// Check the configured provider against the frozen query model. A
    /// mismatch is refused: vectors from different models are never compared,
    /// even when the dimensions agree.
    pub fn resolve(&self, frozen: Option<&ModelRef>) -> Result<EmbedderSettings, EmbedderIssue> {
        let Some(prefix) = self.kind.provider_prefix() else {
            return Err(EmbedderIssue::NotConfigured);
        };
        let frozen = frozen.ok_or(EmbedderIssue::NoFrozenModel)?;
        let model_name = self.model_name.trim();
        if model_name.is_empty() {
            return Err(EmbedderIssue::ModelNameRequired);
        }
        let provider = format!("{prefix}:{model_name}");
        if frozen.provider != provider {
            return Err(EmbedderIssue::ProviderMismatch {
                expected: frozen.provider.clone(),
                configured: provider,
            });
        }
        if frozen.provider_model_id != model_name {
            return Err(EmbedderIssue::ModelMismatch {
                expected: frozen.provider_model_id.clone(),
                configured: model_name.to_owned(),
            });
        }
        Ok(EmbedderSettings {
            kind: self.kind,
            model: frozen.clone(),
            network_opt_in: self.network_opt_in,
            profile_id: None,
            endpoint_override: None,
        })
    }

    /// Resolve an ad-hoc embedder for a vector column that does not carry
    /// recorded Arrow embedding metadata. Dimensionality is still validated
    /// strictly against the target column's `dimensions`.
    #[allow(dead_code)]
    pub fn resolve_adhoc(&self, dimensions: usize) -> Result<EmbedderSettings, EmbedderIssue> {
        self.resolve_adhoc_with_profile(dimensions, None, None)
    }

    /// Resolve an ad-hoc embedder optionally backed by a saved keyring profile
    /// (`profile_id`) and/or a custom endpoint URL.
    pub fn resolve_adhoc_with_profile(
        &self,
        dimensions: usize,
        profile_id: Option<String>,
        endpoint_override: Option<String>,
    ) -> Result<EmbedderSettings, EmbedderIssue> {
        let Some(prefix) = self.kind.provider_prefix() else {
            return Err(EmbedderIssue::NotConfigured);
        };
        let model_name = self.model_name.trim();
        if model_name.is_empty() {
            return Err(EmbedderIssue::ModelNameRequired);
        }
        let provider = format!("{prefix}:{model_name}");
        let model = ModelRef::new(
            sqlly_retrieval::ModelId::from(format!("adhoc:{provider}")),
            provider.clone(),
            model_name,
            "adhoc",
            sqlly_retrieval::Modality::Text,
            dimensions,
            sqlly_retrieval::VectorNormalization::Unknown,
            sqlly_retrieval::EmbeddingSpaceId::from(format!("adhoc:{provider}:{dimensions}")),
        );
        Ok(EmbedderSettings {
            kind: self.kind,
            model,
            network_opt_in: self.network_opt_in,
            profile_id,
            endpoint_override,
        })
    }
}

/// Why a typed question cannot be embedded for a vector column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuestionBlocker {
    /// The column does not record which model produced its vectors.
    NoRecordedModel,
    /// The recorded provider is not a local runtime SQLLY can run.
    UnsupportedProvider(String),
    /// The recorded provider and model disagree.
    Inconsistent(EmbedderIssue),
}

/// The query embedder for a typed question, taken from the model the vector
/// column records (`embedding.provider` / `embedding.model`). Nothing is
/// guessed: a column without a recorded model, or with a provider SQLLY
/// cannot run, is refused with the reason.
pub fn question_embedder(
    model: &ModelRef,
    network_opt_in: bool,
) -> Result<EmbedderSettings, QuestionBlocker> {
    let Some((prefix, _)) = model.provider.split_once(':') else {
        return Err(if model.provider == "precomputed" {
            QuestionBlocker::NoRecordedModel
        } else {
            QuestionBlocker::UnsupportedProvider(model.provider.clone())
        });
    };
    let kind = EmbedderKind::ALL
        .into_iter()
        .find(|kind| kind.provider_prefix() == Some(prefix))
        .ok_or_else(|| QuestionBlocker::UnsupportedProvider(model.provider.clone()))?;
    EmbedderDraft {
        kind,
        model_name: model.provider_model_id.clone(),
        network_opt_in,
    }
    .resolve(Some(model))
    .map_err(QuestionBlocker::Inconsistent)
}

/// Validation or persistence error while saving, deleting, or resolving a
/// saved embedding provider profile.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub enum ProfileDraftError {
    ProviderRequired,
    NameRequired,
    InvalidDimensions,
    Store(String),
}

/// Pure, testable state for the saved embedding profile selector + inline
/// save/delete controls shared by query input panels.
///
/// API keys are never persisted in this struct or in JSON; they are passed
/// straight through to [`EmbeddingProfileStore`] which writes them only to
/// the OS credential store (`sqlly-keyring`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[allow(dead_code)]
pub struct SavedEmbeddingProfileState {
    pub profiles: Vec<EmbeddingProfile>,
    pub selected_profile_id: Option<String>,
    pub profile_name: String,
    pub draft: EmbedderDraft,
    pub endpoint: String,
    pub dimensions: String,
    pub azure_deployment: String,
    pub azure_api_version: String,
}

#[allow(dead_code)]
impl SavedEmbeddingProfileState {
    pub fn new(profiles: Vec<EmbeddingProfile>) -> Self {
        Self {
            profiles,
            ..Self::default()
        }
    }

    pub fn load(store: &EmbeddingProfileStore) -> Self {
        Self::new(store.list())
    }

    pub fn load_default() -> Self {
        EmbeddingProfileStore::open_default()
            .map(|store| Self::load(&store))
            .unwrap_or_default()
    }

    pub fn selected_profile(&self) -> Option<&EmbeddingProfile> {
        let id = self.selected_profile_id.as_deref()?;
        self.profiles.iter().find(|profile| profile.id == id)
    }

    /// Dropdown row index: `0` is "Custom / Ad-hoc", `1..=len` maps to
    /// `self.profiles[row - 1]`.
    pub fn selected_dropdown_index(&self) -> usize {
        self.selected_profile_id
            .as_deref()
            .and_then(|id| self.profiles.iter().position(|p| p.id == id))
            .map(|idx| idx + 1)
            .unwrap_or(0)
    }

    /// Select a dropdown row (`0` = Custom / Ad-hoc, `i > 0` = saved profile).
    pub fn select_by_index(&mut self, index: usize) {
        if index == 0 {
            self.selected_profile_id = None;
            return;
        }
        let Some(profile) = self.profiles.get(index - 1).cloned() else {
            return;
        };
        self.apply_profile(&profile);
    }

    pub fn select_by_id(&mut self, id: Option<&str>) {
        match id {
            None => {
                self.selected_profile_id = None;
            }
            Some(target) => {
                if let Some(profile) = self.profiles.iter().find(|p| p.id == target).cloned() {
                    self.apply_profile(&profile);
                }
            }
        }
    }

    fn apply_profile(&mut self, profile: &EmbeddingProfile) {
        self.selected_profile_id = Some(profile.id.clone());
        self.profile_name = profile.name.clone();
        self.draft.kind = EmbedderKind::from_provider_kind(profile.provider);
        self.draft.model_name = profile.model.clone();
        self.endpoint = profile.endpoint.clone();
        self.dimensions = profile
            .dimensions
            .map(|d| d.to_string())
            .unwrap_or_default();
        self.azure_deployment = profile.azure_deployment.clone().unwrap_or_default();
        self.azure_api_version = profile.azure_api_version.clone().unwrap_or_default();
    }

    /// Save the current draft as a new or updated profile in `store`.
    /// Metadata goes to JSON; `api_key` goes exclusively to `sqlly-keyring`.
    pub fn save_to_store(
        &mut self,
        store: &EmbeddingProfileStore,
        api_key: Option<&str>,
    ) -> Result<EmbeddingProfile, ProfileDraftError> {
        let provider = self
            .draft
            .kind
            .to_provider_kind()
            .ok_or(ProfileDraftError::ProviderRequired)?;
        let name = self.profile_name.trim().to_owned();
        if name.is_empty() {
            return Err(ProfileDraftError::NameRequired);
        }
        let dimensions = if self.dimensions.trim().is_empty() {
            None
        } else {
            match self.dimensions.trim().parse::<usize>() {
                Ok(v) if v > 0 => Some(v),
                _ => return Err(ProfileDraftError::InvalidDimensions),
            }
        };
        let mut profile = EmbeddingProfile::from_preset(provider, name);
        if let Some(existing_id) = &self.selected_profile_id {
            profile.id = existing_id.clone();
        }
        if !self.endpoint.trim().is_empty() {
            profile.endpoint = self.endpoint.trim().to_owned();
        }
        if !self.draft.model_name.trim().is_empty() {
            profile.model = self.draft.model_name.trim().to_owned();
        }
        profile.dimensions = dimensions;
        if !self.azure_deployment.trim().is_empty() {
            profile.azure_deployment = Some(self.azure_deployment.trim().to_owned());
        }
        if !self.azure_api_version.trim().is_empty() {
            profile.azure_api_version = Some(self.azure_api_version.trim().to_owned());
        }
        let saved = store
            .save(profile, api_key)
            .map_err(|error| ProfileDraftError::Store(error.to_string()))?;
        self.profiles = store.list();
        self.apply_profile(&saved);
        Ok(saved)
    }

    /// Delete the currently selected saved profile and its keyring secret.
    pub fn delete_selected(
        &mut self,
        store: &EmbeddingProfileStore,
    ) -> Result<bool, ProfileDraftError> {
        let Some(profile_id) = self.selected_profile_id.clone() else {
            return Ok(false);
        };
        let deleted = store
            .delete(&profile_id)
            .map_err(|error| ProfileDraftError::Store(error.to_string()))?;
        self.profiles = store.list();
        self.selected_profile_id = None;
        Ok(deleted)
    }

    /// Resolve the current selection into [`EmbedderSettings`] for "Embed and
    /// search". When a saved profile is selected, its `profile_id` is attached
    /// so the backend resolves the API key from the OS keyring.
    pub fn resolve_embedder_settings(
        &self,
        target_dimensions: usize,
    ) -> Result<EmbedderSettings, EmbedderIssue> {
        let endpoint_override =
            (!self.endpoint.trim().is_empty()).then(|| self.endpoint.trim().to_owned());
        self.draft.resolve_adhoc_with_profile(
            target_dimensions,
            self.selected_profile_id.clone(),
            endpoint_override,
        )
    }

    /// Resolve the current selection (plus its keyring API key when a saved
    /// profile is selected) into a [`ResolvedEmbedderConfig`].
    pub fn resolve_embedder_config(
        &self,
        store: &EmbeddingProfileStore,
    ) -> Result<ResolvedEmbedderConfig, ProfileDraftError> {
        if let Some(profile_id) = self.selected_profile_id.as_deref() {
            return store
                .resolve_embedder_config(profile_id)
                .map_err(|error| ProfileDraftError::Store(error.to_string()));
        }
        let provider = self
            .draft
            .kind
            .to_provider_kind()
            .ok_or(ProfileDraftError::ProviderRequired)?;
        let mut profile = EmbeddingProfile::from_preset(provider, "adhoc");
        if !self.endpoint.trim().is_empty() {
            profile.endpoint = self.endpoint.trim().to_owned();
        }
        if !self.draft.model_name.trim().is_empty() {
            profile.model = self.draft.model_name.trim().to_owned();
        }
        if !self.dimensions.trim().is_empty() {
            let dims = self
                .dimensions
                .trim()
                .parse::<usize>()
                .ok()
                .filter(|v| *v > 0)
                .ok_or(ProfileDraftError::InvalidDimensions)?;
            profile.dimensions = Some(dims);
        }
        if !self.azure_deployment.trim().is_empty() {
            profile.azure_deployment = Some(self.azure_deployment.trim().to_owned());
        }
        if !self.azure_api_version.trim().is_empty() {
            profile.azure_api_version = Some(self.azure_api_version.trim().to_owned());
        }
        Ok(profile.to_resolved_embedder_config(None))
    }
}

#[cfg(test)]
mod tests {
    use sqlly_retrieval::{EmbeddingSpaceId, Modality, ModelId, VectorNormalization};

    use super::*;

    fn model(provider: &str, model_id: &str) -> ModelRef {
        ModelRef::new(
            ModelId::from(format!("{model_id}:v1")),
            provider,
            model_id,
            "v1",
            Modality::Text,
            4,
            VectorNormalization::Unknown,
            EmbeddingSpaceId::from("space"),
        )
    }

    #[test]
    fn a_recorded_local_or_openai_model_embeds_questions_with_that_model() {
        let settings = question_embedder(&model("ollama:nomic", "nomic"), false).unwrap();
        assert_eq!(settings.kind, EmbedderKind::Ollama);
        assert_eq!(settings.model.provider_model_id, "nomic");
        assert!(!settings.network_opt_in);
        let settings = question_embedder(&model("mlx:bge", "bge"), true).unwrap();
        assert_eq!(settings.kind, EmbedderKind::Mlx);
        assert!(settings.network_opt_in);
        let settings =
            question_embedder(&model("openai:text-embedding-3", "text-embedding-3"), true).unwrap();
        assert_eq!(settings.kind, EmbedderKind::OpenAi);
        assert_eq!(settings.model.provider_model_id, "text-embedding-3");
        assert!(settings.network_opt_in);
    }

    #[test]
    fn adhoc_embedder_resolves_for_tables_without_recorded_metadata() {
        let draft = EmbedderDraft {
            kind: EmbedderKind::OpenAi,
            model_name: "text-embedding-3-small".into(),
            network_opt_in: true,
        };
        let settings = draft.resolve_adhoc(1536).expect("adhoc resolves");
        assert_eq!(settings.kind, EmbedderKind::OpenAi);
        assert_eq!(settings.model.provider, "openai:text-embedding-3-small");
        assert_eq!(settings.model.dimensions, 1536);
        assert!(settings.network_opt_in);
    }

    #[test]
    fn unknown_or_inconsistent_models_are_refused_with_the_reason() {
        assert_eq!(
            question_embedder(&model("precomputed", "unverified"), false),
            Err(QuestionBlocker::NoRecordedModel)
        );
        assert_eq!(
            question_embedder(&model("cohere:embed-v3", "embed-v3"), false),
            Err(QuestionBlocker::UnsupportedProvider(
                "cohere:embed-v3".into()
            ))
        );
        let voyage = question_embedder(&model("voyage:voyage-3", "voyage-3"), true).unwrap();
        assert_eq!(voyage.kind, EmbedderKind::Voyage);
        assert_eq!(
            question_embedder(&model("clip", "clip"), false),
            Err(QuestionBlocker::UnsupportedProvider("clip".into()))
        );
        assert!(matches!(
            question_embedder(&model("ollama:a", "b"), false),
            Err(QuestionBlocker::Inconsistent(_))
        ));
    }

    fn temp_store() -> (
        tempfile::TempDir,
        EmbeddingProfileStore,
        std::sync::Arc<sqlly_services::embedding_profiles::FakeSecretStore>,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let secrets =
            std::sync::Arc::new(sqlly_services::embedding_profiles::FakeSecretStore::new());
        let store = EmbeddingProfileStore::open(
            dir.path().join("embedding-profiles.json"),
            secrets.clone(),
        )
        .expect("open store");
        (dir, store, secrets)
    }

    #[test]
    fn saved_profile_save_select_resolve_and_delete_round_trip() {
        let (_dir, store, secrets) = temp_store();
        let mut state = SavedEmbeddingProfileState::load(&store);
        assert_eq!(state.selected_dropdown_index(), 0);
        assert!(state.selected_profile().is_none());

        // Validation guards before saving
        assert_eq!(
            state.save_to_store(&store, Some("sk-secret")),
            Err(ProfileDraftError::ProviderRequired)
        );
        state.draft.kind = EmbedderKind::OpenAi;
        assert_eq!(
            state.save_to_store(&store, Some("sk-secret")),
            Err(ProfileDraftError::NameRequired)
        );
        state.profile_name = "Work OpenAI".into();
        state.dimensions = "0".into();
        assert_eq!(
            state.save_to_store(&store, Some("sk-secret")),
            Err(ProfileDraftError::InvalidDimensions)
        );

        // Save valid profile with API key stored exclusively in keyring
        state.draft.model_name = "text-embedding-3-small".into();
        state.draft.network_opt_in = true;
        state.endpoint = "https://api.openai.com/v1".into();
        state.dimensions = "1536".into();
        let saved = state
            .save_to_store(&store, Some("sk-super-secret-key"))
            .expect("save profile");
        assert!(saved.has_api_key);
        assert_eq!(state.profiles.len(), 1);
        assert_eq!(
            state.selected_profile_id.as_deref(),
            Some(saved.id.as_str())
        );
        assert_eq!(state.selected_dropdown_index(), 1);

        // Verify JSON file never contains the API key
        let json = std::fs::read_to_string(store.path()).expect("read json");
        assert!(!json.contains("sk-super-secret-key"));
        assert!(
            secrets.contains(&sqlly_services::embedding_profiles::secret_account_key(
                &saved.id
            ))
        );

        // Switch back to Custom / Ad-hoc (index 0) and then re-select profile (index 1)
        state.select_by_index(0);
        assert_eq!(state.selected_profile_id, None);
        assert_eq!(state.selected_dropdown_index(), 0);

        state.draft.kind = EmbedderKind::Ollama;
        state.draft.model_name = "nomic-embed-text".into();
        state.select_by_index(1);
        assert_eq!(
            state.selected_profile_id.as_deref(),
            Some(saved.id.as_str())
        );
        assert_eq!(state.draft.kind, EmbedderKind::OpenAi);
        assert_eq!(state.draft.model_name, "text-embedding-3-small");
        assert_eq!(state.dimensions, "1536");

        // Resolve into EmbedderSettings and ResolvedEmbedderConfig (with keyring key)
        let settings = state
            .resolve_embedder_settings(1536)
            .expect("resolve settings");
        assert_eq!(settings.profile_id.as_deref(), Some(saved.id.as_str()));
        assert_eq!(settings.model.provider, "openai:text-embedding-3-small");
        assert_eq!(settings.model.dimensions, 1536);

        let resolved = state
            .resolve_embedder_config(&store)
            .expect("resolve config");
        assert_eq!(resolved.model(), "text-embedding-3-small");
        assert_eq!(resolved.base_url(), "https://api.openai.com/v1");

        // Delete removes both metadata and keyring secret
        assert!(state.delete_selected(&store).expect("delete"));
        assert!(state.profiles.is_empty());
        assert_eq!(state.selected_profile_id, None);
        assert_eq!(state.selected_dropdown_index(), 0);
        assert!(
            !secrets.contains(&sqlly_services::embedding_profiles::secret_account_key(
                &saved.id
            ))
        );
        assert!(!state.delete_selected(&store).expect("delete when none"));
    }

    #[test]
    fn updating_existing_profile_preserves_id_and_supports_azure_voyage_vllm() {
        let (_dir, store, _secrets) = temp_store();
        let mut state = SavedEmbeddingProfileState::load(&store);
        state.draft.kind = EmbedderKind::AzureOpenAi;
        state.profile_name = "Azure Prod".into();
        state.endpoint = "https://my-resource.openai.azure.com".into();
        state.draft.model_name = "text-embedding-3-large".into();
        state.azure_deployment = "embed-prod".into();
        state.azure_api_version = "2024-02-01".into();
        let first = state
            .save_to_store(&store, Some("azure-key-1"))
            .expect("save azure");

        // Update name without re-entering API key (None keeps existing secret)
        state.profile_name = "Azure Prod v2".into();
        let updated = state.save_to_store(&store, None).expect("update azure");
        assert_eq!(updated.id, first.id);
        assert_eq!(updated.name, "Azure Prod v2");
        assert!(updated.has_api_key);
        assert_eq!(
            store
                .resolve_secret(&updated.id)
                .expect("secret")
                .as_deref(),
            Some("azure-key-1")
        );

        // Selecting by id works across multiple profiles
        state.select_by_index(0);
        state.draft.kind = EmbedderKind::Voyage;
        state.profile_name = "Voyage".into();
        state.endpoint = "https://api.voyageai.com/v1".into();
        state.draft.model_name = "voyage-3".into();
        let voyage = state
            .save_to_store(&store, Some("voyage-key"))
            .expect("save voyage");
        assert_eq!(state.profiles.len(), 2);

        state.select_by_id(Some(&first.id));
        assert_eq!(state.draft.kind, EmbedderKind::AzureOpenAi);
        assert_eq!(state.azure_deployment, "embed-prod");
        state.select_by_id(Some(&voyage.id));
        assert_eq!(state.draft.kind, EmbedderKind::Voyage);
    }
}
