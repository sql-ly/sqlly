//! Files and folders a person asked for (exports, dumps, scripts), written so
//! that an earlier good one survives until the new one is complete.
//!
//! The rows go into a file with a recognisable hidden name beside the target,
//! which takes the target's name only on [`StagedFile::commit`]. Dropping a
//! [`StagedFile`] (an error, a cancel) deletes it and leaves the target as it
//! was. Where the folder does not allow another file, as for an app that was
//! granted only the chosen file, the staging file lives in the system's temp
//! folder and is copied over the target at the end. Pipes and devices such as
//! `/dev/stdout` are written directly.
//!
//! Output that is complete is never deleted here: what cannot get its name is
//! kept under another one, and the error says which.
//!
//! While a run lives it holds a lock file beside its staging file. Only what
//! has a lock file that nobody holds is what a crash left, and removed later.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use sqlly_core::{DisplayMessage, StudioError};

const MARK: &str = ".sqlly-";
const ENDING: &str = ".part";
const LOCK_ENDING: &str = ".lock";
/// A staging file untouched for this long belongs to a run that is gone.
const LEFTOVER_AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// Room for the mark and the id within the 255 bytes most systems allow.
const MAX_NAME_BYTES: usize = 190;

/// Why finished output did not get its name.
#[derive(Debug)]
pub enum CommitError {
    Io(io::Error),
    /// The target could not be replaced, for example because another program
    /// has it open. The complete output is in `kept`.
    NotReplaced {
        target: PathBuf,
        kept: PathBuf,
        error: io::Error,
    },
    /// Copying over the target stopped halfway: the earlier content is gone.
    /// The complete output is in `kept`.
    Damaged {
        target: PathBuf,
        kept: PathBuf,
        error: io::Error,
    },
    /// A folder could neither be brought up to date nor back to what it was.
    /// The files that are not in it are in `kept`.
    Mixed {
        target: PathBuf,
        kept: PathBuf,
        error: io::Error,
    },
}

impl From<io::Error> for CommitError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl CommitError {
    pub fn message(&self) -> DisplayMessage {
        let (key, target, kept, error) = match self {
            Self::Io(error) => return DisplayMessage::raw(error.to_string()),
            Self::NotReplaced {
                target,
                kept,
                error,
            } => ("services.safe_output.not_replaced", target, kept, error),
            Self::Damaged {
                target,
                kept,
                error,
            } => ("services.safe_output.damaged", target, kept, error),
            Self::Mixed {
                target,
                kept,
                error,
            } => ("services.safe_output.mixed", target, kept, error),
        };
        let (target, kept) = (target.display().to_string(), kept.display().to_string());
        let fallback = match self {
            Self::Damaged { .. } => format!(
                "{target} was not written to the end: {error}. What was in it before is lost. The complete export is in {kept}"
            ),
            Self::Mixed { .. } => format!(
                "{target} now has files of the earlier and of the new export: {error}. The other files of both are in {kept}"
            ),
            _ => {
                format!("{target} could not be replaced: {error}. The complete export is in {kept}")
            }
        };
        DisplayMessage::new(key, fallback)
            .with_arg("path", target)
            .with_arg("detail", error.to_string())
            .with_arg("kept_path", kept)
    }
}

impl From<CommitError> for StudioError {
    fn from(error: CommitError) -> Self {
        match error {
            CommitError::Io(error) => Self::Io(error),
            kept => Self::Message(kept.message()),
        }
    }
}

/// Lock files of this process. The lock says the same to other processes, but
/// on some network drives not to this one.
static ACTIVE: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

fn active() -> MutexGuard<'static, BTreeSet<PathBuf>> {
    ACTIVE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `.a.sql.sqlly-0f….part` has `.a.sql.sqlly-0f….lock`.
fn lock_of(staging: &Path) -> PathBuf {
    let name = staging.file_name().unwrap_or_default().to_string_lossy();
    let name = name.strip_suffix(ENDING).unwrap_or(&name);
    staging.with_file_name(format!("{name}{LOCK_ENDING}"))
}

/// Marks a staging file or folder as in use for as long as the run lives,
/// however long it writes nothing. The system lets go of it after a crash.
///
/// Never a lock on the staging file itself: the vendors' tools and others
/// write to that through handles of their own, which Windows and Linux's SMB
/// drives refuse while it is locked.
#[derive(Debug)]
struct Guard {
    staging: PathBuf,
    lock: PathBuf,
    /// `None` where it could not be made. Then nothing is removed later.
    file: Option<File>,
    /// What is in `staging` stays there on purpose.
    kept: bool,
}

impl Guard {
    fn hold(staging: &Path) -> Self {
        let lock = lock_of(staging);
        active().insert(lock.clone());
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        // On Windows an open handle that lets nobody delete it is enough.
        #[cfg(windows)]
        std::os::windows::fs::OpenOptionsExt::share_mode(&mut options, 0x1 | 0x2);
        #[cfg(not(windows))]
        options.read(true);
        let file = options.open(&lock).ok();
        #[cfg(not(windows))]
        if let Some(file) = &file {
            let _ = file.try_lock();
        }
        Self {
            staging: staging.to_path_buf(),
            lock,
            file,
            kept: false,
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        // What could not be deleted, for example because pg_dump still has it
        // open on Windows, needs the lock file: the cleanup goes by it.
        let left = !self.kept && !is_gone(&self.staging);
        if self.file.take().is_some() && !left {
            let _ = std::fs::remove_file(&self.lock);
        }
        active().remove(&self.lock);
    }
}

/// Not when that cannot be found out.
fn is_gone(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
}

/// Whether a run may still hold `lock`. Also when that cannot be found out, as
/// on some network drives.
fn in_use(lock: &Path) -> bool {
    let name = lock.file_name();
    if active().iter().any(|held| held.file_name() == name) {
        return true;
    }
    let mut options = OpenOptions::new();
    #[cfg(windows)]
    {
        // DELETE
        std::os::windows::fs::OpenOptionsExt::access_mode(&mut options, 0x0001_0000);
        options.open(lock).is_err()
    }
    #[cfg(not(windows))]
    {
        let file = options.read(true).write(true).open(lock);
        !file.is_ok_and(|file| file.try_lock().is_ok())
    }
}

/// The copies from the temp folder over a target that are under way.
struct Copies {
    state: Mutex<CopyState>,
    changed: Condvar,
}

struct CopyState {
    leaving: bool,
    /// The staging files, with the name each was meant for.
    running: BTreeMap<PathBuf, PathBuf>,
    /// Where [`Copies::finish`] has put them.
    moved: BTreeMap<PathBuf, PathBuf>,
}

static COPIES: Copies = Copies::new();

/// How long quitting waits for copies.
const PATIENCE: Duration = Duration::from_secs(5);

/// Before the app ends: waits a few seconds for finished exports that are
/// being copied over their target. What takes longer gets an ordinary name in
/// the temp folder, because the target will be cut off.
pub fn finish_copies() {
    COPIES.finish(PATIENCE);
}

impl Copies {
    const fn new() -> Self {
        Self {
            state: Mutex::new(CopyState {
                leaving: false,
                running: BTreeMap::new(),
                moved: BTreeMap::new(),
            }),
            changed: Condvar::new(),
        }
    }

    fn state(&self) -> MutexGuard<'_, CopyState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Once the app is quitting, no copy starts. The complete file gets an
    /// ordinary name at once, and the error says where it is.
    fn begin(&self, staging: &Path, dest: &Path) -> Result<(), PathBuf> {
        let mut state = self.state();
        if state.leaving {
            return Err(set_aside(staging, dest));
        }
        state
            .running
            .insert(staging.to_path_buf(), dest.to_path_buf());
        Ok(())
    }

    /// Returns where the staging file is, if it was moved meanwhile.
    fn end(&self, staging: &Path) -> Option<PathBuf> {
        let mut state = self.state();
        state.running.remove(staging);
        self.changed.notify_all();
        state.moved.remove(staging)
    }

