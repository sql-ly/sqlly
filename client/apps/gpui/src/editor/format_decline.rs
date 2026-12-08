//! What the editor tells the user when the SQL formatter hands text back
//! unchanged (or, for graph scripts, partly unchanged): which surface asked,
//! whether that surface should speak up at all, and the translated status
//! message with the line and column in the editor's own text.

use crate::app::StatusLevel;
use crate::sql_formatter::{FormatDecline, human_size, line_column};
use sqlly_lang::sqllex::LexErrorKind;

/// What started a format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FormatTrigger {
    /// Format SQL / Format Selection / Format Document, asked for directly:
    /// every reason is worth a status message.
    Command,
    /// Format on paste. The paste always goes in (as written when declined);
    /// only a formatter limit is worth saying, so the user knows why a big
    /// paste was not laid out. Broken or half-copied SQL is pasted silently.
    Paste,
    /// Format on save, before running, or as you type: never interrupts.
    Automatic,
}

impl FormatTrigger {
    fn announces(self, decline: &FormatDecline) -> bool {
        match self {
            Self::Command => !matches!(decline, FormatDecline::Empty),
            Self::Paste => decline.is_limit(),
            Self::Automatic => false,
        }
    }
}

/// The status-bar message for `decline` from a `trigger`ed format, or
/// `None` when that surface stays quiet about it. `text` is the text the
/// line and column are counted in and `base` where the formatted range
/// starts in it (a selection's start; 0 for the whole buffer or a paste).
pub(crate) fn format_decline_status(
    trigger: FormatTrigger,
    decline: &FormatDecline,
    text: &str,
    base: usize,
) -> Option<(StatusLevel, String)> {
    if !trigger.announces(decline) {
        return None;
    }
    let at = |offset: usize| {
        let (line, column) = line_column(text, base.saturating_add(offset));
        (line.to_string(), column.to_string())
    };
    let paste = trigger == FormatTrigger::Paste;
    let message = match *decline {
        FormatDecline::Empty => return None,
        FormatDecline::LexError { kind, offset } => {
            let (line, column) = at(offset);
            let key = match kind {
                LexErrorKind::UnterminatedString => {
                    "editor.format_decline.command.unterminated_string"
                }
                LexErrorKind::UnterminatedQuotedIdent => {
                    "editor.format_decline.command.unterminated_quoted_name"
                }
                LexErrorKind::UnterminatedBlockComment => {
                    "editor.format_decline.command.unterminated_block_comment"
                }
                LexErrorKind::IllegalCharacter => {
                    let start = base.saturating_add(offset).min(text.len());
                    let character = text
                        .get(start..)
                        .and_then(|rest| rest.chars().next())
                        .map(String::from)
                        .unwrap_or_default();
                    return Some((
                        StatusLevel::Warning,
                        crate::localization::format(
                            "editor.format_decline.command.illegal_character",
                            &[
                                ("character", &character),
                                ("line", &line),
                                ("column", &column),
                            ],
                        ),
                    ));
                }
            };
            crate::localization::format(key, &[("line", &line), ("column", &column)])
        }
        FormatDecline::TooDeep {
            depth,
            limit,
            offset,
        } => {
            let (line, column) = at(offset);
            crate::localization::format(
                if paste {
                    "editor.format_decline.paste.too_deep"
                } else {
                    "editor.format_decline.command.too_deep"
                },
                &[
                    ("depth", &depth.to_string()),
                    ("limit", &limit.to_string()),
                    ("line", &line),
                    ("column", &column),
                ],
            )
        }
        FormatDecline::TooLarge { bytes, limit } => crate::localization::format(
            if paste {
                "editor.format_decline.paste.too_large"
            } else {
                "editor.format_decline.command.too_large"
            },
            &[("size", &human_size(bytes)), ("limit", &human_size(limit))],
        ),
        FormatDecline::OutputTooLarge { bytes, limit } => crate::localization::format(
            if paste {
                "editor.format_decline.paste.output_too_large"
            } else {
                "editor.format_decline.command.output_too_large"
            },
            &[("size", &human_size(bytes)), ("limit", &human_size(limit))],
        ),
        FormatDecline::SafetyCheck => {
            crate::localization::text("editor.format_decline.command.safety_check")
        }
        FormatDecline::Internal => {
            crate::localization::text("editor.format_decline.command.internal")
        }
    };
    let level = if decline.is_bug() {
        StatusLevel::Error
    } else {
        StatusLevel::Warning
    };
    Some((level, message))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql_formatter::{MAX_INPUT_BYTES, MAX_NESTING_DEPTH, MAX_OUTPUT_BYTES};

    fn command(decline: FormatDecline, text: &str, base: usize) -> (StatusLevel, String) {
        format_decline_status(FormatTrigger::Command, &decline, text, base).expect("announced")
    }

    #[test]
    fn command_messages_name_the_problem_and_where_it_is() {
        let text = "select 1;\nselect 'open";
        let quote = text.find('\'').unwrap();
        let (level, msg) = command(
            FormatDecline::LexError {
                kind: LexErrorKind::UnterminatedString,
                offset: quote,
            },
            text,
            0,
        );
        assert_eq!(level, StatusLevel::Warning);
        assert_eq!(
            msg,
            "Format SQL left the text as written: a string that is never closed starts at line 2, column 8. Close it and format again."
        );
        for (kind, needle) in [
            (LexErrorKind::UnterminatedQuotedIdent, "quoted name"),
            (LexErrorKind::UnterminatedBlockComment, "/* comment"),
        ] {
            let (_, msg) = command(FormatDecline::LexError { kind, offset: 0 }, text, 0);
            assert!(
                msg.contains(needle) && msg.contains("line 1, column 1"),
                "{msg}"
            );
        }
        let (_, msg) = command(
            FormatDecline::LexError {
                kind: LexErrorKind::IllegalCharacter,
                offset: 7,
            },
            "select `a` from t",
            0,
        );
        assert_eq!(
            msg,
            "Format SQL left the text as written: the character ` at line 1, column 8 is not allowed in this SQL dialect. If the SQL is for another database, choose its dialect in Settings → SQL Formatting."
        );
    }

    #[test]
    fn a_selection_reports_lines_in_the_whole_buffer() {
        // The formatter saw only the selection; the message counts from the
        // top of the editor.
        let text = "select 1;\n\nselect 'é', (((1)))";
        let base = text.find("select 'é'").unwrap();
        let (_, msg) = command(
            FormatDecline::TooDeep {
                depth: 3,
                limit: 2,
                offset: "select 'é', ((".len(),
            },
            text,
            base,
        );
        assert_eq!(
            msg,
            "Format SQL left the text as written: it nests 3 levels deep (parentheses, CASE and BEGIN/IF blocks counted together) and passes the limit of 2 at line 3, column 15. The formatter stops there so it stays fast and can't crash. Split the query or format part of it."
        );
    }

    #[test]
    fn limit_messages_state_the_limit() {
        let (level, msg) = command(
            FormatDecline::TooLarge {
                bytes: 16_049_798,
                limit: MAX_INPUT_BYTES,
            },
            "",
            0,
        );
        assert_eq!(level, StatusLevel::Warning);
        assert_eq!(
            msg,
            "Format SQL left the text as written: it is 15.3 MB, and the formatter takes at most 10 MB at a time so it stays fast. Select part of it and format that."
        );
        let (level, msg) = command(
            FormatDecline::OutputTooLarge {
                bytes: 1_280_130_025,
                limit: MAX_OUTPUT_BYTES,
            },
            "",
            0,
        );
        assert_eq!(level, StatusLevel::Warning);
        assert_eq!(
            msg,
            "Format SQL left the text as written: laid out, it would come to 1.2 GB, mostly indentation for its deep nesting, and the formatter stops at 64 MB. Format part of it or reduce the nesting."
        );
    }

    #[test]
    fn formatter_bugs_are_errors_that_ask_for_a_report() {
        for decline in [FormatDecline::SafetyCheck, FormatDecline::Internal] {
            let (level, msg) = command(decline, "select 1", 0);
            assert_eq!(level, StatusLevel::Error);
            assert!(msg.contains("formatter bug"), "{msg}");
            assert!(msg.contains("Help → Send Feedback"), "{msg}");
        }
    }

    #[test]
    fn paste_speaks_only_about_limits() {
        let text = "select ((1))";
        let deep = FormatDecline::TooDeep {
            depth: MAX_NESTING_DEPTH + 1,
            limit: MAX_NESTING_DEPTH,
            offset: 8,
        };
        let (level, msg) =
            format_decline_status(FormatTrigger::Paste, &deep, text, 0).expect("announced");
        assert_eq!(level, StatusLevel::Warning);
        assert!(
            msg.starts_with("Pasted as written, without formatting:"),
            "{msg}"
        );
        assert!(msg.contains("line 1, column 9 of the pasted text"), "{msg}");
        assert!(
            msg.contains(&format!("limit of {MAX_NESTING_DEPTH}")),
            "{msg}"
        );
        for decline in [
            FormatDecline::TooLarge {
                bytes: 2048,
                limit: 1024,
            },
            FormatDecline::OutputTooLarge {
                bytes: 2048,
                limit: 1024,
            },
        ] {
            let (_, msg) =
                format_decline_status(FormatTrigger::Paste, &decline, text, 0).expect("announced");
            assert!(msg.contains("2 KB") && msg.contains("1 KB"), "{msg}");
        }
        for quiet in [
            FormatDecline::LexError {
                kind: LexErrorKind::UnterminatedString,
                offset: 0,
            },
            FormatDecline::SafetyCheck,
            FormatDecline::Internal,
            FormatDecline::Empty,
        ] {
            assert_eq!(
                format_decline_status(FormatTrigger::Paste, &quiet, text, 0),
                None,
                "{quiet:?}"
            );
        }
    }

    #[test]
    fn automatic_formats_and_empty_text_stay_quiet() {
        for decline in [
            FormatDecline::Empty,
            FormatDecline::SafetyCheck,
            FormatDecline::Internal,
            FormatDecline::TooLarge { bytes: 2, limit: 1 },
            FormatDecline::TooDeep {
                depth: 2,
                limit: 1,
                offset: 0,
            },
        ] {
            assert_eq!(
                format_decline_status(FormatTrigger::Automatic, &decline, "x", 0),
                None
            );
        }
        assert_eq!(
            format_decline_status(FormatTrigger::Command, &FormatDecline::Empty, "", 0),
            None
        );
    }

    #[test]
    fn out_of_range_offsets_do_not_panic() {
        let (_, msg) = command(
            FormatDecline::LexError {
                kind: LexErrorKind::IllegalCharacter,
                offset: 99,
            },
            "é",
            5,
        );
        assert!(msg.contains("line 1, column 2"), "{msg}");
    }
}
