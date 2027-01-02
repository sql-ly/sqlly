//! The warehouse section of the connection forms: engine settings and every
//! sign-in choice for Snowflake, BigQuery, Databricks SQL and Amazon
//! Redshift. The connection editor and the connection manager each hold one
//! [`WarehouseForm`], tell it the engine, and let it finish the profile they
//! built ([`WarehouseForm::apply`]).
//!
//! Secrets are typed into one masked field and leave this entity only as a
//! keyring reference (on save) or an in-memory reference on the throwaway
//! profile a test opens. A saved secret is never read back into the field.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash as _, Hasher as _};
use std::path::PathBuf;

#[cfg(not(target_arch = "wasm32"))]
use gpui::Task;
use gpui::{
    AnyElement, Context, Entity, EventEmitter, IntoElement, Render, Subscription, Window, div,
    prelude::*, px,
};
#[cfg(not(target_arch = "wasm32"))]
use gpui_component::Disableable as _;
use gpui_component::button::Button;
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_component::select::{Select, SelectEvent, SelectState};
#[cfg(not(target_arch = "wasm32"))]
use sqlly_core::cloud_profile_discovery::{AwsProfileInfo, list_aws_profiles};
#[cfg(target_arch = "wasm32")]
use wasm_aws_profiles::{AwsProfileInfo, list_aws_profiles};

/// The browser build can't read `~/.aws/config`, so the Redshift IAM profile
/// picker there always falls back to the plain text field.
#[cfg(target_arch = "wasm32")]
mod wasm_aws_profiles {
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) struct AwsProfileInfo {
        pub(super) name: String,
        pub(super) region: Option<String>,
        pub(super) sso_start_url: Option<String>,
        pub(super) role_arn: Option<String>,
    }

    pub(super) fn list_aws_profiles() -> Vec<AwsProfileInfo> {
        Vec::new()
    }
}
use sqlly_core::warehouse::{
    BigQuerySettings, DatabricksSettings, RedshiftDeployment, RedshiftSettings, SnowflakeSettings,
    WarehouseAuth, WarehouseSettings, is_warehouse_host,
};
use sqlly_core::{
    AuthenticationType, ConnectionProfile, DatabaseType, SecretProvider, SecretRef, TlsMode,
};
use uuid::Uuid;

pub(crate) use crate::connection_management::lance_cloud_model::SecretMode;
use crate::engine_form::{is_http_warehouse, is_warehouse, server_placeholder};
use crate::theme::Theme;

const GIB: u64 = 1024 * 1024 * 1024;

/// A text field of the section. Some are shared between engines or sign-ins:
/// `Schema` (Snowflake, Databricks), `Username` and `KeyPath`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum Field {
    Warehouse,
    Role,
    Schema,
    QueryTag,
    BillingProject,
    DefaultDataset,
    ExtraProjects,
    Location,
    SpendCap,
    PricePerTib,
    WarehouseId,
    ClusterId,
    Workgroup,
    Region,
    Username,
    KeyPath,
    ClientId,
    RedirectPort,
    Secret,
    Impersonate,
    AwsProfile,
}

impl Field {
    pub(crate) const ALL: [Field; 21] = [
        Field::Warehouse,
        Field::Role,
        Field::Schema,
        Field::QueryTag,
        Field::BillingProject,
        Field::DefaultDataset,
        Field::ExtraProjects,
        Field::Location,
        Field::SpendCap,
        Field::PricePerTib,
        Field::WarehouseId,
        Field::ClusterId,
        Field::Workgroup,
        Field::Region,
        Field::Username,
        Field::KeyPath,
        Field::ClientId,
        Field::RedirectPort,
        Field::Secret,
        Field::Impersonate,
        Field::AwsProfile,
    ];

    /// Example text, technical forms only.
    fn example(self, engine: DatabaseType) -> &'static str {
        match self {
            Field::Warehouse => "COMPUTE_WH",
            Field::Role => "ANALYST",
            Field::Schema if engine == DatabaseType::Databricks => "default",
            Field::Schema => "PUBLIC",
            Field::QueryTag => "sqlly-analytics",
            Field::BillingProject => "my-billing-project",
            Field::DefaultDataset => "analytics",
            Field::ExtraProjects => "shared-data, bigquery-public-data",
            Field::Location => "EU",
            Field::SpendCap => "100",
            Field::PricePerTib => "6.25",
            Field::WarehouseId => "1234567890abcdef",
            Field::ClusterId => "my-cluster",
            Field::Workgroup => "my-workgroup",
            Field::Region => "us-east-1",
            Field::Username if engine == DatabaseType::Redshift => "awsuser",
            Field::Username => "JSMITH",
            Field::KeyPath if engine == DatabaseType::BigQuery => "/path/to/key.json",
            Field::KeyPath => "/path/to/rsa_key.p8",
            Field::ClientId | Field::Secret => "",
            Field::RedirectPort => "8020",
            Field::Impersonate => "name@project.iam.gserviceaccount.com",
            Field::AwsProfile => "default",
        }
    }
}

/// How the connection signs in. The order in [`Self::options`] is the order
/// of the picker; the first is the engine's default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum WarehouseSignIn {
    Browser,
    KeyPair,
    AccessToken,
    ServicePrincipal,
    GoogleDefault,
    GoogleKeyFile,
    Password,
    AwsIam,
}

impl WarehouseSignIn {
    pub(crate) fn options(engine: DatabaseType) -> &'static [Self] {
        match engine {
            DatabaseType::Snowflake => &[Self::Browser, Self::KeyPair, Self::AccessToken],
            DatabaseType::BigQuery => &[Self::GoogleDefault, Self::GoogleKeyFile, Self::Browser],
            // A browser sign-in needs an app the company registers first, so
            // the choice that works straight away leads.
            DatabaseType::Databricks => &[Self::AccessToken, Self::Browser, Self::ServicePrincipal],
            DatabaseType::Redshift => &[Self::Password, Self::AwsIam],
            _ => &[],
        }
    }

    fn label(self) -> String {
        crate::localization::text(match self {
            Self::Browser => "warehouse.form.sign_in.browser",
            Self::KeyPair => "warehouse.form.sign_in.key_pair",
            Self::AccessToken => "warehouse.form.sign_in.access_token",
            Self::ServicePrincipal => "warehouse.form.sign_in.service_principal",
            Self::GoogleDefault => "warehouse.form.sign_in.google_default",
            Self::GoogleKeyFile => "warehouse.form.sign_in.google_key_file",
            Self::Password => "warehouse.form.sign_in.password",
            Self::AwsIam => "warehouse.form.sign_in.aws_iam",
        })
    }

    pub(crate) fn fields(self) -> &'static [Field] {
        match self {
            Self::Browser => &[Field::ClientId, Field::Secret, Field::RedirectPort],
            Self::KeyPair => &[Field::Username, Field::KeyPath, Field::Secret],
            Self::AccessToken => &[Field::Secret],
            Self::ServicePrincipal => &[Field::ClientId, Field::Secret],
            Self::GoogleDefault => &[Field::Impersonate],
            Self::GoogleKeyFile => &[Field::KeyPath, Field::Impersonate],
            Self::Password => &[Field::Username, Field::Secret],
            Self::AwsIam => &[Field::AwsProfile, Field::Username],
        }
    }

    pub(crate) fn fields_for(self, engine: DatabaseType) -> &'static [Field] {
        match (self, engine) {
            (Self::Browser, DatabaseType::BigQuery) => &[
                Field::ClientId,
                Field::Secret,
                Field::RedirectPort,
                Field::Impersonate,
            ],
            _ => self.fields(),
        }
    }

    /// Snowflake and Databricks both ship a public OAuth client any app may use
    /// (`LOCAL_APPLICATION` and `databricks-cli`); BigQuery needs one the
    /// user's company registered.
    pub(crate) fn needs_own_client(self, engine: DatabaseType) -> bool {
        self == Self::Browser && engine == DatabaseType::BigQuery
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum DeploymentChoice {
    Detect,
    Provisioned,
    Serverless,
}

impl DeploymentChoice {
    const ALL: [Self; 3] = [Self::Detect, Self::Provisioned, Self::Serverless];

    fn label(self) -> String {
        crate::localization::text(match self {
            Self::Detect => "warehouse.form.deployment.detect",
            Self::Provisioned => "warehouse.form.deployment.provisioned",
            Self::Serverless => "warehouse.form.deployment.serverless",
        })
    }
}

/// Why the section cannot be saved or tested yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WarehouseIssue {
    Host(DatabaseType),
    BillingProject,
    WarehouseId,
    ClusterId,
    Workgroup,
    Username,
    KeyPath,
    OwnClientId(DatabaseType),
    ClientId,
    Secret,
    RedirectPort,
    SpendCap,
    Price,
}

impl WarehouseIssue {
    pub(crate) fn message(self) -> String {
        match self {
            Self::Host(engine) => crate::localization::format(
                "warehouse.form.issue.host",
                &[
                    ("engine_name", engine.display_name()),
                    ("example", server_placeholder(engine)),
                ],
            ),
            Self::OwnClientId(engine) => crate::localization::format(
                "warehouse.form.issue.own_client_id",
                &[("engine_name", engine.display_name())],
            ),
            other => crate::localization::text(match other {
                Self::BillingProject => "warehouse.form.issue.billing_project",
                Self::WarehouseId => "warehouse.form.issue.warehouse_id",
                Self::ClusterId => "warehouse.form.issue.cluster_id",
                Self::Workgroup => "warehouse.form.issue.workgroup",
                Self::Username => "warehouse.form.issue.username",
                Self::KeyPath => "warehouse.form.issue.key_path",
                Self::ClientId => "warehouse.form.issue.client_id",
                Self::Secret => "warehouse.form.issue.secret",
                Self::RedirectPort => "warehouse.form.issue.redirect_port",
                Self::SpendCap => "warehouse.form.issue.spend_cap",
                Self::Price | Self::Host(_) | Self::OwnClientId(_) => "warehouse.form.issue.price",
            }),
        }
    }
}

/// The host a pasted address names: scheme and path removed, so a workspace
/// URL copied from the browser works. Anything odd is left in place for
/// [`is_warehouse_host`] to refuse.
pub(crate) fn normalized_host(server: &str) -> &str {
    let text = server.trim();
    let text = text.split_once("://").map_or(text, |(_, rest)| rest);
    text.split(['/', '?', '#']).next().unwrap_or_default()
}

/// The id in a warehouse's HTTP path (`/sql/1.0/warehouses/<id>`), or the
/// text itself when it is already an id.
fn warehouse_id(text: &str) -> &str {
    let text = text.trim().trim_end_matches('/');
    text.rsplit('/').next().unwrap_or(text)
}

fn gib_text(bytes: u64) -> String {
    if bytes.is_multiple_of(GIB) {
        (bytes / GIB).to_string()
    } else {
        format!("{:.3}", bytes as f64 / GIB as f64)
    }
}

fn parse_gib(text: &str) -> Option<u64> {
    let value: f64 = text.trim().parse().ok()?;
    let bytes = value * GIB as f64;
    (bytes.is_finite() && bytes >= 1.0 && bytes < i64::MAX as f64).then_some(bytes as u64)
}

