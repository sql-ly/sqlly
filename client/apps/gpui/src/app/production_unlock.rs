//! Write unlocks for production connections. Each one holds for a limited
//! time, and only for the connection it was given for.

use sqlly_core::ConnectionProfile;
use sqlly_intel::query::safety::{Instant, WriteUnlock};

use super::AppView;
use super::own_connection::{LeadsTo, SavedAs, saved_way};

struct ProductionUnlock {
    unlock: WriteUnlock,
    id: uuid::Uuid,
    /// The server and login it was given for.
    server: LeadsTo,
    /// The saved connection as it was then, `None` if it is not saved.
    saved: Option<SavedAs>,
}

#[derive(Default)]
pub(super) struct ProductionUnlocks(Vec<ProductionUnlock>);

impl ProductionUnlocks {
    /// Unlocks `profile`, in place of an earlier unlock of the same connection.
    pub(super) fn give(&mut self, profile: &ConnectionProfile, unlock: WriteUnlock) {
        self.end(profile.id.0);
        self.0.push(ProductionUnlock {
            unlock,
            id: profile.id.0,
            server: saved_way(profile),
            saved: SavedAs::now(profile.id.0),
        });
    }

    /// The unlock given for this connection. After it was changed or deleted
    /// there is none. Another database, name or sign-in keeps it.
    pub(super) fn of(&self, profile: &ConnectionProfile) -> Option<&WriteUnlock> {
        self.0
            .iter()
            .find(|given| given.id == profile.id.0)
            .filter(|given| given.server == saved_way(profile))
            .filter(|given| given.saved == SavedAs::now(given.id))
            .map(|given| &given.unlock)
    }

    pub(super) fn end(&mut self, id: uuid::Uuid) {
        self.0.retain(|given| given.id != id);
    }

    /// Ends those whose time is up, and says for which connections.
    pub(super) fn end_expired(&mut self, now: Instant) -> Vec<uuid::Uuid> {
        self.0
            .extract_if(.., |given| !given.unlock.is_active(now))
            .map(|given| given.id)
            .collect()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl AppView {
    pub(super) fn production_unlock(&self, profile: &ConnectionProfile) -> Option<&WriteUnlock> {
        self.production_unlocks.of(profile)
    }
}
