//! What the window runs off the UI thread. No gpui in here, so tests drive it
//! against the mock report server.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use sqlly_ssrs::deploy::{
    ApplyOptions, ExportOptions, ExportReport, Staged, TargetJob, TargetResult, deploy, export,
    plan_all, stage,
};
use sqlly_ssrs::folder::FolderLibrary;
use sqlly_ssrs::library::{Library, ReportServer, Wanted};
use sqlly_ssrs::place::Place;
use sqlly_ssrs::plan::{Plan, TargetMapping, TransferOptions};
use sqlly_ssrs::profiles::{ProfileStore, ServerProfile, backup_folder, staging_folder};
use sqlly_ssrs::readiness::{Finding, check};
use sqlly_ssrs::record::{RunFile, SavedPlace, SavedRun, SavedServer};
use sqlly_ssrs::report::{Inventory, InventoryOptions, read_inventory};
use sqlly_ssrs::secret::SecretStore;
use sqlly_ssrs::{Result, ServerInfo, Text, path_key};
use tokio_util::sync::CancellationToken;

/// What the reader picked, by id so that an edited server is read afresh.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaceRef {
    Server(String),
    Folder(PathBuf),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Progress {
    pub done: usize,
    pub total: usize,
    pub path: String,
}

/// Shared with a running job: how far it is, and a way to stop it.
#[derive(Clone, Default)]
pub struct Reporter {
    pub cancel: CancellationToken,
    progress: Arc<Mutex<Vec<Progress>>>,
}

impl Reporter {
    fn set(&self, lane: usize, done: usize, total: usize, path: &str) {
        let mut lanes = self.progress.lock().unwrap_or_else(|e| e.into_inner());
        if lanes.len() <= lane {
            lanes.resize(lane + 1, Progress::default());
        }
        lanes[lane] = Progress {
            done,
            total,
            path: path.to_owned(),
        };
    }

    fn clear(&self) {
        self.progress
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// All servers together, with one of the paths being worked on.
    pub fn progress(&self) -> Progress {
        let lanes = self.progress.lock().unwrap_or_else(|e| e.into_inner());
        let mut all = Progress::default();
        for lane in lanes.iter() {
            all.done += lane.done;
            all.total += lane.total;
            if !lane.path.is_empty() && lane.done < lane.total {
                all.path.clone_from(&lane.path);
            }
        }
        all
    }
}

/// Where saved servers and their passwords are.
#[derive(Clone)]
pub struct Saved {
    pub store: ProfileStore,
    pub secrets: Arc<dyn SecretStore>,
}

impl Saved {
    pub fn open(&self, place: &PlaceRef) -> Result<Place> {
        match place {
            PlaceRef::Folder(folder) => FolderLibrary::open(folder).map(Place::Folder),
            PlaceRef::Server(id) => {
                let profile = self.store.find(id)?;
                let server = profile.open(self.secrets.as_ref())?;
                Ok(Place::Server(Box::new(server), Box::new(profile)))
            }
        }
    }
}

/// An open place with everything read from it.
pub struct Opened {
    pub place: Place,
    pub info: Option<ServerInfo>,
    pub inventory: Inventory,
    /// The upgrade checklist for it.
    pub findings: Vec<Finding>,
}

pub async fn read(saved: Saved, place: PlaceRef, reporter: Reporter) -> Result<Opened> {
    let place = saved.open(&place)?;
    let info = place.info().await?;
    let options = InventoryOptions {
        scope: Vec::new(),
        subscriptions: true,
    };
    let mut inventory = read_inventory(
        place.library(),
        &options,
        &reporter.cancel,
        &|done, total| {
            reporter.set(0, done, total, "");
        },
    )
    .await?;
    super::scope::sort_as_tree(&mut inventory.items);
    let findings = check(&inventory, info.as_ref());
    Ok(Opened {
        findings,
        place,
        info,
        inventory,
    })
}

pub async fn test_server(profile: ServerProfile, saved: Saved) -> Result<ServerInfo> {
    profile.open(saved.secrets.as_ref())?.info().await
}

pub async fn export_to(
    opened: Arc<Opened>,
    folder: PathBuf,
    options: ExportOptions,
    reporter: Reporter,
) -> Result<ExportReport> {
    export(
        opened.place.library(),
        &folder,
        &options,
        &reporter.cancel,
        &|done, total, path| reporter.set(0, done, total, path),
    )
    .await
}

pub async fn compare_with(
    saved: Saved,
    left: Arc<Opened>,
    right: PlaceRef,
    wanted: Wanted,
    reporter: Reporter,
) -> Result<Vec<sqlly_ssrs::compare::Compared>> {
    let right = saved.open(&right)?;
    sqlly_ssrs::compare::compare(
        left.place.library(),
        right.library(),
        &[],
        wanted,
        &reporter.cancel,
        &|done, total| reporter.set(0, done, total, ""),
    )
    .await
}

/// One server of a deployment with its own plan.
pub struct Target {
    pub profile: ServerProfile,
    place: SavedPlace,
    /// Differs between servers only when failed items are tried again.
    pub options: TransferOptions,
    /// The same without what could not be read at the source.
    planned: TransferOptions,
    not_read: Vec<String>,
    /// What a retry goes on from.
    earlier: Option<SavedServer>,
    pub plan: Result<Plan>,
    link: Option<(Arc<dyn ReportServer>, TargetMapping)>,
}

/// Plans to look at. The items are frozen in a private copy, so what is
/// written is what was planned.
pub struct Prepared {
    pub staged: Arc<Staged>,
    pub targets: Vec<Target>,
    pub source: SavedPlace,
    /// Where the run is recorded, so that it can be finished after the tab or
    /// the app was closed.
    pub record: PathBuf,
    /// Finishes an earlier run.
    pub is_retry: bool,
    /// Servers of that run it cannot go on with now, and why. Their part of
    /// the record stays as it is.
    pub left_out: Vec<(String, Text)>,
}

impl Prepared {
    pub fn has_writes(&self) -> bool {
        self.targets
            .iter()
            .any(|t| t.plan.as_ref().is_ok_and(Plan::has_writes))
    }

