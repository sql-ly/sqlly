//! Fill-in-the-middle (FIM) inline completion engine, preferences, caching,
//! sanitization, and local + cloud HTTP transports.
//!
//! Supports both:
//! - **Local / offline models** via Ollama (`/api/generate`, with native FIM
//!   suffix or explicit `raw: true` FIM sentinel tokens) plus one-click daemon
//!   start, streaming model download (`/api/pull`), and live latency
//!   benchmarking.
//! - **Cloud & self-hosted OpenAI/Anthropic/Gemini-compatible endpoints**
//!   through SQLly's existing `ProviderProfile` catalog (`cloud_ai.rs`), with
//!   API keys read exclusively from the OS keyring.
//!
//! **Off by default:** `FimPreferences::default().enabled` is `false` and
//! `enable_for_new_queries` is `false`. When disabled, no timers, hardware
//! probes, or network calls occur.

use sqlly_ai::catalog::WrittenLanguage;
use std::collections::{HashMap, VecDeque};

use serde::{Deserialize, Serialize};
#[cfg(not(target_arch = "wasm32"))]
use sqlly_ai::outbound::{Client, Feature, error_text, send_to_model};

use crate::cloud_ai::{ProviderKind, ProviderProfile};

/// Where FIM completion requests are sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FimBackend {
    /// Local Ollama daemon (default; nothing leaves the machine).
    #[default]
    LocalOllama,
    /// Any configured provider profile from Settings → AI → Providers (cloud
    /// or self-hosted OpenAI/Anthropic/Gemini-compatible server).
    CloudProfile,
}

impl FimBackend {
    pub fn display_name(self) -> String {
        match self {
            Self::LocalOllama => crate::localization::text("settings.ai.fim.backend_local_ollama"),
            Self::CloudProfile => {
                crate::localization::text("settings.ai.fim.backend_cloud_profile")
            }
        }
    }

    pub fn all() -> &'static [FimBackend] {
        &[FimBackend::LocalOllama, FimBackend::CloudProfile]
    }
}

/// How cloud/OpenAI-compatible providers are called for FIM completions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CloudFimMode {
    /// Automatically pick the best wire format for the selected provider
    /// (DeepSeek `/beta/completions` FIM, OpenAI chat FIM, Anthropic messages,
    /// Gemini generateContent).
    #[default]
    Auto,
    /// Force `/chat/completions` (or provider's chat API) with a strict FIM
    /// prompt — works with virtually every cloud model.
    ChatCompletions,
    /// Force OpenAI-compatible `/completions` with `prompt` + `suffix` fields
    /// (ideal for vLLM, llama.cpp server, LM Studio, DeepSeek beta, Codestral).
    NativeCompletions,
}

impl CloudFimMode {
    pub fn display_name(self) -> String {
        match self {
            Self::Auto => crate::localization::text("settings.ai.fim.cloud_mode_auto"),
            Self::ChatCompletions => crate::localization::text("settings.ai.fim.cloud_mode_chat"),
            Self::NativeCompletions => {
                crate::localization::text("settings.ai.fim.cloud_mode_native")
            }
        }
    }

    pub fn all() -> &'static [CloudFimMode] {
        &[
            CloudFimMode::Auto,
            CloudFimMode::ChatCompletions,
            CloudFimMode::NativeCompletions,
        ]
    }
}

/// Which on-device Ollama model produces the completions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FimAiModel {
    Qwen25Coder05B,
    Qwen25Coder15BBase,
    DeepSeekCoder13B,
    Qwen25Coder3BBase,
    StarCoder2_3B,
    Qwen25Coder7B,
    Qwen25Coder14B,
    /// User-supplied Ollama model tag (from `FimPreferences::custom_model_name`).
    Custom,
}

impl FimAiModel {
    pub fn display_name(self) -> &'static str {
        match self {
            FimAiModel::Qwen25Coder05B => "Qwen2.5-Coder-0.5B (Ultra-fast)",
            FimAiModel::Qwen25Coder15BBase => "Qwen2.5-Coder-1.5B Base",
            FimAiModel::DeepSeekCoder13B => "DeepSeek-Coder-1.3B Base",
            FimAiModel::Qwen25Coder3BBase => "Qwen2.5-Coder-3B Base",
            FimAiModel::StarCoder2_3B => "StarCoder2-3B",
            FimAiModel::Qwen25Coder7B => "Qwen2.5-Coder-7B",
            FimAiModel::Qwen25Coder14B => "Qwen2.5-Coder-14B",
            FimAiModel::Custom => "Custom Ollama model tag",
        }
    }

    pub fn ollama_model_name(self) -> &'static str {
        match self {
            FimAiModel::Qwen25Coder05B => "qwen2.5-coder:0.5b",
            FimAiModel::Qwen25Coder15BBase => "qwen2.5-coder:1.5b",
            FimAiModel::DeepSeekCoder13B => "deepseek-coder:1.3b-base",
            FimAiModel::Qwen25Coder3BBase => "qwen2.5-coder:3b",
            FimAiModel::StarCoder2_3B => "starcoder2:3b",
            FimAiModel::Qwen25Coder7B => "qwen2.5-coder:7b",
            FimAiModel::Qwen25Coder14B => "qwen2.5-coder:14b",
            FimAiModel::Custom => "",
        }
    }

    pub fn default_format(self) -> FimPromptFormat {
        match self {
            FimAiModel::DeepSeekCoder13B => FimPromptFormat::DeepSeek,
            FimAiModel::StarCoder2_3B => FimPromptFormat::StarCoder,
            _ => FimPromptFormat::Qwen,
        }
    }

    pub fn all() -> &'static [FimAiModel] {
        &[
            FimAiModel::Qwen25Coder05B,
            FimAiModel::Qwen25Coder15BBase,
            FimAiModel::DeepSeekCoder13B,
            FimAiModel::Qwen25Coder3BBase,
            FimAiModel::StarCoder2_3B,
            FimAiModel::Qwen25Coder7B,
            FimAiModel::Qwen25Coder14B,
            FimAiModel::Custom,
        ]
    }
}

/// The token set / structural flavor a model expects for FIM prompts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FimPromptFormat {
    /// Derive the format from the selected model's `default_format`.
    Auto,
    Qwen,
    DeepSeek,
    CodeLlama,
    StarCoder,
    /// Use the tokens embedded directly in the user's `pattern_template`.
    Custom,
}

impl FimPromptFormat {
    pub fn display_name(self) -> String {
        match self {
            FimPromptFormat::Auto => crate::localization::text("settings.ai.fim.auto_match_model"),
            FimPromptFormat::Qwen => "Qwen2.5-Coder".to_string(),
            FimPromptFormat::DeepSeek => "DeepSeek-Coder".to_string(),
            FimPromptFormat::CodeLlama => "Code Llama".to_string(),
            FimPromptFormat::StarCoder => "StarCoder".to_string(),
            FimPromptFormat::Custom => {
                crate::localization::text("settings.ai.fim.custom_tokens_pattern")
            }
        }
    }

    pub fn all() -> &'static [FimPromptFormat] {
        &[
            FimPromptFormat::Auto,
            FimPromptFormat::Qwen,
            FimPromptFormat::DeepSeek,
            FimPromptFormat::CodeLlama,
            FimPromptFormat::StarCoder,
            FimPromptFormat::Custom,
        ]
    }

    /// The concrete control tokens for this format. `Auto` resolves through
    /// the supplied model; `Custom` returns empty tokens (the pattern carries
    /// the literal tokens itself).
    pub fn tokens(self, model: FimAiModel) -> FimModelTokens {
        match self {
            FimPromptFormat::Auto => model.default_format().tokens(model),
            FimPromptFormat::Qwen => FimModelTokens {
                prefix: "<|fim_prefix|>",
                suffix: "<|fim_suffix|>",
                middle: "<|fim_middle|>",
            },
            FimPromptFormat::DeepSeek => FimModelTokens {
                prefix: "<\u{ff5c}fim\u{2581}begin\u{ff5c}>",
                suffix: "<\u{ff5c}fim\u{2581}hole\u{ff5c}>",
                middle: "<\u{ff5c}fim\u{2581}end\u{ff5c}>",
            },
            FimPromptFormat::CodeLlama => FimModelTokens {
                prefix: "<PRE>",
                suffix: "<SUF>",
                middle: "<MID>",
            },
            FimPromptFormat::StarCoder => FimModelTokens {
                prefix: "<fim_prefix>",
                suffix: "<fim_suffix>",
                middle: "<fim_middle>",
            },
            FimPromptFormat::Custom => FimModelTokens {
                prefix: "",
                suffix: "",
                middle: "",
            },
        }
    }
}

/// The concrete sentinel tokens a given model uses to delimit the FIM prompt
/// sections.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FimModelTokens {
    pub prefix: &'static str,
    pub suffix: &'static str,
    pub middle: &'static str,
}

/// App-unique placeholders the user types into the FIM pattern template.
pub mod placeholder {
    pub const PREFIX: &str = "{{PREFIX}}";
    pub const SUFFIX: &str = "{{SUFFIX}}";
    pub const MIDDLE: &str = "{{MIDDLE}}";
    pub const PREFIX_TEXT: &str = "{{prefix_text}}";
    pub const SUFFIX_TEXT: &str = "{{suffix_text}}";
    #[allow(dead_code)]
    pub const ALL: &[&str] = &[PREFIX, SUFFIX, MIDDLE, PREFIX_TEXT, SUFFIX_TEXT];
}

/// What causes an inline completion request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FimTriggerKind {
    Automatic,
    Manual,
}

impl FimTriggerKind {
    pub fn display_name(self) -> String {
        match self {
            FimTriggerKind::Automatic => {
                crate::localization::text("settings.ai.fim.automatically_as_type")
            }
            FimTriggerKind::Manual => crate::localization::text("settings.ai.fim.only_i_press_key"),
        }
    }
}

/// Rough chars-per-token ratio for the lightweight token estimator.
pub const CHARS_PER_TOKEN_ESTIMATE: usize = 4;

