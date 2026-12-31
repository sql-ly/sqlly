//! Update policies: a query that runs on every load of one table and writes
//! its result to another.
//!
//! <https://learn.microsoft.com/kusto/management/update-policy>

use serde_json::{Value, json};
use sqlly_lang::kql::lexer::TokenKind;

use super::{body, calls, code, incomplete};
use crate::text::{entity, string_literal};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UpdatePolicy {
    pub source: String,
    pub target: String,
    pub query: String,
    /// A failure of the query also fails the load into the source.
    pub transactional: bool,
    /// Give the target's data the tags and creation time of the source's.
    pub propagate: bool,
    pub enabled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PolicyIssue {
    MissingSource,
    MissingTarget,
    /// Loading the target would run the policy again.
    SameTable,
    Incomplete,
    /// The query never reads the source, so it runs whole on every load.
    SourceNotUsed,
    /// `cluster()`, `database()`, `externaldata` and callouts fail in a policy.
    Forbidden(String),
    /// `take` or `limit` would keep a few rows of every load.
    LimitsRows,
}

impl UpdatePolicy {
    pub fn issues(&self) -> Vec<PolicyIssue> {
        let mut out = Vec::new();
        let (source, target) = (self.source.trim(), self.target.trim());
        if source.is_empty() {
            out.push(PolicyIssue::MissingSource);
        }
        if target.is_empty() {
            out.push(PolicyIssue::MissingTarget);
        }
        if !source.is_empty() && source == target {
            out.push(PolicyIssue::SameTable);
        }
        if incomplete(&self.query) {
            out.push(PolicyIssue::Incomplete);
            return out;
        }
        let tokens = code(&self.query);
        let quoted = [string_literal(source), format!("\"{source}\"")];
        let used = tokens.iter().any(|(token, text)| match token.kind {
            TokenKind::Ident => *text == source,
            TokenKind::String => quoted.iter().any(|q| q == text),
            _ => false,
        });
        // A stored function may read the source where this cannot see it.
        let calls_function = tokens.len() >= 3
            && tokens[0].0.kind == TokenKind::Ident
            && tokens[1].0.kind == TokenKind::LParen;
        if !source.is_empty() && !used && !calls_function {
            out.push(PolicyIssue::SourceNotUsed);
        }
        let forbidden = [
            "cluster",
            "database",
            "externaldata",
            "http_request",
            "http_request_post",
            "sql_request",
            "mysql_request",
            "postgresql_request",
            "cosmosdb_sql_request",
        ];
        if let Some(function) = calls(&self.query, &forbidden) {
            out.push(PolicyIssue::Forbidden(function.to_string()));
        }
        let operators = super::operators(&self.query);
        if operators.iter().any(|o| o == "take" || o == "limit") {
            out.push(PolicyIssue::LimitsRows);
        }
        out
    }

    fn json(&self) -> Value {
        json!({
            "IsEnabled": self.enabled,
            "Source": self.source.trim(),
            "Query": body(&self.query),
            "IsTransactional": self.transactional,
            "PropagateIngestionProperties": self.propagate,
        })
    }

    /// Add this policy beside the target's others.
    pub fn add_command(&self) -> String {
        format!(
            ".alter-merge table {} policy update {}",
            entity(self.target.trim()),
            string_literal(&json!([self.json()]).to_string())
        )
    }

    pub fn show_command(&self) -> String {
        format!(".show table {} policy update", entity(self.target.trim()))
    }

    /// The policy's query over a few rows of the source, which is how the
    /// service runs it: the source's name means the newly loaded rows. A
    /// stored function still reads the whole source, hence the last line.
    /// Kusto refuses a `let` name that starts with two underscores.
    pub fn test_query(&self, rows: u32) -> String {
        let source = entity(self.source.trim());
        format!(
            "let sqlly_rows = materialize({source} | take {rows});\nlet {source} = sqlly_rows;\n{}\n| take 50",
            body(&self.query)
        )
    }

    /// The columns the query makes, without running it over data.
    pub fn schema_query(&self) -> String {
        format!(
            "{}\n| take 0\n| getschema\n| project ColumnOrdinal, ColumnName, ColumnType",
            body(&self.query)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(query: &str) -> UpdatePolicy {
        UpdatePolicy {
            source: "Raw".into(),
            target: "Clean".into(),
            query: query.into(),
            transactional: true,
            propagate: false,
            enabled: true,
        }
    }

    #[test]
    fn a_sound_policy_has_no_issues() {
        for query in [
            "Raw | extend a = 1",
            "['Raw'] | where b == 'cluster(1)'",
            "[\"Raw\"]",
            "ParseRaw()",
        ] {
            assert_eq!(policy(query).issues(), [], "{query}");
        }
    }

    #[test]
    fn mistakes_that_would_block_loads_are_named() {
        assert_eq!(
            policy("Other | take 5").issues(),
            [PolicyIssue::SourceNotUsed, PolicyIssue::LimitsRows]
        );
        assert_eq!(
            policy("Raw | union (database('x').Raw)").issues(),
            [PolicyIssue::Forbidden("database".into())]
        );
        assert_eq!(policy("Raw | where 'x").issues(), [PolicyIssue::Incomplete]);
        let mut same = policy("Raw");
        same.target = "Raw".into();
        assert_eq!(same.issues(), [PolicyIssue::SameTable]);
    }

    #[test]
    fn the_query_survives_two_layers_of_quoting() {
        let query = "Raw | where a == \"it's\" and b matches regex @'\\d+'\n| project a;";
        let policy = policy(query);
        let command = policy.add_command();
        let literal = command
            .strip_prefix(".alter-merge table ['Clean'] policy update ")
            .unwrap();
        // Undo the KQL literal, then the JSON.
        let mut text = String::new();
        let mut chars = literal[1..literal.len() - 1].chars();
        while let Some(c) = chars.next() {
            text.push(if c == '\\' { chars.next().unwrap() } else { c });
        }
        let json: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(json[0]["Query"], body(query));
        assert_eq!(json[0]["IsTransactional"], true);
    }

    #[test]
    fn a_test_run_reads_only_a_few_rows() {
        assert_eq!(
            policy("Raw | count").test_query(100),
            "let sqlly_rows = materialize(['Raw'] | take 100);\nlet ['Raw'] = sqlly_rows;\nRaw | count\n| take 50"
        );
    }
}