/// Dollars typed with up to two decimals, as cents.
fn parse_cents(text: &str) -> Option<u32> {
    let (whole, part) = text.trim().split_once('.').unwrap_or((text.trim(), ""));
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    if whole.is_empty() || part.len() > 2 || !digits(whole) || !digits(part) {
        return None;
    }
    let cents: u32 = format!("{part:0<2}").parse().ok()?;
    whole
        .parse::<u32>()
        .ok()?
        .checked_mul(100)?
        .checked_add(cents)
}

fn optional(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// What the section's fields hold, independent of any window. Deliberately
/// not `Debug`: it carries a typed secret.
#[derive(Clone)]
pub(crate) struct WarehouseDraft {
    engine: DatabaseType,
    sign_in: WarehouseSignIn,
    values: [String; Field::ALL.len()],
    deployment: DeploymentChoice,
    /// Off means an explicit "no cap", never an empty field.
    cap_on: bool,
    /// The cap as loaded and the text it was shown as, so an untouched field
    /// saves the exact number of bytes.
    loaded_cap: Option<(String, u64)>,
    /// Whether BigQuery may reuse cached query results (`true` by default).
    use_query_cache: bool,
    /// Request read-only Google Drive scope for BigQuery Google Sheets external tables.
    include_drive_scope: bool,
    /// Keep a BigQuery session alive across queries so TEMP tables persist.
    use_session: bool,
    start_without_asking: bool,
    /// The keyring entry the profile was loaded with and the sign-in it
    /// belongs to; useless to any other sign-in.
    stored: Option<(WarehouseSignIn, Uuid)>,
    /// A secret manager reference the profile was loaded with. This section
    /// has no control for it; it stays until a secret is typed.
    external: Option<(WarehouseSignIn, SecretRef)>,
    fresh: Uuid,
    duplicated: bool,
}

impl WarehouseDraft {
    /// `None` when `engine` is not a warehouse.
    pub(crate) fn new(engine: DatabaseType) -> Option<Self> {
        let sign_in = *WarehouseSignIn::options(engine).first()?;
        let mut draft = Self {
            engine,
            sign_in,
            values: Default::default(),
            deployment: DeploymentChoice::Detect,
            cap_on: true,
            loaded_cap: None,
            use_query_cache: true,
            include_drive_scope: false,
            use_session: false,
            start_without_asking: false,
            stored: None,
            external: None,
            fresh: Uuid::new_v4(),
            duplicated: false,
        };
        draft.load_settings(&WarehouseSettings::default_for(engine)?);
        Some(draft)
    }

    pub(crate) fn load(profile: &ConnectionProfile) -> Option<Self> {
        let mut draft = Self::new(profile.database_type)?;
        if let Some(settings) = profile
            .warehouse
            .as_ref()
            .filter(|s| s.engine() == profile.database_type)
        {
            draft.load_settings(settings);
        }
        draft.load_authentication(&profile.authentication);
        Some(draft)
    }

    pub(crate) fn get(&self, field: Field) -> &str {
        &self.values[field as usize]
    }

    pub(crate) fn set(&mut self, field: Field, value: impl Into<String>) {
        self.values[field as usize] = value.into();
    }

    fn set_optional(&mut self, field: Field, value: &Option<String>) {
        self.set(field, value.clone().unwrap_or_default());
    }

    fn load_settings(&mut self, settings: &WarehouseSettings) {
        match settings {
            WarehouseSettings::Snowflake(s) => {
                self.set_optional(Field::Warehouse, &s.warehouse);
                self.set_optional(Field::Role, &s.role);
                self.set_optional(Field::Schema, &s.schema);
                self.set_optional(Field::QueryTag, &s.query_tag);
            }
            WarehouseSettings::BigQuery(s) => {
                self.set(Field::BillingProject, s.billing_project.clone());
                self.set_optional(Field::DefaultDataset, &s.default_dataset);
                self.set(Field::ExtraProjects, s.extra_projects.join(", "));
                self.set_optional(Field::Location, &s.location);
                self.cap_on = s.maximum_bytes_billed.is_some();
                self.loaded_cap = s.maximum_bytes_billed.map(|b| (gib_text(b), b));
                let cap = self.loaded_cap.clone().map(|(text, _)| text);
                self.set_optional(Field::SpendCap, &cap);
                let price = s
                    .cents_per_tib
                    .map(|cents| format!("{}.{:02}", cents / 100, cents % 100));
                self.set_optional(Field::PricePerTib, &price);
                self.use_query_cache = s.use_query_cache.unwrap_or(true);
                self.include_drive_scope = s.include_drive_scope;
                self.use_session = s.use_session;
            }
            WarehouseSettings::Databricks(s) => {
                self.set(Field::WarehouseId, s.warehouse_id.clone());
                self.set_optional(Field::Schema, &s.schema);
                self.start_without_asking = s.start_without_asking;
            }
            WarehouseSettings::Redshift(s) => {
                self.set_optional(Field::Region, &s.region);
                self.deployment = match &s.deployment {
                    RedshiftDeployment::Detect => DeploymentChoice::Detect,
                    RedshiftDeployment::Provisioned { cluster_id } => {
                        self.set(Field::ClusterId, cluster_id.clone());
                        DeploymentChoice::Provisioned
                    }
                    RedshiftDeployment::Serverless { workgroup } => {
                        self.set(Field::Workgroup, workgroup.clone());
                        DeploymentChoice::Serverless
                    }
                };
            }
        }
    }

    fn load_authentication(&mut self, auth: &AuthenticationType) {
        let sign_in = match auth {
            AuthenticationType::SqlLogin { username, .. } => {
                self.set(Field::Username, username.clone());
                WarehouseSignIn::Password
            }
            AuthenticationType::AuthToken { .. } => WarehouseSignIn::AccessToken,
            AuthenticationType::Warehouse(auth) => match auth {
                WarehouseAuth::SnowflakeKeyPair {
                    username, key_path, ..
                } => {
                    self.set(Field::Username, username.clone());
                    self.set(Field::KeyPath, key_path.to_string_lossy());
                    WarehouseSignIn::KeyPair
                }
                WarehouseAuth::BrowserOAuth {
                    client_id,
                    redirect_port,
                    impersonate,
                    ..
                } => {
                    self.set(Field::ClientId, client_id.clone());
                    self.set_optional(Field::RedirectPort, &redirect_port.map(|p| p.to_string()));
                    self.set_optional(Field::Impersonate, impersonate);
                    WarehouseSignIn::Browser
                }
                WarehouseAuth::ClientCredentials { client_id, .. } => {
                    self.set(Field::ClientId, client_id.clone());
                    WarehouseSignIn::ServicePrincipal
                }
                WarehouseAuth::GoogleDefault { impersonate } => {
                    self.set_optional(Field::Impersonate, impersonate);
                    WarehouseSignIn::GoogleDefault
                }
                WarehouseAuth::GoogleServiceAccountFile { path, impersonate } => {
                    self.set(Field::KeyPath, path.to_string_lossy());
                    self.set_optional(Field::Impersonate, impersonate);
                    WarehouseSignIn::GoogleKeyFile
                }
                WarehouseAuth::RedshiftIam { profile, db_user } => {
                    self.set_optional(Field::AwsProfile, profile);
                    self.set(Field::Username, db_user.clone());
                    WarehouseSignIn::AwsIam
                }
                // Azure Data Explorer only, which has its own section.
                WarehouseAuth::AzureCli { .. }
                | WarehouseAuth::AzureManagedIdentity { .. }
                | WarehouseAuth::AzureServicePrincipal { .. }
                | WarehouseAuth::AzureServicePrincipalCertificate { .. } => return,
            },
            _ => return,
        };
        if !WarehouseSignIn::options(self.engine).contains(&sign_in) {
            return;
        }
        self.sign_in = sign_in;
        if let Some(secret) = auth.secret_ref() {
            match secret.provider {
                SecretProvider::InMemory => self.set(Field::Secret, secret.key.clone()),
                SecretProvider::External => self.external = Some((sign_in, secret.clone())),
                _ => {
                    self.stored = Uuid::parse_str(&secret.key).ok().map(|id| (sign_in, id));
                }
            }
        }
    }

    /// Switching sign-in drops the typed secret: a passphrase must never be
    /// sent as a token.
    pub(crate) fn set_sign_in(&mut self, sign_in: WarehouseSignIn) {
        if self.sign_in != sign_in {
            self.sign_in = sign_in;
            self.set(Field::Secret, "");
        }
    }

    fn prefill(
        &mut self,
        username: Option<&str>,
        secret: Option<&str>,
        warehouse: Option<&WarehouseSettings>,
        warehouse_auth: Option<&WarehouseAuth>,
    ) {
        if let Some(settings) = warehouse.filter(|s| s.engine() == self.engine) {
            self.load_settings(settings);
        }
        if let Some(auth) = warehouse_auth {
            self.load_authentication(&AuthenticationType::Warehouse(auth.clone()));
            if let Some(user) = username
                && self.sign_in.fields().contains(&Field::Username)
                && self.get(Field::Username).is_empty()
            {
                self.set(Field::Username, user);
            }
            if let Some(secret) = secret
                && self.sign_in.fields().contains(&Field::Secret)
            {
                self.set(Field::Secret, secret);
            }
            return;
        }
        let takes_secret = match self.engine {
            DatabaseType::Redshift => Some(WarehouseSignIn::Password),
            DatabaseType::Snowflake | DatabaseType::Databricks => {
                Some(WarehouseSignIn::AccessToken)
            }
            _ => None,
        };
        if self.engine == DatabaseType::Redshift {
            self.set(Field::Username, username.unwrap_or_default());
        }
        if let (Some(sign_in), Some(secret)) = (takes_secret, secret) {
            self.set_sign_in(sign_in);
            self.set(Field::Secret, secret);
        }
    }

    fn stored_id(&self) -> Option<Uuid> {
        self.stored
            .filter(|(sign_in, _)| *sign_in == self.sign_in)
            .map(|(_, id)| id)
    }

    /// The typed secret and the keyring id a save puts it under.
    pub(crate) fn secret_write(&self) -> Option<(Uuid, String)> {
        let typed = self.get(Field::Secret).trim();
        (self.sign_in.fields().contains(&Field::Secret) && !typed.is_empty())
            .then(|| (self.stored_id().unwrap_or(self.fresh), typed.to_string()))
    }

    fn secret_ref(&self, mode: SecretMode) -> SecretRef {
        let keyring = |id: Uuid| SecretRef {
            provider: SecretProvider::MacOsKeychain,
            key: id.to_string(),
        };
        match (self.secret_write(), mode) {
            (Some((id, _)), SecretMode::Save) => keyring(id),
            (Some((_, typed)), SecretMode::Test) => SecretRef {
                provider: SecretProvider::InMemory,
                key: typed,
            },
            (None, _) => match &self.external {
                Some((sign_in, reference)) if *sign_in == self.sign_in => reference.clone(),
                _ => self
                    .stored_id()
                    .map_or_else(SecretRef::empty_in_memory, keyring),
            },
        }
    }

    fn required(&self, field: Field, issue: WarehouseIssue) -> Result<String, WarehouseIssue> {
        optional(self.get(field)).ok_or(issue)
    }

    pub(crate) fn settings(&self) -> Result<WarehouseSettings, WarehouseIssue> {
        let opt = |field| optional(self.get(field));
        Ok(match self.engine {
            DatabaseType::Snowflake => WarehouseSettings::Snowflake(SnowflakeSettings {
                warehouse: opt(Field::Warehouse),
                role: opt(Field::Role),
                schema: opt(Field::Schema),
                query_tag: opt(Field::QueryTag),
            }),
            DatabaseType::BigQuery => {
                let cap_text = self.get(Field::SpendCap);
                let maximum_bytes_billed = match &self.loaded_cap {
                    _ if !self.cap_on => None,
                    Some((text, bytes)) if text == cap_text => Some(*bytes),
                    _ => Some(parse_gib(cap_text).ok_or(WarehouseIssue::SpendCap)?),
                };
                WarehouseSettings::BigQuery(BigQuerySettings {
                    billing_project: self
                        .required(Field::BillingProject, WarehouseIssue::BillingProject)?,
                    default_dataset: opt(Field::DefaultDataset),
                    extra_projects: self
                        .get(Field::ExtraProjects)
                        .split([',', ' ', '\n'])
                        .filter_map(optional)
                        .collect(),
                    location: opt(Field::Location),
                    maximum_bytes_billed,
                    cents_per_tib: opt(Field::PricePerTib)
                        .map(|text| parse_cents(&text).ok_or(WarehouseIssue::Price))
                        .transpose()?,
                    use_query_cache: Some(self.use_query_cache),
                    include_drive_scope: self.include_drive_scope,
                    use_session: self.use_session,
                    ..Default::default()
                })
            }
            DatabaseType::Databricks => WarehouseSettings::Databricks(DatabricksSettings {
                warehouse_id: optional(warehouse_id(self.get(Field::WarehouseId)))
                    .ok_or(WarehouseIssue::WarehouseId)?,
                schema: opt(Field::Schema),
                start_without_asking: self.start_without_asking,
            }),
            _ => WarehouseSettings::Redshift(RedshiftSettings {
                deployment: match self.deployment {
                    DeploymentChoice::Detect => RedshiftDeployment::Detect,
                    DeploymentChoice::Provisioned => RedshiftDeployment::Provisioned {
                        cluster_id: self.required(Field::ClusterId, WarehouseIssue::ClusterId)?,
                    },
                    DeploymentChoice::Serverless => RedshiftDeployment::Serverless {
                        workgroup: self.required(Field::Workgroup, WarehouseIssue::Workgroup)?,
                    },
                },
                region: opt(Field::Region),
            }),
        })
    }

    pub(crate) fn authentication(
        &self,
        mode: SecretMode,
    ) -> Result<AuthenticationType, WarehouseIssue> {
        let secret_ref = self.secret_ref(mode);
        let impersonate = optional(self.get(Field::Impersonate));
        let key_path = || {
            self.required(Field::KeyPath, WarehouseIssue::KeyPath)
                .map(PathBuf::from)
        };
        let secret_given = !secret_ref.key.is_empty();
        Ok(AuthenticationType::Warehouse(match self.sign_in {
            WarehouseSignIn::Password => {
                return Ok(AuthenticationType::SqlLogin {
                    username: self.required(Field::Username, WarehouseIssue::Username)?,
                    secret_ref,
                });
            }
            WarehouseSignIn::AccessToken => {
                if !secret_given {
                    return Err(WarehouseIssue::Secret);
                }
                return Ok(AuthenticationType::AuthToken { secret_ref });
            }
            WarehouseSignIn::KeyPair => WarehouseAuth::SnowflakeKeyPair {
                username: self.required(Field::Username, WarehouseIssue::Username)?,
                key_path: key_path()?,
                passphrase_ref: secret_ref,
            },
            WarehouseSignIn::Browser => {
                let client_id = self.get(Field::ClientId).trim().to_string();
                if client_id.is_empty() && self.sign_in.needs_own_client(self.engine) {
                    return Err(WarehouseIssue::OwnClientId(self.engine));
                }
                let redirect_port = optional(self.get(Field::RedirectPort))
                    .map(|text| {
                        text.parse::<u16>()
                            .ok()
                            .filter(|port| *port != 0)
                            .ok_or(WarehouseIssue::RedirectPort)
                    })
                    .transpose()?;
                WarehouseAuth::BrowserOAuth {
                    client_id,
                    redirect_port,
                    client_secret_ref: secret_ref,
                    impersonate: if self.engine == DatabaseType::BigQuery {
                        impersonate
                    } else {
                        None
                    },
                }
            }
            WarehouseSignIn::ServicePrincipal => {
                let client_id = self.required(Field::ClientId, WarehouseIssue::ClientId)?;
                if !secret_given {
                    return Err(WarehouseIssue::Secret);
                }
                WarehouseAuth::ClientCredentials {
                    client_id,
                    secret_ref,
                }
            }
            WarehouseSignIn::GoogleDefault => WarehouseAuth::GoogleDefault { impersonate },
            WarehouseSignIn::GoogleKeyFile => WarehouseAuth::GoogleServiceAccountFile {
                path: key_path()?,
                impersonate,
            },
            WarehouseSignIn::AwsIam => WarehouseAuth::RedshiftIam {
                profile: optional(self.get(Field::AwsProfile)),
                db_user: self.get(Field::Username).trim().to_string(),
            },
        }))
    }

    fn host_allowed(&self, host: &str) -> bool {
        if host.is_empty() {
            return false;
        }
        if is_warehouse_host(self.engine, host) {
            return true;
        }
        if self.engine != DatabaseType::Redshift {
            return false;
        }
        match self.sign_in {
            WarehouseSignIn::Password => true,
            WarehouseSignIn::AwsIam => {
                let has_explicit_target = match self.deployment {
                    DeploymentChoice::Detect => false,
                    DeploymentChoice::Provisioned => optional(self.get(Field::ClusterId)).is_some(),
                    DeploymentChoice::Serverless => optional(self.get(Field::Workgroup)).is_some(),
                };
                has_explicit_target && optional(self.get(Field::Region)).is_some()
            }
            _ => false,
        }
    }

    /// Finish a profile the host form built: address, transport security,
    /// engine settings and sign-in.
    pub(crate) fn apply(
        &self,
        profile: &mut ConnectionProfile,
        mode: SecretMode,
    ) -> Result<(), WarehouseIssue> {
        let host = normalized_host(&profile.server);
        if !self.host_allowed(host) {
            return Err(WarehouseIssue::Host(self.engine));
        }
        let host = host.to_string();
        let settings = self.settings()?;
        let authentication = self.authentication(mode)?;
        profile.server = host;
        if is_http_warehouse(self.engine) {
            profile.port = 443;
            profile.encrypt = true;
            profile.trust_server_certificate = false;
            profile.tls_mode = TlsMode::VerifyFull;
        } else if self.engine == DatabaseType::Redshift && self.sign_in == WarehouseSignIn::AwsIam {
            profile.encrypt = true;
            profile.trust_server_certificate = false;
            profile.tls_mode = TlsMode::VerifyFull;
        }
        profile.warehouse = Some(settings);
        profile.authentication = authentication;
        Ok(())
    }

    /// Change-detection key. Hashed, so no typed secret is kept as text.
    pub(crate) fn fingerprint(&self) -> String {
        let mut hasher = DefaultHasher::new();
        self.engine.display_name().hash(&mut hasher);
        self.sign_in.hash(&mut hasher);
        self.values.hash(&mut hasher);
        self.deployment.hash(&mut hasher);
        self.cap_on.hash(&mut hasher);
        self.use_query_cache.hash(&mut hasher);
        self.include_drive_scope.hash(&mut hasher);
        self.use_session.hash(&mut hasher);
        self.start_without_asking.hash(&mut hasher);
        format!("{:016x}", hasher.finish())
    }

    /// The engine settings to show, in order.
    fn setting_fields(&self) -> Vec<Field> {
        match self.engine {
            DatabaseType::Snowflake => vec![
                Field::Warehouse,
                Field::Role,
                Field::Schema,
                Field::QueryTag,
            ],
            DatabaseType::BigQuery => vec![
                Field::BillingProject,
                Field::DefaultDataset,
                Field::ExtraProjects,
                Field::Location,
            ],
            DatabaseType::Databricks => vec![Field::WarehouseId, Field::Schema],
            _ => {
                let mut fields = match self.deployment {
                    DeploymentChoice::Detect => Vec::new(),
                    DeploymentChoice::Provisioned => vec![Field::ClusterId],
                    DeploymentChoice::Serverless => vec![Field::Workgroup],
                };
                fields.push(Field::Region);
                fields
            }
        }
    }

    fn field_label(&self, field: Field) -> String {
        crate::localization::text(match field {
            Field::Warehouse => "warehouse.form.field.warehouse",
            Field::Role => "warehouse.form.field.role",
            Field::Schema => "warehouse.form.field.schema",
            Field::QueryTag => "warehouse.form.fields.query_tag",
            Field::BillingProject => "warehouse.form.field.billing_project",
            Field::DefaultDataset => "warehouse.form.field.default_dataset",
            Field::ExtraProjects => "warehouse.form.field.extra_projects",
            Field::Location => "warehouse.form.field.data_location",
            Field::SpendCap => "warehouse.form.field.spend_cap",
            Field::PricePerTib => "warehouse.form.field.price_per_tib",
            Field::WarehouseId => "warehouse.form.field.warehouse_id",
            Field::ClusterId => "warehouse.form.field.cluster_id",
            Field::Workgroup => "warehouse.form.field.workgroup",
            Field::Region => "warehouse.form.field.region",
            Field::Username if self.sign_in == WarehouseSignIn::AwsIam => {
                "warehouse.form.field.database_user"
            }
            Field::Username => "warehouse.form.field.username",
            Field::KeyPath if self.sign_in == WarehouseSignIn::GoogleKeyFile => {
                "warehouse.form.field.service_account_file"
            }
            Field::KeyPath => "warehouse.form.field.private_key_file",
            Field::ClientId if self.sign_in.needs_own_client(self.engine) => {
                "warehouse.form.field.client_id"
            }
            Field::ClientId if self.sign_in == WarehouseSignIn::ServicePrincipal => {
                "warehouse.form.field.service_principal_id"
            }
            Field::ClientId => "warehouse.form.field.client_id_optional",
            Field::RedirectPort => "warehouse.form.field.redirect_port",
            Field::Impersonate => "warehouse.form.field.impersonate",
            Field::AwsProfile => "warehouse.form.field.aws_profile",
            Field::Secret => match self.sign_in {
                WarehouseSignIn::Password => "warehouse.form.field.password",
                WarehouseSignIn::KeyPair => "warehouse.form.field.passphrase",
                WarehouseSignIn::Browser => "warehouse.form.field.client_secret_optional",
                WarehouseSignIn::ServicePrincipal => "warehouse.form.field.client_secret",
                _ => "warehouse.form.field.access_token",
            },
        })
    }
}

/// Emitted when the user edits a field, so the host drops a stale test
/// result and marks its form dirty.
pub(crate) struct WarehouseFormChanged;

pub(crate) struct WarehouseForm {
    /// `None` while the host's engine is not a warehouse.
    draft: Option<WarehouseDraft>,
    inputs: Vec<Entity<InputState>>,
    sign_in_select: Entity<SelectState<Vec<String>>>,
    deployment_select: Entity<SelectState<Vec<String>>>,
    selects_stale: bool,
    /// The secret left the draft (sign-in changed, or a save stored it); its
    /// field is blanked on the next render, where a `Window` exists.
    blank_secret: bool,
    /// Host address synced from the parent connection form for live fetches.
    server_host: String,
    /// Local `~/.aws/config` profiles for the Redshift IAM profile picker.
    aws_profiles: Vec<AwsProfileInfo>,
    /// Live-fetched Databricks SQL warehouses `(id, name, state)`.
    fetched_databricks_warehouses: Vec<(String, String, String)>,
    /// Live-fetched Snowflake roles.
    fetched_snowflake_roles: Vec<String>,
    /// Live-fetched Snowflake virtual warehouses `(name, state, size)`.
    fetched_snowflake_warehouses: Vec<(String, String, String)>,
    /// Whether a live Databricks/Snowflake fetch is currently running.
    fetching_live: bool,
    /// Outcome or error note from the last live fetch.
    fetch_note: Option<String>,
    #[cfg(not(target_arch = "wasm32"))]
    file_prompt: Option<Task<()>>,
    #[cfg(not(target_arch = "wasm32"))]
    live_fetch_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<WarehouseFormChanged> for WarehouseForm {}

impl WarehouseForm {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut subscriptions = Vec::new();
        let mut inputs = Vec::new();
        for field in Field::ALL {
            let input = cx.new(|cx| InputState::new(window, cx).masked(field == Field::Secret));
            subscriptions.push(cx.subscribe_in(
                &input,
                window,
                move |this: &mut Self, state, event: &InputEvent, _window, cx| {
                    if let InputEvent::Change = event {
                        let value = state.read(cx).value().to_string();
                        // A programmatic load writes the draft first, so its
                        // echo changes nothing.
                        if let Some(draft) = this.draft.as_mut()
                            && draft.get(field) != value
                        {
                            draft.set(field, value);
                            this.changed(cx);
                        }
                    }
                },
            ));
            inputs.push(input);
        }
        let sign_in_select = cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let deployment_select =
            cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        subscriptions.push(cx.subscribe_in(
            &sign_in_select,
            window,
            |this: &mut Self, select, _: &SelectEvent<Vec<String>>, _window, cx| {
                let row = crate::connection_editor::select_row(select, cx);
                if let Some(draft) = this.draft.as_mut()
                    && let Some(choice) =
                        row.and_then(|row| WarehouseSignIn::options(draft.engine).get(row))
                    && draft.sign_in != *choice
                {
                    draft.set_sign_in(*choice);
                    this.blank_secret = true;
                    this.changed(cx);
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &deployment_select,
            window,
            |this: &mut Self, select, _: &SelectEvent<Vec<String>>, _window, cx| {
                let row = crate::connection_editor::select_row(select, cx);
                if let Some(draft) = this.draft.as_mut()
                    && let Some(choice) = row.and_then(|row| DeploymentChoice::ALL.get(row))
                    && draft.deployment != *choice
                {
                    draft.deployment = *choice;
                    this.changed(cx);
                }
            },
        ));
        subscriptions.push(
            cx.observe_global_in::<crate::localization::LocalizationChanged>(
                window,
                |this, _window, cx| {
                    this.selects_stale = true;
                    cx.notify();
                },
            ),
        );
        Self {
            draft: None,
            inputs,
            sign_in_select,
            deployment_select,
            selects_stale: true,
            blank_secret: false,
            server_host: String::new(),
            aws_profiles: Vec::new(),
            fetched_databricks_warehouses: Vec::new(),
            fetched_snowflake_roles: Vec::new(),
            fetched_snowflake_warehouses: Vec::new(),
            fetching_live: false,
            fetch_note: None,
            #[cfg(not(target_arch = "wasm32"))]
            file_prompt: None,
            #[cfg(not(target_arch = "wasm32"))]
            live_fetch_task: None,
            _subscriptions: subscriptions,
        }
    }

    fn changed(&mut self, cx: &mut Context<Self>) {
        cx.emit(WarehouseFormChanged);
        cx.notify();
    }

    pub(crate) fn is_active(&self) -> bool {
        self.draft.is_some()
    }

    /// Keep the parent form's host address in sync so live warehouse/role
    /// pickers can build a probe profile without asking the user to re-type it.
    pub(crate) fn set_server_host(&mut self, host: impl Into<String>) {
        let next = host.into();
        if self.server_host != next {
            self.server_host = next;
        }
    }

    fn reset_live_pickers(&mut self) {
        self.fetched_databricks_warehouses.clear();
        self.fetched_snowflake_roles.clear();
        self.fetched_snowflake_warehouses.clear();
        self.fetching_live = false;
        self.fetch_note = None;
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.live_fetch_task = None;
        }
        self.aws_profiles = match self.draft.as_ref().map(|d| d.engine) {
            Some(DatabaseType::Redshift) => list_aws_profiles(),
            _ => Vec::new(),
        };
    }

    /// Follow the host's engine. A new engine starts from its defaults; the
    /// same engine keeps what was typed.
    pub(crate) fn set_engine(
        &mut self,
        engine: DatabaseType,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.draft.as_ref().map(|d| d.engine) == Some(engine)
            || (self.draft.is_none() && !is_warehouse(engine))
        {
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.file_prompt = None;
        }
        self.draft = WarehouseDraft::new(engine);
        self.reset_live_pickers();
        self.push_fields(window, cx);
    }

    pub(crate) fn load(
        &mut self,
        profile: &ConnectionProfile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.server_host = profile.server.clone();
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.file_prompt = None;
        }
        self.draft = WarehouseDraft::load(profile);
        self.reset_live_pickers();
        self.push_fields(window, cx);
    }

    /// Take what a pasted connection string carried: engine settings, warehouse
    /// sign-in, and any username/secret.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn prefill(
        &mut self,
        engine: DatabaseType,
        username: Option<&str>,
        secret: Option<&str>,
        warehouse: Option<&WarehouseSettings>,
        warehouse_auth: Option<&WarehouseAuth>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.draft = WarehouseDraft::new(engine);
        if let Some(draft) = self.draft.as_mut() {
            draft.prefill(username, secret, warehouse, warehouse_auth);
        }
        self.push_fields(window, cx);
    }

    /// The loaded profile is an unsaved copy. Its secret was not copied, so
    /// the section asks for it again and says why.
    pub(crate) fn mark_duplicate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(draft) = self.draft.as_mut() {
            draft.duplicated = true;
            draft.stored = None;
            draft.fresh = Uuid::new_v4();
            draft.set(Field::Secret, "");
        }
        self.push_fields(window, cx);
    }

    fn push_fields(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.selects_stale = true;
        self.blank_secret = false;
        let Some(draft) = self.draft.clone() else {
            cx.notify();
            return;
        };
        for (field, input) in Field::ALL.into_iter().zip(&self.inputs) {
            let value = draft.get(field).to_string();
            let example = field.example(draft.engine);
            input.update(cx, |state, cx| {
                state.set_placeholder(example, window, cx);
                state.set_value(value, window, cx);
            });
        }
        cx.notify();
    }

    /// Finish `profile` with this section's values; the error is ready to
    /// show. Does nothing for an engine that is not a warehouse.
    pub(crate) fn apply(
        &self,
        profile: &mut ConnectionProfile,
        mode: SecretMode,
    ) -> Result<(), String> {
        match &self.draft {
            Some(draft) => draft.apply(profile, mode).map_err(WarehouseIssue::message),
            None => Ok(()),
        }
    }

    /// Write the typed secret to the system credential store under the id a
    /// `Save` profile references. Called before that profile is stored; an
    /// error aborts the save.
    pub(crate) fn persist_secret(&self) -> Result<(), String> {
        match self.draft.as_ref().and_then(WarehouseDraft::secret_write) {
            Some((id, secret)) => crate::sql_credentials::store_password(id, &secret),
            None => Ok(()),
        }
    }

    /// After the profile was stored: the typed secret is now the stored one,
    /// and a secret the old sign-in used is removed. A SQL password stays:
    /// other connections may share that saved account.
    pub(crate) fn finish_save(&mut self, cx: &mut Context<Self>) {
        let Some(draft) = self.draft.as_mut() else {
            return;
        };
        let written = draft.secret_write().map(|(id, _)| id);
        let kept = written.or_else(|| draft.stored_id());
        if let Some((sign_in, old)) = draft.stored
            && Some(old) != kept
            && sign_in != WarehouseSignIn::Password
            && let Err(error) = crate::sql_credentials::delete_password(old)
        {
            eprintln!("warning: could not remove an unused warehouse secret: {error}");
        }
        draft.stored = kept.map(|id| (draft.sign_in, id));
        if written.is_some() {
            draft.external = None;
        }
        draft.fresh = Uuid::new_v4();
        draft.duplicated = false;
        draft.set(Field::Secret, "");
        self.blank_secret = true;
        cx.notify();
    }

    pub(crate) fn fingerprint(&self) -> String {
        self.draft
            .as_ref()
            .map(WarehouseDraft::fingerprint)
            .unwrap_or_default()
    }

    fn sync_selects(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.selects_stale = false;
        let Some(draft) = &self.draft else {
            return;
        };
        let options = WarehouseSignIn::options(draft.engine);
        let row = options.iter().position(|choice| *choice == draft.sign_in);
        let labels: Vec<String> = options.iter().map(|choice| choice.label()).collect();
        self.sign_in_select.update(cx, |state, cx| {
            state.set_items(labels, window, cx);
            state.set_selected_index(row.map(gpui_component::IndexPath::new), window, cx);
        });
        let row = DeploymentChoice::ALL
            .iter()
            .position(|choice| *choice == draft.deployment);
        let labels: Vec<String> = DeploymentChoice::ALL.iter().map(|c| c.label()).collect();
        self.deployment_select.update(cx, |state, cx| {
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

    #[cfg(not(target_arch = "wasm32"))]
    fn browse_key_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = self.inputs[Field::KeyPath as usize].clone();
        let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(crate::localization::text("warehouse.form.browse_key_prompt").into()),
        });
        self.file_prompt = Some(cx.spawn_in(window, async move |this, cx| {
            let path = match rx.await {
                Ok(Ok(Some(paths))) => paths.into_iter().next(),
                _ => None,
            };
            let _ = this.update_in(cx, |this, window, cx| {
                this.file_prompt = None;
                if let Some(path) = path {
                    crate::sandbox_access::remember(&path);
                    crate::file_prompt::enter(&path, &input, window, cx);
                }
            });
        }));
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn build_probe_profile(&self, engine: DatabaseType) -> Result<ConnectionProfile, String> {
        let draft = self
            .draft
            .as_ref()
            .ok_or_else(|| WarehouseIssue::Host(engine).message())?;
        let host = normalized_host(&self.server_host);
        if !draft.host_allowed(host) {
            return Err(WarehouseIssue::Host(engine).message());
        }
        let authentication = draft
            .authentication(SecretMode::Test)
            .map_err(WarehouseIssue::message)?;
        let mut profile =
            ConnectionProfile::sql_login("probe", host, "", SecretRef::empty_in_memory());
        profile.database_type = engine;
        profile.port = 443;
        profile.encrypt = true;
        profile.trust_server_certificate = false;
        profile.tls_mode = TlsMode::VerifyFull;
        profile.authentication = authentication;
        profile.warehouse = Some(match engine {
            DatabaseType::Databricks => WarehouseSettings::Databricks(DatabricksSettings {
                warehouse_id: optional(warehouse_id(draft.get(Field::WarehouseId)))
                    .unwrap_or_default(),
                schema: optional(draft.get(Field::Schema)),
                start_without_asking: draft.start_without_asking,
            }),
            DatabaseType::Snowflake => WarehouseSettings::Snowflake(SnowflakeSettings {
                warehouse: optional(draft.get(Field::Warehouse)),
                role: optional(draft.get(Field::Role)),
                schema: optional(draft.get(Field::Schema)),
                query_tag: optional(draft.get(Field::QueryTag)),
            }),
            _ => draft.settings().map_err(WarehouseIssue::message)?,
        });
        Ok(profile)
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn fetch_databricks_warehouses(&mut self, cx: &mut Context<Self>) {
        if self.fetching_live {
            return;
        }
        let profile = match self.build_probe_profile(DatabaseType::Databricks) {
            Ok(p) => p,
            Err(err) => {
                self.fetch_note = Some(err);
                cx.notify();
                return;
            }
        };
        self.fetching_live = true;
        self.fetch_note = None;
        cx.notify();
        self.live_fetch_task = Some(cx.spawn(async move |this, cx| {
            let outcome = async {
                let ready = crate::warehouse_sign_in::ensure(profile)
                    .await
                    .map_err(crate::localization::message)?;
                let res = crate::tokio_handle()
                    .spawn(async move {
                        let client = sqlly_engines::databricks::open_client(&ready).await?;
                        sqlly_engines::databricks::list_warehouses(&client).await
                    })
                    .await
                    .map_err(|e| e.to_string())?;
                res.map_err(|e| crate::localization::message(e.message()))
            }
            .await;
            let _ = this.update(cx, |this, cx| {
                this.fetching_live = false;
                this.live_fetch_task = None;
                match outcome {
                    Ok(warehouses) => {
                        let count = warehouses.len();
                        this.fetched_databricks_warehouses = warehouses
                            .into_iter()
                            .map(|w| (w.id, w.name, w.state.code().to_string()))
                            .collect();
                        this.fetch_note = Some(crate::localization::format(
                            "warehouse.form.fetched_warehouses_count",
                            &[("count", &count.to_string())],
                        ));
                    }
                    Err(err) => {
                        this.fetch_note = Some(err);
                    }
                }
                cx.notify();
            });
        }));
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn fetch_snowflake_context(&mut self, cx: &mut Context<Self>) {
        if self.fetching_live {
            return;
        }
        let profile = match self.build_probe_profile(DatabaseType::Snowflake) {
            Ok(p) => p,
            Err(err) => {
                self.fetch_note = Some(err);
                cx.notify();
                return;
            }
        };
        self.fetching_live = true;
        self.fetch_note = None;
        cx.notify();
        self.live_fetch_task = Some(cx.spawn(async move |this, cx| {
            let outcome = async {
                let ready = crate::warehouse_sign_in::ensure(profile)
                    .await
                    .map_err(crate::localization::message)?;
                let ready_wh = ready.clone();
                let res = crate::tokio_handle()
                    .spawn(async move {
                        let roles = sqlly_engines::snowflake::list_roles(&ready).await;
                        let warehouses = sqlly_engines::snowflake::list_warehouses(&ready_wh).await;
                        (roles, warehouses)
                    })
                    .await
                    .map_err(|e| e.to_string())?;
                Ok::<_, String>(res)
            }
            .await;
            let _ = this.update(cx, |this, cx| {
                this.fetching_live = false;
                this.live_fetch_task = None;
                match outcome {
                    Ok((roles_res, wh_res)) => {
                        let mut first_err: Option<String> = None;
                        match roles_res {
                            Ok(roles) => this.fetched_snowflake_roles = roles,
                            Err(e) => first_err = Some(crate::localization::message(e.message())),
                        }
                        match wh_res {
                            Ok(warehouses) => {
                                this.fetched_snowflake_warehouses = warehouses
                                    .into_iter()
                                    .map(|w| (w.name, w.state, w.size))
                                    .collect();
                            }
                            Err(e) => {
                                if first_err.is_none() {
                                    first_err = Some(crate::localization::message(e.message()));
                                }
                            }
                        }
                        this.fetch_note = first_err.or_else(|| {
                            Some(crate::localization::format(
                                "warehouse.form.fetched_snowflake_count",
                                &[
                                    ("roles", &this.fetched_snowflake_roles.len().to_string()),
                                    (
                                        "warehouses",
                                        &this.fetched_snowflake_warehouses.len().to_string(),
                                    ),
                                ],
                            ))
                        });
                    }
                    Err(err) => {
                        this.fetch_note = Some(err);
                    }
                }
                cx.notify();
            });
        }));
    }

    fn set_field_value(
        &mut self,
        field: Field,
        value: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(draft) = self.draft.as_mut() {
            draft.set(field, value.clone());
        }
        self.inputs[field as usize].update(cx, |state, cx| {
            state.set_value(value, window, cx);
        });
        self.changed(cx);
    }

    fn field_row(
        &self,
        draft: &WarehouseDraft,
        field: Field,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let input = Input::new(&self.inputs[field as usize]);
        let this = cx.entity();
        let control = match field {
            Field::Secret => input.mask_toggle().into_any_element(),
            #[cfg(not(target_arch = "wasm32"))]
            Field::KeyPath => div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(Theme::scaled(8.0)))
                .child(div().flex_1().min_w_0().child(input))
                .child(
                    Button::new("warehouse-browse-key")
                        .outline()
                        .label(crate::localization::text("warehouse.form.browse_button"))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.browse_key_file(window, cx);
                        })),
                )
                .into_any_element(),
            Field::AwsProfile if !self.aws_profiles.is_empty() => {
                let profiles = self.aws_profiles.clone();
                let this_menu = this.clone();
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(Theme::scaled(8.0)))
                    .child(div().flex_1().min_w_0().child(input))
                    .child(
                        Button::new("warehouse-aws-profile-picker")
                            .outline()
                            .label(crate::localization::text("warehouse.form.pick_aws_profile"))
                            .dropdown_menu(move |mut menu, _window, cx| {
                                crate::tooltip::menu_opened(cx);
                                cx.on_release(|_, cx| crate::tooltip::menu_closed(cx))
                                    .detach();
                                for info in &profiles {
                                    let mut hints = Vec::new();
                                    if let Some(region) = info.region.as_deref() {
                                        hints.push(region.to_string());
                                    }
                                    if info.sso_start_url.is_some() {
                                        hints.push(
                                            crate::localization::text(
                                                "warehouse.form.aws_profile_sso_hint",
                                            )
                                            .to_string(),
                                        );
                                    }
                                    let label = if hints.is_empty() {
                                        info.name.clone()
                                    } else {
                                        format!("{} ({})", info.name, hints.join(" · "))
                                    };
                                    let name = info.name.clone();
                                    let region = info.region.clone();
                                    let target = this_menu.clone();
                                    menu = menu.item(PopupMenuItem::new(label).on_click(
                                        move |_, window, app| {
                                            target.update(app, |form, cx| {
                                                form.set_field_value(
                                                    Field::AwsProfile,
                                                    name.clone(),
                                                    window,
                                                    cx,
                                                );
                                                if let Some(reg) = region.clone()
                                                    && form.draft.as_ref().is_some_and(|d| {
                                                        d.get(Field::Region).trim().is_empty()
                                                    })
                                                {
                                                    form.set_field_value(
                                                        Field::Region,
                                                        reg,
                                                        window,
                                                        cx,
                                                    );
                                                }
                                            });
                                        },
                                    ));
                                }
                                menu
                            }),
                    )
                    .into_any_element()
            }
            #[cfg(not(target_arch = "wasm32"))]
            Field::WarehouseId if draft.engine == DatabaseType::Databricks => {
                let fetched = self.fetched_databricks_warehouses.clone();
                let this_menu = this.clone();
                let pick_btn = (!fetched.is_empty()).then(|| {
                    Button::new("warehouse-pick-databricks")
                        .outline()
                        .label(crate::localization::text("warehouse.form.pick_warehouse"))
                        .dropdown_menu(move |mut menu, _window, cx| {
                            crate::tooltip::menu_opened(cx);
                            cx.on_release(|_, cx| crate::tooltip::menu_closed(cx))
                                .detach();
                            for (id, name, state) in &fetched {
                                let label = if state.is_empty() {
                                    format!("{name} ({id})")
                                } else {
                                    format!("{name} [{state}] ({id})")
                                };
                                let id_val = id.clone();
                                let target = this_menu.clone();
                                menu = menu.item(PopupMenuItem::new(label).on_click(
                                    move |_, window, app| {
                                        target.update(app, |form, cx| {
                                            form.set_field_value(
                                                Field::WarehouseId,
                                                id_val.clone(),
                                                window,
                                                cx,
                                            );
                                        });
                                    },
                                ));
                            }
                            menu
                        })
                });
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(Theme::scaled(8.0)))
                    .child(div().flex_1().min_w_0().child(input))
                    .child(
                        Button::new("warehouse-fetch-databricks")
                            .outline()
                            .disabled(self.fetching_live)
                            .label(crate::localization::text(if self.fetching_live {
                                "warehouse.form.fetching_live"
                            } else {
                                "warehouse.form.fetch_warehouses"
                            }))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.fetch_databricks_warehouses(cx);
                            })),
                    )
                    .children(pick_btn)
                    .into_any_element()
            }
            #[cfg(not(target_arch = "wasm32"))]
            Field::Warehouse if draft.engine == DatabaseType::Snowflake => {
                let fetched = self.fetched_snowflake_warehouses.clone();
                let this_menu = this.clone();
                let pick_btn = (!fetched.is_empty()).then(|| {
                    Button::new("warehouse-pick-snowflake-wh")
                        .outline()
                        .label(crate::localization::text("warehouse.form.pick_warehouse"))
                        .dropdown_menu(move |mut menu, _window, cx| {
                            crate::tooltip::menu_opened(cx);
                            cx.on_release(|_, cx| crate::tooltip::menu_closed(cx))
                                .detach();
                            for (name, state, size) in &fetched {
                                let label = match (state.is_empty(), size.is_empty()) {
                                    (false, false) => format!("{name} ({state} · {size})"),
                                    (false, true) => format!("{name} ({state})"),
                                    (true, false) => format!("{name} ({size})"),
                                    (true, true) => name.clone(),
                                };
                                let wh_val = name.clone();
                                let target = this_menu.clone();
                                menu = menu.item(PopupMenuItem::new(label).on_click(
                                    move |_, window, app| {
                                        target.update(app, |form, cx| {
                                            form.set_field_value(
                                                Field::Warehouse,
                                                wh_val.clone(),
                                                window,
                                                cx,
                                            );
                                        });
                                    },
                                ));
                            }
                            menu
                        })
                });
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(Theme::scaled(8.0)))
                    .child(div().flex_1().min_w_0().child(input))
                    .child(
                        Button::new("warehouse-fetch-snowflake")
                            .outline()
                            .disabled(self.fetching_live)
                            .label(crate::localization::text(if self.fetching_live {
                                "warehouse.form.fetching_live"
                            } else {
                                "warehouse.form.fetch_roles_and_warehouses"
                            }))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.fetch_snowflake_context(cx);
                            })),
                    )
                    .children(pick_btn)
                    .into_any_element()
            }
            Field::Role
                if draft.engine == DatabaseType::Snowflake
                    && !self.fetched_snowflake_roles.is_empty() =>
            {
                let roles = self.fetched_snowflake_roles.clone();
                let this_menu = this.clone();
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(Theme::scaled(8.0)))
                    .child(div().flex_1().min_w_0().child(input))
                    .child(
                        Button::new("warehouse-pick-snowflake-role")
                            .outline()
                            .label(crate::localization::text("warehouse.form.pick_role"))
                            .dropdown_menu(move |mut menu, _window, cx| {
                                crate::tooltip::menu_opened(cx);
                                cx.on_release(|_, cx| crate::tooltip::menu_closed(cx))
                                    .detach();
                                for role in &roles {
                                    let role_val = role.clone();
                                    let target = this_menu.clone();
                                    menu = menu.item(PopupMenuItem::new(role.clone()).on_click(
                                        move |_, window, app| {
                                            target.update(app, |form, cx| {
                                                form.set_field_value(
                                                    Field::Role,
                                                    role_val.clone(),
                                                    window,
                                                    cx,
                                                );
                                            });
                                        },
                                    ));
                                }
                                menu
                            }),
                    )
                    .into_any_element()
            }
            _ => input.into_any_element(),
        };
        #[cfg(target_arch = "wasm32")]
        let _ = (cx, this);
        Self::labeled(draft.field_label(field), control)
    }

    fn cap_rows(&self, draft: &WarehouseDraft, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut rows = vec![
            Checkbox::new("warehouse-cap")
                .checked(draft.cap_on)
                .label(crate::localization::text("warehouse.form.cap_checkbox"))
                .tab_stop(true)
                .on_click(cx.listener(|this, checked: &bool, _, cx| {
                    if let Some(draft) = this.draft.as_mut() {
                        draft.cap_on = *checked;
                    }
                    this.changed(cx);
                }))
                .into_any_element(),
        ];
        if draft.cap_on {
            rows.push(self.field_row(draft, Field::SpendCap, cx));
        } else {
            rows.push(Self::note(crate::localization::text(
                "warehouse.form.no_cap_note",
            )));
        }
        rows.push(self.field_row(draft, Field::PricePerTib, cx));
        rows.push(Self::note(crate::localization::text(
            "warehouse.form.price_note",
        )));
        rows.push(
            Checkbox::new("warehouse-use-query-cache")
                .checked(draft.use_query_cache)
                .label(crate::localization::text("warehouse.form.use_query_cache"))
                .tab_stop(true)
                .on_click(cx.listener(|this, checked: &bool, _, cx| {
                    if let Some(draft) = this.draft.as_mut() {
                        draft.use_query_cache = *checked;
                    }
                    this.changed(cx);
                }))
                .into_any_element(),
        );
        rows.push(
            Checkbox::new("warehouse-include-drive-scope")
                .checked(draft.include_drive_scope)
                .label(crate::localization::text(
                    "warehouse.form.include_drive_scope",
                ))
                .tab_stop(true)
                .on_click(cx.listener(|this, checked: &bool, _, cx| {
                    if let Some(draft) = this.draft.as_mut() {
                        draft.include_drive_scope = *checked;
                    }
                    this.changed(cx);
                }))
                .into_any_element(),
        );
        rows.push(
            Checkbox::new("warehouse-use-session")
                .checked(draft.use_session)
                .label(crate::localization::text("warehouse.form.use_session"))
                .tab_stop(true)
                .on_click(cx.listener(|this, checked: &bool, _, cx| {
                    if let Some(draft) = this.draft.as_mut() {
                        draft.use_session = *checked;
                    }
                    this.changed(cx);
                }))
                .into_any_element(),
        );
        rows
    }

    fn sign_in_notes(draft: &WarehouseDraft) -> Vec<AnyElement> {
        let mut notes = Vec::new();
        if draft.sign_in.needs_own_client(draft.engine) {
            notes.push(Self::note(crate::localization::format(
                "warehouse.form.own_client_note",
                &[("engine_name", draft.engine.display_name())],
            )));
        }
        if draft.sign_in == WarehouseSignIn::GoogleDefault {
            notes.push(Self::note(crate::localization::text(
                "warehouse.form.google_default_note",
            )));
        }
        if draft.sign_in == WarehouseSignIn::AwsIam {
            notes.push(Self::note(crate::localization::text(
                "warehouse.form.aws_iam_note",
            )));
        }
        if draft.sign_in.fields().contains(&Field::Secret) && draft.get(Field::Secret).is_empty() {
            if draft.stored_id().is_some() {
                notes.push(Self::note(crate::localization::text(
                    "warehouse.form.secret_saved_note",
                )));
            } else if draft.duplicated {
                notes.push(Self::note(crate::localization::text(
                    "warehouse.form.secret_not_copied_note",
                )));
            }
        }
        notes
    }
}

