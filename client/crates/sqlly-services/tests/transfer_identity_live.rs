//! Data Transfer into a SQL Server table with an identity column, against a
//! real server. Skips silently without a `.sqlly-local-sql.json` file or
//! `SQLLY_SQL_*` variables. It writes only to a temporary table.

use sqlly_core::SqlParam;
use sqlly_services::transfer::sink::{TransferSink, open_sink};
use sqlly_testkit::LiveSqlConfig;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn identity_values_are_kept() {
    let Some(config) = LiveSqlConfig::load() else {
        eprintln!("skipping: no live SQL Server is configured");
        return;
    };
    let mut sink = open_sink(&config.to_profile("transfer-identity"))
        .await
        .expect("open");
    let table = format!("##sqlly_identity_{}", std::process::id());
    let create =
        format!("CREATE TABLE {table} (id int IDENTITY(1,1) PRIMARY KEY, name nvarchar(20))");
    sink.execute(&create, &[]).await.expect("create");
    sink.begin().await.expect("begin");
    sink.execute(&format!("SET IDENTITY_INSERT {table} ON"), &[])
        .await
        .expect("identity on");
    let row = [SqlParam::I64(42), SqlParam::String("Ada".into())];
    let insert = format!("INSERT INTO {table} (id, name) VALUES (@P1, @P2)");
    let written = sink.execute(&insert, &row).await.expect("insert");
    assert_eq!(written, 1);
    sink.execute(&format!("SET IDENTITY_INSERT {table} OFF"), &[])
        .await
        .expect("identity off");
    sink.commit().await.expect("commit");
    let check = format!(
        "IF NOT EXISTS (SELECT 1 FROM {table} WHERE id = 42 AND name = N'Ada') \
         THROW 50000, 'the row is missing', 1;"
    );
    sink.execute(&check, &[]).await.expect("the row is there");
    sink.execute(&format!("DROP TABLE {table}"), &[])
        .await
        .expect("drop");
}
