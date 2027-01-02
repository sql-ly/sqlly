//! The provider-aware sign-in section for Lance / LanceDB connections whose
//! location is an object store (`s3://`, `az://`/`abfss://`, `gs://`) or a
//! managed LanceDB database (`db://`). Shared by the connection manager and
//! the connection editor: the host feeds it the location, asks it for the
//! cloud settings when it builds a profile, hands it the save so secrets go
//! to the keychain, and routes Test here for cloud locations.
//!
//! Secrets are typed into masked fields and leave this entity only as
//! keychain references (on save) or in-memory references on the throwaway
//! profile a test opens. A saved secret is never read back into a field.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash as _, Hasher as _};
use std::path::Path;

#[cfg(not(target_arch = "wasm32"))]
use gpui::Task;
use gpui::{
    AnyElement, Context, Entity, EventEmitter, IntoElement, Render, Subscription, Window, div,
    prelude::*, px,
};
use gpui_component::Disableable as _;
use gpui_component::Sizable as _;
use gpui_component::button::Button;
#[cfg(not(target_arch = "wasm32"))]
use gpui_component::button::ButtonVariants as _;
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::select::{Select, SelectEvent, SelectState};
use sqlly_core::ConnectionProfile;
use sqlly_core::lance_remote::{
    LanceRemoteConfig, LanceRemoteProvider, normalize_lance_remote_uri,
};
use uuid::Uuid;

use super::lance_cloud_model::{
    LanceCloudDraft, LanceSignIn, SecretMode, obsolete_secret_ids, provider_heading,
};
#[cfg(not(target_arch = "wasm32"))]
use super::lance_cloud_summary::{
    FailureKind, LanceTestSummary, capability_state_line, failure_explanation,
};
use crate::theme::Theme;
#[path = "lance_cloud_form_render.rs"]
mod render;

/// Emitted whenever the user edits a cloud field; the host marks its form
/// dirty and drops any stale test result.
pub(crate) enum LanceCloudFormEvent {
    Changed,
}

/// Progress and outcome of the last connection test.
#[cfg(not(target_arch = "wasm32"))]
enum TestState {
    Idle,
    Running,
    Cancelling,
    Passed(Box<LanceTestSummary>),
    Failed {
        kind: FailureKind,
        detail: String,
        raw_open: bool,
    },
    Cancelled,
}

/// Which text field an input edits.
#[derive(Clone, Copy)]
enum Field {
    Region,
    Endpoint,
    AzureAccount,
    AwsProfile,
    AccessKeyId,
    KeyFile,
    CaFile,
    Secret,
    SessionToken,
}

