//! Adding a source: an address, a sign-in, and a look around.

use gpui::prelude::*;
use gpui::{AnyElement, Context, Entity, Window, div, px};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputState};
use gpui_component::{Disableable as _, Selectable as _, Sizable as _};
use sqlly_services::lakehouse::browse::{Entry, Listing};
use sqlly_services::lakehouse::location::{Format, Location, Store};
use sqlly_services::lakehouse::session::{new_source, other_sign_in};
use sqlly_services::lakehouse::sign_in::{SignIn, is_endpoint};

use super::view::{dim, labelled, row};
use super::{Lakehouse, Notice, input};
use crate::background_tasks::human_bytes;
use crate::localization::{self, text};
use crate::theme::Theme;

/// Entries drawn; the rest is reached by typing a longer address.
const DRAWN: usize = 300;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Method {
    Public,
    AwsProfile,
    AccessKey,
    GoogleDefault,
    GoogleHmac,
    AzureAccount,
    AzureSas,
}

impl Method {
    fn of(store: Store) -> &'static [Self] {
        match store {
            Store::Local => &[],
            Store::S3 => &[Self::AwsProfile, Self::AccessKey, Self::Public],
            Store::Gcs => &[Self::GoogleDefault, Self::GoogleHmac, Self::Public],
            Store::Azure => &[Self::AzureAccount, Self::AzureSas, Self::Public],
        }
    }

    fn label(self) -> String {
        match self {
            Self::Public => text("workbench.lakehouse.method_public"),
            Self::AwsProfile => text("workbench.lakehouse.method_aws_profile"),
            Self::AccessKey => text("workbench.lakehouse.method_access_key"),
            Self::GoogleDefault => text("workbench.lakehouse.method_google"),
            Self::GoogleHmac => text("workbench.lakehouse.method_hmac"),
            Self::AzureAccount => text("workbench.lakehouse.method_microsoft"),
            Self::AzureSas => text("workbench.lakehouse.method_sas"),
        }
    }
}

pub(super) struct Form {
    /// The id the source will have; its key is stored under it.
    id: String,
    address: Entity<InputState>,
    /// The method picked; the store's first one until then.
    method: Option<Method>,
    aws_profile: Entity<InputState>,
    region: Entity<InputState>,
    key_id: Entity<InputState>,
    secret: Entity<InputState>,
    endpoint: Entity<InputState>,
    tls: bool,
    account: usize,
    /// A key was put in the credential store under `id`.
    stored: bool,
    listing: Option<(Location, Listing)>,
}

/// Why a pull may not use `profile`: a required tenant filter is checked by the
/// editor of a query tab, and nothing checks it here.
pub(super) fn tenant_refusal(profile: &sqlly_core::ConnectionProfile) -> Option<String> {
    crate::tenant_scoping::policy_for(profile)
        .fail_closed
        .then(|| {
            localization::format(
                "workbench.lakehouse.pull_tenant",
                &[("connection", profile.name.as_str())],
            )
        })
}