    /// Servers a write would change.
    pub fn writable(&self) -> impl Iterator<Item = &Target> {
        self.targets
            .iter()
            .filter(|t| t.plan.as_ref().is_ok_and(Plan::has_writes))
    }
}

/// One server to plan for.
struct Goal {
    profile: ServerProfile,
    place: SavedPlace,
    options: TransferOptions,
    earlier: Option<SavedServer>,
}

pub async fn prepare(
    opened: Arc<Opened>,
    options: TransferOptions,
    profiles: Vec<ServerProfile>,
    saved: Saved,
    reporter: Reporter,
) -> Result<Prepared> {
    let source = opened.place.saved()?;
    let mut goals = Vec::new();
    for profile in profiles {
        goals.push(Goal {
            place: SavedPlace::server(&profile)?,
            profile,
            options: options.clone(),
            earlier: None,
        });
    }
    let name = format!("{}.json", uuid::Uuid::new_v4().simple());
    let record = saved.store.runs_folder().join(name);
    let library = opened.place.library();
    plan_goals(library, &options, source, goals, record, saved, reporter).await
}

/// Another go at what a run did not finish. Reads the source again, as some of
/// it may not have been readable then.
pub async fn resume(record: PathBuf, saved: Saved, reporter: Reporter) -> Result<Prepared> {
    let run = SavedRun::read(&record)?;
    let mut place = None;
    let mut goals: Vec<Goal> = Vec::new();
    let mut left_out = Vec::new();
    for server in &run.servers {
        let Some(options) = server.retry() else {
            continue;
        };
        let source = match &server.source {
            SavedPlace::Folder { path } => PlaceRef::Folder(path.clone()),
            SavedPlace::Server { id, .. } => PlaceRef::Server(id.clone()),
        };
        let SavedPlace::Server { id, name, .. } = &server.target else {
            continue;
        };
        // Every target of a run has the same source.
        let source = match &mut place {
            Some(place) => place,
            None => place.insert(saved.open(&source)?),
        };
        let source = source.saved()?;
        let target = || {
            // By name for the message, when that server is no longer saved.
            let profile = saved.store.find(id).or_else(|_| saved.store.find(name))?;
            let place = SavedPlace::server(&profile)?;
            server.check(&source, &place, false)?;
            Ok::<_, sqlly_ssrs::SsrsError>((profile, place))
        };
        match target() {
            Ok((profile, place)) => goals.push(Goal {
                profile,
                place,
                options,
                earlier: Some(server.clone()),
            }),
            Err(error) => left_out.push((name.clone(), error)),
        }
    }
    let (Some(place), Some(first)) = (place, goals.first()) else {
        let first = left_out.into_iter().next();
        return Err(first.map_or_else(SavedRun::nothing_left, |(_, error)| error));
    };
    // One copy of the source with what any of the servers still needs.
    let mut all = first.options.clone();
    let items = goals.iter().flat_map(|g| g.options.retry.iter().flatten());
    all.retry = Some(items.cloned().collect());
    let source = place.saved()?;
    plan_goals(
        place.library(),
        &all,
        source,
        goals,
        record,
        saved,
        reporter,
    )
    .await
    .map(|prepared| Prepared {
        left_out: left_out
            .into_iter()
            .map(|(name, error)| (name, error.text()))
            .collect(),
        ..prepared
    })
}

/// Copies what `options` choose, and plans each server from that copy with its
/// own options.
async fn plan_goals(
    library: &dyn Library,
    options: &TransferOptions,
    source: SavedPlace,
    goals: Vec<Goal>,
    record: PathBuf,
    saved: Saved,
    reporter: Reporter,
) -> Result<Prepared> {
    let staged = stage(
        library,
        &staging_folder(),
        options,
        &reporter.cancel,
        &|done, total, path| reporter.set(0, done, total, path),
    )
    .await?;
    reporter.clear();
    let staged = Arc::new(staged);
    let mut wanted = Vec::new();
    for goal in goals {
        if let Some(planned) = staged.options(&goal.options).await? {
            wanted.push((goal, planned));
        }
    }
    let jobs = wanted
        .into_iter()
        .enumerate()
        .map(|(lane, (goal, planned))| {
            let Goal {
                profile,
                place,
                options,
                earlier,
            } = goal;
            let (staged, saved, reporter) = (staged.clone(), saved.clone(), reporter.clone());
            let failed = staged.report.failed.iter().map(|(path, _)| path);
            let listed = |path: &String| {
                let mut list = options.retry.iter().flatten();
                options.retry.is_none() || list.any(|r| path_key(&r.source_path) == path_key(path))
            };
            let not_read = failed.filter(|p| listed(p)).cloned().collect();
            async move {
                let link = profile.open(saved.secrets.as_ref()).and_then(|server| {
                    let mapping = profile.load_mapping(saved.secrets.as_ref())?;
                    Ok((Arc::new(server) as Arc<dyn ReportServer>, mapping))
                });
                let (link, plan) = match link {
                    Err(error) => (None, Err(error)),
                    Ok(link) => {
                        let plan = plan_all(
                            staged.library.as_ref(),
                            std::slice::from_ref(&link),
                            &planned,
                            &reporter.cancel,
                            &|_, done, total| reporter.set(lane, done, total, ""),
                        )
                        .await
                        .remove(0);
                        (Some(link), plan)
                    }
                };
                Target {
                    profile,
                    place,
                    options,
                    planned,
                    not_read,
                    earlier,
                    plan,
                    link,
                }
            }
        });
    let targets = in_parallel(jobs).await;
    if reporter.cancel.is_cancelled() {
        return Err(sqlly_ssrs::SsrsError::Cancelled);
    }
    Ok(Prepared {
        staged,
        targets,
        source,
        record,
        is_retry: options.retry.is_some(),
        left_out: Vec::new(),
    })
}

impl Target {
    /// `result` with what only the preparation knows.
    fn completed(&self, prepared: &Prepared, mut result: TargetResult) -> TargetResult {
        result.not_read.clone_from(&self.not_read);
        let earlier = || self.earlier.as_ref()?.result.portal_unread.clone();
        result.portal_unread = prepared
            .staged
            .report
            .portal_unread
            .clone()
            .or_else(earlier);
        result
    }

