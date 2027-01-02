//! Posture: how exposed and how protected the cluster is, from its Azure
//! resource and its callout policy, and a reviewed purge script. Each line
//! answers yes, no, or could not be read.

use gpui::prelude::*;
use gpui::{AnyElement, AnyView, App, Context, Entity, Render, Window};
use gpui_component::input::{InputState, TextareaState};
use sqlly_core::{ConnectionProfile, KustoEndpoint};
use sqlly_kusto::policies::{PolicyKind, Scope, State, built_in_callouts};
use sqlly_kusto::posture::{
    Answer, Callout, Check, Line, Purge, PurgeProblem, PurgeWords, Why, callouts, ingest_url,
    lines, parse_count, resource_url, trusts_every_tenant,
};
use sqlly_services::security::azure_discovery::{
    ARM_BASE, AzureDiscoveryClient, KUSTO_API_VERSION, map_arm_error,
};
use sqlly_services::security::token_cache::TokenCacheError;
use sqlly_services::security::token_flow::HttpTransport as _;

use super::StudioContext;
use super::kit::{self, Load};
use super::policies::read::{Guard, policy_state, run_full};
use super::policies::widgets::{
    Tone, area_box, area_text, button, column, dim, heading, input_box, input_text, labelled, line,
    mono, panel, row, text_area, text_input, toggle,
};
use super::policies::words;
use crate::extent_xray::model::FetchError;
use crate::localization::{self, text};

/// The column of the first purge reply that holds the token.
const TOKEN_COLUMN: &str = "VerificationToken";

pub fn build(ctx: StudioContext, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| PostureView::new(ctx, window, cx)).into()
}

/// The cluster's Azure resource, read.
struct Resource {
    id: String,
    lines: Vec<Line>,
}

/// Why the Azure resource could not be read.
enum NotRead {
    /// The connection does not sign in with a saved Entra account.
    NoAccount,
    SignIn,
    /// Every subscription the account sees was searched.
    NotFound,
    Failed(FetchError),
}

struct Callouts {
    state: State,
    built_in: usize,
}

struct PostureView {
    ctx: StudioContext,
    resource: Option<Result<Resource, NotRead>>,
    /// Counts refreshes, so an answer to an older one is dropped.
    round: usize,
    callouts: Option<Callouts>,
    callouts_guard: Option<Guard>,
    table: Entity<InputState>,
    is_view: bool,
    predicate: Entity<TextareaState>,
    count: Option<(Purge, Load<i64>, Option<Guard>)>,
}

/// Read the cluster's resource with the connection's own Entra account. The
/// token goes to Azure Resource Manager only.
async fn read_resource(profile: ConnectionProfile) -> Result<Resource, NotRead> {
    let failed = |message: String| NotRead::Failed(FetchError::Failed(message));
    if let Some(why) = crate::azure_http::stopped_offline() {
        return Err(failed(why));
    }
    let binding = profile.entra_account.as_ref().ok_or(NotRead::NoAccount)?;
    let host = KustoEndpoint::parse(&profile.server)
        .map_err(|e| failed(e.to_string()))?
        .host;
    let account_id = crate::azure_firewall_flow::account_id_from_binding(&binding.account_id);
    let account = crate::azure_registry::EntraAccountRegistryStore::at_default()
        .map_err(|e| failed(e.to_string()))?
        .find(&account_id)
        .ok_or(NotRead::NoAccount)?;
    let transport = crate::azure_http::ReqwestHttpTransport::build_default()
        .map_err(|e| failed(e.to_string()))?;
    let keyring = crate::azure_keyring::KeyringTokenCacheStore::new(
        crate::distribution::keychain_service!("SQLLY.entra"),
    );
    let cache = crate::azure_firewall_flow::build_token_cache(
        keyring,
        transport.clone(),
        &account.tenant_id,
    );
    let token = match cache
        .valid_access_token(&account.token_cache_ref, chrono::Utc::now())
        .await
    {
        Ok(token) => token.access_token,
        Err(TokenCacheError::InteractiveSignInRequired) => return Err(NotRead::SignIn),
        Err(e) => return Err(failed(e.to_string())),
    };

    let arm = AzureDiscoveryClient::new(transport.clone());
    let subscriptions = arm
        .list_subscriptions(&account_id, &token)
        .await
        .map_err(|e| failed(e.to_string()))?;
    let mut found = None;
    let mut skipped = None;
    for subscription in &subscriptions {
        match arm
            .list_kusto_clusters(&account_id, subscription, &token)
            .await
        {
            Ok(clusters) => {
                found = clusters.into_iter().find(|cluster| {
                    KustoEndpoint::parse(&cluster.uri).is_ok_and(|e| e.host == host)
                });
            }
            Err(e) => skipped = Some(e.to_string()),
        }
        if found.is_some() {
            break;
        }
    }
    let id = match (found, skipped) {
        (Some(cluster), _) => cluster.cluster_id,
        // The cluster may be in the subscription that would not answer.
        (None, Some(error)) => return Err(failed(error)),
        (None, None) => return Err(NotRead::NotFound),
    };

    let url =
        resource_url(ARM_BASE, &id, KUSTO_API_VERSION).ok_or_else(|| failed(String::new()))?;
    let response = transport
        .get_with_bearer(&url, &token)
        .await
        .map_err(|e| failed(e.to_string()))?;
    if !(200..300).contains(&response.status) {
        let message = map_arm_error(response.status, &response.body).to_string();
        return Err(NotRead::Failed(if response.status == 403 {
            FetchError::Denied(message)
        } else {
            FetchError::Failed(message)
        }));
    }
    let lines = serde_json::from_str(&response.body)
        .ok()
        .and_then(|json| lines(&json))
        .ok_or_else(|| failed(text("kusto_studio.posture.resource_unclear_error")))?;
    Ok(Resource { id, lines })
}

