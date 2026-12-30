//! What a run does about the transaction it leaves open.

use sqlly_core::{ConnectionProfile, EventBus, EventPayload};

use super::client::TdsClient;
use super::execute::{
    ExecuteOutcome, execute_on_client, execute_on_client_in_transaction,
    execute_on_client_keep_transaction,
};
use super::test_server::connected;

const NOTE: &str = "Rolled back a transaction that this run left open. \
                    To commit in a later run, use manual commit mode.";

fn profile() -> ConnectionProfile {
    let mut profile = ConnectionProfile::sql_login(
        "t",
        "127.0.0.1",
        "sa",
        sqlly_core::SecretRef {
            provider: sqlly_core::SecretProvider::InMemory,
            key: "pw".into(),
        },
    );
    profile.auto_wrap_rollback = false;
    profile
}

/// Runs `sql` in automatic mode; how it ended and what Messages says.
async fn run(client: &mut TdsClient, sql: &str) -> (ExecuteOutcome, Vec<String>) {
    let events = EventBus::new(1024);
    let mut seen = events.subscribe();
    let outcome = execute_on_client(client, &profile(), sql, &events, None)
        .await
        .expect("runs");
    (outcome, messages(&mut seen))
}

/// The same when nobody takes the rows.
async fn without_reader(client: &mut TdsClient, sql: &str) -> (ExecuteOutcome, Vec<String>) {
    let events = EventBus::new(1024);
    let mut seen = events.subscribe();
    let (rows, reader) = sqlly_core::row_channel(1);
    drop(reader);
    let outcome = execute_on_client(client, &profile(), sql, &events, Some(&rows))
        .await
        .expect("runs");
    (outcome, messages(&mut seen))
}

fn messages(seen: &mut sqlly_core::EventSubscription) -> Vec<String> {
    let mut messages = Vec::new();
    while let Ok(event) = seen.try_recv() {
        if let EventPayload::Message { text, .. } = event.payload
            && !text.ends_with("affected)")
        {
            messages.push(text);
        }
    }
    messages
}

#[tokio::test]
async fn a_transaction_left_open_is_rolled_back_however_it_began() {
    for sql in [
        "BEGIN TRAN; UPDATE t SET x = 1",
        "BEGIN\nTRAN; UPDATE t SET x = 1",
        "BEGIN  TRANSACTION; UPDATE t SET x = 1",
        "EXEC dbo.leaves_open",
        "SET IMPLICIT_TRANSACTIONS ON; UPDATE t SET x = 1",
        "SET IMPLICIT_TRANSACTIONS ON\nGO\nUPDATE t SET x = 1",
    ] {
        let (mut client, seen) = connected().await;
        let (outcome, messages) = run(&mut client, sql).await;
        assert_eq!(messages, [NOTE], "{sql}");
        assert_eq!(seen.lock().unwrap().rolled_back, 1, "{sql}");
        assert!(!client.transaction_open(), "{sql}");
        // The next run is on the same connection, with its temporary tables.
        assert_eq!(
            run(&mut client, "SELECT x FROM t").await.1,
            [""; 0],
            "{sql}"
        );
        // Not an error: a script file or an agent would read it as one.
        assert!(
            !outcome.had_error && !outcome.should_discard_client(),
            "{sql}"
        );
    }
}

#[tokio::test]
async fn a_setting_of_an_earlier_run_counts_for_the_later_ones() {
    let (mut client, seen) = connected().await;
    let (_, messages) = run(&mut client, "SET IMPLICIT_TRANSACTIONS ON").await;
    assert!(messages.is_empty(), "nothing is open yet: {messages:?}");
    for rolled_back in 1..=2 {
        let (_, messages) = run(&mut client, "UPDATE t SET x = 1").await;
        assert_eq!(messages, [NOTE]);
        assert_eq!(seen.lock().unwrap().rolled_back, rolled_back);
    }
    // A query has nothing to lose, so nothing is said.
    let (_, messages) = run(&mut client, "SELECT x FROM t").await;
    assert!(messages.is_empty(), "{messages:?}");
    assert!(!client.transaction_open());
    let (_, messages) = run(&mut client, "UPDATE t SET x = 1; COMMIT").await;
    assert!(messages.is_empty(), "{messages:?}");
    assert_eq!(seen.lock().unwrap().committed, 1);
}

