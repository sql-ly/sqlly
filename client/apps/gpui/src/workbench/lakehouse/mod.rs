//! Lakehouse: files from disk or object storage joined with small warehouse
//! extracts in a local DuckDB, then the SQL turned into the warehouse's own.
//!
//! The work is `sqlly_services::lakehouse`. This view runs one job at a time,
//! because the local database does too.

use std::collections::HashMap;
use std::path::PathBuf;

use gpui::prelude::*;
use gpui::{AnyView, App, Context, Entity, SharedString, Window};
use gpui_component::IndexPath;
use gpui_component::input::{InputState, TextareaState};
use gpui_component::select::{SearchableVec, SelectState};
use sqlly_core::{ConnectionProfile, EntraAccountBinding};
use sqlly_datatable::SqllyDataTable;
use sqlly_services::lakehouse::extensions::Extension;
use sqlly_services::lakehouse::session::{PullRequest, Session, Shown, relations_for, sources_in};
use sqlly_services::lakehouse::sign_in::{AZURE_SCOPE, SignIn};
use sqlly_services::lakehouse::translate::{Target, Translation, translate};
use sqlly_services::lakehouse::{LakeError, Source, State, default_root, name_taken};
use sqlly_services::tool_read::ReadError;
use tokio_util::sync::CancellationToken;

use super::sign_in::renewed;
use super::{WorkbenchContext, kit};
use crate::app::production_rules::is_production;
use crate::azure_sql_token::{EntraSqlTokenProvider, SqlTokenOutcome};
use crate::bigquery_estimate::DryRunEstimator as _;
use crate::localization::{self, text};
use crate::masking_rules::MaskingRules;
use crate::preferences::MaskingRulesFile as _;

mod form;
mod view;

use form::{Form, tenant_refusal};

type Choice = SelectState<SearchableVec<String>>;

const DEFAULT_PULL_ROWS: u64 = 100_000;
const MAX_PULL_ROWS: u64 = 10_000_000;

pub fn build(ctx: WorkbenchContext, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| Lakehouse::new(ctx, window, cx)).into()
}

/// What a job signs in to before it starts: Azure accounts by their id, and
/// saved connections.
struct SignIns<const N: usize> {
    accounts: Vec<String>,
    connections: [ConnectionProfile; N],
}

/// The running job. Dropping it stops the work.
struct Busy {
    id: u64,
    label: String,
    cancel: CancellationToken,
}

