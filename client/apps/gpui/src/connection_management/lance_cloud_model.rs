//! Pure model behind the Lance cloud sign-in form (object stores and
//! managed LanceDB): form fields → [`LanceRemoteConfig`], validation, and
//! the keychain bookkeeping for secrets.
//!
//! Secrets never round-trip through the form. A saved secret is held only as
//! its keychain reference; a typed secret becomes a keychain reference on
//! save (the value goes to the credential store, never into the profile) and
//! an in-memory reference only on the throwaway profile a connection test
//! builds. No I/O here except the optional file-existence probe callers pass
//! in.

use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

use sqlly_core::lance_remote::{LanceRemoteConfig, LanceRemoteCredentials, LanceRemoteProvider};
use sqlly_core::{SecretProvider, SecretRef};
use uuid::Uuid;

/// How a cloud Lance connection signs in, one choice per form option.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum LanceSignIn {
    /// The provider's default identity chain; SQLLY stores nothing.
    Ambient,
    AwsProfile,
    AwsAccessKey,
    AzureCli,
    AzureAccountKey,
    AzureSas,
    GcsServiceAccountFile,
    GcsServiceAccountKey,
    ApiKey,
}

impl LanceSignIn {
    /// The sign-in choices `provider` offers, in display order.
    pub(crate) fn options(provider: LanceRemoteProvider) -> &'static [LanceSignIn] {
        match provider {
            LanceRemoteProvider::S3 => &[Self::Ambient, Self::AwsProfile, Self::AwsAccessKey],
            LanceRemoteProvider::Azure => &[
                Self::Ambient,
                Self::AzureCli,
                Self::AzureAccountKey,
                Self::AzureSas,
            ],
            LanceRemoteProvider::Gcs => &[
                Self::Ambient,
                Self::GcsServiceAccountFile,
                Self::GcsServiceAccountKey,
            ],
            LanceRemoteProvider::Managed => &[Self::ApiKey],
        }
    }

    /// The default choice for `provider` (ambient, or the managed API key).
    pub(crate) fn default_for(provider: LanceRemoteProvider) -> Self {
        Self::options(provider)[0]
    }

    fn from_credentials(credentials: &LanceRemoteCredentials) -> Self {
        match credentials {
            LanceRemoteCredentials::Ambient => Self::Ambient,
            LanceRemoteCredentials::AwsProfile { .. } => Self::AwsProfile,
            LanceRemoteCredentials::AwsAccessKey { .. } => Self::AwsAccessKey,
            LanceRemoteCredentials::AzureCli => Self::AzureCli,
            LanceRemoteCredentials::AzureAccountKey { .. } => Self::AzureAccountKey,
            LanceRemoteCredentials::AzureSasToken { .. } => Self::AzureSas,
            LanceRemoteCredentials::GcsServiceAccountFile { .. } => Self::GcsServiceAccountFile,
            LanceRemoteCredentials::GcsServiceAccountKey { .. } => Self::GcsServiceAccountKey,
            LanceRemoteCredentials::ApiKey { .. } => Self::ApiKey,
        }
    }

    /// Whether this choice needs the main secret field.
    pub(crate) fn uses_secret(self) -> bool {
        matches!(
            self,
            Self::AwsAccessKey
                | Self::AzureAccountKey
                | Self::AzureSas
                | Self::GcsServiceAccountKey
                | Self::ApiKey
        )
    }

    /// Option label in the sign-in select, worded for `provider`.
    pub(crate) fn label(self, provider: LanceRemoteProvider) -> String {
        crate::localization::text(match (self, provider) {
            (Self::Ambient, LanceRemoteProvider::Azure) => "lance.cloud_form.sign_in.azure_default",
            (Self::Ambient, LanceRemoteProvider::Gcs) => "lance.cloud_form.sign_in.gcs_default",
            (Self::Ambient, _) => "lance.cloud_form.sign_in.aws_default",
            (Self::AwsProfile, _) => "lance.cloud_form.sign_in.aws_profile",
            (Self::AwsAccessKey, _) => "lance.cloud_form.sign_in.aws_access_key",
            (Self::AzureCli, _) => "lance.cloud_form.sign_in.azure_cli",
            (Self::AzureAccountKey, _) => "lance.cloud_form.sign_in.azure_account_key",
            (Self::AzureSas, _) => "lance.cloud_form.sign_in.azure_sas",
            (Self::GcsServiceAccountFile, _) => "lance.cloud_form.sign_in.gcs_key_file",
            (Self::GcsServiceAccountKey, _) => "lance.cloud_form.sign_in.gcs_key",
            (Self::ApiKey, _) => "lance.cloud_form.sign_in.api_key",
        })
    }

    /// Label of the main secret field for this choice.
    pub(crate) fn secret_label(self) -> String {
        crate::localization::text(match self {
            Self::AzureAccountKey => "lance.cloud_form.secret_label.azure_account_key",
            Self::AzureSas => "lance.cloud_form.secret_label.azure_sas",
            Self::GcsServiceAccountKey => "lance.cloud_form.secret_label.gcs_key",
            Self::ApiKey => "lance.cloud_form.secret_label.api_key",
            _ => "lance.cloud_form.secret_label.aws_secret_access_key",
        })
    }
}

