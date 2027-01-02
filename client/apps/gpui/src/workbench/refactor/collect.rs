//! Everywhere a rename reaches: the database, the open tabs, and the files of
//! the SQL library, the picked folder and its dbt projects. Also what the
//! ticked rows become when they are applied.

use std::collections::{BTreeMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sqlly_core::{ConnectionKind, ConnectionProfile, DisplayMessage, ObjectKind};
use sqlly_intel::dbt::template::scan_tags;
use sqlly_intel::dbt::{DbtProject, NodeKind, find_project_root};
use sqlly_services::Services;
use sqlly_services::notebook::CellKind;
use sqlly_services::refactor::apply::{FileChange, FileText};
use sqlly_services::refactor::ipynb::{CellEdits, replace_in_cells};
use sqlly_services::refactor::resolve::{
    Catalog, Certainty, Found, Reading, StandIn, Target, Why, find,
};
use sqlly_services::refactor::script::{CarriedName, ObjectText, carried_names, star_warning};
use sqlly_services::refactor::{DatabaseScan, dbt, scan_database, splice};
use sqlly_services::tool_read::ReadError;
use tokio_util::sync::CancellationToken;

use crate::app::refactor::{Buffer, BufferChange, OpenText, Runs, cell_runs};
use crate::localization;
use crate::project_file_picker_model::GitignoreMatcher;

/// Files looked at before the search stops and says it is partial.
const MAX_FILES: usize = 10_000;
/// A larger file is data, not a script.
const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;
/// Characters shown on each side of a match in a long line.
const CONTEXT: usize = 60;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum Group {
    Tabs,
    Library,
    Folder,
    Notebooks,
    Dbt,
    Database,
    /// Indexes and constraints that carry the old name.
    Names,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    Open(usize),
    File(usize),
    /// A cell, by position: ids of a plain Jupyter file change on each load.
    Cell {
        file: usize,
        cell: usize,
    },
    Object(usize),
}

struct Source {
    group: Group,
    place: Place,
    label: String,
    text: String,
    found: Vec<Found>,
    /// Matches that change together with a dbt model's file, by position in
    /// `found`.
    models: HashSet<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Edit {
    Text { source: usize, found: usize },
    Move(usize),
    Carried(usize),
}

pub(super) struct Row {
    edit: Edit,
    pub group: Group,
    /// Made off the UI thread, so its wording is chosen when it is drawn.
    pub label: DisplayMessage,
    pub before: String,
    pub after: Option<String>,
    pub why: Option<Why>,
    pub ticked: bool,
    model: bool,
}

/// What to search besides the database.
pub(super) struct Search {
    pub open: Vec<OpenText>,
    pub open_paths: Vec<PathBuf>,
    pub library: PathBuf,
    pub folder: Option<PathBuf>,
    pub keep_output: bool,
}

pub(super) struct Preview {
    pub scan: DatabaseScan,
    pub rows: Vec<Row>,
    pub carried: Vec<CarriedName>,
    /// Files read, open tabs not counted.
    pub files_read: usize,
    pub files_elsewhere: usize,
    pub more_files: bool,
    /// Files that could not be read, with the reason.
    pub unread: Vec<(String, DisplayMessage)>,
    open: Vec<OpenText>,
    sources: Vec<Source>,
    files: Vec<FileText>,
    moves: Vec<(usize, PathBuf)>,
    /// The dbt model's file cannot be renamed from here.
    pub model_stuck: bool,
}

/// A cell's position in its file, its position in `sources`, and the ticked
/// matches in it.
type CellChange = (usize, usize, Vec<usize>);

/// Why the ticked rows cannot be applied.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Refusal {
    /// A dbt model's file and the references to it only change together.
    ModelApart,
    /// The model's file is open, missing here, or the name does not fit one.
    ModelStuck,
    Notebook(String),
}

pub(super) struct Changes {
    pub buffers: Vec<BufferChange>,
    pub files: Vec<FileChange>,
}

pub(super) async fn collect(
    services: Services,
    profile: ConnectionProfile,
    target: Target,
    search: Search,
    cancel: CancellationToken,
) -> Result<Preview, ReadError> {
    let scan = scan_database(services, profile.clone(), target, cancel.clone()).await?;
    tokio::task::spawn_blocking(move || {
        let mut finder = Finder::new(&profile, &scan, search, &cancel);
        finder.open_tabs();
        finder.library()?;
        finder.folder()?;
        finder.models();
        finder.objects();
        let found = finder.found;
        Ok(found.into_preview(scan))
    })
    .await
    .map_err(|e| ReadError::Failed(e.to_string()))?
}

/// What the search has gathered so far, without borrowing the scan.
#[derive(Default)]
struct Gathered {
    sources: Vec<Source>,
    files: Vec<FileText>,
    moves: Vec<(usize, PathBuf)>,
    model_stuck: bool,
    open: Vec<OpenText>,
    files_read: usize,
    files_elsewhere: usize,
    more_files: bool,
    unread: Vec<(String, DisplayMessage)>,
}

struct Finder<'a> {
    profile: &'a ConnectionProfile,
    target: &'a Target,
    catalog: &'a Catalog,
    scan: &'a DatabaseScan,
    cancel: &'a CancellationToken,
    keep_output: bool,
    library: PathBuf,
    folder: Option<PathBuf>,
    /// Files not to touch: open in a tab, or already read.
    seen: HashSet<PathBuf>,
    open_paths: HashSet<PathBuf>,
    projects: Vec<Arc<DbtProject>>,
    found: Gathered,
}