impl PostureView {
    fn new(ctx: StudioContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut view = Self {
            ctx,
            resource: None,
            round: 0,
            callouts: None,
            callouts_guard: None,
            table: text_input("", window, cx),
            is_view: false,
            predicate: text_area("", window, cx),
            count: None,
        };
        view.refresh(cx);
        view
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.resource = None;
        self.callouts = None;
        self.round += 1;
        let round = self.round;
        let task = crate::tokio_handle().spawn(read_resource(self.ctx.profile.clone()));
        cx.spawn(async move |this, cx| {
            let result = task
                .await
                .unwrap_or_else(|e| Err(NotRead::Failed(FetchError::Failed(e.to_string()))));
            let _ = this.update(cx, |this, cx| {
                if this.round == round {
                    this.resource = Some(result);
                    cx.notify();
                }
            });
        })
        .detach();

        let ctx = self.ctx.clone();
        self.callouts_guard = Some(run_full(
            &ctx,
            PolicyKind::Callout.show_command(&Scope::Cluster),
            cx,
            |this, result, _| {
                this.callouts_guard = None;
                let built_in = result
                    .as_ref()
                    .map_or(0, |table| built_in_callouts(table).len());
                this.callouts = Some(Callouts {
                    state: policy_state(result),
                    built_in,
                });
            },
        ));
        cx.notify();
    }

    fn purge(&self, cx: &App) -> Purge {
        Purge {
            database: self.ctx.database(),
            table: input_text(&self.table, cx),
            materialized_view: self.is_view,
            predicate: area_text(&self.predicate, cx),
        }
    }

    fn count_rows(&mut self, purge: Purge, cx: &mut Context<Self>) {
        let Ok(query) = purge.count_query() else {
            return;
        };
        let ctx = self.ctx.clone();
        let guard = run_full(&ctx, query, cx, |this, result, _| {
            if let Some((_, load, guard)) = &mut this.count {
                *guard = None;
                *load = match result {
                    Err(error) => Load::Error(error),
                    Ok(table) => parse_count(&table).map_or(Load::Idle, Load::Ready),
                };
            }
        });
        self.count = Some((purge, Load::Loading, Some(guard)));
        cx.notify();
    }

    fn render_resource(&self, cx: &mut Context<Self>) -> AnyElement {
        let resource = match &self.resource {
            None => return kit::loading(),
            Some(Ok(resource)) => resource,
            Some(Err(why)) => {
                let note = match why {
                    NotRead::Failed(error) => return kit::error_block(error),
                    NotRead::NoAccount => "kusto_studio.posture.no_account_note",
                    NotRead::SignIn => "kusto_studio.posture.sign_in_note",
                    NotRead::NotFound => "kusto_studio.posture.not_found_note",
                };
                return line(Tone::Warn, text(note)).into_any_element();
            }
        };
        let portal = format!("https://portal.azure.com/#resource{}", resource.id);
        let rows = resource.lines.iter().map(|item| {
            let (tone, answer) = answer_text(item);
            let details = item.details.join(", ");
            column()
                .child(
                    row()
                        .child(
                            gpui::div()
                                .flex_1()
                                .min_w_0()
                                .child(line(tone, format!("{}: {answer}", check_name(item.check)))),
                        )
                        .when(!details.is_empty(), |d| d.child(mono(details))),
                )
                .child(dim(check_note(item.check)))
                .when(trusts_every_tenant(item), |d| {
                    d.child(line(
                        Tone::Bad,
                        text("kusto_studio.posture.every_tenant_warning"),
                    ))
                })
        });
        panel()
            .children(rows.collect::<Vec<_>>())
            .child(row().child(
                button("posture-portal", text("kusto_studio.posture.portal_button")).on_click(
                    cx.listener(move |this, _, _, cx| this.ctx.open_url(portal.clone(), cx)),
                ),
            ))
            .into_any_element()
    }