/// Which provider a location belongs to, as a section heading.
/// Catalog key for the location field's label when the location is a
/// cloud one: an object-store location or a managed LanceDB database
/// (`db://`). A local folder keeps the engine's directory label.
pub(crate) fn remote_location_label_key(
    engine: sqlly_core::DatabaseType,
    provider: LanceRemoteProvider,
) -> &'static str {
    match (provider, engine) {
        (LanceRemoteProvider::Managed, _) => "lance.connection.managed_location_label",
        (_, sqlly_core::DatabaseType::Lance) => "lance.connection.remote_dataset_location_label",
        _ => "lance.connection.remote_database_location_label",
    }
}

pub(crate) fn location_label(
    engine: sqlly_core::DatabaseType,
    provider: Option<LanceRemoteProvider>,
) -> String {
    match provider {
        Some(provider) => crate::localization::text(remote_location_label_key(engine, provider)),
        None => crate::engine_form::lance_directory_label(engine).unwrap_or_default(),
    }
}

pub(crate) fn provider_heading(provider: LanceRemoteProvider) -> String {
    crate::localization::text(match provider {
        LanceRemoteProvider::S3 => "lance.cloud_form.heading.s3",
        LanceRemoteProvider::Azure => "lance.cloud_form.heading.azure",
        LanceRemoteProvider::Gcs => "lance.cloud_form.heading.gcs",
        LanceRemoteProvider::Managed => "lance.cloud_form.heading.managed",
    })
}

/// Whether a profile secret goes into the saved profile (a keychain
/// reference) or onto a throwaway test profile (an in-memory reference).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SecretMode {
    Save,
    Test,
}

/// What the form knows about one secret: the keychain reference it was
/// loaded with (never its value), what the user typed since, and the
/// keychain id a typed value is saved under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SecretSlot {
    /// The saved keychain reference and the sign-in choice it belongs to.
    stored: Option<(SecretRef, LanceSignIn)>,
    /// Typed by the user and not yet saved.
    pub(crate) entered: String,
    /// Keychain id a typed value is written to: the stored entry's own id
    /// (so a re-entered key replaces it), or a fresh one.
    target: Uuid,
}

impl SecretSlot {
    fn empty(target: Uuid) -> Self {
        Self {
            stored: None,
            entered: String::new(),
            target,
        }
    }

    fn load(secret_ref: Option<&SecretRef>, sign_in: LanceSignIn, mint: Uuid) -> Self {
        let mut slot = Self::empty(mint);
        match secret_ref {
            Some(secret_ref) if secret_ref.provider == SecretProvider::MacOsKeychain => {
                if let Ok(id) = Uuid::parse_str(&secret_ref.key) {
                    slot.target = id;
                }
                slot.stored = Some((secret_ref.clone(), sign_in));
            }
            // A runtime clone can carry a value in memory: treat it as typed
            // so a save moves it into the keychain instead of the profile.
            Some(secret_ref)
                if secret_ref.provider == SecretProvider::InMemory
                    && !secret_ref.key.is_empty() =>
            {
                slot.entered = secret_ref.key.clone();
            }
            Some(secret_ref) if secret_ref.provider == SecretProvider::Environment => {
                slot.stored = Some((secret_ref.clone(), sign_in));
            }
            _ => {}
        }
        slot
    }

    /// Whether a saved secret backs `sign_in` (the field may stay blank).
    pub(crate) fn has_stored_for(&self, sign_in: LanceSignIn) -> bool {
        self.stored
            .as_ref()
            .is_some_and(|(_, owner)| *owner == sign_in)
    }

