//! Whether a run has to ask before it wakes a Databricks warehouse.
//!
//! Databricks starts a stopped warehouse for any statement sent to it, and it
//! bills until it stops again. So before a run the state is read, which does
//! not start anything, and the user is asked unless the warehouse is already
//! up. A state that cannot be read counts as "might start it".

use futures::future::BoxFuture;
use sqlly_core::warehouse::WarehouseSettings;
use sqlly_core::{ConnectionProfile, DisplayMessage};

/// Longest wait for the state before asking without it.
pub const STATE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Reads the state word of the profile's SQL warehouse
/// (`GET /api/2.0/sql/warehouses/{id}`). It must never start the warehouse or
/// send a statement to it.
pub trait WarehouseStateProbe: Send + Sync {
    fn state(
        &self,
        profile: ConnectionProfile,
    ) -> BoxFuture<'static, Result<String, DisplayMessage>>;
}

/// Why the question is shown.
#[derive(Debug, Clone, PartialEq)]
pub enum StartReason {
    Stopped,
    /// A state word this build does not know, shown as the server sent it.
    UnknownState(String),
    /// The state could not be read; the message when there is one.
    Unreadable(Option<DisplayMessage>),
}

impl StartReason {
    pub fn text(&self) -> String {
        match self {
            Self::Stopped => crate::localization::text("warehouse.start.stopped"),
            Self::UnknownState(state) => crate::localization::format(
                "warehouse.start.unknown_state",
                &[("state", state.as_str())],
            ),
            Self::Unreadable(None) => crate::localization::text("warehouse.start.unreadable"),
            Self::Unreadable(Some(message)) => crate::localization::format(
                "warehouse.start.unreadable_because",
                &[("error", &crate::localization::message(message.clone()))],
            ),
        }
    }
}

/// Whether this connection's state must be read before a run.
pub fn needs_check(profile: &ConnectionProfile) -> bool {
    profile.database_type == sqlly_core::DatabaseType::Databricks
        && !matches!(
            &profile.warehouse,
            Some(WarehouseSettings::Databricks(settings)) if settings.start_without_asking
        )
}

/// The question to ask for a reported state, or `None` to just run.
pub fn reason_to_ask(state: Result<String, Option<DisplayMessage>>) -> Option<StartReason> {
    let state = match state {
        Ok(state) => state,
        Err(message) => return Some(StartReason::Unreadable(message)),
    };
    match state.trim().to_ascii_uppercase().as_str() {
        // Starting: someone already woke it. Deleted: the run fails with the
        // server's own message and nothing can start.
        "RUNNING" | "STARTING" | "DELETING" | "DELETED" => None,
        "STOPPED" | "STOPPING" => Some(StartReason::Stopped),
        _ => Some(StartReason::UnknownState(state)),
    }
}

/// State reads in flight, one per tab. A newer run of the same tab replaces
/// the older one, whose answer is then dropped.
#[derive(Debug, Default)]
pub struct StartChecks {
    next: u64,
    waiting: std::collections::HashMap<String, u64>,
}

impl StartChecks {
    pub fn begin(&mut self, tab_id: &str) -> u64 {
        self.next += 1;
        self.waiting.insert(tab_id.to_string(), self.next);
        self.next
    }

    /// Claim the answer for check `token`; `false` when it was superseded.
    pub fn finish(&mut self, tab_id: &str, token: u64) -> bool {
        if self.waiting.get(tab_id) != Some(&token) {
            return false;
        }
        self.waiting.remove(tab_id);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::{DatabaseType, SecretProvider, SecretRef};

    fn profile(engine: DatabaseType) -> ConnectionProfile {
        let mut profile = ConnectionProfile::sql_login(
            "p",
            "dbc-1.cloud.databricks.com",
            "",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: String::new(),
            },
        );
        profile.database_type = engine;
        profile.warehouse = WarehouseSettings::default_for(engine);
        profile
    }

    struct Fake(Result<&'static str, ()>);

    impl WarehouseStateProbe for Fake {
        fn state(
            &self,
            _: ConnectionProfile,
        ) -> BoxFuture<'static, Result<String, DisplayMessage>> {
            let answer = self
                .0
                .map(str::to_string)
                .map_err(|()| DisplayMessage::new("x.y", "denied"));
            Box::pin(async move { answer })
        }
    }

    fn asked(answer: Result<&'static str, ()>) -> Option<StartReason> {
        let probe = Fake(answer);
        let state = futures::executor::block_on(probe.state(profile(DatabaseType::Databricks)));
        reason_to_ask(state.map_err(Some))
    }

    #[test]
    fn a_running_warehouse_is_not_asked_about() {
        for state in ["RUNNING", "STARTING", "running", "DELETED", "DELETING"] {
            assert_eq!(asked(Ok(state)), None, "{state}");
        }
    }

    #[test]
    fn a_stopped_warehouse_is_asked_about() {
        for state in ["STOPPED", "STOPPING", "stopped"] {
            assert_eq!(asked(Ok(state)), Some(StartReason::Stopped), "{state}");
        }
    }

    #[test]
    fn an_unclear_state_asks_rather_than_starts() {
        assert_eq!(
            asked(Ok("HIBERNATING")),
            Some(StartReason::UnknownState("HIBERNATING".into()))
        );
        assert!(matches!(
            asked(Err(())),
            Some(StartReason::Unreadable(Some(_)))
        ));
        assert_eq!(
            reason_to_ask(Err(None)),
            Some(StartReason::Unreadable(None))
        );
    }

    #[test]
    fn only_databricks_without_standing_permission_is_checked() {
        let mut p = profile(DatabaseType::Databricks);
        assert!(needs_check(&p));
        if let Some(WarehouseSettings::Databricks(settings)) = p.warehouse.as_mut() {
            settings.start_without_asking = true;
        }
        assert!(!needs_check(&p));
        p.warehouse = None;
        assert!(needs_check(&p), "missing settings never mean permission");
        for engine in [
            DatabaseType::Snowflake,
            DatabaseType::BigQuery,
            DatabaseType::Postgres,
        ] {
            assert!(!needs_check(&profile(engine)), "{engine:?}");
        }
    }

    #[test]
    fn a_superseded_check_cannot_start_a_run() {
        let mut checks = StartChecks::default();
        let first = checks.begin("a");
        let other = checks.begin("b");
        let second = checks.begin("a");
        assert!(!checks.finish("a", first));
        assert!(checks.finish("a", second));
        assert!(!checks.finish("a", second), "an answer is used once");
        assert!(checks.finish("b", other), "tabs do not disturb each other");
    }
}
