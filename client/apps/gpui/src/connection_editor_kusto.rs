//! The Azure Data Explorer section of the connection forms: sign-in with the
//! Azure CLI, a managed identity or a service principal, the proxy, and what
//! the cluster address says about the cluster. The connection editor and the
//! connection manager each hold one [`KustoForm`] and let it finish the
//! profile they built ([`KustoForm::apply`]).
//!
//! Secrets are typed into masked fields and leave this entity only as a
//! keyring reference (on save) or in memory on the throwaway profile a test
//! opens. A saved secret is never read back into a field.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash as _, Hasher as _};
use std::path::PathBuf;

#[cfg(not(target_arch = "wasm32"))]
use gpui::Task;
use gpui::{
    AnyElement, Context, Entity, EventEmitter, IntoElement, Render, Subscription, Window, div,
    prelude::*, px,
};
use gpui_component::button::Button;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::select::{Select, SelectEvent, SelectState};
use sqlly_core::connection::{ProxyHop, ProxyKind};
use sqlly_core::kusto_endpoint::{KustoCloud, KustoClusterKind, is_client_id, is_tenant};
use sqlly_core::{
    AuthenticationType, ConnectionProfile, DatabaseType, KustoEndpoint, SecretProvider, SecretRef,
    WarehouseAuth,
};
use uuid::Uuid;

use crate::connection_management::AuthMode;
pub(crate) use crate::connection_management::lance_cloud_model::SecretMode;
use crate::localization::text;
use crate::theme::Theme;

/// A text field of the section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum Field {
    Tenant,
    ClientId,
    CertificatePath,
    Secret,
    Proxy,
    ProxyPassword,
}

impl Field {
    pub(crate) const ALL: [Field; 6] = [
        Field::Tenant,
        Field::ClientId,
        Field::CertificatePath,
        Field::Secret,
        Field::Proxy,
        Field::ProxyPassword,
    ];

    fn example(self) -> &'static str {
        match self {
            Field::Tenant => "contoso.onmicrosoft.com",
            Field::ClientId => "00000000-0000-0000-0000-000000000000",
            Field::Proxy => "http://proxy.example.com:8080",
            Field::CertificatePath | Field::Secret | Field::ProxyPassword => "",
        }
    }

    fn is_masked(self) -> bool {
        matches!(self, Field::Secret | Field::ProxyPassword)
    }
}

/// Which Azure identity signs in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Identity {
    Cli,
    Managed,
    Secret,
    Certificate,
}

impl Identity {
    pub(crate) const ALL: [Identity; 4] = [
        Identity::Cli,
        Identity::Managed,
        Identity::Secret,
        Identity::Certificate,
    ];

    fn label(self) -> String {
        match self {
            Identity::Cli => text("connections.kusto.identity_cli"),
            Identity::Managed => text("connections.kusto.identity_managed"),
            Identity::Secret => text("connections.kusto.identity_secret"),
            Identity::Certificate => text("connections.kusto.identity_certificate"),
        }
    }

    fn note(self) -> String {
        match self {
            Identity::Cli => text("connections.kusto.note_cli"),
            Identity::Managed => text("connections.kusto.note_managed"),
            Identity::Secret => text("connections.kusto.note_secret"),
            Identity::Certificate => text("connections.kusto.note_certificate"),
        }
    }

    fn fields(self) -> &'static [Field] {
        match self {
            Identity::Cli => &[Field::Tenant],
            Identity::Managed => &[Field::ClientId],
            Identity::Secret => &[Field::Tenant, Field::ClientId, Field::Secret],
            Identity::Certificate => &[
                Field::Tenant,
                Field::ClientId,
                Field::CertificatePath,
                Field::Secret,
            ],
        }
    }
}

/// Why the section's values cannot be used yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Issue {
    Tenant,
    ClientId,
    Secret,
    Certificate,
    ProxyAddress,
    ProxyKind,
}

impl Issue {
    fn message(self) -> String {
        match self {
            Issue::Tenant => text("connections.kusto.issue_tenant"),
            Issue::ClientId => text("connections.kusto.issue_client_id"),
            Issue::Secret => text("connections.kusto.issue_secret"),
            Issue::Certificate => text("connections.kusto.issue_certificate"),
            Issue::ProxyAddress => text("connections.kusto.issue_proxy_address"),
            Issue::ProxyKind => text("connections.kusto.issue_proxy_kind"),
        }
    }
}

/// A proxy address as typed: `proxy:8080` or `http://user:password@proxy:8080`.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ProxyAddress {
    host: String,
    port: u16,
    user: Option<String>,
    password: Option<String>,
}

