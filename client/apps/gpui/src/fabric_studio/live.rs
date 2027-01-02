//! Live access: which Entra account is in use, the token-and-background-work
//! seam every live call goes through, and the loads behind Workspaces,
//! Definition, Snapshots and Lineage.

use super::*;

/// Items whose definitions one live snapshot capture fetches.
#[cfg(not(target_arch = "wasm32"))]
const CAPTURE_ITEM_BUDGET: usize = 40;

/// Definition reads in flight at once. Fabric answers most reads with a 202
/// and a Retry-After of about 20 seconds, so reading one at a time made an
/// eighteen-item workspace take minutes.
#[cfg(not(target_arch = "wasm32"))]
pub(super) const DEFINITION_CONCURRENCY: usize = 5;

/// Pipelines whose latest successful run is read for observed lineage.
#[cfg(not(target_arch = "wasm32"))]
const OBSERVED_RUN_BUDGET: usize = 10;

/// Which operation a background request belongs to: where its progress
/// reports are shown. Each has its own slot, so two sweeps running at once
/// never show each other's count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Op {
    /// A single request with nothing to count.
    Plain,
    Capture,
    Runs,
    Schedules,
    Lineage,
    Health,
    Environments,
    /// A section under `panels/`.
    Panel(Section),
}

/// Reports how far a background sweep got, from the thread it runs on. The
/// view that started the sweep shows the reports; they are dropped when the
/// user switched mode or account meanwhile.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone)]
pub(super) struct Progress {
    reports: tokio::sync::mpsc::UnboundedSender<(usize, usize)>,
}

#[cfg(not(target_arch = "wasm32"))]
impl Progress {
    fn channel() -> (Self, tokio::sync::mpsc::UnboundedReceiver<(usize, usize)>) {
        let (reports, receiver) = tokio::sync::mpsc::unbounded_channel();
        (Self { reports }, receiver)
    }

    pub(super) fn set(&self, done: usize, total: usize) {
        // The view went away or moved on: nothing is waiting for this.
        let _ = self.reports.send((done, total));
    }
}

/// Words the result of a change whose view is gone.
#[cfg(not(target_arch = "wasm32"))]
type LateOutcome<R> = Box<dyn FnOnce(&Result<R, Failure>) -> (Severity, String)>;

/// Where the account dropdown should stand after the account list changed:
/// on the account it showed before (by its ID), else on the first account.
fn kept_account(
    before: &[sqlly_core::EntraAccountBinding],
    chosen: Option<usize>,
    after: &[sqlly_core::EntraAccountBinding],
) -> Option<usize> {
    chosen
        .and_then(|ix| before.get(ix))
        .and_then(|was| after.iter().position(|a| a.account_id == was.account_id))
        .or((!after.is_empty()).then_some(0))
}

/// What a change of the chosen account means for the live data on show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AccountSwitch {
    /// No live data, or it belongs to the chosen account.
    Same,
    /// Live data of another account is on show: load the chosen account's.
    Reload,
    /// Live data is on show and no account is chosen: drop it.
    Drop,
}

fn account_switch(loaded: Option<&str>, chosen: Option<&str>) -> AccountSwitch {
    match (loaded, chosen) {
        (None, _) => AccountSwitch::Same,
        (Some(loaded), Some(chosen)) if loaded == chosen => AccountSwitch::Same,
        (Some(_), Some(_)) => AccountSwitch::Reload,
        (Some(_), None) => AccountSwitch::Drop,
    }
}

