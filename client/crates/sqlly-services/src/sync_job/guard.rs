//! Whether a connection may be written to. Red is refused with no way round
//! it here: a person changes the connection itself, on purpose.

use serde::{Deserialize, Serialize};
use sqlly_core::{ConnectionEnvironment, ConnectionProfile, ConnectionRoute, DisplayMessage};
use sqlly_lang::sqlmodel::ConnectionKind;

use super::say;

/// The connection's safety settings with everything it inherits. Only the
/// host knows those: the app from its store, the command line from the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Safety {
    pub production: bool,
    pub select_only: bool,
    pub rolls_back: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Light {
    /// Marked as something other than production, and writable.
    Green,
    /// Nobody said what it is: its name has to be typed.
    Unmarked,
    /// Never written to.
    Red,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Guard {
    pub light: Light,
    pub why: DisplayMessage,
}

pub fn guard(target: &ConnectionProfile, safety: Safety) -> Guard {
    let name = [("connection_name", target.name.as_str())];
    let red = |why| Guard {
        light: Light::Red,
        why,
    };
    if safety.production
        || target.environment == ConnectionEnvironment::Production
        || target.production_override == Some(true)
    {
        return red(say(
            "services.sync.guard_production",
            "{connection_name} is marked as production. Sync never writes to production.",
            &name,
        ));
    }
    if safety.select_only || target.selects_only() || target.enforces_read_only() {
        return red(say(
            "services.sync.guard_read_only",
            "{connection_name} only allows reading.",
            &name,
        ));
    }
    if safety.rolls_back || target.auto_wrap_rollback {
        return red(say(
            "services.sync.guard_rolls_back",
            "{connection_name} rolls every change back, so nothing would be kept.",
            &name,
        ));
    }
    if matches!(target.route, ConnectionRoute::ViaRelay { .. }) {
        return red(say(
            "services.sync.guard_relay",
            "{connection_name} is reached through a relay. Sync needs a direct connection to the target.",
            &name,
        ));
    }
    match target.environment {
        // Also what a connection saved before environments existed reads as,
        // so it only counts where the server really is this computer.
        ConnectionEnvironment::Local if !is_here(target) => unmarked(&name),
        ConnectionEnvironment::Local
        | ConnectionEnvironment::Dev
        | ConnectionEnvironment::Test
        | ConnectionEnvironment::Staging => Guard {
            light: Light::Green,
            why: say(
                "services.sync.guard_green",
                "{connection_name} is not a production connection and can be written to.",
                &name,
            ),
        },
        _ => unmarked(&name),
    }
}

fn unmarked(name: &[(&str, &str)]) -> Guard {
    Guard {
        light: Light::Unmarked,
        why: say(
            "services.sync.guard_unmarked",
            "{connection_name} is not marked as development, test or staging, so it could be production. Type its name to write to it.",
            name,
        ),
    }
}

/// A database file, or a server on this computer reached without a tunnel.
fn is_here(target: &ConnectionProfile) -> bool {
    if target.database_type.connection_kind() == ConnectionKind::SqliteFile {
        return true;
    }
    if target.ssh_tunnel.is_some()
        || target.tunnel_profile.is_some()
        || target.transport != Default::default()
    {
        return false;
    }
    let server = target.server.trim().to_ascii_lowercase();
    let server = server.strip_prefix("tcp:").unwrap_or(&server);
    if server == "::1" || server == "[::1]" {
        return true;
    }
    let host = server.split([',', '\\', ':', '/']).next().unwrap_or("");
    matches!(host, "localhost" | "127.0.0.1" | "." | "(local)")
}

impl Guard {
    /// Whether what the person typed is enough to write.
    pub fn is_open(&self, target: &ConnectionProfile, typed: &str) -> bool {
        match self.light {
            Light::Green => true,
            Light::Unmarked => typed.trim() == target.name.trim(),
            Light::Red => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::{SecretProvider, SecretRef};

    fn profile(environment: ConnectionEnvironment) -> ConnectionProfile {
        let mut profile = ConnectionProfile::sql_login(
            "copy",
            "localhost",
            "",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: String::new(),
            },
        );
        profile.environment = environment;
        profile
    }

    #[test]
    fn production_is_red_however_it_is_said() {
        let tagged = profile(ConnectionEnvironment::Production);
        let inherited = Safety {
            production: true,
            ..Safety::default()
        };
        let mut overridden = profile(ConnectionEnvironment::Dev);
        overridden.production_override = Some(true);
        for (profile, safety) in [
            (tagged, Safety::default()),
            (profile(ConnectionEnvironment::Dev), inherited),
            (overridden, Safety::default()),
        ] {
            let guard = guard(&profile, safety);
            assert_eq!(guard.light, Light::Red);
            assert!(!guard.is_open(&profile, "copy"));
        }
    }

    #[test]
    fn an_unmarked_target_opens_only_with_its_name() {
        let profile = profile(ConnectionEnvironment::Unset);
        let guard = guard(&profile, Safety::default());
        assert_eq!(guard.light, Light::Unmarked);
        assert!(!guard.is_open(&profile, "") && !guard.is_open(&profile, "other"));
        assert!(guard.is_open(&profile, "copy"));
    }

    #[test]
    fn local_counts_only_for_a_server_on_this_computer() {
        let mut remote = profile(ConnectionEnvironment::Local);
        remote.server = "db.example.com".into();
        assert_eq!(guard(&remote, Safety::default()).light, Light::Unmarked);
        for server in [
            "localhost",
            "127.0.0.1,1433",
            "localhost\\SQLEXPRESS",
            "::1",
        ] {
            remote.server = server.into();
            assert_eq!(guard(&remote, Safety::default()).light, Light::Green);
        }
    }

    #[test]
    fn read_only_and_rolled_back_targets_are_red() {
        for change in [
            (|p: &mut ConnectionProfile| p.block_all_but_select = true)
                as fn(&mut ConnectionProfile),
            |p: &mut ConnectionProfile| p.enforce_read_only = true,
            |p: &mut ConnectionProfile| p.require_approved_changes = true,
            |p: &mut ConnectionProfile| p.auto_wrap_rollback = true,
        ] {
            let mut profile = profile(ConnectionEnvironment::Dev);
            change(&mut profile);
            assert_eq!(guard(&profile, Safety::default()).light, Light::Red);
        }
    }
}