    fn has_value_for(&self, sign_in: LanceSignIn) -> bool {
        !self.entered.trim().is_empty() || self.has_stored_for(sign_in)
    }

    fn hash_into(&self, hasher: &mut impl Hasher) {
        self.stored
            .as_ref()
            .map(|(secret_ref, owner)| {
                (
                    std::mem::discriminant(&secret_ref.provider),
                    secret_ref.key.as_str(),
                    *owner,
                )
            })
            .hash(hasher);
        self.entered.hash(hasher);
        self.target.hash(hasher);
    }

    fn reference(&self, sign_in: LanceSignIn, mode: SecretMode) -> SecretRef {
        let entered = self.entered.trim();
        if !entered.is_empty() {
            return match mode {
                SecretMode::Save => SecretRef {
                    provider: SecretProvider::MacOsKeychain,
                    key: self.target.to_string(),
                },
                SecretMode::Test => SecretRef {
                    provider: SecretProvider::InMemory,
                    key: entered.to_string(),
                },
            };
        }
        match &self.stored {
            Some((secret_ref, owner)) if *owner == sign_in => secret_ref.clone(),
            _ => SecretRef::empty_in_memory(),
        }
    }
}

/// Something the user must fix before the cloud settings can be saved or
/// tested. Each has its own localized message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LanceCloudIssue {
    RegionRequired,
    HostRequiredForBareDatabase,
    ManagedHostMustUseHttps,
    EndpointInvalid,
    PlainHttpNeedsEmulatorOption,
    EmulatorOptionNeedsHttpEndpoint,
    AzureAccountRequired,
    AwsProfileRequired,
    AccessKeyIdRequired,
    SecretRequired,
    KeyFileRequired,
    KeyFileMissing,
    CaFileMissing,
}

impl LanceCloudIssue {
    pub(crate) fn message(self) -> String {
        crate::localization::text(match self {
            Self::RegionRequired => "lance.cloud_form.issue.region_required",
            Self::HostRequiredForBareDatabase => "lance.cloud_form.issue.host_required",
            Self::ManagedHostMustUseHttps => "lance.cloud_form.issue.managed_host_https",
            Self::EndpointInvalid => "lance.cloud_form.issue.endpoint_invalid",
            Self::PlainHttpNeedsEmulatorOption => "lance.cloud_form.issue.plain_http_needs_option",
            Self::EmulatorOptionNeedsHttpEndpoint => {
                "lance.cloud_form.issue.emulator_needs_http_endpoint"
            }
            Self::AzureAccountRequired => "lance.cloud_form.issue.azure_account_required",
            Self::AwsProfileRequired => "lance.cloud_form.issue.aws_profile_required",
            Self::AccessKeyIdRequired => "lance.cloud_form.issue.access_key_id_required",
            Self::SecretRequired => "lance.cloud_form.issue.secret_required",
            Self::KeyFileRequired => "lance.cloud_form.issue.key_file_required",
            Self::KeyFileMissing => "lance.cloud_form.issue.key_file_missing",
            Self::CaFileMissing => "lance.cloud_form.issue.ca_file_missing",
        })
    }
}

/// The cloud sign-in form's values. Plain strings, as typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LanceCloudDraft {
    pub(crate) sign_in: LanceSignIn,
    pub(crate) region: String,
    /// S3-compatible / Azure endpoint URL, or the managed Enterprise host.
    pub(crate) endpoint: String,
    /// Local emulator option: allow a plain `http://` endpoint.
    pub(crate) allow_http: bool,
    pub(crate) azure_account: String,
    pub(crate) aws_profile: String,
    pub(crate) access_key_id: String,
    pub(crate) key_file: String,
    /// Managed LanceDB only: custom CA certificate (PEM).
    pub(crate) ca_file: String,
    pub(crate) secret: SecretSlot,
    pub(crate) session_token: SecretSlot,
    /// The profile was duplicated: its secrets were deliberately not copied.
    pub(crate) duplicated: bool,
}

impl LanceCloudDraft {
    /// An empty draft for a new connection to `provider`.
    pub(crate) fn new(provider: LanceRemoteProvider, mint: &mut impl FnMut() -> Uuid) -> Self {
        Self {
            sign_in: LanceSignIn::default_for(provider),
            region: String::new(),
            endpoint: String::new(),
            allow_http: false,
            azure_account: String::new(),
            aws_profile: String::new(),
            access_key_id: String::new(),
            key_file: String::new(),
            ca_file: String::new(),
            secret: SecretSlot::empty(mint()),
            session_token: SecretSlot::empty(mint()),
            duplicated: false,
        }
    }