impl Drop for Busy {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

enum Notice {
    Done(String),
    Failed(String),
}

/// What to do again once the missing extensions are here.
#[derive(Clone)]
enum Retry {
    Attach(Box<Source>),
    Preview(String),
    Run,
}

struct Consent {
    extensions: Vec<Extension>,
    retry: Retry,
}

/// A result on screen.
struct OnScreen {
    title: String,
    grid: Option<Entity<SqllyDataTable>>,
    rows: usize,
    truncated: bool,
    bytes_read: Option<u64>,
    columns: usize,
    masked: Vec<String>,
}

struct Translated {
    profile: ConnectionProfile,
    target: Target,
    translation: Translation,
}

pub(super) struct Lakehouse {
    ctx: WorkbenchContext,
    root: PathBuf,
    state: State,
    /// The saved state could not be read, so nothing is written over it.
    state_error: Option<String>,
    session: Option<Session>,
    open_error: Option<String>,
    disk_bytes: u64,
    busy: Option<Busy>,
    next_job: u64,
    notice: Option<Notice>,
    consent: Option<Consent>,
    form: Option<Form>,
    /// Per source id: the box for its warehouse table.
    tables: HashMap<String, Entity<InputState>>,
    result: Option<OnScreen>,
    translated: Option<Translated>,
    connections: Vec<ConnectionProfile>,
    pull_from: Entity<Choice>,
    pull_name: Entity<InputState>,
    pull_rows: Entity<InputState>,
    pull_sql: Entity<TextareaState>,
    sql: Entity<TextareaState>,
    warehouses: Vec<ConnectionProfile>,
    translate_to: Entity<Choice>,
    accounts: Vec<EntraAccountBinding>,
    tokens: Option<EntraSqlTokenProvider>,
}

fn connection_label(profile: &ConnectionProfile) -> String {
    let id = profile.id.0.to_string();
    format!(
        "{} · {} · {}",
        profile.name,
        profile.database_type.display_name(),
        &id[..8]
    )
}

/// The profile a select shows, by its place in `profiles`.
fn chosen(
    select: &Entity<Choice>,
    profiles: &[ConnectionProfile],
    cx: &App,
) -> Option<ConnectionProfile> {
    let label = select.read(cx).selected_value()?;
    profiles
        .iter()
        .find(|profile| connection_label(profile) == *label)
        .cloned()
}

fn input(
    key: &'static str,
    value: &str,
    window: &mut Window,
    cx: &mut Context<Lakehouse>,
) -> Entity<InputState> {
    let value = SharedString::from(value.to_string());
    cx.new(|cx| {
        let mut state = InputState::new(window, cx)
            .placeholder(localization::input_placeholder(window, cx, key));
        state.set_value(value, window, cx);
        state
    })
}

fn sql_box(
    key: &'static str,
    value: &str,
    window: &mut Window,
    cx: &mut Context<Lakehouse>,
) -> Entity<TextareaState> {
    let value = SharedString::from(value.to_string());
    cx.new(|cx| {
        let mut state = TextareaState::new(window, cx)
            .auto_grow(4, 14)
            .placeholder(localization::input_placeholder(window, cx, key));
        state.set_value(value, window, cx);
        state
    })
}

fn choice(
    profiles: &[ConnectionProfile],
    selected: Option<usize>,
    window: &mut Window,
    cx: &mut Context<Lakehouse>,
) -> Entity<Choice> {
    let labels: Vec<String> = profiles.iter().map(connection_label).collect();
    cx.new(|cx| {
        SelectState::new(
            SearchableVec::new(labels),
            selected.map(IndexPath::new),
            window,
            cx,
        )
        .searchable(true)
    })
}

fn token_provider() -> Option<(EntraSqlTokenProvider, Vec<EntraAccountBinding>)> {
    let registry = crate::azure_registry::EntraAccountRegistryStore::at_default().ok()?;
    let accounts = registry
        .list()
        .into_iter()
        .map(|account| EntraAccountBinding {
            account_id: account.id.0,
            tenant_id: account.tenant_id,
            username: Some(account.username),
        })
        .collect();
    let transport = crate::azure_http::ReqwestHttpTransport::build_default().ok()?;
    let keyring = crate::azure_keyring::KeyringTokenCacheStore::new(
        crate::distribution::keychain_service!("SQLLY.entra"),
    );
    Some((
        EntraSqlTokenProvider::new(transport, keyring, registry),
        accounts,
    ))
}

impl Lakehouse {
    fn new(ctx: WorkbenchContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let root = default_root();
        let (state, state_error) = match State::load(&root) {
            Ok(state) => (state, None),
            Err(error) => (
                State::default(),
                Some(localization::message(error.message())),
            ),
        };
        let connections = ctx.connections();
        let warehouses: Vec<ConnectionProfile> = connections
            .iter()
            .filter(|profile| Target::of(profile.database_type).is_some())
            .cloned()
            .collect();
        let active = ctx.profile.as_ref().map(|profile| &profile.id);
        let place = |list: &[ConnectionProfile]| list.iter().position(|p| Some(&p.id) == active);
        let pull_from = choice(&connections, place(&connections), window, cx);
        let translate_to = choice(&warehouses, place(&warehouses), window, cx);
        let (tokens, accounts) = token_provider().map_or((None, Vec::new()), |(provider, list)| {
            (Some(provider), list)
        });
        let mut this = Self {
            pull_from,
            pull_name: input("workbench.lakehouse.pull_name_hint", "", window, cx),
            pull_rows: input(
                "workbench.lakehouse.pull_rows_hint",
                &DEFAULT_PULL_ROWS.to_string(),
                window,
                cx,
            ),
            pull_sql: sql_box("workbench.lakehouse.pull_sql_hint", "", window, cx),
            sql: sql_box("workbench.lakehouse.sql_hint", &state.sql, window, cx),
            translate_to,
            ctx,
            root,
            state,
            state_error,
            session: None,
            open_error: None,
            disk_bytes: 0,
            busy: None,
            next_job: 0,
            notice: None,
            consent: None,
            form: None,
            tables: HashMap::new(),
            result: None,
            translated: None,
            connections,
            warehouses,
            accounts,
            tokens,
        };
        for source in this.state.sources.clone() {
            this.add_table_box(&source, window, cx);
        }
        this.open(window, cx);
        this
    }

