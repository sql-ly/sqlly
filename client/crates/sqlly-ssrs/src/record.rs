//! What a run did, kept in a file, so that another process can finish it.

use std::fmt;
use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::deploy::TargetResult;
use crate::error::{Result, SsrsError};
use crate::folder::{private, write_private};
use crate::paths::canonical;
use crate::plan::TransferOptions;
use crate::profiles::ServerProfile;
use crate::say;

const FORMAT: u32 = 1;

/// What a run read from or wrote to, by more than its name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum SavedPlace {
    Folder {
        path: PathBuf,
    },
    Server {
        id: String,
        name: String,
        /// [`ServerProfile::address`].
        address: String,
    },
}

impl fmt::Display for SavedPlace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Folder { path } => write!(f, "{}", path.display()),
            Self::Server { name, address, .. } => write!(f, "{name} ({address})"),
        }
    }
}

impl SavedPlace {
    pub fn folder(path: &Path) -> Result<Self> {
        let path = canonical(path)?;
        Ok(Self::Folder { path })
    }

    pub fn server(profile: &ServerProfile) -> Result<Self> {
        Ok(Self::Server {
            id: profile.id.clone(),
            name: profile.name.clone(),
            address: profile.address()?,
        })
    }

    /// The same saved server, wherever it points now, or any folder.
    fn same_kind(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Folder { .. }, Self::Folder { .. }) => true,
            (Self::Server { id: a, .. }, Self::Server { id: b, .. }) => a == b,
            _ => false,
        }
    }

    fn same_location(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Folder { path: a }, Self::Folder { path: b }) => a == b,
            (Self::Server { address: a, .. }, Self::Server { address: b, .. }) => a == b,
            _ => false,
        }
    }

    /// Whether both are one server, under whatever name it was saved.
    pub fn is_same_server(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Server { id: a, .. }, Self::Server { id: b, .. }) => {
                a == b || self.same_location(other)
            }
            _ => false,
        }
    }
}

/// One target of a run.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedServer {
    pub source: SavedPlace,
    pub target: SavedPlace,
    pub options: TransferOptions,
    pub result: TargetResult,
    /// Something was found or put there, so what is left to do is only right
    /// for that very server.
    pub touched: bool,
}

impl SavedServer {
    /// `earlier` is what a retry goes on from.
    pub fn new(
        source: SavedPlace,
        target: SavedPlace,
        options: TransferOptions,
        result: TargetResult,
        earlier: Option<&Self>,
    ) -> Self {
        use crate::deploy::Outcome::{Conflict, Failed, NotRun};
        let nothing = |o| matches!(o, NotRun | Failed | Conflict);
        let touched = !result.items.iter().all(|i| nothing(i.outcome));
        Self {
            source,
            target,
            options,
            result,
            touched: touched || earlier.is_some_and(|e| e.touched),
        }
    }

    /// See [`TargetResult::retry_options`].
    pub fn retry(&self) -> Option<TransferOptions> {
        self.result.retry_options(&self.options)
    }

    /// Whether a retry from `source` to `target` goes on with this run.
    /// `moved` accepts that a place has another address than it had.
    pub fn check(&self, source: &SavedPlace, target: &SavedPlace, moved: bool) -> Result<()> {
        if !self.source.same_kind(source) || !self.target.same_kind(target) {
            return Err(SsrsError::Invalid(say!(
                "errors.run_other",
                "the earlier run was from {source} to {target}. A retry needs the same two",
                source = self.source.to_string(),
                target = self.target.to_string()
            )));
        }
        let target_moved = self.touched && !self.target.same_location(target);
        for (was, now, changed) in [
            (&self.source, source, !self.source.same_location(source)),
            (&self.target, target, target_moved),
        ] {
            if changed && !moved {
                return Err(SsrsError::Invalid(say!(
                    "errors.run_moved",
                    "the earlier run used {was}, and that is {now} now. Finishing it there could leave items out, so make a new plan",
                    was = was.to_string(),
                    now = now.to_string()
                )));
            }
        }
        let above = self.options.target_folder.trim().trim_matches('/');
        if above.is_empty() && source.is_same_server(target) {
            return Err(SsrsError::Invalid(say!(
                "errors.run_onto_itself",
                "{target} is the source itself",
                target = target.to_string()
            )));
        }
        Ok(())
    }
}

/// The targets of a run, or of several.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SavedRun {
    pub servers: Vec<SavedServer>,
}

