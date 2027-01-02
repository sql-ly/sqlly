//! The secret manager section of the connection editor: where the password,
//! and optionally the user name, of a connection is kept. The editor holds
//! one [`VaultForm`] and lets it finish the profile it built
//! ([`VaultForm::apply`]).
//!
//! Nothing here is a secret. The section describes an [`ExternalSecret`];
//! the value is read when the connection opens.

use gpui::{
    AnyElement, Context, Entity, EventEmitter, IntoElement, Render, Subscription, Window, div,
    prelude::*, px,
};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::select::{Select, SelectEvent, SelectState};
use sqlly_core::external_secret::{ExternalSecret, VaultLogin, VaultSecret};
use sqlly_core::{AuthenticationType, ConnectionProfile, DatabaseType, DisplayMessage};

use crate::localization;
use crate::theme::Theme;

/// Whether the section applies to `engine`: its driver signs in with a
/// password or token this app hands it. Warehouses have their own sign-in
/// section, and Kusto, semantic models and the document stores do not read
/// references.
pub(crate) fn offered(engine: DatabaseType) -> bool {
    sqlly_core::release::is_released(sqlly_core::release::Feature::Vault)
        && !engine.is_kql()
        && !engine.is_dax()
        && !engine.is_document_store()
        && !engine.is_lance()
        && !crate::engine_form::is_warehouse(engine)
        && !crate::engine_form::is_file_engine(engine)
}

/// Saving a connection in the editor, where the secret and the server are
/// both in view, is the person's agreement to send one to the other.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn allow_saved(profile: &ConnectionProfile) -> Result<(), String> {
    // The approval is for the way it will connect. A profile whose tunnel is
    // gone cannot connect, so there is nothing to allow.
    let mut profile = profile.clone();
    if crate::connection::ConnectionStore::resolve_tunnel_profile(&mut profile).is_ok()
        && sqlly_services::vault::needs_approval(&profile)
    {
        sqlly_services::vault::approve(&profile).map_err(|e| localization::message(e.message()))?;
    }
    Ok(())
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn allow_saved(_: &ConnectionProfile) -> Result<(), String> {
    Ok(())
}

/// Where the password comes from, in the order of the picker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    Off,
    OnePassword,
    VaultKv2,
    VaultKv1,
    VaultDynamic,
    VaultStatic,
    Aws,
    Azure,
    Ccp,
    Conjur,
}

impl Source {
    const ALL: [Self; 10] = [
        Self::Off,
        Self::OnePassword,
        Self::VaultKv2,
        Self::VaultKv1,
        Self::VaultDynamic,
        Self::VaultStatic,
        Self::Aws,
        Self::Azure,
        Self::Ccp,
        Self::Conjur,
    ];

    /// Product names are not translated.
    fn label(self) -> String {
        match self {
            Self::Off => localization::text("workbench.vault.form.source_off"),
            Self::OnePassword => "1Password".to_string(),
            Self::VaultKv2 => localization::text("workbench.vault.form.source_vault_kv2"),
            Self::VaultKv1 => localization::text("workbench.vault.form.source_vault_kv1"),
            Self::VaultDynamic => localization::text("workbench.vault.form.source_vault_dynamic"),
            Self::VaultStatic => localization::text("workbench.vault.form.source_vault_static"),
            Self::Aws => "AWS Secrets Manager".to_string(),
            Self::Azure => "Azure Key Vault".to_string(),
            Self::Ccp => "CyberArk Central Credential Provider".to_string(),
            Self::Conjur => "CyberArk Conjur".to_string(),
        }
    }

    /// How SQLLY signs in to the provider.
    fn note(self) -> Option<String> {
        Some(match self {
            Self::Off => return None,
            Self::OnePassword => localization::text("workbench.vault.form.note_one_password"),
            Self::VaultKv2 | Self::VaultKv1 | Self::VaultDynamic | Self::VaultStatic => {
                localization::text("workbench.vault.form.note_vault")
            }
            Self::Aws => localization::text("workbench.vault.form.note_aws"),
            Self::Azure => localization::text("workbench.vault.form.note_azure"),
            Self::Ccp => localization::text("workbench.vault.form.note_ccp"),
            Self::Conjur => localization::text("workbench.vault.form.note_conjur"),
        })
    }