impl Lakehouse {
    pub(super) fn open_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let secret = input("workbench.lakehouse.secret_hint", "", window, cx);
        secret.update(cx, |state, cx| state.set_masked(true, window, cx));
        self.form = Some(Form {
            id: uuid::Uuid::new_v4().to_string(),
            address: input("workbench.lakehouse.address_hint", "", window, cx),
            method: None,
            aws_profile: input("workbench.lakehouse.aws_profile_hint", "", window, cx),
            region: input("workbench.lakehouse.region_hint", "us-east-1", window, cx),
            key_id: input("workbench.lakehouse.key_id_hint", "", window, cx),
            secret,
            endpoint: input("workbench.lakehouse.endpoint_hint", "", window, cx),
            tls: true,
            account: 0,
            stored: false,
            listing: None,
        });
        self.notice = None;
        cx.notify();
    }

    fn close_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = self.form.take() else {
            return;
        };
        self.consent = None;
        cx.notify();
        if !form.stored {
            return;
        }
        let id = form.id;
        let Some(session) = self.session.clone() else {
            return;
        };
        self.job(
            text("workbench.lakehouse.removing"),
            Vec::new(),
            window,
            cx,
            move |_, _| async move { session.forget_secret(&id).await },
            |this, result, _, _| {
                if let Err(error) = result {
                    this.notice = Some(Notice::Failed(localization::message(error.message())));
                }
            },
        );
    }

    fn method(&self, store: Store) -> Option<Method> {
        let methods = Method::of(store);
        self.form
            .as_ref()
            .and_then(|form| form.method)
            .filter(|method| methods.contains(method))
            .or_else(|| methods.first().copied())
    }

    fn sign_in(&self, store: Store, cx: &gpui::App) -> Result<SignIn, String> {
        let (Some(form), Some(method)) = (&self.form, self.method(store)) else {
            return Ok(SignIn::None);
        };
        let value = |state: &Entity<InputState>| state.read(cx).value().trim().to_string();
        let needed = |state: &Entity<InputState>| {
            Some(value(state))
                .filter(|v| !v.is_empty())
                .ok_or_else(|| text("workbench.lakehouse.sign_in_incomplete"))
        };
        let region = || {
            needed(&form.region).and_then(|region| {
                if region
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-')
                {
                    Ok(region)
                } else {
                    Err(text("workbench.lakehouse.sign_in_incomplete"))
                }
            })
        };
        Ok(match method {
            Method::Public if store == Store::S3 => SignIn::S3Public { region: region()? },
            Method::Public => SignIn::None,
            Method::AwsProfile => SignIn::AwsProfile {
                profile: Some(value(&form.aws_profile)).filter(|p| !p.is_empty()),
                region: region()?,
            },
            Method::AccessKey => {
                let endpoint = value(&form.endpoint);
                if !is_endpoint(&endpoint) {
                    return Err(text("workbench.lakehouse.endpoint_bad"));
                }
                SignIn::AccessKey {
                    key_id: needed(&form.key_id)?,
                    region: region()?,
                    endpoint,
                    tls: form.tls,
                }
            }
            Method::GoogleDefault => SignIn::GoogleDefault,
            Method::GoogleHmac => SignIn::GoogleHmac {
                key_id: needed(&form.key_id)?,
            },
            Method::AzureAccount => SignIn::AzureAccount {
                account_id: self
                    .accounts
                    .get(form.account)
                    .map(|account| account.account_id.clone())
                    .ok_or_else(|| text("workbench.lakehouse.no_microsoft_account"))?,
            },
            Method::AzureSas => SignIn::AzureSas,
        })
    }

    fn typed_location(&self, cx: &gpui::App) -> Option<Location> {
        let form = self.form.as_ref()?;
        Location::parse(&form.address.read(cx).value()).ok()
    }

    pub(super) fn fail(&mut self, why: String, cx: &mut Context<Self>) {
        self.notice = Some(Notice::Failed(why));
        cx.notify();
    }

    /// Open the typed address: list a folder, or attach a file.
    fn go(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = &self.form else {
            return;
        };
        let typed = form.address.read(cx).value();
        match Location::parse(&typed) {
            Ok(location) => self.browse(location, window, cx),
            Err(why) => self.fail(localization::message(why), cx),
        }
    }

    fn browse(&mut self, location: Location, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(session), Some(form)) = (self.session.clone(), &self.form) else {
            return;
        };
        let sign_in = match self.sign_in(location.store(), cx) {
            Ok(sign_in) => sign_in,
            Err(why) => return self.fail(why, cx),
        };
        let typed = form.secret.read(cx).value().to_string();
        let secret = sign_in.stores_secret().then_some(typed);
        if secret.as_deref() == Some("") && !form.stored {
            return self.fail(text("workbench.lakehouse.sign_in_incomplete"), cx);
        }
        let secret = secret.filter(|secret| !secret.is_empty());
        let stores = secret.is_some();
        // A key typed for another method is not left behind.
        let forgets = form.stored && !sign_in.stores_secret();
        let file = Format::of_file(&location.leaf());
        let id = form.id.clone();
        let accounts = match &sign_in {
            SignIn::AzureAccount { account_id } => vec![account_id.clone()],
            _ => Vec::new(),
        };
        let account = accounts.first().cloned();
        let place = location.clone();
        self.job(
            text("workbench.lakehouse.listing"),
            accounts,
            window,
            cx,
            move |mut tokens, cancel| async move {
                if let Some(secret) = secret {
                    session.store_secret(&id, secret).await?;
                }
                if forgets {
                    session.forget_secret(&id).await?;
                }
                if file.is_some() {
                    return Ok(None);
                }
                let token = account.and_then(|account| tokens.remove(&account));
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => {
                        Err(sqlly_services::lakehouse::LakeError::Cancelled)
                    }
                    listing = session.browse(&location, &id, &sign_in, token) => listing.map(Some),
                }
            },
            move |this, result, window, cx| {
                // After a failure too: the key may have been stored.
                if let Some(form) = &mut this.form {
                    form.stored |= stores;
                }
                match (result, file) {
                    (Ok(None), Some(format)) => this.attach_at(place, format, window, cx),
                    (Ok(listing), _) => {
                        let Some(form) = &mut this.form else {
                            return;
                        };
                        let uri = place.uri();
                        form.address
                            .update(cx, |state, cx| state.set_value(uri, window, cx));
                        form.listing = listing.map(|listing| (place, listing));
                    }
                    (Err(error), _) => {
                        this.notice = Some(Notice::Failed(localization::message(error.message())));
                    }
                }
            },
        );
    }

    fn attach_at(
        &mut self,
        location: Location,
        format: Format,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let sign_in = match self.sign_in(location.store(), cx) {
            Ok(sign_in) => sign_in,
            Err(why) => return self.fail(why, cx),
        };
        if let Some(other) = other_sign_in(&self.state, &location, &sign_in) {
            let why = localization::format(
                "workbench.lakehouse.bucket_sign_in",
                &[("name", other.name.as_str())],
            );
            return self.fail(why, cx);
        }
        let Some(form) = &self.form else {
            return;
        };
        let mut source = new_source(&self.state, location, format, sign_in);
        source.id.clone_from(&form.id);
        self.attach(source, window, cx);
    }

    /// Choose a local file or folder.
    fn pick_local(&mut self, folder: bool, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: !folder,
            directories: folder,
            multiple: false,
            prompt: None,
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            crate::sandbox_access::remember(&path);
            let _ = this.update_in(cx, |this, window, cx| {
                this.browse(Location::Local { path }, window, cx);
            });
        })
        .detach();
    }

    // ── Drawing ──

    pub(super) fn form_view(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let form = self.form.as_ref()?;
        let busy = self.busy.is_some();
        let store = self.typed_location(cx).map(|location| location.store());
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(8.0)))
            .p(px(Theme::scaled(10.0)))
            .rounded(px(Theme::scaled(6.0)))
            .border_1()
            .border_color(Theme::border())
            .child(labelled(
                text("workbench.lakehouse.address_label"),
                Input::new(&form.address),
            ))
            .child(
                row()
                    .child(
                        Button::new("lake-pick-file")
                            .small()
                            .outline()
                            .disabled(busy)
                            .label(text("workbench.lakehouse.choose_file_button"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.pick_local(false, window, cx);
                            })),
                    )
                    .child(
                        Button::new("lake-pick-folder")
                            .small()
                            .outline()
                            .disabled(busy)
                            .label(text("workbench.lakehouse.choose_folder_button"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.pick_local(true, window, cx);
                            })),
                    ),
            );
        if let Some(store) = store {
            body = body.children(self.sign_in_view(form, store, cx));
        }
        body = body.child(
            row()
                .child(
                    Button::new("lake-go")
                        .small()
                        .primary()
                        .disabled(busy || self.session.is_none() || store.is_none())
                        .label(text("workbench.lakehouse.browse_button"))
                        .on_click(cx.listener(|this, _, window, cx| this.go(window, cx))),
                )
                .child(
                    Button::new("lake-form-close")
                        .small()
                        .outline()
                        .disabled(busy)
                        .label(text("workbench.lakehouse.cancel_button"))
                        .on_click(cx.listener(|this, _, window, cx| this.close_form(window, cx))),
                ),
        );
        if let Some((folder, listing)) = &form.listing {
            body = body.child(self.listing_view(folder, listing, busy, cx));
        }
        Some(body.into_any_element())
    }

    fn sign_in_view(&self, form: &Form, store: Store, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(method) = self.method(store) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut methods = row();
        for (at, option) in Method::of(store).iter().copied().enumerate() {
            methods = methods.child(
                Button::new(("lake-method", at))
                    .small()
                    .outline()
                    .selected(option == method)
                    .label(option.label())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(form) = &mut this.form {
                            form.method = Some(option);
                            // It was read with the other sign-in.
                            form.listing = None;
                        }
                        cx.notify();
                    })),
            );
        }
        out.push(labelled(text("workbench.lakehouse.sign_in_label"), methods).into_any_element());
        let mut field = |label: String, state: &Entity<InputState>| {
            out.push(labelled(label, Input::new(state)).into_any_element());
        };
        if method == Method::AwsProfile {
            field(
                text("workbench.lakehouse.aws_profile_label"),
                &form.aws_profile,
            );
        }
        if matches!(method, Method::AccessKey | Method::GoogleHmac) {
            field(text("workbench.lakehouse.key_id_label"), &form.key_id);
        }
        if matches!(
            method,
            Method::AccessKey | Method::GoogleHmac | Method::AzureSas
        ) {
            field(text("workbench.lakehouse.secret_label"), &form.secret);
        }
        if store == Store::S3 {
            field(text("workbench.lakehouse.region_label"), &form.region);
        }
        if method == Method::AccessKey {
            field(text("workbench.lakehouse.endpoint_label"), &form.endpoint);
            out.push(
                Checkbox::new("lake-tls")
                    .checked(form.tls)
                    .label(text("workbench.lakehouse.tls_label"))
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        if let Some(form) = &mut this.form {
                            form.tls = *checked;
                        }
                        cx.notify();
                    }))
                    .into_any_element(),
            );
        }
        if method == Method::AzureAccount {
            if self.accounts.is_empty() {
                out.push(dim(text("workbench.lakehouse.no_microsoft_account")).into_any_element());
            }
            let mut accounts = row();
            for (at, account) in self.accounts.iter().enumerate() {
                let name = account
                    .username
                    .clone()
                    .unwrap_or_else(|| account.account_id.clone());
                accounts = accounts.child(
                    Button::new(("lake-account", at))
                        .small()
                        .outline()
                        .selected(at == form.account)
                        .label(name)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(form) = &mut this.form {
                                form.account = at;
                            }
                            cx.notify();
                        })),
                );
            }
            out.push(accounts.into_any_element());
        }
        out
    }

    fn listing_view(
        &self,
        folder: &Location,
        listing: &Listing,
        busy: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut attach = row().child(dim(match listing.table {
            Some(format) => localization::format(
                "workbench.lakehouse.folder_is_table",
                &[("format", format.name())],
            ),
            None => text("workbench.lakehouse.attach_folder_label"),
        }));
        for (at, format) in Format::ALL
            .into_iter()
            .filter(|format| listing.table.is_none_or(|table| table == *format))
            .enumerate()
        {
            let place = folder.clone();
            attach = attach.child(
                Button::new(("lake-attach", at))
                    .small()
                    .outline()
                    .disabled(busy)
                    .label(format.name())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.attach_at(place.clone(), format, window, cx);
                    })),
            );
        }
        let mut list = div()
            .id("lake-listing")
            .flex()
            .flex_col()
            .max_h(px(Theme::scaled(260.0)))
            .overflow_y_scroll();
        if let Some(up) = folder.parent() {
            list = list.child(
                row().child(
                    Button::new("lake-up")
                        .small()
                        .ghost()
                        .disabled(busy)
                        .label(text("workbench.lakehouse.up_button"))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.browse(up.clone(), window, cx);
                        })),
                ),
            );
        }
        for (at, entry) in listing.entries.iter().take(DRAWN).enumerate() {
            list = list.child(self.entry_view(folder, at, entry, busy, cx));
        }
        if listing.entries.is_empty() {
            list = list.child(dim(text("workbench.lakehouse.folder_empty")));
        }
        let cut = listing.truncated || listing.entries.len() > DRAWN;
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(6.0)))
            .child(attach)
            .child(list)
            .when(cut, |view| {
                view.child(dim(localization::format(
                    "workbench.lakehouse.listing_cut",
                    &[("shown", listing.entries.len().min(DRAWN))],
                )))
            })
            .into_any_element()
    }

    fn entry_view(
        &self,
        folder: &Location,
        at: usize,
        entry: &Entry,
        busy: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let place = folder.at(&entry.path);
        let readable = entry.is_folder || Format::of_file(&entry.name).is_some();
        let name = if entry.is_folder {
            format!("{}/", entry.name)
        } else {
            entry.name.clone()
        };
        let size = match (entry.is_folder, entry.bytes) {
            (true, _) => String::new(),
            (false, Some(bytes)) => human_bytes(bytes),
            (false, None) => text("workbench.lakehouse.size_unknown"),
        };
        row()
            .child(
                Button::new(("lake-entry", at))
                    .small()
                    .ghost()
                    .disabled(busy || !readable)
                    .label(name)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.browse(place.clone(), window, cx);
                    })),
            )
            .child(dim(size))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tenant_scoping::{TenantScopeConfig, TenantScopeMode, set_config};

    #[test]
    fn a_required_tenant_filter_refuses_the_pull() {
        let server = "lakehouse-tenant-test.example";
        let mut profile = sqlly_core::ConnectionProfile::sql_login(
            "Shop",
            server,
            "me",
            sqlly_core::SecretRef {
                provider: sqlly_core::SecretProvider::InMemory,
                key: String::new(),
            },
        );
        profile.database = Some("shop".into());
        assert_eq!(tenant_refusal(&profile), None);
        let config = TenantScopeConfig {
            mode: TenantScopeMode::Required,
            ..TenantScopeConfig::default()
        };
        set_config(server, "shop", config);
        assert!(tenant_refusal(&profile).is_some());
        set_config(server, "shop", TenantScopeConfig::default());
    }
}
