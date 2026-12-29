//! What a server would not say, and whether the author of the plan accepts
//! that. Every unknown that could hide a difference is a [`Doubt`]; the
//! verdicts look at all of them alike, so a new kind cannot be forgotten.

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use sqlly_core::{ConnectionProfile, ConnectionRoute};

use super::report::SideName;

/// What could not be found out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DoubtAbout {
    /// Whether the values shown are the real ones.
    Redaction,
    /// Whether a row policy keeps rows from this login.
    RowFilters,
    /// Whether there are tables this login is not told about.
    MissingTables,
    /// Whether the two sides are different databases.
    Identity,
    /// Whether the data changed during the check.
    Changes,
}

impl DoubtAbout {
    pub const ALL: [Self; 5] = [
        Self::Redaction,
        Self::RowFilters,
        Self::MissingTables,
        Self::Identity,
        Self::Changes,
    ];
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Doubt {
    pub about: DoubtAbout,
    /// Absent when it concerns both.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side: Option<SideName>,
    /// The plan accepts that this stays unknown.
    #[serde(default)]
    pub accepted: bool,
    /// The statements that would let the login see, or the schemas concerned.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
}

/// One unknown the author of a plan accepts, for the connections it was
/// accepted for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Acceptance {
    pub about: DoubtAbout,
    /// From [`connection_key`], or [`pair_key`] for [`DoubtAbout::Identity`].
    pub connection: String,
}

fn digest(parts: &[String]) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part.as_bytes());
    }
    super::canon::hex(&hash.finalize()[..16])
}

/// Names a connection as it is opened: server, service or database, login and
/// the way there. A saved connection keeps its id when any of them changes,
/// this does not. It describes none of them.
pub fn connection_key(profile: &ConnectionProfile) -> String {
    let json = |value: serde_json::Result<String>| value.unwrap_or_default();
    // A saved tunnel can be edited under its id, and then leads elsewhere: its
    // hops count, not the copy of them this profile may carry. One that cannot
    // be looked up cannot be opened either.
    let (hops, ssh_tunnel, tunnel) = match profile.tunnel_profile {
        None => (profile.transport.clone(), profile.ssh_tunnel.clone(), None),
        Some(id) => (
            Default::default(),
            None,
            Some((
                id,
                sqlly_core::saved_tunnel::transport_for(profile)
                    .map(|chain| sqlly_core::saved_tunnel::hops_text(&chain))
                    .unwrap_or_default(),
            )),
        ),
    };
    digest(&[
        profile.id.0.to_string(),
        profile.database_type.display_name().to_string(),
        profile.pool_identity(),
        match &profile.route {
            ConnectionRoute::Direct => String::new(),
            // The rest of a route is advice on where to look first.
            ConnectionRoute::ViaRelay {
                relay_device_id,
                pair_id,
                ..
            } => format!("{relay_device_id}/{pair_id}"),
        },
        json(serde_json::to_string(&hops)),
        json(serde_json::to_string(&ssh_tunnel)),
        json(serde_json::to_string(&tunnel)),
    ])
}

/// Names two connections compared with each other, in this order.
pub fn pair_key(source: &ConnectionProfile, target: &ConnectionProfile) -> String {
    digest(&[connection_key(source), connection_key(target)])
}

/// The acceptance that would settle a doubt.
pub fn acceptance(
    about: DoubtAbout,
    side: Option<SideName>,
    source: &ConnectionProfile,
    target: &ConnectionProfile,
) -> Acceptance {
    Acceptance {
        about,
        connection: match side {
            Some(SideName::Source) => connection_key(source),
            Some(SideName::Target) => connection_key(target),
            None => pair_key(source, target),
        },
    }
}

/// Everything a person accepts by naming a kind of unknown: it for each side,
/// or for the pair.
pub fn acceptances(
    about: DoubtAbout,
    source: &ConnectionProfile,
    target: &ConnectionProfile,
) -> Vec<Acceptance> {
    let sides: &[Option<SideName>] = if about == DoubtAbout::Identity {
        &[None]
    } else {
        &[Some(SideName::Source), Some(SideName::Target)]
    };
    sides
        .iter()
        .map(|side| acceptance(about, *side, source, target))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::{AuthenticationType, DatabaseType, SecretProvider, SecretRef};

    fn secret(key: &str) -> SecretRef {
        SecretRef {
            provider: SecretProvider::InMemory,
            key: key.into(),
        }
    }

    #[test]
    fn an_acceptance_fits_only_the_connection_as_it_was_opened() {
        let mut opened = ConnectionProfile::sql_login("id", "host", "me", secret("k"));
        opened.database_type = DatabaseType::Oracle;
        opened.database = Some("SALES".into());
        let key = connection_key(&opened);
        assert_eq!(key, connection_key(&opened.clone()));
        assert!(!key.contains("host"));
        // The same saved connection, edited.
        type Edit = fn(&mut ConnectionProfile);
        let edits: [Edit; 6] = [
            |p| p.server = "other".into(),
            |p| p.port += 1,
            |p| p.database = Some("HR".into()),
            |p| {
                p.authentication = AuthenticationType::SqlLogin {
                    username: "you".into(),
                    secret_ref: secret("k"),
                };
            },
            |p| {
                p.route = ConnectionRoute::ViaRelay {
                    relay_device_id: "d".into(),
                    pair_id: "p".into(),
                    relay_hint: None,
                };
            },
            |p| p.database_type = DatabaseType::Postgres,
        ];
        for (at, edit) in edits.into_iter().enumerate() {
            let mut profile = opened.clone();
            edit(&mut profile);
            assert_ne!(key, connection_key(&profile), "edit {at}");
            assert_ne!(
                pair_key(&opened, &opened),
                pair_key(&opened, &profile),
                "edit {at}"
            );
        }
    }

    #[test]
    fn a_kind_is_accepted_for_each_side_or_for_the_pair() {
        let a = ConnectionProfile::sql_login("a", "a", "me", secret("k"));
        let b = ConnectionProfile::sql_login("b", "b", "me", secret("k"));
        for about in DoubtAbout::ALL {
            let all = acceptances(about, &a, &b);
            let sides = if about == DoubtAbout::Identity { 1 } else { 2 };
            assert_eq!(all.len(), sides);
            assert!(all.iter().all(|one| one.about == about));
        }
    }
}