pub(crate) struct LanceCloudForm {
    /// Provider of the current location; `None` for local paths.
    provider: Option<LanceRemoteProvider>,
    /// The normalized location (empty when it does not parse).
    location: String,
    draft: LanceCloudDraft,
    sign_in_select: Entity<SelectState<Vec<String>>>,
    /// The select's items no longer match the provider or language.
    select_stale: bool,
    /// A save moved the typed secrets to the keychain; blank their fields.
    clear_secret_fields: bool,
    region_input: Entity<InputState>,
    endpoint_input: Entity<InputState>,
    azure_account_input: Entity<InputState>,
    aws_profile_input: Entity<InputState>,
    access_key_id_input: Entity<InputState>,
    key_file_input: Entity<InputState>,
    ca_file_input: Entity<InputState>,
    secret_input: Entity<InputState>,
    session_token_input: Entity<InputState>,
    #[cfg(not(target_arch = "wasm32"))]
    test: TestState,
    #[cfg(not(target_arch = "wasm32"))]
    test_generation: u64,
    #[cfg(not(target_arch = "wasm32"))]
    test_cancel: Option<tokio_util::sync::CancellationToken>,
    #[cfg(not(target_arch = "wasm32"))]
    file_prompt: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<LanceCloudFormEvent> for LanceCloudForm {}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for LanceCloudForm {
    fn drop(&mut self) {
        if let Some(token) = self.test_cancel.take() {
            token.cancel();
        }
    }
}

fn text_input(window: &mut Window, cx: &mut Context<InputState>) -> InputState {
    InputState::new(window, cx)
}

fn placeholder_input(
    window: &mut Window,
    cx: &mut Context<InputState>,
    key: &'static str,
) -> InputState {
    let placeholder = crate::localization::input_placeholder(window, cx, key);
    InputState::new(window, cx).placeholder(placeholder)
}

impl LanceCloudForm {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let region_input =
            cx.new(|cx| placeholder_input(window, cx, "lance.cloud_form.placeholder.region"));
        let endpoint_input =
            cx.new(|cx| placeholder_input(window, cx, "lance.cloud_form.placeholder.endpoint"));
        let azure_account_input = cx.new(|cx| text_input(window, cx));
        let aws_profile_input = cx.new(|cx| text_input(window, cx));
        let access_key_id_input = cx
            .new(|cx| placeholder_input(window, cx, "lance.cloud_form.placeholder.access_key_id"));
        let key_file_input =
            cx.new(|cx| placeholder_input(window, cx, "lance.cloud_form.placeholder.key_file"));
        let ca_file_input =
            cx.new(|cx| placeholder_input(window, cx, "lance.cloud_form.placeholder.ca_file"));
        let secret_input = cx.new(|cx| text_input(window, cx).masked(true));
        let session_token_input = cx.new(|cx| text_input(window, cx).masked(true));
        let sign_in_select = cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));

        let mut subscriptions = Vec::new();
        for (input, field) in [
            (&region_input, Field::Region),
            (&endpoint_input, Field::Endpoint),
            (&azure_account_input, Field::AzureAccount),
            (&aws_profile_input, Field::AwsProfile),
            (&access_key_id_input, Field::AccessKeyId),
            (&key_file_input, Field::KeyFile),
            (&ca_file_input, Field::CaFile),
            (&secret_input, Field::Secret),
            (&session_token_input, Field::SessionToken),
        ] {
            subscriptions.push(cx.subscribe_in(
                input,
                window,
                move |this: &mut Self, state, event: &InputEvent, _window, cx| {
                    if let InputEvent::Change = event {
                        let value = state.read(cx).value().to_string();
                        this.apply_text(field, value, cx);
                    }
                },
            ));
        }
        subscriptions.push(cx.subscribe_in(
            &sign_in_select,
            window,
            |this: &mut Self, select, event: &SelectEvent<Vec<String>>, _window, cx| {
                let SelectEvent::Confirm(value) = event;
                let Some(provider) = this.provider else {
                    return;
                };
                let Some(choice) = value
                    .as_ref()
                    .and_then(|_| crate::connection_editor::select_row(select, cx))
                    .and_then(|row| LanceSignIn::options(provider).get(row).copied())
                else {
                    return;
                };
                if this.draft.sign_in != choice {
                    this.draft.sign_in = choice;
                    this.changed(cx);
                }
            },
        ));
        subscriptions.push(
            cx.observe_global_in::<crate::localization::LocalizationChanged>(
                window,
                |this, _window, cx| {
                    this.select_stale = true;
                    cx.notify();
                },
            ),
        );

        let mut mint = Uuid::new_v4;
        Self {
            provider: None,
            location: String::new(),
            draft: LanceCloudDraft::new(LanceRemoteProvider::S3, &mut mint),
            sign_in_select,
            select_stale: true,
            clear_secret_fields: false,
            region_input,
            endpoint_input,
            azure_account_input,
            aws_profile_input,
            access_key_id_input,
            key_file_input,
            ca_file_input,
            secret_input,
            session_token_input,
            #[cfg(not(target_arch = "wasm32"))]
            test: TestState::Idle,
            #[cfg(not(target_arch = "wasm32"))]
            test_generation: 0,
            #[cfg(not(target_arch = "wasm32"))]
            test_cancel: None,
            #[cfg(not(target_arch = "wasm32"))]
            file_prompt: None,
            _subscriptions: subscriptions,
        }
    }

    fn apply_text(&mut self, field: Field, value: String, cx: &mut Context<Self>) {
        let draft = &mut self.draft;
        let slot = match field {
            Field::Region => &mut draft.region,
            Field::Endpoint => &mut draft.endpoint,
            Field::AzureAccount => &mut draft.azure_account,
            Field::AwsProfile => &mut draft.aws_profile,
            Field::AccessKeyId => &mut draft.access_key_id,
            Field::KeyFile => &mut draft.key_file,
            Field::CaFile => &mut draft.ca_file,
            Field::Secret => &mut draft.secret.entered,
            Field::SessionToken => &mut draft.session_token.entered,
        };
        // Programmatic loads set the draft first, so their echo is a no-op.
        if *slot != value {
            *slot = value;
            self.changed(cx);
        }
    }

    fn changed(&mut self, cx: &mut Context<Self>) {
        #[cfg(not(target_arch = "wasm32"))]
        if !matches!(self.test, TestState::Running | TestState::Cancelling) {
            self.test = TestState::Idle;
        }
        cx.emit(LanceCloudFormEvent::Changed);
        cx.notify();
    }

    /// Change-detection key for the host's unsaved-edits check. Hashed so
    /// plaintext secrets never enter the returned string.
    pub(crate) fn fingerprint(&self) -> String {
        let mut hasher = DefaultHasher::new();
        self.provider
            .as_ref()
            .map(std::mem::discriminant)
            .hash(&mut hasher);
        self.draft.hash_into(&mut hasher);
        format!("{:016x}", hasher.finish())
    }

    /// Whether the location is a cloud one, so this section applies.
    pub(crate) fn is_active(&self) -> bool {
        self.provider.is_some()
    }

    /// The cloud provider the location names, if any.
    pub(crate) fn provider(&self) -> Option<LanceRemoteProvider> {
        self.provider
    }

    /// Follow the host's location field. A provider change keeps what was
    /// typed but falls back to a sign-in choice the new provider offers.
    pub(crate) fn set_location(&mut self, server: &str, cx: &mut Context<Self>) {
        let parsed = sqlly_core::lance_remote::is_lance_remote_uri(server)
            .then(|| normalize_lance_remote_uri(server).ok())
            .flatten();
        let provider = parsed.as_ref().map(|(provider, _)| *provider);
        self.location = parsed.map(|(_, location)| location).unwrap_or_default();
        if provider != self.provider {
            self.provider = provider;
            if let Some(provider) = provider {
                self.draft.retarget(provider);
            }
            self.select_stale = true;
            self.reset_test();
        }
        cx.notify();
    }

    /// Load a saved, duplicated or new profile's cloud settings into the
    /// fields. Secret fields always start blank.
    pub(crate) fn load(
        &mut self,
        profile: &ConnectionProfile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut mint = Uuid::new_v4;
        self.draft = match &profile.lance_remote {
            Some(config) => {
                LanceCloudDraft::load(config, profile.tls_ca_file.as_deref(), &mut mint)
            }
            None => LanceCloudDraft::new(LanceRemoteProvider::S3, &mut mint),
        };
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.file_prompt = None;
        }
        self.provider = None;
        self.clear_secret_fields = false;
        self.set_location(&profile.server, cx);
        self.push_fields(window, cx);
    }

    /// Clear every field for a new connection.
    pub(crate) fn reset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut mint = Uuid::new_v4;
        self.draft =
            LanceCloudDraft::new(self.provider.unwrap_or(LanceRemoteProvider::S3), &mut mint);
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.file_prompt = None;
        }
        self.reset_test();
        self.clear_secret_fields = false;
        self.select_stale = true;
        self.push_fields(window, cx);
    }

    /// The loaded profile is an unsaved copy: its secrets were not copied
    /// and the section says so until they are entered again.
    pub(crate) fn mark_duplicate(&mut self, cx: &mut Context<Self>) {
        self.draft.duplicated = true;
        cx.notify();
    }

    fn push_fields(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let values = [
            (&self.region_input, self.draft.region.clone()),
            (&self.endpoint_input, self.draft.endpoint.clone()),
            (&self.azure_account_input, self.draft.azure_account.clone()),
            (&self.aws_profile_input, self.draft.aws_profile.clone()),
            (&self.access_key_id_input, self.draft.access_key_id.clone()),
            (&self.key_file_input, self.draft.key_file.clone()),
            (&self.ca_file_input, self.draft.ca_file.clone()),
            (&self.secret_input, self.draft.secret.entered.clone()),
            (
                &self.session_token_input,
                self.draft.session_token.entered.clone(),
            ),
        ];
        for (input, value) in values {
            input.update(cx, |state, cx| state.set_value(value, window, cx));
        }
        self.select_stale = true;
        cx.notify();
    }

    /// Cloud settings for the profile being built; `None` for local paths.
    pub(crate) fn remote_config(&self, mode: SecretMode) -> Option<LanceRemoteConfig> {
        self.provider
            .map(|provider| self.draft.config(provider, mode))
    }

    /// Put the cloud settings onto a built cloud profile: the managed CA
    /// file is the one TLS setting a cloud profile may carry.
    pub(crate) fn apply_tls(&self, profile: &mut ConnectionProfile) {
        if let Some(provider) = self.provider
            && profile.is_lance_remote()
        {
            profile.tls_ca_file = self.draft.ca_file(provider);
        }
    }

    /// Localized problems with the cloud fields. `check_files` also probes
    /// the key and CA files (Save / Test only, never every frame).
    pub(crate) fn issues(&self, check_files: bool) -> Vec<String> {
        let Some(provider) = self.provider else {
            return Vec::new();
        };
        let exists = |path: &Path| !check_files || path.is_file();
        self.draft
            .issues(provider, &self.location, exists)
            .into_iter()
            .map(|issue| issue.message())
            .collect()
    }

    /// Write every typed secret to the system credential store under the
    /// ids [`Self::remote_config`] referenced in `Save` mode. Called before
    /// the profile is stored; an error aborts the save.
    pub(crate) fn persist_secrets(&self) -> Result<(), String> {
        for (id, value) in self.draft.secret_writes() {
            crate::sql_credentials::store_password(id, &value).map_err(|error| {
                crate::localization::format(
                    "lance.cloud_form.keychain_write_failed",
                    &[("error", error.as_str())],
                )
            })?;
        }
        Ok(())
    }

    /// After the profile was stored: drop keychain entries the old settings
    /// used and the new ones do not (including every entry when a cloud
    /// connection was edited into a local path), and blank the secret fields
    /// when a cloud profile was saved.
    pub(crate) fn finish_save(
        &mut self,
        previous: Option<&LanceRemoteConfig>,
        saved: Option<&LanceRemoteConfig>,
        cx: &mut Context<Self>,
    ) {
        if let Some(previous) = previous {
            let ids = match saved {
                Some(saved) => obsolete_secret_ids(previous, saved),
                None => super::lance_cloud_model::keychain_secret_ids(previous),
            };
            for id in ids {
                let _ = crate::sql_credentials::delete_password(id);
            }
        }
        if let Some(saved) = saved {
            self.draft.mark_saved(saved);
            // The fields are blanked on the next render, which has a window.
            self.clear_secret_fields = true;
            cx.notify();
        }
    }

    fn reset_test(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            if let Some(token) = self.test_cancel.take() {
                token.cancel();
            }
            self.test_generation = self.test_generation.wrapping_add(1);
            self.test = TestState::Idle;
        }
    }

    /// Open `profile` (built in `Test` mode) read-only with a cancellable
    /// token and report who it signed in as and what it can do. Nothing is
    /// saved; a saved connection's health record is updated like any test.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn start_test(&mut self, profile: ConnectionProfile, cx: &mut Context<Self>) {
        self.reset_test();
        let generation = self.test_generation;
        let token = tokio_util::sync::CancellationToken::new();
        self.test_cancel = Some(token.clone());
        self.test = TestState::Running;
        let sign_in = self.draft.sign_in;
        let profile_id = profile.id.0;
        let work = crate::run_on_tokio(async move {
            sqlly_engines::lance::open_client_cancellable(&profile, token)
                .await
                .map(|client| LanceTestSummary::from_adapter(client.adapter(), sign_in))
        });
        cx.spawn(async move |this, cx| {
            let outcome = work.await;
            this.update(cx, |this, cx| {
                this.finish_test(generation, profile_id, outcome, cx)
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn finish_test(
        &mut self,
        generation: u64,
        profile_id: Uuid,
        outcome: sqlly_core::StudioResult<LanceTestSummary>,
        cx: &mut Context<Self>,
    ) {
        if generation != self.test_generation {
            return;
        }
        self.test_cancel = None;
        let store = crate::connection::ConnectionStore::global();
        let saved = store.get(profile_id).is_some();
        self.test = match outcome {
            Ok(summary) => {
                if saved {
                    store.record_test_success(profile_id, chrono::Utc::now());
                }
                TestState::Passed(Box::new(summary))
            }
            Err(sqlly_core::StudioError::QueryCancelled) => TestState::Cancelled,
            Err(error) => {
                let secrets = self.draft.typed_secrets();
                let detail = record_scrubbed_failure(store, profile_id, saved, &error, &secrets);
                TestState::Failed {
                    kind: FailureKind::from_error(&error),
                    detail,
                    raw_open: false,
                }
            }
        };
        cx.notify();
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn cancel_test(&mut self, cx: &mut Context<Self>) {
        if let TestState::Running = self.test
            && let Some(token) = &self.test_cancel
        {
            token.cancel();
            self.test = TestState::Cancelling;
            cx.notify();
        }
    }

    /// Whether a test is in flight (the host disables its own Test button).
    pub(crate) fn is_testing(&self) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        {
            matches!(self.test, TestState::Running | TestState::Cancelling)
        }
        #[cfg(target_arch = "wasm32")]
        {
            false
        }
    }
}

/// Redact `text` with the Lance remote redactor and scrub every typed secret.
#[cfg(not(target_arch = "wasm32"))]
fn scrub_and_redact(text: &str, secrets: &[String]) -> String {
    super::lance_cloud_model::scrub_secrets(&sqlly_lance::remote::redact_text(text), secrets)
}

/// Redact `error` with the Lance remote redactor and scrub every typed secret
/// before persisting a language-neutral/keyed record to `store` (when `saved`
/// is true) and returning the localized scrubbed detail for display.
#[cfg(not(target_arch = "wasm32"))]
fn record_scrubbed_failure(
    store: &crate::connection::ConnectionStore,
    profile_id: Uuid,
    saved: bool,
    error: &sqlly_core::StudioError,
    secrets: &[String],
) -> String {
    let raw_message = error.message();
    let detail = scrub_and_redact(&crate::localization::message(raw_message.clone()), secrets);
    if saved {
        let persisted = match raw_message.key() {
            Some(key) => raw_message.arguments().fold(
                sqlly_core::DisplayMessage::new(
                    key,
                    scrub_and_redact(raw_message.fallback(), secrets),
                ),
                |msg, (name, value)| msg.with_arg(name, scrub_and_redact(value, secrets)),
            ),
            None => {
                sqlly_core::DisplayMessage::raw(scrub_and_redact(raw_message.fallback(), secrets))
            }
        };
        store.record_failure_message(profile_id, chrono::Utc::now(), &persisted);
    }
    detail
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod failure_scrub_tests {
    use sqlly_core::lance_remote::{LanceRemoteConfig, LanceRemoteProvider};
    use sqlly_core::{ConnectionProfile, DatabaseType, StudioError};

    use super::*;

    #[test]
    fn persisted_test_failures_never_contain_typed_secrets() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store_path = dir.path().join("connection-store.json");
        let store = crate::connection::ConnectionStore::from_path(&store_path);
        let profile = ConnectionProfile::lance_remote(
            "s3-test",
            "s3://bucket/db",
            DatabaseType::LanceDb,
            LanceRemoteConfig::for_provider(LanceRemoteProvider::S3),
        )
        .expect("valid remote profile");
        let profile_id = profile.id.0;
        store.add(profile);

        let secret = "my-super-secret-typed-key-987654321";
        let token = "session-token-xyz-abcdef-123456";
        let error = StudioError::Authentication(format!(
            "rejected key {secret} with token {token} and Authorization: Bearer eyJfake.jwt.payload"
        ));
        let detail = record_scrubbed_failure(
            &store,
            profile_id,
            true,
            &error,
            &[secret.to_string(), token.to_string()],
        );
        assert!(!detail.contains(secret), "{detail}");
        assert!(!detail.contains(token), "{detail}");
        assert!(!detail.contains("eyJfake.jwt.payload"), "{detail}");

        let stored = store.get(profile_id).expect("saved profile");
        let persisted_summary = stored
            .status
            .last_error_summary
            .as_deref()
            .expect("failure recorded");
        assert!(!persisted_summary.contains(secret), "{persisted_summary}");
        assert!(!persisted_summary.contains(token), "{persisted_summary}");
        assert!(
            !persisted_summary.contains("eyJfake.jwt.payload"),
            "{persisted_summary}"
        );
        let persisted_message = stored
            .status
            .last_error_message
            .as_ref()
            .expect("keyed failure message recorded");
        assert_eq!(persisted_message.key, "services.errors.authentication");
        for (_, value) in &persisted_message.arguments {
            assert!(!value.contains(secret), "{value}");
            assert!(!value.contains(token), "{value}");
            assert!(!value.contains("eyJfake.jwt.payload"), "{value}");
        }

        let disk_json = std::fs::read_to_string(&store_path).expect("store json");
        assert!(!disk_json.contains(secret), "{disk_json}");
        assert!(!disk_json.contains(token), "{disk_json}");
        assert!(!disk_json.contains("eyJfake.jwt.payload"), "{disk_json}");
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod file_choice_tests {
    use sqlly_core::DatabaseType;
    use sqlly_core::lance_remote::{LanceRemoteConfig, LanceRemoteCredentials};
    use sqlly_core::{SecretProvider, SecretRef};

    use super::*;

    #[gpui::test]
    fn a_file_goes_only_to_the_connection_it_was_chosen_for(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        let profile = |name: &str| {
            ConnectionProfile::lance_remote(
                name,
                "s3://bucket/db",
                DatabaseType::LanceDb,
                LanceRemoteConfig::for_provider(LanceRemoteProvider::S3),
            )
            .unwrap()
        };
        let (form, cx) = cx.add_window_view(LanceCloudForm::new);
        for (switches, expected) in [(false, "/certs/a.pem"), (true, "")] {
            form.update_in(cx, |form, window, cx| {
                form.load(&profile("a"), window, cx);
                form.browse_file(Field::CaFile, window, cx);
                if switches {
                    form.load(&profile("b"), window, cx);
                }
            });
            cx.run_until_parked();
            cx.simulate_path_prompt_response(|_| Some(vec!["/certs/a.pem".into()]));
            cx.run_until_parked();
            form.read_with(cx, |form, cx| {
                assert_eq!(form.ca_file_input.read(cx).value().as_ref(), expected);
            });
        }
    }

    /// Chooses a file for `field` in the connection manager, saves, and
    /// returns the chosen path with the one the form shows after loading the
    /// connection again. `profile` gets the path saved before.
    fn choose_save_and_load(
        field: Field,
        profile: impl FnOnce(&std::path::Path) -> ConnectionProfile,
        cx: &mut gpui::TestAppContext,
    ) -> (String, String) {
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        keyring::mock::install();
        let dir = tempfile::tempdir().unwrap();
        let (old, new) = (dir.path().join("old.pem"), dir.path().join("new.pem"));
        std::fs::write(&old, "old").unwrap();
        std::fs::write(&new, "new").unwrap();
        let file = dir.path().join("connections.json");
        let saved = profile(&old);
        let id = saved.id.0;
        let store = crate::connection::ConnectionStore::from_path(&file);
        store.add(saved.clone());
        let _store = crate::connection::TestStoreGuard::with(store);
        let registry = crate::azure_registry::EntraAccountRegistryStore::from_path(
            dir.path().join("accounts.json"),
        )
        .unwrap();
        let (view, cx) = cx.add_window_view(|window, cx| {
            crate::connection_management::ConnectionManagement::new(
                crate::service_router::ServiceRouter::new(sqlly_services::Services::new()),
                crate::log_console::DiagnosticLog::new(
                    crate::log_console::DiagnosticLogLevel::Error,
                ),
                registry,
                window,
                cx,
            )
        });
        view.update_in(cx, |view, window, cx| {
            view.load_profile(saved, window, cx);
            view.lance_cloud
                .update(cx, |form, cx| form.browse_file(field, window, cx));
        });
        cx.run_until_parked();
        let answer = new.clone();
        cx.simulate_path_prompt_response(move |_| Some(vec![answer]));
        cx.run_until_parked();
        view.update_in(cx, |view, _, cx| {
            assert!(view.save_profile(cx), "{}", view.status_message);
        });
        cx.run_until_parked();

        let again = crate::connection::ConnectionStore::from_path(&file)
            .get(id)
            .expect("the saved connection");
        let shown = view.update_in(cx, |view, window, cx| {
            view.load_profile(again, window, cx);
            let form = view.lance_cloud.read(cx);
            let input = match field {
                Field::KeyFile => &form.key_file_input,
                _ => &form.ca_file_input,
            };
            input.read(cx).value().to_string()
        });
        (new.to_string_lossy().into_owned(), shown)
    }

    #[gpui::test]
    fn a_chosen_key_file_is_still_there_after_saving(cx: &mut gpui::TestAppContext) {
        let (chosen, shown) = choose_save_and_load(
            Field::KeyFile,
            |old| {
                let config = LanceRemoteConfig {
                    credentials: LanceRemoteCredentials::GcsServiceAccountFile {
                        path: old.to_path_buf(),
                    },
                    ..LanceRemoteConfig::for_provider(LanceRemoteProvider::Gcs)
                };
                ConnectionProfile::lance_remote(
                    "a",
                    "gs://bucket/db",
                    DatabaseType::LanceDb,
                    config,
                )
                .unwrap()
            },
            cx,
        );
        assert_eq!(shown, chosen);
    }

    #[gpui::test]
    fn a_chosen_ca_file_is_still_there_after_saving(cx: &mut gpui::TestAppContext) {
        let (chosen, shown) = choose_save_and_load(
            Field::CaFile,
            |old| {
                let config = LanceRemoteConfig {
                    region: Some("us-east-1".into()),
                    credentials: LanceRemoteCredentials::ApiKey {
                        secret_ref: SecretRef {
                            provider: SecretProvider::Environment,
                            key: "LANCEDB_API_KEY".into(),
                        },
                    },
                    ..LanceRemoteConfig::for_provider(LanceRemoteProvider::Managed)
                };
                let mut profile = ConnectionProfile::lance_remote(
                    "a",
                    "db://prod",
                    DatabaseType::LanceDb,
                    config,
                )
                .unwrap();
                profile.tls_ca_file = Some(old.to_path_buf());
                profile
            },
            cx,
        );
        assert_eq!(shown, chosen);
    }
}
