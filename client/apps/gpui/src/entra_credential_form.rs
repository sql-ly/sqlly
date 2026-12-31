//! The "Other sign-in" form of the Entra accounts dialog: sign-ins that need
//! no browser, and a browser sign-in to a named tenant.

use gpui::{
    AnyElement, Context, Entity, EventEmitter, IntoElement, ParentElement, Render, Styled, Task,
    Window, div, prelude::*, px,
};
use gpui_component::button::Button;
use gpui_component::input::{Input, InputState};
use gpui_component::{Disableable as _, Selectable as _};
use sqlly_services::security::azure::{EntraAccountId, EntraAccountProfile};
use sqlly_services::security::entra_credential::{CredentialKind, is_valid_tenant};

use crate::entra_credential_flow::NewCredential;
use crate::localization::text;
use crate::theme::Theme;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Choice {
    /// The usual browser sign-in, in a tenant other than the home one.
    BrowserInTenant,
    Credential(CredentialKind),
}

impl Choice {
    fn all() -> impl Iterator<Item = Choice> {
        std::iter::once(Choice::BrowserInTenant)
            .chain(CredentialKind::ALL.into_iter().map(Choice::Credential))
    }

    fn label(self) -> String {
        text(match self {
            Choice::BrowserInTenant => "connections.entra_other.kind_browser_tenant",
            Choice::Credential(kind) => kind.label_key(),
        })
    }