    /// The form for a saved (or duplicated) profile's cloud settings.
    pub(crate) fn load(
        config: &LanceRemoteConfig,
        ca_file: Option<&Path>,
        mint: &mut impl FnMut() -> Uuid,
    ) -> Self {
        let sign_in = LanceSignIn::from_credentials(&config.credentials);
        let mut draft = Self::new(config.provider, mint);
        draft.sign_in = sign_in;
        draft.region = config.region.clone().unwrap_or_default();
        draft.endpoint = config.endpoint.clone().unwrap_or_default();
        draft.allow_http = config.allow_http;
        draft.azure_account = config.azure_account.clone().unwrap_or_default();
        if config.provider.is_managed() {
            draft.ca_file = ca_file
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default();
        }
        match &config.credentials {
            LanceRemoteCredentials::AwsProfile { profile } => draft.aws_profile = profile.clone(),
            LanceRemoteCredentials::AwsAccessKey {
                access_key_id,
                secret_ref,
                session_token_ref,
            } => {
                draft.access_key_id = access_key_id.clone();
                draft.secret = SecretSlot::load(Some(secret_ref), sign_in, mint());
                draft.session_token = SecretSlot::load(session_token_ref.as_ref(), sign_in, mint());
            }
            LanceRemoteCredentials::AzureAccountKey { secret_ref }
            | LanceRemoteCredentials::AzureSasToken { secret_ref }
            | LanceRemoteCredentials::GcsServiceAccountKey { secret_ref }
            | LanceRemoteCredentials::ApiKey { secret_ref } => {
                draft.secret = SecretSlot::load(Some(secret_ref), sign_in, mint());
            }
            LanceRemoteCredentials::GcsServiceAccountFile { path } => {
                draft.key_file = path.to_string_lossy().into_owned();
            }
            LanceRemoteCredentials::Ambient | LanceRemoteCredentials::AzureCli => {}
        }
        draft
    }

    /// The sign-in choice that applies for `provider`, falling back to its
    /// default without mutating or cloning the draft.
    pub(crate) fn effective_sign_in(&self, provider: LanceRemoteProvider) -> LanceSignIn {
        if LanceSignIn::options(provider).contains(&self.sign_in) {
            self.sign_in
        } else {
            LanceSignIn::default_for(provider)
        }
    }

    /// Keep the draft valid for `provider`: a sign-in choice it does not
    /// offer falls back to the provider's default.
    pub(crate) fn retarget(&mut self, provider: LanceRemoteProvider) {
        self.sign_in = self.effective_sign_in(provider);
    }

    /// Feed every field (including typed secrets) into `hasher` for
    /// in-memory dirty detection without copying plaintext secrets into a
    /// formatted string.
    pub(crate) fn hash_into(&self, hasher: &mut impl Hasher) {
        self.sign_in.hash(hasher);
        self.region.hash(hasher);
        self.endpoint.hash(hasher);
        self.allow_http.hash(hasher);
        self.azure_account.hash(hasher);
        self.aws_profile.hash(hasher);
        self.access_key_id.hash(hasher);
        self.key_file.hash(hasher);
        self.ca_file.hash(hasher);
        self.secret.hash_into(hasher);
        self.session_token.hash_into(hasher);
        self.duplicated.hash(hasher);
    }

    /// Whether the duplicate notice applies: this is a copy and at least one
    /// secret its sign-in needs is blank.
    pub(crate) fn needs_reentry(&self) -> bool {
        self.duplicated && self.sign_in.uses_secret() && !self.secret.has_value_for(self.sign_in)
    }

