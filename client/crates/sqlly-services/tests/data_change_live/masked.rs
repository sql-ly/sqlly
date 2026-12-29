//! A masked value that a statement copies into another column must not turn up
//! in anything a person or a file gets, on the servers whose syntax for it
//! only they accept.

use super::*;
use sqlly_core::{MaskRule, RuleScope};
use sqlly_services::masking::MaskingRules;

const PLANTED: &str = "planted-secret";

async fn copies(db: DatabaseType, prefix: &str, admin: &str, database: &str, extra: &[&str]) {
    let Some(mut live) = open(db, prefix, admin, database).await else {
        return;
    };
    live.sql(&format!(
        "CREATE TABLE people (id int PRIMARY KEY, email varchar(50));; \
         INSERT INTO people VALUES (1, '{PLANTED}');; \
         CREATE TABLE customers (id int PRIMARY KEY, note varchar(500), password varchar(50));; \
         INSERT INTO customers VALUES (1, 'old note', '{PLANTED}')"
    ))
    .await;
    live.profile.masking.include = vec![MaskRule {
        pattern: "people.email".into(),
        scope: RuleScope::TableDotColumn,
    }];
    let masks = Masks::new(MaskingRules::default(), &live.profile);
    let shared = [
        "UPDATE customers SET note = (SELECT p.email FROM people p WHERE p.id = customers.id) WHERE id = 1",
        "UPDATE customers SET note = upper(password) WHERE id = 1",
    ];
    let mut wrong = Vec::new();
    for sql in shared.iter().chain(extra) {
        let mut clean = |what: &str, text: String| {
            if text.to_lowercase().contains(PLANTED) {
                wrong.push(format!("{sql}: {what}: {text}"));
            }
        };
        let found = masks.preview(&live.profile, sql).await.unwrap();
        clean("preview", format!("{:?}", found.effect));
        assert!(found.effect.hidden.contains(&"note".to_string()), "{sql}");
        let request = live.request(&found, false);
        clean("request", request.to_json().unwrap());

        let mut open = live.request(&live.preview(sql).await.unwrap(), false).body;
        assert!(
            format!("{:?}", open.effect)
                .to_lowercase()
                .contains(PLANTED)
        );
        masks.cover(&mut open);
        clean("opened request", format!("{open:?}"));

        let report = live.run(&request).await.unwrap();
        assert_eq!(report.outcome, RunOutcome::Committed, "{sql}");
        clean("history", format!("{:?}", live.store.runs().unwrap()));
        let images = live.store.images(report.run).unwrap();
        assert!(masks.undo_script(&images).is_err(), "{sql}");
        let undo = masks.undo_preview(&live.profile, &images).await.unwrap();
        clean("undo", format!("{:?} {:?}", undo.effect, undo.change));
        let request = live.request(&undo, false);
        clean("undo request", request.to_json().unwrap());
        let report = live.run(&request).await.unwrap();
        assert_eq!(report.outcome, RunOutcome::Committed, "{sql}");
    }

    // The server's own words about a duplicate, with a value made to end early.
    live.sql(
        "CREATE TABLE logins (id int PRIMARY KEY, phone varchar(50) UNIQUE);; \
         INSERT INTO logins VALUES (1, '(555) 1, 078-05-1120'), (2, 'x');; \
         CREATE TABLE phones (id int PRIMARY KEY, phone varchar(50));; \
         INSERT INTO phones SELECT id, phone FROM logins",
    )
    .await;
    let sql = "UPDATE logins SET phone = (SELECT phone FROM phones WHERE id = 1) WHERE id = 2";
    {
        let found = masks.preview(&live.profile, sql).await.unwrap();
        let context = RunContext {
            store: &live.store,
            people: &live.people,
            me: Some(&live.ada),
            require_second_person: false,
            ran_by: "Ada".into(),
            undo_copy: UndoCopy::Encrypted,
            restore_from: None,
            masks: masks.clone(),
            cancel: Default::default(),
        };
        let report = run(&live.profile, &live.request(&found, false), context).await;
        let RunOutcome::RolledBack(error) = report.unwrap().outcome else {
            panic!("a duplicate was accepted");
        };
        let shown = format!("{error:?} {:?}", live.store.runs().unwrap());
        // PostgreSQL's message names the constraint and leaves the value out.
        let masked = db == DatabaseType::Postgres || shown.contains("[masked]");
        if shown.contains("1120") || !masked {
            wrong.push(format!("error: {shown}"));
        }
    }
    close(live).await;
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[tokio::test]
#[ignore = "needs the disposable servers"]
async fn pg_masked_copies() {
    let extra = [
        "UPDATE customers SET note = row_to_json(customers)::text WHERE id = 1",
        "UPDATE customers SET note = customers::text WHERE id = 1",
        "UPDATE customers c SET note = to_jsonb(c.*)::text WHERE id = 1",
    ];
    let database = "safe_data_changes_pg_masked";
    copies(DatabaseType::Postgres, "PG", "postgres", database, &extra).await;
}

#[tokio::test]
#[ignore = "needs the disposable servers"]
async fn mssql_masked_copies() {
    let extra = ["UPDATE customers SET note = (SELECT customers.* FOR JSON PATH) WHERE id = 1"];
    let database = "safe_data_changes_mssql_masked";
    copies(DatabaseType::SqlServer, "MSSQL", "master", database, &extra).await;
}

#[tokio::test]
#[ignore = "needs the disposable servers"]
async fn mysql_masked_copies() {
    let database = "safe_data_changes_mysql_masked";
    copies(DatabaseType::MySql, "MYSQL", "mysql", database, &[]).await;
}