    fn note(self) -> String {
        text(match self {
            Choice::BrowserInTenant => "connections.entra_other.note_browser_tenant",
            Choice::Credential(kind) => match kind {
                CredentialKind::ServicePrincipalSecret => "connections.entra_other.note_sp_secret",
                CredentialKind::ServicePrincipalCertificate => {
                    "connections.entra_other.note_sp_certificate"
                }
                CredentialKind::AzureCli => "connections.entra_other.note_azure_cli",
                CredentialKind::ManagedIdentity => "connections.entra_other.note_managed_identity",
                CredentialKind::DefaultChain => "connections.entra_other.note_default",
                CredentialKind::PastedToken => "connections.entra_other.note_pasted",
            },
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Field {
    Name,
    Tenant,
    ClientId,
    Secret,
    CertificatePath,
    Passphrase,
    Token,
}

impl Field {
    fn label(self) -> String {
        text(match self {
            Field::Name => "connections.entra_other.field_name",
            Field::Tenant => "connections.entra_other.field_tenant",
            Field::ClientId => "connections.entra_other.field_client_id",
            Field::Secret => "connections.entra_other.field_secret",
            Field::CertificatePath => "connections.entra_other.field_certificate",
            Field::Passphrase => "connections.entra_other.field_passphrase",
            Field::Token => "connections.entra_other.field_token",
        })
    }

    /// Whether `choice` shows the field, and if so whether it must be filled.
    fn required(self, choice: Choice) -> Option<bool> {
        use CredentialKind as K;
        match (self, choice) {
            (Field::Name, Choice::Credential(_)) => Some(false),
            (Field::Tenant, Choice::BrowserInTenant) => Some(true),
            (
                Field::Tenant | Field::ClientId,
                Choice::Credential(K::ServicePrincipalSecret | K::ServicePrincipalCertificate),
            ) => Some(true),
            (Field::Tenant, Choice::Credential(K::AzureCli | K::DefaultChain)) => Some(false),
            (Field::ClientId, Choice::Credential(K::ManagedIdentity)) => Some(false),
            (Field::Secret, Choice::Credential(K::ServicePrincipalSecret)) => Some(true),
            (Field::CertificatePath, Choice::Credential(K::ServicePrincipalCertificate)) => {
                Some(true)
            }
            (Field::Passphrase, Choice::Credential(K::ServicePrincipalCertificate)) => Some(false),
            (Field::Token, Choice::Credential(K::PastedToken)) => Some(true),
            _ => None,
        }
    }
}

const FIELDS: [Field; 7] = [
    Field::Tenant,
    Field::ClientId,
    Field::Secret,
    Field::CertificatePath,
    Field::Passphrase,
    Field::Token,
    Field::Name,
];

pub enum CredentialFormEvent {
    Submit(Box<NewCredential>),
    SignInToTenant(String),
}

impl EventEmitter<CredentialFormEvent> for CredentialForm {}

pub struct CredentialForm {
    choice: Choice,
    /// In the order of [`FIELDS`].
    inputs: Vec<Entity<InputState>>,
    replaces: Option<EntraAccountId>,
    problem: Option<String>,
    busy: bool,
    file_prompt: Option<Task<()>>,
}

impl CredentialForm {
    /// `account` is the listed account to sign in again, when there is one.
    /// Its secret is not read back; it has to be entered again.
    pub fn new(
        account: Option<&EntraAccountProfile>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let inputs: Vec<_> = FIELDS
            .into_iter()
            .map(|field| {
                let secret = matches!(field, Field::Secret | Field::Passphrase | Field::Token);
                cx.new(|cx| InputState::new(window, cx).masked(secret))
            })
            .collect();
        let mut this = Self {
            choice: Choice::BrowserInTenant,
            inputs,
            replaces: account.map(|a| a.id.clone()),
            problem: None,
            busy: false,
            file_prompt: None,
        };
        if let Some(account) = account
            && let Some((kind, subject)) = CredentialKind::of_home_account(&account.home_account_id)
        {
            this.choice = Choice::Credential(kind);
            let client_id = match kind {
                CredentialKind::ServicePrincipalSecret
                | CredentialKind::ServicePrincipalCertificate => subject,
                CredentialKind::ManagedIdentity if subject != "system" => subject,
                _ => "",
            };
            for (field, value) in [
                (Field::Tenant, account.tenant_id.as_str()),
                (Field::ClientId, client_id),
                (
                    Field::Name,
                    account.display_name.as_deref().unwrap_or_default(),
                ),
            ] {
                let value = value.to_string();
                this.input(field)
                    .clone()
                    .update(cx, |input, cx| input.set_value(value, window, cx));
            }
        }
        this
    }

    pub fn set_busy(&mut self, busy: bool, cx: &mut Context<Self>) {
        self.busy = busy;
        cx.notify();
    }

    fn input(&self, field: Field) -> &Entity<InputState> {
        let at = FIELDS.iter().position(|f| *f == field).unwrap_or_default();
        &self.inputs[at]
    }

    fn value(&self, field: Field, cx: &gpui::App) -> String {
        self.input(field).read(cx).value().trim().to_string()
    }

    pub fn submit(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let missing = FIELDS.into_iter().find(|field| {
            field.required(self.choice) == Some(true) && self.value(*field, cx).is_empty()
        });
        let tenant = self.value(Field::Tenant, cx);
        let shows_tenant = Field::Tenant.required(self.choice).is_some();
        self.problem = if let Some(field) = missing {
            Some(crate::localization::format(
                "connections.entra_other.field_missing",
                &[("field", field.label())],
            ))
        } else if shows_tenant && !tenant.is_empty() && !is_valid_tenant(&tenant) {
            Some(text("connections.entra_other.tenant_invalid"))
        } else {
            None
        };
        if self.problem.is_none() {
            // Only what the chosen kind shows is taken along.
            let shown = |field: Field| match field.required(self.choice) {
                Some(_) => self.value(field, cx),
                None => String::new(),
            };
            let event = match self.choice {
                Choice::BrowserInTenant => CredentialFormEvent::SignInToTenant(tenant),
                Choice::Credential(kind) => CredentialFormEvent::Submit(Box::new(NewCredential {
                    kind,
                    tenant: shown(Field::Tenant),
                    client_id: shown(Field::ClientId),
                    secret: shown(Field::Secret),
                    certificate_path: shown(Field::CertificatePath),
                    passphrase: shown(Field::Passphrase),
                    token: shown(Field::Token),
                    display_name: shown(Field::Name),
                    replaces: self.replaces.clone(),
                })),
            };
            cx.emit(event);
        }
        cx.notify();
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn browse(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = self.input(Field::CertificatePath).clone();
        let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(text("connections.entra_other.browse").into()),
        });
        self.file_prompt = Some(cx.spawn_in(window, async move |this, cx| {
            let path = match rx.await {
                Ok(Ok(Some(paths))) => paths.into_iter().next(),
                _ => None,
            };
            let _ = this.update_in(cx, |this, window, cx| {
                this.file_prompt = None;
                if let Some(path) = path {
                    // Lets the App Store edition read the file again later.
                    crate::sandbox_access::remember(&path);
                    let value = path.to_string_lossy().into_owned();
                    input.update(cx, |state, cx| state.set_value(value, window, cx));
                }
            });
        }));
    }

    #[cfg(target_arch = "wasm32")]
    fn browse(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {}

    fn render_field(&self, field: Field, required: bool, cx: &mut Context<Self>) -> AnyElement {
        let label = if required {
            field.label()
        } else {
            crate::localization::format(
                "connections.entra_other.field_optional",
                &[("field", field.label())],
            )
        };
        let row = div().flex().flex_row().gap(px(Theme::scaled(6.0))).child(
            div()
                .flex_1()
                .min_w_0()
                .child(Input::new(self.input(field)).disabled(self.busy)),
        );
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(2.0)))
            .child(div().text_color(Theme::text_dim()).child(label))
            .child(row.when(field == Field::CertificatePath, |row| {
                row.child(
                    Button::new("entra-other-browse")
                        .label(text("connections.entra_other.browse"))
                        .disabled(self.busy)
                        .on_click(cx.listener(|this, _, window, cx| this.browse(window, cx))),
                )
            }))
            .into_any_element()
    }
}

impl Render for CredentialForm {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let choice = self.choice;
        let kinds = Choice::all().enumerate().map(|(index, option)| {
            Button::new(("entra-other-kind", index))
                .label(option.label())
                .selected(option == choice)
                // Signing in again keeps the kind of the account.
                .disabled(self.busy || (self.replaces.is_some() && option != choice))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.choice = option;
                    this.problem = None;
                    cx.notify();
                }))
        });
        let kinds: Vec<_> = kinds.collect();
        let fields: Vec<_> = FIELDS
            .into_iter()
            .filter_map(|field| Some((field, field.required(choice)?)))
            .map(|(field, required)| self.render_field(field, required, cx))
            .collect();
        div()
            .id("entra-other-form")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .gap(px(Theme::scaled(8.0)))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(Theme::scaled(6.0)))
                    .children(kinds),
            )
            .child(div().text_color(Theme::text_dim()).child(choice.note()))
            .children(fields)
            .children(
                self.problem
                    .clone()
                    .map(|problem| div().text_color(Theme::error()).child(problem)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_kind_asks_only_for_what_it_uses() {
        let shown = |choice| -> Vec<Field> {
            FIELDS
                .into_iter()
                .filter(|f| f.required(choice).is_some())
                .collect()
        };
        assert_eq!(shown(Choice::BrowserInTenant), [Field::Tenant]);
        assert_eq!(
            shown(Choice::Credential(CredentialKind::PastedToken)),
            [Field::Token, Field::Name]
        );
        assert_eq!(
            shown(Choice::Credential(CredentialKind::ServicePrincipalSecret)),
            [Field::Tenant, Field::ClientId, Field::Secret, Field::Name]
        );
        // A secret field is only ever shown for the kind that stores it.
        for choice in Choice::all() {
            assert_eq!(
                shown(choice).contains(&Field::Secret),
                choice == Choice::Credential(CredentialKind::ServicePrincipalSecret)
            );
        }
    }
}