fn real(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

fn has_extension(path: &Path, wanted: &[&str]) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| wanted.iter().any(|w| e.eq_ignore_ascii_case(w)))
}

/// `text` with each `{{…}}` of a notebook replaced by a name of the same
/// length, so the rest reads as SQL.
fn mask_templates(text: &str) -> (String, Vec<(String, StandIn)>) {
    const NAME: &str = "_nb";
    let mut masked = text.to_string();
    let tags = scan_tags(text);
    for tag in &tags {
        let blank = format!("{NAME:<width$}", width = tag.span.len());
        masked.replace_range(tag.span.clone(), &blank);
    }
    let stand_ins = if tags.is_empty() {
        Vec::new()
    } else {
        vec![(NAME.to_string(), StandIn::Unknown)]
    };
    (masked, stand_ins)
}

/// Nothing is certain in a text that may run on another database.
fn doubt_database(found: &mut [Found]) {
    for found in found {
        if found.certainty == Certainty::Proven {
            found.certainty = Certainty::Unproven(Why::DatabaseNotStated);
        }
    }
}

impl<'a> Finder<'a> {
    fn new(
        profile: &'a ConnectionProfile,
        scan: &'a DatabaseScan,
        search: Search,
        cancel: &'a CancellationToken,
    ) -> Self {
        let open_paths: HashSet<PathBuf> = search.open_paths.iter().map(|p| real(p)).collect();
        Self {
            profile,
            target: &scan.target,
            catalog: &scan.catalog,
            scan,
            cancel,
            keep_output: search.keep_output,
            library: search.library,
            folder: search.folder,
            seen: open_paths.clone(),
            open_paths,
            projects: Vec::new(),
            found: Gathered {
                open: search.open,
                ..Gathered::default()
            },
        }
    }

    fn stopped(&self) -> Result<(), ReadError> {
        if self.cancel.is_cancelled() {
            Err(ReadError::Cancelled)
        } else {
            Ok(())
        }
    }

    fn find(&self, text: &str, keep_output: bool) -> Vec<Found> {
        let reading = Reading {
            keep_output,
            ..Reading::default()
        };
        find(text, self.target, self.catalog, reading)
    }

    fn find_in_cell(&self, text: &str) -> Vec<Found> {
        let (masked, stand_ins) = mask_templates(text);
        let reading = Reading {
            // Later cells and charts use the column names.
            keep_output: true,
            trigger_table: None,
            stand_ins: &stand_ins,
            module_schema: None,
        };
        find(&masked, self.target, self.catalog, reading)
    }

    /// `own` says the text is a dbt model that builds the table itself.
    fn keep(
        &mut self,
        group: Group,
        place: Place,
        label: String,
        text: &str,
        found: Vec<Found>,
        own: bool,
    ) {
        if found.is_empty() {
            return;
        }
        let yaml = matches!(place, Place::File(i)
            if has_extension(&self.found.files[i].path, &["yml", "yaml"]));
        let dbt = group == Group::Dbt || matches!(place, Place::Open(_));
        let proven: Vec<usize> = (0..found.len())
            .filter(|&i| {
                dbt && self.target.column.is_none() && found[i].certainty == Certainty::Proven
            })
            .collect();
        let named = |&i: &usize| dbt::names_a_model(text, found[i].span.start, yaml);
        let models = if !yaml && (own || proven.iter().any(named)) {
            // `customers.id` reads the name that `ref('customers')` gives.
            proven.into_iter().collect()
        } else {
            proven.into_iter().filter(named).collect()
        };
        self.found.sources.push(Source {
            group,
            place,
            label,
            text: text.to_string(),
            found,
            models,
        });
    }

    fn open_tabs(&mut self) {
        for (index, open) in self.found.open.clone().into_iter().enumerate() {
            let own = open.dbt.as_ref().is_some_and(|context| {
                dbt::builds(&context.project, &context.file, self.target) == dbt::Same::Yes
            });
            let mut found = if open.notebook {
                self.find_in_cell(&open.text)
            } else if let Some(context) = &open.dbt {
                if !self.projects.iter().any(|p| p.root == context.project.root) {
                    self.projects.push(context.project.clone());
                }
                dbt::find_in_sql(
                    &open.text,
                    &context.file,
                    &context.project,
                    self.target,
                    self.catalog,
                )
            } else {
                self.find(&open.text, self.keep_output)
            };
            if open.unstated {
                doubt_database(&mut found);
            }
            self.keep(
                Group::Tabs,
                Place::Open(index),
                open.label,
                &open.text,
                found,
                own,
            );
        }
    }