    fn remember(&self, prepared: &Prepared, record: &Mutex<RunFile>, result: &TargetResult) {
        let server = SavedServer::new(
            prepared.source.clone(),
            self.place.clone(),
            self.options.clone(),
            result.clone(),
            self.earlier.as_ref(),
        );
        let mut held = record.lock().unwrap_or_else(|e| e.into_inner());
        held.run.put(server);
    }
}

/// What happened on one server.
pub struct Written {
    pub profile: ServerProfile,
    pub result: TargetResult,
}

pub struct Finished {
    pub servers: Vec<Written>,
    /// The run is not finished, and this file knows what is left.
    pub record: Option<PathBuf>,
    /// The file could not be brought up to date.
    pub not_recorded: Option<Text>,
}

fn save(record: &Mutex<RunFile>) -> Result<()> {
    record.lock().unwrap_or_else(|e| e.into_inner()).save()
}

/// Carries out the plans. `confirmed` holds the ids of the production servers
/// the reader ticked one by one. An error means that nothing was written.
pub async fn write(
    prepared: Arc<Prepared>,
    confirmed: BTreeSet<String>,
    stop_on_error: bool,
    reporter: Reporter,
) -> Result<Finished> {
    // Before the first write, for when the app does not live to report it.
    let record = Mutex::new(RunFile::open(&prepared.record)?);
    let mut first = Vec::new();
    for target in &prepared.targets {
        let result = match &target.plan {
            Ok(plan) => TargetResult::unreported(plan),
            Err(e) => {
                let name = target.profile.name.clone();
                let staged = &prepared.staged;
                staged.not_reached(name, &target.planned, e.text()).await?
            }
        };
        let result = target.completed(&prepared, result);
        target.remember(&prepared, &record, &result);
        first.push(result);
    }
    save(&record)?;
    let not_recorded = Mutex::new(None);
    let jobs = prepared.targets.iter().zip(first).enumerate();
    let jobs = jobs.map(|(lane, (target, first))| {
        let (prepared, confirmed, reporter) = (&prepared, &confirmed, &reporter);
        let (record, not_recorded) = (&record, &not_recorded);
        async move {
            let result = match (&target.plan, &target.link) {
                (Ok(plan), Some((server, mapping))) => {
                    let job = TargetJob {
                        server: server.clone(),
                        plan: plan.clone(),
                        mapping: mapping.clone(),
                        how: ApplyOptions {
                            backup_root: backup_folder(),
                            stop_on_error,
                            production: target.profile.is_production(),
                            production_confirmed: confirmed.contains(&target.profile.id),
                        },
                    };
                    deploy(
                        prepared.staged.library.as_ref(),
                        std::slice::from_ref(&job),
                        &target.planned,
                        &reporter.cancel,
                        &|_, done, total, path| reporter.set(lane, done, total, path),
                    )
                    .await
                    .remove(0)
                }
                _ => first,
            };
            let result = target.completed(prepared, result);
            target.remember(prepared, record, &result);
            if let Err(e) = save(record) {
                let mut problem = not_recorded.lock().unwrap_or_else(|e| e.into_inner());
                *problem = Some(e.text());
            }
            Written {
                profile: target.profile.clone(),
                result,
            }
        }
    });
    let servers = in_parallel(jobs).await;
    let held = record.into_inner().unwrap_or_else(|e| e.into_inner());
    let finished = held.run.is_finished();
    if finished {
        // One that stays behind is offered again and finds nothing to do.
        let _ = held.remove();
    }
    Ok(Finished {
        servers,
        record: (!finished).then(|| prepared.record.clone()),
        not_recorded: not_recorded.into_inner().unwrap_or_else(|e| e.into_inner()),
    })
}

/// A run that did not get to its end, in this window or an earlier one.
pub struct Unfinished {
    pub record: PathBuf,
    pub source: String,
    pub targets: Vec<String>,
}

/// The latest first. A record that cannot be read is left out here and left
/// alone on the disk.
pub fn unfinished(store: &ProfileStore) -> Vec<Unfinished> {
    let entries = std::fs::read_dir(store.runs_folder());
    let mut found: Vec<_> = entries
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| {
            let changed = e.metadata().and_then(|m| m.modified()).ok()?;
            let run = SavedRun::read(&e.path()).ok()?;
            let left = || run.servers.iter().filter(|s| s.retry().is_some());
            let source = left().next()?.source.to_string();
            let targets = left().map(|s| s.target.to_string()).collect();
            let record = e.path();
            Some((
                changed,
                Unfinished {
                    record,
                    source,
                    targets,
                },
            ))
        })
        .collect();
    found.sort_by_key(|(changed, _)| std::cmp::Reverse(*changed));
    found.into_iter().map(|(_, run)| run).collect()
}

/// Forgets a run. Fails while something is still writing it.
pub fn forget(record: &std::path::Path) -> Result<()> {
    RunFile::open(record)?.remove()
}

/// Servers worked on at once; results keep the order of the jobs.
async fn in_parallel<T, F: std::future::Future<Output = T>>(
    jobs: impl Iterator<Item = F>,
) -> Vec<T> {
    use futures::StreamExt as _;
    futures::stream::iter(jobs).buffered(4).collect().await
}
