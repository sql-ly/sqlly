//! Secret managers: which connections read their password from one, whether
//! each reference works, the sign-in it needs, and the temporary logins that
//! are open now. A secret is never shown; a test only says it was found.

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use gpui::prelude::*;
use gpui::{AnyElement, AnyView, App, Context, Entity, Render, Subscription, Window, div, px};
use gpui_component::Disableable as _;
use gpui_component::button::Button;
use gpui_component::input::{Input, InputEvent, InputState};
use sqlly_core::external_secret::ExternalSecret;
use sqlly_core::{ConnectionProfile, DisplayMessage, StudioResult};
use sqlly_services::tool_read::ReadError;
use sqlly_services::vault::{self, LeaseInfo, LoginState, TestReport};

use super::WorkbenchContext;
use super::kit::{self, CancelOnDrop, Load};
use crate::connection::ConnectionStore;
use crate::localization;
use crate::theme::Theme;

pub fn build(ctx: WorkbenchContext, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| VaultView::new(ctx, window, cx)).into()
}

/// A connection that uses a secret manager.
#[derive(Clone)]
struct Use {
    profile: ConnectionProfile,
    /// `Err` when the saved reference cannot be read.
    secret: Result<ExternalSecret, DisplayMessage>,
    allowed: bool,
}

/// One server or account, with one sign-in, and what reads from it.
struct Place {
    provider: &'static str,
    place: String,
    /// Any reference of the group: they all sign in the same way.
    sample: ExternalSecret,
    uses: Vec<Use>,
}

type Outcome<T> = Result<T, DisplayMessage>;

/// Groups readable references by where they lead; the rest come back apart.
fn grouped(uses: Vec<Use>) -> (Vec<Place>, Vec<Use>) {
    let mut places: BTreeMap<(&'static str, String, String), Place> = BTreeMap::new();
    let mut damaged = Vec::new();
    for one in uses {
        let Ok(secret) = &one.secret else {
            damaged.push(one);
            continue;
        };
        let key = (
            secret.provider_name(),
            secret.place(),
            secret.login_secret_id().unwrap_or_default(),
        );
        let sample = secret.clone();
        places
            .entry(key)
            .or_insert_with_key(|(provider, place, _)| Place {
                provider,
                place: place.clone(),
                sample,
                uses: Vec::new(),
            })
            .uses
            .push(one);
    }
    (places.into_values().collect(), damaged)
}

fn uses_of(profiles: Vec<ConnectionProfile>) -> Vec<Use> {
    profiles
        .into_iter()
        .filter_map(|mut profile| {
            let mut secret = ExternalSecret::of_profile(&profile)?;
            // The approval is for the way it will connect.
            if let Err(problem) = ConnectionStore::resolve_tunnel_profile(&mut profile) {
                secret = Err(DisplayMessage::raw(problem));
            }
            Some(Use {
                allowed: !vault::needs_approval(&profile),
                secret,
                profile,
            })
        })
        .collect()
}

/// Runs work that may wait for the credential store or the disk.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> StudioResult<T> + Send + 'static,
) -> Result<Outcome<T>, ReadError> {
    tokio::task::spawn_blocking(work)
        .await
        .map(|outcome| outcome.map_err(|error| error.message()))
        .map_err(|error| ReadError::Failed(error.to_string()))
}

struct Test {
    result: Load<Outcome<TestReport>>,
    _task: CancelOnDrop,
}

struct VaultView {
    ctx: WorkbenchContext,
    places: Vec<Place>,
    damaged: Vec<Use>,
    leases: Vec<LeaseInfo>,
    /// Sign-in state by [`ExternalSecret::login_secret_id`].
    logins: Load<HashMap<String, Outcome<LoginState>>>,
    /// Test results by reference key.
    tests: HashMap<String, Test>,
    reference: Entity<InputState>,
    /// The key of the reference typed for the last test, or why it is not one.
    typed: Option<Outcome<String>>,
    /// The sign-in being typed, by its id.
    editing: Option<String>,
    login_value: Entity<InputState>,
    /// The last change that failed.
    problem: Option<DisplayMessage>,
    login_task: Option<CancelOnDrop>,
    change_task: Option<CancelOnDrop>,
    _subscriptions: Vec<Subscription>,
}