    fn open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_error = None;
        let root = self.root.clone();
        let allowed = !crate::distribution::is_app_store();
        self.job(
            text("workbench.lakehouse.opening"),
            Vec::new(),
            window,
            cx,
            move |_, _| Session::open(root, allowed),
            |this, result, _, _| match result {
                Ok(session) => {
                    this.disk_bytes = session.disk_usage();
                    this.session = Some(session);
                }
                Err(error) => this.open_error = Some(localization::message(error.message())),
            },
        );
    }

    fn add_table_box(&mut self, source: &Source, window: &mut Window, cx: &mut Context<Self>) {
        let state = input(
            "workbench.lakehouse.warehouse_table_hint",
            &source.warehouse_table,
            window,
            cx,
        );
        self.tables.insert(source.id.clone(), state);
    }

    // ── Jobs ──

    /// Mint the Azure tokens of `accounts` here, run `work` on the tokio
    /// runtime, and hand its result to `done`. Does nothing while a job runs.
    fn job<T, F>(
        &mut self,
        label: String,
        accounts: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
        work: impl FnOnce(HashMap<String, String>, CancellationToken) -> F + 'static,
        done: impl FnOnce(&mut Self, Result<T, LakeError>, &mut Window, &mut Context<Self>) + 'static,
    ) where
        T: Send + 'static,
        F: Future<Output = Result<T, LakeError>> + Send + 'static,
    {
        let sign_ins = SignIns {
            accounts,
            connections: [],
        };
        let work = move |[]: [ConnectionProfile; 0], tokens, cancel| work(tokens, cancel);
        self.signed_job(label, sign_ins, window, cx, work, done);
    }