    fn finish(&self, patience: Duration) {
        let mut state = self.state();
        state.leaving = true;
        let (mut state, _) = self
            .changed
            .wait_timeout_while(state, patience, |state| !state.running.is_empty())
            .unwrap_or_else(PoisonError::into_inner);
        for (staging, dest) in std::mem::take(&mut state.running) {
            let place = set_aside(&staging, &dest);
            state.moved.insert(staging, place);
        }
    }
}

/// Gives a complete file in the temp folder an ordinary name there. If that
/// fails, it keeps its own and no cleanup takes it.
fn set_aside(staging: &Path, dest: &Path) -> PathBuf {
    let name = Path::new(dest.file_name().unwrap_or_default());
    move_to_free_name(staging, &folder_of(staging).join(name), "new", None).unwrap_or_else(|| {
        keep_from_cleanup(staging);
        staging.to_path_buf()
    })
}

/// Whether [`keep_from_cleanup`] was here, or a person who wants to keep it.
pub(crate) fn is_read_only(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.permissions().readonly())
}

/// For a complete file that has to keep its hidden name: takes away what marks
/// it as a leftover, for ordinary and for private ones.
fn keep_from_cleanup(staging: &Path) {
    let _ = std::fs::remove_file(lock_of(staging));
    if let Ok(meta) = std::fs::metadata(staging) {
        let mut permissions = meta.permissions();
        permissions.set_readonly(true);
        let _ = std::fs::set_permissions(staging, permissions);
    }
}

#[derive(Debug)]
enum Staging {
    /// Not a regular file: written as it is.
    Direct,
    Sibling(PathBuf),
    /// In the system's temp folder, copied over the target at the end.
    Elsewhere(PathBuf),
}

/// One output file on its way to `target`.
#[derive(Debug)]
pub struct StagedFile {
    /// As the person named it.
    target: PathBuf,
    /// Behind any symlinks, so a link stays a link.
    dest: PathBuf,
    staging: Staging,
    /// `dest` did not exist and was only created to see whether it can be.
    placeholder: bool,
    /// [`set_aside`] has dealt with the staging file.
    aside: bool,
    guard: Option<Guard>,
}

impl StagedFile {
    /// Prepares the output, creating missing folders. Fails when the target
    /// could not be written in the end.
    pub fn create(target: &Path) -> io::Result<Self> {
        Self::staged(target, None)
    }

    /// For content that must not stay behind and that nobody else may read.
    /// The staging file's name starts with `prefix`, and removing it after a
    /// crash is up to the caller, who also has to mark it as in use. One that
    /// is read-only has to stay: it is complete and could not be renamed.
    pub fn create_private(target: &Path, prefix: &str) -> io::Result<Self> {
        Self::staged(target, Some(prefix))
    }