impl VaultView {
    fn new(ctx: WorkbenchContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let reference = cx.new(|cx| {
            InputState::new(window, cx).placeholder("op://Production/Orders DB/password")
        });
        let login_value = cx.new(|cx| InputState::new(window, cx).masked(true));
        let subscriptions = vec![
            cx.subscribe_in(
                &reference,
                window,
                |this: &mut Self, _, event: &InputEvent, _, cx| {
                    if let InputEvent::PressEnter { .. } = event {
                        this.test_typed(cx);
                    }
                },
            ),
            cx.subscribe_in(
                &login_value,
                window,
                |this: &mut Self, _, event: &InputEvent, window, cx| {
                    if let InputEvent::PressEnter { .. } = event {
                        this.save_login(window, cx);
                    }
                },
            ),
        ];
        let mut view = Self {
            ctx,
            places: Vec::new(),
            damaged: Vec::new(),
            leases: Vec::new(),
            logins: Load::Idle,
            tests: HashMap::new(),
            reference,
            typed: None,
            editing: None,
            login_value,
            problem: None,
            login_task: None,
            change_task: None,
            _subscriptions: subscriptions,
        };
        view.refresh(cx);
        view
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        (self.places, self.damaged) = grouped(uses_of(self.ctx.connections()));
        self.leases = vault::leases();
        let wanted: Vec<(String, ExternalSecret)> = self
            .places
            .iter()
            .filter_map(|place| Some((place.sample.login_secret_id()?, place.sample.clone())))
            .collect();
        self.logins = Load::Loading;
        self.login_task = Some(kit::run_task(
            cx,
            move |_| async move {
                blocking(move || {
                    Ok(wanted
                        .into_iter()
                        .map(|(id, secret)| {
                            (id, vault::login_state(&secret).map_err(|e| e.message()))
                        })
                        .collect::<HashMap<_, _>>())
                })
                .await
            },
            |this: &mut Self, result, _| {
                this.logins = match result {
                    Ok(Ok(states)) => Load::Ready(states),
                    Ok(Err(message)) => {
                        Load::Error(ReadError::Failed(localization::message(message)))
                    }
                    Err(error) => Load::Error(error),
                };
            },
        ));
        cx.notify();
    }

    fn test(&mut self, secret: ExternalSecret, cx: &mut Context<Self>) {
        let key = secret.key();
        let answered = key.clone();
        let task = kit::run_task(
            cx,
            move |_| async move { Ok(vault::test(&secret).await.map_err(|error| error.message())) },
            move |this: &mut Self, result, _| {
                if let Some(test) = this.tests.get_mut(&answered) {
                    test.result = match result {
                        Ok(outcome) => Load::Ready(outcome),
                        Err(error) => Load::Error(error),
                    };
                }
                this.leases = vault::leases();
            },
        );
        self.tests.insert(
            key,
            Test {
                result: Load::Loading,
                _task: task,
            },
        );
        cx.notify();
    }

    fn test_typed(&mut self, cx: &mut Context<Self>) {
        let text = self.reference.read(cx).value().to_string();
        if text.trim().is_empty() {
            return;
        }
        match ExternalSecret::parse(&text) {
            Ok(secret) => {
                self.typed = Some(Ok(secret.key()));
                self.test(secret, cx);
            }
            Err(problem) => {
                self.typed = Some(Err(problem));
                cx.notify();
            }
        }
    }

    /// Run a change off the UI thread, then show the new state or the reason
    /// it failed.
    fn change(
        &mut self,
        work: impl FnOnce() -> StudioResult<()> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        self.problem = None;
        self.change_task = Some(kit::run_task(
            cx,
            move |_| blocking(work),
            |this: &mut Self, result, cx| {
                this.problem = match result {
                    Ok(Ok(())) => None,
                    Ok(Err(message)) => Some(message),
                    Err(error) => Some(DisplayMessage::raw(error.to_string())),
                };
                this.refresh(cx);
            },
        ));
        cx.notify();
    }