impl ProxyAddress {
    /// `None` for a blank field, which means the system's own settings.
    pub(crate) fn parse(input: &str) -> Result<Option<ProxyAddress>, Issue> {
        let input = input.trim();
        if input.is_empty() {
            return Ok(None);
        }
        let address = match input.split_once("://") {
            Some((scheme, _)) if scheme.eq_ignore_ascii_case("http") => input.to_string(),
            Some(_) => return Err(Issue::ProxyKind),
            None => format!("http://{input}"),
        };
        let url = url::Url::parse(&address).map_err(|_| Issue::ProxyAddress)?;
        if !matches!(url.path(), "" | "/") || url.query().is_some() || url.fragment().is_some() {
            return Err(Issue::ProxyAddress);
        }
        let part = |text: &str| {
            // Undo the `%XX` escapes only: a `+` in a user name is a `+`.
            let escaped = text
                .replace('+', "%2B")
                .replace('&', "%26")
                .replace('=', "%3D");
            url::form_urlencoded::parse(escaped.as_bytes())
                .next()
                .map(|(text, _)| text.into_owned())
                .filter(|text| !text.is_empty())
        };
        Ok(Some(ProxyAddress {
            host: url
                .host_str()
                .filter(|host| !host.is_empty())
                .ok_or(Issue::ProxyAddress)?
                .to_string(),
            port: url.port_or_known_default().ok_or(Issue::ProxyAddress)?,
            user: part(url.username()),
            password: url.password().and_then(part),
        }))
    }

    /// The address without its password.
    fn text(hop: &ProxyHop) -> String {
        let scheme = match hop.kind {
            ProxyKind::HttpConnect => "http",
            ProxyKind::Socks5 => "socks5",
        };
        let user = hop
            .username
            .as_deref()
            .filter(|user| !user.is_empty())
            .and_then(|user| {
                let mut escaped = url::Url::parse("http://proxy").ok()?;
                escaped.set_username(&user.replace('%', "%25")).ok()?;
                Some(format!("{}@", escaped.username()))
            })
            .unwrap_or_default();
        format!("{scheme}://{user}{}:{}", hop.host, hop.port)
    }
}

/// What the fields hold, independent of any window. Deliberately not `Debug`:
/// it carries typed secrets.
#[derive(Clone)]
pub(crate) struct KustoDraft {
    identity: Identity,
    values: [String; Field::ALL.len()],
    /// The keyring entry the profile was loaded with and the identity it
    /// belongs to; useless to any other.
    stored: Option<(Identity, Uuid)>,
    /// The proxy password's keyring entry and the proxy it belongs to.
    stored_proxy: Option<(ProxyAddress, Uuid)>,
    fresh: Uuid,
    fresh_proxy: Uuid,
    duplicated: bool,
}

impl Default for KustoDraft {
    fn default() -> Self {
        Self {
            identity: Identity::Cli,
            values: Default::default(),
            stored: None,
            stored_proxy: None,
            fresh: Uuid::new_v4(),
            fresh_proxy: Uuid::new_v4(),
            duplicated: false,
        }
    }
}

fn keyring_id(secret: &SecretRef) -> Option<Uuid> {
    (secret.provider == SecretProvider::MacOsKeychain)
        .then(|| Uuid::parse_str(&secret.key).ok())
        .flatten()
}

fn keyring(id: Uuid) -> SecretRef {
    SecretRef {
        provider: SecretProvider::MacOsKeychain,
        key: id.to_string(),
    }
}

/// The reference a typed or stored secret becomes.
fn reference(write: Option<(Uuid, String)>, stored: Option<Uuid>, mode: SecretMode) -> SecretRef {
    match (write, mode) {
        (Some((id, _)), SecretMode::Save) => keyring(id),
        (Some((_, typed)), SecretMode::Test) => SecretRef {
            provider: SecretProvider::InMemory,
            key: typed,
        },
        (None, _) => stored.map_or_else(SecretRef::empty_in_memory, keyring),
    }
}

