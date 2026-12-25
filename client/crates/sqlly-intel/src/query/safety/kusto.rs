//! KQL text for Azure Data Explorer / Fabric KQL databases: which statements
//! are reads, which are control operations and which change the cluster.
//!
//! Kusto is not SQL, so neither the SQL security lexer nor the rollback wrap
//! applies. Tabular queries only read. Management commands (statements whose
//! first token is `.`) are judged by their verb: `.show` reads, `.cancel`
//! is a control operation, and everything else (`.create`, `.alter`,
//! `.drop`, `.set`, `.append`, `.ingest`, `.delete`, `.purge`, `.rename`,
//! `.move`, `.replace`, `.merge`, `.execute`, `.clear`, `.enable`,
//! `.disable`, `.export`, unknown verbs, …) is treated as a write. A few
//! query plugins reach another database with arbitrary text (`sql_request`
//! and its kin) and are treated as writes too, because the remote statement
//! can change data there.

use sqlly_core::{ConnectionProfile, StudioError, StudioResult};
use sqlly_lang::kql::lexer::{TokenKind, lex};
use sqlly_lang::kql::pipeline::{StatementKind, parse_script};

/// How a KQL statement treats the cluster.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KustoAccess {
    /// A tabular query or a `.show` command.
    Read,
    /// `.cancel query` and similar operational controls: they change no
    /// data or schema but are not reads either.
    Control,
    /// Anything that creates, changes, ingests, deletes or exports.
    Write,
}

/// Management-command verbs that only read.
const READ_VERBS: &[&str] = &["show"];
/// Management-command verbs that control running operations.
const CONTROL_VERBS: &[&str] = &["cancel"];
/// Verbs whose command changes the database's object set, so the explorer
/// and completion catalog are stale after it runs.
const SCHEMA_VERBS: &[&str] = &[
    "create",
    "create-or-alter",
    "create-merge",
    "alter",
    "alter-merge",
    "drop",
    "rename",
    "set",
    "set-or-append",
    "set-or-replace",
    "execute",
    "undo",
];
/// Query plugins that send arbitrary text to another database.
const REMOTE_PLUGINS: &[&str] = &[
    "sql_request",
    "mysql_request",
    "postgresql_request",
    "cosmosdb_sql_request",
    "http_request",
    "http_request_post",
    "azure_digital_twins_query_request",
];

/// One statement the classifier flagged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KustoStatementAccess {
    /// 1-based line the statement starts on.
    pub line: usize,
    /// The command as written (`.drop`, `.set-or-append`), or the plugin
    /// name for a remote plugin.
    pub name: String,
    pub access: KustoAccess,
    /// Byte range of the statement.
    pub start: usize,
    pub end: usize,
}

/// The verb of a management command: the hyphenated word after the leading
/// dot, lower-cased (`.create-or-alter function` → `create-or-alter`).
pub fn command_verb(statement: &str) -> Option<String> {
    let trimmed = strip_leading_trivia(statement);
    let rest = trimmed.strip_prefix('.')?;
    let verb: String = rest
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    (!verb.is_empty()).then(|| verb.to_ascii_lowercase())
}

fn strip_leading_trivia(text: &str) -> &str {
    let tokens = lex(text);
    match tokens.iter().find(|t| !t.kind.is_trivia()) {
        Some(t) => &text[t.start..],
        None => "",
    }
}

/// Classify a management-command verb.
pub fn verb_access(verb: &str) -> KustoAccess {
    if READ_VERBS.contains(&verb) {
        KustoAccess::Read
    } else if CONTROL_VERBS.contains(&verb) {
        KustoAccess::Control
    } else {
        KustoAccess::Write
    }
}

/// Every statement in `text` that is not a plain read, in order.
///
/// The text is judged in the form the cluster receives it: `-- sqlly`
/// directive lines are comments and invisible characters outside strings
/// are blanks (`sqlly_lang::kql::directives::normalize`, byte-length
/// preserving, so the reported ranges still index the caller's text).
pub fn non_read_statements(text: &str) -> Vec<KustoStatementAccess> {
    let text = &*sqlly_lang::kql::directives::normalize(text);
    let script = parse_script(text);
    let mut out = Vec::new();
    // Statements come in order, so lines are counted on from the last one.
    let (mut line, mut counted) = (1, 0);
    for statement in &script.statements {
        let body = statement.text(text);
        line += text[counted..statement.start].matches('\n').count();
        counted = statement.start;
        if statement.kind == StatementKind::Command {
            let verb = command_verb(body).unwrap_or_default();
            let access = verb_access(&verb);
            if access != KustoAccess::Read {
                out.push(KustoStatementAccess {
                    line,
                    name: format!(".{verb}"),
                    access,
                    start: statement.start,
                    end: statement.end,
                });
            }
            continue;
        }
        if let Some(plugin) = remote_plugin(body) {
            out.push(KustoStatementAccess {
                line,
                name: plugin,
                access: KustoAccess::Write,
                start: statement.start,
                end: statement.end,
            });
        }
    }
    out
}

