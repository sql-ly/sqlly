//! Where a tab belongs, and that nothing it runs goes anywhere else: an
//! agent's request or a sign-in still on its way can leave the window on
//! another connection than the tab in front names.

use std::cell::RefCell;
use std::rc::{Rc, Weak};

use super::execute::ExecuteOrigin;
use super::held_run::HeldRun;
use super::pending_dialogs::PendingMutationReview;
use super::*;
use crate::tabs::TabConnectionTarget;

/// A run that waits until its tab's own connection is back.
pub(super) struct WaitsForOwnConnection {
    held: HeldRun,
    tab_id: String,
    own: TabConnectionTarget,
    without_rollback: bool,
    origin: ExecuteOrigin,
    text: TextToRun,
    statement_offset: Option<usize>,
    statement_selection: Option<(String, usize)>,
}

/// What a run takes its statement from. Changed since, it may be another one.
#[derive(PartialEq)]
struct TextToRun {
    text: String,
    revision: u64,
    selection: Option<std::ops::Range<usize>>,
    cursor: usize,
    params: Vec<(String, String)>,
}

pub(super) type RunSlot = Rc<RefCell<Option<WaitsForOwnConnection>>>;

/// The connection that is being opened for a tab, because the tab was selected
/// or the person chose it there. The slot lives as long as that attempt.
pub(super) struct ReturningTab {
    tab_id: String,
    target: TabConnectionTarget,
    saved: Option<SavedAs>,
    slot: Weak<RefCell<Option<WaitsForOwnConnection>>>,
    /// Run was pressed while the window still showed another place.
    run_pressed: bool,
}

/// Run connected this tab and ran nothing. The person reads so until the next
/// run.
pub(super) struct ConnectedByRun {
    tab_id: String,
    /// A second press meanwhile was made before anyone could read it.
    pause: Option<gpui::Task<()>>,
    /// The place that the note names, while it is shown.
    note: Option<TabConnectionTarget>,
}

const PAUSE_AFTER_CONNECTING: std::time::Duration = std::time::Duration::from_secs(1);

/// The note in the corner that nothing was run.
struct NothingWasRun;

/// Where a saved connection leads and what it allows. Its name may change.
#[derive(PartialEq)]
pub(super) struct SavedAs {
    server: LeadsTo,
    database: Option<String>,
    rules: Rules,
}

impl SavedAs {
    /// `None` for a connection that is not saved.
    pub(super) fn now(id: uuid::Uuid) -> Option<Self> {
        let saved = crate::connection::ConnectionStore::global().get(id)?;
        Some(Self::of(&saved))
    }

    fn of(profile: &ConnectionProfile) -> Self {
        Self {
            server: saved_way(profile),
            database: TabConnectionTarget::of(profile).database,
            rules: rules_of(profile),
        }
    }
}

type Rules = (
    crate::mutation_review::SafetyFeatures,
    bool,
    sqlly_core::connection::MaskingOverrides,
);

fn rules_of(profile: &ConnectionProfile) -> Rules {
    let store = crate::connection::ConnectionStore::global();
    (
        crate::mutation_review::SafetyFeatures::effective_for_profile(profile, store),
        profile.enforces_read_only(),
        profile.masking.clone(),
    )
}

/// Whether this copy of a saved connection leads elsewhere than the saved one,
/// or lacks a rule that it has.
fn is_outdated(profile: &ConnectionProfile) -> bool {
    let Some(saved) = saved_for(profile) else {
        return false;
    };
    let (safety, read_only, masking) = rules_of(profile);
    let (saved_safety, saved_read_only, saved_masking) = rules_of(&saved);
    let flags = |safety: &crate::mutation_review::SafetyFeatures| {
        [
            safety.use_outer_transaction_rollback_scope,
            safety.only_allow_select,
            safety.is_production,
            safety.use_confirmation_dialog,
            safety.require_ai_review_for_data_changes,
            safety.require_approved_changes,
        ]
    };
    let lacks = flags(&saved_safety)
        .into_iter()
        .zip(flags(&safety))
        .any(|(saved, copy)| saved && !copy);
    lacks
        || saved_read_only && !read_only
        || saved_masking != masking
        || saved_way(&saved) != saved_way(profile)
        || saved.environment != profile.environment
}

/// The saved connection of `profile`, with the role and warehouse picked in
/// this window: the toolbar of another one saves its own with the connection.
/// Another server, login or environment comes with the role saved for it.
fn saved_for(profile: &ConnectionProfile) -> Option<ConnectionProfile> {
    let mut saved = crate::connection::ConnectionStore::global().get(profile.id.0)?;
    keep_picks(&mut saved, profile);
    Some(saved)
}

/// Whether the saved connection of `profile` has another server or login by
/// now, so that nothing given for the saved one reaches `profile`.
pub(super) fn is_saved_for_elsewhere(profile: &ConnectionProfile) -> bool {
    saved_for(profile).is_some_and(|saved| saved_way(&saved) != saved_way(profile))
}

/// Whether this copy names a saved tunnel without the hops it was made with,
/// so that nobody can say whether the tunnel was edited since.
fn lacks_its_tunnel(profile: &ConnectionProfile) -> bool {
    let mut now = profile.clone();
    profile.tunnel_profile.is_some()
        && profile.inline_transport().is_empty()
        && crate::connection::ConnectionStore::resolve_tunnel_profile(&mut now).is_ok()
        && !now.inline_transport().is_empty()
}

/// Gives `profile` what was picked in the toolbar for `from`, if both lead to
/// the same server with the same login, in the same environment.
fn keep_picks(profile: &mut ConnectionProfile, from: &ConnectionProfile) {
    let mut picked = profile.clone();
    copy_picks(&mut picked, from);
    let is_production = |profile| rules_of(profile).0.is_production;
    if saved_way(&picked) == saved_way(from)
        && picked.environment == from.environment
        && is_production(&picked) == is_production(from)
    {
        *profile = picked;
    }
}

fn copy_picks(profile: &mut ConnectionProfile, from: &ConnectionProfile) {
    use sqlly_core::WarehouseSettings::{BigQuery, Databricks, Snowflake};
    match (&mut profile.warehouse, &from.warehouse) {
        (Some(Snowflake(to)), Some(Snowflake(own))) => {
            to.role.clone_from(&own.role);
            to.warehouse.clone_from(&own.warehouse);
        }
        (Some(Databricks(to)), Some(Databricks(own))) => {
            to.warehouse_id.clone_from(&own.warehouse_id);
        }
        (Some(BigQuery(to)), Some(BigQuery(own))) => to.use_query_cache = own.use_query_cache,
        (to @ None, own) => to.clone_from(own),
        _ => {}
    }
}

/// What was picked in the toolbar since `before` stays, on the same server.
pub(super) fn keep_later_picks(
    profile: &mut ConnectionProfile,
    before: &ConnectionProfile,
    now: &ConnectionProfile,
) {
    if before.warehouse != now.warehouse {
        keep_picks(profile, now);
    }
}

/// `profile` without what the toolbar of any window can pick.
pub(super) fn without_picks(profile: &ConnectionProfile) -> ConnectionProfile {
    use sqlly_core::WarehouseSettings::{BigQuery, Databricks, Snowflake};
    let mut profile = profile.clone();
    match &mut profile.warehouse {
        Some(Snowflake(own)) => {
            own.role = None;
            own.warehouse = None;
        }
        Some(Databricks(own)) => own.warehouse_id.clear(),
        Some(BigQuery(own)) => own.use_query_cache = None,
        _ => {}
    }
    profile
}

/// [`server_of`] for telling whether settings were changed.
pub(crate) fn saved_way(profile: &ConnectionProfile) -> LeadsTo {
    server_of(&without_picks(profile))
}

