//! Regression for vscode-mssql #23022
//! (https://github.com/microsoft/vscode-mssql/issues/23022).
//!
//! `VECTOR_SEARCH(TABLE = dbo.X AS t, COLUMN = …, SIMILAR_TO = …, METRIC = …)
//! AS r` is a table source in SQL Server 2025. The searched table's columns
//! are read through the inner alias `t`, and the result's `distance` column
//! through the outer alias `r`. Live-catalog completion read the call as a
//! table named `VECTOR_SEARCH` and offered nothing after either alias.

use sqlly_core::ObjectKind;
use sqlly_intel::intellisense::{CompletionCatalog, CompletionObject, complete};

fn catalog() -> CompletionCatalog {
    CompletionCatalog {
        databases: Vec::new(),
        schemas: vec!["dbo".to_string()],
        objects: vec![CompletionObject {
            database: None,
            schema: Some("dbo".to_string()),
            name: "Articles".to_string(),
            kind: ObjectKind::Table,
            columns: vec![
                "Id".to_string(),
                "Title".to_string(),
                "Embedding".to_string(),
            ],
            parameters: Vec::new(),
            foreign_keys: Vec::new(),
        }],
        filesystem_schemas: Vec::new(),
        snippets: Vec::new(),
    }
}

const SOURCE: &str = " FROM VECTOR_SEARCH(TABLE = dbo.Articles AS t, COLUMN = Embedding, \
                      SIMILAR_TO = @qv, METRIC = 'cosine') AS r ORDER BY r.distance";

fn labels_after(head: &str) -> Vec<String> {
    let sql = format!("{head}{SOURCE}");
    complete(&sql, head.len(), &catalog())
        .into_iter()
        .map(|i| i.label)
        .collect()
}

#[test]
fn inner_alias_dot_lists_the_searched_table_columns() {
    let got = labels_after("SELECT TOP (10) WITH APPROXIMATE t.");
    for want in ["t.Id", "t.Title", "t.Embedding"] {
        assert!(got.iter().any(|l| l == want), "missing {want}, got {got:?}");
    }
    assert!(!got.iter().any(|l| l == "t.distance"), "got {got:?}");
}

#[test]
fn result_alias_dot_lists_distance() {
    let got = labels_after("SELECT TOP (10) WITH APPROXIMATE r.");
    assert!(got.iter().any(|l| l == "r.distance"), "got {got:?}");
    assert!(!got.iter().any(|l| l == "r.Title"), "got {got:?}");
}

#[test]
fn select_list_offers_both_aliases() {
    for head in [
        "SELECT ",
        "SELECT t.Id, ",
        "SELECT TOP (10) WITH APPROXIMATE t.Id, ",
    ] {
        let got = labels_after(head);
        for want in ["t.Title", "r.distance"] {
            assert!(
                got.iter().any(|l| l == want),
                "{head:?}: missing {want}, got {got:?}"
            );
        }
    }
}