/// Default FIM pattern template, expressed with app-unique placeholders.
pub fn default_pattern_template() -> String {
    format!(
        "{}{}{}{}{}",
        placeholder::PREFIX,
        placeholder::PREFIX_TEXT,
        placeholder::SUFFIX,
        placeholder::SUFFIX_TEXT,
        placeholder::MIDDLE
    )
}

/// Default extra stop sequences (a blank line ends a logical block).
pub const DEFAULT_STOP_SEQUENCES: &[&str] = &["\n\n"];

/// The default system prompt sent to the FIM model.
pub const DEFAULT_SYSTEM_PROMPT: &str = "You are an inline code completion engine for SQL. Complete the SQL between the prefix and suffix. Output only the completion text \u{2014} no explanations, no markdown fences, no backticks unless they are part of the SQL syntax. Match the surrounding style and indentation.";

/// All user-configurable parameters for FIM inline completion.
///
/// `#[serde(default)]` is struct-level on purpose: every field must survive a
/// prefs file written before that field existed, and `Default` (below) is the
/// single source for those values — the same one the preset-less first run uses.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct FimPreferences {
    /// Master switch — **off by default**. When `false`, FIM does zero work.
    pub enabled: bool,
    /// Opt newly opened query tabs into FIM automatically (off by default).
    pub enable_for_new_queries: bool,
    /// Where completion requests go (`LocalOllama` or `CloudProfile`).
    pub backend: FimBackend,
    /// Selected local Ollama model preset (or `Custom`).
    pub model: FimAiModel,
    /// Custom Ollama tag used when `model == FimAiModel::Custom`.
    pub custom_model_name: String,
    /// Optional explicit Ollama base URL override (empty = auto from env / localhost:11434).
    pub ollama_base_url: String,
    /// When `true` and `fim_format == Auto`, send Ollama's native `suffix` JSON
    /// field instead of `raw: true` with explicit sentinel tokens.
    pub use_native_ollama_suffix: bool,
    /// Selected `ProviderProfile::id` from `ai-profiles.json` when
    /// `backend == FimBackend::CloudProfile`.
    pub cloud_profile_id: Option<String>,
    /// Optional model override for the chosen cloud profile (empty = use profile's model).
    pub cloud_model_override: String,
    /// Wire mode for cloud/OpenAI-compatible FIM (`Auto`, `ChatCompletions`, `NativeCompletions`).
    pub cloud_fim_mode: CloudFimMode,
    /// Inject compact dialect + referenced table/column context into local FIM prompts.
    pub include_schema_context: bool,
    /// Explicit privacy guard: allow sending schema context to remote cloud profiles
    /// (off by default; local profiles ignore this guard).
    pub send_schema_to_cloud: bool,
    /// Token budget reserved for compact schema comments prepended to the prefix.
    pub schema_context_max_tokens: usize,
    /// FIM sentinel token format.
    pub fim_format: FimPromptFormat,
    /// Automatic (debounced while typing) or Manual (`Alt+\` only).
    pub trigger_kind: FimTriggerKind,
    /// Debounce delay in seconds before firing an automatic completion request.
    pub generation_delay_secs: f64,
    /// Suppress automatic completion when the current line ends with any of these tokens.
    pub disable_on_tokens: Vec<String>,
    /// System prompt (used by chat-FIM and non-raw Ollama requests).
    pub system_prompt: String,
    /// FIM prompt template with `{{PREFIX}}`, `{{prefix_text}}`, `{{SUFFIX}}`, `{{suffix_text}}`, `{{MIDDLE}}`.
    pub pattern_template: String,
    /// Strip leading indentation from the first line of the suffix.
    pub trim_leading_whitespace: bool,
    /// Total prompt + completion token budget.
    pub max_context_tokens: usize,
    /// Fraction (0.0..=1.0) of the usable context window allocated to the suffix.
    pub suffix_percent: f64,
    /// Sampling temperature (low values like 0.0–0.2 produce deterministic SQL).
    pub temperature: f64,
    /// Maximum tokens generated per suggestion.
    pub max_new_tokens: usize,
    /// Extra stop sequences appended after the format's structural tokens.
    pub stop_sequences: Vec<String>,
    /// Stop at the first newline for single-line inline completions.
    pub stop_on_newline: bool,
    /// Cap multi-line ghost text to at most this many lines (`0` = unlimited).
    pub max_suggestion_lines: usize,
    /// HTTP timeout per FIM request in seconds.
    pub request_timeout_secs: u64,
    /// Cache recent `(prefix, suffix) -> completion` results in memory.
    pub enable_cache: bool,
}

impl Default for FimPreferences {
    fn default() -> Self {
        Self {
            enabled: false,
            enable_for_new_queries: false,
            backend: FimBackend::LocalOllama,
            model: FimAiModel::Qwen25Coder15BBase,
            custom_model_name: String::new(),
            ollama_base_url: String::new(),
            use_native_ollama_suffix: false,
            cloud_profile_id: None,
            cloud_model_override: String::new(),
            cloud_fim_mode: CloudFimMode::Auto,
            include_schema_context: true,
            send_schema_to_cloud: false,
            schema_context_max_tokens: 512,
            fim_format: FimPromptFormat::Auto,
            trigger_kind: FimTriggerKind::Automatic,
            generation_delay_secs: 0.3,
            disable_on_tokens: vec![
                "--".to_string(),
                "//".to_string(),
                "#".to_string(),
                "/*".to_string(),
                "\"".to_string(),
                "'".to_string(),
                "`".to_string(),
            ],
            system_prompt: DEFAULT_SYSTEM_PROMPT.to_string(),
            pattern_template: default_pattern_template(),
            trim_leading_whitespace: false,
            max_context_tokens: 4096,
            suffix_percent: 0.25,
            temperature: 0.1,
            max_new_tokens: 256,
            stop_sequences: DEFAULT_STOP_SEQUENCES
                .iter()
                .map(|s| s.to_string())
                .collect(),
            stop_on_newline: false,
            max_suggestion_lines: 8,
            request_timeout_secs: 15,
            enable_cache: true,
        }
    }
}

impl FimPreferences {
    /// Load/save live here rather than in `preferences.rs` so they stay next
    /// to the struct and its `Default`, which is the serde default source.
    pub fn load() -> Self {
        #[cfg(target_arch = "wasm32")]
        return crate::host_storage::load_text(crate::host_storage::StorageArea::Data, "fim.json")
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        #[cfg(not(target_arch = "wasm32"))]
        {
            let path = crate::preferences::fim_path();
            match std::fs::read(&path) {
                Ok(data) => serde_json::from_slice(&data).unwrap_or_default(),
                Err(_) => Self::default(),
            }
        }
    }

    pub fn save(&self) {
        #[cfg(target_arch = "wasm32")]
        {
            if let Ok(text) = crate::config_version::to_string_pretty(self) {
                let _ = crate::host_storage::store_text(
                    crate::host_storage::StorageArea::Data,
                    "fim.json",
                    &text,
                );
            }
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let path = crate::preferences::fim_path();
            if let Ok(data) = crate::config_version::to_vec_pretty(self) {
                let _ = std::fs::write(path, data);
            }
        }
    }

    /// Resolve the active Ollama model tag (handles `FimAiModel::Custom`).
    pub fn effective_ollama_model(&self) -> String {
        match self.model {
            FimAiModel::Custom => self.custom_model_name.trim().to_string(),
            preset => preset.ollama_model_name().to_string(),
        }
    }

    /// Resolve the effective Ollama base URL: explicit user override if set,
    /// otherwise `SQLLY_OLLAMA_BASE_URL` / `OLLAMA_HOST` / `http://127.0.0.1:11434`.
    pub fn effective_ollama_base_url(&self) -> String {
        let trimmed = self.ollama_base_url.trim();
        if !trimmed.is_empty() {
            trimmed.trim_end_matches('/').to_string()
        } else {
            crate::query_ai_summary::local_runtime_base_url()
        }
    }

    /// Whether schema context may be included for the given target.
    /// Local backends follow `include_schema_context`; remote cloud endpoints
    /// additionally require explicit opt-in via `send_schema_to_cloud`.
    pub fn may_send_schema(&self, target_is_remote_cloud: bool) -> bool {
        if !self.include_schema_context || self.schema_context_max_tokens == 0 {
            return false;
        }
        if target_is_remote_cloud {
            self.send_schema_to_cloud
        } else {
            true
        }
    }

    /// Lightweight token estimate for a string (chars / 4, min 1 for non-empty).
    pub fn estimated_token_count(text: &str) -> usize {
        if text.is_empty() {
            0
        } else {
            std::cmp::max(1, text.chars().count() / CHARS_PER_TOKEN_ESTIMATE)
        }
    }

    /// The character budgets for prefix and suffix derived from the token
    /// window. `max_new_tokens` is reserved out of `max_context_tokens` first,
    /// then the remainder is split by `suffix_percent` (suffix) / remainder
    /// (prefix). Returns character counts.
    pub fn context_character_budgets(&self) -> (usize, usize) {
        let usable = self.max_context_tokens.saturating_sub(self.max_new_tokens);
        let clamped_suffix = self.suffix_percent.clamp(0.0, 1.0);
        let suffix_tokens = (usable as f64 * clamped_suffix) as usize;
        let prefix_tokens = usable.saturating_sub(suffix_tokens);
        (
            prefix_tokens * CHARS_PER_TOKEN_ESTIMATE,
            suffix_tokens * CHARS_PER_TOKEN_ESTIMATE,
        )
    }

    /// The active control tokens, resolving `.auto`/model.
    pub fn resolved_tokens(&self) -> FimModelTokens {
        self.fim_format.tokens(self.model)
    }

    /// Truncates prefix to the trailing `limit` chars (keeps text nearest the
    /// cursor). A non-positive limit means "no limit".
    pub fn clamp_prefix(text: &str, limit: usize) -> String {
        if limit > 0 && text.chars().count() > limit {
            text.chars()
                .rev()
                .take(limit)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect()
        } else {
            text.to_string()
        }
    }

    /// Truncates suffix to the leading `limit` chars.
    pub fn clamp_suffix(text: &str, limit: usize) -> String {
        if limit > 0 && text.chars().count() > limit {
            text.chars().take(limit).collect()
        } else {
            text.to_string()
        }
    }