impl KustoDraft {
    pub(crate) fn load(profile: &ConnectionProfile) -> Self {
        let mut draft = Self::default();
        if let Some(hop) = &profile.transport.proxy {
            draft.set(Field::Proxy, ProxyAddress::text(hop));
            match &hop.password {
                Some(secret) if secret.provider == SecretProvider::InMemory => {
                    draft.set(Field::ProxyPassword, secret.key.clone());
                }
                Some(secret) => {
                    draft.stored_proxy = ProxyAddress::parse(draft.get(Field::Proxy))
                        .ok()
                        .flatten()
                        .zip(keyring_id(secret));
                }
                None => {}
            }
        }
        let AuthenticationType::Warehouse(auth) = &profile.authentication else {
            return draft;
        };
        draft.identity = match auth {
            WarehouseAuth::AzureCli { tenant } => {
                draft.set(Field::Tenant, tenant.clone());
                Identity::Cli
            }
            WarehouseAuth::AzureManagedIdentity { client_id } => {
                draft.set(Field::ClientId, client_id.clone());
                Identity::Managed
            }
            WarehouseAuth::AzureServicePrincipal {
                tenant, client_id, ..
            } => {
                draft.set(Field::Tenant, tenant.clone());
                draft.set(Field::ClientId, client_id.clone());
                Identity::Secret
            }
            WarehouseAuth::AzureServicePrincipalCertificate {
                tenant,
                client_id,
                path,
                ..
            } => {
                draft.set(Field::Tenant, tenant.clone());
                draft.set(Field::ClientId, client_id.clone());
                draft.set(Field::CertificatePath, path.to_string_lossy());
                Identity::Certificate
            }
            _ => return draft,
        };
        if let Some(secret) = auth.secret_ref() {
            match keyring_id(secret) {
                Some(id) => draft.stored = Some((draft.identity, id)),
                None if secret.provider == SecretProvider::InMemory => {
                    draft.set(Field::Secret, secret.key.clone());
                }
                None => {}
            }
        }
        draft
    }

    pub(crate) fn get(&self, field: Field) -> &str {
        &self.values[field as usize]
    }

    pub(crate) fn set(&mut self, field: Field, value: impl Into<String>) {
        self.values[field as usize] = value.into();
    }

    /// Another identity drops the typed secret: a passphrase must never be
    /// sent as a client secret.
    pub(crate) fn set_identity(&mut self, identity: Identity) {
        if self.identity != identity {
            self.identity = identity;
            self.set(Field::Secret, "");
        }
    }

    fn stored_id(&self) -> Option<Uuid> {
        self.stored
            .filter(|(identity, _)| *identity == self.identity)
            .map(|(_, id)| id)
    }

    /// The typed secret and the keyring id a save puts it under.
    fn secret_write(&self) -> Option<(Uuid, String)> {
        let typed = self.get(Field::Secret);
        (self.identity.fields().contains(&Field::Secret) && !typed.is_empty())
            .then(|| (self.stored_id().unwrap_or(self.fresh), typed.to_string()))
    }

    /// The saved password's keyring entry, unless the field now names another
    /// proxy or user: a password must not go to a proxy it was not typed for.
    fn stored_proxy_id(&self) -> Option<Uuid> {
        let (saved, id) = self.stored_proxy.as_ref()?;
        let now = ProxyAddress::parse(self.get(Field::Proxy)).ok().flatten()?;
        (now.host.eq_ignore_ascii_case(&saved.host)
            && now.port == saved.port
            && now.user == saved.user)
            .then_some(*id)
    }

    fn proxy_password_write(&self) -> Option<(Uuid, String)> {
        let proxy = ProxyAddress::parse(self.get(Field::Proxy)).ok().flatten()?;
        proxy.user.as_ref()?;
        let typed = proxy
            .password
            .unwrap_or_else(|| self.get(Field::ProxyPassword).to_string());
        (!typed.is_empty()).then(|| (self.stored_proxy_id().unwrap_or(self.fresh_proxy), typed))
    }

    pub(crate) fn authentication(&self, mode: SecretMode) -> Result<WarehouseAuth, Issue> {
        let value = |field: Field| self.get(field).trim().to_string();
        let tenant = value(Field::Tenant);
        let client_id = value(Field::ClientId);
        let secret = || reference(self.secret_write(), self.stored_id(), mode);
        if self.identity.fields().contains(&Field::Tenant)
            && !is_tenant(&tenant)
            && !(self.identity == Identity::Cli && tenant.is_empty())
        {
            return Err(Issue::Tenant);
        }
        if self.identity.fields().contains(&Field::ClientId)
            && !is_client_id(&client_id)
            && !(self.identity == Identity::Managed && client_id.is_empty())
        {
            return Err(Issue::ClientId);
        }
        Ok(match self.identity {
            Identity::Cli => WarehouseAuth::AzureCli { tenant },
            Identity::Managed => WarehouseAuth::AzureManagedIdentity { client_id },
            Identity::Secret => {
                let secret_ref = secret();
                if secret_ref.is_empty_in_memory() {
                    return Err(Issue::Secret);
                }
                WarehouseAuth::AzureServicePrincipal {
                    tenant,
                    client_id,
                    secret_ref,
                }
            }
            Identity::Certificate => {
                let path = value(Field::CertificatePath);
                if path.is_empty() {
                    return Err(Issue::Certificate);
                }
                WarehouseAuth::AzureServicePrincipalCertificate {
                    tenant,
                    client_id,
                    path: PathBuf::from(path),
                    passphrase_ref: secret(),
                }
            }
        })
    }

