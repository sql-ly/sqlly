//! Features whose code is in the program but that a release holds back.
//!
//! Every way into a feature asks [`is_released`]: the command palette, the
//! buttons that lead to it, and `sqlly-cli`. What protects people stays on
//! either way, such as masking, agent keys, spend caps and offline mode.
//!
//! A feature or engine is held back until somebody has tried it for real and
//! its line is taken out of the list here. A forgotten one stays out.
//!
//! To build and test with everything on, set `SQLLY_ALL_FEATURES=1` while
//! compiling. It is read by the compiler only, never by the program. A build
//! without debug assertions, as every release is, refuses it. To try an
//! optimized build, set `CARGO_PROFILE_RELEASE_DEBUG_ASSERTIONS=true` as well.
//!
//! Two of them reach further than their page. Without [`Feature::AuditTrail`]
//! nothing is recorded, the production rules are not asked and a masked value
//! shows without a reason. Without [`Feature::Privacy`] no AI request is shown
//! first and no table facts are attached to a question.
//!
//! Two cannot be held back, because they took the place of what people had:
//! Boards hold the saved charts, and the diagram comparison is the refresh.

use sqlly_lang::sqlmodel::DatabaseType;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Feature {
    /// The log of production work and the Production rules.
    AuditTrail,
    /// The Privacy page, the preview of AI requests and table facts for them.
    Privacy,
    AgentHub,
    LocalApi,
    PgCockpit,
    Vault,
    TeamLibrary,
    TeamServers,
    /// The Boards page and board links of a team server, not Boards in the app.
    TeamBoards,
    Sync,
    StagedImport,
    Drift,
    Dictionary,
    Spend,
    Lakehouse,
    Publish,
    StyleRules,
    Refactor,
    Workload,
    Documents,
    Queues,
    Jobs,
}

const EVERYTHING_ON: bool = switched_on(option_env!("SQLLY_ALL_FEATURES"));

/// Only `1` counts, so `0`, `false` or an empty value turns nothing on.
const fn switched_on(value: Option<&str>) -> bool {
    match value {
        Some(value) => matches!(value.as_bytes(), [b'1']),
        None => false,
    }
}

// What ships is built without debug assertions, so it cannot be built with
// everything on by mistake.
#[cfg(not(debug_assertions))]
const _: () = assert!(
    !EVERYTHING_ON,
    "SQLLY_ALL_FEATURES=1 is for test builds: unset it, or turn debug assertions on"
);

/// Take a line out when the feature's `gate.md` has passed.
const HELD_BACK: &[Feature] = &[
    Feature::AuditTrail,
    Feature::Privacy,
    Feature::AgentHub,
    Feature::LocalApi,
    Feature::PgCockpit,
    Feature::Vault,
    Feature::TeamLibrary,
    Feature::TeamServers,
    Feature::TeamBoards,
    Feature::Sync,
    Feature::StagedImport,
    Feature::Dictionary,
    Feature::Spend,
    Feature::Lakehouse,
    Feature::Publish,
    Feature::Workload,
    Feature::Documents,
    Feature::Queues,
    Feature::Jobs,
];

/// Engines the program has a driver for but does not offer yet. Connections
/// that are already saved still open.
const HELD_BACK_ENGINES: &[DatabaseType] = &[
    DatabaseType::MongoDb,
    DatabaseType::DynamoDb,
    DatabaseType::Firestore,
    DatabaseType::CosmosDb,
    // ScyllaDB as well: it uses the same driver.
    DatabaseType::Cassandra,
    DatabaseType::Qdrant,
    DatabaseType::Pinecone,
];

/// Whether this is a test build with every feature on. Stored menus and help
/// texts are those of the build that ships, so their tests skip this one.
pub const fn everything_on() -> bool {
    EVERYTHING_ON
}

pub fn is_released(feature: Feature) -> bool {
    EVERYTHING_ON || !HELD_BACK.contains(&feature)
}

pub fn is_engine_released(engine: DatabaseType) -> bool {
    EVERYTHING_ON || !HELD_BACK_ENGINES.contains(&engine)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_new_document_stores_can_be_held_back() {
        for engine in HELD_BACK_ENGINES {
            assert!(engine.is_document_store(), "{engine:?}");
        }
        assert!(is_engine_released(DatabaseType::Postgres));
    }

    #[test]
    fn only_a_one_turns_everything_on() {
        assert!(switched_on(Some("1")));
        for off in [None, Some(""), Some("0"), Some("11"), Some("true")] {
            assert!(!switched_on(off), "{off:?}");
        }
    }

    /// These tell people that their work is on record.
    #[test]
    fn what_relies_on_the_audit_trail_waits_for_it() {
        if !HELD_BACK.contains(&Feature::AuditTrail) {
            return;
        }
        for feature in [
            Feature::AgentHub,
            Feature::Vault,
            Feature::Sync,
            Feature::StagedImport,
            Feature::Dictionary,
            Feature::Spend,
            Feature::Lakehouse,
            Feature::Publish,
            Feature::Workload,
            Feature::Documents,
            Feature::Queues,
            Feature::Jobs,
        ] {
            assert!(HELD_BACK.contains(&feature), "{feature:?}");
        }
    }

    #[test]
    fn the_list_counts_unless_everything_is_on() {
        for feature in HELD_BACK {
            assert_eq!(is_released(*feature), EVERYTHING_ON, "{feature:?}");
        }
        for engine in HELD_BACK_ENGINES {
            assert_eq!(is_engine_released(*engine), EVERYTHING_ON, "{engine:?}");
        }
    }
}