    fn credentials(&self, sign_in: LanceSignIn, mode: SecretMode) -> LanceRemoteCredentials {
        let secret = || self.secret.reference(sign_in, mode);
        match sign_in {
            LanceSignIn::Ambient => LanceRemoteCredentials::Ambient,
            LanceSignIn::AwsProfile => LanceRemoteCredentials::AwsProfile {
                profile: self.aws_profile.trim().to_string(),
            },
            LanceSignIn::AwsAccessKey => LanceRemoteCredentials::AwsAccessKey {
                access_key_id: self.access_key_id.trim().to_string(),
                secret_ref: secret(),
                session_token_ref: self
                    .session_token
                    .has_value_for(sign_in)
                    .then(|| self.session_token.reference(sign_in, mode)),
            },
            LanceSignIn::AzureCli => LanceRemoteCredentials::AzureCli,
            LanceSignIn::AzureAccountKey => LanceRemoteCredentials::AzureAccountKey {
                secret_ref: secret(),
            },
            LanceSignIn::AzureSas => LanceRemoteCredentials::AzureSasToken {
                secret_ref: secret(),
            },
            LanceSignIn::GcsServiceAccountFile => LanceRemoteCredentials::GcsServiceAccountFile {
                path: PathBuf::from(self.key_file.trim()),
            },
            LanceSignIn::GcsServiceAccountKey => LanceRemoteCredentials::GcsServiceAccountKey {
                secret_ref: secret(),
            },
            LanceSignIn::ApiKey => LanceRemoteCredentials::ApiKey {
                secret_ref: secret(),
            },
        }
    }

    /// The profile settings for `provider`. Fields the provider does not
    /// use are left out, so a hidden field never leaks into the profile.
    pub(crate) fn config(
        &self,
        provider: LanceRemoteProvider,
        mode: SecretMode,
    ) -> LanceRemoteConfig {
        let opt = |value: &str| {
            let value = value.trim();
            (!value.is_empty()).then(|| value.to_string())
        };
        let sign_in = self.effective_sign_in(provider);
        let uses_endpoint = provider != LanceRemoteProvider::Gcs;
        let emulator = matches!(
            provider,
            LanceRemoteProvider::S3 | LanceRemoteProvider::Azure
        );
        LanceRemoteConfig {
            provider,
            region: matches!(
                provider,
                LanceRemoteProvider::S3 | LanceRemoteProvider::Managed
            )
            .then(|| opt(&self.region))
            .flatten(),
            endpoint: uses_endpoint.then(|| opt(&self.endpoint)).flatten(),
            allow_http: emulator && self.allow_http,
            azure_account: (provider == LanceRemoteProvider::Azure)
                .then(|| opt(&self.azure_account))
                .flatten(),
            credentials: self.credentials(sign_in, mode),
        }
    }

    /// The managed LanceDB CA certificate file, when one is set.
    pub(crate) fn ca_file(&self, provider: LanceRemoteProvider) -> Option<PathBuf> {
        let path = self.ca_file.trim();
        (provider.is_managed() && !path.is_empty()).then(|| PathBuf::from(path))
    }

    /// Typed secrets the current sign-in uses, with the keychain id each is
    /// saved under. Written to the credential store before the profile.
    pub(crate) fn secret_writes(&self) -> Vec<(Uuid, String)> {
        let mut writes = Vec::new();
        if self.sign_in.uses_secret() && !self.secret.entered.trim().is_empty() {
            writes.push((self.secret.target, self.secret.entered.trim().to_string()));
        }
        if self.sign_in == LanceSignIn::AwsAccessKey
            && !self.session_token.entered.trim().is_empty()
        {
            writes.push((
                self.session_token.target,
                self.session_token.entered.trim().to_string(),
            ));
        }
        writes
    }

    /// Typed secret values, for scrubbing them out of any error text.
    pub(crate) fn typed_secrets(&self) -> Vec<String> {
        [&self.secret.entered, &self.session_token.entered]
            .into_iter()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .collect()
    }

    /// After a successful save: the typed values now live in the keychain
    /// under the references `saved` holds, so the fields go blank again.
    pub(crate) fn mark_saved(&mut self, saved: &LanceRemoteConfig) {
        let sign_in = LanceSignIn::from_credentials(&saved.credentials);
        let refs = saved.credentials.secret_refs();
        let mut refs = refs.into_iter();
        let settle = |slot: &mut SecretSlot, secret_ref: Option<&SecretRef>| {
            if let Some(secret_ref) = secret_ref
                && secret_ref.provider == SecretProvider::MacOsKeychain
            {
                slot.stored = Some((secret_ref.clone(), sign_in));
            }
            slot.entered.clear();
        };
        settle(&mut self.secret, refs.next());
        settle(&mut self.session_token, refs.next());
        self.duplicated = false;
    }