    pub(crate) fn proxy(&self, mode: SecretMode) -> Result<Option<ProxyHop>, Issue> {
        let Some(proxy) = ProxyAddress::parse(self.get(Field::Proxy))? else {
            return Ok(None);
        };
        let password = proxy
            .user
            .is_some()
            .then(|| reference(self.proxy_password_write(), self.stored_proxy_id(), mode))
            .filter(|secret| !secret.is_empty_in_memory());
        Ok(Some(ProxyHop {
            kind: ProxyKind::HttpConnect,
            host: proxy.host,
            port: proxy.port,
            username: proxy.user,
            password,
        }))
    }

    fn fingerprint(&self) -> String {
        let mut hasher = DefaultHasher::new();
        self.identity.hash(&mut hasher);
        self.values.hash(&mut hasher);
        format!("{:016x}", hasher.finish())
    }
}

/// Something in the section changed; the host clears an old test result.
pub(crate) struct KustoFormChanged;

pub(crate) struct KustoForm {
    /// `None` while the host's engine is not Azure Data Explorer.
    draft: Option<KustoDraft>,
    /// The host's sign-in is [`AuthMode::AzureIdentity`].
    identity_chosen: bool,
    browser_chosen: bool,
    server: String,
    inputs: Vec<Entity<InputState>>,
    identity_select: Entity<SelectState<Vec<String>>>,
    select_stale: bool,
    /// The draft changed under the fields; they are refilled on the next
    /// render, where a `Window` exists.
    refill: bool,
    #[cfg(not(target_arch = "wasm32"))]
    file_prompt: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<KustoFormChanged> for KustoForm {}

impl KustoForm {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut subscriptions = Vec::new();
        let mut inputs = Vec::new();
        for field in Field::ALL {
            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .masked(field.is_masked())
                    .placeholder(field.example())
            });
            subscriptions.push(cx.subscribe_in(
                &input,
                window,
                move |this: &mut Self, state, event: &InputEvent, _window, cx| match event {
                    InputEvent::Change => {
                        let value = state.read(cx).value().to_string();
                        if let Some(draft) = this.draft.as_mut()
                            && draft.get(field) != value
                        {
                            draft.set(field, value);
                            this.changed(cx);
                        }
                    }
                    InputEvent::Blur if field == Field::Proxy => this.hide_proxy_password(cx),
                    _ => {}
                },
            ));
            inputs.push(input);
        }
        let identity_select = cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        subscriptions.push(cx.subscribe_in(
            &identity_select,
            window,
            |this: &mut Self, select, _: &SelectEvent<Vec<String>>, _window, cx| {
                let row = crate::connection_editor::select_row(select, cx);
                if let Some(draft) = this.draft.as_mut()
                    && let Some(identity) = row.and_then(|row| Identity::ALL.get(row).copied())
                    && draft.identity != identity
                {
                    draft.set_identity(identity);
                    this.refill = true;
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
        Self {
            draft: None,
            identity_chosen: false,
            browser_chosen: false,
            server: String::new(),
            inputs,
            identity_select,
            select_stale: true,
            refill: false,
            #[cfg(not(target_arch = "wasm32"))]
            file_prompt: None,
            _subscriptions: subscriptions,
        }
    }

    fn changed(&mut self, cx: &mut Context<Self>) {
        cx.emit(KustoFormChanged);
        cx.notify();
    }

    /// A password pasted inside the proxy address moves to its masked field.
    fn hide_proxy_password(&mut self, cx: &mut Context<Self>) {
        let Some(draft) = self.draft.as_mut() else {
            return;
        };
        if let Ok(Some(proxy)) = ProxyAddress::parse(draft.get(Field::Proxy))
            && let Some(password) = proxy.password
        {
            let shown = ProxyAddress::text(&ProxyHop {
                kind: ProxyKind::HttpConnect,
                host: proxy.host,
                port: proxy.port,
                username: proxy.user,
                password: None,
            });
            draft.set(Field::Proxy, shown);
            draft.set(Field::ProxyPassword, password);
            self.refill = true;
            self.changed(cx);
        }
    }

    /// Follow the host form: its server field and its chosen sign-in.
    pub(crate) fn sync(&mut self, server: &str, mode: AuthMode) {
        if self.server != server {
            self.server = server.to_string();
        }
        self.identity_chosen = mode == AuthMode::AzureIdentity;
        self.browser_chosen = mode == AuthMode::EntraBrowser;
    }

    /// Follow the host's engine; Azure Data Explorer keeps what was typed.
    pub(crate) fn set_engine(&mut self, engine: DatabaseType, cx: &mut Context<Self>) {
        let kusto = engine == DatabaseType::Kusto;
        if self.draft.is_some() != kusto {
            #[cfg(not(target_arch = "wasm32"))]
            {
                self.file_prompt = None;
            }
            self.draft = kusto.then(KustoDraft::default);
            self.refresh(cx);
        }
    }

    pub(crate) fn load(&mut self, profile: &ConnectionProfile, cx: &mut Context<Self>) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.file_prompt = None;
        }
        self.draft =
            (profile.database_type == DatabaseType::Kusto).then(|| KustoDraft::load(profile));
        self.server = profile.server.clone();
        self.refresh(cx);
    }

    /// The loaded profile is an unsaved copy. Its secrets were not copied, so
    /// the section asks for them again and says why.
    pub(crate) fn mark_duplicate(&mut self, cx: &mut Context<Self>) {
        if let Some(draft) = self.draft.as_mut() {
            draft.duplicated = draft.stored.is_some() || draft.stored_proxy.is_some();
            draft.stored = None;
            draft.stored_proxy = None;
            draft.fresh = Uuid::new_v4();
            draft.fresh_proxy = Uuid::new_v4();
            draft.set(Field::Secret, "");
            draft.set(Field::ProxyPassword, "");
        }
        self.refresh(cx);
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.refill = true;
        self.select_stale = true;
        cx.notify();
    }

    /// Finish `profile`, which signs in with `mode`; the error is ready to
    /// show. Does nothing for another engine.
    pub(crate) fn apply(
        &self,
        profile: &mut ConnectionProfile,
        mode: AuthMode,
        secrets: SecretMode,
    ) -> Result<(), String> {
        let Some(draft) = &self.draft else {
            return Ok(());
        };
        profile.transport.proxy = draft.proxy(secrets).map_err(Issue::message)?;
        if mode == AuthMode::AzureIdentity {
            profile.authentication = AuthenticationType::Warehouse(
                draft.authentication(secrets).map_err(Issue::message)?,
            );
            profile.entra_account = None;
        }
        Ok(())
    }

    /// Write the typed secrets to the system credential store under the ids a
    /// `Save` profile references. Called before that profile is stored; an
    /// error aborts the save.
    pub(crate) fn persist_secrets(&self, mode: AuthMode) -> Result<(), String> {
        let Some(draft) = &self.draft else {
            return Ok(());
        };
        let secret = (mode == AuthMode::AzureIdentity)
            .then(|| draft.secret_write())
            .flatten();
        for (id, secret) in secret.into_iter().chain(draft.proxy_password_write()) {
            crate::sql_credentials::store_password(id, &secret)?;
        }
        Ok(())
    }

    /// After the profile was stored: what was typed is now what is stored, and
    /// secrets the saved profile no longer uses are removed.
    pub(crate) fn finish_save(&mut self, mode: AuthMode, cx: &mut Context<Self>) {
        let Some(draft) = self.draft.as_mut() else {
            return;
        };
        let secret = (mode == AuthMode::AzureIdentity)
            .then(|| draft.secret_write().map(|(id, _)| id).or(draft.stored_id()))
            .flatten();
        let proxy_user = ProxyAddress::parse(draft.get(Field::Proxy))
            .ok()
            .flatten()
            .is_some_and(|proxy| proxy.user.is_some());
        let proxy = proxy_user
            .then(|| {
                draft
                    .proxy_password_write()
                    .map(|(id, _)| id)
                    .or(draft.stored_proxy_id())
            })
            .flatten();
        for (old, kept) in [
            (draft.stored.map(|(_, id)| id), secret),
            (draft.stored_proxy.as_ref().map(|(_, id)| *id), proxy),
        ] {
            if let Some(old) = old
                && Some(old) != kept
                && let Err(error) = crate::sql_credentials::delete_password(old)
            {
                tracing::warn!(%error, "could not remove an unused Azure Data Explorer secret");
            }
        }
        draft.stored = secret.map(|id| (draft.identity, id));
        draft.stored_proxy = ProxyAddress::parse(draft.get(Field::Proxy))
            .ok()
            .flatten()
            .zip(proxy);
        draft.fresh = Uuid::new_v4();
        draft.fresh_proxy = Uuid::new_v4();
        draft.duplicated = false;
        draft.set(Field::Secret, "");
        draft.set(Field::ProxyPassword, "");
        self.refresh(cx);
    }

    pub(crate) fn fingerprint(&self) -> String {
        self.draft
            .as_ref()
            .map(KustoDraft::fingerprint)
            .unwrap_or_default()
    }

    fn sync_fields(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(draft) = &self.draft else {
            return;
        };
        if std::mem::take(&mut self.refill) {
            for (field, input) in Field::ALL.into_iter().zip(&self.inputs) {
                let value = draft.get(field).to_string();
                input.update(cx, |state, cx| {
                    if state.value().as_ref() != value.as_str() {
                        state.set_value(value, window, cx);
                    }
                });
            }
        }
        if std::mem::take(&mut self.select_stale) {
            let row = Identity::ALL.iter().position(|i| *i == draft.identity);
            let labels: Vec<String> = Identity::ALL.iter().map(|i| i.label()).collect();
            self.identity_select.update(cx, |state, cx| {
                state.set_items(labels, window, cx);
                state.set_selected_index(row.map(gpui_component::IndexPath::new), window, cx);
            });
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn browse_certificate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = self.inputs[Field::CertificatePath as usize].clone();
        let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(text("connections.kusto.browse_prompt").into()),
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

    #[cfg(target_arch = "wasm32")]
    fn browse_certificate(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {}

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

    fn field_label(draft: &KustoDraft, field: Field) -> String {
        match (field, draft.identity) {
            (Field::Tenant, Identity::Cli) => text("connections.kusto.field_tenant_optional"),
            (Field::Tenant, _) => text("connections.kusto.field_tenant"),
            (Field::ClientId, Identity::Managed) => {
                text("connections.kusto.field_client_id_managed")
            }
            (Field::ClientId, _) => text("connections.kusto.field_client_id"),
            (Field::CertificatePath, _) => text("connections.kusto.field_certificate"),
            (Field::Secret, Identity::Certificate) => text("connections.kusto.field_passphrase"),
            (Field::Secret, _) => text("connections.kusto.field_secret"),
            (Field::Proxy, _) => text("connections.kusto.field_proxy"),
            (Field::ProxyPassword, _) => text("connections.kusto.field_proxy_password"),
        }
    }

    fn field_row(&self, draft: &KustoDraft, field: Field, cx: &mut Context<Self>) -> AnyElement {
        let input = Input::new(&self.inputs[field as usize]);
        let label = Self::field_label(draft, field);
        if field == Field::CertificatePath {
            return Self::labeled(
                label,
                div()
                    .flex()
                    .items_center()
                    .gap(px(Theme::scaled(6.0)))
                    .child(div().flex_1().min_w_0().child(input))
                    .when(cfg!(not(target_arch = "wasm32")), |row| {
                        row.child(
                            Button::new("kusto-certificate-browse")
                                .label(text("connections.kusto.browse_button"))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.browse_certificate(window, cx);
                                })),
                        )
                    }),
            );
        }
        Self::labeled(label, input)
    }

    fn cluster_note(&self) -> Option<String> {
        cluster_note(&self.server)
    }
}