/// Whether two copies of a connection differ in nothing but their last test
/// and their tokens.
pub(crate) fn same_settings(one: &ConnectionProfile, other: &ConnectionProfile) -> bool {
    let mut one = one.clone();
    one.status = other.status.clone();
    one.runtime_entra_access_token = other.runtime_entra_access_token.clone();
    one.runtime_cloud_iam_token = other.runtime_cloud_iam_token.clone();
    one.runtime_database_user = other.runtime_database_user.clone();
    one == *other
}

/// `profile` with the saved settings if it is an old copy. The database that
/// was picked stays, and so does a rule that only the copy has.
pub(super) fn as_saved_now(profile: ConnectionProfile) -> ConnectionProfile {
    let Some(mut saved) = saved_for(&profile).filter(|_| is_outdated(&profile)) else {
        return profile;
    };
    if profile.database.as_deref().is_some_and(|d| !d.is_empty()) {
        saved.database = profile.database;
    }
    saved.block_all_but_select |= profile.block_all_but_select;
    saved.enforce_read_only |= profile.enforce_read_only;
    saved.require_approved_changes |= profile.require_approved_changes;
    saved.auto_wrap_rollback |= profile.auto_wrap_rollback;
    saved
}

impl TabConnectionTarget {
    pub(super) fn of(profile: &ConnectionProfile) -> Self {
        Self {
            profile_id: profile.id.0,
            database: profile.database.clone().filter(|d| !d.is_empty()),
        }
    }
}

/// What a question was asked for. Until it is answered, an agent, a sign-in
/// or changed settings can lead the window elsewhere.
#[derive(Clone, PartialEq)]
pub(crate) struct AskedFor {
    target: TabConnectionTarget,
    server: LeadsTo,
    address: String,
}

impl AskedFor {
    pub(super) fn of(profile: &ConnectionProfile) -> Self {
        Self {
            target: TabConnectionTarget::of(profile),
            server: server_of(profile),
            address: address(profile),
        }
    }

    pub(super) fn connection(&self) -> uuid::Uuid {
        self.target.profile_id
    }
}

/// The place that SQL of the AI panel was written for.
#[derive(Clone)]
pub(super) struct WrittenFor {
    place: AskedFor,
    name: String,
}

impl WrittenFor {
    pub(super) fn of(profile: &ConnectionProfile) -> Self {
        Self {
            place: AskedFor::of(profile),
            name: place(&profile.name, profile.database.as_deref()),
        }
    }
}

/// `profile` for saving rows, with the rules that its connection itself has by
/// now, or why it can't be saved there any more.
pub(super) fn rules_for_rows(profile: &ConnectionProfile) -> Result<ConnectionProfile, String> {
    let store = crate::connection::ConnectionStore::global();
    if let Some(mut now) = store.current(profile) {
        now.block_all_but_select |= profile.block_all_but_select;
        now.require_approved_changes |= profile.require_approved_changes;
        now.auto_wrap_rollback |= profile.auto_wrap_rollback;
        return Ok(now);
    }
    let Some(mut saved) = saved_for(profile) else {
        return Err(crate::localization::format(
            "report_servers.usage.connection_gone",
            &[("name", &profile.name)],
        ));
    };
    crate::connection::ConnectionStore::resolve_tunnel_profile(&mut saved)?;
    let to = |p: &ConnectionProfile| {
        let place = place(&p.name, p.database.as_deref());
        format!("{place} ({})", address(p))
    };
    Err(crate::localization::format(
        "shell.execute.rows_from_other_connection",
        &[("tab", &to(profile)), ("window", &to(&saved))],
    ))
}

/// Why a row that was opened for editing on `profile` is not saved.
pub(crate) fn why_a_row_is_not_saved(profile: &ConnectionProfile) -> Option<String> {
    let mut now = match rules_for_rows(profile) {
        Ok(now) => now,
        Err(reason) => return Some(reason),
    };
    let inherited = rules_of(&now).0;
    now.block_all_but_select |= inherited.only_allow_select;
    now.require_approved_changes |= inherited.require_approved_changes;
    now.auto_wrap_rollback |= inherited.use_outer_transaction_rollback_scope;
    crate::row_edit_gate::effective_connection_block_reason(Some(&now))
}

pub(crate) fn asks_before_saving_a_row(profile: &ConnectionProfile) -> bool {
    let saved = saved_for(profile);
    profile.confirm_data_changes
        || rules_of(saved.as_ref().unwrap_or(profile))
            .0
            .use_confirmation_dialog
}

/// Where a connection leads and who it signs in as. Without a saved tunnel
/// that is gone, or was changed since, nobody can say: that is never the same
/// as another one, not even as another one of that kind.
#[derive(Clone)]
pub(crate) struct LeadsTo(Option<String>);

impl PartialEq for LeadsTo {
    fn eq(&self, other: &Self) -> bool {
        self.0.is_some() && self.0 == other.0
    }
}

fn server_of(profile: &ConnectionProfile) -> LeadsTo {
    let way = profile.inline_transport();
    let mut now = profile.clone();
    let known = crate::connection::ConnectionStore::resolve_tunnel_profile(&mut now).is_ok()
        && (way.is_empty() || crate::connection::same_hops(&way, &now.inline_transport()));
    LeadsTo(
        known
            .then(|| crate::connection::server_and_login(profile))
            .flatten(),
    )
}

fn address(profile: &ConnectionProfile) -> String {
    match profile.authentication.username().filter(|u| !u.is_empty()) {
        Some(user) => format!("{user}@{}", profile.server),
        None => profile.server.clone(),
    }
}

/// Whether a tab that belongs to `from` can run on `active`: the same database
/// on the same server with the same login, whatever the connections are called.
/// A tab without a database is also right in the one saved with its connection.
fn same_place(from: &ConnectionProfile, active: &ConnectionProfile) -> bool {
    let database = TabConnectionTarget::of(from).database;
    let database = database.or_else(|| saved_database(from.id.0));
    database == TabConnectionTarget::of(active).database && server_of(from) == server_of(active)
}

/// Whether two sets of rows, or the window, are in the same place. Without a
/// database the server decides which one it is, and that is no other one's,
/// not even that of the same connection after it was given one.
fn same_for_rows(from: &ConnectionProfile, now: &ConnectionProfile) -> bool {
    TabConnectionTarget::of(from).database == TabConnectionTarget::of(now).database
        && server_of(from) == server_of(now)
}

fn place(name: &str, database: Option<&str>) -> String {
    match database.filter(|d| !d.is_empty()) {
        Some(database) => format!("{name} / {database}"),
        None => name.to_string(),
    }
}

/// [`place`] of a message in the AI panel.
pub(crate) fn name_of(written_on: &crate::ai_conversations::WrittenPlace) -> String {
    let name = written_on.profile().map_or_else(
        || crate::localization::text("shell.connections.server_fallback"),
        |profile| profile.name,
    );
    place(&name, written_on.database.as_deref())
}

/// [`place`] of a connection as it is used.
pub(crate) fn place_on(profile: &ConnectionProfile) -> String {
    place(&profile.name, profile.database.as_deref())
}

/// `pin` names the connection and database that `active` is on. A pin without
/// a database is also right about the one saved with the connection.
fn is_on(pin: &TabConnectionTarget, active: &ConnectionProfile) -> bool {
    let now = TabConnectionTarget::of(active);
    pin.profile_id == now.profile_id
        && (pin.database == now.database
            || pin.database.is_none() && now.database == saved_database(pin.profile_id))
}

/// Why edits of rows from `now` can't be saved together with the ones staged
/// in `staged`.
pub(crate) fn why_not_staged_together(
    staged: Option<&ConnectionProfile>,
    now: Option<&ConnectionProfile>,
) -> Option<String> {
    match (staged, now) {
        (None, None) => None,
        (Some(staged), Some(now)) if same_for_rows(staged, now) => None,
        (Some(staged), _) if is_deleted(staged) => Some(staged_on_deleted(staged)),
        (Some(staged), Some(now)) => Some(staged_elsewhere(staged, now)),
        _ => Some(crate::localization::text(
            "shell.execute.rows_of_earlier_run",
        )),
    }
}

