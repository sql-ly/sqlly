//! The Access Review tab: collect who can reach what on saved connections, decide each
//! assignment, compare with an earlier review and write evidence files.
//!
//! Reviews are saved to the encrypted library after collection and after every decision. The tab
//! only ever reads from servers; the revoke script is shown, copied or saved, never run.

mod render;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::ops::RangeInclusive;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use gpui::{
    App, ClipboardItem, Context, Entity, EventEmitter, FocusHandle, Focusable, Subscription,
    WeakEntity, Window, prelude::*,
};
use gpui_component::input::{InputEvent, InputState};
use sqlly_core::{
    CellValue, ConnectionId, ConnectionProfile, DisplayMessage, ResultColumn, StudioResult,
};
use sqlly_datatable::SqllyDataTable;
use sqlly_services::access_review::{
    AcceptError, AccessReview, AccountFlag, ChangeKind, CollectError, CollectOptions,
    CollectTarget, Comparison, DatabaseChoice, Decision, DecisionError, GapKind, ImportedGroups,
    Kept, LibraryCopy, NoteQuestion, Progress, ReviewStore, ReviewStoreError, ReviewSummary, Saved,
    SheetError, accept_gaps, accept_other_servers, apply_decision_sheet, build_evidence_pack,
    build_revoke_script, collect, combine, compare_reviews, current_decisions, decision_sheet_csv,
    merge, parse_group_file, record_decision, supports_engine,
};
use sqlly_services::private_file::{remove_dir_all, write_private};
use sqlly_services::query::{QueryExecutor, QueryHandle};
use sqlly_services::security_simulator::CancelToken;

use crate::localization;
use crate::service_router::ServiceRouter;
use crate::tool_dialog::{ToolQuerySet, build_result_grid};

#[derive(Clone, Debug)]
pub enum AccessReviewEvent {
    /// Load passwords and sign in for these connections, then call
    /// [`AccessReviewView::collect_from`] with the same generation.
    PrepareConnections {
        generation: u64,
        profiles: Vec<ConnectionProfile>,
    },
    /// Show this tab and its window: somebody opened the review it has.
    BringForward,
}

/// Every open tab of every window, to find the one that already has a review.
#[derive(Default)]
struct OpenTabs(Vec<WeakEntity<AccessReviewView>>);

impl gpui::Global for OpenTabs {}

/// Shows the saved connections as they are now in every open tab, after one was added, edited or
/// deleted. Deferred, because the caller may be in the middle of updating one of the tabs.
pub fn saved_connections_changed(profiles: Vec<ConnectionProfile>, cx: &mut App) {
    cx.defer(move |cx| {
        let open = cx.try_global::<OpenTabs>().map(|tabs| tabs.0.clone());
        for tab in open.unwrap_or_default() {
            tab.update(cx, |tab, cx| tab.set_connections(profiles.clone(), cx))
                .ok();
        }
    });
}

impl EventEmitter<AccessReviewEvent> for AccessReviewView {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Setup,
    Access,
    Changes,
    People,
    Evidence,
}

impl Page {
    pub const ALL: [Page; 5] = [
        Page::Setup,
        Page::Access,
        Page::Changes,
        Page::People,
        Page::Evidence,
    ];

    fn label_key(self) -> &'static str {
        match self {
            Self::Setup => "access_review.nav.setup",
            Self::Access => "access_review.nav.access",
            Self::Changes => "access_review.nav.changes",
            Self::People => "access_review.nav.people",
            Self::Evidence => "access_review.nav.evidence",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessFilter {
    All,
    Undecided,
    Elevated,
    Flagged,
    /// Added or escalated since the review it is compared with.
    New,
}

impl AccessFilter {
    pub const ALL: [AccessFilter; 5] = [
        Self::All,
        Self::Undecided,
        Self::Elevated,
        Self::Flagged,
        Self::New,
    ];

    fn label_key(self) -> &'static str {
        match self {
            Self::All => "access_review.access.filter_all",
            Self::Undecided => "access_review.access.filter_undecided",
            Self::Elevated => "access_review.access.filter_elevated",
            Self::Flagged => "access_review.access.filter_flagged",
            Self::New => "access_review.access.filter_new",
        }
    }
}

enum Work {
    Idle,
    /// Waiting for the app to load passwords and sign in.
    Preparing,
    Collecting(Option<Progress>),
}

struct Status {
    message: DisplayMessage,
    failed: bool,
}

/// Sends each statement to the services its connection was opened with, so relay connections and
/// direct ones can be part of the same review.
struct RoutedQueries(HashMap<ConnectionId, Arc<dyn QueryExecutor>>);

impl RoutedQueries {
    fn route(&self, profile: &ConnectionProfile) -> StudioResult<&Arc<dyn QueryExecutor>> {
        self.0
            .get(&profile.id)
            .ok_or_else(|| sqlly_core::StudioError::Connection("connection not prepared".into()))
    }
}

#[async_trait]
impl QueryExecutor for RoutedQueries {
    async fn execute(
        &self,
        profile: &ConnectionProfile,
        sql: &str,
        row_buffer: usize,
    ) -> StudioResult<QueryHandle> {
        self.route(profile)?.execute(profile, sql, row_buffer).await
    }

    // Without this the default would fall back to the grid path, which cuts long results.
    async fn execute_full_values(
        &self,
        profile: &ConnectionProfile,
        session: Option<&str>,
        sql: &str,
        row_buffer: usize,
    ) -> StudioResult<QueryHandle> {
        self.route(profile)?
            .execute_full_values(profile, session, sql, row_buffer)
            .await
    }

    async fn cancel(&self, task_id: &str) -> StudioResult<()> {
        for queries in self.0.values() {
            // Only the executor that owns the task knows its id.
            let _ = queries.cancel(task_id).await;
        }
        Ok(())
    }
}

struct Unsaved {
    review: AccessReview,
    /// The saves this copy stands for. The last one tells it from a newer copy that arrived
    /// while it was written.
    tickets: RangeInclusive<u64>,
    /// Not `Alone` when a tab does not know yet what its copy has become.
    kept: Kept,
    error: Option<String>,
}

/// A review that was written as something else than the tab has: with more decisions, or as a
/// second copy.
struct Landed {
    /// The key in the library it was saved under. A ticket in between may be another review's.
    id: String,
    tickets: RangeInclusive<u64>,
    saved: Saved,
}

/// More than one is rare, and a tab that misses its own only merges again with its next save.
const LANDED: usize = 8;

/// Reviews not on disk yet: the newest copy of each. Any number of writers may run; they take
/// turns, and each takes whatever is newest, so an older copy never lands last. A review leaves
/// the queue only once it is written, and all tabs on one library share one queue, so a tab
/// opened during a save, or after a failed one, still sees the newest decisions.
#[derive(Clone, Default)]
struct SaveQueue {
    waiting: Arc<Mutex<BTreeMap<String, Unsaved>>>,
    writing: Arc<Mutex<()>>,
    landed: Arc<Mutex<VecDeque<Landed>>>,
    tickets: Arc<AtomicU64>,
}

impl SaveQueue {
    fn of(store: &ReviewStore) -> Self {
        static QUEUES: LazyLock<Mutex<HashMap<PathBuf, SaveQueue>>> = LazyLock::new(Mutex::default);
        QUEUES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(store.root().to_path_buf())
            .or_default()
            .clone()
    }