/// What kind of cluster an address names, for people.
pub(crate) fn kind_label(kind: KustoClusterKind) -> String {
    match kind {
        KustoClusterKind::Cluster => text("connections.kusto.kind_cluster"),
        KustoClusterKind::FabricEventhouse => text("connections.kusto.kind_eventhouse"),
        KustoClusterKind::SynapsePool => text("connections.kusto.kind_synapse"),
        KustoClusterKind::Emulator => text("connections.kusto.kind_emulator"),
        KustoClusterKind::AzureMonitor => text("connections.kusto.kind_azure_monitor"),
        KustoClusterKind::ResourceGraph => text("connections.kusto.kind_resource_graph"),
    }
}

/// The cloud an address belongs to, for people.
pub(crate) fn cloud_label(cloud: KustoCloud) -> String {
    match cloud {
        KustoCloud::Public => text("connections.kusto.cloud_public"),
        KustoCloud::UsGovernment => text("connections.kusto.cloud_us_government"),
        KustoCloud::China => text("connections.kusto.cloud_china"),
        KustoCloud::UsNat => text("connections.kusto.cloud_us_nat"),
        KustoCloud::UsSec => text("connections.kusto.cloud_us_sec"),
        KustoCloud::France => text("connections.kusto.cloud_france"),
        KustoCloud::Germany => text("connections.kusto.cloud_germany"),
        KustoCloud::Singapore => text("connections.kusto.cloud_singapore"),
    }
}