    /// [`Self::job`] that also uses saved connections, with sign-ins that
    /// work now.
    fn signed_job<T, F, const N: usize>(
        &mut self,
        label: String,
        sign_ins: SignIns<N>,
        window: &mut Window,
        cx: &mut Context<Self>,
        work: impl FnOnce([ConnectionProfile; N], HashMap<String, String>, CancellationToken) -> F
        + 'static,
        done: impl FnOnce(&mut Self, Result<T, LakeError>, &mut Window, &mut Context<Self>) + 'static,
    ) where
        T: Send + 'static,
        F: Future<Output = Result<T, LakeError>> + Send + 'static,
    {
        let SignIns {
            accounts,
            connections,
        } = sign_ins;
        if self.busy.is_some() {
            return;
        }
        let id = self.next_job;
        self.next_job += 1;
        let cancel = CancellationToken::new();
        self.busy = Some(Busy {
            id,
            label,
            cancel: cancel.clone(),
        });
        self.notice = None;
        let provider = self.tokens.clone();
        let bindings: Vec<EntraAccountBinding> = self
            .accounts
            .iter()
            .filter(|account| accounts.contains(&account.account_id))
            .cloned()
            .collect();
        let ctx = self.ctx.clone();
        cx.spawn_in(window, async move |this, cx| {
            let mut tokens = HashMap::new();
            let mut refused = None;
            // Offline, the session refuses cloud storage; the token for it is
            // not asked for either.
            if let Some(provider) = provider.filter(|_| !sqlly_ai::outbound::offline()) {
                for binding in bindings {
                    match provider.ensure_token_for_scope(&binding, AZURE_SCOPE).await {
                        SqlTokenOutcome::Token { access_token, .. } => {
                            tokens.insert(binding.account_id, access_token);
                        }
                        SqlTokenOutcome::Failed(why) => refused = Some(LakeError::other(why)),
                        // The session says that a sign-in is needed.
                        SqlTokenOutcome::SignInRequired | SqlTokenOutcome::AccountNotRegistered => {
                        }
                    }
                }
            }
            let signed = match refused {
                Some(error) => Err(error),
                None => tokio::select! {
                    biased;
                    _ = cancel.cancelled() => Err(LakeError::Cancelled),
                    signed = renewed(&ctx, connections, true, cx) => signed.map_err(|error| {
                        match error {
                            ReadError::Cancelled => LakeError::Cancelled,
                            other => LakeError::other(other),
                        }
                    }),
                },
            };
            let result = match signed {
                Err(error) => Err(error),
                Ok(connections) => crate::tokio_handle()
                    .spawn(work(connections, tokens, cancel))
                    .await
                    .unwrap_or_else(|error| Err(LakeError::other(error))),
            };
            let _ = this.update_in(cx, |this, window, cx| {
                if this.busy.as_ref().is_some_and(|busy| busy.id == id) {
                    this.busy = None;
                    done(this, result, window, cx);
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        if let Some(busy) = &self.busy {
            busy.cancel.cancel();
        }
        cx.notify();
    }

    /// Show `error`, or ask for the extensions it names and then `retry`.
    fn failed(&mut self, error: LakeError, retry: Retry) {
        if let LakeError::ExtensionsNeeded(extensions) = error {
            self.consent = Some(Consent { extensions, retry });
        } else {
            self.notice = Some(Notice::Failed(localization::message(error.message())));
        }
    }

    fn save(&mut self) {
        if self.state_error.is_some() {
            return;
        }
        if let Err(error) = self.state.save(&self.root) {
            self.notice = Some(Notice::Failed(localization::message(error.message())));
        }
    }

    // ── Extensions ──

    fn download(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(session), Some(consent)) = (self.session.clone(), &self.consent) else {
            return;
        };
        let extensions = consent.extensions.clone();
        self.job(
            text("workbench.lakehouse.downloading"),
            Vec::new(),
            window,
            cx,
            move |_, cancel| async move {
                session.extensions().download(&extensions, &cancel).await
            },
            |this, result, window, cx| match result {
                Ok(()) => this.retry(window, cx),
                Err(error) => {
                    this.notice = Some(Notice::Failed(localization::message(error.message())));
                }
            },
        );
    }

    /// Take extension files the user brought to a machine without internet.
    fn extension_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: None,
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                let Some(session) = this.session.clone() else {
                    return;
                };
                this.job(
                    text("workbench.lakehouse.adding_files"),
                    Vec::new(),
                    window,
                    cx,
                    move |_, _| async move {
                        tokio::task::spawn_blocking(move || {
                            paths.iter().try_for_each(|path| {
                                session.extensions().store_file(path).map(|_| ())
                            })
                        })
                        .await
                        .map_err(LakeError::other)?
                    },
                    |this, result, window, cx| match result {
                        Ok(()) => this.retry(window, cx),
                        Err(error) => {
                            this.notice =
                                Some(Notice::Failed(localization::message(error.message())));
                        }
                    },
                );
            });
        })
        .detach();
    }

    fn remove_extensions(&mut self, cx: &mut Context<Self>) {
        if let Some(session) = &self.session {
            self.notice = Some(match session.extensions().remove_all() {
                Ok(()) => Notice::Done(text("workbench.lakehouse.extensions_removed")),
                Err(error) => Notice::Failed(localization::message(error.message())),
            });
            cx.notify();
        }
    }

    fn retry(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.consent.take().map(|consent| consent.retry) {
            Some(Retry::Attach(source)) => self.attach(*source, window, cx),
            Some(Retry::Preview(name)) => self.preview(name, window, cx),
            Some(Retry::Run) => self.run(window, cx),
            None => {}
        }
    }

    // ── Sources and results ──

    /// Connect a new source, keep it, and show its first rows.
    fn attach(&mut self, source: Source, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.session.clone() else {
            return;
        };
        let again = Retry::Attach(Box::new(source.clone()));
        let rules = MaskingRules::load();
        self.job(
            text("workbench.lakehouse.attaching"),
            azure_accounts(std::slice::from_ref(&source)),
            window,
            cx,
            move |tokens, cancel| async move {
                let token = azure_token(&source, &tokens);
                session.connect(&source, token, &cancel).await?;
                let shown = session.preview(&source.name, rules, &cancel).await;
                Ok((source, shown))
            },
            move |this, result, window, cx| match result {
                Ok((source, shown)) => {
                    this.form = None;
                    this.add_table_box(&source, window, cx);
                    let title = source.name.clone();
                    this.state.sources.push(source);
                    this.save();
                    this.show(title, shown, cx);
                }
                Err(error) => this.failed(error, again),
            },
        );
    }

    fn show(&mut self, title: String, shown: Result<Shown, LakeError>, cx: &mut Context<Self>) {
        match shown {
            Ok(shown) => {
                self.result = Some(OnScreen {
                    title,
                    grid: kit::grid(&shown.table, cx),
                    rows: shown.table.rows.len(),
                    truncated: shown.table.truncated,
                    bytes_read: shown.bytes_read,
                    columns: shown.table.columns.len(),
                    masked: shown.masked,
                });
            }
            Err(error) => {
                self.result = None;
                self.notice = Some(Notice::Failed(localization::message(error.message())));
            }
        }
    }

    /// Connect what `sql` names, run it, and show the rows under `title`.
    fn query(
        &mut self,
        title: String,
        sql: String,
        retry: Retry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.session.clone() else {
            return;
        };
        let sources = sources_in(&self.state, &sql);
        let rules = MaskingRules::load();
        self.job(
            text("workbench.lakehouse.running"),
            azure_accounts(&sources),
            window,
            cx,
            move |tokens, cancel| async move {
                for source in &sources {
                    session
                        .connect(source, azure_token(source, &tokens), &cancel)
                        .await?;
                }
                session.query(sql, rules, &cancel).await
            },
            move |this, result, _, cx| match result {
                Err(error @ LakeError::ExtensionsNeeded(_)) => this.failed(error, retry),
                other => this.show(title, other, cx),
            },
        );
    }

    fn preview(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        let sql = format!("SELECT * FROM \"{name}\" LIMIT 200");
        self.query(name.clone(), sql, Retry::Preview(name), window, cx);
    }

    fn run(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let sql = self.keep_sql(cx);
        if !sql.trim().is_empty() {
            let title = text("workbench.lakehouse.result_title");
            self.query(title, sql, Retry::Run, window, cx);
        }
    }

    /// The local SQL as typed, saved with the rest.
    fn keep_sql(&mut self, cx: &mut Context<Self>) -> String {
        let sql = self.sql.read(cx).value().to_string();
        if self.state.sql != sql {
            self.state.sql.clone_from(&sql);
            self.save();
        }
        sql
    }

    /// Ask, then drop a source or an extract and its stored key.
    fn remove(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        let question = localization::format(
            "workbench.lakehouse.remove_question",
            &[("name", name.as_str())],
        );
        let detail = text("workbench.lakehouse.remove_detail");
        let (yes, no) = (
            text("workbench.lakehouse.remove_confirm"),
            text("workbench.lakehouse.keep_button"),
        );
        let answer = window.prompt(
            gpui::PromptLevel::Warning,
            &question,
            Some(&detail),
            &[
                gpui::PromptButton::new(&yes),
                gpui::PromptButton::cancel(&no),
            ],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if answer.await == Ok(0) {
                let _ = this.update_in(cx, |this, window, cx| this.remove_now(name, window, cx));
            }
        })
        .detach();
    }

    fn remove_now(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.session.clone() else {
            return;
        };
        let source = self.state.sources.iter().find(|s| s.name == name);
        let key = source
            .filter(|source| source.sign_in.stores_secret())
            .map(|source| source.id.clone());
        let gone = name.clone();
        self.job(
            text("workbench.lakehouse.removing"),
            Vec::new(),
            window,
            cx,
            move |_, _| async move {
                session.remove(&name).await?;
                if let Some(id) = key {
                    session.forget_secret(&id).await?;
                }
                Ok(session.disk_usage())
            },
            move |this, result, _, _| match result {
                Ok(bytes) => {
                    this.disk_bytes = bytes;
                    this.state.sources.retain(|source| source.name != gone);
                    this.state.extracts.retain(|extract| extract.name != gone);
                    this.save();
                    this.result = None;
                    this.translated = None;
                }
                Err(error) => {
                    this.notice = Some(Notice::Failed(localization::message(error.message())));
                }
            },
        );
    }

    // ── Extracts ──

    /// The pull as typed, or why it cannot run.
    fn pull_request(&self, cx: &App) -> Result<PullRequest, String> {
        let profile = chosen(&self.pull_from, &self.connections, cx)
            .ok_or_else(|| text("workbench.lakehouse.pull_needs_connection"))?;
        let sql = self.pull_sql.read(cx).value().to_string();
        if sql.trim().is_empty() {
            return Err(text("workbench.lakehouse.pull_needs_sql"));
        }
        let max_rows = self
            .pull_rows
            .read(cx)
            .value()
            .replace([',', ' ', '_'], "")
            .parse::<u64>()
            .ok()
            .filter(|rows| (1..=MAX_PULL_ROWS).contains(rows))
            .ok_or_else(|| {
                localization::format(
                    "workbench.lakehouse.pull_rows_range",
                    &[("max", localization::count(MAX_PULL_ROWS))],
                )
            })?;
        let typed = self.pull_name.read(cx).value().trim().to_string();
        let name = if typed.is_empty() {
            self.state.free_name("extract")
        } else {
            typed
        };
        Ok(PullRequest {
            production: is_production(&profile),
            profile,
            name,
            sql,
            max_rows,
        })
    }

    fn pull(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.pull_request(cx) {
            Ok(request) => {
                if self.state.has_name(&request.name) {
                    let taken = name_taken(&request.name).message();
                    self.notice = Some(Notice::Failed(localization::message(taken)));
                    cx.notify();
                } else {
                    self.pull_with(request, window, cx);
                }
            }
            Err(why) => {
                self.notice = Some(Notice::Failed(why));
                cx.notify();
            }
        }
    }

    /// Pull an extract again with the SQL and connection it was made with.
    fn refresh(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(extract) = self.state.extracts.iter().find(|e| e.name == name) else {
            return;
        };
        let profile = self
            .connections
            .iter()
            .find(|profile| profile.id.0.to_string() == extract.profile_id);
        let Some(profile) = profile else {
            self.notice = Some(Notice::Failed(localization::format(
                "workbench.lakehouse.connection_gone",
                &[("connection", extract.connection.as_str())],
            )));
            cx.notify();
            return;
        };
        let request = PullRequest {
            production: is_production(profile),
            profile: profile.clone(),
            name: extract.name.clone(),
            sql: extract.sql.clone(),
            // A limited extract keeps its size; a whole one may have grown.
            max_rows: if extract.limited {
                extract.rows.max(1)
            } else {
                MAX_PULL_ROWS
            },
        };
        self.pull_with(request, window, cx);
    }

    fn pull_with(&mut self, request: PullRequest, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.session.clone() else {
            return;
        };
        if let Some(why) = tenant_refusal(&request.profile) {
            return self.fail(why, cx);
        }
        let executor = self.ctx.services(&request.profile).queries.clone();
        let rules = MaskingRules::load();
        self.signed_job(
            text("workbench.lakehouse.pulling"),
            SignIns {
                accounts: Vec::new(),
                connections: [request.profile.clone()],
            },
            window,
            cx,
            move |[profile], _, cancel| {
                let request = PullRequest {
                    production: is_production(&profile),
                    profile,
                    ..request
                };
                async move {
                    let pulled = session.pull(executor, request, rules, &cancel).await?;
                    Ok((pulled, session.disk_usage()))
                }
            },
            |this, result, _, _| match result {
                Ok((pulled, disk)) => {
                    this.disk_bytes = disk;
                    let extract = pulled.extract;
                    let mut said = localization::format(
                        "workbench.lakehouse.pulled",
                        &[
                            ("rows", localization::count(extract.rows)),
                            ("name", extract.name.clone()),
                        ],
                    );
                    said.push(' ');
                    said.push_str(&match pulled.bytes_scanned {
                        Some(bytes) => localization::format(
                            "workbench.lakehouse.pull_scanned",
                            &[("size", crate::background_tasks::human_bytes(bytes))],
                        ),
                        None => text("workbench.lakehouse.pull_scanned_unknown"),
                    });
                    this.notice = Some(Notice::Done(said));
                    this.state.extracts.retain(|e| e.name != extract.name);
                    this.state.extracts.push(extract);
                    this.save();
                }
                Err(error) => {
                    this.notice = Some(Notice::Failed(localization::message(error.message())));
                }
            },
        );
    }

    /// Ask BigQuery what the pull would read. The dry run is free.
    fn estimate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let request = match self.pull_request(cx) {
            Ok(request) => request,
            Err(why) => {
                self.notice = Some(Notice::Failed(why));
                cx.notify();
                return;
            }
        };
        self.signed_job(
            text("workbench.lakehouse.estimating"),
            SignIns {
                accounts: Vec::new(),
                connections: [request.profile],
            },
            window,
            cx,
            move |[profile], _, _| async move {
                crate::warehouse_drivers::NativeWarehouses
                    .estimate(profile, request.sql)
                    .await
                    .map_err(|error| LakeError::Message(error.message))
            },
            |this, result, _, _| {
                this.notice = Some(match result {
                    Ok(estimate) => Notice::Done(match estimate.bytes {
                        Some(bytes) => localization::format(
                            "workbench.lakehouse.estimate",
                            &[("size", crate::background_tasks::human_bytes(bytes))],
                        ),
                        None => text("workbench.lakehouse.estimate_unknown"),
                    }),
                    Err(error) => Notice::Failed(localization::message(error.message())),
                });
            },
        );
    }

    // ── Translation ──

    fn translate(&mut self, cx: &mut Context<Self>) {
        let sql = self.keep_sql(cx);
        for source in &mut self.state.sources {
            if let Some(table) = self.tables.get(&source.id) {
                source.warehouse_table = table.read(cx).value().trim().to_string();
            }
        }
        self.save();
        self.translated = None;
        let Some((profile, target)) = chosen(&self.translate_to, &self.warehouses, cx)
            .and_then(|profile| Target::of(profile.database_type).map(|target| (profile, target)))
        else {
            self.notice = Some(Notice::Failed(text(
                "workbench.lakehouse.translate_needs_connection",
            )));
            cx.notify();
            return;
        };
        let relations = relations_for(&self.state, &profile.id.0.to_string());
        match translate(&sql, target, &relations) {
            Ok(translation) => {
                self.notice = None;
                self.translated = Some(Translated {
                    profile,
                    target,
                    translation,
                });
            }
            Err(why) => self.notice = Some(Notice::Failed(localization::message(why))),
        }
        cx.notify();
    }

    fn open_translated(&mut self, cx: &mut Context<Self>) {
        if let Some(done) = &self.translated {
            let title = text("workbench.lakehouse.query_title");
            self.ctx
                .open_query(&done.profile, title, done.translation.sql.clone(), cx);
        }
    }
}

/// The Entra accounts `sources` sign in with.
fn azure_accounts(sources: &[Source]) -> Vec<String> {
    sources
        .iter()
        .filter_map(|source| match &source.sign_in {
            SignIn::AzureAccount { account_id } => Some(account_id.clone()),
            _ => None,
        })
        .collect()
}

fn azure_token(source: &Source, tokens: &HashMap<String, String>) -> Option<String> {
    match &source.sign_in {
        SignIn::AzureAccount { account_id } => tokens.get(account_id).cloned(),
        _ => None,
    }
}