    /// Read a file that may name the target; `None` when it does not.
    fn read(&mut self, path: &Path, root: &Path) -> Option<(FileText, String)> {
        if !self.seen.insert(real(path)) {
            return None;
        }
        let label = path
            .strip_prefix(root)
            .unwrap_or(path)
            .display()
            .to_string();
        if std::fs::metadata(path).is_ok_and(|m| m.len() > MAX_FILE_BYTES) {
            let why = localization::deferred_text("workbench.refactor.file_too_large");
            self.found.unread.push((label, why));
            return None;
        }
        self.found.files_read += 1;
        match FileText::read(path) {
            Ok(Some(file)) => {
                // Reading SQL costs far more than looking for the word.
                let text = file.text().to_lowercase();
                let names = [Some(&self.target.table), self.target.column.as_ref()];
                names
                    .into_iter()
                    .flatten()
                    .any(|n| n.contains(['"', '`', ']']) || text.contains(&n.to_lowercase()))
                    .then_some((file, label))
            }
            Ok(None) => {
                let why = localization::deferred_text("workbench.refactor.file_not_text");
                self.found.unread.push((label, why));
                None
            }
            Err(e) => {
                self.found
                    .unread
                    .push((label, DisplayMessage::raw(e.to_string())));
                None
            }
        }
    }

    fn sql_file(&mut self, group: Group, path: &Path, root: &Path) {
        let Some((file, label)) = self.read(path, root) else {
            return;
        };
        let text = file.text().to_string();
        let found = self.find(&text, self.keep_output);
        self.add_file(group, file, label, &text, found, false);
    }

    fn add_file(
        &mut self,
        group: Group,
        file: FileText,
        label: String,
        text: &str,
        found: Vec<Found>,
        own: bool,
    ) {
        if found.is_empty() {
            return;
        }
        self.found.files.push(file);
        let place = Place::File(self.found.files.len() - 1);
        self.keep(group, place, label, text, found, own);
    }

    fn library(&mut self) -> Result<(), ReadError> {
        let root = self.library.clone();
        let tree = match crate::sql_library_model::scan_library(&root) {
            Ok(tree) => tree,
            Err(e) => {
                self.found.unread.push((
                    root.display().to_string(),
                    DisplayMessage::raw(e.to_string()),
                ));
                return Ok(());
            }
        };
        for entry in tree.entries {
            self.stopped()?;
            let other = |named: &Option<String>, own: &str| {
                named.as_deref().is_some_and(|n| {
                    !n.is_empty() && !own.is_empty() && !n.eq_ignore_ascii_case(own)
                })
            };
            let database = self.profile.database.as_deref().unwrap_or_default();
            if other(&entry.front_matter.connection, &self.profile.name)
                || other(&entry.front_matter.database, database)
            {
                self.seen.insert(real(&entry.path));
                self.found.files_elsewhere += 1;
                continue;
            }
            self.sql_file(Group::Library, &entry.path, &root);
        }
        let (files, _) = self.walk(&root)?;
        for path in files {
            self.stopped()?;
            if is_notebook(&path) {
                self.notebook(&path, &root);
            }
        }
        Ok(())
    }

    fn folder(&mut self) -> Result<(), ReadError> {
        let Some(root) = self.folder.clone() else {
            return Ok(());
        };
        let (files, projects) = self.walk(&root)?;
        for project in find_project_root(&root).into_iter().chain(projects) {
            if self
                .projects
                .iter()
                .any(|p| real(&p.root) == real(&project))
            {
                continue;
            }
            match crate::dbt_support::load_project(&project) {
                Ok(loaded) => self.projects.push(Arc::new(loaded)),
                Err(e) => self
                    .found
                    .unread
                    .push((project.display().to_string(), DisplayMessage::raw(e))),
            }
        }
        for path in files {
            self.stopped()?;
            let project = self
                .projects
                .iter()
                .filter(|p| path.starts_with(&p.root))
                .max_by_key(|p| p.root.components().count())
                .cloned();
            if is_notebook(&path) {
                self.notebook(&path, &root);
            } else if let Some(project) = project {
                self.dbt_file(&project, &path, &root);
            } else if has_extension(&path, &["sql"]) {
                self.sql_file(Group::Folder, &path, &root);
            }
        }
        Ok(())
    }

    fn dbt_file(&mut self, project: &DbtProject, path: &Path, root: &Path) {
        let Some((file, label)) = self.read(path, root) else {
            return;
        };
        let text = file.text().to_string();
        let found = if has_extension(path, &["sql"]) {
            dbt::find_in_sql(&text, path, project, self.target, self.catalog)
        } else {
            dbt::find_in_yaml(&text, project, self.target)
        };
        let own = dbt::builds(project, path, self.target) == dbt::Same::Yes;
        self.add_file(Group::Dbt, file, label, &text, found, own);
    }

    fn notebook(&mut self, path: &Path, root: &Path) {
        let Some((file, label)) = self.read(path, root) else {
            return;
        };
        let name = path.display().to_string();
        if crate::notebook::files::is_legacy_path(&name) {
            let why = localization::deferred_text("workbench.refactor.old_notebook");
            self.found.unread.push((label, why));
            return;
        }
        let loaded =
            crate::notebook::files::load_file(&name, file.text(), Some(self.profile.database_type));
        let doc = match loaded {
            Ok(loaded) => loaded.doc,
            Err(e) => {
                self.found.unread.push((label, DisplayMessage::raw(e)));
                return;
            }
        };
        let at = self.found.files.len();
        self.found.files.push(file);
        for (index, cell) in doc.cells.iter().enumerate() {
            if cell.kind != CellKind::Sql {
                continue;
            }
            let runs = cell_runs(&doc, cell, self.profile);
            if runs == Runs::Elsewhere {
                self.found.files_elsewhere += 1;
                continue;
            }
            let mut found = self.find_in_cell(&cell.source);
            if runs == Runs::Unstated {
                doubt_database(&mut found);
            }
            let place = Place::Cell {
                file: at,
                cell: index,
            };
            let label = format!("{label} [{}]", index + 1);
            self.keep(Group::Notebooks, place, label, &cell.source, found, false);
        }
    }