    /// Strips the leading whitespace from the first line of the suffix.
    fn strip_leading_indentation(text: &str) -> String {
        match text.find(|c: char| c != ' ' && c != '\t') {
            Some(idx) => text[idx..].to_string(),
            None => text.to_string(),
        }
    }

    /// Prepare `(clamped_prefix, clamped_suffix)`, optionally prepending a
    /// bounded SQL-comment schema header to the prefix.
    pub fn prepare_prefix_suffix(
        &self,
        prefix: &str,
        suffix: &str,
        schema_context: Option<&str>,
    ) -> (String, String) {
        let (prefix_budget, suffix_budget) = self.context_character_budgets();

        let schema_header = match schema_context {
            Some(ctx) if !ctx.trim().is_empty() && self.schema_context_max_tokens > 0 => {
                let schema_char_limit = self.schema_context_max_tokens * CHARS_PER_TOKEN_ESTIMATE;
                let trimmed = Self::clamp_suffix(ctx.trim(), schema_char_limit);
                format!("{trimmed}\n")
            }
            _ => String::new(),
        };

        let remaining_prefix_budget = prefix_budget.saturating_sub(schema_header.chars().count());
        let clamped_prefix = if prefix_budget == 0 {
            String::new()
        } else if schema_header.is_empty() {
            Self::clamp_prefix(prefix, prefix_budget)
        } else {
            format!(
                "{}{}",
                schema_header,
                Self::clamp_prefix(prefix, remaining_prefix_budget.max(64))
            )
        };

        let mut clamped_suffix = if suffix_budget == 0 {
            String::new()
        } else {
            Self::clamp_suffix(suffix, suffix_budget)
        };
        if self.trim_leading_whitespace {
            clamped_suffix = Self::strip_leading_indentation(&clamped_suffix);
        }

        (clamped_prefix, clamped_suffix)
    }

    /// Renders the final model prompt: applies the token-budget context split,
    /// substitutes the app-unique placeholders in the pattern with the active
    /// format's real tokens, and injects the (clamped) text.
    #[allow(dead_code)]
    pub fn render_prompt(&self, prefix: &str, suffix: &str) -> String {
        self.render_prompt_with_schema(prefix, suffix, None)
    }

    /// Like `render_prompt`, with an optional compact schema header prepended
    /// inside the prefix budget.
    pub fn render_prompt_with_schema(
        &self,
        prefix: &str,
        suffix: &str,
        schema_context: Option<&str>,
    ) -> String {
        let (clamped_prefix, clamped_suffix) =
            self.prepare_prefix_suffix(prefix, suffix, schema_context);
        let tokens = self.resolved_tokens();
        let mut rendered = self.pattern_template.clone();
        rendered = rendered.replace(placeholder::PREFIX, tokens.prefix);
        rendered = rendered.replace(placeholder::SUFFIX, tokens.suffix);
        rendered = rendered.replace(placeholder::MIDDLE, tokens.middle);
        rendered = rendered.replace(placeholder::PREFIX_TEXT, &clamped_prefix);
        rendered = rendered.replace(placeholder::SUFFIX_TEXT, &clamped_suffix);
        rendered
    }

    /// The effective stop set: the format's structural control tokens, plus
    /// the user's extra `stop_sequences`, plus an optional trailing newline.
    pub fn effective_stop_sequences(&self) -> Vec<String> {
        let tokens = self.resolved_tokens();
        let mut stops: Vec<String> = [tokens.prefix, tokens.suffix, tokens.middle]
            .into_iter()
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();
        stops.extend(self.stop_sequences.iter().cloned());
        if self.stop_on_newline {
            stops.push("\n".to_string());
        }
        // De-duplicate while preserving order.
        let mut seen = std::collections::HashSet::new();
        stops.retain(|s| seen.insert(s.clone()));
        stops
    }

    /// Whether a freshly created query tab starts with inline autocomplete on.
    /// A tab inherits the global switch, and `enable_for_new_queries` opts new
    /// tabs in even while the global switch is off.
    pub fn seed_new_tab_enabled(&self) -> bool {
        self.enabled || self.enable_for_new_queries
    }

    /// Whether a completion should be suppressed given the text immediately
    /// before the cursor. Matches any `disable_on_tokens` entry that the
    /// prefix ends with (ignoring trailing spaces/tabs on the current line).
    pub fn should_suppress(&self, prefix: &str) -> bool {
        if self.disable_on_tokens.is_empty() {
            return false;
        }
        let current_line = prefix.rsplit('\n').next().unwrap_or(prefix);
        let trimmed = current_line.trim_end_matches([' ', '\t']);
        self.disable_on_tokens
            .iter()
            .any(|tok| !tok.is_empty() && trimmed.ends_with(tok.as_str()))
    }
}

// ---------------------------------------------------------------------------
// Response post-processing: fence stripping, repetition & suffix overlap trim
// ---------------------------------------------------------------------------

/// How many tokens of prefix tail / completion head the repetition scan
/// compares.
const REPETITION_SCAN_TOKENS: usize = 32;

/// Lexes `text` into SQL-ish tokens: runs of `[A-Za-z0-9_]` (lowercased) and
/// single non-whitespace symbol chars, each with its byte range in `text`.
fn lex_repetition_tokens(text: &str) -> Vec<(String, std::ops::Range<usize>)> {
    let mut tokens = Vec::new();
    let mut chars = text.char_indices().peekable();
    while let Some((start, c)) = chars.next() {
        if c.is_whitespace() {
            continue;
        }
        if c.is_alphanumeric() || c == '_' {
            let mut end = start + c.len_utf8();
            while let Some(&(idx, nc)) = chars.peek() {
                if nc.is_alphanumeric() || nc == '_' {
                    end = idx + nc.len_utf8();
                    chars.next();
                } else {
                    break;
                }
            }
            tokens.push((text[start..end].to_lowercase(), start..end));
        } else {
            let end = start + c.len_utf8();
            tokens.push((text[start..end].to_string(), start..end));
        }
    }
    tokens
}

/// Removes the leading portion of `completion` that merely restates the text
/// immediately before the cursor.
pub fn trim_prefix_repetition(prefix: &str, completion: &str) -> String {
    let scan_start = prefix
        .char_indices()
        .rev()
        .nth(REPETITION_SCAN_TOKENS * 24)
        .map(|(idx, _)| idx)
        .unwrap_or(0);
    let mut prefix_tokens = lex_repetition_tokens(&prefix[scan_start..]);
    if prefix_tokens.len() > REPETITION_SCAN_TOKENS {
        prefix_tokens.drain(..prefix_tokens.len() - REPETITION_SCAN_TOKENS);
    }
    let completion_tokens: Vec<_> = lex_repetition_tokens(completion)
        .into_iter()
        .take(REPETITION_SCAN_TOKENS)
        .collect();
    let max_k = prefix_tokens.len().min(completion_tokens.len());
    for k in (2..=max_k).rev() {
        let tail = &prefix_tokens[prefix_tokens.len() - k..];
        let head = &completion_tokens[..k];
        if tail.iter().map(|(t, _)| t).eq(head.iter().map(|(t, _)| t)) {
            let cut = completion_tokens[k - 1].1.end;
            let rest = &completion[cut..];
            return if rest.trim().is_empty() {
                String::new()
            } else {
                rest.to_string()
            };
        }
    }
    completion.to_string()
}

/// Strip leading/trailing markdown code fences (e.g. ```` ```sql ... ``` ````)
/// that chat/instruct models occasionally wrap around completions.
pub fn strip_markdown_fences(text: &str) -> String {
    let trimmed = text.trim();
    if !trimmed.starts_with("```") {
        return text.to_string();
    }
    let after_open = match trimmed.find('\n') {
        Some(idx) => &trimmed[idx + 1..],
        None => return String::new(),
    };
    let body = match after_open.rfind("```") {
        Some(idx) => &after_open[..idx],
        None => after_open,
    };
    body.trim_end_matches(['\r', '\n']).to_string()
}

/// Strip leaked FIM control tokens that a model might emit before stopping.
fn strip_leaked_fim_tokens(text: &str) -> String {
    const LEAKED: &[&str] = &[
        "<|fim_prefix|>",
        "<|fim_suffix|>",
        "<|fim_middle|>",
        "<|endoftext|>",
        "<|file_sep|>",
        "<|eot_id|>",
        "<\u{ff5c}fim\u{2581}begin\u{ff5c}>",
        "<\u{ff5c}fim\u{2581}hole\u{ff5c}>",
        "<\u{ff5c}fim\u{2581}end\u{ff5c}>",
        "<PRE>",
        "<SUF>",
        "<MID>",
        "<EOT>",
        "<fim_prefix>",
        "<fim_suffix>",
        "<fim_middle>",
    ];
    let mut out = text.to_string();
    for tok in LEAKED {
        if let Some(idx) = out.find(tok) {
            out.truncate(idx);
        }
    }
    out
}

/// Trim trailing text from `completion` that duplicates the leading text of
/// `suffix` right after the cursor (at least 3 chars overlap to avoid clipping
/// short punctuation like `)` or `,`).
pub fn trim_suffix_overlap(suffix: &str, completion: &str) -> String {
    let suffix_trimmed = suffix.trim_start_matches([' ', '\t']);
    if suffix_trimmed.len() < 3 || completion.len() < 3 {
        return completion.to_string();
    }
    let suffix_head: String = suffix_trimmed.chars().take(120).collect();
    let comp_chars: Vec<char> = completion.chars().collect();
    let suf_chars: Vec<char> = suffix_head.chars().collect();
    let max_overlap = comp_chars.len().min(suf_chars.len());
    for k in (3..=max_overlap).rev() {
        let comp_tail = &comp_chars[comp_chars.len() - k..];
        let suf_lead = &suf_chars[..k];
        if comp_tail
            .iter()
            .zip(suf_lead.iter())
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
        {
            return comp_chars[..comp_chars.len() - k].iter().collect();
        }
    }
    completion.to_string()
}