    fn edit_login(&mut self, id: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        self.editing = id;
        self.login_value.update(cx, |state, cx| {
            state.set_value("", window, cx);
        });
        if self.editing.is_some() {
            self.login_value
                .update(cx, |state, cx| state.focus(window, cx));
        }
        cx.notify();
    }

    fn save_login(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let value = self.login_value.read(cx).value().to_string();
        if value.trim().is_empty() {
            return;
        }
        let sample = self
            .places
            .iter()
            .map(|place| &place.sample)
            .find(|sample| self.editing.is_some() && sample.login_secret_id() == self.editing)
            .cloned();
        if let Some(secret) = sample {
            self.change(move || vault::save_login(&secret, &value), cx);
        }
        self.edit_login(None, window, cx);
    }

    fn dim(text: String) -> gpui::Div {
        div()
            .text_size(px(Theme::font_size_ratio(0.9)))
            .text_color(Theme::text_dim())
            .whitespace_normal()
            .child(text)
    }

    fn failed(message: &DisplayMessage) -> gpui::Div {
        div()
            .text_color(Theme::error())
            .whitespace_normal()
            .child(localization::message(message))
    }

    fn heading(text: String) -> gpui::Div {
        div().font_weight(gpui::FontWeight::SEMIBOLD).child(text)
    }

    fn result_of(&self, key: &str) -> Option<AnyElement> {
        Some(match &self.tests.get(key)?.result {
            Load::Idle => return None,
            Load::Loading => kit::loading(),
            Load::Error(error) => kit::error_block(error),
            Load::Ready(Err(message)) => Self::failed(message).into_any_element(),
            Load::Ready(Ok(report)) => {
                let mut lines = vec![localization::text("workbench.vault.test_found")];
                lines.extend(report.username.as_ref().map(|name| {
                    localization::format(
                        "workbench.vault.test_username",
                        &[("name", name.as_str())],
                    )
                }));
                lines.extend(report.lease.map(time_left));
                div().flex().flex_col().children(lines).into_any_element()
            }
        })
    }