    /// The files of `root` a rename can touch, and the dbt projects in it.
    fn walk(&mut self, root: &Path) -> Result<(Vec<PathBuf>, Vec<PathBuf>), ReadError> {
        let ignored = GitignoreMatcher::load(root);
        let mut files = Vec::new();
        let mut projects = Vec::new();
        let mut folders = vec![root.to_path_buf()];
        while let Some(folder) = folders.pop() {
            self.stopped()?;
            let entries = match std::fs::read_dir(&folder) {
                Ok(entries) => entries,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    self.found.unread.push((
                        folder.display().to_string(),
                        DisplayMessage::raw(e.to_string()),
                    ));
                    continue;
                }
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().to_string();
                // Links are not followed: they lead out of the folder.
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                if name.starts_with('.') || ignored.ignores(&path, kind.is_dir()) {
                    continue;
                }
                if kind.is_dir() {
                    if !["target", "node_modules", "dbt_packages"].contains(&name.as_str()) {
                        folders.push(path);
                    }
                } else if kind.is_file() {
                    if name == "dbt_project.yml" {
                        projects.push(folder.clone());
                    }
                    if is_notebook(&path) || has_extension(&path, &["sql", "yml", "yaml"]) {
                        files.push(path);
                    }
                }
                if files.len() >= MAX_FILES {
                    self.found.more_files = true;
                    files.sort();
                    return Ok((files, projects));
                }
            }
        }
        files.sort();
        Ok((files, projects))
    }

    /// The model files that must take the new name, because dbt names a model
    /// after its file.
    fn models(&mut self) {
        if self.target.column.is_some() {
            return;
        }
        let new = &self.target.new_name;
        let fits = new
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-'));
        let mut paths = Vec::new();
        for project in &self.projects {
            for node in &project.nodes {
                if let Some(path) = &node.path
                    && node.name.eq_ignore_ascii_case(&self.target.table)
                    && dbt::same(&node.relation, self.target) == dbt::Same::Yes
                    && path.is_file()
                    && !has_extension(path, &["yml", "yaml"])
                {
                    // A snapshot is named inside its file, not by it.
                    if node.kind == NodeKind::Snapshot {
                        self.found.model_stuck = true;
                        continue;
                    }
                    paths.push(path.clone());
                }
            }
        }
        for path in paths {
            let to = path.with_file_name(match path.extension() {
                Some(e) => format!("{new}.{}", e.to_string_lossy()),
                None => new.clone(),
            });
            if !fits || self.open_paths.contains(&real(&path)) {
                self.found.model_stuck = true;
                continue;
            }
            let known = self
                .found
                .files
                .iter()
                .position(|f| real(&f.path) == real(&path));
            let index = match known {
                Some(index) => index,
                None => match FileText::read(&path) {
                    Ok(Some(file)) => {
                        self.found.files.push(file);
                        self.found.files.len() - 1
                    }
                    _ => {
                        self.found.model_stuck = true;
                        continue;
                    }
                },
            };
            self.found.moves.push((index, to));
        }
        // References were found, their model was not.
        if self.found.moves.is_empty() && self.found.sources.iter().any(|s| !s.models.is_empty()) {
            self.found.model_stuck = true;
        }
    }

    fn objects(&mut self) {
        let scan = self.scan;
        for (index, object) in scan.objects.iter().enumerate() {
            self.keep(
                Group::Database,
                Place::Object(index),
                object.object.label(),
                &object.object.text,
                object.found.clone(),
                false,
            );
        }
    }
}

fn is_notebook(path: &Path) -> bool {
    crate::notebook::files::is_notebook_path(&path.to_string_lossy())
}

/// The line around `span` and the line number, shortened when it is long.
fn line_around(text: &str, span: &Range<usize>, new: Option<&str>) -> (usize, String) {
    let start = text[..span.start].rfind('\n').map_or(0, |i| i + 1);
    let end = text[span.end..]
        .find('\n')
        .map_or(text.len(), |i| span.end + i);
    let number = text[..start].matches('\n').count() + 1;
    let (head, tail) = (text[start..span.start].trim_start(), &text[span.end..end]);
    let skip = head.chars().count().saturating_sub(CONTEXT);
    let mut line = String::new();
    if skip > 0 {
        line.push('…');
    }
    line.extend(head.chars().skip(skip));
    line.push_str(new.unwrap_or(&text[span.clone()]));
    line.extend(tail.chars().take(CONTEXT));
    if tail.chars().count() > CONTEXT {
        line.push('…');
    }
    // The text shaper panics on a line break, and a tab shows as a box.
    (number, line.trim_end().replace(['\r', '\n', '\t'], " "))
}