    fn render_callouts(&self) -> AnyElement {
        let out = panel().child(heading(text("kusto_studio.posture.callouts_heading")));
        let Some(callouts_read) = &self.callouts else {
            return out.child(kit::loading()).into_any_element();
        };
        let rules = match &callouts_read.state {
            State::Unreadable(why) => {
                return out
                    .child(line(Tone::Bad, words::unreadable(why)))
                    .into_any_element();
            }
            State::Unset => Some(Vec::new()),
            State::Set(stored) => stored.json.as_ref().and_then(callouts),
        };
        let Some(rules) = rules else {
            return out
                .child(line(
                    Tone::Bad,
                    text("kusto_studio.policies.unread_not_understood"),
                ))
                .into_any_element();
        };
        let listed: Vec<_> = rules.iter().map(callout_line).collect();
        out.when(rules.is_empty(), |d| {
            d.child(dim(text("kusto_studio.posture.no_callouts_note")))
        })
        .children(listed)
        .child(dim(localization::format(
            "kusto_studio.posture.built_in_callouts_note",
            &[("count", localization::count(callouts_read.built_in))],
        )))
        .child(dim(text("kusto_studio.posture.callouts_edit_note")))
        .into_any_element()
    }

    fn render_purge(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut out = panel()
            .child(heading(text("kusto_studio.posture.purge_heading")))
            .child(line(
                Tone::Bad,
                text("kusto_studio.posture.purge_permanent_warning"),
            ))
            .child(dim(text("kusto_studio.posture.purge_limits_note")))
            .child(
                row()
                    .items_end()
                    .child(labelled(
                        text("kusto_studio.posture.purge_table_label"),
                        input_box(&self.table, 260.0),
                    ))
                    .child(toggle(
                        "posture-purge-view",
                        text("kusto_studio.posture.purge_view_label"),
                        self.is_view,
                        cx,
                        |this: &mut Self, on, _| this.is_view = on,
                    )),
            )
            .child(labelled(
                text("kusto_studio.posture.purge_predicate_label"),
                area_box(&self.predicate),
            ));
        let ingest = KustoEndpoint::parse(&self.ctx.profile.server)
            .ok()
            .filter(|endpoint| !endpoint.local)
            .and_then(|endpoint| ingest_url(&endpoint.host));
        let ingest_note = match &ingest {
            Some(url) => {
                localization::format("kusto_studio.posture.purge_where_note", &[("url", url)])
            }
            None => text("kusto_studio.posture.purge_where_unknown_note"),
        };
        let purge = self.purge(cx);
        if let Err(problem) = purge.check() {
            // An empty form is not a mistake yet.
            let empty = matches!(problem, PurgeProblem::NoTable | PurgeProblem::NoPredicate);
            let tone = if empty { Tone::Info } else { Tone::Warn };
            return out
                .child(line(tone, purge_problem(problem)))
                .into_any_element();
        }
        out = out.child(line(Tone::Warn, ingest_note.clone()));
        if let Some((_, load, _)) = self.count.as_ref().filter(|(of, ..)| *of == purge) {
            out = out.child(match load {
                Load::Ready(count) => line(
                    Tone::Info,
                    localization::format(
                        "kusto_studio.posture.purge_count_note",
                        &[("count", localization::count(*count))],
                    ),
                )
                .into_any_element(),
                Load::Error(error) => kit::error_block(error),
                Load::Loading => kit::loading(),
                Load::Idle => line(
                    Tone::Bad,
                    text("kusto_studio.policies.unread_not_understood"),
                )
                .into_any_element(),
            });
        }
        let counted = purge.clone();
        out.child(
            row()
                .child(
                    button(
                        "posture-purge-count",
                        text("kusto_studio.posture.purge_count_button"),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.count_rows(counted.clone(), cx);
                    })),
                )
                .child(
                    button(
                        "posture-purge-script",
                        text("kusto_studio.policies.open_script_button"),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let words = PurgeWords {
                            intro: vec![
                                text("kusto_studio.posture.purge_permanent_warning"),
                                text("kusto_studio.posture.purge_limits_note"),
                                ingest_note.clone(),
                                text("kusto_studio.posture.purge_first_step_comment"),
                            ],
                            second_step: text("kusto_studio.posture.purge_second_step_comment"),
                            token: TOKEN_COLUMN.to_string(),
                        };
                        if let Ok(script) = purge.script(&words) {
                            let title = text("kusto_studio.posture.purge_heading");
                            this.ctx.open_kql(title, script, cx);
                        }
                    })),
                ),
        )
        .into_any_element()
    }
}