    fn fields(self) -> &'static [Field] {
        match self {
            Self::Off => &[],
            Self::OnePassword => &[Field::Reference, Field::UserReference, Field::Account],
            Self::VaultKv2 => &[
                Field::Address,
                Field::Namespace,
                Field::Mount,
                Field::Path,
                Field::PasswordKey,
                Field::UserKey,
                Field::Version,
                Field::RoleId,
                Field::RoleMount,
            ],
            Self::VaultKv1 => &[
                Field::Address,
                Field::Namespace,
                Field::Mount,
                Field::Path,
                Field::PasswordKey,
                Field::UserKey,
                Field::RoleId,
                Field::RoleMount,
            ],
            Self::VaultDynamic | Self::VaultStatic => &[
                Field::Address,
                Field::Namespace,
                Field::Mount,
                Field::Role,
                Field::RoleId,
                Field::RoleMount,
            ],
            Self::Aws => &[
                Field::SecretName,
                Field::Region,
                Field::Profile,
                Field::PasswordKey,
                Field::UserKey,
            ],
            Self::Azure => &[
                Field::Address,
                Field::SecretName,
                Field::Version,
                Field::UserSecret,
                Field::Tenant,
            ],
            Self::Ccp => &[
                Field::Address,
                Field::AppId,
                Field::Safe,
                Field::Object,
                Field::CertFile,
            ],
            Self::Conjur => &[
                Field::Address,
                Field::Account,
                Field::Login,
                Field::Variable,
                Field::UserVariable,
            ],
        }
    }

    /// Whether the reference cannot be complete without `field`.
    fn requires(self, field: Field) -> bool {
        match field {
            Field::Account => self == Self::Conjur,
            // An AWS secret may be the password itself.
            Field::PasswordKey => self != Self::Aws,
            Field::UserReference
            | Field::Namespace
            | Field::UserKey
            | Field::Version
            | Field::RoleId
            | Field::RoleMount
            | Field::Profile
            | Field::UserSecret
            | Field::Tenant
            | Field::CertFile
            | Field::UserVariable => false,
            Field::Reference
            | Field::Address
            | Field::Mount
            | Field::Path
            | Field::Role
            | Field::SecretName
            | Field::Region
            | Field::AppId
            | Field::Safe
            | Field::Object
            | Field::Login
            | Field::Variable => true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
enum Field {
    Reference,
    UserReference,
    Account,
    Address,
    Namespace,
    Mount,
    Path,
    PasswordKey,
    UserKey,
    Version,
    Role,
    RoleId,
    RoleMount,
    SecretName,
    Region,
    Profile,
    UserSecret,
    Tenant,
    AppId,
    Safe,
    Object,
    CertFile,
    Login,
    Variable,
    UserVariable,
}

impl Field {
    const ALL: [Self; 25] = [
        Self::Reference,
        Self::UserReference,
        Self::Account,
        Self::Address,
        Self::Namespace,
        Self::Mount,
        Self::Path,
        Self::PasswordKey,
        Self::UserKey,
        Self::Version,
        Self::Role,
        Self::RoleId,
        Self::RoleMount,
        Self::SecretName,
        Self::Region,
        Self::Profile,
        Self::UserSecret,
        Self::Tenant,
        Self::AppId,
        Self::Safe,
        Self::Object,
        Self::CertFile,
        Self::Login,
        Self::Variable,
        Self::UserVariable,
    ];

    fn label(self) -> String {
        localization::text(match self {
            Self::Reference => "workbench.vault.form.field_reference",
            Self::UserReference => "workbench.vault.form.field_user_reference",
            Self::Account => "workbench.vault.form.field_account",
            Self::Address => "workbench.vault.form.field_address",
            Self::Namespace => "workbench.vault.form.field_namespace",
            Self::Mount => "workbench.vault.form.field_mount",
            Self::Path => "workbench.vault.form.field_path",
            Self::PasswordKey => "workbench.vault.form.field_password_key",
            Self::UserKey => "workbench.vault.form.field_user_key",
            Self::Version => "workbench.vault.form.field_version",
            Self::Role => "workbench.vault.form.field_role",
            Self::RoleId => "workbench.vault.form.field_role_id",
            Self::RoleMount => "workbench.vault.form.field_role_mount",
            Self::SecretName => "workbench.vault.form.field_secret_name",
            Self::Region => "workbench.vault.form.field_region",
            Self::Profile => "workbench.vault.form.field_profile",
            Self::UserSecret => "workbench.vault.form.field_user_secret",
            Self::Tenant => "workbench.vault.form.field_tenant",
            Self::AppId => "workbench.vault.form.field_app_id",
            Self::Safe => "workbench.vault.form.field_safe",
            Self::Object => "workbench.vault.form.field_object",
            Self::CertFile => "workbench.vault.form.field_cert_file",
            Self::Login => "workbench.vault.form.field_login",
            Self::Variable => "workbench.vault.form.field_variable",
            Self::UserVariable => "workbench.vault.form.field_user_variable",
        })
    }

    /// Example text, technical forms only.
    fn example(self, source: Source) -> &'static str {
        match self {
            Self::Reference => "op://Production/Orders DB/password",
            Self::UserReference => "op://Production/Orders DB/username",
            Self::Account if source == Source::Conjur => "my-org",
            Self::Account => "my-team.1password.com",
            Self::Address if source == Source::Azure => "https://my-vault.vault.azure.net",
            Self::Address if source == Source::Ccp => "https://ccp.example.com",
            Self::Address if source == Source::Conjur => "https://conjur.example.com",
            Self::Address => "https://vault.example.com:8200",
            Self::Namespace => "admin/team",
            Self::Mount if matches!(source, Source::VaultDynamic | Source::VaultStatic) => {
                "database"
            }
            Self::Mount => "secret",
            Self::Path => "prod/orders",
            Self::PasswordKey => "password",
            Self::UserKey => "username",
            Self::Version | Self::CertFile | Self::Tenant => "",
            Self::Role => "readonly",
            Self::RoleId => "",
            Self::RoleMount => "approle",
            Self::SecretName => "prod-orders",
            Self::Region => "us-east-1",
            Self::Profile => "default",
            Self::UserSecret => "prod-orders-user",
            Self::AppId => "SQLLY",
            Self::Safe => "Databases",
            Self::Object => "orders-app",
            Self::Login => "host/sqlly",
            Self::Variable => "prod/orders/password",
            Self::UserVariable => "prod/orders/username",
        }
    }
}

/// What the section's fields hold, independent of any window.
#[derive(Debug, Clone)]
struct VaultDraft {
    source: Source,
    values: [String; Field::ALL.len()],
    /// CyberArk CCP returns the account's user name with its password.
    use_username: bool,
    /// A reference that cannot be read, kept as it is until another source
    /// is chosen, so opening and saving a connection never loses it.
    unreadable: Option<sqlly_core::SecretRef>,
}

impl Default for VaultDraft {
    fn default() -> Self {
        Self {
            source: Source::Off,
            values: Default::default(),
            use_username: false,
            unreadable: None,
        }
    }
}

impl VaultDraft {
    fn get(&self, field: Field) -> &str {
        self.values[field as usize].trim()
    }

    fn set(&mut self, field: Field, value: impl Into<String>) {
        self.values[field as usize] = value.into();
    }

    fn optional(&self, field: Field) -> Option<String> {
        Some(self.get(field).to_string()).filter(|text| !text.is_empty())
    }

    fn load(profile: &ConnectionProfile) -> Self {
        let mut draft = Self::default();
        match ExternalSecret::of_profile(profile) {
            None => {}
            Some(Ok(secret)) => draft.load_secret(secret),
            Some(Err(_)) => draft.unreadable = profile.authentication.secret_ref().cloned(),
        }
        draft
    }

    fn load_secret(&mut self, secret: ExternalSecret) {
        let mut put = |field: Field, value: Option<String>| {
            self.values[field as usize] = value.unwrap_or_default();
        };
        self.source = match secret {
            ExternalSecret::OnePassword {
                reference,
                username_reference,
                account,
            } => {
                put(Field::Reference, Some(reference));
                put(Field::UserReference, username_reference);
                put(Field::Account, account);
                Source::OnePassword
            }
            ExternalSecret::HashicorpVault {
                address,
                namespace,
                login,
                secret,
            } => {
                put(Field::Address, Some(address));
                put(Field::Namespace, namespace);
                if let VaultLogin::AppRole { role_id, mount } = login {
                    put(Field::RoleId, Some(role_id));
                    put(Field::RoleMount, Some(mount));
                }
                match secret {
                    VaultSecret::Kv1 {
                        mount,
                        path,
                        password_field,
                        username_field,
                    } => {
                        put(Field::Mount, Some(mount));
                        put(Field::Path, Some(path));
                        put(Field::PasswordKey, Some(password_field));
                        put(Field::UserKey, username_field);
                        Source::VaultKv1
                    }
                    VaultSecret::Kv2 {
                        mount,
                        path,
                        password_field,
                        username_field,
                        version,
                    } => {
                        put(Field::Mount, Some(mount));
                        put(Field::Path, Some(path));
                        put(Field::PasswordKey, Some(password_field));
                        put(Field::UserKey, username_field);
                        put(Field::Version, version.map(|version| version.to_string()));
                        Source::VaultKv2
                    }
                    VaultSecret::DatabaseDynamic { mount, role } => {
                        put(Field::Mount, Some(mount));
                        put(Field::Role, Some(role));
                        Source::VaultDynamic
                    }
                    VaultSecret::DatabaseStatic { mount, role } => {
                        put(Field::Mount, Some(mount));
                        put(Field::Role, Some(role));
                        Source::VaultStatic
                    }
                }
            }
            ExternalSecret::AwsSecretsManager {
                secret_id,
                region,
                profile,
                password_field,
                username_field,
            } => {
                put(Field::SecretName, Some(secret_id));
                put(Field::Region, Some(region));
                put(Field::Profile, profile);
                put(Field::PasswordKey, password_field);
                put(Field::UserKey, username_field);
                Source::Aws
            }
            ExternalSecret::AzureKeyVault {
                vault_url,
                secret,
                version,
                username_secret,
                tenant,
            } => {
                put(Field::Address, Some(vault_url));
                put(Field::SecretName, Some(secret));
                put(Field::Version, version);
                put(Field::UserSecret, username_secret);
                put(Field::Tenant, tenant);
                Source::Azure
            }
            ExternalSecret::CyberarkCcp {
                address,
                app_id,
                safe,
                object,
                client_cert_file,
                use_username,
            } => {
                put(Field::Address, Some(address));
                put(Field::AppId, Some(app_id));
                put(Field::Safe, Some(safe));
                put(Field::Object, Some(object));
                put(Field::CertFile, client_cert_file);
                self.use_username = use_username;
                Source::Ccp
            }
            ExternalSecret::CyberarkConjur {
                address,
                account,
                login,
                variable,
                username_variable,
            } => {
                put(Field::Address, Some(address));
                put(Field::Account, Some(account));
                put(Field::Login, Some(login));
                put(Field::Variable, Some(variable));
                put(Field::UserVariable, username_variable);
                Source::Conjur
            }
        };
    }

    /// The reference the fields describe; `None` when the section is off.
    fn build(&self) -> Result<Option<ExternalSecret>, DisplayMessage> {
        let text = |field| self.get(field).to_string();
        let vault = |secret| {
            Ok(ExternalSecret::HashicorpVault {
                address: text(Field::Address),
                namespace: self.optional(Field::Namespace),
                login: match self.optional(Field::RoleId) {
                    Some(role_id) => VaultLogin::AppRole {
                        role_id,
                        mount: self
                            .optional(Field::RoleMount)
                            .unwrap_or_else(|| "approle".to_string()),
                    },
                    None => VaultLogin::Token,
                },
                secret,
            })
        };
        let secret: Result<ExternalSecret, DisplayMessage> = match self.source {
            Source::Off => return Ok(None),
            Source::OnePassword => Ok(ExternalSecret::OnePassword {
                reference: text(Field::Reference),
                username_reference: self.optional(Field::UserReference),
                account: self.optional(Field::Account),
            }),
            Source::VaultKv2 => vault(VaultSecret::Kv2 {
                mount: text(Field::Mount),
                path: text(Field::Path),
                password_field: text(Field::PasswordKey),
                username_field: self.optional(Field::UserKey),
                version: self
                    .optional(Field::Version)
                    .map(|version| {
                        version.parse::<u32>().map_err(|_| {
                            localization::deferred_text("workbench.vault.errors.version")
                        })
                    })
                    .transpose()?,
            }),
            Source::VaultKv1 => vault(VaultSecret::Kv1 {
                mount: text(Field::Mount),
                path: text(Field::Path),
                password_field: text(Field::PasswordKey),
                username_field: self.optional(Field::UserKey),
            }),
            Source::VaultDynamic => vault(VaultSecret::DatabaseDynamic {
                mount: text(Field::Mount),
                role: text(Field::Role),
            }),
            Source::VaultStatic => vault(VaultSecret::DatabaseStatic {
                mount: text(Field::Mount),
                role: text(Field::Role),
            }),
            Source::Aws => Ok(ExternalSecret::AwsSecretsManager {
                secret_id: text(Field::SecretName),
                region: text(Field::Region),
                profile: self.optional(Field::Profile),
                password_field: self.optional(Field::PasswordKey),
                username_field: self.optional(Field::UserKey),
            }),
            Source::Azure => Ok(ExternalSecret::AzureKeyVault {
                vault_url: text(Field::Address),
                secret: text(Field::SecretName),
                version: self.optional(Field::Version),
                username_secret: self.optional(Field::UserSecret),
                tenant: self.optional(Field::Tenant),
            }),
            Source::Ccp => Ok(ExternalSecret::CyberarkCcp {
                address: text(Field::Address),
                app_id: text(Field::AppId),
                safe: text(Field::Safe),
                object: text(Field::Object),
                client_cert_file: self.optional(Field::CertFile),
                use_username: self.use_username,
            }),
            Source::Conjur => Ok(ExternalSecret::CyberarkConjur {
                address: text(Field::Address),
                account: text(Field::Account),
                login: text(Field::Login),
                variable: text(Field::Variable),
                username_variable: self.optional(Field::UserVariable),
            }),
        };
        let secret = secret?;
        match secret.problem() {
            Some(problem) => Err(problem),
            None => Ok(Some(secret)),
        }
    }

    /// The first field left blank that the source needs.
    fn blank_field(&self) -> Option<Field> {
        self.source
            .fields()
            .iter()
            .copied()
            .find(|field| self.source.requires(*field) && self.get(*field).is_empty())
    }

    fn supplies_username(&self) -> bool {
        match self.source {
            Source::Off => false,
            Source::VaultDynamic | Source::VaultStatic => true,
            Source::Ccp => self.use_username,
            Source::OnePassword => !self.get(Field::UserReference).is_empty(),
            Source::VaultKv2 | Source::VaultKv1 | Source::Aws => {
                !self.get(Field::UserKey).is_empty()
            }
            Source::Azure => !self.get(Field::UserSecret).is_empty(),
            Source::Conjur => !self.get(Field::UserVariable).is_empty(),
        }
    }

    fn is_active(&self) -> bool {
        self.source != Source::Off || self.unreadable.is_some()
    }
}

/// Any edit in the section.
pub(crate) struct VaultFormChanged;

pub(crate) struct VaultForm {
    draft: VaultDraft,
    inputs: Vec<Entity<InputState>>,
    source_select: Entity<SelectState<Vec<String>>>,
    /// Labels or the chosen row no longer match the draft or the language.
    select_stale: bool,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<VaultFormChanged> for VaultForm {}

impl VaultForm {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut subscriptions = Vec::new();
        let mut inputs = Vec::new();
        for field in Field::ALL {
            let input = cx.new(|cx| InputState::new(window, cx));
            subscriptions.push(cx.subscribe_in(
                &input,
                window,
                move |this: &mut Self, state, event: &InputEvent, _window, cx| {
                    if let InputEvent::Change = event {
                        let value = state.read(cx).value().to_string();
                        // Loading writes the draft first, so its echo
                        // changes nothing.
                        if this.draft.values[field as usize] != value {
                            this.draft.set(field, value);
                            this.changed(cx);
                        }
                    }
                },
            ));
            inputs.push(input);
        }
        let source_select = cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        subscriptions.push(cx.subscribe_in(
            &source_select,
            window,
            |this: &mut Self, select, _: &SelectEvent<Vec<String>>, window, cx| {
                let row = crate::connection_editor::select_row(select, cx);
                if let Some(source) = row.and_then(|row| Source::ALL.get(row))
                    && (this.draft.source != *source || this.draft.unreadable.is_some())
                {
                    this.draft.source = *source;
                    this.draft.unreadable = None;
                    this.push_placeholders(window, cx);
                    this.changed(cx);
                }
            },
        ));
        subscriptions.push(cx.observe_global_in::<localization::LocalizationChanged>(
            window,
            |this, _window, cx| {
                this.select_stale = true;
                cx.notify();
            },
        ));
        Self {
            draft: VaultDraft::default(),
            inputs,
            source_select,
            select_stale: true,
            _subscriptions: subscriptions,
        }
    }

    fn changed(&mut self, cx: &mut Context<Self>) {
        cx.emit(VaultFormChanged);
        cx.notify();
    }

    pub(crate) fn load(
        &mut self,
        profile: &ConnectionProfile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.draft = VaultDraft::load(profile);
        self.select_stale = true;
        for (value, input) in self.draft.values.iter().zip(&self.inputs) {
            let value = value.clone();
            input.update(cx, |state, cx| state.set_value(value, window, cx));
        }
        self.push_placeholders(window, cx);
        cx.notify();
    }

    fn push_placeholders(&self, window: &mut Window, cx: &mut Context<Self>) {
        for (field, input) in Field::ALL.into_iter().zip(&self.inputs) {
            let example = field.example(self.draft.source);
            input.update(cx, |state, cx| state.set_placeholder(example, window, cx));
        }
    }

    /// Whether the password comes from here and not from the password field.
    pub(crate) fn is_active(&self) -> bool {
        self.draft.is_active()
    }

    pub(crate) fn supplies_username(&self, engine: DatabaseType) -> bool {
        offered(engine) && self.draft.supplies_username()
    }

    /// Point `profile` at the secret; the error is ready to show. Does
    /// nothing when the section is off or the sign-in takes no password.
    /// `username` is what the User name field holds, which may be blank when
    /// the secret manager supplies the name.
    pub(crate) fn apply(
        &self,
        profile: &mut ConnectionProfile,
        username: &str,
    ) -> Result<(), String> {
        let takes_secret = matches!(
            profile.authentication,
            AuthenticationType::SqlLogin { .. } | AuthenticationType::AuthToken { .. }
        );
        if !takes_secret || !offered(profile.database_type) || !self.is_active() {
            return Ok(());
        }
        let reference = match &self.draft.unreadable {
            Some(reference) => reference.clone(),
            None => {
                if let Some(field) = self.draft.blank_field() {
                    return Err(localization::format(
                        "workbench.vault.errors.field_required",
                        &[("field", field.label().as_str())],
                    ));
                }
                match self.draft.build().map_err(localization::message)? {
                    Some(secret) => secret.to_secret_ref(),
                    None => return Ok(()),
                }
            }
        };
        if self.draft.supplies_username()
            && let AuthenticationType::SqlLogin { username: name, .. } = &mut profile.authentication
        {
            *name = username.trim().to_string();
        }
        if let Some(slot) = profile.authentication.secret_ref_mut() {
            *slot = reference;
        }
        Ok(())
    }

    /// Change-detection key. A reference holds no secret.
    pub(crate) fn fingerprint(&self) -> String {
        format!("{:?}", self.draft)
    }

    fn sync_select(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.select_stale = false;
        let row = Source::ALL
            .iter()
            .position(|source| *source == self.draft.source)
            .filter(|_| self.draft.unreadable.is_none());
        let labels: Vec<String> = Source::ALL.iter().map(|source| source.label()).collect();
        self.source_select.update(cx, |state, cx| {
            state.set_items(labels, window, cx);
            state.set_selected_index(row.map(gpui_component::IndexPath::new), window, cx);
        });
    }

    fn labeled(label: String, control: impl IntoElement) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(4.0)))
            .child(
                div()
                    .text_size(px(Theme::font_size()))
                    .text_color(Theme::text_dim())
                    .child(label),
            )
            .child(control)
            .into_any_element()
    }

    fn note(text: String) -> AnyElement {
        div()
            .text_size(px(Theme::font_size_ratio(0.85)))
            .text_color(Theme::text_dim())
            .whitespace_normal()
            .child(text)
            .into_any_element()
    }
}