impl Gathered {
    fn into_preview(self, scan: DatabaseScan) -> Preview {
        let mut rows = Vec::new();
        for (index, source) in self.sources.iter().enumerate() {
            for (at, found) in source.found.iter().enumerate() {
                let (number, before) = line_around(&source.text, &found.span, None);
                let after = found
                    .replacement
                    .as_deref()
                    .map(|new| line_around(&source.text, &found.span, Some(new)).1);
                let model = source.models.contains(&at);
                let why = match found.certainty {
                    Certainty::Proven => None,
                    Certainty::Unproven(why) => Some(why),
                };
                rows.push(Row {
                    edit: Edit::Text {
                        source: index,
                        found: at,
                    },
                    group: source.group,
                    label: DisplayMessage::raw(format!("{}:{number}", source.label)),
                    before,
                    ticked: why.is_none() && after.is_some() && !(model && self.model_stuck),
                    after,
                    why,
                    model,
                });
            }
        }
        for (index, (file, to)) in self.moves.iter().enumerate() {
            let name = |p: &Path| {
                p.file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default()
            };
            let from = &self.files[*file].path;
            rows.push(Row {
                edit: Edit::Move(index),
                group: Group::Dbt,
                label: DisplayMessage::raw(from.display().to_string()),
                before: name(from),
                after: Some(name(to)),
                why: None,
                ticked: !self.model_stuck,
                model: true,
            });
        }
        let carried = scan
            .snapshot
            .as_ref()
            .map(|s| carried_names(&scan.target, s))
            .unwrap_or_default();
        for (index, name) in carried.iter().enumerate() {
            rows.push(Row {
                edit: Edit::Carried(index),
                group: Group::Names,
                label: localization::deferred_text(if name.index {
                    "workbench.refactor.an_index"
                } else {
                    "workbench.refactor.a_constraint"
                }),
                before: name.old.clone(),
                after: name.sql.is_some().then(|| name.new.clone()),
                why: None,
                ticked: false,
                model: false,
            });
        }
        // What was proven first, then what the reader has to judge.
        rows.sort_by_key(|r| (r.why.is_some(), r.group));
        Preview {
            scan,
            rows,
            carried,
            files_read: self.files_read,
            files_elsewhere: self.files_elsewhere,
            more_files: self.more_files,
            unread: self.unread,
            open: self.open,
            sources: self.sources,
            files: self.files,
            moves: self.moves,
            model_stuck: self.model_stuck,
        }
    }
}

impl Preview {
    /// The ticked matches of each source, in order.
    fn ticked(&self) -> BTreeMap<usize, Vec<usize>> {
        let mut out: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for row in self.rows.iter().filter(|r| r.ticked) {
            if let Edit::Text { source, found } = row.edit {
                out.entry(source).or_default().push(found);
            }
        }
        out
    }

    fn new_text(&self, source: usize, found: &[usize]) -> String {
        let source = &self.sources[source];
        splice(
            &source.text,
            found.iter().filter_map(|&i| {
                let found = &source.found[i];
                Some((&found.span, found.replacement.as_deref()?))
            }),
        )
    }

    /// The matches `found` of one source as edits of its text.
    fn edits(&self, source: usize, found: &[usize]) -> Vec<(Range<usize>, String)> {
        found
            .iter()
            .filter_map(|&at| {
                let found = &self.sources[source].found[at];
                Some((found.span.clone(), found.replacement.clone()?))
            })
            .collect()
    }

    /// Whether anything outside the database is ticked.
    pub fn has_changes(&self) -> bool {
        self.rows
            .iter()
            .any(|r| r.ticked && !matches!(r.group, Group::Database | Group::Names))
    }

    /// The tab and file changes of the ticked rows. `buffers` are the open
    /// texts' tabs, in the order they were searched.
    pub fn changes(&self, buffers: &[Buffer]) -> Result<Changes, Refusal> {
        let models = || self.rows.iter().filter(|r| r.model);
        if models().any(|r| r.ticked) {
            if self.model_stuck {
                return Err(Refusal::ModelStuck);
            }
            if models().any(|r| !r.ticked) {
                return Err(Refusal::ModelApart);
            }
        }
        let mut out = Vec::new();
        let mut files: BTreeMap<usize, FileChange> = BTreeMap::new();
        let mut cells: BTreeMap<usize, Vec<CellChange>> = BTreeMap::new();
        for (index, found) in self.ticked() {
            let after = self.new_text(index, &found);
            match self.sources[index].place {
                Place::Open(at) => {
                    if let Some(buffer) = buffers.get(at) {
                        out.push(BufferChange {
                            buffer: buffer.clone(),
                            label: self.open[at].label.clone(),
                            before: self.open[at].text.clone(),
                            after,
                        });
                    }
                }
                Place::File(at) => {
                    files.insert(at, self.files[at].with_text(&after));
                }
                Place::Cell { file, cell } => {
                    cells.entry(file).or_default().push((cell, index, found));
                }
                Place::Object(_) => {}
            }
        }
        for (at, edits) in cells {
            let file = &self.files[at];
            let name = file.path.display().to_string();
            // Saving a Jupyter file as SQLLY's own would drop its outputs, its
            // kernel and every field SQLLY does not know.
            if crate::notebook::files::is_ipynb_path(&name) {
                let edits: Vec<CellEdits> = edits
                    .iter()
                    .map(|(cell, source, found)| CellEdits {
                        cell: *cell,
                        edits: self.edits(*source, found),
                    })
                    .collect();
                let text = replace_in_cells(file.text(), &edits).ok_or_else(|| {
                    Refusal::Notebook(localization::format(
                        "workbench.refactor.notebook_not_edited",
                        &[("name", &name)],
                    ))
                })?;
                files.insert(at, file.with_text(&text));
                continue;
            }
            let db = Some(self.scan.target.db);
            let mut doc = crate::notebook::files::load_file(&name, file.text(), db)
                .map_err(Refusal::Notebook)?
                .doc;
            for (cell, source, found) in edits {
                if let Some(cell) = doc.cells.get_mut(cell) {
                    cell.source = self.new_text(source, &found);
                }
            }
            let text = crate::notebook::files::file_text(&name, &doc);
            files.insert(at, file.with_text(&text));
        }
        for row in self.rows.iter().filter(|r| r.ticked) {
            if let Edit::Move(index) = row.edit {
                let (at, to) = &self.moves[index];
                let change = files
                    .remove(at)
                    .unwrap_or_else(|| self.files[*at].with_text(self.files[*at].text()));
                files.insert(*at, change.renamed(to.clone()));
            }
        }
        Ok(Changes {
            buffers: out,
            files: files.into_values().collect(),
        })
    }

