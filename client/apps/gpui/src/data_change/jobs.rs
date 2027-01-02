//! The background work: databases, request files, names and keys.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui::{AppContext as _, Context, Window};
use sqlly_core::{ConnectionProfile, DisplayMessage};
use sqlly_services::data_change::{
    self as service, Change, ChangeError, ChangeRequest, ChangeResult, ChangeStore, Identity,
    Masks, People, Preview, RequestDraft, RunContext, RunOutcome, RunRecord, RunReport, UndoCopy,
    request::DEFAULT_VALID_HOURS, trigger_may_write,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{DataChangeView, Draft, Finished, Page, Task, saved_connections};
use crate::localization::deferred_text;
use crate::tool_dialog::run_async_service;

/// Who this person is and whom they trust.
#[derive(Clone, Default)]
pub(super) struct Crew {
    pub people: People,
    pub me: Option<Identity>,
    pub name: String,
}

impl Crew {
    fn load(store: &ChangeStore) -> ChangeResult<Self> {
        let name = store.my_name();
        Ok(Crew {
            people: People::read(&store.people_path())?,
            me: Identity::load(store.secrets(), &name)?,
            name,
        })
    }
}

pub(super) struct HistoryRow {
    pub record: RunRecord,
    pub has_images: bool,
}

enum Source {
    Statement(String),
    Undo(Uuid),
}

fn stopped() -> ChangeError {
    ChangeError(deferred_text("services.data_change.errors.cancelled"))
}

/// Reads the preview, then again without the masked columns if there are any,
/// so their values never get into the request.
async fn read_preview(
    profile: ConnectionProfile,
    source: Source,
    store: Arc<ChangeStore>,
    masks: Masks,
) -> ChangeResult<Preview> {
    let images = match &source {
        Source::Undo(run) => Some(store.images(*run)?),
        Source::Statement(_) => None,
    };
    match (&source, &images) {
        (Source::Undo(_), Some(images)) => masks.undo_preview(&profile, images).await,
        (Source::Undo(_), None) => Err(ChangeError(deferred_text(
            "services.data_change.errors.no_images",
        ))),
        (Source::Statement(sql), _) => masks.preview(&profile, sql).await,
    }
}

/// The request as its file holds it now, which must still be the one shown.
fn reread(path: &Path, shown: &ChangeRequest) -> ChangeResult<ChangeRequest> {
    let now = ChangeRequest::read(path)?;
    if now.body != shown.body || now.signed != shown.signed {
        return Err(ChangeError(deferred_text(
            "data_change.errors.file_changed",
        )));
    }
    Ok(now)
}

struct RunJob {
    profile: ConnectionProfile,
    request: ChangeRequest,
    path: Option<PathBuf>,
    store: Arc<ChangeStore>,
    masks: Masks,
    cancel: CancellationToken,
}

struct RunDone {
    request: ChangeRequest,
    report: RunReport,
    receipt_error: Option<DisplayMessage>,
}

async fn run_job(job: RunJob) -> ChangeResult<RunDone> {
    let mut request = match &job.path {
        Some(path) => reread(path, &job.request)?,
        None => job.request,
    };
    let crew = Crew::load(&job.store)?;
    // The service has a connection of its own.
    let (sql, what) = match &request.body.change {
        Change::Statement { sql } => (Some(sql.as_str()), "change request"),
        Change::Restore { .. } => (None, "rows of a change request put back"),
    };
    let what = format!("{what} {}", request.body.id);
    crate::app::production_rules::admit_change(&job.profile, sql, &what)
        .await
        .map_err(ChangeError)?;
    let report = service::run(
        &job.profile,
        &request,
        RunContext {
            store: &job.store,
            people: &crew.people,
            me: crew.me.as_ref(),
            require_second_person: job.profile.require_approved_changes,
            ran_by: crew.name.clone(),
            undo_copy: UndoCopy::Encrypted,
            restore_from: None,
            masks: job.masks,
            cancel: job.cancel,
        },
    )
    .await;
    use crate::app::production_rules::{change_failed, change_unseen};
    match report.as_ref().map(|report| &report.outcome) {
        Ok(RunOutcome::Committed) => {}
        Ok(RunOutcome::Unknown) => change_unseen(&job.profile, sql, &what).await,
        Ok(RunOutcome::RolledBack(_)) | Err(_) => change_failed(&job.profile, sql, &what).await,
    }
    let report = report?;
    let mut receipt_error = None;
    if let Some(receipt) = report.receipt.clone() {
        request.receipts.push(receipt);
        if let Some(path) = &job.path {
            receipt_error = request.write(path).err().map(|error| error.0);
        }
    }
    Ok(RunDone {
        request,
        report,
        receipt_error,
    })
}

fn is_undo(change: &Change) -> bool {
    matches!(change, Change::Restore { .. })
}

/// `masks` and the columns with a Mask format in Settings.
pub(super) fn app_masks(masks: Masks) -> Masks {
    masks.also_hiding(&crate::tool_dialog::mask_formats())
}

impl DataChangeView {
    /// The masks saved now for something on `profile`. Without the rules only
    /// an undo goes on, with every value hidden.
    fn current_masks(
        &mut self,
        undoing: bool,
        profile: &ConnectionProfile,
        cx: &mut Context<Self>,
    ) -> ChangeResult<Masks> {
        let masks = match self.current_rules(cx) {
            Err(error) if !undoing => return Err(error),
            rules => Masks::for_undo(rules, profile),
        };
        Ok(app_masks(masks))
    }

    /// Ends the task under `ticket`, which did nothing yet.
    fn refuse_started(&mut self, ticket: u64, error: ChangeError, cx: &mut Context<Self>) {
        if self.finish(ticket) {
            self.tell(true, error.0, cx);
        }
    }

    /// Does the pending task on `profile`, which the workbench resolved and
    /// signed in. For a run it carries the policy in force now.
    pub(crate) fn begin(
        &mut self,
        ticket: u64,
        profile: ConnectionProfile,
        cx: &mut Context<Self>,
    ) {
        let Some(task) = self.waiting(ticket) else {
            return;
        };
        let Some(busy) = &mut self.busy else { return };
        busy.started = true;
        let cancel = busy.cancel.clone();
        self.review = None;
        match task {
            Task::Preview => {
                let sql = self.sql.read(cx).value().to_string();
                self.begin_preview(ticket, profile, Source::Statement(sql), cancel, cx);
            }
            Task::Undo(run) => {
                self.begin_preview(ticket, profile, Source::Undo(run), cancel, cx);
            }
            Task::Run => self.begin_run(ticket, profile, cancel, cx),
            Task::Settle(run) => self.begin_settle(ticket, profile, run, cx),
            Task::Local => {}
        }
        cx.notify();
    }

    fn begin_preview(
        &mut self,
        ticket: u64,
        mut profile: ConnectionProfile,
        source: Source,
        cancel: CancellationToken,
        cx: &mut Context<Self>,
    ) {
        profile.enforce_read_only = true;
        let undoing = matches!(source, Source::Undo(_));
        // Without the rules an undo is still shown, but none of its values.
        let masks = match self.current_masks(undoing, &profile, cx) {
            Ok(masks) => masks,
            Err(error) => return self.refuse_started(ticket, error, cx),
        };
        let work = read_preview(profile, source, self.store.clone(), masks);
        run_async_service(
            cx,
            async move {
                tokio::select! {
                    _ = cancel.cancelled() => Err(stopped()),
                    found = work => found,
                }
            },
            move |this, found, cx| {
                if !this.finish(ticket) {
                    return;
                }
                match found {
                    Ok(preview) => {
                        if undoing {
                            this.opened = None;
                            this.finished = None;
                            this.page = Page::Change;
                            this.reason_used = true;
                            this.forget_reason();
                            this.scroll_up();
                        }
                        this.show_all = false;
                        this.draft = Some(Draft { preview });
                        this.rebuild_grid(cx);
                    }
                    Err(error) => this.tell(true, error.0, cx),
                }
                cx.notify();
            },
        );
    }

    fn begin_run(
        &mut self,
        ticket: u64,
        profile: ConnectionProfile,
        cancel: CancellationToken,
        cx: &mut Context<Self>,
    ) {
        let Some(opened) = &self.opened else {
            self.finish(ticket);
            return;
        };
        let (request, path) = (opened.request.clone(), opened.path.clone());
        let undoing = is_undo(&request.body.change);
        // Before anything is sent to the database.
        let masks = match self.current_masks(undoing, &profile, cx) {
            Ok(masks) => masks,
            Err(error) => return self.refuse_started(ticket, error, cx),
        };
        let job = RunJob {
            profile,
            request,
            path,
            store: self.store.clone(),
            masks,
            cancel,
        };
        let running = crate::quit_question::begin(crate::quit_question::Work::DataChange, cx);
        let work = async move {
            let _running = running;
            run_job(job).await
        };
        run_async_service(cx, work, move |this, done, cx| {
            if !this.finish(ticket) {
                return;
            }
            match done {
                Ok(done) => {
                    this.finished = Some(Finished {
                        run: done.report.run,
                        outcome: done.report.outcome,
                        rows: done.report.rows,
                        also_changed: done.report.also_changed,
                        problem: done.report.problem.map(|error| error.0),
                        trigger: trigger_may_write(&done.request.body.effect.warnings),
                        receipt_error: done.receipt_error,
                    });
                    this.scroll_up();
                    if let Some(opened) = &mut this.opened {
                        opened.request = done.request;
                    }
                }
                Err(error) => {
                    let message = match &this.opened {
                        Some(opened) => {
                            super::text::safe_error(&error, &opened.request, this.crew.as_ref())
                        }
                        None => error.0,
                    };
                    this.tell(true, message, cx);
                }
            }
            this.assess(cx);
            this.load_history(cx);
            cx.notify();
        });
    }

    fn begin_settle(
        &mut self,
        ticket: u64,
        profile: ConnectionProfile,
        run: Uuid,
        cx: &mut Context<Self>,
    ) {
        let store = self.store.clone();
        // Only looks up how a run ended; the masks are for what an error quotes.
        let rules = self.current_rules(cx);
        let masks = app_masks(Masks::for_undo(rules, &profile));
        run_async_service(
            cx,
            async move {
                service::settle(&profile, &store, run, None)
                    .await
                    .map_err(|error| masks.error(error, "", None))
            },
            move |this, found, cx| {
                this.load_history(cx);
                if !this.finish(ticket) {
                    return;
                }
                match found {
                    Ok(outcome) => {
                        let message = match &outcome {
                            RunOutcome::Committed => deferred_text("data_change.settled.committed"),
                            RunOutcome::RolledBack(_) => {
                                deferred_text("data_change.settled.rolled_back")
                            }
                            RunOutcome::Unknown => deferred_text("data_change.settled.unknown"),
                        };
                        if let Some(finished) = &mut this.finished
                            && finished.run == run
                        {
                            finished.outcome = outcome;
                        }
                        this.tell(false, message, cx);
                    }
                    Err(error) => this.tell(true, error.0, cx),
                }
            },
        );
    }

    /// Runs `job` off the UI thread, one at a time.
    fn local<T: Send + 'static>(
        &mut self,
        cx: &mut Context<Self>,
        job: impl FnOnce(&ChangeStore) -> ChangeResult<T> + Send + 'static,
        done: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
    ) {
        let Some((ticket, _)) = self.start(Task::Local, true) else {
            return;
        };
        let store = self.store.clone();
        run_async_service(cx, async move { job(&store) }, move |this, result, cx| {
            if this.finish(ticket) {
                match result {
                    Ok(value) => done(this, value, cx),
                    Err(error) => this.tell(true, error.0, cx),
                }
                cx.notify();
            }
        });
        cx.notify();
    }

    fn request_draft(&self, cx: &gpui::App) -> Option<RequestDraft> {
        let preview = &self.draft.as_ref()?.preview;
        let ticket = self.work_item.read(cx).value().trim().to_string();
        Some(RequestDraft {
            reason: self.reason.read(cx).value().trim().to_string(),
            ticket: (!ticket.is_empty()).then_some(ticket),
            second_person: self.needs_second_person(),
            valid_hours: DEFAULT_VALID_HOURS,
            target: preview.target.clone(),
            change: preview.change.clone(),
            effect: preview.effect.clone(),
        })
    }

    /// Signs the preview as a request and writes it to `path`. Without a
    /// path it is run at once.
    pub(crate) fn create_request(&mut self, path: Option<PathBuf>, cx: &mut Context<Self>) {
        let Some(draft) = self.request_draft(cx) else {
            return;
        };
        if path.is_none() && draft.second_person {
            return;
        }
        // The rules or the connection's masks may have changed since the
        // preview, and the file would hold what they hide now.
        let checked = match self.current_profile() {
            Some(profile) => self
                .current_masks(is_undo(&draft.change), &profile, cx)
                .and_then(|m| m.check_shown(&draft.change, &draft.target, &draft.effect)),
            None => Err(ChangeError(deferred_text(
                "data_change.errors.connection_gone",
            ))),
        };
        if let Err(error) = checked {
            self.tell(true, error.0, cx);
            return;
        }
        self.local(
            cx,
            move |store| {
                let me = Identity::load_or_create(store.secrets(), &store.my_name())?;
                let request = ChangeRequest::create(draft, &me)?;
                if let Some(path) = &path {
                    request.write(path)?;
                }
                Ok((request, path, Crew::load(store)?))
            },
            |this, (request, path, crew), cx| {
                this.crew = Some(crew);
                this.reason_used = true;
                let run_now = path.is_none();
                this.show_request(request, path, cx);
                if run_now {
                    this.want(Task::Run, cx);
                } else {
                    this.tell(false, deferred_text("data_change.request.saved"), cx);
                }
            },
        );
    }

    pub(crate) fn save_request(&mut self, cx: &mut Context<Self>) {
        // Asked before the panel, so nobody picks a file for nothing.
        if let Err(error) = service::Identity::check_name(&self.store.my_name()) {
            self.tell(true, error.0, cx);
            return;
        }
        let Some(draft) = &self.draft else { return };
        let table: String = draft
            .preview
            .target
            .table
            .chars()
            .map(|c| if c.is_alphanumeric() { c } else { '-' })
            .take(40)
            .collect();
        let name = format!("{table}{}", service::request::FILE_SUFFIX);
        let folder = dirs::document_dir().unwrap_or_else(|| PathBuf::from("."));
        let digest = draft.preview.effect.after_digest.clone();
        let chosen = cx.prompt_for_new_path(&folder, Some(&name));
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(path))) = chosen.await {
                this.update(cx, |this, cx| {
                    // The preview may have been replaced while the panel was open.
                    let same = this
                        .draft
                        .as_ref()
                        .is_some_and(|d| d.preview.effect.after_digest == digest);
                    if same {
                        this.create_request(Some(path), cx);
                    }
                })
                .ok();
            }
        })
        .detach();
    }

    pub(super) fn choose_request(&mut self, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = chosen.await
                && let Some(path) = paths.into_iter().next()
            {
                this.update(cx, |this, cx| this.open_request(path, cx)).ok();
            }
        })
        .detach();
    }

    pub(crate) fn open_request(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if self.is_running() {
            return;
        }
        self.close_request(cx);
        let known = self.current_rules(cx).and(saved_connections());
        self.local(
            cx,
            move |store| {
                let request = ChangeRequest::read(&path)?;
                if !is_undo(&request.body.change) {
                    known?;
                }
                Ok((request, path, Crew::load(store)?))
            },
            |this, (request, path, crew), cx| {
                this.crew = Some(crew);
                this.show_request(request, Some(path), cx);
            },
        );
    }

    /// Signs a decision and writes it back to the request's file.
    pub(crate) fn decide(&mut self, approved: bool, cx: &mut Context<Self>) {
        let Some(opened) = &self.opened else { return };
        let Some(path) = opened.path.clone() else {
            return;
        };
        let shown = opened.request.clone();
        let comment = self.comment.read(cx).value().trim().to_string();
        if let Err(error) = self.current_rules(cx).and(saved_connections())
            && !is_undo(&shown.body.change)
        {
            self.tell(true, error.0, cx);
            return;
        }
        self.local(
            cx,
            move |store| {
                let mut request = reread(&path, &shown)?;
                let me = Identity::load_or_create(store.secrets(), &store.my_name())?;
                request.decide(&me, approved, &comment)?;
                request.write(&path)?;
                Ok((request, path, Crew::load(store)?))
            },
            move |this, (request, path, crew), cx| {
                this.crew = Some(crew);
                this.show_request(request, Some(path), cx);
                let message = if approved {
                    deferred_text("data_change.request.approval_saved")
                } else {
                    deferred_text("data_change.request.rejection_saved")
                };
                this.tell(false, message, cx);
            },
        );
    }

    pub(super) fn load_crew(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.store.clone();
        let task = cx.background_spawn(async move { Crew::load(&store) });
        cx.spawn_in(window, async move |this, cx| {
            let found = task.await;
            this.update_in(cx, |this, window, cx| {
                match found {
                    // An answer that arrives after an edit is out of date.
                    Ok(crew) if this.crew.is_none() => {
                        this.my_name.update(cx, |input, cx| {
                            input.set_value(crew.name.clone(), window, cx)
                        });
                        this.crew = Some(crew);
                        this.assess(cx);
                    }
                    Ok(_) => {}
                    Err(error) => this.crew_error = Some(error.0),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn crew_changed(&mut self, crew: Crew, cx: &mut Context<Self>) {
        self.crew = Some(crew);
        self.crew_error = None;
        self.assess(cx);
    }

    /// Saves the name and creates the signing key if there is none yet.
    pub(crate) fn save_my_name(&mut self, cx: &mut Context<Self>) {
        let name = self.my_name.read(cx).value().trim().to_string();
        self.local(
            cx,
            move |store| {
                Identity::load_or_create(store.secrets(), &name)?;
                store.set_my_name(&name)?;
                Crew::load(store)
            },
            |this, crew, cx| {
                this.crew_changed(crew, cx);
                this.tell(false, deferred_text("data_change.people.name_saved"), cx);
            },
        );
    }

    pub(crate) fn add_person(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.person_name.read(cx).value().to_string();
        let key = self.person_key.read(cx).value().to_string();
        let inputs = [self.person_name.clone(), self.person_key.clone()];
        let window = window.window_handle();
        self.local(
            cx,
            move |store| {
                let mut people = People::read(&store.people_path())?;
                people.add(&name, &key)?;
                people.write(&store.people_path())?;
                Crew::load(store)
            },
            move |this, crew, cx| {
                this.crew_changed(crew, cx);
                this.tell(false, deferred_text("data_change.people.person_added"), cx);
                cx.defer(move |cx| {
                    window
                        .update(cx, |_, window, cx| {
                            for input in inputs {
                                input.update(cx, |input, cx| input.set_value("", window, cx));
                            }
                        })
                        .ok();
                });
            },
        );
    }

    pub(super) fn remove_person(&mut self, key: String, cx: &mut Context<Self>) {
        self.local(
            cx,
            move |store| {
                let mut people = People::read(&store.people_path())?;
                people.remove(&key);
                people.write(&store.people_path())?;
                Crew::load(store)
            },
            |this, crew, cx| {
                this.crew_changed(crew, cx);
                this.tell(
                    false,
                    deferred_text("data_change.people.person_removed"),
                    cx,
                );
            },
        );
    }

    pub(super) fn load_history(&mut self, cx: &mut Context<Self>) {
        self.history_token += 1;
        let token = self.history_token;
        let store = self.store.clone();
        run_async_service(
            cx,
            async move {
                let runs = store.runs()?;
                Ok(runs
                    .into_iter()
                    .map(|record| HistoryRow {
                        has_images: store.has_images(record.last.run),
                        record,
                    })
                    .collect())
            },
            move |this, found: ChangeResult<Vec<HistoryRow>>, cx| {
                if this.history_token == token {
                    this.history = Some(found.map_err(|error| error.0));
                    cx.notify();
                }
            },
        );
    }

    pub(crate) fn copy_undo_script(&mut self, run: Uuid, cx: &mut Context<Self>) {
        // The script spells the values out, so every mask has to be known.
        let known = self.current_rules(cx);
        let (rules, saved) = match known.and_then(|rules| Ok((rules, saved_connections()?))) {
            Ok(known) => known,
            Err(error) => {
                self.tell(true, error.0, cx);
                return;
            }
        };
        let chosen = self.masks();
        let formats = crate::tool_dialog::mask_formats();
        self.local(
            cx,
            move |store| {
                let images = store.images(run)?;
                let run_on = Masks::for_run(rules, &saved, &images)?;
                run_on.also_hiding(&formats).undo_script(&images)?;
                chosen.undo_script(&images)
            },
            |this, script, cx| {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(script));
                this.tell(
                    false,
                    deferred_text("data_change.history.script_copied"),
                    cx,
                );
            },
        );
    }
}