impl Render for VaultForm {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.select_stale {
            self.sync_select(window, cx);
        }
        let source = self.draft.source;
        let mut rows = vec![Self::labeled(
            localization::text("workbench.vault.form.source_label"),
            Select::new(&self.source_select),
        )];
        if self.draft.unreadable.is_some() {
            rows.push(Self::note(localization::text(
                "workbench.vault.errors.invalid_reference",
            )));
        }
        for field in source.fields() {
            let label = if source.requires(*field) {
                field.label()
            } else {
                localization::format(
                    "workbench.vault.form.optional_field",
                    &[("field", field.label().as_str())],
                )
            };
            rows.push(Self::labeled(
                label,
                Input::new(&self.inputs[*field as usize]).font_family(Theme::editor_font_family()),
            ));
        }
        if source == Source::Ccp {
            rows.push(
                Checkbox::new("vault-use-username")
                    .checked(self.draft.use_username)
                    .label(localization::text("workbench.vault.form.use_username"))
                    .tab_stop(true)
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.draft.use_username = *checked;
                        this.changed(cx);
                    }))
                    .into_any_element(),
            );
        }
        rows.extend(source.note().map(Self::note));
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(10.0)))
            .text_color(Theme::text())
            .children(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Choosing a secret manager for any other engine would save a
    /// connection that cannot open.
    #[test]
    fn it_is_offered_only_where_the_driver_reads_references() {
        if !sqlly_core::release::is_released(sqlly_core::release::Feature::Vault) {
            return;
        }
        for engine in [
            DatabaseType::SqlServer,
            DatabaseType::Postgres,
            DatabaseType::Oracle,
            DatabaseType::Redis,
            DatabaseType::LibSql,
        ] {
            assert!(offered(engine), "{engine:?}");
        }
        for engine in [
            DatabaseType::MongoDb,
            DatabaseType::Cassandra,
            DatabaseType::Snowflake,
            DatabaseType::Sqlite,
        ] {
            assert!(!offered(engine), "{engine:?}");
        }
    }

    #[test]
    fn fields_are_stored_under_their_own_index() {
        for (index, field) in Field::ALL.into_iter().enumerate() {
            assert_eq!(field as usize, index);
        }
    }

    #[test]
    fn every_kind_of_reference_loads_and_saves_unchanged() {
        for text in [
            r#"{"provider":"one_password","reference":"op://a/b/c","username_reference":"op://a/b/d","account":"x"}"#,
            r#"{"provider":"hashicorp_vault","address":"https://v.example.com","namespace":"n","login":{"method":"app_role","role_id":"r","mount":"m"},"secret":{"kind":"kv2","mount":"kv","path":"a/b","password_field":"p","username_field":"u","version":4}}"#,
            r#"{"provider":"hashicorp_vault","address":"https://v.example.com","secret":{"kind":"kv1","mount":"kv","path":"a","password_field":"p"}}"#,
            r#"{"provider":"hashicorp_vault","address":"https://v.example.com","secret":{"kind":"database_dynamic","mount":"db","role":"r"}}"#,
            r#"{"provider":"hashicorp_vault","address":"https://v.example.com","secret":{"kind":"database_static","mount":"db","role":"r"}}"#,
            r#"{"provider":"aws_secrets_manager","secret_id":"s","region":"eu-west-1","profile":"p","password_field":"a","username_field":"b"}"#,
            r#"{"provider":"azure_key_vault","vault_url":"https://x.vault.azure.net","secret":"s","version":"v","username_secret":"u","tenant":"t"}"#,
            r#"{"provider":"cyberark_ccp","address":"https://c.example.com","app_id":"a","safe":"s","object":"o","client_cert_file":"/c.pem","use_username":true}"#,
            r#"{"provider":"cyberark_conjur","address":"https://c.example.com","account":"a","login":"host/x","variable":"v","username_variable":"u"}"#,
        ] {
            let secret = ExternalSecret::parse(text).expect(text);
            let mut draft = VaultDraft::default();
            draft.load_secret(secret.clone());
            assert_eq!(draft.supplies_username(), secret.supplies_username());
            assert_eq!(draft.blank_field(), None, "{text}");
            assert_eq!(draft.build().unwrap(), Some(secret));
        }
    }

    #[test]
    fn a_damaged_reference_is_kept_and_not_shown_as_off() {
        let reference = sqlly_core::SecretRef {
            provider: sqlly_core::SecretProvider::External,
            key: r#"{"provider":"from_the_future"}"#.to_string(),
        };
        let profile = ConnectionProfile::sql_login("p", "db", "u", reference.clone());
        let draft = VaultDraft::load(&profile);
        assert!(draft.is_active());
        assert_eq!(draft.unreadable, Some(reference));
    }

    #[test]
    fn a_blank_required_field_is_named() {
        let mut draft = VaultDraft {
            source: Source::VaultDynamic,
            ..VaultDraft::default()
        };
        assert_eq!(draft.blank_field(), Some(Field::Address));
        draft.set(Field::Address, "https://v.example.com");
        draft.set(Field::Mount, "database");
        assert_eq!(draft.blank_field(), Some(Field::Role));
    }
}