/// One line under the server: the kind of cluster, its cloud, and where it
/// signs in. `None` while the address is not a cluster's.
fn cluster_note(server: &str) -> Option<String> {
    let endpoint = KustoEndpoint::parse(server).ok()?;
    let Some(cloud) = endpoint.cloud() else {
        return Some(text("connections.kusto.emulator_note"));
    };
    Some(crate::localization::format(
        "connections.kusto.cluster_note",
        &[
            ("kind", kind_label(endpoint.kind()).as_str()),
            ("cloud", &cloud_label(cloud)),
            (
                "authority",
                cloud.login_authority().trim_start_matches("https://"),
            ),
        ],
    ))
}

impl Render for KustoForm {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_fields(window, cx);
        let body = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(10.0)))
            .text_color(Theme::text());
        let Some(draft) = self.draft.clone() else {
            return body;
        };
        let mut rows = Vec::new();
        if self.identity_chosen {
            rows.push(Self::labeled(
                text("connections.kusto.identity_label"),
                Select::new(&self.identity_select),
            ));
            for field in draft.identity.fields() {
                rows.push(self.field_row(&draft, *field, cx));
            }
            rows.push(Self::note(draft.identity.note()));
            if draft.stored_id().is_some() && draft.get(Field::Secret).is_empty() {
                rows.push(Self::note(text("connections.kusto.secret_saved_note")));
            }
        }
        if draft.duplicated {
            rows.push(Self::note(text("connections.kusto.secret_not_copied_note")));
        }
        if let Some(note) = self.cluster_note() {
            rows.push(Self::note(note));
        }
        let national = KustoEndpoint::parse(&self.server)
            .ok()
            .and_then(|endpoint| endpoint.cloud())
            .is_some_and(|cloud| cloud != KustoCloud::Public);
        if self.browser_chosen && national {
            rows.push(Self::note(text("connections.kusto.browser_other_cloud")));
        }
        rows.push(self.field_row(&draft, Field::Proxy, cx));
        let proxy = ProxyAddress::parse(draft.get(Field::Proxy));
        match &proxy {
            Ok(Some(proxy)) if proxy.user.is_some() => {
                rows.push(self.field_row(&draft, Field::ProxyPassword, cx));
                if draft.stored_proxy_id().is_some() && draft.get(Field::ProxyPassword).is_empty() {
                    rows.push(Self::note(text(
                        "connections.kusto.proxy_password_saved_note",
                    )));
                }
            }
            Ok(_) => rows.push(Self::note(text("connections.kusto.proxy_note"))),
            Err(issue) => rows.push(
                div()
                    .text_size(px(Theme::font_size_ratio(0.85)))
                    .text_color(Theme::error())
                    .whitespace_normal()
                    .child(issue.message())
                    .into_any_element(),
            ),
        }
        body.children(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const APP: &str = "11111111-2222-3333-4444-555555555555";

    fn filled(identity: Identity) -> KustoDraft {
        let mut draft = KustoDraft::default();
        draft.set_identity(identity);
        draft.set(Field::Tenant, "contoso.example");
        draft.set(Field::ClientId, APP);
        draft.set(Field::CertificatePath, "/keys/app.pem");
        draft.set(Field::Secret, "s3cret-value");
        draft
    }

    fn profile(draft: &KustoDraft, mode: SecretMode) -> ConnectionProfile {
        let mut profile = ConnectionProfile::sql_login(
            "adx",
            "https://help.kusto.windows.net",
            "",
            SecretRef::empty_in_memory(),
        );
        profile.database_type = DatabaseType::Kusto;
        profile.authentication = AuthenticationType::Warehouse(draft.authentication(mode).unwrap());
        profile.transport.proxy = draft.proxy(mode).unwrap();
        profile
    }

    #[test]
    fn field_indexes_match_their_place_in_the_list() {
        for (index, field) in Field::ALL.into_iter().enumerate() {
            assert_eq!(field as usize, index);
        }
    }

    #[test]
    fn a_saved_profile_never_holds_a_typed_secret_and_reopens_the_same() {
        for identity in Identity::ALL {
            let mut draft = filled(identity);
            draft.set(Field::Proxy, "http://ann:pr0xy-pass@proxy.example:3128");
            let saved = profile(&draft, SecretMode::Save);
            let json = serde_json::to_string(&saved).unwrap();
            assert!(!json.contains("s3cret-value"), "{identity:?}");
            assert!(!json.contains("pr0xy-pass"), "{identity:?}");
            assert!(saved.validate_warehouse().is_empty());
            let reopened: ConnectionProfile = serde_json::from_str(&json).unwrap();
            let again = KustoDraft::load(&reopened);
            assert_eq!(again.identity, identity);
            assert_eq!(again.get(Field::Secret), "");
            assert_eq!(again.get(Field::Proxy), "http://ann@proxy.example:3128");
            let resaved = profile(&again, SecretMode::Save);
            assert_eq!(resaved.authentication, saved.authentication);
            assert_eq!(resaved.transport, saved.transport);
        }
    }

    #[test]
    fn a_secret_never_crosses_to_another_identity() {
        let saved = profile(&filled(Identity::Secret), SecretMode::Save);
        let mut draft = KustoDraft::load(&saved);
        draft.set_identity(Identity::Certificate);
        draft.set(Field::CertificatePath, "/keys/app.pem");
        let auth = draft.authentication(SecretMode::Save).unwrap();
        assert!(auth.secret_ref().unwrap().is_empty_in_memory());
        let mut typed = filled(Identity::Secret);
        typed.set_identity(Identity::Certificate);
        assert_eq!(typed.get(Field::Secret), "");
    }

    #[test]
    fn incomplete_sign_ins_say_what_is_missing() {
        let mut draft = KustoDraft::default();
        assert!(draft.authentication(SecretMode::Save).is_ok(), "az login");
        draft.set_identity(Identity::Managed);
        assert!(draft.authentication(SecretMode::Save).is_ok(), "system");
        for (field, issue) in [
            (Field::Tenant, Issue::Tenant),
            (Field::ClientId, Issue::ClientId),
            (Field::Secret, Issue::Secret),
        ] {
            let mut draft = filled(Identity::Secret);
            draft.set(field, "");
            assert_eq!(draft.authentication(SecretMode::Save), Err(issue));
        }
        let mut draft = filled(Identity::Certificate);
        draft.set(Field::CertificatePath, " ");
        assert_eq!(
            draft.authentication(SecretMode::Save),
            Err(Issue::Certificate)
        );
    }

    #[test]
    fn proxy_addresses_are_read_whole() {
        let read = |text: &str| ProxyAddress::parse(text).map(|proxy| proxy.unwrap());
        let proxy = read("http://DOM%5Cann:p%40ss@[fd00::1]:3128/")
            .ok()
            .unwrap();
        assert_eq!((proxy.host.as_str(), proxy.port), ("[fd00::1]", 3128));
        assert_eq!(proxy.user.as_deref(), Some("DOM\\ann"));
        assert_eq!(proxy.password.as_deref(), Some("p@ss"));
        assert!(read("proxy.example:8080").is_ok());
        assert!(matches!(ProxyAddress::parse("  "), Ok(None)));
        for (text, issue) in [
            ("socks5://proxy:1080", Issue::ProxyKind),
            ("https://proxy:443", Issue::ProxyKind),
            ("http://", Issue::ProxyAddress),
            ("proxy:notaport", Issue::ProxyAddress),
            ("http://proxy/path", Issue::ProxyAddress),
        ] {
            assert!(ProxyAddress::parse(text).err() == Some(issue), "{text}");
        }
    }

    #[test]
    fn a_proxy_without_a_user_keeps_no_password() {
        let mut draft = KustoDraft::default();
        draft.set(Field::Proxy, "proxy.example:8080");
        draft.set(Field::ProxyPassword, "left over");
        let hop = draft.proxy(SecretMode::Test).unwrap().unwrap();
        assert_eq!(hop.password, None);
        assert_eq!(draft.proxy_password_write(), None);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[gpui::test]
    fn a_certificate_goes_only_to_the_connection_it_was_chosen_for(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        let mut profile = ConnectionProfile::sql_login(
            "a",
            "https://a.kusto.windows.net",
            "",
            SecretRef::empty_in_memory(),
        );
        profile.database_type = DatabaseType::Kusto;
        let (form, cx) = cx.add_window_view(KustoForm::new);
        for (switches, expected) in [(false, "/keys/a.pem"), (true, "")] {
            form.update_in(cx, |form, window, cx| {
                form.load(&profile, cx);
                form.browse_certificate(window, cx);
                if switches {
                    form.load(&profile, cx);
                }
            });
            cx.run_until_parked();
            cx.simulate_path_prompt_response(|_| Some(vec!["/keys/a.pem".into()]));
            cx.run_until_parked();
            form.read_with(cx, |form, cx| {
                let input = &form.inputs[Field::CertificatePath as usize];
                assert_eq!(input.read(cx).value().as_ref(), expected);
            });
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[gpui::test]
    fn a_chosen_certificate_is_still_there_after_saving(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("connections.json");
        let mut saved = profile(&filled(Identity::Certificate), SecretMode::Save);
        let (form, cx) = cx.add_window_view(KustoForm::new);
        form.update_in(cx, |form, window, cx| {
            form.load(&saved, cx);
            form.browse_certificate(window, cx);
        });
        cx.run_until_parked();
        cx.simulate_path_prompt_response(|_| Some(vec!["/keys/new.pem".into()]));
        cx.run_until_parked();
        form.read_with(cx, |form, _| {
            form.apply(&mut saved, AuthMode::AzureIdentity, SecretMode::Save)
                .unwrap();
        });
        let id = saved.id.0;
        crate::connection::ConnectionStore::from_path(&file).add(saved);

        let again = crate::connection::ConnectionStore::from_path(&file)
            .get(id)
            .expect("the saved connection");
        form.update_in(cx, |form, _, cx| form.load(&again, cx));
        cx.run_until_parked();
        form.read_with(cx, |form, cx| {
            let input = &form.inputs[Field::CertificatePath as usize];
            assert_eq!(input.read(cx).value().as_ref(), "/keys/new.pem");
        });
    }
}