/// Full post-processing pipeline applied to every raw model completion before
/// showing ghost text.
pub fn sanitize_fim_completion(prefix: &str, suffix: &str, raw: &str, max_lines: usize) -> String {
    let s = strip_leaked_fim_tokens(raw);
    let s = strip_markdown_fences(&s);
    let s = s.trim_end();
    let s = trim_prefix_repetition(prefix, s);
    let s = trim_suffix_overlap(suffix, &s);
    let s = s.trim_end().to_string();
    if s.trim().is_empty() {
        return String::new();
    }
    if max_lines > 0 {
        let lines: Vec<&str> = s.lines().take(max_lines).collect();
        return lines.join("\n").trim_end().to_string();
    }
    s
}

// ---------------------------------------------------------------------------
// Bounded in-memory LRU cache for FIM completions
// ---------------------------------------------------------------------------

const FIM_CACHE_CAPACITY: usize = 64;

#[derive(Debug, Default)]
pub struct FimCompletionCache {
    order: VecDeque<String>,
    entries: HashMap<String, String>,
}

impl FimCompletionCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn make_key(backend_id: &str, prefix: &str, suffix: &str) -> String {
        let p_tail = FimPreferences::clamp_prefix(prefix, 256);
        let s_head = FimPreferences::clamp_suffix(suffix, 128);
        format!("{backend_id}\x1f{p_tail}\x1f{s_head}")
    }

    pub fn get(&mut self, key: &str) -> Option<String> {
        let val = self.entries.get(key)?.clone();
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
            self.order.push_back(key.to_string());
        }
        Some(val)
    }

    pub fn insert(&mut self, key: String, value: String) {
        if self.entries.contains_key(&key) {
            self.entries.insert(key.clone(), value);
            if let Some(pos) = self.order.iter().position(|k| k == &key) {
                self.order.remove(pos);
            }
            self.order.push_back(key);
            return;
        }
        if self.order.len() >= FIM_CACHE_CAPACITY
            && let Some(oldest) = self.order.pop_front()
        {
            self.entries.remove(&oldest);
        }
        self.order.push_back(key.clone());
        self.entries.insert(key, value);
    }

    pub fn clear(&mut self) {
        self.order.clear();
        self.entries.clear();
    }
}

// ---------------------------------------------------------------------------
// Shared HTTP client & FIM completion transports (Local Ollama + Cloud)
// ---------------------------------------------------------------------------

#[cfg(not(target_arch = "wasm32"))]
fn shared_http_client(feature: Feature) -> Result<Client, FimCompletionError> {
    static CLIENT: std::sync::OnceLock<Result<Client, String>> = std::sync::OnceLock::new();
    let res = CLIENT.get_or_init(|| {
        Client::new(Feature::AiAutocomplete, |builder| {
            builder.pool_idle_timeout(std::time::Duration::from_secs(90))
        })
        .map_err(|e| e.to_string())
    });
    res.as_ref()
        .map(|client| client.for_feature(feature))
        .map_err(|e| FimCompletionError::HttpFailed(e.clone()))
}

/// Error from a FIM completion request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FimCompletionError {
    /// The preferences/prompt were invalid (e.g. empty model name or missing profile).
    InvalidRequest,
    /// Missing API key in the OS keyring for a cloud profile.
    MissingApiKey(String),
    /// The HTTP request failed (network error, non-2xx status, or Ollama not running).
    HttpFailed(String),
    /// The response body could not be parsed.
    InvalidResponse,
}

impl std::fmt::Display for FimCompletionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidRequest => write!(f, "Invalid FIM request configuration"),
            Self::MissingApiKey(msg) => write!(f, "{msg}"),
            Self::HttpFailed(msg) => write!(f, "{msg}"),
            Self::InvalidResponse => write!(f, "Unexpected response from FIM provider"),
        }
    }
}

/// Resolved runtime target for a FIM request.
#[derive(Clone)]
pub enum FimTarget {
    LocalOllama {
        base_url: String,
        model_name: String,
    },
    CloudProfile {
        profile: Box<ProviderProfile>,
        model_name: String,
        api_key: Option<String>,
    },
}

impl FimTarget {
    pub fn cache_id(&self) -> String {
        match self {
            Self::LocalOllama {
                base_url,
                model_name,
            } => format!("ollama:{base_url}:{model_name}"),
            Self::CloudProfile {
                profile,
                model_name,
                ..
            } => format!("cloud:{}:{model_name}", profile.id),
        }
    }

    pub fn is_remote_cloud(&self) -> bool {
        match self {
            Self::LocalOllama { .. } => false,
            Self::CloudProfile { profile, .. } => {
                !crate::cloud_ai::is_local_base_url(&profile.base_url)
            }
        }
    }
}

/// Ollama `/api/generate` request body.
#[derive(Serialize)]
struct OllamaGenerateRequest {
    model: String,
    prompt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    suffix: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    raw: Option<bool>,
    stream: bool,
    options: OllamaOptions,
    #[serde(skip_serializing_if = "Option::is_none")]
    system: Option<String>,
}

#[derive(Serialize)]
struct OllamaOptions {
    temperature: f32,
    #[serde(skip_serializing_if = "Vec::is_empty", rename = "stop")]
    stop: Vec<String>,
    num_predict: u32,
}

/// Ollama `/api/generate` response body.
#[derive(Deserialize)]
struct OllamaGenerateResponse {
    response: String,
}

/// Stateless FIM completion client supporting both local Ollama and cloud
/// `ProviderProfile` endpoints.
#[derive(Clone)]
pub struct FimCompletionService {
    target: FimTarget,
    prefs: FimPreferences,
    language: WrittenLanguage,
}

impl FimCompletionService {
    /// Create a local Ollama service targeting `base_url`.
    pub fn new(base_url: impl Into<String>, model: FimAiModel, prefs: FimPreferences) -> Self {
        let model_name = match model {
            FimAiModel::Custom => prefs.custom_model_name.trim().to_string(),
            preset => preset.ollama_model_name().to_string(),
        };
        Self {
            target: FimTarget::LocalOllama {
                base_url: base_url.into(),
                model_name,
            },
            prefs,
            language: WrittenLanguage::default(),
        }
    }

    /// Construct a service from `FimPreferences` (resolving either local Ollama
    /// or the selected `ProviderProfile` + OS keyring API key).
    pub fn from_prefs(prefs: FimPreferences) -> Result<Self, FimCompletionError> {
        match prefs.backend {
            FimBackend::LocalOllama => {
                let base_url = prefs.effective_ollama_base_url();
                let model_name = prefs.effective_ollama_model();
                if model_name.is_empty() {
                    return Err(FimCompletionError::InvalidRequest);
                }
                Ok(Self {
                    target: FimTarget::LocalOllama {
                        base_url,
                        model_name,
                    },
                    prefs,
                    language: WrittenLanguage::default(),
                })
            }
            FimBackend::CloudProfile => {
                let config = crate::cloud_ai::load_ai_profiles();
                let profile = prefs
                    .cloud_profile_id
                    .as_deref()
                    .and_then(|id| config.profiles.iter().find(|p| p.id == id))
                    .or_else(|| {
                        config
                            .active_profile_id
                            .as_deref()
                            .and_then(|id| config.profiles.iter().find(|p| p.id == id))
                    })
                    .or_else(|| config.profiles.first())
                    .cloned()
                    .ok_or(FimCompletionError::InvalidRequest)?;

                let model_name = if !prefs.cloud_model_override.trim().is_empty() {
                    prefs.cloud_model_override.trim().to_string()
                } else {
                    profile.model.trim().to_string()
                };
                if model_name.is_empty() {
                    return Err(FimCompletionError::InvalidRequest);
                }

                let api_key = crate::cloud_ai::load_api_key_ref(&profile.api_key_ref)
                    .map_err(FimCompletionError::MissingApiKey)?;
                let requires_key = !matches!(
                    profile.kind,
                    ProviderKind::OpenAiCompatible | ProviderKind::AnthropicCompatible
                );
                if requires_key && api_key.as_deref().unwrap_or("").trim().is_empty() {
                    return Err(FimCompletionError::MissingApiKey(format!(
                        "No API key saved for provider \"{}\". Add one in Settings → AI → Providers.",
                        profile.name
                    )));
                }

                Ok(Self {
                    target: FimTarget::CloudProfile {
                        profile: Box::new(profile),
                        model_name,
                        api_key,
                    },
                    prefs,
                    language: WrittenLanguage::default(),
                })
            }
        }
    }

    /// The same for text in the language of `engine`.
    pub fn for_engine(mut self, engine: sqlly_core::DatabaseType) -> Self {
        self.language = WrittenLanguage::of(engine);
        self
    }

    /// The system prompt, with the language when that is not SQL: the default
    /// prompt and most of the user's own speak of SQL.
    fn system_prompt(&self) -> String {
        let own = &self.prefs.system_prompt;
        let name = self.language.name();
        match self.language {
            WrittenLanguage::Sql => own.clone(),
            WrittenLanguage::Kql | WrittenLanguage::Dax => {
                format!("{own}\nThe text is {name}, not SQL. Complete it in {name}.")
                    .trim()
                    .to_string()
            }
        }
    }

    /// Backwards-compatible constructor targeting local Ollama from env + prefs.
    #[allow(dead_code)]
    pub fn from_env(model: FimAiModel, prefs: FimPreferences) -> Self {
        let base_url = prefs.effective_ollama_base_url();
        Self::new(base_url, model, prefs)
    }

    pub fn cache_id(&self) -> String {
        let target = self.target.cache_id();
        match self.language {
            WrittenLanguage::Sql => target,
            other => format!("{target}:{}", other.fence()),
        }
    }

    pub fn target_is_remote_cloud(&self) -> bool {
        self.target.is_remote_cloud()
    }