fn is_deleted(profile: &ConnectionProfile) -> bool {
    let store = crate::connection::ConnectionStore::global();
    store.current(profile).is_none() && store.get(profile.id.0).is_none()
}

fn staged_on_deleted(staged: &ConnectionProfile) -> String {
    let tab = place(&staged.name, staged.database.as_deref());
    crate::localization::format("shell.staged_save.connection_deleted", &[("tab", &tab)])
}

fn staged_elsewhere(staged: &ConnectionProfile, now: &ConnectionProfile) -> String {
    let name = saved_for(staged).map_or_else(|| staged.name.clone(), |saved| saved.name);
    let mut tab = place(&name, staged.database.as_deref());
    let mut window = place(&now.name, now.database.as_deref());
    for detail in [address, role] {
        if tab == window {
            tab = format!("{tab} ({})", detail(staged));
            window = format!("{window} ({})", detail(now));
        }
    }
    crate::localization::format(
        "shell.staged_save.made_elsewhere",
        &[("tab", &tab), ("window", &window)],
    )
}

fn role(profile: &ConnectionProfile) -> String {
    match &profile.warehouse {
        Some(sqlly_core::WarehouseSettings::Snowflake(own)) => own.role.clone(),
        _ => None,
    }
    .unwrap_or_default()
}

/// Why nobody can say which database the rows in `results` are from.
pub(super) fn why_rows_have_no_place(results: &Entity<ResultsView>, cx: &App) -> Option<String> {
    let view = results.read(cx);
    let key = if view.rows_came_from().is_none() {
        "shell.execute.rows_of_earlier_run"
    } else if view.rows_read_before_use() {
        "shell.execute.rows_read_before_use"
    } else if view.names_may_differ() {
        "shell.execute.rows_of_session_names"
    } else {
        return None;
    };
    Some(crate::localization::text(key))
}

fn saved_database(id: uuid::Uuid) -> Option<String> {
    let saved = crate::connection::ConnectionStore::global().get(id)?;
    TabConnectionTarget::of(&saved).database
}

impl AppView {
    /// The tab in front gets the connection to `target`: a run started
    /// meanwhile finds the slot and waits in it. One that already signs in
    /// for the tab stays the one to wait for.
    pub(super) fn begin_return_of_tab(&mut self, target: TabConnectionTarget) -> RunSlot {
        let slot = RunSlot::default();
        let returning = &mut self.returning_tabs;
        returning.retain(|returning| returning.slot.strong_count() > 0);
        if let Some(tab) = self.tabs.get(self.active_tab)
            && !returning.iter().any(|returning| returning.tab_id == tab.id)
        {
            returning.push(ReturningTab {
                tab_id: tab.id.clone(),
                saved: SavedAs::now(target.profile_id),
                target,
                slot: Rc::downgrade(&slot),
                run_pressed: false,
            });
        }
        slot
    }

    /// The connection of this tab was chosen or changed: sign-ins asked for
    /// earlier do not count any more, and a run waiting for one is dropped.
    pub(super) fn connection_changed(&mut self, tab_idx: usize, cx: &mut Context<Self>) {
        self.connections_asked += 1;
        let Some(tab) = self.tabs.get_mut(tab_idx) else {
            return;
        };
        tab.asked_connection = self.connections_asked;
        tab.changed_connection = self.connections_asked;
        let ended: Vec<_> = self
            .returning_tabs
            .extract_if(.., |returning| returning.tab_id == tab.id)
            .filter_map(|returning| Some((returning.run_pressed, returning.slot.upgrade()?)))
            .collect();
        if ended.iter().any(|(run_pressed, _)| *run_pressed) {
            self.say_connection_changed(cx);
        }
        let runs: Vec<_> = ended.iter().filter_map(|(_, slot)| slot.take()).collect();
        for run in runs {
            self.go_on(run.held, cx, |app, cx| app.say_connection_changed(cx));
        }
    }

    /// Which choice of a connection the tab is on, in which workspace.
    pub(super) fn connection_choice(&self, tab_idx: usize) -> Option<(u64, u64)> {
        let tab = self.tabs.get(tab_idx)?;
        Some((self.workspace_asks_from, tab.changed_connection))
    }

    /// The tabs of this workspace give way to those of another, which get the
    /// same ids: nothing that was asked for in the old ones counts any more.
    pub(super) fn forget_connections_asked(&mut self, cx: &mut Context<Self>) {
        // First, so that an agent's question is answered as declined.
        if self.pending.mutation_review.is_some() {
            self.cancel_mutation(cx);
        }
        for tab_idx in 0..self.tabs.len() {
            self.connection_changed(tab_idx, cx);
            let stopped = self.tabs[tab_idx].stop_waiting_runs(|_| true);
            let tab = &self.tabs[tab_idx];
            let results = tab.results.clone();
            #[cfg(not(target_arch = "wasm32"))]
            let tab_id = tab.id.clone();
            #[cfg(not(target_arch = "wasm32"))]
            if stopped {
                self.mcp_write_not_sent(
                    &tab_id,
                    "SQLly did not send the change. Another workspace was opened.",
                );
            }
            #[cfg(target_arch = "wasm32")]
            let _ = stopped;
            // The agent still gets the outcome of its running write.
            #[cfg(not(target_arch = "wasm32"))]
            let reports = self
                .mcp_pending_write
                .as_ref()
                .is_some_and(|write| write.tab_id.as_ref() == Some(&tab_id));
            #[cfg(target_arch = "wasm32")]
            let reports = false;
            if !reports {
                results.update(cx, |results, _| results.supersede_run());
            }
        }
        self.pending.staged_save = None;
        self.pending.resume_confirmation = None;
        self.pending.transaction_close = None;
        self.forget_refused_run();
        self.returning_tabs.clear();
        self.connections_asked += 1;
        self.workspace_asks_from = self.connections_asked;
    }

    /// Disconnected or deleted, for every tab that is on it or signs in to it.
    pub(super) fn connection_ended(&mut self, id: uuid::Uuid, cx: &mut Context<Self>) {
        let windows = self.active_profile.as_ref().map(|p| p.id.0) == Some(id);
        for tab_idx in 0..self.tabs.len() {
            let tab = &self.tabs[tab_idx];
            let on_it = match &tab.connection_target {
                Some(pin) => pin.profile_id == id,
                None => windows,
            };
            let signs_in = self
                .returning_tabs
                .iter()
                .any(|returning| returning.tab_id == tab.id && returning.target.profile_id == id);
            if on_it || signs_in {
                self.connection_changed(tab_idx, cx);
            }
        }
        self.production_unlocks.end(id);
        self.connections_asked += 1;
        self.connections_ended.insert(id, self.connections_asked);
    }

    /// New settings of a connection, already in the store. A new name alone
    /// changes nothing for its tabs.
    pub(super) fn settings_changed(&mut self, saved: &ConnectionProfile, cx: &mut Context<Self>) {
        let id = saved.id.0;
        let now = SavedAs::of(saved);
        let active = self.active_profile.as_ref().filter(|p| p.id == saved.id);
        let window_changes = active.is_some_and(|active| {
            now.server != saved_way(active)
                || now.rules != rules_of(active)
                || (now.database.is_some()
                    && now.database != TabConnectionTarget::of(active).database)
        });
        for tab_idx in 0..self.tabs.len() {
            let tab = &self.tabs[tab_idx];
            let on_it = match &tab.connection_target {
                Some(pin) => pin.profile_id == id,
                None => true,
            };
            let signs_in = self.returning_tabs.iter().any(|returning| {
                returning.tab_id == tab.id
                    && returning.target.profile_id == id
                    && returning.saved.as_ref().is_some_and(|then| *then != now)
            });
            if window_changes && on_it || signs_in {
                self.connection_changed(tab_idx, cx);
            }
        }
    }

