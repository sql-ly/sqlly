//! Export, and carrying out plans on any number of servers.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::StreamExt;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::error::{Result, SsrsError};
use crate::folder::{ConnectStrings, FolderLibrary, FolderWriter};
use crate::library::{Library, PortalItems, ReportServer, Wanted};
use crate::model::{
    CatalogItem, ItemKind, SharedSchedule, Subscription, is_under, parent_path, path_key,
};
use crate::plan::{
    Action, Desired, MissingLogin, OwnSubscription, Plan, PlannedItem, Reached, RetryItem,
    SourceKey, TargetMapping, TransferOptions, desired, fill, fit_sources, not_ours_for_sure,
    prepare, subscription_name, unsure_note, wanted_state,
};
use crate::rdl;
use crate::report::NameIndex;
use crate::say;
use crate::state::{Difference, ItemState, read_state, same_binding, same_name, same_subscription};
use crate::text::Text;

const PARALLEL_READS: usize = 4;
/// Servers written to at the same time.
const PARALLEL_TARGETS: usize = 4;

// Export.

#[derive(Debug, Clone, Default)]
pub struct ExportOptions {
    pub transfer: TransferOptions,
    /// Remove files of an earlier export whose items are gone from the server.
    pub remove_missing: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportReport {
    pub folder: PathBuf,
    pub written: usize,
    pub failed: Vec<(String, Text)>,
    pub unsupported: Vec<String>,
    pub removed: usize,
    /// Why files of items that are gone were left where they are.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_removed: Option<Text>,
    /// Why items only the web portal knows may be missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub portal_unread: Option<Text>,
    /// Passwords that are not in the export.
    pub missing_logins: Vec<MissingLogin>,
    /// Reports whose own definition has a password typed into it.
    pub passwords_in_reports: Vec<String>,
    pub cancelled: bool,
}

/// Writes items to a folder. An item that cannot be read is listed and the
/// rest still goes out.
pub async fn export(
    source: &dyn Library,
    folder: &Path,
    options: &ExportOptions,
    cancel: &CancellationToken,
    progress: &(dyn Fn(usize, usize, &str) + Send + Sync),
) -> Result<ExportReport> {
    write_files(source, folder, options, cancel, progress, None).await
}

/// With `passwords`, what the files leave out of connection strings is kept
/// there instead of being reported as missing.
async fn write_files(
    source: &dyn Library,
    folder: &Path,
    options: &ExportOptions,
    cancel: &CancellationToken,
    progress: &(dyn Fn(usize, usize, &str) + Send + Sync),
    mut passwords: Option<&mut ConnectStrings>,
) -> Result<ExportReport> {
    let prepared = prepare(source, &options.transfer, cancel).await?;
    let wanted = options.transfer.wanted();
    let mut writer = FolderWriter::create(folder, String::new())?;
    let mut report = ExportReport {
        folder: folder.to_path_buf(),
        ..ExportReport::default()
    };
    let (items, unsupported): (Vec<_>, Vec<_>) =
        prepared.items.iter().partition(|i| i.kind.can_transfer());
    report.unsupported = unsupported.iter().map(|i| i.path.clone()).collect();
    let total = items.len();
    let portal = source.portal_items().await;
    // A retry looks for listed items only, and says which it cannot find.
    if let PortalItems::Unread(why) = &portal {
        for listed in options.transfer.retry.iter().flatten() {
            let found = items
                .iter()
                .any(|i| path_key(&i.path) == path_key(&listed.source_path));
            if !found
                && !listed.source_path.is_empty()
                && listed.kind.is_none_or(ItemKind::is_rest_only)
            {
                report
                    .failed
                    .push((listed.source_path.clone(), why.clone()));
            }
        }
        let scope = &options.transfer.scope;
        let exact = !scope.is_empty()
            && scope.iter().all(|s| {
                let mut chosen = items.iter().filter(|i| path_key(&i.path) == path_key(s));
                chosen.any(|i| i.kind != ItemKind::Folder)
            });
        if options.transfer.retry.is_none() && !exact {
            report.portal_unread = Some(why.clone());
        }
    }
    let mut names_schedules = false;
    // A retry has only some of the items, so what the others are to them is
    // worked out while everything can be seen.
    let (staging, names) = (passwords.is_some(), &prepared.names);
    let mut reads = futures::stream::iter(items)
        .map(|item| async move {
            let state = if staging {
                match wanted_state(source, item, names, wanted).await {
                    Err(e) if !e.is_fatal_for_server() => read_state(source, item, wanted).await,
                    other => other,
                }
            } else {
                read_state(source, item, wanted).await
            };
            (item, state)
        })
        .buffered(PARALLEL_READS);
    let mut done = 0;
    while let Some((item, state)) = reads.next().await {
        if cancel.is_cancelled() {
            report.cancelled = true;
            break;
        }
        done += 1;
        progress(done, total, &item.path);
        let state = match state {
            Ok(state) => state,
            Err(e) if e.is_fatal_for_server() => return Err(e),
            Err(e) => {
                report.failed.push((item.path.clone(), e.text()));
                continue;
            }
        };
        names_schedules |= state
            .settings
            .subscriptions
            .iter()
            .flatten()
            .any(|s| s.shared_schedule.is_some());
        let mut missing = MissingLogin::in_files(&item.path, &state);
        if let Some(passwords) = &mut passwords {
            passwords.remember(&item.path, &state);
            missing.retain(|m| !m.in_connection_string);
        }
        if item.kind == ItemKind::Report
            && let Some(parsed) = state
                .content
                .as_ref()
                .and_then(|c| rdl::parse_report(c).ok())
            && parsed.data_sources.iter().any(|s| {
                s.connect_string
                    .as_deref()
                    .is_some_and(|c| rdl::redact_connect_string(c).1)
            })
        {
            report.passwords_in_reports.push(item.path.clone());
        }
        let result = match &state.source {
            Some(definition) => writer
                .add_data_source(item, definition, state.settings)
                .map(|_| ()),
            None => writer.add(item, state.settings, state.content.as_deref()),
        };
        match result {
            Ok(()) => {
                report.written += 1;
                report.missing_logins.extend(missing);
            }
            Err(e) => report.failed.push((item.path.clone(), e.text())),
        }
    }
    drop(reads);
    if names_schedules {
        writer.set_schedules(source.schedules().await?);
    }
    // Only a complete run over everything knows what is really gone.
    if options.remove_missing {
        if report.cancelled || !report.failed.is_empty() {
            report.not_removed = Some(say!(
                "results.not_removed_incomplete",
                "not everything could be read, so no old files were removed"
            ));
        } else if !options.transfer.scope.is_empty() {
            report.not_removed = Some(say!(
                "results.not_removed_scope",
                "only some items were chosen, so no old files were removed"
            ));
        } else {
            let portal_items = portal == PortalItems::Listed;
            report.removed = writer.remove_stale(portal_items)?;
            if !portal_items && !writer.stale().is_empty() {
                report.not_removed = Some(say!(
                    "results.not_removed_portal",
                    "the web portal does not list Power BI reports, workbooks and KPIs, so their old files were kept"
                ));
            }
        }
    }
    writer.finish()?;
    Ok(report)
}

/// Freezes the chosen items in a private folder, so that every target gets the
/// same thing and the source is read once. Passwords in connection strings are
/// not in the files; the library has them in memory.
pub struct Staged {
    pub library: Arc<FolderLibrary>,
    pub report: ExportReport,
    folder: PathBuf,
}

impl Staged {
    /// The options without chosen paths that did not make it into the copy;
    /// `report` lists those. `None` when nothing chosen is left.
    pub async fn options(&self, options: &TransferOptions) -> Result<Option<TransferOptions>> {
        let mut options = options.clone();
        if let Some(list) = &mut options.retry {
            let unread = |r: &RetryItem| {
                let mut failed = self.report.failed.iter();
                failed.any(|(path, _)| path_key(path) == path_key(&r.source_path))
            };
            list.retain(|r| !unread(r));
            return Ok((!list.is_empty()).then_some(options));
        }
        if options.scope.is_empty() {
            return Ok(Some(options));
        }
        let known = self.library.list().await?;
        options
            .scope
            .retain(|s| known.iter().any(|i| is_under(&i.path, s)));
        Ok((!options.scope.is_empty()).then_some(options))
    }