    /// Build the Ollama `/api/generate` JSON body.
    fn build_ollama_request_body(
        &self,
        model_name: &str,
        prefix: &str,
        suffix: &str,
        schema_context: Option<&str>,
    ) -> Result<String, FimCompletionError> {
        if model_name.trim().is_empty() {
            return Err(FimCompletionError::InvalidRequest);
        }
        let use_native_suffix =
            self.prefs.use_native_ollama_suffix && self.prefs.fim_format == FimPromptFormat::Auto;

        let body = if use_native_suffix {
            let (clamped_prefix, clamped_suffix) =
                self.prefs
                    .prepare_prefix_suffix(prefix, suffix, schema_context);
            OllamaGenerateRequest {
                model: model_name.to_string(),
                prompt: clamped_prefix,
                suffix: Some(clamped_suffix),
                raw: None,
                stream: false,
                options: OllamaOptions {
                    temperature: self.prefs.temperature as f32,
                    stop: self.prefs.effective_stop_sequences(),
                    num_predict: self.prefs.max_new_tokens as u32,
                },
                system: Some(self.system_prompt()).filter(|own| !own.is_empty()),
            }
        } else {
            let prompt = self
                .prefs
                .render_prompt_with_schema(prefix, suffix, schema_context);
            OllamaGenerateRequest {
                model: model_name.to_string(),
                prompt,
                suffix: None,
                // `raw: true` prevents Ollama from wrapping explicit FIM
                // sentinel tokens inside a chat template.
                raw: Some(true),
                stream: false,
                options: OllamaOptions {
                    temperature: self.prefs.temperature as f32,
                    stop: self.prefs.effective_stop_sequences(),
                    num_predict: self.prefs.max_new_tokens as u32,
                },
                system: None,
            }
        };
        serde_json::to_string(&body).map_err(|_| FimCompletionError::InvalidRequest)
    }

    /// Build a structured user message for chat-based cloud FIM models.
    fn build_cloud_chat_user_prompt(
        &self,
        prefix: &str,
        suffix: &str,
        schema_context: Option<&str>,
    ) -> String {
        let (clamped_prefix, clamped_suffix) =
            self.prefs
                .prepare_prefix_suffix(prefix, suffix, schema_context);
        let name = self.language.name();
        format!(
            "Fill in the {name} at <CURSOR>. Return ONLY the exact {name} text to insert at <CURSOR>, with no markdown fences, no commentary, and do not repeat text already in the prefix or suffix.\n\n<PREFIX>\n{clamped_prefix}</PREFIX>\n<CURSOR>\n<SUFFIX>\n{clamped_suffix}</SUFFIX>"
        )
    }

    /// Request a FIM completion without extra schema context.
    pub async fn complete(&self, prefix: &str, suffix: &str) -> Result<String, FimCompletionError> {
        self.complete_with_schema(prefix, suffix, None).await
    }

