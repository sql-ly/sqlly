//! Query inputs shared by Search Lab and Retrieval Detective: how a text or
//! row query becomes a vector (spec 6.7), and the explicitly configured query
//! embedding provider that must match the frozen query model.

use sqlly_retrieval::{ModelRef, SearchMode};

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

/// A configured query embedding provider. Only local runtimes SQLLY already
/// supports for ingestion are offered; the offline fixture is test-only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbedderKind {
    None,
    Ollama,
    Mlx,
}

impl EmbedderKind {
    pub const ALL: [Self; 3] = [Self::None, Self::Ollama, Self::Mlx];

    pub fn from_index(index: usize) -> Option<Self> {
        Self::ALL.get(index).copied()
    }

    pub fn index(self) -> usize {
        match self {
            Self::None => 0,
            Self::Ollama => 1,
            Self::Mlx => 2,
        }
    }

    /// The prefix `sqlly_ai` providers put in front of the model name in
    /// their provider ID (`ollama:<model>`).
    pub fn provider_prefix(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Ollama => Some("ollama"),
            Self::Mlx => Some("mlx"),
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
    fn a_recorded_local_model_embeds_questions_with_that_model() {
        let settings = question_embedder(&model("ollama:nomic", "nomic"), false).unwrap();
        assert_eq!(settings.kind, EmbedderKind::Ollama);
        assert_eq!(settings.model.provider_model_id, "nomic");
        assert!(!settings.network_opt_in);
        let settings = question_embedder(&model("mlx:bge", "bge"), true).unwrap();
        assert_eq!(settings.kind, EmbedderKind::Mlx);
        assert!(settings.network_opt_in);
    }

    #[test]
    fn unknown_or_inconsistent_models_are_refused_with_the_reason() {
        assert_eq!(
            question_embedder(&model("precomputed", "unverified"), false),
            Err(QuestionBlocker::NoRecordedModel)
        );
        assert_eq!(
            question_embedder(&model("openai:text-embedding-3", "text-embedding-3"), false),
            Err(QuestionBlocker::UnsupportedProvider(
                "openai:text-embedding-3".into()
            ))
        );
        assert_eq!(
            question_embedder(&model("clip", "clip"), false),
            Err(QuestionBlocker::UnsupportedProvider("clip".into()))
        );
        assert!(matches!(
            question_embedder(&model("ollama:a", "b"), false),
            Err(QuestionBlocker::Inconsistent(_))
        ));
    }
}