    /// The result for a server that was lost before it had a plan. It names
    /// every item, so that a retry has its list.
    pub async fn not_reached(
        &self,
        target: String,
        options: &TransferOptions,
        error: Text,
    ) -> Result<TargetResult> {
        let item = |source_path: String, path: String, kind: ItemKind| ItemResult {
            source_path,
            path,
            kind,
            outcome: Outcome::NotRun,
            messages: Vec::new(),
            before: None,
            subscriptions: Vec::new(),
            subscriptions_before: Vec::new(),
            source_digest: None,
            writing: None,
            set_up: false,
        };
        let prepared = prepare(&*self.library, options, &CancellationToken::new()).await?;
        let mut items: Vec<ItemResult> = Vec::new();
        for i in &prepared.items {
            // One that cannot be read has no version to compare with.
            let state = wanted_state(&*self.library, i, &prepared.names, options.wanted());
            items.push(ItemResult {
                source_digest: state.await.ok().map(|s| s.source_digest()),
                ..item(i.path.clone(), options.map_path(&i.path), i.kind)
            });
        }
        if let Some(list) = &options.retry {
            let read = items;
            items = Vec::new();
            for r in list {
                let mut left = item(r.source_path.clone(), r.path.clone(), ItemKind::Unknown);
                let same = |i: &&ItemResult| path_key(&i.source_path) == path_key(&r.source_path);
                if let Some(now) = read.iter().find(same) {
                    left.kind = now.kind;
                    left.source_digest.clone_from(&now.source_digest);
                }
                left.kind = r.kind.unwrap_or(left.kind);
                items.push(left);
            }
        } else {
            let above = options.folders_above().into_iter();
            items.splice(
                0..0,
                above.map(|p| item(String::new(), p, ItemKind::Folder)),
            );
        }
        Ok(TargetResult {
            target,
            items,
            error: Some(error),
            ..TargetResult::default()
        })
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        // Made by `stage` under a random name and holds nothing else.
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}

pub async fn stage(
    source: &dyn Library,
    under: &Path,
    options: &TransferOptions,
    cancel: &CancellationToken,
    progress: &(dyn Fn(usize, usize, &str) + Send + Sync),
) -> Result<Staged> {
    let folder = under.join(format!("stage-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&folder)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700))?;
    }
    let export_options = ExportOptions {
        transfer: options.clone(),
        remove_missing: false,
    };
    let result = async {
        let mut passwords = ConnectStrings::default();
        let keep = Some(&mut passwords);
        let report = write_files(source, &folder, &export_options, cancel, progress, keep).await?;
        if report.cancelled {
            return Err(SsrsError::Cancelled);
        }
        let library = FolderLibrary::open(&folder)?.with_passwords(passwords);
        Ok((report, library))
    }
    .await;
    match result {
        Ok((report, library)) => Ok(Staged {
            library: Arc::new(library),
            report,
            folder,
        }),
        Err(error) => {
            let _ = std::fs::remove_dir_all(&folder);
            Err(error)
        }
    }
}

// Apply.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Outcome {
    Created,
    Updated,
    /// Written, but not all of it.
    Partial,
    /// The server did not answer the write, so it may or may not be there.
    Unknown,
    Unchanged,
    Skipped,
    Conflict,
    Failed,
    /// Not tried: cancelled, stopped, or its server was lost.
    NotRun,
}

impl Outcome {
    /// Worth another try with "retry failed items".
    pub fn can_retry(self) -> bool {
        matches!(
            self,
            Self::Partial | Self::Unknown | Self::Conflict | Self::Failed | Self::NotRun
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemResult {
    pub source_path: String,
    pub path: String,
    pub kind: ItemKind,
    pub outcome: Outcome,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub messages: Vec<Text>,
    /// Digest of what was to be replaced, for a retry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<String>,
    /// What this run created. A retry turns off nothing else.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subscriptions: Vec<OwnSubscription>,
    /// What was there before the first run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subscriptions_before: Vec<String>,
    /// Digest of the item at the source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_digest: Option<String>,
    /// See [`RetryItem::writing`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writing: Option<String>,
    /// See [`RetryItem::set_up`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub set_up: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TargetResult {
    pub target: String,
    pub items: Vec<ItemResult>,
    /// Export folder with what was there before.
    pub backup: Option<PathBuf>,
    /// Chosen items that could not be read at the source, so no plan has them.
    /// A retry tries them again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_read: Vec<String>,
    /// Why items only the web portal knows may be missing from this run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub portal_unread: Option<Text>,
    /// Passwords the backup does not have.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub backup_lacks: Vec<MissingLogin>,
    /// Why the whole server was given up on.
    pub error: Option<Text>,
    pub missing_logins: Vec<MissingLogin>,
}

impl TargetResult {
    pub fn count(&self, outcome: Outcome) -> usize {
        self.items.iter().filter(|i| i.outcome == outcome).count()
    }

    pub fn is_clean(&self) -> bool {
        self.error.is_none()
            && self.not_read.is_empty()
            && self.portal_unread.is_none()
            && !self.items.iter().any(|i| i.outcome.can_retry())
    }

    /// What to save before a run starts: should the program not live to report
    /// it, every item this plan writes has to be checked.
    pub fn unreported(plan: &Plan) -> Self {
        Self {
            target: plan.target.clone(),
            items: plan
                .items
                .iter()
                .map(|i| item_result(i, settled(i.action).unwrap_or(Outcome::Unknown), Vec::new()))
                .collect(),
            ..Self::default()
        }
    }

    /// `options` for another run over the items this one, made with the same
    /// `options`, did not finish: a list of exactly those. Items that were
    /// written, or may have been, are finished unless somebody else changed
    /// them; the others follow the policy.
    pub fn retry_options(&self, options: &TransferOptions) -> Option<TransferOptions> {
        let mut list: Vec<RetryItem> = Vec::new();
        for item in self.items.iter().filter(|i| i.outcome.can_retry()) {
            if !options.covers(&item.source_path, &item.path) {
                continue;
            }
            // What earlier runs did still holds.
            let mut entry = options.retried(&item.path).cloned().unwrap_or(RetryItem {
                source_path: item.source_path.clone(),
                path: item.path.clone(),
                ..RetryItem::default()
            });
            // Read for the first time. With a known kind, a missing digest
            // means that nobody noted the version, and that must stay so.
            if entry.kind.is_none() && item.kind != ItemKind::Unknown {
                entry.kind = Some(item.kind);
                entry.source_digest.clone_from(&item.source_digest);
            }
            let reached = match item.outcome {
                Outcome::Partial => Reached::Written,
                Outcome::Unknown => Reached::Unknown,
                _ => Reached::Nothing,
            };
            if reached != Reached::Nothing {
                entry.set_up = item.set_up;
                entry.source_digest.clone_from(&item.source_digest);
                entry.writing.clone_from(&item.writing);
                entry.before.clone_from(&item.before);
                if entry.reached == Reached::Nothing {
                    entry
                        .subscriptions_before
                        .clone_from(&item.subscriptions_before);
                }
                if entry.reached != Reached::Written {
                    entry.reached = reached;
                }
            }
            let now = &item.subscriptions;
            entry
                .subscriptions
                .retain(|s| !now.iter().any(|n| n.id == s.id));
            entry.subscriptions.extend(now.iter().cloned());
            list.push(entry);
        }
        for path in &self.not_read {
            // An item that was chosen by itself has nobody else to bring the
            // folders it needs, on the target too.
            let target = options.folders_above().into_iter();
            let mut above: Vec<_> = target.map(|p| (String::new(), p)).collect();
            let mut folder = parent_path(path);
            while folder != "/" {
                above.push((folder.to_owned(), options.map_path(folder)));
                folder = parent_path(folder);
            }
            for (source_path, path) in above {
                let key = path_key(&path);
                let known = self.items.iter().any(|i| path_key(&i.path) == key)
                    || list.iter().any(|r| path_key(&r.path) == key);
                let earlier = options.retried(&path).cloned();
                // A retry without the folder comes from a run that saw it on
                // the target. Gone since then means that somebody removed it.
                if known || (options.retry.is_some() && earlier.is_none()) {
                    continue;
                }
                list.push(earlier.unwrap_or(RetryItem {
                    source_path,
                    path,
                    ..RetryItem::default()
                }));
            }
            let known = options
                .retry
                .iter()
                .flatten()
                .find(|r| path_key(&r.source_path) == path_key(path));
            list.push(known.cloned().unwrap_or(RetryItem {
                source_path: path.clone(),
                path: options.map_path(path),
                ..RetryItem::default()
            }));
        }
        (!list.is_empty()).then(|| TransferOptions {
            retry: Some(list),
            current_source: false,
            ..options.clone()
        })
    }
}

#[derive(Debug, Clone)]
pub struct ApplyOptions {
    /// Backups go in a new folder under this one.
    pub backup_root: PathBuf,
    pub stop_on_error: bool,
    pub production: bool,
    /// The user confirmed writing to this production server by itself.
    pub production_confirmed: bool,
}

/// `(done, total, path)`.
pub type Progress<'a> = dyn Fn(usize, usize, &str) + Send + Sync + 'a;

/// Carries out a plan on one server, one write at a time.
#[allow(clippy::too_many_arguments)]
pub async fn apply(
    source: &dyn Library,
    target: &dyn ReportServer,
    plan: &Plan,
    options: &TransferOptions,
    mapping: &TargetMapping,
    how: &ApplyOptions,
    cancel: &CancellationToken,
    progress: &Progress<'_>,
) -> Result<TargetResult> {
    if how.production && !how.production_confirmed {
        return Err(SsrsError::Invalid(say!(
            "errors.production_not_confirmed",
            "{name} is a production server and was not confirmed",
            name = plan.target.as_str()
        )));
    }
    let items = source.list().await?;
    let run = Run {
        source,
        target,
        options,
        mapping,
        names: NameIndex::new(&items),
        items: &items,
    };
    let mut result = TargetResult {
        target: plan.target.clone(),
        missing_logins: plan.missing_logins.clone(),
        ..TargetResult::default()
    };

    // Everything about to be replaced is saved first, and the backup is
    // complete before the first write.
    let updates: Vec<&PlannedItem> = plan
        .items
        .iter()
        .filter(|i| i.action == Action::Update && options.covers(&i.source_path, &i.path))
        .collect();
    let mut blocked: Vec<(String, Outcome, Text)> = Vec::new();
    if !updates.is_empty() {
        match back_up(&run, plan, &updates, &how.backup_root, cancel).await {
            Ok(saved) => {
                result.backup = Some(saved.folder);
                result.backup_lacks = saved.lacks;
                blocked = saved.not_saved;
            }
            Err(e) => {
                result.error = Some(say!(
                    "results.backup_failed",
                    "nothing was written, because the backup failed: {detail}",
                    detail = e
                ));
                result.items = plan
                    .items
                    .iter()
                    .map(|i| {
                        item_result(i, settled(i.action).unwrap_or(Outcome::NotRun), Vec::new())
                    })
                    .collect();
                return Ok(result);
            }
        }
    }

    let mut schedule_ids: Option<Vec<SharedSchedule>> = None;
    let mut failed_folders: Vec<String> = Vec::new();
    let mut stopped: Option<Text> = None;
    let total = plan.items.len();
    for (done, item) in plan.items.iter().enumerate() {
        progress(done, total, &item.path);
        if let Some(outcome) = settled(item.action) {
            result
                .items
                .push(item_result(item, outcome, item.notes.clone()));
            continue;
        }
        if !options.covers(&item.source_path, &item.path) {
            let why = say!(
                "results.not_in_retry",
                "it is not one of the items being retried, so it was not written"
            );
            result
                .items
                .push(item_result(item, Outcome::Conflict, vec![why]));
            continue;
        }
        if stopped.is_none() && cancel.is_cancelled() {
            stopped = Some(say!("results.cancelled", "cancelled"));
        }
        if let Some(why) = &stopped {
            result
                .items
                .push(item_result(item, Outcome::NotRun, vec![why.clone()]));
            continue;
        }
        if let Some((_, outcome, why)) = blocked.iter().find(|(p, _, _)| *p == item.path) {
            result
                .items
                .push(item_result(item, *outcome, vec![why.clone()]));
            if how.stop_on_error {
                stopped = Some(say!("results.stopped", "stopped after an error"));
            }
            continue;
        }
        if let Some(folder) = failed_folders.iter().find(|f| is_under(&item.path, f)) {
            let why = say!(
                "results.no_folder",
                "the folder {path} could not be created",
                path = folder.as_str()
            );
            result
                .items
                .push(item_result(item, Outcome::NotRun, vec![why]));
            continue;
        }
        let mut trail = Trail::default();
        let written = run.write(item, &mut schedule_ids, &mut trail).await;
        let mut messages = trail.messages;
        let outcome = match written {
            Ok(false) => Outcome::Partial,
            Ok(true) if item.action == Action::Create => Outcome::Created,
            Ok(true) => Outcome::Updated,
            Err(error) => {
                if error.is_fatal_for_server() {
                    result.error = Some(error.text());
                    stopped = Some(say!("results.server_lost", "the server was lost"));
                }
                messages.push(error.text());
                let half = matches!(error, SsrsError::HalfWritten(_));
                let outcome = match &error {
                    _ if trail.written || half => Outcome::Partial,
                    _ if trail.sent && !error.is_refusal() => {
                        messages.push(say!(
                            "results.may_be_written",
                            "the server did not confirm it, so it may have been written. A retry checks that first"
                        ));
                        Outcome::Unknown
                    }
                    SsrsError::AlreadyExists { .. } | SsrsError::Changed(_) => Outcome::Conflict,
                    _ => Outcome::Failed,
                };
                // Someone else may have made the same folder meanwhile; what goes
                // into it can still be written.
                let may_be_there = matches!(
                    outcome,
                    Outcome::Partial | Outcome::Conflict | Outcome::Unknown
                );
                if item.kind == ItemKind::Folder {
                    let is_there = may_be_there
                        && matches!(
                            target.list_one(&item.path).await,
                            Ok(Some(found)) if found.kind == ItemKind::Folder
                        );
                    if !is_there {
                        failed_folders.push(item.path.clone());
                    }
                }
                outcome
            }
        };
        if how.stop_on_error && outcome.can_retry() && stopped.is_none() {
            stopped = Some(say!("results.stopped", "stopped after an error"));
        }
        result.items.push(ItemResult {
            subscriptions: trail.subscriptions,
            set_up: trail.set_up,
            ..item_result(item, outcome, messages)
        });
    }
    progress(total, total, "");
    // Logins matter only for what was really written.
    let written: Vec<String> = result
        .items
        .iter()
        .filter(|i| {
            matches!(
                i.outcome,
                Outcome::Created | Outcome::Updated | Outcome::Partial | Outcome::Unknown
            )
        })
        .map(|i| path_key(&i.path))
        .collect();
    result
        .missing_logins
        .retain(|m| written.contains(&path_key(&m.target_path)));
    Ok(result)
}

fn settled(action: Action) -> Option<Outcome> {
    match action {
        Action::Create | Action::Update => None,
        Action::Unchanged => Some(Outcome::Unchanged),
        Action::Skip => Some(Outcome::Skipped),
        Action::Conflict => Some(Outcome::Conflict),
    }
}

fn item_result(item: &PlannedItem, outcome: Outcome, messages: Vec<Text>) -> ItemResult {
    ItemResult {
        source_path: item.source_path.clone(),
        path: item.path.clone(),
        kind: item.kind,
        outcome,
        messages,
        before: item
            .target_digest
            .clone()
            .filter(|_| item.action == Action::Update),
        subscriptions: Vec::new(),
        subscriptions_before: item.subscriptions_before.clone(),
        source_digest: Some(item.source_digest.clone()).filter(|d| !d.is_empty()),
        writing: Some(item.writing.clone()).filter(|d| !d.is_empty()),
        set_up: false,
    }
}

type NotSaved = Vec<(String, Outcome, Text)>;

struct Saved {
    folder: PathBuf,
    not_saved: NotSaved,
    lacks: Vec<MissingLogin>,
}

async fn back_up(
    run: &Run<'_>,
    plan: &Plan,
    updates: &[&PlannedItem],
    root: &Path,
    cancel: &CancellationToken,
) -> Result<Saved> {
    let label: String = plan
        .target
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(40)
        .collect();
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let unique = &uuid::Uuid::new_v4().simple().to_string()[..6];
    let folder = root.join(format!("{label}-{stamp}-{unique}"));
    let source = format!("{} {}", plan.server.product, plan.server.version);
    let mut writer = FolderWriter::create(&folder, source.trim().to_owned())?;
    let there = run.target.list().await?;
    let mut not_saved = NotSaved::new();
    let mut lacks = Vec::new();
    let everything = Wanted {
        security: true,
        subscriptions: true,
    };
    let mut names_schedules = false;
    for item in updates {
        if cancel.is_cancelled() {
            return Err(SsrsError::Cancelled);
        }
        let saved = async {
            let current = there
                .iter()
                .find(|i| path_key(&i.path) == path_key(&item.path))
                .ok_or_else(|| {
                    SsrsError::Changed(say!(
                        "errors.gone",
                        "it was removed since the plan was made"
                    ))
                })?;
            // The settings the plan left out are worth having in a backup, but
            // not worth failing over when the account may not read them.
            let state = match read_state(run.target, current, everything).await {
                Err(e) if !e.is_fatal_for_server() => {
                    read_state(run.target, current, run.options.wanted()).await?
                }
                other => other?,
            };
            if !item.still_there(&state) {
                return Err(SsrsError::Changed(say!(
                    "errors.changed",
                    "it changed since the plan was made"
                )));
            }
            names_schedules |= state
                .settings
                .subscriptions
                .iter()
                .flatten()
                .any(|s| s.shared_schedule.is_some());
            let missing = MissingLogin::in_files(&current.path, &state);
            match &state.source {
                Some(definition) => writer
                    .add_data_source(current, definition, state.settings.clone())
                    .map(|_| ()),
                None => writer.add(current, state.settings, state.content.as_deref()),
            }?;
            lacks.extend(missing);
            Ok(())
        }
        .await;
        match saved {
            Ok(()) => {}
            Err(e) if e.is_fatal_for_server() => return Err(e),
            Err(SsrsError::Changed(m)) => {
                not_saved.push((item.path.clone(), Outcome::Conflict, m));
            }
            Err(e) => not_saved.push((
                item.path.clone(),
                Outcome::Failed,
                say!(
                    "results.not_backed_up",
                    "not replaced, because it could not be backed up: {detail}",
                    detail = e
                ),
            )),
        }
    }
    if names_schedules {
        writer.set_schedules(run.target.schedules().await?);
    }
    writer.finish()?;
    Ok(Saved {
        folder,
        not_saved,
        lacks,
    })
}

struct Run<'a> {
    source: &'a dyn Library,
    target: &'a dyn ReportServer,
    options: &'a TransferOptions,
    mapping: &'a TargetMapping,
    names: NameIndex,
    items: &'a [CatalogItem],
}

/// How far the write of one item got, for when it ends in an error.
#[derive(Default)]
struct Trail {
    /// The first write went out.
    sent: bool,
    /// The server confirmed it, so the item is there.
    written: bool,
    /// So was everything up to the subscriptions.
    set_up: bool,
    messages: Vec<Text>,
    subscriptions: Vec<OwnSubscription>,
}

impl Run<'_> {
    /// Whether everything was accepted.
    async fn write(
        &self,
        planned: &PlannedItem,
        schedules: &mut Option<Vec<SharedSchedule>>,
        trail: &mut Trail,
    ) -> Result<bool> {
        let target = self.target;
        // A folder above the chosen target folder, which has no source item.
        if planned.source_path.is_empty() {
            trail.sent = true;
            target
                .create_folder(&CatalogItem::new(&planned.path, ItemKind::Folder))
                .await?;
            return Ok(true);
        }
        let item = self
            .items
            .iter()
            .find(|i| i.path == planned.source_path)
            .ok_or_else(|| {
                SsrsError::Changed(say!(
                    "errors.source_gone",
                    "it was removed at the source since the plan was made"
                ))
            })?;
        let desired = desired(self.source, &self.names, item, self.options, self.mapping).await?;
        if desired.source_digest != planned.source_digest {
            return Err(SsrsError::Changed(say!(
                "errors.source_changed",
                "it changed at the source since the plan was made"
            )));
        }
        let update = planned.action == Action::Update;
        let version = self
            .options
            .source_changed(&planned.path, &planned.source_digest);
        trail.messages.extend(version.map(|v| v.note(true)));
        let there = if update {
            Some(self.check_unchanged(planned).await?)
        } else {
            None
        };
        let Desired { item, state, .. } = &desired;
        let undefined = || {
            SsrsError::Invalid(say!(
                "errors.source_undefined",
                "the data source has no definition"
            ))
        };
        let password = self
            .mapping
            .password(&SourceKey::shared(&planned.source_path));
        match item.kind {
            // A shared data source takes its password with its definition.
            _ if planned.only_settings(self.options) && password.is_none() => {}
            ItemKind::Folder => {
                if !update {
                    trail.sent = true;
                    target.create_folder(item).await?;
                }
            }
            ItemKind::DataSource => {
                let mut definition = state.source.clone().ok_or_else(undefined)?;
                if let Some(has) = there.as_ref().and_then(|t| t.source.as_ref()) {
                    definition = fill(&definition, has).ok_or_else(undefined)?;
                }
                trail.sent = true;
                target
                    .write_data_source(item, &definition, password, update)
                    .await?;
            }
            ItemKind::LinkedReport => {
                let link = state.settings.link.as_deref().ok_or_else(|| {
                    SsrsError::Invalid(say!(
                        "errors.link_nowhere",
                        "the linked report points at nothing"
                    ))
                })?;
                trail.sent = true;
                target.write_link(item, link, update).await?;
            }
            _ => {
                let content = state.content.clone().unwrap_or_default();
                trail.sent = true;
                let warnings = target.write_definition(item, content, update).await?;
                trail.messages.extend(warnings.into_iter().map(Text::from));
            }
        }
        trail.written = true;
        self.write_settings(planned, &desired, there, schedules, trail)
            .await
    }

    /// Returns what is there now.
    async fn check_unchanged(&self, planned: &PlannedItem) -> Result<ItemState> {
        let there = self.target.list_one(&planned.path).await?.ok_or_else(|| {
            SsrsError::Changed(say!(
                "errors.gone",
                "it was removed since the plan was made"
            ))
        })?;
        let state = read_state(self.target, &there, Wanted::default()).await?;
        if !planned.still_there(&state) {
            return Err(SsrsError::Changed(say!(
                "errors.changed",
                "it changed since the plan was made"
            )));
        }
        Ok(state)
    }

    /// Everything after the definition. The item exists by now, so a refusal
    /// is reported and the rest still goes on.
    async fn write_settings(
        &self,
        planned: &PlannedItem,
        desired: &Desired,
        there: Option<ItemState>,
        schedules: &mut Option<Vec<SharedSchedule>>,
        trail: &mut Trail,
    ) -> Result<bool> {
        let Trail {
            messages,
            subscriptions: own,
            set_up,
            ..
        } = trail;
        let (target, item, settings) = (self.target, &desired.item, &desired.state.settings);
        let update = there.is_some();
        let fit = fit_sources(desired, there.as_ref());
        let clean = Cell::new(fit.problems.is_empty());
        messages.extend(fit.problems);
        // Replacing a report may drop a stored login, and only looking tells.
        if !fit.kept.is_empty() {
            let now = target.settings(item, Wanted::default()).await?.data_sources;
            for kept in &fit.kept {
                let still = now.iter().any(|n| {
                    n.name.eq_ignore_ascii_case(&kept.name)
                        && same_binding(&kept.binding, &n.binding)
                });
                if !still {
                    clean.set(false);
                    messages.push(say!(
                        "results.login_lost",
                        "data source {name} lost its stored login when the report was replaced. Enter it again on the server",
                        name = kept.name.as_str()
                    ));
                }
            }
        }
        let mut note = |what: Text, result: Result<()>| match result {
            Ok(()) => Ok(()),
            Err(e) if e.is_fatal_for_server() => Err(e),
            Err(e) => {
                clean.set(false);
                messages.push(say!(
                    "results.not_set",
                    "{what} not set: {detail}",
                    what = what,
                    detail = e
                ));
                Ok(())
            }
        };
        // Replacing a definition can drop references, so they are always set.
        if !fit.sources.is_empty() {
            let result = target
                .bind_data_sources(item, &fit.sources, &desired.logins)
                .await;
            note(Difference::DataSources.text(), result)?;
        }
        let datasets: Vec<(String, String)> = settings
            .datasets
            .iter()
            .filter_map(|d| Some((d.name.clone(), d.path.clone()?)))
            .collect();
        if !datasets.is_empty() {
            note(
                Difference::Datasets.text(),
                target.bind_datasets(item, &datasets).await,
            )?;
        }
        if !settings.parameters.is_empty() {
            let result = target.set_parameters(item, &settings.parameters).await;
            note(Difference::Parameters.text(), result)?;
        }
        if let Some(policies) = &settings.policies
            && (!update || planned.differences.contains(&Difference::Security))
        {
            note(
                Difference::Security.text(),
                target.set_policies(item, policies).await,
            )?;
        }
        *set_up = clean.get();
        if let Some(wanted) = &settings.subscriptions {
            let read = Wanted {
                security: false,
                subscriptions: true,
            };
            let existing = if update {
                let there = target.settings(item, read).await?;
                there.subscriptions.unwrap_or_default()
            } else {
                Vec::new()
            };
            let mut unsure = Vec::new();
            let mut languages = Vec::new();
            if let Some(mark) = self.options.begun(&item.path) {
                // Nothing but what the earlier run made is ever turned off.
                for left in mark.subscriptions.iter().filter(|s| s.left_on) {
                    let mut result = Ok(());
                    if let Some(running) = existing.iter().find(|e| e.id == left.id && e.active) {
                        result = target.disable_subscription(&item.path, &left.id).await;
                        note(subscription_name(running), result.clone())?;
                    }
                    if result.is_ok() {
                        own.push(OwnSubscription {
                            left_on: false,
                            ..left.clone()
                        });
                    }
                }
                unsure = not_ours_for_sure(self.options, mark, &desired.state, &existing);
            }
            for subscription in wanted.iter().filter(|s| !s.data_driven) {
                if existing.iter().any(|e| same_subscription(e, subscription)) {
                    continue;
                }
                let result = self.write_subscription(subscription, schedules, own).await;
                if result.is_ok() {
                    languages.push(say!(
                        "results.subscription_language",
                        "SQLly asked for US English when it created {what}, because a report server does not say which language the original has. The copy may use US formats, so check the dates in its parameters",
                        what = subscription_name(subscription)
                    ));
                }
                note(subscription_name(subscription), result)?;
            }
            clean.set(clean.get() && unsure.is_empty());
            messages.extend(unsure.into_iter().map(unsure_note));
            messages.extend(languages);
        }
        Ok(clean.get())
    }

    async fn write_subscription(
        &self,
        subscription: &Subscription,
        schedules: &mut Option<Vec<SharedSchedule>>,
        own: &mut Vec<OwnSubscription>,
    ) -> Result<()> {
        let mut subscription = subscription.clone();
        if let Some(name) = &subscription.shared_schedule {
            let known = match schedules {
                Some(known) => known,
                None => schedules.insert(self.target.schedules().await?),
            };
            let id = match known.iter().find(|s| same_name(&s.name, name)) {
                Some(schedule) => schedule.id.clone(),
                None => {
                    let schedule = self
                        .source
                        .schedules()
                        .await?
                        .into_iter()
                        .find(|s| same_name(&s.name, name))
                        .ok_or_else(|| {
                            SsrsError::Invalid(say!(
                                "errors.schedule_missing",
                                "the shared schedule {name} is missing",
                                name = name.as_str()
                            ))
                        })?;
                    let id = self.target.create_schedule(&schedule).await?;
                    known.push(SharedSchedule {
                        id: id.clone(),
                        ..schedule
                    });
                    id
                }
            };
            subscription.match_data = id;
        }
        let id = self.target.create_subscription(&subscription).await?;
        let off = !self.options.turns_on(&subscription);
        // Noted before anything else can go wrong.
        own.push(OwnSubscription {
            id: id.clone(),
            left_on: off,
        });
        if off {
            self.target
                .turn_off_or_remove(&subscription.report, &id)
                .await?;
            if let Some(last) = own.last_mut() {
                last.left_on = false;
            }
        }
        Ok(())
    }
}

// Many servers.

/// One server in a deploy, with its plan.
pub struct TargetJob {
    pub server: Arc<dyn ReportServer>,
    pub plan: Plan,
    pub mapping: TargetMapping,
    pub how: ApplyOptions,
}

/// Runs every job. Servers do not wait for or affect each other; results come
/// back in the order of the jobs.
pub async fn deploy(
    source: &dyn Library,
    jobs: &[TargetJob],
    options: &TransferOptions,
    cancel: &CancellationToken,
    progress: &(dyn Fn(usize, usize, usize, &str) + Send + Sync),
) -> Vec<TargetResult> {
    futures::stream::iter(jobs.iter().enumerate())
        .map(|(index, job)| async move {
            let report = move |done: usize, total: usize, path: &str| {
                progress(index, done, total, path);
            };
            apply(
                source,
                job.server.as_ref(),
                &job.plan,
                options,
                &job.mapping,
                &job.how,
                cancel,
                &report,
            )
            .await
            .unwrap_or_else(|error| TargetResult {
                target: job.plan.target.clone(),
                items: job
                    .plan
                    .items
                    .iter()
                    .map(|i| {
                        item_result(i, settled(i.action).unwrap_or(Outcome::NotRun), Vec::new())
                    })
                    .collect(),
                error: Some(error.text()),
                ..TargetResult::default()
            })
        })
        .buffered(PARALLEL_TARGETS)
        .collect()
        .await
}

/// Plans every server at once. One that cannot be reached gives its own error.
pub async fn plan_all(
    source: &dyn Library,
    targets: &[(Arc<dyn ReportServer>, TargetMapping)],
    options: &TransferOptions,
    cancel: &CancellationToken,
    progress: &(dyn Fn(usize, usize, usize) + Send + Sync),
) -> Vec<Result<Plan>> {
    futures::stream::iter(targets.iter().enumerate())
        .map(|(index, (server, mapping))| async move {
            let report = move |done: usize, total: usize| progress(index, done, total);
            crate::plan::plan(source, server.as_ref(), options, mapping, cancel, &report).await
        })
        .buffered(PARALLEL_TARGETS)
        .collect()
        .await
}
