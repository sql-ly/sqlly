//! SQLCMD mode in the query editor: the script is expanded on this computer
//! (`:setvar`, `$(Name)`, `:r`, `GO n`, `:on error`) and only the resulting
//! T-SQL reaches the safety gates and the server. See
//! [`sqlly_lang::sqlcmd`] for what is supported and what is refused.

use sqlly_lang::sqlcmd::{self, LineOrigin, SqlcmdOptions};

/// How the expanded text of one run maps back to what the user ran, for
/// placing the server's error underline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlcmdRun {
    pub expanded: String,
    origins: Vec<Option<LineOrigin>>,
    pub source: String,
}

/// Expands `source` (the text Run picked) for SQL Server. `file` is the tab's
/// saved path, which relative `:r` paths are read from.
pub fn expand_for_run(
    source: &str,
    file: Option<&str>,
    server: &str,
    database: Option<&str>,
) -> Result<SqlcmdRun, String> {
    let mut options = SqlcmdOptions::default();
    // The values `sqlcmd` itself sets for every script.
    options
        .variables
        .insert("SQLCMDSERVER".into(), server.to_string());
    if let Some(database) = database {
        options
            .variables
            .insert("SQLCMDDBNAME".into(), database.to_string());
    }
    #[cfg(not(target_arch = "wasm32"))]
    let mut includes = sqlly_services::SqlcmdFiles::new(file.map(std::path::Path::new));
    #[cfg(target_arch = "wasm32")]
    let mut includes = sqlcmd::NoIncludes;
    let script = sqlcmd::expand(source, file, &options, &mut includes).map_err(describe)?;
    let (expanded, origins) = script.to_sql();
    if script.batches.is_empty() {
        return Err(crate::localization::text("shell.sqlcmd.nothing_to_run"));
    }
    Ok(SqlcmdRun {
        expanded,
        origins,
        source: source.to_string(),
    })
}

fn describe(error: sqlcmd::SqlcmdError) -> String {
    let message = crate::localization::message(&error.message);
    let line = (error.line + 1).to_string();
    if error.file.is_empty() {
        crate::localization::format(
            "shell.sqlcmd.error_line",
            &[("line", line), ("message", message)],
        )
    } else {
        crate::localization::format(
            "shell.sqlcmd.error_file_line",
            &[("file", error.file), ("line", line), ("message", message)],
        )
    }
}

impl SqlcmdRun {
    /// The span in the text the user ran for a span of the expanded text, when
    /// it came from there (not from an included file or a line SQLLY added).
    /// A line whose variables changed its length is marked whole.
    pub fn source_span(&self, start: usize, end: usize) -> Option<(usize, usize)> {
        let start = start.min(self.expanded.len());
        let end = end.clamp(start, self.expanded.len());
        let line = self.expanded[..start].matches('\n').count();
        let line_start = self.expanded[..start].rfind('\n').map_or(0, |i| i + 1);
        let origin = (*self.origins.get(line)?)?;
        if origin.file != 0 {
            return None;
        }
        let expanded_line = self.expanded[line_start..]
            .split('\n')
            .next()
            .unwrap_or_default();
        let mut offset = 0;
        for (index, text) in self.source.split_inclusive('\n').enumerate() {
            let body = text.trim_end_matches(['\n', '\r']);
            if index == origin.line {
                if body == expanded_line {
                    let column = start - line_start;
                    let width = (end - start).max(1);
                    let s = offset + column.min(body.len());
                    return Some((s, (s + width).min(offset + body.len())));
                }
                return Some((offset, offset + body.len()));
            }
            offset += text.len();
        }
        None
    }
}

/// The engine's own sentence for a run that `:on error exit` stopped, in the
/// app's language; any other message is returned as it came.
pub fn localized_engine_message(text: String) -> String {
    if text == sqlly_lang::sqlcmd::STOPPED_ON_ERROR_TEXT {
        crate::localization::text("shell.sqlcmd.stopped_on_error")
    } else {
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_variables_are_set() {
        let run = expand_for_run(
            "SELECT '$(SQLCMDSERVER)', '$(SQLCMDDBNAME)'",
            None,
            "db1",
            Some("Shop"),
        )
        .expect("expands");
        assert_eq!(run.expanded, "SELECT 'db1', 'Shop'\nGO\n");
    }

    #[test]
    fn errors_name_their_line() {
        let error =
            expand_for_run("SELECT 1\n:connect other", None, "s", None).expect_err("refused");
        assert!(error.contains('2'), "{error}");
        assert!(error.contains(":connect"), "{error}");
    }

    #[test]
    fn a_script_of_commands_only_has_nothing_to_run() {
        assert!(expand_for_run(":setvar A 1\nGO\n", None, "s", None).is_err());
    }

    #[test]
    fn server_errors_land_on_the_line_that_was_written() {
        let source = ":setvar T Orders\nSELECT 1\nSELECT * FROM $(T) WHERE x = 1\n";
        let run = expand_for_run(source, None, "s", None).expect("expands");
        // In a line kept as written, the column is kept.
        let select = run.expanded.find("SELECT 1").expect("select");
        let (start, end) = run.source_span(select + 7, select + 8).expect("mapped");
        assert_eq!(&source[start..end], "1");
        // A line changed by a variable is marked whole.
        let from = run.expanded.find("FROM Orders").expect("from");
        let (start, end) = run.source_span(from, from + 4).expect("mapped");
        assert_eq!(&source[start..end], "SELECT * FROM $(T) WHERE x = 1");
        // Lines SQLLY added map nowhere.
        let go = run.expanded.rfind("GO").expect("go");
        assert_eq!(run.source_span(go, go + 2), None);
    }

    #[test]
    fn only_the_stop_sentence_is_translated() {
        let stopped = sqlly_lang::sqlcmd::STOPPED_ON_ERROR_TEXT.to_string();
        assert_eq!(
            localized_engine_message(stopped),
            crate::localization::text("shell.sqlcmd.stopped_on_error")
        );
        assert_eq!(
            localized_engine_message("(3 rows affected)".into()),
            "(3 rows affected)"
        );
    }
}