/// What the latest successful run of each pipeline in `runs` touched, per
/// pipeline read. A throttled reply stops the sweep; other failures skip
/// that pipeline.
#[cfg(not(target_arch = "wasm32"))]
pub(super) async fn observed_lineage<T, S>(
    client: &sqlly_fabric::rest::FabricClient<'_, T, S>,
    items: &[Item],
    runs: &[JobInstance],
) -> Vec<(ResourceKey, Vec<sqlly_fabric::lineage::DependencyEdge>)>
where
    T: sqlly_fabric::rest::FabricTransport + ?Sized,
    S: sqlly_fabric::rest::Sleeper + ?Sized,
{
    let pipelines = sqlly_fabric::jobs::latest_success_per_item(runs)
        .into_iter()
        .filter(|r| {
            items
                .iter()
                .any(|i| i.key == r.item && i.item_type == ItemType::DataPipeline)
        })
        .take(OBSERVED_RUN_BUDGET);
    let mut out = Vec::new();
    for run in pipelines {
        match client.query_activity_runs(run).await {
            Ok(acts) => out.push((
                run.item.clone(),
                sqlly_fabric::evidence::observed_edges(items, run, &acts),
            )),
            Err(ApiError::Throttled { .. }) => break,
            Err(_) => {}
        }
    }
    out
}

/// Definitions one "Load remaining definitions" in Lineage reads.
pub(super) const LINEAGE_LOAD_BUDGET: usize = 40;

impl FabricStudioView {
    /// Replaces the signed-in account list after the user adds, refreshes
    /// or removes an Entra account while this tab is open.
    pub fn set_accounts(
        &mut self,
        accounts: Vec<sqlly_core::EntraAccountBinding>,
        cx: &mut Context<Self>,
    ) {
        let Some(live) = self.live.as_mut() else {
            return;
        };
        // The dropdown stays on the account it showed, not on whichever
        // account is first now.
        self.selected_account = kept_account(&live.accounts, self.selected_account, &accounts);
        live.accounts = accounts;
        self.accounts_dirty = true;
        // A loaded account that is still signed in keeps its data (and
        // takes its current name); one that was removed takes it along.
        let still_there = self.live_account.as_ref().and_then(|loaded| {
            live.accounts
                .iter()
                .find(|a| a.account_id == loaded.account_id)
                .cloned()
        });
        match still_there {
            Some(binding) => self.live_account = Some(binding),
            None if self.live_account.is_some() => self.drop_live_data(),
            None => {}
        }
        self.account_changed(cx);
        cx.notify();
    }

    /// The account dropdown moved to another account.
    pub(super) fn choose_account(&mut self, chosen: Option<usize>, cx: &mut Context<Self>) {
        if chosen == self.selected_account {
            return;
        }
        self.selected_account = chosen;
        self.account_changed(cx);
        cx.notify();
    }

    fn chosen_binding(&self) -> Option<sqlly_core::EntraAccountBinding> {
        self.live
            .as_ref()?
            .accounts
            .get(self.selected_account?)
            .cloned()
    }

    /// Choosing another account is a switch of identity, like a new load:
    /// live data of the account chosen before never stays on show (or set
    /// aside behind the sample) under the new account's name.
    fn account_changed(&mut self, cx: &mut Context<Self>) {
        let chosen = self.chosen_binding();
        let switch = account_switch(
            self.live_account.as_ref().map(|b| b.account_id.as_str()),
            chosen.as_ref().map(|b| b.account_id.as_str()),
        );
        match switch {
            AccountSwitch::Same => {}
            AccountSwitch::Reload if matches!(self.state.mode, Mode::Live { .. }) => {
                self.load_live(cx)
            }
            AccountSwitch::Reload | AccountSwitch::Drop => self.drop_live_data(),
        }
    }

    /// Forgets the live data and the account it was loaded with: the view
    /// goes back to its first-open state, or keeps the sample without the
    /// live data that was set aside behind it.
    fn drop_live_data(&mut self) {
        self.next_generation();
        self.notice = None;
        self.live_account = None;
        if self.state.is_sample() {
            self.state.before_sample = None;
        } else {
            self.state.reset_for(Mode::Idle);
        }
    }

    /// A new load, sample or account. Results of requests still running
    /// are dropped, and the requests themselves are cancelled, except for
    /// changes the user confirmed: see [`Self::send_change`].
    pub(super) fn next_generation(&mut self) {
        self.generation += 1;
        self.forget_finished_tasks();
        self.live_tasks.clear();
        self.banners.drop_alerts();
        self.lineage_task = None;
        self.diff_task = None;
        self.drift_endpoint.clear();
        self.drift_refresh.clear();
        self.columns.reset();
        self.panels.reset();
    }