    fn waiting(&self) -> MutexGuard<'_, BTreeMap<String, Unsaved>> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns the review as it waits now, and a ticket to ask [`Self::landed`] with.
    fn add(&self, review: AccessReview) -> (Saved, u64) {
        self.put(&mut self.waiting(), review)
    }

    /// Another tab may have a copy waiting that this one has not seen, so the two are put
    /// together as [`ReviewStore::save`] does with what is on disk.
    fn put(&self, waiting: &mut BTreeMap<String, Unsaved>, review: AccessReview) -> (Saved, u64) {
        let ticket = self.tickets.fetch_add(1, Ordering::Relaxed) + 1;
        let saved = match waiting.get(review.library_id()) {
            Some(there) => combine(&there.review, review),
            None => Saved::alone(review),
        };
        let id = saved.review.library_id().to_string();
        let before = waiting.get(&id);
        let unsaved = Unsaved {
            tickets: before.map_or(ticket, |u| *u.tickets.start())..=ticket,
            kept: match before {
                Some(before) if saved.kept == Kept::Alone => before.kept,
                _ => saved.kept,
            },
            // Still true until this copy is written.
            error: before.and_then(|u| u.error.clone()),
            review: saved.review.clone(),
        };
        waiting.insert(id, unsaved);
        (saved, ticket)
    }

    /// What became of the review saved under this key with this ticket, when it is not what the
    /// tab has.
    fn landed(&self, id: &str, ticket: u64) -> Option<Saved> {
        let landed = self.landed.lock().unwrap_or_else(PoisonError::into_inner);
        let mine = landed
            .iter()
            .rev()
            .find(|l| l.id == id && l.tickets.contains(&ticket))?;
        Some(mine.saved.clone())
    }

    fn note_landed(&self, new: Landed) {
        let mut landed = self.landed.lock().unwrap_or_else(PoisonError::into_inner);
        landed.push_back(new);
        if landed.len() > LANDED {
            landed.pop_front();
        }
    }

    /// Takes a written review out of the queue, or leaves the newer copy that came meanwhile.
    fn land(&self, waiting: &mut BTreeMap<String, Unsaved>, id: &str, written: u64, saved: &Saved) {
        let Some(unsaved) = waiting.remove(id) else {
            return;
        };
        let kept = match saved.kept {
            Kept::Alone => unsaved.kept,
            kept => kept,
        };
        if kept != Kept::Alone {
            self.note_landed(Landed {
                id: id.to_string(),
                tickets: *unsaved.tickets.start()..=written,
                saved: Saved {
                    review: saved.review.clone(),
                    kept,
                },
            });
        }
        if *unsaved.tickets.end() != written {
            // It follows the written one, which may have become a second copy.
            let next = combine(&saved.review, unsaved.review);
            let kept = match next.kept {
                Kept::Alone => kept,
                kept => kept,
            };
            if kept != Kept::Alone {
                // The tab has to know before it decides again, or that starts one more copy.
                self.note_landed(Landed {
                    id: id.to_string(),
                    tickets: written + 1..=*unsaved.tickets.end(),
                    saved: Saved {
                        review: next.review.clone(),
                        kept,
                    },
                });
            }
            waiting.insert(
                next.review.library_id().to_string(),
                Unsaved {
                    review: next.review,
                    tickets: unsaved.tickets,
                    kept,
                    error: None,
                },
            );
        }
    }

    /// Puts a review file in the library without losing a decision that is already there, and
    /// returns the copy to show. The lookup and the change are one step for all tabs.
    fn take_file(
        &self,
        store: Option<&ReviewStore>,
        mut file: AccessReview,
        name: &str,
    ) -> (AccessReview, Taken) {
        file.library_copy = None;
        // While no one writes, a copy is either on disk or still waiting.
        let _turn = self.writing.lock().unwrap_or_else(PoisonError::into_inner);
        let (saved, read) = match store.map(|s| s.copies_of(&file.id)) {
            None => (Vec::new(), true),
            Some(Ok(saved)) => (saved, true),
            Some(Err(e)) => {
                tracing::error!(error = %e, "the library could not be searched for a review");
                (Vec::new(), false)
            }
        };
        let mut waiting = self.waiting();
        let mut copies: BTreeMap<String, AccessReview> = saved
            .into_iter()
            .map(|r| (r.library_id().to_string(), r))
            .collect();
        for (id, unsaved) in waiting.iter().filter(|(_, u)| u.review.id == file.id) {
            copies.insert(id.clone(), unsaved.review.clone());
        }

        // Of two copies that have it all, the one this file was written from.
        let newest = (copies.values().filter(|c| c.holds(&file))).max_by_key(|c| {
            let same_start = c.decisions.starts_with(&file.decisions);
            (same_start, c.decisions.len())
        });
        if let Some(saved) = newest {
            return (saved.clone(), Taken::Saved);
        }
        let older = (copies.values().filter(|c| file.holds(c))).max_by_key(|c| {
            let same_start = file.decisions.starts_with(&c.decisions);
            (same_start, c.decisions.len())
        });
        let taken = if let Some(older) = older {
            file.library_copy = older.library_copy.clone();
            // A file does not say which saved copy of the earlier review it was compared with.
            let named = file.baseline.as_ref().map(|b| b.review_id.as_str());
            if (older.baseline.as_ref()).is_some_and(|b| named.is_none_or(|id| id == b.review_id)) {
                file.baseline = older.baseline.clone();
            }
            Taken::Updated
        } else if copies.is_empty() && read {
            Taken::New
        } else {
            file.library_copy = Some(LibraryCopy::of_file(name));
            if copies.is_empty() {
                Taken::Unchecked
            } else {
                Taken::Both
            }
        };
        let (saved, _) = self.put(&mut waiting, file);
        (saved.review, taken)
    }

    /// Returns once each waiting review was written or failed, and no other writer is in the
    /// middle of a file. What failed stays in the queue.
    fn write_all(&self, store: &ReviewStore) {
        let _turn = self.writing.lock().unwrap_or_else(PoisonError::into_inner);
        let mut failed = BTreeSet::new();
        loop {
            let next = self
                .waiting()
                .iter()
                .find(|(id, _)| !failed.contains(*id))
                .map(|(id, u)| (id.clone(), *u.tickets.end(), u.review.clone()));
            let Some((id, ticket, review)) = next else {
                return;
            };
            let outcome = store.save(&review);
            let mut waiting = self.waiting();
            match outcome {
                Ok(saved) => self.land(&mut waiting, &id, ticket, &saved),
                Err(e) => {
                    tracing::error!(error = %e, "an access review was not saved");
                    if let Some(u) = waiting.get_mut(&id) {
                        u.error = Some(e.to_string());
                    }
                    failed.insert(id);
                }
            }
        }
    }