    /// The database objects with ticked edits, in their new text.
    pub fn objects(&self) -> Vec<ObjectText> {
        self.ticked()
            .into_iter()
            .filter_map(|(index, found)| {
                let Place::Object(at) = self.sources[index].place else {
                    return None;
                };
                Some(ObjectText {
                    text: self.new_text(index, &found),
                    ..self.scan.objects[at].object.clone()
                })
            })
            .collect()
    }

    /// The objects of [`Self::objects`] as the search read them.
    pub fn objects_before(&self) -> Vec<ObjectText> {
        self.ticked()
            .into_keys()
            .filter_map(|index| match self.sources[index].place {
                Place::Object(at) => Some(self.scan.objects[at].object.clone()),
                _ => None,
            })
            .collect()
    }

    /// Objects that return `*` of the table and keep their text.
    pub fn refresh(&self, changed: &[ObjectText]) -> Vec<ObjectText> {
        self.scan
            .objects
            .iter()
            .filter(|o| {
                o.found
                    .iter()
                    .any(|f| f.certainty == Certainty::Unproven(Why::Star))
                    && !changed
                        .iter()
                        .any(|c| c.schema == o.object.schema && c.name == o.object.name)
            })
            .map(|o| o.object.clone())
            .collect()
    }

    /// Warnings for the changed objects that also select `*`: altering one
    /// renames its own column.
    pub fn star_warnings(&self, changed: &[ObjectText]) -> Vec<DisplayMessage> {
        if self.scan.target.db.connection_kind() != ConnectionKind::Tds {
            return Vec::new();
        }
        let star = |f: &Found| f.certainty == Certainty::Unproven(Why::Star);
        self.scan
            .objects
            .iter()
            .filter(|o| {
                matches!(o.object.kind, ObjectKind::View | ObjectKind::TableFunction)
                    && o.found.iter().any(star)
                    && changed
                        .iter()
                        .any(|c| c.schema == o.object.schema && c.name == o.object.name)
            })
            .map(|o| star_warning(&o.object))
            .collect()
    }