#[derive(Serialize)]
struct Written<'a> {
    format: u32,
    #[serde(flatten)]
    run: &'a SavedRun,
}

#[derive(Deserialize)]
struct Head {
    format: Option<u32>,
}

impl SavedRun {
    pub fn read(file: &Path) -> Result<Self> {
        let bytes =
            std::fs::read(file).map_err(|e| SsrsError::Io(format!("{}: {e}", file.display())))?;
        let unreadable = |e: serde_json::Error| {
            SsrsError::Invalid(say!(
                "errors.run_unreadable",
                "{file} is not the record of a run: {detail}",
                file = file.display().to_string(),
                detail = e.to_string()
            ))
        };
        let head: Head = serde_json::from_slice(&bytes).map_err(unreadable)?;
        if head.format != Some(FORMAT) {
            return Err(SsrsError::Unsupported(say!(
                "errors.run_format",
                "{file} was written by another version of SQLly, so this one cannot go on with it",
                file = file.display().to_string()
            )));
        }
        serde_json::from_slice(&bytes).map_err(unreadable)
    }

    pub fn find(&self, profile: &ServerProfile) -> Option<&SavedServer> {
        self.servers
            .iter()
            .find(|s| matches!(&s.target, SavedPlace::Server { id, .. } if *id == profile.id))
    }

    pub fn put(&mut self, server: SavedServer) {
        match self
            .servers
            .iter_mut()
            .find(|s| s.target.same_kind(&server.target))
        {
            Some(slot) => *slot = server,
            None => self.servers.push(server),
        }
    }

    pub fn nothing_left() -> SsrsError {
        SsrsError::Invalid(say!(
            "errors.run_finished",
            "there is nothing left to do in this run"
        ))
    }

    pub fn is_finished(&self) -> bool {
        self.servers.iter().all(|s| s.retry().is_none())
    }
}

/// A record nobody else can write as long as this is alive.
#[derive(Debug)]
pub struct RunFile {
    path: PathBuf,
    pub run: SavedRun,
    /// Beside the record, which is replaced and not written into. The system
    /// lets go of it when the process ends, however that happens; the file
    /// itself stays, as removing it could give two runs a lock each.
    _lock: File,
}

impl RunFile {
    /// Starts empty when there is no such file yet.
    pub fn open(file: &Path) -> Result<Self> {
        let problem = |e: std::io::Error| SsrsError::Io(format!("{}: {e}", file.display()));
        if let Some(parent) = std::path::absolute(file)?.parent() {
            std::fs::create_dir_all(parent).map_err(problem)?;
        }
        let path = Self::resolve(file)?;
        let lock = private()
            .create(true)
            .truncate(false)
            .open(Self::lock_of(&path))
            .map_err(problem)?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                return Err(SsrsError::Invalid(say!(
                    "errors.run_in_use",
                    "another run is using {file}. Wait until it has ended",
                    file = path.display().to_string()
                )));
            }
            Err(TryLockError::Error(e)) => return Err(problem(e)),
        }
        let run = if path.exists() {
            SavedRun::read(&path)?
        } else {
            SavedRun::default()
        };
        Ok(Self {
            path,
            run,
            _lock: lock,
        })
    }

    /// One spelling for one file, also through a link.
    fn resolve(file: &Path) -> Result<PathBuf> {
        let path = std::path::absolute(file)?;
        if let Ok(path) = canonical(&path) {
            return Ok(path);
        }
        Ok(match (path.parent(), path.file_name()) {
            (Some(parent), Some(name)) => match canonical(parent) {
                Ok(parent) => parent.join(name),
                Err(_) => path,
            },
            _ => path,
        })
    }

    fn lock_of(path: &Path) -> PathBuf {
        let mut name = path.to_owned().into_os_string();
        name.push(".lock");
        name.into()
    }

    pub fn is(&self, file: &Path) -> bool {
        Self::resolve(file).is_ok_and(|path| path == self.path)
    }

    pub fn save(&self) -> Result<()> {
        let run = &self.run;
        let text = serde_json::to_vec_pretty(&Written {
            format: FORMAT,
            run,
        })
        .map_err(|e| SsrsError::Io(e.to_string()))?;
        write_private(&self.path, &text)
    }

    /// For a record nobody asked for, once there is nothing left to do. The
    /// lock file stays, see [`Self::_lock`].
    pub fn remove(self) -> Result<()> {
        std::fs::remove_file(&self.path)?;
        Ok(())
    }
}