    fn staged(target: &Path, private: Option<&str>) -> io::Result<Self> {
        let mut staged = Self {
            target: target.to_path_buf(),
            dest: target.to_path_buf(),
            staging: Staging::Direct,
            placeholder: false,
            aside: false,
            guard: None,
        };
        let Some(dest) = regular_target(target)? else {
            return Ok(staged);
        };
        let existing = match std::fs::metadata(&dest) {
            Ok(meta) if meta.is_dir() => return Err(io::ErrorKind::IsADirectory.into()),
            Ok(meta) => {
                // A read-only file stays protected, although a rename would
                // get past it.
                drop(OpenOptions::new().write(true).open(&dest)?);
                Some(meta)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        let folder = folder_of(&dest);
        std::fs::create_dir_all(&folder)?;
        let id = uuid::Uuid::new_v4().simple();
        let name = match private {
            Some(prefix) => format!("{prefix}{id}"),
            None => {
                remove_leftovers(&folder, |name| name == staging_stem(&dest));
                // There nobody comes back to the same name.
                remove_leftovers(&std::env::temp_dir(), |name| !name.is_empty());
                format!("{}{MARK}{id}{ENDING}", staging_stem(&dest))
            }
        };
        let mode = match (private, &existing) {
            (Some(_), _) => Mode::OwnerOnly,
            (None, Some(existing)) => Mode::Like(existing),
            (None, None) => Mode::Usual,
        };
        // The lock first: without one, nothing removes it after a crash.
        let stage = |folder: &Path, mode| {
            let path = folder.join(&name);
            let guard = private.is_none().then(|| Guard::hold(&path));
            create_new(&path, mode).map(|_| (path, guard))
        };
        match stage(&folder, mode) {
            Ok((path, guard)) => {
                staged.staging = Staging::Sibling(path);
                staged.guard = guard;
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem
                ) =>
            {
                if existing.is_none() {
                    create_new(&dest, mode)?;
                    staged.placeholder = true;
                    // Dropping it removes the placeholder.
                    staged.dest = dest.clone();
                }
                let (path, guard) = stage(&std::env::temp_dir(), Mode::OwnerOnly)?;
                staged.staging = Staging::Elsewhere(path);
                staged.guard = guard;
            }
            Err(error) => return Err(error),
        }
        staged.dest = dest;
        Ok(staged)
    }

    /// Where the content goes for now. Also for tools that are told a path.
    pub fn path(&self) -> &Path {
        match &self.staging {
            Staging::Direct => &self.target,
            Staging::Sibling(path) => path,
            Staging::Elsewhere(path) => path,
        }
    }

    /// Whether the content goes straight to a pipe or device.
    pub fn is_direct(&self) -> bool {
        matches!(self.staging, Staging::Direct)
    }

    /// Whether [`Self::commit`] only has to rename.
    pub fn is_beside(&self) -> bool {
        matches!(self.staging, Staging::Sibling(_))
    }

    /// The chosen file, if it is so far only an empty one of ours.
    pub fn placeholder(&self) -> Option<&Path> {
        self.placeholder.then_some(&self.dest)
    }

    /// Opens [`Self::path`] for writing, empty.
    pub fn open(&self) -> io::Result<File> {
        if self.is_direct() {
            return File::create(self.path());
        }
        OpenOptions::new()
            .read(true)
            .write(true)
            .truncate(true)
            .open(self.path())
    }

    /// The content is complete: put it in the target's place. For content
    /// that somebody else wrote. Every handle to [`Self::path`] must be closed.
    pub fn commit(self) -> Result<PathBuf, CommitError> {
        if self.is_direct() {
            return Ok(self.target.clone());
        }
        self.put(None, |path| {
            let file = patiently(|| OpenOptions::new().write(true).open(path))?;
            sync(&file)
        })
    }

    /// [`Self::commit`] with the handle from [`Self::open`]. Only that is sure
    /// to hear of a write that failed late.
    pub fn commit_written(self, file: File) -> Result<PathBuf, CommitError> {
        if self.is_direct() {
            return Ok(self.target.clone());
        }
        self.put(None, move |_| sync(&file))
    }

    /// [`Self::commit`] for a caller who has a lock on the file, which would
    /// keep others from reading it on Windows: `file` comes from
    /// [`Self::open`], and `synced` from [`sync`].
    pub fn commit_locked(
        self,
        file: &mut File,
        synced: io::Result<()>,
    ) -> Result<PathBuf, CommitError> {
        if self.is_direct() {
            return Ok(self.target.clone());
        }
        self.put(Some(file), |_| synced)
    }

    /// `sync` gets the path of the staging file and closes what it opens.
    fn put(
        mut self,
        mut file: Option<&mut File>,
        sync: impl FnOnce(&Path) -> io::Result<()>,
    ) -> Result<PathBuf, CommitError> {
        let staging = self.path().to_path_buf();
        let untouched = |error| (false, error);
        let written = if self.is_beside() {
            sync(&staging)
                .and_then(|()| {
                    take_over_permissions(&staging, &self.dest);
                    replace(&staging, &self.dest)
                })
                .map_err(untouched)
        } else {
            // Before the sync, which can take long too: quitting waits for both.
            match COPIES.begin(&staging, &self.dest) {
                Ok(()) => {
                    let copied = sync(&staging)
                        .map_err(untouched)
                        .and_then(|()| copy_over(file.as_deref_mut(), &staging, &self.dest));
                    if let Some(place) = COPIES.end(&staging) {
                        self.staging = Staging::Elsewhere(place);
                        self.aside = true;
                    }
                    copied
                }
                Err(place) => {
                    let error = match sync(&place) {
                        Ok(()) => io::Error::new(io::ErrorKind::Interrupted, "SQLly is quitting"),
                        // It has its name already, and may not be whole.
                        Err(error) => {
                            tracing::warn!(kind = ?error.kind(), "an export kept while quitting may not have reached the disk");
                            error
                        }
                    };
                    self.staging = Staging::Elsewhere(place);
                    self.aside = true;
                    Err(untouched(error))
                }
            }
        };
        let Err((touched, error)) = written else {
            if let Staging::Elsewhere(path) = std::mem::replace(&mut self.staging, Staging::Direct)
            {
                let _ = std::fs::remove_file(path);
            }
            self.guard = None;
            self.placeholder = false;
            sync_folder(&self.dest);
            return Ok(self.target.clone());
        };
        // Hours of export are not thrown away because the old file is open in
        // another program.
        let damaged = touched && !self.placeholder;
        if touched && self.placeholder {
            let _ = std::fs::remove_file(&self.dest);
        }
        self.remove_placeholder();
        let (target, kept) = (self.target.clone(), self.keep("new", file));
        Err(if damaged {
            CommitError::Damaged {
                target,
                kept,
                error,
            }
        } else {
            CommitError::NotReplaced {
                target,
                kept,
                error,
            }
        })
    }

    /// Parts are missing: keep what there is, but never in the place of an
    /// earlier file or under a name that promises a whole one. Returns where.
    pub fn keep_incomplete(mut self) -> PathBuf {
        if let Staging::Sibling(path) = &self.staging {
            take_over_permissions(path, &self.dest);
        }
        // Opening a pipe again would wait for a reader.
        if !self.is_direct()
            && let Ok(file) = OpenOptions::new().write(true).open(self.path())
        {
            let _ = sync(&file);
        }
        self.remove_placeholder();
        self.keep("incomplete", None)
    }

    /// Gives the staging file a free name with `word` in it, beside the target
    /// or else in the temp folder. `file` is the handle that has it locked.
    fn keep(&mut self, word: &str, mut file: Option<&mut File>) -> PathBuf {
        let (path, beside) = match std::mem::replace(&mut self.staging, Staging::Direct) {
            Staging::Direct => return self.target.clone(),
            Staging::Sibling(path) => (path, Some(folder_of(&self.dest))),
            Staging::Elsewhere(path) => (path, None),
        };
        if self.aside {
            self.release_kept();
            return path;
        }
        let name = Path::new(self.dest.file_name().unwrap_or_default());
        let kept = beside
            .into_iter()
            .chain([std::env::temp_dir()])
            .find_map(|folder| {
                move_to_free_name(&path, &folder.join(name), word, file.as_deref_mut())
            })
            .unwrap_or_else(|| {
                keep_from_cleanup(&path);
                self.release_kept();
                path
            });
        self.guard = None;
        kept
    }

    fn release_kept(&mut self) {
        if let Some(guard) = &mut self.guard {
            guard.kept = true;
        }
        self.guard = None;
    }

    fn remove_placeholder(&mut self) {
        if std::mem::take(&mut self.placeholder)
            && std::fs::metadata(&self.dest).is_ok_and(|meta| meta.len() == 0)
        {
            let _ = std::fs::remove_file(&self.dest);
        }
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        if let Staging::Sibling(path) | Staging::Elsewhere(path) = &self.staging {
            let _ = std::fs::remove_file(path);
        }
        self.guard = None;
        self.remove_placeholder();
    }
}

/// Where a file for `target` really goes: behind any links. `None` for pipes,
/// devices and open streams, which are written as they are.
pub fn regular_target(target: &Path) -> io::Result<Option<PathBuf>> {
    if is_device_name(target) {
        return Ok(None);
    }
    let dest = follow_links(target)?;
    Ok(dest.filter(|dest| {
        !std::fs::metadata(dest).is_ok_and(|meta| !meta.is_file() && !meta.is_dir())
    }))
}

/// Makes what was written last through a power cut. Passes when the drive does
/// not know how, as many network drives. Any other error can mean that the
/// content did not get there.
pub fn sync(file: &File) -> io::Result<()> {
    settle(file.sync_all(), || plain_sync(file))
}

/// `full` is the system's strongest promise. macOS drives may not know it
/// while the plain one works. After another error `plain` is not asked: the
/// system reports a failed write once and then says that all is well.
fn settle(full: io::Result<()>, plain: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    let known = |result: io::Result<()>| match result {
        Err(error) if not_known(&error) => None,
        result => Some(result),
    };
    known(full).or_else(|| known(plain())).unwrap_or(Ok(()))
}

#[cfg(unix)]
fn plain_sync(file: &File) -> io::Result<()> {
    Ok(rustix::fs::fsync(file)?)
}

#[cfg(not(unix))]
fn plain_sync(_: &File) -> io::Result<()> {
    Ok(())
}

/// The drive or system has no such call for this file.
fn not_known(error: &io::Error) -> bool {
    // ERROR_INVALID_FUNCTION, ERROR_NOT_SUPPORTED, ERROR_INVALID_PARAMETER,
    // ERROR_CALL_NOT_IMPLEMENTED
    #[cfg(windows)]
    let codes = [1, 50, 87, 120];
    #[cfg(unix)]
    let codes = {
        use rustix::io::Errno;
        [
            Errno::INVAL,
            Errno::NOTSUP,
            Errno::OPNOTSUPP,
            Errno::NOTTY,
            Errno::NOSYS,
        ]
        .map(Errno::raw_os_error)
    };
    #[cfg(not(any(unix, windows)))]
    let codes: [i32; 0] = [];
    match error.raw_os_error() {
        Some(code) => codes.contains(&code),
        None => error.kind() == io::ErrorKind::Unsupported,
    }
}

/// Writes one file with `write`, all of it or none.
pub fn write_file<E: From<CommitError> + From<io::Error>>(
    target: &Path,
    write: impl FnOnce(&mut io::BufWriter<File>) -> Result<(), E>,
) -> Result<(), E> {
    let staged = StagedFile::create(target)?;
    let mut writer = io::BufWriter::with_capacity(256 * 1024, staged.open()?);
    write(&mut writer)?;
    let file = writer
        .into_inner()
        .map_err(io::IntoInnerError::into_error)?;
    staged.commit_written(file)?;
    Ok(())
}

/// A folder of output files on its way to `target`. The files are staged
/// inside the target folder, so only that has to be writable. They replace
/// those of the same name one after the other; other files stay.
#[derive(Debug)]
pub struct StagedFolder {
    target: PathBuf,
    staging: PathBuf,
    created: bool,
    guard: Option<Guard>,
    interrupted: Vec<PathBuf>,
}

impl StagedFolder {
    pub fn create(target: &Path) -> io::Result<Self> {
        let created = !target.exists();
        std::fs::create_dir_all(target)?;
        let interrupted = remove_leftovers(target, str::is_empty);
        let staging = target.join(format!("{MARK}{}{ENDING}", uuid::Uuid::new_v4().simple()));
        let mut staged = Self {
            target: target.to_path_buf(),
            staging,
            created,
            guard: None,
            interrupted,
        };
        staged.guard = Some(Guard::hold(&staged.staging));
        std::fs::create_dir(&staged.staging)?;
        std::fs::create_dir(staged.path())?;
        Ok(staged)
    }

    /// Where the files go for now.
    pub fn path(&self) -> PathBuf {
        self.staging.join("new")
    }

    pub fn target(&self) -> &Path {
        &self.target
    }

    /// Folders with earlier files that a crashed run had taken out of the
    /// target and nobody has put back. They are left alone.
    pub fn interrupted(&self) -> &[PathBuf] {
        &self.interrupted
    }

    /// Moves the files into the target. If one cannot be moved, the earlier
    /// files are put back and the new ones kept elsewhere.
    pub fn install(mut self) -> Result<(), CommitError> {
        let (new, old) = (self.path(), self.staging.join(OLD));
        let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
        let mut install = || -> io::Result<()> {
            let mut files = Vec::new();
            list_files(&new, Path::new(""), &mut files)?;
            files.iter().try_for_each(|file| -> io::Result<()> {
                let (from, to) = (new.join(file), self.target.join(file));
                std::fs::create_dir_all(folder_of(&to))?;
                if std::fs::symlink_metadata(&to).is_ok() {
                    let aside = old.join(file);
                    std::fs::create_dir_all(folder_of(&aside))?;
                    replace(&to, &aside)?;
                    moved.push((to.clone(), aside));
                }
                replace(&from, &to)?;
                moved.push((from, to));
                Ok(())
            })
        };
        let Err(error) = install() else {
            // Every earlier file has its successor.
            let _ = std::fs::rename(old, self.staging.join("replaced"));
            return Ok(());
        };
        let target = self.target.clone();
        Err(if undo(&moved) {
            CommitError::NotReplaced {
                target,
                kept: self.keep(&new, "new"),
                error,
            }
        } else {
            CommitError::Mixed {
                target,
                kept: self.keep(&self.staging.clone(), "unfinished"),
                error,
            }
        })
    }

    /// Parts are missing: keep what there is beside the target, which stays as
    /// it was. Returns where.
    pub fn keep_incomplete(mut self) -> PathBuf {
        self.keep(&self.path(), "incomplete")
    }

    /// Gives a folder a free name beside the target, or else inside it.
    fn keep(&mut self, folder: &Path, word: &str) -> PathBuf {
        let name = self.target.file_name().unwrap_or_default();
        let mut beside = name.to_os_string();
        beside.push(format!(".{word}"));
        let places = [self.target.with_file_name(beside), self.target.join(word)];
        let skip = usize::from(name.is_empty());
        places[skip..]
            .iter()
            .find_map(|place| {
                let free = (1..1000)
                    .map(|number| match number {
                        1 => place.clone(),
                        _ => {
                            let mut name = place.file_name().unwrap_or_default().to_os_string();
                            name.push(format!("-{number}"));
                            place.with_file_name(name)
                        }
                    })
                    .find(|free| std::fs::symlink_metadata(free).is_err())?;
                replace(folder, &free).ok().map(|()| free)
            })
            .unwrap_or_else(|| {
                self.keep_staging();
                folder.to_path_buf()
            })
    }
}

impl StagedFolder {
    /// Something in it is all there is, and somebody is told. Without its lock
    /// file, no cleanup takes it either.
    fn keep_staging(&mut self) {
        if let Some(guard) = &mut self.guard {
            guard.kept = true;
        }
    }
}

impl Drop for StagedFolder {
    fn drop(&mut self) {
        // Earlier files that are not back in place are never deleted.
        let kept = self.guard.as_ref().is_some_and(|guard| guard.kept);
        if !kept && !has_files(&self.staging.join(OLD)) {
            let _ = std::fs::remove_dir_all(&self.staging);
        }
        self.guard = None;
        if self.created {
            // Only succeeds while it is empty.
            let _ = std::fs::remove_dir(&self.target);
        }
    }
}

/// Takes back the moves, the last one first. False if one could not be.
fn undo(moved: &[(PathBuf, PathBuf)]) -> bool {
    moved.iter().rev().fold(true, |all, (from, to)| {
        // Nothing is put over a file that could not be moved out.
        let back = std::fs::symlink_metadata(from).is_err() && replace(to, from).is_ok();
        all && back
    })
}

/// What a staging folder has besides the new files.
const OLD: &str = "old";

/// Also when that cannot be found out.
fn has_files(folder: &Path) -> bool {
    let mut files = Vec::new();
    match list_files(folder, Path::new(""), &mut files) {
        Ok(()) => !files.is_empty(),
        Err(error) => error.kind() != io::ErrorKind::NotFound,
    }
}

fn list_files(root: &Path, below: &Path, files: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in std::fs::read_dir(root.join(below))? {
        let entry = entry?;
        let path = below.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            list_files(root, &path, files)?;
        } else {
            files.push(path);
        }
    }
    Ok(())
}

/// Moves `from` to a name nothing uses yet, never over another file:
/// `sales.new.sql`, `sales.new-2.sql`.
///
/// `file` is a handle on `from` that has it locked, so that others can't read.
fn move_to_free_name(
    from: &Path,
    path: &Path,
    word: &str,
    file: Option<&mut File>,
) -> Option<PathBuf> {
    fn name(part: Option<&std::ffi::OsStr>) -> std::borrow::Cow<'_, str> {
        part.unwrap_or_default().to_string_lossy()
    }
    let (stem, extension) = (name(path.file_stem()), name(path.extension()));
    let stem = shortened(&stem);
    let extension = match &*extension {
        "" => String::new(),
        extension => format!(".{extension}"),
    };
    for number in 1..1000 {
        let free = path.with_file_name(match number {
            1 => format!("{stem}.{word}{extension}"),
            _ => format!("{stem}.{word}-{number}{extension}"),
        });
        match create_new(&free, Mode::OwnerOnly) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
        if replace(from, &free).is_ok() {
            return Some(free);
        }
        // Another drive, for example.
        let copied = match file {
            Some(file) => copy_over(Some(file), from, &free).is_ok(),
            None => std::fs::copy(from, &free).is_ok(),
        };
        if copied {
            let _ = std::fs::remove_file(from);
            return Some(free);
        }
        let _ = std::fs::remove_file(&free);
        return None;
    }
    None
}