impl Render for WarehouseForm {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.selects_stale {
            self.sync_selects(window, cx);
        }
        if std::mem::take(&mut self.blank_secret) {
            self.inputs[Field::Secret as usize]
                .update(cx, |state, cx| state.set_value("", window, cx));
        }
        let body = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(10.0)))
            .text_color(Theme::text());
        let Some(draft) = self.draft.clone() else {
            return body;
        };
        let mut rows = Vec::new();
        if draft.engine == DatabaseType::Redshift {
            rows.push(Self::labeled(
                crate::localization::text("warehouse.form.deployment_label"),
                Select::new(&self.deployment_select),
            ));
        }
        for field in draft.setting_fields() {
            rows.push(self.field_row(&draft, field, cx));
        }
        if let Some(note) = &self.fetch_note {
            rows.push(Self::note(note.clone()));
        }
        match draft.engine {
            DatabaseType::BigQuery => rows.extend(self.cap_rows(&draft, cx)),
            DatabaseType::Databricks => {
                rows.push(
                    Checkbox::new("warehouse-start-without-asking")
                        .checked(draft.start_without_asking)
                        .label(crate::localization::text(
                            "warehouse.form.start_without_asking",
                        ))
                        .tab_stop(true)
                        .on_click(cx.listener(|this, checked: &bool, _, cx| {
                            if let Some(draft) = this.draft.as_mut() {
                                draft.start_without_asking = *checked;
                            }
                            this.changed(cx);
                        }))
                        .into_any_element(),
                );
            }
            _ => {}
        }
        rows.push(Self::labeled(
            crate::localization::text("warehouse.form.sign_in_label"),
            Select::new(&self.sign_in_select),
        ));
        for field in draft.sign_in.fields_for(draft.engine) {
            rows.push(self.field_row(&draft, *field, cx));
        }
        rows.extend(Self::sign_in_notes(&draft));
        body.children(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENGINES: [(DatabaseType, &str); 4] = [
        (DatabaseType::Snowflake, "org-acct.snowflakecomputing.com"),
        (DatabaseType::BigQuery, "bigquery.googleapis.com"),
        (DatabaseType::Databricks, "dbc-1.cloud.databricks.com"),
        (
            DatabaseType::Redshift,
            "c.abc.us-east-1.redshift.amazonaws.com",
        ),
    ];

    fn profile(engine: DatabaseType, server: &str) -> ConnectionProfile {
        let mut profile = ConnectionProfile::sql_login(
            "warehouse",
            server,
            "",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: String::new(),
            },
        );
        profile.database_type = engine;
        profile
    }

    /// Every field filled with something the engine accepts.
    fn filled(engine: DatabaseType, sign_in: WarehouseSignIn) -> WarehouseDraft {
        let mut draft = WarehouseDraft::new(engine).unwrap();
        for field in Field::ALL {
            let example = field.example(engine);
            draft.set(field, if example.is_empty() { "value" } else { example });
        }
        draft.set_sign_in(sign_in);
        draft.set(Field::Secret, "hush");
        draft
    }

    #[test]
    fn field_indexes_match_their_place_in_the_list() {
        for (index, field) in Field::ALL.into_iter().enumerate() {
            assert_eq!(field as usize, index, "{field:?}");
        }
    }

    #[test]
    fn every_sign_in_survives_saving_and_reopening() {
        for (engine, host) in ENGINES {
            for sign_in in WarehouseSignIn::options(engine) {
                let draft = filled(engine, *sign_in);
                let mut saved = profile(engine, host);
                draft.apply(&mut saved, SecretMode::Save).unwrap();
                assert!(
                    crate::engine_form::authentication_supported(engine, &saved.authentication),
                    "{engine:?} {sign_in:?}"
                );
                let reopened = WarehouseDraft::load(&saved).unwrap();
                assert!(reopened.sign_in == *sign_in, "{engine:?} {sign_in:?}");
                assert_eq!(
                    reopened.get(Field::Secret),
                    "",
                    "secrets stay in the keyring"
                );
                let mut again = profile(engine, host);
                reopened.apply(&mut again, SecretMode::Save).unwrap();
                assert_eq!(again.warehouse, saved.warehouse, "{engine:?}");
                assert_eq!(again.authentication, saved.authentication, "{engine:?}");
            }
        }
    }

    #[test]
    fn a_saved_profile_never_contains_the_typed_secret() {
        for (engine, host) in ENGINES {
            for sign_in in WarehouseSignIn::options(engine) {
                let mut saved = profile(engine, host);
                filled(engine, *sign_in)
                    .apply(&mut saved, SecretMode::Save)
                    .unwrap();
                let json = serde_json::to_string(&saved).unwrap();
                assert!(!json.contains("hush"), "{engine:?} {sign_in:?}");
            }
        }
    }

    #[test]
    fn a_test_profile_carries_the_typed_secret_in_memory_only() {
        let draft = filled(DatabaseType::Databricks, WarehouseSignIn::AccessToken);
        let auth = draft.authentication(SecretMode::Test).unwrap();
        let secret = auth.secret_ref().unwrap();
        assert_eq!(secret.provider, SecretProvider::InMemory);
        assert_eq!(secret.key, "hush");
    }

    #[test]
    fn a_secret_never_crosses_to_another_sign_in() {
        let mut saved = profile(DatabaseType::Databricks, "dbc-1.cloud.databricks.com");
        filled(DatabaseType::Databricks, WarehouseSignIn::AccessToken)
            .apply(&mut saved, SecretMode::Save)
            .unwrap();
        let mut draft = WarehouseDraft::load(&saved).unwrap();
        draft.set(Field::Secret, "typed token");
        draft.set_sign_in(WarehouseSignIn::ServicePrincipal);
        draft.set(Field::ClientId, "app");
        assert_eq!(draft.get(Field::Secret), "");
        assert_eq!(
            draft.authentication(SecretMode::Save).unwrap_err(),
            WarehouseIssue::Secret
        );
    }

    #[test]
    fn a_secret_is_refused_for_a_host_the_engine_does_not_own() {
        for (engine, _) in ENGINES {
            if engine == DatabaseType::Redshift {
                continue;
            }
            let sign_in = WarehouseSignIn::options(engine)[0];
            for host in ["evil.test", "bigquery.googleapis.com.evil.test", ""] {
                let mut built = profile(engine, host);
                assert_eq!(
                    filled(engine, sign_in).apply(&mut built, SecretMode::Test),
                    Err(WarehouseIssue::Host(engine)),
                    "{engine:?} {host}"
                );
                assert!(built.warehouse.is_none());
            }
        }
    }

    #[test]
    fn redshift_allows_custom_hosts_for_password_and_explicit_iam() {
        // Password (SqlLogin) allows custom domains, PrivateLink, and tunnels.
        for host in ["redshift.internal.acme.test", "127.0.0.1", "localhost"] {
            let mut built = profile(DatabaseType::Redshift, host);
            filled(DatabaseType::Redshift, WarehouseSignIn::Password)
                .apply(&mut built, SecretMode::Test)
                .unwrap();
            assert_eq!(built.server, host);
        }
        let mut empty = profile(DatabaseType::Redshift, "");
        assert_eq!(
            filled(DatabaseType::Redshift, WarehouseSignIn::Password)
                .apply(&mut empty, SecretMode::Test),
            Err(WarehouseIssue::Host(DatabaseType::Redshift))
        );

        // IAM with Detect rejects non-AWS hosts.
        let mut iam_detect = filled(DatabaseType::Redshift, WarehouseSignIn::AwsIam);
        iam_detect.deployment = DeploymentChoice::Detect;
        let mut built = profile(DatabaseType::Redshift, "redshift.internal.acme.test");
        assert_eq!(
            iam_detect.apply(&mut built, SecretMode::Test),
            Err(WarehouseIssue::Host(DatabaseType::Redshift))
        );

        // IAM with explicit cluster_id + region allows custom hosts and enforces VerifyFull TLS.
        let mut iam_prov = filled(DatabaseType::Redshift, WarehouseSignIn::AwsIam);
        iam_prov.deployment = DeploymentChoice::Provisioned;
        iam_prov.set(Field::ClusterId, "prod-cluster");
        iam_prov.set(Field::Region, "us-west-2");
        let mut built = profile(DatabaseType::Redshift, "redshift.internal.acme.test");
        built.encrypt = false;
        built.trust_server_certificate = true;
        built.tls_mode = TlsMode::Disable;
        iam_prov.apply(&mut built, SecretMode::Test).unwrap();
        assert_eq!(built.server, "redshift.internal.acme.test");
        assert!(built.encrypt);
        assert!(!built.trust_server_certificate);
        assert_eq!(built.tls_mode, TlsMode::VerifyFull);

        // IAM with explicit workgroup + region also allows custom hosts.
        let mut iam_serverless = filled(DatabaseType::Redshift, WarehouseSignIn::AwsIam);
        iam_serverless.deployment = DeploymentChoice::Serverless;
        iam_serverless.set(Field::Workgroup, "analytics-wg");
        iam_serverless.set(Field::Region, "eu-west-1");
        let mut built = profile(DatabaseType::Redshift, "privatelink.acme.test");
        iam_serverless.apply(&mut built, SecretMode::Test).unwrap();
        assert_eq!(built.server, "privatelink.acme.test");
        assert_eq!(built.tls_mode, TlsMode::VerifyFull);

        // IAM with explicit cluster_id but missing region still rejects custom hosts.
        let mut iam_no_region = filled(DatabaseType::Redshift, WarehouseSignIn::AwsIam);
        iam_no_region.deployment = DeploymentChoice::Provisioned;
        iam_no_region.set(Field::ClusterId, "prod-cluster");
        iam_no_region.set(Field::Region, "");
        let mut built = profile(DatabaseType::Redshift, "redshift.internal.acme.test");
        assert_eq!(
            iam_no_region.apply(&mut built, SecretMode::Test),
            Err(WarehouseIssue::Host(DatabaseType::Redshift))
        );
    }

    #[test]
    fn a_pasted_workspace_url_becomes_its_host() {
        let mut built = profile(
            DatabaseType::Databricks,
            " https://dbc-1.cloud.databricks.com/sql/editor?o=1 ",
        );
        filled(DatabaseType::Databricks, WarehouseSignIn::AccessToken)
            .apply(&mut built, SecretMode::Test)
            .unwrap();
        assert_eq!(built.server, "dbc-1.cloud.databricks.com");
        assert_eq!(built.port, 443);
        assert!(built.encrypt && !built.trust_server_certificate);
        assert_eq!(normalized_host("https://a@evil.test/x"), "a@evil.test");
    }

    #[test]
    fn a_warehouse_http_path_is_reduced_to_its_id() {
        assert_eq!(warehouse_id("/sql/1.0/warehouses/abc123/"), "abc123");
        assert_eq!(warehouse_id(" abc123 "), "abc123");
        let mut draft = filled(DatabaseType::Databricks, WarehouseSignIn::AccessToken);
        draft.set(Field::WarehouseId, "  ");
        assert_eq!(draft.settings(), Err(WarehouseIssue::WarehouseId));
    }

    #[test]
    fn snowflake_and_databricks_browser_sign_in_work_without_a_client_id() {
        for (engine, _) in ENGINES {
            if !WarehouseSignIn::options(engine).contains(&WarehouseSignIn::Browser) {
                continue;
            }
            let mut draft = filled(engine, WarehouseSignIn::Browser);
            draft.set(Field::ClientId, "");
            let result = draft.authentication(SecretMode::Save);
            if matches!(engine, DatabaseType::Snowflake | DatabaseType::Databricks) {
                assert!(result.is_ok(), "{engine:?} should allow empty client_id");
            } else {
                assert_eq!(result.unwrap_err(), WarehouseIssue::OwnClientId(engine));
            }
        }
    }

    #[test]
    fn databricks_browser_sign_in_allows_default_port_and_rejects_bad_ports() {
        let mut draft = filled(DatabaseType::Databricks, WarehouseSignIn::Browser);
        draft.set(Field::ClientId, "");
        draft.set(Field::RedirectPort, "");
        assert!(draft.authentication(SecretMode::Save).is_ok());
        for bad in ["0", "port", "70000"] {
            draft.set(Field::RedirectPort, bad);
            assert_eq!(
                draft.authentication(SecretMode::Save).unwrap_err(),
                WarehouseIssue::RedirectPort,
                "{bad}"
            );
        }
        let mut google = filled(DatabaseType::BigQuery, WarehouseSignIn::Browser);
        google.set(Field::RedirectPort, "");
        assert!(google.authentication(SecretMode::Save).is_ok());
    }

    fn big_query(draft: &WarehouseDraft) -> BigQuerySettings {
        match draft.settings().unwrap() {
            WarehouseSettings::BigQuery(settings) => settings,
            other => panic!("expected BigQuery settings, got {other:?}"),
        }
    }

    #[test]
    fn a_new_bigquery_connection_is_capped_and_only_the_switch_removes_it() {
        let mut draft = WarehouseDraft::new(DatabaseType::BigQuery).unwrap();
        draft.set(Field::BillingProject, "p");
        assert_eq!(
            big_query(&draft).maximum_bytes_billed,
            Some(sqlly_core::warehouse::DEFAULT_MAXIMUM_BYTES_BILLED)
        );
        for bad in ["", "0", "-1", "lots", "NaN", "inf"] {
            draft.set(Field::SpendCap, bad);
            assert_eq!(draft.settings(), Err(WarehouseIssue::SpendCap), "{bad:?}");
        }
        draft.set(Field::SpendCap, "0.5");
        assert_eq!(big_query(&draft).maximum_bytes_billed, Some(GIB / 2));
        draft.cap_on = false;
        assert_eq!(big_query(&draft).maximum_bytes_billed, None);
    }

    #[test]
    fn an_untouched_cap_keeps_its_exact_bytes() {
        let mut saved = profile(DatabaseType::BigQuery, "bigquery.googleapis.com");
        saved.warehouse = Some(WarehouseSettings::BigQuery(BigQuerySettings {
            billing_project: "p".into(),
            maximum_bytes_billed: Some(1_234_567_890_123),
            ..Default::default()
        }));
        let draft = WarehouseDraft::load(&saved).unwrap();
        assert_eq!(
            big_query(&draft).maximum_bytes_billed,
            Some(1_234_567_890_123)
        );
    }

    #[test]
    fn prices_are_read_as_exact_cents() {
        for (text, cents) in [
            ("6.25", Some(625)),
            ("5", Some(500)),
            ("0.5", Some(50)),
            ("6.255", None),
            ("", None),
            ("-1", None),
            ("1.x", None),
            ("99999999", None),
        ] {
            assert_eq!(parse_cents(text), cents, "{text:?}");
        }
    }

    #[test]
    fn extra_projects_are_split_and_blanks_dropped() {
        let mut draft = filled(DatabaseType::BigQuery, WarehouseSignIn::GoogleDefault);
        draft.set(Field::ExtraProjects, "one, two,, three ");
        assert_eq!(big_query(&draft).extra_projects, ["one", "two", "three"]);
    }

    #[test]
    fn bigquery_use_session_and_browser_oauth_impersonate_round_trip() {
        let mut draft = filled(DatabaseType::BigQuery, WarehouseSignIn::Browser);
        draft.use_session = true;
        draft.set(Field::Impersonate, "sa@proj.iam.gserviceaccount.com");
        assert!(big_query(&draft).use_session);
        let auth = draft.authentication(SecretMode::Test).unwrap();
        assert!(matches!(
            auth,
            AuthenticationType::Warehouse(WarehouseAuth::BrowserOAuth {
                impersonate: Some(ref sa),
                ..
            }) if sa == "sa@proj.iam.gserviceaccount.com"
        ));
        let mut profile = ConnectionProfile::sql_login(
            "bq",
            "bigquery.googleapis.com",
            "",
            SecretRef::empty_in_memory(),
        );
        profile.database_type = DatabaseType::BigQuery;
        draft.apply(&mut profile, SecretMode::Test).unwrap();
        let reloaded = WarehouseDraft::load(&profile).unwrap();
        assert!(reloaded.use_session);
        assert_eq!(
            reloaded.get(Field::Impersonate),
            "sa@proj.iam.gserviceaccount.com"
        );
    }

    #[test]
    fn a_redshift_deployment_needs_its_name() {
        let mut draft = WarehouseDraft::new(DatabaseType::Redshift).unwrap();
        assert!(draft.settings().is_ok(), "detection needs nothing typed");
        draft.deployment = DeploymentChoice::Provisioned;
        assert_eq!(draft.settings(), Err(WarehouseIssue::ClusterId));
        draft.deployment = DeploymentChoice::Serverless;
        assert_eq!(draft.settings(), Err(WarehouseIssue::Workgroup));
    }

    #[test]
    fn the_change_key_moves_with_every_field_and_hides_the_secret() {
        let draft = filled(DatabaseType::Snowflake, WarehouseSignIn::KeyPair);
        for field in Field::ALL {
            let mut edited = draft.clone();
            edited.set(field, "something else");
            assert_ne!(edited.fingerprint(), draft.fingerprint(), "{field:?}");
        }
        assert!(!draft.fingerprint().contains("hush"));
    }

    #[test]
    fn a_pasted_secret_lands_only_where_the_engine_takes_one() {
        let pasted = |engine| {
            let mut draft = WarehouseDraft::new(engine).unwrap();
            draft.prefill(Some("jo"), Some("hush"), None, None);
            draft
        };
        let redshift = pasted(DatabaseType::Redshift);
        assert_eq!(redshift.get(Field::Username), "jo");
        assert_eq!(redshift.get(Field::Secret), "hush");
        let snowflake = pasted(DatabaseType::Snowflake);
        assert!(snowflake.sign_in == WarehouseSignIn::AccessToken);
        assert_eq!(pasted(DatabaseType::BigQuery).get(Field::Secret), "");
    }

    #[test]
    fn prefill_populates_warehouse_settings_and_auth_for_every_engine() {
        // Snowflake
        let mut sf = WarehouseDraft::new(DatabaseType::Snowflake).unwrap();
        let sf_settings = WarehouseSettings::Snowflake(SnowflakeSettings {
            warehouse: Some("ANALYTICS_WH".into()),
            role: Some("DATA_ENG".into()),
            schema: Some("RAW".into()),
            query_tag: Some("finops-team".into()),
        });
        let sf_auth = WarehouseAuth::SnowflakeKeyPair {
            username: "ALICE".into(),
            key_path: PathBuf::from("/keys/rsa_key.p8"),
            passphrase_ref: SecretRef::empty_in_memory(),
        };
        sf.prefill(None, Some("pass123"), Some(&sf_settings), Some(&sf_auth));
        assert_eq!(sf.get(Field::Warehouse), "ANALYTICS_WH");
        assert_eq!(sf.get(Field::Role), "DATA_ENG");
        assert_eq!(sf.get(Field::Schema), "RAW");
        assert_eq!(sf.get(Field::QueryTag), "finops-team");
        assert_eq!(sf.sign_in, WarehouseSignIn::KeyPair);
        assert_eq!(sf.get(Field::Username), "ALICE");
        assert_eq!(sf.get(Field::KeyPath), "/keys/rsa_key.p8");
        assert_eq!(sf.get(Field::Secret), "pass123");

        // BigQuery
        let mut bq = WarehouseDraft::new(DatabaseType::BigQuery).unwrap();
        let bq_settings = WarehouseSettings::BigQuery(BigQuerySettings {
            billing_project: "acme-billing".into(),
            default_dataset: Some("events".into()),
            location: Some("EU".into()),
            use_query_cache: Some(false),
            include_drive_scope: true,
            ..Default::default()
        });
        let bq_auth = WarehouseAuth::GoogleServiceAccountFile {
            path: PathBuf::from("/keys/sa.json"),
            impersonate: Some("sa@acme.iam.gserviceaccount.com".into()),
        };
        bq.prefill(None, None, Some(&bq_settings), Some(&bq_auth));
        assert_eq!(bq.get(Field::BillingProject), "acme-billing");
        assert_eq!(bq.get(Field::DefaultDataset), "events");
        assert_eq!(bq.get(Field::Location), "EU");
        assert!(!bq.use_query_cache);
        assert!(bq.include_drive_scope);
        assert_eq!(bq.sign_in, WarehouseSignIn::GoogleKeyFile);
        assert_eq!(bq.get(Field::KeyPath), "/keys/sa.json");
        assert_eq!(
            bq.get(Field::Impersonate),
            "sa@acme.iam.gserviceaccount.com"
        );

        // Databricks
        let mut dbx = WarehouseDraft::new(DatabaseType::Databricks).unwrap();
        let dbx_settings = WarehouseSettings::Databricks(DatabricksSettings {
            warehouse_id: "abc123def456".into(),
            schema: Some("gold".into()),
            start_without_asking: true,
        });
        let dbx_auth = WarehouseAuth::BrowserOAuth {
            client_id: String::new(),
            redirect_port: Some(8020),
            client_secret_ref: SecretRef::empty_in_memory(),
            impersonate: None,
        };
        dbx.prefill(None, None, Some(&dbx_settings), Some(&dbx_auth));
        assert_eq!(dbx.get(Field::WarehouseId), "abc123def456");
        assert_eq!(dbx.get(Field::Schema), "gold");
        assert!(dbx.start_without_asking);
        assert_eq!(dbx.sign_in, WarehouseSignIn::Browser);
        assert_eq!(dbx.get(Field::RedirectPort), "8020");

        // Redshift
        let mut rs = WarehouseDraft::new(DatabaseType::Redshift).unwrap();
        let rs_settings = WarehouseSettings::Redshift(RedshiftSettings {
            deployment: RedshiftDeployment::Serverless {
                workgroup: "bi-workgroup".into(),
            },
            region: Some("us-east-1".into()),
        });
        let rs_auth = WarehouseAuth::RedshiftIam {
            profile: Some("prod".into()),
            db_user: "analyst".into(),
        };
        rs.prefill(None, None, Some(&rs_settings), Some(&rs_auth));
        assert_eq!(rs.deployment, DeploymentChoice::Serverless);
        assert_eq!(rs.get(Field::Workgroup), "bi-workgroup");
        assert_eq!(rs.get(Field::Region), "us-east-1");
        assert_eq!(rs.sign_in, WarehouseSignIn::AwsIam);
        assert_eq!(rs.get(Field::AwsProfile), "prod");
        assert_eq!(rs.get(Field::Username), "analyst");
    }

    #[test]
    fn snowflake_query_tag_and_bigquery_toggles_round_trip_and_affect_fingerprint() {
        // Snowflake query_tag
        let mut sf = WarehouseDraft::new(DatabaseType::Snowflake).unwrap();
        sf.set(Field::QueryTag, "cost-center-42");
        let WarehouseSettings::Snowflake(settings) = sf.settings().unwrap() else {
            panic!("expected Snowflake settings");
        };
        assert_eq!(settings.query_tag.as_deref(), Some("cost-center-42"));

        // BigQuery defaults: use_query_cache = true, include_drive_scope = false
        let mut bq = WarehouseDraft::new(DatabaseType::BigQuery).unwrap();
        bq.set(Field::BillingProject, "p");
        assert_eq!(big_query(&bq).use_query_cache, Some(true));
        assert!(!big_query(&bq).include_drive_scope);
        let fp_default = bq.fingerprint();

        bq.use_query_cache = false;
        assert_ne!(bq.fingerprint(), fp_default);
        assert_eq!(big_query(&bq).use_query_cache, Some(false));
        let fp_no_cache = bq.fingerprint();

        bq.include_drive_scope = true;
        assert_ne!(bq.fingerprint(), fp_no_cache);
        assert!(big_query(&bq).include_drive_scope);

        // Save and reload preserves both toggles.
        let mut saved = profile(DatabaseType::BigQuery, "bigquery.googleapis.com");
        bq.apply(&mut saved, SecretMode::Save).unwrap();
        let reloaded = WarehouseDraft::load(&saved).unwrap();
        assert!(!reloaded.use_query_cache);
        assert!(reloaded.include_drive_scope);
    }

    #[test]
    fn other_engines_have_no_warehouse_section() {
        for engine in DatabaseType::ALL {
            assert_eq!(WarehouseDraft::new(engine).is_some(), is_warehouse(engine));
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[gpui::test]
    fn a_key_file_goes_only_to_the_connection_it_was_chosen_for(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        let profile = profile(DatabaseType::Snowflake, "org-acct.snowflakecomputing.com");
        let (form, cx) = cx.add_window_view(WarehouseForm::new);
        for (switches, expected) in [(false, "/keys/a.p8"), (true, "")] {
            form.update_in(cx, |form, window, cx| {
                form.load(&profile, window, cx);
                form.browse_key_file(window, cx);
                if switches {
                    form.load(&profile, window, cx);
                }
            });
            cx.run_until_parked();
            cx.simulate_path_prompt_response(|_| Some(vec!["/keys/a.p8".into()]));
            cx.run_until_parked();
            form.read_with(cx, |form, cx| {
                let input = &form.inputs[Field::KeyPath as usize];
                assert_eq!(input.read(cx).value().as_ref(), expected);
            });
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[gpui::test]
    fn a_chosen_key_file_is_still_there_after_saving(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let (form, cx) = cx.add_window_view(WarehouseForm::new);
        for (engine, server, sign_in) in [
            (
                DatabaseType::Snowflake,
                "org-acct.snowflakecomputing.com",
                WarehouseSignIn::KeyPair,
            ),
            (
                DatabaseType::BigQuery,
                "bigquery.googleapis.com",
                WarehouseSignIn::GoogleKeyFile,
            ),
        ] {
            let file = dir.path().join(format!("{engine:?}.json"));
            let mut draft = filled(engine, sign_in);
            draft.set(Field::KeyPath, "/keys/old.key");
            let mut saved = profile(engine, server);
            draft.apply(&mut saved, SecretMode::Save).unwrap();
            form.update_in(cx, |form, window, cx| {
                form.load(&saved, window, cx);
                form.browse_key_file(window, cx);
            });
            cx.run_until_parked();
            cx.simulate_path_prompt_response(|_| Some(vec!["/keys/new.key".into()]));
            cx.run_until_parked();
            form.read_with(cx, |form, _| {
                form.apply(&mut saved, SecretMode::Save).unwrap();
            });
            let id = saved.id.0;
            crate::connection::ConnectionStore::from_path(&file).add(saved);

            let again = crate::connection::ConnectionStore::from_path(&file)
                .get(id)
                .expect("the saved connection");
            form.update_in(cx, |form, window, cx| form.load(&again, window, cx));
            form.read_with(cx, |form, cx| {
                let input = &form.inputs[Field::KeyPath as usize];
                assert_eq!(
                    input.read(cx).value().as_ref(),
                    "/keys/new.key",
                    "{engine:?}"
                );
            });
        }
    }
}