    fn use_row(&self, id: String, one: &Use, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let server = format!("{}:{}", one.profile.server, one.profile.port);
        let text = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(s(2.0)))
            .child(one.profile.name.clone());
        let row = div().flex().flex_row().items_start().gap(px(s(8.0)));
        let secret = match &one.secret {
            Ok(secret) => secret.clone(),
            Err(problem) => {
                return row
                    .child(text.child(Self::failed(problem)))
                    .into_any_element();
            }
        };
        let text = text
            .child(Self::dim(localization::format(
                "workbench.vault.used_for",
                &[
                    ("item", secret.item().as_str()),
                    ("server", server.as_str()),
                ],
            )))
            .children(self.result_of(&secret.key()));
        if !one.allowed {
            let profile = one.profile.clone();
            let hosts = vault::goes_through(&profile);
            let text = text.when(!hosts.is_empty(), |text| {
                text.child(Self::dim(localization::format(
                    "workbench.vault.goes_through",
                    &[("hosts", hosts.join(", ").as_str())],
                )))
            });
            return row
                .child(text.child(Self::dim(localization::text("workbench.vault.not_allowed"))))
                .child(
                    Button::new(gpui::SharedString::from(format!("vault-allow-{id}")))
                        .label(localization::text("workbench.vault.allow"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let profile = profile.clone();
                            this.change(move || vault::approve(&profile), cx);
                        })),
                )
                .into_any_element();
        }
        let testing = self
            .tests
            .get(&secret.key())
            .is_some_and(|test| test.result.is_loading());
        row.child(text)
            .child(
                Button::new(gpui::SharedString::from(format!("vault-test-{id}")))
                    .label(test_label())
                    .disabled(testing)
                    .on_click(cx.listener(move |this, _, _, cx| this.test(secret.clone(), cx))),
            )
            .into_any_element()
    }

    /// The sign-in SQLLY keeps for a place, with its controls. `None` when
    /// the provider's own sign-in is used.
    fn login_row(&self, index: usize, place: &Place, cx: &mut Context<Self>) -> Option<AnyElement> {
        let id = place.sample.login_secret_id()?;
        let s = Theme::scaled;
        let states = match &self.logins {
            Load::Ready(states) => states,
            Load::Error(error) => return Some(kit::error_block(error)),
            Load::Idle | Load::Loading => return Some(kit::loading()),
        };
        let (state, saved) = match states.get(&id)? {
            Err(message) => (localization::message(message), false),
            Ok(LoginState::NotNeeded) => return None,
            Ok(LoginState::Environment(name)) => (
                localization::format("workbench.vault.login_environment", &[("variable", *name)]),
                false,
            ),
            Ok(LoginState::Saved) => (localization::text("workbench.vault.login_saved"), true),
            Ok(LoginState::Missing) => (localization::text("workbench.vault.login_missing"), false),
        };
        let row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(s(8.0)));
        if self.editing.as_ref() == Some(&id) {
            return Some(
                row.child(
                    div()
                        .w(px(s(320.0)))
                        .child(Input::new(&self.login_value).mask_toggle()),
                )
                .child(
                    Button::new(("vault-login-save", index))
                        .label(localization::text("workbench.vault.login_save"))
                        .on_click(cx.listener(|this, _, window, cx| this.save_login(window, cx))),
                )
                .child(
                    Button::new(("vault-login-cancel", index))
                        .label(localization::text("workbench.vault.login_cancel"))
                        .on_click(
                            cx.listener(|this, _, window, cx| this.edit_login(None, window, cx)),
                        ),
                )
                .into_any_element(),
            );
        }
        let sample = place.sample.clone();
        Some(
            row.child(Self::dim(state))
                .child(
                    Button::new(("vault-login-set", index))
                        .label(localization::text("workbench.vault.login_set"))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.edit_login(Some(id.clone()), window, cx)
                        })),
                )
                .when(saved, |row| {
                    row.child(
                        Button::new(("vault-login-remove", index))
                            .label(localization::text("workbench.vault.login_remove"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let sample = sample.clone();
                                this.change(move || vault::remove_login(&sample), cx);
                            })),
                    )
                })
                .into_any_element(),
        )
    }

    fn panel() -> gpui::Div {
        let s = Theme::scaled;
        div()
            .p(px(s(10.0)))
            .rounded(px(s(6.0)))
            .border_1()
            .border_color(Theme::border())
            .flex()
            .flex_col()
            .gap(px(s(8.0)))
    }

    fn place_panel(&self, index: usize, place: &Place, cx: &mut Context<Self>) -> AnyElement {
        Self::panel()
            .child(Self::heading(place.provider.to_string()))
            .when(!place.place.is_empty(), |panel| {
                panel.child(Self::dim(place.place.clone()))
            })
            .children(self.login_row(index, place, cx))
            .children(
                place
                    .uses
                    .iter()
                    .enumerate()
                    .map(|(row, one)| self.use_row(format!("{index}-{row}"), one, cx))
                    .collect::<Vec<_>>(),
            )
            .into_any_element()
    }

    fn typed_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        Self::panel()
            .child(Self::heading(localization::text(
                "workbench.vault.reference_title",
            )))
            .child(Self::dim(localization::text(
                "workbench.vault.reference_note",
            )))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(s(8.0)))
                    .child(div().flex_1().min_w_0().child(
                        Input::new(&self.reference).font_family(Theme::editor_font_family()),
                    ))
                    .child(
                        Button::new("vault-test-reference")
                            .label(test_label())
                            .on_click(cx.listener(|this, _, _, cx| this.test_typed(cx))),
                    ),
            )
            .children(match &self.typed {
                Some(Ok(key)) => self.result_of(key),
                Some(Err(problem)) => Some(Self::failed(problem).into_any_element()),
                None => None,
            })
            .into_any_element()
    }

    fn leases_panel(&self) -> AnyElement {
        Self::panel()
            .child(Self::heading(localization::text(
                "workbench.vault.leases_title",
            )))
            .child(Self::dim(localization::text("workbench.vault.leases_note")))
            .children(self.leases.iter().map(|lease| {
                let name = lease.username.clone().unwrap_or_default();
                div()
                    .flex()
                    .flex_col()
                    .child(format!("{}  {name}", lease.secret.item()))
                    .child(Self::dim(time_left(lease.remaining)))
                    .when(!lease.renewable, |row| {
                        row.child(Self::dim(localization::text(
                            "workbench.vault.lease_not_renewable",
                        )))
                    })
            }))
            .into_any_element()
    }
}