    fn forget_finished_tasks(&mut self) {
        for id in self.finished_tasks.drain(..) {
            self.live_tasks.remove(&id);
            #[cfg(not(target_arch = "wasm32"))]
            self.write_tasks.remove(&id);
        }
    }

    fn set_progress(&mut self, op: Op, progress: Option<(usize, usize)>) {
        match op {
            Op::Plain => {}
            Op::Capture => self.state.progress.capture = progress,
            Op::Runs => self.state.progress.runs = progress,
            Op::Schedules => self.state.progress.schedules = progress,
            Op::Lineage => self.state.progress.lineage = progress,
            Op::Health => self.state.health.progress = progress,
            Op::Environments => self.state.envs.progress = progress,
            Op::Panel(section) => self.panels.set_progress(section, progress),
        }
    }

    /// The account the live data on show was loaded with, and the token
    /// minter. Not the account the dropdown shows: see `live_account`.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn live_binding(&self) -> Option<(sqlly_core::EntraAccountBinding, LiveAccess)> {
        let live = self.live.clone()?;
        let binding = self.live_account.clone()?;
        Some((binding, live))
    }

    /// Runs `work` off the UI thread with a fresh Fabric token for the
    /// loaded account, then `apply` on the UI thread with what it returned.
    /// `apply` always runs unless the user switched mode or account
    /// meanwhile (the request is then cancelled): with no account to ask
    /// as, it gets a sign-in failure, so a loading state always ends.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn with_token<R: Send + 'static>(
        &mut self,
        op: Op,
        cx: &mut Context<Self>,
        work: impl AsyncFnOnce(transport::LiveSession, Progress) -> R + Send + 'static,
        apply: impl FnOnce(&mut Self, Result<R, Failure>, &mut Context<Self>) + 'static,
    ) {
        self.with_token_for_scope(sqlly_fabric::rest::FABRIC_SCOPE, op, cx, work, apply);
    }

    /// [`Self::with_token`] for another Entra scope (OneLake's storage
    /// audience).
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn with_token_for_scope<R: Send + 'static>(
        &mut self,
        scope: &'static str,
        op: Op,
        cx: &mut Context<Self>,
        work: impl AsyncFnOnce(transport::LiveSession, Progress) -> R + Send + 'static,
        apply: impl FnOnce(&mut Self, Result<R, Failure>, &mut Context<Self>) + 'static,
    ) {
        self.start_request(scope, op, None, cx, work, apply);
    }

    /// [`Self::with_token_for_scope`] for a change the user confirmed. A new
    /// load or another account does not cancel it. When that happened
    /// meanwhile, `apply` does not run, because the view shows other data;
    /// `outcome` words the result for a line above every section, which
    /// names the account and workspace of `change`.
    #[cfg(not(target_arch = "wasm32"))]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn send_change<R: Send + 'static>(
        &mut self,
        scope: &'static str,
        op: Op,
        change: banners::SentChange,
        cx: &mut Context<Self>,
        work: impl AsyncFnOnce(transport::LiveSession, Progress) -> R + Send + 'static,
        outcome: impl FnOnce(&Result<R, Failure>) -> (Severity, String) + 'static,
        apply: impl FnOnce(&mut Self, Result<R, Failure>, &mut Context<Self>) + 'static,
    ) {
        let outcome: LateOutcome<R> = Box::new(outcome);
        self.start_request(scope, op, Some((change, outcome)), cx, work, apply);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn start_request<R: Send + 'static>(
        &mut self,
        scope: &'static str,
        op: Op,
        change: Option<(banners::SentChange, LateOutcome<R>)>,
        cx: &mut Context<Self>,
        work: impl AsyncFnOnce(transport::LiveSession, Progress) -> R + Send + 'static,
        apply: impl FnOnce(&mut Self, Result<R, Failure>, &mut Context<Self>) + 'static,
    ) {
        let Some((binding, live)) = self.live_binding() else {
            apply(self, Err(Failure::SignInRequired), cx);
            cx.notify();
            return;
        };
        self.forget_finished_tasks();
        let sent = change.as_ref().map(|(change, _)| change.clone());
        let generation = self.generation;
        let id = self.next_task;
        self.next_task += 1;
        let executor = cx.background_executor().clone();
        let task = cx.spawn(async move |this, cx| {
            use crate::azure_sql_token::SqlTokenOutcome;
            let stopped = (scope == sqlly_fabric::plane::Plane::Arm.scope())
                .then(crate::azure_http::stopped_offline)
                .flatten();
            let outcome = match stopped {
                Some(why) => SqlTokenOutcome::Failed(why),
                None => live.provider.ensure_token_for_scope(&binding, scope).await,
            };
            let session = match outcome {
                SqlTokenOutcome::Token {
                    access_token,
                    expires_at,
                } => match transport::shared() {
                    Ok(transport) => Ok(transport::LiveSession::new(
                        transport::LiveToken {
                            token: access_token,
                            expires_at,
                        },
                        transport,
                    )),
                    Err(e) => Err(Failure::Api(ApiError::Transport(e))),
                },
                SqlTokenOutcome::SignInRequired => Err(Failure::SignInRequired),
                SqlTokenOutcome::AccountNotRegistered => Err(Failure::AccountNotRegistered),
                SqlTokenOutcome::Failed(msg) => Err(Failure::Token(msg)),
            };
            let result = match session {
                Ok((session, mut token_asks)) => {
                    let (progress, mut reports) = Progress::channel();
                    // Held by this task: dropping the task (a new load, or
                    // the view closing) drops it, which stops the work.
                    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
                    // The requests and everything computed from their
                    // replies run on a background thread, on the shared
                    // tokio runtime; only `apply` touches the view.
                    let mut background = std::pin::pin!(executor.spawn(async move {
                        crate::tokio_handle().block_on(async move {
                            tokio::select! {
                                out = work(session, progress) => Some(out),
                                _ = stopped => None,
                            }
                        })
                    }));
                    let out = loop {
                        tokio::select! {
                            biased;
                            out = &mut background => break out,
                            // A long sweep outlived its token, or Fabric
                            // refused it: tokens are minted on this thread.
                            Some(ask) = token_asks.recv() => {
                                if ask.mint {
                                    live.provider.forget_token(&binding.account_id, scope);
                                }
                                let outcome =
                                    live.provider.ensure_token_for_scope(&binding, scope).await;
                                let token = match outcome {
                                    SqlTokenOutcome::Token {
                                        access_token,
                                        expires_at,
                                    } => Some(transport::LiveToken {
                                        token: access_token,
                                        expires_at,
                                    }),
                                    _ => None,
                                };
                                let _ = ask.reply.send(token);
                            }
                            Some(report) = reports.recv() => {
                                let _ = this.update(cx, |this, cx| {
                                    if this.generation == generation {
                                        this.set_progress(op, Some(report));
                                        cx.notify();
                                    }
                                });
                            }
                        }
                    };
                    drop(stop);
                    match out {
                        Some(out) => Ok(out),
                        None => return,
                    }
                }
                Err(failure) => Err(failure),
            };
            let _ = this.update(cx, |this, cx| {
                this.finished_tasks.push(id);
                if this.generation == generation {
                    this.set_progress(op, None);
                    apply(this, result, cx);
                    cx.notify();
                } else if let Some((change, outcome)) = change {
                    let (tone, text) = outcome(&result);
                    this.banners.push_change(&change, tone, &text);
                    cx.notify();
                }
            });
        });
        match sent {
            Some(change) => {
                let task = banners::WriteTask::new(generation, change, task);
                self.write_tasks.insert(id, task);
            }
            None => {
                self.live_tasks.insert(id, task);
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn load_live(&mut self, cx: &mut Context<Self>) {
        let Some(binding) = self.chosen_binding() else {
            return;
        };
        self.next_generation();
        self.notice = None;
        let account = binding
            .username
            .clone()
            .unwrap_or(binding.account_id.clone());
        self.state.reset_for(Mode::Live { account });
        // Live snapshots can hold large definitions: compare off the UI
        // thread (see `compute_pending_diff`).
        self.state.defer_diff = true;
        self.state.set_inventory(Load::Loading);
        let account_id = binding.account_id.clone();
        self.live_account = Some(binding);
        cx.notify();
        self.with_token(
            Op::Plain,
            cx,
            async move |live, _progress| {
                let inventory = live.client().load_inventory(Utc::now()).await?;
                // Snapshots and run history this account kept before, so a
                // compare and older runs survive a restart.
                let stored = snapshot_store::default_dir()
                    .map(|dir| snapshot_store::load(&dir, &account_id))
                    .unwrap_or_default();
                let history = run_store::default_dir()
                    .map(|dir| run_store::load(&dir, &account_id))
                    .unwrap_or_default();
                // Copied here, off the UI thread, for the lineage builds.
                let items = Arc::new(inventory.items.clone());
                Ok::<_, ApiError>((inventory, items, stored, history))
            },
            |this, result, _cx| match result {
                Ok(Ok((inv, items, stored, history))) => {
                    this.state.selected = inv.items.first().map(|i| i.key.clone());
                    this.state.extend_snapshots(stored);
                    this.state.show_history(history, Utc::now());
                    this.state.set_inventory_shared(inv, items);
                }
                Ok(Err(e)) => this.state.set_inventory(Load::Failed(Failure::Api(e))),
                Err(f) => this.state.set_inventory(Load::Failed(f)),
            },
        );
    }

    #[cfg(target_arch = "wasm32")]
    pub(super) fn load_live(&mut self, cx: &mut Context<Self>) {
        self.next_generation();
        self.state.reset_for(Mode::Idle);
        self.state
            .set_inventory(Load::Failed(Failure::NotAvailableLive));
        cx.notify();
    }

    pub(super) fn load_definition_if_needed(&mut self, cx: &mut Context<Self>) {
        let Some(item) = self.state.selected_item().cloned() else {
            return;
        };
        if self.state.definitions.contains_key(&item.key) {
            return;
        }
        if documented_support(&item.item_type, Operation::ReadDefinition) == Support::NotSupported {
            self.state
                .set_definition(item.key.clone(), Load::Failed(Failure::NotSupported));
            return;
        }
        if !matches!(self.state.mode, Mode::Live { .. }) {
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.state.set_definition(item.key.clone(), Load::Loading);
            let key = item.key.clone();
            self.with_token(
                Op::Plain,
                cx,
                async move |live, _progress| {
                    let raw = live.client().get_definition(&key).await?;
                    Ok::<_, ApiError>(Arc::new(sqlly_fabric::definition::decode_definition(
                        &raw,
                        state::MAX_PART_BYTES,
                    )))
                },
                move |this, result, cx| {
                    let load = match result {
                        Ok(Ok(definition)) => Load::Ready(definition),
                        Ok(Err(e)) => Load::Failed(Failure::Api(e)),
                        Err(f) => Load::Failed(f),
                    };
                    this.state.set_definition(item.key.clone(), load);
                    this.rebuild_live_lineage(cx);
                },
            );
        }
        #[cfg(target_arch = "wasm32")]
        let _ = cx;
    }

    /// Writes the loaded account's live snapshots to disk in the
    /// background. A failed write only loses history, so it is not reported.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn save_snapshots(&self, cx: &mut Context<Self>) {
        let Some((binding, _)) = self.live_binding() else {
            return;
        };
        // No data folder on this computer: nothing is kept.
        let Some(dir) = snapshot_store::default_dir() else {
            return;
        };
        // Shared, not copied: the definitions' text is not duplicated here.
        let snapshots = self.state.snapshots.clone();
        cx.background_spawn(async move {
            let snapshots: Vec<Snapshot> = snapshots.iter().map(|s| Snapshot::clone(s)).collect();
            if let Err(e) = snapshot_store::save(&dir, &binding.account_id, &snapshots) {
                tracing::warn!("could not save Fabric snapshots: {e}");
            }
        })
        .detach();
    }

    /// Replaces the observed edges of each pipeline read, keeping the rest.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn merge_observed(
        &mut self,
        found: Vec<(ResourceKey, Vec<sqlly_fabric::lineage::DependencyEdge>)>,
    ) {
        for (pipeline, edges) in found {
            self.state
                .observed
                .retain(|e| e.from != pipeline && e.to != pipeline);
            self.state.observed.extend(edges);
        }
    }

    /// Builds lineage again from the loaded definitions and observed runs,
    /// on a background thread. A build of older data still running is
    /// dropped.
    pub(super) fn rebuild_live_lineage(&mut self, cx: &mut Context<Self>) {
        // Shared, not copied: a pointer to the items the load already set
        // aside for this.
        let Some(items) = self.state.share_items() else {
            return;
        };
        let definitions = state::loaded_definitions(&self.state.definitions);
        let observed = self.state.observed.clone();
        let generation = self.generation;
        let build = cx.background_spawn(async move {
            state::build_lineage_from(&items, &definitions, observed, Utc::now())
        });
        self.lineage_task = Some(cx.spawn(async move |this, cx| {
            let graph = build.await;
            let _ = this.update(cx, |this, cx| {
                if this.generation == generation {
                    this.state.lineage = graph;
                    cx.notify();
                }
            });
        }));
    }

    /// Computes the chosen snapshot pair's comparison on a background
    /// thread when live data left it pending (see `StudioState::defer_diff`).
    pub(super) fn compute_pending_diff(&mut self, cx: &mut Context<Self>) {
        let Some(job) = self.state.diff_job() else {
            return;
        };
        if self
            .diff_task
            .as_ref()
            .is_some_and(|(rev, _)| *rev == job.rev)
        {
            return;
        }
        let rev = job.rev;
        let generation = self.generation;
        let compare = cx.background_spawn(async move { job.run() });
        let task = cx.spawn(async move |this, cx| {
            let diff = compare.await;
            let _ = this.update(cx, |this, cx| {
                if this.generation == generation && this.state.apply_diff(rev, diff) {
                    cx.notify();
                }
            });
        });
        self.diff_task = Some((rev, task));
    }

    /// Captures the selected item's workspace: metadata for every listed item
    /// plus definitions for supported items, up to the capture budget.
    pub(super) fn capture_snapshot(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.state.mode, Mode::Live { .. }) || self.state.capture.is_loading() {
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let Some(inv) = self.state.inventory.ready() else {
                return;
            };
            let Some(ws) = self
                .state
                .selected
                .as_ref()
                .and_then(|k| inv.workspace(&k.workspace_id))
                .cloned()
            else {
                return;
            };
            self.state.capture = Load::Loading;
            self.state.progress.capture = None;
            cx.notify();
            self.with_token(
                Op::Capture,
                cx,
                async move |live, progress| {
                    use sqlly_fabric::snapshot::{DefinitionStatus, build_snapshot, snapshot_item};
                    let client = live.client();
                    // List the workspace again rather than reuse the loaded inventory: an item
                    // deleted or renamed since Load workspaces would otherwise be captured under
                    // its old name, or as a failed read instead of being absent.
                    let listing = client.list_items(&ws.id).await?;
                    let (items, complete) = (listing.items, listing.complete);
                    let wanted: Vec<ResourceKey> = items
                        .iter()
                        .filter(|i| {
                            documented_support(&i.item_type, Operation::ReadDefinition)
                                == Support::Supported
                        })
                        .take(CAPTURE_ITEM_BUDGET)
                        .map(|i| i.key.clone())
                        .collect();
                    let total = wanted.len();
                    progress.set(0, total);
                    let mut done = 0;
                    let mut read: std::collections::BTreeMap<ResourceKey, Result<_, ApiError>> =
                        client
                            .get_definitions(&wanted, DEFINITION_CONCURRENCY, |_, _| {
                                done += 1;
                                progress.set(done, total);
                            })
                            .await
                            .into_iter()
                            .collect();
                    if let Some(e @ ApiError::Throttled { .. }) =
                        read.values().find_map(|r| r.as_ref().err()).cloned()
                    {
                        return Err(e);
                    }
                    let mut out = Vec::new();
                    let mut omissions = Vec::new();
                    for item in &items {
                        let supported =
                            documented_support(&item.item_type, Operation::ReadDefinition)
                                == Support::Supported;
                        if !supported {
                            out.push(snapshot_item(item, DefinitionStatus::NotSupported, None));
                            continue;
                        }
                        let Some(result) = read.remove(&item.key) else {
                            out.push(snapshot_item(item, DefinitionStatus::NotRequested, None));
                            omissions.push(item.display_name.clone());
                            continue;
                        };
                        match result {
                            Ok(raw) => {
                                let dec = sqlly_fabric::definition::decode_definition(
                                    &raw,
                                    state::MAX_PART_BYTES,
                                );
                                out.push(snapshot_item(
                                    item,
                                    DefinitionStatus::Captured,
                                    Some(&dec),
                                ));
                            }
                            Err(ApiError::Forbidden { message, .. }) => out.push(snapshot_item(
                                item,
                                DefinitionStatus::Denied(message),
                                None,
                            )),
                            Err(ApiError::Unsupported { .. }) => {
                                out.push(snapshot_item(item, DefinitionStatus::NotSupported, None))
                            }
                            Err(e) => out.push(snapshot_item(
                                item,
                                DefinitionStatus::Failed(format!("{e:?}")),
                                None,
                            )),
                        }
                    }
                    let now = Utc::now();
                    Ok::<_, ApiError>(build_snapshot(
                        now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                        now,
                        ws.id.clone(),
                        ws.display_name.clone(),
                        out,
                        complete && omissions.is_empty(),
                        omissions,
                        FactSource::FabricRest,
                    ))
                },
                |this, result, cx| match result {
                    Ok(Ok(snap)) => {
                        this.state.capture = Load::NotLoaded;
                        this.state.push_snapshot(snap);
                        this.save_snapshots(cx);
                    }
                    Ok(Err(e)) => this.state.capture = Load::Failed(Failure::Api(e)),
                    Err(f) => this.state.capture = Load::Failed(f),
                },
            );
        }
        #[cfg(target_arch = "wasm32")]
        let _ = cx;
    }

    /// Reads the definitions of the selected item's workspace that lineage
    /// has not inspected (up to [`LINEAGE_LOAD_BUDGET`]), then rebuilds the
    /// graph. Live only; throttling stops the sweep and leaves the rest
    /// loadable.
    pub(super) fn load_lineage_definitions(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.state.mode, Mode::Live { .. }) {
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            if self.live_binding().is_none() {
                return;
            }
            let Some(ws) = self.state.selected.as_ref().map(|k| k.workspace_id.clone()) else {
                return;
            };
            let keys: Vec<ResourceKey> = self
                .state
                .lineage_loadable(&ws)
                .into_iter()
                .take(LINEAGE_LOAD_BUDGET)
                .collect();
            if keys.is_empty() {
                return;
            }
            for key in &keys {
                self.state.set_definition(key.clone(), Load::Loading);
            }
            self.state.progress.lineage = Some((0, keys.len()));
            cx.notify();
            let fetch = keys.clone();
            let items: Vec<Item> = self
                .state
                .inventory
                .ready()
                .map(|inv| inv.items_in(&ws).cloned().collect())
                .unwrap_or_default();
            self.with_token(
                Op::Lineage,
                cx,
                async move |live, progress| {
                    let client = live.client();
                    let total = fetch.len();
                    let mut done = 0;
                    // Decoded here, off the UI thread.
                    let out: Vec<_> = client
                        .get_definitions(&fetch, DEFINITION_CONCURRENCY, |_, _| {
                            done += 1;
                            progress.set(done, total);
                        })
                        .await
                        .into_iter()
                        .map(|(key, read)| {
                            let decoded = read.map(|raw| {
                                Arc::new(sqlly_fabric::definition::decode_definition(
                                    &raw,
                                    state::MAX_PART_BYTES,
                                ))
                            });
                            (key, decoded)
                        })
                        .collect();
                    // Pipeline runs show links a definition cannot: what a
                    // run actually touched.
                    let pipelines: Vec<&Item> = items
                        .iter()
                        .filter(|i| i.item_type == ItemType::DataPipeline)
                        .take(OBSERVED_RUN_BUDGET)
                        .collect();
                    let mut runs = Vec::new();
                    for p in pipelines {
                        match client.list_job_instances(&p.key).await {
                            Ok(listing) => runs.extend(listing.items),
                            Err(ApiError::Throttled { .. }) => break,
                            Err(_) => {}
                        }
                    }
                    let observed = observed_lineage(&client, &items, &runs).await;
                    Ok::<_, ApiError>((out, observed))
                },
                move |this, result, cx| {
                    match result {
                        Ok(Ok((results, observed))) => {
                            this.merge_observed(observed);
                            for (key, r) in results {
                                let load = match r {
                                    Ok(definition) => Load::Ready(definition),
                                    Err(e) => Load::Failed(Failure::Api(e)),
                                };
                                this.state.set_definition(key, load);
                            }
                        }
                        Ok(Err(e)) => {
                            for key in &keys {
                                this.state.set_definition(
                                    key.clone(),
                                    Load::Failed(Failure::Api(e.clone())),
                                );
                            }
                        }
                        Err(f) => {
                            for key in &keys {
                                this.state
                                    .set_definition(key.clone(), Load::Failed(f.clone()));
                            }
                        }
                    }
                    // Anything a throttled sweep never reached is loadable
                    // again.
                    for key in &keys {
                        if matches!(this.state.definitions.get(key), Some(Load::Loading)) {
                            this.state.remove_definition(key);
                        }
                    }
                    this.rebuild_live_lineage(cx);
                },
            );
        }
        #[cfg(target_arch = "wasm32")]
        let _ = cx;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn binding(id: &str) -> sqlly_core::EntraAccountBinding {
        sqlly_core::EntraAccountBinding {
            account_id: id.into(),
            tenant_id: "t".into(),
            username: None,
        }
    }

    #[test]
    fn the_account_dropdown_follows_its_account_not_its_position() {
        let before = [binding("a"), binding("b"), binding("c")];
        // "b" was chosen; "a" is removed, so "b" is now first.
        let after = [binding("b"), binding("c")];
        assert_eq!(kept_account(&before, Some(1), &after), Some(0));
        // A new account in front does not take the choice.
        let after = [binding("z"), binding("a"), binding("b")];
        assert_eq!(kept_account(&before, Some(1), &after), Some(2));
        // The chosen account is gone: the first one, or none.
        assert_eq!(kept_account(&before, Some(1), &[binding("a")]), Some(0));
        assert_eq!(kept_account(&before, Some(1), &[]), None);
        assert_eq!(kept_account(&[], None, &after), Some(0));
    }

    #[test]
    fn choosing_another_account_is_a_switch_only_with_live_data_on_show() {
        assert_eq!(account_switch(None, Some("a")), AccountSwitch::Same);
        assert_eq!(account_switch(None, None), AccountSwitch::Same);
        assert_eq!(account_switch(Some("a"), Some("a")), AccountSwitch::Same);
        assert_eq!(account_switch(Some("a"), Some("b")), AccountSwitch::Reload);
        assert_eq!(account_switch(Some("a"), None), AccountSwitch::Drop);
    }

    #[test]
    fn progress_reports_reach_the_receiver_and_a_closed_one_is_ignored() {
        let (progress, mut reports) = Progress::channel();
        progress.set(1, 3);
        progress.set(2, 3);
        assert_eq!(reports.try_recv().ok(), Some((1, 3)));
        assert_eq!(reports.try_recv().ok(), Some((2, 3)));
        drop(reports);
        // Nobody is listening any more: reporting must not panic.
        progress.set(3, 3);
    }
}