    pub fn ticked_names(&self) -> Vec<CarriedName> {
        self.rows
            .iter()
            .filter(|r| r.ticked)
            .filter_map(|r| match r.edit {
                Edit::Carried(index) => Some(self.carried[index].clone()),
                _ => None,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::DatabaseType;
    use sqlly_intel::dbt::LoadOptions;

    fn scan(table: &str, column: Option<&str>, new: &str) -> DatabaseScan {
        let columns = [
            ("customers", "id"),
            ("customers", "email"),
            ("orders", "id"),
        ]
        .map(|(t, c)| ("public".to_string(), t.to_string(), c.to_string()));
        DatabaseScan {
            target: Target {
                db: DatabaseType::Postgres,
                database: "shop".into(),
                schema: "public".into(),
                table: table.into(),
                column: column.map(Into::into),
                new_name: new.into(),
            },
            view: false,
            catalog: Catalog::new(DatabaseType::Postgres, Some("public"), columns),
            snapshot: None,
            objects: Vec::new(),
            unread: Vec::new(),
            checked: 0,
            truncated: false,
        }
    }

    fn profile() -> ConnectionProfile {
        let mut profile = ConnectionProfile::azure_sql_entra_browser("p", "server", "shop");
        profile.database_type = DatabaseType::Postgres;
        profile
    }

    fn write(dir: &Path, name: &str, text: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
        std::fs::write(&path, text).expect("write");
        path
    }

    fn preview(dir: &Path, open_paths: Vec<PathBuf>, scan: DatabaseScan) -> Preview {
        let search = Search {
            open: Vec::new(),
            open_paths,
            library: dir.join("no library"),
            folder: Some(dir.to_path_buf()),
            keep_output: true,
        };
        let profile = profile();
        let cancel = CancellationToken::new();
        let mut finder = Finder::new(&profile, &scan, search, &cancel);
        finder.library().expect("library");
        finder.folder().expect("folder");
        finder.models();
        let found = finder.found;
        found.into_preview(scan)
    }

    #[test]
    fn a_folder_is_read_without_ignored_or_open_files() {
        let dir = tempfile::tempdir().expect("dir");
        write(dir.path(), ".gitignore", "build/\n");
        write(dir.path(), "a.sql", "select email from customers");
        write(dir.path(), "build/b.sql", "select email from customers");
        write(dir.path(), "notes.txt", "email customers");
        let open = write(dir.path(), "open.sql", "select email from customers");
        let preview = preview(
            dir.path(),
            vec![open],
            scan("customers", Some("email"), "contact"),
        );
        let labels: Vec<_> = preview.rows.iter().map(|r| r.label.fallback()).collect();
        assert_eq!(labels, ["a.sql:1"]);
        assert!(preview.rows[0].ticked);
        let changes = preview.changes(&[]).expect("changes");
        assert_eq!(changes.files.len(), 1);
        assert!(changes.buffers.is_empty());
    }

    #[test]
    fn a_jupyter_file_keeps_its_outputs_its_kernel_and_unknown_fields() {
        let dir = tempfile::tempdir().expect("dir");
        let text = r#"{"cells": [
 {"cell_type": "code", "execution_count": 3, "metadata": {"x": 1}, "x-cell": true,
  "outputs": [{"output_type": "stream", "name": "stdout", "text": ["1 row"]}],
  "source": ["%%sql\n", "select email from customers"]}],
 "metadata": {"kernelspec": {"display_name": "Python 3", "name": "python3"}},
 "nbformat": 4, "nbformat_minor": 5, "x-file": [1]}"#;
        write(dir.path(), "a.ipynb", text);
        let preview = preview(
            dir.path(),
            Vec::new(),
            scan("customers", Some("email"), "contact"),
        );
        assert!(preview.rows.iter().any(|r| r.ticked));
        let changes = preview.changes(&[]).expect("changes");
        let write = |path: &Path, bytes: &[u8]| std::fs::write(path, bytes);
        sqlly_services::refactor::apply::apply_files(&changes.files, &write).expect("apply");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.ipynb")).expect("read"),
            text.replace("select email from", "select contact AS email from")
        );
    }

    #[test]
    fn a_tab_without_a_known_database_starts_unticked() {
        let scan = scan("customers", Some("email"), "contact");
        let open = |unstated| OpenText {
            label: "tab".into(),
            text: "select email from customers".into(),
            dbt: None,
            notebook: false,
            unstated,
        };
        let search = Search {
            open: vec![open(false), open(true)],
            open_paths: Vec::new(),
            library: PathBuf::new(),
            folder: None,
            keep_output: true,
        };
        let (profile, cancel) = (profile(), CancellationToken::new());
        let mut finder = Finder::new(&profile, &scan, search, &cancel);
        finder.open_tabs();
        let found = finder.found;
        let preview = found.into_preview(scan);
        let rows: Vec<_> = preview.rows.iter().map(|r| (r.why, r.ticked)).collect();
        assert_eq!(rows, [(None, true), (Some(Why::DatabaseNotStated), false)]);
    }

    #[test]
    fn unproven_matches_start_unticked_and_come_last() {
        let dir = tempfile::tempdir().expect("dir");
        write(dir.path(), "a.sql", "-- email\nselect email from customers");
        let preview = preview(
            dir.path(),
            Vec::new(),
            scan("customers", Some("email"), "contact"),
        );
        assert_eq!(preview.rows.len(), 2);
        assert_eq!(preview.rows[0].why, None);
        assert_eq!(preview.rows[1].why, Some(Why::Comment));
        assert!(!preview.rows[1].ticked);
    }

    #[test]
    fn a_model_file_and_its_references_change_together_or_not_at_all() {
        let dir = tempfile::tempdir().expect("dir");
        let root = dir.path();
        write(
            root,
            "dbt_project.yml",
            "name: shop\nprofile: shop\nmodel-paths: [models]\n",
        );
        write(
            root,
            "profiles.yml",
            "shop:\n  target: dev\n  outputs:\n    dev:\n      type: postgres\n      schema: public\n      dbname: shop\n",
        );
        write(root, "models/customers.sql", "select 1 as id");
        write(
            root,
            "models/report.sql",
            "select id from {{ ref('customers') }}",
        );
        let project = DbtProject::load(root, &LoadOptions::default()).expect("project");
        let scan = scan("customers", None, "clients");
        let search = Search {
            open: Vec::new(),
            open_paths: Vec::new(),
            library: root.join("no library"),
            folder: Some(root.to_path_buf()),
            keep_output: true,
        };
        let (profile, cancel) = (profile(), CancellationToken::new());
        let mut finder = Finder::new(&profile, &scan, search, &cancel);
        // Loaded here so the test does not read this machine's profiles.
        finder.projects.push(Arc::new(project));
        finder.folder().expect("folder");
        finder.models();
        let found = finder.found;
        let mut preview = found.into_preview(scan);
        assert_eq!(preview.moves.len(), 1);
        let changes = preview.changes(&[]).expect("changes");
        assert_eq!(changes.files.len(), 2);
        assert!(changes.files.iter().any(|f| f.to.ends_with("clients.sql")));
        let row = preview.rows.iter_mut().find(|r| r.model).expect("model");
        row.ticked = false;
        assert_eq!(preview.changes(&[]).err(), Some(Refusal::ModelApart));
    }