    /// Request a FIM completion with optional compact schema context.
    pub async fn complete_with_schema(
        &self,
        prefix: &str,
        suffix: &str,
        schema_context: Option<&str>,
    ) -> Result<String, FimCompletionError> {
        let effective_schema = if self.prefs.may_send_schema(self.target.is_remote_cloud()) {
            schema_context
        } else {
            None
        };

        #[cfg(target_arch = "wasm32")]
        return {
            let _ = (prefix, suffix, effective_schema);
            Err(FimCompletionError::HttpFailed(
                crate::browser_preview::unavailable(&crate::localization::text(
                    "settings.ai.fim.browser_unavailable",
                )),
            ))
        };

        #[cfg(not(target_arch = "wasm32"))]
        {
            match &self.target {
                FimTarget::LocalOllama {
                    base_url,
                    model_name,
                } => {
                    self.complete_ollama_native(
                        base_url,
                        model_name,
                        prefix,
                        suffix,
                        effective_schema,
                    )
                    .await
                }
                FimTarget::CloudProfile {
                    profile,
                    model_name,
                    api_key,
                } => {
                    self.complete_cloud_native(
                        profile,
                        model_name,
                        api_key.as_deref(),
                        prefix,
                        suffix,
                        effective_schema,
                    )
                    .await
                }
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn complete_ollama_native(
        &self,
        base_url: &str,
        model_name: &str,
        prefix: &str,
        suffix: &str,
        schema_context: Option<&str>,
    ) -> Result<String, FimCompletionError> {
        let body = self.build_ollama_request_body(model_name, prefix, suffix, schema_context)?;
        let url = format!("{}/api/generate", base_url.trim_end_matches('/'));
        let timeout = std::time::Duration::from_secs(self.prefs.request_timeout_secs.clamp(3, 120));
        let client = shared_http_client(Feature::AiAutocomplete)?;
        let request = client
            .post(&url)
            .timeout(timeout)
            .header("Content-Type", "application/json")
            .body(body);
        let resp = send_to_model(Feature::AiAutocomplete, model_name, request)
            .await
            .map_err(|e| FimCompletionError::HttpFailed(e.to_string()))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let detail = resp.text().await.unwrap_or_default();
            return Err(FimCompletionError::HttpFailed(if detail.is_empty() {
                format!("Ollama HTTP {status}")
            } else {
                format!(
                    "Ollama HTTP {status}: {}",
                    detail.chars().take(160).collect::<String>()
                )
            }));
        }
        let parsed: OllamaGenerateResponse = resp
            .json()
            .await
            .map_err(|_| FimCompletionError::InvalidResponse)?;
        Ok(parsed.response)
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn complete_cloud_native(
        &self,
        profile: &ProviderProfile,
        model_name: &str,
        api_key: Option<&str>,
        prefix: &str,
        suffix: &str,
        schema_context: Option<&str>,
    ) -> Result<String, FimCompletionError> {
        let timeout = std::time::Duration::from_secs(self.prefs.request_timeout_secs.clamp(3, 120));
        let client = shared_http_client(Feature::AiAutocomplete)?;
        let base = profile.base_url.trim_end_matches('/');

        match profile.kind {
            ProviderKind::Anthropic | ProviderKind::AnthropicCompatible => {
                let url = if base.ends_with("/v1") {
                    format!("{base}/messages")
                } else {
                    format!("{base}/v1/messages")
                };
                let user_prompt = self.build_cloud_chat_user_prompt(prefix, suffix, schema_context);
                let payload = serde_json::json!({
                    "model": model_name,
                    "max_tokens": self.prefs.max_new_tokens.clamp(16, 2048),
                    "temperature": self.prefs.temperature,
                    "system": self.system_prompt(),
                    "stop_sequences": self.prefs.stop_sequences,
                    "messages": [
                        { "role": "user", "content": user_prompt }
                    ]
                });
                let mut req = client
                    .post(&url)
                    .timeout(timeout)
                    .header("Content-Type", "application/json")
                    .header("anthropic-version", "2023-06-01");
                if let Some(key) = api_key.filter(|k| !k.trim().is_empty()) {
                    req = req.header("x-api-key", key);
                }
                let resp = send_to_model(Feature::AiAutocomplete, model_name, req.json(&payload))
                    .await
                    .map_err(|e| FimCompletionError::HttpFailed(e.to_string()))?;
                if !resp.status().is_success() {
                    return Err(FimCompletionError::HttpFailed(format!(
                        "{} HTTP {}",
                        profile.name,
                        resp.status()
                    )));
                }
                let json: serde_json::Value = resp
                    .json()
                    .await
                    .map_err(|_| FimCompletionError::InvalidResponse)?;
                let text = json["content"]
                    .as_array()
                    .and_then(|arr| arr.iter().find_map(|c| c["text"].as_str()))
                    .ok_or(FimCompletionError::InvalidResponse)?;
                Ok(text.to_string())
            }
            ProviderKind::Gemini => {
                let key = api_key.unwrap_or("");
                let url = format!("{base}/v1beta/models/{model_name}:generateContent");
                let user_prompt = self.build_cloud_chat_user_prompt(prefix, suffix, schema_context);
                let payload = serde_json::json!({
                    "systemInstruction": {
                        "parts": [{ "text": self.system_prompt() }]
                    },
                    "contents": [{
                        "role": "user",
                        "parts": [{ "text": user_prompt }]
                    }],
                    "generationConfig": {
                        "temperature": self.prefs.temperature,
                        "maxOutputTokens": self.prefs.max_new_tokens.clamp(16, 2048),
                        "stopSequences": self.prefs.stop_sequences
                    }
                });
                let request = client
                    .post(&url)
                    .timeout(timeout)
                    .header("x-goog-api-key", key)
                    .header("Content-Type", "application/json")
                    .json(&payload);
                let resp = send_to_model(Feature::AiAutocomplete, model_name, request)
                    .await
                    .map_err(|e| FimCompletionError::HttpFailed(e.to_string()))?;
                if !resp.status().is_success() {
                    return Err(FimCompletionError::HttpFailed(format!(
                        "{} HTTP {}",
                        profile.name,
                        resp.status()
                    )));
                }
                let json: serde_json::Value = resp
                    .json()
                    .await
                    .map_err(|_| FimCompletionError::InvalidResponse)?;
                let text = json["candidates"][0]["content"]["parts"][0]["text"]
                    .as_str()
                    .ok_or(FimCompletionError::InvalidResponse)?;
                Ok(text.to_string())
            }
            ProviderKind::DeepSeek
            | ProviderKind::OpenAi
            | ProviderKind::OpenRouter
            | ProviderKind::OpenAiCompatible
            | ProviderKind::CheaperInference => {
                let use_native_completions = match self.prefs.cloud_fim_mode {
                    CloudFimMode::NativeCompletions => true,
                    CloudFimMode::ChatCompletions => false,
                    CloudFimMode::Auto => matches!(profile.kind, ProviderKind::DeepSeek),
                };

                if use_native_completions {
                    let (clamped_prefix, clamped_suffix) =
                        self.prefs
                            .prepare_prefix_suffix(prefix, suffix, schema_context);
                    let url = if matches!(profile.kind, ProviderKind::DeepSeek)
                        && !base.contains("/beta")
                    {
                        format!("{}/beta/completions", base.trim_end_matches("/v1"))
                    } else {
                        format!("{base}/completions")
                    };
                    let mut payload = serde_json::json!({
                        "model": model_name,
                        "prompt": clamped_prefix,
                        "suffix": clamped_suffix,
                        "max_tokens": self.prefs.max_new_tokens.clamp(16, 2048),
                        "temperature": self.prefs.temperature,
                        "stream": false
                    });
                    let stops = self.prefs.effective_stop_sequences();
                    if !stops.is_empty() {
                        // OpenAI-compatible endpoints cap `stop` at 4 entries.
                        payload["stop"] =
                            serde_json::json!(stops.into_iter().take(4).collect::<Vec<_>>());
                    }
                    let mut req = client
                        .post(&url)
                        .timeout(timeout)
                        .header("Content-Type", "application/json");
                    if let Some(key) = api_key.filter(|k| !k.trim().is_empty()) {
                        req = req.header("Authorization", format!("Bearer {key}"));
                    }
                    let resp =
                        send_to_model(Feature::AiAutocomplete, model_name, req.json(&payload))
                            .await
                            .map_err(|e| FimCompletionError::HttpFailed(e.to_string()))?;
                    if !resp.status().is_success() {
                        return Err(FimCompletionError::HttpFailed(format!(
                            "{} HTTP {}",
                            profile.name,
                            resp.status()
                        )));
                    }
                    let json: serde_json::Value = resp
                        .json()
                        .await
                        .map_err(|_| FimCompletionError::InvalidResponse)?;
                    let text = json["choices"][0]["text"]
                        .as_str()
                        .ok_or(FimCompletionError::InvalidResponse)?;
                    Ok(text.to_string())
                } else {
                    let url = format!("{base}/chat/completions");
                    let user_prompt =
                        self.build_cloud_chat_user_prompt(prefix, suffix, schema_context);
                    let mut payload = serde_json::json!({
                        "model": model_name,
                        "max_tokens": self.prefs.max_new_tokens.clamp(16, 2048),
                        "temperature": self.prefs.temperature,
                        "stream": false,
                        "messages": [
                            { "role": "system", "content": self.system_prompt() },
                            { "role": "user", "content": user_prompt }
                        ]
                    });
                    if !self.prefs.stop_sequences.is_empty() {
                        payload["stop"] = serde_json::json!(
                            self.prefs.stop_sequences.iter().take(4).collect::<Vec<_>>()
                        );
                    }
                    let mut req = client
                        .post(&url)
                        .timeout(timeout)
                        .header("Content-Type", "application/json");
                    if let Some(key) = api_key.filter(|k| !k.trim().is_empty()) {
                        req = req.header("Authorization", format!("Bearer {key}"));
                    }
                    if matches!(profile.kind, ProviderKind::OpenRouter) {
                        req = req
                            .header("HTTP-Referer", "https://sqlly.app")
                            .header("X-Title", "SQLly");
                    }
                    let resp =
                        send_to_model(Feature::AiAutocomplete, model_name, req.json(&payload))
                            .await
                            .map_err(|e| FimCompletionError::HttpFailed(e.to_string()))?;
                    if !resp.status().is_success() {
                        return Err(FimCompletionError::HttpFailed(format!(
                            "{} HTTP {}",
                            profile.name,
                            resp.status()
                        )));
                    }
                    let json: serde_json::Value = resp
                        .json()
                        .await
                        .map_err(|_| FimCompletionError::InvalidResponse)?;
                    let text = json["choices"][0]["message"]["content"]
                        .as_str()
                        .ok_or(FimCompletionError::InvalidResponse)?;
                    Ok(text.to_string())
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// One-click local Ollama onboarding: probe, start, pull with progress, bench
// ---------------------------------------------------------------------------

/// Live snapshot of the local Ollama installation & daemon state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OllamaStatus {
    pub base_url: String,
    pub reachable: bool,
    pub binary_found: bool,
    pub installed_models: Vec<String>,
}

impl OllamaStatus {
    /// Whether `ollama_tag` (e.g. `qwen2.5-coder:1.5b`) is already pulled.
    pub fn has_model(&self, ollama_tag: &str) -> bool {
        let needle = ollama_tag.trim().to_lowercase();
        if needle.is_empty() {
            return false;
        }
        self.installed_models.iter().any(|m| {
            let lower = m.to_lowercase();
            lower == needle || lower == format!("{needle}:latest")
        })
    }
}

/// Probe Ollama daemon reachability, installed models (`/api/tags`), and
/// whether the `ollama` binary is installed locally.
pub async fn probe_ollama_status(base_url: &str) -> OllamaStatus {
    let base_url = base_url.trim_end_matches('/').to_string();
    #[cfg(target_arch = "wasm32")]
    return OllamaStatus {
        base_url,
        reachable: false,
        binary_found: false,
        installed_models: Vec::new(),
    };

    #[cfg(not(target_arch = "wasm32"))]
    {
        let binary_found = find_ollama_binary();
        let url = format!("{base_url}/api/tags");
        let Ok(client) = shared_http_client(Feature::AiSetup) else {
            return OllamaStatus {
                base_url,
                reachable: false,
                binary_found,
                installed_models: Vec::new(),
            };
        };
        let resp = client
            .get(&url)
            .timeout(std::time::Duration::from_secs(3))
            .send()
            .await;
        match resp {
            Ok(r) if r.status().is_success() => {
                let installed_models = r
                    .json::<serde_json::Value>()
                    .await
                    .ok()
                    .and_then(|v| {
                        v["models"].as_array().map(|arr| {
                            arr.iter()
                                .filter_map(|m| m["name"].as_str().map(String::from))
                                .collect()
                        })
                    })
                    .unwrap_or_default();
                OllamaStatus {
                    base_url,
                    reachable: true,
                    binary_found: true,
                    installed_models,
                }
            }
            _ => OllamaStatus {
                base_url,
                reachable: false,
                binary_found,
                installed_models: Vec::new(),
            },
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn find_ollama_binary() -> bool {
    #[cfg(target_os = "macos")]
    {
        if std::path::Path::new("/Applications/Ollama.app").exists()
            || std::path::Path::new("/usr/local/bin/ollama").exists()
            || std::path::Path::new("/opt/homebrew/bin/ollama").exists()
        {
            return true;
        }
    }
    let finder = if cfg!(target_os = "windows") {
        "where"
    } else {
        "which"
    };
    std::process::Command::new(finder)
        .arg("ollama")
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Attempt to start the local Ollama daemon in one click, then poll `/api/tags`
/// for up to 8 seconds.
pub async fn start_ollama_daemon(base_url: &str) -> Result<OllamaStatus, String> {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = base_url;
        return Err("Starting Ollama requires the desktop app.".to_string());
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        // Try launching Ollama.app on macOS first if present, otherwise `ollama serve`.
        #[cfg(target_os = "macos")]
        let launched = std::path::Path::new("/Applications/Ollama.app").exists()
            && std::process::Command::new("open")
                .args(["-g", "-a", "Ollama"])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .is_ok();
        #[cfg(not(target_os = "macos"))]
        let launched = false;
        if !launched {
            let spawn_res = std::process::Command::new("ollama")
                .arg("serve")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
            if let Err(e) = spawn_res {
                return Err(format!("Could not start Ollama: {e}"));
            }
        }

        // Poll until Ollama responds or 8 seconds elapse.
        for _ in 0..16 {
            let status = probe_ollama_status(base_url).await;
            if status.reachable {
                return Ok(status);
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        Err(
            "Ollama was launched but did not respond within 8 seconds. Try checking again."
                .to_string(),
        )
    }
}

/// Streaming progress update while pulling an Ollama model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OllamaPullProgress {
    pub status: String,
    pub completed: u64,
    pub total: u64,
}

impl OllamaPullProgress {
    pub fn percent(&self) -> Option<u8> {
        self.completed
            .saturating_mul(100)
            .checked_div(self.total)
            .map(|p| p.min(100) as u8)
    }
}

/// Pull an Ollama model via streaming `POST /api/pull`, invoking `on_progress`
/// for each NDJSON status frame.
pub async fn pull_ollama_model<F>(
    base_url: &str,
    model_name: &str,
    mut on_progress: F,
) -> Result<(), String>
where
    F: FnMut(OllamaPullProgress),
{
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (base_url, model_name, &mut on_progress);
        return Err("Downloading local models requires the desktop app.".to_string());
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        let url = format!("{}/api/pull", base_url.trim_end_matches('/'));
        let client = shared_http_client(Feature::ModelDownload).map_err(|e| e.to_string())?;
        let payload = serde_json::json!({
            "name": model_name,
            "stream": true
        });
        let mut resp = client
            .post(&url)
            .header("Content-Type", "application/json")
            .json(&payload)
            .send()
            .await
            .map_err(|e| format!("Failed to reach Ollama: {}", error_text(&e)))?;
        if !resp.status().is_success() {
            return Err(format!("Ollama pull failed with HTTP {}", resp.status()));
        }

        let mut buf = Vec::<u8>::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| format!("Download interrupted: {e}"))?
        {
            buf.extend_from_slice(&chunk);
            while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                let line_bytes: Vec<u8> = buf.drain(..=pos).collect();
                let line = String::from_utf8_lossy(&line_bytes);
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(json) = serde_json::from_str::<serde_json::Value>(trimmed) {
                    if let Some(err) = json["error"].as_str() {
                        return Err(err.to_string());
                    }
                    let status = json["status"].as_str().unwrap_or("Downloading").to_string();
                    let completed = json["completed"].as_u64().unwrap_or(0);
                    let total = json["total"].as_u64().unwrap_or(0);
                    on_progress(OllamaPullProgress {
                        status,
                        completed,
                        total,
                    });
                }
            }
        }
        Ok(())
    }
}

/// Measured result from a live FIM benchmark / test completion.
#[derive(Debug, Clone, PartialEq)]
pub struct FimBenchmarkResult {
    pub latency_ms: u64,
    pub approx_tokens_per_sec: f32,
    pub sample_output: String,
}

/// Run a real SQL FIM completion against `service` and measure actual
/// round-trip latency and approximate throughput.
pub async fn benchmark_fim_service(
    service: &FimCompletionService,
) -> Result<FimBenchmarkResult, FimCompletionError> {
    let prefix = "-- Table: orders(id INT, customer_id INT, status TEXT, total_cents INT, created_at TIMESTAMP)\nSELECT customer_id, COUNT(*) AS order_count\nFROM orders\nWHERE ";
    let suffix = "\nGROUP BY customer_id\nORDER BY order_count DESC;";
    let start = std::time::Instant::now();
    let raw = service.complete(prefix, suffix).await?;
    let elapsed = start.elapsed();
    let latency_ms = elapsed.as_millis() as u64;
    let cleaned = sanitize_fim_completion(prefix, suffix, &raw, service.prefs.max_suggestion_lines);
    let est_tokens = FimPreferences::estimated_token_count(&cleaned).max(1) as f32;
    let secs = elapsed.as_secs_f32().max(0.01);
    Ok(FimBenchmarkResult {
        latency_ms,
        approx_tokens_per_sec: est_tokens / secs,
        sample_output: cleaned,
    })
}

#[allow(dead_code)]
/// Quick reachability probe for the Ollama daemon.
pub async fn ollama_is_reachable(base_url: &str) -> bool {
    probe_ollama_status(base_url).await.reachable
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_display_names() {
        assert_eq!(
            FimAiModel::Qwen25Coder15BBase.display_name(),
            "Qwen2.5-Coder-1.5B Base"
        );
        assert_eq!(
            FimAiModel::Qwen25Coder3BBase.display_name(),
            "Qwen2.5-Coder-3B Base"
        );
        assert_eq!(
            FimAiModel::Qwen25Coder7B.ollama_model_name(),
            "qwen2.5-coder:7b"
        );
    }

    #[test]
    fn ollama_model_names() {
        assert_eq!(
            FimAiModel::Qwen25Coder15BBase.ollama_model_name(),
            "qwen2.5-coder:1.5b"
        );
        assert_eq!(
            FimAiModel::Qwen25Coder3BBase.ollama_model_name(),
            "qwen2.5-coder:3b"
        );
    }

    #[test]
    fn custom_ollama_model_uses_custom_name() {
        let p = FimPreferences {
            model: FimAiModel::Custom,
            custom_model_name: "  codestral:22b  ".to_string(),
            ..FimPreferences::default()
        };
        assert_eq!(p.effective_ollama_model(), "codestral:22b");
    }

    #[test]
    fn defaults_are_off_and_cloud_schema_opt_in() {
        let d = FimPreferences::default();
        assert!(!d.enabled);
        assert!(!d.enable_for_new_queries);
        assert_eq!(d.backend, FimBackend::LocalOllama);
        assert!(d.include_schema_context);
        assert!(!d.send_schema_to_cloud);
        assert!(d.may_send_schema(false));
        assert!(!d.may_send_schema(true));
    }

    #[test]
    fn format_tokens_qwen() {
        let t = FimPromptFormat::Qwen.tokens(FimAiModel::Qwen25Coder15BBase);
        assert_eq!(t.prefix, "<|fim_prefix|>");
        assert_eq!(t.suffix, "<|fim_suffix|>");
        assert_eq!(t.middle, "<|fim_middle|>");
    }

    #[test]
    fn format_tokens_auto_resolves_model() {
        let t = FimPromptFormat::Auto.tokens(FimAiModel::Qwen25Coder3BBase);
        assert_eq!(t.prefix, "<|fim_prefix|>");
        let ds = FimPromptFormat::Auto.tokens(FimAiModel::DeepSeekCoder13B);
        assert_eq!(ds.prefix, "<\u{ff5c}fim\u{2581}begin\u{ff5c}>");
        let sc = FimPromptFormat::Auto.tokens(FimAiModel::StarCoder2_3B);
        assert_eq!(sc.prefix, "<fim_prefix>");
    }

    #[test]
    fn format_tokens_custom_empty() {
        let t = FimPromptFormat::Custom.tokens(FimAiModel::Qwen25Coder15BBase);
        assert!(t.prefix.is_empty());
        assert!(t.suffix.is_empty());
        assert!(t.middle.is_empty());
    }

    #[test]
    fn format_tokens_code_llama() {
        let t = FimPromptFormat::CodeLlama.tokens(FimAiModel::Qwen25Coder15BBase);
        assert_eq!(t.prefix, "<PRE>");
        assert_eq!(t.suffix, "<SUF>");
        assert_eq!(t.middle, "<MID>");
    }

    #[test]
    fn trigger_kind_display() {
        assert_eq!(
            FimTriggerKind::Automatic.display_name(),
            "Automatically as you type"
        );
        assert_eq!(
            FimTriggerKind::Manual.display_name(),
            "Only when I press a key"
        );
    }

    #[test]
    fn estimated_token_count_empty() {
        assert_eq!(FimPreferences::estimated_token_count(""), 0);
    }

    #[test]
    fn estimated_token_count_non_empty_min_one() {
        assert_eq!(FimPreferences::estimated_token_count("ab"), 1);
        assert_eq!(FimPreferences::estimated_token_count("abcdefgh"), 2);
    }

    #[test]
    fn context_character_budgets_default() {
        let p = FimPreferences::default();
        let (prefix, suffix) = p.context_character_budgets();
        assert_eq!(prefix, 2880 * CHARS_PER_TOKEN_ESTIMATE);
        assert_eq!(suffix, 960 * CHARS_PER_TOKEN_ESTIMATE);
    }

    #[test]
    fn context_character_budgets_zero_when_output_consumes_all() {
        let p = FimPreferences {
            max_context_tokens: 100,
            max_new_tokens: 200,
            ..FimPreferences::default()
        };
        let (prefix, suffix) = p.context_character_budgets();
        assert_eq!(prefix, 0);
        assert_eq!(suffix, 0);
    }

    #[test]
    fn clamp_prefix_truncates_trailing() {
        assert_eq!(FimPreferences::clamp_prefix("abcdefgh", 3), "fgh");
    }

    #[test]
    fn clamp_prefix_no_limit_when_zero() {
        assert_eq!(FimPreferences::clamp_prefix("abc", 0), "abc");
    }

    #[test]
    fn clamp_suffix_truncates_leading() {
        assert_eq!(FimPreferences::clamp_suffix("abcdefgh", 3), "abc");
    }

    #[test]
    fn render_prompt_substitutes_tokens_and_text() {
        let p = FimPreferences {
            fim_format: FimPromptFormat::Qwen,
            pattern_template: default_pattern_template(),
            ..FimPreferences::default()
        };
        let rendered = p.render_prompt("SELECT ", "* FROM t");
        assert!(rendered.starts_with("<|fim_prefix|>SELECT "));
        assert!(rendered.contains("<|fim_suffix|>* FROM t"));
        assert!(rendered.ends_with("<|fim_middle|>"));
    }

    #[test]
    fn render_prompt_with_schema_prepends_context() {
        let p = FimPreferences::default();
        let rendered =
            p.render_prompt_with_schema("SELECT ", " FROM users", Some("-- Dialect: PostgreSQL"));
        assert!(rendered.contains("-- Dialect: PostgreSQL\nSELECT "));
    }

    #[test]
    fn render_prompt_custom_format_uses_empty_tokens() {
        let p = FimPreferences {
            fim_format: FimPromptFormat::Custom,
            pattern_template: "PRE[{}]SUF[{}]MID[{}]".to_string(),
            ..FimPreferences::default()
        };
        let rendered = p.render_prompt("a", "b");
        assert_eq!(rendered, "PRE[{}]SUF[{}]MID[{}]");
    }

    #[test]
    fn effective_stop_sequences_includes_structural_tokens() {
        let p = FimPreferences {
            fim_format: FimPromptFormat::Qwen,
            stop_on_newline: true,
            ..FimPreferences::default()
        };
        let stops = p.effective_stop_sequences();
        assert!(stops.contains(&"<|fim_prefix|>".to_string()));
        assert!(stops.contains(&"<|fim_suffix|>".to_string()));
        assert!(stops.contains(&"<|fim_middle|>".to_string()));
        assert!(stops.contains(&"\n".to_string()));
        assert!(stops.contains(&"\n\n".to_string()));
    }

    #[test]
    fn effective_stop_sequences_custom_format_no_structural() {
        let p = FimPreferences {
            fim_format: FimPromptFormat::Custom,
            ..FimPreferences::default()
        };
        let stops = p.effective_stop_sequences();
        assert!(!stops.iter().any(|s| s.starts_with("<|")));
    }

    #[test]
    fn effective_stop_sequences_dedupes() {
        let p = FimPreferences {
            fim_format: FimPromptFormat::Qwen,
            stop_sequences: vec!["<|fim_prefix|>".to_string()],
            ..FimPreferences::default()
        };
        let stops = p.effective_stop_sequences();
        assert_eq!(stops.iter().filter(|s| s == &"<|fim_prefix|>").count(), 1);
    }

    #[test]
    fn seed_new_tab_disabled_by_default() {
        assert!(!FimPreferences::default().seed_new_tab_enabled());
    }

    #[test]
    fn seed_new_tab_follows_global_enable() {
        let p = FimPreferences {
            enabled: true,
            ..FimPreferences::default()
        };
        assert!(p.seed_new_tab_enabled());
    }

    #[test]
    fn seed_new_tab_follows_new_query_opt_in() {
        let p = FimPreferences {
            enabled: false,
            enable_for_new_queries: true,
            ..FimPreferences::default()
        };
        assert!(p.seed_new_tab_enabled());
    }

    #[test]
    fn should_suppress_matches_sql_and_other_tokens() {
        let p = FimPreferences::default();
        assert!(p.should_suppress("SELECT * --"));
        assert!(p.should_suppress("SELECT * //"));
        assert!(p.should_suppress("x #"));
    }

    #[test]
    fn should_suppress_ignores_trailing_whitespace() {
        let p = FimPreferences::default();
        assert!(p.should_suppress("SELECT //   "));
    }

    #[test]
    fn should_suppress_false_for_clean_prefix() {
        let p = FimPreferences::default();
        assert!(!p.should_suppress("SELECT * FROM "));
    }

    #[test]
    fn should_suppress_only_checks_current_line() {
        let p = FimPreferences::default();
        assert!(p.should_suppress("SELECT\n// "));
        assert!(!p.should_suppress("// \nSELECT"));
    }

    #[test]
    fn should_suppress_empty_tokens_never_suppresses() {
        let p = FimPreferences {
            disable_on_tokens: vec![],
            ..FimPreferences::default()
        };
        assert!(!p.should_suppress("anything // here"));
    }

    #[test]
    fn default_pattern_template_contains_placeholders() {
        let tmpl = default_pattern_template();
        assert!(tmpl.contains(placeholder::PREFIX));
        assert!(tmpl.contains(placeholder::SUFFIX));
        assert!(tmpl.contains(placeholder::MIDDLE));
        assert!(tmpl.contains(placeholder::PREFIX_TEXT));
        assert!(tmpl.contains(placeholder::SUFFIX_TEXT));
    }

    #[test]
    fn trim_leading_whitespace_strips_indent() {
        let p = FimPreferences {
            fim_format: FimPromptFormat::Qwen,
            trim_leading_whitespace: true,
            pattern_template: default_pattern_template(),
            ..FimPreferences::default()
        };
        let rendered = p.render_prompt("x", "    FROM t");
        assert!(rendered.contains("FROM t"));
        assert!(!rendered.contains("    FROM t"));
    }

    #[test]
    fn fim_preferences_round_trip() {
        let p = FimPreferences {
            enabled: true,
            enable_for_new_queries: true,
            backend: FimBackend::CloudProfile,
            model: FimAiModel::Qwen25Coder3BBase,
            custom_model_name: "codestral:22b".to_string(),
            ollama_base_url: "http://gpu:11434".to_string(),
            use_native_ollama_suffix: true,
            cloud_profile_id: Some("prof-1".to_string()),
            cloud_model_override: "deepseek-chat".to_string(),
            cloud_fim_mode: CloudFimMode::NativeCompletions,
            include_schema_context: true,
            send_schema_to_cloud: true,
            schema_context_max_tokens: 768,
            fim_format: FimPromptFormat::DeepSeek,
            trigger_kind: FimTriggerKind::Manual,
            generation_delay_secs: 1.25,
            disable_on_tokens: vec!["--".to_string()],
            system_prompt: "be terse".to_string(),
            pattern_template: "{{PREFIX}}{{prefix_text}}{{MIDDLE}}".to_string(),
            trim_leading_whitespace: true,
            max_context_tokens: 8192,
            suffix_percent: 0.4,
            temperature: 0.7,
            max_new_tokens: 512,
            stop_sequences: vec![";".to_string()],
            stop_on_newline: true,
            max_suggestion_lines: 4,
            request_timeout_secs: 20,
            enable_cache: false,
        };
        let json = serde_json::to_vec(&p).unwrap();
        let decoded: FimPreferences = serde_json::from_slice(&json).unwrap();
        assert_eq!(decoded, p);
    }

    #[test]
    fn fim_preferences_default_round_trip() {
        let p = FimPreferences::default();
        let json = serde_json::to_vec(&p).unwrap();
        let decoded: FimPreferences = serde_json::from_slice(&json).unwrap();
        assert_eq!(decoded, p);
    }

    #[test]
    fn fim_preferences_empty_json_is_defaults() {
        let decoded: FimPreferences = serde_json::from_str("{}").unwrap();
        assert_eq!(decoded, FimPreferences::default());
    }

    #[test]
    fn fim_preferences_partial_json_keeps_other_defaults() {
        let decoded: FimPreferences =
            serde_json::from_str(r#"{"enabled": true, "maxNewTokens": 64}"#).unwrap();
        assert!(decoded.enabled);
        assert_eq!(decoded.max_new_tokens, 64);
        let d = FimPreferences::default();
        assert_eq!(decoded.model, d.model);
        assert_eq!(decoded.temperature, d.temperature);
        assert_eq!(decoded.system_prompt, d.system_prompt);
    }

    #[test]
    fn fim_preferences_json_keys_are_camel_case() {
        let json = serde_json::to_string(&FimPreferences::default()).unwrap();
        for key in [
            "\"enabled\"",
            "\"enableForNewQueries\"",
            "\"backend\"",
            "\"model\"",
            "\"fimFormat\"",
            "\"triggerKind\"",
            "\"generationDelaySecs\"",
            "\"disableOnTokens\"",
            "\"systemPrompt\"",
            "\"patternTemplate\"",
            "\"trimLeadingWhitespace\"",
            "\"maxContextTokens\"",
            "\"suffixPercent\"",
            "\"temperature\"",
            "\"maxNewTokens\"",
            "\"stopSequences\"",
            "\"stopOnNewline\"",
            "\"includeSchemaContext\"",
            "\"sendSchemaToCloud\"",
            "\"maxSuggestionLines\"",
            "\"requestTimeoutSecs\"",
            "\"enableCache\"",
        ] {
            assert!(json.contains(key), "missing key {key} in {json}");
        }
    }

    #[test]
    fn trim_prefix_repetition_drops_restated_where_clause() {
        let prefix = "update\n    Accounting.ReportingPeriod\nset\n    IsOpen = 1\nwhere\n    ReportingPeriodId =47\n    ";
        let completion = "WHERE ReportingPeriodId = 47 AND IsOpen = 0";
        assert_eq!(
            trim_prefix_repetition(prefix, completion),
            " AND IsOpen = 0"
        );
    }

    #[test]
    fn trim_prefix_repetition_hides_pure_repetition() {
        let prefix = "select * from t where Id = 47";
        assert_eq!(trim_prefix_repetition(prefix, "WHERE Id = 47"), "");
    }

    #[test]
    fn trim_prefix_repetition_keeps_novel_completion() {
        let prefix = "SELECT * FROM users WHERE ";
        let completion = "id = 1";
        assert_eq!(trim_prefix_repetition(prefix, completion), completion);
    }

    #[test]
    fn trim_prefix_repetition_ignores_single_token_overlap() {
        let prefix = "SELECT * FROM orders LIMIT 1";
        let completion = "1 + 2";
        assert_eq!(trim_prefix_repetition(prefix, completion), completion);
    }

    #[test]
    fn trim_prefix_repetition_matches_across_case_and_whitespace() {
        let prefix = "where\n    a=1";
        assert_eq!(
            trim_prefix_repetition(prefix, "WHERE A = 1 OR b = 2"),
            " OR b = 2"
        );
    }

    #[test]
    fn trim_prefix_repetition_empty_inputs() {
        assert_eq!(trim_prefix_repetition("", "SELECT 1"), "SELECT 1");
        assert_eq!(trim_prefix_repetition("SELECT 1", ""), "");
    }

    #[test]
    fn trim_prefix_repetition_long_prefix_still_matches_tail() {
        let mut prefix = "x, ".repeat(2000);
        prefix.push_str("where Id = 47");
        assert_eq!(
            trim_prefix_repetition(&prefix, "where Id = 47 and b = 2"),
            " and b = 2"
        );
    }

    #[test]
    fn sanitize_strips_fences_leaked_tokens_and_suffix_overlap() {
        let raw = "```sql\nstatus = 'paid' GROUP BY customer_id\n```<|endoftext|>";
        let cleaned = sanitize_fim_completion(
            "SELECT customer_id FROM orders WHERE ",
            " GROUP BY customer_id",
            raw,
            8,
        );
        assert_eq!(cleaned, "status = 'paid'");
    }

    #[test]
    fn sanitize_respects_max_lines() {
        let cleaned = sanitize_fim_completion("SELECT ", "", "a,\nb,\nc,\nd", 2);
        assert_eq!(cleaned, "a,\nb,");
    }

    #[test]
    fn cache_stores_hits_and_evicts_oldest() {
        let mut cache = FimCompletionCache::new();
        for i in 0..(FIM_CACHE_CAPACITY + 5) {
            cache.insert(format!("k{i}"), format!("v{i}"));
        }
        assert!(cache.get("k0").is_none());
        assert_eq!(cache.get("k68").as_deref(), Some("v68"));
        cache.clear();
        assert!(cache.get("k68").is_none());
    }

    #[test]
    fn ollama_request_body_uses_raw_for_sentinel_tokens() {
        let prefs = FimPreferences::default();
        let svc = FimCompletionService::new("http://127.0.0.1:11434", prefs.model, prefs);
        let body = svc
            .build_ollama_request_body("qwen2.5-coder:1.5b", "SELECT ", " FROM t", None)
            .unwrap();
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["raw"], serde_json::Value::Bool(true));
        assert!(json["suffix"].is_null());
        assert!(json["prompt"].as_str().unwrap().contains("<|fim_prefix|>"));
    }

    #[test]
    fn ollama_request_body_uses_native_suffix_when_enabled() {
        let prefs = FimPreferences {
            use_native_ollama_suffix: true,
            ..FimPreferences::default()
        };
        let svc = FimCompletionService::new("http://127.0.0.1:11434", prefs.model, prefs);
        let body = svc
            .build_ollama_request_body("qwen2.5-coder:1.5b", "SELECT ", " FROM t", None)
            .unwrap();
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(json["raw"].is_null());
        assert_eq!(json["prompt"].as_str().unwrap(), "SELECT ");
        assert_eq!(json["suffix"].as_str().unwrap(), " FROM t");
    }

    #[test]
    fn a_completion_says_when_the_text_is_not_sql() {
        use sqlly_core::DatabaseType::{AnalysisServices, Kusto, Postgres};
        let prefs = FimPreferences {
            use_native_ollama_suffix: true,
            ..FimPreferences::default()
        };
        let own = |engine| {
            FimCompletionService::new("http://127.0.0.1:11434", prefs.model, prefs.clone())
                .for_engine(engine)
        };
        let sent = |engine| {
            own(engine)
                .build_ollama_request_body("m", "EVALUATE ", "", None)
                .unwrap()
        };
        assert!(sent(AnalysisServices).contains("The text is DAX, not SQL"));
        assert!(sent(Kusto).contains("The text is KQL, not SQL"));
        assert!(!sent(Postgres).contains("not SQL"));
        let asked = own(AnalysisServices).build_cloud_chat_user_prompt("EVALUATE ", "", None);
        assert!(asked.contains("Fill in the DAX") && !asked.contains("SQL"));
        // The same text in another language has a completion of its own.
        assert_ne!(own(AnalysisServices).cache_id(), own(Postgres).cache_id());
    }

    #[test]
    fn fim_malformed_json_falls_back_to_defaults() {
        let decoded: FimPreferences = serde_json::from_str("{ not json").unwrap_or_default();
        assert_eq!(decoded, FimPreferences::default());
    }
}