fn folder_of(path: &Path) -> PathBuf {
    match path.parent() {
        Some(folder) if !folder.as_os_str().is_empty() => folder.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// What the staging files of `dest` start with: hidden, and its name.
fn staging_stem(dest: &Path) -> String {
    let name = dest.file_name().unwrap_or_default().to_string_lossy();
    format!(".{}", shortened(&name))
}

fn shortened(name: &str) -> &str {
    let mut end = name.len().min(MAX_NAME_BYTES);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    &name[..end]
}

/// The part of a staging name before the mark, if it is one of ours. `ending`
/// is that of the staging or of its lock file.
fn staged_for<'a>(name: &'a str, ending: &str) -> Option<&'a str> {
    let (stem, id) = name.strip_suffix(ending)?.rsplit_once(MARK)?;
    (id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))).then_some(stem)
}

/// Removes what runs that crashed left in `folder`: staging names whose first
/// part `belongs`, with nothing in them touched for a day and a lock file that
/// no run holds. Returns the folders with earlier files that are only in there.
fn remove_leftovers(folder: &Path, belongs: impl Fn(&str) -> bool) -> Vec<PathBuf> {
    let mut interrupted = Vec::new();
    let Ok(entries) = std::fs::read_dir(folder) else {
        return interrupted;
    };
    let old = |path: &Path| {
        newest_change(path)
            .and_then(|at| SystemTime::now().duration_since(at).ok())
            .is_some_and(|age| age > LEFTOVER_AGE)
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_file()
            && let Some(id) = name.strip_suffix(LOCK_ENDING)
            && staged_for(name, LOCK_ENDING).is_some_and(&belongs)
        {
            // The crash came before the staging file, or after it was moved.
            let staging = path.with_file_name(format!("{id}{ENDING}"));
            if std::fs::symlink_metadata(staging).is_err() && old(&path) && !in_use(&path) {
                let _ = std::fs::remove_file(&path);
            }
            continue;
        }
        if !staged_for(name, ENDING).is_some_and(&belongs) {
            continue;
        }
        let lock = lock_of(&path);
        // Without one it was kept, or the drive allowed none. See also
        // [`keep_from_cleanup`].
        let left = lock.exists() && !(kind.is_file() && is_read_only(&path));
        if left && in_use(&lock) {
            continue;
        }
        if kind.is_dir() && has_files(&path.join(OLD)) {
            interrupted.push(path.join(OLD));
        } else if left && old(&path) {
            let gone = match kind {
                kind if kind.is_file() => std::fs::remove_file(&path),
                kind if kind.is_dir() => std::fs::remove_dir_all(&path),
                _ => continue,
            };
            if gone.is_ok() {
                let _ = std::fs::remove_file(&lock);
            }
        }
    }
    interrupted
}

/// [`remove_leftovers`] for a folder of generated names, whose targets never
/// come up again: `belongs` gets the name the crashed run was writing.
pub fn remove_leftovers_of(folder: &Path, belongs: impl Fn(&str) -> bool) {
    remove_leftovers(folder, |stem| stem.strip_prefix('.').is_some_and(&belongs));
}

fn newest_change(path: &Path) -> Option<SystemTime> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    let mut newest = meta.modified().ok()?;
    if meta.is_dir() {
        for entry in std::fs::read_dir(path).ok()?.flatten() {
            newest = newest.max(newest_change(&entry.path())?);
        }
    }
    Some(newest)
}

