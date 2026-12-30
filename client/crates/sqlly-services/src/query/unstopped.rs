//! Statements that were cancelled here while the server was not told, or did
//! not confirm it. Whoever cancelled has long been told "cancelled" by then,
//! so this comes on a channel of its own.

use sqlly_core::{ConnectionProfile, DatabaseType};
use tokio::sync::{broadcast, watch};

/// A cancelled statement the server may still be working on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unstopped {
    /// The name of its connection.
    pub connection: String,
    /// It ran in a transaction, which the server rolls back when it notices
    /// that the connection is closed.
    pub in_transaction: bool,
}

/// What was cancelled.
pub struct Cancelled {
    connection: String,
    in_transaction: bool,
    db: DatabaseType,
    sql: String,
}

impl Cancelled {
    pub(crate) fn new(profile: &ConnectionProfile, in_transaction: bool, sql: &str) -> Self {
        Self {
            connection: profile.name.clone(),
            in_transaction,
            db: profile.database_type,
            sql: sql.to_string(),
        }
    }

    /// `None` when nobody has to know: a statement that only reads changes
    /// nothing if it goes on, and in autocommit holds no locks for long.
    fn worth_telling(self) -> Option<Unstopped> {
        let harmless = !self.in_transaction
            && sqlly_intel::query::safety::classify_select_only_for(self.db, &self.sql).select_only;
        (!harmless).then_some(Unstopped {
            connection: self.connection,
            in_transaction: self.in_transaction,
        })
    }
}

fn channel() -> &'static broadcast::Sender<Unstopped> {
    static CHANNEL: std::sync::OnceLock<broadcast::Sender<Unstopped>> = std::sync::OnceLock::new();
    CHANNEL.get_or_init(|| broadcast::channel(16).0)
}

pub(crate) fn tell(run: Cancelled) {
    if let Some(run) = run.worth_telling() {
        // Not every program listens.
        let _ = channel().send(run);
    }
}

/// Hears of every such statement from now on.
pub fn unstopped_statements() -> broadcast::Receiver<Unstopped> {
    channel().subscribe()
}

fn under_way() -> &'static watch::Sender<usize> {
    static COUNT: std::sync::OnceLock<watch::Sender<usize>> = std::sync::OnceLock::new();
    COUNT.get_or_init(|| watch::channel(0).0)
}

/// A cancel request that has not been answered yet.
pub(crate) struct UnderWay;

impl UnderWay {
    pub fn begin() -> Self {
        under_way().send_modify(|count| *count += 1);
        Self
    }
}

impl Drop for UnderWay {
    fn drop(&mut self) {
        under_way().send_modify(|count| *count -= 1);
    }
}

/// For a program that is about to end: a cancel request still on its way
/// would end with it. Each has a time limit of its own.
pub async fn cancels_answered() {
    let _ = under_way().subscribe().wait_for(|count| *count == 0).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cancelled(in_transaction: bool, sql: &str) -> Cancelled {
        Cancelled {
            connection: "only in this test".into(),
            in_transaction,
            db: DatabaseType::SqlServer,
            sql: sql.into(),
        }
    }

    #[test]
    fn only_what_may_still_change_something_is_worth_a_warning() {
        for (in_transaction, sql, told) in [
            (false, "SELECT * FROM t", false),
            (false, "UPDATE t SET a = 1", true),
            (false, "SELECT 1; DELETE FROM t", true),
            (false, "SELECT * INTO copy FROM t", true),
            (false, "EXEC p", true),
            // Its changes are rolled back, and hold their locks until then.
            (true, "SELECT * FROM t", true),
        ] {
            let run = cancelled(in_transaction, sql).worth_telling();
            assert_eq!(run.is_some(), told, "{sql}");
        }
    }

    #[tokio::test]
    async fn a_program_can_wait_for_its_cancels_and_hears_how_they_went() {
        let mut heard = unstopped_statements();
        let run = Unstopped {
            connection: "only in this test".into(),
            in_transaction: false,
        };
        let request = UnderWay::begin();
        let told = cancelled(false, "DELETE FROM t");
        tokio::spawn(async move {
            tokio::task::yield_now().await;
            tell(told);
            drop(request);
        });
        cancels_answered().await;
        let mut all = Vec::new();
        while let Ok(run) = heard.try_recv() {
            all.push(run);
        }
        assert!(all.contains(&run), "{all:?}");
    }
}
