//! Continuous export: a query whose new rows are written to an external
//! table on a schedule. External tables are the only target there is.
//!
//! <https://learn.microsoft.com/kusto/management/data-export/continuous-data-export>

use sqlly_lang::kql::lexer::TokenKind;

use super::{body, code, incomplete, with};
use crate::ingest_plan::commands::duration_literal;
use crate::text::{entity, string_literal};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContinuousExport {
    pub name: String,
    /// The table whose new rows are exported.
    pub fact_table: String,
    pub external_table: String,
    pub query: String,
    /// Such as `1h`.
    pub interval: String,
    /// `system` or an object id; needed when the external table signs in as
    /// the user.
    pub managed_identity: String,
    pub start_disabled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportIssue {
    MissingName,
    MissingFactTable,
    MissingTarget,
    Incomplete,
    BadInterval,
    /// The service's shortest interval is one minute.
    IntervalTooShort,
    /// The query reaches the table in a way the start cursor cannot limit.
    HistoryNotLimited,
}

impl ContinuousExport {
    pub fn issues(&self) -> Vec<ExportIssue> {
        let mut out = Vec::new();
        for (value, issue) in [
            (&self.name, ExportIssue::MissingName),
            (&self.fact_table, ExportIssue::MissingFactTable),
            (&self.external_table, ExportIssue::MissingTarget),
        ] {
            if value.trim().is_empty() {
                out.push(issue);
            }
        }
        if incomplete(&self.query) {
            out.push(ExportIssue::Incomplete);
        }
        match duration_literal(&self.interval) {
            None => out.push(ExportIssue::BadInterval),
            Some((_, duration)) if duration.num_seconds() < 60 => {
                out.push(ExportIssue::IntervalTooShort);
            }
            Some(_) => {}
        }
        out
    }

    pub fn command(&self) -> String {
        let mut properties = Vec::new();
        if let Some((interval, _)) = duration_literal(&self.interval) {
            properties.push(format!("intervalBetweenRuns={interval}"));
        }
        let identity = self.managed_identity.trim();
        if !identity.is_empty() {
            properties.push(format!("managedIdentity={}", string_literal(identity)));
        }
        if self.start_disabled {
            properties.push("isDisabled=true".to_string());
        }
        format!(
            ".create-or-alter continuous-export {}\nover ({})\nto table {}\n{}\n<| {}",
            entity(self.name.trim()),
            entity(self.fact_table.trim()),
            entity(self.external_table.trim()),
            with(&properties).trim_start(),
            body(&self.query)
        )
    }

    /// The command, and as comments the ones that show where the export stands
    /// and what it failed on: a tab with a command in it is sent as one
    /// request, so only one can be live. The comments come first, because
    /// everything after `<|` is stored as the export's query.
    pub fn script(&self) -> String {
        let name = entity(self.name.trim());
        format!(
            "// Once the export exists, check it with these. Select one without its comment marks and run it.\n// .show continuous-export {name}\n// .show continuous-export {name} failures\n// .show continuous-export {name} exported-artifacts\n\n{}",
            self.command()
        )
    }

    /// Rows from before the export was made. The cursor is the export's
    /// `StartCursor`, so nothing is written twice or left out. The export's
    /// own query runs, with the table's name meaning only the older rows.
    pub fn history_command(&self, start_cursor: &str) -> String {
        let table = entity(self.fact_table.trim());
        format!(
            ".export async to table {}\n<| let sqlly_rows = {table} | where cursor_before_or_at({});\nlet {table} = sqlly_rows;\n{}",
            entity(self.external_table.trim()),
            string_literal(start_cursor),
            body(&self.query)
        )
    }

    /// Why [`Self::history_command`] could write rows the export writes too.
    /// `table('T')`, `database('D').T` and a stored function read the whole
    /// table, whatever its name means in the query.
    pub fn history_issue(&self) -> Option<ExportIssue> {
        let name = self.fact_table.trim();
        if name.is_empty() || incomplete(&self.query) {
            return None;
        }
        let tokens = code(&self.query);
        let kind = |at: Option<usize>| at.and_then(|at| tokens.get(at)).map(|(t, _)| t.kind);
        let quoted = [string_literal(name), format!("\"{name}\"")];
        let mut named = false;
        for (at, (token, text)) in tokens.iter().enumerate() {
            let before = match token.kind {
                TokenKind::Ident if *text == name => at.checked_sub(1),
                TokenKind::String if quoted.iter().any(|q| q == text) => {
                    if kind(at.checked_sub(1)) != Some(TokenKind::LBracket) {
                        let through_table = kind(at.checked_sub(1)) == Some(TokenKind::LParen)
                            && at >= 2
                            && tokens[at - 2].1 == "table";
                        if through_table {
                            return Some(ExportIssue::HistoryNotLimited);
                        }
                        continue;
                    }
                    at.checked_sub(2)
                }
                _ => continue,
            };
            if kind(before) == Some(TokenKind::Dot) {
                // `database('D').T`, or a property of the same name.
                if kind(before.and_then(|at| at.checked_sub(1))) == Some(TokenKind::RParen) {
                    return Some(ExportIssue::HistoryNotLimited);
                }
                continue;
            }
            named = true;
        }
        (!named).then_some(ExportIssue::HistoryNotLimited)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_export_is_checked_and_built() {
        let mut export = ContinuousExport {
            name: "E".into(),
            fact_table: "T".into(),
            external_table: "Ext".into(),
            query: "T;".into(),
            interval: "1h".into(),
            ..ContinuousExport::default()
        };
        assert_eq!(export.issues(), []);
        assert_eq!(
            export.command(),
            ".create-or-alter continuous-export ['E']\nover (['T'])\nto table ['Ext']\nwith (intervalBetweenRuns=1h)\n<| T"
        );
        export.interval = "30s".into();
        assert_eq!(export.issues(), [ExportIssue::IntervalTooShort]);
        export.interval = "soon".into();
        export.query.clear();
        assert_eq!(
            export.issues(),
            [ExportIssue::Incomplete, ExportIssue::BadInterval]
        );
        assert!(
            export
                .history_command("63'")
                .contains(r"cursor_before_or_at('63\'')")
        );
    }

    #[test]
    fn the_script_sends_one_command() {
        let export = ContinuousExport {
            name: "E\n.drop table T".into(),
            fact_table: "T".into(),
            external_table: "Ext".into(),
            query: "T\n\n| where a > 1".into(),
            interval: "1h".into(),
            ..ContinuousExport::default()
        };
        let script = export.script();
        let command = export.command();
        let rest = script.strip_suffix(&command).expect("the command last");
        assert_eq!(rest.matches(".show continuous-export").count(), 3);
        for line in rest.lines().filter(|line| !line.is_empty()) {
            assert!(line.starts_with("// "), "{line}");
        }
    }

    #[test]
    fn older_rows_go_through_the_same_query() {
        let mut export = ContinuousExport {
            fact_table: "T".into(),
            external_table: "Ext".into(),
            query: "T | where a > 1 | project a;".into(),
            ..ContinuousExport::default()
        };
        assert_eq!(
            export.history_command("63"),
            ".export async to table ['Ext']\n<| let sqlly_rows = ['T'] | where cursor_before_or_at('63');\nlet ['T'] = sqlly_rows;\nT | where a > 1 | project a"
        );
        for (query, limited) in [
            ("T | where a > 1", true),
            ("['T'] | join kind=inner (Dim) on a", true),
            ("[\"T\"]", true),
            ("T | where Props.T == 'T'", true),
            ("F()", false),
            ("table('T')", false),
            ("T | union (table(\"T\"))", false),
            ("database('D').T", false),
            ("database('D').['T']", false),
            ("Other | where b == 'T'", false),
        ] {
            export.query = query.into();
            assert_eq!(export.history_issue().is_none(), limited, "{query}");
        }
    }
}