    /// The newest copy, from the queue when it is not on disk yet, and whether it is unaltered.
    fn load(
        &self,
        store: &ReviewStore,
        id: &str,
    ) -> Result<(AccessReview, bool), ReviewStoreError> {
        let queued = self.waiting().get(id).map(|u| u.review.clone());
        match queued {
            Some(review) => Ok((review, true)),
            None => store
                .load(id)
                .map(|(r, integrity)| (r, integrity.is_intact())),
        }
    }

    /// The saved reviews, with the unsaved ones as they are now.
    fn list(&self, store: &ReviewStore) -> Result<(Vec<ReviewSummary>, usize), ReviewStoreError> {
        let (mut saved, unreadable) = store.list()?;
        for unsaved in self.waiting().values() {
            saved.retain(|s| s.id != unsaved.review.library_id());
            saved.push(ReviewSummary::of(&unsaved.review));
        }
        saved.sort_by(|a, b| b.finished_at_utc.cmp(&a.finished_at_utc));
        Ok((saved, unreadable))
    }

    /// Names of the reviews that could not be written, and why the last of them was not.
    fn failed(&self) -> Option<(Vec<String>, String)> {
        let waiting = self.waiting();
        let failed: Vec<&Unsaved> = waiting.values().filter(|u| u.error.is_some()).collect();
        let error = failed.last()?.error.clone()?;
        Some((
            failed.iter().map(|u| u.review.library_name()).collect(),
            error,
        ))
    }

    fn delete(&self, store: &ReviewStore, id: &str) -> Result<(), ReviewStoreError> {
        let _turn = self.writing.lock().unwrap_or_else(PoisonError::into_inner);
        self.waiting().remove(id);
        store.delete(id)
    }
}

/// What became of a review file that was opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Taken {
    New,
    /// The saved copy has everything the file has.
    Saved,
    /// The file has everything the saved copy had, and more.
    Updated,
    /// Each has decisions the other does not.
    Both,
    /// A saved copy may be there and could not be read.
    Unchecked,
}

/// An imported spreadsheet with names or notes that a spreadsheet program probably changed.
struct SheetQuestions {
    review_id: String,
    file: String,
    sheet: Vec<u8>,
    questions: Vec<NoteQuestion>,
}

pub struct AccessReviewView {
    router: ServiceRouter,
    store: Option<ReviewStore>,
    page: Page,
    work: Work,
    /// Bumped by every start and cancel, so a late result is dropped.
    generation: u64,
    cancel: Option<CancelToken>,
    status: Option<Status>,

    profiles: Vec<ConnectionProfile>,
    selected: BTreeSet<uuid::Uuid>,
    skip_system: bool,
    groups: Option<(String, ImportedGroups)>,

    saved: Vec<ReviewSummary>,
    unreadable: usize,
    /// The saved review whose Delete was clicked once.
    confirm_delete: Option<String>,

    review: Option<AccessReview>,
    baseline: Option<AccessReview>,
    comparison: Option<Comparison>,

    filter: AccessFilter,
    /// Accounts the engine creates for itself; Oracle alone has over a thousand such rows.
    show_builtin: bool,
    /// The same for the rights that came with the server, on the Evidence page.
    show_built_in_rights: bool,
    /// Unread groups ticked on the Evidence page, by `Gap::place`, until they are accepted.
    ticked_groups: BTreeSet<String>,
    sheet_questions: Option<SheetQuestions>,
    visible: Vec<usize>,
    access_grid: Option<Entity<SqllyDataTable>>,
    changes_grid: Option<Entity<SqllyDataTable>>,
    /// `localization::chrome_revision` the grids were built with.
    grid_language: u64,

    saves: SaveQueue,
    /// Of the last save of the review on screen.
    ticket: u64,