/// The file behind `path`, also when a link points to nothing yet. `None`
/// for the names a system gives open streams, which must not be replaced
/// even where they lead to a regular file.
fn follow_links(path: &Path) -> io::Result<Option<PathBuf>> {
    let mut path = path.to_path_buf();
    for _ in 0..40 {
        if is_stream_path(&path) {
            return Ok(None);
        }
        match std::fs::read_link(&path) {
            Ok(next) => path = folder_of(&path).join(next),
            Err(_) => return Ok(Some(path)),
        }
    }
    Err(io::Error::other("too many levels of symbolic links"))
}

fn is_stream_path(path: &Path) -> bool {
    if !cfg!(unix) {
        return false;
    }
    let mut parts = path.components();
    parts.next() == Some(Component::RootDir)
        && matches!(parts.next(), Some(Component::Normal(top)) if top == "dev" || top == "proc")
        // Ordinary files in shared memory.
        && !path.starts_with("/dev/shm")
}

/// `NUL`, `CON` and `\\.\pipe\…` on Windows.
fn is_device_name(path: &Path) -> bool {
    if !cfg!(windows) {
        return false;
    }
    let text = path.to_string_lossy();
    text.starts_with(r"\\.\")
        || ["NUL", "CON", "CONOUT$", "PRN", "AUX"]
            .iter()
            .any(|name| text.eq_ignore_ascii_case(name))
}

#[derive(Clone, Copy)]
enum Mode<'a> {
    Usual,
    OwnerOnly,
    /// Nobody can read it who could not read this file.
    Like(&'a std::fs::Metadata),
}

fn create_new(path: &Path, mode: Mode<'_>) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        match mode {
            Mode::Usual => {}
            Mode::OwnerOnly => {
                options.mode(0o600);
            }
            Mode::Like(existing) => {
                options.mode((existing.mode() & 0o777) | 0o600);
            }
        }
    }
    #[cfg(not(unix))]
    let _ = mode;
    options.open(path)
}

/// Gives `path` the owner and permissions of `dest`, if that exists and the
/// drive knows them. Until then only its owner has more rights to it.
fn take_over_permissions(path: &Path, dest: &Path) {
    let Ok(existing) = std::fs::metadata(dest) else {
        return;
    };
    #[cfg(unix)]
    if let Ok(new) = std::fs::metadata(path) {
        use std::os::unix::fs::{MetadataExt, chown};
        if new.gid() != existing.gid() {
            let _ = chown(path, None, Some(existing.gid()));
        }
        if new.uid() != existing.uid() {
            // Only root may.
            let _ = chown(path, Some(existing.uid()), None);
        }
    }
    let _ = std::fs::set_permissions(path, existing.permissions());
}

/// Renames over an existing file.
fn replace(from: &Path, to: &Path) -> io::Result<()> {
    patiently(|| std::fs::rename(from, to))
}

/// On Windows a virus scanner or indexer can hold a file for a moment.
fn patiently<T>(mut attempt: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let mut tries = if cfg!(windows) { 10 } else { 1 };
    loop {
        tries -= 1;
        match attempt() {
            Err(error)
                if tries > 0
                    && (error.kind() == io::ErrorKind::PermissionDenied
                        // ERROR_SHARING_VIOLATION
                        || error.raw_os_error() == Some(32)) =>
            {
                std::thread::sleep(Duration::from_millis(200));
            }
            result => return result,
        }
    }
}

/// Says with an error whether `to` was touched before it.
fn copy_over(file: Option<&mut File>, from: &Path, to: &Path) -> Result<(), (bool, io::Error)> {
    let untouched = |error| (false, error);
    let mut opened;
    let source = match file {
        Some(file) => file,
        None => {
            opened = File::open(from).map_err(untouched)?;
            &mut opened
        }
    };
    io::Seek::rewind(source).map_err(untouched)?;
    let mut target = OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(to)
        .map_err(untouched)?;
    io::copy(source, &mut target)
        .and_then(|_| sync(&target))
        .map_err(|error| (true, error))
}