    /// Whether the connection in `made_for` has another server or login by
    /// now. What a dialog, a page or the explorer made for the old one does
    /// not go to the new one.
    pub(super) fn refuses_other_server(
        &mut self,
        made_for: &ConnectionProfile,
        cx: &mut Context<Self>,
    ) -> bool {
        if !is_saved_for_elsewhere(made_for) && !lacks_its_tunnel(made_for) {
            return false;
        }
        self.say_made_for_other_server(&made_for.name, cx);
        true
    }

    /// A script of a page, in a tab pinned to the connection it was made on.
    pub(super) fn open_page_script(
        &mut self,
        profile: &ConnectionProfile,
        title: &str,
        text: &str,
        cx: &mut Context<Self>,
    ) {
        if self.refuses_other_server(profile, cx) {
            return;
        }
        self.new_tab(cx, Some(text.to_string()));
        // Pinned to the surface's connection and idle until Run.
        if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            tab.name = title.to_string();
            tab.auto_named = false;
            tab.connection_target = Some(crate::tabs::TabConnectionTarget {
                profile_id: profile.id.0,
                database: profile.database.clone().filter(|d| !d.is_empty()),
            });
            tab.restored_connection_inert = true;
            let engine = profile.database_type;
            tab.editor
                .clone()
                .update(cx, |e, cx| e.set_database_type(engine, cx));
        }
        cx.notify();
    }

    /// [`Self::refuses_other_server`] for what the explorer lists. It can be
    /// older than an edit made elsewhere.
    pub(super) fn refuses_old_listing(
        &mut self,
        server_id: Option<uuid::Uuid>,
        cx: &mut Context<Self>,
    ) -> bool {
        let store = crate::connection::ConnectionStore::global();
        let Some(saved) = server_id.and_then(|id| store.get(id)) else {
            return false;
        };
        let now = saved_way(&store.with_its_tunnel(saved.clone()));
        let Some(listed) = self.sidebar.read(cx).listed(saved.id.0, cx) else {
            return false;
        };
        // Without its tunnel it leads nowhere, before and after a refresh.
        if saved_way(&listed) == now || now.0.is_none() {
            return false;
        }
        self.say_made_for_other_server(&saved.name, cx);
        true
    }

    fn say_made_for_other_server(&mut self, name: &str, cx: &mut Context<Self>) {
        let text = crate::localization::format(
            "shell.execute.made_for_other_server",
            &[("connection", name)],
        );
        self.refresh_explorer_after_run = false;
        // Only for the Close that the dialog sent along with its script.
        self.keeps_dialog = true;
        let app = cx.weak_entity();
        cx.defer(move |cx| {
            app.update(cx, |app, _| app.keeps_dialog = false).ok();
        });
        self.sidebar.update(cx, |s, cx| s.refresh_connections(cx));
        self.say_in_corner(text.clone(), cx);
        self.set_status(StatusLevel::Error, text);
        cx.notify();
    }

    pub(super) fn say_connection_changed(&mut self, cx: &mut Context<Self>) {
        let text = crate::localization::text("shell.execute.connection_changed_before_run");
        self.say_in_corner(text.clone(), cx);
        self.set_status(StatusLevel::Info, text);
        cx.notify();
    }

    /// That attempt is over; `counts` says whether the tab got its connection.
    pub(super) fn end_return_of_tab(
        &mut self,
        slot: RunSlot,
        counts: bool,
        cx: &mut Context<Self>,
    ) {
        let ended = Rc::downgrade(&slot);
        let pressed: Vec<_> = self
            .returning_tabs
            .extract_if(.., |returning| returning.slot.ptr_eq(&ended))
            .filter(|returning| returning.run_pressed)
            .collect();
        for returning in pressed {
            if counts {
                self.say_run_only_connected(&returning.tab_id, cx);
            } else {
                self.say_connection_changed(cx);
            }
        }
        let Some(run) = slot.take() else {
            return;
        };
        let WaitsForOwnConnection {
            held,
            tab_id,
            own,
            without_rollback,
            origin,
            text,
            statement_offset,
            statement_selection,
        } = run;
        self.go_on(held, cx, move |app, cx| {
            if !counts {
                app.say_connection_changed(cx);
                return;
            }
            let Some(tab_idx) = app.tab_index_by_id(&tab_id) else {
                return;
            };
            let still_its_own = app.tabs[tab_idx]
                .connection_target
                .as_ref()
                .is_some_and(|pin| {
                    pin.profile_id == own.profile_id
                        && (own.database.is_none() || pin.database == own.database)
                });
            if !still_its_own || app.text_to_run(tab_idx, cx) != text {
                let text = crate::localization::format(
                    "shell.execute.changed_while_connecting",
                    &[("tab", &app.place_of_window())],
                );
                app.say_in_corner(text.clone(), cx);
                app.set_status(StatusLevel::Info, text);
                cx.notify();
                return;
            }
            app.pending.run_statement_offset = statement_offset;
            app.pending.run_statement_selection = statement_selection;
            app.execute_rollback_bypass_once = without_rollback;
            app.execute_query_with_origin(tab_idx, origin, cx);
            app.end_rollback_bypass();
        });
    }

    /// "Run without rollback" is for one run. Unless that run waits for its
    /// review, the next one is rolled back again.
    pub(super) fn end_rollback_bypass(&mut self) {
        if self.pending.mutation_review.is_none() {
            self.execute_rollback_bypass_once = false;
        }
    }

    fn text_to_run(&self, tab_idx: usize, cx: &App) -> TextToRun {
        let tab = &self.tabs[tab_idx];
        let editor = tab.editor.read(cx);
        TextToRun {
            text: editor.text().to_string(),
            revision: editor.content_revision(),
            selection: editor.selection_range(),
            cursor: editor.cursor(),
            params: tab.query_params.values(),
        }
    }

    fn place_of_window(&self) -> String {
        self.active_profile
            .as_ref()
            .map(|p| place(&p.name, p.database.as_deref()))
            .unwrap_or_default()
    }

    fn place_of(&self, target: &TabConnectionTarget, cx: &Context<Self>) -> String {
        let store = crate::connection::ConnectionStore::global();
        let name = self
            .resolve_explorer_target(Some(&target.profile_id), None, cx)
            .map(|p| p.name)
            .or_else(|| store.name_of_deleted(target.profile_id))
            .unwrap_or_else(|| crate::localization::text("shell.connections.server_fallback"));
        place(&name, target.database.as_deref())
    }

    /// The window went on from `before`: an empty AI panel that was there too
    /// goes along. One that the explorer sent elsewhere stays.
    pub(super) fn ai_panel_follows(
        &mut self,
        before: Option<&ConnectionProfile>,
        cx: &mut Context<Self>,
    ) {
        let (Some(before), Some(now)) = (before, self.active_profile.clone()) else {
            return;
        };
        let panel = self.ai_panel.read(cx).run_profile();
        if panel.is_some_and(|panel| AskedFor::of(panel) == AskedFor::of(before)) {
            self.ai_panel
                .update(cx, |panel, cx| panel.follow_window(now, cx));
        }
    }

    /// Whether SQL of the AI panel must not run, because the window is on
    /// another connection or database than it was written for. The person then
    /// reads why.
    pub(super) fn refuses_ai_sql(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(window) = self.active_profile.clone() else {
            let text = crate::localization::text("shell.execute.no_active_connection");
            self.set_status(StatusLevel::Error, text);
            cx.notify();
            return true;
        };
        let written_for = self.ai_panel.read(cx).run_profile().map(WrittenFor::of);
        if written_for.is_none() {
            self.say_ai_has_no_connection(cx);
            return true;
        }
        self.is_for_other_place(written_for.as_ref(), &window, cx)
    }

    /// Whether SQL of the AI panel must not be put into this tab, because
    /// that belongs to another place than the SQL was written for. The
    /// person then reads why. Without any connection, only SQL for the panel's
    /// own is let in.
    pub(super) fn refuses_to_insert(
        &mut self,
        tab_idx: usize,
        written_on: Option<&crate::ai_conversations::WrittenPlace>,
        cx: &mut Context<Self>,
    ) -> bool {
        let written_for = match written_on {
            Some(place) => match place.profile() {
                Some(profile) => profile,
                None => {
                    self.say_connection_of_sql_is_gone(place, cx);
                    return true;
                }
            },
            None => match self.ai_panel.read(cx).run_profile() {
                Some(profile) => profile.clone(),
                None => return false,
            },
        };
        let pin = self.other_connection(tab_idx, cx).or_else(|| {
            let tab = self.tabs.get(tab_idx)?;
            let mut returning = self.returning_tabs.iter();
            let returning = returning.find(|r| r.tab_id == tab.id && r.slot.strong_count() > 0)?;
            Some(returning.target.clone())
        });
        let own = pin.and_then(|pin| {
            self.resolve_explorer_target(Some(&pin.profile_id), pin.database.as_deref(), cx)
        });
        let Some(goes_to) = own.or_else(|| self.active_profile.clone()) else {
            if written_on.is_some() {
                let text = crate::localization::text("shell.execute.no_active_connection");
                self.set_status(StatusLevel::Error, text);
                cx.notify();
            }
            return written_on.is_some();
        };
        self.is_for_other_place(Some(&WrittenFor::of(&written_for)), &goes_to, cx)
    }

    pub(super) fn say_connection_of_sql_is_gone(
        &mut self,
        written_on: &crate::ai_conversations::WrittenPlace,
        cx: &mut Context<Self>,
    ) {
        let place = name_of(written_on);
        let text =
            crate::localization::format("shell.ai.sql_connection_gone", &[("place", &place)]);
        self.say_in_corner(text.clone(), cx);
        self.set_status(StatusLevel::Error, text);
        cx.notify();
    }

    /// An unknown place is another one too.
    fn is_for_other_place(
        &mut self,
        written_for: Option<&WrittenFor>,
        goes_to: &ConnectionProfile,
        cx: &mut Context<Self>,
    ) -> bool {
        if written_for.is_some_and(|written_for| written_for.place == AskedFor::of(goes_to)) {
            return false;
        }
        let mut to = place(&goes_to.name, goes_to.database.as_deref());
        let mut from = written_for.map_or_else(
            || crate::localization::text("shell.connections.server_fallback"),
            |written_for| written_for.name.clone(),
        );
        if let Some(written_for) = written_for.filter(|_| from == to) {
            from = format!("{from} ({})", written_for.place.address);
            to = format!("{to} ({})", address(goes_to));
        }
        let key = "shell.execute.ai_sql_for_other_connection";
        let text = crate::localization::format(key, &[("panel", &from), ("place", &to)]);
        self.say_in_corner(text.clone(), cx);
        self.set_status(StatusLevel::Error, text);
        cx.notify();
        true
    }

    /// Runs SQL of the AI panel in the tab in front. The place it was written
    /// for goes with it: a sign-in can come before it is sent.
    pub(super) fn run_ai_sql(&mut self, cx: &mut Context<Self>) {
        let panel = self.ai_panel.read(cx).run_profile().map(WrittenFor::of);
        if let (Some(tab), Some(written_for)) = (self.tabs.get(self.active_tab), panel) {
            self.ai_sql_places.insert(tab.id.clone(), written_for);
        }
        self.execute_query_with_origin(self.active_tab, ExecuteOrigin::AiRun, cx);
    }

    /// Whether SQL of the AI panel is about to go to another place than the
    /// one it was written for, or nobody knows which one that is. The person
    /// then reads that nothing was run.
    pub(super) fn ai_sql_goes_elsewhere(
        &mut self,
        tab_id: &str,
        goes_to: &ConnectionProfile,
        cx: &mut Context<Self>,
    ) -> bool {
        let written_for = self.ai_sql_places.get(tab_id).cloned();
        self.is_for_other_place(written_for.as_ref(), goes_to, cx)
    }

    /// Whether a run of `origin` in this tab must not use the window's
    /// connection. It then waits for the tab's own, or the person reads why
    /// nothing is run. A confirmed run and a notebook's cells have a
    /// connection of their own.
    pub(super) fn keeps_run_from_other_connection(
        &mut self,
        tab_idx: usize,
        origin: &ExecuteOrigin,
        cx: &mut Context<Self>,
    ) -> bool {
        if matches!(
            origin,
            ExecuteOrigin::MutationConfirm { .. } | ExecuteOrigin::NotebookCell { .. }
        ) {
            return false;
        }
        let by_person = matches!(origin, ExecuteOrigin::UserRun | ExecuteOrigin::AiRun);
        if by_person && self.run_comes_too_early(tab_idx, cx) {
            return true;
        }
        if self.waits_for_own_connection(tab_idx, origin, cx) {
            return true;
        }
        if self.other_connection(tab_idx, cx).is_none() {
            let shown = self.active_profile.as_ref().map(TabConnectionTarget::of);
            self.takes_saved_settings(cx);
            if by_person && self.run_comes_too_early(tab_idx, cx) {
                return true;
            }
            if self.waits_for_own_connection(tab_idx, origin, cx) {
                return true;
            }
            let now = self.active_profile.as_ref().map(TabConnectionTarget::of);
            if by_person && shown != now {
                self.forget_refused_run();
                let tab_id = self.tabs[tab_idx].id.clone();
                self.say_run_only_connected(&tab_id, cx);
                return true;
            }
            if by_person {
                self.forget_connected_by_run(tab_idx, cx);
            }
            return false;
        }
        if let ExecuteOrigin::AutoRefresh { .. } = origin {
            // Neither connects nor complains at every tick.
            if let Some(tab) = self.tabs.get_mut(tab_idx) {
                tab.auto_refresh_secs = None;
                let results = tab.results.clone();
                results.update(cx, |view, cx| view.set_auto_refresh_secs(None, cx));
            }
            return true;
        }
        if by_person && self.only_connects(tab_idx, cx) {
            return true;
        }
        if let Some(pin) = self.other_connection(tab_idx, cx) {
            self.forget_refused_run();
            self.say_tab_is_elsewhere(&pin, by_person, cx);
        }
        true
    }

    /// [`Self::keeps_run_from_other_connection`] for a plan, which never waits.
    pub(super) fn keeps_plan_from_other_connection(
        &mut self,
        tab_idx: usize,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.tabs.get(tab_idx).is_none() {
            return false;
        }
        if self.run_comes_too_early(tab_idx, cx) {
            return true;
        }
        if self.other_connection(tab_idx, cx).is_none() {
            self.forget_connected_by_run(tab_idx, cx);
            return false;
        }
        if self.only_connects(tab_idx, cx) {
            return true;
        }
        if let Some(pin) = self.other_connection(tab_idx, cx) {
            self.say_tab_is_elsewhere(&pin, true, cx);
        }
        true
    }

    /// Run in a tab that belongs elsewhere opens its connection and runs
    /// nothing: until then the window showed another place.
    fn only_connects(&mut self, tab_idx: usize, cx: &mut Context<Self>) -> bool {
        let tab_id = self.tabs[tab_idx].id.clone();
        if self.connection_is_gone(tab_idx, cx) || !self.connects_to_run(tab_idx, cx) {
            return false;
        }
        self.forget_refused_run();
        if self.other_connection(tab_idx, cx).is_none() {
            self.say_run_only_connected(&tab_id, cx);
            return true;
        }
        if self.run_comes_too_early(tab_idx, cx) {
            return true;
        }
        if self.status_level == StatusLevel::Error {
            // It could not even begin, and the status line says why.
            self.say_in_corner(self.status_message.clone(), cx);
            return true;
        }
        false
    }

    /// Run while the tab still signs in to a place that the window does not
    /// show yet, or before anyone could read that it switched there.
    fn run_comes_too_early(&mut self, tab_idx: usize, cx: &mut Context<Self>) -> bool {
        let (Some(tab), active) = (self.tabs.get(tab_idx), self.active_profile.as_ref()) else {
            return false;
        };
        let signs_in = self.returning_tabs.iter_mut().find(|returning| {
            returning.tab_id == tab.id
                && returning.slot.strong_count() > 0
                && active.is_some_and(|active| !is_on(&returning.target, active))
        });
        if let Some(returning) = signs_in {
            returning.run_pressed = true;
        } else if self
            .connected_by_run
            .as_ref()
            .is_some_and(|run| run.tab_id == tab.id && run.pause.is_some())
        {
            let tab_id = tab.id.clone();
            self.pause_runs(tab_id, cx);
        } else {
            return false;
        }
        self.forget_refused_run();
        cx.notify();
        true
    }

    fn pause_runs(&mut self, tab_id: String, cx: &mut Context<Self>) {
        let pause = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(PAUSE_AFTER_CONNECTING).await;
            let _ = this.update(cx, |app, _| {
                if let Some(run) = &mut app.connected_by_run {
                    run.pause = None;
                }
            });
        });
        let before = self.connected_by_run.take();
        let note = before.filter(|run| run.tab_id == tab_id);
        self.connected_by_run = Some(ConnectedByRun {
            tab_id,
            pause: Some(pause),
            note: note.and_then(|run| run.note),
        });
    }

    /// The tab that Run was pressed in has its connection. If the person is
    /// elsewhere by now, they read where the tab belongs.
    fn say_run_only_connected(&mut self, tab_id: &str, cx: &mut Context<Self>) {
        let Some(tab_idx) = self.tab_index_by_id(tab_id) else {
            return;
        };
        if let Some(pin) = self.other_connection(tab_idx, cx) {
            self.say_tab_is_elsewhere(&pin, true, cx);
            return;
        }
        let text = crate::localization::format(
            "shell.execute.connected_run_again",
            &[("place", &self.place_of_window())],
        );
        self.note_in_corner(text.clone(), false, cx);
        self.set_status(StatusLevel::Info, text);
        self.pause_runs(tab_id.to_string(), cx);
        let place = self.active_profile.as_ref().map(TabConnectionTarget::of);
        if let Some(run) = &mut self.connected_by_run {
            run.note = place;
        }
        cx.notify();
    }

    /// Something runs in this tab: "nothing was run" is no longer true.
    fn forget_connected_by_run(&mut self, tab_idx: usize, cx: &mut Context<Self>) {
        let tab_id = &self.tabs[tab_idx].id;
        let run = self.connected_by_run.take_if(|run| run.tab_id == *tab_id);
        if run.is_some_and(|run| run.note.is_some()) {
            Self::take_down_note(cx);
        }
    }

    /// The note that Run only connected speaks of the tab in front and of
    /// where it is connected. It goes when either is another one.
    pub(super) fn take_down_old_note(&mut self, cx: &mut Context<Self>) {
        let front = self.tabs.get(self.active_tab).map(|tab| &tab.id);
        let now = self.active_profile.as_ref().map(TabConnectionTarget::of);
        let Some(run) = &mut self.connected_by_run else {
            return;
        };
        let Some(place) = &run.note else {
            return;
        };
        let holds = front == Some(&run.tab_id)
            && now.is_some_and(|now| {
                now.profile_id == place.profile_id
                    && (place.database.is_none() || now.database == place.database)
            });
        if !holds {
            run.note = None;
            Self::take_down_note(cx);
        }
    }

    #[cfg(test)]
    pub(super) fn shows_run_again(&self) -> bool {
        let run = self.connected_by_run.as_ref();
        run.is_some_and(|run| run.note.is_some())
    }

    fn take_down_note(cx: &mut Context<Self>) {
        cx.defer(|app| {
            Self::update_active_app_view(app, |_, window, cx| {
                use gpui_component::WindowExt as _;
                window.remove_notification::<NothingWasRun>(cx);
            });
        });
    }

    /// The connection to save changed rows on, with the rules it has by now,
    /// or why they are not saved: as for a run, those of its client, project
    /// and environment count too.
    pub(super) fn may_save_rows(
        &self,
        profile: &ConnectionProfile,
    ) -> Result<ConnectionProfile, String> {
        let mut ruled = rules_for_rows(profile)?;
        let store = crate::connection::ConnectionStore::global();
        if let Some(reason) = crate::mutation_review::unknown_group_refusal(&ruled, store) {
            return Err(reason);
        }
        self.apply_effective_rules(&mut ruled);
        match crate::row_edit_gate::effective_connection_block_reason(Some(&ruled)) {
            Some(reason) => Err(reason),
            None => Ok(ruled),
        }
    }

    /// The window has a copy of its connection. After new settings were saved,
    /// here or in another window, their sign-in may not be over, or failed.
    pub(super) fn takes_saved_settings(&mut self, cx: &mut Context<Self>) {
        let Some(active) = self.active_profile.clone().filter(is_outdated) else {
            return;
        };
        let signs_in = self.returning_tabs.iter().any(|returning| {
            returning.slot.strong_count() > 0 && returning.target.profile_id == active.id.0
        });
        let now = as_saved_now(active.clone());
        // Without its saved tunnel it stays outdated after it took them.
        if !signs_in && !same_settings(&active, &now) {
            self.adopt_saved_profile(now, cx);
        }
    }

    /// Whether the connection in `profile`, saved as `then` when its sign-in
    /// began, leads elsewhere by now or allows less. The person reads that
    /// nothing was run.
    pub(super) fn settings_are_old(
        &mut self,
        profile: &ConnectionProfile,
        then: Option<&SavedAs>,
        cx: &mut Context<Self>,
    ) -> bool {
        let changed = SavedAs::now(profile.id.0).as_ref() != then;
        if !changed && !is_outdated(profile) {
            return false;
        }
        let mut saved = saved_for(profile).unwrap_or_else(|| profile.clone());
        let way = crate::connection::ConnectionStore::resolve_tunnel_profile(&mut saved);
        if let Err(message) = way {
            self.say_in_corner(message.clone(), cx);
            self.set_status(StatusLevel::Error, message);
            cx.notify();
            return true;
        }
        self.takes_saved_settings(cx);
        self.say_connection_changed(cx);
        // A notebook takes the reason from here.
        self.status_level = StatusLevel::Error;
        true
    }

    /// What was meant for this one run is not for the next.
    fn forget_refused_run(&mut self) {
        self.pending.run_statement_offset = None;
        self.pending.run_statement_selection = None;
        self.execute_rollback_bypass_once = false;
    }

    /// Run in a tab that selecting it did not connect: a restored one opens
    /// its own connection now. On the same server any tab gets its database.
    fn connects_to_run(&mut self, tab_idx: usize, cx: &mut Context<Self>) -> bool {
        let (Some(tab), Some(active)) = (self.tabs.get(tab_idx), &self.active_profile) else {
            return false;
        };
        let same_server = tab
            .connection_target
            .as_ref()
            .is_some_and(|pin| pin.profile_id == active.id.0);
        let inert = tab.restored_connection_inert;
        let restored = inert && !tab.connection_unchosen;
        if tab_idx != self.active_tab || !(same_server || restored) {
            return false;
        }
        self.tabs[tab_idx].restored_connection_inert = false;
        self.sync_connection_to_active_tab(cx);
        // Until it is there, the next Run may try again.
        self.tabs[tab_idx].restored_connection_inert =
            inert && self.other_connection(tab_idx, cx).is_some();
        true
    }

    /// Whether the window is on another connection than this tab, which then
    /// must not use it. The person reads why nothing is run.
    pub(super) fn refuses_other_connection(
        &mut self,
        tab_idx: usize,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.other_connection(tab_idx, cx).is_some() {
            self.connects_to_run(tab_idx, cx);
        }
        let Some(pin) = self.other_connection(tab_idx, cx) else {
            return false;
        };
        self.say_tab_is_elsewhere(&pin, true, cx);
        true
    }

    /// Whether the connection this tab belongs to was deleted. One that is
    /// open but was never saved is still there.
    pub(super) fn connection_is_gone(&self, tab_idx: usize, cx: &Context<Self>) -> bool {
        let tab = self.tabs.get(tab_idx);
        let pin = tab.and_then(|tab| tab.connection_target.as_ref());
        pin.is_some_and(|pin| {
            let active = self.active_profile.as_ref();
            active.is_none_or(|active| active.id.0 != pin.profile_id)
                && self
                    .resolve_explorer_target(Some(&pin.profile_id), None, cx)
                    .is_none()
        })
    }

    /// The window's connection for a debugger in this tab: none if the tab's
    /// own was deleted.
    pub(super) fn connection_to_debug_on(
        &self,
        tab_idx: usize,
        cx: &Context<Self>,
    ) -> Option<ConnectionProfile> {
        let gone = self.connection_is_gone(tab_idx, cx);
        self.active_profile.clone().filter(|_| !gone)
    }

    /// Where this tab belongs, if the window is on a connection that the tab
    /// must not use. If its own was deleted, it must not use any until the
    /// person chooses one.
    pub(super) fn other_connection(
        &self,
        tab_idx: usize,
        cx: &Context<Self>,
    ) -> Option<TabConnectionTarget> {
        let tab = self.tabs.get(tab_idx)?;
        let pin = tab.connection_target.as_ref()?;
        if self.connection_is_gone(tab_idx, cx) {
            return Some(pin.clone());
        }
        let active = self.active_profile.as_ref()?;
        if is_on(pin, active) {
            return None;
        }
        let database = pin.database.as_deref();
        let own = self.resolve_explorer_target(Some(&pin.profile_id), database, cx)?;
        if tab.restored_connection_inert
            && same_place(&own, active)
            && rules_of(&own) == rules_of(active)
        {
            return None;
        }
        Some(pin.clone())
    }

    /// Whether a run in this tab would leave the window's connection: for the
    /// tab's own, or for one just chosen for it that still signs in.
    pub(super) fn tab_belongs_elsewhere(&self, tab_idx: usize, cx: &Context<Self>) -> bool {
        let (Some(tab), Some(active)) = (self.tabs.get(tab_idx), &self.active_profile) else {
            return false;
        };
        self.other_connection(tab_idx, cx).is_some()
            || self.returning_tabs.iter().any(|returning| {
                returning.tab_id == tab.id
                    && returning.slot.strong_count() > 0
                    && !is_on(&returning.target, active)
            })
    }

    /// The connection for changing the rows in `results`: the window's, if
    /// they came from there. Otherwise nothing is changed, and the person
    /// reads why; `offline` is the text for no connection at all.
    pub(super) fn profile_for_rows(
        &mut self,
        results: &Entity<ResultsView>,
        offline: Option<String>,
        cx: &mut Context<Self>,
    ) -> Option<ConnectionProfile> {
        if let Some(text) = why_rows_have_no_place(results, cx) {
            self.say_in_corner(text.clone(), cx);
            self.set_status(StatusLevel::Error, text);
            cx.notify();
            return None;
        }
        let tab = self.tabs.iter().position(|tab| tab.results == *results);
        if tab.is_some_and(|tab_idx| self.refuses_other_connection(tab_idx, cx)) {
            return None;
        }
        let Some(active) = self.active_profile.clone() else {
            if let Some(text) = offline {
                self.set_status(StatusLevel::Info, text);
                cx.notify();
            }
            return None;
        };
        let from = results
            .read(cx)
            .rows_came_from()
            .filter(|from| !same_for_rows(from, &active))
            .map(AskedFor::of);
        let Some(from) = from else {
            return Some(active);
        };
        let key = "shell.execute.rows_from_other_connection";
        self.say_asked_for_other(key, &from, &active, cx);
        None
    }

    /// The connection to save the edits staged in `results` on: the window's,
    /// if they were made there. The rows may be from another run by now.
    pub(super) fn profile_for_staged(
        &mut self,
        results: &Entity<ResultsView>,
        cx: &mut Context<Self>,
    ) -> Option<ConnectionProfile> {
        let view = results.read(cx);
        if !view.has_staged_changes() {
            return self.profile_for_rows(results, None, cx);
        }
        let staged = view.staged_place().cloned();
        let tab = self.tabs.iter().position(|tab| tab.results == *results);
        // Edits made on a deleted connection have a text of their own.
        let deleted = staged.as_ref().is_some_and(is_deleted);
        if !deleted && tab.is_some_and(|tab_idx| self.refuses_other_connection(tab_idx, cx)) {
            return None;
        }
        let active = self.active_profile.clone();
        let reason = match (&staged, &active) {
            (Some(staged), Some(active))
                if same_for_rows(staged, active)
                    && (active.id != staged.id || !is_deleted(staged)) =>
            {
                None
            }
            (Some(staged), _) if is_deleted(staged) => Some(staged_on_deleted(staged)),
            (Some(staged), Some(active)) => Some(staged_elsewhere(staged, active)),
            (Some(_), None) => Some(crate::localization::text(
                "shell.execute.no_active_connection",
            )),
            (None, _) => Some(crate::localization::text(
                "shell.execute.rows_of_earlier_run",
            )),
        };
        let Some(reason) = reason else {
            return active;
        };
        self.say_not_staged(reason, cx);
        None
    }

    /// Whether an edit in `session` can still join the staged ones. `run` is
    /// the one whose rows it began with. If not, the person reads why.
    pub(super) fn can_stage(
        &mut self,
        results: &Entity<ResultsView>,
        run: Option<u64>,
        session: Option<&sqlly_services::row_editing::RowEditSession>,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(reason) = results.read(cx).why_not_staged(run, session) else {
            return true;
        };
        self.say_not_staged(reason, cx);
        false
    }

    /// Whether `results` still shows the rows of `run`. If not, the person
    /// reads that.
    pub(super) fn still_shows(
        &mut self,
        results: &Entity<ResultsView>,
        run: u64,
        cx: &mut Context<Self>,
    ) -> bool {
        let shows = results.read(cx).run_generation() == run;
        if !shows {
            let key = "shell.cells.results_changed_before_staging";
            self.say_not_staged(crate::localization::text(key), cx);
        }
        shows
    }

    pub(super) fn say_not_staged(&mut self, reason: String, cx: &mut Context<Self>) {
        self.say_in_corner(reason.clone(), cx);
        self.set_status(StatusLevel::Error, reason);
        cx.notify();
    }

    /// The connection to read the rows in `results` again from: their own.
    pub(super) fn profile_of_rows(
        &self,
        results: &Entity<ResultsView>,
        cx: &App,
    ) -> Option<ConnectionProfile> {
        let from = results.read(cx).rows_came_from();
        match (&self.active_profile, from) {
            (Some(active), Some(from)) if !same_for_rows(from, active) => Some(from.clone()),
            (Some(active), _) => Some(active.clone()),
            (None, from) => from.cloned(),
        }
    }

    pub(super) fn elsewhere_text(&self, pin: &TabConnectionTarget, cx: &Context<Self>) -> String {
        let active = self.active_profile.as_ref();
        let own = self.resolve_explorer_target(Some(&pin.profile_id), None, cx);
        if own.is_none() && active.is_none_or(|active| active.id.0 != pin.profile_id) {
            return crate::localization::format(
                "shell.execute.tab_on_deleted_connection",
                &[("tab", &self.place_of(pin, cx))],
            );
        }
        crate::localization::format(
            "shell.execute.tab_on_other_connection",
            &[
                ("tab", &self.place_of(pin, cx)),
                ("window", &self.place_of_window()),
            ],
        )
    }

    fn say_tab_is_elsewhere(
        &mut self,
        pin: &TabConnectionTarget,
        by_person: bool,
        cx: &mut Context<Self>,
    ) {
        let text = self.elsewhere_text(pin, cx);
        if by_person {
            self.say_in_corner(text.clone(), cx);
        }
        self.set_status(StatusLevel::Error, text);
        cx.notify();
    }

    fn say_asked_for_other(
        &mut self,
        key: &str,
        asked: &AskedFor,
        now: &ConnectionProfile,
        cx: &mut Context<Self>,
    ) {
        let mut tab = self.place_of(&asked.target, cx);
        let mut window = place(&now.name, now.database.as_deref());
        if tab == window {
            // The connection was edited: what it leads to tells them apart.
            tab = format!("{tab} ({})", asked.address);
            window = format!("{window} ({})", address(now));
        }
        let text = crate::localization::format(key, &[("tab", &tab), ("window", &window)]);
        self.say_in_corner(text.clone(), cx);
        self.set_status(StatusLevel::Error, text);
        cx.notify();
    }

    /// Why the person's run was not sent. In a narrow window the status line
    /// has no room for it, and at the top it would cover Commit and Rollback.
    pub(super) fn say_in_corner(&mut self, text: String, cx: &mut Context<Self>) {
        self.note_in_corner(text, true, cx);
    }

    fn note_in_corner(&mut self, text: String, autohide: bool, cx: &mut Context<Self>) {
        #[cfg(test)]
        self.said_in_corner.push(text.clone());
        // It takes the place of the one before.
        if let Some(run) = &mut self.connected_by_run {
            run.note = None;
        }
        let note = gpui_component::notification::Notification::warning(text)
            .id::<NothingWasRun>()
            .autohide(autohide)
            .placement(gpui::Anchor::BottomRight);
        Self::toast_update_outcome(note, cx);
    }

    fn waits_for_own_connection(
        &mut self,
        tab_idx: usize,
        origin: &ExecuteOrigin,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(tab) = self.tabs.get(tab_idx) else {
            return false;
        };
        let Some((own, slot)) = self
            .returning_tabs
            .iter()
            .find(|returning| returning.tab_id == tab.id)
            .and_then(|returning| Some((returning.target.clone(), returning.slot.upgrade()?)))
        else {
            return false;
        };
        match origin {
            // The next tick comes anyway.
            ExecuteOrigin::AutoRefresh { .. } => return true,
            ExecuteOrigin::UserRun | ExecuteOrigin::AiRun => {}
            _ => return false,
        }
        let (tab_id, results) = (tab.id.clone(), tab.results.clone());
        let run = WaitsForOwnConnection {
            held: self.hold_run(tab_idx, &results, own.profile_id, cx),
            tab_id,
            own,
            without_rollback: std::mem::take(&mut self.execute_rollback_bypass_once),
            origin: origin.clone(),
            text: self.text_to_run(tab_idx, cx),
            statement_offset: self.pending.run_statement_offset.take(),
            statement_selection: self.pending.run_statement_selection.take(),
        };
        slot.replace(Some(run));
        self.note_waiting_run(tab_idx, &results, false);
        cx.notify();
        true
    }

    /// Whether what was reviewed for `reviewed` would now go to `now`
    /// instead. The person reads that nothing was run.
    pub(super) fn reviewed_for_other_connection(
        &mut self,
        reviewed: Option<&AskedFor>,
        now: Option<ConnectionProfile>,
        cx: &mut Context<Self>,
    ) -> bool {
        let (Some(reviewed), Some(now)) = (reviewed, now) else {
            return false;
        };
        if reviewed.target == TabConnectionTarget::of(&now) && reviewed.server == server_of(&now) {
            return false;
        }
        let key = "shell.execute.confirmed_for_other_connection";
        self.say_asked_for_other(key, reviewed, &now, cx);
        true
    }

    /// Whether one of several reviewed targets was edited or deleted since.
    /// Then none of them runs, and the person reads which one it is.
    fn a_target_is_another_by_now(
        &mut self,
        review: &PendingMutationReview,
        cx: &mut Context<Self>,
    ) -> bool {
        let targets = review.multi_targets.as_deref().unwrap_or_default();
        for (at, asked) in targets.iter().enumerate() {
            let now = crate::connection::ConnectionStore::global().get(asked.connection());
            if now.is_none() {
                let name = review.places.get(at).cloned().unwrap_or_default();
                let text = crate::localization::format(
                    "report_servers.usage.connection_gone",
                    &[("name", &name)],
                );
                self.say_in_corner(text.clone(), cx);
                self.set_status(StatusLevel::Error, text);
                cx.notify();
                return true;
            }
            if self.reviewed_for_other_connection(Some(asked), now, cx) {
                return true;
            }
        }
        false
    }

    /// Execute in the change review, after the connection or database it was
    /// shown for went away: it closes, and nothing is run.
    pub(super) fn drops_review_for_other_connection(
        &mut self,
        review: &PendingMutationReview,
        cx: &mut Context<Self>,
    ) -> bool {
        let now = match &review.notebook_target {
            Some(target) => self
                .tab_index_by_id(&review.tab_id)
                .and_then(|idx| self.notebook_cell_profile(idx, target, cx).ok()),
            None => self.active_profile.clone(),
        };
        if !self.reviewed_for_other_connection(review.run_on.as_ref(), now, cx)
            && !self.a_target_is_another_by_now(review, cx)
        {
            return false;
        }
        self.pending.mutation_review = None;
        // As on Cancel: not for the next, unrelated run.
        self.execute_rollback_bypass_once = false;
        self.forget_database_rename(&review.tab_id);
        #[cfg(not(target_arch = "wasm32"))]
        self.mcp_write_not_sent(&review.tab_id, super::mcp_proposals::SETTINGS_CHANGED);
        let said = sqlly_core::DisplayMessage::raw(self.status_message.clone());
        self.notebook_review_dropped(review, said, cx);
        true
    }

    /// The connection of a notebook's tab, for cells without one of their
    /// own. Only what the person chose in that tab changes it.
    pub(super) fn notebook_tab_profile(&self, tab_idx: usize) -> Option<ConnectionProfile> {
        let pin = self
            .tabs
            .get(tab_idx)
            .and_then(|tab| tab.connection_target.as_ref());
        let active = self.active_profile.clone();
        let Some(pin) = pin else {
            return active;
        };
        let mut profile = match active.filter(|p| p.id.0 == pin.profile_id) {
            Some(active) if is_on(pin, &active) => return Some(active),
            Some(active) => active,
            None => crate::connection::ConnectionStore::global().get(pin.profile_id)?,
        };
        profile.database = pin
            .database
            .clone()
            .or_else(|| saved_database(pin.profile_id));
        Some(profile)
    }

    /// Picking the server a tab is not connected to, but belongs to: the
    /// tab's database is meant, not the one saved with the connection.
    pub(super) fn with_tabs_own_database(
        &self,
        mut profile: ConnectionProfile,
    ) -> ConnectionProfile {
        let connected = self.active_profile.as_ref().map(|p| p.id) == Some(profile.id);
        let pin = self
            .tabs
            .get(self.active_tab)
            .and_then(|tab| tab.connection_target.as_ref());
        if let Some(pin) = pin.filter(|pin| !connected && pin.profile_id == profile.id.0)
            && pin.database.is_some()
        {
            profile.database = pin.database.clone();
        }
        profile
    }
}