/// The first remote-database plugin a tabular statement evaluates.
fn remote_plugin(statement: &str) -> Option<String> {
    let tokens = lex(statement);
    let mut after_evaluate = false;
    for token in tokens.iter().filter(|t| !t.kind.is_trivia()) {
        if token.kind != TokenKind::Ident {
            continue;
        }
        let word = token.text(statement).to_ascii_lowercase();
        if word == "evaluate" {
            after_evaluate = true;
            continue;
        }
        // Plugin hints (`evaluate hint.distribution = per_node sql_request(…)`)
        // sit between `evaluate` and the plugin name.
        if after_evaluate && REMOTE_PLUGINS.contains(&word.as_str()) {
            return Some(word);
        }
    }
    None
}

/// The first statement that is not a read, or `None` when the text only
/// reads. Control operations count: a read-only session refuses them too.
pub fn first_non_read(text: &str) -> Option<KustoStatementAccess> {
    non_read_statements(text).into_iter().next()
}

/// True when any statement writes (control operations excluded).
pub fn has_write(text: &str) -> bool {
    non_read_statements(text)
        .iter()
        .any(|s| s.access == KustoAccess::Write)
}

/// Whether running `text` can change the database's object set (tables,
/// functions, views), so the explorer should reload.
pub fn changes_schema(text: &str) -> bool {
    let text = &*sqlly_lang::kql::directives::normalize(text);
    parse_script(text).statements.iter().any(|s| {
        s.kind == StatementKind::Command
            && command_verb(s.text(text)).is_some_and(|verb| {
                SCHEMA_VERBS.contains(&verb.as_str())
                    || verb.starts_with("create")
                    || verb.starts_with("alter")
                    || verb.starts_with("drop")
            })
    })
}