#[tokio::test]
async fn a_script_may_commit_after_the_next_go() {
    for begin in ["BEGIN TRAN", "BEGIN\nTRAN"] {
        let (mut client, seen) = connected().await;
        let sql = format!("{begin}\nGO\nUPDATE t SET x = 1\nGO\nCOMMIT");
        let (_, messages) = run(&mut client, &sql).await;
        assert!(messages.is_empty(), "{messages:?}");
        let seen = seen.lock().unwrap();
        assert_eq!((seen.committed, seen.rolled_back), (1, 0), "{begin}");
    }
}

#[tokio::test]
async fn an_ordinary_run_asks_nothing_more() {
    let (mut client, seen) = connected().await;
    for sql in ["UPDATE t SET x = 1", "SELECT x FROM t"] {
        let (_, messages) = run(&mut client, sql).await;
        assert!(messages.is_empty(), "{messages:?}");
    }
    assert_eq!(
        seen.lock().unwrap().texts,
        ["UPDATE t SET x = 1", "SELECT x FROM t"]
    );
}

#[tokio::test]
async fn a_session_that_is_held_keeps_its_transaction() {
    let events = EventBus::new(1024);
    let _open = events.subscribe();
    // A script file, run statement by statement.
    let (mut client, seen) = connected().await;
    for sql in ["BEGIN\nTRAN", "UPDATE t SET x = 1", "COMMIT"] {
        execute_on_client_keep_transaction(&mut client, &profile(), sql, &events, None)
            .await
            .expect("runs");
    }
    assert_eq!(seen.lock().unwrap().committed, 1);
    assert_eq!(seen.lock().unwrap().rolled_back, 0);
    // A tab in manual commit mode.
    let (mut client, seen) = connected().await;
    execute_on_client_keep_transaction(&mut client, &profile(), "BEGIN TRAN", &events, None)
        .await
        .expect("begins");
    let sql = "UPDATE t SET x = 1";
    execute_on_client_in_transaction(&mut client, &profile(), sql, &events, None)
        .await
        .expect("runs");
    assert!(client.transaction_open());
    assert_eq!(seen.lock().unwrap().rolled_back, 0);
}

/// Nobody takes the rows any more, so the rest of the answer is still unread
/// when the run ends.
#[tokio::test]
async fn a_transaction_begun_after_the_last_row_taken_is_not_missed() {
    let (mut client, seen) = connected().await;
    let sql = "SELECT x FROM t; BEGIN\nTRAN; UPDATE t SET x = 1";
    let (outcome, said) = without_reader(&mut client, sql).await;
    assert_eq!(said, [NOTE]);
    assert_eq!(seen.lock().unwrap().rolled_back, 1);
    assert!(!client.transaction_open() && !outcome.should_discard_client());
    // The rest of this one never comes.
    let (mut client, _) = connected().await;
    tokio::time::pause();
    let (outcome, said) = without_reader(&mut client, "UPDATE t SET x = 1; ENDLESS").await;
    assert!(outcome.should_discard_client());
    assert!(!outcome.had_error);
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains("closed the connection"), "{said:?}");
}

#[tokio::test]
async fn a_query_cut_short_asks_nothing_and_keeps_its_connection() {
    // Neither would ever be read to its end.
    for sql in [
        "SELECT x FROM endless",
        "SELECT x FROM t; SELECT x FROM endless",
    ] {
        let (mut client, seen) = connected().await;
        let (outcome, said) = without_reader(&mut client, sql).await;
        assert!(
            !outcome.should_discard_client() && said.is_empty(),
            "{said:?}"
        );
        assert_eq!(seen.lock().unwrap().texts, [sql]);
    }
    // With implicit transactions the query has begun one.
    let (mut client, seen) = connected().await;
    run(&mut client, "SET IMPLICIT_TRANSACTIONS ON").await;
    let (outcome, said) = without_reader(&mut client, "SELECT x FROM t").await;
    assert!(
        !outcome.should_discard_client() && said.is_empty(),
        "{said:?}"
    );
    assert_eq!(seen.lock().unwrap().rolled_back, 1);
}

#[tokio::test]
async fn a_connection_that_cannot_be_cleaned_is_closed_and_the_run_says_so() {
    let (mut client, seen) = connected().await;
    seen.lock().unwrap().keeps_open = true;
    let (outcome, messages) = run(&mut client, "BEGIN TRAN; UPDATE t SET x = 1").await;
    assert!(outcome.should_discard_client() && !outcome.had_error);
    assert_eq!(messages.len(), 1, "{messages:?}");
    assert!(
        messages[0].contains("closed the connection"),
        "{messages:?}"
    );
}