/// Makes a rename last through a power cut. Best effort.
fn sync_folder(path: &Path) {
    if cfg!(unix)
        && let Ok(folder) = File::open(folder_of(path))
    {
        let _ = folder.sync_all();
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    fn put(path: &Path, text: &str) {
        write_file::<StudioError>(path, |out| Ok(out.write_all(text.as_bytes())?)).expect("write");
    }

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).expect("read")
    }

    fn names(folder: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(folder)
            .expect("folder")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .into_string()
                    .expect("name")
            })
            .collect();
        names.sort();
        names
    }

    fn age(path: &Path, hours: u64) {
        let at = SystemTime::now() - Duration::from_secs(hours * 3600);
        filetime::set_file_mtime(path, filetime::FileTime::from_system_time(at)).expect("mtime");
    }

    #[test]
    fn an_earlier_file_stays_until_the_new_one_is_complete() {
        let folder = tempfile::tempdir().expect("folder");
        let path = folder.path().join("a.sql");
        put(&path, "good");
        let staged = StagedFile::create(&path).expect("create");
        std::fs::write(staged.path(), "half").expect("write");
        assert_eq!(read(&path), "good");
        drop(staged);
        assert_eq!(
            (read(&path).as_str(), names(folder.path())),
            ("good", vec!["a.sql".into()])
        );
        let failed = write_file::<StudioError>(&path, |out| {
            out.write_all(b"half")?;
            Err(StudioError::Other("no".into()))
        });
        assert!(failed.is_err());
        assert_eq!(
            (read(&path).as_str(), names(folder.path())),
            ("good", vec!["a.sql".into()])
        );
        put(&path, "new");
        assert_eq!(
            (read(&path).as_str(), names(folder.path())),
            ("new", vec!["a.sql".into()])
        );
    }

    #[test]
    fn incomplete_output_gets_a_name_of_its_own() {
        let folder = tempfile::tempdir().expect("folder");
        let path = folder.path().join("a.sql");
        put(&path, "good");
        // One with that name can be the person's own.
        let own = folder.path().join("a.incomplete.sql");
        std::fs::write(&own, "mine").expect("write");
        for name in ["a.incomplete-2.sql", "a.incomplete-3.sql"] {
            let staged = StagedFile::create(&path).expect("create");
            std::fs::write(staged.path(), name).expect("write");
            let kept = staged.keep_incomplete();
            assert_eq!(kept, folder.path().join(name));
            assert_eq!((read(&kept).as_str(), read(&path).as_str()), (name, "good"));
        }
        assert_eq!(
            (read(&own).as_str(), names(folder.path()).len()),
            ("mine", 4)
        );
    }

    #[test]
    fn two_exports_to_one_file_do_not_mix() {
        let folder = tempfile::tempdir().expect("folder");
        let path = folder.path().join("a.sql");
        let first = StagedFile::create(&path).expect("create");
        let second = StagedFile::create(&path).expect("create");
        std::fs::write(first.path(), "first").expect("write");
        std::fs::write(second.path(), "second").expect("write");
        first.commit().expect("commit");
        assert_eq!(read(&path), "first");
        second.commit().expect("commit");
        assert_eq!(
            (read(&path).as_str(), names(folder.path())),
            ("second", vec!["a.sql".into()])
        );
    }

    #[test]
    fn only_old_leftovers_of_the_same_file_are_removed() {
        let folder = tempfile::tempdir().expect("folder");
        let at = |name: &str| folder.path().join(name);
        let id = |digit: &str| digit.repeat(32);
        // Name, age, whether it has a lock file, whether it stays.
        let left = [
            (format!(".a.sql.sqlly-{}.part", id("0")), 25, true, false),
            (format!(".a.sql.sqlly-{}.part", id("1")), 1, true, true),
            // Kept because it could not be renamed: complete.
            (format!(".a.sql.sqlly-{}.part", id("2")), 25, false, true),
            (format!(".b.sql.sqlly-{}.part", id("3")), 25, true, true),
            (".a.sql.sqlly-mine.part".to_string(), 25, true, true),
            (format!("a.sql.sqlly-{}.part", id("4")), 25, true, true),
        ];
        for (name, hours, locked, _) in &left {
            std::fs::write(at(name), "x").expect("write");
            age(&at(name), *hours);
            if *locked {
                std::fs::write(lock_of(&at(name)), "").expect("write");
            }
        }
        let orphan = at(&format!(".a.sql.sqlly-{}.lock", id("5")));
        std::fs::write(&orphan, "").expect("write");
        age(&orphan, 25);
        put(&at("a.sql"), "new");
        for (name, _, locked, stays) in &left {
            assert_eq!(at(name).exists(), *stays, "{name}");
            assert_eq!(lock_of(&at(name)).exists(), *stays && *locked, "{name}");
        }
        assert!(!orphan.exists());
    }

    /// Unmasked rows must not lie in the temp folder for good.
    #[test]
    fn leftovers_in_the_temp_folder_go_whatever_file_comes_next() {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let left = std::env::temp_dir().join(format!(".gone.sql.sqlly-{id}.part"));
        std::fs::write(&left, "rows").expect("write");
        std::fs::write(lock_of(&left), "").expect("write");
        age(&left, 25);
        let folder = tempfile::tempdir().expect("folder");
        put(&folder.path().join("other.sql"), "new");
        assert!(!left.exists() && !lock_of(&left).exists());
    }

    /// Others write to the staging file through handles of their own, and SMB
    /// drives on Linux refuse that while it is locked.
    #[test]
    fn the_staging_file_itself_is_never_locked() {
        let folder = tempfile::tempdir().expect("folder");
        let path = folder.path().join("a.sql");
        let staged = StagedFile::create(&path).expect("create");
        let mut file = staged.open().expect("open");
        assert!(file.try_lock().is_ok());
        file.unlock().expect("unlock");
        assert!(in_use(&lock_of(staged.path())));
        file.write_all(b"rows").expect("write");
        assert_eq!(names(folder.path()).len(), 2, "with its lock file");
        staged.commit_written(file).expect("commit");
        assert_eq!(names(folder.path()), ["a.sql"]);
        drop(StagedFile::create(&path).expect("create"));
        assert_eq!(names(folder.path()), ["a.sql"]);
        let kept = StagedFile::create(&path).expect("create").keep_incomplete();
        assert!(kept.exists());
        assert_eq!(names(folder.path()).len(), 2);
    }

    /// As on Windows while a stopped pg_dump still has it open.
    #[test]
    fn what_could_not_be_deleted_is_left_to_the_next_cleanup() {
        let folder = tempfile::tempdir().expect("folder");
        let left = folder
            .path()
            .join(format!(".a.sql.sqlly-{}.part", "0".repeat(32)));
        std::fs::write(&left, "rows").expect("write");
        drop(Guard::hold(&left));
        assert!(lock_of(&left).exists());
        assert!(!in_use(&lock_of(&left)));
        age(&left, 25);
        put(&folder.path().join("a.sql"), "new");
        assert_eq!(names(folder.path()), ["a.sql"]);

        std::fs::write(&left, "whole").expect("write");
        let mut guard = Guard::hold(&left);
        guard.kept = true;
        drop(guard);
        assert!(left.exists() && !lock_of(&left).exists());
    }

    #[test]
    fn a_pipe_is_never_copied_over_itself() {
        let folder = tempfile::tempdir().expect("folder");
        let path = folder.path().join("pipe");
        std::fs::write(&path, "sent").expect("write");
        let staged = StagedFile {
            target: path.clone(),
            dest: path.clone(),
            staging: Staging::Direct,
            placeholder: false,
            aside: false,
            guard: None,
        };
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .expect("open");
        staged.commit_locked(&mut file, Ok(())).expect("commit");
        assert_eq!(read(&path), "sent");
    }

    /// Quitting waits for a copy over the target, but not for ever.
    #[test]
    fn quitting_during_a_copy_leaves_the_whole_export_somewhere() {
        let folder = tempfile::tempdir().expect("folder");
        let (staging, dest) = (folder.path().join(".secret-1"), Path::new("/x/a.sql"));
        let copies = Copies::new();
        copies.begin(&staging, dest).expect("begin");
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(50));
                assert_eq!(copies.end(&staging), None);
            });
            let start = std::time::Instant::now();
            copies.finish(Duration::from_secs(60));
            assert!(start.elapsed() < Duration::from_secs(50));
        });
        // One that gets there too late is not left under its hidden name.
        std::fs::write(&staging, "late").expect("write");
        let late = folder.path().join("a.new.sql");
        assert_eq!(copies.begin(&staging, dest), Err(late.clone()));
        assert_eq!(names(folder.path()), ["a.new.sql"]);
        assert_eq!(read(&late), "late");
        std::fs::remove_file(late).expect("remove");

        let copies = Copies::new();
        std::fs::write(&staging, "whole").expect("write");
        copies.begin(&staging, dest).expect("begin");
        copies.finish(Duration::from_millis(10));
        assert_eq!(names(folder.path()), ["a.new.sql"]);
        let kept = folder.path().join("a.new.sql");
        assert_eq!(read(&kept), "whole");
        // The app did not end after all: the copy knows where it is.
        assert_eq!(copies.end(&staging), Some(kept));
    }

    #[test]
    fn what_has_to_keep_its_hidden_name_is_not_taken_for_a_leftover() {
        let folder = tempfile::tempdir().expect("folder");
        let left = folder
            .path()
            .join(format!(".a.sql.sqlly-{}.part", "0".repeat(32)));
        std::fs::write(&left, "whole").expect("write");
        std::fs::write(lock_of(&left), "").expect("write");
        age(&left, 25);
        keep_from_cleanup(&left);
        put(&folder.path().join("a.sql"), "new");
        assert_eq!(read(&left), "whole");
        let mut permissions = std::fs::metadata(&left).expect("meta").permissions();
        // The masked copy's cleanup leaves such a file alone.
        assert!(permissions.readonly());
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        std::fs::set_permissions(&left, permissions).expect("unprotect");

        let target = folder.path().join("dump");
        let mut staged = StagedFolder::create(&target).expect("create");
        std::fs::write(staged.path().join("1.sql"), "whole").expect("write");
        let (staging, inside) = (staged.staging.clone(), staged.path());
        staged.keep_staging();
        drop(staged);
        age(&inside.join("1.sql"), 50);
        for part in [&inside, &staging] {
            age(part, 50);
        }
        drop(StagedFolder::create(&target).expect("create"));
        assert_eq!(read(&inside.join("1.sql")), "whole");
    }

    /// However long a run writes nothing, a second one leaves its file alone.
    #[test]
    fn a_quiet_run_keeps_its_staging_file() {
        let folder = tempfile::tempdir().expect("folder");
        let path = folder.path().join("a.sql");
        let quiet = StagedFile::create(&path).expect("create");
        std::fs::write(quiet.path(), "slow").expect("write");
        age(quiet.path(), 50);
        // As another process sees it, without our list.
        assert!(active().remove(&lock_of(quiet.path())));
        if cfg!(any(windows, target_os = "macos", target_os = "linux")) {
            assert!(in_use(&lock_of(quiet.path())));
        }
        put(&path, "fast");
        assert!(quiet.path().exists());
        quiet.commit().expect("commit");
        assert_eq!(
            (read(&path).as_str(), names(folder.path()).len()),
            ("slow", 1)
        );

        let target = folder.path().join("dump");
        let quiet = StagedFolder::create(&target).expect("create");
        std::fs::write(quiet.path().join("1.sql"), "slow").expect("write");
        for part in ["new/1.sql", "new", ""] {
            age(&quiet.staging.join(part), 50);
        }
        drop(StagedFolder::create(&target).expect("create"));
        assert!(quiet.path().join("1.sql").exists());
        quiet.install().expect("install");
        assert_eq!(names(&target), ["1.sql"]);
    }

    /// SMB shares answer macOS's full sync with "not supported".
    #[test]
    fn a_drive_that_cannot_sync_is_no_failure() {
        let raw = io::Error::from_raw_os_error;
        let (cannot, lost) = match () {
            () if cfg!(windows) => (vec![1, 50, 87], vec![5, 21, 29, 59, 64, 112, 1117, 1167]),
            // ENOTSUP, ENOTTY, EINVAL and EIO, ENXIO, ENODEV, ESTALE, ETIMEDOUT
            () if cfg!(target_os = "macos") => (vec![45, 25, 22], vec![5, 6, 19, 70, 60]),
            () => (vec![95, 25, 22], vec![5, 6, 19, 116, 110]),
        };
        assert!(settle(Ok(()), || panic!("not needed")).is_ok());
        for code in cannot {
            assert!(settle(Err(raw(code)), || Ok(())).is_ok(), "{code}");
            assert!(settle(Err(raw(code)), || Err(raw(code))).is_ok(), "{code}");
            assert!(settle(Err(raw(code)), || Err(raw(lost[0]))).is_err());
        }
        // The system forgets a failed write after it has told once.
        for code in lost {
            assert!(settle(Err(raw(code)), || Ok(())).is_err(), "{code}");
        }
        assert!(settle(Err(io::ErrorKind::TimedOut.into()), || Ok(())).is_err());
    }

    /// The earlier file stays, and what was written can still be looked at.
    #[test]
    fn output_that_did_not_reach_the_disk_replaces_nothing_and_is_kept() {
        let folder = tempfile::tempdir().expect("folder");
        let path = folder.path().join("a.sql");
        put(&path, "good");
        let staged = StagedFile::create(&path).expect("create");
        std::fs::write(staged.path(), "new").expect("write");
        let error = staged
            .put(None, |_| Err(io::ErrorKind::StorageFull.into()))
            .expect_err("disk full");
        assert!(
            matches!(error, CommitError::NotReplaced { .. }),
            "{error:?}"
        );
        assert_eq!(read(&path), "good");
        assert_eq!(read(&folder.path().join("a.new.sql")), "new");
        assert_eq!(names(folder.path()).len(), 2);

        // It cannot be opened for the sync, so nobody knows.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let staged = StagedFile::create(&path).expect("create");
            std::fs::write(staged.path(), "newer").expect("write");
            let shut = std::fs::Permissions::from_mode(0o400);
            std::fs::set_permissions(staged.path(), shut).expect("mode");
            // Root may.
            if OpenOptions::new().write(true).open(staged.path()).is_err() {
                assert!(staged.commit().is_err());
                assert_eq!(read(&path), "good");
                assert_eq!(read(&folder.path().join("a.new-2.sql")), "newer");
            }
        }
    }

    #[test]
    fn a_copy_that_stops_halfway_says_what_is_lost() {
        let folder = tempfile::tempdir().expect("folder");
        let to = folder.path().join("a.sql");
        std::fs::write(&to, "good").expect("write");
        // Not there: the target is not touched. A folder cannot be read.
        let missing = folder.path().join("missing");
        assert!(!copy_over(None, &missing, &to).expect_err("missing").0);
        assert_eq!(read(&to), "good");
        #[cfg(unix)]
        {
            assert!(copy_over(None, folder.path(), &to).expect_err("folder").0);
            let mut staged = StagedFile::create(&to).expect("create");
            let sibling = staged.path().to_path_buf();
            std::fs::remove_file(&sibling).expect("remove");
            std::fs::create_dir(&sibling).expect("folder");
            staged.staging = Staging::Elsewhere(sibling);
            let error = staged.put(None, |_| Ok(())).expect_err("stops");
            assert!(matches!(error, CommitError::Damaged { .. }), "{error:?}");
            let text = error.message().fallback().to_string();
            assert!(text.contains("What was in it before is lost"), "{text}");
        }
    }

    #[test]
    fn very_long_names_still_have_room() {
        let folder = tempfile::tempdir().expect("folder");
        let path = folder.path().join(format!("{}.sql", "é".repeat(120)));
        put(&path, "x");
        assert_eq!(read(&path), "x");
    }

    #[test]
    fn a_folder_or_a_read_only_file_is_refused_first() {
        let folder = tempfile::tempdir().expect("folder");
        assert!(StagedFile::create(folder.path()).is_err());
        let path = folder.path().join("a.sql");
        put(&path, "good");
        let mut permissions = std::fs::metadata(&path).expect("meta").permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&path, permissions.clone()).expect("protect");
        assert!(StagedFile::create(&path).is_err());
        assert_eq!(names(folder.path()), ["a.sql"]);
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        std::fs::set_permissions(&path, permissions).expect("unprotect");
    }

    /// The target turns into a folder with something in it, which no system
    /// renames a file over, as a file that is open elsewhere on Windows.
    #[test]
    fn finished_output_survives_a_target_that_cannot_be_replaced() {
        let folder = tempfile::tempdir().expect("folder");
        let path = folder.path().join("a.sql");
        for expected in ["a.new.sql", "a.new-2.sql"] {
            let _ = std::fs::remove_dir_all(&path);
            let staged = StagedFile::create(&path).expect("create");
            std::fs::write(staged.path(), "whole").expect("write");
            std::fs::create_dir_all(path.join("in the way")).expect("folder");
            let error = staged.commit().expect_err("blocked");
            let CommitError::NotReplaced { kept, .. } = &error else {
                panic!("{error:?}");
            };
            assert_eq!(kept, &folder.path().join(expected));
            assert_eq!(read(kept), "whole");
            assert!(error.message().fallback().contains(expected));
        }
    }

    #[test]
    fn a_folder_changes_only_when_everything_is_there() {
        let base = tempfile::tempdir().expect("folder");
        let target = base.path().join("dump");
        let write = |staged: &StagedFolder, text: &str| {
            std::fs::create_dir_all(staged.path().join("data")).expect("folder");
            std::fs::write(staged.path().join("data/1.sql"), text).expect("write");
            std::fs::write(staged.path().join("manifest.sql"), text).expect("write");
        };
        // Cancelled, and nothing was there.
        let staged = StagedFolder::create(&target).expect("create");
        write(&staged, "half");
        drop(staged);
        assert!(!target.exists());

        let staged = StagedFolder::create(&target).expect("create");
        write(&staged, "good");
        staged.install().expect("install");
        std::fs::write(target.join("notes.txt"), "mine").expect("write");
        assert_eq!(names(&target), ["data", "manifest.sql", "notes.txt"]);

        let staged = StagedFolder::create(&target).expect("create");
        write(&staged, "half");
        drop(staged);
        assert_eq!(read(&target.join("data/1.sql")), "good");

        let staged = StagedFolder::create(&target).expect("create");
        write(&staged, "part");
        let own = base.path().join("dump.incomplete");
        std::fs::create_dir(&own).expect("folder");
        let kept = staged.keep_incomplete();
        assert_eq!(kept, base.path().join("dump.incomplete-2"));
        assert_eq!(read(&kept.join("data/1.sql")), "part");
        assert_eq!(names(&own), [""; 0]);
        assert_eq!(read(&target.join("data/1.sql")), "good");

        // One file cannot be moved in: all the earlier ones come back.
        let staged = StagedFolder::create(&target).expect("create");
        write(&staged, "new");
        std::fs::create_dir(staged.path().join("blocked")).expect("folder");
        std::fs::write(staged.path().join("blocked/x.sql"), "new").expect("write");
        std::fs::write(target.join("blocked"), "mine").expect("write");
        let error = staged.install().expect_err("blocked");
        let CommitError::NotReplaced { kept, .. } = &error else {
            panic!("{error:?}");
        };
        assert_eq!(kept, &base.path().join("dump.new"));
        for file in ["data/1.sql", "manifest.sql", "blocked/x.sql"] {
            assert_eq!(read(&kept.join(file)), "new");
        }
        assert_eq!(read(&target.join("data/1.sql")), "good");
        assert_eq!(read(&target.join("manifest.sql")), "good");
        assert_eq!(
            names(&target),
            ["blocked", "data", "manifest.sql", "notes.txt"]
        );
        std::fs::remove_file(target.join("blocked")).expect("remove");

        let staged = StagedFolder::create(&target).expect("create");
        write(&staged, "new");
        staged.install().expect("install");
        assert_eq!(read(&target.join("data/1.sql")), "new");
        assert_eq!(names(&target), ["data", "manifest.sql", "notes.txt"]);
    }

    #[test]
    fn undoing_never_overwrites_and_says_if_something_is_left() {
        let folder = tempfile::tempdir().expect("folder");
        let at = |name: &str| folder.path().join(name);
        for name in ["old-1", "in", "stuck", "old-2"] {
            std::fs::write(at(name), name).expect("write");
        }
        // The second new file cannot leave, so the earlier one cannot return.
        let moved = [
            (at("1"), at("old-1")),
            (at("stuck"), at("old-2")),
            (at("nowhere/new"), at("in")),
        ];
        assert!(!undo(&moved));
        assert_eq!(names(folder.path()), ["1", "in", "old-2", "stuck"]);
        assert_eq!(read(&at("stuck")), "stuck");
        assert!(undo(&[(at("2"), at("old-2"))]));
    }

    /// A crash in the middle of replacing files: they are only in there.
    #[test]
    fn earlier_files_a_crash_left_aside_are_kept_and_named() {
        let folder = tempfile::tempdir().expect("folder");
        let left = folder
            .path()
            .join(format!("{MARK}{}{ENDING}", "0".repeat(32)));
        std::fs::create_dir_all(left.join("old/data")).expect("folder");
        std::fs::write(left.join("old/data/1.sql"), "earlier").expect("write");
        std::fs::write(lock_of(&left), "").expect("write");
        for part in ["old/data/1.sql", "old/data", "old", ""] {
            age(&left.join(part), 50);
        }
        let staged = StagedFolder::create(folder.path()).expect("create");
        assert_eq!(staged.interrupted(), [left.join("old")]);
        staged.install().expect("install");
        assert_eq!(read(&left.join("old/data/1.sql")), "earlier");
        // Without earlier files there is nothing to keep.
        std::fs::remove_dir_all(left.join("old")).expect("remove");
        age(&left, 50);
        let staged = StagedFolder::create(folder.path()).expect("create");
        assert!(staged.interrupted().is_empty());
        assert!(!left.exists() && !lock_of(&left).exists());
    }

    #[cfg(unix)]
    mod unix {
        use super::*;
        use std::os::unix::fs::{PermissionsExt, symlink};

        fn mode(path: &Path) -> u32 {
            std::fs::metadata(path).expect("meta").permissions().mode() & 0o777
        }

        fn set_mode(path: &Path, mode: u32) {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("mode");
        }

        #[test]
        fn permissions_are_kept_and_never_wider_in_between() {
            let folder = tempfile::tempdir().expect("folder");
            let path = folder.path().join("a.sql");
            for wanted in [0o600, 0o640, 0o666] {
                put(&path, "old");
                set_mode(&path, wanted);
                let staged = StagedFile::create(&path).expect("create");
                assert_eq!(mode(staged.path()) & !wanted, 0);
                staged.commit().expect("commit");
                assert_eq!(mode(&path), wanted);
            }
        }

        #[test]
        fn a_link_stays_and_its_file_is_replaced() {
            let folder = tempfile::tempdir().expect("folder");
            let real = folder.path().join("real");
            std::fs::create_dir(&real).expect("folder");
            let link = folder.path().join("latest.sql");
            symlink("real/a.sql", &link).expect("link");
            // First to a file that is not there yet.
            for text in ["one", "two"] {
                put(&link, text);
                assert_eq!(
                    std::fs::read_link(&link).expect("link"),
                    Path::new("real/a.sql")
                );
                assert_eq!(read(&real.join("a.sql")), text);
            }
            assert_eq!(names(&real), ["a.sql"]);
        }

        #[test]
        fn a_folder_that_takes_no_new_file_still_allows_the_target() {
            let folder = tempfile::tempdir().expect("folder");
            let path = folder.path().join("a.sql");
            put(&path, "good");
            set_mode(folder.path(), 0o555);
            // Root may write anywhere.
            if File::create(folder.path().join("probe")).is_ok() {
                set_mode(folder.path(), 0o755);
                return;
            }
            let staged = StagedFile::create(&path).expect("create");
            std::fs::write(staged.path(), "half").expect("write");
            let temp = staged.path().to_path_buf();
            drop(staged);
            assert!(!temp.exists());
            assert_eq!(read(&path), "good");

            let staged = StagedFile::create(&path).expect("create");
            std::fs::write(staged.path(), "part").expect("write");
            let kept = staged.keep_incomplete();
            assert_eq!(
                (read(&kept).as_str(), read(&path).as_str()),
                ("part", "good")
            );
            let name = kept.file_name().expect("name").to_string_lossy();
            assert!(name.starts_with("a.incomplete"), "{name}");
            std::fs::remove_file(&kept).expect("remove");

            put(&path, "new");
            assert_eq!(read(&path), "new");
            assert!(StagedFile::create(&folder.path().join("b.sql")).is_err());
            set_mode(folder.path(), 0o755);
            assert_eq!(names(folder.path()), ["a.sql"]);
        }

        /// An app that was granted only the chosen name: it may create that
        /// file, and nothing else beside it.
        #[test]
        fn a_new_target_through_the_temp_folder() {
            let folder = tempfile::tempdir().expect("folder");
            let path = folder.path().join("a.sql");
            let elsewhere = |private: bool| {
                let mut staged = match private {
                    true => StagedFile::create_private(&path, ".secret-").expect("create"),
                    false => StagedFile::create(&path).expect("create"),
                };
                if private {
                    assert_eq!(mode(staged.path()), 0o600);
                }
                std::fs::write(staged.path(), "text").expect("write");
                let temp = std::env::temp_dir().join(staged.path().file_name().expect("name"));
                std::fs::rename(staged.path(), &temp).expect("move");
                staged.guard = None;
                drop(create_new(
                    &path,
                    if private {
                        Mode::OwnerOnly
                    } else {
                        Mode::Usual
                    },
                ));
                staged.staging = Staging::Elsewhere(temp);
                staged.placeholder = true;
                staged
            };
            let kept = elsewhere(false).keep_incomplete();
            let name = kept.file_name().expect("name").to_string_lossy();
            assert!(name.starts_with("a.incomplete"), "{name}");
            assert_eq!(
                (read(&kept).as_str(), names(folder.path()).len()),
                ("text", 0)
            );
            std::fs::remove_file(&kept).expect("remove");

            let dropped = elsewhere(true);
            let temp = dropped.path().to_path_buf();
            drop(dropped);
            assert!(!temp.exists() && !path.exists());

            let staged = elsewhere(true);
            let temp = staged.path().to_path_buf();
            staged.commit().expect("commit");
            assert_eq!((read(&path).as_str(), mode(&path)), ("text", 0o600));
            assert!(!temp.exists());
        }

        /// One earlier file cannot go back, because its folder allows no
        /// change any more. It must not be deleted with the staging folder.
        #[test]
        fn what_cannot_be_put_back_is_kept_and_named() {
            let base = tempfile::tempdir().expect("folder");
            let target = base.path().join("dump");
            std::fs::create_dir_all(target.join("data")).expect("folder");
            std::fs::write(target.join("data/1.sql"), "earlier").expect("write");
            let staged = StagedFolder::create(&target).expect("create");
            // As if installing had stopped after taking the file out.
            std::fs::create_dir_all(staged.staging.join("old/data")).expect("folder");
            std::fs::rename(
                target.join("data/1.sql"),
                staged.staging.join("old/data/1.sql"),
            )
            .expect("aside");
            let staging = staged.staging.clone();
            drop(staged);
            assert_eq!(read(&staging.join("old/data/1.sql")), "earlier");
        }

        #[test]
        fn pipes_and_devices_are_written_directly() {
            put(Path::new("/dev/null"), "x");
            assert!(
                StagedFile::create(Path::new("/dev/stdout"))
                    .expect("create")
                    .is_direct()
            );
            let folder = tempfile::tempdir().expect("folder");
            let link = folder.path().join("out");
            symlink("/dev/stdout", &link).expect("link");
            assert!(StagedFile::create(&link).expect("create").is_direct());

            let pipe = folder.path().join("pipe");
            assert!(
                std::process::Command::new("mkfifo")
                    .arg(&pipe)
                    .status()
                    .expect("mkfifo")
                    .success()
            );
            let reader = std::thread::spawn({
                let pipe = pipe.clone();
                move || std::fs::read_to_string(pipe).expect("read")
            });
            put(&pipe, "through");
            assert_eq!(reader.join().expect("reader"), "through");
            use std::os::unix::fs::FileTypeExt;
            assert!(
                std::fs::metadata(&pipe)
                    .expect("meta")
                    .file_type()
                    .is_fifo()
            );
        }
    }
}