/// The connection policy for a Kusto profile. The SELECT-only lock and the
/// read-only enforcement both mean "queries and `.show` commands only"; the
/// rollback wrap is refused for anything that writes, because Kusto has no
/// transactions to roll back. Checked before anything is sent.
pub fn apply_kusto_policy(profile: &ConnectionProfile, text: &str) -> StudioResult<()> {
    if text.trim().is_empty() {
        return Err(StudioError::InvalidInput("Empty query".to_string()));
    }
    if (profile.block_all_but_select || profile.enforce_read_only)
        && let Some(found) = first_non_read(text)
    {
        let prefix = if profile.enforce_read_only && !profile.block_all_but_select {
            super::read_only::READ_ONLY_REFUSAL_PREFIX.to_string()
        } else {
            "connection policy allows read-only commands only".to_string()
        };
        return Err(StudioError::PermissionDenied(format!(
            "{prefix}; line {}: {} {}",
            found.line,
            found.name,
            match found.access {
                KustoAccess::Control => "controls running operations on the cluster",
                _ => "changes the cluster or its data",
            }
        )));
    }
    if profile.auto_wrap_rollback && !profile.enforce_read_only && has_write(text) {
        return Err(StudioError::PermissionDenied(
            "connection policy wraps execution in a rolled-back transaction, but Kusto has \
             no transactions to roll back — changes could not be undone. Disable the rollback \
             wrap for this connection to run it."
                .to_string(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::{DatabaseType, SecretProvider, SecretRef};

    fn profile() -> ConnectionProfile {
        let mut p = ConnectionProfile::sql_login(
            "adx",
            "https://help.kusto.windows.net",
            "",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: "k".into(),
            },
        );
        p.database_type = DatabaseType::Kusto;
        p
    }

    #[test]
    fn queries_and_show_commands_read() {
        for text in [
            "StormEvents | take 10",
            "let x = 1;\nStormEvents | where State == '.drop' | take x",
            ".show tables",
            "  // comment\n.show table StormEvents cslschema",
            ".show databases | where DatabaseName has 'x'",
            "print '.create table T (a:int)'",
        ] {
            assert!(first_non_read(text).is_none(), "{text}");
        }
    }

    #[test]
    fn mutating_commands_are_writes() {
        for (text, verb) in [
            (".create table T (a:int)", ".create"),
            (".create-or-alter function F() { T }", ".create-or-alter"),
            (".alter table T (a:int)", ".alter"),
            (".drop table T", ".drop"),
            (".set T <| print 1", ".set"),
            (".set-or-append T <| print 1", ".set-or-append"),
            (".append T <| print 1", ".append"),
            (".ingest into table T ('https://x')", ".ingest"),
            (".delete table T records <| T | take 1", ".delete"),
            (".purge table T records in database D <| where 1", ".purge"),
            (".rename table A to B", ".rename"),
            (".move extents all from table A to table B", ".move"),
            (".replace extents in table T <| { }", ".replace"),
            (".merge table T", ".merge"),
            (
                ".execute database script <| .create table T (a:int)",
                ".execute",
            ),
            (".clear table T data", ".clear"),
            (".enable plugin python", ".enable"),
            (".disable plugin python", ".disable"),
            (".export to csv (h@'https://x') <| T", ".export"),
            (".frobnicate", ".frobnicate"),
        ] {
            let found = first_non_read(text).unwrap_or_else(|| panic!("{text}"));
            assert_eq!(found.name, verb);
            assert_eq!(found.access, KustoAccess::Write, "{text}");
            assert!(has_write(text));
        }
    }

    #[test]
    fn directive_lines_do_not_hide_a_command() {
        for text in [
            "-- sqlly grid: lock\n.drop table T",
            "  -- SQLLY grid: lock\n\n.drop table T",
            "-- sqlly grid: lock\n-- sqlly format: off\n// note\n.drop table T",
        ] {
            let found = first_non_read(text).unwrap_or_else(|| panic!("{text}"));
            assert_eq!(found.name, ".drop", "{text}");
            assert_eq!(found.access, KustoAccess::Write, "{text}");
            assert_eq!(&text[found.start..found.start + 5], ".drop", "{text}");
        }
        assert!(first_non_read("-- sqlly grid: lock\n.show tables").is_none());
        assert!(first_non_read("-- sqlly grid: lock\nT | take 1").is_none());
    }

    #[test]
    fn invisible_leading_characters_do_not_hide_a_command() {
        for text in [
            "\u{feff}.drop table T",
            "\u{200b}.drop table T",
            "\u{feff}\u{200b} \n.drop table T",
            "T | take 1;\n\u{200b}.drop table T",
        ] {
            let found = first_non_read(text).unwrap_or_else(|| panic!("{text:?}"));
            assert_eq!(found.name, ".drop", "{text:?}");
        }
        let mut p = profile();
        p.enforce_read_only = true;
        assert!(apply_kusto_policy(&p, "-- sqlly grid: lock\n.drop table T").is_err());
        assert!(apply_kusto_policy(&p, "\u{feff}.drop table T").is_err());
    }

    #[test]
    fn evasions_the_lexer_already_handles_stay_handled() {
        for text in [
            "// c\n  // x\n .DROP table T",
            ". drop table T",
            "let x = 1;\n.drop table T",
            "T | take 1;\n.drop table T",
            "print 1\n;\n\t.Drop table T",
        ] {
            assert!(first_non_read(text).is_some(), "{text}");
        }
    }

    #[test]
    fn cancel_is_a_control_operation() {
        let found = first_non_read(".cancel query \"abc\"").unwrap();
        assert_eq!(found.access, KustoAccess::Control);
        assert!(!has_write(".cancel query \"abc\""));
    }

    #[test]
    fn remote_plugins_are_writes() {
        let text = "evaluate sql_request('Server=tcp:x', 'DELETE FROM t')";
        let found = first_non_read(text).unwrap();
        assert_eq!(found.name, "sql_request");
        assert!(first_non_read("T | where Name == 'sql_request'").is_none());
    }

    #[test]
    fn line_numbers_point_at_the_statement() {
        let found = first_non_read("// header\n\n.drop table T").unwrap();
        assert_eq!(found.line, 3);
    }

    #[test]
    fn schema_changes_are_detected() {
        assert!(changes_schema(".create table T (a:int)"));
        assert!(changes_schema(".drop function F"));
        assert!(changes_schema(
            ".create-or-alter materialized-view V on table T { T }"
        ));
        assert!(!changes_schema(".show tables"));
        assert!(!changes_schema("T | take 1"));
        assert!(!changes_schema(".append T <| print 1"));
        assert!(changes_schema(".undo drop table T"));
        assert!(changes_schema(
            "-- sqlly grid: lock\n.create table T (a:int)"
        ));
    }

    #[test]
    fn read_only_profiles_refuse_writes_before_sending() {
        let mut p = profile();
        p.enforce_read_only = true;
        assert!(apply_kusto_policy(&p, ".show tables").is_ok());
        assert!(apply_kusto_policy(&p, "T | count").is_ok());
        let err = apply_kusto_policy(&p, ".drop table T")
            .unwrap_err()
            .to_string();
        assert!(err.contains(".drop"), "{err}");
        assert!(apply_kusto_policy(&p, ".cancel query 'x'").is_err());

        let mut p = profile();
        p.block_all_but_select = true;
        assert!(apply_kusto_policy(&p, ".ingest into table T ('x')").is_err());

        let mut p = profile();
        p.auto_wrap_rollback = true;
        assert!(apply_kusto_policy(&p, "T | take 1").is_ok());
        assert!(apply_kusto_policy(&p, ".append T <| print 1").is_err());

        assert!(apply_kusto_policy(&profile(), ".drop table T").is_ok());
        assert!(apply_kusto_policy(&profile(), "  ").is_err());
    }
}