    name_input: Entity<InputState>,
    databases_input: Entity<InputState>,
    search_input: Entity<InputState>,
    /// Another review was opened: the search text of the one before no longer counts, and the next
    /// frame empties the field.
    search_outdated: bool,
    reviewer_input: Entity<InputState>,
    note_input: Entity<InputState>,
    person_input: Entity<InputState>,
    accept_reason_input: Entity<InputState>,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for AccessReviewView {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Drop for AccessReviewView {
    fn drop(&mut self) {
        self.cancel_background_work();
        self.flush_saves();
    }
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn today() -> String {
    chrono::Utc::now().format("%Y-%m-%d").to_string()
}

impl AccessReviewView {
    pub fn new(
        router: ServiceRouter,
        profiles: Vec<ConnectionProfile>,
        preselect: Option<uuid::Uuid>,
        store: Option<ReviewStore>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut input = |key: &'static str| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(localization::input_placeholder(window, cx, key))
            })
        };
        let name_input = input("access_review.setup.name_placeholder");
        let databases_input = input("access_review.setup.databases_placeholder");
        let search_input = input("access_review.access.search_placeholder");
        let reviewer_input = input("access_review.access.reviewer_placeholder");
        let note_input = input("access_review.access.note_placeholder");
        let person_input = input("access_review.people.person_placeholder");
        let accept_reason_input = input("access_review.evidence.accept_reason_placeholder");
        let subscriptions = vec![
            cx.subscribe(&search_input, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.rebuild_access_grid(cx);
                    cx.notify();
                }
            }),
            cx.subscribe(&person_input, |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }),
            cx.on_app_quit(|this, _| {
                this.flush_saves();
                async {}
            }),
        ];
        let profiles = reviewable(profiles);
        let selected = preselect
            .filter(|id| profiles.iter().any(|p| p.id.0 == *id))
            .into_iter()
            .collect();
        let mut view = Self {
            router,
            saves: store.as_ref().map(SaveQueue::of).unwrap_or_default(),
            store,
            ticket: 0,
            page: Page::Setup,
            work: Work::Idle,
            generation: 0,
            cancel: None,
            status: None,
            profiles,
            selected,
            skip_system: false,
            groups: None,
            saved: Vec::new(),
            unreadable: 0,
            confirm_delete: None,
            review: None,
            baseline: None,
            comparison: None,
            filter: AccessFilter::All,
            show_builtin: false,
            show_built_in_rights: false,
            ticked_groups: BTreeSet::new(),
            sheet_questions: None,
            visible: Vec::new(),
            access_grid: None,
            changes_grid: None,
            grid_language: localization::chrome_revision(),
            name_input,
            databases_input,
            search_input,
            search_outdated: false,
            reviewer_input,
            note_input,
            person_input,
            accept_reason_input,
            focus_handle: cx.focus_handle(),
            _subscriptions: subscriptions,
        };
        view.refresh_saved(cx);
        let me = cx.weak_entity();
        let open = &mut cx.default_global::<OpenTabs>().0;
        open.retain(|tab| tab.upgrade().is_some());
        open.push(me);
        view
    }

    /// The tab is being closed: nothing may lead to it any more.
    pub fn close(&mut self, cx: &mut Context<Self>) {
        self.cancel_background_work();
        let me = cx.entity_id();
        let open = &mut cx.default_global::<OpenTabs>().0;
        open.retain(|tab| tab.entity_id() != me);
    }

    /// The saved connections as they are now, for a tab that was opened before the last edit.
    pub fn set_connections(&mut self, profiles: Vec<ConnectionProfile>, cx: &mut Context<Self>) {
        self.profiles = reviewable(profiles);
        let known: BTreeSet<_> = self.profiles.iter().map(|p| p.id.0).collect();
        self.selected.retain(|id| known.contains(id));
        cx.notify();
    }

    /// Adds a connection to the scope of a tab that is already open.
    pub fn include_connection(&mut self, id: uuid::Uuid, cx: &mut Context<Self>) {
        if self.profiles.iter().any(|p| p.id.0 == id) {
            self.selected.insert(id);
            cx.notify();
        }
    }

    pub fn cancel_background_work(&mut self) {
        if let Some(token) = self.cancel.take() {
            token.cancel();
        }
        self.generation += 1;
        self.work = Work::Idle;
    }

    fn say(&mut self, key: &'static str, args: &[(&str, &str)]) {
        self.status = Some(Status {
            message: localization::deferred(key, args),
            failed: false,
        });
    }

    fn fail(&mut self, key: &'static str, args: &[(&str, &str)]) {
        self.status = Some(Status {
            message: localization::deferred(key, args),
            failed: true,
        });
    }

    // ---- collection ----

    fn start(&mut self, cx: &mut Context<Self>) {
        if self.name_input.read(cx).value().trim().is_empty() {
            self.fail("access_review.errors.name_required", &[]);
        } else if self.selected.is_empty() {
            self.fail("access_review.errors.connection_required", &[]);
        } else {
            self.cancel_background_work();
            self.status = None;
            self.work = Work::Preparing;
            let profiles = self
                .profiles
                .iter()
                .filter(|p| self.selected.contains(&p.id.0))
                .cloned()
                .collect();
            cx.emit(AccessReviewEvent::PrepareConnections {
                generation: self.generation,
                profiles,
            });
        }
        cx.notify();
    }

    #[cfg(test)]
    pub fn start_named(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let name = name.to_string();
        self.name_input
            .update(cx, |i, cx| i.set_value(name, window, cx));
        self.start(cx);
    }

    fn cancel_collection(&mut self, cx: &mut Context<Self>) {
        self.cancel_background_work();
        self.say("access_review.status.cancelled", &[]);
        cx.notify();
    }

    /// Reads the prepared connections. Ignored when the request was cancelled meanwhile.
    pub fn collect_from(
        &mut self,
        generation: u64,
        profiles: Vec<ConnectionProfile>,
        cx: &mut Context<Self>,
    ) {
        if generation != self.generation || !matches!(self.work, Work::Preparing) {
            return;
        }
        let names: Vec<String> = self
            .databases_input
            .read(cx)
            .value()
            .split(',')
            .map(|d| d.trim().to_string())
            .filter(|d| !d.is_empty())
            .collect();
        let databases = if names.is_empty() {
            DatabaseChoice::All
        } else {
            DatabaseChoice::Named(names)
        };
        let executor = RoutedQueries(
            profiles
                .iter()
                .map(|p| (p.id, self.router.services_for(p).queries.clone()))
                .collect(),
        );
        let targets: Vec<CollectTarget> = profiles
            .into_iter()
            .map(|profile| CollectTarget {
                profile,
                databases: databases.clone(),
            })
            .collect();
        let options = CollectOptions {
            name: self.name_input.read(cx).value().trim().to_string(),
            skip_system_databases: self.skip_system,
            imported_groups: self.groups.as_ref().map(|(_, g)| g.clone()),
            tool_version: env!("CARGO_PKG_VERSION").to_string(),
            ..Default::default()
        };
        let cancel = CancelToken::new();
        self.cancel = Some(cancel.clone());
        self.work = Work::Collecting(None);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let task = crate::run_on_tokio(async move {
            collect(&executor, &targets, &options, &cancel, &|progress| {
                let _ = tx.send(progress);
            })
            .await
        });
        cx.spawn(async move |this, cx| {
            // The channel closes when collection ends and drops its sender.
            while let Some(progress) = rx.recv().await {
                this.update(cx, |this, cx| {
                    if this.generation == generation {
                        this.work = Work::Collecting(Some(progress));
                        cx.notify();
                    }
                })
                .ok();
            }
            let outcome = task.await;
            this.update(cx, |this, cx| this.finish(generation, outcome, cx))
                .ok();
        })
        .detach();
        cx.notify();
    }

    fn finish(
        &mut self,
        generation: u64,
        outcome: Result<AccessReview, CollectError>,
        cx: &mut Context<Self>,
    ) {
        if self.generation != generation {
            return;
        }
        self.work = Work::Idle;
        self.cancel = None;
        match outcome {
            Ok(review) => {
                let incomplete = review.is_incomplete();
                let count = review.items.len().to_string();
                let previous = self.latest_like(&review);
                self.show(review, cx);
                self.page = Page::Access;
                if incomplete {
                    self.fail(
                        "access_review.status.collected_incomplete",
                        &[("count", &count)],
                    );
                } else {
                    self.say("access_review.status.collected", &[("count", &count)]);
                }
                self.save(cx);
                if let Some(id) = previous {
                    self.load_baseline(id, cx);
                }
            }
            Err(CollectError::Cancelled) => self.say("access_review.status.cancelled", &[]),
            Err(e) => self.fail(
                "access_review.errors.collect_failed",
                &[("error", &e.to_string())],
            ),
        }
        cx.notify();
    }

    /// The newest saved review of any of the same servers: the likely one to compare with.
    fn latest_like(&self, review: &AccessReview) -> Option<String> {
        self.saved
            .iter()
            .find(|s| {
                s.id != review.library_id()
                    && review
                        .servers
                        .iter()
                        .any(|server| s.servers.contains(&server.address))
            })
            .map(|s| s.id.clone())
    }

    /// The key in the library of the review on screen.
    fn shown_id(&self) -> Option<String> {
        self.review.as_ref().map(|r| r.library_id().to_string())
    }

    fn show(&mut self, review: AccessReview, cx: &mut Context<Self>) {
        self.review = Some(review);
        self.ticket = 0;
        self.baseline = None;
        self.sheet_questions = None;
        self.ticked_groups.clear();
        self.filter = AccessFilter::All;
        self.search_outdated = true;
        self.recompare(cx);
    }

    fn search_text(&self, cx: &App) -> String {
        if self.search_outdated {
            return String::new();
        }
        self.search_input.read(cx).value().to_string()
    }

    fn empty_outdated_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.search_outdated {
            self.search_outdated = false;
            self.search_input
                .update(cx, |input, cx| input.set_value("", window, cx));
        }
    }

    fn recompare(&mut self, cx: &mut Context<Self>) {
        self.comparison = match (&self.baseline, &self.review) {
            (Some(b), Some(r)) => Some(compare_reviews(b, r, &[], &today())),
            _ => None,
        };
        if let (Some(c), Some(r)) = (&self.comparison, &mut self.review) {
            r.baseline = Some(c.baseline.clone());
        }
        self.rebuild_access_grid(cx);
        self.rebuild_changes_grid(cx);
    }

    // ---- library ----

    fn refresh_saved(&mut self, cx: &mut Context<Self>) {
        let Some(store) = self.store.clone() else {
            return;
        };
        let saves = self.saves.clone();
        let task = cx.background_spawn(async move { saves.list(&store) });
        cx.spawn(async move |this, cx| {
            let outcome = task.await;
            this.update(cx, |this, cx| {
                match outcome {
                    Ok((saved, unreadable)) => {
                        this.saved = saved;
                        this.unreadable = unreadable;
                    }
                    Err(e) => this.fail(
                        "access_review.errors.library_failed",
                        &[("error", &e.to_string())],
                    ),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Saves in the background. Closing the tab or the app writes what is still waiting.
    fn save(&mut self, cx: &mut Context<Self>) {
        // The last save may have become a second copy that this tab has not heard of yet.
        self.adopt_landed(cx);
        if let Some(review) = self.review.clone() {
            let (saved, ticket) = self.saves.add(review);
            self.ticket = ticket;
            self.adopt(saved, cx);
            self.write_waiting(cx);
        }
    }

    fn adopt_landed(&mut self, cx: &mut Context<Self>) {
        let landed = self
            .shown_id()
            .and_then(|id| self.saves.landed(&id, self.ticket));
        if let Some(saved) = landed {
            self.adopt(saved, cx);
        }
    }

    /// Shows what the review on screen has become when somebody decided on it elsewhere: in
    /// another window, or in another SQLly. What was decided here since then stays.
    fn adopt(&mut self, saved: Saved, cx: &mut Context<Self>) {
        let Some(mine) = &self.review else {
            return;
        };
        if saved.kept == Kept::Alone {
            return;
        }
        let Some(review) = merge(&saved.review, mine) else {
            return;
        };
        let before = mine.library_id().to_string();
        let accepted = review.acceptances != mine.acceptances;
        if before == review.library_id() && !accepted && review.decisions == mine.decisions {
            return;
        }
        let (id, name) = (review.library_id().to_string(), review.library_name());
        self.review = Some(review);
        if let Some(questions) = &mut self.sheet_questions
            && questions.review_id == before
        {
            questions.review_id = id;
        }
        if accepted {
            // The comparison names who accepted another server.
            self.recompare(cx);
        } else {
            self.update_decision_cells(cx);
        }
        match saved.kept {
            Kept::Alone | Kept::Merged => self.say("access_review.status.decisions_merged", &[]),
            Kept::Both => self.fail(
                "access_review.status.decisions_kept_both",
                &[("name", &name)],
            ),
            Kept::Unread => self.fail("access_review.status.saved_copy_unread", &[("name", &name)]),
        }
        cx.notify();
    }

    /// Also what an earlier attempt could not write.
    fn write_waiting(&mut self, cx: &mut Context<Self>) {
        let Some(store) = self.store.clone() else {
            return;
        };
        let saves = self.saves.clone();
        let task = cx.background_spawn(async move { saves.write_all(&store) });
        cx.spawn(async move |this, cx| {
            task.await;
            this.update(cx, |this, cx| {
                this.adopt_landed(cx);
                this.refresh_saved(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Writes what is still waiting before returning: a decision must not go with its tab.
    fn flush_saves(&self) {
        if let Some(store) = &self.store {
            self.saves.write_all(store);
        }
    }

    fn load(
        &mut self,
        id: String,
        then: impl FnOnce(&mut Self, AccessReview, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) {
        let Some(store) = self.store.clone() else {
            return;
        };
        let saves = self.saves.clone();
        let task = cx.background_spawn(async move { saves.load(&store, &id) });
        cx.spawn(async move |this, cx| {
            let outcome = task.await;
            this.update(cx, |this, cx| {
                match outcome {
                    Ok((review, true)) => then(this, review, cx),
                    Ok(_) => this.fail("access_review.errors.file_altered", &[]),
                    Err(e) => this.fail(
                        "access_review.errors.library_failed",
                        &[("error", &e.to_string())],
                    ),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Opens a saved review, or goes to the tab that already has it.
    pub(crate) fn open_saved(&mut self, id: String, cx: &mut Context<Self>) {
        match self.other_tab(&id, cx) {
            Some(other) => self.go_to(&other, cx),
            None => self.load(id, Self::show_saved, cx),
        }
    }

    /// Another tab, in any window, that shows this copy of the same library.
    fn other_tab(&self, id: &str, cx: &Context<Self>) -> Option<Entity<Self>> {
        let root = |v: &Self| v.store.as_ref().map(|s| s.root().to_path_buf());
        let mine = root(self);
        let open = cx.try_global::<OpenTabs>()?;
        (open.0.iter())
            .filter(|tab| tab.entity_id() != cx.entity_id())
            .filter_map(WeakEntity::upgrade)
            .find(|tab| {
                let tab = tab.read(cx);
                tab.shown_id().as_deref() == Some(id) && root(tab) == mine
            })
    }

    fn go_to(&mut self, other: &Entity<Self>, cx: &mut Context<Self>) {
        other.update(cx, |tab, cx| {
            if tab.page == Page::Setup {
                tab.page = Page::Access;
            }
            cx.emit(AccessReviewEvent::BringForward);
            cx.notify();
        });
        self.say("access_review.status.open_in_other_window", &[]);
        cx.notify();
    }

    #[cfg(test)]
    pub fn show_for_test(&mut self, review: AccessReview, cx: &mut Context<Self>) {
        self.show(review, cx);
    }

    fn show_saved(&mut self, review: AccessReview, cx: &mut Context<Self>) {
        let earlier = (review.baseline.as_ref()).map(|b| b.library_id().to_string());
        self.show(review, cx);
        self.page = Page::Access;
        self.status = None;
        if let Some(id) = earlier.filter(|id| self.saved.iter().any(|s| s.id == *id)) {
            self.load_baseline(id, cx);
        }
    }

    /// Opens a review file. The library may have a copy of it with decisions of its own.
    fn take_file(&mut self, file: String, review: AccessReview, cx: &mut Context<Self>) {
        let (saves, store) = (self.saves.clone(), self.store.clone());
        let name = file.clone();
        let task =
            cx.background_spawn(async move { saves.take_file(store.as_ref(), review, &name) });
        cx.spawn(async move |this, cx| {
            let (review, taken) = task.await;
            this.update(cx, |this, cx| {
                let count = current_decisions(&review).len().to_string();
                match this.other_tab(review.library_id(), cx) {
                    Some(other) => {
                        other.update(cx, |tab, cx| {
                            let kept = Kept::Merged;
                            tab.adopt(Saved { review, kept }, cx);
                            tab.say_taken(taken, &file, &count);
                        });
                        this.go_to(&other, cx);
                    }
                    None => {
                        this.show_saved(review, cx);
                        this.say_taken(taken, &file, &count);
                    }
                }
                this.write_waiting(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn say_taken(&mut self, taken: Taken, file: &str, count: &str) {
        match taken {
            Taken::New => {}
            Taken::Saved => self.say(
                "access_review.status.file_already_saved",
                &[("count", count)],
            ),
            Taken::Updated => self.say("access_review.status.file_newer", &[("file", file)]),
            Taken::Both => self.fail("access_review.status.file_kept_both", &[("file", file)]),
            Taken::Unchecked => self.fail("access_review.status.file_unchecked", &[("file", file)]),
        }
    }

    fn load_baseline(&mut self, id: String, cx: &mut Context<Self>) {
        let current = self.shown_id();
        self.load(
            id,
            move |this, baseline, cx| {
                // Another review may have been opened while this one loaded.
                if this.shown_id() == current {
                    this.baseline = Some(baseline);
                    this.recompare(cx);
                    this.save(cx);
                }
            },
            cx,
        );
    }

    fn delete_saved(&mut self, id: String, cx: &mut Context<Self>) {
        if self.confirm_delete.as_ref() != Some(&id) {
            self.confirm_delete = Some(id);
            cx.notify();
            return;
        }
        self.confirm_delete = None;
        if let Some(store) = &self.store
            && let Err(e) = self.saves.delete(store, &id)
        {
            self.fail(
                "access_review.errors.library_failed",
                &[("error", &e.to_string())],
            );
        }
        self.refresh_saved(cx);
        cx.notify();
    }

    // ---- decisions ----

    /// Keys of the rows selected in the access grid.
    fn selected_keys(&self, cx: &gpui::App) -> Vec<String> {
        let (Some(grid), Some(review)) = (&self.access_grid, &self.review) else {
            return Vec::new();
        };
        let state = grid.read(cx).state.read(cx);
        let mut rows = state.selected_rows();
        if rows.is_empty() {
            rows = state.selected_cells().into_iter().map(|(r, _)| r).collect();
        }
        rows.sort_unstable();
        rows.dedup();
        rows.into_iter()
            .filter_map(|r| state.resident_row_for_display(r))
            .filter_map(|r| self.visible.get(r))
            .map(|&i| review.items[i].key.clone())
            .collect()
    }

    fn decide(&mut self, decision: Decision, cx: &mut Context<Self>) {
        let keys = self.selected_keys(cx);
        let reviewer = self.reviewer_input.read(cx).value().to_string();
        let note = self.note_input.read(cx).value().to_string();
        let Some(review) = &mut self.review else {
            return;
        };
        match record_decision(review, &keys, decision, &reviewer, &note, &now()) {
            Ok(()) => {
                let count = keys.len().to_string();
                self.say("access_review.status.decided", &[("count", &count)]);
                self.update_decision_cells(cx);
                self.save(cx);
            }
            Err(DecisionError::NoReviewer) => {
                self.fail("access_review.errors.reviewer_required", &[]);
            }
            Err(DecisionError::NothingSelected) => {
                self.fail("access_review.errors.selection_required", &[]);
            }
            Err(e @ DecisionError::UnknownItem { .. }) => self.fail(
                "access_review.errors.decision_failed",
                &[("error", &e.to_string())],
            ),
        }
        cx.notify();
    }

    /// Records that the reviewer takes this review with these limits.
    fn accept(&mut self, kind: GapKind, cx: &mut Context<Self>) {
        let name = self.reviewer_input.read(cx).value().to_string();
        let reason = self.accept_reason_input.read(cx).value().to_string();
        let groups: Vec<String> = match kind {
            GapKind::UnreadGroups => self.ticked_groups.iter().cloned().collect(),
            _ => Vec::new(),
        };
        if kind == GapKind::UnreadGroups && groups.is_empty() {
            self.fail("access_review.errors.accept_tick_group", &[]);
            cx.notify();
            return;
        }
        let Some(review) = &mut self.review else {
            return;
        };
        let accepted = match (kind, &self.comparison) {
            (GapKind::OtherServer, Some(c)) => {
                accept_other_servers(review, c, &name, &reason, &now())
            }
            _ => accept_gaps(review, &[kind], &groups, &name, &reason, &now()).map(|_| ()),
        };
        match accepted {
            Ok(()) => {
                if kind == GapKind::UnreadGroups {
                    self.ticked_groups.clear();
                }
                if kind == GapKind::OtherServer {
                    // The comparison names who accepted it.
                    self.recompare(cx);
                }
                self.say("access_review.status.limit_accepted", &[]);
                self.save(cx);
            }
            Err(AcceptError::NoReason) => {
                self.fail("access_review.errors.accept_reason_required", &[]);
            }
            Err(AcceptError::NoName) => {
                self.fail("access_review.errors.accept_name_required", &[]);
            }
            // A second click on a button that is about to go.
            Err(AcceptError::NothingOpen) => {}
        }
        cx.notify();
    }

    // ---- grids ----

    fn compute_visible(&self, search: &str) -> Vec<usize> {
        let Some(review) = &self.review else {
            return Vec::new();
        };
        let decided = current_decisions(review);
        let new: BTreeSet<&str> = self
            .comparison
            .iter()
            .flat_map(|c| &c.changes)
            .filter(|c| matches!(c.kind, ChangeKind::Added | ChangeKind::Escalated))
            .filter_map(|c| c.item_key.as_deref())
            .collect();
        let search = search.trim().to_lowercase();
        review
            .items
            .iter()
            .enumerate()
            .filter(|(_, i)| self.show_builtin || !i.has_flag(AccountFlag::System))
            .filter(|(_, i)| match self.filter {
                AccessFilter::All => true,
                AccessFilter::Undecided => !decided.contains_key(&i.key),
                AccessFilter::Elevated => i.is_elevated(),
                AccessFilter::Flagged => render::has_account_problem(i),
                AccessFilter::New => new.contains(i.key.as_str()),
            })
            .filter(|(_, i)| {
                search.is_empty()
                    || i.flags.iter().any(|f| {
                        localization::text(render::flag_key(*f))
                            .to_lowercase()
                            .contains(&search)
                    })
                    || [
                        i.principal.as_str(),
                        i.server.as_str(),
                        i.database.as_deref().unwrap_or(""),
                        &render::right_text(i),
                    ]
                    .iter()
                    .any(|t| t.to_lowercase().contains(&search))
            })
            .map(|(n, _)| n)
            .collect()
    }

    fn rebuild_access_grid(&mut self, cx: &mut Context<Self>) {
        self.grid_language = localization::chrome_revision();
        let search = self.search_text(cx);
        self.visible = self.compute_visible(&search);
        self.access_grid = None;
        let Some(review) = &self.review else {
            return;
        };
        if self.visible.is_empty() {
            return;
        }
        let decided = current_decisions(review);
        let earlier = self
            .baseline
            .as_ref()
            .map(current_decisions)
            .unwrap_or_default();
        let rows =
            self.visible
                .iter()
                .map(|&n| {
                    let i = &review.items[n];
                    let [decision, reviewer, note] = decision_cells(decided.get(&i.key).copied());
                    let flags: Vec<String> = i
                        .flags
                        .iter()
                        .map(|f| localization::text(render::flag_key(*f)))
                        .collect();
                    vec![
                        decision,
                        text(&i.principal),
                        text(&render::right_text(i)),
                        text(&if i.denied {
                            String::new()
                        } else {
                            localization::text(render::elevation_key(i.elevation))
                        }),
                        text(&render::people_label(review, i)),
                        text(&flags.join(", ")),
                        text(&i.server),
                        text(&i.database.clone().unwrap_or_else(|| {
                            localization::text("access_review.access.server_wide")
                        })),
                        reviewer,
                        note,
                        text(
                            &earlier
                                .get(&i.key)
                                .map(|d| localization::text(render::decision_key(d.decision)))
                                .unwrap_or_default(),
                        ),
                    ]
                })
                .collect();
        let set = ToolQuerySet {
            columns: columns([
                localization::text("access_review.access.column_decision"),
                localization::text("access_review.access.column_account"),
                localization::text("access_review.access.column_access"),
                localization::text("access_review.access.column_elevated"),
                localization::text("access_review.access.column_people"),
                localization::text("access_review.access.column_flags"),
                localization::text("access_review.access.column_server"),
                localization::text("access_review.access.column_database"),
                localization::text("access_review.access.column_reviewer"),
                localization::text("access_review.access.column_note"),
                localization::text("access_review.access.column_last_time"),
            ]),
            rows,
        };
        self.access_grid = build_result_grid(&set, cx);
        if let Some(grid) = &self.access_grid {
            // The detail pane follows the selection.
            let state = grid.read(cx).state.clone();
            cx.observe(&state, |_, _, cx| cx.notify()).detach();
        }
    }

    /// Rewrites the decision columns in place, keeping scroll position, sort and selection.
    fn update_decision_cells(&mut self, cx: &mut Context<Self>) {
        let (Some(grid), Some(review)) = (&self.access_grid, &self.review) else {
            return;
        };
        let decided = current_decisions(review);
        let cells: Vec<[CellValue; 3]> = self
            .visible
            .iter()
            .map(|&n| decision_cells(decided.get(&review.items[n].key).copied()))
            .collect();
        let state = grid.read(cx).state.clone();
        state.update(cx, |state, cx| {
            for (row, [decision, reviewer, note]) in state.data.rows.iter_mut().zip(cells) {
                row[0] = crate::grid_bridge::convert_cell(&decision);
                row[8] = crate::grid_bridge::convert_cell(&reviewer);
                row[9] = crate::grid_bridge::convert_cell(&note);
            }
            cx.notify();
        });
    }

    fn rebuild_changes_grid(&mut self, cx: &mut Context<Self>) {
        self.changes_grid = None;
        let Some(c) = self.comparison.as_ref().filter(|c| !c.changes.is_empty()) else {
            return;
        };
        let rows = c
            .changes
            .iter()
            .map(|x| {
                vec![
                    text(&localization::text(render::change_key(x.kind))),
                    text(&x.principal),
                    text(&x.entitlement),
                    text(&render::except(x.resource_without_except(), &x.except)),
                    text(&localization::text(render::elevation_key(x.elevation))),
                    text(&x.server),
                    text(&x.database.clone().unwrap_or_else(|| {
                        localization::text("access_review.changes.server_wide")
                    })),
                    text(&render::notice_line(&x.detail)),
                ]
            })
            .collect();
        let set = ToolQuerySet {
            columns: columns([
                localization::text("access_review.changes.column_change"),
                localization::text("access_review.changes.column_account"),
                localization::text("access_review.changes.column_right"),
                localization::text("access_review.changes.column_resource"),
                localization::text("access_review.changes.column_elevated"),
                localization::text("access_review.changes.column_server"),
                localization::text("access_review.changes.column_database"),
                localization::text("access_review.changes.column_detail"),
            ]),
            rows,
        };
        self.changes_grid = build_result_grid(&set, cx);
    }

    // ---- files ----

    fn choose_groups(&mut self, cx: &mut Context<Self>) {
        self.open_file(cx, |this, name, contents, _| {
            match utf8(&contents).and_then(|c| parse_group_file(&c)) {
                Ok(groups) => {
                    let count = groups.len().to_string();
                    this.say(
                        "access_review.status.groups_loaded",
                        &[("count", &count), ("file", &name)],
                    );
                    this.groups = Some((name, groups));
                }
                Err(e) => this.fail(
                    "access_review.errors.file_failed",
                    &[("file", &name), ("error", &e)],
                ),
            }
        });
    }

    fn open_review_file(&mut self, cx: &mut Context<Self>) {
        self.open_file(cx, |this, name, contents, cx| {
            let review = utf8(&contents)
                .and_then(|c| AccessReview::from_json(&c).map_err(|e| e.to_string()));
            match review {
                Ok((review, integrity)) if integrity.is_intact() => {
                    this.take_file(name, review, cx);
                }
                Ok(_) => this.fail("access_review.errors.file_altered", &[]),
                Err(e) => this.fail(
                    "access_review.errors.file_failed",
                    &[("file", &name), ("error", &e)],
                ),
            }
        });
    }

    fn import_sheet(&mut self, cx: &mut Context<Self>) {
        let review_id = self.shown_id();
        self.open_file(cx, move |this, name, sheet, cx| {
            // Another review may have been opened while the file was chosen.
            if this.shown_id() == review_id {
                this.apply_sheet(&name, sheet, false, cx);
            }
        });
    }

    fn apply_sheet(
        &mut self,
        file: &str,
        sheet: Vec<u8>,
        take_changed_notes: bool,
        cx: &mut Context<Self>,
    ) {
        self.sheet_questions = None;
        let reviewer = self.reviewer_input.read(cx).value().to_string();
        let Some(review) = &mut self.review else {
            return;
        };
        match apply_decision_sheet(review, &sheet, &reviewer, take_changed_notes, &now()) {
            Ok(import) => {
                if !import.questions.is_empty() {
                    self.sheet_questions = Some(SheetQuestions {
                        review_id: review.library_id().to_string(),
                        file: file.to_string(),
                        sheet,
                        questions: import.questions,
                    });
                }
                let count = import.applied.to_string();
                self.say("access_review.status.sheet_imported", &[("count", &count)]);
                self.rebuild_access_grid(cx);
                self.save(cx);
            }
            Err(e) => {
                let error = match e {
                    // A long list does not fit the status line; the first rows say enough.
                    SheetError::Rows { problems } if problems.len() > 3 => {
                        format!("{}; +{}", problems[..3].join("; "), problems.len() - 3)
                    }
                    SheetError::Rows { problems } => problems.join("; "),
                    e => e.to_string(),
                };
                self.fail(
                    "access_review.errors.sheet_failed",
                    &[("file", file), ("error", &error)],
                );
            }
        }
        cx.notify();
    }

    /// The person says the changed names and notes are meant, or leaves what is on record.
    fn answer_sheet_questions(&mut self, take: bool, cx: &mut Context<Self>) {
        let current = self.shown_id();
        if let Some(q) = self.sheet_questions.take()
            && take
            && Some(&q.review_id) == current.as_ref()
        {
            self.apply_sheet(&q.file, q.sheet, true, cx);
        }
        cx.notify();
    }

    fn open_file(
        &mut self,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, String, Vec<u8>, &mut Context<Self>) + 'static,
    ) {
        let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let read = cx
                .background_spawn(async move { std::fs::read(&path) })
                .await;
            this.update(cx, |this, cx| {
                match read {
                    Ok(contents) => then(this, name, contents, cx),
                    Err(e) => this.fail(
                        "access_review.errors.file_failed",
                        &[("file", &name), ("error", &e.to_string())],
                    ),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn save_file(&mut self, name: String, contents: String, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_new_path(&crate::results::default_export_directory(), Some(&name));
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(path))) = rx.await else {
                return;
            };
            let shown = path.display().to_string();
            let written = cx
                .background_spawn(async move { save_picked(&path, &contents) })
                .await;
            this.update(cx, |this, cx| {
                this.report_written(&shown, written);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn report_written(&mut self, path: &str, written: std::io::Result<()>) {
        match written {
            Ok(()) => self.say("access_review.status.file_saved", &[("path", path)]),
            Err(e) => self.fail(
                "access_review.errors.file_failed",
                &[("file", path), ("error", &e.to_string())],
            ),
        }
    }

    fn export_sheet(&mut self, cx: &mut Context<Self>) {
        if let Some(review) = &self.review {
            let sheet = decision_sheet_csv(review, self.baseline.as_ref());
            self.save_file("access-review-decisions.csv".to_string(), sheet, cx);
        }
    }

    fn export_review(&mut self, cx: &mut Context<Self>) {
        if let Some(review) = &self.review {
            self.save_file("access-review.json".to_string(), review.to_json(), cx);
        }
    }

    fn revoke_text(&self) -> Option<String> {
        let scripts = build_revoke_script(self.review.as_ref()?);
        let texts: Vec<String> = scripts.into_iter().map(|s| s.text).collect();
        (!texts.is_empty()).then(|| texts.join("\n"))
    }

    fn save_revoke_script(&mut self, cx: &mut Context<Self>) {
        if let Some(script) = self.revoke_text() {
            self.save_file("revoke-script.sql".to_string(), script, cx);
        }
    }

    fn copy_revoke_script(&mut self, cx: &mut Context<Self>) {
        if let Some(script) = self.revoke_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(script));
            self.say("access_review.status.script_copied", &[]);
            cx.notify();
        }
    }

    /// Writes the evidence files into a new folder inside the one the user picks.
    fn write_evidence(&mut self, cx: &mut Context<Self>) {
        let Some(review) = self.review.clone() else {
            return;
        };
        let (comparison, baseline) = (self.comparison.clone(), self.baseline.clone());
        let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: None,
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            let Some(parent) = paths.into_iter().next() else {
                return;
            };
            let written = crate::run_on_tokio(async move {
                let pack =
                    build_evidence_pack(&review, comparison.as_ref(), baseline.as_ref(), &now());
                let stamp = chrono::Utc::now().format("%Y%m%d-%H%M%S");
                let folder: PathBuf = parent.join(format!("access-review-{stamp}"));
                std::fs::create_dir(&folder)?;
                let files = pack.files.iter().try_for_each(|file| {
                    write_private(&folder.join(&file.name), file.contents.as_bytes(), false)
                });
                if let Err(e) = files {
                    // Part of the evidence must not be mistaken for all of it.
                    let _ = remove_dir_all(&folder);
                    return Err(e);
                }
                Ok::<_, std::io::Error>((folder, pack.manifest_sha256))
            })
            .await;
            this.update(cx, |this, cx| {
                match written {
                    Ok((folder, hash)) => {
                        let folder = folder.display().to_string();
                        this.say(
                            "access_review.status.evidence_written",
                            &[("path", &folder), ("hash", &hash)],
                        );
                    }
                    Err(e) => this.fail(
                        "access_review.errors.evidence_failed",
                        &[("error", &e.to_string())],
                    ),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

fn reviewable(profiles: Vec<ConnectionProfile>) -> Vec<ConnectionProfile> {
    profiles
        .into_iter()
        .filter(|p| supports_engine(p.database_type))
        .collect()
}

fn utf8(contents: &[u8]) -> Result<String, String> {
    match std::str::from_utf8(contents) {
        Ok(text) => Ok(text.to_string()),
        Err(e) => Err(e.to_string()),
    }
}

/// For a file the user picked. The sandbox of the App Store edition allows that file and nothing
/// beside it, so only there it is written in place.
fn save_picked(path: &std::path::Path, contents: &str) -> std::io::Result<()> {
    if crate::distribution::is_app_store() {
        return write_in_place(path, contents);
    }
    write_private(path, contents.as_bytes(), true)
}

/// A review lists every account on a server, so only this user may read a file created here.
fn write_in_place(path: &std::path::Path, contents: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path)?.write_all(contents.as_bytes())
}

fn text(value: &str) -> CellValue {
    CellValue::String(value.to_string())
}

fn columns<const N: usize>(names: [String; N]) -> Vec<ResultColumn> {
    names
        .into_iter()
        .map(|name| ResultColumn {
            name,
            data_type: "nvarchar".to_string(),
            nullable: true,
        })
        .collect()
}

/// Decision, reviewer and note.
fn decision_cells(
    record: Option<&sqlly_services::access_review::DecisionRecord>,
) -> [CellValue; 3] {
    match record {
        Some(r) => [
            text(&localization::text(render::decision_key(r.decision))),
            text(&r.reviewer),
            text(&r.note),
        ],
        None => [text(""), text(""), text("")],
    }
}