fn time_left(left: Duration) -> String {
    localization::format(
        "workbench.vault.time_left",
        &[("minutes", left.as_secs().div_ceil(60).to_string().as_str())],
    )
}

impl Render for VaultView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let connections =
            self.damaged.len() + self.places.iter().map(|p| p.uses.len()).sum::<usize>();
        let figure = |label: String, count: usize| kit::card(label, count.to_string(), None, None);
        let places: Vec<AnyElement> = self
            .places
            .iter()
            .enumerate()
            .map(|(index, place)| self.place_panel(index, place, cx))
            .collect();
        let damaged: Vec<AnyElement> = self
            .damaged
            .iter()
            .enumerate()
            .map(|(row, one)| self.use_row(format!("damaged-{row}"), one, cx))
            .collect();
        kit::page(
            "workbench-vault",
            localization::text("workbench.vault.tab_title"),
            localization::text("workbench.vault.summary"),
        )
        .child(
            kit::card_row()
                .child(figure(
                    localization::text("workbench.vault.card_connections"),
                    connections,
                ))
                .child(figure(
                    localization::text("workbench.vault.card_places"),
                    self.places.len(),
                ))
                .child(figure(
                    localization::text("workbench.vault.card_leases"),
                    self.leases.len(),
                )),
        )
        .child(
            div().flex().child(
                Button::new("vault-refresh")
                    .label(localization::text("workbench.vault.refresh"))
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            ),
        )
        .children(self.problem.as_ref().map(Self::failed))
        .when(connections == 0, |page| {
            page.child(Self::dim(localization::text("workbench.vault.empty")))
        })
        .children(places)
        .children((!damaged.is_empty()).then(|| Self::panel().children(damaged)))
        .when(!self.leases.is_empty(), |page| {
            page.child(self.leases_panel())
        })
        .child(self.typed_panel(cx))
    }
}

fn test_label() -> String {
    localization::text("workbench.vault.test")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conjur(name: &str, host: &str, login: &str) -> ConnectionProfile {
        let secret = ExternalSecret::CyberarkConjur {
            address: host.into(),
            account: "org".into(),
            login: login.into(),
            variable: name.into(),
            username_variable: None,
        };
        ConnectionProfile::sql_login(name, "db", "u", secret.to_secret_ref())
    }

    #[test]
    fn connections_group_by_server_and_sign_in() {
        let mut damaged = conjur("damaged", "https://c.example.com", "host/a");
        damaged.authentication.secret_ref_mut().unwrap().key = "{}".into();
        let plain = ConnectionProfile::sql_login(
            "plain",
            "db",
            "u",
            sqlly_core::SecretRef::empty_in_memory(),
        );
        let (places, unreadable) = grouped(uses_of(vec![
            conjur("one", "https://c.example.com", "host/a"),
            conjur("two", "https://c.example.com", "host/a"),
            conjur("three", "https://c.example.com", "host/b"),
            damaged,
            plain,
        ]));
        let counts: Vec<usize> = places.iter().map(|place| place.uses.len()).collect();
        assert_eq!(counts, [2, 1]);
        assert_eq!(unreadable.len(), 1);
    }
}
