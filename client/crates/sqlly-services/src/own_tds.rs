//! Connections to SQL Server that SQLly opens for its own writes: row editing,
//! data transfer and masked copies. No tab ever gets one of them.
//!
//! What [`commit`] reports as saved is saved, whatever the server or the
//! profile's startup SQL set for new sessions.

use sqlly_core::{
    CellValue, ConnectionKind, ConnectionProfile, DisplayMessage, StudioError, StudioResult,
};
use sqlly_engines::driver::is_connection_lost;
use sqlly_engines::tds::{TdsClient, execute_batch_on_client, open_client, query_rows_on_client};

const ROLL_BACK: &str = "IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION";
const NOT_SAVED: &str = "services.query.errors.commit_not_saved";

/// Opens a connection on which only a transaction of SQLly's own stays open:
/// each statement outside one is saved at once.
pub(crate) async fn open(profile: &ConnectionProfile) -> StudioResult<TdsClient> {
    #[cfg(test)]
    let mut client = match tests::prepared(profile) {
        Some(client) => client,
        None => open_client(profile).await?,
    };
    #[cfg(not(test))]
    let mut client = open_client(profile).await?;
    if client.transaction_open() {
        unless_refused(execute_batch_on_client(&mut client, ROLL_BACK).await)?;
    }
    let off = "SET IMPLICIT_TRANSACTIONS OFF";
    unless_refused(execute_batch_on_client(&mut client, off).await)?;
    Ok(client)
}

/// Not every service that speaks TDS knows every statement. [`commit`] still
/// finds out whether the changes were saved.
fn unless_refused(done: StudioResult<()>) -> StudioResult<()> {
    match done {
        Err(error) if !is_connection_lost(&error) => {
            tracing::debug!(%error, "sql server refused a session setting");
            Ok(())
        }
        done => done,
    }
}

/// What became of the changes after the server had accepted a COMMIT.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Ended {
    Saved,
    RolledBack,
    /// The caller must not use the connection again.
    Unknown,
}

/// COMMIT, and `Ok` only when nothing is left open. After an error the caller
/// must not use the connection again.
pub(crate) async fn commit(client: &mut TdsClient) -> StudioResult<()> {
    execute_batch_on_client(client, "COMMIT TRANSACTION").await?;
    after_commit(client).await.saved()
}

/// [`commit`] for edited rows. The error says whether they may be saved.
pub(crate) async fn commit_edit(client: &mut TdsClient) -> StudioResult<()> {
    let Err(error) = execute_batch_on_client(client, "COMMIT TRANSACTION").await else {
        return after_commit(client).await.saved();
    };
    // Only the server's own errors begin like this. One that ends the
    // connection as well can stand in for a missing answer.
    let refused = matches!(
        &error,
        StudioError::QueryExecution(text) if text.starts_with("Token error: ")
    );
    if refused && open_transactions(client).await.is_some() {
        return Err(error);
    }
    Err(crate::query::commit_failed(error, ConnectionKind::Tds))
}

impl Ended {
    pub(crate) fn saved(self) -> StudioResult<()> {
        let (key, text) = match self {
            Ended::Saved => return Ok(()),
            Ended::RolledBack => (
                NOT_SAVED,
                "The changes were not saved: the server kept the transaction open after the commit, so SQLly rolled it back.",
            ),
            Ended::Unknown => (
                "services.query.errors.commit_not_confirmed",
                "SQLly could not confirm whether the changes were saved. Check the data before you repeat them.",
            ),
        };
        Err(StudioError::QueryExecutionMessage(DisplayMessage::new(
            key, text,
        )))
    }
}

/// Whether [`commit`] failed and the changes are known to be rolled back.
pub(crate) fn is_not_saved(error: &StudioError) -> bool {
    error.message().key() == Some(NOT_SAVED)
}

pub(crate) async fn after_commit(client: &mut TdsClient) -> Ended {
    if !client.transaction_open() {
        return Ended::Saved;
    }
    // Asked as well, in case a service does not report the end.
    match open_transactions(client).await {
        Some(0) => return Ended::Saved,
        Some(_) => {}
        None => return Ended::Unknown,
    }
    let rolled_back = execute_batch_on_client(client, ROLL_BACK).await;
    if rolled_back.is_ok() && open_transactions(client).await == Some(0) {
        Ended::RolledBack
    } else {
        Ended::Unknown
    }
}

async fn open_transactions(client: &mut TdsClient) -> Option<i64> {
    let sets = query_rows_on_client(client, "SELECT @@TRANCOUNT", &[])
        .await
        .ok()?;
    match sets.first()?.rows.first()?.first()? {
        CellValue::I64(count) => Some(*count),
        _ => None,
    }
}

#[cfg(test)]
#[path = "own_tds_tests.rs"]
mod tests;
