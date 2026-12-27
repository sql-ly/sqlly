//! Something reports are read from: a saved server or a folder of files.

use crate::error::Result;
use crate::folder::FolderLibrary;
use crate::library::{Library, ReportServer as _};
use crate::model::ServerInfo;
use crate::profiles::ServerProfile;
use crate::record::SavedPlace;
use crate::server::RemoteServer;

pub enum Place {
    Folder(FolderLibrary),
    Server(Box<RemoteServer>, Box<ServerProfile>),
}

impl Place {
    pub fn library(&self) -> &dyn Library {
        match self {
            Self::Folder(folder) => folder,
            Self::Server(server, _) => server.as_ref(),
        }
    }

    pub fn profile(&self) -> Option<&ServerProfile> {
        match self {
            Self::Folder(_) => None,
            Self::Server(_, profile) => Some(profile),
        }
    }

    pub fn saved(&self) -> Result<SavedPlace> {
        match self {
            Self::Folder(folder) => SavedPlace::folder(folder.root()),
            Self::Server(_, profile) => SavedPlace::server(profile),
        }
    }

    /// `None` for a folder.
    pub async fn info(&self) -> Result<Option<ServerInfo>> {
        match self {
            Self::Folder(_) => Ok(None),
            Self::Server(server, _) => server.info().await.map(Some),
        }
    }
}