    /// A dbt project whose `customers` model builds `public.customers`.
    fn shop_project(root: &Path) -> DbtProject {
        write(
            root,
            "dbt_project.yml",
            "name: shop\nprofile: shop\nmodel-paths: [models]\n",
        );
        write(
            root,
            "profiles.yml",
            "shop:\n  target: dev\n  outputs:\n    dev:\n      type: postgres\n      schema: public\n      dbname: shop\n",
        );
        write(
            root,
            "models/customers.sql",
            "select customers.id from {{ this }}",
        );
        write(
            root,
            "models/report.sql",
            "select customers.id from {{ ref('customers') }}",
        );
        DbtProject::load(root, &LoadOptions::default()).expect("project")
    }

    #[test]
    fn a_prefix_that_a_ref_gives_follows_the_model() {
        for stuck in [false, true] {
            let dir = tempfile::tempdir().expect("dir");
            let root = dir.path();
            let project = shop_project(root);
            let scan = scan("customers", None, "clients");
            let model = root.join("models/customers.sql");
            let search = Search {
                open: Vec::new(),
                open_paths: if stuck { vec![model] } else { Vec::new() },
                library: root.join("no library"),
                folder: Some(root.to_path_buf()),
                keep_output: true,
            };
            let (profile, cancel) = (profile(), CancellationToken::new());
            let mut finder = Finder::new(&profile, &scan, search, &cancel);
            finder.projects.push(Arc::new(project));
            finder.folder().expect("folder");
            finder.models();
            assert_eq!(finder.found.model_stuck, stuck);
            let found = finder.found;
            let preview = found.into_preview(scan);
            let proven: Vec<_> = preview.rows.iter().filter(|r| r.why.is_none()).collect();
            // The `ref` and the prefix, and the model's own prefix and its
            // file when it is not open.
            assert_eq!(proven.len(), if stuck { 2 } else { 4 });
            assert!(proven.iter().all(|r| r.model && r.ticked != stuck));
        }
    }

    #[test]
    fn an_altered_view_that_selects_everything_comes_with_a_warning() {
        let object = ObjectText {
            kind: ObjectKind::View,
            schema: "public".into(),
            name: "v".into(),
            text: String::new(),
            off: Vec::new(),
        };
        let mut scan = scan("customers", Some("email"), "contact");
        scan.target.db = DatabaseType::SqlServer;
        scan.objects = vec![sqlly_services::refactor::ScannedObject {
            object: object.clone(),
            found: vec![Found {
                span: 0..0,
                replacement: None,
                certainty: Certainty::Unproven(Why::Star),
            }],
        }];
        let preview = Gathered::default().into_preview(scan);
        assert_eq!(
            preview.star_warnings(std::slice::from_ref(&object)).len(),
            1
        );
        assert!(preview.star_warnings(&[]).is_empty());
        assert!(preview.refresh(std::slice::from_ref(&object)).is_empty());
        assert_eq!(preview.refresh(&[]).len(), 1);
    }

    #[test]
    fn a_snapshot_is_not_renamed_by_its_file() {
        let dir = tempfile::tempdir().expect("dir");
        let root = dir.path();
        write(root, "dbt_project.yml", "name: shop\nprofile: shop\n");
        write(
            root,
            "profiles.yml",
            "shop:\n  target: dev\n  outputs:\n    dev:\n      type: postgres\n      schema: public\n      dbname: shop\n",
        );
        write(
            root,
            "snapshots/customers.sql",
            "{% snapshot customers %}\n{{ config(target_schema='public') }}\nselect 1 as id\n{% endsnapshot %}",
        );
        let project = DbtProject::load(root, &LoadOptions::default()).expect("project");
        assert!(project.nodes.iter().any(|n| n.kind == NodeKind::Snapshot));
        let scan = scan("customers", None, "clients");
        let search = Search {
            open: Vec::new(),
            open_paths: Vec::new(),
            library: root.join("no library"),
            folder: None,
            keep_output: true,
        };
        let (profile, cancel) = (profile(), CancellationToken::new());
        let mut finder = Finder::new(&profile, &scan, search, &cancel);
        finder.projects.push(Arc::new(project));
        finder.models();
        assert!(finder.found.moves.is_empty());
        assert!(finder.found.model_stuck);
    }

    #[test]
    fn long_lines_are_cut_around_the_match() {
        let text = format!("first\n{}email{}", "a".repeat(200), "b".repeat(200));
        let at = text.find("email").expect("match");
        let (number, line) = line_around(&text, &(at..at + 5), Some("contact"));
        assert_eq!(number, 2);
        assert!(line.starts_with('…') && line.ends_with('…'));
        assert!(line.contains("acontactb"));
        assert_eq!(line.chars().count(), CONTEXT * 2 + 7 + 2);
    }

    #[test]
    fn notebook_references_keep_every_offset() {
        let text = "select email from customers where id = {{ été }}";
        let (masked, stand_ins) = mask_templates(text);
        assert_eq!(masked.len(), text.len());
        assert_eq!(masked.find("customers"), text.find("customers"));
        assert_eq!(stand_ins.len(), 1);
    }
}