    /// Problems to fix before saving or testing for `provider` at the
    /// normalized `location`. `file_exists` probes the key and CA files;
    /// pass `|_| true` where no file system check is wanted (every frame).
    pub(crate) fn issues(
        &self,
        provider: LanceRemoteProvider,
        location: &str,
        file_exists: impl Fn(&Path) -> bool,
    ) -> Vec<LanceCloudIssue> {
        let mut issues = Vec::new();
        let sign_in = self.effective_sign_in(provider);
        let endpoint = self.endpoint.trim().to_ascii_lowercase();
        match provider {
            LanceRemoteProvider::Managed => {
                if self.region.trim().is_empty() {
                    issues.push(LanceCloudIssue::RegionRequired);
                }
                if location == "db://" && endpoint.is_empty() {
                    issues.push(LanceCloudIssue::HostRequiredForBareDatabase);
                }
                if !endpoint.is_empty() && !endpoint.starts_with("https://") {
                    issues.push(LanceCloudIssue::ManagedHostMustUseHttps);
                }
                if let Some(ca) = self.ca_file(provider)
                    && !file_exists(&ca)
                {
                    issues.push(LanceCloudIssue::CaFileMissing);
                }
            }
            LanceRemoteProvider::S3 | LanceRemoteProvider::Azure => {
                let plain = endpoint.starts_with("http://");
                if !endpoint.is_empty() && !plain && !endpoint.starts_with("https://") {
                    issues.push(LanceCloudIssue::EndpointInvalid);
                }
                if plain && !self.allow_http {
                    issues.push(LanceCloudIssue::PlainHttpNeedsEmulatorOption);
                }
                if self.allow_http && !plain {
                    issues.push(LanceCloudIssue::EmulatorOptionNeedsHttpEndpoint);
                }
                if provider == LanceRemoteProvider::Azure
                    && self.azure_account.trim().is_empty()
                    && !location.starts_with("abfss://")
                {
                    issues.push(LanceCloudIssue::AzureAccountRequired);
                }
            }
            LanceRemoteProvider::Gcs => {}
        }
        match sign_in {
            LanceSignIn::AwsProfile if self.aws_profile.trim().is_empty() => {
                issues.push(LanceCloudIssue::AwsProfileRequired);
            }
            LanceSignIn::AwsAccessKey if self.access_key_id.trim().is_empty() => {
                issues.push(LanceCloudIssue::AccessKeyIdRequired);
            }
            LanceSignIn::GcsServiceAccountFile => {
                let path = self.key_file.trim();
                if path.is_empty() {
                    issues.push(LanceCloudIssue::KeyFileRequired);
                } else if !file_exists(Path::new(path)) {
                    issues.push(LanceCloudIssue::KeyFileMissing);
                }
            }
            _ => {}
        }
        if sign_in.uses_secret() && !self.secret.has_value_for(sign_in) {
            issues.push(LanceCloudIssue::SecretRequired);
        }
        issues
    }
}

/// Keychain entries `old` referenced that `new` no longer does; deleted
/// after a successful save so a changed sign-in leaves nothing behind.
pub(crate) fn obsolete_secret_ids(old: &LanceRemoteConfig, new: &LanceRemoteConfig) -> Vec<Uuid> {
    let kept: Vec<&SecretRef> = new.credentials.secret_refs();
    old.credentials
        .secret_refs()
        .into_iter()
        .filter(|secret_ref| secret_ref.provider == SecretProvider::MacOsKeychain)
        .filter(|secret_ref| !kept.contains(secret_ref))
        .filter_map(|secret_ref| Uuid::parse_str(&secret_ref.key).ok())
        .collect()
}

/// Every keychain entry `config` references; deleted when an existing cloud
/// connection is edited into a local path.
pub(crate) fn keychain_secret_ids(config: &LanceRemoteConfig) -> Vec<Uuid> {
    config
        .credentials
        .secret_refs()
        .into_iter()
        .filter(|secret_ref| secret_ref.provider == SecretProvider::MacOsKeychain)
        .filter_map(|secret_ref| Uuid::parse_str(&secret_ref.key).ok())
        .collect()
}

/// `text` with every typed secret replaced, for error messages. The engine
/// already redacts what it reports; this also covers a secret the user typed
/// into a field it does not belong in.
pub(crate) fn scrub_secrets(text: &str, secrets: &[String]) -> String {
    secrets
        .iter()
        .filter(|secret| secret.len() >= 4)
        .fold(text.to_string(), |text, secret| {
            text.replace(secret.as_str(), "••••")
        })
}

#[cfg(test)]
#[path = "lance_cloud_model_tests.rs"]
mod tests;