fn callout_line(rule: &Callout) -> AnyElement {
    let (tone, answer) = match rule.allowed {
        Some(true) if rule.is_open() => (
            Tone::Bad,
            text("kusto_studio.posture.callout_allowed_anywhere"),
        ),
        Some(true) => (Tone::Info, text("kusto_studio.posture.callout_allowed")),
        Some(false) => (Tone::Good, text("kusto_studio.posture.callout_denied")),
        None => (Tone::Warn, text("kusto_studio.posture.not_reported_answer")),
    };
    row()
        .child(line(tone, format!("{}: {answer}", rule.kind)))
        .child(mono(rule.pattern.clone()))
        .into_any_element()
}

fn answer_text(item: &Line) -> (Tone, String) {
    let answer = text(match item.answer {
        Answer::Yes => "kusto_studio.posture.yes_answer",
        Answer::No => "kusto_studio.posture.no_answer",
        Answer::Unknown(Why::NotReported) => "kusto_studio.posture.not_reported_answer",
        Answer::Unknown(Why::NotRecognised) => "kusto_studio.posture.not_recognised_answer",
        Answer::Unknown(Why::Perimeter) => "kusto_studio.posture.perimeter_answer",
    });
    let tone = match (item.answer, item.check.is_good(item.answer)) {
        (Answer::Unknown(_), _) | (_, Some(false)) => Tone::Warn,
        (_, Some(true)) => Tone::Good,
        (_, None) => Tone::Info,
    };
    (tone, answer)
}

fn check_name(check: Check) -> String {
    text(match check {
        Check::PublicNetwork => "kusto_studio.posture.public_network_name",
        Check::IpAllowList => "kusto_studio.posture.ip_list_name",
        Check::PrivateEndpoints => "kusto_studio.posture.private_endpoints_name",
        Check::OutboundRestricted => "kusto_studio.posture.outbound_name",
        Check::TrustedTenants => "kusto_studio.posture.trusted_tenants_name",
        Check::DiskEncryption => "kusto_studio.posture.disk_encryption_name",
        Check::DoubleEncryption => "kusto_studio.posture.double_encryption_name",
        Check::CustomerKey => "kusto_studio.posture.customer_key_name",
        Check::Purge => "kusto_studio.posture.purge_name",
        Check::AutoStop => "kusto_studio.posture.auto_stop_name",
        Check::StreamingIngest => "kusto_studio.posture.streaming_name",
        Check::VirtualNetwork => "kusto_studio.posture.virtual_network_name",
    })
}

fn check_note(check: Check) -> String {
    text(match check {
        Check::PublicNetwork => "kusto_studio.posture.public_network_note",
        Check::IpAllowList => "kusto_studio.posture.ip_list_note",
        Check::PrivateEndpoints => "kusto_studio.posture.private_endpoints_note",
        Check::OutboundRestricted => "kusto_studio.posture.outbound_note",
        Check::TrustedTenants => "kusto_studio.posture.trusted_tenants_note",
        Check::DiskEncryption => "kusto_studio.posture.disk_encryption_note",
        Check::DoubleEncryption => "kusto_studio.posture.double_encryption_note",
        Check::CustomerKey => "kusto_studio.posture.customer_key_note",
        Check::Purge => "kusto_studio.posture.purge_note",
        Check::AutoStop => "kusto_studio.posture.auto_stop_note",
        Check::StreamingIngest => "kusto_studio.posture.streaming_note",
        Check::VirtualNetwork => "kusto_studio.posture.virtual_network_note",
    })
}

fn purge_problem(problem: PurgeProblem) -> String {
    match problem {
        PurgeProblem::NoTable => text("kusto_studio.posture.purge_no_table_note"),
        PurgeProblem::NoPredicate => text("kusto_studio.posture.purge_no_predicate_note"),
        PurgeProblem::NotOnePredicate => text("kusto_studio.posture.purge_one_predicate_error"),
        PurgeProblem::MatchesEverything => text("kusto_studio.posture.purge_everything_error"),
        PurgeProblem::Forbidden(name) => localization::format(
            "kusto_studio.posture.purge_forbidden_error",
            &[("name", name)],
        ),
    }
}

impl Render for PostureView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let resource = self.render_resource(cx);
        let callouts = self.render_callouts();
        let purge = self.render_purge(cx);
        kit::page(
            "posture-page",
            text("kusto_studio.posture.page_title"),
            text("kusto_studio.posture.page_summary"),
        )
        .child(
            row().child(
                button(
                    "posture-refresh",
                    text("kusto_studio.shared.refresh_button"),
                )
                .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            ),
        )
        .child(resource)
        .child(callouts)
        .child(purge)
    }
}
